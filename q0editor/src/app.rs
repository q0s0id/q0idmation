use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::App;
use egui::Context;
use q0s_format::q0lang::runtime::{RuntimeAction, RuntimeDiagnostic, TimelineTarget};
use q0s_format::transform::Affine;
#[cfg(test)]
use q0s_format::v2::{Anchor, Path as VPath};
use q0s_format::v2::{
    Asset, AudioClip, Layer, LayerKey, LayerKind, LayerMetadata, Placement, ProjectDependencyKind,
    ProjectDependencyNode, ProjectDependencySource, ProjectScene, ProjectV2, Q0rg, Q0vAsset,
    Target, Transform2D, Tween, Vec2, VectorAsset,
};

use crate::file_io;
use crate::panels;
use crate::render::TextureCache;
use crate::state::{
    default_project, CameraTimelineSelection, ClipboardPayload, EditInPlaceContext,
    FrameScriptEditor, History, LibraryDragPayload, LibraryItem, PathRef, PlacementRef,
    ProjectState, SceneRename, Selection, Session, TimelineClipboard, TimelineLayerSelection,
    TimelineRigKeySelection, TimelineSelection, Tool, ToolState,
};
use crate::ui::FitToScreen;

const MAX_PREVIEW_FRAME_SCRIPT_TRANSITIONS: usize = 64;

/// New objects on parented layers (no id yet: just drawn, pasted or dropped)
/// sit where they show on the stage. Their parent carries them from the
/// moment they take an id, so each is first moved into its parent's space,
/// where it shows exactly where it was put. On the timeline being edited
/// the parent is read on the frame shown, if that frame belongs to the
/// object's keyframe. Returns whether anything moved.
pub(crate) fn place_new_objects_under_parents(
    project: &mut ProjectV2,
    current_q0rg: u16,
    current_frame: u16,
) -> bool {
    if project.runtime.layer_parents.is_empty() {
        return false;
    }
    let mut moves = Vec::new();
    for key in project.runtime.layer_parents.keys() {
        let Some(layer) = project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == key.q0rg_id)
            .and_then(|q0rg| {
                q0rg.layers
                    .iter()
                    .find(|layer| layer.layer_id == key.layer_id)
            })
        else {
            continue;
        };
        for (index, placement) in layer.placements.iter().enumerate() {
            if placement.instance_id != 0 {
                continue;
            }
            let shown = key.q0rg_id == current_q0rg
                && placement.frame <= current_frame
                && !layer
                    .placements
                    .iter()
                    .any(|other| other.frame > placement.frame && other.frame <= current_frame);
            let frame = if shown {
                current_frame
            } else {
                placement.frame
            };
            let Some(inverse) =
                q0s_format::parenting::parent_world(project, key.q0rg_id, key.layer_id, frame)
                    .and_then(|parent| parent.inverse())
            else {
                continue;
            };
            moves.push((key.q0rg_id, key.layer_id, index, inverse));
        }
    }
    let mut moved = false;
    for (q0rg_id, layer_id, index, inverse) in moves {
        let Some(placement) = project
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .and_then(|q0rg| {
                q0rg.layers
                    .iter_mut()
                    .find(|layer| layer.layer_id == layer_id)
            })
            .and_then(|layer| layer.placements.get_mut(index))
        else {
            continue;
        };
        let local = Affine::compose(inverse, Affine::from_transform(placement.transform));
        if let Some(transform) = q0s_format::parenting::affine_to_transform(local) {
            moved |= transform != placement.transform;
            placement.transform = transform;
        }
    }
    moved
}

fn valid_library_folder_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\\')
        && path.split('/').all(|part| {
            !part.is_empty()
                && part.trim() == part
                && part != "."
                && part != ".."
                && !part.chars().any(char::is_control)
        })
}

pub(crate) fn remapped_keyframe_placement_index_from_layers(
    before_layer: &Layer,
    after_layer: &Layer,
    placement_idx: usize,
    frame: u16,
) -> usize {
    let Some(source) = before_layer.placements.get(placement_idx) else {
        return placement_idx;
    };

    if let Some(active) = crate::timeline_edit::keyframe_source_states_at(before_layer, frame)
        .into_iter()
        .find(|state| state.index == placement_idx)
    {
        if let Some((index, _)) =
            after_layer
                .placements
                .iter()
                .enumerate()
                .find(|(_, placement)| {
                    placement.frame == frame
                        && placement.instance_id == source.instance_id
                        && placement.target == source.target
                        && placement.transform == active.transform
                })
        {
            return index;
        }
    }

    let same_source = |placement: &&Placement| {
        placement.frame == source.frame
            && placement.instance_id == source.instance_id
            && placement.target == source.target
            && placement.transform == source.transform
    };
    let occurrence = before_layer.placements[..=placement_idx]
        .iter()
        .filter(same_source)
        .count()
        .saturating_sub(1);
    after_layer
        .placements
        .iter()
        .enumerate()
        .filter(|(_, placement)| {
            placement.frame == source.frame
                && placement.instance_id == source.instance_id
                && placement.target == source.target
                && placement.transform == source.transform
        })
        .nth(occurrence)
        .map(|(index, _)| index)
        .unwrap_or(placement_idx)
}

pub(crate) fn remapped_keyframe_placement_index(
    before: &ProjectV2,
    after: &ProjectV2,
    q0rg_id: u16,
    layer_id: u16,
    placement_idx: usize,
    frame: u16,
) -> usize {
    let Some(before_layer) = before
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        .and_then(|q0rg| q0rg.layers.iter().find(|layer| layer.layer_id == layer_id))
    else {
        return placement_idx;
    };
    let Some(after_layer) = after
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        .and_then(|q0rg| q0rg.layers.iter().find(|layer| layer.layer_id == layer_id))
    else {
        return placement_idx;
    };
    remapped_keyframe_placement_index_from_layers(before_layer, after_layer, placement_idx, frame)
}

fn rebind_transform_pivot(
    pivot: &mut Option<crate::state::TransformPivot>,
    previous_selection: &Selection,
    selection: &Selection,
) {
    // Only carry the pivot when the same artwork was deliberately remapped.
    // An unrelated selection must never inherit another object's pivot.
    if let Some(pivot) = pivot.as_mut().filter(|pivot| {
        pivot.selection == *previous_selection && !matches!(selection, Selection::None)
    }) {
        pivot.selection = selection.clone();
    }
}

/// Layers whose objects or raw graphics an in-progress drag is moving,
/// rotating, skewing or scaling.
pub(crate) fn held_object_layers(
    state: &crate::state::ToolState,
    q0rg_id: u16,
) -> std::collections::BTreeSet<u16> {
    use crate::state::ToolState;
    let mut layers = std::collections::BTreeSet::new();
    match state {
        ToolState::DraggingPlacement {
            q0rg_id: held,
            layer_id,
            ..
        }
        | ToolState::DraggingPlacementRotate {
            q0rg_id: held,
            layer_id,
            ..
        }
        | ToolState::DraggingPlacementSkew {
            q0rg_id: held,
            layer_id,
            ..
        }
        | ToolState::DraggingHandle {
            q0rg_id: held,
            layer_id,
            ..
        } => {
            if *held == q0rg_id {
                layers.insert(*layer_id);
            }
        }
        ToolState::DraggingGroup { refs, objects, .. } => {
            layers.extend(
                objects
                    .iter()
                    .filter(|object| object.q0rg_id == q0rg_id)
                    .map(|object| object.layer_id),
            );
            layers.extend(
                refs.iter()
                    .filter(|reference| reference.q0rg_id == q0rg_id)
                    .map(|reference| reference.layer_id),
            );
        }
        ToolState::DraggingPaths { refs, .. }
        | ToolState::DraggingRawHandle { refs, .. }
        | ToolState::DraggingRawRotate { refs, .. }
        | ToolState::DraggingRawSkew { refs, .. } => {
            layers.extend(
                refs.iter()
                    .filter(|reference| reference.q0rg_id == q0rg_id)
                    .map(|reference| reference.layer_id),
            );
        }
        _ => {}
    }
    layers
}

/// Points a drag at the copies a keyframe insertion just made, so the drag
/// carries on in the new keyframe.
fn remap_tool_state_after_keyframes_with<'a>(
    before_layer: impl Fn(u16) -> Option<&'a Layer>,
    after: &ProjectV2,
    state: &mut crate::state::ToolState,
    q0rg_id: u16,
    frame_by_layer: &std::collections::BTreeMap<u16, u16>,
) {
    use crate::state::ToolState;
    let after_q0rg = after.q0rgs.iter().find(|q0rg| q0rg.q0rg_id == q0rg_id);
    let remap = |layer_id: u16, placement_idx: &mut usize| {
        if let (Some(frame), Some(before_layer), Some(after_layer)) = (
            frame_by_layer.get(&layer_id),
            before_layer(layer_id),
            after_q0rg.and_then(|q| q.layers.iter().find(|l| l.layer_id == layer_id)),
        ) {
            *placement_idx = remapped_keyframe_placement_index_from_layers(
                before_layer,
                after_layer,
                *placement_idx,
                *frame,
            );
        }
    };
    match state {
        ToolState::DraggingPlacement {
            q0rg_id: held,
            layer_id,
            placement_idx,
            ..
        }
        | ToolState::DraggingPlacementRotate {
            q0rg_id: held,
            layer_id,
            placement_idx,
            ..
        }
        | ToolState::DraggingPlacementSkew {
            q0rg_id: held,
            layer_id,
            placement_idx,
            ..
        }
        | ToolState::DraggingHandle {
            q0rg_id: held,
            layer_id,
            placement_idx,
            ..
        } => {
            if *held == q0rg_id {
                remap(*layer_id, placement_idx);
            }
        }
        ToolState::DraggingGroup { objects, refs, .. } => {
            for object in objects
                .iter_mut()
                .filter(|object| object.q0rg_id == q0rg_id)
            {
                remap(object.layer_id, &mut object.placement_idx);
            }
            for reference in refs
                .iter_mut()
                .filter(|reference| reference.q0rg_id == q0rg_id)
            {
                remap(reference.layer_id, &mut reference.placement_idx);
            }
        }
        ToolState::DraggingPaths { refs, .. }
        | ToolState::DraggingRawHandle { refs, .. }
        | ToolState::DraggingRawRotate { refs, .. }
        | ToolState::DraggingRawSkew { refs, .. } => {
            for reference in refs
                .iter_mut()
                .filter(|reference| reference.q0rg_id == q0rg_id)
            {
                remap(reference.layer_id, &mut reference.placement_idx);
            }
        }
        _ => {}
    }
}

fn remap_selection_after_keyframes_with<'a>(
    before_layer: impl Fn(u16) -> Option<&'a Layer>,
    after: &ProjectV2,
    selection: &mut Selection,
    pivot: &mut Option<crate::state::TransformPivot>,
    q0rg_id: u16,
    frame_by_layer: &std::collections::BTreeMap<u16, u16>,
) {
    let previous_selection = selection.clone();
    let after_q0rg = after.q0rgs.iter().find(|q0rg| q0rg.q0rg_id == q0rg_id);
    let remap_index = |reference_q0rg: u16, reference_layer: u16, placement_idx: usize| {
        if reference_q0rg != q0rg_id {
            return placement_idx;
        }
        match (
            frame_by_layer.get(&reference_layer),
            before_layer(reference_layer),
            after_q0rg.and_then(|q| q.layers.iter().find(|l| l.layer_id == reference_layer)),
        ) {
            (Some(frame), Some(before_layer), Some(after_layer)) => {
                remapped_keyframe_placement_index_from_layers(
                    before_layer,
                    after_layer,
                    placement_idx,
                    *frame,
                )
            }
            _ => placement_idx,
        }
    };
    let remap_placement = |reference: &mut PlacementRef| {
        reference.placement_idx = remap_index(
            reference.q0rg_id,
            reference.layer_id,
            reference.placement_idx,
        );
    };
    let remap_path = |reference: &mut PathRef| {
        reference.placement_idx = remap_index(
            reference.q0rg_id,
            reference.layer_id,
            reference.placement_idx,
        );
    };

    match &mut *selection {
        Selection::Placement {
            q0rg_id,
            layer_id,
            placement_idx,
        } => *placement_idx = remap_index(*q0rg_id, *layer_id, *placement_idx),
        Selection::Path {
            q0rg_id,
            layer_id,
            placement_idx,
            ..
        } => *placement_idx = remap_index(*q0rg_id, *layer_id, *placement_idx),
        Selection::Paths(paths) => paths.iter_mut().for_each(remap_path),
        Selection::RawParts {
            fills,
            strokes,
            stroke_segments,
            objects,
        } => {
            fills.iter_mut().for_each(remap_path);
            strokes.iter_mut().for_each(remap_path);
            stroke_segments
                .iter_mut()
                .for_each(|segment| remap_path(&mut segment.path));
            objects.iter_mut().for_each(remap_placement);
        }
        Selection::StrokeSegment(segment) => remap_path(&mut segment.path),
        Selection::PathPoints { path, .. } | Selection::SubselectPoints { path, .. } => {
            remap_path(path)
        }
        Selection::RawArea {
            placements,
            objects,
            ..
        } => {
            placements.iter_mut().for_each(remap_placement);
            objects.iter_mut().for_each(remap_placement);
        }
        Selection::Mixed { paths, objects } => {
            paths.iter_mut().for_each(remap_path);
            objects.iter_mut().for_each(remap_placement);
        }
        Selection::Multi(objects) => objects.iter_mut().for_each(remap_placement),
        Selection::None | Selection::Asset(_) | Selection::Q0rg(_) => {}
    }
    rebind_transform_pivot(pivot, &previous_selection, selection);
}

pub(crate) fn remap_selection_after_keyframes(
    before: &ProjectV2,
    after: &ProjectV2,
    selection: &mut Selection,
    pivot: &mut Option<crate::state::TransformPivot>,
    q0rg_id: u16,
    frame_by_layer: &std::collections::BTreeMap<u16, u16>,
) {
    let before_q0rg = before.q0rgs.iter().find(|q0rg| q0rg.q0rg_id == q0rg_id);
    remap_selection_after_keyframes_with(
        |layer_id| before_q0rg.and_then(|q| q.layers.iter().find(|l| l.layer_id == layer_id)),
        after,
        selection,
        pivot,
        q0rg_id,
        frame_by_layer,
    );
}

pub struct EditorApp {
    pub state: ProjectState,
    pub session: Session,
    pub history: History,
    pub online: crate::online::Online,
    /// What Discord shows about this editor.
    pub(crate) discord: crate::discord::Presence,
    pub textures: TextureCache,
    pub(crate) animation_preview_textures: TextureCache,
    pub(crate) fast_preview: crate::fast_preview::FastPreview,
    /// Timed recovery snapshots of unsaved documents and crash recovery.
    pub(crate) autosave: crate::autosave::Autosave,
    /// A blank keyframe made inside a shape tween, waiting to be drawn on.
    shape_tween_continuation: Option<crate::timeline_edit::ShapeTweenContinuation>,
    /// Project revision at which drawings were last matched to their
    /// keyframe's shape tween, per document tab.
    shape_tweens_checked: Option<(Option<u64>, u64)>,
    pub(crate) animation_preview_revision: Option<(u64, u64)>,
    /// Persistent theme, drawing, and script-editor settings.
    /// `<config>/q0editor/settings.json`.
    pub settings: crate::settings::Settings,
    /// Separate non-modal export workshop and immutable export queue.
    pub q0enc: crate::q0enc::Q0EncState,
    /// FLA/XFL import/conversion workshop. Global because it can create a project from Home.
    pub q0fla_open: bool,
    /// The model editor, when open: it takes the whole window.
    pub model_studio: Option<Box<crate::model_studio::ModelStudio>>,
    /// Rolling low-overhead performance history copied with Ctrl+Shift+`.
    pub perf: crate::perf::PerfLog,
    pub(crate) release_feed: crate::release_feed::ReleaseFeedState,
    /// Set on the first `update()` so we apply the loaded theme once a
    /// real `Context` is available (the egui ctx isn't valid in
    /// `Default::default`).
    theme_applied: bool,
    /// Set on first `update()` after `q0lang::fonts::install_with_ui` runs, so
    /// persisted UI & q0lang font choices land in egui before rendering.
    q0lang_font_installed: bool,
    /// Last UI font name installed into egui (`None` = not installed yet or
    /// awaiting the async system font catalogue to resolve a non-builtin font).
    applied_ui_font: Option<Option<String>>,
    last_window_title: Option<String>,
    pending: Vec<Action>,
    unsaved_action: Option<Action>,
    pending_asset_delete: Option<(u16, usize)>,
    pending_q0rg_delete: Option<(u16, usize)>,
    pending_library_items_delete: Option<(Vec<LibraryItem>, usize)>,
    pending_layer_delete: Option<(u16, u16, usize, usize)>,
    pending_frame_truncate: Option<(u16, u16, usize, usize, usize, usize)>,
    pending_q0rg_replacement: Option<ReplaceQ0rgDialog>,
    pending_video_import: Option<VideoImportDialog>,
    media_import_job: Option<MediaImportJob>,
    fla_import_job: Option<FlaImportJob>,
    pending_clipboard_bitmap: Option<crate::system_clipboard::ClipboardBitmap>,
    editor_clipboard: Option<EditorClipboard>,
    native_paste_key_down: bool,
    /// The editor's own mouse pointer and number-drag wrapping.
    pub(crate) cursor: crate::cursors::CursorRuntime,
    audio_playback: Option<crate::audio::EditorAudioPlayback>,
    external_open_inbox: Option<crate::single_instance::ExternalOpenInbox>,
    /// Distinct video buffers in the project after the last sharing pass.
    video_buffers: usize,
    soft_keyboard: Option<Box<dyn crate::platform::SoftKeyboard>>,
    pub(crate) touch: crate::touch::TouchLayout,
    /// Whether a text field was being edited at the end of the last frame.
    pub(crate) text_field_focused: bool,
    show_project_tree: bool,
    pub(crate) sweeper: crate::sweeper::Sweeper,
    pub(crate) plugins: crate::plugins::Plugins,
    pub(crate) library_source: Option<LibrarySource>,
    pub(crate) library_selection: Option<LibrarySelection>,
    pub(crate) library_multi_selection: Vec<LibrarySelection>,
    pub(crate) library_selection_anchor: Option<LibrarySelection>,
    pub(crate) library_search: String,
    pub(crate) library_sort_ascending: bool,
    pub(crate) library_sort_by_uses: bool,
    pub(crate) library_folder_filter: String,
    pub(crate) library_collapsed_folders: std::collections::HashSet<(u64, String)>,
    /// Graphics folders the user opened, by library tab: `None` is the
    /// Graphics folder itself, `Some(id)` the folder of q0rg `id`. They
    /// start closed.
    pub(crate) library_open_graphics: std::collections::HashSet<(u64, Option<u16>)>,
    pub(crate) library_folder_draft: Option<LibraryFolderDraft>,
    pub(crate) library_cache: crate::panels::library::LibraryCache,
    document_tabs: Vec<DocumentTab>,
    active_document_tab: Option<u64>,
    last_document_tab: Option<u64>,
    next_document_tab_id: u64,
    show_home: bool,
    project_active: bool,
    pub(crate) workspace_layout: crate::workspace::WorkspaceLayout,
    new_project_dialog: Option<NewProjectSpec>,
    pub close_requested: bool,
    /// Every panel but the stage is hidden (F9).
    pub(crate) stage_only: bool,
    /// When it was switched, for the hint that says how to come back.
    pub(crate) stage_only_since: Option<Instant>,
}

struct MediaImportJob {
    path: PathBuf,
    progress: std::sync::Arc<q0video::import::ImportProgress>,
    receiver: Receiver<Result<Vec<u8>, String>>,
    started_at: Instant,
}

impl Drop for MediaImportJob {
    fn drop(&mut self) {
        self.progress.cancel();
    }
}

struct VideoImportDialog {
    path: PathBuf,
    info: q0video::import::VideoProbeInfo,
    max_width: Option<u32>,
    max_height: Option<u32>,
    target_fps: u32,
    trim_enabled: bool,
    start_secs: f32,
    end_secs: f32,
}

impl VideoImportDialog {
    fn new(
        path: PathBuf,
        info: q0video::import::VideoProbeInfo,
        stage_w: u32,
        stage_h: u32,
    ) -> Self {
        let total = info.duration_secs.unwrap_or(0.0) as f32;
        let limit = q0video::import::MAX_Q0V_PAYLOAD_BYTES as u64;
        // Pick the highest resolution/fps preset that fits comfortably inside
        // the 240 MiB Q0V budget.
        let candidates: &[(Option<u32>, Option<u32>, u32)] = &[
            (None, None, info.fps),
            (Some(stage_w.max(64)), Some(stage_h.max(64)), info.fps),
            (Some(1280), Some(720), info.fps),
            (Some(960), Some(540), info.fps),
            (Some(960), Some(540), info.fps.min(15)),
            (Some(640), Some(360), info.fps),
            (Some(640), Some(360), info.fps.min(15)),
            (Some(480), Some(270), info.fps.min(12)),
        ];
        let mut chosen = (Some(640), Some(360), info.fps.min(15));
        for &(mw, mh, fps) in candidates {
            let opts = q0video::import::VideoImportOptions {
                max_width: mw,
                max_height: mh,
                target_fps: (fps != info.fps).then_some(fps),
                ..Default::default()
            };
            if info.estimated_q0v_bytes(&opts) <= (limit * 85) / 100 {
                chosen = (mw, mh, fps);
                break;
            }
        }
        Self {
            path,
            info,
            max_width: chosen.0,
            max_height: chosen.1,
            target_fps: chosen.2,
            trim_enabled: false,
            start_secs: 0.0,
            end_secs: total.max(1.0),
        }
    }

    fn options(&self) -> q0video::import::VideoImportOptions {
        q0video::import::VideoImportOptions {
            max_width: self.max_width,
            max_height: self.max_height,
            target_fps: (self.target_fps != self.info.fps).then_some(self.target_fps),
            start_secs: self
                .trim_enabled
                .then_some(f64::from(self.start_secs.max(0.0))),
            end_secs: self
                .trim_enabled
                .then_some(f64::from(self.end_secs.max(0.0))),
        }
    }
}

struct FlaImportJob {
    path: PathBuf,
    purpose: FlaImportPurpose,
    receiver: Receiver<Result<q0fla::ImportedProject, String>>,
    completed: Option<Result<q0fla::ImportedProject, String>>,
    started_at: Instant,
    font_dialog: Option<crate::font_replacement::FontReplacementDialog>,
}

#[derive(Clone, Copy)]
enum FlaImportPurpose {
    Open,
    Convert,
}

#[derive(Debug, Clone)]
struct EditorClipboard {
    payload: ClipboardPayload,
    source_document_tab: Option<u64>,
    source_project: Option<Arc<ProjectV2>>,
    source_project_error: Option<String>,
    placement_depths: Vec<usize>,
}

#[derive(Debug)]
struct ReplaceQ0rgCandidate {
    id: u16,
    name: String,
    folder: Option<String>,
    search_name: String,
    search_folder: String,
}

#[derive(Debug, Clone)]
struct ReplaceQ0rgGroup {
    folder: Option<String>,
    items: Vec<usize>,
}

fn replacement_candidates(
    project: &ProjectV2,
    parent: u16,
    source_folder: Option<&str>,
) -> Arc<[ReplaceQ0rgCandidate]> {
    // All ancestors of the edited symbol are forbidden. One reverse graph
    // walk replaces a separate recursive traversal for every library item.
    let mut parents = std::collections::HashMap::<u16, Vec<u16>>::new();
    for q0rg in &project.q0rgs {
        for placement in q0rg.layers.iter().flat_map(|layer| &layer.placements) {
            if let Target::Q0rg(child) = placement.target {
                parents.entry(child).or_default().push(q0rg.q0rg_id);
            }
        }
    }
    let mut forbidden = std::collections::HashSet::new();
    let mut pending = vec![parent];
    while let Some(id) = pending.pop() {
        if forbidden.insert(id) {
            pending.extend(parents.get(&id).into_iter().flatten().copied());
        }
    }
    let mut candidates = project
        .q0rgs
        .iter()
        .filter(|q0rg| !forbidden.contains(&q0rg.q0rg_id) && !crate::graphics::is_group_q0rg(q0rg))
        .map(|q0rg| {
            let folder = project
                .runtime
                .library_item_folders
                .get(&q0s_format::v2::LibraryItemReference::Q0rg(q0rg.q0rg_id))
                .cloned();
            ReplaceQ0rgCandidate {
                id: q0rg.q0rg_id,
                name: q0rg.name.clone(),
                search_name: q0rg.name.to_lowercase(),
                search_folder: folder.as_deref().unwrap_or("").to_lowercase(),
                folder,
            }
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        (right.folder.as_deref() == source_folder)
            .cmp(&(left.folder.as_deref() == source_folder))
            .then_with(|| {
                left.folder
                    .as_deref()
                    .unwrap_or("")
                    .cmp(right.folder.as_deref().unwrap_or(""))
            })
            .then_with(|| left.search_name.cmp(&right.search_name))
            .then_with(|| left.id.cmp(&right.id))
    });
    candidates.into()
}

fn replacement_groups(
    candidates: &[ReplaceQ0rgCandidate],
    needle: &str,
) -> Arc<[ReplaceQ0rgGroup]> {
    let mut groups = Vec::<ReplaceQ0rgGroup>::new();
    for (index, candidate) in candidates.iter().enumerate() {
        if !needle.is_empty()
            && !candidate.search_name.contains(needle)
            && !candidate.search_folder.contains(needle)
        {
            continue;
        }
        if let Some(group) = groups
            .last_mut()
            .filter(|group| group.folder == candidate.folder)
        {
            group.items.push(index);
        } else {
            groups.push(ReplaceQ0rgGroup {
                folder: candidate.folder.clone(),
                items: vec![index],
            });
        }
    }
    groups.into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReplaceQ0rgTarget {
    layer_id: u16,
    placement_idx: usize,
    instance_id: u32,
    source_q0rg_id: u16,
    frame: u16,
}

#[derive(Debug, Clone)]
struct ReplaceQ0rgDialog {
    tab_id: Option<u64>,
    parent_q0rg_id: u16,
    targets: Vec<ReplaceQ0rgTarget>,
    /// `Some(id)` when every target references the same source symbol; `None`
    /// when replacing a mixed selection of different symbols.
    source_q0rg_id: Option<u16>,
    source_q0rg_name: String,
    source_folder: Option<String>,
    frame: u16,
    search: String,
    scroll_to_source: bool,
    candidate_revision: u64,
    candidates: Arc<[ReplaceQ0rgCandidate]>,
    filtered_search: String,
    groups: Arc<[ReplaceQ0rgGroup]>,
}

#[derive(Debug, Clone)]
pub(crate) struct LibraryFolderDraft {
    pub parent: Option<String>,
    pub rename_path: Option<String>,
    pub name: String,
}

struct ProjectWorkspace {
    state: ProjectState,
    session: Session,
    history: History,
    textures: TextureCache,
    q0enc: crate::q0enc::Q0EncState,
    pending_asset_delete: Option<(u16, usize)>,
    pending_q0rg_delete: Option<(u16, usize)>,
    pending_library_items_delete: Option<(Vec<LibraryItem>, usize)>,
    pending_layer_delete: Option<(u16, u16, usize, usize)>,
    pending_frame_truncate: Option<(u16, u16, usize, usize, usize, usize)>,
    media_import_job: Option<MediaImportJob>,
}

#[allow(dead_code)]
pub(crate) struct Q0langDocument {
    pub(crate) path: PathBuf,
    pub(crate) text: String,
    pub(crate) dirty: bool,
    pub(crate) search: String,
    pub(crate) replace: String,
    pub(crate) show_find: bool,
    pub(crate) show_replace: bool,
}

/// Said when a room layer this editor may only watch refuses a timeline edit.
const ROOM_READ_ONLY: &str = "you can only watch that layer in this room";

enum DocumentKind {
    Project {
        workspace: Option<Box<ProjectWorkspace>>,
    },
    Q0lang(Q0langDocument),
    /// The Plugin Studio; what it edits lives in `EditorApp::plugins`.
    PluginStudio,
}

struct DocumentTab {
    id: u64,
    kind: DocumentKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentKindSummary {
    Project,
    Q0lang,
    PluginStudio,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentTabSummary {
    pub id: u64,
    pub title: String,
    pub path: Option<PathBuf>,
    pub dirty: bool,
    pub active: bool,
    pub kind: DocumentKindSummary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LibrarySource {
    All,
    Project(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LibrarySelection {
    pub tab_id: u64,
    pub item: LibraryItem,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectLibrarySummary {
    pub tab_id: u64,
    pub label: String,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewProjectSpec {
    pub name: String,
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    pub frame_count: u16,
    /// The stage's colour.
    pub background: q0s_format::v2::Rgba,
}

fn unsaved_project_file_name(project_name: &str) -> String {
    let name = project_name.trim();
    let name = if name.is_empty() { "untitled" } else { name };
    if name.to_ascii_lowercase().ends_with(".q1s") {
        name.to_string()
    } else {
        format!("{name}.q1s")
    }
}

fn project_tab_title(project_name: &str, path: Option<&std::path::Path>) -> String {
    if let Some(file_stem) = path
        .and_then(std::path::Path::file_stem)
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
    {
        return file_stem.to_string();
    }

    unsaved_project_file_name(project_name)
}

fn project_library_title(project_name: &str, path: Option<&std::path::Path>) -> String {
    if let Some(file_name) = path
        .and_then(std::path::Path::file_name)
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
    {
        return file_name.to_string();
    }

    let name = project_name.trim();
    let name = if name.is_empty() { "untitled" } else { name };
    if name.to_ascii_lowercase().ends_with(".q1s") {
        name.to_string()
    } else {
        format!("{name}.q1s")
    }
}

pub(crate) fn unique_symbol_name(
    project: &ProjectV2,
    requested: &str,
    exclude_q0rg_id: Option<u16>,
) -> String {
    let base = requested.trim();
    let occupied = |candidate: &str| {
        project
            .q0rgs
            .iter()
            .any(|q0rg| Some(q0rg.q0rg_id) != exclude_q0rg_id && q0rg.name == candidate)
    };
    if !occupied(base) {
        return base.to_string();
    }

    let mut suffix = 2_u32;
    loop {
        let candidate = format!("{base} #{suffix}");
        if !occupied(&candidate) {
            return candidate;
        }
        suffix = suffix.saturating_add(1);
    }
}
impl Default for NewProjectSpec {
    fn default() -> Self {
        Self {
            name: "untitled".to_string(),
            width: crate::state::DEFAULT_STAGE_WIDTH,
            height: crate::state::DEFAULT_STAGE_HEIGHT,
            fps: 24,
            frame_count: 24,
            background: q0s_format::v2::Rgba {
                r: 255,
                g: 255,
                b: 255,
                a: 255,
            },
        }
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    NewProject,
    CreateProject(NewProjectSpec),
    ShowHome,
    ResumeProject,
    CycleDocumentTab(i8),
    SwitchDocumentTab(u64),
    MoveDocumentTab(u64, usize),
    CloseDocumentTab(u64),
    OpenProject,
    OpenProjectFromPath(PathBuf),
    ImportBitmap,
    ImportBitmapFromPath(PathBuf),
    ImportMedia,
    ImportMediaFromPath(PathBuf),
    SetOnlineChatSound {
        direct: bool,
        path: PathBuf,
    },
    SaveProject,
    SaveProjectAs,
    OpenQ0Enc,
    FastPreview(bool),
    ToggleQ0Enc,
    OpenQ0Fla,
    ToggleQ0Fla,
    ImportFlaProject,
    ConvertFlaToQ1s,
    ConvertFlaFromPath(PathBuf),
    LoadThemeFromPath(PathBuf),
    Exit,
    Undo,
    Redo,
    SelectTool(Tool),
    TogglePlay,
    ToggleTimeline,
    OpenFramePicker,
    /// Hide every panel but the stage (F9), and back.
    ToggleStageOnly,
    /// Borderless full screen (F11), and back.
    ToggleFullscreen,
    ToggleOutlineMode,
    /// Snapping on or off.
    ToggleSnap,
    FirstFrame,
    PreviousFrame,
    NextFrame,
    LastFrame,
    InsertFrame,
    InsertKeyframe,
    InsertBlankKeyframe,
    AddLayer,
    AddLayerFolder,
    AddLayerMask,
    RenameLayer(u16, u16, String),
    MoveLayer(u16, u16, i8),
    DropLayer(u16, u16, LayerDropTarget),
    DropLayers(u16, Vec<u16>, LayerDropTarget),
    MoveTimelineFrames(TimelineSelection, u16, u16),
    MoveRigTimelineKey(TimelineRigKeySelection, u16),
    MoveCameraFrames(CameraTimelineSelection, u16),
    IndentLayer(u16, u16),
    OutdentLayer(u16, u16),
    ToggleLayerFolder(u16, u16),
    ToggleLayerVisibility(u16, u16),
    ToggleLayerLock(u16, u16),
    ToggleLayerOutline(u16, u16),
    ToggleMaskArtworkVisibility(u16, u16),
    ToggleAllLayerLocks(u16),
    ToggleAllLayerVisibility(u16),
    ToggleAllLayerOutlines(u16),
    /// Alt-click on a layer's lock: lock every other layer, or unlock the
    /// ones that did.
    ToggleOtherLayerLocks(u16, u16),
    /// Outline every layer but this one, or put them back.
    ToggleOtherLayerOutlines(u16, u16),
    /// Alt-click on a layer's eye: hide every other layer, or show the
    /// ones that did.
    ToggleOtherLayerVisibility(u16, u16),
    /// Shift-click on the header lock: unlock every layer and folder.
    UnlockAllLayers(u16),
    /// Shift-click on the header eye: show every layer and folder.
    ShowAllLayers(u16),
    /// One row of a drag down the eye or lock column: symbol, layer, which
    /// switch, on, and whether it is the row the drag started on.
    PaintLayerFlag(u16, u16, crate::layer_flags::LayerFlag, bool, bool),
    DeleteLayer(u16, u16),
    /// Hang a layer from another of its timeline (or free it with None).
    SetLayerParent(u16, u16, Option<u16>),
    AddQ0rg,
    AddScene,
    SwitchScene(u16),
    RenameScene(u16, String),
    DeleteScene(u16),
    RenameLibraryItem(LibraryItem, String),
    DeleteLibraryItem(LibraryItem),
    DeleteLibraryItems(Vec<LibraryItem>),
    CreateLibraryFolder(String),
    RenameLibraryFolder(String, String),
    DeleteLibraryFolder(String),
    MoveLibraryItemToFolder(LibraryItem, Option<String>),
    SetQ0rgFrameCount(u16, u16),
    DeleteSelection,
    /// Select All, over what it was worked out to mean when asked for.
    SelectAll(crate::select_all::Scope),
    RemoveSelectedTimelineFrames,
    ConvertSelectionToQ0rg,
    GroupSelection,
    Q0rgifySelection,
    BreakApartSelection,
    /// Open the Trace Bitmap dialog for the selected bitmap.
    PromptTraceBitmap,
    /// Swap the selected bitmap for vector shapes traced from its pixels.
    TraceBitmap(crate::bitmap_trace::TraceSettings),
    ConvertStrokeToFill,
    /// Move the current layer's outlines to a new layer above it.
    StrokesToOwnLayer,
    PlaceQ0rgInstance(u16),
    PlaceLibraryItemAt(LibraryItem, q0s_format::v2::Vec2),
    PlaceLibraryItemOnTimeline(LibraryItem, u16, u16),
    PlaceLibraryDragAt(LibraryDragPayload, q0s_format::v2::Vec2),
    PlaceLibraryDragOnTimeline(LibraryDragPayload, u16, u16),
    /// Move or trim sound clip `clip_idx`: onto layer, from start frame to
    /// end frame (exclusive).
    EditAudioClip(usize, u16, u16, u16),
    EnterQ0rg(u16),
    EnterQ0rgInPlace {
        q0rg_id: u16,
        layer_id: u16,
        placement_idx: usize,
    },
    BreadcrumbJumpTo(usize),
    ExitQ0rg,
    ToggleCredits,
    ToggleSweeper,
    TogglePlugins,
    InstallPlugin,
    InstallPluginFromPath(PathBuf),
    PluginStudioPickPicture,
    PluginStudioPicture(PathBuf),
    ToggleSettings,
    ToggleProjectTree,
    TogglePhysics,
    ToggleParticles,
    ToggleLight,
    /// Show or hide the 3D window (camera and 3D lights).
    ToggleScene3d,
    /// Pick a 3D model file to add to the library and the stage.
    ImportModel,
    ImportModelFromPath(PathBuf),
    /// A new model, started from a cube, opened in the model editor.
    NewModel,
    /// Open library model `asset_id` in the model editor.
    EditModel(u16),
    /// Pick a picture for the model editor's current material.
    StudioPickTexture,
    StudioTextureFromPath(PathBuf),
    ZoomIn,
    ZoomOut,
    ZoomReset,
    CopySelection,
    CutSelection,
    Paste,
    PasteInPlace,
    DuplicateSelection,
    DuplicateSymbol(u16, u16, usize),
    /// Ask for a name and a folder, then make the symbol.
    PromptSymbol(crate::symbol_prompt::SymbolRequest),
    /// Copy an instance's symbol as a variant of it, put the copy in its
    /// place and start editing it there.
    MakeVariant(u16, u16, usize),
    /// Show the next (+1) or previous (-1) variant of its symbol in an
    /// instance.
    SwapVariant(u16, u16, usize, i8),
    AltDragDuplicateSelection(q0s_format::v2::Vec2),
    BringToFront,
    SendToBack,
    BringForward,
    SendBackward,
    SpreadBetweenLayers,
    SpreadBetweenKeyframes,
    FlipHorizontal,
    FlipVertical,
    RemoveFrame,
    ClearKeyframe,
    CreateMotionTween,
    /// Morph the drawn shapes of one keyframe into those of the next.
    CreateShapeTween,
    /// Open the q0lang script editor for the given q0rg, or for the
    /// currently-selected one when `None`.
    OpenQ0langEditor(Option<u16>),
    CloseQ0langEditor,
    OpenFrameScriptEditor(u16, u16, u16),
    DeleteFrameScript(u16, u16, u16),
    SetFrameLabel(u16, u16, Option<String>),
    AddProjectDependency(PathBuf, Option<u16>),
    RenameProjectDependency(u16, String),
    ReparentProjectDependency(u16, Option<u16>),
    RemoveProjectDependency(u16),
    RelinkProjectDependency(u16, PathBuf),
    EmbedProjectDependency(u16),
    OpenProjectDependency(u16),
}

/// Editor commands a plugin can run by name with `editor.action!`.
pub(crate) const PLUGIN_ACTIONS: &[&str] = &[
    "new-project",
    "show-home",
    "resume-project",
    "open-file-dialog",
    "import-bitmap-dialog",
    "import-media-dialog",
    "save-project",
    "save-project-as-dialog",
    "open-q0enc",
    "toggle-q0enc",
    "open-q0fla",
    "toggle-q0fla",
    "import-fla-dialog",
    "convert-fla-dialog",
    "exit",
    "undo",
    "redo",
    "toggle-play",
    "toggle-timeline",
    "toggle-outline-mode",
    "toggle-snap",
    "strokes-to-own-layer",
    "first-frame",
    "previous-frame",
    "next-frame",
    "last-frame",
    "insert-frame",
    "insert-keyframe",
    "insert-blank-keyframe",
    "add-layer",
    "add-layer-folder",
    "add-layer-mask",
    "add-q0rg",
    "add-scene",
    "delete-selection",
    "remove-selected-timeline-frames",
    "convert-selection-to-q0rg",
    "break-apart-selection",
    "convert-stroke-to-fill",
    "exit-q0rg",
    "toggle-credits",
    "toggle-sweeper",
    "toggle-settings",
    "toggle-project-tree",
    "toggle-physics",
    "toggle-particles",
    "toggle-light",
    "zoom-in",
    "zoom-out",
    "zoom-reset",
    "copy-selection",
    "cut-selection",
    "paste",
    "paste-in-place",
    "duplicate-selection",
    "bring-to-front",
    "send-to-back",
    "bring-forward",
    "send-backward",
    "spread-between-layers",
    "spread-between-keyframes",
    "flip-horizontal",
    "flip-vertical",
    "remove-frame",
    "clear-keyframe",
    "create-motion-tween",
    "create-shape-tween",
    "close-q0lang-editor",
    "toggle-plugins",
];

impl Action {
    /// The command `editor.action!` names, if it takes no values.
    pub(crate) fn from_plugin_name(name: &str) -> Option<Self> {
        Some(match name {
            "new-project" => Self::NewProject,
            "show-home" => Self::ShowHome,
            "resume-project" => Self::ResumeProject,
            "open-file-dialog" => Self::OpenProject,
            "import-bitmap-dialog" => Self::ImportBitmap,
            "import-media-dialog" => Self::ImportMedia,
            "save-project" => Self::SaveProject,
            "save-project-as-dialog" => Self::SaveProjectAs,
            "open-q0enc" => Self::OpenQ0Enc,
            "toggle-q0enc" => Self::ToggleQ0Enc,
            "open-q0fla" => Self::OpenQ0Fla,
            "toggle-q0fla" => Self::ToggleQ0Fla,
            "import-fla-dialog" => Self::ImportFlaProject,
            "convert-fla-dialog" => Self::ConvertFlaToQ1s,
            "exit" => Self::Exit,
            "undo" => Self::Undo,
            "redo" => Self::Redo,
            "toggle-play" => Self::TogglePlay,
            "toggle-timeline" => Self::ToggleTimeline,
            "toggle-stage-only" => Self::ToggleStageOnly,
            "toggle-fullscreen" => Self::ToggleFullscreen,
            "toggle-outline-mode" => Self::ToggleOutlineMode,
            "toggle-snap" => Self::ToggleSnap,
            "first-frame" => Self::FirstFrame,
            "previous-frame" => Self::PreviousFrame,
            "next-frame" => Self::NextFrame,
            "last-frame" => Self::LastFrame,
            "insert-frame" => Self::InsertFrame,
            "insert-keyframe" => Self::InsertKeyframe,
            "insert-blank-keyframe" => Self::InsertBlankKeyframe,
            "add-layer" => Self::AddLayer,
            "add-layer-folder" => Self::AddLayerFolder,
            "add-layer-mask" => Self::AddLayerMask,
            "add-q0rg" => Self::AddQ0rg,
            "add-scene" => Self::AddScene,
            "delete-selection" => Self::DeleteSelection,
            "remove-selected-timeline-frames" => Self::RemoveSelectedTimelineFrames,
            "convert-selection-to-q0rg" => Self::ConvertSelectionToQ0rg,
            "group-selection" => Self::GroupSelection,
            "q0rgify-selection" => Self::Q0rgifySelection,
            "break-apart-selection" => Self::BreakApartSelection,
            "prompt-trace-bitmap" => Self::PromptTraceBitmap,
            "trace-bitmap" => Self::TraceBitmap(Default::default()),
            "convert-stroke-to-fill" => Self::ConvertStrokeToFill,
            "strokes-to-own-layer" => Self::StrokesToOwnLayer,
            "exit-q0rg" => Self::ExitQ0rg,
            "toggle-credits" => Self::ToggleCredits,
            "toggle-sweeper" => Self::ToggleSweeper,
            "toggle-settings" => Self::ToggleSettings,
            "toggle-project-tree" => Self::ToggleProjectTree,
            "toggle-physics" => Self::TogglePhysics,
            "toggle-particles" => Self::ToggleParticles,
            "toggle-light" => Self::ToggleLight,
            "zoom-in" => Self::ZoomIn,
            "zoom-out" => Self::ZoomOut,
            "zoom-reset" => Self::ZoomReset,
            "copy-selection" => Self::CopySelection,
            "cut-selection" => Self::CutSelection,
            "paste" => Self::Paste,
            "paste-in-place" => Self::PasteInPlace,
            "duplicate-selection" => Self::DuplicateSelection,
            "bring-to-front" => Self::BringToFront,
            "send-to-back" => Self::SendToBack,
            "bring-forward" => Self::BringForward,
            "send-backward" => Self::SendBackward,
            "spread-between-layers" => Self::SpreadBetweenLayers,
            "spread-between-keyframes" => Self::SpreadBetweenKeyframes,
            "flip-horizontal" => Self::FlipHorizontal,
            "flip-vertical" => Self::FlipVertical,
            "remove-frame" => Self::RemoveFrame,
            "clear-keyframe" => Self::ClearKeyframe,
            "create-motion-tween" => Self::CreateMotionTween,
            "create-shape-tween" => Self::CreateShapeTween,
            "close-q0lang-editor" => Self::CloseQ0langEditor,
            "toggle-plugins" => Self::TogglePlugins,
            _ => return None,
        })
    }
}

impl Action {
    fn perf_label(&self) -> &'static str {
        match self {
            Self::NewProject => "new-project",
            Self::CreateProject(_) => "create-project",
            Self::ShowHome => "show-home",
            Self::ResumeProject => "resume-project",
            Self::CycleDocumentTab(_) => "cycle-document-tab",
            Self::SwitchDocumentTab(_) => "switch-document-tab",
            Self::MoveDocumentTab(..) => "move-document-tab",
            Self::CloseDocumentTab(_) => "close-document-tab",
            Self::OpenProject => "open-file-dialog",
            Self::OpenProjectFromPath(_) => "open-project-path",
            Self::ImportBitmap => "import-bitmap-dialog",
            Self::ImportBitmapFromPath(_) => "import-bitmap-path",
            Self::ImportMedia => "import-media-dialog",
            Self::ImportMediaFromPath(_) => "import-media-path",
            Self::SetOnlineChatSound { .. } => "set-online-chat-sound",
            Self::SaveProject => "save-project",
            Self::SaveProjectAs => "save-project-as-dialog",
            Self::OpenQ0Enc => "open-q0enc",
            Self::FastPreview(_) => "fast-preview",
            Self::ToggleQ0Enc => "toggle-q0enc",
            Self::OpenQ0Fla => "open-q0fla",
            Self::ToggleQ0Fla => "toggle-q0fla",
            Self::ImportFlaProject => "import-fla-dialog",
            Self::ConvertFlaToQ1s => "convert-fla-dialog",
            Self::ConvertFlaFromPath(_) => "convert-fla-path",
            Self::LoadThemeFromPath(_) => "load-theme-path",
            Self::Exit => "exit",
            Self::Undo => "undo",
            Self::Redo => "redo",
            Self::SelectTool(_) => "select-tool",
            Self::TogglePlay => "toggle-play",
            Self::ToggleTimeline => "toggle-timeline",
            Self::OpenFramePicker => "open-frame-picker",
            Self::ToggleStageOnly => "toggle-stage-only",
            Self::ToggleFullscreen => "toggle-fullscreen",
            Self::ToggleOutlineMode => "toggle-outline-mode",
            Self::ToggleSnap => "toggle-snap",
            Self::StrokesToOwnLayer => "strokes-to-own-layer",
            Self::FirstFrame => "first-frame",
            Self::PreviousFrame => "previous-frame",
            Self::NextFrame => "next-frame",
            Self::LastFrame => "last-frame",
            Self::InsertFrame => "insert-frame",
            Self::InsertKeyframe => "insert-keyframe",
            Self::InsertBlankKeyframe => "insert-blank-keyframe",
            Self::AddLayer => "add-layer",
            Self::AddLayerFolder => "add-layer-folder",
            Self::AddLayerMask => "add-layer-mask",
            Self::RenameLayer(..) => "rename-layer",
            Self::MoveLayer(..) => "move-layer",
            Self::DropLayer(..) => "drop-layer",
            Self::DropLayers(..) => "drop-layers",
            Self::MoveTimelineFrames(..) => "move-timeline-frames",
            Self::MoveRigTimelineKey(..) => "move-rig-timeline-key",
            Self::MoveCameraFrames(..) => "move-camera-frames",
            Self::IndentLayer(..) => "indent-layer",
            Self::OutdentLayer(..) => "outdent-layer",
            Self::ToggleLayerFolder(..) => "toggle-layer-folder",
            Self::ToggleLayerVisibility(..) => "toggle-layer-visibility",
            Self::ToggleLayerLock(..) => "toggle-layer-lock",
            Self::ToggleLayerOutline(..) => "toggle-layer-outline",
            Self::ToggleMaskArtworkVisibility(..) => "toggle-mask-artwork-visibility",
            Self::ToggleAllLayerLocks(_) => "toggle-all-layer-locks",
            Self::ToggleAllLayerVisibility(_) => "toggle-all-layer-visibility",
            Self::ToggleAllLayerOutlines(_) => "toggle-all-layer-outlines",
            Self::ToggleOtherLayerLocks(..) => "toggle-other-layer-locks",
            Self::ToggleOtherLayerOutlines(..) => "toggle-other-layer-outlines",
            Self::ToggleOtherLayerVisibility(..) => "toggle-other-layer-visibility",
            Self::UnlockAllLayers(_) => "unlock-all-layers",
            Self::ShowAllLayers(_) => "show-all-layers",
            Self::PaintLayerFlag(..) => "paint-layer-flag",
            Self::DeleteLayer(..) => "delete-layer",
            Self::AddQ0rg => "add-q0rg",
            Self::AddScene => "add-scene",
            Self::SwitchScene(_) => "switch-scene",
            Self::RenameScene(..) => "rename-scene",
            Self::DeleteScene(_) => "delete-scene",
            Self::RenameLibraryItem(..) => "rename-library-item",
            Self::DeleteLibraryItem(_) => "delete-library-item",
            Self::DeleteLibraryItems(_) => "delete-library-items",
            Self::CreateLibraryFolder(_) => "create-library-folder",
            Self::RenameLibraryFolder(..) => "rename-library-folder",
            Self::DeleteLibraryFolder(_) => "delete-library-folder",
            Self::MoveLibraryItemToFolder(..) => "move-library-item-to-folder",
            Self::SetQ0rgFrameCount(..) => "set-q0rg-frame-count",
            Self::DeleteSelection => "delete-selection",
            Self::SelectAll(_) => "select-all",
            Self::RemoveSelectedTimelineFrames => "remove-selected-timeline-frames",
            Self::ConvertSelectionToQ0rg => "convert-selection-to-q0rg",
            Self::GroupSelection => "group-selection",
            Self::Q0rgifySelection => "q0rgify-selection",
            Self::BreakApartSelection => "break-apart-selection",
            Self::PromptTraceBitmap => "prompt-trace-bitmap",
            Self::TraceBitmap(_) => "trace-bitmap",
            Self::ConvertStrokeToFill => "convert-stroke-to-fill",
            Self::PlaceQ0rgInstance(_) => "place-q0rg-instance",
            Self::PlaceLibraryItemAt(..) => "place-library-item-at",
            Self::PlaceLibraryItemOnTimeline(..) => "place-library-item-on-timeline",
            Self::PlaceLibraryDragAt(..) => "place-library-drag-at",
            Self::PlaceLibraryDragOnTimeline(..) => "place-library-drag-on-timeline",
            Self::EditAudioClip(..) => "edit-audio-clip",
            Self::EnterQ0rg(_) => "enter-q0rg",
            Self::EnterQ0rgInPlace { .. } => "enter-q0rg-in-place",
            Self::BreadcrumbJumpTo(_) => "breadcrumb-jump-to",
            Self::ExitQ0rg => "exit-q0rg",
            Self::ToggleCredits => "toggle-credits",
            Self::ToggleSweeper => "toggle-sweeper",
            Self::TogglePlugins => "toggle-plugins",
            Self::InstallPlugin => "install-plugin",
            Self::InstallPluginFromPath(_) => "install-plugin-from-path",
            Self::PluginStudioPickPicture => "plugin-studio-pick-picture",
            Self::PluginStudioPicture(_) => "plugin-studio-picture",
            Self::ToggleSettings => "toggle-settings",
            Self::ToggleProjectTree => "toggle-project-tree",
            Self::TogglePhysics => "toggle-physics",
            Self::ToggleParticles => "toggle-particles",
            Self::ToggleLight => "toggle-light",
            Self::ToggleScene3d => "toggle-scene-3d",
            Self::ImportModel => "import-model",
            Self::ImportModelFromPath(_) => "import-model-from-path",
            Self::NewModel => "new-model",
            Self::EditModel(_) => "edit-model",
            Self::StudioPickTexture => "studio-pick-texture",
            Self::StudioTextureFromPath(_) => "studio-texture-from-path",
            Self::ZoomIn => "zoom-in",
            Self::ZoomOut => "zoom-out",
            Self::ZoomReset => "zoom-reset",
            Self::CopySelection => "copy-selection",
            Self::CutSelection => "cut-selection",
            Self::Paste => "paste",
            Self::PasteInPlace => "paste-in-place",
            Self::DuplicateSelection => "duplicate-selection",
            Self::DuplicateSymbol(..) => "duplicate-symbol",
            Self::PromptSymbol(_) => "prompt-symbol",
            Self::SetLayerParent(..) => "set-layer-parent",
            Self::MakeVariant(..) => "make-variant",
            Self::SwapVariant(..) => "swap-variant",
            Self::AltDragDuplicateSelection(_) => "alt-drag-duplicate-selection",
            Self::BringToFront => "bring-to-front",
            Self::SendToBack => "send-to-back",
            Self::BringForward => "bring-forward",
            Self::SendBackward => "send-backward",
            Self::SpreadBetweenLayers => "spread-between-layers",
            Self::SpreadBetweenKeyframes => "spread-between-keyframes",
            Self::FlipHorizontal => "flip-horizontal",
            Self::FlipVertical => "flip-vertical",
            Self::RemoveFrame => "remove-frame",
            Self::ClearKeyframe => "clear-keyframe",
            Self::CreateMotionTween => "create-motion-tween",
            Self::CreateShapeTween => "create-shape-tween",
            Self::OpenQ0langEditor(_) => "open-q0lang-editor",
            Self::CloseQ0langEditor => "close-q0lang-editor",
            Self::OpenFrameScriptEditor(..) => "open-frame-script-editor",
            Self::DeleteFrameScript(..) => "delete-frame-script",
            Self::SetFrameLabel(..) => "set-frame-label",
            Self::AddProjectDependency(..) => "add-project-dependency",
            Self::RenameProjectDependency(..) => "rename-project-dependency",
            Self::ReparentProjectDependency(..) => "reparent-project-dependency",
            Self::RemoveProjectDependency(_) => "remove-project-dependency",
            Self::RelinkProjectDependency(..) => "relink-project-dependency",
            Self::EmbedProjectDependency(_) => "embed-project-dependency",
            Self::OpenProjectDependency(_) => "open-project-dependency",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerDropTarget {
    Before {
        layer_id: u16,
        parent_folder_id: Option<u16>,
    },
    After {
        layer_id: u16,
        parent_folder_id: Option<u16>,
    },
    IntoFolder(u16),
    IntoMask(u16),
    OutOfMask,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LayerTreeNode {
    layer_id: u16,
    children: Vec<LayerTreeNode>,
}

fn build_layer_tree(project: &ProjectV2, q0rg_id: u16, layers: &[Layer]) -> Vec<LayerTreeNode> {
    fn build_node(
        project: &ProjectV2,
        q0rg_id: u16,
        layers: &[Layer],
        layer_id: u16,
    ) -> LayerTreeNode {
        let children = if project.layer_is_folder(q0rg_id, layer_id) {
            layers
                .iter()
                .rev()
                .filter(|layer| {
                    project.layer_parent_folder(q0rg_id, layer.layer_id) == Some(layer_id)
                })
                .map(|layer| build_node(project, q0rg_id, layers, layer.layer_id))
                .collect()
        } else {
            Vec::new()
        };
        LayerTreeNode { layer_id, children }
    }

    layers
        .iter()
        .rev()
        .filter(|layer| {
            project
                .layer_parent_folder(q0rg_id, layer.layer_id)
                .is_none()
        })
        .map(|layer| build_node(project, q0rg_id, layers, layer.layer_id))
        .collect()
}

fn take_layer_tree_node(nodes: &mut Vec<LayerTreeNode>, layer_id: u16) -> Option<LayerTreeNode> {
    if let Some(index) = nodes.iter().position(|node| node.layer_id == layer_id) {
        return Some(nodes.remove(index));
    }
    for node in nodes {
        if let Some(found) = take_layer_tree_node(&mut node.children, layer_id) {
            return Some(found);
        }
    }
    None
}

fn layer_tree_contains(node: &LayerTreeNode, layer_id: u16) -> bool {
    node.layer_id == layer_id
        || node
            .children
            .iter()
            .any(|child| layer_tree_contains(child, layer_id))
}

fn layer_tree_children_mut(
    nodes: &mut Vec<LayerTreeNode>,
    parent_folder_id: Option<u16>,
) -> Option<&mut Vec<LayerTreeNode>> {
    let Some(parent_id) = parent_folder_id else {
        return Some(nodes);
    };
    for node in nodes {
        if node.layer_id == parent_id {
            return Some(&mut node.children);
        }
        if let Some(children) = layer_tree_children_mut(&mut node.children, Some(parent_id)) {
            return Some(children);
        }
    }
    None
}

fn layer_child_at_parent(
    project: &ProjectV2,
    q0rg_id: u16,
    mut layer_id: u16,
    requested_parent: Option<u16>,
) -> Option<u16> {
    let mut visited = std::collections::HashSet::new();
    loop {
        if !visited.insert(layer_id) {
            return None;
        }
        let parent = project.layer_parent_folder(q0rg_id, layer_id);
        if parent == requested_parent {
            return Some(layer_id);
        }
        let parent_id = parent?;
        layer_id = parent_id;
    }
}

fn move_layer_tree_sibling(nodes: &mut [LayerTreeNode], layer_id: u16, direction: i8) -> bool {
    if let Some(index) = nodes.iter().position(|node| node.layer_id == layer_id) {
        let target = if direction < 0 {
            index.checked_sub(1)
        } else {
            (index + 1 < nodes.len()).then_some(index + 1)
        };
        if let Some(target) = target {
            nodes.swap(index, target);
            return true;
        }
        return false;
    }
    nodes
        .iter_mut()
        .any(|node| move_layer_tree_sibling(&mut node.children, layer_id, direction))
}

fn layer_tree_depth_within_limit(nodes: &[LayerTreeNode], depth: usize) -> bool {
    if nodes.is_empty() {
        return true;
    }
    if depth > q0s_format::v2::MAX_LAYER_FOLDER_NESTING_DEPTH {
        return false;
    }
    nodes
        .iter()
        .all(|node| layer_tree_depth_within_limit(&node.children, depth + 1))
}

fn flatten_layer_tree_model_order(
    nodes: &[LayerTreeNode],
    parent_folder_id: Option<u16>,
    model_ids: &mut Vec<u16>,
    parent_by_child: &mut std::collections::HashMap<u16, u16>,
) {
    for node in nodes.iter().rev() {
        flatten_layer_tree_model_order(
            &node.children,
            Some(node.layer_id),
            model_ids,
            parent_by_child,
        );
        if let Some(parent_id) = parent_folder_id {
            parent_by_child.insert(node.layer_id, parent_id);
        }
        model_ids.push(node.layer_id);
    }
}

impl Default for EditorApp {
    fn default() -> Self {
        let project = default_project();
        let mut session = Session::for_project(&project);
        let settings = crate::settings::Settings::load();
        let workspace_layout = crate::workspace::WorkspaceLayout::from_settings(&settings);
        let mut q0enc = crate::q0enc::Q0EncState::default();
        q0enc.apply_persisted_preferences(
            settings.last_export_directory.clone(),
            settings.png_sequence_create_subfolder,
        );
        // Mirror persisted drawing defaults into the in-memory session.
        session.brush_cap = settings.brush_cap.into();
        session.brush_join = settings.brush_join.into();
        session.brush = settings.brush.to_runtime();
        session.eraser = settings.eraser.to_runtime();
        session.brush_mode = settings.brush_mode.into();
        session.advanced_brush = settings.advanced_brush.to_runtime();
        Self {
            state: ProjectState {
                project,
                file_path: None,
                dirty: false,
                revision: 0,
                render_revision: 0,
                library_revision: 0,
                raw_graphics_revision: 0,
                uses_3d_cache: std::cell::Cell::new(None),
            },
            session,
            history: History::new(),
            online: crate::online::Online::default(),
            discord: crate::discord::Presence::default(),
            textures: TextureCache::default(),
            animation_preview_textures: TextureCache::default(),
            fast_preview: crate::fast_preview::FastPreview::default(),
            autosave: crate::autosave::Autosave::default(),
            shape_tween_continuation: None,
            shape_tweens_checked: None,
            animation_preview_revision: None,
            settings,
            q0enc,
            q0fla_open: false,
            model_studio: None,
            perf: crate::perf::PerfLog::default(),
            release_feed: crate::release_feed::ReleaseFeedState::default(),
            theme_applied: false,
            q0lang_font_installed: false,
            applied_ui_font: None,
            last_window_title: None,
            pending: Vec::new(),
            unsaved_action: None,
            pending_asset_delete: None,
            pending_q0rg_delete: None,
            pending_library_items_delete: None,
            pending_layer_delete: None,
            pending_frame_truncate: None,
            pending_q0rg_replacement: None,
            pending_video_import: None,
            media_import_job: None,
            fla_import_job: None,
            pending_clipboard_bitmap: None,
            editor_clipboard: None,
            native_paste_key_down: false,
            cursor: Default::default(),
            audio_playback: None,
            external_open_inbox: None,
            video_buffers: 0,
            soft_keyboard: None,
            touch: crate::touch::TouchLayout::default(),
            text_field_focused: false,
            show_project_tree: false,
            sweeper: crate::sweeper::Sweeper::default(),
            plugins: crate::plugins::Plugins::default(),
            library_source: None,
            library_selection: None,
            library_multi_selection: Vec::new(),
            library_selection_anchor: None,
            library_search: String::new(),
            library_sort_ascending: true,
            library_sort_by_uses: false,
            library_folder_filter: String::new(),
            library_collapsed_folders: Default::default(),
            library_open_graphics: Default::default(),
            library_folder_draft: None,
            library_cache: crate::panels::library::LibraryCache::default(),
            document_tabs: Vec::new(),
            active_document_tab: None,
            last_document_tab: None,
            next_document_tab_id: 1,
            show_home: true,
            project_active: false,
            workspace_layout,
            new_project_dialog: None,
            close_requested: false,
            stage_only: false,
            stage_only_since: None,
        }
    }
}

/// Compute `(net_plain_graphics_delta, touches_named_or_filed)` when transitioning
/// from the pre-undo/redo state recorded in `before_patch` to the restored `after`.
fn raw_graphics_delta_from_patch(
    before_patch: &crate::state::LayerPatch,
    after: &ProjectV2,
) -> (isize, bool) {
    let mut delta: isize = 0;
    let mut touches_named_or_filed = false;
    for saved in &before_patch.assets {
        let id = saved.asset_id;
        let before_named_or_filed =
            saved.folder.is_some() || !crate::graphics::plain_name(saved.name.as_deref());
        let after_folder = after
            .runtime
            .library_item_folders
            .get(&q0s_format::v2::LibraryItemReference::Asset(id));
        let after_name = after.asset_names.get(&id).map(String::as_str);
        let after_named_or_filed =
            after_folder.is_some() || !crate::graphics::plain_name(after_name);
        if before_named_or_filed || after_named_or_filed {
            touches_named_or_filed = true;
            continue;
        }
        let before_plain_vector = matches!(saved.asset, Some(Asset::Vector(_)));
        let after_plain_vector = after
            .assets
            .iter()
            .rev()
            .find(|asset| asset.id() == id)
            .is_some_and(|asset| matches!(asset, Asset::Vector(_)));
        if after_plain_vector && !before_plain_vector {
            delta += 1;
        } else if before_plain_vector && !after_plain_vector {
            delta -= 1;
        }
    }
    (delta, touches_named_or_filed)
}

impl EditorApp {
    /// Open a room in a separate document, preserving every local unsaved tab.
    pub(crate) fn open_online_project(&mut self, project: ProjectV2) -> Option<u64> {
        let workspace = self.workspace_for_project(project, None);
        if !self.activate_new_workspace(workspace) {
            return None;
        }
        self.state.mark_dirty();
        self.active_project_tab_id()
    }

    /// Open an explicitly requested unshared copy as an ordinary dirty tab.
    /// Background rejections are kept by the online recovery controller.
    pub(crate) fn preserve_online_draft(
        &mut self,
        previous: Option<u64>,
        project: ProjectV2,
    ) -> u64 {
        let mut workspace = self.workspace_for_project(project, None);
        workspace.state.mark_dirty();
        if let Some(id) = previous {
            if let Some(tab) = self.document_tabs.iter_mut().find(|tab| tab.id == id) {
                if self.active_document_tab != Some(id) {
                    tab.kind = DocumentKind::Project {
                        workspace: Some(Box::new(workspace)),
                    };
                    return id;
                }
            }
        }
        let id = self.next_document_tab_id;
        self.next_document_tab_id = self.next_document_tab_id.saturating_add(1);
        self.document_tabs.push(DocumentTab {
            id,
            kind: DocumentKind::Project {
                workspace: Some(Box::new(workspace)),
            },
        });
        id
    }

    pub(crate) fn open_preserved_online_draft(&mut self, id: u64) -> bool {
        self.switch_to_document_tab(id)
    }

    pub(crate) fn has_clipboard(&self) -> bool {
        self.editor_clipboard
            .as_ref()
            .is_some_and(|clipboard| !clipboard.payload.is_empty())
            || self
                .session
                .clipboard
                .as_ref()
                .is_some_and(|payload| !payload.is_empty())
    }

    fn store_editor_clipboard(&mut self, payload: ClipboardPayload) -> Option<String> {
        let placement_depths = if payload.timeline.is_none() && !payload.placements.is_empty() {
            let references = crate::selection_edit::selected_object_refs(
                &self.state.project,
                &self.session.selection,
            );
            let same_layer = references.first().is_some_and(|first| {
                references.iter().all(|reference| {
                    reference.q0rg_id == first.q0rg_id && reference.layer_id == first.layer_id
                })
            });
            if same_layer && references.len() == payload.placements.len() {
                let active = self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == references[0].q0rg_id)
                    .and_then(|q0rg| {
                        q0rg.layers
                            .iter()
                            .find(|layer| layer.layer_id == references[0].layer_id)
                    })
                    .map(|layer| {
                        q0s_format::raster::active_placement_states_at(
                            layer,
                            self.session.current_frame,
                        )
                    });
                active
                    .and_then(|active| {
                        references
                            .iter()
                            .map(|reference| {
                                active
                                    .iter()
                                    .position(|state| state.index == reference.placement_idx)
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        let (source_project, source_project_error) =
            if payload.timeline.is_none() && !payload.placements.is_empty() {
                let roots = payload
                    .placements
                    .iter()
                    .map(|placement| match placement.target {
                        Target::Asset(id) => LibraryItem::Asset(id),
                        Target::Q0rg(id) => LibraryItem::Q0rg(id),
                    })
                    .collect::<Vec<_>>();
                match crate::library_transfer::snapshot_library_items(&self.state.project, &roots) {
                    Ok(project) => (Some(Arc::new(project)), None),
                    Err(error) => (None, Some(error)),
                }
            } else {
                (None, None)
            };

        self.session.clipboard = Some(payload.clone());
        self.editor_clipboard = Some(EditorClipboard {
            payload,
            source_document_tab: self.active_document_tab,
            source_project,
            source_project_error: source_project_error.clone(),
            placement_depths,
        });
        source_project_error
    }

    fn current_editor_clipboard(&self) -> Option<EditorClipboard> {
        self.editor_clipboard.clone().or_else(|| {
            self.session
                .clipboard
                .clone()
                .map(|payload| EditorClipboard {
                    payload,
                    source_document_tab: self.active_document_tab,
                    source_project: None,
                    source_project_error: None,
                    placement_depths: Vec::new(),
                })
        })
    }

    pub fn copy_performance_snapshot(&mut self, ctx: &Context) {
        let report = self.perf.snapshot_text(&self.session.selection);
        let frames = report
            .lines()
            .find_map(|line| line.strip_prefix("captured_frames="))
            .unwrap_or("0")
            .to_owned();
        ctx.output_mut(|output| output.copied_text = report);
        self.session.status = format!("performance log copied ({frames} frames)");
    }

    pub fn queue(&mut self, action: Action) {
        self.pending.push(action);
    }

    pub fn set_external_open_inbox(&mut self, inbox: crate::single_instance::ExternalOpenInbox) {
        self.external_open_inbox = Some(inbox);
    }

    pub fn set_soft_keyboard(&mut self, keyboard: Box<dyn crate::platform::SoftKeyboard>) {
        self.soft_keyboard = Some(keyboard);
    }

    /// Pastes, duplicates, imports and undo can bring a fresh buffer of a
    /// video that is already in the project. Every buffer is decoded and
    /// cached on its own, so each copy of a clip used to cost a full decode
    /// per frame, and memory, until saving and reloading merged them. They
    /// are merged as soon as they appear instead.
    fn share_video_buffers(&mut self) {
        let buffers = |project: &ProjectV2| {
            project
                .assets
                .iter()
                .filter_map(|asset| match asset {
                    Asset::Q0v(video) => Some(std::sync::Arc::as_ptr(&video.bytes) as usize),
                    _ => None,
                })
                .collect::<std::collections::HashSet<_>>()
                .len()
        };
        let before = buffers(&self.state.project);
        if before > self.video_buffers
            && q0s_format::v2::share_identical_media(&mut self.state.project) > 0
        {
            self.textures.forget_unused_videos(&self.state.project);
        }
        self.video_buffers = buffers(&self.state.project);
    }

    /// Files the platform picked or received, its messages and Back.
    fn poll_platform(&mut self, ctx: &Context) {
        // Links asked for last frame.
        crate::platform::open_links(ctx);
        for event in crate::platform::take_events(ctx) {
            match event {
                crate::platform::PlatformEvent::Run(action) => self.queue(action),
                crate::platform::PlatformEvent::Status(message) => self.session.status = message,
                crate::platform::PlatformEvent::Back => crate::touch::back(self, ctx),
            }
        }
    }

    fn poll_external_open_requests(&mut self, ctx: &Context) {
        let Some(inbox) = self.external_open_inbox.clone() else {
            return;
        };
        inbox.attach_context(ctx);
        let requests = inbox.drain();
        if requests.is_empty() {
            return;
        }

        // A file association launch should feel like opening another tab in
        // the already-running editor, including when that window is minimized.
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        for request in requests {
            if let Some(path) = request.path {
                self.handle(ctx, Action::OpenProjectFromPath(path));
            }
        }
    }

    pub fn home_visible(&self) -> bool {
        self.show_home
    }

    pub fn has_active_project(&self) -> bool {
        self.project_active
    }

    pub fn project_tree_open(&self) -> bool {
        self.show_project_tree
    }

    pub fn has_active_document(&self) -> bool {
        !self.show_home && self.active_document_tab.is_some()
    }

    pub fn active_document_is_q0lang(&self) -> bool {
        let Some(active_id) = self.active_document_tab else {
            return false;
        };
        self.document_tabs
            .iter()
            .any(|tab| tab.id == active_id && matches!(tab.kind, DocumentKind::Q0lang(_)))
    }

    pub(crate) fn active_document_is_plugin_studio(&self) -> bool {
        let Some(active_id) = self.active_document_tab else {
            return false;
        };
        !self.show_home
            && self
                .document_tabs
                .iter()
                .any(|tab| tab.id == active_id && matches!(tab.kind, DocumentKind::PluginStudio))
    }

    /// A mask layer previews its masking while it is locked, as in Animate:
    /// locking it cuts what it masks, unlocking shows its shape to draw on.
    /// True when `layer_id` is a mask.
    pub(crate) fn follow_mask_lock(&mut self, q0rg_id: u16, layer_id: u16, locked: bool) -> bool {
        if self.state.project.layer_metadata(q0rg_id, layer_id).kind != LayerKind::Mask {
            return false;
        }
        self.set_mask_preview(q0rg_id, layer_id, locked);
        true
    }

    /// Turns a mask layer's clipping preview on or off. It is saved with the
    /// project, as the layer's lock is.
    pub(crate) fn set_mask_preview(&mut self, q0rg_id: u16, layer_id: u16, on: bool) {
        let mut metadata = self.state.project.layer_metadata(q0rg_id, layer_id);
        if metadata.kind != LayerKind::Mask || metadata.mask_preview == on {
            return;
        }
        metadata.mask_preview = on;
        self.state
            .project
            .layer_metadata
            .insert(LayerKey::new(q0rg_id, layer_id), metadata);
        self.state.mark_dirty();
    }

    /// Shows the Plugin Studio's tab, opening it the first time.
    pub(crate) fn open_plugin_studio_tab(&mut self) {
        if let Some(tab_id) = self
            .document_tabs
            .iter()
            .find(|tab| matches!(tab.kind, DocumentKind::PluginStudio))
            .map(|tab| tab.id)
        {
            self.switch_to_document_tab(tab_id);
            return;
        }
        if self.active_workspace_busy() {
            self.session.status =
                "finish or cancel the active import/export before opening the plugin studio"
                    .to_string();
            return;
        }
        self.stop_audio_playback();
        self.deactivate_active_document();
        let tab_id = self.next_document_tab_id;
        self.next_document_tab_id = self.next_document_tab_id.saturating_add(1);
        self.document_tabs.push(DocumentTab {
            id: tab_id,
            kind: DocumentKind::PluginStudio,
        });
        self.active_document_tab = Some(tab_id);
        self.last_document_tab = Some(tab_id);
        self.project_active = false;
        self.show_home = false;
        self.session.playing = false;
        self.session.status = "plugin studio".to_string();
    }

    pub fn has_open_projects(&self) -> bool {
        self.document_tabs
            .iter()
            .any(|tab| matches!(tab.kind, DocumentKind::Project { .. }))
    }

    pub fn document_tab_summaries(&self) -> Vec<DocumentTabSummary> {
        self.document_tabs
            .iter()
            .filter_map(|tab| {
                let active = self.active_document_tab == Some(tab.id);
                match &tab.kind {
                    DocumentKind::Project { workspace } => {
                        let (title, path, dirty) = if active && self.project_active {
                            (
                                project_tab_title(
                                    &self.state.project.meta.name,
                                    self.state.file_path.as_deref(),
                                ),
                                self.state.file_path.clone(),
                                self.state.dirty,
                            )
                        } else {
                            let workspace = workspace.as_ref()?;
                            (
                                project_tab_title(
                                    &workspace.state.project.meta.name,
                                    workspace.state.file_path.as_deref(),
                                ),
                                workspace.state.file_path.clone(),
                                workspace.state.dirty,
                            )
                        };
                        Some(DocumentTabSummary {
                            id: tab.id,
                            title,
                            path,
                            dirty,
                            active,
                            kind: DocumentKindSummary::Project,
                        })
                    }
                    DocumentKind::Q0lang(document) => Some(DocumentTabSummary {
                        id: tab.id,
                        title: document
                            .path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or("script.q0l")
                            .to_string(),
                        path: Some(document.path.clone()),
                        dirty: document.dirty,
                        active,
                        kind: DocumentKindSummary::Q0lang,
                    }),
                    DocumentKind::PluginStudio => Some(DocumentTabSummary {
                        id: tab.id,
                        title: self.plugins.studio.tab_title(),
                        path: None,
                        dirty: self.plugins.studio.dirty(),
                        active,
                        kind: DocumentKindSummary::PluginStudio,
                    }),
                }
            })
            .collect()
    }

    pub(crate) fn project_library_summaries(&self) -> Vec<ProjectLibrarySummary> {
        self.document_tabs
            .iter()
            .filter_map(|tab| {
                let active = self.active_document_tab == Some(tab.id) && self.project_active;
                let DocumentKind::Project { workspace } = &tab.kind else {
                    return None;
                };
                let (project_name, path) = if active {
                    (
                        self.state.project.meta.name.as_str(),
                        self.state.file_path.as_deref(),
                    )
                } else {
                    let workspace = workspace.as_ref()?;
                    (
                        workspace.state.project.meta.name.as_str(),
                        workspace.state.file_path.as_deref(),
                    )
                };
                Some(ProjectLibrarySummary {
                    tab_id: tab.id,
                    label: project_library_title(project_name, path),
                    active,
                })
            })
            .collect()
    }

    pub(crate) fn active_project_tab_id(&self) -> Option<u64> {
        if self.project_active {
            self.active_document_tab
        } else {
            None
        }
    }

    pub(crate) fn project_for_document_tab(&self, tab_id: u64) -> Option<&ProjectV2> {
        if self.active_document_tab == Some(tab_id) && self.project_active {
            return Some(&self.state.project);
        }
        let tab = self.document_tabs.iter().find(|tab| tab.id == tab_id)?;
        match &tab.kind {
            DocumentKind::Project { workspace } => {
                workspace.as_ref().map(|workspace| &workspace.state.project)
            }
            DocumentKind::Q0lang(_) | DocumentKind::PluginStudio => None,
        }
    }

    pub(crate) fn project_library_revision_for_tab(&self, tab_id: u64) -> Option<u64> {
        if self.active_document_tab == Some(tab_id) && self.project_active {
            return Some(self.state.library_revision());
        }
        let tab = self.document_tabs.iter().find(|tab| tab.id == tab_id)?;
        match &tab.kind {
            DocumentKind::Project { workspace } => workspace
                .as_ref()
                .map(|workspace| workspace.state.library_revision()),
            DocumentKind::Q0lang(_) | DocumentKind::PluginStudio => None,
        }
    }

    pub(crate) fn project_raw_graphics_revision_for_tab(&self, tab_id: u64) -> Option<u64> {
        if self.active_document_tab == Some(tab_id) && self.project_active {
            return Some(self.state.raw_graphics_revision());
        }
        let tab = self.document_tabs.iter().find(|tab| tab.id == tab_id)?;
        match &tab.kind {
            DocumentKind::Project { workspace } => workspace
                .as_ref()
                .map(|workspace| workspace.state.raw_graphics_revision()),
            DocumentKind::Q0lang(_) | DocumentKind::PluginStudio => None,
        }
    }

    pub(crate) fn project_render_revision_for_tab(&self, tab_id: u64) -> Option<u64> {
        if self.active_document_tab == Some(tab_id) && self.project_active {
            return Some(self.state.render_revision());
        }
        let tab = self.document_tabs.iter().find(|tab| tab.id == tab_id)?;
        match &tab.kind {
            DocumentKind::Project { workspace } => workspace
                .as_ref()
                .map(|workspace| workspace.state.render_revision()),
            DocumentKind::Q0lang(_) | DocumentKind::PluginStudio => None,
        }
    }

    pub(crate) fn project_library_preview_frame(&self, tab_id: u64, q0rg_id: u16) -> u16 {
        if self.active_document_tab == Some(tab_id) && self.project_active {
            return if self.session.current_q0rg_id == q0rg_id {
                self.session.current_frame
            } else {
                0
            };
        }
        self.document_tabs
            .iter()
            .find(|tab| tab.id == tab_id)
            .and_then(|tab| match &tab.kind {
                DocumentKind::Project { workspace } => workspace.as_ref(),
                DocumentKind::Q0lang(_) | DocumentKind::PluginStudio => None,
            })
            .map(|workspace| {
                if workspace.session.current_q0rg_id == q0rg_id {
                    workspace.session.current_frame
                } else {
                    0
                }
            })
            .unwrap_or(0)
    }

    pub(crate) fn mark_raw_drawing_changed(
        &mut self,
        q0rg_id: u16,
        layer_id: u16,
        changed_assets: &std::collections::HashSet<u16>,
        removed_any_asset: bool,
        net_plain_graphics_delta: isize,
        touches_named_or_filed_asset: bool,
    ) {
        let tab_id = self.active_project_tab_id().unwrap_or(0);
        let old_revision = (tab_id, self.state.render_revision());
        if touches_named_or_filed_asset
            || !self
                .library_cache
                .adjust_collapsed_graphics_count(tab_id, net_plain_graphics_delta)
        {
            self.state.mark_dirty();
        } else {
            self.state.mark_raw_graphics_dirty();
        }
        let new_revision = (tab_id, self.state.render_revision());
        self.library_cache.invalidate_preview_bounds_for_q0rgs(
            &self.state.project,
            tab_id,
            &[q0rg_id],
        );
        self.textures.raw_drawing_changed(
            &self.state.project,
            q0rg_id,
            layer_id,
            changed_assets,
            removed_any_asset,
            old_revision,
            new_revision,
        );
    }

    pub(crate) fn mark_placement_transforms_changed(&mut self, locators: &[(u16, u16, usize)]) {
        self.state.mark_artwork_dirty();
        let tab_id = self.active_project_tab_id().unwrap_or(0);
        let revision = (tab_id, self.state.render_revision());
        let mut edited_q0rgs: Vec<u16> = locators.iter().map(|(q, _, _)| *q).collect();
        edited_q0rgs.sort_unstable();
        edited_q0rgs.dedup();
        self.library_cache.invalidate_preview_bounds_for_q0rgs(
            &self.state.project,
            tab_id,
            &edited_q0rgs,
        );
        self.textures
            .placement_transforms_changed(&self.state.project, revision, locators);
    }

    pub(crate) fn mark_placement_fx_changed(&mut self, locators: &[(u16, u16, usize)]) {
        self.state.mark_artwork_dirty();
        let tab_id = self.active_project_tab_id().unwrap_or(0);
        let mut edited_q0rgs: Vec<u16> = locators.iter().map(|(q, _, _)| *q).collect();
        edited_q0rgs.sort_unstable();
        edited_q0rgs.dedup();
        self.library_cache.invalidate_preview_bounds_for_q0rgs(
            &self.state.project,
            tab_id,
            &edited_q0rgs,
        );
        self.textures
            .placement_fx_changed(&self.state.project, locators);
    }

    pub(crate) fn mark_layer_fx_changed(&mut self, q0rg_id: u16) {
        self.state.mark_artwork_dirty();
        let tab_id = self.active_project_tab_id().unwrap_or(0);
        self.library_cache.invalidate_preview_bounds_for_q0rgs(
            &self.state.project,
            tab_id,
            &[q0rg_id],
        );
        self.textures.layer_fx_changed(&self.state.project, q0rg_id);
    }

    pub(crate) fn mark_timeline_render_dirty(&mut self) {
        let tab_id = self.active_project_tab_id().unwrap_or(0);
        let old_revision = (tab_id, self.state.render_revision());
        self.state.mark_render_dirty();
        let new_revision = (tab_id, self.state.render_revision());
        self.textures
            .rekey_placement_bounds_cache(&self.state.project, old_revision, new_revision);
        self.textures.invalidate_timeline_caches();
    }

    pub(crate) fn with_project_library_view_mut<R>(
        &mut self,
        tab_id: u64,
        render: impl FnOnce(&ProjectV2, &Session, &mut TextureCache, u64) -> R,
    ) -> Option<R> {
        if self.active_document_tab == Some(tab_id) && self.project_active {
            return Some(render(
                &self.state.project,
                &self.session,
                &mut self.textures,
                self.state.render_revision(),
            ));
        }
        let tab = self.document_tabs.iter_mut().find(|tab| tab.id == tab_id)?;
        match &mut tab.kind {
            DocumentKind::Project { workspace } => {
                let workspace = workspace.as_mut()?;
                Some(render(
                    &workspace.state.project,
                    &workspace.session,
                    &mut workspace.textures,
                    workspace.state.render_revision(),
                ))
            }
            DocumentKind::Q0lang(_) | DocumentKind::PluginStudio => None,
        }
    }

    pub(crate) fn active_q0lang_document_mut(&mut self) -> Option<&mut Q0langDocument> {
        let active_id = self.active_document_tab?;
        let tab = self
            .document_tabs
            .iter_mut()
            .find(|tab| tab.id == active_id)?;
        match &mut tab.kind {
            DocumentKind::Q0lang(document) => Some(document),
            _ => None,
        }
    }

    pub(crate) fn active_q0lang_document(&self) -> Option<&Q0langDocument> {
        let active_id = self.active_document_tab?;
        let tab = self.document_tabs.iter().find(|tab| tab.id == active_id)?;
        match &tab.kind {
            DocumentKind::Q0lang(document) => Some(document),
            _ => None,
        }
    }

    fn workspace_for_project(
        &self,
        mut project: q0s_format::v2::ProjectV2,
        file_path: Option<PathBuf>,
    ) -> ProjectWorkspace {
        let repaired = crate::timeline_edit::sync_project_folder_timelines(&mut project);
        let mut session = Session::for_project(&project);
        session.brush_cap = self.settings.brush_cap.into();
        session.brush_join = self.settings.brush_join.into();
        session.brush = self.settings.brush.to_runtime();
        session.eraser = self.settings.eraser.to_runtime();
        session.brush_mode = self.settings.brush_mode.into();
        session.advanced_brush = self.settings.advanced_brush.to_runtime();
        let mut q0enc = crate::q0enc::Q0EncState::default();
        q0enc.apply_persisted_preferences(
            self.settings.last_export_directory.clone(),
            self.settings.png_sequence_create_subfolder,
        );
        ProjectWorkspace {
            state: ProjectState {
                project,
                file_path,
                dirty: repaired,
                revision: 0,
                render_revision: 0,
                library_revision: 0,
                raw_graphics_revision: 0,
                uses_3d_cache: std::cell::Cell::new(None),
            },
            session,
            history: History::new(),
            textures: TextureCache::default(),
            q0enc,
            pending_asset_delete: None,
            pending_q0rg_delete: None,
            pending_library_items_delete: None,
            pending_layer_delete: None,
            pending_frame_truncate: None,
            media_import_job: None,
        }
    }

    fn take_active_workspace(&mut self) -> ProjectWorkspace {
        let show_settings = self.session.show_settings;
        let show_shortcuts = self.session.show_shortcuts;
        let shortcut_capture = self.session.shortcut_capture;
        let shortcut_feedback = self.session.shortcut_feedback.clone();
        let show_credits = self.session.show_credits;
        let mut blank = self.workspace_for_project(default_project(), None);
        blank.session.show_settings = show_settings;
        blank.session.show_shortcuts = show_shortcuts;
        blank.session.shortcut_capture = shortcut_capture;
        blank.session.shortcut_feedback = shortcut_feedback;
        blank.session.show_credits = show_credits;
        ProjectWorkspace {
            state: std::mem::replace(&mut self.state, blank.state),
            session: std::mem::replace(&mut self.session, blank.session),
            history: std::mem::replace(&mut self.history, blank.history),
            textures: std::mem::replace(&mut self.textures, blank.textures),
            q0enc: std::mem::replace(&mut self.q0enc, blank.q0enc),
            pending_asset_delete: self.pending_asset_delete.take(),
            pending_q0rg_delete: self.pending_q0rg_delete.take(),
            pending_library_items_delete: self.pending_library_items_delete.take(),
            pending_layer_delete: self.pending_layer_delete.take(),
            pending_frame_truncate: self.pending_frame_truncate.take(),
            media_import_job: self.media_import_job.take(),
        }
    }

    fn install_workspace(&mut self, mut workspace: ProjectWorkspace) {
        let show_settings = self.session.show_settings;
        let show_shortcuts = self.session.show_shortcuts;
        let shortcut_capture = self.session.shortcut_capture;
        let shortcut_feedback = self.session.shortcut_feedback.clone();
        let show_credits = self.session.show_credits;
        workspace.session.show_settings = show_settings;
        workspace.session.show_shortcuts = show_shortcuts;
        workspace.session.shortcut_capture = shortcut_capture;
        workspace.session.shortcut_feedback = shortcut_feedback;
        workspace.session.show_credits = show_credits;
        self.state = workspace.state;
        self.session = workspace.session;
        self.history = workspace.history;
        self.textures = workspace.textures;
        self.q0enc = workspace.q0enc;
        self.pending_asset_delete = workspace.pending_asset_delete;
        self.pending_q0rg_delete = workspace.pending_q0rg_delete;
        self.pending_library_items_delete = workspace.pending_library_items_delete;
        self.pending_layer_delete = workspace.pending_layer_delete;
        self.pending_frame_truncate = workspace.pending_frame_truncate;
        self.media_import_job = workspace.media_import_job;
    }

    fn active_workspace_busy(&self) -> bool {
        self.project_active
            && (self.media_import_job.is_some()
                || self.q0enc.has_active_job()
                || self.unsaved_action.is_some())
    }

    fn store_active_workspace(&mut self) {
        if !self.project_active {
            return;
        }
        let Some(active_id) = self.active_document_tab else {
            return;
        };
        let workspace = self.take_active_workspace();
        if let Some(tab) = self
            .document_tabs
            .iter_mut()
            .find(|tab| tab.id == active_id)
        {
            if let DocumentKind::Project { workspace: slot } = &mut tab.kind {
                *slot = Some(Box::new(workspace));
            }
        }
        self.project_active = false;
    }

    fn deactivate_active_document(&mut self) {
        if self.project_active {
            self.store_active_workspace();
        }
    }

    fn switch_to_home(&mut self) -> bool {
        self.stop_audio_playback();
        if self.show_home {
            return true;
        }
        if self.active_workspace_busy() {
            self.session.status =
                "finish or cancel the active import/export before switching tabs".to_string();
            return false;
        }
        self.last_document_tab = self.active_document_tab;
        self.deactivate_active_document();
        self.active_document_tab = None;
        self.show_home = true;
        self.session.playing = false;
        self.session.status = "home".to_string();
        true
    }

    fn cycle_document_tab(&mut self, direction: i8) {
        let mut documents = Vec::with_capacity(self.document_tabs.len() + 1);
        documents.push(None);
        documents.extend(self.document_tabs.iter().map(|tab| Some(tab.id)));
        if documents.len() <= 1 {
            return;
        }
        let current = if self.show_home {
            0
        } else {
            documents
                .iter()
                .position(|tab| *tab == self.active_document_tab)
                .unwrap_or(0)
        };
        let next = if direction < 0 {
            current.checked_sub(1).unwrap_or(documents.len() - 1)
        } else {
            (current + 1) % documents.len()
        };
        match documents[next] {
            Some(tab_id) => {
                self.switch_to_document_tab(tab_id);
            }
            None => {
                self.switch_to_home();
            }
        }
    }

    fn switch_to_document_tab(&mut self, tab_id: u64) -> bool {
        self.stop_audio_playback();
        if self.active_document_tab == Some(tab_id) && !self.show_home {
            return true;
        }
        let Some(target_index) = self.document_tabs.iter().position(|tab| tab.id == tab_id) else {
            return false;
        };
        if self.active_workspace_busy() {
            self.session.status =
                "finish or cancel the active import/export before switching tabs".to_string();
            return false;
        }
        self.deactivate_active_document();

        let is_project = matches!(
            self.document_tabs[target_index].kind,
            DocumentKind::Project { .. }
        );
        if is_project {
            let workspace = match &mut self.document_tabs[target_index].kind {
                DocumentKind::Project { workspace } => workspace.take(),
                DocumentKind::Q0lang(_) | DocumentKind::PluginStudio => None,
            };
            let Some(workspace) = workspace else {
                return false;
            };
            self.install_workspace(*workspace);
            self.project_active = true;
        } else {
            self.project_active = false;
            self.session.playing = false;
            self.session.status = match self.document_tabs[target_index].kind {
                DocumentKind::PluginStudio => "plugin studio".to_string(),
                _ => "q0lang source".to_string(),
            };
        }
        self.active_document_tab = Some(tab_id);
        self.last_document_tab = Some(tab_id);
        self.show_home = false;
        true
    }

    fn activate_new_workspace(&mut self, workspace: ProjectWorkspace) -> bool {
        if self.active_workspace_busy() {
            self.session.status =
                "finish or cancel the active import/export before opening another project"
                    .to_string();
            return false;
        }
        self.deactivate_active_document();
        let tab_id = self.next_document_tab_id;
        self.next_document_tab_id = self.next_document_tab_id.saturating_add(1);
        self.document_tabs.push(DocumentTab {
            id: tab_id,
            kind: DocumentKind::Project { workspace: None },
        });
        self.install_workspace(workspace);
        self.active_document_tab = Some(tab_id);
        self.last_document_tab = Some(tab_id);
        self.project_active = true;
        self.show_home = false;
        true
    }

    fn activate_q0lang_document(&mut self, document: Q0langDocument) -> bool {
        if self.active_workspace_busy() {
            self.session.status =
                "finish or cancel the active import/export before opening another document"
                    .to_string();
            return false;
        }
        self.deactivate_active_document();
        let tab_id = self.next_document_tab_id;
        self.next_document_tab_id = self.next_document_tab_id.saturating_add(1);
        self.document_tabs.push(DocumentTab {
            id: tab_id,
            kind: DocumentKind::Q0lang(document),
        });
        self.active_document_tab = Some(tab_id);
        self.last_document_tab = Some(tab_id);
        self.project_active = false;
        self.show_home = false;
        true
    }

    pub(crate) fn document_tab_dirty(&self, tab_id: u64) -> bool {
        let Some(tab) = self.document_tabs.iter().find(|tab| tab.id == tab_id) else {
            return false;
        };
        match &tab.kind {
            DocumentKind::Project { workspace } => {
                if self.active_document_tab == Some(tab_id) && self.project_active {
                    self.state.dirty
                } else {
                    workspace
                        .as_ref()
                        .is_some_and(|workspace| workspace.state.dirty)
                }
            }
            DocumentKind::Q0lang(document) => document.dirty,
            DocumentKind::PluginStudio => self.plugins.studio.dirty(),
        }
    }

    fn close_document_tab(&mut self, tab_id: u64) {
        if self.active_document_tab != Some(tab_id) && !self.switch_to_document_tab(tab_id) {
            return;
        }
        if self.active_workspace_busy() {
            self.session.status =
                "finish or cancel the active import/export before closing this tab".to_string();
            return;
        }
        if self.document_tab_dirty(tab_id) {
            self.unsaved_action = Some(Action::CloseDocumentTab(tab_id));
            return;
        }
        let Some(index) = self.document_tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        if self.project_active {
            let mut discarded = self.take_active_workspace();
            let heavy_caches = discarded.textures.take_heavy_cpu_caches();
            let heavy_state = (discarded.state, discarded.history, heavy_caches);
            let _ = std::thread::Builder::new()
                .name("q0 drop workspace".to_string())
                .spawn(move || drop(heavy_state));
            self.project_active = false;
        }
        self.document_tabs.remove(index);
        self.active_document_tab = None;
        let replacement = self
            .document_tabs
            .get(index)
            .or_else(|| index.checked_sub(1).and_then(|i| self.document_tabs.get(i)))
            .map(|tab| tab.id);
        if let Some(replacement) = replacement {
            self.switch_to_document_tab(replacement);
        } else {
            self.show_home = true;
            self.last_document_tab = None;
            self.session.status = "home".to_string();
        }
    }

    fn first_dirty_document_tab(&self) -> Option<u64> {
        self.document_tabs
            .iter()
            .find_map(|tab| self.document_tab_dirty(tab.id).then_some(tab.id))
    }

    pub(crate) fn has_dirty_documents(&self) -> bool {
        self.first_dirty_document_tab().is_some()
    }

    fn autosave_document(&self, tab: &DocumentTab) -> Option<crate::autosave::DocumentInfo> {
        use crate::autosave::{DocumentInfo, SnapshotKind};
        if !self.online.may_keep_copy(Some(tab.id)) {
            // no recovery copy of a room you may not keep
            return None;
        }
        match &tab.kind {
            DocumentKind::Project { workspace } => {
                let state = if self.active_document_tab == Some(tab.id) && self.project_active {
                    &self.state
                } else {
                    &workspace.as_ref()?.state
                };
                Some(DocumentInfo {
                    tab_id: tab.id,
                    kind: SnapshotKind::Project,
                    title: project_tab_title(&state.project.meta.name, state.file_path.as_deref()),
                    path: state.file_path.clone(),
                    dirty: state.dirty,
                    stamp: state.revision(),
                })
            }
            DocumentKind::Q0lang(document) => {
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                document.text.hash(&mut hasher);
                Some(DocumentInfo {
                    tab_id: tab.id,
                    kind: SnapshotKind::Q0lang,
                    title: document
                        .path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("script.q0l")
                        .to_string(),
                    path: Some(document.path.clone()),
                    dirty: document.dirty,
                    stamp: hasher.finish(),
                })
            }
            DocumentKind::PluginStudio => None,
        }
    }

    pub(crate) fn autosave_documents(&self) -> Vec<crate::autosave::DocumentInfo> {
        self.document_tabs
            .iter()
            .filter_map(|tab| self.autosave_document(tab))
            .collect()
    }

    /// The document's description together with an owned copy of its content.
    pub(crate) fn autosave_snapshot(
        &self,
        tab_id: u64,
    ) -> Option<(crate::autosave::DocumentInfo, crate::autosave::Payload)> {
        use crate::autosave::Payload;
        let tab = self.document_tabs.iter().find(|tab| tab.id == tab_id)?;
        let info = self.autosave_document(tab)?;
        let payload = match &tab.kind {
            DocumentKind::Project { workspace } => {
                let state = if self.active_document_tab == Some(tab_id) && self.project_active {
                    &self.state
                } else {
                    &workspace.as_ref()?.state
                };
                Payload::Project(Box::new(state.project.clone()))
            }
            DocumentKind::Q0lang(document) => Payload::Q0lang(document.text.clone()),
            DocumentKind::PluginStudio => return None,
        };
        Some((info, payload))
    }

    /// Open a snapshot left behind by a session that did not exit cleanly. The
    /// document keeps its original path and opens as unsaved, so nothing on
    /// disk changes until the user saves.
    pub(crate) fn open_recovered_document(&mut self, index: usize) {
        use crate::autosave::SnapshotKind;
        let Some(entry) = self.autosave.recovered().get(index).cloned() else {
            return;
        };
        let original = entry.original_path();
        if let Some(open_tab) = original
            .as_deref()
            .and_then(|path| self.find_document_tab_by_path(path))
        {
            if self.document_tab_dirty(open_tab) {
                self.session.status = format!(
                    "save or close the open copy of {} before recovering it",
                    entry.title()
                );
                return;
            }
            self.close_document_tab(open_tab);
            if self.document_tabs.iter().any(|tab| tab.id == open_tab) {
                return;
            }
        }
        match entry.kind() {
            SnapshotKind::Project => match file_io::load_project(entry.data_path()) {
                Ok(project) => {
                    let mut workspace = self.workspace_for_project(project, original);
                    workspace.state.mark_dirty();
                    if !self.activate_new_workspace(workspace) {
                        return;
                    }
                    self.new_project_dialog = None;
                }
                Err(error) => {
                    self.session.status = format!("recovery failed: {error}");
                    return;
                }
            },
            SnapshotKind::Q0lang => {
                let Some(path) = original else {
                    self.session.status =
                        "recovery failed: the script's original path is unknown".to_string();
                    return;
                };
                match file_io::load_q0lang_document(entry.data_path()) {
                    Ok(text) => {
                        let document = Q0langDocument {
                            path,
                            text,
                            dirty: true,
                            search: String::new(),
                            replace: String::new(),
                            show_find: false,
                            show_replace: false,
                        };
                        if !self.activate_q0lang_document(document) {
                            return;
                        }
                    }
                    Err(error) => {
                        self.session.status = format!("recovery failed: {error}");
                        return;
                    }
                }
            }
        }
        if let Some(tab_id) = self.active_document_tab {
            self.autosave.mark_recovered_opened(index, tab_id);
        }
        self.session.status = format!(
            "recovered {} ({}); save it to keep these changes",
            entry.title(),
            entry.detail()
        );
    }

    fn document_tab_path(&self, tab: &DocumentTab) -> Option<PathBuf> {
        match &tab.kind {
            DocumentKind::Project { workspace } => {
                if self.active_document_tab == Some(tab.id) && self.project_active {
                    self.state.file_path.clone()
                } else {
                    workspace
                        .as_ref()
                        .and_then(|workspace| workspace.state.file_path.clone())
                }
            }
            DocumentKind::Q0lang(document) => Some(document.path.clone()),
            DocumentKind::PluginStudio => None,
        }
    }

    fn find_document_tab_by_path(&self, path: &std::path::Path) -> Option<u64> {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.document_tabs.iter().find_map(|tab| {
            let candidate = self.document_tab_path(tab)?;
            let candidate =
                std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.to_path_buf());
            (candidate == canonical).then_some(tab.id)
        })
    }

    fn another_project_tab_uses_path(&self, path: &std::path::Path) -> bool {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.document_tabs.iter().any(|tab| {
            if self.active_document_tab == Some(tab.id) {
                return false;
            }
            let DocumentKind::Project { workspace } = &tab.kind else {
                return false;
            };
            let Some(candidate) = workspace
                .as_ref()
                .and_then(|workspace| workspace.state.file_path.as_ref())
            else {
                return false;
            };
            let candidate =
                std::fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
            candidate == canonical
        })
    }

    fn another_document_tab_uses_path(&self, path: &std::path::Path) -> bool {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.document_tabs.iter().any(|tab| {
            if self.active_document_tab == Some(tab.id) {
                return false;
            }
            let Some(candidate) = self.document_tab_path(tab) else {
                return false;
            };
            let candidate =
                std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.to_path_buf());
            candidate == canonical
        })
    }

    pub(crate) fn resolve_project_dependency_path(&self, node_id: u16) -> Option<PathBuf> {
        let node = self
            .state
            .project
            .runtime
            .project_graph
            .nodes
            .iter()
            .find(|node| node.node_id == node_id)?;
        let ProjectDependencySource::External(path) = &node.source else {
            return None;
        };
        let path = PathBuf::from(path);
        if path.is_absolute() {
            Some(path)
        } else {
            self.state
                .file_path
                .as_deref()
                .and_then(std::path::Path::parent)
                .map(|base| base.join(path))
        }
    }

    fn relative_path_between(base: &std::path::Path, target: &std::path::Path) -> Option<PathBuf> {
        use std::path::Component;

        let base = std::fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());
        let target = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        let base_components = base.components().collect::<Vec<_>>();
        let target_components = target.components().collect::<Vec<_>>();

        let base_prefix = base_components
            .iter()
            .find_map(|component| match component {
                Component::Prefix(prefix) => Some(prefix.as_os_str()),
                _ => None,
            });
        let target_prefix = target_components
            .iter()
            .find_map(|component| match component {
                Component::Prefix(prefix) => Some(prefix.as_os_str()),
                _ => None,
            });
        if base_prefix != target_prefix || base.has_root() != target.has_root() {
            return None;
        }

        let mut common = 0usize;
        while common < base_components.len()
            && common < target_components.len()
            && base_components[common] == target_components[common]
        {
            common += 1;
        }
        let mut relative = PathBuf::new();
        for component in &base_components[common..] {
            if matches!(component, Component::Normal(_)) {
                relative.push("..");
            }
        }
        for component in &target_components[common..] {
            match component {
                Component::Normal(value) => relative.push(value),
                Component::ParentDir => relative.push(".."),
                Component::CurDir => {}
                Component::RootDir | Component::Prefix(_) => return None,
            }
        }
        Some(if relative.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            relative
        })
    }

    fn rebase_project_dependencies_for_save(
        &self,
        project: &mut ProjectV2,
        destination: &std::path::Path,
    ) {
        let old_base = self
            .state
            .file_path
            .as_deref()
            .and_then(std::path::Path::parent)
            .map(std::path::Path::to_path_buf);
        let Some(new_base) = destination.parent() else {
            return;
        };
        for node in &mut project.runtime.project_graph.nodes {
            let ProjectDependencySource::External(stored) = &node.source else {
                continue;
            };
            let stored_path = PathBuf::from(stored);
            let absolute = if stored_path.is_absolute() {
                stored_path
            } else if let Some(old_base) = old_base.as_deref() {
                old_base.join(stored_path)
            } else {
                stored_path
            };
            let absolute = std::fs::canonicalize(&absolute).unwrap_or(absolute);
            let rebased = Self::relative_path_between(new_base, &absolute)
                .unwrap_or_else(|| absolute.clone());
            node.source =
                ProjectDependencySource::External(rebased.to_string_lossy().replace('\\', "/"));
        }
    }

    fn project_dependency_storage_path(&self, path: &std::path::Path) -> String {
        let normalized = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if let Some(base) = self
            .state
            .file_path
            .as_deref()
            .and_then(std::path::Path::parent)
        {
            if let Some(relative) = Self::relative_path_between(base, &normalized) {
                return relative.to_string_lossy().replace('\\', "/");
            }
        }
        normalized.to_string_lossy().to_string()
    }

    fn project_dependency_kind(path: &std::path::Path) -> Option<ProjectDependencyKind> {
        match path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("q0s") => Some(ProjectDependencyKind::Movie),
            Some("q0l" | "q0lang") => Some(ProjectDependencyKind::Q0lang),
            _ => None,
        }
    }

    fn project_dependency_alias_base(path: &std::path::Path) -> String {
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("dependency");
        let mut alias = String::new();
        for (index, ch) in stem.chars().enumerate() {
            let valid = if index == 0 {
                ch.is_ascii_alphabetic() || ch == '_'
            } else {
                ch.is_ascii_alphanumeric() || ch == '_'
            };
            if valid {
                alias.push(ch);
            } else if index == 0 && ch.is_ascii_digit() {
                alias.push('_');
                alias.push(ch);
            } else {
                alias.push('_');
            }
        }
        if alias.is_empty() {
            "dependency".to_string()
        } else {
            alias
        }
    }

    fn project_dependency_alias_valid(alias: &str) -> bool {
        let mut chars = alias.chars();
        matches!(chars.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
            && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    }

    fn unique_project_dependency_alias(&self, parent: Option<u16>, base: &str) -> String {
        let used = self
            .state
            .project
            .runtime
            .project_graph
            .nodes
            .iter()
            .filter(|node| node.parent_node_id == parent)
            .map(|node| node.alias.as_str())
            .collect::<std::collections::HashSet<_>>();
        if !used.contains(base) {
            return base.to_string();
        }
        for suffix in 2_u32.. {
            let candidate = format!("{base}_{suffix}");
            if !used.contains(candidate.as_str()) {
                return candidate;
            }
        }
        unreachable!()
    }

    fn project_dependency_reparent_would_cycle(&self, node_id: u16, parent: Option<u16>) -> bool {
        let Some(mut cursor) = parent else {
            return false;
        };
        let nodes = &self.state.project.runtime.project_graph.nodes;
        let mut seen = std::collections::HashSet::new();
        loop {
            if cursor == node_id || !seen.insert(cursor) {
                return true;
            }
            let Some(node) = nodes.iter().find(|node| node.node_id == cursor) else {
                return false;
            };
            let Some(parent) = node.parent_node_id else {
                return false;
            };
            cursor = parent;
        }
    }

    fn add_project_dependency(&mut self, path: &std::path::Path, parent: Option<u16>) {
        let Some(kind) = Self::project_dependency_kind(path) else {
            self.session.status = "project tree accepts .q0s, .q0l and .q0lang".to_string();
            return;
        };
        if !path.is_file() {
            self.session.status = format!("dependency does not exist: {}", path.display());
            return;
        }
        if parent.is_some_and(|parent| {
            !self
                .state
                .project
                .runtime
                .project_graph
                .nodes
                .iter()
                .any(|node| node.node_id == parent)
        }) {
            self.session.status = "dependency parent no longer exists".to_string();
            return;
        }
        let node_id = self
            .state
            .project
            .runtime
            .project_graph
            .nodes
            .iter()
            .map(|node| node.node_id)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
            .max(1);
        let base = Self::project_dependency_alias_base(path);
        let alias = self.unique_project_dependency_alias(parent, &base);
        let source = ProjectDependencySource::External(self.project_dependency_storage_path(path));
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        self.state
            .project
            .runtime
            .project_graph
            .nodes
            .push(ProjectDependencyNode {
                node_id,
                parent_node_id: parent,
                alias: alias.clone(),
                kind,
                source,
            });
        self.state.mark_dirty();
        self.session.project_graph_selected = Some(node_id);
        self.session.status = format!("linked {alias}");
    }

    fn rename_project_dependency(&mut self, node_id: u16, alias: String) {
        let alias = alias.trim().to_string();
        if !Self::project_dependency_alias_valid(&alias) {
            self.session.status = "dependency alias must be a q0lang identifier".to_string();
            return;
        }
        let Some(parent) = self
            .state
            .project
            .runtime
            .project_graph
            .nodes
            .iter()
            .find(|node| node.node_id == node_id)
            .map(|node| node.parent_node_id)
        else {
            return;
        };
        if self
            .state
            .project
            .runtime
            .project_graph
            .nodes
            .iter()
            .any(|node| {
                node.node_id != node_id && node.parent_node_id == parent && node.alias == alias
            })
        {
            self.session.status = "a sibling dependency already uses that alias".to_string();
            return;
        }
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        if let Some(node) = self
            .state
            .project
            .runtime
            .project_graph
            .nodes
            .iter_mut()
            .find(|node| node.node_id == node_id)
        {
            node.alias = alias.clone();
            self.state.mark_dirty();
            self.session.status = format!("renamed dependency to {alias}");
        }
    }

    fn reparent_project_dependency(&mut self, node_id: u16, parent: Option<u16>) {
        if parent == Some(node_id) || self.project_dependency_reparent_would_cycle(node_id, parent)
        {
            self.session.status = "dependency reparent would create a cycle".to_string();
            return;
        }
        if parent.is_some_and(|parent| {
            !self
                .state
                .project
                .runtime
                .project_graph
                .nodes
                .iter()
                .any(|node| node.node_id == parent)
        }) {
            self.session.status = "dependency parent no longer exists".to_string();
            return;
        }
        let Some(current) = self
            .state
            .project
            .runtime
            .project_graph
            .nodes
            .iter()
            .find(|node| node.node_id == node_id)
            .cloned()
        else {
            return;
        };
        if self
            .state
            .project
            .runtime
            .project_graph
            .nodes
            .iter()
            .any(|node| {
                node.node_id != node_id
                    && node.parent_node_id == parent
                    && node.alias == current.alias
            })
        {
            self.session.status = "target parent already has a child with this alias".to_string();
            return;
        }
        if current.parent_node_id == parent {
            return;
        }
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        if let Some(node) = self
            .state
            .project
            .runtime
            .project_graph
            .nodes
            .iter_mut()
            .find(|node| node.node_id == node_id)
        {
            node.parent_node_id = parent;
            self.state.mark_dirty();
            self.session.status = "dependency moved".to_string();
        }
    }

    fn remove_project_dependency(&mut self, node_id: u16) {
        let nodes = &self.state.project.runtime.project_graph.nodes;
        if !nodes.iter().any(|node| node.node_id == node_id) {
            return;
        }
        let mut removed = std::collections::HashSet::from([node_id]);
        loop {
            let before = removed.len();
            for node in nodes {
                if node
                    .parent_node_id
                    .is_some_and(|parent| removed.contains(&parent))
                {
                    removed.insert(node.node_id);
                }
            }
            if removed.len() == before {
                break;
            }
        }
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        self.state
            .project
            .runtime
            .project_graph
            .nodes
            .retain(|node| !removed.contains(&node.node_id));
        if self
            .session
            .project_graph_selected
            .is_some_and(|selected| removed.contains(&selected))
        {
            self.session.project_graph_selected = None;
            self.session.project_graph_rename = None;
        }
        self.state.mark_dirty();
        self.session.status = format!("removed {} dependency node(s)", removed.len());
    }

    fn relink_project_dependency(&mut self, node_id: u16, path: &std::path::Path) {
        let Some(kind) = Self::project_dependency_kind(path) else {
            self.session.status = "relink expects .q0s, .q0l or .q0lang".to_string();
            return;
        };
        let Some(expected_kind) = self
            .state
            .project
            .runtime
            .project_graph
            .nodes
            .iter()
            .find(|node| node.node_id == node_id)
            .map(|node| node.kind)
        else {
            return;
        };
        if kind != expected_kind {
            self.session.status = "relink file type does not match dependency kind".to_string();
            return;
        }
        if !path.is_file() {
            self.session.status = "relink target does not exist".to_string();
            return;
        }
        let stored = self.project_dependency_storage_path(path);
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        if let Some(node) = self
            .state
            .project
            .runtime
            .project_graph
            .nodes
            .iter_mut()
            .find(|node| node.node_id == node_id)
        {
            node.source = ProjectDependencySource::External(stored);
            self.state.mark_dirty();
            self.session.status = "dependency relinked".to_string();
        }
    }

    fn embed_project_dependency(&mut self, node_id: u16) {
        let Some(path) = self.resolve_project_dependency_path(node_id) else {
            self.session.status = "dependency is already embedded".to_string();
            return;
        };
        let Ok(metadata) = std::fs::metadata(&path) else {
            self.session.status = format!("dependency is missing: {}", path.display());
            return;
        };
        if metadata.len() > 256 * 1024 * 1024 {
            self.session.status = "dependency is too large to embed".to_string();
            return;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            self.session.status = format!("failed to read dependency: {}", path.display());
            return;
        };
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        if let Some(node) = self
            .state
            .project
            .runtime
            .project_graph
            .nodes
            .iter_mut()
            .find(|node| node.node_id == node_id)
        {
            node.source = ProjectDependencySource::Embedded(bytes);
            self.state.mark_dirty();
            self.session.status = "dependency embedded into project".to_string();
        }
    }

    fn open_project_dependency(&mut self, ctx: &Context, node_id: u16) {
        let Some(node) = self
            .state
            .project
            .runtime
            .project_graph
            .nodes
            .iter()
            .find(|node| node.node_id == node_id)
            .cloned()
        else {
            return;
        };
        match (node.kind, node.source) {
            (ProjectDependencyKind::Q0lang, ProjectDependencySource::External(_)) => {
                if let Some(path) = self.resolve_project_dependency_path(node_id) {
                    self.open_from_path(ctx, &path);
                }
            }
            (ProjectDependencyKind::Movie, ProjectDependencySource::External(_)) => {
                let Some(path) = self.resolve_project_dependency_path(node_id) else {
                    return;
                };
                if !path.is_file() {
                    self.session.status = format!("dependency is missing: {}", path.display());
                    return;
                }
                #[cfg(not(target_os = "android"))]
                let player = crate::fast_preview::player_path();
                #[cfg(target_os = "android")]
                let player: Option<std::path::PathBuf> = None;
                if let Some(player) = player {
                    match std::process::Command::new(player).arg(&path).spawn() {
                        Ok(_) => self.session.status = format!("opened {}", path.display()),
                        Err(error) => {
                            self.session.status = format!("could not open movie: {error}")
                        }
                    }
                } else {
                    self.session.status =
                        format!("q0player is unavailable; linked movie: {}", path.display());
                }
            }
            (_, ProjectDependencySource::Embedded(_)) => {
                self.session.status =
                    "embedded dependencies are read-only in the project tree".to_string()
            }
        }
    }

    fn create_project(&mut self, mut spec: NewProjectSpec) {
        spec.width = spec.width.clamp(1, 8192);
        spec.height = spec.height.clamp(1, 8192);
        spec.fps = spec.fps.clamp(1, 240);
        spec.frame_count = spec.frame_count.max(1);
        let trimmed_name = spec.name.trim();

        let mut project = default_project();
        project.meta.name = if trimmed_name.is_empty() {
            "untitled".to_string()
        } else {
            trimmed_name.to_string()
        };
        project.meta.stage_width = spec.width;
        project.meta.stage_height = spec.height;
        project.meta.fps = spec.fps;
        project.meta.background_color = q0s_format::v2::Rgba {
            a: 255,
            ..spec.background
        };
        project.q0rgs[0].frame_count = spec.frame_count;

        let workspace = self.workspace_for_project(project, None);
        if !self.activate_new_workspace(workspace) {
            self.new_project_dialog = Some(spec);
            return;
        }
        self.settings.new_project_width = spec.width;
        self.settings.new_project_height = spec.height;
        self.settings.new_project_fps = spec.fps;
        self.settings.new_project_frame_count = spec.frame_count;
        self.settings.new_project_background =
            [spec.background.r, spec.background.g, spec.background.b];
        self.settings.save();
        self.new_project_dialog = None;
        self.session.status = format!(
            "new project: {}x{}, {} fps, {} frames",
            spec.width, spec.height, spec.fps, spec.frame_count
        );
    }

    fn drain_actions(&mut self, ctx: &Context) {
        let actions = std::mem::take(&mut self.pending);
        for action in actions {
            let label = action.perf_label();
            let started = Instant::now();
            self.handle(ctx, action);
            self.perf.record_action(label, started.elapsed());
        }
    }

    /// Process queued actions with a default UI context. This is useful for
    /// headless callers that only queue model operations.
    #[doc(hidden)]
    pub fn flush_pending_actions(&mut self) {
        let ctx = Context::default();
        self.drain_actions(&ctx);
    }

    pub(crate) fn handle(&mut self, ctx: &Context, action: Action) {
        crate::tools::settle_deselected_raw_edit(self);
        if matches!(
            &action,
            Action::SaveProject
                | Action::SaveProjectAs
                | Action::CopySelection
                | Action::CutSelection
        ) && !self.active_document_is_q0lang()
            && !self.online.may_keep_copy(self.active_project_tab_id())
        {
            self.session.status = crate::online::Online::NO_COPIES.to_string();
            return;
        }
        if self.online.editing_tab(self.active_project_tab_id())
            && matches!(&action, Action::Undo | Action::Redo)
        {
            crate::online::request_history(self, ctx, matches!(&action, Action::Redo));
            return;
        }
        let timeline_edit = matches!(
            &action,
            Action::InsertFrame
                | Action::InsertKeyframe
                | Action::InsertBlankKeyframe
                | Action::RemoveFrame
                | Action::RemoveSelectedTimelineFrames
                | Action::ClearKeyframe
                | Action::MoveTimelineFrames(..)
                | Action::MoveCameraFrames(..)
                | Action::MoveRigTimelineKey(..)
                | Action::SetQ0rgFrameCount(..)
                | Action::SpreadBetweenKeyframes
        ) || (matches!(
            &action,
            Action::DeleteSelection
                | Action::CutSelection
                | Action::Paste
                | Action::PasteInPlace
                | Action::DuplicateSelection
        ) && (self.session.timeline_selection.is_some()
            || self.session.timeline_cell_selection.is_some()
            || self.session.camera_timeline_selection.is_some()));
        let before = self.session.timeline_history_position();
        let before_pivot = self.session.history_pivot_state();
        let old_frame_count = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == self.session.current_q0rg_id)
            .map(|q| q.frame_count);
        let history_revision = self.history.snapshot_revision();
        let history_transition = matches!(&action, Action::Undo | Action::Redo);
        let command = action.perf_label();
        self.handle_inner(ctx, action);
        // Plugins hear every command after it ran: `when action "undo"`.
        self.plugins
            .notify("action", vec![q0ex::Value::str(command)]);
        if !history_transition && self.history.snapshot_revision() != history_revision {
            self.history.set_undo_pivot_state(before_pivot);
        }
        if timeline_edit && self.history.snapshot_revision() != history_revision {
            if crate::timeline_edit::sync_folder_timelines(
                &mut self.state.project,
                self.session.current_q0rg_id,
            ) {
                self.state.mark_dirty();
            }
            let frame_count = self
                .state
                .project
                .q0rgs
                .iter()
                .find(|q| q.q0rg_id == self.session.current_q0rg_id)
                .map(|q| q.frame_count);
            if frame_count < old_frame_count {
                self.session.reconcile_with(&self.state.project);
            }
            self.history.set_undo_timeline_position(before);
        }
    }

    fn handle_inner(&mut self, ctx: &Context, action: Action) {
        if self.session.onion.edit_frames
            && matches!(
                &action,
                Action::DuplicateSymbol(..)
                    | Action::MakeVariant(..)
                    | Action::SwapVariant(..)
                    | Action::ConvertSelectionToQ0rg
                    | Action::GroupSelection
                    | Action::BreakApartSelection
                    | Action::TraceBitmap(_)
                    | Action::ConvertStrokeToFill
                    | Action::SpreadBetweenLayers
                    | Action::SpreadBetweenKeyframes
                    | Action::CreateMotionTween
                    | Action::CreateShapeTween
            )
        {
            crate::frame_edit::refresh_session(&mut self.session, &self.state.project);
            if !self.session.frame_edit_selection.is_empty() {
                let Some(target_frame) = crate::frame_edit::single_selected_frame(self) else {
                    self.session.status =
                        "this command needs a single frame; select objects on one frame or exit Edit frames"
                            .into();
                    return;
                };
                if target_frame != self.session.current_frame {
                    let saved = self.session.current_frame;
                    self.session.current_frame = target_frame;
                    self.session.onion.edit_frames = false;
                    self.handle_inner(ctx, action);
                    self.session.onion.edit_frames = true;
                    self.session.current_frame = saved;
                    crate::frame_edit::refresh_session(&mut self.session, &self.state.project);
                    return;
                }
            }
        }
        if matches!(&action, Action::Exit) {
            self.cancel_media_import();
        }
        if self.media_import_job.is_some()
            && matches!(
                &action,
                Action::CreateProject(_) | Action::OpenProject | Action::OpenProjectFromPath(_)
            )
        {
            self.session.status =
                "media import is still running; cancel it or wait for it to finish".to_string();
            return;
        }
        match action {
            Action::NewProject => {
                let [r, g, b] = self.settings.new_project_background;
                self.new_project_dialog = Some(NewProjectSpec {
                    width: self.settings.new_project_width,
                    height: self.settings.new_project_height,
                    fps: self.settings.new_project_fps,
                    frame_count: self.settings.new_project_frame_count,
                    background: q0s_format::v2::Rgba { r, g, b, a: 255 },
                    ..NewProjectSpec::default()
                });
            }
            Action::CreateProject(spec) => {
                self.create_project(spec);
            }
            Action::ShowHome => {
                self.switch_to_home();
            }
            Action::ResumeProject => {
                if let Some(tab_id) = self.last_document_tab {
                    self.switch_to_document_tab(tab_id);
                }
            }
            Action::CycleDocumentTab(direction) => {
                self.cycle_document_tab(direction);
            }
            Action::SwitchDocumentTab(tab_id) => {
                self.switch_to_document_tab(tab_id);
            }
            Action::MoveDocumentTab(tab_id, target_index) => {
                if let Some(source_index) =
                    self.document_tabs.iter().position(|tab| tab.id == tab_id)
                {
                    if source_index != target_index {
                        let tab = self.document_tabs.remove(source_index);
                        self.document_tabs
                            .insert(target_index.min(self.document_tabs.len()), tab);
                    }
                }
            }
            Action::CloseDocumentTab(tab_id) => {
                self.close_document_tab(tab_id);
            }
            Action::OpenProject => {
                if let Some(action) = crate::platform::pick_file_then(
                    file_io::open_dialog(),
                    Action::OpenProjectFromPath,
                ) {
                    self.handle(ctx, action);
                }
            }
            Action::OpenProjectFromPath(path) => {
                if q0ex::is_plugin_path(&path) {
                    crate::plugins::offer_install(self, &path);
                } else {
                    self.open_from_path(ctx, &path);
                }
            }
            Action::ImportBitmap => {
                if let Some(action) = crate::platform::pick_file_then(
                    file_io::bitmap_import_dialog(),
                    Action::ImportBitmapFromPath,
                ) {
                    self.handle(ctx, action);
                }
            }
            Action::ImportBitmapFromPath(path) => {
                self.import_bitmap_from_path(&path);
            }
            Action::ImportMedia => {
                if let Some(action) = crate::platform::pick_file_then(
                    file_io::media_import_dialog(),
                    Action::ImportMediaFromPath,
                ) {
                    self.handle(ctx, action);
                }
            }
            Action::ImportMediaFromPath(path) => {
                self.import_media_from_path(ctx, &path);
            }
            Action::SetOnlineChatSound { direct, path } => {
                self.online.set_chat_sound(&mut self.settings, direct, path);
            }
            Action::SaveProject => {
                if !crate::text_tool::finish_edit(self) {
                    return;
                }
                if self.active_document_is_plugin_studio() {
                    crate::plugins::studio::save_from_tab(self);
                } else if self.active_document_is_q0lang() {
                    self.save_current_q0lang();
                } else if self.project_active {
                    let path = self.state.file_path.clone();
                    match path {
                        Some(p) => {
                            self.save_to(&p);
                        }
                        None => self.handle(ctx, Action::SaveProjectAs),
                    }
                }
            }
            Action::SaveProjectAs => {
                if !crate::text_tool::finish_edit(self) {
                    return;
                }
                if self.active_document_is_q0lang() {
                    let suggested = self
                        .active_q0lang_document()
                        .map(|document| document.path.clone());
                    if let Some(path) = file_io::pick_q0lang_save_path(suggested.as_deref()) {
                        self.save_q0lang_to(&path);
                    }
                } else if self.project_active {
                    let suggested = self.state.file_path.clone().unwrap_or_else(|| {
                        PathBuf::from(unsaved_project_file_name(&self.state.project.meta.name))
                    });
                    if let Some(path) = file_io::pick_save_path(Some(&suggested)) {
                        self.save_to(&path);
                    }
                }
            }
            Action::OpenQ0Enc | Action::ToggleQ0Enc => {
                if matches!(action, Action::ToggleQ0Enc) && self.q0enc.open {
                    self.q0enc.open = false;
                    self.session.status = "q0enc closed".to_string();
                } else {
                    let project = &self.state.project;
                    self.q0enc
                        .open_for_project(project, self.state.file_path.as_deref());
                    let scene = self
                        .session
                        .breadcrumb
                        .first()
                        .copied()
                        .unwrap_or(self.session.current_q0rg_id);
                    if project.is_scene_root(scene) {
                        self.q0enc.starting_scene_q0rg_id = scene;
                    }
                    self.session.status = "q0enc opened".to_string();
                }
            }
            Action::OpenQ0Fla => {
                self.q0fla_open = true;
                self.session.status = "q0fla opened".to_string();
            }
            Action::ToggleQ0Fla => {
                self.q0fla_open = !self.q0fla_open;
                self.session.status = if self.q0fla_open {
                    "q0fla opened"
                } else {
                    "q0fla closed"
                }
                .to_string();
            }
            Action::ImportFlaProject => {
                if let Some(action) = crate::platform::pick_file_then(
                    file_io::fla_import_dialog(),
                    Action::OpenProjectFromPath,
                ) {
                    self.handle(ctx, action);
                }
            }
            Action::ConvertFlaToQ1s => {
                if let Some(action) = crate::platform::pick_file_then(
                    file_io::fla_import_dialog(),
                    Action::ConvertFlaFromPath,
                ) {
                    self.handle(ctx, action);
                }
            }
            Action::ConvertFlaFromPath(source) => {
                self.start_fla_import(ctx, &source, FlaImportPurpose::Convert);
            }
            Action::LoadThemeFromPath(path) => match crate::settings::Theme::read_q7s(&path) {
                Ok((name, theme)) => {
                    self.settings.theme = theme;
                    self.settings.theme.apply(ctx);
                    self.settings.save();
                    self.session.status = format!("theme: {name}");
                }
                Err(error) => self.session.status = format!("load theme failed: {error}"),
            },
            Action::Exit => {
                if self.active_workspace_busy() {
                    self.session.status =
                        "finish or cancel the active import/export before closing q0editor"
                            .to_string();
                } else if let Some(dirty_tab) = self.first_dirty_document_tab() {
                    if self.active_document_tab != Some(dirty_tab) {
                        self.switch_to_document_tab(dirty_tab);
                    }
                    self.unsaved_action = Some(Action::Exit);
                } else {
                    self.close_requested = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            Action::Undo => {
                let changes_project = self.history.undo_changes_project();
                let history_started = Instant::now();
                let timeline_position = self.history.undo_timeline_position();
                let pivot_state = self.history.undo_pivot_state();
                let before = self.session.timeline_history_position();
                let before_pivot = self.session.history_pivot_state();
                let document = self.active_project_tab_id().unwrap_or(0);
                let current = std::mem::replace(&mut self.state.project, default_project());
                let session = &mut self.session;
                let state = &mut self.state;
                let textures = &mut self.textures;
                let library_cache = &mut self.library_cache;
                match self
                    .history
                    .pop_undo_with_transition(current, |transition| {
                        if let Some(position) = timeline_position {
                            session.restore_timeline_history_position(position);
                        }
                        match transition {
                            crate::state::HistoryTransition::Full { from, to } => {
                                session.reconcile_after_history(from, to);
                                session.restore_history_pivot(pivot_state, to);
                                if changes_project {
                                    let previous_revision = (document, state.render_revision());
                                    state.mark_dirty();
                                    textures.restore_history(
                                        from,
                                        to,
                                        previous_revision,
                                        (document, state.render_revision()),
                                    );
                                }
                            }
                            crate::state::HistoryTransition::Layers { before_patch, to } => {
                                session.reconcile_with(to);
                                session.restore_history_pivot(pivot_state, to);
                                if changes_project {
                                    let previous_revision = (document, state.render_revision());
                                    if before_patch.has_asset_changes() {
                                        let (delta, touches_named_or_filed) =
                                            raw_graphics_delta_from_patch(before_patch, to);
                                        if touches_named_or_filed
                                            || !library_cache
                                                .adjust_collapsed_graphics_count(document, delta)
                                        {
                                            state.mark_dirty();
                                        } else {
                                            state.mark_raw_graphics_dirty();
                                        }
                                    } else {
                                        state.mark_render_dirty();
                                    }
                                    let changed_timelines = before_patch.changed_timeline_ids();
                                    let edited_q0rgs: Vec<u16> =
                                        changed_timelines.iter().copied().collect();
                                    library_cache.invalidate_preview_bounds_for_q0rgs(
                                        to,
                                        document,
                                        &edited_q0rgs,
                                    );
                                    textures.restore_history_scoped(
                                        to,
                                        &before_patch.changed_asset_ids(),
                                        &changed_timelines,
                                        previous_revision,
                                        (document, state.render_revision()),
                                    );
                                }
                            }
                            crate::state::HistoryTransition::SelectionOnly(to) => {
                                session.reconcile_after_history(to, to);
                                session.restore_history_pivot(pivot_state, to);
                            }
                        }
                    }) {
                    Ok(prior) => {
                        self.history.set_redo_pivot_state(before_pivot);
                        if timeline_position.is_some() {
                            self.history.set_redo_timeline_position(before);
                        }
                        self.state.project = prior;
                        ctx.request_repaint();
                        self.session.status = "undo".to_string();
                    }
                    Err(current) => {
                        self.state.project = current;
                        self.session.status = "nothing to undo".to_string();
                    }
                }
                self.perf.record(
                    crate::perf::PerfSpan::HistoryTransition,
                    history_started.elapsed(),
                );
            }
            Action::Redo => {
                let changes_project = self.history.redo_changes_project();
                let history_started = Instant::now();
                let timeline_position = self.history.redo_timeline_position();
                let pivot_state = self.history.redo_pivot_state();
                let before = self.session.timeline_history_position();
                let before_pivot = self.session.history_pivot_state();
                let document = self.active_project_tab_id().unwrap_or(0);
                let current = std::mem::replace(&mut self.state.project, default_project());
                let session = &mut self.session;
                let state = &mut self.state;
                let textures = &mut self.textures;
                let library_cache = &mut self.library_cache;
                match self
                    .history
                    .pop_redo_with_transition(current, |transition| {
                        if let Some(position) = timeline_position {
                            session.restore_timeline_history_position(position);
                        }
                        match transition {
                            crate::state::HistoryTransition::Full { from, to } => {
                                session.reconcile_after_history(from, to);
                                session.restore_history_pivot(pivot_state, to);
                                if changes_project {
                                    let previous_revision = (document, state.render_revision());
                                    state.mark_dirty();
                                    textures.restore_history(
                                        from,
                                        to,
                                        previous_revision,
                                        (document, state.render_revision()),
                                    );
                                }
                            }
                            crate::state::HistoryTransition::Layers { before_patch, to } => {
                                session.reconcile_with(to);
                                session.restore_history_pivot(pivot_state, to);
                                if changes_project {
                                    let previous_revision = (document, state.render_revision());
                                    if before_patch.has_asset_changes() {
                                        let (delta, touches_named_or_filed) =
                                            raw_graphics_delta_from_patch(before_patch, to);
                                        if touches_named_or_filed
                                            || !library_cache
                                                .adjust_collapsed_graphics_count(document, delta)
                                        {
                                            state.mark_dirty();
                                        } else {
                                            state.mark_raw_graphics_dirty();
                                        }
                                    } else {
                                        state.mark_render_dirty();
                                    }
                                    let changed_timelines = before_patch.changed_timeline_ids();
                                    let edited_q0rgs: Vec<u16> =
                                        changed_timelines.iter().copied().collect();
                                    library_cache.invalidate_preview_bounds_for_q0rgs(
                                        to,
                                        document,
                                        &edited_q0rgs,
                                    );
                                    textures.restore_history_scoped(
                                        to,
                                        &before_patch.changed_asset_ids(),
                                        &changed_timelines,
                                        previous_revision,
                                        (document, state.render_revision()),
                                    );
                                }
                            }
                            crate::state::HistoryTransition::SelectionOnly(to) => {
                                session.reconcile_after_history(to, to);
                                session.restore_history_pivot(pivot_state, to);
                            }
                        }
                    }) {
                    Ok(next) => {
                        self.history.set_undo_pivot_state(before_pivot);
                        if timeline_position.is_some() {
                            self.history.set_undo_timeline_position(before);
                        }
                        self.state.project = next;
                        ctx.request_repaint();
                        self.session.status = "redo".to_string();
                    }
                    Err(current) => {
                        self.state.project = current;
                        self.session.status = "nothing to redo".to_string();
                    }
                }
                self.perf.record(
                    crate::perf::PerfSpan::HistoryTransition,
                    history_started.elapsed(),
                );
            }
            Action::FastPreview(current_scene_only) => {
                crate::fast_preview::start(self, ctx, current_scene_only);
            }
            Action::SelectTool(tool) => {
                // On a raster layer the drawing tools mean their raster kin.
                if let Some(raster) = crate::raster::raster_kin(self, tool) {
                    crate::raster::pick_tool(self, raster);
                    return;
                }
                self.plugins.active_tool = None;
                self.session.tools3d.leave();
                crate::raster::select::let_go(self);
                self.session.raster.leave();
                if !crate::text_tool::finish_edit(self) {
                    return;
                }
                // Subselect anchors are editor control points, not a partial raw-fill
                // selection. Once Subselect is left, promote them to the containing
                // raw path so Select/Free Transform gets the same whole-path semantics
                // as a normal click instead of closing an open stroke into a fake fill.
                if self.session.current_tool == Tool::Subselect && tool != Tool::Subselect {
                    if let Selection::SubselectPoints { path, .. } = self.session.selection.clone()
                    {
                        self.session.selection = Selection::Path {
                            q0rg_id: path.q0rg_id,
                            layer_id: path.layer_id,
                            placement_idx: path.placement_idx,
                            path_idx: path.path_idx,
                        };
                    }
                }
                if tool != self.session.current_tool {
                    crate::tools::force_settle_pending_raw_edit(self);
                }
                self.session.current_tool = tool;
                self.session.tool_state = ToolState::Idle;
                self.session.status = format!("tool: {}", tool.label());
            }
            Action::TogglePlay => {
                self.session.pending_timeline_frame = None;
                let wants_play = !self.session.playing;
                self.session.playing = wants_play;
                self.session.last_tick = Instant::now();
                if wants_play {
                    if let Some(&(true, start, end)) = self
                        .session
                        .preview_loop_ranges
                        .get(&self.session.current_q0rg_id)
                    {
                        let total = self
                            .state
                            .project
                            .q0rgs
                            .iter()
                            .find(|q| q.q0rg_id == self.session.current_q0rg_id)
                            .map(|q| q.frame_count.max(1))
                            .unwrap_or(1);
                        let start = start.min(total - 1);
                        let end = end.max(start).min(total - 1);
                        if self.session.current_frame < start || self.session.current_frame > end {
                            self.session.current_frame = start;
                        }
                    }
                    self.initialize_preview_q0lang_if_needed();
                    self.session.preview_audio_resync_needed = false;
                    if self.session.playing {
                        self.session.status = "playing".to_string();
                        if let Err(error) = self.refresh_audio_playback() {
                            self.session.status = format!("playing; audio warning: {error}");
                        }
                    } else {
                        if let Some(audio) = self.audio_playback.as_ref() {
                            audio.set_playing(false);
                        }
                        self.session.status = "stopped by frame code".to_string();
                    }
                } else {
                    if let Some(audio) = self.audio_playback.as_ref() {
                        audio.set_playing(false);
                    }
                    self.session.status = "paused".to_string();
                }
            }
            Action::ToggleStageOnly => {
                self.stage_only = !self.stage_only;
                self.stage_only_since = Some(Instant::now());
                ctx.request_repaint();
            }
            Action::ToggleFullscreen => {
                let on = ctx.input(|input| input.viewport().fullscreen.unwrap_or(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!on));
            }
            Action::ToggleTimeline => {
                self.workspace_layout
                    .toggle(crate::workspace::Panel::Timeline);
            }
            Action::OpenFramePicker => self.workspace_layout.open_frame_picker(ctx),
            Action::StrokesToOwnLayer => {
                let q0rg_id = self.session.current_q0rg_id;
                let layer_id = self.session.current_layer_id;
                if self.state.project.layer_is_locked(q0rg_id, layer_id) {
                    self.session.status = "layer is locked".to_string();
                    return;
                }
                let before = self.state.project.clone();
                match crate::split_layers::strokes_to_own_layer(
                    &mut self.state.project,
                    q0rg_id,
                    layer_id,
                ) {
                    Ok(lines) => {
                        self.history.snapshot_with_session(&before, &self.session);
                        self.session.selection = Selection::None;
                        self.session.current_layer_id = lines;
                        self.textures.invalidate();
                        self.state.mark_dirty();
                        self.session.status = "Lines moved to their own layer".to_string();
                    }
                    Err(error) => self.session.status = error,
                }
            }
            Action::ToggleSnap => {
                self.settings.aids.snap = !self.settings.aids.snap;
                self.settings.save();
                self.session.status = if self.settings.aids.snap {
                    "snapping on".to_string()
                } else {
                    "snapping off".to_string()
                };
            }
            Action::ToggleOutlineMode => {
                self.session.outline_mode = !self.session.outline_mode;
                self.session.status = if self.session.outline_mode {
                    "outline mode on".to_string()
                } else {
                    "outline mode off".to_string()
                };
            }
            Action::FirstFrame => self.go_to_frame(0),
            Action::PreviousFrame => {
                self.go_to_frame(self.session.current_frame.saturating_sub(1));
            }
            Action::NextFrame => {
                self.go_to_frame(self.session.current_frame.saturating_add(1));
            }
            Action::LastFrame => self.go_to_frame(u16::MAX),
            Action::InsertFrame => {
                if self.camera_track_is_selected() {
                    self.insert_camera_frame_smart();
                } else {
                    self.insert_frame_smart();
                }
            }
            Action::InsertKeyframe => {
                if crate::frame_edit::is_transforming(self) {
                    crate::frame_edit::key_held_gesture(self, true);
                } else if !held_object_layers(
                    &self.session.tool_state,
                    self.session.current_q0rg_id,
                )
                .is_empty()
                {
                    self.key_held_objects(true);
                } else if let Some(selection) =
                    self.session.timeline_rig_key_selection.filter(|selection| {
                        selection.q0rg_id == self.session.current_q0rg_id
                            && matches!(&self.session.selection, Selection::None)
                    })
                {
                    if self.layer_refuses_timeline_edits(selection.q0rg_id, selection.layer_id) {
                        self.session.status = ROOM_READ_ONLY.to_string();
                        return;
                    }
                    let before = self.state.project.clone();
                    if crate::timeline_edit::insert_rig_key_for_layer(
                        &mut self.state.project,
                        selection.q0rg_id,
                        selection.layer_id,
                        selection.frame,
                    ) {
                        self.history.snapshot_with_session(&before, &self.session);
                        self.state.mark_dirty();
                        self.session.current_layer_id = selection.layer_id;
                        self.session.current_frame = selection.frame;
                        self.session.pending_timeline_frame = None;
                        self.session.status = format!(
                            "inserted rig key at frame {} without changing artwork keys",
                            u32::from(selection.frame) + 1
                        );
                    } else {
                        self.session.status = "no rig values are bound to this layer".to_string();
                    }
                } else if self.camera_track_is_selected() {
                    self.insert_camera_keyframe_smart();
                } else if self.session.pending_timeline_frame.is_none()
                    && self.timeline_selection_is_multi()
                {
                    self.materialize_timeline_selection();
                } else if self.current_layer_is_folder() {
                    self.session.status = "folders cannot contain keyframes".to_string();
                } else {
                    self.insert_keyframe_smart();
                }
            }
            Action::InsertBlankKeyframe => {
                if self
                    .session
                    .timeline_rig_key_selection
                    .is_some_and(|selection| {
                        selection.q0rg_id == self.session.current_q0rg_id
                            && matches!(&self.session.selection, Selection::None)
                    })
                {
                    self.session.status = "rig tracks cannot contain blank keyframes".to_string();
                } else if self.camera_track_is_selected() {
                    self.session.status = "camera track cannot contain blank keyframes".to_string();
                } else if self.session.pending_timeline_frame.is_none()
                    && self.timeline_selection_is_multi()
                {
                    self.blank_timeline_selection();
                } else if self.current_layer_is_folder() {
                    self.session.status = "folders cannot contain keyframes".to_string();
                } else {
                    self.insert_blank_keyframe_smart();
                }
            }
            Action::AddLayer => {
                let q0rg_id = self.session.current_q0rg_id;
                let selected_id = self.session.current_layer_id;
                let (insert_at, parent_folder_id) = {
                    let Some(q0rg) = self
                        .state
                        .project
                        .q0rgs
                        .iter()
                        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                    else {
                        return;
                    };
                    match q0rg
                        .layers
                        .iter()
                        .position(|layer| layer.layer_id == selected_id)
                    {
                        Some(index) => {
                            let metadata = self.state.project.layer_metadata(q0rg_id, selected_id);
                            if metadata.kind == LayerKind::Folder {
                                let (_, end) = self
                                    .layer_row_block_range(q0rg_id, selected_id)
                                    .unwrap_or((index, index + 1));
                                (end, metadata.parent_folder_id)
                            } else if metadata.kind == LayerKind::Mask {
                                (index, metadata.parent_folder_id)
                            } else {
                                (index + 1, metadata.parent_folder_id)
                            }
                        }
                        None => (q0rg.layers.len(), None),
                    }
                };
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                let Some(q0rg) = self
                    .state
                    .project
                    .q0rgs
                    .iter_mut()
                    .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                else {
                    return;
                };
                let next_id = q0rg
                    .layers
                    .iter()
                    .map(|layer| layer.layer_id)
                    .max()
                    .unwrap_or(0)
                    .saturating_add(1)
                    .max(1);
                q0rg.layers.insert(
                    insert_at.min(q0rg.layers.len()),
                    Layer {
                        layer_id: next_id,
                        timeline_frame_count: None,
                        name: format!("Layer {next_id}"),
                        explicit_keyframes: vec![0],
                        placements: Vec::new(),
                    },
                );
                if parent_folder_id.is_some() {
                    self.state.project.layer_metadata.insert(
                        LayerKey::new(q0rg_id, next_id),
                        LayerMetadata {
                            kind: LayerKind::Normal,
                            parent_folder_id,
                            mask_layer_id: None,
                            collapsed: false,
                            hidden: false,
                            locked: false,
                            mask_preview: false,
                            raster: false,
                            fx: Default::default(),
                        },
                    );
                }
                self.session.current_layer_id = next_id;
                self.state.mark_dirty();
                self.session.status = "layer added".to_string();
            }
            Action::AddLayerFolder => {
                let q0rg_id = self.session.current_q0rg_id;
                let selected_id = self.session.current_layer_id;
                if self.state.project.layer_is_folder(q0rg_id, selected_id)
                    && self.state.project.layer_folder_depth(q0rg_id, selected_id)
                        >= q0s_format::v2::MAX_LAYER_FOLDER_NESTING_DEPTH
                {
                    self.session.status = "maximum layer folder nesting depth reached".to_string();
                    return;
                }
                let (insert_at, parent_folder_id) = {
                    let Some(q0rg) = self
                        .state
                        .project
                        .q0rgs
                        .iter()
                        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                    else {
                        return;
                    };
                    match q0rg
                        .layers
                        .iter()
                        .position(|layer| layer.layer_id == selected_id)
                    {
                        Some(index) => {
                            let metadata = self.state.project.layer_metadata(q0rg_id, selected_id);
                            if metadata.kind == LayerKind::Folder {
                                (index, Some(selected_id))
                            } else {
                                (index + 1, metadata.parent_folder_id)
                            }
                        }
                        None => (q0rg.layers.len(), None),
                    }
                };
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                let Some(q0rg) = self
                    .state
                    .project
                    .q0rgs
                    .iter_mut()
                    .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                else {
                    return;
                };
                let next_id = q0rg
                    .layers
                    .iter()
                    .map(|layer| layer.layer_id)
                    .max()
                    .unwrap_or(0)
                    .saturating_add(1)
                    .max(1);
                q0rg.layers.insert(
                    insert_at.min(q0rg.layers.len()),
                    Layer {
                        layer_id: next_id,
                        timeline_frame_count: None,
                        name: format!("Folder {next_id}"),
                        explicit_keyframes: Vec::new(),
                        placements: Vec::new(),
                    },
                );
                self.state.project.layer_metadata.insert(
                    LayerKey::new(q0rg_id, next_id),
                    LayerMetadata {
                        kind: LayerKind::Folder,
                        parent_folder_id,
                        mask_layer_id: None,
                        collapsed: false,
                        hidden: false,
                        locked: false,
                        mask_preview: false,
                        raster: false,
                        fx: Default::default(),
                    },
                );
                self.session.current_layer_id = next_id;
                self.state.mark_dirty();
                self.session.status = "layer folder added".to_string();
            }
            Action::AddLayerMask => {
                let q0rg_id = self.session.current_q0rg_id;
                let target_layer_id = self.session.current_layer_id;
                let Some(q0rg) = self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                else {
                    return;
                };
                let Some(target_index) = q0rg
                    .layers
                    .iter()
                    .position(|layer| layer.layer_id == target_layer_id)
                else {
                    return;
                };
                if self.state.project.layer_is_folder(q0rg_id, target_layer_id) {
                    self.session.status = "select a keyed layer to mask".to_string();
                    return;
                }
                let target_metadata = self.state.project.layer_metadata(q0rg_id, target_layer_id);
                let parent_folder_id = target_metadata.parent_folder_id;
                let next_id = q0rg
                    .layers
                    .iter()
                    .map(|layer| layer.layer_id)
                    .max()
                    .unwrap_or(0)
                    .saturating_add(1)
                    .max(1);
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                let Some(q0rg) = self
                    .state
                    .project
                    .q0rgs
                    .iter_mut()
                    .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                else {
                    return;
                };
                q0rg.layers.insert(
                    (target_index + 1).min(q0rg.layers.len()),
                    Layer {
                        layer_id: next_id,
                        timeline_frame_count: None,
                        name: format!("Mask {next_id}"),
                        explicit_keyframes: vec![0],
                        placements: Vec::new(),
                    },
                );
                self.state.project.layer_metadata.insert(
                    LayerKey::new(q0rg_id, next_id),
                    LayerMetadata {
                        kind: LayerKind::Mask,
                        parent_folder_id,
                        mask_layer_id: None,
                        collapsed: false,
                        hidden: false,
                        locked: false,
                        mask_preview: false,
                        raster: false,
                        fx: Default::default(),
                    },
                );
                self.state.project.layer_metadata.insert(
                    LayerKey::new(q0rg_id, target_layer_id),
                    LayerMetadata {
                        mask_layer_id: Some(next_id),
                        ..target_metadata
                    },
                );
                self.session.current_layer_id = next_id;
                self.state.mark_dirty();
                self.session.status =
                    "mask layer added: draw its shape, then lock it to see the masking".to_string();
            }
            Action::RenameLayer(q0rg_id, layer_id, requested_name) => {
                let name = requested_name.trim().to_string();
                if name.is_empty() {
                    self.session.status = "layer name cannot be empty".to_string();
                    return;
                }
                if name.len() > usize::from(u16::MAX) {
                    self.session.status = "layer name is too long".to_string();
                    return;
                }
                let Some(current_name) = self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q| q.q0rg_id == q0rg_id)
                    .and_then(|q| q.layers.iter().find(|layer| layer.layer_id == layer_id))
                    .map(|layer| layer.name.as_str())
                else {
                    self.session.status = "layer no longer exists".to_string();
                    return;
                };
                if current_name == name {
                    self.session.status = "layer name unchanged".to_string();
                    return;
                }
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                if let Some(layer) = self
                    .state
                    .project
                    .q0rgs
                    .iter_mut()
                    .find(|q| q.q0rg_id == q0rg_id)
                    .and_then(|q| q.layers.iter_mut().find(|layer| layer.layer_id == layer_id))
                {
                    layer.name = name.clone();
                    self.state.mark_dirty();
                    self.session.status = format!("renamed layer to {name}");
                }
            }
            Action::MoveLayer(q0rg_id, layer_id, direction) => {
                self.move_layer_block(q0rg_id, layer_id, direction);
            }
            Action::DropLayer(q0rg_id, layer_id, target) => {
                self.drop_layer(q0rg_id, layer_id, target);
            }
            Action::DropLayers(q0rg_id, layer_ids, target) => {
                self.drop_layer_group(q0rg_id, &layer_ids, target);
            }
            Action::MoveTimelineFrames(selection, target_layer_id, target_frame) => {
                if self.timeline_selection_touches_locked_layer(selection)
                    || self
                        .layer_refuses_timeline_edits(self.session.current_q0rg_id, target_layer_id)
                {
                    self.session.status = ROOM_READ_ONLY.to_string();
                    return;
                }
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                if let Some(moved) = crate::timeline_edit::move_frames(
                    &mut self.state.project,
                    self.session.current_q0rg_id,
                    selection,
                    target_layer_id,
                    target_frame,
                ) {
                    self.session.timeline_selection = Some(moved);
                    self.session.timeline_layer_selection = None;
                    self.session.current_layer_id = moved.anchor_layer_id;
                    self.session.current_frame = moved.anchor_frame;
                    self.session.pending_timeline_frame = None;
                    self.state.mark_dirty();
                    self.session.status = "moved frames".to_string();
                } else {
                    self.session.status = "could not move frames".to_string();
                }
            }
            Action::MoveRigTimelineKey(selection, target_frame) => {
                if selection.q0rg_id != self.session.current_q0rg_id
                    || self.layer_refuses_timeline_edits(selection.q0rg_id, selection.layer_id)
                {
                    self.session.status = "that rig track can't be moved from here".to_string();
                    return;
                }
                let before = self.state.project.clone();
                if crate::timeline_edit::move_rig_key_for_layer(
                    &mut self.state.project,
                    selection.q0rg_id,
                    selection.layer_id,
                    selection.frame,
                    target_frame,
                ) {
                    self.history.snapshot_with_session(&before, &self.session);
                    self.state.mark_dirty();
                    self.session.timeline_rig_key_selection = Some(TimelineRigKeySelection {
                        frame: target_frame,
                        ..selection
                    });
                    self.session.current_layer_id = selection.layer_id;
                    self.session.current_frame = target_frame;
                    self.session.pending_timeline_frame = None;
                    self.session.status =
                        format!("moved rig key to frame {}", u32::from(target_frame) + 1);
                } else {
                    self.session.status =
                        "could not move rig key; destination already has a key".to_string();
                }
            }
            Action::MoveCameraFrames(selection, target_frame) => {
                self.move_camera_frames(selection, target_frame);
            }
            Action::IndentLayer(q0rg_id, layer_id) => {
                self.indent_layer(q0rg_id, layer_id);
            }
            Action::OutdentLayer(q0rg_id, layer_id) => {
                self.outdent_layer(q0rg_id, layer_id);
            }
            Action::ToggleLayerFolder(q0rg_id, layer_id) => {
                let key = LayerKey::new(q0rg_id, layer_id);
                let metadata = self.state.project.layer_metadata(q0rg_id, layer_id);
                if !matches!(metadata.kind, LayerKind::Folder | LayerKind::Mask) {
                    return;
                }
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                self.state.project.layer_metadata.insert(
                    key,
                    LayerMetadata {
                        collapsed: !metadata.collapsed,
                        ..metadata
                    },
                );
                self.state.mark_dirty();
                self.session.status = if metadata.collapsed {
                    if metadata.kind == LayerKind::Mask {
                        "masked layers shown"
                    } else {
                        "folder expanded"
                    }
                } else {
                    if metadata.kind == LayerKind::Mask {
                        "masked layers hidden"
                    } else {
                        "folder collapsed"
                    }
                }
                .to_string();
            }
            Action::ToggleLayerVisibility(q0rg_id, layer_id) => {
                if self.undo_others_by_click(
                    q0rg_id,
                    layer_id,
                    crate::layer_flags::LayerFlag::Hidden,
                ) {
                    return;
                }
                if let Some(folder) =
                    (!self.own_layer_flag(q0rg_id, layer_id, crate::layer_flags::LayerFlag::Hidden))
                        .then(|| {
                            self.folder_setting_layer_flag(
                                q0rg_id,
                                layer_id,
                                crate::layer_flags::LayerFlag::Hidden,
                            )
                        })
                        .flatten()
                {
                    self.session.status = format!(
                        "hidden by its folder \"{}\"; show the folder to show it",
                        self.layer_name(q0rg_id, folder)
                    );
                    return;
                }
                let exists = self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                    .is_some_and(|q0rg| q0rg.layers.iter().any(|layer| layer.layer_id == layer_id));
                if !exists {
                    return;
                }
                let metadata = self.state.project.layer_metadata(q0rg_id, layer_id);
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                self.state.project.layer_metadata.insert(
                    LayerKey::new(q0rg_id, layer_id),
                    LayerMetadata {
                        hidden: !metadata.hidden,
                        ..metadata
                    },
                );
                self.session.selection = Selection::None;
                self.state.mark_dirty();
                self.session.status = if metadata.kind == LayerKind::Mask {
                    if metadata.hidden {
                        "masked layers shown"
                    } else {
                        "masked layers hidden"
                    }
                } else if metadata.hidden {
                    "layer shown"
                } else {
                    "layer hidden"
                }
                .to_string();
            }
            Action::ToggleLayerLock(q0rg_id, layer_id) => {
                if self.undo_others_by_click(
                    q0rg_id,
                    layer_id,
                    crate::layer_flags::LayerFlag::Locked,
                ) {
                    return;
                }
                if let Some(folder) =
                    (!self.own_layer_flag(q0rg_id, layer_id, crate::layer_flags::LayerFlag::Locked))
                        .then(|| {
                            self.folder_setting_layer_flag(
                                q0rg_id,
                                layer_id,
                                crate::layer_flags::LayerFlag::Locked,
                            )
                        })
                        .flatten()
                {
                    self.session.status = format!(
                        "locked by its folder \"{}\"; unlock the folder to unlock it",
                        self.layer_name(q0rg_id, folder)
                    );
                    return;
                }
                let exists = self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                    .is_some_and(|q0rg| q0rg.layers.iter().any(|layer| layer.layer_id == layer_id));
                if !exists {
                    return;
                }
                let metadata = self.state.project.layer_metadata(q0rg_id, layer_id);
                // In a room a lock is yours alone; a lock already saved in
                // the shared document still unlocks for everyone.
                if !metadata.locked {
                    let tab = self.active_project_tab_id();
                    if let Some(locked) = self.online.toggle_local_lock(tab, q0rg_id, layer_id) {
                        self.follow_mask_lock(q0rg_id, layer_id, locked);
                        self.session.selection = Selection::None;
                        self.session.status = if locked {
                            "layer locked for you; nobody else in the room is affected"
                        } else {
                            "layer unlocked"
                        }
                        .to_string();
                        return;
                    }
                }
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                self.state.project.layer_metadata.insert(
                    LayerKey::new(q0rg_id, layer_id),
                    LayerMetadata {
                        locked: !metadata.locked,
                        ..metadata
                    },
                );
                self.session.selection = Selection::None;
                self.state.mark_dirty();
                let mask = self.follow_mask_lock(q0rg_id, layer_id, !metadata.locked);
                self.session.status = match (mask, metadata.locked) {
                    (true, false) => "mask locked: it now cuts what it masks",
                    (true, true) => "mask unlocked: its shape shows again for drawing",
                    (false, true) => "layer unlocked",
                    (false, false) => "layer locked",
                }
                .to_string();
            }
            Action::ToggleLayerOutline(q0rg_id, layer_id) => {
                if self.undo_others_by_click(
                    q0rg_id,
                    layer_id,
                    crate::layer_flags::LayerFlag::Outline,
                ) {
                    return;
                }
                let exists = self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                    .is_some_and(|q0rg| q0rg.layers.iter().any(|layer| layer.layer_id == layer_id));
                if !exists {
                    return;
                }
                let key = (q0rg_id, layer_id);
                let enabled = if self.session.outline_layers.remove(&key) {
                    false
                } else {
                    self.session.outline_layers.insert(key);
                    true
                };
                self.session.status = if enabled {
                    "layer outline enabled"
                } else {
                    "layer outline disabled"
                }
                .to_string();
            }
            Action::ToggleMaskArtworkVisibility(q0rg_id, layer_id) => {
                let is_mask = self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                    .is_some_and(|q0rg| q0rg.layers.iter().any(|layer| layer.layer_id == layer_id))
                    && self.state.project.layer_metadata(q0rg_id, layer_id).kind == LayerKind::Mask;
                if !is_mask {
                    return;
                }
                let hidden = !self
                    .state
                    .project
                    .layer_metadata(q0rg_id, layer_id)
                    .mask_preview;
                self.set_mask_preview(q0rg_id, layer_id, hidden);
                self.session.status = if hidden {
                    "mask preview enabled; source artwork hidden"
                } else {
                    "mask editing enabled; source and contents shown"
                }
                .to_string();
            }
            Action::ToggleAllLayerVisibility(q0rg_id) => {
                self.toggle_all_layer_flags(q0rg_id, crate::layer_flags::LayerFlag::Hidden, None);
            }
            Action::ToggleOtherLayerVisibility(q0rg_id, layer_id) => {
                self.toggle_all_layer_flags(
                    q0rg_id,
                    crate::layer_flags::LayerFlag::Hidden,
                    Some(layer_id),
                );
            }
            Action::ShowAllLayers(q0rg_id) => {
                self.clear_all_layer_flags(q0rg_id, crate::layer_flags::LayerFlag::Hidden);
            }
            Action::ToggleOtherLayerLocks(q0rg_id, layer_id) => {
                self.toggle_all_layer_flags(
                    q0rg_id,
                    crate::layer_flags::LayerFlag::Locked,
                    Some(layer_id),
                );
            }
            Action::ToggleOtherLayerOutlines(q0rg_id, layer_id) => {
                self.toggle_all_layer_flags(
                    q0rg_id,
                    crate::layer_flags::LayerFlag::Outline,
                    Some(layer_id),
                );
            }
            Action::UnlockAllLayers(q0rg_id) => {
                self.clear_all_layer_flags(q0rg_id, crate::layer_flags::LayerFlag::Locked);
            }
            Action::PaintLayerFlag(q0rg_id, layer_id, flag, on, first) => {
                self.paint_layer_flag(q0rg_id, layer_id, flag, on, first);
            }
            Action::ToggleAllLayerOutlines(q0rg_id) => {
                let Some(q0rg) = self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                else {
                    return;
                };
                let layer_ids: Vec<_> = q0rg
                    .layers
                    .iter()
                    .filter(|layer| !self.state.project.layer_is_folder(q0rg_id, layer.layer_id))
                    .map(|layer| layer.layer_id)
                    .collect();
                if layer_ids.is_empty() {
                    return;
                }
                let enable = layer_ids
                    .iter()
                    .any(|id| !self.session.outline_layers.contains(&(q0rg_id, *id)));
                self.session.outline_layers.retain(|(id, _)| *id != q0rg_id);
                if enable {
                    self.session
                        .outline_layers
                        .extend(layer_ids.into_iter().map(|id| (q0rg_id, id)));
                }
                self.session.status = if enable {
                    "all layer outlines enabled"
                } else {
                    "all layer outlines disabled"
                }
                .to_string();
            }
            Action::ToggleAllLayerLocks(q0rg_id) => {
                self.toggle_all_layer_flags(q0rg_id, crate::layer_flags::LayerFlag::Locked, None);
            }
            Action::DeleteLayer(q0rg_id, layer_id) => {
                self.request_layer_delete(q0rg_id, layer_id);
            }
            Action::SetLayerParent(q0rg_id, layer_id, parent) => {
                let before = self.state.project.clone();
                match q0s_format::parenting::set_parent(
                    &mut self.state.project,
                    q0rg_id,
                    layer_id,
                    parent,
                ) {
                    Ok(()) if self.state.project != before => {
                        self.history.snapshot_with_session(&before, &self.session);
                        self.state.mark_dirty();
                        self.textures.invalidate();
                        let name = |id: u16| {
                            if id == q0s_format::parenting::CAMERA_LAYER {
                                return "Camera".to_string();
                            }
                            self.state
                                .project
                                .q0rgs
                                .iter()
                                .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                                .and_then(|q0rg| {
                                    q0rg.layers.iter().find(|layer| layer.layer_id == id)
                                })
                                .map_or_else(|| format!("layer {id}"), |layer| layer.name.clone())
                        };
                        self.session.status = match parent {
                            Some(parent) => {
                                format!("{} now follows {}", name(layer_id), name(parent))
                            }
                            None => format!("{} has no parent", name(layer_id)),
                        };
                    }
                    Ok(()) => {}
                    Err(error) => {
                        self.state.project = before;
                        self.session.status = format!("layer parent: {error}");
                    }
                }
            }
            Action::AddQ0rg => {
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                let next_id = self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .map(|q| q.q0rg_id)
                    .max()
                    .unwrap_or(0)
                    + 1;
                let symbol_name =
                    unique_symbol_name(&self.state.project, &format!("Symbol {next_id}"), None);
                self.state.project.q0rgs.push(Q0rg {
                    q0rg_id: next_id,
                    name: symbol_name,
                    frame_count: 24,
                    script: String::new(),
                    layers: vec![Layer {
                        layer_id: 1,
                        timeline_frame_count: None,
                        name: "Layer 1".to_string(),
                        explicit_keyframes: vec![0],
                        placements: Vec::new(),
                    }],
                });
                self.session.selection = Selection::Q0rg(next_id);
                self.state.mark_dirty();
                self.session.status = "Symbol created".to_string();
            }
            Action::AddScene => {
                let Some(q0rg_id) = self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .map(|q0rg| q0rg.q0rg_id)
                    .max()
                    .unwrap_or(0)
                    .checked_add(1)
                else {
                    self.session.status = "scene id limit reached".to_string();
                    return;
                };
                let scenes = self.state.project.scenes();
                let Some(scene_id) = scenes
                    .iter()
                    .map(|scene| scene.scene_id)
                    .max()
                    .unwrap_or(0)
                    .checked_add(1)
                else {
                    self.session.status = "scene id limit reached".to_string();
                    return;
                };
                let scene_number = scenes.len() + 1;
                let name =
                    unique_symbol_name(&self.state.project, &format!("Scene {scene_number}"), None);
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                if self.state.project.runtime.scenes.is_empty() {
                    self.state.project.runtime.scenes = self.state.project.scenes();
                }
                self.state.project.q0rgs.push(Q0rg {
                    q0rg_id,
                    name: name.clone(),
                    frame_count: 24,
                    script: String::new(),
                    layers: vec![Layer {
                        layer_id: 1,
                        timeline_frame_count: None,
                        name: "Layer 1".to_string(),
                        explicit_keyframes: vec![0],
                        placements: Vec::new(),
                    }],
                });
                self.state.project.runtime.scenes.push(ProjectScene {
                    scene_id,
                    q0rg_id,
                    name: name.clone(),
                });
                self.session.current_q0rg_id = q0rg_id;
                self.session.current_layer_id = 1;
                self.session.current_frame = 0;
                self.session.pending_timeline_frame = None;
                self.session.timeline_selection = None;
                self.session.timeline_cell_selection = None;
                self.session.timeline_layer_selection = None;
                self.session.camera_track_selected = false;
                self.session.camera_timeline_selection = None;
                self.session.camera_frame_drag = None;
                self.session.timeline_frame_drag = None;
                self.session.timeline_rig_key_selection = None;
                self.session.timeline_rig_key_drag = None;
                self.session.timeline_layer_drag = None;
                self.session.selection = Selection::None;
                self.session.breadcrumb.clear();
                self.session.edit_in_place.clear();
                self.session.playing = false;
                self.session.frame_script_editor = None;
                self.session.reset_q0lang_preview();
                self.session.scene_rename = Some(SceneRename {
                    scene_id,
                    draft: name,
                    focus_requested: true,
                });
                self.state.mark_dirty();
                self.session.status = "scene created".to_string();
            }
            Action::SwitchScene(scene_id) => {
                let Some(scene) = self
                    .state
                    .project
                    .scenes()
                    .into_iter()
                    .find(|scene| scene.scene_id == scene_id)
                else {
                    self.session.status = "scene no longer exists".to_string();
                    return;
                };
                let Some(q0rg) = self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == scene.q0rg_id)
                else {
                    self.session.status = "scene timeline no longer exists".to_string();
                    return;
                };
                if self.session.current_q0rg_id == scene.q0rg_id
                    && self.session.breadcrumb.is_empty()
                {
                    return;
                }
                let layer_id = q0rg
                    .layers
                    .iter()
                    .find(|layer| {
                        !self
                            .state
                            .project
                            .layer_is_folder(q0rg.q0rg_id, layer.layer_id)
                    })
                    .or_else(|| q0rg.layers.first())
                    .map(|layer| layer.layer_id)
                    .unwrap_or(1);
                self.session.current_q0rg_id = scene.q0rg_id;
                self.session.current_layer_id = layer_id;
                self.session.current_frame = 0;
                self.session.pending_timeline_frame = None;
                self.session.timeline_selection = None;
                self.session.timeline_cell_selection = None;
                self.session.timeline_layer_selection = None;
                self.session.camera_track_selected = false;
                self.session.camera_timeline_selection = None;
                self.session.camera_frame_drag = None;
                self.session.timeline_frame_drag = None;
                self.session.timeline_rig_key_selection = None;
                self.session.timeline_rig_key_drag = None;
                self.session.timeline_layer_drag = None;
                self.session.selection = Selection::None;
                self.session.breadcrumb.clear();
                self.session.edit_in_place.clear();
                self.session.playing = false;
                self.session.scene_rename = None;
                if self
                    .session
                    .frame_script_editor
                    .as_ref()
                    .is_some_and(|editor| editor.q0rg_id != scene.q0rg_id)
                {
                    self.session.frame_script_editor = None;
                }
                self.session.reset_q0lang_preview();
                self.session.status = format!("scene: {}", scene.name);
            }
            Action::RenameScene(scene_id, requested_name) => {
                let name = requested_name.trim();
                if name.is_empty() {
                    self.session.status = "scene name cannot be empty".to_string();
                    return;
                }
                if name.len() > usize::from(u16::MAX) {
                    self.session.status = "scene name is too long".to_string();
                    return;
                }
                if name.chars().any(char::is_control) {
                    self.session.status = "scene name contains invalid characters".to_string();
                    return;
                }
                let Some(scene) = self
                    .state
                    .project
                    .scenes()
                    .into_iter()
                    .find(|scene| scene.scene_id == scene_id)
                else {
                    self.session.status = "scene no longer exists".to_string();
                    return;
                };
                let name = unique_symbol_name(&self.state.project, name, Some(scene.q0rg_id));
                if scene.name == name {
                    self.session.scene_rename = None;
                    return;
                }
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                if self.state.project.runtime.scenes.is_empty() {
                    self.state.project.runtime.scenes = self.state.project.scenes();
                }
                if let Some(scene) = self
                    .state
                    .project
                    .runtime
                    .scenes
                    .iter_mut()
                    .find(|scene| scene.scene_id == scene_id)
                {
                    scene.name = name.clone();
                    if let Some(q0rg) = self
                        .state
                        .project
                        .q0rgs
                        .iter_mut()
                        .find(|q0rg| q0rg.q0rg_id == scene.q0rg_id)
                    {
                        q0rg.name = name.clone();
                    }
                }
                self.session.scene_rename = None;
                self.state.mark_dirty();
                self.session.status = format!("renamed scene to {name}");
            }
            Action::DeleteScene(scene_id) => {
                let scenes = self.state.project.scenes();
                let Some(scene) = scenes.iter().find(|scene| scene.scene_id == scene_id) else {
                    self.session.status = "scene no longer exists".to_string();
                    return;
                };
                if scenes.len() == 1 {
                    self.session.status = "the project needs at least one scene".to_string();
                    return;
                }
                self.pending_q0rg_delete =
                    Some((scene.q0rg_id, self.q0rg_reference_count(scene.q0rg_id)));
            }
            Action::RenameLibraryItem(item, requested_name) => {
                let name = requested_name.trim().to_string();
                if name.is_empty() {
                    self.session.status = "name cannot be empty".to_string();
                    return;
                }
                if name.len() > usize::from(u16::MAX) {
                    self.session.status = "name is too long".to_string();
                    return;
                }

                match item {
                    LibraryItem::Q0rg(q0rg_id) => {
                        let Some(current_name) = self
                            .state
                            .project
                            .q0rgs
                            .iter()
                            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                            .map(|q0rg| q0rg.name.clone())
                        else {
                            self.session.status = "symbol no longer exists".to_string();
                            return;
                        };
                        let name = unique_symbol_name(&self.state.project, &name, Some(q0rg_id));
                        if current_name == name {
                            self.session.status = "symbol name unchanged".to_string();
                            return;
                        }
                        self.history
                            .snapshot_with_session(&self.state.project, &self.session);
                        if let Some(q0rg) = self
                            .state
                            .project
                            .q0rgs
                            .iter_mut()
                            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                        {
                            q0rg.name = name.clone();
                        }
                        if let Some(scene) = self
                            .state
                            .project
                            .runtime
                            .scenes
                            .iter_mut()
                            .find(|scene| scene.q0rg_id == q0rg_id)
                        {
                            scene.name = name.clone();
                        }
                        self.state.mark_dirty();
                        self.session.status = format!("renamed symbol to {name}");
                    }
                    LibraryItem::Asset(asset_id) => {
                        let Some(asset) = self
                            .state
                            .project
                            .assets
                            .iter()
                            .find(|asset| asset.id() == asset_id)
                        else {
                            self.session.status = "vector no longer exists".to_string();
                            return;
                        };
                        if !matches!(asset, Asset::Vector(_)) {
                            self.session.status = "only vectors can be renamed here".to_string();
                            return;
                        }
                        let default_name = format!("Vector {asset_id}");
                        let current_name = self
                            .state
                            .project
                            .asset_names
                            .get(&asset_id)
                            .map(String::as_str)
                            .unwrap_or(default_name.as_str());
                        if current_name == name {
                            self.session.status = "vector name unchanged".to_string();
                            return;
                        }
                        self.history
                            .snapshot_with_session(&self.state.project, &self.session);
                        if name == default_name {
                            self.state.project.asset_names.remove(&asset_id);
                        } else {
                            self.state
                                .project
                                .asset_names
                                .insert(asset_id, name.clone());
                        }
                        self.state.mark_dirty();
                        self.session.status = format!("renamed vector to {name}");
                    }
                }
            }
            Action::DeleteLibraryItem(item) => {
                self.request_library_item_delete(item);
            }
            Action::DeleteLibraryItems(items) => {
                let mut unique_items = Vec::new();
                let mut skipped_stage = false;
                for item in items {
                    if unique_items.contains(&item) {
                        continue;
                    }
                    match item {
                        LibraryItem::Q0rg(id) if id == self.state.project.meta.entry_q0rg_id => {
                            skipped_stage = true;
                        }
                        LibraryItem::Q0rg(id)
                            if self.state.project.q0rgs.iter().any(|q| q.q0rg_id == id) =>
                        {
                            unique_items.push(item);
                        }
                        LibraryItem::Asset(id)
                            if self.state.project.assets.iter().any(|a| a.id() == id) =>
                        {
                            unique_items.push(item);
                        }
                        _ => {}
                    }
                }
                if unique_items.is_empty() {
                    if skipped_stage {
                        self.session.status = "the stage symbol cannot be deleted".to_string();
                    }
                    return;
                }
                if unique_items.len() == 1 {
                    self.request_library_item_delete(unique_items[0]);
                    return;
                }
                let delete_q0rgs: std::collections::HashSet<u16> = unique_items
                    .iter()
                    .filter_map(|item| match item {
                        LibraryItem::Q0rg(id) => Some(*id),
                        LibraryItem::Asset(_) => None,
                    })
                    .collect();
                let delete_assets: std::collections::HashSet<u16> = unique_items
                    .iter()
                    .filter_map(|item| match item {
                        LibraryItem::Asset(id) => Some(*id),
                        LibraryItem::Q0rg(_) => None,
                    })
                    .collect();
                let mut references = 0_usize;
                for q0rg in &self.state.project.q0rgs {
                    if delete_q0rgs.contains(&q0rg.q0rg_id) {
                        continue;
                    }
                    for placement in q0rg.layers.iter().flat_map(|layer| &layer.placements) {
                        match placement.target {
                            Target::Q0rg(id) if delete_q0rgs.contains(&id) => references += 1,
                            Target::Asset(id) if delete_assets.contains(&id) => references += 1,
                            _ => {}
                        }
                    }
                }
                for clip in &self.state.project.audio_clips {
                    if !delete_q0rgs.contains(&clip.q0rg_id)
                        && delete_assets.contains(&clip.asset_id)
                    {
                        references += 1;
                    }
                }
                if references > 0 {
                    let count = unique_items.len();
                    self.pending_library_items_delete = Some((unique_items, references));
                    self.session.status = format!(
                        "{count} selected item(s) are used {references} time(s); confirmation required"
                    );
                } else {
                    self.apply_library_items_delete(&unique_items);
                }
            }
            Action::CreateLibraryFolder(path) => {
                let path = path.trim().replace('\\', "/");
                if !valid_library_folder_path(&path) {
                    self.session.status = "folder name must not be empty".to_string();
                    return;
                }
                if self.state.project.runtime.library_folders.contains(&path) {
                    self.session.status = "library folder already exists".to_string();
                    return;
                }
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                let mut current = String::new();
                for segment in path.split('/') {
                    if !current.is_empty() {
                        current.push('/');
                    }
                    current.push_str(segment);
                    if !self
                        .state
                        .project
                        .runtime
                        .library_folders
                        .contains(&current)
                    {
                        self.state
                            .project
                            .runtime
                            .library_folders
                            .push(current.clone());
                    }
                }
                self.state.project.runtime.library_folders.sort();
                self.state.mark_dirty();
                self.session.status = format!("created library folder {path}");
            }
            Action::RenameLibraryFolder(old_path, new_path) => {
                let old_path = old_path.trim_matches('/').to_string();
                let new_path = new_path.trim().replace('\\', "/");
                if !valid_library_folder_path(&new_path)
                    || !self
                        .state
                        .project
                        .runtime
                        .library_folders
                        .contains(&old_path)
                {
                    self.session.status = "invalid library folder name".to_string();
                    return;
                }
                let affected = self
                    .state
                    .project
                    .runtime
                    .library_folders
                    .iter()
                    .filter(|path| **path == old_path || path.starts_with(&format!("{old_path}/")))
                    .cloned()
                    .collect::<Vec<_>>();
                if affected.iter().any(|path| {
                    let suffix = &path[old_path.len()..];
                    let renamed = format!("{new_path}{suffix}");
                    self.state
                        .project
                        .runtime
                        .library_folders
                        .iter()
                        .any(|existing| !affected.contains(existing) && existing == &renamed)
                }) || new_path == old_path
                    || new_path.starts_with(&format!("{old_path}/"))
                {
                    self.session.status = "a folder with that name already exists".to_string();
                    return;
                }
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                for path in &mut self.state.project.runtime.library_folders {
                    if path == &old_path || path.starts_with(&format!("{old_path}/")) {
                        path.replace_range(..old_path.len(), &new_path);
                    }
                }
                for path in self.state.project.runtime.library_item_folders.values_mut() {
                    if path == &old_path || path.starts_with(&format!("{old_path}/")) {
                        path.replace_range(..old_path.len(), &new_path);
                    }
                }
                self.state.project.runtime.library_folders.sort();
                self.state.mark_dirty();
                self.session.status = format!("renamed folder to {new_path}");
            }
            Action::DeleteLibraryFolder(path) => {
                if !self.state.project.runtime.library_folders.contains(&path) {
                    return;
                }
                let parent = path.rsplit_once('/').map(|(parent, _)| parent.to_string());
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                if let Some(parent) = &parent {
                    for folder in self.state.project.runtime.library_item_folders.values_mut() {
                        if *folder == path || folder.starts_with(&format!("{path}/")) {
                            *folder = parent.clone();
                        }
                    }
                } else {
                    self.state
                        .project
                        .runtime
                        .library_item_folders
                        .retain(|_, folder| {
                            folder != &path && !folder.starts_with(&format!("{path}/"))
                        });
                }
                self.state
                    .project
                    .runtime
                    .library_folders
                    .retain(|folder| folder != &path && !folder.starts_with(&format!("{path}/")));
                self.state.mark_dirty();
                self.session.status = format!("deleted folder {path}");
            }
            Action::MoveLibraryItemToFolder(item, folder) => {
                if folder.as_ref().is_some_and(|folder| {
                    !self.state.project.runtime.library_folders.contains(folder)
                }) {
                    self.session.status = "library folder no longer exists".to_string();
                    return;
                }
                let reference = match item {
                    LibraryItem::Q0rg(id) => q0s_format::v2::LibraryItemReference::Q0rg(id),
                    LibraryItem::Asset(id) => q0s_format::v2::LibraryItemReference::Asset(id),
                };
                if self
                    .state
                    .project
                    .runtime
                    .library_item_folders
                    .get(&reference)
                    == folder.as_ref()
                {
                    return;
                }
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                if let Some(folder) = folder {
                    self.state
                        .project
                        .runtime
                        .library_item_folders
                        .insert(reference, folder);
                } else {
                    self.state
                        .project
                        .runtime
                        .library_item_folders
                        .remove(&reference);
                }
                self.state.mark_dirty();
                self.session.status = "moved library item".to_string();
            }
            Action::SetQ0rgFrameCount(q0rg_id, frame_count) => {
                self.request_frame_count_change(q0rg_id, frame_count);
            }
            Action::SelectAll(scope) => {
                if !crate::raster::select::route_select_all(self) {
                    crate::select_all::apply(self, scope);
                }
            }
            Action::DeleteSelection => {
                if crate::raster::select::route_delete(self) {
                    return;
                }
                if self.session.onion.edit_frames
                    && matches!(
                        self.session.selection,
                        Selection::None | Selection::Placement { .. } | Selection::Multi(_)
                    )
                {
                    crate::frame_edit::delete(self);
                    return;
                }
                if let Some(selection) =
                    self.session.timeline_rig_key_selection.filter(|selection| {
                        selection.q0rg_id == self.session.current_q0rg_id
                            && matches!(&self.session.selection, Selection::None)
                    })
                {
                    if self.layer_refuses_timeline_edits(selection.q0rg_id, selection.layer_id) {
                        self.session.status = ROOM_READ_ONLY.to_string();
                        return;
                    }
                    let before = self.state.project.clone();
                    if crate::timeline_edit::delete_rig_key_for_layer(
                        &mut self.state.project,
                        selection.q0rg_id,
                        selection.layer_id,
                        selection.frame,
                    ) {
                        self.history.snapshot_with_session(&before, &self.session);
                        self.state.mark_dirty();
                        self.session.status = format!(
                            "deleted rig key at frame {}",
                            u32::from(selection.frame) + 1
                        );
                    } else {
                        self.session.status = "no rig key at the selected frame".to_string();
                    }
                    return;
                }
                if self.camera_track_is_selected() {
                    self.delete_camera_keyframe_at_current();
                    return;
                }
                if self.session.pending_timeline_frame.is_some()
                    && (self.session.timeline_selection.is_some()
                        || self.session.timeline_cell_selection.is_some())
                {
                    self.session.status =
                        "future frame is not created; press F5, F6, or F7 first".to_string();
                    return;
                }
                if let Selection::Q0rg(q0rg_id) = self.session.selection {
                    self.request_library_item_delete(LibraryItem::Q0rg(q0rg_id));
                    return;
                }
                if let Some((cell_count, removed_items, changed)) = self.delete_timeline_selection()
                {
                    self.session.status = if !changed {
                        format!("{cell_count} selected timeline frame(s) already blank")
                    } else if removed_items == 0 {
                        format!("cleared {cell_count} timeline frame(s)")
                    } else {
                        format!(
                            "cleared {removed_items} item(s) from {cell_count} timeline frame(s)"
                        )
                    };
                    return;
                }
                if let Selection::Asset(asset_id) = self.session.selection {
                    let references = self.asset_reference_count(asset_id);
                    if references > 0 {
                        self.pending_asset_delete = Some((asset_id, references));
                        self.session.status = format!(
                            "asset {asset_id} is used {references} time(s); confirmation required"
                        );
                        return;
                    }
                }
                let removed = self.delete_selection();
                if removed {
                    self.session.status = "deleted".to_string();
                } else {
                    self.session.status = "nothing to delete".to_string();
                }
            }
            Action::RemoveSelectedTimelineFrames => {
                self.remove_selected_timeline_frames();
            }
            Action::ConvertSelectionToQ0rg => {
                self.convert_selection_to_q0rg_impl(false);
            }
            Action::GroupSelection => {
                self.convert_selection_to_q0rg_impl(true);
            }
            Action::Q0rgifySelection => {
                self.q0rgify_timeline_selection();
            }
            Action::BreakApartSelection => {
                self.break_apart_selection();
            }
            Action::PromptTraceBitmap => {
                crate::bitmap_trace_ui::open(self, ctx);
            }
            Action::TraceBitmap(settings) => {
                self.trace_bitmap_selection(&settings);
            }
            Action::ConvertStrokeToFill => {
                self.convert_stroke_to_fill();
            }
            Action::PlaceQ0rgInstance(q0rg_id) => {
                let center = q0s_format::v2::Vec2::new(
                    self.state.project.meta.stage_width as f32 * 0.5,
                    self.state.project.meta.stage_height as f32 * 0.5,
                );
                self.place_library_item_at(LibraryItem::Q0rg(q0rg_id), center);
            }
            Action::PlaceLibraryItemAt(item, position) => {
                self.place_library_item_at(item, position);
            }
            Action::PlaceLibraryItemOnTimeline(item, layer_id, frame) => {
                self.place_library_item_on_timeline(item, layer_id, frame);
            }
            Action::PlaceLibraryDragAt(payload, position) => {
                self.place_library_drag_at(payload, position);
            }
            Action::EditAudioClip(clip_idx, layer_id, start, end) => {
                self.edit_audio_clip(clip_idx, layer_id, start, end);
            }
            Action::PlaceLibraryDragOnTimeline(payload, layer_id, frame) => {
                self.place_library_drag_on_timeline(payload, layer_id, frame);
            }
            Action::EnterQ0rg(child_id) => {
                self.enter_q0rg(child_id);
            }
            Action::EnterQ0rgInPlace {
                q0rg_id,
                layer_id,
                placement_idx,
            } => {
                if self.session.onion.edit_frames {
                    if let Some(target_frame) = crate::frame_edit::single_selected_frame(self) {
                        self.session.current_frame = target_frame;
                    }
                    crate::frame_edit::disable(self);
                }
                self.enter_q0rg_in_place(q0rg_id, layer_id, placement_idx);
                self.session.symbol_edit_click = None;
            }
            Action::BreadcrumbJumpTo(depth) => {
                self.breadcrumb_jump_to(depth);
            }
            Action::ExitQ0rg => {
                self.session.symbol_edit_click = None;
                if !self.session.breadcrumb.is_empty() {
                    let parent = self.session.breadcrumb.pop().unwrap();
                    let edit_context = self.session.edit_in_place.pop();
                    self.session.current_q0rg_id = parent;
                    self.refresh_layer_for_current_q0rg();
                    self.session.current_frame = edit_context
                        .map(|context| context.parent_frame)
                        .unwrap_or(0);
                    self.session.pending_timeline_frame = None;
                    self.session.timeline_scroll_to_frame =
                        Some((self.session.current_q0rg_id, self.session.current_frame));
                    self.session.timeline_selection = None;
                    self.session.timeline_cell_selection = None;
                    self.session.tool_state = crate::state::ToolState::Idle;
                    self.session.selection = Selection::None;
                }
            }
            Action::ToggleCredits => {
                let opening = !self.session.show_credits;
                self.session.show_credits = opening;
                if opening {
                    self.session.credits_opened_at = Instant::now();
                }
            }
            Action::TogglePlugins => {
                self.plugins.manager_open = !self.plugins.manager_open;
            }
            Action::InstallPlugin => {
                let dialog = crate::platform::FileDialog::new()
                    .add_filter("q0ex plugin (.qx, .q0ex)", &q0ex::EXTENSIONS);
                if let Some(action) =
                    crate::platform::pick_file_then(dialog, Action::InstallPluginFromPath)
                {
                    self.handle(ctx, action);
                }
            }
            Action::InstallPluginFromPath(path) => {
                crate::plugins::offer_install(self, &path);
            }
            Action::PluginStudioPickPicture => {
                if let Some(action) = crate::platform::pick_file_then(
                    file_io::bitmap_import_dialog(),
                    Action::PluginStudioPicture,
                ) {
                    self.handle(ctx, action);
                }
            }
            Action::PluginStudioPicture(path) => {
                crate::plugins::studio::add_picture(self, path);
            }
            Action::ToggleSweeper => {
                if self.sweeper.open {
                    self.sweeper.open = false;
                } else if self.settings.sweeper.unlocked {
                    self.sweeper.show(self.settings.sweeper.level);
                }
            }
            Action::ToggleSettings => {
                self.session.show_settings = !self.session.show_settings;
            }
            Action::ToggleProjectTree => {
                self.show_project_tree = !self.show_project_tree;
            }
            Action::TogglePhysics => {
                let physics = &mut self.session.physics;
                if self.settings.physics_enabled {
                    physics.open = !physics.open;
                    if !physics.open {
                        physics.stop_preview();
                    }
                } else {
                    physics.open = false;
                    self.session.status =
                        "turn on the physics editor in Settings first".to_string();
                }
            }
            Action::ToggleScene3d => {
                self.session.scene3d.open = !self.session.scene3d.open;
            }
            Action::ImportModel => {
                if let Some(action) = crate::platform::pick_file_then(
                    file_io::model_import_dialog(),
                    Action::ImportModelFromPath,
                ) {
                    self.handle(ctx, action);
                }
            }
            Action::ImportModelFromPath(path) => {
                self.import_model_from_path(&path);
            }
            Action::NewModel => {
                let height = f32::from(self.state.project.meta.stage_height.max(1));
                let model = q0model::new_model(q0model::prim::Primitive::Cube, height * 0.35);
                let count = self
                    .state
                    .project
                    .assets
                    .iter()
                    .filter(|asset| matches!(asset, Asset::Model(_)))
                    .count();
                if let Some(asset_id) =
                    crate::scene3d::add_model(self, &format!("Model {}", count + 1), model)
                {
                    let centre = crate::scene3d::stage_centre(self);
                    self.place_library_item_at(LibraryItem::Asset(asset_id), centre);
                    crate::model_studio::open(self, asset_id);
                }
            }
            Action::EditModel(asset_id) => {
                crate::model_studio::open(self, asset_id);
            }
            Action::StudioPickTexture => {
                if let Some(action) = crate::platform::pick_file_then(
                    file_io::bitmap_import_dialog(),
                    Action::StudioTextureFromPath,
                ) {
                    self.handle(ctx, action);
                }
            }
            Action::StudioTextureFromPath(path) => {
                if let Some(studio) = self.model_studio.as_mut() {
                    studio.load_texture(&path);
                }
            }
            Action::ToggleLight => {
                let lights = &mut self.session.lights;
                if self.settings.light_enabled {
                    lights.open = !lights.open;
                } else {
                    lights.open = false;
                    self.session.status = "turn on the light editor in Settings first".to_string();
                }
            }
            Action::ToggleParticles => {
                let particles = &mut self.session.particles;
                if self.settings.particles_enabled {
                    particles.open = !particles.open;
                    if !particles.open {
                        particles.stop_preview();
                    }
                } else {
                    particles.open = false;
                    self.session.status =
                        "turn on the particle system in Settings first".to_string();
                }
            }
            Action::ZoomIn => {
                let z = self.session.viewport.glide_zoom(1.25);
                self.session.status = format!("zoom {:.0}%", z * 100.0);
                ctx.request_repaint();
            }
            Action::ZoomOut => {
                let z = self.session.viewport.glide_zoom(1.0 / 1.25);
                self.session.status = format!("zoom {:.0}%", z * 100.0);
                ctx.request_repaint();
            }
            Action::ZoomReset => {
                self.session.viewport.glide_home();
                self.session.status = "zoom 100% (fit)".to_string();
                ctx.request_repaint();
            }
            Action::CopySelection => {
                if crate::raster::select::route_copy(self, false) {
                    return;
                }
                if self.session.pending_timeline_frame.is_some()
                    && self.session.timeline_selection.is_some()
                {
                    self.session.status =
                        "future frame is not created; press F5, F6, or F7 first".to_string();
                    return;
                }
                let payload = if let Some((q0rg_id, cells)) = self
                    .session
                    .timeline_cell_selection
                    .as_ref()
                    .filter(|(q0rg_id, cells)| {
                        *q0rg_id == self.session.current_q0rg_id && !cells.is_empty()
                    }) {
                    crate::timeline_edit::capture_frame_cells(&self.state.project, *q0rg_id, cells)
                        .map(|frames| crate::state::ClipboardPayload {
                            timeline: Some(TimelineClipboard::Frames(frames)),
                            ..Default::default()
                        })
                } else if let Some(selection) = self.session.timeline_selection {
                    crate::timeline_edit::capture_frames(
                        &self.state.project,
                        self.session.current_q0rg_id,
                        selection,
                    )
                    .map(|frames| crate::state::ClipboardPayload {
                        timeline: Some(TimelineClipboard::Frames(frames)),
                        ..Default::default()
                    })
                } else if let Some(selection) = self.session.timeline_layer_selection {
                    crate::timeline_edit::capture_layers(
                        &self.state.project,
                        self.session.current_q0rg_id,
                        selection,
                    )
                    .map(|layers| crate::state::ClipboardPayload {
                        timeline: Some(TimelineClipboard::Layers(layers)),
                        ..Default::default()
                    })
                } else if self.session.onion.edit_frames
                    && !self.session.frame_edit_selection.is_empty()
                {
                    Some(crate::frame_edit::capture_clipboard(self))
                } else {
                    Some(crate::selection_edit::capture_clipboard(
                        &self.state.project,
                        &self.session.selection,
                    ))
                };
                if payload.as_ref().is_none_or(|payload| payload.is_empty()) {
                    self.session.status = "nothing to copy".to_string();
                } else if let Some(payload) = payload {
                    self.session.status = self
                        .store_editor_clipboard(payload)
                        .map(|error| format!("copied; cross-project paste unavailable: {error}"))
                        .unwrap_or_else(|| "copied".to_string());
                }
            }
            Action::CutSelection => {
                if crate::raster::select::route_copy(self, true) {
                    return;
                }
                if self.session.pending_timeline_frame.is_some()
                    && (self.session.timeline_selection.is_some()
                        || self.session.timeline_cell_selection.is_some())
                {
                    self.session.status =
                        "future frame is not created; press F5, F6, or F7 first".to_string();
                    return;
                }
                if let Some((q0rg_id, cells)) =
                    self.session
                        .timeline_cell_selection
                        .clone()
                        .filter(|(q0rg_id, cells)| {
                            *q0rg_id == self.session.current_q0rg_id && !cells.is_empty()
                        })
                {
                    let Some(frames) = crate::timeline_edit::capture_frame_cells(
                        &self.state.project,
                        q0rg_id,
                        &cells,
                    ) else {
                        self.session.status = "nothing to cut".to_string();
                        return;
                    };
                    if self.delete_timeline_selection().is_some() {
                        let _ = self.store_editor_clipboard(crate::state::ClipboardPayload {
                            timeline: Some(TimelineClipboard::Frames(frames)),
                            ..Default::default()
                        });
                        self.session.status = "cut selected frames".to_string();
                    }
                    return;
                }
                if let Some(selection) = self.session.timeline_selection {
                    if self.timeline_selection_touches_locked_layer(selection) {
                        self.session.status = ROOM_READ_ONLY.to_string();
                        return;
                    }
                    let Some(frames) = crate::timeline_edit::capture_frames(
                        &self.state.project,
                        self.session.current_q0rg_id,
                        selection,
                    ) else {
                        self.session.status = "nothing to cut".to_string();
                        return;
                    };
                    self.history
                        .snapshot_with_session(&self.state.project, &self.session);
                    crate::timeline_edit::clear_frames(
                        &mut self.state.project,
                        self.session.current_q0rg_id,
                        selection,
                    );
                    let _ = self.store_editor_clipboard(crate::state::ClipboardPayload {
                        timeline: Some(TimelineClipboard::Frames(frames)),
                        ..Default::default()
                    });
                    self.state.mark_dirty();
                    self.session.status = "cut frames".to_string();
                } else if let Some(selection) = self.session.timeline_layer_selection {
                    let Some(layers) = crate::timeline_edit::capture_layers(
                        &self.state.project,
                        self.session.current_q0rg_id,
                        selection,
                    ) else {
                        self.session.status = "nothing to cut".to_string();
                        return;
                    };
                    self.history
                        .snapshot_with_session(&self.state.project, &self.session);
                    crate::timeline_edit::remove_layers(
                        &mut self.state.project,
                        self.session.current_q0rg_id,
                        selection,
                    );
                    let _ = self.store_editor_clipboard(crate::state::ClipboardPayload {
                        timeline: Some(TimelineClipboard::Layers(layers)),
                        ..Default::default()
                    });
                    self.session.timeline_layer_selection = None;
                    self.session.reconcile_with(&self.state.project);
                    self.state.mark_dirty();
                    self.session.status = "cut layers".to_string();
                } else if self.session.onion.edit_frames
                    && !self.session.frame_edit_selection.is_empty()
                {
                    let payload = crate::frame_edit::capture_clipboard(self);
                    if payload.is_empty() {
                        self.session.status = "nothing to cut".to_string();
                    } else {
                        let clipboard_error = self.store_editor_clipboard(payload);
                        if crate::frame_edit::delete(self) {
                            self.session.status = clipboard_error
                                .map(|error| {
                                    format!("cut; cross-project paste unavailable: {error}")
                                })
                                .unwrap_or_else(|| "cut".to_string());
                        }
                    }
                } else {
                    let payload = crate::selection_edit::capture_clipboard(
                        &self.state.project,
                        &self.session.selection,
                    );
                    if payload.is_empty() {
                        self.session.status = "nothing to cut".to_string();
                    } else {
                        let clipboard_error = self.store_editor_clipboard(payload);
                        if self.delete_selection() {
                            self.session.status = clipboard_error
                                .map(|error| {
                                    format!("cut; cross-project paste unavailable: {error}")
                                })
                                .unwrap_or_else(|| "cut".to_string());
                        }
                    }
                }
            }
            paste_action @ (Action::Paste | Action::PasteInPlace) => {
                if crate::raster::select::route_paste(self) {
                    return;
                }
                let paste_in_place = matches!(paste_action, Action::PasteInPlace);
                let Some(clipboard) = self.current_editor_clipboard() else {
                    self.session.status = "clipboard empty".to_string();
                    return;
                };
                let mut payload = clipboard.payload.clone();
                let cross_document = clipboard.source_document_tab != self.active_document_tab;
                if cross_document && payload.timeline.is_some() {
                    self.session.status =
                        "timeline clipboard can only be pasted into its source project".to_string();
                    return;
                }
                if !cross_document {
                    if let Err(error) =
                        payload.validate_for_q0rg(&self.state.project, self.session.current_q0rg_id)
                    {
                        self.session.status =
                            format!("cannot paste recursive symbol content: {error}");
                        return;
                    }
                }
                match payload.timeline.clone() {
                    Some(TimelineClipboard::Frames(frames)) => {
                        if self.layer_refuses_timeline_edits(
                            self.session.current_q0rg_id,
                            self.session.current_layer_id,
                        ) {
                            self.session.status = ROOM_READ_ONLY.to_string();
                            return;
                        }
                        if self.current_layer_is_folder() {
                            self.session.status = "paste frames onto a drawable layer".to_string();
                            return;
                        }
                        let target_frame = self.session.timeline_frame();
                        let sparse_clipboard = frames
                            .rows
                            .iter()
                            .any(|row| row.selected_frames.len() != usize::from(frames.width));
                        let before = self.state.project.clone();
                        let mut candidate = before.clone();
                        if let Some(selection) = crate::timeline_edit::paste_frames(
                            &mut candidate,
                            self.session.current_q0rg_id,
                            self.session.current_layer_id,
                            target_frame,
                            &frames,
                        ) {
                            let pasted_cells = if sparse_clipboard {
                                crate::timeline_edit::pasted_frame_cells(
                                    &candidate,
                                    self.session.current_q0rg_id,
                                    self.session.current_layer_id,
                                    target_frame,
                                    &frames,
                                )
                            } else {
                                Vec::new()
                            };
                            self.history.snapshot_with_session(&before, &self.session);
                            self.state.project = candidate;
                            if sparse_clipboard && !pasted_cells.is_empty() {
                                self.session.timeline_selection = None;
                                self.session.timeline_cell_selection =
                                    Some((self.session.current_q0rg_id, pasted_cells));
                            } else {
                                self.session.timeline_selection = Some(selection);
                                self.session.timeline_cell_selection = None;
                            }
                            self.session.timeline_layer_selection = None;
                            self.session.selection = Selection::None;
                            self.session.current_layer_id = selection.anchor_layer_id;
                            self.session.current_frame = selection.anchor_frame;
                            self.session.pending_timeline_frame = None;
                            self.state.mark_dirty();
                            self.session.status = "pasted frames".to_string();
                        } else {
                            self.session.status = "could not paste frames".to_string();
                        }
                    }
                    Some(TimelineClipboard::Layers(layers)) => {
                        self.history
                            .snapshot_with_session(&self.state.project, &self.session);
                        if let Some(selection) = crate::timeline_edit::paste_layers(
                            &mut self.state.project,
                            self.session.current_q0rg_id,
                            self.session.current_layer_id,
                            &layers,
                        ) {
                            self.session.timeline_layer_selection = Some(selection);
                            self.session.timeline_selection = None;
                            self.session.selection = Selection::None;
                            self.session.current_layer_id = selection.anchor_layer_id;
                            self.session.pending_timeline_frame = None;
                            self.state.mark_dirty();
                            self.session.status = "pasted layers".to_string();
                        } else {
                            self.session.status = "could not paste layers".to_string();
                        }
                    }
                    None => {
                        if self.current_layer_is_locked() || !self.current_layer_is_visible() {
                            self.session.status =
                                "show and unlock the target layer before pasting artwork"
                                    .to_string();
                            return;
                        }
                        if self.session.pending_timeline_frame.is_some() {
                            self.session.status =
                                "create the future frame with F5, F6, or F7 before pasting artwork"
                                    .to_string();
                            return;
                        }
                        if self.current_layer_is_folder() {
                            self.session.status = "folders cannot contain artwork".to_string();
                            return;
                        }
                        if payload.is_empty() {
                            self.session.status = "clipboard empty".to_string();
                            return;
                        }
                        let offset = if paste_in_place {
                            q0s_format::v2::Vec2::new(0.0, 0.0)
                        } else {
                            let target = self.session.stage_cursor.unwrap_or_else(|| {
                                q0s_format::v2::Vec2::new(
                                    self.state.project.meta.stage_width as f32 * 0.5,
                                    self.state.project.meta.stage_height as f32 * 0.5,
                                )
                            });
                            crate::selection_edit::paste_offset_for_target(&payload, target)
                        };
                        let result = if cross_document {
                            let mut candidate = self.state.project.clone();
                            if !payload.placements.is_empty() {
                                let Some(source_project) = clipboard.source_project.as_deref()
                                else {
                                    self.session.status =
                                        clipboard.source_project_error.unwrap_or_else(|| {
                                            "cross-project artwork is unavailable in this clipboard"
                                                .to_string()
                                        });
                                    return;
                                };
                                let mut imported_targets =
                                    std::collections::BTreeMap::<(u8, u16), Target>::new();
                                for placement in &mut payload.placements {
                                    let (key, item) = match placement.target {
                                        Target::Asset(id) => ((0, id), LibraryItem::Asset(id)),
                                        Target::Q0rg(id) => ((1, id), LibraryItem::Q0rg(id)),
                                    };
                                    let target = if let Some(target) = imported_targets.get(&key) {
                                        *target
                                    } else {
                                        let (updated, root) =
                                            match crate::library_transfer::import_library_item(
                                                source_project,
                                                &candidate,
                                                item,
                                            ) {
                                                Ok(imported) => imported,
                                                Err(error) => {
                                                    self.session.status = format!(
                                                        "cross-project paste failed: {error}"
                                                    );
                                                    return;
                                                }
                                            };
                                        candidate = updated;
                                        let target = match root {
                                            LibraryItem::Asset(id) => Target::Asset(id),
                                            LibraryItem::Q0rg(id) => Target::Q0rg(id),
                                        };
                                        imported_targets.insert(key, target);
                                        target
                                    };
                                    placement.target = target;
                                }
                            }
                            if let Err(error) =
                                payload.validate_for_q0rg(&candidate, self.session.current_q0rg_id)
                            {
                                self.session.status =
                                    format!("cannot paste recursive symbol content: {error}");
                                return;
                            }
                            let result = crate::selection_edit::paste_payload_with_depth(
                                &mut candidate,
                                self.session.current_q0rg_id,
                                self.session.current_layer_id,
                                self.session.current_frame,
                                &payload,
                                offset,
                                &clipboard.placement_depths,
                            );
                            self.history
                                .snapshot_with_session(&self.state.project, &self.session);
                            self.state.project = candidate;
                            result
                        } else {
                            self.history
                                .snapshot_with_session(&self.state.project, &self.session);
                            crate::selection_edit::paste_payload_with_depth(
                                &mut self.state.project,
                                self.session.current_q0rg_id,
                                self.session.current_layer_id,
                                self.session.current_frame,
                                &payload,
                                offset,
                                &clipboard.placement_depths,
                            )
                        };
                        self.session.selection =
                            crate::selection_edit::selection_from_paste(result);
                        crate::frame_edit::sync_from_current_selection(self);
                        self.state.mark_dirty();
                        self.textures.invalidate();
                        self.session.status = if paste_in_place {
                            "pasted in place".to_string()
                        } else {
                            "pasted at cursor".to_string()
                        };
                    }
                }
            }
            Action::DuplicateSelection => {
                if self.session.pending_timeline_frame.is_some()
                    && self.session.timeline_selection.is_some()
                {
                    self.session.status =
                        "future frame is not created; press F5, F6, or F7 first".to_string();
                    return;
                }
                if let Some(selection) = self.session.timeline_selection {
                    if self.timeline_selection_touches_locked_layer(selection) {
                        self.session.status = ROOM_READ_ONLY.to_string();
                        return;
                    }
                    let before = self.state.project.clone();
                    if let Some(duplicated) = crate::timeline_edit::duplicate_frames(
                        &mut self.state.project,
                        self.session.current_q0rg_id,
                        selection,
                    ) {
                        self.history.snapshot_with_session(&before, &self.session);
                        self.session.timeline_selection = Some(duplicated);
                        self.session.timeline_layer_selection = None;
                        self.session.selection = Selection::None;
                        self.session.current_layer_id = duplicated.anchor_layer_id;
                        self.session.current_frame = duplicated.anchor_frame;
                        self.state.mark_dirty();
                        self.textures.invalidate();
                        self.session.status = "duplicated frames".to_string();
                    } else {
                        self.session.status = "could not duplicate frames".to_string();
                    }
                } else if let Some(selection) = self.session.timeline_layer_selection {
                    let Some(layers) = crate::timeline_edit::capture_layers(
                        &self.state.project,
                        self.session.current_q0rg_id,
                        selection,
                    ) else {
                        self.session.status = "nothing to duplicate".to_string();
                        return;
                    };
                    let before = self.state.project.clone();
                    if let Some(duplicated) = crate::timeline_edit::paste_layers(
                        &mut self.state.project,
                        self.session.current_q0rg_id,
                        self.session.current_layer_id,
                        &layers,
                    ) {
                        self.history.snapshot_with_session(&before, &self.session);
                        self.session.timeline_layer_selection = Some(duplicated);
                        self.session.timeline_selection = None;
                        self.session.selection = Selection::None;
                        self.session.current_layer_id = duplicated.anchor_layer_id;
                        self.state.mark_dirty();
                        self.textures.invalidate();
                        self.session.status = "duplicated layers".to_string();
                    } else {
                        self.session.status = "could not duplicate layers".to_string();
                    }
                } else if self.session.onion.edit_frames
                    && !self.session.frame_edit_selection.is_empty()
                {
                    if crate::frame_edit::duplicate_selection_in_place(
                        self,
                        q0s_format::v2::Vec2::new(10.0, 10.0),
                        true,
                    ) {
                        self.session.status = "duplicated".to_string();
                    } else {
                        self.session.status = "nothing to duplicate".to_string();
                    }
                } else {
                    if self.current_layer_is_folder() {
                        self.session.status = "folders cannot contain artwork".to_string();
                        return;
                    }
                    let payload = crate::selection_edit::capture_clipboard(
                        &self.state.project,
                        &self.session.selection,
                    );
                    if payload.is_empty() {
                        self.session.status = "nothing to duplicate".to_string();
                    } else {
                        self.history
                            .snapshot_with_session(&self.state.project, &self.session);
                        let result = crate::selection_edit::paste_payload(
                            &mut self.state.project,
                            self.session.current_q0rg_id,
                            self.session.current_layer_id,
                            self.session.current_frame,
                            &payload,
                            q0s_format::v2::Vec2::new(10.0, 10.0),
                        );
                        self.session.selection =
                            crate::selection_edit::selection_from_paste(result);
                        crate::frame_edit::sync_from_current_selection(self);
                        self.state.mark_dirty();
                        self.textures.invalidate();
                        self.session.status = "duplicated".to_string();
                    }
                }
            }
            Action::DuplicateSymbol(q0rg_id, layer_id, placement_idx) => {
                self.duplicate_symbol_instance(q0rg_id, layer_id, placement_idx);
            }
            Action::PromptSymbol(request) => {
                crate::symbol_prompt::open(self, ctx, request);
            }
            Action::MakeVariant(q0rg_id, layer_id, placement_idx) => {
                self.make_variant(q0rg_id, layer_id, placement_idx);
            }
            Action::SwapVariant(q0rg_id, layer_id, placement_idx, step) => {
                self.swap_variant(q0rg_id, layer_id, placement_idx, step);
            }
            Action::AltDragDuplicateSelection(start_cursor) => {
                if self.session.onion.edit_frames {
                    if crate::frame_edit::duplicate_selection_in_place(
                        self,
                        q0s_format::v2::Vec2::new(0.0, 0.0),
                        true,
                    ) {
                        self.session.status = "duplicated".to_string();
                    } else {
                        self.session.status = "nothing to duplicate".to_string();
                    }
                    return;
                }
                if self.current_layer_is_folder() {
                    self.session.status = "folders cannot contain artwork".to_string();
                    return;
                }
                let payload = crate::selection_edit::capture_clipboard(
                    &self.state.project,
                    &self.session.selection,
                );
                if payload.is_empty() {
                    self.session.status = "nothing to duplicate".to_string();
                    return;
                }
                let before = self.state.project.clone();
                // The copy starts exactly on the original; the drag that
                // follows is what moves it. Duplicate's nudge would leave it
                // riding off the pointer.
                let result = crate::selection_edit::paste_payload(
                    &mut self.state.project,
                    self.session.current_q0rg_id,
                    self.session.current_layer_id,
                    self.session.current_frame,
                    &payload,
                    q0s_format::v2::Vec2::new(0.0, 0.0),
                );
                self.history.snapshot_with_session(&before, &self.session);
                self.session.selection = crate::selection_edit::selection_from_paste(result);
                self.state.mark_dirty();
                self.textures.invalidate();
                if !crate::tools::begin_alt_duplicate_drag(self, start_cursor) {
                    self.session.status = "duplicated".to_string();
                }
            }
            Action::BringToFront => {
                self.reorder_selection(true, false);
            }
            Action::SendToBack => {
                self.reorder_selection(false, false);
            }
            Action::BringForward => self.reorder_selection(true, true),
            Action::SendBackward => self.reorder_selection(false, true),
            Action::SpreadBetweenLayers => self.spread_selected_objects_between_layers(),
            Action::SpreadBetweenKeyframes => self.spread_selected_objects_between_keyframes(),
            Action::FlipHorizontal => {
                if self.session.onion.edit_frames {
                    crate::frame_edit::flip(self, true);
                } else {
                    crate::tools::flip_selected_placements(self, true);
                }
            }
            Action::FlipVertical => {
                if self.session.onion.edit_frames {
                    crate::frame_edit::flip(self, false);
                } else {
                    crate::tools::flip_selected_placements(self, false);
                }
            }
            Action::RemoveFrame => {
                if self.camera_track_is_selected() {
                    self.remove_camera_frames();
                } else {
                    self.remove_frame();
                }
            }
            Action::ClearKeyframe => {
                if self.camera_track_is_selected() {
                    self.delete_camera_keyframe_at_current();
                } else {
                    self.clear_keyframe();
                }
            }
            Action::CreateMotionTween => {
                if self.camera_track_is_selected() {
                    self.toggle_camera_tween();
                } else {
                    self.create_tween(crate::easing::TweenKind::Motion);
                }
            }
            Action::CreateShapeTween => {
                if self.camera_track_is_selected() {
                    let message = "the camera has no shape to tween".to_string();
                    self.session.tween_warning = Some(message.clone());
                    self.session.status = message;
                } else {
                    self.create_tween(crate::easing::TweenKind::Shape);
                }
            }
            Action::OpenQ0langEditor(target) => {
                let resolved = target.unwrap_or(self.session.current_q0rg_id);
                if self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .any(|q| q.q0rg_id == resolved)
                {
                    self.session.q0lang_target = Some(resolved);
                    self.session.show_q0lang_editor = true;
                    self.session.status = "Script editor opened".to_string();
                } else {
                    self.session.status = "No symbol is available to edit".to_string();
                }
            }
            Action::CloseQ0langEditor => {
                self.session.show_q0lang_editor = false;
            }
            Action::SetFrameLabel(q0rg_id, frame, label) => {
                let label = label.map(|name| name.trim().to_owned());
                if !self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .any(|q| q.q0rg_id == q0rg_id && frame < q.frame_count)
                {
                    self.session.status = "frame label destination no longer exists".to_string();
                    return;
                }
                if let Some(name) = &label {
                    if let Err(error) = q0s_format::v2::validate_frame_label_name(name) {
                        self.session.status = error.to_string();
                        return;
                    }
                    if self
                        .state
                        .project
                        .runtime
                        .resolve_frame_label(q0rg_id, name)
                        .is_some_and(|existing| existing != frame)
                    {
                        self.session.status =
                            format!("frame label `{name}` already exists in this symbol");
                        return;
                    }
                }
                let key = q0s_format::v2::FrameLabelKey::new(q0rg_id, frame);
                if self.state.project.runtime.frame_labels.get(&key) == label.as_ref() {
                    return;
                }
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                if let Some(label) = label {
                    self.state.project.runtime.frame_labels.insert(key, label);
                    self.session.status = format!("frame {} label saved", u32::from(frame) + 1);
                } else {
                    self.state.project.runtime.frame_labels.remove(&key);
                    self.session.status = "frame label removed".to_string();
                }
                self.state.mark_dirty();
                self.session.reset_q0lang_preview();
            }
            Action::OpenFrameScriptEditor(q0rg_id, layer_id, frame) => {
                if self.state.project.layer_is_folder(q0rg_id, layer_id) {
                    self.session.status = "folders cannot contain frame code".to_string();
                } else if self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                    .is_some_and(|q0rg| frame < q0rg.frame_count)
                {
                    let source = self
                        .state
                        .project
                        .runtime
                        .frame_scripts
                        .iter()
                        .find(|script| {
                            script.q0rg_id == q0rg_id
                                && script.layer_id == layer_id
                                && script.frame == frame
                        })
                        .map(|script| script.source.clone())
                        .unwrap_or_default();
                    self.session.frame_script_editor = Some(FrameScriptEditor {
                        q0rg_id,
                        layer_id,
                        frame,
                        source,
                    });
                    self.session.status = format!("frame code: frame {}", frame + 1);
                }
            }
            Action::DeleteFrameScript(q0rg_id, layer_id, frame) => {
                if self
                    .state
                    .project
                    .runtime
                    .frame_scripts
                    .iter()
                    .any(|script| {
                        script.q0rg_id == q0rg_id
                            && script.layer_id == layer_id
                            && script.frame == frame
                    })
                {
                    self.history
                        .snapshot_with_session(&self.state.project, &self.session);
                    self.state.project.runtime.frame_scripts.retain(|script| {
                        script.q0rg_id != q0rg_id
                            || script.layer_id != layer_id
                            || script.frame != frame
                    });
                    self.state.mark_dirty();
                    self.session.reset_q0lang_preview();
                    if self
                        .session
                        .frame_script_editor
                        .as_ref()
                        .is_some_and(|editor| {
                            editor.q0rg_id == q0rg_id
                                && editor.layer_id == layer_id
                                && editor.frame == frame
                        })
                    {
                        self.session.frame_script_editor = None;
                    }
                    self.session.status = "frame code removed".to_string();
                } else {
                    self.session.status = "frame has no code".to_string();
                }
            }
            Action::AddProjectDependency(path, parent) => {
                self.add_project_dependency(&path, parent);
            }
            Action::RenameProjectDependency(node_id, alias) => {
                self.rename_project_dependency(node_id, alias);
            }
            Action::ReparentProjectDependency(node_id, parent) => {
                self.reparent_project_dependency(node_id, parent);
            }
            Action::RemoveProjectDependency(node_id) => {
                self.remove_project_dependency(node_id);
            }
            Action::RelinkProjectDependency(node_id, path) => {
                self.relink_project_dependency(node_id, &path);
            }
            Action::EmbedProjectDependency(node_id) => {
                self.embed_project_dependency(node_id);
            }
            Action::OpenProjectDependency(node_id) => {
                self.open_project_dependency(ctx, node_id);
            }
        }
    }

    fn spread_selected_objects_between_layers(&mut self) {
        if self.selection_touches_locked_layer() {
            self.session.status = "layer is locked".to_string();
            return;
        }
        let references = crate::selection_edit::selected_object_refs(
            &self.state.project,
            &self.session.selection,
        );
        if references.is_empty() {
            self.session.status = "select objects on one layer first".to_string();
            return;
        }
        let first = references[0];
        if references.iter().any(|reference| {
            reference.q0rg_id != first.q0rg_id || reference.layer_id != first.layer_id
        }) {
            self.session.status = "spread requires objects from one layer".to_string();
            return;
        }

        let q0rg_id = first.q0rg_id;
        let layer_id = first.layer_id;
        let frame = self.session.current_frame;
        let Some((
            source_index,
            source,
            metadata,
            depth_count,
            selected_depths,
            selected_names,
            single_object,
        )) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .and_then(|q0rg| {
                let source_index = q0rg
                    .layers
                    .iter()
                    .position(|layer| layer.layer_id == layer_id)?;
                let source = &q0rg.layers[source_index];
                let metadata = self.state.project.layer_metadata(q0rg_id, layer_id);
                if metadata.kind != LayerKind::Normal {
                    return None;
                }
                let active = q0s_format::raster::active_placement_states_at(source, frame);
                let selected_indices: std::collections::HashSet<usize> = references
                    .iter()
                    .map(|reference| reference.placement_idx)
                    .collect();
                let active_indices: std::collections::HashSet<usize> =
                    active.iter().map(|placement| placement.index).collect();
                if selected_indices.len() != references.len()
                    || !selected_indices.is_subset(&active_indices)
                {
                    return None;
                }
                let selected_names = active
                    .iter()
                    .filter(|placement| selected_indices.contains(&placement.index))
                    .map(|placement| {
                        let placement = source.placements.get(placement.index)?;
                        Some(match placement.target {
                            Target::Q0rg(q0rg_id) => self
                                .state
                                .project
                                .q0rgs
                                .iter()
                                .find(|q0rg| q0rg.q0rg_id == q0rg_id)?
                                .name
                                .clone(),
                            Target::Asset(_) => source.name.clone(),
                        })
                    })
                    .collect::<Option<Vec<_>>>()?;
                let mut counts = std::collections::HashMap::<u16, usize>::new();
                let mut depth_count = 0usize;
                for placement in &source.placements {
                    let count = counts.entry(placement.frame).or_default();
                    *count += 1;
                    depth_count = depth_count.max(*count);
                }
                let selected_depths = active
                    .iter()
                    .enumerate()
                    .filter(|(_, placement)| selected_indices.contains(&placement.index))
                    .map(|(depth, placement)| (depth, placement.index))
                    .collect::<Vec<_>>();
                Some((
                    source_index,
                    source,
                    metadata,
                    depth_count,
                    selected_depths,
                    selected_names,
                    active.len() == 1,
                ))
            })
        else {
            self.session.status =
                "select objects currently visible on one normal unlocked layer".to_string();
            return;
        };

        if single_object {
            let name = selected_names[0].clone();
            if source.name == name {
                self.session.status = "object is already on its own named layer".to_string();
                return;
            }
            self.history
                .snapshot_with_session(&self.state.project, &self.session);
            self.state
                .project
                .q0rgs
                .iter_mut()
                .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                .and_then(|q0rg| {
                    q0rg.layers
                        .iter_mut()
                        .find(|layer| layer.layer_id == layer_id)
                })
                .expect("spread source layer exists")
                .name = name;
            self.state.mark_dirty();
            self.session.status = "named layer after its object".to_string();
            return;
        }

        // Selected depths each get their own track. Keep contiguous unselected
        // depths together, splitting a remainder only where needed so that a
        // selected middle object never jumps above/below neighbouring artwork.
        let selected_ranks = selected_depths
            .iter()
            .map(|(depth, _)| *depth)
            .collect::<std::collections::BTreeSet<_>>();
        let mut groups = Vec::<Vec<usize>>::new();
        for depth in 0..depth_count {
            if !selected_ranks.contains(&depth)
                && groups
                    .last()
                    .is_some_and(|group| !selected_ranks.contains(&group[0]))
            {
                groups
                    .last_mut()
                    .expect("remainder group exists")
                    .push(depth);
            } else {
                groups.push(vec![depth]);
            }
        }
        let source_group = groups
            .iter()
            .position(|group| !selected_ranks.contains(&group[0]))
            .unwrap_or(0);
        let mut group_by_depth = vec![0usize; depth_count];
        for (group_index, group) in groups.iter().enumerate() {
            for depth in group {
                group_by_depth[*depth] = group_index;
            }
        }

        let max_layer_id = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .and_then(|q0rg| q0rg.layers.iter().map(|layer| layer.layer_id).max())
            .unwrap_or(0);
        if u16::try_from(groups.len() - 1)
            .ok()
            .and_then(|extra| max_layer_id.checked_add(extra))
            .is_none()
        {
            self.session.status =
                "not enough layer ids available to spread these objects".to_string();
            return;
        }

        let mut placements_by_depth = vec![Vec::<Placement>::new(); groups.len()];
        let mut depth_by_frame = std::collections::HashMap::<u16, usize>::new();
        for placement in &source.placements {
            let depth = depth_by_frame.entry(placement.frame).or_default();
            placements_by_depth[group_by_depth[*depth]].push(placement.clone());
            *depth += 1;
        }
        let source_keyframes = source.keyframe_frames();
        let base_name = source.name.clone();
        let names_by_depth = selected_depths
            .iter()
            .zip(selected_names)
            .map(|((depth, _), name)| (*depth, name))
            .collect::<std::collections::BTreeMap<_, _>>();
        let mut new_layers = Vec::with_capacity(groups.len());
        let mut new_ids = Vec::with_capacity(groups.len());
        let mut allocated = 0u16;
        let mut used_names = std::collections::HashSet::new();
        for (depth, placements) in placements_by_depth.into_iter().enumerate() {
            let new_id = if depth == source_group {
                layer_id
            } else {
                allocated += 1;
                max_layer_id + allocated
            };
            new_ids.push(new_id);
            let base_layer_name = names_by_depth
                .get(&groups[depth][0])
                .cloned()
                .unwrap_or_else(|| base_name.clone());
            let mut layer_name = base_layer_name.clone();
            let mut suffix = 2usize;
            while !used_names.insert(layer_name.to_lowercase()) {
                layer_name = format!("{base_layer_name} {suffix}");
                suffix += 1;
            }
            let mut explicit_keyframes = source.explicit_keyframes.clone();
            explicit_keyframes.extend(
                source_keyframes
                    .iter()
                    .copied()
                    .filter(|frame| !placements.iter().any(|placement| placement.frame == *frame)),
            );
            explicit_keyframes.sort_unstable();
            explicit_keyframes.dedup();
            new_layers.push(Layer {
                layer_id: new_id,
                timeline_frame_count: source.timeline_frame_count,
                name: layer_name,
                explicit_keyframes,
                placements,
            });
        }

        let selected_after_spread: Vec<PlacementRef> = selected_depths
            .iter()
            .filter_map(|(depth, source_placement_idx)| {
                let source_placement = source.placements.get(*source_placement_idx)?;
                let group = group_by_depth[*depth];
                let placement_idx = new_layers
                    .get(group)?
                    .placements
                    .iter()
                    .position(|placement| placement.frame == source_placement.frame)?;
                Some(PlacementRef {
                    q0rg_id,
                    layer_id: *new_ids.get(group)?,
                    placement_idx,
                })
            })
            .collect();
        if selected_after_spread.len() != selected_depths.len() {
            self.session.status = "could not map the selected object depths".to_string();
            return;
        }

        let before = self.state.project.clone();
        self.history.snapshot_with_session(&before, &self.session);
        let Some(q0rg) = self
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        else {
            return;
        };
        q0rg.layers.splice(source_index..=source_index, new_layers);
        for new_id in new_ids.iter().copied().filter(|new_id| *new_id != layer_id) {
            self.state
                .project
                .layer_metadata
                .insert(LayerKey::new(q0rg_id, new_id), metadata);
        }
        self.session.current_layer_id = selected_after_spread[0].layer_id;
        self.session.timeline_selection = Some(TimelineSelection::single(
            self.session.current_layer_id,
            frame,
        ));
        self.session.timeline_cell_selection = None;
        self.session.selection = if selected_after_spread.len() == 1 {
            let reference = selected_after_spread[0];
            Selection::Placement {
                q0rg_id,
                layer_id: reference.layer_id,
                placement_idx: reference.placement_idx,
            }
        } else {
            Selection::Multi(selected_after_spread)
        };
        self.state.mark_dirty();
        self.textures.invalidate();
        self.session.status = format!("spread {} depth levels between layers", new_ids.len());
    }

    fn spread_selected_objects_between_keyframes(&mut self) {
        if self.selection_touches_locked_layer() {
            self.session.status = "layer is locked".to_string();
            return;
        }
        let references = crate::selection_edit::selected_object_refs(
            &self.state.project,
            &self.session.selection,
        );
        if references.is_empty() {
            self.session.status = "select objects on one layer first".to_string();
            return;
        }
        let first = references[0];
        if references.iter().any(|reference| {
            reference.q0rg_id != first.q0rg_id || reference.layer_id != first.layer_id
        }) {
            self.session.status = "spread requires objects from one layer".to_string();
            return;
        }

        let q0rg_id = first.q0rg_id;
        let layer_id = first.layer_id;
        let frame = self.session.current_frame;
        let Some((mut placements, background, layer_frame_count, frame_count, has_keyframe)) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .and_then(|q0rg| {
                let layer = q0rg
                    .layers
                    .iter()
                    .find(|layer| layer.layer_id == layer_id)?;
                if self.state.project.layer_metadata(q0rg_id, layer_id).kind == LayerKind::Folder {
                    return None;
                }
                let active = q0s_format::raster::active_placement_states_at(layer, frame);
                let selected_indices = references
                    .iter()
                    .map(|reference| reference.placement_idx)
                    .collect::<std::collections::HashSet<_>>();
                let active_indices = active
                    .iter()
                    .map(|placement| placement.index)
                    .collect::<std::collections::HashSet<_>>();
                if selected_indices.len() != references.len()
                    || !selected_indices.is_subset(&active_indices)
                {
                    return None;
                }
                let mut placements = Vec::new();
                let mut background = Vec::new();
                for (depth, active) in active.into_iter().enumerate() {
                    let source = layer.placements.get(active.index)?;
                    let placement = Placement {
                        pivot: source.pivot,
                        instance_id: source.instance_id,
                        frame,
                        target: source.target,
                        transform: active.transform,
                        tween: Tween::None,
                        fx: active.fx,
                    };
                    if selected_indices.contains(&active.index) {
                        placements.push((depth, placement));
                    } else {
                        background.push((depth, placement));
                    }
                }
                Some((
                    placements,
                    background,
                    layer.timeline_frame_count.unwrap_or(q0rg.frame_count),
                    q0rg.frame_count,
                    layer.has_keyframe(frame),
                ))
            })
        else {
            self.session.status =
                "select objects currently visible on one normal unlocked layer".to_string();
            return;
        };

        if placements.len() == 1 && has_keyframe {
            self.session.status = "selected object is already on this keyframe".to_string();
            return;
        }

        let extra_frames = match u16::try_from(placements.len().saturating_sub(1)) {
            Ok(extra) => extra,
            Err(_) => {
                self.session.status = "too many selected objects to spread across keyframes".into();
                return;
            }
        };
        let Some(new_layer_frame_count) = layer_frame_count.checked_add(extra_frames) else {
            self.session.status = "not enough timeline space to create keyframes".into();
            return;
        };
        let new_frame_count = frame_count.max(new_layer_frame_count);
        let Some(last_frame) = frame.checked_add(extra_frames) else {
            self.session.status = "not enough timeline space to create keyframes".into();
            return;
        };
        if last_frame >= new_frame_count {
            self.session.status = "not enough timeline space to create keyframes".into();
            return;
        }

        let before = self.state.project.clone();
        let mut updated = before.clone();
        if let Some(q0rg) = updated
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        {
            if let Some(layer) = q0rg
                .layers
                .iter_mut()
                .find(|layer| layer.layer_id == layer_id)
            {
                for source in &mut layer.placements {
                    if source.frame < frame
                        && source
                            .tween
                            .to_frame()
                            .is_some_and(|to_frame| to_frame >= frame)
                    {
                        source.tween = source.tween.with_to_frame(frame);
                    }
                }
            }
        }
        // Make consecutive cells on this row. The row-aware F5 operation
        // preserves every other layer's duration even at the shared tail.
        for _ in 0..extra_frames {
            if crate::timeline_edit::insert_hold_frames_after_selected_cells(
                &mut updated,
                q0rg_id,
                &[(layer_id, frame)],
            )
            .is_none()
            {
                self.session.status = "could not make room for the new keyframes".into();
                return;
            }
        }

        let Some(layer) = updated
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .and_then(|q0rg| {
                q0rg.layers
                    .iter_mut()
                    .find(|layer| layer.layer_id == layer_id)
            })
        else {
            return;
        };
        layer
            .placements
            .retain(|placement| placement.frame != frame);
        let mut first_placement_idx = layer.placements.len();
        for (offset, (selected_depth, placement)) in placements.drain(..).enumerate() {
            let keyframe = frame + offset as u16;
            layer.ensure_explicit_keyframe(keyframe);
            // Unselected objects remain on every generated key, in their
            // original depth order relative to that key's selected object.
            let mut contents = background.clone();
            contents.push((selected_depth, placement));
            contents.sort_by_key(|(depth, _)| *depth);
            for (depth, mut placement) in contents {
                placement.frame = keyframe;
                if offset == 0 && depth == selected_depth {
                    first_placement_idx = layer.placements.len();
                }
                layer.push_placement(placement);
            }
        }

        self.history.snapshot_with_session(&before, &self.session);
        self.state.project = updated;
        self.session.current_layer_id = layer_id;
        self.session.current_frame = frame;
        self.session.timeline_selection = Some(TimelineSelection::single(layer_id, frame));
        self.session.timeline_cell_selection = None;
        self.session.selection = Selection::Placement {
            q0rg_id,
            layer_id,
            placement_idx: first_placement_idx,
        };
        self.state.mark_dirty();
        self.textures.invalidate();
        self.session.status = format!(
            "spread {} objects across keyframes {}–{}",
            extra_frames + 1,
            frame + 1,
            last_frame + 1
        );
    }

    fn reorder_selection(&mut self, to_front: bool, one_step: bool) {
        if self.session.onion.edit_frames {
            crate::frame_edit::reorder_selection(self, to_front, one_step);
            return;
        }
        if self.selection_touches_locked_layer() {
            self.session.status = "layer is locked".to_string();
            return;
        }
        if !matches!(
            self.session.selection,
            Selection::Placement { .. } | Selection::Multi(_)
        ) {
            self.session.status = "select objects to change their drawing order".to_string();
            return;
        }
        let selection_before = self.session.selection.clone();
        let refs =
            crate::selection_edit::selected_object_refs(&self.state.project, &selection_before);
        let frame = self.session.current_frame;
        let make_orders = |project: &ProjectV2, refs: &[PlacementRef]| {
            let mut orders = Vec::new();
            for q0rg in &project.q0rgs {
                for layer in &q0rg.layers {
                    let selected: std::collections::HashSet<_> = refs
                        .iter()
                        .filter(|r| r.q0rg_id == q0rg.q0rg_id && r.layer_id == layer.layer_id)
                        .map(|r| r.placement_idx)
                        .collect();
                    if selected.is_empty() {
                        continue;
                    }
                    let slots: Vec<_> = crate::render::active_placements_at(layer, frame)
                        .into_iter()
                        .map(|(index, _)| index)
                        .collect();
                    let mut order = slots.clone();
                    if one_step {
                        if to_front {
                            for index in (0..order.len().saturating_sub(1)).rev() {
                                if selected.contains(&order[index])
                                    && !selected.contains(&order[index + 1])
                                {
                                    order.swap(index, index + 1);
                                }
                            }
                        } else {
                            for index in 1..order.len() {
                                if selected.contains(&order[index])
                                    && !selected.contains(&order[index - 1])
                                {
                                    order.swap(index, index - 1);
                                }
                            }
                        }
                    } else {
                        order.sort_by_key(|index| selected.contains(index) == to_front);
                    }
                    if order != slots {
                        orders.push((q0rg.q0rg_id, layer.layer_id, slots, order));
                    }
                }
            }
            orders
        };
        if make_orders(&self.state.project, &refs).is_empty() {
            self.session.status =
                "objects are already at the edge of the drawing order".to_string();
            return;
        }
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        let Some(mut refs) = crate::tools::materialize_placement_refs_for_edit(
            &mut self.state.project,
            &refs,
            frame,
        ) else {
            self.session.status = "could not change drawing order".to_string();
            return;
        };
        let orders = make_orders(&self.state.project, &refs);
        for (q0rg_id, layer_id, slots, order) in orders {
            let layer = self
                .state
                .project
                .q0rgs
                .iter_mut()
                .find(|q| q.q0rg_id == q0rg_id)
                .unwrap()
                .layers
                .iter_mut()
                .find(|l| l.layer_id == layer_id)
                .unwrap();
            let placements: Vec<_> = order
                .iter()
                .map(|index| layer.placements[*index].clone())
                .collect();
            for reference in refs
                .iter_mut()
                .filter(|r| r.q0rg_id == q0rg_id && r.layer_id == layer_id)
            {
                if let Some(position) = order
                    .iter()
                    .position(|index| *index == reference.placement_idx)
                {
                    reference.placement_idx = slots[position];
                }
            }
            for (slot, placement) in slots.into_iter().zip(placements) {
                layer.placements[slot] = placement;
            }
        }
        let refs = crate::selection_edit::selected_object_refs(
            &self.state.project,
            &Selection::Multi(refs),
        );
        self.session.selection = if refs.len() == 1 {
            Selection::Placement {
                q0rg_id: refs[0].q0rg_id,
                layer_id: refs[0].layer_id,
                placement_idx: refs[0].placement_idx,
            }
        } else {
            Selection::Multi(refs)
        };
        rebind_transform_pivot(
            &mut self.session.transform_pivot,
            &selection_before,
            &self.session.selection,
        );
        self.state.mark_dirty();
        self.textures.invalidate();
        self.session.status = match (to_front, one_step) {
            (true, true) => "brought forward one step",
            (false, true) => "sent backward one step",
            (true, false) => "brought to front",
            (false, false) => "sent to back",
        }
        .to_string();
    }

    fn current_layer_is_folder(&self) -> bool {
        self.state
            .project
            .layer_is_folder(self.session.current_q0rg_id, self.session.current_layer_id)
    }

    fn current_layer_is_locked(&self) -> bool {
        self.state
            .project
            .layer_is_locked(self.session.current_q0rg_id, self.session.current_layer_id)
    }

    fn current_layer_is_visible(&self) -> bool {
        self.state
            .project
            .layer_is_visible(self.session.current_q0rg_id, self.session.current_layer_id)
    }

    /// Whether timeline edits (keyframes, frames, tweens, moving and
    /// deleting cells) must leave this layer alone. A lock only protects the
    /// artwork on the stage, as in Animate; only a room layer this editor
    /// may not edit refuses its frames too.
    pub(crate) fn layer_refuses_timeline_edits(&self, q0rg_id: u16, layer_id: u16) -> bool {
        q0s_format::v2::layer_is_read_only(q0rg_id, layer_id)
    }

    fn timeline_selection_touches_locked_layer(&self, selection: TimelineSelection) -> bool {
        let q0rg_id = self.session.current_q0rg_id;
        let Some(q0rg) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == q0rg_id)
        else {
            return false;
        };
        let Some(anchor) = q0rg
            .layers
            .iter()
            .position(|layer| layer.layer_id == selection.anchor_layer_id)
        else {
            return false;
        };
        let Some(focus) = q0rg
            .layers
            .iter()
            .position(|layer| layer.layer_id == selection.focus_layer_id)
        else {
            return false;
        };
        let first = anchor.min(focus);
        let last = anchor.max(focus);
        q0rg.layers[first..=last].iter().any(|layer| {
            !self.state.project.layer_is_folder(q0rg_id, layer.layer_id)
                && self.layer_refuses_timeline_edits(q0rg_id, layer.layer_id)
        })
    }

    fn timeline_selection_touches_audio(&self, selection: TimelineSelection) -> bool {
        let q0rg_id = self.session.current_q0rg_id;
        let Some(q0rg) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        else {
            return false;
        };
        let Some(anchor_layer) = q0rg
            .layers
            .iter()
            .position(|layer| layer.layer_id == selection.anchor_layer_id)
        else {
            return false;
        };
        let Some(focus_layer) = q0rg
            .layers
            .iter()
            .position(|layer| layer.layer_id == selection.focus_layer_id)
        else {
            return false;
        };
        let first_layer = anchor_layer.min(focus_layer);
        let last_layer = anchor_layer.max(focus_layer);
        let first_frame = selection.anchor_frame.min(selection.focus_frame);
        let end_frame = selection
            .anchor_frame
            .max(selection.focus_frame)
            .saturating_add(1);
        self.state.project.audio_clips.iter().any(|clip| {
            if clip.q0rg_id != q0rg_id {
                return false;
            }
            let Some(layer_index) = q0rg
                .layers
                .iter()
                .position(|layer| layer.layer_id == clip.layer_id)
            else {
                return false;
            };
            if !(first_layer..=last_layer).contains(&layer_index) {
                return false;
            }
            q0s_format::v2::audio_clip_end_frame(&self.state.project, *clip)
                .is_some_and(|clip_end| first_frame < clip_end && clip.start_frame < end_frame)
        })
    }

    pub(crate) fn selection_touches_locked_layer(&self) -> bool {
        let locked =
            |q0rg_id: u16, layer_id: u16| self.state.project.layer_is_locked(q0rg_id, layer_id);
        match &self.session.selection {
            Selection::Placement {
                q0rg_id, layer_id, ..
            }
            | Selection::Path {
                q0rg_id, layer_id, ..
            } => locked(*q0rg_id, *layer_id),
            Selection::Paths(paths) => paths.iter().any(|path| locked(path.q0rg_id, path.layer_id)),
            Selection::StrokeSegment(segment) => {
                locked(segment.path.q0rg_id, segment.path.layer_id)
            }
            Selection::RawParts {
                fills,
                strokes,
                stroke_segments,
                objects,
            } => fills
                .iter()
                .chain(strokes)
                .map(|path| (path.q0rg_id, path.layer_id))
                .chain(
                    stroke_segments
                        .iter()
                        .map(|segment| (segment.path.q0rg_id, segment.path.layer_id)),
                )
                .chain(objects.iter().map(|item| (item.q0rg_id, item.layer_id)))
                .any(|(q0rg_id, layer_id)| locked(q0rg_id, layer_id)),
            Selection::PathPoints { path, .. } | Selection::SubselectPoints { path, .. } => {
                locked(path.q0rg_id, path.layer_id)
            }
            Selection::RawArea {
                placements,
                objects,
                ..
            } => placements
                .iter()
                .chain(objects)
                .any(|item| locked(item.q0rg_id, item.layer_id)),
            Selection::Mixed { paths, objects } => paths
                .iter()
                .map(|path| (path.q0rg_id, path.layer_id))
                .chain(objects.iter().map(|item| (item.q0rg_id, item.layer_id)))
                .any(|(q0rg_id, layer_id)| locked(q0rg_id, layer_id)),
            Selection::Multi(items) => items.iter().any(|item| locked(item.q0rg_id, item.layer_id)),
            Selection::None | Selection::Asset(_) | Selection::Q0rg(_) => false,
        }
    }

    fn current_q0rg_has_locked_artwork_layer(&self) -> bool {
        let q0rg_id = self.session.current_q0rg_id;
        self.state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .is_some_and(|q0rg| {
                q0rg.layers.iter().any(|layer| {
                    !self.state.project.layer_is_folder(q0rg_id, layer.layer_id)
                        && self.layer_refuses_timeline_edits(q0rg_id, layer.layer_id)
                })
            })
    }

    fn request_library_item_delete(&mut self, item: LibraryItem) {
        match item {
            LibraryItem::Asset(asset_id) => {
                if !self
                    .state
                    .project
                    .assets
                    .iter()
                    .any(|asset| asset.id() == asset_id)
                {
                    self.session.status = "library item no longer exists".to_string();
                    return;
                }
                let references = self.asset_reference_count(asset_id);
                if references > 0 {
                    self.pending_asset_delete = Some((asset_id, references));
                    self.session.status = format!(
                        "asset {asset_id} is used {references} time(s); confirmation required"
                    );
                } else {
                    self.session.selection = Selection::Asset(asset_id);
                    if self.delete_selection() {
                        self.session.status = format!("deleted asset {asset_id}");
                    }
                }
            }
            LibraryItem::Q0rg(q0rg_id) => {
                if q0rg_id == self.state.project.meta.entry_q0rg_id {
                    self.session.status = "the stage symbol cannot be deleted".to_string();
                    return;
                }
                if !self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .any(|q| q.q0rg_id == q0rg_id)
                {
                    self.session.status = "symbol no longer exists".to_string();
                    return;
                }
                let references = self.q0rg_reference_count(q0rg_id);
                if references > 0 {
                    self.pending_q0rg_delete = Some((q0rg_id, references));
                    self.session.status = format!(
                        "symbol {q0rg_id} is used {references} time(s); confirmation required"
                    );
                } else {
                    self.apply_q0rg_delete(q0rg_id);
                }
            }
        }
    }

    fn q0rg_reference_count(&self, q0rg_id: u16) -> usize {
        self.state
            .project
            .q0rgs
            .iter()
            .flat_map(|q0rg| &q0rg.layers)
            .flat_map(|layer| &layer.placements)
            .filter(|placement| matches!(placement.target, Target::Q0rg(id) if id == q0rg_id))
            .count()
    }

    fn apply_q0rg_delete(&mut self, q0rg_id: u16) {
        let project = &self.state.project;
        if !project.q0rgs.iter().any(|q0rg| q0rg.q0rg_id == q0rg_id) {
            return;
        }
        let scenes = project.scenes();
        let scene_name = scenes
            .iter()
            .find(|scene| scene.q0rg_id == q0rg_id)
            .map(|scene| scene.name.clone());
        let replacement = if q0rg_id == project.meta.entry_q0rg_id {
            let Some(scene) = scenes.iter().find(|scene| scene.q0rg_id != q0rg_id) else {
                self.session.status = "the project needs at least one scene".to_string();
                return;
            };
            Some(scene.q0rg_id)
        } else {
            None
        };
        self.history.snapshot_with_session(project, &self.session);
        let project = &mut self.state.project;
        if let Some(replacement) = replacement {
            project.set_entry_scene(replacement);
        }
        project.runtime.scene_cameras.remove(&q0rg_id);
        project.q0rgs.retain(|q| q.q0rg_id != q0rg_id);
        let runtime = &mut project.runtime;
        runtime
            .library_item_folders
            .remove(&q0s_format::v2::LibraryItemReference::Q0rg(q0rg_id));
        runtime.scenes.retain(|scene| scene.q0rg_id != q0rg_id);
        runtime.frame_labels.retain(|key, _| key.q0rg_id != q0rg_id);
        runtime
            .frame_scripts
            .retain(|script| script.q0rg_id != q0rg_id);
        project.audio_clips.retain(|clip| clip.q0rg_id != q0rg_id);
        project
            .layer_metadata
            .retain(|key, _| key.q0rg_id != q0rg_id);
        let mut removed_instances = std::collections::HashSet::new();
        let mut affected_timelines = std::collections::HashSet::new();
        for q0rg in &mut project.q0rgs {
            for layer in &mut q0rg.layers {
                layer.placements.retain(|placement| {
                    let removed = placement.target == Target::Q0rg(q0rg_id);
                    if removed {
                        affected_timelines.insert(q0rg.q0rg_id);
                        if placement.instance_id != 0 {
                            removed_instances.insert((q0rg.q0rg_id, placement.instance_id));
                        }
                    }
                    !removed
                });
            }
        }
        for q0rg in project
            .q0rgs
            .iter()
            .filter(|q| affected_timelines.contains(&q.q0rg_id))
        {
            for placement in q0rg.layers.iter().flat_map(|layer| &layer.placements) {
                removed_instances.remove(&(q0rg.q0rg_id, placement.instance_id));
            }
        }
        let instance_lost = |owner, instance| removed_instances.contains(&(owner, instance));
        runtime.instance_names.retain(|key, _| {
            key.q0rg_id != q0rg_id && !instance_lost(key.q0rg_id, key.instance_id)
        });
        runtime
            .physics
            .scenes
            .retain(|scene| scene.q0rg_id != q0rg_id);
        runtime
            .physics
            .liquids
            .retain(|liquid| liquid.q0rg_id != q0rg_id);
        runtime.physics.bodies.retain(|body| {
            body.q0rg_id != q0rg_id && !instance_lost(body.q0rg_id, body.instance_id)
        });
        runtime.physics.links.retain(|link| {
            link.q0rg_id != q0rg_id
                && !instance_lost(link.q0rg_id, link.from)
                && !instance_lost(link.q0rg_id, link.to)
        });
        runtime
            .particles
            .emitters
            .retain(|emitter| emitter.q0rg_id != q0rg_id);
        for emitter in &mut runtime.particles.emitters {
            if emitter
                .follow
                .is_some_and(|id| instance_lost(emitter.q0rg_id, id))
            {
                emitter.follow = None;
            }
        }
        runtime
            .lighting
            .setups
            .retain(|setup| setup.q0rg_id != q0rg_id);
        for setup in &mut runtime.lighting.setups {
            for light in &mut setup.lights {
                if light
                    .follow
                    .is_some_and(|id| instance_lost(setup.q0rg_id, id))
                {
                    light.follow = None;
                }
            }
        }
        runtime
            .scene3d
            .setups
            .retain(|setup| setup.q0rg_id != q0rg_id);
        for setup in &mut runtime.scene3d.setups {
            setup
                .physics
                .bodies
                .retain(|body| !instance_lost(setup.q0rg_id, body.instance_id));
            for light in &mut setup.lights {
                if light
                    .follow
                    .is_some_and(|id| instance_lost(setup.q0rg_id, id))
                {
                    light.follow = None;
                }
            }
        }
        runtime.scene3d.poses.retain(|pose| {
            pose.q0rg_id != q0rg_id && !instance_lost(pose.q0rg_id, pose.instance_id)
        });

        if self.session.current_q0rg_id == q0rg_id || self.session.breadcrumb.contains(&q0rg_id) {
            self.session.current_q0rg_id = q0rg_id;
            self.session.current_frame = 0;
            self.session.animation_preview_frame = 0;
            self.session.edit_in_place.clear();
            self.session.playing = false;
        }
        if affected_timelines.contains(&self.session.current_q0rg_id) {
            self.session.selection = Selection::None;
        }
        if self
            .session
            .frame_script_editor
            .as_ref()
            .is_some_and(|editor| editor.q0rg_id == q0rg_id)
        {
            self.session.frame_script_editor = None;
        }
        self.session.preview_loop_ranges.remove(&q0rg_id);
        self.session.outline_layers.retain(|(id, _)| *id != q0rg_id);
        self.session
            .timeline_row_heights
            .retain(|(id, _), _| *id != q0rg_id);
        self.session.reconcile_with(&self.state.project);
        self.q0enc.reconcile_with_project(&self.state.project);
        self.state.mark_dirty();
        self.textures.invalidate();
        self.session.status = scene_name.map_or_else(
            || format!("deleted symbol {q0rg_id}"),
            |name| format!("deleted scene {name}"),
        );
    }

    fn apply_library_items_delete(&mut self, items: &[LibraryItem]) {
        let entry_id = self.state.project.meta.entry_q0rg_id;
        let delete_q0rgs: std::collections::HashSet<u16> = items
            .iter()
            .filter_map(|item| match item {
                LibraryItem::Q0rg(id)
                    if *id != entry_id
                        && self.state.project.q0rgs.iter().any(|q| q.q0rg_id == *id) =>
                {
                    Some(*id)
                }
                _ => None,
            })
            .collect();
        let delete_assets: std::collections::HashSet<u16> = items
            .iter()
            .filter_map(|item| match item {
                LibraryItem::Asset(id)
                    if self.state.project.assets.iter().any(|a| a.id() == *id) =>
                {
                    Some(*id)
                }
                _ => None,
            })
            .collect();
        let deleted_count = delete_q0rgs.len() + delete_assets.len();
        if deleted_count == 0 {
            return;
        }
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        let project = &mut self.state.project;
        if !delete_assets.is_empty() {
            crate::tools::remove_assets_and_metadata(project, delete_assets.iter().copied());
            for &asset_id in &delete_assets {
                project
                    .runtime
                    .library_item_folders
                    .remove(&q0s_format::v2::LibraryItemReference::Asset(asset_id));
            }
            project
                .audio_clips
                .retain(|clip| !delete_assets.contains(&clip.asset_id));
        }
        if !delete_q0rgs.is_empty() {
            project
                .runtime
                .scene_cameras
                .retain(|id, _| !delete_q0rgs.contains(id));
            project.q0rgs.retain(|q| !delete_q0rgs.contains(&q.q0rg_id));
            for &q0rg_id in &delete_q0rgs {
                project
                    .runtime
                    .library_item_folders
                    .remove(&q0s_format::v2::LibraryItemReference::Q0rg(q0rg_id));
            }
            project
                .runtime
                .scenes
                .retain(|scene| !delete_q0rgs.contains(&scene.q0rg_id));
            project
                .runtime
                .frame_labels
                .retain(|key, _| !delete_q0rgs.contains(&key.q0rg_id));
            project
                .runtime
                .frame_scripts
                .retain(|script| !delete_q0rgs.contains(&script.q0rg_id));
            project
                .audio_clips
                .retain(|clip| !delete_q0rgs.contains(&clip.q0rg_id));
            project
                .layer_metadata
                .retain(|key, _| !delete_q0rgs.contains(&key.q0rg_id));
        }

        let mut removed_instances = std::collections::HashSet::new();
        let mut affected_timelines = std::collections::HashSet::new();
        for q0rg in &mut project.q0rgs {
            for layer in &mut q0rg.layers {
                layer.placements.retain(|placement| {
                    let removed = match placement.target {
                        Target::Q0rg(id) => delete_q0rgs.contains(&id),
                        Target::Asset(id) => delete_assets.contains(&id),
                    };
                    if removed {
                        affected_timelines.insert(q0rg.q0rg_id);
                        if placement.instance_id != 0 {
                            removed_instances.insert((q0rg.q0rg_id, placement.instance_id));
                        }
                    }
                    !removed
                });
            }
        }
        for q0rg in project
            .q0rgs
            .iter()
            .filter(|q| affected_timelines.contains(&q.q0rg_id))
        {
            for placement in q0rg.layers.iter().flat_map(|layer| &layer.placements) {
                removed_instances.remove(&(q0rg.q0rg_id, placement.instance_id));
            }
        }
        let instance_lost = |owner, instance| removed_instances.contains(&(owner, instance));
        let runtime = &mut project.runtime;
        runtime.instance_names.retain(|key, _| {
            !delete_q0rgs.contains(&key.q0rg_id) && !instance_lost(key.q0rg_id, key.instance_id)
        });
        runtime
            .physics
            .scenes
            .retain(|scene| !delete_q0rgs.contains(&scene.q0rg_id));
        runtime
            .physics
            .liquids
            .retain(|liquid| !delete_q0rgs.contains(&liquid.q0rg_id));
        runtime.physics.bodies.retain(|body| {
            !delete_q0rgs.contains(&body.q0rg_id) && !instance_lost(body.q0rg_id, body.instance_id)
        });
        runtime.physics.links.retain(|link| {
            !delete_q0rgs.contains(&link.q0rg_id)
                && !instance_lost(link.q0rg_id, link.from)
                && !instance_lost(link.q0rg_id, link.to)
        });
        runtime
            .particles
            .emitters
            .retain(|emitter| !delete_q0rgs.contains(&emitter.q0rg_id));
        for emitter in &mut runtime.particles.emitters {
            if emitter
                .follow
                .is_some_and(|id| instance_lost(emitter.q0rg_id, id))
            {
                emitter.follow = None;
            }
        }
        runtime
            .lighting
            .setups
            .retain(|setup| !delete_q0rgs.contains(&setup.q0rg_id));
        for setup in &mut runtime.lighting.setups {
            for light in &mut setup.lights {
                if light
                    .follow
                    .is_some_and(|id| instance_lost(setup.q0rg_id, id))
                {
                    light.follow = None;
                }
            }
        }
        runtime
            .scene3d
            .setups
            .retain(|setup| !delete_q0rgs.contains(&setup.q0rg_id));
        for setup in &mut runtime.scene3d.setups {
            setup
                .physics
                .bodies
                .retain(|body| !instance_lost(setup.q0rg_id, body.instance_id));
            for light in &mut setup.lights {
                if light
                    .follow
                    .is_some_and(|id| instance_lost(setup.q0rg_id, id))
                {
                    light.follow = None;
                }
            }
        }
        runtime.scene3d.poses.retain(|pose| {
            !delete_q0rgs.contains(&pose.q0rg_id) && !instance_lost(pose.q0rg_id, pose.instance_id)
        });

        if delete_q0rgs.contains(&self.session.current_q0rg_id)
            || self
                .session
                .breadcrumb
                .iter()
                .any(|id| delete_q0rgs.contains(id))
        {
            self.session.current_q0rg_id = entry_id;
            self.session.current_frame = 0;
            self.session.animation_preview_frame = 0;
            self.session.edit_in_place.clear();
            self.session.playing = false;
        }
        if affected_timelines.contains(&self.session.current_q0rg_id)
            || matches!(self.session.selection, Selection::Asset(id) if delete_assets.contains(&id))
            || matches!(self.session.selection, Selection::Q0rg(id) if delete_q0rgs.contains(&id))
        {
            self.session.selection = Selection::None;
        }
        if self
            .session
            .frame_script_editor
            .as_ref()
            .is_some_and(|editor| delete_q0rgs.contains(&editor.q0rg_id))
        {
            self.session.frame_script_editor = None;
        }
        self.session
            .preview_loop_ranges
            .retain(|id, _| !delete_q0rgs.contains(id));
        self.session
            .outline_layers
            .retain(|(id, _)| !delete_q0rgs.contains(id));
        self.session
            .timeline_row_heights
            .retain(|(id, _), _| !delete_q0rgs.contains(id));
        self.library_multi_selection.clear();
        self.library_selection = None;
        self.library_selection_anchor = None;
        self.session.reconcile_with(&self.state.project);
        self.q0enc.reconcile_with_project(&self.state.project);
        self.state.mark_dirty();
        self.textures.invalidate();
        self.session.status = format!("deleted {deleted_count} library item(s)");
    }

    fn request_layer_delete(&mut self, q0rg_id: u16, layer_id: u16) {
        let Some((start, end)) = self.layer_row_block_range(q0rg_id, layer_id) else {
            return;
        };
        let Some(q0rg) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        else {
            return;
        };
        let layer_count = end - start;
        let removed_layer_ids: std::collections::HashSet<u16> = q0rg.layers[start..end]
            .iter()
            .map(|layer| layer.layer_id)
            .collect();
        let item_count = q0rg.layers[start..end]
            .iter()
            .map(|layer| layer.placements.len() + layer.explicit_keyframes.len())
            .sum::<usize>()
            + self
                .state
                .project
                .audio_clips
                .iter()
                .filter(|clip| {
                    clip.q0rg_id == q0rg_id && removed_layer_ids.contains(&clip.layer_id)
                })
                .count()
            + self
                .state
                .project
                .runtime
                .frame_scripts
                .iter()
                .filter(|script| {
                    script.q0rg_id == q0rg_id && removed_layer_ids.contains(&script.layer_id)
                })
                .count();
        if item_count > 0 || layer_count > 1 {
            self.pending_layer_delete = Some((q0rg_id, layer_id, layer_count, item_count));
            self.session.status = "layer deletion requires confirmation".to_string();
        } else {
            self.apply_layer_delete(q0rg_id, layer_id);
        }
    }

    fn apply_layer_delete(&mut self, q0rg_id: u16, layer_id: u16) {
        let Some(q0rg_index) = self
            .state
            .project
            .q0rgs
            .iter()
            .position(|q0rg| q0rg.q0rg_id == q0rg_id)
        else {
            return;
        };
        let Some((start, end)) = self.layer_row_block_range(q0rg_id, layer_id) else {
            return;
        };
        let metadata = self.state.project.layer_metadata(q0rg_id, layer_id);
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        // Layers hanging from the ones going away keep their place on the stage.
        let leaving: Vec<u16> = self.state.project.q0rgs[q0rg_index].layers[start..end]
            .iter()
            .map(|layer| layer.layer_id)
            .collect();
        q0s_format::parenting::release_children(&mut self.state.project, q0rg_id, &leaving);
        let removed_ids: Vec<u16> = self.state.project.q0rgs[q0rg_index].layers[start..end]
            .iter()
            .map(|layer| layer.layer_id)
            .collect();
        let removed_instance_ids = self.state.project.q0rgs[q0rg_index].layers[start..end]
            .iter()
            .flat_map(|layer| &layer.placements)
            .filter_map(|placement| (placement.instance_id != 0).then_some(placement.instance_id))
            .collect::<std::collections::HashSet<_>>();
        self.state.project.q0rgs[q0rg_index]
            .layers
            .drain(start..end);
        self.state
            .project
            .audio_clips
            .retain(|clip| clip.q0rg_id != q0rg_id || !removed_ids.contains(&clip.layer_id));
        self.state
            .project
            .runtime
            .frame_scripts
            .retain(|script| script.q0rg_id != q0rg_id || !removed_ids.contains(&script.layer_id));
        self.state.project.runtime.instance_names.retain(|key, _| {
            key.q0rg_id != q0rg_id || !removed_instance_ids.contains(&key.instance_id)
        });
        self.state
            .project
            .layer_metadata
            .retain(|key, _| key.q0rg_id != q0rg_id || !removed_ids.contains(&key.layer_id));
        for (key, metadata) in &mut self.state.project.layer_metadata {
            if key.q0rg_id == q0rg_id
                && metadata
                    .mask_layer_id
                    .is_some_and(|mask_id| removed_ids.contains(&mask_id))
            {
                metadata.mask_layer_id = None;
            }
        }

        let has_drawable_layer = self.state.project.q0rgs[q0rg_index]
            .layers
            .iter()
            .any(|layer| !self.state.project.layer_is_folder(q0rg_id, layer.layer_id));
        if !has_drawable_layer {
            let next_id = self.state.project.q0rgs[q0rg_index]
                .layers
                .iter()
                .map(|layer| layer.layer_id)
                .max()
                .unwrap_or(0)
                .saturating_add(1)
                .max(1);
            self.state.project.q0rgs[q0rg_index].layers.push(Layer {
                layer_id: next_id,
                timeline_frame_count: Some(1),
                name: format!("Layer {next_id}"),
                explicit_keyframes: vec![0],
                placements: Vec::new(),
            });
        }
        self.session.layer_rename = None;
        crate::timeline_edit::sync_folder_timelines(&mut self.state.project, q0rg_id);
        self.session.reconcile_with(&self.state.project);
        self.state.mark_dirty();
        self.textures.invalidate();
        self.session.status = match metadata.kind {
            LayerKind::Folder => "deleted layer folder",
            LayerKind::Mask => "deleted mask layer",
            LayerKind::Normal => "deleted layer",
        }
        .to_string();
    }

    /// Return the model-order range occupied by a timeline row. Folder rows own
    /// their complete descendant subtree, stored contiguously before the folder.
    fn layer_row_block_range(&self, q0rg_id: u16, layer_id: u16) -> Option<(usize, usize)> {
        let q0rg = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)?;
        let index = q0rg
            .layers
            .iter()
            .position(|layer| layer.layer_id == layer_id)?;
        if !self.state.project.layer_is_folder(q0rg_id, layer_id) {
            return Some((index, index + 1));
        }
        let mut start = index;
        while start > 0
            && self.state.project.layer_is_descendant_of(
                q0rg_id,
                q0rg.layers[start - 1].layer_id,
                layer_id,
            )
        {
            start -= 1;
        }
        Some((start, index + 1))
    }

    fn apply_layer_tree(&mut self, q0rg_id: u16, nodes: &[LayerTreeNode]) -> bool {
        let Some(q0rg_index) = self
            .state
            .project
            .q0rgs
            .iter()
            .position(|q0rg| q0rg.q0rg_id == q0rg_id)
        else {
            return false;
        };
        let current_layers = self.state.project.q0rgs[q0rg_index].layers.clone();
        let mut model_ids = Vec::with_capacity(current_layers.len());
        let mut parent_by_child = std::collections::HashMap::new();
        flatten_layer_tree_model_order(nodes, None, &mut model_ids, &mut parent_by_child);
        if model_ids.len() != current_layers.len() {
            return false;
        }

        let current_ids = current_layers
            .iter()
            .map(|layer| layer.layer_id)
            .collect::<Vec<_>>();
        let parent_changed = current_layers.iter().any(|layer| {
            self.state
                .project
                .layer_parent_folder(q0rg_id, layer.layer_id)
                != parent_by_child.get(&layer.layer_id).copied()
        });
        if current_ids == model_ids && !parent_changed {
            return false;
        }

        let mut layers_by_id = current_layers
            .into_iter()
            .map(|layer| (layer.layer_id, layer))
            .collect::<std::collections::HashMap<_, _>>();
        let mut reordered = Vec::with_capacity(model_ids.len());
        for id in model_ids {
            let Some(layer) = layers_by_id.remove(&id) else {
                return false;
            };
            reordered.push(layer);
        }
        self.state.project.q0rgs[q0rg_index].layers = reordered;

        let layer_ids = self.state.project.q0rgs[q0rg_index]
            .layers
            .iter()
            .map(|layer| layer.layer_id)
            .collect::<Vec<_>>();
        for layer_id in layer_ids {
            let key = LayerKey::new(q0rg_id, layer_id);
            let mut metadata = self.state.project.layer_metadata(q0rg_id, layer_id);
            metadata.parent_folder_id = parent_by_child.get(&layer_id).copied();
            if metadata == LayerMetadata::default() {
                self.state.project.layer_metadata.remove(&key);
            } else {
                self.state.project.layer_metadata.insert(key, metadata);
            }
        }
        true
    }

    fn move_layer_block(&mut self, q0rg_id: u16, layer_id: u16, direction: i8) {
        if direction == 0 {
            return;
        }
        let Some(q0rg) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        else {
            return;
        };
        let mut nodes = build_layer_tree(&self.state.project, q0rg_id, &q0rg.layers);
        if !move_layer_tree_sibling(&mut nodes, layer_id, direction) {
            return;
        }
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        if !self.apply_layer_tree(q0rg_id, &nodes) {
            return;
        }
        self.state.mark_dirty();
        self.session.status = if direction < 0 {
            "layer moved up"
        } else {
            "layer moved down"
        }
        .to_string();
    }

    fn drop_layer(&mut self, q0rg_id: u16, layer_id: u16, target: LayerDropTarget) {
        self.drop_layer_group(q0rg_id, &[layer_id], target);
    }

    fn drop_layer_group(&mut self, q0rg_id: u16, layer_ids: &[u16], target: LayerDropTarget) {
        let Some(q0rg) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        else {
            return;
        };
        let mut selected = layer_ids
            .iter()
            .copied()
            .filter(|layer_id| q0rg.layers.iter().any(|layer| layer.layer_id == *layer_id))
            .collect::<Vec<_>>();
        selected.dedup();
        if selected.is_empty() {
            return;
        }

        // If a folder and one of its visible children are both in the range,
        // move the folder once; its child already travels with it.
        let roots = selected
            .iter()
            .copied()
            .filter(|layer_id| {
                !selected.iter().any(|ancestor| {
                    ancestor != layer_id
                        && self
                            .state
                            .project
                            .layer_is_descendant_of(q0rg_id, *layer_id, *ancestor)
                })
            })
            .collect::<Vec<_>>();
        if roots.is_empty() {
            return;
        }

        let direct_mask_update = match target {
            LayerDropTarget::IntoMask(mask_id) => Some(Some(mask_id)),
            LayerDropTarget::OutOfMask => Some(None),
            _ => None,
        };
        if let Some(mask_layer_id) = direct_mask_update {
            self.assign_layer_mask_group(q0rg_id, &roots, mask_layer_id);
            return;
        }

        let mask_update_target = match target {
            LayerDropTarget::Before {
                layer_id: target_id,
                ..
            }
            | LayerDropTarget::After {
                layer_id: target_id,
                ..
            } if !roots.contains(&target_id) => {
                Some(self.state.project.layer_mask_source(q0rg_id, target_id))
            }
            _ => None,
        };
        let mask_updates = mask_update_target
            .map(|mask_layer_id| {
                roots
                    .iter()
                    .copied()
                    .filter(|layer_id| Some(*layer_id) != mask_layer_id)
                    .map(|layer_id| (layer_id, mask_layer_id))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if mask_updates.iter().any(|(layer_id, mask_layer_id)| {
            mask_layer_id.is_some_and(|mask_id| {
                !self.layer_mask_assignment_valid(q0rg_id, *layer_id, mask_id)
            })
        }) {
            self.session.status = "that move would create a circular mask".to_string();
            return;
        }

        let mut nodes = build_layer_tree(&self.state.project, q0rg_id, &q0rg.layers);
        let dragged_nodes = roots
            .iter()
            .filter_map(|layer_id| take_layer_tree_node(&mut nodes, *layer_id))
            .collect::<Vec<_>>();
        if dragged_nodes.is_empty() {
            return;
        }

        let inserted = match target {
            LayerDropTarget::IntoFolder(folder_id) => {
                if dragged_nodes
                    .iter()
                    .any(|node| layer_tree_contains(node, folder_id))
                    || !self.state.project.layer_is_folder(q0rg_id, folder_id)
                {
                    false
                } else if let Some(children) = layer_tree_children_mut(&mut nodes, Some(folder_id))
                {
                    children.splice(0..0, dragged_nodes);
                    true
                } else {
                    false
                }
            }
            LayerDropTarget::IntoMask(_) | LayerDropTarget::OutOfMask => false,
            LayerDropTarget::Before {
                layer_id: target_id,
                parent_folder_id,
            }
            | LayerDropTarget::After {
                layer_id: target_id,
                parent_folder_id,
            } => {
                let Some(container_target_id) = layer_child_at_parent(
                    &self.state.project,
                    q0rg_id,
                    target_id,
                    parent_folder_id,
                ) else {
                    return;
                };
                if dragged_nodes
                    .iter()
                    .any(|node| layer_tree_contains(node, container_target_id))
                {
                    false
                } else {
                    let before = matches!(target, LayerDropTarget::Before { .. });
                    if let Some(container) = layer_tree_children_mut(&mut nodes, parent_folder_id) {
                        if let Some(target_index) = container
                            .iter()
                            .position(|node| node.layer_id == container_target_id)
                        {
                            let insert_at = target_index + usize::from(!before);
                            container.splice(insert_at..insert_at, dragged_nodes);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
            }
        };
        if !inserted {
            return;
        }
        if !layer_tree_depth_within_limit(&nodes, 0) {
            self.session.status = "maximum layer folder nesting depth reached".to_string();
            return;
        }

        let mask_changed = mask_updates.iter().any(|(layer_id, mask_layer_id)| {
            self.state
                .project
                .layer_metadata(q0rg_id, *layer_id)
                .mask_layer_id
                != *mask_layer_id
        });
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        let tree_changed = self.apply_layer_tree(q0rg_id, &nodes);
        for (layer_id, mask_layer_id) in mask_updates {
            self.write_layer_mask_assignment(q0rg_id, layer_id, mask_layer_id);
        }
        if !tree_changed && !mask_changed {
            return;
        }
        let primary_layer_id = roots[0];
        self.session.current_layer_id = primary_layer_id;
        self.session.timeline_selection = None;
        self.session.timeline_layer_selection =
            Some(TimelineLayerSelection::single(primary_layer_id));
        self.session.timeline_scroll_to_layer = Some((q0rg_id, primary_layer_id));
        self.state.mark_dirty();
        self.session.status = if mask_changed {
            if mask_update_target.flatten().is_some() {
                "layer moved into mask".to_string()
            } else {
                "layer moved out of mask".to_string()
            }
        } else if roots.len() > 1 {
            format!("moved {} layers by drag-and-drop", roots.len())
        } else {
            "layer moved by drag-and-drop".to_string()
        };
    }

    fn layer_mask_assignment_valid(&self, q0rg_id: u16, layer_id: u16, mask_id: u16) -> bool {
        let project = &self.state.project;
        let Some(q0rg) = project.q0rgs.iter().find(|q0rg| q0rg.q0rg_id == q0rg_id) else {
            return false;
        };
        q0rg.layers.iter().any(|layer| layer.layer_id == layer_id)
            && q0rg.layers.iter().any(|layer| layer.layer_id == mask_id)
            && project.layer_metadata(q0rg_id, mask_id).kind == LayerKind::Mask
            && !project.layer_is_descendant_of(q0rg_id, mask_id, layer_id)
            && !project
                .layer_mask_sources(q0rg_id, mask_id)
                .contains(&layer_id)
    }

    fn write_layer_mask_assignment(
        &mut self,
        q0rg_id: u16,
        layer_id: u16,
        mask_layer_id: Option<u16>,
    ) -> bool {
        let key = LayerKey::new(q0rg_id, layer_id);
        let mut metadata = self.state.project.layer_metadata(q0rg_id, layer_id);
        if metadata.mask_layer_id == mask_layer_id {
            return false;
        }
        metadata.mask_layer_id = mask_layer_id;
        if metadata == LayerMetadata::default() {
            self.state.project.layer_metadata.remove(&key);
        } else {
            self.state.project.layer_metadata.insert(key, metadata);
        }
        true
    }

    fn assign_layer_mask_group(
        &mut self,
        q0rg_id: u16,
        layer_ids: &[u16],
        mask_layer_id: Option<u16>,
    ) {
        let mut unique_ids = Vec::with_capacity(layer_ids.len());
        for layer_id in layer_ids {
            if !unique_ids.contains(layer_id) {
                unique_ids.push(*layer_id);
            }
        }
        if unique_ids.is_empty() {
            return;
        }
        if mask_layer_id.is_some_and(|mask_id| {
            unique_ids
                .iter()
                .any(|layer_id| !self.layer_mask_assignment_valid(q0rg_id, *layer_id, mask_id))
        }) {
            self.session.status = "that move would create a circular mask".to_string();
            return;
        }
        let changed = unique_ids.iter().any(|layer_id| {
            self.state
                .project
                .layer_metadata(q0rg_id, *layer_id)
                .mask_layer_id
                != mask_layer_id
        });
        if !changed {
            return;
        }

        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        for layer_id in &unique_ids {
            self.write_layer_mask_assignment(q0rg_id, *layer_id, mask_layer_id);
        }
        self.session.current_layer_id = unique_ids[0];
        self.session.timeline_selection = None;
        self.session.timeline_layer_selection = Some(TimelineLayerSelection::single(unique_ids[0]));
        self.session.timeline_scroll_to_layer = Some((q0rg_id, unique_ids[0]));
        self.state.mark_dirty();
        self.session.status = if mask_layer_id.is_some() {
            "layer moved into mask"
        } else {
            "layer moved out of mask"
        }
        .to_string();
    }

    fn indent_layer(&mut self, q0rg_id: u16, layer_id: u16) {
        let parent = self.state.project.layer_parent_folder(q0rg_id, layer_id);
        let Some(q0rg) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        else {
            return;
        };
        let siblings = q0rg
            .layers
            .iter()
            .rev()
            .filter(|layer| {
                self.state
                    .project
                    .layer_parent_folder(q0rg_id, layer.layer_id)
                    == parent
            })
            .map(|layer| layer.layer_id)
            .collect::<Vec<_>>();
        let Some(index) = siblings.iter().position(|id| *id == layer_id) else {
            return;
        };
        let Some(folder_id) = index
            .checked_sub(1)
            .and_then(|index| siblings.get(index))
            .copied()
        else {
            self.session.status = "put a folder directly above the layer first".to_string();
            return;
        };
        if !self.state.project.layer_is_folder(q0rg_id, folder_id) {
            self.session.status = "put a folder directly above the layer first".to_string();
            return;
        }
        self.drop_layer(q0rg_id, layer_id, LayerDropTarget::IntoFolder(folder_id));
        if self.state.project.layer_parent_folder(q0rg_id, layer_id) == Some(folder_id) {
            self.session.status = "layer moved into folder".to_string();
        }
    }

    fn outdent_layer(&mut self, q0rg_id: u16, layer_id: u16) {
        let Some(folder_id) = self.state.project.layer_parent_folder(q0rg_id, layer_id) else {
            return;
        };
        let grandparent = self.state.project.layer_parent_folder(q0rg_id, folder_id);
        self.drop_layer(
            q0rg_id,
            layer_id,
            LayerDropTarget::After {
                layer_id: folder_id,
                parent_folder_id: grandparent,
            },
        );
        if self.state.project.layer_parent_folder(q0rg_id, layer_id) == grandparent {
            self.session.status = "layer moved out of folder".to_string();
        }
    }

    fn asset_reference_count(&self, asset_id: u16) -> usize {
        let placement_refs = self
            .state
            .project
            .q0rgs
            .iter()
            .flat_map(|q0rg| &q0rg.layers)
            .flat_map(|layer| &layer.placements)
            .filter(|placement| matches!(placement.target, Target::Asset(id) if id == asset_id))
            .count();
        placement_refs
            + self
                .state
                .project
                .audio_clips
                .iter()
                .filter(|clip| clip.asset_id == asset_id)
                .count()
    }

    fn request_frame_count_change(&mut self, q0rg_id: u16, requested: u16) {
        let requested = requested.max(1);
        let Some(q0rg) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        else {
            self.session.status = "symbol is no longer available".to_string();
            return;
        };
        if q0rg.frame_count == requested {
            return;
        }

        let removed_keyframes = q0rg
            .layers
            .iter()
            .map(|layer| {
                layer
                    .keyframe_frames()
                    .into_iter()
                    .filter(|frame| *frame >= requested)
                    .count()
            })
            .sum();
        let removed_tweens = q0rg
            .layers
            .iter()
            .flat_map(|layer| &layer.placements)
            .filter(|placement| {
                placement
                    .tween
                    .to_frame()
                    .is_some_and(|to_frame| to_frame >= requested)
            })
            .count();
        let removed_audio = self
            .state
            .project
            .audio_clips
            .iter()
            .filter(|clip| clip.q0rg_id == q0rg_id && clip.start_frame >= requested)
            .count();
        let removed_frame_scripts = self
            .state
            .project
            .runtime
            .frame_scripts
            .iter()
            .filter(|script| script.q0rg_id == q0rg_id && script.frame >= requested)
            .count();
        let removed_frame_labels = self
            .state
            .project
            .runtime
            .frame_labels
            .keys()
            .filter(|key| key.q0rg_id == q0rg_id && key.frame >= requested)
            .count();
        let (removed_camera_keys, removed_camera_tweens) =
            if self.state.project.is_scene_root(q0rg_id) {
                (
                    self.state
                        .project
                        .scene_camera(q0rg_id)
                        .keys
                        .iter()
                        .filter(|key| key.frame >= requested)
                        .count(),
                    self.state
                        .project
                        .scene_camera(q0rg_id)
                        .keys
                        .iter()
                        .filter(|key| {
                            key.tween
                                .to_frame()
                                .is_some_and(|to_frame| to_frame >= requested)
                        })
                        .count(),
                )
            } else {
                (0, 0)
            };

        if requested < q0rg.frame_count
            && (removed_keyframes > 0
                || removed_tweens > 0
                || removed_audio > 0
                || removed_frame_scripts > 0
                || removed_frame_labels > 0
                || removed_camera_keys > 0
                || removed_camera_tweens > 0)
        {
            self.pending_frame_truncate = Some((
                q0rg_id,
                requested,
                removed_keyframes,
                removed_tweens,
                removed_audio,
                removed_frame_scripts,
            ));
            self.session.status = "reducing frames requires confirmation".to_string();
            return;
        }
        self.apply_frame_count(q0rg_id, requested);
    }

    fn apply_frame_count(&mut self, q0rg_id: u16, frame_count: u16) {
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        let frame_count = frame_count.max(1);
        self.state
            .project
            .runtime
            .frame_labels
            .retain(|key, _| key.q0rg_id != q0rg_id || key.frame < frame_count);
        self.state
            .project
            .audio_clips
            .retain(|clip| clip.q0rg_id != q0rg_id || clip.start_frame < frame_count);
        self.state
            .project
            .runtime
            .frame_scripts
            .retain(|script| script.q0rg_id != q0rg_id || script.frame < frame_count);
        if let Some(camera) = self
            .state
            .project
            .is_scene_root(q0rg_id)
            .then_some(())
            .and_then(|()| self.state.project.scene_camera_mut(q0rg_id))
        {
            camera.keys.retain(|key| key.frame < frame_count);
            for key in &mut camera.keys {
                if key
                    .tween
                    .to_frame()
                    .is_some_and(|to_frame| to_frame >= frame_count)
                {
                    key.tween = Tween::None;
                }
            }
        }
        if self
            .session
            .frame_script_editor
            .as_ref()
            .is_some_and(|editor| editor.q0rg_id == q0rg_id && editor.frame >= frame_count)
        {
            self.session.frame_script_editor = None;
        }
        let Some(q0rg) = self
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        else {
            return;
        };
        q0rg.frame_count = frame_count;
        for layer in &mut q0rg.layers {
            layer
                .explicit_keyframes
                .retain(|frame| *frame < q0rg.frame_count);
            layer
                .placements
                .retain(|placement| placement.frame < q0rg.frame_count);
            for placement in &mut layer.placements {
                if placement
                    .tween
                    .to_frame()
                    .is_some_and(|to_frame| to_frame >= q0rg.frame_count)
                {
                    placement.tween = Tween::None;
                }
            }
        }
        if self.session.current_q0rg_id == q0rg_id {
            self.session.current_frame = self
                .session
                .current_frame
                .min(q0rg.frame_count.saturating_sub(1));
        }
        let final_frame_count = q0rg.frame_count;
        for placement in self
            .state
            .project
            .q0rgs
            .iter_mut()
            .flat_map(|q| &mut q.layers)
            .flat_map(|layer| &mut layer.placements)
            .filter(|p| p.target == Target::Q0rg(q0rg_id))
        {
            let playback = &mut placement.fx.q0rg_playback;
            playback.single_frame = playback
                .single_frame
                .min(final_frame_count.saturating_sub(1));
        }
        self.session.selection = Selection::None;
        self.state.mark_dirty();
        self.session.status = format!("symbol length: {} frame(s)", final_frame_count);
    }

    /// Convert the current selection — one placement *or* a marquee multi —
    /// into a fresh q0rg symbol. Internal placements keep their original
    /// stage-space transforms so the visual result is byte-identical to
    /// before; the new outer placement uses IDENTITY transform and points
    /// at the new q0rg, so dragging it moves the whole group as one unit.
    fn convert_selection_to_q0rg_impl(&mut self, as_group: bool) {
        let selection_before = self.session.selection.clone();
        let label = if as_group {
            "Group"
        } else {
            "Convert to Symbol"
        };
        if !crate::selection_edit::selection_can_clip(&selection_before) {
            self.session.status = format!("{label}: select graphics or objects first");
            return;
        }
        if self.selection_touches_locked_layer() {
            self.session.status = if as_group {
                "locked artwork cannot be grouped".to_string()
            } else {
                "locked artwork cannot be converted".to_string()
            };
            return;
        }
        let Some(new_q0rg_id) = self
            .state
            .project
            .q0rgs
            .iter()
            .map(|q0rg| q0rg.q0rg_id)
            .max()
            .unwrap_or(0)
            .checked_add(1)
        else {
            self.session.status = "no free symbol ids".to_string();
            return;
        };
        let frame = self.session.current_frame;
        // The symbol's registration point goes at the art's top-left, as
        // Animate puts it, and the instance sits there: its X and Y then say
        // where the symbol is, rather than reading 0, 0 wherever it was.
        // Whole pixels: moving the art by a whole number keeps every point
        // exactly where it was once the instance puts it back, and keeps
        // glows and edges on the same pixel grid.
        let registration = crate::tools::selection_top_left(self)
            .map(|(x, y)| (x.floor(), y.floor()))
            .unwrap_or((0.0, 0.0));
        let area = match &self.session.selection {
            Selection::RawArea {
                placements,
                objects,
                bounds_min,
                bounds_max,
                clip_region,
            } => Some((
                placements.clone(),
                objects.clone(),
                *bounds_min,
                *bounds_max,
                clip_region.clone(),
            )),
            _ => None,
        };
        // Keep one undo entry for the whole conversion, including raw splits
        // and hold-key isolation. A failed normalization leaves the project intact.
        let project_before = self.state.project.clone();
        let materialized = if let Some((raw, objects, ..)) = &area {
            let refs: Vec<_> = raw.iter().chain(objects).copied().collect();
            crate::tools::materialize_placement_refs_for_edit(&mut self.state.project, &refs, frame)
        } else {
            crate::tools::materialize_selection_for_symbol(self, &selection_before)
        };
        let Some(materialized) = materialized else {
            self.state.project = project_before;
            self.state.mark_render_dirty();
            self.textures.invalidate();
            self.session.status = "Convert to Symbol: selection is no longer available".to_string();
            return;
        };
        let area = area.map(|(raw, objects, min, max, clip)| {
            let raw_count = raw.len();
            debug_assert_eq!(materialized.len(), raw_count + objects.len());
            (
                materialized[..raw_count].to_vec(),
                materialized[raw_count..].to_vec(),
                min,
                max,
                clip,
            )
        });
        // Selection order and numeric layer ids are not drawing order.
        let refs = crate::selection_edit::selected_object_refs(
            &self.state.project,
            &Selection::Multi(materialized),
        );
        let Some(anchor) = refs.last().copied() else {
            self.state.project = project_before;
            self.state.mark_render_dirty();
            self.textures.invalidate();
            self.session.status = "Convert to Symbol: selection is empty".to_string();
            return;
        };
        let parent_q0rg_id = anchor.q0rg_id;
        if refs
            .iter()
            .any(|reference| reference.q0rg_id != parent_q0rg_id)
        {
            self.state.project = project_before;
            self.state.mark_render_dirty();
            self.textures.invalidate();
            self.session.status = "Select objects from one symbol before converting".to_string();
            return;
        }
        let parent = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == parent_q0rg_id)
            .unwrap();
        let anchor_layer = parent
            .layers
            .iter()
            .find(|layer| layer.layer_id == anchor.layer_id)
            .unwrap();
        // Everything after the highest selected placement remains untouched.
        // Counting that tail also handles partially retained raw placements.
        let trailing_placements = anchor_layer.placements.len() - anchor.placement_idx - 1;
        let mut new_layers = Vec::new();
        let mut area_payloads = Vec::new();
        for layer in &parent.layers {
            let mine: Vec<_> = refs
                .iter()
                .filter(|reference| reference.layer_id == layer.layer_id)
                .collect();
            if mine.is_empty() {
                continue;
            }
            let layer_id = new_layers.len() as u16 + 1;
            let mut placements = Vec::new();
            for reference in mine {
                if let Some((raw, objects, min, max, clip)) = &area {
                    // Capture each depth separately; one combined clipboard puts
                    // all raw graphics below all symbols and loses interleaving.
                    let whole_object = objects.contains(reference);
                    let selection = Selection::RawArea {
                        placements: if !whole_object && raw.contains(reference) {
                            vec![*reference]
                        } else {
                            Vec::new()
                        },
                        objects: if whole_object {
                            vec![*reference]
                        } else {
                            Vec::new()
                        },
                        bounds_min: *min,
                        bounds_max: *max,
                        clip_region: clip.clone(),
                    };
                    let payload =
                        crate::selection_edit::capture_clipboard(&self.state.project, &selection);
                    if !payload.is_empty() {
                        area_payloads.push((layer_id, payload));
                    }
                } else {
                    let mut placement = layer.placements[reference.placement_idx].clone();
                    placement.instance_id = 0;
                    placement.frame = 0;
                    placement.tween = Tween::None;
                    placements.push(placement);
                }
            }
            new_layers.push(Layer {
                layer_id,
                timeline_frame_count: None,
                name: layer.name.clone(),
                explicit_keyframes: Vec::new(),
                placements,
            });
        }
        if area.is_some() && area_payloads.is_empty() {
            self.state.project = project_before;
            self.state.mark_render_dirty();
            self.textures.invalidate();
            self.session.status = format!("{label}: selection is empty");
            return;
        }
        let symbol_name = if as_group {
            crate::graphics::group_name(new_q0rg_id)
        } else {
            unique_symbol_name(&self.state.project, &format!("Symbol {new_q0rg_id}"), None)
        };
        self.history
            .snapshot_with_session(&project_before, &self.session);
        self.state.project.q0rgs.push(Q0rg {
            q0rg_id: new_q0rg_id,
            name: symbol_name,
            frame_count: 1,
            script: String::new(),
            layers: new_layers,
        });
        for (layer_id, payload) in area_payloads {
            crate::selection_edit::paste_payload(
                &mut self.state.project,
                new_q0rg_id,
                layer_id,
                0,
                &payload,
                q0s_format::v2::Vec2::new(0.0, 0.0),
            );
        }
        if let Some((raw, objects, min, max, clip)) = &area {
            crate::selection_edit::remove_raw_area_and_objects(
                &mut self.state.project,
                raw,
                objects,
                *min,
                *max,
                clip.as_ref(),
                frame,
            );
        } else {
            let parent = self
                .state
                .project
                .q0rgs
                .iter_mut()
                .find(|q0rg| q0rg.q0rg_id == parent_q0rg_id)
                .unwrap();
            for layer in &mut parent.layers {
                for reference in refs
                    .iter()
                    .rev()
                    .filter(|reference| reference.layer_id == layer.layer_id)
                {
                    layer.placements.remove(reference.placement_idx);
                }
                if refs
                    .iter()
                    .any(|reference| reference.layer_id == layer.layer_id)
                {
                    layer.ensure_explicit_keyframe(frame);
                }
            }
        }
        let layer = self
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == parent_q0rg_id)
            .unwrap()
            .layers
            .iter_mut()
            .find(|layer| layer.layer_id == anchor.layer_id)
            .unwrap();
        let placement_idx = layer.placements.len().saturating_sub(trailing_placements);
        layer.extend_timeline_through(frame);
        layer.placements.insert(
            placement_idx,
            Placement {
                pivot: None,
                instance_id: 0,
                frame,
                target: Target::Q0rg(new_q0rg_id),
                transform: Transform2D {
                    tx: registration.0,
                    ty: registration.1,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            },
        );
        crate::selection_edit::move_symbol_content(
            &mut self.state.project,
            new_q0rg_id,
            q0s_format::v2::Vec2::new(-registration.0, -registration.1),
        );
        self.session.current_layer_id = anchor.layer_id;
        self.session.timeline_scroll_to_layer = Some((parent_q0rg_id, anchor.layer_id));
        self.session.selection = Selection::Placement {
            q0rg_id: parent_q0rg_id,
            layer_id: anchor.layer_id,
            placement_idx,
        };
        rebind_transform_pivot(
            &mut self.session.transform_pivot,
            &selection_before,
            &self.session.selection,
        );
        self.state.mark_dirty();
        self.textures.invalidate();
        self.session.status = if as_group {
            format!(
                "Grouped {} object{}",
                refs.len(),
                if refs.len() == 1 { "" } else { "s" }
            )
        } else {
            format!(
                "Symbol {new_q0rg_id} created from {} object{}",
                refs.len(),
                if refs.len() == 1 { "" } else { "s" }
            )
        };
    }

    pub(crate) fn q0rgify_timeline_target(&self) -> Option<(Vec<u16>, u16, u16)> {
        let project = &self.state.project;
        let q0rg_id = self.session.current_q0rg_id;
        let q0rg = project.q0rgs.iter().find(|q| q.q0rg_id == q0rg_id)?;
        let max_frame = q0rg.frame_count.saturating_sub(1);

        let (selected_set, first_frame, last_frame): (std::collections::HashSet<u16>, u16, u16) =
            if let Some(layer_sel) = self.session.timeline_layer_selection {
                let ids = crate::timeline_edit::selected_layer_ids(project, q0rg_id, layer_sel)?;
                let non_folder: std::collections::HashSet<u16> = ids
                    .into_iter()
                    .filter(|&id| !project.layer_is_folder(q0rg_id, id))
                    .collect();
                if non_folder.is_empty() {
                    return None;
                }
                let max_len = q0rg
                    .layers
                    .iter()
                    .filter(|l| non_folder.contains(&l.layer_id))
                    .map(|l| {
                        l.timeline_frame_count
                            .unwrap_or(q0rg.frame_count)
                            .min(q0rg.frame_count)
                    })
                    .max()
                    .unwrap_or(1)
                    .max(1);
                (non_folder, 0, max_len.saturating_sub(1).min(max_frame))
            } else if let Some(frame_sel) = self.session.timeline_selection {
                let (ids, first, last) =
                    crate::timeline_edit::selected_frame_bounds(project, q0rg_id, frame_sel)?;
                (
                    ids.into_iter().collect(),
                    first.min(max_frame),
                    last.min(max_frame),
                )
            } else if let Some((cell_q0rg_id, cells)) = &self.session.timeline_cell_selection {
                if *cell_q0rg_id != q0rg_id {
                    return None;
                }
                let mut set = std::collections::HashSet::new();
                let mut first = u16::MAX;
                let mut last = 0_u16;
                for &(layer_id, frame) in cells {
                    if !project.layer_is_folder(q0rg_id, layer_id) {
                        set.insert(layer_id);
                        first = first.min(frame);
                        last = last.max(frame);
                    }
                }
                if set.is_empty() {
                    return None;
                }
                (set, first.min(max_frame), last.min(max_frame))
            } else {
                let layer_id = self.session.current_layer_id;
                if project.layer_is_folder(q0rg_id, layer_id) {
                    return None;
                }
                let frame = self.session.current_frame.min(max_frame);
                let mut set = std::collections::HashSet::new();
                set.insert(layer_id);
                (set, frame, frame)
            };

        let layers_bottom_to_top: Vec<u16> = q0rg
            .layers
            .iter()
            .filter(|layer| selected_set.contains(&layer.layer_id))
            .map(|layer| layer.layer_id)
            .collect();
        if layers_bottom_to_top.is_empty() {
            return None;
        }
        if layers_bottom_to_top
            .iter()
            .any(|&layer_id| project.layer_is_locked(q0rg_id, layer_id))
        {
            return None;
        }
        Some((
            layers_bottom_to_top,
            first_frame,
            last_frame.max(first_frame),
        ))
    }

    pub(crate) fn can_q0rgify_timeline_selection(&self) -> bool {
        !self.camera_track_is_selected() && self.q0rgify_timeline_target().is_some()
    }

    fn q0rgify_timeline_selection(&mut self) {
        if self.camera_track_is_selected() {
            self.session.status =
                "Q0rgify: select artwork frames, not the camera track".to_string();
            return;
        }
        let Some((layers_bottom_to_top, first_frame, last_frame)) = self.q0rgify_timeline_target()
        else {
            self.session.status =
                "Q0rgify: select unlocked frames on at least one non-folder layer".to_string();
            return;
        };
        let parent_q0rg_id = self.session.current_q0rg_id;
        let Some(next_id) = self
            .state
            .project
            .q0rgs
            .iter()
            .map(|q0rg| q0rg.q0rg_id)
            .max()
            .unwrap_or(0)
            .checked_add(1)
        else {
            self.session.status = "no free symbol ids".to_string();
            return;
        };
        let default_name =
            unique_symbol_name(&self.state.project, &format!("Symbol {next_id}"), None);
        let project_before = self.state.project.clone();
        let mut candidate = self.state.project.clone();
        let result = match crate::timeline_edit::q0rgify_frames(
            &mut candidate,
            parent_q0rg_id,
            &layers_bottom_to_top,
            first_frame,
            last_frame,
            default_name,
        ) {
            Ok(result) => result,
            Err(reason) => {
                self.session.status = format!("Q0rgify: {reason}");
                return;
            }
        };
        if let Err(error) = q0s_format::v2::validate(&candidate) {
            self.session.status = format!("Q0rgify failed: {error}");
            return;
        }
        self.history
            .snapshot_with_session(&project_before, &self.session);
        self.state.project = candidate;
        self.session.current_layer_id = result.anchor_layer_id;
        self.session.current_frame = result.first_frame;
        self.session.timeline_layer_selection = None;
        self.session.timeline_cell_selection = None;
        self.session.timeline_selection = Some(TimelineSelection {
            anchor_layer_id: result.anchor_layer_id,
            focus_layer_id: result.anchor_layer_id,
            anchor_frame: result.first_frame,
            focus_frame: result.last_frame,
        });
        self.session.timeline_scroll_to_layer = Some((parent_q0rg_id, result.anchor_layer_id));
        self.session.selection = Selection::Placement {
            q0rg_id: parent_q0rg_id,
            layer_id: result.anchor_layer_id,
            placement_idx: result.placement_idx,
        };
        self.state.mark_dirty();
        self.textures.invalidate();
        let frames = result.last_frame - result.first_frame + 1;
        self.session.status = format!(
            "Q0rgified {frames} frame{} across {} layer{} into Symbol {}",
            if frames == 1 { "" } else { "s" },
            result.layer_count,
            if result.layer_count == 1 { "" } else { "s" },
            result.new_q0rg_id
        );
    }

    /// Convert the stroked-path asset under the current placement into a
    /// filled polygon by tracing each path's centerline at ±half stroke width.
    /// A new asset is created (the original is left intact in case other
    /// placements share it) and the placement is repointed at the new asset.
    /// Convert Lines to Fills: the selected lines become fills of their
    /// colour, so a gradient can paint them.
    fn convert_stroke_to_fill(&mut self) {
        if self.selection_touches_locked_layer() {
            self.session.status = "layer is locked".to_string();
            return;
        }
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        let turned = crate::tools::convert_selected_lines_to_fills(self);
        self.session.status = if turned > 0 {
            format!("{turned} line(s) turned into fills: they can take a gradient now")
        } else {
            "Convert Lines to Fills: select lines first".to_string()
        };
    }

    fn paste_bitmap_from_clipboard(&mut self, clipboard: crate::system_clipboard::ClipboardBitmap) {
        if !self.project_active || self.show_home || self.active_document_is_q0lang() {
            return;
        }
        if self.current_layer_is_locked() || !self.current_layer_is_visible() {
            self.session.status =
                "show and unlock the target layer before pasting a bitmap".to_string();
            return;
        }
        if self.session.pending_timeline_frame.is_some() {
            self.session.status =
                "create the future frame with F5, F6, or F7 before pasting a bitmap".to_string();
            return;
        }
        if self.current_layer_is_folder() {
            self.session.status = "folders cannot contain artwork".to_string();
            return;
        }
        let Some(asset_id) = self
            .state
            .project
            .assets
            .iter()
            .map(Asset::id)
            .max()
            .unwrap_or(0)
            .checked_add(1)
        else {
            self.session.status =
                "clipboard bitmap paste failed: asset id space exhausted".to_string();
            return;
        };
        let bitmap = match crate::bitmap_import::decode_bitmap_bytes(&clipboard.encoded, asset_id) {
            Ok(bitmap) => bitmap,
            Err(error) => {
                self.session.status = format!("clipboard bitmap paste failed: {error}");
                return;
            }
        };
        let target = self.session.stage_cursor.unwrap_or_else(|| {
            Vec2::new(
                self.state.project.meta.stage_width as f32 * 0.5,
                self.state.project.meta.stage_height as f32 * 0.5,
            )
        });
        let q0rg_id = self.session.current_q0rg_id;
        let layer_id = self.session.current_layer_id;
        let frame = self.session.current_frame;
        let before = self.state.project.clone();
        if crate::tools::materialize_layer_keyframe_for_edit(
            &mut self.state.project,
            q0rg_id,
            layer_id,
            frame,
        )
        .is_none()
        {
            self.state.project = before;
            self.session.status = "could not paste bitmap on this frame".to_string();
            return;
        }
        self.history.snapshot_with_session(&before, &self.session);
        let width = f32::from(bitmap.width);
        let height = f32::from(bitmap.height);
        self.state.project.assets.push(Asset::Bitmap(bitmap));
        let Some(layer) = self
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .and_then(|q0rg| {
                q0rg.layers
                    .iter_mut()
                    .find(|layer| layer.layer_id == layer_id)
            })
        else {
            self.state.project = before;
            self.session.status = "could not paste bitmap on this layer".to_string();
            return;
        };
        let placement_idx = layer.placements.len();
        layer.push_placement(Placement {
            pivot: None,
            instance_id: 0,
            frame,
            target: Target::Asset(asset_id),
            transform: Transform2D {
                tx: target.x - width * 0.5,
                ty: target.y - height * 0.5,
                ..Transform2D::IDENTITY
            },
            tween: Tween::None,
            fx: Default::default(),
        });
        self.session.selection = Selection::Placement {
            q0rg_id,
            layer_id,
            placement_idx,
        };
        self.session.timeline_selection = None;
        self.session.timeline_layer_selection = None;
        self.state.mark_dirty();
        self.textures.invalidate();
        self.session.status = format!(
            "pasted bitmap from clipboard ({}x{})",
            width as u32, height as u32
        );
    }

    fn process_pending_clipboard_bitmap(&mut self) {
        if let Some(bitmap) = self.pending_clipboard_bitmap.take() {
            self.paste_bitmap_from_clipboard(bitmap);
        }
    }
    fn import_model_from_path(&mut self, path: &std::path::Path) {
        let height = f32::from(self.state.project.meta.stage_height.max(1));
        match q0model::import_path(path, height * 0.5) {
            Ok(imported) => {
                let warnings = imported.warnings.len();
                let clips = imported.model.clips.len();
                let Some(asset_id) =
                    crate::scene3d::add_model(self, &imported.name, imported.model)
                else {
                    self.session.status =
                        "model import failed: asset id space exhausted".to_string();
                    return;
                };
                let centre = crate::scene3d::stage_centre(self);
                self.place_library_item_at(LibraryItem::Asset(asset_id), centre);
                self.session.status = format!(
                    "imported {} as a 3D model{}{}",
                    imported.name,
                    if clips > 0 {
                        format!(" with {clips} clip(s)")
                    } else {
                        String::new()
                    },
                    if warnings > 0 {
                        format!(" ({})", imported.warnings.join("; "))
                    } else {
                        String::new()
                    }
                );
            }
            Err(error) => {
                self.session.status = format!("model import failed: {error}");
            }
        }
    }

    fn import_bitmap_from_path(&mut self, path: &std::path::Path) {
        let Some(asset_id) = self
            .state
            .project
            .assets
            .iter()
            .map(Asset::id)
            .max()
            .unwrap_or(0)
            .checked_add(1)
        else {
            self.session.status = "bitmap import failed: asset id space exhausted".to_string();
            return;
        };
        match crate::bitmap_import::decode_bitmap_path(path, asset_id) {
            Ok(bitmap) => {
                let width = bitmap.width;
                let height = bitmap.height;
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                self.state.project.assets.push(Asset::Bitmap(bitmap));
                self.state.mark_dirty();
                self.session.selection = Selection::Asset(asset_id);
                self.textures.invalidate();
                self.session.status = format!(
                    "imported bitmap {} ({}x{}) as asset {}",
                    path.display(),
                    width,
                    height,
                    asset_id
                );
            }
            Err(error) => {
                self.session.status = format!("bitmap import failed: {error}");
            }
        }
    }

    fn cancel_media_import(&mut self) {
        self.pending_video_import = None;
        if let Some(job) = self.media_import_job.take() {
            job.progress.cancel();
            self.session.status = "media import cancelled".to_string();
        }
    }

    fn start_video_import_job(
        &mut self,
        ctx: &Context,
        source_path: PathBuf,
        options: q0video::import::VideoImportOptions,
    ) {
        match q0video::import::spawn_video_to_q0v_with_options(source_path.clone(), options) {
            Ok((progress, receiver)) => {
                self.session.status = format!("converting {} to q0v...", source_path.display());
                self.media_import_job = Some(MediaImportJob {
                    path: source_path,
                    progress,
                    receiver,
                    started_at: Instant::now(),
                });
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            Err(error) => {
                self.session.status = format!("video import failed: {error}");
            }
        }
    }

    fn import_media_from_path(&mut self, ctx: &Context, path: &std::path::Path) {
        let is_animated_image = q0video::import::is_animated_image_path(path);
        if !is_animated_image && crate::bitmap_import::is_supported_bitmap_path(path) {
            self.import_bitmap_from_path(path);
            return;
        }
        if self.media_import_job.is_some() {
            self.session.status = "another media import is already running".to_string();
            return;
        }

        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default();
        let source_path = path.to_path_buf();
        let is_video_transcode =
            is_animated_image || q0video::import::is_supported_video_extension(extension);
        if is_video_transcode {
            // For large/long clips whose lossless PNG sequence would exceed the
            // 240 MiB Q0V budget at original size, open the fast import options
            // dialog (scale / FPS / trim) instead of burning minutes only to fail.
            if let Some(info) = q0video::import::probe_video_info(&source_path) {
                let est = info.estimated_q0v_bytes(&q0video::import::VideoImportOptions::default());
                if est > 180 * 1024 * 1024 {
                    let stage_w = u32::from(self.state.project.meta.stage_width.max(64));
                    let stage_h = u32::from(self.state.project.meta.stage_height.max(64));
                    self.pending_video_import =
                        Some(VideoImportDialog::new(source_path, info, stage_w, stage_h));
                    return;
                }
            }
            self.start_video_import_job(
                ctx,
                source_path,
                q0video::import::VideoImportOptions::default(),
            );
            return;
        }

        let progress = q0video::import::ImportProgress::new();
        let receiver = if extension.eq_ignore_ascii_case("q0v") {
            let (sender, receiver) = mpsc::channel();
            let worker_path = source_path.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("q0editor-q0v-import".to_string())
                .spawn(move || {
                    let result = std::fs::read(&worker_path)
                        .map_err(|error| format!("q0v import failed: {error}"))
                        .and_then(|bytes| {
                            q0video::q0v::validate_bytes(&bytes)?;
                            Ok(bytes)
                        });
                    let _ = sender.send(result);
                })
            {
                self.session.status = format!("start q0v import worker failed: {error}");
                return;
            }
            receiver
        } else if crate::audio::is_supported_audio_path(path) {
            let (sender, receiver) = mpsc::channel();
            let worker_path = source_path.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("q0editor-audio-import".to_string())
                .spawn(move || {
                    let result = crate::audio::transcode_audio_to_q0v(&worker_path);
                    let _ = sender.send(result);
                })
            {
                self.session.status = format!("start audio import worker failed: {error}");
                return;
            }
            receiver
        } else {
            self.session.status = format!(
                "unsupported media file: {} (expected png, jpg, webp, bmp, gif, apng, webm, mp4, mov, mkv, avi, wav, mp3, ogg, flac, m4a, opus or q0v)",
                path.display()
            );
            return;
        };

        self.media_import_job = Some(MediaImportJob {
            path: source_path,
            progress,
            receiver,
            started_at: Instant::now(),
        });
        self.session.status = if crate::audio::is_supported_audio_path(path) {
            format!("decoding audio {}...", path.display())
        } else {
            format!("reading {}...", path.display())
        };
        ctx.request_repaint_after(Duration::from_millis(50));
    }

    fn poll_media_import(&mut self) {
        let completed = match self.media_import_job.as_ref() {
            Some(job) => match job.receiver.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => {
                    let snap = job.progress.snapshot();
                    if snap.frames_done > 0 {
                        let name = job
                            .path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("media");
                        let mb = snap.payload_bytes as f64 / (1024.0 * 1024.0);
                        self.session.status = if snap.total_frames_hint > 0 {
                            format!(
                                "converting {name}: {}/{} frames ({mb:.1} MiB)",
                                snap.frames_done, snap.total_frames_hint
                            )
                        } else {
                            format!(
                                "converting {name}: {} frames ({mb:.1} MiB)",
                                snap.frames_done
                            )
                        };
                    }
                    None
                }
                Err(TryRecvError::Disconnected) => Some(Err(
                    "media import worker stopped before returning a result".to_string(),
                )),
            },
            None => None,
        };
        let Some(result) = completed else {
            return;
        };
        let job = self
            .media_import_job
            .take()
            .expect("completed media import must still have a job");
        match result {
            Ok(bytes) => self.finish_media_import(&job.path, bytes),
            Err(error) => {
                if error == "import cancelled" {
                    self.session.status = "media import cancelled".to_string();
                    return;
                }
                let is_video = q0video::import::is_supported_video_path(&job.path)
                    || q0video::import::is_animated_image_path(&job.path);
                let is_audio = crate::audio::is_supported_audio_path(&job.path);
                let prefix = if is_video {
                    "video import failed"
                } else if is_audio {
                    "audio import failed"
                } else {
                    "q0v import failed"
                };
                self.session.status = if error.starts_with(prefix) {
                    error
                } else {
                    format!("{prefix}: {error}")
                };
            }
        }
    }

    fn render_media_import_dialogs(&mut self, ctx: &Context) {
        // 1. Options dialog for large/long video files
        let mut start_import: Option<(PathBuf, q0video::import::VideoImportOptions)> = None;
        let mut close_options = false;
        if let Some(dialog) = self.pending_video_import.as_mut() {
            let stage_w = u32::from(self.state.project.meta.stage_width.max(64));
            let stage_h = u32::from(self.state.project.meta.stage_height.max(64));
            let mut open = true;
            crate::dialog::Dialog::new("Import video to Q0V")
                .open(&mut open)
                .default_width(430.0)
                .show(ctx, |ui| {
                    let name = dialog
                        .path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("video");
                    ui.strong(name);
                    let duration_label = dialog
                        .info
                        .duration_secs
                        .map(|d| format!("{d:.1}s"))
                        .unwrap_or_else(|| "unknown length".to_string());
                    let alpha_label = if dialog.info.has_alpha {
                        " • alpha channel"
                    } else {
                        ""
                    };
                    let audio_label = if dialog.info.has_audio {
                        " • audio"
                    } else {
                        ""
                    };
                    ui.label(format!(
                        "{}×{} • {} fps • {duration_label}{alpha_label}{audio_label}",
                        dialog.info.width, dialog.info.height, dialog.info.fps
                    ));
                    ui.add_space(6.0);
                    ui.label(
                        "This video is very large even with Q0V H.264 compression (240 MiB limit per asset). Pick resolution, FPS, or trim range:",
                    );
                    ui.add_space(6.0);

                    ui.horizontal_wrapped(|ui| {
                        ui.label("Resolution:");
                        let presets: &[(&str, Option<u32>, Option<u32>)] = &[
                            ("Original", None, None),
                            ("Fit stage", Some(stage_w), Some(stage_h)),
                            ("1280×720", Some(1280), Some(720)),
                            ("960×540", Some(960), Some(540)),
                            ("640×360", Some(640), Some(360)),
                        ];
                        for &(label, mw, mh) in presets {
                            let selected = dialog.max_width == mw && dialog.max_height == mh;
                            if ui.selectable_label(selected, label).clicked() {
                                dialog.max_width = mw;
                                dialog.max_height = mh;
                            }
                        }
                    });

                    ui.horizontal(|ui| {
                        ui.label("FPS:");
                        for &fps in &[dialog.info.fps, 24, 15, 12] {
                            let fps = fps.min(dialog.info.fps).max(1);
                            let selected = dialog.target_fps == fps;
                            if ui.selectable_label(selected, format!("{fps}")).clicked() {
                                dialog.target_fps = fps;
                            }
                        }
                    });

                    if let Some(total) = dialog.info.duration_secs.filter(|&d| d > 0.5) {
                        let total = total as f32;
                        ui.checkbox(&mut dialog.trim_enabled, "Trim time range (seconds)");
                        if dialog.trim_enabled {
                            ui.horizontal(|ui| {
                                ui.label("Start");
                                ui.add(
                                    egui::DragValue::new(&mut dialog.start_secs)
                                        .speed(0.25)
                                        .clamp_range(0.0..=(total - 0.1).max(0.0))
                                        .suffix(" s"),
                                );
                                ui.label("End");
                                if dialog.end_secs <= dialog.start_secs + 0.1 {
                                    dialog.end_secs = (dialog.start_secs + 1.0).min(total);
                                }
                                ui.add(
                                    egui::DragValue::new(&mut dialog.end_secs)
                                        .speed(0.25)
                                        .clamp_range((dialog.start_secs + 0.1).min(total)..=total)
                                        .suffix(" s"),
                                );
                            });
                        }
                    }

                    let opts = dialog.options();
                    let (out_w, out_h) = dialog.info.scaled_dimensions(&opts);
                    let est_mb = dialog.info.estimated_q0v_bytes(&opts) as f64 / (1024.0 * 1024.0);
                    ui.add_space(6.0);
                    let summary = format!(
                        "Output: {out_w}×{out_h} @ {} fps • est. ~{est_mb:.0} MiB (limit 240 MiB)",
                        dialog.target_fps
                    );
                    if est_mb > 235.0 {
                        ui.colored_label(egui::Color32::from_rgb(240, 160, 60), summary);
                    } else {
                        ui.label(summary);
                    }

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Import").clicked() {
                            start_import = Some((dialog.path.clone(), opts));
                        }
                        if ui.button("Cancel").clicked() {
                            close_options = true;
                        }
                    });
                });
            if !open {
                close_options = true;
            }
        }
        if let Some((path, opts)) = start_import {
            self.pending_video_import = None;
            self.start_video_import_job(ctx, path, opts);
        } else if close_options {
            self.pending_video_import = None;
            self.session.status = "media import cancelled".to_string();
        }

        // 2. Active background import progress window with instant Cancel button
        let mut cancel_clicked = false;
        if let Some(job) = self.media_import_job.as_ref() {
            let snap = job.progress.snapshot();
            let elapsed = job.started_at.elapsed().as_secs_f32();
            let name = job
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("media");
            egui::Window::new("Importing media")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -32.0))
                .default_width(320.0)
                .show(ctx, |ui| {
                    ui.label(name);
                    let mb = snap.payload_bytes as f64 / (1024.0 * 1024.0);
                    if snap.total_frames_hint > 0 {
                        let frac = (snap.frames_done as f32 / snap.total_frames_hint as f32)
                            .clamp(0.0, 1.0);
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .text(format!(
                                    "{} / {} frames ({:.0}%)",
                                    snap.frames_done,
                                    snap.total_frames_hint,
                                    frac * 100.0
                                ))
                                .animate(true),
                        );
                    } else {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(format!("{} frames decoded...", snap.frames_done));
                        });
                    }
                    ui.horizontal(|ui| {
                        ui.label(format!("{mb:.1} / 240 MiB • {elapsed:.1}s"));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Cancel").clicked() {
                                cancel_clicked = true;
                            }
                        });
                    });
                });
        }
        if cancel_clicked {
            self.cancel_media_import();
        }
    }

    fn finish_media_import(&mut self, path: &std::path::Path, bytes: Vec<u8>) {
        const MAX_IMPORTED_Q0V_BYTES: usize = 240 * 1024 * 1024;
        if bytes.len() > MAX_IMPORTED_Q0V_BYTES {
            self.session.status = format!(
                "video import failed: converted q0v is {} MiB; project limit is 240 MiB",
                bytes.len() / (1024 * 1024)
            );
            return;
        }
        let media = match q0video::q0v::probe_header(&bytes) {
            Ok(media) => media,
            Err(error) => {
                self.session.status = format!("q0v import failed: {error}");
                return;
            }
        };
        let Some(asset_id) = self
            .state
            .project
            .assets
            .iter()
            .map(Asset::id)
            .max()
            .unwrap_or(0)
            .checked_add(1)
        else {
            self.session.status = "video import failed: asset id space exhausted".to_string();
            return;
        };
        let default_name = if media.spec.audio && !media.spec.video {
            "Audio"
        } else {
            "Video"
        };
        let name = path
            .file_stem()
            .and_then(|name| name.to_str())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(default_name)
            .to_string();

        let shared_bytes = self
            .state
            .project
            .assets
            .iter()
            .find_map(|asset| match asset {
                Asset::Q0v(video) if video.bytes.as_slice() == bytes.as_slice() => {
                    Some(video.bytes.clone())
                }
                _ => None,
            })
            .unwrap_or_else(|| bytes.into());
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        self.state.project.assets.push(Asset::Q0v(Q0vAsset {
            asset_id,
            bytes: shared_bytes,
        }));
        self.state
            .project
            .asset_names
            .insert(asset_id, name.clone());
        self.state.mark_dirty();
        self.session.selection = Selection::Asset(asset_id);
        self.textures.invalidate_asset(asset_id);
        self.session.status = if media.spec.audio && !media.spec.video {
            let seconds = media.audio_samples_per_channel as f64
                / f64::from(media.spec.audio_sample_rate.max(1));
            format!(
                "imported {name} as audio asset {asset_id} ({seconds:.2}s, {} hz, {} channel(s))",
                media.spec.audio_sample_rate, media.spec.audio_channels
            )
        } else {
            format!(
                "imported {name} as q0v asset {asset_id} ({}x{}, {} frames at {} fps{})",
                media.spec.width,
                media.spec.height,
                media.spec.timeline_frames,
                media.spec.fps,
                if media.spec.audio { "; audio" } else { "" }
            )
        };
    }
    fn selected_break_apart_placements(&self) -> Vec<PlacementRef> {
        let raw: Vec<PlacementRef> = match &self.session.selection {
            Selection::Placement {
                q0rg_id,
                layer_id,
                placement_idx,
            } => vec![PlacementRef {
                q0rg_id: *q0rg_id,
                layer_id: *layer_id,
                placement_idx: *placement_idx,
            }],
            Selection::Multi(refs) => refs.clone(),
            Selection::RawParts { objects, .. }
            | Selection::RawArea { objects, .. }
            | Selection::Mixed { objects, .. } => objects.clone(),
            _ => Vec::new(),
        };
        let mut seen = std::collections::BTreeSet::new();
        let mut unique = Vec::with_capacity(raw.len());
        for item in raw {
            if seen.insert((item.q0rg_id, item.layer_id, item.placement_idx)) {
                unique.push(item);
            }
        }
        unique
    }

    fn placement_break_apart_fx_block_reason_cached(
        &self,
        placement_ref: PlacementRef,
        active_fx_by_layer: &mut std::collections::BTreeMap<
            (u16, u16),
            std::collections::HashMap<usize, q0s_format::v2::PlacementFx>,
        >,
        grouped_child_q0rgs: &mut std::collections::BTreeMap<u16, bool>,
    ) -> Option<&'static str> {
        let layer = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == placement_ref.q0rg_id)?
            .layers
            .iter()
            .find(|layer| layer.layer_id == placement_ref.layer_id)?;
        let placement = layer.placements.get(placement_ref.placement_idx)?;
        let frame = self.session.current_frame;
        let active_fx = active_fx_by_layer
            .entry((placement_ref.q0rg_id, placement_ref.layer_id))
            .or_insert_with(|| {
                q0s_format::raster::active_placement_motion_at(layer, frame)
                    .into_iter()
                    .map(|active| (active.index, active.fx))
                    .collect()
            })
            .get(&placement_ref.placement_idx)
            .copied()
            .unwrap_or(placement.fx);
        if !active_fx.is_identity() || active_fx.three.is_some() {
            return Some(
                "Reset instance FX before Break Apart: group effects cannot be flattened losslessly.",
            );
        }
        if let Target::Q0rg(child_id) = placement.target {
            let grouped_layers = *grouped_child_q0rgs.entry(child_id).or_insert_with(|| {
                self.state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q| q.q0rg_id == child_id)
                    .is_some_and(|child| {
                        child.layers.iter().any(|layer| {
                            self.state
                                .project
                                .layer_is_visible(child_id, layer.layer_id)
                                && {
                                    let metadata =
                                        self.state.project.layer_metadata(child_id, layer.layer_id);
                                    !metadata.fx.is_identity()
                                        || !self
                                            .state
                                            .project
                                            .layer_clipping_masks(child_id, layer.layer_id)
                                            .is_empty()
                                }
                        })
                    })
            });
            if grouped_layers {
                return Some(
                    "Break Apart requires the symbol's layer masks and layer FX to stay grouped.",
                );
            }
        }
        None
    }

    fn placement_break_apart_fx_block_reason(
        &self,
        placement_ref: PlacementRef,
    ) -> Option<&'static str> {
        let mut active_fx_by_layer = std::collections::BTreeMap::new();
        let mut grouped_child_q0rgs = std::collections::BTreeMap::new();
        self.placement_break_apart_fx_block_reason_cached(
            placement_ref,
            &mut active_fx_by_layer,
            &mut grouped_child_q0rgs,
        )
    }

    fn placement_is_breakable_target_cached(
        &self,
        placement_ref: PlacementRef,
        vector_assets: &mut std::collections::BTreeMap<u16, bool>,
    ) -> bool {
        let target = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == placement_ref.q0rg_id)
            .and_then(|q0rg| {
                q0rg.layers
                    .iter()
                    .find(|layer| layer.layer_id == placement_ref.layer_id)
            })
            .and_then(|layer| layer.placements.get(placement_ref.placement_idx))
            .map(|placement| placement.target);
        match target {
            Some(Target::Q0rg(_)) => true,
            Some(Target::Asset(asset_id)) => *vector_assets.entry(asset_id).or_insert_with(|| {
                matches!(
                    self.state
                        .project
                        .assets
                        .iter()
                        .find(|asset| asset.id() == asset_id),
                    Some(Asset::Vector(_))
                )
            }),
            None => false,
        }
    }

    fn placement_is_breakable_target(&self, placement_ref: PlacementRef) -> bool {
        let mut vector_assets = std::collections::BTreeMap::new();
        self.placement_is_breakable_target_cached(placement_ref, &mut vector_assets)
    }

    /// Evaluates both whether Break Apart is enabled and any FX block reason in a
    /// single pass, resolving each touched layer's active placement FX at most once.
    pub(crate) fn break_apart_selection_state(&self) -> (bool, Option<&'static str>) {
        let selected = self.selected_break_apart_placements();
        if selected.is_empty() {
            return (false, None);
        }
        let mut active_fx_by_layer = std::collections::BTreeMap::new();
        let mut grouped_child_q0rgs = std::collections::BTreeMap::new();
        let mut vector_assets = std::collections::BTreeMap::new();
        let mut first_reason = None;
        for placement_ref in selected {
            if let Some(reason) = self.placement_break_apart_fx_block_reason_cached(
                placement_ref,
                &mut active_fx_by_layer,
                &mut grouped_child_q0rgs,
            ) {
                if first_reason.is_none() {
                    first_reason = Some(reason);
                }
            } else if self.placement_is_breakable_target_cached(placement_ref, &mut vector_assets) {
                return (true, None);
            }
        }
        (false, first_reason)
    }

    pub(crate) fn break_apart_fx_block_reason(&self) -> Option<&'static str> {
        self.break_apart_selection_state().1
    }

    pub fn can_break_apart_selection(&self) -> bool {
        self.break_apart_selection_state().0
    }

    fn break_apart_selection(&mut self) {
        if self.selection_touches_locked_layer() {
            self.session.status = "layer is locked".to_string();
            return;
        }
        // Single-placement fast path keeps exact existing status messages and selection.
        if let Selection::Placement {
            q0rg_id,
            layer_id,
            placement_idx,
        } = self.session.selection
        {
            if let Some(reason) = self.break_apart_fx_block_reason() {
                self.session.status = reason.to_string();
                return;
            }
            let Some((target, active_transform)) = self
                .state
                .project
                .q0rgs
                .iter()
                .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                .and_then(|q0rg| q0rg.layers.iter().find(|layer| layer.layer_id == layer_id))
                .and_then(|layer| {
                    let placement = layer.placements.get(placement_idx)?;
                    let transform = crate::render::active_transform_for_placement(
                        layer,
                        placement_idx,
                        self.session.current_frame,
                    )?;
                    Some((placement.target, transform))
                })
            else {
                self.session.status = "Selected object is no longer available".to_string();
                return;
            };
            match target {
                Target::Asset(asset_id) => {
                    if matches!(
                        self.state
                            .project
                            .assets
                            .iter()
                            .find(|asset| asset.id() == asset_id),
                        Some(Asset::Vector(_))
                    ) {
                        self.break_apart_vector_placement(
                            q0rg_id,
                            layer_id,
                            placement_idx,
                            asset_id,
                            active_transform,
                        );
                    } else {
                        self.session.status = "Bitmap objects cannot be broken apart".to_string();
                    }
                }
                Target::Q0rg(child_id) => self.break_apart_q0rg_placement(
                    q0rg_id,
                    layer_id,
                    placement_idx,
                    child_id,
                    active_transform,
                ),
            }
            return;
        }

        let selected = self.selected_break_apart_placements();
        if selected.is_empty() {
            self.session.status = "Break Apart requires a symbol or vector object".to_string();
            return;
        }
        let mut breakable = Vec::new();
        let mut untouched_objects = Vec::new();
        let mut skipped_fx = 0_usize;
        for placement_ref in selected {
            if let Some(_reason) = self.placement_break_apart_fx_block_reason(placement_ref) {
                skipped_fx += 1;
                untouched_objects.push(placement_ref);
            } else if self.placement_is_breakable_target(placement_ref) {
                breakable.push(placement_ref);
            } else {
                untouched_objects.push(placement_ref);
            }
        }
        if breakable.is_empty() {
            if let Some(reason) = self.break_apart_fx_block_reason() {
                self.session.status = reason.to_string();
            } else {
                self.session.status = "Bitmap objects cannot be broken apart".to_string();
            }
            return;
        }
        self.break_apart_multiple_placements(breakable, untouched_objects, skipped_fx);
    }

    fn break_apart_multiple_placements(
        &mut self,
        breakable: Vec<PlacementRef>,
        untouched_objects: Vec<PlacementRef>,
        skipped_fx: usize,
    ) {
        let frame = self.session.current_frame;
        let mut next_asset_id = crate::tools::next_asset_id_pub(&self.state.project);
        let mut pending_assets: Vec<Asset> = Vec::new();
        #[cfg(feature = "appearance-mask-eraser")]
        let mut pending_appearances: Vec<(u16, q0s_format::v2::VectorAppearance)> = Vec::new();
        type BreakApartPlan =
            std::collections::BTreeMap<(u16, u16), Vec<(usize, Vec<BreakApartPiece>)>>;
        let mut planned: BreakApartPlan = std::collections::BTreeMap::new();

        for placement_ref in &breakable {
            let Some((target, active_transform, active_fx, playback_start_frame)) = self
                .state
                .project
                .q0rgs
                .iter()
                .find(|q| q.q0rg_id == placement_ref.q0rg_id)
                .and_then(|q| {
                    q.layers
                        .iter()
                        .find(|l| l.layer_id == placement_ref.layer_id)
                })
                .and_then(|layer| {
                    let placement = layer.placements.get(placement_ref.placement_idx)?;
                    let state = q0s_format::raster::active_placement_states_at(layer, frame)
                        .into_iter()
                        .find(|active| active.index == placement_ref.placement_idx)?;
                    Some((
                        placement.target,
                        state.transform,
                        state.fx,
                        state.playback_start_frame,
                    ))
                })
            else {
                continue;
            };
            let outer = Affine::from_transform(active_transform);
            let mut pieces = Vec::new();
            match target {
                Target::Asset(asset_id) => {
                    let Some(Asset::Vector(source)) = self
                        .state
                        .project
                        .assets
                        .iter()
                        .find(|asset| asset.id() == asset_id)
                    else {
                        continue;
                    };
                    let Some(incremented) = next_asset_id.checked_add(1) else {
                        self.session.status = "Break Apart ran out of asset ids".to_string();
                        return;
                    };
                    #[cfg(feature = "appearance-mask-eraser")]
                    if let Some(appearance) =
                        baked_vector_appearance(&self.state.project, source, outer)
                    {
                        pending_appearances.push((next_asset_id, appearance));
                    }
                    let baked = bake_vector_asset(source, next_asset_id, outer);
                    let path_count = baked.paths.len();
                    pending_assets.push(Asset::Vector(baked));
                    pieces.push(BreakApartPiece {
                        placement: Placement {
                            pivot: None,
                            instance_id: 0,
                            frame,
                            target: Target::Asset(next_asset_id),
                            transform: Transform2D::IDENTITY,
                            tween: Tween::None,
                            fx: Default::default(),
                        },
                        raw_path_count: path_count,
                    });
                    next_asset_id = incremented;
                }
                Target::Q0rg(child_id) => {
                    let Some(child) = self
                        .state
                        .project
                        .q0rgs
                        .iter()
                        .find(|q| q.q0rg_id == child_id)
                    else {
                        continue;
                    };
                    let local_frame = active_fx.q0rg_playback.resolve(
                        frame,
                        playback_start_frame,
                        child.frame_count,
                    );
                    for child_layer in &child.layers {
                        if !self
                            .state
                            .project
                            .layer_is_visible(child_id, child_layer.layer_id)
                        {
                            continue;
                        }
                        if self
                            .state
                            .project
                            .layer_metadata(child_id, child_layer.layer_id)
                            .kind
                            == LayerKind::Mask
                        {
                            continue;
                        }
                        for active in
                            q0s_format::raster::active_placement_states_at(child_layer, local_frame)
                        {
                            let Some(child_placement) = child_layer.placements.get(active.index)
                            else {
                                continue;
                            };
                            let composed =
                                Affine::compose(outer, Affine::from_transform(active.transform));
                            let vector = match child_placement.target {
                                Target::Asset(id) => match self
                                    .state
                                    .project
                                    .assets
                                    .iter()
                                    .find(|asset| asset.id() == id)
                                {
                                    Some(Asset::Vector(vector))
                                        if active.fx == Default::default() =>
                                    {
                                        Some(vector)
                                    }
                                    Some(_) => None,
                                    None => continue,
                                },
                                Target::Q0rg(_) => None,
                            };
                            if let Some(vector) = vector {
                                let Some(incremented) = next_asset_id.checked_add(1) else {
                                    self.session.status =
                                        "Break Apart ran out of asset ids".to_string();
                                    return;
                                };
                                #[cfg(feature = "appearance-mask-eraser")]
                                if let Some(appearance) =
                                    baked_vector_appearance(&self.state.project, vector, composed)
                                {
                                    pending_appearances.push((next_asset_id, appearance));
                                }
                                let baked = bake_vector_asset(vector, next_asset_id, composed);
                                let path_count = baked.paths.len();
                                pending_assets.push(Asset::Vector(baked));
                                pieces.push(BreakApartPiece {
                                    placement: Placement {
                                        pivot: None,
                                        instance_id: 0,
                                        frame,
                                        target: Target::Asset(next_asset_id),
                                        transform: Transform2D::IDENTITY,
                                        tween: Tween::None,
                                        fx: Default::default(),
                                    },
                                    raw_path_count: path_count,
                                });
                                next_asset_id = incremented;
                            } else {
                                let Some(transform) = affine_to_transform(composed) else {
                                    self.session.status =
                                        "Break Apart cannot represent a singular object transform"
                                            .to_string();
                                    return;
                                };
                                pieces.push(BreakApartPiece {
                                    placement: Placement {
                                        frame,
                                        instance_id: 0,
                                        transform,
                                        tween: Tween::None,
                                        fx: active.fx,
                                        ..child_placement.clone()
                                    },
                                    raw_path_count: 0,
                                });
                            }
                        }
                    }
                }
            }
            planned
                .entry((placement_ref.q0rg_id, placement_ref.layer_id))
                .or_default()
                .push((placement_ref.placement_idx, pieces));
        }

        if planned.is_empty() {
            self.session.status = "Selected objects are no longer available".to_string();
            return;
        }

        // Preserve any raw paths already in a mixed selection so they stay selected.
        let preserved_raw_paths: Vec<PathRef> = match &self.session.selection {
            Selection::RawParts { fills, strokes, .. } => {
                fills.iter().chain(strokes.iter()).copied().collect()
            }
            Selection::Mixed { paths, .. } => paths.clone(),
            Selection::RawArea { placements, .. } => placements
                .iter()
                .flat_map(|placement_ref| {
                    let count = self
                        .state
                        .project
                        .q0rgs
                        .iter()
                        .find(|q| q.q0rg_id == placement_ref.q0rg_id)
                        .and_then(|q| {
                            q.layers
                                .iter()
                                .find(|l| l.layer_id == placement_ref.layer_id)
                        })
                        .and_then(|l| l.placements.get(placement_ref.placement_idx))
                        .and_then(|pl| match pl.target {
                            Target::Asset(aid) => self.state.project.assets.iter().find_map(|a| {
                                matches!(a, Asset::Vector(v) if v.asset_id == aid).then(
                                    || match a {
                                        Asset::Vector(v) => v.paths.len(),
                                        _ => 0,
                                    },
                                )
                            }),
                            Target::Q0rg(_) => None,
                        })
                        .unwrap_or(0);
                    (0..count).map(move |path_idx| PathRef {
                        q0rg_id: placement_ref.q0rg_id,
                        layer_id: placement_ref.layer_id,
                        placement_idx: placement_ref.placement_idx,
                        path_idx,
                    })
                })
                .collect(),
            _ => Vec::new(),
        };

        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        self.state.project.assets.extend(pending_assets);
        #[cfg(feature = "appearance-mask-eraser")]
        self.state
            .project
            .asset_appearances
            .extend(pending_appearances);

        let mut layer_maps: std::collections::BTreeMap<
            (u16, u16),
            std::collections::BTreeMap<usize, usize>,
        > = std::collections::BTreeMap::new();
        let mut layer_splices: std::collections::BTreeMap<(u16, u16), Vec<(usize, usize)>> =
            std::collections::BTreeMap::new();
        let mut result_paths: Vec<PathRef> = Vec::new();
        let mut result_objects: Vec<PlacementRef> = Vec::new();
        let mut broken_count = 0_usize;
        let mut total_pieces = 0_usize;

        for ((q0rg_id, layer_id), items) in planned {
            let Some(index_map) = crate::tools::materialize_layer_keyframe_for_edit(
                &mut self.state.project,
                q0rg_id,
                layer_id,
                frame,
            ) else {
                continue;
            };
            let mut mapped_items: Vec<(usize, Vec<BreakApartPiece>)> = items
                .into_iter()
                .filter_map(|(orig_idx, pieces)| {
                    index_map
                        .get(&orig_idx)
                        .copied()
                        .map(|mapped| (mapped, pieces))
                })
                .collect();
            mapped_items.sort_by_key(|(mapped, _)| *mapped);
            layer_maps.insert((q0rg_id, layer_id), index_map);

            let Some(layer) = self
                .state
                .project
                .q0rgs
                .iter_mut()
                .find(|q| q.q0rg_id == q0rg_id)
                .and_then(|q| q.layers.iter_mut().find(|l| l.layer_id == layer_id))
            else {
                continue;
            };

            let mut splices = Vec::with_capacity(mapped_items.len());
            let mut delta: isize = 0;
            for (orig_mapped_idx, pieces) in mapped_items {
                let current_idx = (orig_mapped_idx as isize + delta) as usize;
                if current_idx >= layer.placements.len() {
                    continue;
                }
                let piece_count = pieces.len();
                layer.placements.remove(current_idx);
                layer.placements.splice(
                    current_idx..current_idx,
                    pieces.iter().map(|p| p.placement.clone()),
                );
                for (offset, piece) in pieces.iter().enumerate() {
                    let placement_idx = current_idx + offset;
                    if piece.raw_path_count > 0 {
                        result_paths.extend((0..piece.raw_path_count).map(|path_idx| PathRef {
                            q0rg_id,
                            layer_id,
                            placement_idx,
                            path_idx,
                        }));
                    } else {
                        result_objects.push(PlacementRef {
                            q0rg_id,
                            layer_id,
                            placement_idx,
                        });
                    }
                }
                splices.push((orig_mapped_idx, piece_count));
                delta += piece_count as isize - 1;
                broken_count += 1;
                total_pieces += piece_count;
            }
            layer_splices.insert((q0rg_id, layer_id), splices);
        }

        let remap_index = |q0rg_id: u16, layer_id: u16, orig_idx: usize| -> usize {
            let mapped = layer_maps
                .get(&(q0rg_id, layer_id))
                .and_then(|map| map.get(&orig_idx).copied())
                .unwrap_or(orig_idx);
            let mut shift: isize = 0;
            if let Some(splices) = layer_splices.get(&(q0rg_id, layer_id)) {
                for &(splice_at, piece_count) in splices {
                    if splice_at < mapped {
                        shift += piece_count as isize - 1;
                    }
                }
            }
            (mapped as isize + shift).max(0) as usize
        };

        for path_ref in preserved_raw_paths {
            let remapped = PathRef {
                placement_idx: remap_index(
                    path_ref.q0rg_id,
                    path_ref.layer_id,
                    path_ref.placement_idx,
                ),
                ..path_ref
            };
            if !result_paths.contains(&remapped) {
                result_paths.push(remapped);
            }
        }
        for obj_ref in untouched_objects {
            let remapped = PlacementRef {
                placement_idx: remap_index(
                    obj_ref.q0rg_id,
                    obj_ref.layer_id,
                    obj_ref.placement_idx,
                ),
                ..obj_ref
            };
            if !result_objects.contains(&remapped) {
                result_objects.push(remapped);
            }
        }

        self.session.selection = match (result_paths.is_empty(), result_objects.is_empty()) {
            (true, true) => Selection::None,
            (false, true) => match result_paths.as_slice() {
                [only] => Selection::Path {
                    q0rg_id: only.q0rg_id,
                    layer_id: only.layer_id,
                    placement_idx: only.placement_idx,
                    path_idx: only.path_idx,
                },
                _ => Selection::Paths(result_paths),
            },
            (true, false) => match result_objects.as_slice() {
                [only] => Selection::Placement {
                    q0rg_id: only.q0rg_id,
                    layer_id: only.layer_id,
                    placement_idx: only.placement_idx,
                },
                _ => Selection::Multi(result_objects),
            },
            (false, false) => Selection::Mixed {
                paths: result_paths,
                objects: result_objects,
            },
        };
        self.session.status = if skipped_fx > 0 {
            format!(
                "Broke apart {broken_count} object(s) into {total_pieces} item(s) ({skipped_fx} skipped due to FX)"
            )
        } else {
            format!("Broke apart {broken_count} object(s) into {total_pieces} item(s)")
        };
        self.state.mark_dirty();
        self.textures.invalidate();
    }

    /// The selected stage object, when it shows a bitmap: its timeline,
    /// layer, placement and bitmap asset.
    pub(crate) fn selected_bitmap_placement(&self) -> Option<(u16, u16, usize, u16)> {
        let Selection::Placement {
            q0rg_id,
            layer_id,
            placement_idx,
        } = self.session.selection
        else {
            return None;
        };
        let placement = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)?
            .layers
            .iter()
            .find(|layer| layer.layer_id == layer_id)?
            .placements
            .get(placement_idx)?;
        let Target::Asset(asset_id) = placement.target else {
            return None;
        };
        self.state
            .project
            .assets
            .iter()
            .any(|asset| matches!(asset, Asset::Bitmap(bitmap) if bitmap.asset_id == asset_id))
            .then_some((q0rg_id, layer_id, placement_idx, asset_id))
    }

    pub fn can_trace_bitmap_selection(&self) -> bool {
        self.selected_bitmap_placement().is_some()
    }

    /// Swaps the selected bitmap for vector shapes traced from its pixels,
    /// placed where the bitmap stood. The bitmap stays in the library.
    fn trace_bitmap_selection(&mut self, settings: &crate::bitmap_trace::TraceSettings) {
        if self.selection_touches_locked_layer() {
            self.session.status = "layer is locked".to_string();
            return;
        }
        let Some((q0rg_id, layer_id, placement_idx, asset_id)) = self.selected_bitmap_placement()
        else {
            self.session.status = "Trace Bitmap: select a bitmap on the stage first".to_string();
            return;
        };
        if self.break_apart_fx_block_reason().is_some() {
            self.session.status =
                "Reset instance FX before Trace Bitmap: the shapes cannot carry them".to_string();
            return;
        }
        let frame = self.session.current_frame;
        let Some(active_transform) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .and_then(|q0rg| q0rg.layers.iter().find(|layer| layer.layer_id == layer_id))
            .and_then(|layer| {
                crate::render::active_transform_for_placement(layer, placement_idx, frame)
            })
        else {
            self.session.status = "Selected bitmap is not on this frame".to_string();
            return;
        };
        let Some(Asset::Bitmap(bitmap)) = self
            .state
            .project
            .assets
            .iter()
            .find(|asset| asset.id() == asset_id)
            .cloned()
        else {
            return;
        };
        let shapes =
            crate::bitmap_trace::trace(bitmap.width, bitmap.height, &bitmap.rgba, settings);
        if shapes.is_empty() {
            self.session.status =
                "Trace Bitmap: nothing opaque enough to trace (lower the opacity cutoff)"
                    .to_string();
            return;
        }

        // Bake the bitmap's placement into the paths, as Break Apart does, so
        // the shapes are raw graphics sitting exactly where the bitmap was.
        let bake = Affine::from_transform(active_transform);
        let mut next_asset_id = crate::tools::next_asset_id_pub(&self.state.project);
        let mut assets = Vec::new();
        let mut pieces = Vec::new();
        for shape in shapes {
            let traced = VectorAsset {
                asset_id: next_asset_id,
                paths: shape.paths,
                fill: Some(shape.color),
                stroke: None,
            };
            pieces.push(BreakApartPiece {
                placement: Placement {
                    pivot: None,
                    instance_id: 0,
                    frame,
                    target: Target::Asset(next_asset_id),
                    transform: Transform2D::IDENTITY,
                    tween: Tween::None,
                    fx: Default::default(),
                },
                raw_path_count: traced.paths.len(),
            });
            assets.push(Asset::Vector(bake_vector_asset(
                &traced,
                next_asset_id,
                bake,
            )));
            let Some(next) = next_asset_id.checked_add(1) else {
                self.session.status = "Trace Bitmap ran out of asset ids".to_string();
                return;
            };
            next_asset_id = next;
        }

        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        let Some(mapped_idx) = crate::tools::materialize_placement_keyframe_for_edit(
            &mut self.state.project,
            q0rg_id,
            layer_id,
            placement_idx,
            frame,
        ) else {
            return;
        };
        let shape_count = assets.len();
        self.state.project.assets.extend(assets);
        let Some(layer) = self
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .and_then(|q0rg| {
                q0rg.layers
                    .iter_mut()
                    .find(|layer| layer.layer_id == layer_id)
            })
        else {
            return;
        };
        layer.placements.remove(mapped_idx);
        layer.placements.splice(
            mapped_idx..mapped_idx,
            pieces.iter().map(|piece| piece.placement.clone()),
        );
        self.session.selection = break_apart_result_selection(
            &self.state.project,
            q0rg_id,
            layer_id,
            mapped_idx,
            &pieces,
        );
        self.session.status = format!("Traced the bitmap into {shape_count} shapes");
        self.state.mark_dirty();
        self.textures.invalidate();
    }

    fn break_apart_vector_placement(
        &mut self,
        q0rg_id: u16,
        layer_id: u16,
        placement_idx: usize,
        asset_id: u16,
        active_transform: Transform2D,
    ) {
        let Some(Asset::Vector(source)) = self
            .state
            .project
            .assets
            .iter()
            .find(|asset| asset.id() == asset_id)
            .cloned()
        else {
            self.session.status = "Vector source is missing".to_string();
            return;
        };
        let new_asset_id = crate::tools::next_asset_id_pub(&self.state.project);
        let bake_transform = Affine::from_transform(active_transform);
        #[cfg(feature = "appearance-mask-eraser")]
        let baked_appearance =
            baked_vector_appearance(&self.state.project, &source, bake_transform);
        let baked = bake_vector_asset(&source, new_asset_id, bake_transform);
        let frame = self.session.current_frame;

        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        let Some(mapped_idx) = crate::tools::materialize_placement_keyframe_for_edit(
            &mut self.state.project,
            q0rg_id,
            layer_id,
            placement_idx,
            frame,
        ) else {
            return;
        };
        self.state.project.assets.push(Asset::Vector(baked));
        #[cfg(feature = "appearance-mask-eraser")]
        if let Some(appearance) = baked_appearance {
            self.state
                .project
                .asset_appearances
                .insert(new_asset_id, appearance);
        }
        let Some(placement) = self
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .and_then(|q0rg| {
                q0rg.layers
                    .iter_mut()
                    .find(|layer| layer.layer_id == layer_id)
            })
            .and_then(|layer| layer.placements.get_mut(mapped_idx))
        else {
            crate::tools::remove_assets_and_metadata(&mut self.state.project, [new_asset_id]);
            return;
        };
        placement.target = Target::Asset(new_asset_id);
        placement.transform = Transform2D::IDENTITY;
        placement.tween = Tween::None;
        self.session.selection =
            raw_vector_selection(q0rg_id, layer_id, mapped_idx, source.paths.len());
        self.session.status = "Vector broken apart into raw graphics".to_string();
        self.state.mark_dirty();
        self.textures.invalidate();
    }

    fn break_apart_q0rg_placement(
        &mut self,
        parent_q0rg_id: u16,
        parent_layer_id: u16,
        placement_idx: usize,
        child_q0rg_id: u16,
        outer_transform: Transform2D,
    ) {
        let Some(child) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == child_q0rg_id)
            .cloned()
        else {
            self.session.status = "Symbol source is missing".to_string();
            return;
        };
        let Some(outer_state) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == parent_q0rg_id)
            .and_then(|q| {
                q.layers
                    .iter()
                    .find(|layer| layer.layer_id == parent_layer_id)
            })
            .and_then(|layer| {
                q0s_format::raster::active_placement_states_at(layer, self.session.current_frame)
                    .into_iter()
                    .find(|active| active.index == placement_idx)
            })
        else {
            return;
        };
        let local_frame = outer_state.fx.q0rg_playback.resolve(
            self.session.current_frame,
            outer_state.playback_start_frame,
            child.frame_count,
        );
        let outer = Affine::from_transform(outer_transform);
        let mut next_asset_id = crate::tools::next_asset_id_pub(&self.state.project);
        let mut pending_assets = Vec::new();
        #[cfg(feature = "appearance-mask-eraser")]
        let mut pending_appearances = Vec::new();
        let mut pieces: Vec<BreakApartPiece> = Vec::new();

        for child_layer in &child.layers {
            if !self
                .state
                .project
                .layer_is_visible(child_q0rg_id, child_layer.layer_id)
            {
                continue;
            }
            if self
                .state
                .project
                .layer_metadata(child_q0rg_id, child_layer.layer_id)
                .kind
                == LayerKind::Mask
            {
                continue;
            }
            for active in q0s_format::raster::active_placement_states_at(child_layer, local_frame) {
                let Some(child_placement) = child_layer.placements.get(active.index) else {
                    continue;
                };
                let composed = Affine::compose(outer, Affine::from_transform(active.transform));
                let vector = match child_placement.target {
                    Target::Asset(id) => match self
                        .state
                        .project
                        .assets
                        .iter()
                        .find(|asset| asset.id() == id)
                    {
                        Some(Asset::Vector(vector)) if active.fx == Default::default() => {
                            Some(vector)
                        }
                        Some(_) => None,
                        None => continue,
                    },
                    Target::Q0rg(_) => None,
                };
                if let Some(vector) = vector {
                    let Some(incremented) = next_asset_id.checked_add(1) else {
                        self.session.status = "Break Apart ran out of asset ids".to_string();
                        return;
                    };
                    #[cfg(feature = "appearance-mask-eraser")]
                    if let Some(appearance) =
                        baked_vector_appearance(&self.state.project, vector, composed)
                    {
                        pending_appearances.push((next_asset_id, appearance));
                    }
                    let baked = bake_vector_asset(vector, next_asset_id, composed);
                    let path_count = baked.paths.len();
                    pending_assets.push(Asset::Vector(baked));
                    pieces.push(BreakApartPiece {
                        placement: Placement {
                            pivot: None,
                            instance_id: 0,
                            frame: self.session.current_frame,
                            target: Target::Asset(next_asset_id),
                            transform: Transform2D::IDENTITY,
                            tween: Tween::None,
                            fx: Default::default(),
                        },
                        raw_path_count: path_count,
                    });
                    next_asset_id = incremented;
                } else {
                    let Some(transform) = affine_to_transform(composed) else {
                        self.session.status =
                            "Break Apart cannot represent a singular object transform".to_string();
                        return;
                    };
                    pieces.push(BreakApartPiece {
                        placement: Placement {
                            frame: self.session.current_frame,
                            instance_id: 0,
                            transform,
                            tween: Tween::None,
                            fx: active.fx,
                            ..child_placement.clone()
                        },
                        raw_path_count: 0,
                    });
                }
            }
        }

        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        let Some(mapped_idx) = crate::tools::materialize_placement_keyframe_for_edit(
            &mut self.state.project,
            parent_q0rg_id,
            parent_layer_id,
            placement_idx,
            self.session.current_frame,
        ) else {
            return;
        };
        self.state.project.assets.extend(pending_assets);
        #[cfg(feature = "appearance-mask-eraser")]
        self.state
            .project
            .asset_appearances
            .extend(pending_appearances);
        let Some(parent_layer) = self
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == parent_q0rg_id)
            .and_then(|q0rg| {
                q0rg.layers
                    .iter_mut()
                    .find(|layer| layer.layer_id == parent_layer_id)
            })
        else {
            return;
        };
        parent_layer.placements.remove(mapped_idx);
        let placements: Vec<Placement> =
            pieces.iter().map(|piece| piece.placement.clone()).collect();
        parent_layer
            .placements
            .splice(mapped_idx..mapped_idx, placements);

        self.session.selection = break_apart_result_selection(
            &self.state.project,
            parent_q0rg_id,
            parent_layer_id,
            mapped_idx,
            &pieces,
        );
        self.session.status = format!("Symbol broken apart into {} item(s)", pieces.len());
        self.state.mark_dirty();
        self.textures.invalidate();
    }

    fn import_external_library_drag(
        &self,
        payload: LibraryDragPayload,
    ) -> Result<Option<(ProjectV2, LibraryItem)>, String> {
        if Some(payload.source_tab_id) == self.active_project_tab_id() {
            return Ok(None);
        }
        let source = self
            .project_for_document_tab(payload.source_tab_id)
            .ok_or_else(|| "source library project is no longer open".to_string())?;
        crate::library_transfer::import_library_item(source, &self.state.project, payload.item)
            .map(Some)
    }

    /// Run one cross-project library drop as a single undoable transaction.
    /// Placement helpers keep their existing history behaviour, but their
    /// intermediate import snapshot is discarded and replaced with the true
    /// pre-drag project. If placement is rejected, the imported graph is rolled
    /// back completely instead of leaving orphan library items behind.
    fn with_external_library_import(
        &mut self,
        payload: LibraryDragPayload,
        place: impl FnOnce(&mut Self, LibraryItem),
    ) {
        let imported = match self.import_external_library_drag(payload) {
            Ok(None) => {
                place(self, payload.item);
                return;
            }
            Ok(Some(imported)) => imported,
            Err(error) => {
                self.session.status = format!("library copy failed: {error}");
                return;
            }
        };
        let (candidate, imported_item) = imported;
        let original = self.state.project.clone();
        let original_dirty = self.state.dirty;
        let mut real_history = std::mem::take(&mut self.history);
        self.state.project = candidate.clone();
        place(self, imported_item);
        let placed = self.state.project != candidate;
        let _temporary_history = std::mem::take(&mut self.history);
        self.history = std::mem::take(&mut real_history);
        if placed {
            self.history.snapshot_with_session(&original, &self.session);
            self.state.mark_dirty();
            self.textures.invalidate();
        } else {
            self.state.project = original;
            self.state.dirty = original_dirty;
            self.textures.invalidate();
        }
    }

    fn place_library_drag_at(&mut self, payload: LibraryDragPayload, position: Vec2) {
        self.with_external_library_import(payload, |app, item| {
            app.place_library_item_at(item, position);
        });
    }

    fn place_library_drag_on_timeline(
        &mut self,
        payload: LibraryDragPayload,
        layer_id: u16,
        frame: u16,
    ) {
        self.with_external_library_import(payload, |app, item| {
            app.place_library_item_on_timeline(item, layer_id, frame);
        });
    }

    fn place_library_item_on_timeline(
        &mut self,
        item: LibraryItem,
        target_layer_id: u16,
        frame: u16,
    ) {
        let q0rg_id = self.session.current_q0rg_id;
        // A sound finds a layer of its own when this one cannot take it.
        let sound = crate::audio::library_item_is_audio_only(&self.state.project, item);
        if !sound
            && (self.state.project.layer_is_locked(q0rg_id, target_layer_id)
                || !self
                    .state
                    .project
                    .layer_is_visible(q0rg_id, target_layer_id))
        {
            self.session.status =
                "show and unlock the target layer before placing media".to_string();
            return;
        }
        let Some(q0rg_index) = self
            .state
            .project
            .q0rgs
            .iter()
            .position(|q0rg| q0rg.q0rg_id == q0rg_id)
        else {
            return;
        };
        if frame >= self.state.project.q0rgs[q0rg_index].frame_count
            || (!sound && self.state.project.layer_is_folder(q0rg_id, target_layer_id))
        {
            self.session.status = "drop media on a real timeline frame".to_string();
            return;
        }

        let q0v = match item {
            LibraryItem::Asset(asset_id) => self
                .state
                .project
                .assets
                .iter()
                .find(|asset| asset.id() == asset_id)
                .and_then(|asset| match asset {
                    Asset::Q0v(video) => q0video::q0v::probe_header(&video.bytes)
                        .ok()
                        .map(|header| (asset_id, header.spec, header.audio_samples_per_channel)),
                    _ => None,
                }),
            LibraryItem::Q0rg(_) => None,
        };

        let Some((asset_id, media_spec, _audio_samples_per_channel)) = q0v else {
            self.session.current_layer_id = target_layer_id;
            self.session.current_frame = frame;
            let center = Vec2::new(
                self.state.project.meta.stage_width as f32 * 0.5,
                self.state.project.meta.stage_height as f32 * 0.5,
            );
            self.place_library_item_at(item, center);
            return;
        };

        let project_fps = u32::from(self.state.project.meta.fps.max(1));
        let audio_only = media_spec.audio && !media_spec.video;
        if audio_only {
            // Animate-style sound placement: place directly on the target layer
            // alongside artwork or other sounds without stretching the timeline.
            // The clip plays as far as the layer's timeline runs, and extending
            // the timeline later reveals more of the sound automatically.
            let usable = !self.state.project.layer_is_folder(q0rg_id, target_layer_id)
                && !self.state.project.layer_is_locked(q0rg_id, target_layer_id)
                && self
                    .state
                    .project
                    .layer_is_visible(q0rg_id, target_layer_id);
            self.history
                .snapshot_with_session(&self.state.project, &self.session);
            let layer_id = if usable {
                target_layer_id
            } else {
                self.insert_sound_layer(q0rg_id, target_layer_id, asset_id)
            };
            let q0rg = &mut self.state.project.q0rgs[q0rg_index];
            let Some(layer) = q0rg
                .layers
                .iter_mut()
                .find(|layer| layer.layer_id == layer_id)
            else {
                return;
            };
            if layer
                .timeline_frame_count
                .is_some_and(|count| count <= frame)
            {
                layer.extend_timeline_through(frame);
            }
            if q0s_format::raster::active_placement_states_at(layer, frame).is_empty() {
                layer.ensure_explicit_keyframe(frame);
            }
            self.state.project.audio_clips.push(AudioClip {
                q0rg_id,
                layer_id,
                start_frame: frame,
                asset_id,
                gain: 1.0,
                muted: false,
                ..Default::default()
            });
            let playable_frames = q0s_format::v2::audio_clip_end_frame(
                &self.state.project,
                *self.state.project.audio_clips.last().unwrap(),
            )
            .map(|end| end.saturating_sub(frame))
            .unwrap_or(0);
            self.session.current_layer_id = layer_id;
            self.session.current_frame = frame;
            self.session.timeline_selection =
                Some(crate::state::TimelineSelection::single(layer_id, frame));
            self.session.selection = Selection::None;
            self.state.mark_dirty();
            self.session.status = format!(
                "placed sound {}at frame {} ({} frames on timeline). Extend the layer to hear more, or drag ends to trim",
                if usable { "" } else { "on its own layer " },
                frame + 1,
                playable_frames
            );
            if self.session.playing {
                let _ = self.refresh_audio_playback();
            }
            return;
        }
        let duration_frames = u64::from(media_spec.timeline_frames)
            .saturating_mul(u64::from(project_fps))
            .div_ceil(u64::from(media_spec.fps.max(1)))
            .max(1);
        let end_exclusive = u64::from(frame).saturating_add(duration_frames);
        if end_exclusive > u64::from(u16::MAX) {
            self.session.status = "video is too long for this timeline".to_string();
            return;
        }
        let end_exclusive = end_exclusive as u16;
        let old_frame_count = self.state.project.q0rgs[q0rg_index].frame_count;
        let new_frame_count = old_frame_count.max(end_exclusive);
        let target_index = self.state.project.q0rgs[q0rg_index]
            .layers
            .iter()
            .position(|layer| layer.layer_id == target_layer_id)
            .unwrap_or_else(|| self.state.project.q0rgs[q0rg_index].layers.len());
        let parent_folder_id = self
            .state
            .project
            .layer_parent_folder(q0rg_id, target_layer_id);
        let next_layer_id = self.state.project.q0rgs[q0rg_index]
            .layers
            .iter()
            .map(|layer| layer.layer_id)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
            .max(1);
        let name = self
            .state
            .project
            .asset_names
            .get(&asset_id)
            .cloned()
            .unwrap_or_else(|| {
                if audio_only {
                    format!("Audio {asset_id}")
                } else {
                    format!("Video {asset_id}")
                }
            });
        let target = Target::Asset(asset_id);
        let transform = if audio_only {
            Transform2D::IDENTITY
        } else {
            let center = Vec2::new(
                self.state.project.meta.stage_width as f32 * 0.5,
                self.state.project.meta.stage_height as f32 * 0.5,
            );
            crate::render::centered_target_transform(&self.state.project, target, center)
        };
        let explicit_keyframes = if end_exclusive < new_frame_count {
            vec![end_exclusive]
        } else {
            Vec::new()
        };

        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        let q0rg = &mut self.state.project.q0rgs[q0rg_index];
        q0rg.frame_count = new_frame_count;
        q0rg.layers.insert(
            (target_index + 1).min(q0rg.layers.len()),
            Layer {
                layer_id: next_layer_id,
                timeline_frame_count: None,
                name,
                explicit_keyframes,
                placements: vec![Placement {
                    pivot: None,
                    instance_id: 0,
                    frame,
                    target,
                    transform,
                    tween: Tween::None,
                    fx: Default::default(),
                }],
            },
        );
        if let Some(parent_folder_id) = parent_folder_id {
            self.state.project.layer_metadata.insert(
                LayerKey::new(q0rg_id, next_layer_id),
                LayerMetadata {
                    kind: LayerKind::Normal,
                    parent_folder_id: Some(parent_folder_id),
                    mask_layer_id: None,
                    collapsed: false,
                    hidden: false,
                    locked: false,
                    mask_preview: false,
                    raster: false,
                    fx: Default::default(),
                },
            );
        }
        self.session.current_layer_id = next_layer_id;
        self.session.current_frame = frame;
        self.session.timeline_selection = Some(crate::state::TimelineSelection::single(
            next_layer_id,
            frame,
        ));
        self.session.selection = if audio_only {
            Selection::None
        } else {
            Selection::Placement {
                q0rg_id,
                layer_id: next_layer_id,
                placement_idx: 0,
            }
        };
        self.state.mark_dirty();
        self.textures.invalidate();
        self.session.status = if audio_only {
            format!(
                "placed audio on timeline at frame {} ({} project frames)",
                frame + 1,
                duration_frames
            )
        } else {
            format!(
                "placed q0v on timeline at frame {} ({} project frames)",
                frame + 1,
                duration_frames
            )
        };
    }

    /// Move sound clip `clip_idx` to `layer_id` from `start` to `end`
    /// (exclusive), or trim it there: a new length keeps the sound where it
    /// was on the timeline and plays less or more of it without forcing the
    /// timeline to grow.
    pub(crate) fn edit_audio_clip(&mut self, clip_idx: usize, layer_id: u16, start: u16, end: u16) {
        let Some(clip) = self.state.project.audio_clips.get(clip_idx).copied() else {
            return;
        };
        let q0rg_id = clip.q0rg_id;
        let Some(old_end) = q0s_format::v2::audio_clip_end_frame(&self.state.project, clip) else {
            return;
        };
        if end <= start || (layer_id, start, end) == (clip.layer_id, clip.start_frame, old_end) {
            return;
        }
        if self.layer_refuses_timeline_edits(q0rg_id, clip.layer_id)
            || self.layer_refuses_timeline_edits(q0rg_id, layer_id)
            || self.state.project.layer_is_folder(q0rg_id, layer_id)
        {
            self.session.status = "that sound can't move there".to_string();
            return;
        }
        let Some(q0rg_index) = self
            .state
            .project
            .q0rgs
            .iter()
            .position(|q0rg| q0rg.q0rg_id == q0rg_id)
        else {
            return;
        };
        let q0rg_frame_count = self.state.project.q0rgs[q0rg_index].frame_count;
        if start >= q0rg_frame_count {
            self.session.status = "that sound can't move past the end of the timeline".to_string();
            return;
        }
        let project = &self.state.project;
        let fps = u64::from(project.meta.fps.max(1));
        let rate = u64::from(crate::audio::EDITOR_AUDIO_SAMPLE_RATE);
        let samples = |frames: u16| u64::from(frames) * rate / fps;
        let mut edited = clip;
        edited.layer_id = layer_id;
        edited.start_frame = start;
        let is_trim = end - start != old_end.saturating_sub(clip.start_frame);
        if is_trim {
            // A trim: what plays at each moment on the timeline stays put.
            let shift = i128::from(samples(start)) - i128::from(samples(clip.start_frame));
            let offset = i128::from(clip.source_offset_samples) + shift;
            if offset < 0 {
                self.session.status = "the sound starts there already".to_string();
                return;
            }
            edited.source_offset_samples = offset as u64;
            let natural = q0s_format::v2::audio_clip_end_frame(
                project,
                q0s_format::v2::AudioClip {
                    duration_frames: None,
                    ..edited
                },
            )
            .unwrap_or(end);
            let clamped_end = end.min(natural).min(q0rg_frame_count);
            if clamped_end <= start {
                return;
            }
            edited.duration_frames = Some(clamped_end - start);
        }
        let Some(new_end) = q0s_format::v2::audio_clip_end_frame(project, edited) else {
            return;
        };
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        self.state.project.audio_clips[clip_idx] = edited;
        let q0rg = &mut self.state.project.q0rgs[q0rg_index];
        if let Some(layer) = q0rg
            .layers
            .iter_mut()
            .find(|layer| layer.layer_id == layer_id)
        {
            if layer
                .timeline_frame_count
                .is_some_and(|count| count <= start)
            {
                layer.extend_timeline_through(start);
            }
        }
        self.session.current_layer_id = layer_id;
        self.state.mark_dirty();
        self.session.status = if edited.duration_frames != clip.duration_frames {
            format!("sound trimmed to frames {}-{}", start + 1, new_end)
        } else {
            format!("sound moved to frame {}", start + 1)
        };
        if self.session.playing {
            let _ = self.refresh_audio_playback();
        }
    }

    /// A new empty layer named after sound `asset_id`, just above
    /// `beside_layer_id` and in its folder. Returns its id. The caller has
    /// taken the undo step.
    fn insert_sound_layer(&mut self, q0rg_id: u16, beside_layer_id: u16, asset_id: u16) -> u16 {
        let Some(q0rg_index) = self
            .state
            .project
            .q0rgs
            .iter()
            .position(|q0rg| q0rg.q0rg_id == q0rg_id)
        else {
            return beside_layer_id;
        };
        let parent_folder_id = if self.state.project.layer_is_folder(q0rg_id, beside_layer_id) {
            Some(beside_layer_id)
        } else {
            self.state
                .project
                .layer_parent_folder(q0rg_id, beside_layer_id)
        };
        let q0rg = &self.state.project.q0rgs[q0rg_index];
        let insert_at = q0rg
            .layers
            .iter()
            .position(|layer| layer.layer_id == beside_layer_id)
            .map_or(q0rg.layers.len(), |index| index + 1);
        let layer_id = q0rg
            .layers
            .iter()
            .map(|layer| layer.layer_id)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
            .max(1);
        let name = self
            .state
            .project
            .asset_names
            .get(&asset_id)
            .cloned()
            .unwrap_or_else(|| format!("Sound {asset_id}"));
        let q0rg = &mut self.state.project.q0rgs[q0rg_index];
        q0rg.layers.insert(
            insert_at.min(q0rg.layers.len()),
            Layer {
                layer_id,
                timeline_frame_count: None,
                name,
                explicit_keyframes: vec![0],
                placements: Vec::new(),
            },
        );
        if let Some(parent_folder_id) = parent_folder_id {
            self.state.project.layer_metadata.insert(
                LayerKey::new(q0rg_id, layer_id),
                LayerMetadata {
                    kind: LayerKind::Normal,
                    parent_folder_id: Some(parent_folder_id),
                    mask_layer_id: None,
                    collapsed: false,
                    hidden: false,
                    locked: false,
                    mask_preview: false,
                    raster: false,
                    fx: Default::default(),
                },
            );
        }
        self.state.mark_dirty();
        layer_id
    }

    pub(crate) fn place_library_item_at(
        &mut self,
        item: LibraryItem,
        position: q0s_format::v2::Vec2,
    ) {
        if crate::audio::library_item_is_audio_only(&self.state.project, item) {
            // A sound dropped on the stage starts at the playhead, on the
            // current layer when it has room, else on a new layer above.
            self.place_library_item_on_timeline(
                item,
                self.session.current_layer_id,
                self.session.current_frame,
            );
            return;
        }
        if self.current_layer_is_locked() || !self.current_layer_is_visible() {
            self.session.status =
                "show and unlock the target layer before placing artwork".to_string();
            return;
        }
        if self.current_layer_is_folder() {
            self.session.status = "folders cannot contain artwork".to_string();
            return;
        }
        let parent_q0rg_id = self.session.current_q0rg_id;
        let target = match item {
            LibraryItem::Q0rg(target_q0rg_id) => {
                if !self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .any(|q0rg| q0rg.q0rg_id == target_q0rg_id)
                {
                    self.session.status = "That symbol is no longer available".to_string();
                    return;
                }
                if self.would_create_q0rg_cycle(parent_q0rg_id, target_q0rg_id) {
                    self.session.status = "A symbol cannot contain itself indirectly".to_string();
                    return;
                }
                Target::Q0rg(target_q0rg_id)
            }
            LibraryItem::Asset(asset_id) => {
                if !self
                    .state
                    .project
                    .assets
                    .iter()
                    .any(|asset| asset.id() == asset_id)
                {
                    self.session.status = "That asset is no longer available".to_string();
                    return;
                }
                Target::Asset(asset_id)
            }
        };

        let transform =
            crate::render::centered_target_transform(&self.state.project, target, position);

        let q0rg_id = parent_q0rg_id;
        let layer_id = self.session.current_layer_id;
        let frame = self.session.current_frame;
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        if crate::tools::materialize_layer_keyframe_for_edit(
            &mut self.state.project,
            q0rg_id,
            layer_id,
            frame,
        )
        .is_none()
        {
            return;
        }
        if let Some(layer) = self
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q| q.q0rg_id == q0rg_id)
            .and_then(|q| q.layers.iter_mut().find(|layer| layer.layer_id == layer_id))
        {
            let next_idx = layer.placements.len();
            layer.push_placement(Placement {
                pivot: None,
                instance_id: 0,
                frame,
                target,
                transform,
                tween: Tween::None,
                fx: Default::default(),
            });
            self.state.mark_dirty();
            self.session.selection = Selection::Placement {
                q0rg_id,
                layer_id,
                placement_idx: next_idx,
            };
            self.session.status = match item {
                LibraryItem::Q0rg(_) => "Symbol placed".to_string(),
                LibraryItem::Asset(_) => "Asset placed".to_string(),
            };
        }
    }

    fn would_create_q0rg_cycle(&self, parent_q0rg_id: u16, child_q0rg_id: u16) -> bool {
        if parent_q0rg_id == child_q0rg_id {
            return true;
        }

        let mut pending = vec![child_q0rg_id];
        let mut visited = Vec::new();
        while let Some(q0rg_id) = pending.pop() {
            if q0rg_id == parent_q0rg_id {
                return true;
            }
            if visited.contains(&q0rg_id) {
                continue;
            }
            visited.push(q0rg_id);

            let Some(q0rg) = self
                .state
                .project
                .q0rgs
                .iter()
                .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            else {
                continue;
            };
            for placement in q0rg.layers.iter().flat_map(|layer| &layer.placements) {
                if let Target::Q0rg(nested_id) = placement.target {
                    pending.push(nested_id);
                }
            }
        }
        false
    }

    fn enter_q0rg(&mut self, child_id: u16) {
        self.enter_q0rg_with_context(child_id, None, 0);
    }

    fn enter_q0rg_in_place(&mut self, child_id: u16, layer_id: u16, placement_idx: usize) {
        let parent_q0rg_id = self.session.current_q0rg_id;
        let parent_frame = self.session.current_frame;
        let child_frame_count = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == child_id)
            .map(|q0rg| q0rg.frame_count)
            .unwrap_or(1);
        let Some((instance_id, fallback_transform, child_frame)) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == parent_q0rg_id)
            .and_then(|parent_q0rg| {
                let layer = parent_q0rg
                    .layers
                    .iter()
                    .find(|layer| layer.layer_id == layer_id)?;
                let placement = layer.placements.get(placement_idx)?;
                if placement.target != Target::Q0rg(child_id) {
                    return None;
                }
                let active = q0s_format::raster::active_placement_states_at(layer, parent_frame)
                    .into_iter()
                    .find(|active| active.index == placement_idx)?;
                let resolved_child_frame = active.fx.q0rg_playback.resolve(
                    parent_frame,
                    active.playback_start_frame,
                    child_frame_count,
                );
                Some((
                    placement.instance_id,
                    Affine::from_transform(active.transform),
                    resolved_child_frame,
                ))
            })
        else {
            return;
        };
        let local_transform = q0s_format::rig::rig_for_q0rg(&self.state.project, parent_q0rg_id)
            .map(|rig| q0s_format::rig::evaluate_rig(rig, f32::from(parent_frame), &[]))
            .and_then(|pose| pose.binding_transform(instance_id))
            .unwrap_or(fallback_transform);
        let parent_to_stage = self
            .session
            .edit_in_place
            .last()
            .map(|context| context.child_to_stage)
            .unwrap_or(Affine::IDENTITY);
        let child_to_stage = Affine::compose(parent_to_stage, local_transform);
        if child_to_stage.inverse().is_none() {
            self.session.status = "can't edit this symbol in place at zero scale".to_string();
            return;
        }
        self.enter_q0rg_with_context(
            child_id,
            Some(EditInPlaceContext {
                parent_q0rg_id,
                parent_frame,
                layer_id,
                placement_idx,
                parent_to_stage,
                child_to_stage,
            }),
            child_frame,
        );
    }

    fn enter_q0rg_with_context(
        &mut self,
        child_id: u16,
        context: Option<EditInPlaceContext>,
        initial_frame: u16,
    ) {
        if child_id == self.session.current_q0rg_id {
            return;
        }
        let Some(frame_count) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == child_id)
            .map(|q| q.frame_count)
        else {
            return;
        };
        if self.session.breadcrumb.last().copied() == Some(self.session.current_q0rg_id) {
            // already pushed
        } else {
            self.session.breadcrumb.push(self.session.current_q0rg_id);
        }
        if let Some(context) = context {
            self.session.edit_in_place.push(context);
        } else {
            self.session.edit_in_place.clear();
        }
        let clamped_frame = initial_frame.min(frame_count.saturating_sub(1));
        self.session.current_q0rg_id = child_id;
        self.refresh_layer_for_current_q0rg();
        self.session.current_frame = clamped_frame;
        self.session.pending_timeline_frame = None;
        self.session.timeline_scroll_to_frame = Some((child_id, clamped_frame));
        self.session.timeline_selection = None;
        self.session.timeline_cell_selection = None;
        self.session.selection = Selection::None;
        self.session.tool_state = crate::state::ToolState::Idle;
        self.session.status = "symbol opened".to_string();
    }

    fn breadcrumb_jump_to(&mut self, depth: usize) {
        // Breadcrumb entries are indexed exactly as displayed in the stage bar.
        let Some(new_current) = self.session.breadcrumb.get(depth).copied() else {
            return;
        };
        let edit_context_index = self
            .session
            .edit_in_place
            .iter()
            .rposition(|context| context.parent_q0rg_id == new_current);
        self.session.current_frame = edit_context_index
            .map(|index| self.session.edit_in_place[index].parent_frame)
            .unwrap_or(0);
        if let Some(index) = edit_context_index {
            self.session.edit_in_place.truncate(index);
        } else {
            self.session.edit_in_place.clear();
        }
        self.session.breadcrumb.truncate(depth);
        self.session.current_q0rg_id = new_current;
        self.refresh_layer_for_current_q0rg();
        self.session.pending_timeline_frame = None;
        self.session.timeline_scroll_to_frame =
            Some((self.session.current_q0rg_id, self.session.current_frame));
        self.session.timeline_selection = None;
        self.session.timeline_cell_selection = None;
        self.session.timeline_layer_selection = None;
        self.session.selection = Selection::None;
        self.session.tool_state = crate::state::ToolState::Idle;
    }

    fn refresh_layer_for_current_q0rg(&mut self) {
        if let Some(q) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == self.session.current_q0rg_id)
        {
            self.session.current_layer_id = q.layers.first().map(|l| l.layer_id).unwrap_or(1);
        }
    }

    fn delete_raw_path_refs(&mut self, refs: &[crate::state::PathRef]) -> bool {
        if refs.is_empty() {
            return false;
        }
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        let Some(refs) = crate::tools::prepare_raw_path_refs_for_edit(
            &mut self.state.project,
            refs,
            self.session.current_frame,
        ) else {
            return false;
        };
        let affected_layers: std::collections::BTreeSet<(u16, u16)> = refs
            .iter()
            .map(|reference| (reference.q0rg_id, reference.layer_id))
            .collect();

        let mut by_asset: std::collections::BTreeMap<u16, Vec<usize>> =
            std::collections::BTreeMap::new();
        for reference in &refs {
            let asset_id = self
                .state
                .project
                .q0rgs
                .iter()
                .find(|q0rg| q0rg.q0rg_id == reference.q0rg_id)
                .and_then(|q0rg| {
                    q0rg.layers
                        .iter()
                        .find(|layer| layer.layer_id == reference.layer_id)
                })
                .and_then(|layer| layer.placements.get(reference.placement_idx))
                .and_then(|placement| match placement.target {
                    Target::Asset(asset_id) => Some(asset_id),
                    Target::Q0rg(_) => None,
                });
            if let Some(asset_id) = asset_id {
                by_asset
                    .entry(asset_id)
                    .or_default()
                    .push(reference.path_idx);
            }
        }
        if by_asset.is_empty() {
            return false;
        }

        let mut empty_assets = std::collections::BTreeSet::new();
        let mut changed = false;
        for (asset_id, path_indices) in &mut by_asset {
            path_indices.sort_unstable();
            path_indices.dedup();
            path_indices.reverse();
            if let Some(Asset::Vector(vector)) = self
                .state
                .project
                .assets
                .iter_mut()
                .find(|asset| asset.id() == *asset_id)
            {
                for path_idx in path_indices.iter().copied() {
                    if path_idx < vector.paths.len() {
                        vector.paths.remove(path_idx);
                        changed = true;
                    }
                }
                if vector.paths.is_empty() {
                    empty_assets.insert(*asset_id);
                }
            }
        }
        if !changed {
            return false;
        }
        if !empty_assets.is_empty() {
            for q0rg in &mut self.state.project.q0rgs {
                for layer in &mut q0rg.layers {
                    layer.placements.retain(|placement| {
                        !matches!(placement.target, Target::Asset(id) if empty_assets.contains(&id))
                    });
                }
            }
            crate::tools::remove_assets_and_metadata(
                &mut self.state.project,
                empty_assets.iter().copied(),
            );
        }
        for (q0rg_id, layer_id) in affected_layers {
            crate::tools::preserve_blank_keyframe_after_content_delete(
                &mut self.state.project,
                q0rg_id,
                layer_id,
                self.session.current_frame,
            );
        }
        self.state.mark_dirty();
        self.session.selection = Selection::None;
        self.textures.invalidate();
        true
    }

    /// Delete the selected timeline cells without removing time itself.
    /// Each selected cell becomes a real blank keyframe, so deleting a held
    /// frame also stops the previous keyframe from leaking through it.
    fn delete_timeline_selection(&mut self) -> Option<(usize, usize, bool)> {
        if let Some((q0rg_id, cells)) = self.session.timeline_cell_selection.clone() {
            return self.delete_timeline_cell_selection(q0rg_id, cells);
        }
        let selection = self.session.timeline_selection?;
        if self.timeline_selection_touches_locked_layer(selection) {
            self.session.status = ROOM_READ_ONLY.to_string();
            return None;
        }
        let q0rg_id = self.session.current_q0rg_id;
        let q0rg = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)?;
        if q0rg.frame_count == 0 {
            return Some((0, 0, false));
        }

        let anchor_layer = q0rg
            .layers
            .iter()
            .position(|layer| layer.layer_id == selection.anchor_layer_id)?;
        let focus_layer = q0rg
            .layers
            .iter()
            .position(|layer| layer.layer_id == selection.focus_layer_id)?;
        let first_layer = anchor_layer.min(focus_layer);
        let last_layer = anchor_layer.max(focus_layer);
        let first_frame = selection
            .anchor_frame
            .min(selection.focus_frame)
            .min(q0rg.frame_count - 1);
        let last_frame = selection
            .anchor_frame
            .max(selection.focus_frame)
            .min(q0rg.frame_count - 1);
        let editable_layer_ids: Vec<u16> = q0rg.layers[first_layer..=last_layer]
            .iter()
            .filter(|layer| !self.state.project.layer_is_folder(q0rg_id, layer.layer_id))
            .map(|layer| layer.layer_id)
            .collect();
        let cell_count = editable_layer_ids.len() * usize::from(last_frame - first_frame + 1);
        let mut audio_cells = std::collections::HashSet::new();
        let mut audio_clips_to_remove = std::collections::HashSet::new();
        for clip in &self.state.project.audio_clips {
            if clip.q0rg_id != q0rg_id || !editable_layer_ids.contains(&clip.layer_id) {
                continue;
            }
            let Some(clip_end) = q0s_format::v2::audio_clip_end_frame(&self.state.project, *clip)
            else {
                continue;
            };
            let overlap_start = clip.start_frame.max(first_frame);
            let overlap_end = clip_end.min(last_frame.saturating_add(1));
            if overlap_start < overlap_end {
                audio_clips_to_remove.insert((
                    clip.q0rg_id,
                    clip.layer_id,
                    clip.start_frame,
                    clip.asset_id,
                ));
            }
            for frame in overlap_start..overlap_end {
                audio_cells.insert((clip.layer_id, frame));
            }
        }
        let audio_selection = !audio_cells.is_empty();
        if editable_layer_ids.is_empty() {
            self.session.selection = Selection::None;
            self.session.timeline_selection = None;
            return Some((0, 0, false));
        }

        let needs_change = audio_selection
            || editable_layer_ids.iter().any(|layer_id| {
                let layer = q0rg
                    .layers
                    .iter()
                    .find(|layer| layer.layer_id == *layer_id)
                    .expect("selected editable layer still exists");
                (first_frame..=last_frame).any(|frame| !layer.is_blank_keyframe(frame))
                    || layer.placements.iter().any(|placement| {
                        placement
                            .tween
                            .to_frame()
                            .is_some_and(|to_frame| (first_frame..=last_frame).contains(&to_frame))
                    })
            });
        if !needs_change {
            self.session.selection = Selection::None;
            return Some((cell_count, 0, false));
        }

        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        let before_audio = self.state.project.audio_clips.len();
        self.state.project.audio_clips.retain(|clip| {
            !audio_clips_to_remove.contains(&(
                clip.q0rg_id,
                clip.layer_id,
                clip.start_frame,
                clip.asset_id,
            ))
        });
        let removed_audio = before_audio - self.state.project.audio_clips.len();
        let q0rg = self
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .expect("selected q0rg disappeared during timeline delete");
        let mut removed_items = removed_audio;
        for layer_id in editable_layer_ids {
            let layer = q0rg
                .layers
                .iter_mut()
                .find(|layer| layer.layer_id == layer_id)
                .expect("selected editable layer disappeared during timeline delete");
            let before = layer.placements.len();
            layer
                .placements
                .retain(|placement| !(first_frame..=last_frame).contains(&placement.frame));
            removed_items += before - layer.placements.len();

            for placement in &mut layer.placements {
                if placement
                    .tween
                    .to_frame()
                    .is_some_and(|to_frame| (first_frame..=last_frame).contains(&to_frame))
                {
                    placement.tween = Tween::None;
                }
            }
            for frame in first_frame..=last_frame {
                if !audio_cells.contains(&(layer_id, frame)) {
                    layer.ensure_explicit_keyframe(frame);
                }
            }
        }

        self.state.mark_dirty();
        self.session.selection = Selection::None;
        Some((cell_count, removed_items, true))
    }

    fn remove_selected_timeline_frames(&mut self) {
        if self.camera_track_is_selected() {
            self.remove_camera_frames();
            return;
        }
        if self.session.timeline_rig_key_selection.is_some() {
            self.session.status = "select artwork frame cells to remove".to_string();
            return;
        }

        if self.session.pending_timeline_frame.is_some() {
            self.session.status =
                "future frame is not created; press f5, f6, or f7 first".to_string();
            return;
        }

        let q0rg_id = self.session.current_q0rg_id;
        let mut cells = self
            .session
            .timeline_cell_selection
            .as_ref()
            .filter(|(selected_q0rg, selected)| *selected_q0rg == q0rg_id && !selected.is_empty())
            .map(|(_, selected)| selected.clone())
            .unwrap_or_default();
        if cells.is_empty() {
            if let Some(selection) = self.session.timeline_selection {
                cells = crate::timeline_edit::selected_frame_cells(
                    &self.state.project,
                    q0rg_id,
                    selection,
                )
                .unwrap_or_default();
            }
        }
        if cells.is_empty() {
            cells.push((self.session.current_layer_id, self.session.timeline_frame()));
        }

        let Some(q0rg) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        else {
            self.session.status = "symbol is no longer available".to_string();
            return;
        };
        let frame_count = q0rg.frame_count;
        cells.retain(|(layer_id, frame)| {
            *frame < frame_count
                && q0rg.layers.iter().any(|layer| {
                    layer.layer_id == *layer_id
                        && !self.state.project.layer_is_folder(q0rg_id, *layer_id)
                })
        });
        if cells.is_empty() {
            self.session.status = "no timeline frame cells selected".to_string();
            return;
        }
        if cells
            .iter()
            .any(|(layer_id, _)| self.layer_refuses_timeline_edits(q0rg_id, *layer_id))
        {
            self.session.status = ROOM_READ_ONLY.to_string();
            return;
        }

        let first_frame = cells.iter().map(|(_, frame)| *frame).min().unwrap_or(0);
        let active_layer_id = if cells
            .iter()
            .any(|(layer_id, _)| *layer_id == self.session.current_layer_id)
        {
            self.session.current_layer_id
        } else {
            cells[0].0
        };
        let before = self.state.project.clone();
        let removed = crate::timeline_edit::remove_selected_frame_cells(
            &mut self.state.project,
            q0rg_id,
            &cells,
        )
        .unwrap_or(0);
        if removed == 0 {
            self.session.status = "no timeline frame cells selected".to_string();
            return;
        }
        if self.state.project != before {
            self.history.snapshot_with_session(&before, &self.session);
            self.state.mark_dirty();
            self.textures.invalidate();
            let shifted_layers = cells
                .iter()
                .map(|(layer_id, _)| *layer_id)
                .collect::<std::collections::HashSet<_>>()
                .len();
            self.session.status =
                format!("removed {removed} frame cell(s) and shifted {shifted_layers} layer(s)");
        } else {
            self.session.status = "selected frame cells were already empty".to_string();
        }

        self.session.current_layer_id = active_layer_id;
        let frame_count = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == q0rg_id)
            .map_or(1, |q| q.frame_count);
        let first_frame = first_frame.min(frame_count.saturating_sub(1));
        self.session.set_timeline_frame(first_frame, frame_count);
        self.session.pending_timeline_frame = None;
        self.session.timeline_selection =
            Some(TimelineSelection::single(active_layer_id, first_frame));
        self.session.timeline_cell_selection = None;
        self.session.timeline_layer_selection = None;
        self.session.selection = Selection::None;
    }

    fn delete_timeline_cell_selection(
        &mut self,
        q0rg_id: u16,
        cells: Vec<(u16, u16)>,
    ) -> Option<(usize, usize, bool)> {
        if q0rg_id != self.session.current_q0rg_id {
            return None;
        }
        let q0rg = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)?;
        let cells: std::collections::HashSet<(u16, u16)> = cells
            .into_iter()
            .filter(|(layer_id, frame)| {
                *frame < q0rg.frame_count
                    && q0rg.layers.iter().any(|layer| {
                        layer.layer_id == *layer_id
                            && !self.state.project.layer_is_folder(q0rg_id, *layer_id)
                    })
            })
            .collect();
        if cells.is_empty() {
            return Some((0, 0, false));
        }
        if cells
            .iter()
            .any(|(layer_id, _)| self.layer_refuses_timeline_edits(q0rg_id, *layer_id))
        {
            self.session.status = ROOM_READ_ONLY.to_string();
            return None;
        }

        let mut audio_clips_to_remove = std::collections::HashSet::new();
        let mut audio_cells = std::collections::HashSet::new();
        for clip in &self.state.project.audio_clips {
            if clip.q0rg_id != q0rg_id {
                continue;
            }
            let Some(clip_end) = q0s_format::v2::audio_clip_end_frame(&self.state.project, *clip)
            else {
                continue;
            };
            for &(layer_id, frame) in &cells {
                if layer_id == clip.layer_id && frame >= clip.start_frame && frame < clip_end {
                    audio_cells.insert((layer_id, frame));
                    audio_clips_to_remove.insert((
                        clip.q0rg_id,
                        clip.layer_id,
                        clip.start_frame,
                        clip.asset_id,
                    ));
                }
            }
        }
        let needs_change = !audio_clips_to_remove.is_empty()
            || cells.iter().any(|(layer_id, frame)| {
                q0rg.layers
                    .iter()
                    .find(|layer| layer.layer_id == *layer_id)
                    .is_some_and(|layer| {
                        !layer.is_blank_keyframe(*frame)
                            || layer
                                .placements
                                .iter()
                                .any(|placement| placement.tween.to_frame() == Some(*frame))
                    })
            });
        if !needs_change {
            self.session.selection = Selection::None;
            return Some((cells.len(), 0, false));
        }

        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        let before_audio = self.state.project.audio_clips.len();
        self.state.project.audio_clips.retain(|clip| {
            !audio_clips_to_remove.contains(&(
                clip.q0rg_id,
                clip.layer_id,
                clip.start_frame,
                clip.asset_id,
            ))
        });
        let mut removed_items = before_audio - self.state.project.audio_clips.len();
        let q0rg = self
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .expect("selected q0rg disappeared during sparse timeline delete");
        for (layer_id, frame) in cells.iter().copied() {
            let Some(layer) = q0rg
                .layers
                .iter_mut()
                .find(|layer| layer.layer_id == layer_id)
            else {
                continue;
            };
            let before = layer.placements.len();
            layer
                .placements
                .retain(|placement| placement.frame != frame);
            removed_items += before - layer.placements.len();
            for placement in &mut layer.placements {
                if placement.tween.to_frame() == Some(frame) {
                    placement.tween = Tween::None;
                }
            }
            if !audio_cells.contains(&(layer_id, frame)) {
                layer.ensure_explicit_keyframe(frame);
            }
        }
        self.state.mark_dirty();
        self.session.selection = Selection::None;
        Some((cells.len(), removed_items, true))
    }

    fn delete_selection(&mut self) -> bool {
        self.session
            .clear_inactive_frame_selection(&self.state.project);
        if self.selection_touches_locked_layer() {
            self.session.status = "layer is locked".to_string();
            return false;
        }
        let selection = self.session.selection.clone();
        match selection {
            Selection::Placement {
                q0rg_id,
                layer_id,
                placement_idx,
            } => {
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                let Some(mapped_idx) = crate::tools::materialize_placement_keyframe_for_edit(
                    &mut self.state.project,
                    q0rg_id,
                    layer_id,
                    placement_idx,
                    self.session.current_frame,
                ) else {
                    return false;
                };
                if let Some(layer) = self
                    .state
                    .project
                    .q0rgs
                    .iter_mut()
                    .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                    .and_then(|q0rg| {
                        q0rg.layers
                            .iter_mut()
                            .find(|layer| layer.layer_id == layer_id)
                    })
                {
                    if mapped_idx < layer.placements.len() {
                        layer.placements.remove(mapped_idx);
                        crate::tools::preserve_blank_keyframe_after_content_delete(
                            &mut self.state.project,
                            q0rg_id,
                            layer_id,
                            self.session.current_frame,
                        );
                        self.state.mark_dirty();
                        self.session.selection = Selection::None;
                        return true;
                    }
                }
                false
            }
            Selection::Path {
                q0rg_id,
                layer_id,
                placement_idx,
                path_idx,
            } => self.delete_raw_path_refs(&[crate::state::PathRef {
                q0rg_id,
                layer_id,
                placement_idx,
                path_idx,
            }]),
            Selection::Paths(refs) => self.delete_raw_path_refs(&refs),
            Selection::StrokeSegment(segment) => {
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                let Some(path) = crate::tools::materialize_raw_stroke_segment(self, segment) else {
                    return false;
                };
                let changed = crate::selection_edit::remove_materialized_paths_and_objects(
                    &mut self.state.project,
                    &[path],
                    &[],
                    self.session.current_frame,
                );
                if changed {
                    self.state.mark_dirty();
                    self.session.selection = Selection::None;
                    self.textures.invalidate();
                }
                changed
            }
            Selection::SubselectPoints { .. } => crate::tools::delete_subselect_points(self),
            Selection::PathPoints {
                path,
                mut anchor_indices,
                ..
            } => {
                anchor_indices.sort_unstable();
                anchor_indices.dedup();
                if anchor_indices.is_empty() {
                    // Subselect can activate a contour merely to reveal all of
                    // its points. Delete must not interpret that as "delete the
                    // whole contour" until concrete anchors are selected.
                    return false;
                }
                let source_path = self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == path.q0rg_id)
                    .and_then(|q0rg| {
                        q0rg.layers
                            .iter()
                            .find(|layer| layer.layer_id == path.layer_id)
                    })
                    .and_then(|layer| layer.placements.get(path.placement_idx))
                    .and_then(|placement| match placement.target {
                        Target::Asset(asset_id) => self
                            .state
                            .project
                            .assets
                            .iter()
                            .find(|asset| asset.id() == asset_id),
                        Target::Q0rg(_) => None,
                    })
                    .and_then(|asset| match asset {
                        Asset::Vector(vector) => vector.paths.get(path.path_idx),
                        Asset::Bitmap(_)
                        | Asset::Q0v(_)
                        | Asset::Rig(_)
                        | Asset::Model(_)
                        | Asset::Raster(_) => None,
                    })
                    .cloned();
                let Some(source_path) = source_path else {
                    return false;
                };
                anchor_indices.retain(|index| *index < source_path.anchors.len());
                if anchor_indices.is_empty() {
                    return false;
                }
                let minimum_survivors = if source_path.closed { 3 } else { 1 };
                if source_path
                    .anchors
                    .len()
                    .saturating_sub(anchor_indices.len())
                    < minimum_survivors
                {
                    return self.delete_raw_path_refs(&[path]);
                }

                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                let Some(mut mapped) = crate::tools::prepare_raw_path_refs_for_edit(
                    &mut self.state.project,
                    &[path],
                    self.session.current_frame,
                ) else {
                    return false;
                };
                let path = mapped.remove(0);
                let asset_id = self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == path.q0rg_id)
                    .and_then(|q0rg| {
                        q0rg.layers
                            .iter()
                            .find(|layer| layer.layer_id == path.layer_id)
                    })
                    .and_then(|layer| layer.placements.get(path.placement_idx))
                    .and_then(|placement| match placement.target {
                        Target::Asset(asset_id) => Some(asset_id),
                        Target::Q0rg(_) => None,
                    });
                let Some(asset_id) = asset_id else {
                    return false;
                };
                let changed = self
                    .state
                    .project
                    .assets
                    .iter_mut()
                    .find(|asset| asset.id() == asset_id)
                    .and_then(|asset| match asset {
                        Asset::Vector(vector) => vector.paths.get_mut(path.path_idx),
                        Asset::Bitmap(_)
                        | Asset::Q0v(_)
                        | Asset::Rig(_)
                        | Asset::Model(_)
                        | Asset::Raster(_) => None,
                    })
                    .is_some_and(|raw_path| {
                        crate::tools::delete_path_anchors_safely(raw_path, &anchor_indices)
                    });
                if changed {
                    self.textures.invalidate_asset(asset_id);
                    self.state.mark_dirty();
                    self.session.selection = Selection::None;
                }
                changed
            }
            Selection::Mixed { paths, objects } => {
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                let changed = crate::selection_edit::remove_materialized_paths_and_objects(
                    &mut self.state.project,
                    &paths,
                    &objects,
                    self.session.current_frame,
                );
                if changed {
                    self.state.mark_dirty();
                    self.session.selection = Selection::None;
                    self.textures.invalidate();
                }
                changed
            }
            Selection::RawArea {
                placements,
                objects,
                bounds_min,
                bounds_max,
                clip_region,
            } => {
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                let changed = crate::selection_edit::remove_raw_area_and_objects(
                    &mut self.state.project,
                    &placements,
                    &objects,
                    bounds_min,
                    bounds_max,
                    clip_region.as_ref(),
                    self.session.current_frame,
                );
                if changed {
                    self.state.mark_dirty();
                    self.session.selection = Selection::None;
                    self.textures.invalidate();
                }
                changed
            }
            Selection::Asset(asset_id) => {
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                crate::tools::remove_assets_and_metadata(&mut self.state.project, [asset_id]);
                self.state
                    .project
                    .runtime
                    .library_item_folders
                    .remove(&q0s_format::v2::LibraryItemReference::Asset(asset_id));
                for q in &mut self.state.project.q0rgs {
                    for layer in &mut q.layers {
                        layer.placements.retain(|p| match p.target {
                            q0s_format::v2::Target::Asset(id) => id != asset_id,
                            _ => true,
                        });
                    }
                }
                self.state.mark_dirty();
                self.session.selection = Selection::None;
                self.textures.invalidate();
                true
            }
            Selection::Multi(refs) => {
                if refs.is_empty() {
                    return false;
                }
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                let Some(mut sorted) = crate::tools::materialize_placement_refs_for_edit(
                    &mut self.state.project,
                    &refs,
                    self.session.current_frame,
                ) else {
                    return false;
                };
                let affected_layers: std::collections::BTreeSet<(u16, u16)> = sorted
                    .iter()
                    .map(|reference| (reference.q0rg_id, reference.layer_id))
                    .collect();
                // Remove from the back of each freshly materialized layer so
                // placement indices remain stable throughout the operation.
                sorted.sort_by(|a, b| {
                    a.q0rg_id
                        .cmp(&b.q0rg_id)
                        .then(a.layer_id.cmp(&b.layer_id))
                        .then(b.placement_idx.cmp(&a.placement_idx))
                });
                for reference in sorted {
                    if let Some(layer) = self
                        .state
                        .project
                        .q0rgs
                        .iter_mut()
                        .find(|q0rg| q0rg.q0rg_id == reference.q0rg_id)
                        .and_then(|q0rg| {
                            q0rg.layers
                                .iter_mut()
                                .find(|layer| layer.layer_id == reference.layer_id)
                        })
                    {
                        if reference.placement_idx < layer.placements.len() {
                            layer.placements.remove(reference.placement_idx);
                        }
                    }
                }
                for (q0rg_id, layer_id) in affected_layers {
                    crate::tools::preserve_blank_keyframe_after_content_delete(
                        &mut self.state.project,
                        q0rg_id,
                        layer_id,
                        self.session.current_frame,
                    );
                }
                self.state.mark_dirty();
                self.session.selection = Selection::None;
                true
            }
            Selection::RawParts {
                fills,
                strokes,
                stroke_segments,
                objects,
            } => {
                // Raw style parts are materialized before deletion so removing
                // an outline does not also erase its fill (and vice versa).
                // Display-object mixing is deliberately not created by the
                // selector; reject legacy/invalid mixed state defensively.
                if !objects.is_empty()
                    || (fills.is_empty() && strokes.is_empty() && stroke_segments.is_empty())
                {
                    return false;
                }
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                let Some(paths) = crate::tools::materialize_raw_style_parts_with_segments(
                    self,
                    &fills,
                    &strokes,
                    &stroke_segments,
                ) else {
                    return false;
                };
                let changed = crate::selection_edit::remove_materialized_paths_and_objects(
                    &mut self.state.project,
                    &paths,
                    &[],
                    self.session.current_frame,
                );
                if changed {
                    self.state.mark_dirty();
                    self.session.selection = Selection::None;
                    self.textures.invalidate();
                }
                changed
            }
            Selection::Q0rg(_) | Selection::None => false,
        }
    }

    fn timeline_selection_is_multi(&self) -> bool {
        self.session.timeline_selection.is_some_and(|selection| {
            selection.anchor_layer_id != selection.focus_layer_id
                || selection.anchor_frame != selection.focus_frame
        })
    }

    fn materialize_timeline_selection(&mut self) {
        let Some(selection) = self.session.timeline_selection else {
            return;
        };
        if self.timeline_selection_touches_locked_layer(selection) {
            self.session.status = ROOM_READ_ONLY.to_string();
            return;
        }
        let before = self.state.project.clone();
        match crate::timeline_edit::materialize_selected_keyframes(
            &mut self.state.project,
            self.session.current_q0rg_id,
            selection,
        ) {
            Some(created) if created > 0 => {
                self.history.snapshot_with_session(&before, &self.session);
                self.state.mark_dirty();
                self.session.selection = Selection::None;
                self.textures.invalidate_assets(
                    self.state.project.assets[before.assets.len()..]
                        .iter()
                        .map(Asset::id),
                );
                self.session.status = format!("inserted {created} selected keyframe(s)");
            }
            Some(_) => {
                self.session.status = "selected timeline cells are already keyframes".to_string();
            }
            None => {
                self.session.status = "could not insert selected keyframes".to_string();
            }
        }
    }

    fn blank_timeline_selection(&mut self) {
        if let Some(selection) = self.session.timeline_selection {
            if self.timeline_selection_touches_audio(selection) {
                if self.timeline_selection_touches_locked_layer(selection) {
                    self.session.status = ROOM_READ_ONLY.into();
                    return;
                }
                let cells = crate::timeline_edit::selected_frame_cells_including_virtual(
                    &self.state.project,
                    self.session.current_q0rg_id,
                    selection,
                )
                .unwrap_or_default();
                self.history
                    .snapshot_with_session(&self.state.project, &self.session);
                let mut changed = false;
                for (layer_id, frame) in cells {
                    changed |= crate::audio::keyframe_audio(
                        &mut self.state.project,
                        self.session.current_q0rg_id,
                        layer_id,
                        frame,
                        false,
                    );
                    if let Some(layer) = self
                        .state
                        .project
                        .q0rgs
                        .iter_mut()
                        .find(|q| q.q0rg_id == self.session.current_q0rg_id)
                        .and_then(|q| q.layers.iter_mut().find(|l| l.layer_id == layer_id))
                    {
                        let before = layer.placements.len();
                        layer
                            .placements
                            .retain(|placement| placement.frame != frame);
                        changed |= layer.placements.len() != before;
                        if !layer.has_keyframe(frame) {
                            layer.ensure_explicit_keyframe(frame);
                            changed = true;
                        }
                    }
                }
                if changed {
                    self.state.mark_dirty();
                }
                self.session.selection = Selection::None;
                if self.session.playing {
                    let _ = self.refresh_audio_playback();
                }
                self.session.status = "audio cut at selected blank keys".into();
                return;
            }
        }
        match self.delete_timeline_selection() {
            Some((cell_count, _, false)) => {
                self.session.status =
                    format!("{cell_count} selected timeline frame(s) already blank");
            }
            Some((cell_count, removed_items, true)) if removed_items > 0 => {
                self.session.status = format!(
                    "inserted {cell_count} blank keyframe(s), removed {removed_items} item(s)"
                );
            }
            Some((cell_count, _, true)) => {
                self.session.status = format!("inserted {cell_count} blank keyframe(s)");
            }
            None => {
                self.session.status = "could not insert selected blank keyframes".to_string();
            }
        }
    }

    fn move_camera_frames(&mut self, selection: CameraTimelineSelection, target_frame: u16) {
        if !self.camera_track_is_selected() {
            return;
        }
        let first = selection.first_frame();
        let last = selection.last_frame();
        let width = last.saturating_sub(first).saturating_add(1);
        let target_last = target_frame.saturating_add(width.saturating_sub(1));
        let scene = self.session.current_q0rg_id;
        let frame_count = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == scene)
            .map(|q0rg| q0rg.frame_count)
            .unwrap_or(1);
        if target_last >= frame_count {
            self.session.status = "camera frames cannot be moved past the timeline end".to_string();
            return;
        }

        let selected_old = self
            .camera()
            .keys
            .iter()
            .filter(|key| (first..=last).contains(&key.frame))
            .map(|key| key.frame)
            .collect::<std::collections::BTreeSet<_>>();
        if selected_old.is_empty() {
            self.session.status = "no camera keyframes in selection".to_string();
            return;
        }
        let delta = i32::from(target_frame) - i32::from(first);
        let remap = |frame: u16| -> Option<u16> {
            if selected_old.contains(&frame) {
                u16::try_from(i32::from(frame) + delta).ok()
            } else {
                Some(frame)
            }
        };
        let moved_frames = selected_old
            .iter()
            .filter_map(|frame| remap(*frame))
            .collect::<std::collections::BTreeSet<_>>();
        // Keys already where the moved ones land give way to them, as a
        // layer's frames do.
        let before = self.state.project.clone();
        self.camera_mut()
            .keys
            .retain(|key| selected_old.contains(&key.frame) || !moved_frames.contains(&key.frame));
        for key in &mut self.camera_mut().keys {
            if selected_old.contains(&key.frame) {
                key.frame = remap(key.frame).expect("validated camera frame remap");
            }
            if let Some(to_frame) = key.tween.to_frame() {
                let mapped_to = remap(to_frame).unwrap_or(to_frame);
                key.tween = if mapped_to > key.frame {
                    key.tween.with_to_frame(mapped_to)
                } else {
                    Tween::None
                };
            }
        }
        self.camera_mut().keys.sort_by_key(|key| key.frame);
        // Moved past where the camera ended: it runs on to them now.
        let camera = self.camera_mut();
        if camera.frame_count.is_some_and(|count| target_last >= count) {
            camera.frame_count =
                Some(target_last.saturating_add(1)).filter(|count| *count < frame_count);
        }
        if q0s_format::v2::validate(&self.state.project).is_err() {
            self.state.project = before;
            self.session.status = "could not move camera frames".to_string();
            return;
        }
        self.history.snapshot_with_session(&before, &self.session);
        self.session.camera_timeline_selection = Some(CameraTimelineSelection {
            anchor_frame: target_frame,
            focus_frame: target_last,
        });
        self.session.current_frame = target_frame;
        self.session.pending_timeline_frame = None;
        self.state.mark_dirty();
        self.session.status = "moved camera frames".to_string();
    }

    pub(crate) fn camera_track_is_selected(&self) -> bool {
        self.session.camera_track_selected
            && self.state.project.camera_on(self.session.current_q0rg_id)
    }

    /// The camera of the scene whose timeline is in view (a switched-off one
    /// inside a symbol).
    pub(crate) fn camera(&self) -> &q0s_format::v2::CameraTrack {
        self.state
            .project
            .scene_camera(self.session.current_q0rg_id)
    }

    /// The camera of the scene whose timeline is in view, to change. Only
    /// called where the timeline in view is a scene's own.
    pub(crate) fn camera_mut(&mut self) -> &mut q0s_format::v2::CameraTrack {
        let scene = self.session.current_q0rg_id;
        let project = &mut self.state.project;
        if project.is_scene_root(scene) {
            project
                .scene_camera_mut(scene)
                .expect("a scene's timeline has a camera")
        } else {
            &mut project.runtime.camera
        }
    }

    fn insert_camera_frame_smart(&mut self) {
        let entry_id = self.session.current_q0rg_id;
        if !self.state.project.is_scene_root(entry_id) {
            self.session.camera_track_selected = false;
            return;
        }
        let frame = self
            .session
            .pending_timeline_frame
            .take()
            .unwrap_or(self.session.current_frame);
        let old_count = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == entry_id)
            .map(|q| q.frame_count)
            .unwrap_or(0);
        // A camera that ends before its scene grows by itself, up to the
        // scene's end; the layers keep their frames.
        if let Some(length) = self
            .camera()
            .frame_count
            .filter(|length| *length < old_count)
        {
            let grown = if frame < length {
                length + 1
            } else {
                frame.saturating_add(1)
            };
            if grown <= old_count {
                let before = self.state.project.clone();
                let camera = self.camera_mut();
                if frame < length {
                    for key in &mut camera.keys {
                        if key.frame >= frame {
                            key.frame = key.frame.saturating_add(1);
                        }
                        if let Some(to_frame) = key.tween.to_frame() {
                            if to_frame >= frame {
                                key.tween = key.tween.with_to_frame(to_frame.saturating_add(1));
                            }
                        }
                    }
                    camera.keys.retain(|key| key.frame < grown);
                    camera.keys.sort_by_key(|key| key.frame);
                }
                camera.frame_count = Some(grown).filter(|count| *count < old_count);
                self.history.snapshot_with_session(&before, &self.session);
                self.state.mark_dirty();
                self.session.current_frame = frame;
                self.session.pending_timeline_frame = None;
                self.session.status = format!("the camera runs through frame {grown} now");
                return;
            }
        }
        let Some(new_count) = (if frame >= old_count {
            frame.checked_add(1)
        } else {
            old_count.checked_add(1)
        }) else {
            self.session.status = "timeline is already at its maximum length".to_string();
            return;
        };

        let before = self.state.project.clone();
        // Grown past the scene's end, the camera runs with the scene again.
        self.camera_mut().frame_count = None;
        if frame < old_count {
            for key in &mut self.camera_mut().keys {
                if key.frame >= frame {
                    key.frame = key.frame.saturating_add(1);
                }
                if let Some(to_frame) = key.tween.to_frame() {
                    if to_frame >= frame {
                        key.tween = key.tween.with_to_frame(to_frame.saturating_add(1));
                    }
                }
            }
            self.camera_mut().keys.sort_by_key(|key| key.frame);
        }
        if let Some(entry) = self
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q| q.q0rg_id == entry_id)
        {
            entry.frame_count = new_count;
        }
        self.history.snapshot_with_session(&before, &self.session);
        self.state.mark_dirty();
        self.session.current_frame = frame.min(new_count.saturating_sub(1));
        self.session.pending_timeline_frame = None;
        self.session.timeline_selection = None;
        self.session.timeline_layer_selection = None;
        self.session.selection = Selection::None;
        self.session.status = if frame < old_count {
            format!("inserted camera hold frame at {}", frame + 1)
        } else {
            format!("extended camera timeline through frame {}", frame + 1)
        };
    }

    fn insert_camera_keyframe_smart(&mut self) {
        let entry_id = self.session.current_q0rg_id;
        if !self.state.project.is_scene_root(entry_id) {
            self.session.camera_track_selected = false;
            return;
        }
        let current = self
            .session
            .pending_timeline_frame
            .take()
            .unwrap_or(self.session.current_frame);
        let has_exact = self.camera().has_keyframe(current);
        let target = if has_exact {
            current.saturating_add(1)
        } else {
            current
        };
        let Some(new_count) = target.checked_add(1) else {
            self.session.status = "timeline is already at its maximum length".to_string();
            return;
        };
        if self.camera().has_keyframe(target) {
            self.session.current_frame = target;
            self.session.status = format!("camera keyframe already exists at frame {}", target + 1);
            return;
        }

        // Past the camera's end, the new key starts from where it last was.
        let reach = self
            .state
            .project
            .camera_frame_count(entry_id)
            .saturating_sub(1);
        let state = self
            .state
            .project
            .camera_state_in(entry_id, target.min(reach));
        let before = self.state.project.clone();
        let old_count = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == entry_id)
            .map(|q| q.frame_count)
            .unwrap_or(0);
        self.camera_mut().insert_key(target, state);
        let camera = self.camera_mut();
        if camera.frame_count.is_some_and(|count| target >= count) {
            camera.frame_count = Some(new_count).filter(|count| *count < old_count);
        }
        if target >= old_count {
            if let Some(entry) = self
                .state
                .project
                .q0rgs
                .iter_mut()
                .find(|q| q.q0rg_id == entry_id)
            {
                entry.frame_count = new_count;
            }
        }
        self.history.snapshot_with_session(&before, &self.session);
        self.state.mark_dirty();
        self.session.current_frame = target;
        self.session.pending_timeline_frame = None;
        self.session.timeline_selection = None;
        self.session.camera_timeline_selection = Some(CameraTimelineSelection::single(target));
        self.session.timeline_layer_selection = None;
        self.session.selection = Selection::None;
        self.session.status = format!("inserted camera keyframe at frame {}", target + 1);
    }

    /// Shift+F5 on the camera: takes the selected frames out of the camera
    /// alone. Later keys move up, and the camera ends that much sooner; the
    /// scene and its layers keep their frames and go on without it.
    fn remove_camera_frames(&mut self) {
        let scene = self.session.current_q0rg_id;
        if !self.state.project.is_scene_root(scene) {
            return;
        }
        let length = self.state.project.camera_frame_count(scene);
        let selection = self
            .session
            .camera_timeline_selection
            .unwrap_or_else(|| CameraTimelineSelection::single(self.session.current_frame));
        let first = selection.first_frame();
        if first >= length {
            self.session.status = "the camera has already ended here".to_string();
            return;
        }
        let last = selection.last_frame().min(length - 1);
        let width = last - first + 1;
        let before = self.state.project.clone();
        let camera = self.camera_mut();
        camera
            .keys
            .retain(|key| !(first..=last).contains(&key.frame));
        for key in &mut camera.keys {
            if key.frame > last {
                key.frame -= width;
            }
            if let Some(to_frame) = key.tween.to_frame() {
                key.tween = if (first..=last).contains(&to_frame) {
                    Tween::None
                } else if to_frame > last {
                    key.tween.with_to_frame(to_frame - width)
                } else {
                    key.tween
                };
            }
        }
        camera.keys.sort_by_key(|key| key.frame);
        let left = length - width;
        camera.frame_count = Some(left);
        self.history.snapshot_with_session(&before, &self.session);
        self.state.mark_dirty();
        self.session.camera_timeline_selection = Some(CameraTimelineSelection::single(
            first.min(left.saturating_sub(1)),
        ));
        self.session.current_frame = first;
        self.session.pending_timeline_frame = None;
        self.session.status = if left == 0 {
            "removed the camera's frames; the scene shows without it".to_string()
        } else {
            format!(
                "removed {width} camera frame{}; the camera ends after frame {left}",
                if width == 1 { "" } else { "s" }
            )
        };
    }

    /// Ends the camera after `length` frames, so the scene goes on without
    /// it from there (keys past the end go), or with None lets it run to the
    /// end of its scene again.
    pub(crate) fn set_camera_length(&mut self, length: Option<u16>) {
        let scene = self.session.current_q0rg_id;
        if !self.state.project.is_scene_root(scene) {
            return;
        }
        let timeline = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == scene)
            .map_or(0, |q0rg| q0rg.frame_count);
        let length = length.filter(|length| *length < timeline);
        if self.camera().frame_count == length {
            return;
        }
        let before = self.state.project.clone();
        let camera = self.camera_mut();
        camera.frame_count = length;
        if let Some(length) = length {
            camera.keys.retain(|key| key.frame < length);
            for key in &mut camera.keys {
                if key
                    .tween
                    .to_frame()
                    .is_some_and(|to_frame| to_frame >= length)
                {
                    key.tween = Tween::None;
                }
            }
        }
        self.history.snapshot_with_session(&before, &self.session);
        self.state.mark_dirty();
        self.session.status = match length {
            Some(length) => format!("the camera ends after frame {length}"),
            None => "the camera runs to the end of the scene".to_string(),
        };
    }

    fn delete_camera_keyframe_at_current(&mut self) {
        let selection = self
            .session
            .camera_timeline_selection
            .unwrap_or_else(|| CameraTimelineSelection::single(self.session.current_frame));
        let first = selection.first_frame();
        let last = selection.last_frame();
        let removed_frames = self
            .camera()
            .keys
            .iter()
            .filter(|key| (first..=last).contains(&key.frame))
            .map(|key| key.frame)
            .collect::<std::collections::BTreeSet<_>>();
        if removed_frames.is_empty() {
            self.session.status = "no camera keyframes in selection".to_string();
            return;
        }
        let before = self.state.project.clone();
        self.camera_mut()
            .keys
            .retain(|key| !removed_frames.contains(&key.frame));
        for key in &mut self.camera_mut().keys {
            if key
                .tween
                .to_frame()
                .is_some_and(|frame| removed_frames.contains(&frame))
            {
                key.tween = Tween::None;
            }
        }
        self.history.snapshot_with_session(&before, &self.session);
        self.state.mark_dirty();
        self.session.status = if removed_frames.len() == 1 {
            format!("removed camera keyframe at frame {}", first + 1)
        } else {
            format!("removed {} camera keyframes", removed_frames.len())
        };
    }

    fn toggle_camera_tween(&mut self) {
        if self.session.pending_timeline_frame.is_some() {
            self.session.status = "create the future frame before camera tweening".to_string();
            return;
        }
        let frame = self.session.current_frame;
        let mut ordered = self
            .camera()
            .keys
            .iter()
            .map(|key| key.frame)
            .collect::<Vec<_>>();
        ordered.sort_unstable();
        let Some(source_frame) = ordered
            .iter()
            .copied()
            .filter(|candidate| *candidate <= frame)
            .max()
        else {
            self.session.status = "camera tween needs a keyframe before this frame".to_string();
            return;
        };
        let Some(target_frame) = ordered
            .iter()
            .copied()
            .find(|candidate| *candidate > source_frame)
        else {
            self.session.status = "camera tween needs a later camera keyframe".to_string();
            return;
        };
        let before = self.state.project.clone();
        let Some(source) = self
            .camera_mut()
            .keys
            .iter_mut()
            .find(|key| key.frame == source_frame)
        else {
            return;
        };
        let removing = source.tween.to_frame() == Some(target_frame);
        source.tween = if removing {
            Tween::None
        } else {
            Tween::Linear {
                to_frame: target_frame,
            }
        };
        self.history.snapshot_with_session(&before, &self.session);
        self.state.mark_dirty();
        self.session.status = if removing {
            "removed camera tween".to_string()
        } else {
            format!(
                "created camera tween from frame {} to {}",
                source_frame + 1,
                target_frame + 1
            )
        };
    }

    /// f5 / insert frame. add one hold frame after the selected cells on each
    /// selected layer; unselected rows keep their positions and lengths.
    fn insert_frame_smart(&mut self) {
        let q0rg_id = self.session.current_q0rg_id;
        let fallback_layer_id = self.session.current_layer_id;
        let has_explicit_multi_selection = self
            .session
            .timeline_cell_selection
            .as_ref()
            .is_some_and(|(selected_q0rg, cells)| *selected_q0rg == q0rg_id && !cells.is_empty())
            || self.session.timeline_selection.is_some_and(|selection| {
                selection.anchor_layer_id != selection.focus_layer_id
                    || selection.anchor_frame != selection.focus_frame
            });

        if !has_explicit_multi_selection && self.session.pending_timeline_frame.is_some() {
            let target = self
                .session
                .pending_timeline_frame
                .take()
                .unwrap_or_default();
            if self
                .state
                .project
                .layer_is_folder(q0rg_id, fallback_layer_id)
            {
                self.session.status = "folders cannot contain frames".to_string();
                return;
            }
            if self.layer_refuses_timeline_edits(q0rg_id, fallback_layer_id) {
                self.session.status = ROOM_READ_ONLY.to_string();
                return;
            }
            let before = self.state.project.clone();
            let Some(new_count) = crate::timeline_edit::extend_layer_through_frame(
                &mut self.state.project,
                q0rg_id,
                fallback_layer_id,
                target,
                false,
            ) else {
                self.session.status = "timeline is already at its maximum length".to_string();
                return;
            };
            if self.state.project != before {
                self.history.snapshot_with_session(&before, &self.session);
                self.state.mark_dirty();
                self.textures.invalidate();
            }
            self.session.current_layer_id = fallback_layer_id;
            self.session.current_frame = target;
            self.session.timeline_selection =
                Some(TimelineSelection::single(fallback_layer_id, target));
            self.session.timeline_cell_selection = None;
            self.session.selection = Selection::None;
            self.session.status = format!(
                "extended selected layer through frame {} of {new_count}",
                target + 1
            );
            return;
        }

        let mut selected_cells = self
            .session
            .timeline_cell_selection
            .as_ref()
            .filter(|(selected_q0rg, cells)| *selected_q0rg == q0rg_id && !cells.is_empty())
            .map(|(_, cells)| cells.clone())
            .unwrap_or_default();
        if selected_cells.is_empty() {
            if let Some(selection) = self.session.timeline_selection {
                selected_cells = crate::timeline_edit::selected_frame_cells_including_virtual(
                    &self.state.project,
                    q0rg_id,
                    selection,
                )
                .unwrap_or_default();
            }
        }
        if selected_cells.is_empty() {
            selected_cells.push((fallback_layer_id, self.session.current_frame));
        }

        let Some(q0rg) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        else {
            self.session.status = "symbol is no longer available".to_string();
            return;
        };
        selected_cells.retain(|(layer_id, _)| {
            q0rg.layers.iter().any(|layer| {
                layer.layer_id == *layer_id
                    && !self.state.project.layer_is_folder(q0rg_id, *layer_id)
            })
        });
        selected_cells.sort_unstable();
        selected_cells.dedup();
        if selected_cells.is_empty() {
            self.session.status = "select existing frame cells before inserting a hold".to_string();
            return;
        }
        let selected_layers = selected_cells
            .iter()
            .map(|(layer_id, _)| *layer_id)
            .collect::<std::collections::BTreeSet<_>>();
        if selected_layers
            .iter()
            .any(|layer_id| self.layer_refuses_timeline_edits(q0rg_id, *layer_id))
        {
            self.session.status = ROOM_READ_ONLY.to_string();
            return;
        }

        let before = self.state.project.clone();
        match crate::timeline_edit::insert_hold_frames_after_selected_cells(
            &mut self.state.project,
            q0rg_id,
            &selected_cells,
        ) {
            Some((new_count, inserted_cells)) if !inserted_cells.is_empty() => {
                self.history.snapshot_with_session(&before, &self.session);
                self.state.mark_dirty();
                self.session.pending_timeline_frame = None;
                let active_inserted = inserted_cells
                    .iter()
                    .find(|(layer_id, _)| *layer_id == fallback_layer_id)
                    .copied()
                    .unwrap_or(inserted_cells[0]);
                self.session.current_layer_id = active_inserted.0;
                self.session.current_frame = active_inserted.1;
                if inserted_cells.len() == 1 {
                    self.session.timeline_selection = Some(TimelineSelection::single(
                        active_inserted.0,
                        active_inserted.1,
                    ));
                    self.session.timeline_cell_selection = None;
                } else {
                    self.session.timeline_selection = None;
                    self.session.timeline_cell_selection = Some((q0rg_id, inserted_cells.clone()));
                }
                self.session.selection = Selection::None;
                self.textures.invalidate();
                self.session.status = format!(
                    "inserted hold frames for selected cells on {} layer(s); timeline has {new_count} frames",
                    inserted_cells.len()
                );
            }
            Some(_) => {
                self.session.status = "no existing frame cells selected".to_string();
            }
            None => {
                self.session.status = "could not insert the selected hold frames".to_string();
            }
        }
    }
    pub(crate) fn audio_keyframe_clip_at(
        &mut self,
        clip_idx: usize,
        frame: u16,
        continue_audio: bool,
    ) -> bool {
        let Some(clip) = self.state.project.audio_clips.get(clip_idx).copied() else {
            return false;
        };
        if self.layer_refuses_timeline_edits(clip.q0rg_id, clip.layer_id) {
            return false;
        }
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        let changed = crate::audio::keyframe_audio_clip(
            &mut self.state.project,
            clip_idx,
            frame,
            continue_audio,
        );
        if changed {
            self.state.mark_dirty();
            self.session.status = if continue_audio {
                "audio split; source continues in the new clip"
            } else {
                "audio stopped at this frame"
            }
            .into();
            if self.session.playing {
                let _ = self.refresh_audio_playback();
            }
        }
        changed
    }

    pub(crate) fn remove_audio_clip(&mut self, clip_idx: usize) -> bool {
        let Some(clip) = self.state.project.audio_clips.get(clip_idx).copied() else {
            return false;
        };
        if self.layer_refuses_timeline_edits(clip.q0rg_id, clip.layer_id) {
            return false;
        }
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        self.state.project.audio_clips.remove(clip_idx);
        self.state.mark_dirty();
        self.session.status = "removed audio clip".to_string();
        if self.session.playing {
            let _ = self.refresh_audio_playback();
        }
        true
    }

    pub(crate) fn audio_keyframe_at(
        &mut self,
        q0rg_id: u16,
        layer_id: u16,
        frame: u16,
        continue_audio: bool,
    ) -> bool {
        let Some(reference) =
            crate::audio::audio_clip_at_frame(&self.state.project, q0rg_id, layer_id, frame)
        else {
            return false;
        };
        self.audio_keyframe_clip_at(reference.clip_idx, frame, continue_audio)
    }

    pub(crate) fn scrub_audio_at(&mut self, frame: u16) {
        if self.session.playing {
            self.session.last_tick = Instant::now();
            self.session.preview_audio_resync_needed = false;
            if let Err(error) = self.refresh_audio_playback() {
                self.session.status = error;
            }
            return;
        }
        if !crate::audio::has_audible_timeline_audio(
            &self.state.project,
            self.session.current_q0rg_id,
        ) {
            return;
        }
        if self.audio_playback.is_none() {
            match crate::audio::EditorAudioPlayback::new() {
                Ok(audio) => self.audio_playback = Some(audio),
                Err(error) => {
                    self.session.status = error;
                    return;
                }
            }
        }
        if let Some(audio) = self.audio_playback.as_mut() {
            if let Err(error) =
                audio.scrub(&self.state.project, self.session.current_q0rg_id, frame)
            {
                self.session.status = error;
            }
        }
    }

    pub(crate) fn refresh_audio_playback(&mut self) -> Result<(), String> {
        self.sync_audio_playback_with(self.session.playing, true)
    }

    fn sync_audio_playback_with(
        &mut self,
        playing: bool,
        wrap_timeline: bool,
    ) -> Result<(), String> {
        let has_audio = crate::audio::has_audible_timeline_audio(
            &self.state.project,
            self.session.current_q0rg_id,
        );
        if !has_audio {
            if let Some(audio) = self.audio_playback.as_mut() {
                audio.stop();
            }
            return Ok(());
        }
        if self.audio_playback.is_none() {
            self.audio_playback = Some(crate::audio::EditorAudioPlayback::new()?);
        }
        self.audio_playback
            .as_mut()
            .expect("editor audio initialized")
            .sync_with_wrap(
                &self.state.project,
                self.session.current_q0rg_id,
                self.session.current_frame,
                playing,
                wrap_timeline,
            )
    }

    pub(crate) fn stop_audio_playback(&mut self) {
        self.session.record_held_audio_active = false;
        if let Some(audio) = self.audio_playback.as_mut() {
            audio.stop();
        }
    }

    pub(crate) fn go_to_frame(&mut self, requested: u16) {
        let previous_frame = self.session.current_frame;
        self.session.pending_timeline_frame = None;
        let last_frame = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == self.session.current_q0rg_id)
            .map(|q| q.frame_count.saturating_sub(1))
            .unwrap_or(0);
        self.session.current_frame = requested.min(last_frame);
        self.session.status = format!("frame {}", self.session.current_frame + 1);
        if self.session.current_frame != previous_frame {
            self.scrub_audio_at(self.session.current_frame);
        }
    }

    /// F6 / Insert Keyframe with Flash-like playhead semantics.
    ///
    /// On a held frame, bake the visible state at the current playhead and
    /// stay there. On an existing keyframe, create the next keyframe to the
    /// right and move the playhead onto it.
    /// F6 while objects are held mid-drag: key every layer the drag touches and
    /// carry the drag over to the new poses, so motion can be recorded without
    /// letting go. As with F6, a held frame becomes a keyframe in place and a
    /// keyframe gets a new one on the next frame. `undo_step` leaves out the
    /// undo step, for recorded keys after the first of a hold.
    pub(crate) fn key_held_objects(&mut self, undo_step: bool) {
        let q0rg_id = self.session.current_q0rg_id;
        let layers = held_object_layers(&self.session.tool_state, q0rg_id);
        if layers
            .iter()
            .any(|layer_id| self.state.project.layer_is_locked(q0rg_id, *layer_id))
        {
            self.session.status = "unlock the layer before keying it".to_string();
            return;
        }
        let current = self.session.current_frame;
        let keyed_here = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .is_some_and(|q0rg| {
                q0rg.layers
                    .iter()
                    .filter(|layer| layers.contains(&layer.layer_id))
                    .all(|layer| layer.has_keyframe(current))
            });
        let target = if keyed_here {
            current.saturating_add(1)
        } else {
            current
        };
        let cells: Vec<(u16, u16)> = layers.iter().map(|layer_id| (*layer_id, target)).collect();
        let raw = crate::tools::held_raw_placements(
            &self.state.project,
            &self.session.tool_state,
            q0rg_id,
        );
        // Only clone the full project when recording an undo step (first frame
        // of a hold or manual F6). Subsequent frames during live `record_held`
        // clone only the 1–2 touched layers so recording stays smooth at full
        // frame rate even on large projects with audio/video assets.
        let before_project = undo_step.then(|| self.state.project.clone());
        let old_assets_len = self.state.project.assets.len();
        let old_frame_count = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .map(|q0rg| q0rg.frame_count);
        let before_layers: std::collections::BTreeMap<u16, Layer> = if before_project.is_none() {
            self.state
                .project
                .q0rgs
                .iter()
                .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                .map(|q0rg| {
                    q0rg.layers
                        .iter()
                        .filter(|layer| layers.contains(&layer.layer_id))
                        .map(|layer| (layer.layer_id, layer.clone()))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            std::collections::BTreeMap::new()
        };
        // Keying past the end carries every layer that ended there on to the
        // new frame, as F6 does, so the rest of the scene does not drop out
        // behind the held objects.
        for layer_id in &layers {
            crate::timeline_edit::extend_layer_through_frame(
                &mut self.state.project,
                q0rg_id,
                *layer_id,
                target,
                true,
            );
        }
        match crate::timeline_edit::materialize_keyframes_at_cells(
            &mut self.state.project,
            q0rg_id,
            &cells,
        ) {
            Some(created) if created > 0 => {
                if let Some(before) = before_project.as_ref() {
                    self.history.snapshot_with_session(before, &self.session);
                }
                let added_assets = self.state.project.assets.len() != old_assets_len;
                if added_assets || !raw.is_empty() {
                    self.state.mark_dirty();
                } else {
                    self.state.mark_render_dirty();
                }
                if added_assets {
                    self.textures.invalidate_assets(
                        self.state.project.assets[old_assets_len..]
                            .iter()
                            .map(Asset::id),
                    );
                }
                let frames = cells.into_iter().collect();
                let before_q0rg = before_project
                    .as_ref()
                    .and_then(|before| before.q0rgs.iter().find(|q0rg| q0rg.q0rg_id == q0rg_id));
                let lookup_before = |layer_id: u16| -> Option<&Layer> {
                    if let Some(q0rg) = before_q0rg {
                        q0rg.layers.iter().find(|layer| layer.layer_id == layer_id)
                    } else {
                        before_layers.get(&layer_id)
                    }
                };
                remap_selection_after_keyframes_with(
                    lookup_before,
                    &self.state.project,
                    &mut self.session.selection,
                    &mut self.session.transform_pivot,
                    q0rg_id,
                    &frames,
                );
                remap_tool_state_after_keyframes_with(
                    lookup_before,
                    &self.state.project,
                    &mut self.session.tool_state,
                    q0rg_id,
                    &frames,
                );
                // Raw graphics move through a live offset that the end of the
                // drag bakes into their shapes. The new key's copy shares the
                // shapes and carries the drag on; the pose being left behind
                // gets its own shapes with the offset baked in now.
                for held in raw {
                    crate::tools::freeze_raw_pose(self, q0rg_id, held);
                }
                self.session.current_frame = target;
                self.session.pending_timeline_frame = None;
                // The render revision refreshes the timeline. Frozen artwork
                // above gets new asset ids, so existing meshes stay valid.
                self.session.status = format!("keyed frame {}", u32::from(target) + 1);
            }
            _ => {
                if let Some(before) = before_project {
                    self.state.project = before;
                } else {
                    self.state.project.assets.truncate(old_assets_len);
                    if let Some(q0rg) = self
                        .state
                        .project
                        .q0rgs
                        .iter_mut()
                        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                    {
                        if let Some(count) = old_frame_count {
                            q0rg.frame_count = count;
                        }
                        for (layer_id, saved) in before_layers {
                            if let Some(layer) =
                                q0rg.layers.iter_mut().find(|l| l.layer_id == layer_id)
                            {
                                *layer = saved;
                            }
                        }
                    }
                }
                self.session.status = "could not key the held objects here".to_string();
            }
        }
    }

    /// While recording is on, objects held mid-drag get a keyframe at every
    /// frame tick of the project's frame rate, with live timeline audio preview
    /// synced to the recording run. A whole hold undoes as one step.
    fn record_held_objects(&mut self, ctx: &Context) {
        let frame_edit_held = crate::frame_edit::is_transforming(self);
        if !self.session.record_held
            || (!frame_edit_held
                && held_object_layers(&self.session.tool_state, self.session.current_q0rg_id)
                    .is_empty())
        {
            if self.session.record_held_audio_active {
                self.session.record_held_audio_active = false;
                if !self.session.playing {
                    self.stop_audio_playback();
                }
            }
            self.session.last_held_key = None;
            self.session.held_run_keyed = false;
            return;
        }
        if !self.session.record_held_audio_active {
            self.session.record_held_audio_active = true;
            if let Err(error) = self.sync_audio_playback_with(true, false) {
                self.session.status = format!("record audio warning: {error}");
            }
        } else if let Some(audio) = self.audio_playback.as_mut() {
            audio.pump(&self.state.project, self.session.current_q0rg_id);
        }
        let now = ctx.input(|input| input.time);
        let interval = 1.0 / f64::from(self.state.project.meta.fps.max(1));
        match self.session.last_held_key {
            None => self.session.last_held_key = Some(now),
            Some(last) if now - last >= interval => {
                if frame_edit_held {
                    crate::frame_edit::key_held_gesture(self, !self.session.held_run_keyed);
                } else {
                    self.key_held_objects(!self.session.held_run_keyed);
                }
                self.session.held_run_keyed = true;
                // Keep the cadence when a frame runs late, without bursting
                // to catch up after a long stall.
                self.session.last_held_key = Some((last + interval).max(now - interval));
            }
            Some(_) => {}
        }
        let next = self.session.last_held_key.unwrap_or(now) + interval;
        ctx.request_repaint_after(Duration::from_secs_f64((next - now).max(0.0)));
    }

    fn insert_keyframe_smart(&mut self) {
        let q0rg_id = self.session.current_q0rg_id;
        let selected_cells = self
            .session
            .timeline_cell_selection
            .as_ref()
            .filter(|(selected_q0rg, cells)| *selected_q0rg == q0rg_id && !cells.is_empty())
            .map(|(_, cells)| cells.clone())
            .or_else(|| {
                self.session.timeline_selection.and_then(|selection| {
                    (selection.anchor_layer_id != selection.focus_layer_id
                        || selection.anchor_frame != selection.focus_frame)
                        .then(|| {
                            crate::timeline_edit::selected_frame_cells_including_virtual(
                                &self.state.project,
                                q0rg_id,
                                selection,
                            )
                            .unwrap_or_default()
                        })
                })
            });
        if let Some(mut cells) = selected_cells {
            cells.sort_unstable();
            cells.dedup();
            if cells.is_empty() {
                self.session.status =
                    "select timeline cells before inserting keyframes".to_string();
                return;
            }
            let selected_layers = cells
                .iter()
                .map(|(layer_id, _)| *layer_id)
                .collect::<std::collections::BTreeSet<_>>();
            if selected_layers
                .iter()
                .any(|layer_id| self.layer_refuses_timeline_edits(q0rg_id, *layer_id))
            {
                self.session.status = ROOM_READ_ONLY.to_string();
                return;
            }

            let before = self.state.project.clone();
            match crate::timeline_edit::materialize_keyframes_at_cells(
                &mut self.state.project,
                q0rg_id,
                &cells,
            ) {
                Some(created) if created > 0 => {
                    self.history.snapshot_with_session(&before, &self.session);
                    self.state.mark_dirty();
                    self.textures.invalidate_assets(
                        self.state.project.assets[before.assets.len()..]
                            .iter()
                            .map(Asset::id),
                    );
                    let previous_frame = self.session.current_frame;
                    let focused_cell = self
                        .session
                        .timeline_selection
                        .map(|selection| (selection.focus_layer_id, selection.focus_frame))
                        .filter(|cell| cells.contains(cell))
                        .or_else(|| {
                            self.session
                                .pending_timeline_frame
                                .map(|frame| (self.session.current_layer_id, frame))
                                .filter(|cell| cells.contains(cell))
                        })
                        .or_else(|| {
                            cells
                                .iter()
                                .rev()
                                .find(|(layer_id, _)| *layer_id == self.session.current_layer_id)
                                .copied()
                        })
                        .or_else(|| cells.last().copied());
                    let mut selection_frames = std::collections::BTreeMap::new();
                    for (selected_layer, selected_frame) in &cells {
                        selection_frames
                            .entry(*selected_layer)
                            .and_modify(|nearest: &mut u16| {
                                if selected_frame.abs_diff(previous_frame)
                                    < nearest.abs_diff(previous_frame)
                                {
                                    *nearest = *selected_frame;
                                }
                            })
                            .or_insert(*selected_frame);
                    }
                    if let Some((focused_layer, focused_frame)) = focused_cell {
                        selection_frames.insert(focused_layer, focused_frame);
                    }
                    remap_selection_after_keyframes(
                        &before,
                        &self.state.project,
                        &mut self.session.selection,
                        &mut self.session.transform_pivot,
                        q0rg_id,
                        &selection_frames,
                    );
                    if let Some((layer_id, frame)) = focused_cell {
                        self.session.current_layer_id = layer_id;
                        self.session.current_frame = frame;
                    }
                    self.session.pending_timeline_frame = None;
                    self.session.status = format!("inserted {created} selected keyframe(s)");
                }
                Some(_) => {
                    self.session.status =
                        "selected timeline cells are already keyframes".to_string();
                }
                None => {
                    self.session.status = "could not insert selected keyframes".to_string();
                }
            }
            return;
        }

        if let Some(target) = self.session.pending_timeline_frame.take() {
            let inserted = self.insert_keyframe_at(target);
            let target_exists = self
                .state
                .project
                .q0rgs
                .iter()
                .find(|q0rg| q0rg.q0rg_id == self.session.current_q0rg_id)
                .map(|q0rg| target < q0rg.frame_count)
                .unwrap_or(false);
            if inserted > 0 || target_exists {
                self.session.current_frame = target;
            }
            return;
        }
        let current = self.session.current_frame;
        let has_exact_key = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == self.session.current_q0rg_id)
            .and_then(|q| {
                q.layers
                    .iter()
                    .find(|layer| layer.layer_id == self.session.current_layer_id)
            })
            .map(|layer| {
                layer.has_keyframe(current)
                    || (q0s_format::raster::active_placement_states_at(layer, current).is_empty()
                        && self.state.project.audio_clips.iter().any(|clip| {
                            clip.q0rg_id == self.session.current_q0rg_id
                                && clip.layer_id == self.session.current_layer_id
                                && clip.start_frame == current
                        }))
            })
            .unwrap_or(false);
        let target = if has_exact_key {
            current.saturating_add(1)
        } else {
            current
        };
        let inserted = self.insert_keyframe_at(target);
        let target_exists = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == self.session.current_q0rg_id)
            .map(|q| target < q.frame_count)
            .unwrap_or(false);
        if has_exact_key && (inserted > 0 || target_exists) {
            self.session.current_frame = target;
        }
        if inserted > 0 {
            crate::lights::retarget_drag_after_keyframe(self);
        }
    }

    /// F7 / Insert Blank Keyframe. On an existing keyframe, create the next
    /// blank key to the right; on a held frame, blank the current playhead.
    fn insert_blank_keyframe_smart(&mut self) {
        if let Some(target) = self.session.pending_timeline_frame.take() {
            let inserted = self.insert_blank_keyframe_at(target);
            let target_exists = self
                .state
                .project
                .q0rgs
                .iter()
                .find(|q0rg| q0rg.q0rg_id == self.session.current_q0rg_id)
                .map(|q0rg| target < q0rg.frame_count)
                .unwrap_or(false);
            if inserted || target_exists {
                self.session.current_frame = target;
            }
            return;
        }
        let current = self.session.current_frame;
        let has_exact_key = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == self.session.current_q0rg_id)
            .and_then(|q| {
                q.layers
                    .iter()
                    .find(|layer| layer.layer_id == self.session.current_layer_id)
            })
            .map(|layer| {
                layer.has_keyframe(current)
                    || (q0s_format::raster::active_placement_states_at(layer, current).is_empty()
                        && self.state.project.audio_clips.iter().any(|clip| {
                            clip.q0rg_id == self.session.current_q0rg_id
                                && clip.layer_id == self.session.current_layer_id
                                && clip.start_frame == current
                        }))
            })
            .unwrap_or(false);
        let target = if has_exact_key {
            current.saturating_add(1)
        } else {
            current
        };
        let inserted = self.insert_blank_keyframe_at(target);
        let target_exists = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == self.session.current_q0rg_id)
            .map(|q| target < q.frame_count)
            .unwrap_or(false);
        if has_exact_key && (inserted || target_exists) {
            self.session.current_frame = target;
        }
    }

    fn insert_blank_keyframe_at(&mut self, frame: u16) -> bool {
        let q0rg_id = self.session.current_q0rg_id;
        let layer_id = self.session.current_layer_id;
        if self.layer_refuses_timeline_edits(q0rg_id, layer_id) {
            self.session.status = ROOM_READ_ONLY.to_string();
            return false;
        }
        let has_visual_at_frame = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == q0rg_id)
            .and_then(|q| q.layers.iter().find(|layer| layer.layer_id == layer_id))
            .is_some_and(|layer| {
                !q0s_format::raster::active_placement_states_at(layer, frame).is_empty()
            });
        if !has_visual_at_frame
            && crate::audio::audio_clip_at_frame(&self.state.project, q0rg_id, layer_id, frame)
                .is_some()
        {
            return self.audio_keyframe_at(q0rg_id, layer_id, frame, false);
        }
        let has_keyframe = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == q0rg_id)
            .and_then(|q| q.layers.iter().find(|layer| layer.layer_id == layer_id))
            .map(|layer| layer.has_keyframe(frame));
        let Some(has_keyframe) = has_keyframe else {
            self.session.status = "blank keyframe: current layer not found".to_string();
            return false;
        };
        if has_keyframe {
            self.session.status = format!("keyframe already exists at frame {}", frame + 1);
            return false;
        }

        let before = self.state.project.clone();
        if crate::timeline_edit::extend_layer_through_frame(
            &mut self.state.project,
            q0rg_id,
            layer_id,
            frame,
            true,
        )
        .is_none()
        {
            self.session.status = "timeline is already at its maximum length".to_string();
            return false;
        }
        // A blank keyframe inside a shape tween ends the tween there; what is
        // drawn on it next carries on towards the original destination.
        if let Some(continuation) = crate::timeline_edit::split_shape_tweens_at_blank_keyframe(
            &mut self.state.project,
            q0rg_id,
            layer_id,
            frame,
        ) {
            self.shape_tween_continuation = Some(continuation);
        }
        let Some(layer) = self
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .and_then(|q0rg| {
                q0rg.layers
                    .iter_mut()
                    .find(|layer| layer.layer_id == layer_id)
            })
        else {
            return false;
        };
        layer.ensure_explicit_keyframe(frame);
        self.history.snapshot_with_session(&before, &self.session);
        self.state.mark_dirty();
        self.session.selection = Selection::None;
        self.session.status = format!("inserted blank keyframe at frame {}", frame + 1);
        true
    }

    /// Once an edit has settled, let new drawings join the shape tween of the
    /// keyframe they were drawn on. Part of that edit: no undo step of its own.
    pub(crate) fn continue_shape_tweens(&mut self) {
        let stamp = (self.active_project_tab_id(), self.state.revision());
        if self.shape_tweens_checked == Some(stamp) {
            return;
        }
        if crate::timeline_edit::continue_shape_tweens(
            &mut self.state.project,
            self.session.current_q0rg_id,
            self.session.current_layer_id,
            &mut self.shape_tween_continuation,
        ) {
            self.state.mark_dirty();
        }
        self.shape_tweens_checked = Some((stamp.0, self.state.revision()));
    }
    /// Capture every placement active on the current layer at `frame` as a
    /// real keyframe. Interpolated transforms are baked and the new entries
    /// stay next to their sources so z-order does not jump.
    fn insert_keyframe_at(&mut self, frame: u16) -> usize {
        let q0rg_id = self.session.current_q0rg_id;
        let layer_id = self.session.current_layer_id;
        let selection_before = self.session.selection.clone();
        if self.layer_refuses_timeline_edits(q0rg_id, layer_id) {
            self.session.status = ROOM_READ_ONLY.to_string();
            return 0;
        }
        let has_visual_at_frame = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == q0rg_id)
            .and_then(|q| q.layers.iter().find(|layer| layer.layer_id == layer_id))
            .is_some_and(|layer| {
                !q0s_format::raster::active_placement_states_at(layer, frame).is_empty()
            });
        if !has_visual_at_frame
            && crate::audio::audio_clip_at_frame(&self.state.project, q0rg_id, layer_id, frame)
                .is_some()
        {
            return usize::from(self.audio_keyframe_at(q0rg_id, layer_id, frame, true));
        }
        let active = match self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == q0rg_id)
            .and_then(|q| q.layers.iter().find(|l| l.layer_id == layer_id))
        {
            Some(layer) => crate::timeline_edit::keyframe_source_states_at(layer, frame),
            None => Vec::new(),
        };
        if active.is_empty() {
            let inserted = self.insert_blank_keyframe_at(frame);
            if inserted {
                self.session.selection = selection_before;
            }
            return usize::from(inserted);
        }

        let mut baked_shapes = crate::timeline_edit::BakedShapes::new(&self.state.project);
        let insertions: Vec<(usize, Placement)> = {
            let layer = self
                .state
                .project
                .q0rgs
                .iter()
                .find(|q| q.q0rg_id == q0rg_id)
                .and_then(|q| q.layers.iter().find(|l| l.layer_id == layer_id));
            let Some(layer) = layer else { return 0 };
            let shape_morph =
                q0s_format::shape_tween::project_layer_morph(&self.state.project, layer, frame);
            let mut insertions = Vec::new();
            for state in active {
                let Some(src) = layer.placements.get(state.index) else {
                    continue;
                };
                if src.frame == frame {
                    continue;
                }
                let copy = Placement {
                    pivot: src.pivot,
                    instance_id: src.instance_id,
                    frame,
                    target: src.target,
                    transform: state.transform,
                    tween: crate::timeline_edit::continued_motion_tween(src.tween, frame, None),
                    fx: state.fx,
                };
                insertions.extend(
                    baked_shapes
                        .keyframe_placements(shape_morph.as_ref(), state.index, src.tween, copy)
                        .into_iter()
                        .map(|placement| (state.index, placement)),
                );
            }
            insertions
        };
        if insertions.is_empty() {
            self.session.status = format!("keyframes already exist at frame {}", frame + 1);
            return 0;
        }

        let before = self.state.project.clone();
        if crate::timeline_edit::extend_layer_through_frame(
            &mut self.state.project,
            q0rg_id,
            layer_id,
            frame,
            true,
        )
        .is_none()
        {
            self.session.status = "timeline is already at its maximum length".to_string();
            return 0;
        }
        baked_shapes.commit(&mut self.state.project);
        if let Some(q0rg) = self
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q| q.q0rg_id == q0rg_id)
        {
            if let Some(layer) = q0rg.layers.iter_mut().find(|l| l.layer_id == layer_id) {
                for (idx, _) in &insertions {
                    if let Some(source) = layer.placements.get_mut(*idx) {
                        if source
                            .tween
                            .to_frame()
                            .is_some_and(|to_frame| source.frame < frame && frame <= to_frame)
                        {
                            source.tween = source.tween.with_to_frame(frame);
                        }
                    }
                }
                for (idx, placement) in insertions.iter().rev() {
                    let insert_at = idx.saturating_add(1).min(layer.placements.len());
                    layer.placements.insert(insert_at, placement.clone());
                }
            }
        }
        self.history.snapshot_with_session(&before, &self.session);
        let new_count = insertions.len();
        self.state.mark_dirty();
        remap_selection_after_keyframes(
            &before,
            &self.state.project,
            &mut self.session.selection,
            &mut self.session.transform_pivot,
            q0rg_id,
            &std::collections::BTreeMap::from([(layer_id, frame)]),
        );
        self.session.status = format!("inserted {new_count} keyframe(s) at frame {}", frame + 1);
        new_count
    }

    /// Demote selected keyframes back to ordinary held frames. This is distinct
    /// from Delete, which clears contents and intentionally leaves blank keys.
    fn clear_keyframe(&mut self) {
        if self.session.pending_timeline_frame.is_some() {
            self.session.status =
                "future frame is not created; press F5, F6, or F7 first".to_string();
            return;
        }
        let selection = self.session.timeline_selection.unwrap_or_else(|| {
            TimelineSelection::single(self.session.current_layer_id, self.session.current_frame)
        });
        if self.timeline_selection_touches_locked_layer(selection) {
            self.session.status = ROOM_READ_ONLY.to_string();
            return;
        }
        let before = self.state.project.clone();
        match crate::timeline_edit::remove_selected_keyframes(
            &mut self.state.project,
            self.session.current_q0rg_id,
            selection,
        ) {
            Some(removed) if removed > 0 => {
                self.history.snapshot_with_session(&before, &self.session);
                self.state.mark_dirty();
                self.session.selection = Selection::None;
                self.textures.invalidate();
                self.session.status = format!("cleared {removed} keyframe(s)");
            }
            Some(_) => {
                self.session.status =
                    "no removable keyframes selected; frame 1 must remain a keyframe".to_string();
            }
            None => {
                self.session.status = "clear keyframe: selection not found".to_string();
            }
        }
    }

    /// Remove the selected columns of time from the whole q0rg. Everything to
    /// the right shifts left, including blank keys and tween destinations.
    fn remove_frame(&mut self) {
        if self.current_q0rg_has_locked_artwork_layer() {
            self.session.status = ROOM_READ_ONLY.to_string();
            return;
        }
        if self.session.pending_timeline_frame.is_some() {
            self.session.status =
                "future frame is not created; press F5, F6, or F7 first".to_string();
            return;
        }
        let selection = self.session.timeline_selection.unwrap_or_else(|| {
            TimelineSelection::single(self.session.current_layer_id, self.session.current_frame)
        });
        let first_frame = selection.anchor_frame.min(selection.focus_frame);
        let anchor_layer = selection.anchor_layer_id;
        let before = self.state.project.clone();
        match crate::timeline_edit::remove_selected_frame_columns(
            &mut self.state.project,
            self.session.current_q0rg_id,
            selection,
        ) {
            Some(removed) if removed > 0 => {
                self.history.snapshot_with_session(&before, &self.session);
                let new_count = self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == self.session.current_q0rg_id)
                    .map(|q0rg| q0rg.frame_count)
                    .unwrap_or(1)
                    .max(1);
                self.session.current_layer_id = anchor_layer;
                self.session.current_frame = first_frame.min(new_count - 1);
                self.session.pending_timeline_frame = None;
                self.session.timeline_selection = Some(TimelineSelection::single(
                    anchor_layer,
                    self.session.current_frame,
                ));
                self.session.selection = Selection::None;
                self.state.mark_dirty();
                self.textures.invalidate();
                self.session.status = format!("removed {removed} frame(s), {new_count} total");
            }
            Some(_) => {
                self.session.status = "can't remove the only timeline frame".to_string();
            }
            None => {
                self.session.status = "remove frames: selection not found".to_string();
            }
        }
    }

    /// Create motion tweens from non-keyframe timeline cells. A valid cell must
    /// sit strictly between two non-empty keyframes on the same drawable layer.
    /// No destination keyframe is ever invented implicitly.
    fn create_tween(&mut self, kind: crate::easing::TweenKind) {
        if self.session.pending_timeline_frame.is_some() {
            self.session.tween_warning = Some(
                "This future frame does not exist yet. Create it with F5, F6, or F7 first."
                    .to_string(),
            );
            return;
        }

        let selection = self.session.timeline_selection.unwrap_or_else(|| {
            TimelineSelection::single(self.session.current_layer_id, self.session.current_frame)
        });
        if self.timeline_selection_touches_locked_layer(selection) {
            self.session.tween_warning =
                Some("You can only watch this layer in this room.".to_string());
            self.session.status = ROOM_READ_ONLY.to_string();
            return;
        }
        if self.timeline_selection_touches_audio(selection) {
            let message = "audio frames cannot contain tweens".to_string();
            self.session.tween_warning = Some(message.clone());
            self.session.status = message;
            return;
        }
        let q0rg_id = self.session.current_q0rg_id;
        let visible_layer_ids =
            crate::panels::timeline::visible_layer_ids(&self.state.project, q0rg_id);
        let before = self.state.project.clone();

        match crate::easing::create_tweens_of_kind(
            &mut self.state.project,
            q0rg_id,
            selection,
            &visible_layer_ids,
            kind,
        ) {
            Ok(targets) => {
                self.history.snapshot_with_session(&before, &self.session);
                self.state.mark_dirty();
                self.session.selection = Selection::None;
                self.session.status = if targets.len() == 1 {
                    format!("created {}", kind.label())
                } else {
                    format!("created {} {} tracks", targets.len(), kind.label())
                };
            }
            Err(error) => {
                self.session.tween_warning = Some(error.message().to_string());
                self.session.status = error.message().to_string();
            }
        }
    }

    fn render_project_tree_dialog(&mut self, ctx: &Context) {
        if !self.project_active
            || self.show_home
            || self.active_document_is_q0lang()
            || ctx.wants_keyboard_input()
        {
            return;
        }
        let mut open = self.show_project_tree;
        crate::dialog::Dialog::new("Project")
            .id(egui::Id::new("q0editor_project_tree_window"))
            .open(&mut open)
            .default_size([560.0, 600.0])
            .min_size([420.0, 360.0])
            .collapsible(false)
            .resizable(true)
            .fit_to_screen(ctx)
            .show(ctx, |ui| {
                panels::project_tree::render(self, ui);
            });
        self.show_project_tree = open;
    }

    fn render_credits_dialog(&mut self, ctx: &Context) {
        let mut open = self.session.show_credits;
        let screen = ctx.screen_rect();
        let initial_pos = egui::pos2(
            (screen.center().x - 380.0).max(16.0),
            (screen.center().y - 335.0).max(40.0),
        );
        crate::dialog::Dialog::new("Credits")
            .open(&mut open)
            .default_pos(initial_pos)
            .default_size([760.0, 590.0])
            .min_size([500.0, 440.0])
            .max_height((screen.height() - 90.0).max(360.0))
            .collapsible(false)
            .resizable(true)
            .fit_to_screen(ctx)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_source("q0editor_credits_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let look = crate::sweeper::mark_look(&self.sweeper.knock, Instant::now());
                        let mark = q0credits::show_with(
                            ui,
                            &q0credits::Palette {
                                accent: self.settings.theme.accent.to_color32(),
                                panel: self.settings.theme.panel.to_color32(),
                                window: self.settings.theme.window.to_color32(),
                                deep_bg: self.settings.theme.deep_bg.to_color32(),
                                text: self.settings.theme.text.to_color32(),
                                text_dim: self.settings.theme.text_dim.to_color32(),
                            },
                            self.session.credits_opened_at.elapsed().as_secs_f32(),
                            look,
                        );
                        if crate::sweeper::knock_on_mark(&mut self.sweeper.knock, ui, mark) {
                            let first_time = !self.settings.sweeper.unlocked;
                            self.settings.sweeper.unlocked = true;
                            self.settings.save();
                            self.sweeper.show(self.settings.sweeper.level);
                            if first_time {
                                self.session.status = "something woke up under Help...".to_string();
                            }
                        }
                    });
            });
        self.session.show_credits = open;
    }

    /// Settings: a page per subject, drawn by `settings_ui`.
    fn render_settings_dialog(&mut self, ctx: &Context) {
        crate::settings_ui::render(self, ctx);
    }

    fn render_shortcuts_dialog(&mut self, ctx: &Context) {
        if panels::shortcuts::render(self, ctx) {
            self.settings.save();
        }
    }

    fn save_to(&mut self, path: &std::path::Path) -> bool {
        if self.another_project_tab_uses_path(path) {
            self.session.status =
                "save failed: this q1s file is already open in another tab".to_string();
            return false;
        }
        let mut project_to_save = self.state.project.clone();
        self.rebase_project_dependencies_for_save(&mut project_to_save, path);
        let left_out = crate::graphics::unused(&project_to_save).len();
        match file_io::save_project(path, &project_to_save) {
            Ok(_) => {
                crate::platform::file_written(path);
                self.state.project = project_to_save;
                self.state.mark_dirty();
                self.state.dirty = false;
                self.state.file_path = Some(path.to_path_buf());
                self.settings.push_recent(path);
                self.plugins
                    .notify("saved", vec![q0ex::Value::str(path.display().to_string())]);
                let left_out = match left_out {
                    0 => String::new(),
                    1 => " (1 unused drawing left out)".to_string(),
                    n => format!(" ({n} unused drawings left out)"),
                };
                self.session.status = match self.settings.try_save() {
                    Ok(()) => format!("saved {}{left_out}", path.display()),
                    Err(error) => format!(
                        "saved {}{left_out}; recent list was not saved: {error}",
                        path.display()
                    ),
                };
                true
            }
            Err(err) => {
                self.session.status = format!("save failed: {err}");
                false
            }
        }
    }

    fn start_fla_import(
        &mut self,
        ctx: &Context,
        path: &std::path::Path,
        purpose: FlaImportPurpose,
    ) -> bool {
        if self.fla_import_job.is_some() {
            self.session.status = "another fla import is already running".to_string();
            return false;
        }
        if self.active_workspace_busy() {
            self.session.status =
                "finish or cancel the active import/export before opening an fla project"
                    .to_string();
            return false;
        }

        let worker_path = path.to_path_buf();
        let started_at = Instant::now();
        let (sender, receiver) = mpsc::channel();
        let thread_path = worker_path.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("q0editor-fla-import".to_string())
            .spawn(move || {
                let result = q0fla::import_path(&thread_path).map_err(|error| error.to_string());
                let _ = sender.send(result);
            })
        {
            self.session.status = format!("could not start fla import: {error}");
            return false;
        }

        self.fla_import_job = Some(FlaImportJob {
            path: worker_path,
            purpose,
            receiver,
            completed: None,
            started_at,
            font_dialog: None,
        });
        self.session.status = format!("importing {} in the background...", path.display());
        ctx.request_repaint_after(Duration::from_millis(50));
        true
    }

    fn poll_fla_import(&mut self, ctx: &Context) {
        let completion = self.fla_import_job.as_ref().and_then(|job| {
            if job.completed.is_some() {
                return None;
            }
            let result = match job.receiver.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    Err("fla import worker stopped before returning a result".to_string())
                }
            };
            Some((result, job.started_at.elapsed()))
        });
        if let Some((result, elapsed)) = completion {
            if let Some(job) = self.fla_import_job.as_mut() {
                job.completed = Some(result);
            }
            self.perf.record(crate::perf::PerfSpan::FlaImport, elapsed);
        }

        let ready = self
            .fla_import_job
            .as_ref()
            .is_some_and(|job| job.completed.is_some());
        if !ready || self.active_workspace_busy() {
            if ready {
                self.session.status =
                    "fla import finished; waiting for the active import or export to finish"
                        .to_string();
            }
            if self.fla_import_job.is_some() {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            return;
        }

        if let Some(job) = self.fla_import_job.as_mut() {
            if let Some(Ok(imported)) = &job.completed {
                let missing = imported.missing_fonts();
                if !missing.is_empty() {
                    if job.font_dialog.is_none() {
                        job.font_dialog =
                            Some(crate::font_replacement::FontReplacementDialog::new(missing));
                    }
                    return;
                }
            }
        }

        let job = self
            .fla_import_job
            .take()
            .expect("completed fla import must still have a job");
        let result = job
            .completed
            .expect("completed fla import must contain its result");
        match result {
            Ok(imported) => match job.purpose {
                FlaImportPurpose::Open => {
                    let summary = imported.report.summary();
                    let mut workspace = self.workspace_for_project(imported.project, None);
                    // Opening FLA/XFL creates an unsaved q1s project; it never
                    // writes a converted project beside the source implicitly.
                    workspace.state.mark_dirty();
                    if !self.activate_new_workspace(workspace) {
                        return;
                    }
                    // A mask layer locked in the FLA comes in with its mask
                    // preview on (the importer sets it), so it clips as it
                    // did there.
                    self.new_project_dialog = None;
                    self.session.status = format!(
                        "q0fla imported {} as an unsaved q1s project; {summary}",
                        job.path.display()
                    );
                }
                FlaImportPurpose::Convert => {
                    if let Some(destination) = file_io::pick_q0fla_save_path(&job.path) {
                        match file_io::save_project(&destination, &imported.project) {
                            Ok(()) => {
                                crate::platform::file_written(&destination);
                                self.session.status = format!(
                                    "q0fla converted {} -> {}; {}",
                                    job.path.display(),
                                    destination.display(),
                                    imported.report.summary()
                                );
                            }
                            Err(error) => {
                                self.session.status = format!("q0fla save failed: {error}");
                            }
                        }
                    }
                }
            },
            Err(error) => {
                self.session.status = format!("q0fla import failed: {error}");
            }
        }
    }

    fn render_fla_font_dialog(&mut self, ctx: &Context) -> bool {
        let Some(job) = self.fla_import_job.as_mut() else {
            return false;
        };
        let Some(dialog) = job.font_dialog.as_mut() else {
            return false;
        };
        match dialog.show(ctx, true) {
            Some(crate::font_replacement::DialogAction::Apply(choices)) => {
                if let Some(Ok(imported)) = job.completed.as_mut() {
                    match imported.replace_missing_fonts(&choices) {
                        Ok(()) => {
                            job.font_dialog = None;
                            ctx.request_repaint();
                        }
                        Err(error) => dialog.error = Some(error),
                    }
                }
            }
            Some(crate::font_replacement::DialogAction::Cancel) => {
                self.fla_import_job = None;
                self.session.status = "Import cancelled".to_string();
            }
            None => {}
        }
        true
    }

    fn open_from_path(&mut self, ctx: &Context, path: &std::path::Path) -> bool {
        if let Some(tab_id) = self.find_document_tab_by_path(path) {
            self.switch_to_document_tab(tab_id);
            self.session.status = format!("already open: {}", path.display());
            return true;
        }

        if file_io::is_q0lang_path(path) {
            match file_io::load_q0lang_document(path) {
                Ok(text) => {
                    let document = Q0langDocument {
                        path: path.to_path_buf(),
                        text,
                        dirty: false,
                        search: String::new(),
                        replace: String::new(),
                        show_find: false,
                        show_replace: false,
                    };
                    if !self.activate_q0lang_document(document) {
                        return false;
                    }
                    self.settings.push_recent(path);
                    self.session.status = match self.settings.try_save() {
                        Ok(()) => format!("opened {}", path.display()),
                        Err(error) => format!(
                            "opened {}; recent list was not saved: {error}",
                            path.display()
                        ),
                    };
                    return true;
                }
                Err(error) => {
                    self.session.status = format!("open failed: {error}");
                    return false;
                }
            }
        }

        if q0fla::is_import_path(path) {
            return self.start_fla_import(ctx, path, FlaImportPurpose::Open);
        }

        let is_project = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case(file_io::Q1S_EXTENSION));
        if !is_project {
            self.session.status = format!(
                "open failed: unsupported document type {} (expected .q1s, .q0l or .q0lang)",
                path.display()
            );
            return false;
        }

        match file_io::load_project(path) {
            Ok(project) => {
                let workspace = self.workspace_for_project(project, Some(path.to_path_buf()));
                if !self.activate_new_workspace(workspace) {
                    return false;
                }
                self.new_project_dialog = None;
                self.settings.push_recent(path);
                self.session.status = match self.settings.try_save() {
                    Ok(()) => format!("opened {}", path.display()),
                    Err(error) => format!(
                        "opened {}; recent list was not saved: {error}",
                        path.display()
                    ),
                };
                true
            }
            Err(err) => {
                self.session.status = format!("open failed: {err}");
                false
            }
        }
    }

    fn handle_dropped_files(&mut self, ctx: &Context) {
        let dropped = ctx.input(|input| input.raw.dropped_files.clone());
        let Some(file) = dropped.first() else { return };
        let Some(path) = file.path.as_ref() else {
            self.session.status =
                "drop a .q1s, .fla, .xfl, .q0l or .q0lang document from your file manager"
                    .to_string();
            return;
        };
        let is_project = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case(file_io::Q1S_EXTENSION));
        if q0ex::is_plugin_path(path) {
            self.queue(Action::InstallPluginFromPath(path.clone()));
        } else if is_project || q0fla::is_import_path(path) || file_io::is_q0lang_path(path) {
            self.queue(Action::OpenProjectFromPath(path.clone()));
        } else if self.show_home || !self.project_active {
            self.session.status = "open or create a project before importing media".to_string();
        } else if q0model::is_model_path(path) {
            self.queue(Action::ImportModelFromPath(path.clone()));
        } else if crate::bitmap_import::is_supported_bitmap_path(path)
            || file_io::is_supported_video_import_path(path)
            || crate::audio::is_supported_audio_path(path)
        {
            self.queue(Action::ImportMediaFromPath(path.clone()));
        } else {
            self.session.status = format!(
                "unsupported dropped file: {} (expected .q1s, .fla, .xfl, .q0l, .q0lang, png, jpg, webp, bmp, gif, apng, webm, mp4, mov, mkv, avi, wav, mp3, ogg, flac, m4a, opus or q0v)",
                path.display()
            );
        }
    }

    fn save_current_project(&mut self) -> bool {
        if let Some(path) = self.state.file_path.clone() {
            return self.save_to(&path);
        }

        let suggested = PathBuf::from(unsaved_project_file_name(&self.state.project.meta.name));
        let Some(path) = file_io::pick_save_path(Some(&suggested)) else {
            return false;
        };
        self.save_to(&path)
    }

    fn save_q0lang_to(&mut self, path: &std::path::Path) -> bool {
        if !file_io::is_q0lang_path(path) {
            self.session.status = "save failed: q0lang source must use .q0l or .q0lang".to_string();
            return false;
        }
        if self.another_document_tab_uses_path(path) {
            self.session.status =
                "save failed: this file is already open in another tab".to_string();
            return false;
        }
        let Some(text) = self
            .active_q0lang_document()
            .map(|document| document.text.clone())
        else {
            return false;
        };
        match file_io::save_q0lang_document(path, &text) {
            Ok(()) => {
                crate::platform::file_written(path);
                if let Some(document) = self.active_q0lang_document_mut() {
                    document.path = path.to_path_buf();
                    document.dirty = false;
                }
                self.settings.push_recent(path);
                self.session.status = match self.settings.try_save() {
                    Ok(()) => format!("saved {}", path.display()),
                    Err(error) => format!(
                        "saved {}; recent list was not saved: {error}",
                        path.display()
                    ),
                };
                true
            }
            Err(error) => {
                self.session.status = format!("save failed: {error}");
                false
            }
        }
    }

    fn save_current_q0lang(&mut self) -> bool {
        let Some(path) = self
            .active_q0lang_document()
            .map(|document| document.path.clone())
        else {
            return false;
        };
        self.save_q0lang_to(&path)
    }

    fn save_current_document(&mut self) -> bool {
        if self.active_document_is_plugin_studio() {
            crate::plugins::studio::save_from_tab(self)
        } else if self.active_document_is_q0lang() {
            self.save_current_q0lang()
        } else if self.project_active {
            self.save_current_project()
        } else {
            false
        }
    }

    fn render_new_project_dialog(&mut self, ctx: &Context) {
        let Some(mut draft) = self.new_project_dialog.clone() else {
            return;
        };
        let colors = crate::new_project::Colors {
            accent: self.settings.theme.accent.to_color32(),
            dim: self.settings.theme.text_dim.to_color32(),
        };
        match crate::new_project::show(ctx, &mut draft, &colors) {
            crate::new_project::Outcome::Create => {
                self.new_project_dialog = None;
                self.queue(Action::CreateProject(draft));
            }
            crate::new_project::Outcome::Cancel => self.new_project_dialog = None,
            crate::new_project::Outcome::Keep => self.new_project_dialog = Some(draft),
        }
    }

    fn render_unsaved_changes_dialog(&mut self, ctx: &Context) {
        let Some(action) = self.unsaved_action.as_ref() else {
            return;
        };

        let destination = match action {
            Action::CloseDocumentTab(_) => "close this document tab",
            Action::Exit => "close q0editor",
            _ => "continue",
        };

        use crate::dialog::{Confirm, Kind, Tone};
        let answer = Confirm::new(
            "Unsaved changes",
            Tone::Warning,
            format!("Save your changes before you {destination}?"),
        )
        .detail("Discard loses everything since the last save.")
        .action("Save", Kind::Primary)
        .default_action()
        .cancel("Cancel")
        .action("Discard", Kind::Secondary)
        .show(ctx);
        let save = answer == Some(0);
        let cancel = answer == Some(1);
        let discard = answer == Some(2);

        if save {
            if self.save_current_document() {
                if let Some(action) = self.unsaved_action.take() {
                    self.handle(ctx, action);
                }
            }
        } else if discard {
            if let Some(action) = self.unsaved_action.take() {
                match action {
                    Action::CloseDocumentTab(_) | Action::Exit => {
                        if self.project_active {
                            self.state.dirty = false;
                        } else if self.active_document_is_plugin_studio() {
                            // The studio keeps its plugin outside the tab, so
                            // dropping the tab alone left it unsaved and the
                            // question came straight back.
                            self.plugins.studio.discard();
                        } else if let Some(document) = self.active_q0lang_document_mut() {
                            document.dirty = false;
                        }
                        self.handle(ctx, action);
                    }
                    _ => {}
                }
            }
        } else if cancel {
            self.unsaved_action = None;
        }
    }

    fn duplicate_symbol_instance(&mut self, q0rg_id: u16, layer_id: u16, placement_idx: usize) {
        if !self.project_active || self.show_home || self.active_document_is_q0lang() {
            return;
        }
        if self.state.project.layer_is_locked(q0rg_id, layer_id) {
            self.session.status = "layer is locked".to_string();
            return;
        }
        let frame = self.session.current_frame;
        let source_id = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == q0rg_id)
            .and_then(|q| q.layers.iter().find(|layer| layer.layer_id == layer_id))
            .and_then(|layer| {
                if !q0s_format::raster::active_placement_states_at(layer, frame)
                    .iter()
                    .any(|state| state.index == placement_idx)
                {
                    return None;
                }
                match layer.placements.get(placement_idx)?.target {
                    Target::Q0rg(id) => Some(id),
                    Target::Asset(_) => None,
                }
            });
        let Some(source_id) = source_id else {
            self.session.status = "select a symbol on this frame first".to_string();
            return;
        };
        let (mut candidate, copied_id) =
            match crate::library_transfer::duplicate_symbol(&self.state.project, source_id) {
                Ok(result) => result,
                Err(error) => {
                    self.session.status = error;
                    return;
                }
            };
        let Some(new_idx) = crate::tools::materialize_placement_keyframe_for_edit(
            &mut candidate,
            q0rg_id,
            layer_id,
            placement_idx,
            frame,
        ) else {
            self.session.status =
                "could not create a keyframe for the independent symbol".to_string();
            return;
        };
        let Some(placement) = candidate
            .q0rgs
            .iter_mut()
            .find(|q| q.q0rg_id == q0rg_id)
            .and_then(|q| q.layers.iter_mut().find(|layer| layer.layer_id == layer_id))
            .and_then(|layer| layer.placements.get_mut(new_idx))
        else {
            return;
        };
        placement.target = Target::Q0rg(copied_id);
        if let Err(error) = q0s_format::v2::validate(&candidate) {
            self.session.status = format!("could not duplicate symbol: {error}");
            return;
        }
        let name = candidate
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == copied_id)
            .map(|q| q.name.clone())
            .unwrap_or_default();
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        self.state.project = candidate;
        self.state.mark_dirty();
        self.textures.invalidate();
        self.session.selection = Selection::Placement {
            q0rg_id,
            layer_id,
            placement_idx: new_idx,
        };
        if let Some(tab_id) = self.active_project_tab_id() {
            let selection = LibrarySelection {
                tab_id,
                item: LibraryItem::Q0rg(copied_id),
            };
            self.library_selection = Some(selection);
            self.library_multi_selection = vec![selection];
            self.library_selection_anchor = Some(selection);
        }
        self.session.status = format!("independent symbol: {name}");
    }

    /// Copies the symbol shown by an instance as a new variant of its
    /// family, shows the copy there instead and opens it in place, ready to
    /// be broken, dented or wounded.
    fn make_variant(&mut self, q0rg_id: u16, layer_id: u16, placement_idx: usize) {
        self.duplicate_symbol_instance(q0rg_id, layer_id, placement_idx);
        let Selection::Placement {
            placement_idx: new_idx,
            ..
        } = self.session.selection
        else {
            return;
        };
        let Some(Target::Q0rg(copied_id)) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == q0rg_id)
            .and_then(|q| q.layers.iter().find(|layer| layer.layer_id == layer_id))
            .and_then(|layer| layer.placements.get(new_idx))
            .map(|placement| placement.target)
        else {
            return;
        };
        let Some(copied_name) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == copied_id)
            .map(|q| q.name.clone())
        else {
            return;
        };
        // The copy is named after what it was copied from, not "... copy".
        let source_name = copied_name
            .strip_suffix(" copy")
            .or_else(|| copied_name.rsplit_once(" copy #").map(|(name, _)| name))
            .unwrap_or(&copied_name)
            .to_string();
        let name = crate::variants::new_variant_name(&self.state.project, &source_name);
        if let Some(copied) = self
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q| q.q0rg_id == copied_id)
        {
            copied.name = name.clone();
        }
        self.state.mark_dirty();
        self.session.status = format!("variant {name}: draw on it, then step back out");
        self.queue(Action::EnterQ0rgInPlace {
            q0rg_id: copied_id,
            layer_id,
            placement_idx: new_idx,
        });
    }

    /// Shows the next or previous variant of its symbol in an instance.
    fn swap_variant(&mut self, q0rg_id: u16, layer_id: u16, placement_idx: usize, step: i8) {
        if self.state.project.layer_is_locked(q0rg_id, layer_id) {
            self.session.status = "layer is locked".to_string();
            return;
        }
        let frame = self.session.current_frame;
        let Some(Target::Q0rg(shown)) = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == q0rg_id)
            .and_then(|q| q.layers.iter().find(|layer| layer.layer_id == layer_id))
            .and_then(|layer| layer.placements.get(placement_idx))
            .map(|placement| placement.target)
        else {
            return;
        };
        let family = crate::variants::family(&self.state.project, shown);
        let Some(index) = family.iter().position(|id| *id == shown) else {
            return;
        };
        if family.len() < 2 {
            self.session.status = "this symbol has no variants yet".to_string();
            return;
        }
        let next =
            family[(index as isize + isize::from(step)).rem_euclid(family.len() as isize) as usize];
        let mut candidate = self.state.project.clone();
        let Some(new_idx) = crate::tools::materialize_placement_keyframe_for_edit(
            &mut candidate,
            q0rg_id,
            layer_id,
            placement_idx,
            frame,
        ) else {
            self.session.status = "could not key the swap on this frame".to_string();
            return;
        };
        let Some(placement) = candidate
            .q0rgs
            .iter_mut()
            .find(|q| q.q0rg_id == q0rg_id)
            .and_then(|q| q.layers.iter_mut().find(|layer| layer.layer_id == layer_id))
            .and_then(|layer| layer.placements.get_mut(new_idx))
        else {
            return;
        };
        placement.target = Target::Q0rg(next);
        if let Err(error) = q0s_format::v2::validate(&candidate) {
            self.session.status = format!("could not swap: {error}");
            return;
        }
        self.history
            .snapshot_with_session(&self.state.project, &self.session);
        self.state.project = candidate;
        self.state.mark_dirty();
        self.textures.invalidate();
        self.session.selection = Selection::Placement {
            q0rg_id,
            layer_id,
            placement_idx: new_idx,
        };
        let name = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == next)
            .map(|q| q.name.clone())
            .unwrap_or_default();
        self.session.status = format!("showing {name}");
    }

    fn collect_replaceable_symbol_targets(&self) -> Option<(u16, Vec<ReplaceQ0rgTarget>)> {
        if !self.project_active || self.show_home || self.active_document_is_q0lang() {
            return None;
        }
        let parent_q0rg_id = self.session.current_q0rg_id;
        let q0rg = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == parent_q0rg_id)?;
        let raw_entries: Vec<(u16, usize, u16)> = if self.session.onion.edit_frames {
            self.session
                .frame_edit_selection
                .iter()
                .filter(|r| r.reference.q0rg_id == parent_q0rg_id)
                .map(|r| (r.reference.layer_id, r.reference.placement_idx, r.frame))
                .collect()
        } else {
            let frame = self.session.current_frame;
            crate::selection_edit::selected_object_refs(
                &self.state.project,
                &self.session.selection,
            )
            .into_iter()
            .filter(|r| r.q0rg_id == parent_q0rg_id)
            .map(|r| (r.layer_id, r.placement_idx, frame))
            .collect()
        };
        let mut targets = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut active_keyframes = std::collections::BTreeMap::<(u16, u16), Option<u16>>::new();
        for (layer_id, placement_idx, frame) in raw_entries {
            if !seen.insert((layer_id, placement_idx, frame)) {
                continue;
            }
            if self.state.project.layer_is_locked(parent_q0rg_id, layer_id) {
                continue;
            }
            let Some(layer) = q0rg.layers.iter().find(|l| l.layer_id == layer_id) else {
                continue;
            };
            let Some(placement) = layer.placements.get(placement_idx) else {
                continue;
            };
            let Target::Q0rg(source_q0rg_id) = placement.target else {
                continue;
            };
            if crate::graphics::is_group_id(&self.state.project, source_q0rg_id) {
                continue;
            }
            let active_keyframe = *active_keyframes
                .entry((layer_id, frame))
                .or_insert_with(|| crate::render::layer_active_keyframe_at(layer, frame));
            if active_keyframe == Some(placement.frame) {
                targets.push(ReplaceQ0rgTarget {
                    layer_id,
                    placement_idx,
                    instance_id: placement.instance_id,
                    source_q0rg_id,
                    frame,
                });
            }
        }
        (!targets.is_empty()).then_some((parent_q0rg_id, targets))
    }

    pub(crate) fn replaceable_symbol_count_in_selection(&self) -> usize {
        self.collect_replaceable_symbol_targets()
            .map_or(0, |(_, targets)| targets.len())
    }

    pub(crate) fn open_replace_q0rg_dialog_for_selection(&mut self) {
        let Some((parent_q0rg_id, targets)) = self.collect_replaceable_symbol_targets() else {
            self.session.status = "select one or more unlocked symbols to replace".to_string();
            return;
        };
        self.open_replace_q0rg_dialog_with_targets(parent_q0rg_id, targets);
    }

    pub(crate) fn open_replace_q0rg_dialog(
        &mut self,
        parent_q0rg_id: u16,
        layer_id: u16,
        placement_idx: usize,
    ) {
        if !self.project_active || self.show_home || self.active_document_is_q0lang() {
            return;
        }
        if self.state.project.layer_is_locked(parent_q0rg_id, layer_id) {
            self.session.status = "layer is locked".to_string();
            return;
        }

        let frame = crate::frame_edit::frame_for(
            self,
            crate::state::PlacementRef {
                q0rg_id: parent_q0rg_id,
                layer_id,
                placement_idx,
            },
        );
        let selected = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == parent_q0rg_id)
            .and_then(|q0rg| q0rg.layers.iter().find(|layer| layer.layer_id == layer_id))
            .and_then(|layer| {
                let placement = layer.placements.get(placement_idx)?;
                let child_id = match placement.target {
                    Target::Q0rg(id) => id,
                    Target::Asset(_) => return None,
                };
                q0s_format::raster::active_placement_states_at(layer, frame)
                    .iter()
                    .any(|active| active.index == placement_idx)
                    .then_some((placement.instance_id, child_id))
            });
        let Some((instance_id, source_q0rg_id)) = selected else {
            self.session.status = "selected symbol is no longer on this frame".to_string();
            return;
        };
        self.open_replace_q0rg_dialog_with_targets(
            parent_q0rg_id,
            vec![ReplaceQ0rgTarget {
                layer_id,
                placement_idx,
                instance_id,
                source_q0rg_id,
                frame,
            }],
        );
    }

    fn open_replace_q0rg_dialog_with_targets(
        &mut self,
        parent_q0rg_id: u16,
        targets: Vec<ReplaceQ0rgTarget>,
    ) {
        let Some(first) = targets.first().copied() else {
            return;
        };
        let shared_source = targets
            .iter()
            .all(|t| t.source_q0rg_id == first.source_q0rg_id)
            .then_some(first.source_q0rg_id);
        let source_q0rg_name = match shared_source {
            Some(id) => {
                let name = self
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == id)
                    .map(|q0rg| crate::graphics::display_q0rg_name(q0rg).to_string())
                    .unwrap_or_else(|| format!("q0rg {id}"));
                if targets.len() > 1 {
                    format!("{name} ({} instances)", targets.len())
                } else {
                    name
                }
            }
            None => format!("{} symbols (mixed)", targets.len()),
        };
        let source_folder = shared_source.and_then(|id| {
            self.state
                .project
                .runtime
                .library_item_folders
                .get(&q0s_format::v2::LibraryItemReference::Q0rg(id))
                .cloned()
        });

        let candidates = replacement_candidates(
            &self.state.project,
            parent_q0rg_id,
            source_folder.as_deref(),
        );
        let groups = replacement_groups(&candidates, "");
        self.pending_q0rg_replacement = Some(ReplaceQ0rgDialog {
            tab_id: self.active_project_tab_id(),
            parent_q0rg_id,
            targets,
            source_q0rg_id: shared_source,
            source_q0rg_name,
            source_folder,
            frame: first.frame,
            search: String::new(),
            scroll_to_source: shared_source.is_some(),
            candidate_revision: self.state.library_revision(),
            candidates,
            filtered_search: String::new(),
            groups,
        });
    }

    #[cfg(test)]
    pub(crate) fn apply_pending_q0rg_replacement(&mut self, replacement_id: u16) -> bool {
        let Some(dialog) = self.pending_q0rg_replacement.clone() else {
            return false;
        };
        self.replace_q0rg_instance(&dialog, replacement_id);
        true
    }

    fn replace_q0rg_instance(&mut self, dialog: &ReplaceQ0rgDialog, replacement_id: u16) {
        if !self.project_active
            || self.show_home
            || self.active_document_is_q0lang()
            || self.active_project_tab_id() != dialog.tab_id
        {
            return;
        }
        if dialog.source_q0rg_id == Some(replacement_id)
            || !self
                .state
                .project
                .q0rgs
                .iter()
                .any(|q0rg| q0rg.q0rg_id == replacement_id)
            || self.would_create_q0rg_cycle(dialog.parent_q0rg_id, replacement_id)
        {
            self.pending_q0rg_replacement = None;
            self.session.status = "that symbol cannot replace this selection".to_string();
            return;
        }

        let replacement_max_frame = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == replacement_id)
            .map(|q0rg| q0rg.frame_count.max(1) - 1)
            .unwrap_or(0);

        // Group targets by (layer_id, frame) so materializing a keyframe once
        // remaps every target on that same (layer, frame) cleanly.
        let mut by_cell: std::collections::BTreeMap<(u16, u16), Vec<ReplaceQ0rgTarget>> =
            std::collections::BTreeMap::new();
        for &target in &dialog.targets {
            if self
                .state
                .project
                .layer_is_locked(dialog.parent_q0rg_id, target.layer_id)
                || target.source_q0rg_id == replacement_id
            {
                continue;
            }
            by_cell
                .entry((target.layer_id, target.frame))
                .or_default()
                .push(target);
        }
        if by_cell.is_empty() {
            self.pending_q0rg_replacement = None;
            self.session.status = "nothing to replace".to_string();
            return;
        }

        let before = self.state.project.clone();
        let mut replaced_count = 0_usize;
        let mut new_single_selection: Option<(u16, usize)> = None;
        let mut remapped_frame_refs: Vec<(
            crate::frame_edit::FrameRef,
            crate::frame_edit::FrameRef,
        )> = Vec::new();

        for ((layer_id, frame), cell_targets) in by_cell {
            // Resolve each target on this (layer, frame) before materializing.
            let mut resolved_targets = Vec::new();
            let Some(layer) = self
                .state
                .project
                .q0rgs
                .iter()
                .find(|q0rg| q0rg.q0rg_id == dialog.parent_q0rg_id)
                .and_then(|q0rg| q0rg.layers.iter().find(|l| l.layer_id == layer_id))
            else {
                continue;
            };
            let active = q0s_format::raster::active_placement_states_at(layer, frame);
            for target in cell_targets {
                let matches_source = |index: usize| {
                    layer.placements.get(index).is_some_and(|placement| {
                        placement.target == Target::Q0rg(target.source_q0rg_id)
                            && (target.instance_id == 0
                                || placement.instance_id == target.instance_id)
                    }) && active.iter().any(|state| state.index == index)
                };
                let placement_idx = if matches_source(target.placement_idx) {
                    Some(target.placement_idx)
                } else {
                    let matches: Vec<usize> = active
                        .iter()
                        .filter(|state| matches_source(state.index))
                        .map(|state| state.index)
                        .collect();
                    (matches.len() == 1).then(|| matches[0])
                };
                let Some(placement_idx) = placement_idx else {
                    continue;
                };
                let Some(state) = active
                    .iter()
                    .find(|state| state.index == placement_idx)
                    .copied()
                else {
                    continue;
                };
                let old_center = crate::tools::placement_local_center(
                    &self.state.project,
                    dialog.parent_q0rg_id,
                    layer_id,
                    placement_idx,
                    frame,
                );
                resolved_targets.push((target.placement_idx, placement_idx, state, old_center));
            }
            if resolved_targets.is_empty() {
                continue;
            }
            let Some(index_map) = crate::tools::materialize_layer_keyframe_for_edit(
                &mut self.state.project,
                dialog.parent_q0rg_id,
                layer_id,
                frame,
            ) else {
                continue;
            };
            for (orig_idx, active_idx, active_state, old_center) in resolved_targets {
                let Some(&new_idx) = index_map.get(&active_idx) else {
                    continue;
                };
                let mut fx = active_state.fx;
                if !fx.q0rg_playback.placement_relative {
                    fx.q0rg_playback.first_frame =
                        fx.q0rg_playback.first_frame.min(replacement_max_frame);
                    fx.q0rg_playback.last_frame = fx.q0rg_playback.last_frame.map(|last| {
                        last.min(replacement_max_frame)
                            .max(fx.q0rg_playback.first_frame)
                    });
                }
                fx.q0rg_playback.single_frame =
                    fx.q0rg_playback.single_frame.min(replacement_max_frame);
                let transform = active_state.transform;
                let Some(placement) = self
                    .state
                    .project
                    .q0rgs
                    .iter_mut()
                    .find(|q0rg| q0rg.q0rg_id == dialog.parent_q0rg_id)
                    .and_then(|q0rg| q0rg.layers.iter_mut().find(|l| l.layer_id == layer_id))
                    .and_then(|layer| layer.placements.get_mut(new_idx))
                else {
                    continue;
                };
                placement.target = Target::Q0rg(replacement_id);
                placement.transform = transform;
                placement.fx = fx;

                let new_center = crate::tools::placement_local_center(
                    &self.state.project,
                    dialog.parent_q0rg_id,
                    layer_id,
                    new_idx,
                    frame,
                );
                if let (Some(old), Some(new)) = (old_center, new_center) {
                    let affine = q0s_format::transform::Affine::from_transform(transform);
                    let (was, now) = (affine.apply(old), affine.apply(new));
                    if let Some(placement) = self
                        .state
                        .project
                        .q0rgs
                        .iter_mut()
                        .find(|q0rg| q0rg.q0rg_id == dialog.parent_q0rg_id)
                        .and_then(|q0rg| q0rg.layers.iter_mut().find(|l| l.layer_id == layer_id))
                        .and_then(|layer| layer.placements.get_mut(new_idx))
                    {
                        placement.transform.tx += was.x - now.x;
                        placement.transform.ty += was.y - now.y;
                        if let Some(pivot) = placement.pivot.as_mut() {
                            pivot.x += new.x - old.x;
                            pivot.y += new.y - old.y;
                        }
                    }
                }
                replaced_count += 1;
                new_single_selection = Some((layer_id, new_idx));
                remapped_frame_refs.push((
                    crate::frame_edit::FrameRef {
                        reference: crate::state::PlacementRef {
                            q0rg_id: dialog.parent_q0rg_id,
                            layer_id,
                            placement_idx: orig_idx,
                        },
                        frame,
                    },
                    crate::frame_edit::FrameRef {
                        reference: crate::state::PlacementRef {
                            q0rg_id: dialog.parent_q0rg_id,
                            layer_id,
                            placement_idx: new_idx,
                        },
                        frame,
                    },
                ));
            }
        }

        if replaced_count == 0 {
            self.state.project = before;
            self.pending_q0rg_replacement = None;
            self.session.status = "selected symbol changed before replacement".to_string();
            return;
        }

        self.history.snapshot_with_session(&before, &self.session);
        self.state.mark_dirty();
        if self.session.onion.edit_frames {
            for item in &mut self.session.frame_edit_selection {
                if let Some((_, mapped)) = remapped_frame_refs.iter().find(|(orig, _)| orig == item)
                {
                    *item = *mapped;
                }
            }
            crate::frame_edit::refresh_session(&mut self.session, &self.state.project);
        } else if dialog.targets.len() == 1 {
            if let Some((layer_id, new_idx)) = new_single_selection {
                self.session.selection = Selection::Placement {
                    q0rg_id: dialog.parent_q0rg_id,
                    layer_id,
                    placement_idx: new_idx,
                };
            }
        }
        self.session.transform_pivot = None;
        let replacement_name = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == replacement_id)
            .map(crate::graphics::display_q0rg_name)
            .unwrap_or("q0rg");
        self.session.status = if replaced_count == 1 {
            format!(
                "replaced with {replacement_name} on frame {}",
                dialog.frame + 1
            )
        } else {
            format!("replaced {replaced_count} symbols with {replacement_name}")
        };
        self.pending_q0rg_replacement = None;
    }

    fn render_replace_q0rg_dialog(&mut self, ctx: &Context) {
        if let Some(pending) = self.pending_q0rg_replacement.as_mut() {
            if pending.candidate_revision != self.state.library_revision() {
                pending.candidates = replacement_candidates(
                    &self.state.project,
                    pending.parent_q0rg_id,
                    pending.source_folder.as_deref(),
                );
                pending.groups = replacement_groups(&pending.candidates, &pending.filtered_search);
                pending.candidate_revision = self.state.library_revision();
            }
        }
        let Some(dialog) = self.pending_q0rg_replacement.clone() else {
            return;
        };
        if self.active_project_tab_id() != dialog.tab_id {
            return;
        }
        if let Some(source_id) = dialog.source_q0rg_id {
            if !self
                .state
                .project
                .q0rgs
                .iter()
                .any(|q0rg| q0rg.q0rg_id == source_id)
            {
                self.pending_q0rg_replacement = None;
                return;
            }
        }

        let candidates = &dialog.candidates;
        let mut filtered_search = dialog.filtered_search.clone();
        let mut groups = Arc::clone(&dialog.groups);

        let project = &self.state.project;
        let textures = &mut self.textures;
        let render_revision = (dialog.tab_id.unwrap_or(0), self.state.render_revision());
        let preview_light = self.settings.theme.library_preview_light.to_color32();
        let preview_dark = self.settings.theme.library_preview_dark.to_color32();
        let mut search = dialog.search.clone();
        let mut open = true;
        let mut cancel_requested = false;
        let mut picked = None;
        let mut source_located = false;
        let frame_count = dialog
            .targets
            .iter()
            .map(|t| t.frame)
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        let subtitle = if dialog.targets.len() == 1 {
            format!("replacing on frame {}", dialog.frame + 1)
        } else {
            format!(
                "replacing {} instances across {} frame{}",
                dialog.targets.len(),
                frame_count,
                if frame_count == 1 { "" } else { "s" }
            )
        };
        crate::dialog::Dialog::new("Replace q0rg")
            .open(&mut open)
            .default_size([560.0, 540.0])
            .min_size([240.0, 240.0])
            .default_pos(ctx.screen_rect().center() - egui::vec2(280.0, 270.0))
            .collapsible(false)
            .resizable(true)
            .fit_to_screen(ctx)
            .show(ctx, |ui| {
                ui.label(format!("replacing: {}", dialog.source_q0rg_name));
                crate::ui::search_field(ui, &mut search, "Search symbols...");
                ui.label(egui::RichText::new(&subtitle).small());
                ui.separator();

                let needle = search.trim().to_lowercase();
                if needle != filtered_search {
                    groups = replacement_groups(candidates, &needle);
                    filtered_search = needle;
                }
                egui::ScrollArea::vertical()
                    .id_source(("replace_q0rg_cards", dialog.tab_id))
                    .max_height(440.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if groups.is_empty() {
                            ui.label(if candidates.is_empty() {
                                "No compatible q0rg symbols"
                            } else {
                                "No matching symbols"
                            });
                        } else {
                            for group in groups.iter() {
                                let folder = &group.folder;
                                let items = &group.items;
                                let title = folder
                                    .as_deref()
                                    .map(str::to_string)
                                    .unwrap_or_else(|| "Unfoldered".to_string());
                                egui::CollapsingHeader::new(title)
                                    .id_source(("replace_q0rg_folder", dialog.tab_id, folder.clone()))
                                    .open((dialog.scroll_to_source && folder.as_deref() == dialog.source_folder.as_deref()).then_some(true))
                                    .default_open(
                                        folder.as_deref() == dialog.source_folder.as_deref(),
                                    )
                                    .show(ui, |ui| {
                                        let source_index = dialog.scroll_to_source.then(|| {
                                            dialog.source_q0rg_id.and_then(|src| {
                                                items.iter().position(|index| candidates[*index].id == src)
                                            })
                                        }).flatten();
                                        let source_rect = crate::ui::preview_card_grid(ui, items.len(), source_index, |ui, index, rect| {
                                            let candidate = &candidates[items[index]];
                                            let selected = dialog.source_q0rg_id == Some(candidate.id);
                                            let (response, preview_rect) = crate::ui::preview_card_at(ui, &candidate.name, selected, rect);
                                            crate::panels::library::draw_cached_q0rg_frame_preview(
                                                &ui.painter_at(preview_rect), project, candidate.id, 0, preview_rect,
                                                textures, ui.ctx(), render_revision, preview_light, preview_dark,
                                            );
                                            crate::ui::preview_card_overlay(ui, &response, rect, selected);
                                            if response.clicked() && !selected {
                                                picked = Some(candidate.id);
                                            }
                                        });
                                        if let Some(rect) = source_rect {
                                            ui.scroll_to_rect(rect, Some(egui::Align::Center));
                                            source_located = true;
                                        }
                                    });
                            }
                        }
                    });
                crate::dialog::footer(ui, |ui| {
                    if crate::dialog::button(ui, "Cancel", crate::dialog::Kind::Secondary).clicked()
                    {
                        cancel_requested = true;
                    }
                });
                if ui.input(|input| input.key_pressed(egui::Key::Escape)) && !ui.ctx().wants_keyboard_input() {
                    cancel_requested = true;
                }
            });

        if let Some(replacement_id) = picked {
            self.pending_q0rg_replacement = None;
            self.replace_q0rg_instance(&dialog, replacement_id);
        } else if !open || cancel_requested {
            self.pending_q0rg_replacement = None;
        } else if let Some(pending) = self.pending_q0rg_replacement.as_mut() {
            pending.search = search;
            pending.filtered_search = filtered_search;
            pending.groups = groups;
            if source_located {
                pending.scroll_to_source = false;
            }
        }
    }

    fn render_destructive_change_dialogs(&mut self, ctx: &Context) {
        if let Some((asset_id, references)) = self.pending_asset_delete {
            let answer = crate::dialog::Confirm::new(
                "Delete used asset?",
                crate::dialog::Tone::Danger,
                format!("Asset {asset_id} is used by {references} placement(s)."),
            )
            .detail("Deleting it also removes every one of those placements.")
            .action("Delete asset and placements", crate::dialog::Kind::Danger)
            .cancel("Cancel")
            .show(ctx);
            let confirm = answer == Some(0);
            let cancel = answer == Some(1);
            if confirm {
                self.pending_asset_delete = None;
                self.session.selection = Selection::Asset(asset_id);
                if self.delete_selection() {
                    self.session.status =
                        format!("deleted asset {asset_id} and {references} placement(s)");
                }
            } else if cancel {
                self.pending_asset_delete = None;
                self.session.status = "asset deletion cancelled".to_string();
            }
        }

        if let Some((items, references)) = self.pending_library_items_delete.clone() {
            let count = items.len();
            let title = format!("Delete {count} library items?");
            let answer = crate::dialog::Confirm::new(
                &title,
                crate::dialog::Tone::Danger,
                format!("{count} selected library items are used by {references} placement(s)."),
            )
            .id(egui::Id::new("delete_library_items_confirmation"))
            .detail("Deleting them also removes every placement that uses them.")
            .action("Delete items and placements", crate::dialog::Kind::Danger)
            .cancel("Cancel")
            .show(ctx);
            let confirm = answer == Some(0);
            let cancel = answer == Some(1);
            if confirm {
                self.pending_library_items_delete = None;
                self.apply_library_items_delete(&items);
            } else if cancel {
                self.pending_library_items_delete = None;
                self.session.status = "library deletion cancelled".to_string();
            }
        }

        if let Some((q0rg_id, references)) = self.pending_q0rg_delete {
            let scene = self
                .state
                .project
                .scenes()
                .into_iter()
                .find(|scene| scene.q0rg_id == q0rg_id);
            let mut question = crate::dialog::Confirm::new(
                if scene.is_some() {
                    "Delete scene?"
                } else {
                    "Delete used symbol?"
                },
                crate::dialog::Tone::Danger,
                match &scene {
                    Some(scene) => format!("Delete {} and its timeline?", scene.name),
                    None => "Delete this symbol?".to_string(),
                },
            )
            .id(egui::Id::new("delete_timeline_confirmation"));
            if references > 0 {
                question = question.detail(format!(
                    "This also removes {references} placement(s) that use it."
                ));
            }
            let answer = question
                .action(
                    if scene.is_some() {
                        "Delete scene"
                    } else {
                        "Delete symbol and placements"
                    },
                    crate::dialog::Kind::Danger,
                )
                .cancel("Cancel")
                .show(ctx);
            let confirm = answer == Some(0);
            let cancel = answer == Some(1);
            if confirm {
                self.pending_q0rg_delete = None;
                self.apply_q0rg_delete(q0rg_id);
            } else if cancel {
                self.pending_q0rg_delete = None;
                self.session.status = if scene.is_some() {
                    "scene deletion cancelled"
                } else {
                    "symbol deletion cancelled"
                }
                .to_string();
            }
        }

        if let Some((q0rg_id, layer_id, layer_count, item_count)) = self.pending_layer_delete {
            let answer = crate::dialog::Confirm::new(
                "Delete layer?",
                crate::dialog::Tone::Danger,
                format!("Delete {layer_count} layer row(s) and {item_count} timeline item(s)?"),
            )
            .badge(crate::dialog::Badge::Icon(crate::ui::Icon::Layer))
            .action("Delete layer", crate::dialog::Kind::Danger)
            .cancel("Cancel")
            .show(ctx);
            let confirm = answer == Some(0);
            let cancel = answer == Some(1);
            if confirm {
                self.pending_layer_delete = None;
                self.apply_layer_delete(q0rg_id, layer_id);
            } else if cancel {
                self.pending_layer_delete = None;
                self.session.status = "layer deletion cancelled".to_string();
            }
        }

        if let Some((q0rg_id, frames, keyframes, tweens, audio_clips, frame_scripts)) =
            self.pending_frame_truncate
        {
            let frame_labels = self
                .state
                .project
                .runtime
                .frame_labels
                .keys()
                .filter(|key| key.q0rg_id == q0rg_id && key.frame >= frames)
                .count();
            let camera_keys = if self.state.project.is_scene_root(q0rg_id) {
                self.state
                    .project
                    .scene_camera(q0rg_id)
                    .keys
                    .iter()
                    .filter(|key| key.frame >= frames)
                    .count()
            } else {
                0
            };
            let camera_tweens = if self.state.project.is_scene_root(q0rg_id) {
                self.state
                    .project
                    .scene_camera(q0rg_id)
                    .keys
                    .iter()
                    .filter(|key| {
                        key.tween
                            .to_frame()
                            .is_some_and(|to_frame| to_frame >= frames)
                    })
                    .count()
            } else {
                0
            };
            let answer = crate::dialog::Confirm::new(
                "Shorten symbol?",
                crate::dialog::Tone::Warning,
                format!("Reduce the symbol to {frames} frame(s)?"),
            )
            .badge(crate::dialog::Badge::Icon(crate::ui::Icon::RemoveFrames))
            .detail(format!(
                "This removes {keyframes} keyframe(s), {tweens} tween(s), {audio_clips} audio clip(s), {frame_scripts} frame script(s), {frame_labels} frame label(s), {camera_keys} camera key(s), and {camera_tweens} camera tween(s)."
            ))
            .action("Shorten symbol", crate::dialog::Kind::Danger)
            .cancel("Cancel")
            .show(ctx);
            let confirm = answer == Some(0);
            let cancel = answer == Some(1);
            if confirm {
                self.pending_frame_truncate = None;
                self.apply_frame_count(q0rg_id, frames);
            } else if cancel {
                self.pending_frame_truncate = None;
                self.session.status = "symbol length unchanged".to_string();
            }
        }
    }

    fn initialize_preview_q0lang_if_needed(&mut self) {
        if self.session.preview_q0lang_initialized {
            return;
        }
        self.session.preview_q0lang_initialized = true;
        let source = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == self.session.current_q0rg_id)
            .map(|q0rg| q0rg.script.clone())
            .unwrap_or_default();
        let mut transition_budget = MAX_PREVIEW_FRAME_SCRIPT_TRANSITIONS;
        let entries_before = self.session.preview_frame_script_entries;
        self.run_preview_q0lang_source_with_budget(&source, &mut transition_budget);
        if self.session.preview_frame_script_entries == entries_before {
            self.run_current_preview_frame_scripts(&mut transition_budget);
        }
    }

    fn run_preview_q0lang_source_with_budget(
        &mut self,
        source: &str,
        transition_budget: &mut usize,
    ) {
        let report = self.session.preview_q0lang_runtime.execute_source(source);
        self.session
            .preview_script_diagnostics
            .extend(report.diagnostics);
        self.apply_preview_q0lang_actions(&report.actions, transition_budget);
    }

    fn run_current_preview_frame_scripts(&mut self, transition_budget: &mut usize) {
        let q0rg_id = self.session.current_q0rg_id;
        let frame = self.session.current_frame;
        self.session.preview_frame_script_entries =
            self.session.preview_frame_script_entries.saturating_add(1);
        let mut scripts = self
            .state
            .project
            .runtime
            .frame_scripts
            .iter()
            .enumerate()
            .filter(|(_, script)| script.q0rg_id == q0rg_id && script.frame == frame)
            .map(|(insertion_order, script)| {
                (script.layer_id, insertion_order, script.source.clone())
            })
            .collect::<Vec<_>>();
        scripts.sort_by_key(|(layer_id, insertion_order, _)| (*layer_id, *insertion_order));
        for (_, _, source) in scripts {
            self.run_preview_q0lang_source_with_budget(&source, transition_budget);
        }
    }

    fn resolve_preview_timeline_target(&self, target: &TimelineTarget) -> Option<u16> {
        match target {
            TimelineTarget::Frame(frame) => Some(*frame),
            TimelineTarget::Here => Some(self.session.current_frame),
            TimelineTarget::Next => Some(self.session.current_frame.saturating_add(1)),
            TimelineTarget::Previous => Some(self.session.current_frame.saturating_sub(1)),
            TimelineTarget::Label(label) => self
                .state
                .project
                .runtime
                .resolve_frame_label(self.session.current_q0rg_id, label)
                .or_else(|| label.parse::<u16>().ok()),
        }
    }

    fn preview_runtime_transition_to_frame(
        &mut self,
        requested: u16,
        transition_budget: &mut usize,
    ) {
        if *transition_budget == 0 {
            self.session.preview_script_diagnostics.push(RuntimeDiagnostic {
                line: 0,
                message: format!(
                    "frame-script transition budget exceeded ({MAX_PREVIEW_FRAME_SCRIPT_TRANSITIONS})"
                ),
            });
            return;
        }
        *transition_budget -= 1;
        let last_frame = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == self.session.current_q0rg_id)
            .map(|q0rg| q0rg.frame_count.saturating_sub(1))
            .unwrap_or(0);
        self.session.current_frame = requested.min(last_frame);
        self.session.pending_timeline_frame = None;
        self.session.preview_audio_resync_needed = true;
        self.run_current_preview_frame_scripts(transition_budget);
    }

    fn apply_preview_q0lang_actions(
        &mut self,
        actions: &[RuntimeAction],
        transition_budget: &mut usize,
    ) {
        for action in actions {
            match action {
                RuntimeAction::GoRun(TimelineTarget::Here) => self.session.playing = true,
                RuntimeAction::GoStop(TimelineTarget::Here) => self.session.playing = false,
                RuntimeAction::GoRun(target) => {
                    if let Some(frame) = self.resolve_preview_timeline_target(target) {
                        self.session.playing = true;
                        self.preview_runtime_transition_to_frame(frame, transition_budget);
                    } else {
                        self.report_missing_preview_frame_label(target);
                    }
                }
                RuntimeAction::GoStop(target) => {
                    if let Some(frame) = self.resolve_preview_timeline_target(target) {
                        self.session.playing = false;
                        self.preview_runtime_transition_to_frame(frame, transition_budget);
                    } else {
                        self.report_missing_preview_frame_label(target);
                    }
                }
                // In the preview every script runs on the main timeline.
                RuntimeAction::Window(
                    q0s_format::q0lang::runtime::WindowCommand::RootTimeline { play, target },
                ) => {
                    let step = if *play {
                        RuntimeAction::GoRun(target.clone())
                    } else {
                        RuntimeAction::GoStop(target.clone())
                    };
                    self.apply_preview_q0lang_actions(
                        std::slice::from_ref(&step),
                        transition_budget,
                    );
                }
                RuntimeAction::ShellCommand { .. }
                | RuntimeAction::ScenePose { .. }
                | RuntimeAction::SceneSwitch { .. }
                | RuntimeAction::RigSetPosition { .. }
                | RuntimeAction::RigSetValue { .. }
                | RuntimeAction::RigReset { .. }
                | RuntimeAction::RigSetPose { .. }
                | RuntimeAction::RigResetPose { .. }
                | RuntimeAction::Physics(_)
                | RuntimeAction::Particles(_)
                | RuntimeAction::Light(_)
                | RuntimeAction::Layer(_)
                | RuntimeAction::Window(_) => {
                    // Live physics and particles run in q0player; the editor
                    // previews them through their own windows instead.
                    // Preview intentionally exposes no shell/filesystem capability and
                    // does not mutate authored rig data. Runtime scene overrides are
                    // introduced by the host-api phase rather than by writing the project.
                }
            }
        }
    }

    fn report_missing_preview_frame_label(&mut self, target: &TimelineTarget) {
        if let TimelineTarget::Label(label) = target {
            self.session
                .preview_script_diagnostics
                .push(RuntimeDiagnostic {
                    line: 0,
                    message: format!("unknown frame label `{label}` in the current symbol"),
                });
        }
    }

    fn tick_playback(&mut self) {
        if !self.session.playing {
            self.session.last_tick = Instant::now();
            return;
        }
        if let Some(audio) = self.audio_playback.as_mut() {
            audio.pump(&self.state.project, self.session.current_q0rg_id);
        }
        let now = Instant::now();
        let dt = (now - self.session.last_tick).as_secs_f32();
        let fps = self.state.project.meta.fps.max(1) as f32;
        let frames = (dt * fps) as u32;
        if frames < 1 {
            return;
        }
        self.session.last_tick += Duration::from_secs_f32(frames as f32 / fps);
        let total = self
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == self.session.current_q0rg_id)
            .map(|q| q.frame_count.max(1))
            .unwrap_or(1);
        let (loop_start, loop_end) = self
            .session
            .preview_loop_ranges
            .get(&self.session.current_q0rg_id)
            .filter(|range| range.0)
            .map(|range| {
                let start = range.1.min(total - 1);
                (start, range.2.max(start).min(total - 1))
            })
            .unwrap_or((0, total - 1));
        let mut wrapped = false;
        let mut transition_budget = MAX_PREVIEW_FRAME_SCRIPT_TRANSITIONS;
        for _ in 0..frames {
            let next = self.session.current_frame.saturating_add(1);
            self.session.current_frame =
                if next > loop_end || self.session.current_frame < loop_start {
                    wrapped = true;
                    loop_start
                } else {
                    next
                };
            self.run_current_preview_frame_scripts(&mut transition_budget);
            if !self.session.playing {
                break;
            }
        }
        if wrapped {
            self.session.preview_audio_resync_needed = true;
        }
        if self.session.preview_audio_resync_needed {
            self.session.preview_audio_resync_needed = false;
            if let Err(error) = self.refresh_audio_playback() {
                self.session.status = format!("frame-code audio warning: {error}");
            }
        }
    }
}

impl App for EditorApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.online.shutdown();
        crate::plugins::shutdown(self);
        self.workspace_layout.save_on_exit(&mut self.settings);
        crate::autosave::shutdown(self);
    }

    fn raw_input_hook(&mut self, ctx: &Context, raw_input: &mut egui::RawInput) {
        self.cursor.rewrite_input(raw_input);
        // The interface size from Appearance: everything scales together, as
        // if the screen had fewer pixels. Set when it changes, so the size
        // egui's own Ctrl+plus and minus give stays until the next change.
        #[cfg(not(target_os = "android"))]
        {
            let applied = egui::Id::new("q0editor.ui_scale_applied");
            let scale = self.settings.ui_scale.clamp(0.5, 3.0);
            if ctx.data(|data| data.get_temp::<f32>(applied)) != Some(scale) {
                ctx.data_mut(|data| data.insert_temp(applied, scale));
                ctx.set_zoom_factor(scale);
            }
        }
        // Sized from the whole screen, before a soft keyboard takes its share.
        #[cfg(target_os = "android")]
        crate::ui::apply_compact_zoom(ctx, raw_input.screen_rect);
        if let Some(keyboard) = self.soft_keyboard.as_mut() {
            keyboard.update(ctx, self.text_field_focused, raw_input);
        }
        // Keys latched on the touch layout's modifier bar act as if held.
        raw_input.modifiers = raw_input.modifiers | self.touch.modifiers;
        if std::mem::take(&mut self.touch.press_escape) {
            for pressed in [true, false] {
                raw_input.events.push(egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }

        let native_down = crate::system_clipboard::ctrl_v_down();
        // The native poll sees keys pressed in any application. Pasting into
        // another program must never paste here too, even while a room keeps
        // this window repainting in the background.
        let native_pressed = native_down && !self.native_paste_key_down && raw_input.focused;
        self.native_paste_key_down = native_down;

        if !self.project_active
            || self.show_home
            || self.active_document_is_q0lang()
            || ctx.wants_keyboard_input()
        {
            return;
        }
        if raw_input.modifiers.shift {
            return;
        }
        let egui_paste = raw_input
            .events
            .iter()
            .any(|event| matches!(event, egui::Event::Paste(_)));
        if !native_pressed && !egui_paste {
            return;
        }
        if let Ok(Some(bitmap)) = crate::system_clipboard::read_bitmap() {
            self.pending_clipboard_bitmap = Some(bitmap);
            // If the clipboard contains both image and text/html, image paste has
            // priority on the stage. Do not also paste the internal/text payload.
            raw_input
                .events
                .retain(|event| !matches!(event, egui::Event::Paste(_)));
        }
    }

    fn update(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        crate::panels::library::set_shown_backgrounds(self.settings.library_backgrounds);
        crate::tools::set_drawing_prefs(self.settings.drawing);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let started = std::time::Instant::now();
            self.update_frame(ctx, frame);
            crate::fps::record(ctx, started.elapsed());
            // Every window of this frame has been shown: fade out the ones
            // that were closed.
            crate::dialog::fade_closed(ctx);
            // Last, so the pointer is the one the frame ended on.
            self.cursor
                .finish_frame(ctx, &self.settings.cursors, &self.settings.theme);
        }));
        if let Err(panic) = result {
            // The editor is going down. Put unsaved work on disk first; a
            // second failure in here must not hide the original panic.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::autosave::emergency_flush(self);
            }));
            std::panic::resume_unwind(panic);
        }
        // egui reports an input-method target only while a text field is
        // being edited, which is exactly when a soft keyboard is wanted. It
        // stops reporting while the field is out of sight, as when the
        // keyboard it opened covers it: keep the keyboard up while the field
        // keeps its focus, or showing and hiding it would flicker forever.
        let text_field_focused = ctx.output(|output| output.ime.is_some())
            || (self.text_field_focused && ctx.memory(|memory| memory.focused().is_some()));
        if text_field_focused != self.text_field_focused {
            self.text_field_focused = text_field_focused;
            if self.soft_keyboard.is_some() {
                // The keyboard follows on the next frame, so there has to be one.
                ctx.request_repaint();
            }
        }
    }
}

impl EditorApp {
    fn update_frame(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        self.update_frame_with(ctx, frame.info().cpu_usage);
    }

    /// One editor frame without a window, for tests that drive real input.
    #[cfg(test)]
    pub(crate) fn update_headless(&mut self, ctx: &Context) {
        self.update_frame_with(ctx, None);
    }

    fn update_frame_with(&mut self, ctx: &Context, backend_cpu_seconds: Option<f32>) {
        self.perf.begin_frame_with_backend(ctx, backend_cpu_seconds);
        let startup_started = Instant::now();
        // First-frame init: install hardcoded base style, then layer the
        // persisted theme on top so user-picked accents survive restart.
        if !self.theme_applied {
            crate::theme::install(ctx);
            self.settings.theme.apply(ctx);
            self.theme_applied = true;
        }
        // Install the user's chosen UI & q0lang fonts once a real ctx exists,
        // and whenever the theme's `ui_font` changes (Settings or loading a
        // .q7s file). If a custom system font isn't resolved yet because the
        // background font catalogue is still indexing on startup, retry once
        // the catalogue becomes ready.
        let desired_ui_font = self.settings.theme.ui_font.clone();
        let fonts_changed =
            !self.q0lang_font_installed || self.applied_ui_font.as_ref() != Some(&desired_ui_font);
        if fonts_changed {
            let (ui_ok, _) = crate::q0lang::fonts::install_with_ui(
                ctx,
                desired_ui_font.as_deref(),
                &self.settings.q0lang_font_name,
            );
            self.q0lang_font_installed = true;
            if ui_ok || crate::text_fonts::installed().is_some() {
                self.applied_ui_font = Some(desired_ui_font);
            } else {
                // Keep retrying briefly while the background font scan completes.
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
        self.perf
            .record(crate::perf::PerfSpan::AppStartup, startup_started.elapsed());

        let ingress_started = Instant::now();
        self.session.sync_fill_with_brushes();
        crate::sweeper::take_keys(self, ctx);
        crate::plugins::update(self, ctx);
        self.poll_external_open_requests(ctx);
        self.poll_platform(ctx);
        if self.project_active {
            self.share_video_buffers();
        }
        #[cfg(target_os = "android")]
        if ctx.input(|input| {
            input
                .raw
                .events
                .iter()
                .any(|event| matches!(event, egui::Event::WindowFocused(false)))
        }) {
            crate::autosave::flush_now(self);
        }
        self.poll_media_import();
        crate::fast_preview::poll(self, ctx);
        self.poll_fla_import(ctx);
        self.process_pending_clipboard_bitmap();
        self.perf
            .record(crate::perf::PerfSpan::AppIngress, ingress_started.elapsed());

        crate::color_picker::update(
            ctx,
            (self.active_project_tab_id(), self.session.current_q0rg_id),
        );
        if crate::color_picker::is_open(ctx) {
            // The project's own colours, for the picker's Swatches tab.
            crate::color_picker_ui::note_project(
                ctx,
                &self.state.project,
                (self.active_project_tab_id(), self.state.revision()),
            );
        }

        let prelude_started = Instant::now();
        if ctx.input(|input| input.viewport().close_requested()) && !self.close_requested {
            if self.media_import_job.is_some() || self.pending_video_import.is_some() {
                self.cancel_media_import();
            }
            if self.fla_import_job.is_some() {
                self.fla_import_job = None;
            }
            if self.q0enc.has_active_job() && !self.q0enc.is_cancelling() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.q0enc.open = true;
                self.session.status =
                    "q0enc export is active; cancel it before closing q0editor".to_string();
            } else if self.has_dirty_documents() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                if self.unsaved_action.is_none() {
                    self.handle(ctx, Action::Exit);
                }
            } else {
                self.close_requested = true;
            }
        }
        let selection_before_frame = self.session.history_pivot_state();
        let selection_history_revision = self.history.snapshot_revision();
        let selection_project_revision = self.state.revision();
        let selection_project_tab = self.active_project_tab_id();
        if ctx.input(|input| input.pointer.any_pressed()) {
            self.session.selection_history_gesture = Some((selection_before_frame.clone(), true));
        }
        self.handle_dropped_files(ctx);
        // A shortcut waits for its keys: from the shortcut editor (its own
        // window or Settings) or from a keycap by a tool's name.
        if self.session.shortcut_capture.is_some() {
            if panels::shortcuts::capture_key(self, ctx) {
                self.settings.save();
                if let Some(feedback) = &self.session.shortcut_feedback {
                    self.session.status = feedback.clone();
                }
            }
        } else if self.show_home {
            panels::menu::handle_home_shortcuts(self, ctx);
        } else if self.model_studio.is_none() {
            panels::menu::handle_global_shortcuts(self, ctx);
        }
        if self.project_active {
            self.tick_playback();
            self.session
                .clear_inactive_frame_selection(&self.state.project);
        }
        self.perf
            .record(crate::perf::PerfSpan::AppPrelude, prelude_started.elapsed());

        let menu_started = Instant::now();
        // F9 leaves the stage alone on screen, menus and tabs too.
        // New drawings on parented layers need ids to follow their parent,
        // and links to layers that are gone are dropped. They were put where
        // they show on the stage: first into their parent's space, so taking
        // the id leaves them there.
        if place_new_objects_under_parents(
            &mut self.state.project,
            self.session.current_q0rg_id,
            self.session.current_frame,
        ) {
            self.state.mark_render_dirty();
        }
        if q0s_format::parenting::tidy(&mut self.state.project) {
            self.state.mark_dirty();
        }
        let stage_only = self.stage_only && !self.show_home && self.project_active;
        if crate::touch::ENABLED {
            crate::touch::top_bar(self, ctx);
        } else if !stage_only {
            egui::TopBottomPanel::top("menu_bar")
                .resizable(false)
                .show(ctx, |ui| {
                    crate::ui::paint_bar(ui);
                    panels::menu::render(self, ui);
                });
            panels::tabs::render(self, ctx);
        }
        crate::color_picker::set_scope(
            ctx,
            (self.active_project_tab_id(), self.session.current_q0rg_id),
        );
        self.perf
            .record(crate::perf::PerfSpan::MenuAndTabs, menu_started.elapsed());

        if self.show_home {
            egui::CentralPanel::default()
                .frame(egui::Frame::none().fill(self.settings.theme.deep_bg.to_color32()))
                .show(ctx, |ui| {
                    panels::home::render(self, ui);
                });
        } else if self.active_document_is_q0lang() {
            egui::CentralPanel::default().show(ctx, |ui| {
                crate::q0lang::editor::render_standalone(self, ui);
            });
        } else if self.model_studio.is_some() && self.project_active {
            crate::model_studio::render(self, ctx);
        } else if self.active_document_is_plugin_studio() {
            egui::CentralPanel::default().show(ctx, |ui| {
                crate::plugins::studio::render_tab(self, ui);
            });
        } else {
            if crate::touch::ENABLED {
                crate::touch::workspace(self, ctx);
            } else {
                crate::workspace::render(self, ctx);
            }

            let auxiliary_started = Instant::now();
            panels::q0enc::render(self, ctx);
            panels::stage::render_animation_preview(self, ctx);
            crate::q0lang::render(self, ctx);
            crate::q0lang::frame_editor::render(self, ctx);
            crate::easing::render_editor(self, ctx);
            crate::easing::render_warning(self, ctx);
            self.perf.record(
                crate::perf::PerfSpan::AuxiliaryPanels,
                auxiliary_started.elapsed(),
            );
        }

        self.record_held_objects(ctx);

        let dialogs_started = Instant::now();
        crate::workspace::render_manager(self, ctx);
        panels::q0fla::render(self, ctx);

        if self.show_project_tree {
            self.render_project_tree_dialog(ctx);
        }
        if self.session.show_credits {
            self.render_credits_dialog(ctx);
        }
        if self.session.show_settings {
            self.render_settings_dialog(ctx);
        }
        crate::sweeper::render_window(self, ctx);
        crate::plugins::render(self, ctx);
        crate::sim_preview::update(self, ctx);
        crate::physics::render_window(self, ctx);
        crate::particles::render_window(self, ctx);
        crate::lights::render_window(self, ctx);
        if self.model_studio.is_none() {
            crate::scene3d::render_window(self, ctx);
        }
        if self.session.show_shortcuts {
            self.render_shortcuts_dialog(ctx);
        }
        self.render_new_project_dialog(ctx);
        self.render_replace_q0rg_dialog(ctx);
        self.render_media_import_dialogs(ctx);
        crate::symbol_prompt::render(self, ctx);
        crate::bitmap_trace_ui::render(self, ctx);
        self.render_destructive_change_dialogs(ctx);
        self.render_unsaved_changes_dialog(ctx);
        if !self.render_fla_font_dialog(ctx) {
            crate::font_replacement::render_project_dialog(self, ctx);
        }
        self.perf
            .record(crate::perf::PerfSpan::Dialogs, dialogs_started.elapsed());

        // Update window title
        let title = if self.show_home {
            "q0editor - home".to_string()
        } else if self.active_document_is_plugin_studio() {
            format!("q0editor - {}", self.plugins.studio.tab_title())
        } else if let Some(document) = self.active_q0lang_document() {
            let name = document
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("script.q0l");
            format!(
                "q0editor - {name}{}",
                if document.dirty { " *" } else { "" }
            )
        } else {
            self.state.title()
        };
        if self.last_window_title.as_deref() != Some(title.as_str()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_window_title = Some(title);
        }

        let action_drain_started = Instant::now();
        self.drain_actions(ctx);
        for status in self.q0enc.poll_events() {
            self.session.status = status;
        }
        if self.project_active {
            self.session
                .clear_inactive_frame_selection(&self.state.project);
        }
        crate::tools::settle_deselected_raw_edit(self);
        let selection_after_frame = self.session.history_pivot_state();
        let project_or_history_changed = self.history.snapshot_revision()
            != selection_history_revision
            || self.state.revision() != selection_project_revision
            || self.active_project_tab_id() != selection_project_tab;
        if project_or_history_changed {
            if let Some((_, record)) = &mut self.session.selection_history_gesture {
                *record = false;
            }
        }
        // Selection gestures share the normal undo/redo order, but carry only
        // session state. Finish a marquee once, including clearing its old base.
        if self.project_active
            && !self.show_home
            && !self.session.playing
            && !ctx.input(|input| input.pointer.any_down())
            && matches!(self.session.tool_state, crate::state::ToolState::Idle)
        {
            self.continue_shape_tweens();
            let gesture = self.session.selection_history_gesture.take();
            let (before, record) =
                gesture.unwrap_or((selection_before_frame, !project_or_history_changed));
            if record
                && before.q0rg_id == selection_after_frame.q0rg_id
                && !before.same_selection(&selection_after_frame)
            {
                self.history.snapshot_selection(before);
            }
        }
        crate::online::tick(self, ctx);
        crate::discord::Presence::update(self);
        crate::workspace::persist(self, ctx);
        crate::autosave::tick(self, ctx);
        self.perf.record(
            crate::perf::PerfSpan::ActionDrain,
            action_drain_started.elapsed(),
        );

        if self.media_import_job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        if self.session.playing {
            // Measured: sleeping between playback frames saved ~10% of the
            // draws on Windows, whose coarse timers then made frames late.
            ctx.request_repaint();
        }
        if self.q0enc.queue_running {
            // Progress needs a few updates a second, not one per screen
            // refresh: every frame drawn here is time the export worker,
            // and on a phone its share of the heat budget, does not get.
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        crate::color_picker::finish_frame(ctx);
        self.perf.finish_frame();
    }
}

#[derive(Debug, Clone)]
struct BreakApartPiece {
    placement: Placement,
    raw_path_count: usize,
}

pub(crate) fn affine_to_transform(affine: Affine) -> Option<Transform2D> {
    let sx = affine.a11.hypot(affine.a21);
    let determinant = affine.a11 * affine.a22 - affine.a12 * affine.a21;
    if !sx.is_finite() || sx <= 1.0e-7 || !determinant.is_finite() || determinant.abs() <= 1.0e-9 {
        return None;
    }
    let rotation = affine.a21.atan2(affine.a11);
    let (sin, cos) = rotation.sin_cos();
    let sheared_x = cos * affine.a12 + sin * affine.a22;
    let sy = -sin * affine.a12 + cos * affine.a22;
    if !sy.is_finite() || sy.abs() <= 1.0e-7 {
        return None;
    }
    let transform = Transform2D {
        tx: affine.tx,
        ty: affine.ty,
        sx,
        sy,
        rotation,
        skew_x: (sheared_x / sy).atan(),
        skew_y: 0.0,
    };
    let rebuilt = Affine::from_transform(transform);
    let error = [
        (rebuilt.a11 - affine.a11).abs(),
        (rebuilt.a12 - affine.a12).abs(),
        (rebuilt.a21 - affine.a21).abs(),
        (rebuilt.a22 - affine.a22).abs(),
        (rebuilt.tx - affine.tx).abs(),
        (rebuilt.ty - affine.ty).abs(),
    ]
    .into_iter()
    .fold(0.0_f32, f32::max);
    (error <= 2.0e-4).then_some(transform)
}

fn break_apart_result_selection(
    project: &q0s_format::v2::ProjectV2,
    q0rg_id: u16,
    layer_id: u16,
    first_idx: usize,
    pieces: &[BreakApartPiece],
) -> Selection {
    let mut raw_refs = Vec::new();
    let mut raw_placements = Vec::new();
    let mut objects = Vec::new();
    let mut bounds: Option<(f32, f32, f32, f32)> = None;

    for (offset, piece) in pieces.iter().enumerate() {
        let placement_idx = first_idx + offset;
        let placement_ref = PlacementRef {
            q0rg_id,
            layer_id,
            placement_idx,
        };
        if piece.raw_path_count > 0 {
            raw_placements.push(placement_ref);
            raw_refs.extend((0..piece.raw_path_count).map(|path_idx| PathRef {
                q0rg_id,
                layer_id,
                placement_idx,
                path_idx,
            }));
        } else {
            objects.push(placement_ref);
        }
        if let Some(piece_bounds) = crate::render::placement_bbox(project, &piece.placement) {
            bounds = Some(match bounds {
                None => piece_bounds,
                Some(current) => (
                    current.0.min(piece_bounds.0),
                    current.1.min(piece_bounds.1),
                    current.2.max(piece_bounds.2),
                    current.3.max(piece_bounds.3),
                ),
            });
        }
    }

    if objects.is_empty() {
        return match raw_refs.as_slice() {
            [] => Selection::None,
            [only] => Selection::Path {
                q0rg_id: only.q0rg_id,
                layer_id: only.layer_id,
                placement_idx: only.placement_idx,
                path_idx: only.path_idx,
            },
            _ => Selection::Paths(raw_refs),
        };
    }
    if raw_refs.is_empty() {
        return match objects.as_slice() {
            [only] => Selection::Placement {
                q0rg_id: only.q0rg_id,
                layer_id: only.layer_id,
                placement_idx: only.placement_idx,
            },
            _ => Selection::Multi(objects),
        };
    }
    let Some((min_x, min_y, max_x, max_y)) = bounds else {
        return Selection::None;
    };
    Selection::RawArea {
        placements: raw_placements,
        objects,
        bounds_min: Vec2::new(min_x, min_y),
        bounds_max: Vec2::new(max_x, max_y),
        clip_region: None,
    }
}

#[cfg(feature = "appearance-mask-eraser")]
fn baked_vector_appearance(
    project: &ProjectV2,
    source: &VectorAsset,
    transform: Affine,
) -> Option<q0s_format::v2::VectorAppearance> {
    let mut appearance = project.asset_appearances.get(&source.asset_id)?.clone();
    let plain_gradient_only = matches!(appearance.material, q0s_format::v2::VectorMaterial::Solid)
        && appearance.erase_mask.is_empty()
        && appearance.clip_mask.is_empty()
        && appearance.material_source.is_empty()
        && appearance.field_transform == Affine::IDENTITY;
    if !plain_gradient_only {
        crate::appearance::freeze_material_source_from_current_body(source, &mut appearance);
    }
    Some(crate::appearance::transform_appearance(
        &appearance,
        transform,
    ))
}

fn bake_vector_asset(source: &VectorAsset, asset_id: u16, transform: Affine) -> VectorAsset {
    let mut result = source.clone();
    result.asset_id = asset_id;
    for path in &mut result.paths {
        for anchor in &mut path.anchors {
            anchor.point = transform.apply(anchor.point);
            if let Some(handle) = &mut anchor.in_handle {
                *handle = transform.apply(*handle);
            }
            if let Some(handle) = &mut anchor.out_handle {
                *handle = transform.apply(*handle);
            }
        }
    }
    if let Some(stroke) = &mut result.stroke {
        stroke.width *= transform.uniform_scale();
    }
    result
}

fn raw_vector_selection(
    q0rg_id: u16,
    layer_id: u16,
    placement_idx: usize,
    path_count: usize,
) -> Selection {
    let refs: Vec<PathRef> = (0..path_count)
        .map(|path_idx| PathRef {
            q0rg_id,
            layer_id,
            placement_idx,
            path_idx,
        })
        .collect();
    match refs.as_slice() {
        [] => Selection::None,
        [only] => Selection::Path {
            q0rg_id: only.q0rg_id,
            layer_id: only.layer_id,
            placement_idx: only.placement_idx,
            path_idx: only.path_idx,
        },
        _ => Selection::Paths(refs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "appearance-mask-eraser")]
    use geo::{Area, BooleanOps};
    use image::ImageEncoder;
    use std::io::Cursor;

    #[test]
    fn switching_from_lasso_to_select_keeps_stage_selection() {
        let mut app = EditorApp::default();
        let selection = Selection::Placement {
            q0rg_id: app.session.current_q0rg_id,
            layer_id: app.session.current_layer_id,
            placement_idx: 0,
        };
        app.session.current_tool = Tool::Lasso;
        app.session.selection = selection.clone();
        app.session.tool_state = ToolState::LassoDrawing {
            points: vec![Vec2::new(10.0, 10.0)],
        };

        app.handle(&Context::default(), Action::SelectTool(Tool::Select));

        assert_eq!(app.session.current_tool, Tool::Select);
        assert_eq!(app.session.selection, selection);
        assert!(matches!(app.session.tool_state, ToolState::Idle));
    }

    #[test]
    fn switching_from_subselect_to_select_promotes_points_to_whole_raw_path() {
        let mut app = EditorApp::default();
        let path = PathRef {
            q0rg_id: app.session.current_q0rg_id,
            layer_id: app.session.current_layer_id,
            placement_idx: 3,
            path_idx: 7,
        };
        app.session.current_tool = Tool::Subselect;
        app.session.selection = Selection::SubselectPoints {
            path,
            anchor_indices: vec![1, 2],
            bounds_min: Vec2::new(10.0, 20.0),
            bounds_max: Vec2::new(80.0, 60.0),
        };
        app.session.tool_state = ToolState::DraggingPathPoints {
            path,
            anchor_indices: vec![1, 2],
            start_cursor: Vec2::new(20.0, 30.0),
            start_path: q0s_format::v2::Path {
                anchors: Vec::new(),
                closed: false,
            },
            start_bounds_min: Vec2::new(10.0, 20.0),
            start_bounds_max: Vec2::new(80.0, 60.0),
        };

        app.handle(&Context::default(), Action::SelectTool(Tool::Select));

        assert_eq!(app.session.current_tool, Tool::Select);
        assert_eq!(
            app.session.selection,
            Selection::Path {
                q0rg_id: path.q0rg_id,
                layer_id: path.layer_id,
                placement_idx: path.placement_idx,
                path_idx: path.path_idx,
            }
        );
        assert!(matches!(app.session.tool_state, ToolState::Idle));
    }

    #[test]
    fn select_tool_keeps_real_partial_raw_selection_partial() {
        let mut app = EditorApp::default();
        let selection = Selection::PathPoints {
            path: PathRef {
                q0rg_id: app.session.current_q0rg_id,
                layer_id: app.session.current_layer_id,
                placement_idx: 0,
                path_idx: 0,
            },
            anchor_indices: vec![1, 2],
            bounds_min: Vec2::new(10.0, 20.0),
            bounds_max: Vec2::new(80.0, 60.0),
        };
        app.session.current_tool = Tool::Select;
        app.session.selection = selection.clone();

        app.handle(&Context::default(), Action::SelectTool(Tool::Select));

        assert_eq!(app.session.selection, selection);
    }
    fn app_test_nonce() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    }

    fn test_audio_q0v_bytes(sample_rate: u32, sample_frames: u32) -> Vec<u8> {
        let spec = q0video::q0v::Q0vSpec {
            width: 0,
            height: 0,
            fps: sample_rate,
            timeline_frames: sample_frames,
            video: false,
            audio: true,
            audio_sample_rate: sample_rate,
            audio_channels: 2,
        };
        let mut writer = q0video::q0v::Q0vWriter::new(Cursor::new(Vec::new()), spec)
            .expect("create audio q0v fixture");
        let mut pcm = Vec::with_capacity(sample_frames as usize * 2);
        for sample in 0..sample_frames {
            let value = if sample % 2 == 0 { 12_000 } else { -12_000 };
            pcm.extend_from_slice(&[value, -value]);
        }
        writer
            .write_audio_pcm_i16(&pcm)
            .expect("write audio q0v fixture");
        writer
            .finish()
            .expect("finish audio q0v fixture")
            .into_inner()
    }

    fn test_q0v_bytes(fps: u32, frames: u32) -> Vec<u8> {
        let spec = q0video::q0v::Q0vSpec {
            width: 2,
            height: 2,
            fps,
            timeline_frames: frames,
            video: true,
            audio: false,
            audio_sample_rate: 0,
            audio_channels: 0,
        };
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&[255, 0, 0, 255].repeat(4), 2, 2, image::ColorType::Rgba8)
            .expect("encode q0v test frame");
        let mut writer = q0video::q0v::Q0vWriter::new(Cursor::new(Vec::new()), spec)
            .expect("create q0v fixture");
        for frame in 0..frames {
            writer
                .write_video_frame(
                    u64::from(frame) * q0video::q0v::MEDIA_TICKS_PER_SECOND / u64::from(fps),
                    &png,
                )
                .expect("write q0v test frame");
        }
        writer.finish().expect("finish q0v fixture").into_inner()
    }

    #[cfg(feature = "appearance-mask-eraser")]
    fn test_glow_appearance() -> q0s_format::v2::VectorAppearance {
        q0s_format::v2::VectorAppearance {
            material: q0s_format::v2::VectorMaterial::SoftHalo {
                radius: 12.0,
                opacity: 0.65,
            },
            erase_mask: Vec::new(),
            material_source: Vec::new(),
            clip_mask: Vec::new(),
            field_transform: Affine::IDENTITY,
            fill_gradient: None,
        }
    }

    fn test_square(min_x: f32, max_x: f32) -> q0s_format::v2::Path {
        q0s_format::v2::Path {
            anchors: vec![
                q0s_format::v2::Anchor {
                    point: q0s_format::v2::Vec2::new(min_x, 0.0),
                    in_handle: None,
                    out_handle: None,
                },
                q0s_format::v2::Anchor {
                    point: q0s_format::v2::Vec2::new(max_x, 0.0),
                    in_handle: None,
                    out_handle: None,
                },
                q0s_format::v2::Anchor {
                    point: q0s_format::v2::Vec2::new(max_x, 20.0),
                    in_handle: None,
                    out_handle: None,
                },
                q0s_format::v2::Anchor {
                    point: q0s_format::v2::Vec2::new(min_x, 20.0),
                    in_handle: None,
                    out_handle: None,
                },
            ],
            closed: true,
        }
    }

    fn held_raw_app() -> EditorApp {
        let mut app = EditorApp::default();
        let fill = q0s_format::v2::Rgba {
            r: 20,
            g: 40,
            b: 80,
            a: 128,
        };
        app.state.project.assets = vec![
            Asset::Vector(q0s_format::v2::VectorAsset {
                asset_id: 1,
                paths: vec![test_square(0.0, 20.0)],
                fill: Some(fill),
                stroke: None,
            }),
            Asset::Vector(q0s_format::v2::VectorAsset {
                asset_id: 2,
                paths: vec![test_square(100.0, 120.0)],
                fill: Some(fill),
                stroke: None,
            }),
        ];
        app.state.project.q0rgs[0].frame_count = 12;
        app.state.project.q0rgs[0].layers[0].placements = vec![
            Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(1),
                transform: q0s_format::v2::Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            },
            Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(2),
                transform: q0s_format::v2::Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            },
        ];
        app.session.current_frame = 5;
        app
    }

    #[test]
    fn library_symbol_and_vector_rename_are_real_undoable_model_changes() {
        let mut app = EditorApp::default();
        app.handle(&Context::default(), Action::AddQ0rg);
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 77,
            paths: vec![test_square(0.0, 20.0)],
            fill: None,
            stroke: None,
        }));
        app.state.dirty = false;

        app.handle(
            &Context::default(),
            Action::RenameLibraryItem(LibraryItem::Q0rg(2), "  Hero Symbol  ".to_string()),
        );
        assert_eq!(app.state.project.q0rgs[1].name, "Hero Symbol");
        assert!(app.state.dirty);

        app.handle(
            &Context::default(),
            Action::RenameLibraryItem(LibraryItem::Asset(77), "Hero Vector".to_string()),
        );
        assert_eq!(
            app.state.project.asset_names.get(&77).map(String::as_str),
            Some("Hero Vector")
        );

        app.handle(&Context::default(), Action::Undo);
        assert!(!app.state.project.asset_names.contains_key(&77));
        assert_eq!(app.state.project.q0rgs[1].name, "Hero Symbol");
    }

    #[test]
    fn renaming_vector_back_to_default_removes_redundant_custom_name() {
        let mut app = EditorApp::default();
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 77,
            paths: vec![test_square(0.0, 20.0)],
            fill: None,
            stroke: None,
        }));
        app.state
            .project
            .asset_names
            .insert(77, "Temporary".to_string());

        app.handle(
            &Context::default(),
            Action::RenameLibraryItem(LibraryItem::Asset(77), "Vector 77".to_string()),
        );

        assert!(!app.state.project.asset_names.contains_key(&77));
    }

    #[test]
    fn deleting_named_vector_removes_its_persisted_name() {
        let mut app = EditorApp::default();
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 77,
            paths: vec![test_square(0.0, 20.0)],
            fill: None,
            stroke: None,
        }));
        app.state
            .project
            .asset_names
            .insert(77, "named vector".to_string());
        app.session.selection = Selection::Asset(77);

        assert!(app.delete_selection());
        assert!(!app.state.project.asset_names.contains_key(&77));
        q0s_format::v2::validate(&app.state.project).expect("project remains valid");
    }

    #[test]
    fn deleting_last_stage_object_turns_content_key_into_blank_key() {
        let mut app = app_with_one_timeline_object(12);
        app.state.project.q0rgs[0].layers[0]
            .explicit_keyframes
            .clear();
        app.session.current_frame = 0;
        app.session.selection = Selection::Placement {
            q0rg_id: 1,
            layer_id: 1,
            placement_idx: 0,
        };

        assert!(app.delete_selection());

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(layer.placements.is_empty());
        assert!(layer.is_blank_keyframe(0));
        assert_eq!(layer.keyframe_frames(), vec![0]);
    }

    #[test]
    fn deleting_last_tween_target_from_stage_keeps_blank_key_and_clears_incoming_tween() {
        let mut app = app_with_one_timeline_object(12);
        app.state.project.q0rgs[0].layers[0]
            .explicit_keyframes
            .clear();
        app.state.project.q0rgs[0].layers[0].placements[0].tween = Tween::Linear { to_frame: 5 };
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 5,
                target: Target::Asset(77),
                transform: Transform2D {
                    tx: 50.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            });
        app.session.current_frame = 5;
        app.session.selection = Selection::Placement {
            q0rg_id: 1,
            layer_id: 1,
            placement_idx: 1,
        };

        assert!(app.delete_selection());

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(layer.is_blank_keyframe(5));
        assert!(matches!(layer.placements[0].tween, Tween::None));
        assert!(crate::render::active_placements_at(layer, 5).is_empty());
    }

    #[test]
    fn deleting_all_stage_objects_on_held_frame_creates_blank_key_without_mutating_source() {
        let mut app = app_with_one_timeline_object(12);
        app.state.project.q0rgs[0].layers[0]
            .explicit_keyframes
            .clear();
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(78),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            });
        app.session.current_frame = 5;
        app.session.selection = Selection::Multi(vec![
            crate::state::PlacementRef {
                q0rg_id: 1,
                layer_id: 1,
                placement_idx: 0,
            },
            crate::state::PlacementRef {
                q0rg_id: 1,
                layer_id: 1,
                placement_idx: 1,
            },
        ]);

        assert!(app.delete_selection());

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert_eq!(crate::render::active_placements_at(layer, 0).len(), 2);
        assert!(layer.is_blank_keyframe(5));
        assert!(crate::render::active_placements_at(layer, 5).is_empty());
        assert_eq!(layer.placements.iter().filter(|p| p.frame == 0).count(), 2);
        assert_eq!(layer.placements.iter().filter(|p| p.frame == 5).count(), 0);
    }

    #[test]
    fn deleting_last_raw_fill_turns_content_key_into_blank_key() {
        let mut app = held_raw_app();
        app.session.current_frame = 0;
        app.state.project.assets.truncate(1);
        app.state.project.q0rgs[0].layers[0].placements.truncate(1);
        app.state.project.q0rgs[0].layers[0]
            .explicit_keyframes
            .clear();
        app.session.selection = crate::tools::selection_at_point_pub(
            &app.state.project,
            1,
            0,
            q0s_format::v2::Vec2::new(10.0, 10.0),
        )
        .expect("raw selection");

        assert!(app.delete_selection());

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(layer.placements.is_empty());
        assert!(layer.is_blank_keyframe(0));
        assert_eq!(layer.keyframe_frames(), vec![0]);
        q0s_format::v2::validate(&app.state.project).expect("blank raw frame remains valid");
    }

    #[test]
    fn deleting_last_held_raw_fill_creates_blank_key_without_mutating_source() {
        let mut app = held_raw_app();
        app.state.project.assets.truncate(1);
        app.state.project.q0rgs[0].layers[0].placements.truncate(1);
        app.state.project.q0rgs[0].layers[0]
            .explicit_keyframes
            .clear();
        app.session.selection = crate::tools::selection_at_point_pub(
            &app.state.project,
            1,
            5,
            q0s_format::v2::Vec2::new(10.0, 10.0),
        )
        .expect("held raw selection");

        assert!(app.delete_selection());

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert_eq!(crate::render::active_placements_at(layer, 0).len(), 1);
        assert!(layer.is_blank_keyframe(5));
        assert!(crate::render::active_placements_at(layer, 5).is_empty());
        assert_eq!(layer.placements.iter().filter(|p| p.frame == 0).count(), 1);
        q0s_format::v2::validate(&app.state.project).expect("held raw delete remains valid");
    }

    #[test]
    fn deleting_held_raw_area_creates_blank_key_without_mutating_source() {
        let mut app = held_raw_app();
        app.state.project.assets.truncate(1);
        app.state.project.q0rgs[0].layers[0].placements.truncate(1);
        app.state.project.q0rgs[0].layers[0]
            .explicit_keyframes
            .clear();
        app.session.selection = Selection::RawArea {
            placements: vec![crate::state::PlacementRef {
                q0rg_id: 1,
                layer_id: 1,
                placement_idx: 0,
            }],
            objects: Vec::new(),
            bounds_min: Vec2::new(-1.0, -1.0),
            bounds_max: Vec2::new(21.0, 21.0),
            clip_region: None,
        };

        assert!(app.delete_selection());

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert_eq!(crate::render::active_placements_at(layer, 0).len(), 1);
        assert!(layer.is_blank_keyframe(5));
        assert!(crate::render::active_placements_at(layer, 5).is_empty());
        q0s_format::v2::validate(&app.state.project).expect("held raw area delete remains valid");
    }

    #[test]
    fn deleting_held_raw_fill_creates_current_key_without_touching_source_key() {
        let mut app = held_raw_app();
        app.session.selection = crate::tools::selection_at_point_pub(
            &app.state.project,
            1,
            5,
            q0s_format::v2::Vec2::new(10.0, 10.0),
        )
        .expect("held raw selection");
        assert!(app.delete_selection());
        let layer = &app.state.project.q0rgs[0].layers[0];
        assert_eq!(crate::render::active_placements_at(layer, 0).len(), 2);
        assert_eq!(crate::render::active_placements_at(layer, 5).len(), 1);
        assert_eq!(layer.placements.iter().filter(|p| p.frame == 5).count(), 1);
    }

    #[test]
    fn pasting_on_held_frame_preserves_existing_layer_contents() {
        let mut app = held_raw_app();
        app.session.clipboard = Some(crate::state::ClipboardPayload {
            placements: Vec::new(),
            raw_vectors: vec![crate::state::RawVectorClipboard {
                vector: q0s_format::v2::VectorAsset {
                    asset_id: 0,
                    paths: vec![test_square(40.0, 60.0)],
                    fill: Some(q0s_format::v2::Rgba {
                        r: 200,
                        g: 30,
                        b: 40,
                        a: 128,
                    }),
                    stroke: None,
                },
                appearance: None,
            }],
            artwork_center: None,
            timeline: None,
        });
        app.handle(&Context::default(), Action::Paste);
        let layer = &app.state.project.q0rgs[0].layers[0];
        assert_eq!(crate::render::active_placements_at(layer, 0).len(), 2);
        assert_eq!(crate::render::active_placements_at(layer, 5).len(), 3);
        assert_eq!(layer.placements.iter().filter(|p| p.frame == 5).count(), 3);
    }

    #[test]
    fn startup_opens_home_without_an_active_dummy_project() {
        let app = EditorApp::default();
        assert!(app.home_visible());
        assert!(!app.has_active_project());
    }

    #[test]
    fn new_project_action_opens_settings_without_replacing_current_work() {
        let mut app = EditorApp::default();
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Current work".to_string(),
                ..NewProjectSpec::default()
            }),
        );

        app.handle(&Context::default(), Action::NewProject);

        assert_eq!(app.state.project.meta.name, "Current work");
        assert_eq!(app.new_project_dialog, Some(NewProjectSpec::default()));
        assert_eq!(app.document_tabs.len(), 1);
    }

    #[test]
    fn confirmed_project_settings_create_the_requested_project() {
        let mut app = EditorApp::default();
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Vertical test".to_string(),
                width: 1080,
                height: 1920,
                fps: 30,
                frame_count: 90,
                ..NewProjectSpec::default()
            }),
        );

        assert!(app.has_active_project());
        assert!(!app.home_visible());
        assert_eq!(app.state.project.meta.name, "Vertical test");
        assert_eq!(app.state.project.meta.stage_width, 1080);
        assert_eq!(app.state.project.meta.stage_height, 1920);
        assert_eq!(app.state.project.meta.fps, 30);
        assert_eq!(app.state.project.q0rgs[0].frame_count, 90);
    }

    #[test]
    fn dirty_project_stays_open_when_another_project_is_created() {
        let mut app = EditorApp::default();
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Unsaved work".to_string(),
                ..NewProjectSpec::default()
            }),
        );
        let first_tab = app.active_document_tab.expect("first project tab");
        app.state.mark_dirty();
        app.session.current_frame = 7;

        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Next".to_string(),
                ..NewProjectSpec::default()
            }),
        );

        assert_eq!(app.document_tabs.len(), 2);
        assert_eq!(app.state.project.meta.name, "Next");
        assert!(app.switch_to_document_tab(first_tab));
        assert_eq!(app.state.project.meta.name, "Unsaved work");
        assert!(app.state.dirty);
        assert_eq!(app.session.current_frame, 7);
    }

    #[test]
    fn saved_document_tabs_use_file_stems_instead_of_stale_meta_names() {
        let mut app = EditorApp::default();
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec::default()),
        );
        app.state.file_path = Some(PathBuf::from("projects").join("APPROVED.q1s"));

        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec::default()),
        );
        app.state.file_path = Some(
            PathBuf::from("projects")
                .join("advanced smoke")
                .join("smoke-lag.q1s"),
        );

        let summaries = app.document_tab_summaries();
        let titles = summaries
            .iter()
            .map(|tab| tab.title.as_str())
            .collect::<Vec<_>>();
        assert_eq!(titles, vec!["APPROVED", "smoke-lag"]);
    }

    #[test]
    fn library_picker_uses_q1s_file_names_and_keeps_all_libraries_distinct() {
        let mut app = EditorApp::default();
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "All libraries".to_string(),
                ..NewProjectSpec::default()
            }),
        );
        app.state.file_path = Some(PathBuf::from("projects").join("All libraries.q1s"));

        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Other".to_string(),
                ..NewProjectSpec::default()
            }),
        );

        let libraries = app.project_library_summaries();
        let labels = libraries
            .iter()
            .map(|library| library.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(labels, vec!["All libraries.q1s", "Other.q1s"]);
        assert!(!labels.contains(&"All libraries"));
    }

    #[test]
    fn cross_project_library_drag_imports_then_places_as_one_undoable_change() {
        let mut app = EditorApp::default();
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Source library".to_string(),
                ..NewProjectSpec::default()
            }),
        );
        let source_tab = app.active_document_tab.expect("source project tab");
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 77,
            paths: vec![test_square(10.0, 20.0)],
            fill: Some(q0s_format::v2::Rgba {
                r: 180,
                g: 80,
                b: 40,
                a: 255,
            }),
            stroke: None,
        }));
        app.state
            .project
            .asset_names
            .insert(77, "Shared Hand".to_string());
        let source_before = app.state.project.clone();

        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Destination".to_string(),
                ..NewProjectSpec::default()
            }),
        );
        let destination_before = app.state.project.clone();
        let drop = Vec2::new(240.0, 170.0);
        app.handle(
            &Context::default(),
            Action::PlaceLibraryDragAt(
                LibraryDragPayload {
                    source_tab_id: source_tab,
                    item: LibraryItem::Asset(77),
                },
                drop,
            ),
        );

        assert_eq!(
            app.project_for_document_tab(source_tab),
            Some(&source_before),
            "dropping from another library must not mutate that open project"
        );
        assert_eq!(
            app.state.project.assets.len(),
            destination_before.assets.len() + 1
        );
        let imported_id = app
            .state
            .project
            .asset_names
            .iter()
            .find_map(|(&id, name)| (name == "Shared Hand").then_some(id))
            .expect("imported asset name");
        assert_ne!(
            imported_id, 77,
            "source ids are project-local and must be remapped"
        );
        let layer = &app.state.project.q0rgs[0].layers[0];
        let placement = layer.placements.last().expect("dropped placement");
        assert_eq!(placement.target, Target::Asset(imported_id));
        q0s_format::v2::validate(&app.state.project).expect("cross-project drop project");

        app.handle(&Context::default(), Action::Undo);
        assert_eq!(
            app.state.project, destination_before,
            "one undo must remove both the placed object and imported library dependencies"
        );
    }

    #[test]
    fn rejected_cross_project_library_drop_rolls_back_imported_dependencies() {
        let mut app = EditorApp::default();
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Source library".to_string(),
                ..NewProjectSpec::default()
            }),
        );
        let source_tab = app.active_document_tab.expect("source project tab");
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 91,
            paths: vec![test_square(0.0, 0.0)],
            fill: Some(q0s_format::v2::Rgba {
                r: 90,
                g: 120,
                b: 150,
                a: 255,
            }),
            stroke: None,
        }));

        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Locked destination".to_string(),
                ..NewProjectSpec::default()
            }),
        );
        let key = LayerKey::new(app.session.current_q0rg_id, app.session.current_layer_id);
        app.state.project.layer_metadata.insert(
            key,
            LayerMetadata {
                locked: true,
                ..Default::default()
            },
        );
        let before = app.state.project.clone();
        app.handle(
            &Context::default(),
            Action::PlaceLibraryDragAt(
                LibraryDragPayload {
                    source_tab_id: source_tab,
                    item: LibraryItem::Asset(91),
                },
                Vec2::new(100.0, 100.0),
            ),
        );

        assert_eq!(
            app.state.project, before,
            "a rejected drop must not leave the copied asset in the destination library"
        );
        assert!(app.session.status.contains("unlock"));
    }

    #[test]
    fn duplicate_symbol_names_get_hash_suffixes_instead_of_failing() {
        let mut app = EditorApp::default();
        for _ in 0..3 {
            app.handle(&Context::default(), Action::AddQ0rg);
        }

        app.handle(
            &Context::default(),
            Action::RenameLibraryItem(LibraryItem::Q0rg(2), "Hero".to_string()),
        );
        app.handle(
            &Context::default(),
            Action::RenameLibraryItem(LibraryItem::Q0rg(3), "Hero".to_string()),
        );
        app.handle(
            &Context::default(),
            Action::RenameLibraryItem(LibraryItem::Q0rg(4), "Hero".to_string()),
        );

        let names = app
            .state
            .project
            .q0rgs
            .iter()
            .filter(|q0rg| q0rg.q0rg_id >= 2)
            .map(|q0rg| q0rg.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["Hero", "Hero #2", "Hero #3"]);
    }
    #[test]
    fn home_and_document_tabs_preserve_independent_document_state() {
        let mut app = EditorApp::default();
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Alpha".to_string(),
                frame_count: 40,
                ..NewProjectSpec::default()
            }),
        );
        let alpha = app.active_document_tab.expect("alpha tab");
        app.session.current_frame = 12;
        app.state.mark_dirty();

        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Beta".to_string(),
                frame_count: 80,
                ..NewProjectSpec::default()
            }),
        );
        let beta = app.active_document_tab.expect("beta tab");
        app.session.current_frame = 3;

        assert!(app.switch_to_home());
        assert!(app.home_visible());
        assert_eq!(app.document_tab_summaries().len(), 2);
        assert!(app.switch_to_document_tab(alpha));
        assert_eq!(app.state.project.meta.name, "Alpha");
        assert_eq!(app.session.current_frame, 12);
        assert!(app.state.dirty);
        assert!(app.switch_to_document_tab(beta));
        assert_eq!(app.state.project.meta.name, "Beta");
        assert_eq!(app.session.current_frame, 3);
        assert!(!app.state.dirty);
    }

    #[test]
    fn ctrl_tab_cycle_order_includes_home_and_every_project() {
        let mut app = EditorApp::default();
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Alpha".to_string(),
                ..NewProjectSpec::default()
            }),
        );
        let alpha = app.active_document_tab.expect("alpha tab");
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Beta".to_string(),
                ..NewProjectSpec::default()
            }),
        );
        let beta = app.active_document_tab.expect("beta tab");

        app.cycle_document_tab(1);
        assert!(app.home_visible());
        app.cycle_document_tab(1);
        assert_eq!(app.active_document_tab, Some(alpha));
        app.cycle_document_tab(1);
        assert_eq!(app.active_document_tab, Some(beta));
        app.cycle_document_tab(-1);
        assert_eq!(app.active_document_tab, Some(alpha));
    }

    #[test]
    fn closing_a_dirty_tab_waits_for_save_or_discard() {
        let mut app = EditorApp::default();
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec::default()),
        );
        let tab_id = app.active_document_tab.expect("project tab");
        app.state.mark_dirty();

        app.handle(&Context::default(), Action::CloseDocumentTab(tab_id));

        assert_eq!(app.document_tabs.len(), 1);
        assert!(matches!(
            app.unsaved_action,
            Some(Action::CloseDocumentTab(id)) if id == tab_id
        ));
    }

    #[test]
    fn exit_walks_every_dirty_project_tab_before_closing() {
        let mut app = EditorApp::default();
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Alpha".to_string(),
                ..NewProjectSpec::default()
            }),
        );
        let alpha = app.active_document_tab.expect("alpha tab");
        app.state.mark_dirty();
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Beta".to_string(),
                ..NewProjectSpec::default()
            }),
        );
        let beta = app.active_document_tab.expect("beta tab");
        app.state.mark_dirty();

        app.handle(&Context::default(), Action::Exit);
        assert_eq!(app.active_document_tab, Some(alpha));
        assert!(matches!(app.unsaved_action, Some(Action::Exit)));

        app.unsaved_action = None;
        app.state.dirty = false;
        app.handle(&Context::default(), Action::Exit);
        assert_eq!(app.active_document_tab, Some(beta));
        assert!(matches!(app.unsaved_action, Some(Action::Exit)));

        app.unsaved_action = None;
        app.state.dirty = false;
        app.handle(&Context::default(), Action::Exit);
        assert!(app.close_requested);
    }

    #[test]
    fn two_tabs_cannot_save_over_the_same_q1s_path() {
        let directory = std::env::temp_dir().join(format!(
            "q0editor-tab-save-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("create tab save directory");
        let path = directory.join("shared.q1s");
        let mut app = EditorApp::default();
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "First".to_string(),
                ..NewProjectSpec::default()
            }),
        );
        assert!(app.save_to(&path));
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec {
                name: "Second".to_string(),
                ..NewProjectSpec::default()
            }),
        );

        assert!(!app.save_to(&path));
        assert!(app.state.file_path.is_none());
        assert!(app.session.status.contains("already open in another tab"));
        std::fs::remove_dir_all(directory).expect("cleanup tab save directory");
    }

    #[test]
    fn failed_save_does_not_adopt_the_requested_path() {
        let mut app = EditorApp::default();
        app.state.mark_dirty();
        let missing_parent =
            std::env::temp_dir().join(format!("q0editor-missing-parent-{}", std::process::id()));
        let path = missing_parent.join("project.q1s");

        assert!(!app.save_to(&path));
        assert!(app.state.file_path.is_none());
        assert!(app.state.dirty);
    }

    #[test]
    fn f5_without_timeline_selection_inserts_a_hold_after_the_playhead_on_current_layer() {
        let mut app = app_with_one_timeline_object(6);
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 4,
                target: Target::Asset(77),
                transform: Transform2D {
                    tx: 10.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            });
        let mut second_layer = app.state.project.q0rgs[0].layers[0].clone();
        second_layer.layer_id = 2;
        second_layer.name = "Layer 2".to_string();
        second_layer.placements[1].transform.tx = 20.0;
        app.state.project.q0rgs[0].layers.push(second_layer);
        app.session.current_layer_id = 2;
        app.session.current_frame = 4;
        app.session.timeline_selection = None;

        app.handle(&Context::default(), Action::InsertFrame);

        let q0rg = &app.state.project.q0rgs[0];
        assert_eq!(q0rg.frame_count, 7);
        // The other row keeps both its keys and its length.
        assert!(q0rg.layers[0]
            .placements
            .iter()
            .any(|placement| placement.frame == 4 && placement.transform.tx == 10.0));
        assert_eq!(q0rg.layers[0].timeline_frame_count, Some(6));
        // The key under the playhead stays put and is held one frame longer.
        assert!(q0rg.layers[1]
            .placements
            .iter()
            .any(|placement| placement.frame == 4 && placement.transform.tx == 20.0));
        let held = crate::render::active_placements_at(&q0rg.layers[1], 5);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].1.tx, 20.0);
        assert_eq!(app.session.current_layer_id, 2);
        assert_eq!(app.session.current_frame, 5);
        assert_eq!(
            app.session.timeline_selection,
            Some(TimelineSelection::single(2, 5))
        );
        assert!(app.state.dirty);
        assert!(app.history.can_undo());
    }

    #[test]
    fn f5_uses_selected_timeline_cell_instead_of_playhead_fallback() {
        let mut app = app_with_one_timeline_object(6);
        let layer_id = app.session.current_layer_id;
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 4,
                target: Target::Asset(77),
                transform: Transform2D {
                    tx: 40.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            });
        app.session.current_frame = 1;
        app.session.timeline_selection = Some(TimelineSelection::single(layer_id, 4));

        app.handle(&Context::default(), Action::InsertFrame);

        let q0rg = &app.state.project.q0rgs[0];
        assert_eq!(q0rg.frame_count, 7);
        // The hold follows the selected cell, not the playhead at frame 1.
        assert!(q0rg.layers[0]
            .placements
            .iter()
            .any(|placement| placement.frame == 4 && placement.transform.tx == 40.0));
        let held = crate::render::active_placements_at(&q0rg.layers[0], 5);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].1.tx, 40.0);
        assert_eq!(app.session.current_frame, 5);
        assert_eq!(
            app.session.timeline_selection,
            Some(TimelineSelection::single(layer_id, 5))
        );
    }

    #[test]
    fn f5_on_virtual_frame_extends_through_the_clicked_destination() {
        let mut app = EditorApp::default();
        app.state.dirty = false;
        app.session.pending_timeline_frame = Some(39);

        app.handle(&Context::default(), Action::InsertFrame);

        let q0rg = &app.state.project.q0rgs[0];
        let layer = &q0rg.layers[0];
        assert_eq!(q0rg.frame_count, 40);
        assert_eq!(app.session.current_frame, 39);
        assert_eq!(app.session.pending_timeline_frame, None);
        assert_eq!(layer.keyframe_frames(), vec![0]);
        assert!(layer.is_blank_keyframe(0));
        assert!(app.state.dirty);
        assert!(app.history.can_undo());
    }

    #[test]
    fn f6_on_virtual_frame_extends_and_bakes_the_held_contents() {
        let mut app = app_with_one_timeline_object(4);
        app.session.pending_timeline_frame = Some(9);

        app.handle(&Context::default(), Action::InsertKeyframe);

        let q0rg = &app.state.project.q0rgs[0];
        let layer = &q0rg.layers[0];
        assert_eq!(q0rg.frame_count, 10);
        assert_eq!(app.session.current_frame, 9);
        assert_eq!(app.session.pending_timeline_frame, None);
        assert!(layer
            .placements
            .iter()
            .any(|placement| placement.frame == 9));
        assert_eq!(crate::render::active_placements_at(layer, 9).len(), 1);
    }
    #[test]
    fn frame_clipboard_pastes_at_a_virtual_timeline_destination() {
        let mut app = app_with_one_timeline_object(4);
        let layer_id = app.session.current_layer_id;
        app.session.timeline_selection = Some(crate::state::TimelineSelection::single(layer_id, 0));
        app.handle(&Context::default(), Action::CopySelection);
        app.session.pending_timeline_frame = Some(9);
        app.session.timeline_selection = Some(crate::state::TimelineSelection::single(layer_id, 9));

        app.handle(&Context::default(), Action::Paste);

        let q0rg = &app.state.project.q0rgs[0];
        let layer = &q0rg.layers[0];
        assert_eq!(q0rg.frame_count, 10);
        assert_eq!(app.session.current_frame, 9);
        assert_eq!(app.session.pending_timeline_frame, None);
        assert!(layer
            .placements
            .iter()
            .any(|placement| placement.frame == 9));
    }

    #[test]
    fn deleting_a_virtual_frame_never_mutates_the_last_real_frame() {
        let mut app = app_with_one_timeline_object(4);
        let before = app.state.project.clone();
        let layer_id = app.session.current_layer_id;
        app.session.pending_timeline_frame = Some(9);
        app.session.timeline_selection = Some(crate::state::TimelineSelection::single(layer_id, 9));

        app.handle(&Context::default(), Action::DeleteSelection);

        assert_eq!(app.state.project, before);
        assert!(app.session.status.contains("future frame is not created"));
    }

    fn app_with_one_timeline_object(frame_count: u16) -> EditorApp {
        let mut app = EditorApp::default();
        app.state.project.q0rgs[0].frame_count = frame_count;
        app.state.project.q0rgs[0].layers[0].placements = vec![Placement {
            pivot: None,
            instance_id: 0,
            frame: 0,
            target: Target::Asset(77),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx: Default::default(),
        }];
        app.session.current_q0rg_id = app.state.project.q0rgs[0].q0rg_id;
        app.session.current_layer_id = app.state.project.q0rgs[0].layers[0].layer_id;
        app.state.dirty = false;
        app
    }

    #[test]
    fn tween_command_uses_interior_timeline_cell_not_stage_selection() {
        let mut app = app_with_one_timeline_object(8);
        let layer_id = app.session.current_layer_id;
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 6,
                target: Target::Asset(77),
                transform: Transform2D {
                    tx: 60.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            });
        app.session.current_frame = 3;
        app.session.timeline_selection = Some(TimelineSelection::single(layer_id, 3));
        app.session.selection = Selection::None;

        app.handle(&Context::default(), Action::CreateMotionTween);

        assert_eq!(
            app.state.project.q0rgs[0].layers[0].placements[0].tween,
            Tween::Linear { to_frame: 6 }
        );
        assert!(app.state.dirty);
        assert!(app.history.can_undo());
        assert!(app.session.tween_warning.is_none());
    }

    #[test]
    fn tween_command_on_keyframe_shows_warning_without_mutating_project() {
        let mut app = app_with_one_timeline_object(8);
        let layer_id = app.session.current_layer_id;
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 6,
                target: Target::Asset(77),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            });
        app.session.current_frame = 0;
        app.session.timeline_selection = Some(TimelineSelection::single(layer_id, 0));
        let before = app.state.project.clone();

        app.handle(&Context::default(), Action::CreateMotionTween);

        assert_eq!(app.state.project, before);
        assert!(!app.state.dirty);
        assert!(!app.history.can_undo());
        assert!(app
            .session
            .tween_warning
            .as_deref()
            .is_some_and(|warning| warning.contains("cannot be created on a keyframe")));
    }

    #[test]
    fn f6_on_held_frame_keyframes_current_frame_without_moving_playhead() {
        let mut app = app_with_one_timeline_object(12);
        app.session.current_frame = 5;

        app.handle(&Context::default(), Action::InsertKeyframe);

        assert_eq!(app.session.current_frame, 5);
        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(layer
            .placements
            .iter()
            .any(|placement| placement.frame == 5));
        assert!(layer
            .placements
            .iter()
            .any(|placement| placement.frame == 0));
    }

    #[test]
    fn f6_on_keyframe_creates_key_ahead_and_moves_onto_it() {
        let mut app = app_with_one_timeline_object(12);
        app.session.current_frame = 0;

        app.handle(&Context::default(), Action::InsertKeyframe);

        assert_eq!(app.session.current_frame, 1);
        assert!(app.state.project.q0rgs[0].layers[0]
            .placements
            .iter()
            .any(|placement| placement.frame == 1));
    }

    #[test]
    fn f6_on_last_keyframe_extends_timeline_with_key_under_playhead() {
        let mut app = app_with_one_timeline_object(1);
        app.session.current_frame = 0;

        app.handle(&Context::default(), Action::InsertKeyframe);

        assert_eq!(app.state.project.q0rgs[0].frame_count, 2);
        assert_eq!(app.session.current_frame, 1);
        assert!(app.state.project.q0rgs[0].layers[0]
            .placements
            .iter()
            .any(|placement| placement.frame == 1));
    }

    #[test]
    fn f7_on_held_frame_creates_blank_key_and_stops_hold() {
        let mut app = app_with_one_timeline_object(12);
        app.session.current_frame = 5;

        app.handle(&Context::default(), Action::InsertBlankKeyframe);

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert_eq!(app.session.current_frame, 5);
        assert!(layer.is_blank_keyframe(5));
        assert_eq!(crate::render::active_placements_at(layer, 4).len(), 1);
        assert!(crate::render::active_placements_at(layer, 5).is_empty());
        assert!(crate::render::active_placements_at(layer, 11).is_empty());
    }

    #[test]
    fn f6_on_completely_empty_layer_creates_a_blank_keyframe() {
        let mut app = EditorApp::default();
        app.state.project.q0rgs[0].frame_count = 8;
        app.state.project.q0rgs[0].layers[0].placements.clear();
        app.state.project.q0rgs[0].layers[0]
            .explicit_keyframes
            .clear();
        app.session.current_frame = 4;

        app.handle(&Context::default(), Action::InsertKeyframe);

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(layer.is_blank_keyframe(4));
        assert!(crate::render::active_placements_at(layer, 4).is_empty());
    }

    #[test]
    fn clear_keyframe_on_a_held_frame_is_a_noop() {
        let mut app = app_with_one_timeline_object(12);
        app.session.current_frame = 5;

        app.handle(&Context::default(), Action::ClearKeyframe);

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(!layer.has_keyframe(5));
        assert_eq!(crate::render::active_placements_at(layer, 5).len(), 1);
        assert!(!app.state.dirty);
        assert!(!app.history.can_undo());
    }

    #[test]
    fn delete_on_selected_timeline_frame_creates_blank_key_and_stops_hold() {
        let mut app = app_with_one_timeline_object(12);
        let layer_id = app.state.project.q0rgs[0].layers[0].layer_id;
        app.session.current_frame = 5;
        app.session.timeline_selection = Some(crate::state::TimelineSelection::single(layer_id, 5));

        app.handle(&Context::default(), Action::DeleteSelection);

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(layer.is_blank_keyframe(5));
        assert_eq!(crate::render::active_placements_at(layer, 4).len(), 1);
        assert!(crate::render::active_placements_at(layer, 5).is_empty());
        assert!(app.state.dirty);
    }

    #[test]
    fn delete_on_selected_timeline_keyframe_removes_all_contents_but_keeps_blank_key() {
        let mut app = app_with_one_timeline_object(12);
        let layer_id = app.state.project.q0rgs[0].layers[0].layer_id;
        app.session.timeline_selection = Some(crate::state::TimelineSelection::single(layer_id, 0));

        app.handle(&Context::default(), Action::DeleteSelection);

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(layer.placements.is_empty());
        assert!(layer.is_blank_keyframe(0));
    }

    #[test]
    fn delete_on_timeline_range_blanks_every_selected_layer_and_frame() {
        let mut app = app_with_one_timeline_object(12);
        let first_layer_id = app.state.project.q0rgs[0].layers[0].layer_id;
        app.state.project.q0rgs[0].layers.push(Layer {
            layer_id: first_layer_id + 1,
            timeline_frame_count: None,
            name: "Layer 2".to_string(),
            explicit_keyframes: Vec::new(),
            placements: vec![Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(88),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            }],
        });
        let second_layer_id = first_layer_id + 1;
        app.session.timeline_selection = Some(crate::state::TimelineSelection {
            anchor_layer_id: first_layer_id,
            anchor_frame: 3,
            focus_layer_id: second_layer_id,
            focus_frame: 4,
        });

        app.handle(&Context::default(), Action::DeleteSelection);

        for layer in &app.state.project.q0rgs[0].layers {
            assert_eq!(crate::render::active_placements_at(layer, 2).len(), 1);
            assert!(layer.is_blank_keyframe(3));
            assert!(layer.is_blank_keyframe(4));
            assert!(crate::render::active_placements_at(layer, 3).is_empty());
            assert!(crate::render::active_placements_at(layer, 4).is_empty());
        }
    }

    #[test]
    fn deleting_tween_target_frame_removes_stale_incoming_tween() {
        let mut app = app_with_one_timeline_object(12);
        let layer_id = app.state.project.q0rgs[0].layers[0].layer_id;
        app.state.project.q0rgs[0].layers[0].placements[0].tween = Tween::Linear { to_frame: 5 };
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 5,
                target: Target::Asset(77),
                transform: Transform2D {
                    tx: 25.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            });
        app.session.timeline_selection = Some(crate::state::TimelineSelection::single(layer_id, 5));

        app.handle(&Context::default(), Action::DeleteSelection);

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(layer.is_blank_keyframe(5));
        assert!(matches!(layer.placements[0].tween, Tween::None));
    }

    #[test]
    fn duplicate_timeline_range_places_a_selected_copy_after_the_source() {
        let mut app = app_with_one_timeline_object(6);
        let layer_id = app.session.current_layer_id;
        app.state.project.q0rgs[0].layers[0]
            .explicit_keyframes
            .push(2);
        app.session.timeline_selection = Some(TimelineSelection {
            anchor_layer_id: layer_id,
            anchor_frame: 1,
            focus_layer_id: layer_id,
            focus_frame: 2,
        });

        app.handle(&Context::default(), Action::DuplicateSelection);

        let selection = app
            .session
            .timeline_selection
            .expect("duplicated selection");
        assert_eq!((selection.anchor_frame, selection.focus_frame), (3, 4));
        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(layer.has_keyframe(3));
        assert!(layer.is_blank_keyframe(4));
        assert!(app.history.can_undo());
    }

    #[test]
    fn f6_inside_a_tween_retargets_the_incoming_tween_to_the_new_key() {
        let mut app = app_with_one_timeline_object(8);
        app.state.project.q0rgs[0].layers[0].placements[0].tween = Tween::Linear { to_frame: 6 };
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 6,
                target: Target::Asset(77),
                transform: Transform2D {
                    tx: 60.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            });
        app.session.current_frame = 3;

        app.handle(&Context::default(), Action::InsertKeyframe);

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert_eq!(layer.placements[0].tween, Tween::Linear { to_frame: 3 });
        assert!(layer.has_keyframe(3));
    }

    #[test]
    fn f6_materializes_every_cell_in_a_multi_frame_selection() {
        let mut app = app_with_one_timeline_object(8);
        app.state
            .project
            .assets
            .push(Asset::Vector(q0s_format::v2::VectorAsset {
                asset_id: 77,
                paths: vec![q0s_format::v2::Path {
                    closed: true,
                    anchors: [(10.0, 10.0), (40.0, 10.0), (10.0, 40.0)]
                        .into_iter()
                        .map(|(x, y)| q0s_format::v2::Anchor {
                            point: Vec2::new(x, y),
                            in_handle: None,
                            out_handle: None,
                        })
                        .collect(),
                }],
                fill: Some(q0s_format::v2::Rgba {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 255,
                }),
                stroke: None,
            }));
        let layer_id = app.session.current_layer_id;
        app.session.current_frame = 3;
        app.session.timeline_selection = Some(TimelineSelection {
            anchor_layer_id: layer_id,
            anchor_frame: 2,
            focus_layer_id: layer_id,
            focus_frame: 3,
        });

        let ctx = Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(128.0, 128.0));
        let render = |app: &mut EditorApp| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(rect),
                    ..Default::default()
                },
                |ctx| {
                    let painter = ctx
                        .layer_painter(egui::LayerId::background())
                        .with_clip_rect(rect);
                    let view = crate::render::StageView {
                        origin: rect.min,
                        stage_rect: rect,
                        scale: 1.0,
                        edit_transform: Affine::IDENTITY,
                    };
                    crate::render::render_stage_with_revision(
                        &painter,
                        &app.state.project,
                        app.session.current_q0rg_id,
                        app.session.current_frame,
                        &view,
                        &mut app.textures,
                        ctx,
                        (0, app.state.render_revision()),
                    );
                },
            );
        };
        render(&mut app);
        let built = app.textures.vector_render_geometry_build_count();
        assert!(built > 0);
        app.handle(&ctx, Action::InsertKeyframe);
        render(&mut app);
        assert_eq!(app.textures.vector_render_geometry_build_count(), built);

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(layer.has_keyframe(2));
        assert!(layer.has_keyframe(3));

        app.session.tool_state = crate::state::ToolState::DraggingPlacement {
            q0rg_id: app.session.current_q0rg_id,
            layer_id,
            placement_idx: 2,
            start_cursor: Vec2::new(0.0, 0.0),
            cursor_offset: Vec2::new(0.0, 0.0),
            pivot_cursor_offset: None,
        };
        app.handle(&ctx, Action::InsertKeyframe);
        assert!(app.state.project.q0rgs[0].layers[0].has_keyframe(4));
        render(&mut app);
        assert_eq!(app.textures.vector_render_geometry_build_count(), built);
    }

    #[test]
    fn f7_blanks_every_cell_in_a_multi_frame_selection() {
        let mut app = app_with_one_timeline_object(8);
        let layer_id = app.session.current_layer_id;
        app.session.current_frame = 3;
        app.session.timeline_selection = Some(TimelineSelection {
            anchor_layer_id: layer_id,
            anchor_frame: 2,
            focus_layer_id: layer_id,
            focus_frame: 3,
        });

        app.handle(&Context::default(), Action::InsertBlankKeyframe);

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(layer.is_blank_keyframe(2));
        assert!(layer.is_blank_keyframe(3));
        assert!(crate::render::active_placements_at(layer, 2).is_empty());
        assert!(crate::render::active_placements_at(layer, 3).is_empty());
    }

    #[test]
    fn clear_keyframe_demotes_selected_keys_but_never_the_root_key() {
        let mut app = app_with_one_timeline_object(8);
        let layer_id = app.session.current_layer_id;
        app.state.project.q0rgs[0].layers[0]
            .explicit_keyframes
            .push(4);
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 3,
                target: Target::Asset(77),
                transform: Transform2D {
                    tx: 30.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            });
        app.session.current_frame = 4;
        app.session.timeline_selection = Some(TimelineSelection {
            anchor_layer_id: layer_id,
            anchor_frame: 0,
            focus_layer_id: layer_id,
            focus_frame: 4,
        });

        app.handle(&Context::default(), Action::ClearKeyframe);

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(layer.has_keyframe(0));
        assert!(!layer.has_keyframe(3));
        assert!(!layer.has_keyframe(4));
        assert_eq!(crate::render::active_placements_at(layer, 4).len(), 1);
    }

    #[test]
    fn remove_frame_cuts_the_selected_time_range_instead_of_only_the_tail() {
        let mut app = app_with_one_timeline_object(10);
        let layer_id = app.session.current_layer_id;
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 7,
                target: Target::Asset(77),
                transform: Transform2D {
                    tx: 70.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            });
        app.session.current_frame = 4;
        app.session.timeline_selection = Some(TimelineSelection {
            anchor_layer_id: layer_id,
            anchor_frame: 3,
            focus_layer_id: layer_id,
            focus_frame: 4,
        });

        app.handle(&Context::default(), Action::RemoveFrame);

        let q0rg = &app.state.project.q0rgs[0];
        assert_eq!(q0rg.frame_count, 8);
        assert!(q0rg.layers[0]
            .placements
            .iter()
            .any(|placement| placement.frame == 5 && placement.transform.tx == 70.0));
        assert_eq!(app.session.current_frame, 3);
    }

    #[test]
    fn removing_a_frame_range_is_undoable_as_one_operation() {
        let mut app = app_with_one_timeline_object(8);
        let before = app.state.project.clone();
        let layer_id = app.session.current_layer_id;
        app.session.timeline_selection = Some(TimelineSelection {
            anchor_layer_id: layer_id,
            anchor_frame: 2,
            focus_layer_id: layer_id,
            focus_frame: 4,
        });

        app.handle(&Context::default(), Action::RemoveFrame);
        assert_ne!(app.state.project, before);
        app.handle(&Context::default(), Action::Undo);

        assert_eq!(app.state.project, before);
    }

    #[test]
    fn bitmap_import_embeds_rgba_and_selects_library_asset() {
        use image::ImageEncoder;

        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(
                &[255, 0, 0, 255, 0, 255, 0, 128],
                2,
                1,
                image::ColorType::Rgba8,
            )
            .expect("encode test png");
        let path = std::env::temp_dir().join(format!(
            "q0editor-bitmap-import-{}-{}.png",
            std::process::id(),
            app_test_nonce()
        ));
        std::fs::write(&path, png).expect("write test png");
        let mut app = EditorApp::default();
        let before = app.state.project.assets.len();

        app.import_bitmap_from_path(&path);

        let _ = std::fs::remove_file(&path);
        assert_eq!(app.state.project.assets.len(), before + 1);
        let Asset::Bitmap(bitmap) = app.state.project.assets.last().expect("bitmap asset") else {
            panic!("import must create a bitmap asset");
        };
        assert_eq!((bitmap.width, bitmap.height), (2, 1));
        assert_eq!(*bitmap.rgba, vec![255, 0, 0, 255, 0, 255, 0, 128]);
        assert!(matches!(app.session.selection, Selection::Asset(id) if id == bitmap.asset_id));
        assert!(app.state.dirty);
    }

    #[test]
    fn clipboard_bitmap_paste_centres_display_object_on_stage_cursor() {
        let mut encoded = Vec::new();
        image::codecs::bmp::BmpEncoder::new(&mut encoded)
            .encode(
                &[
                    255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0, 255, 0, 255, 0, 255, 255, 32, 64,
                    96, 255, 255, 255,
                ],
                4,
                2,
                image::ColorType::Rgb8,
            )
            .expect("encode clipboard bmp fixture");

        let mut app = EditorApp {
            project_active: true,
            show_home: false,
            ..Default::default()
        };
        app.session.stage_cursor = Some(Vec2::new(300.0, 200.0));
        let before_assets = app.state.project.assets.len();
        app.paste_bitmap_from_clipboard(crate::system_clipboard::ClipboardBitmap { encoded });

        assert_eq!(app.state.project.assets.len(), before_assets + 1);
        let Asset::Bitmap(bitmap) = app
            .state
            .project
            .assets
            .last()
            .expect("clipboard bitmap asset")
        else {
            panic!("clipboard paste must create a bitmap asset");
        };
        assert_eq!((bitmap.width, bitmap.height), (4, 2));
        let layer = &app.state.project.q0rgs[0].layers[0];
        let placement = layer.placements.last().expect("clipboard bitmap placement");
        assert_eq!(placement.target, Target::Asset(bitmap.asset_id));
        assert!((placement.transform.tx - 298.0).abs() < 1.0e-6);
        assert!((placement.transform.ty - 199.0).abs() < 1.0e-6);
        assert!(matches!(
            app.session.selection,
            Selection::Placement {
                q0rg_id: 1,
                layer_id: 1,
                placement_idx
            } if placement_idx == layer.placements.len() - 1
        ));
        assert_eq!(app.session.status, "pasted bitmap from clipboard (4x2)");
        assert!(app.history.can_undo());
        q0s_format::v2::validate(&app.state.project).expect("clipboard bitmap paste remains valid");
    }
    #[test]
    fn physics_editor_stays_hidden_until_enabled() {
        assert!(!crate::settings::Settings::default().physics_enabled);
        let mut app = EditorApp::default();
        app.settings.physics_enabled = false;
        app.handle(&Context::default(), Action::TogglePhysics);
        assert!(
            !app.session.physics.open,
            "no window while the feature is off"
        );

        app.settings.physics_enabled = true;
        app.handle(&Context::default(), Action::TogglePhysics);
        assert!(app.session.physics.open);
        app.handle(&Context::default(), Action::TogglePhysics);
        assert!(!app.session.physics.open);
    }

    #[test]
    fn particle_system_stays_hidden_until_enabled() {
        assert!(!crate::settings::Settings::default().particles_enabled);
        let mut app = EditorApp::default();
        app.settings.particles_enabled = false;
        app.handle(&Context::default(), Action::ToggleParticles);
        assert!(!app.session.particles.open);
        app.settings.particles_enabled = true;
        app.handle(&Context::default(), Action::ToggleParticles);
        assert!(app.session.particles.open);
    }

    #[test]
    fn light_editor_stays_hidden_until_enabled() {
        assert!(!crate::settings::Settings::default().light_enabled);
        let mut app = EditorApp::default();
        app.settings.light_enabled = false;
        app.handle(&Context::default(), Action::ToggleLight);
        assert!(!app.session.lights.open);
        app.settings.light_enabled = true;
        app.handle(&Context::default(), Action::ToggleLight);
        assert!(app.session.lights.open);
    }

    #[test]
    fn project_tree_window_is_independent_from_settings_and_credits() {
        let mut app = EditorApp::default();
        app.session.show_settings = true;
        app.session.show_credits = true;
        assert!(!app.project_tree_open());

        app.handle(&Context::default(), Action::ToggleProjectTree);
        assert!(app.project_tree_open());
        assert!(app.session.show_settings);
        assert!(app.session.show_credits);

        app.handle(&Context::default(), Action::ToggleProjectTree);
        assert!(!app.project_tree_open());
        assert!(app.session.show_settings);
        assert!(app.session.show_credits);
    }

    #[test]
    fn credits_window_is_independent_from_settings_and_restarts_its_reveal() {
        let mut app = EditorApp::default();
        app.session.show_settings = true;
        app.session.show_credits = false;
        app.session.credits_opened_at = Instant::now() - Duration::from_secs(5);

        app.handle(&Context::default(), Action::ToggleCredits);
        assert!(app.session.show_credits);
        assert!(app.session.show_settings);
        assert!(app.session.credits_opened_at.elapsed() < Duration::from_secs(1));

        app.handle(&Context::default(), Action::ToggleCredits);
        assert!(!app.session.show_credits);
        assert!(app.session.show_settings);
    }

    #[test]
    fn q0enc_window_is_independent_from_settings_and_credits() {
        let mut app = EditorApp::default();
        app.session.show_settings = true;
        app.session.show_credits = true;

        app.handle(&Context::default(), Action::OpenQ0Enc);
        assert!(app.q0enc.open);
        assert!(app.session.show_settings);
        assert!(app.session.show_credits);
        assert_eq!(
            app.q0enc.source_q0rg_id,
            app.state.project.meta.entry_q0rg_id
        );
        assert_eq!(
            app.q0enc.width,
            u32::from(app.state.project.meta.stage_width)
        );
        assert_eq!(
            app.q0enc.height,
            u32::from(app.state.project.meta.stage_height)
        );

        app.handle(&Context::default(), Action::ToggleQ0Enc);
        assert!(!app.q0enc.open);
        assert!(app.session.show_settings);
        assert!(app.session.show_credits);
    }

    #[test]
    fn locking_a_mask_previews_it_and_hiding_it_only_stops_the_masking() {
        let ctx = Context::default();
        let mut app = EditorApp::default();
        app.handle(&ctx, Action::CreateProject(NewProjectSpec::default()));
        let q0rg_id = app.session.current_q0rg_id;
        let art = app.session.current_layer_id;
        app.handle(&ctx, Action::AddLayerMask);
        let mask = app.session.current_layer_id;
        assert_ne!(art, mask);
        app.handle(&ctx, Action::ToggleLayerLock(q0rg_id, mask));
        let preview = |project: &ProjectV2| project.layer_metadata(q0rg_id, mask).mask_preview;
        assert!(preview(&app.state.project));
        let bytes = q0s_format::v2::write(&app.state.project).expect("write q1s");
        let saved = q0s_format::v2::parse(&bytes).expect("read q1s");
        assert!(preview(&saved), "the preview is saved with the project");
        app.handle(&ctx, Action::ToggleLayerLock(q0rg_id, mask));
        assert!(!preview(&app.state.project));
        app.handle(&ctx, Action::ToggleMaskArtworkVisibility(q0rg_id, mask));
        assert!(
            preview(&app.state.project),
            "the preview can be on without the lock"
        );
        assert!(!app.state.project.layer_is_locked(q0rg_id, mask));
        app.handle(&ctx, Action::ToggleMaskArtworkVisibility(q0rg_id, mask));
        app.handle(&ctx, Action::ToggleLayerVisibility(q0rg_id, mask));
        assert!(!app.state.project.layer_is_visible(q0rg_id, mask));
        assert!(
            app.state.project.layer_is_visible(q0rg_id, art),
            "hiding a mask must not hide what it masks"
        );
        assert!(app
            .state
            .project
            .layer_clipping_masks(q0rg_id, art)
            .is_empty());
    }

    #[test]
    fn a_locked_fla_mask_opens_with_its_preview_on_and_stays_locked() {
        let root = std::env::temp_dir().join(format!(
            "q0editor-q0fla-mask-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).expect("create xfl fixture dir");
        let marker = root.join("masked.xfl");
        std::fs::write(&marker, b"PROXY-CS5").expect("write xfl marker");
        std::fs::write(
            root.join("DOMDocument.xml"),
            br#"<DOMDocument xmlns="http://ns.adobe.com/xfl/2008/" width="320" height="180" frameRate="24"><timelines><DOMTimeline name="Scene 1"><layers><DOMLayer name="Locked mask" layerType="mask" locked="true"><frames><DOMFrame index="0"/></frames></DOMLayer><DOMLayer name="Clipped" parentLayerIndex="0"><frames><DOMFrame index="0"/></frames></DOMLayer><DOMLayer name="Open mask" layerType="mask"><frames><DOMFrame index="0"/></frames></DOMLayer></layers></DOMTimeline></timelines></DOMDocument>"#,
        )
        .expect("write DOMDocument.xml");

        let mut app = EditorApp::default();
        let ctx = Context::default();
        assert!(app.open_from_path(&ctx, &marker));
        for _ in 0..100 {
            app.poll_fla_import(&ctx);
            if app.fla_import_job.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let q0rg = &app.state.project.q0rgs[0];
        let layer = |name: &str| {
            q0rg.layers
                .iter()
                .find(|layer| layer.name == name)
                .expect("imported layer")
                .layer_id
        };
        let (locked, open) = (layer("Locked mask"), layer("Open mask"));
        assert!(
            app.state
                .project
                .layer_metadata(q0rg.q0rg_id, locked)
                .locked
        );
        let preview = |layer_id| {
            app.state
                .project
                .layer_metadata(q0rg.q0rg_id, layer_id)
                .mask_preview
        };
        assert!(preview(locked));
        assert!(!preview(open));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    #[ignore = "set Q0EDITOR_GAME_FIXTURE to a local q1s with a scripted root and a library symbol"]
    fn editable_game_survives_symbol_edit_save_reopen_and_fast_preview() {
        let path = std::path::PathBuf::from(std::env::var_os("Q0EDITOR_GAME_FIXTURE").unwrap());
        let root = std::env::temp_dir().join(format!("q0editor-game-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let copy = root.join("test.q1s");
        let ctx = Context::default();
        let mut app = EditorApp::default();
        assert!(app.open_from_path(&ctx, &path), "{}", app.session.status);
        let stage = app.state.project.meta.entry_q0rg_id;
        let script = app
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == stage)
            .unwrap()
            .script
            .clone();
        assert!(!script.is_empty());
        let report =
            q0s_format::q0lang::runtime::Runtime::new().execute_source_with_budget(&script, 4096);
        assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
        let id = app
            .state
            .project
            .q0rgs
            .iter()
            .filter(|q| q.q0rg_id != stage)
            .max_by_key(|q| q.frame_count)
            .unwrap()
            .q0rg_id;
        app.enter_q0rg(id);
        assert_eq!(app.session.current_q0rg_id, id);
        let q = app
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q| q.q0rg_id == id)
            .unwrap();
        q.name.push_str(" edited");
        app.state.mark_dirty();
        assert!(app.save_to(&copy), "{}", app.session.status);
        let mut reopened = EditorApp::default();
        assert!(reopened.open_from_path(&ctx, &copy));
        assert_eq!(reopened.session.current_q0rg_id, stage);
        let project = reopened.state.project.clone();
        assert!(project
            .q0rgs
            .iter()
            .any(|q| q.q0rg_id == id && q.name.ends_with(" edited")));
        let bytes = crate::export::export_fast_preview_bytes(project, Some(&copy)).unwrap();
        let movie = q0s_format::parse_q0s_v2(&bytes).unwrap();
        assert!(movie
            .q0rgs
            .iter()
            .any(|q| q.q0rg_id == stage && q.script == script));
        if let Some(output) = std::env::var_os("Q0EDITOR_GAME_PREVIEW") {
            use std::io::Write;
            std::fs::File::create_new(output)
                .unwrap()
                .write_all(&bytes)
                .unwrap();
        }
        std::fs::remove_file(copy).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn quick_xfl_open_creates_an_unsaved_dirty_q1s_workspace() {
        let root = std::env::temp_dir().join(format!(
            "q0editor-q0fla-open-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).expect("create xfl fixture dir");
        let marker = root.join("animate-source.xfl");
        std::fs::write(&marker, b"PROXY-CS5").expect("write xfl marker");
        std::fs::write(
            root.join("DOMDocument.xml"),
            br#"<DOMDocument xmlns="http://ns.adobe.com/xfl/2008/" width="960" height="540" frameRate="25"><timelines><DOMTimeline name="Scene 1"><layers><DOMLayer name="Ink"><frames><DOMFrame index="0" duration="10"/></frames></DOMLayer></layers></DOMTimeline></timelines></DOMDocument>"#,
        )
        .expect("write DOMDocument.xml");

        let mut app = EditorApp::default();
        let ctx = Context::default();
        assert!(app.open_from_path(&ctx, &marker));
        for _ in 0..100 {
            app.poll_fla_import(&ctx);
            if app.fla_import_job.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.project_active);
        assert!(!app.show_home);
        assert!(
            app.state.file_path.is_none(),
            "quick import must not claim the source FLA/XFL as its q1s save path"
        );
        assert!(
            app.state.dirty,
            "imported project must immediately require a q1s save"
        );
        assert_eq!(app.state.project.meta.stage_width, 960);
        assert_eq!(app.state.project.meta.stage_height, 540);
        assert_eq!(app.state.project.meta.fps, 25);
        assert_eq!(app.state.project.q0rgs[0].frame_count, 10);
        assert_eq!(app.state.project.q0rgs[0].layers[0].name, "Ink");
        let active = app
            .document_tab_summaries()
            .into_iter()
            .find(|tab| tab.active)
            .expect("active imported tab");
        assert_eq!(active.title, "animate-source.q1s");
        assert!(active.dirty);
        assert!(app.state.title().contains("animate-source.q1s*"));
        assert!(!root.join("animate-source.q1s").exists());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn affine_decomposition_round_trips_composed_transform() {
        let parent = Transform2D {
            tx: 30.0,
            ty: -12.0,
            sx: 1.4,
            sy: 0.8,
            rotation: 0.35,
            skew_x: 0.2,
            skew_y: 0.0,
        };
        let child = Transform2D {
            tx: 9.0,
            ty: 5.0,
            sx: 0.7,
            sy: 1.2,
            rotation: -0.15,
            skew_x: -0.1,
            skew_y: 0.0,
        };
        let composed = Affine::compose(
            Affine::from_transform(parent),
            Affine::from_transform(child),
        );
        let decomposed = affine_to_transform(composed).expect("positive affine decomposition");
        let rebuilt = Affine::from_transform(decomposed);
        for point in [
            Vec2::new(0.0, 0.0),
            Vec2::new(20.0, -5.0),
            Vec2::new(-3.0, 11.0),
        ] {
            let expected = composed.apply(point);
            let actual = rebuilt.apply(point);
            assert!((expected.x - actual.x).abs() < 0.001);
            assert!((expected.y - actual.y).abs() < 0.001);
        }
    }

    #[test]
    fn affine_decomposition_round_trips_reflection() {
        let source = Transform2D {
            tx: 18.0,
            ty: -9.0,
            sx: -1.4,
            sy: 0.75,
            rotation: 0.31,
            skew_x: 0.16,
            skew_y: 0.0,
        };
        let affine = Affine::from_transform(source);
        let decomposed = affine_to_transform(affine).expect("reflection decomposition");
        let rebuilt = Affine::from_transform(decomposed);
        for point in [
            Vec2::new(0.0, 0.0),
            Vec2::new(20.0, -5.0),
            Vec2::new(-3.0, 11.0),
        ] {
            let expected = affine.apply(point);
            let actual = rebuilt.apply(point);
            assert!((expected.x - actual.x).abs() < 0.001);
            assert!((expected.y - actual.y).abs() < 0.001);
        }
    }

    #[test]
    fn trace_bitmap_swaps_the_bitmap_for_shapes_and_undo_brings_it_back() {
        // 4x4: blue, with the right-hand column red.
        let mut rgba = Vec::new();
        for _row in 0..4 {
            for column in 0..4 {
                rgba.extend(if column < 3 {
                    [30, 60, 200, 255]
                } else {
                    [220, 30, 40, 255]
                });
            }
        }
        let mut app = EditorApp::default();
        app.state
            .project
            .assets
            .push(Asset::Bitmap(q0s_format::v2::BitmapAsset {
                asset_id: 90,
                width: 4,
                height: 4,
                rgba: Arc::new(rgba),
            }));
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(90),
                transform: Transform2D {
                    tx: 100.0,
                    ty: 40.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            });
        app.session.selection = Selection::Placement {
            q0rg_id: 1,
            layer_id: 1,
            placement_idx: 0,
        };
        assert!(app.can_trace_bitmap_selection());

        let settings = crate::bitmap_trace::TraceSettings {
            min_area: 1,
            curve_fit: 0.0,
            ..Default::default()
        };
        app.handle(&Context::default(), Action::TraceBitmap(settings));

        let placements = &app.state.project.q0rgs[0].layers[0].placements;
        assert_eq!(placements.len(), 2, "one shape per colour");
        let Target::Asset(bottom_id) = placements[0].target else {
            panic!("the bottom shape is an asset");
        };
        let Some(Asset::Vector(bottom)) = app
            .state
            .project
            .assets
            .iter()
            .find(|asset| asset.id() == bottom_id)
        else {
            panic!("the bottom shape is a vector");
        };
        assert_eq!(
            bottom.fill.map(|fill| fill.b),
            Some(200),
            "blue at the bottom"
        );
        let left = bottom.paths[0]
            .anchors
            .iter()
            .map(|anchor| anchor.point.x)
            .fold(f32::MAX, f32::min);
        assert_eq!(left, 100.0, "baked where the bitmap stood");
        assert!(
            app.state
                .project
                .assets
                .iter()
                .any(|asset| asset.id() == 90),
            "the bitmap stays in the library"
        );

        app.handle(&Context::default(), Action::Undo);
        let restored = &app.state.project.q0rgs[0].layers[0].placements;
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].target, Target::Asset(90));
    }

    #[test]
    fn break_apart_transformed_vector_bakes_it_into_raw_graphics() {
        let mut app = EditorApp::default();
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 77,
            paths: vec![test_square(0.0, 20.0)],
            fill: Some(q0s_format::v2::Rgba {
                r: 1,
                g: 2,
                b: 3,
                a: 255,
            }),
            stroke: None,
        }));
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(77),
                transform: Transform2D {
                    tx: 50.0,
                    ty: 25.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            });
        #[cfg(feature = "appearance-mask-eraser")]
        let expected_glow = {
            app.state
                .project
                .asset_appearances
                .insert(77, test_glow_appearance());
            let Asset::Vector(source) = app
                .state
                .project
                .assets
                .iter()
                .find(|asset| asset.id() == 77)
                .unwrap()
            else {
                unreachable!()
            };
            let appearance = app.state.project.asset_appearances.get(&77).unwrap();
            crate::appearance::transform_surface(
                &crate::appearance::visible_material_surface_for_vector(source, Some(appearance)),
                Affine::from_transform(
                    app.state.project.q0rgs[0].layers[0].placements[0].transform,
                ),
            )
        };
        app.session.selection = Selection::Placement {
            q0rg_id: 1,
            layer_id: 1,
            placement_idx: 0,
        };

        app.handle(&Context::default(), Action::BreakApartSelection);

        let placement = &app.state.project.q0rgs[0].layers[0].placements[0];
        let Target::Asset(new_id) = placement.target else {
            panic!("raw asset");
        };
        assert_ne!(new_id, 77);
        assert_eq!(placement.transform, Transform2D::IDENTITY);
        assert!(matches!(
            app.session.selection,
            Selection::Path { .. } | Selection::Paths(_)
        ));
        let Asset::Vector(vector) = app
            .state
            .project
            .assets
            .iter()
            .find(|asset| asset.id() == new_id)
            .unwrap()
        else {
            unreachable!()
        };
        assert_eq!(vector.paths[0].anchors[0].point, Vec2::new(50.0, 25.0));
        #[cfg(feature = "appearance-mask-eraser")]
        {
            let appearance = app
                .state
                .project
                .asset_appearances
                .get(&new_id)
                .expect("break apart must preserve vector glow metadata");
            assert!(matches!(
                appearance.material,
                q0s_format::v2::VectorMaterial::SoftHalo { .. }
            ));
            let actual_glow =
                crate::appearance::visible_material_surface_for_vector(vector, Some(appearance));
            let mismatch = expected_glow.difference(&actual_glow).unsigned_area()
                + actual_glow.difference(&expected_glow).unsigned_area();
            assert!(
                mismatch < 0.01,
                "break apart changed the visible glow support: symmetric difference area={mismatch}"
            );
        }
        assert_eq!(
            app.state
                .project
                .assets
                .iter()
                .find(|asset| asset.id() == 77)
                .unwrap()
                .id(),
            77
        );
    }

    #[test]
    fn undoing_selected_placement_scale_keeps_the_object_selected() {
        let mut app = EditorApp::default();
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 77,
            paths: vec![test_square(0.0, 20.0)],
            fill: Some(q0s_format::v2::Rgba {
                r: 10,
                g: 20,
                b: 30,
                a: 255,
            }),
            stroke: None,
        }));
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(77),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            });
        app.session.selection = Selection::Placement {
            q0rg_id: 1,
            layer_id: 1,
            placement_idx: 0,
        };
        app.history.snapshot(&app.state.project);
        app.state.project.q0rgs[0].layers[0].placements[0]
            .transform
            .sx = 2.0;
        app.state.project.q0rgs[0].layers[0].placements[0]
            .transform
            .sy = 1.5;

        app.handle(&Context::default(), Action::Undo);

        assert_eq!(
            app.state.project.q0rgs[0].layers[0].placements[0].transform,
            Transform2D::IDENTITY,
        );
        assert_eq!(
            app.session.selection,
            Selection::Placement {
                q0rg_id: 1,
                layer_id: 1,
                placement_idx: 0,
            },
            "undoing a transform must not deselect the same display object",
        );
    }

    #[test]
    fn undoing_selected_raw_scale_keeps_the_path_selected() {
        let mut app = EditorApp::default();
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 77,
            paths: vec![test_square(0.0, 20.0)],
            fill: Some(q0s_format::v2::Rgba {
                r: 10,
                g: 20,
                b: 30,
                a: 255,
            }),
            stroke: None,
        }));
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(77),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            });
        let selected = PathRef {
            q0rg_id: 1,
            layer_id: 1,
            placement_idx: 0,
            path_idx: 0,
        };
        app.session.selection = Selection::Path {
            q0rg_id: selected.q0rg_id,
            layer_id: selected.layer_id,
            placement_idx: selected.placement_idx,
            path_idx: selected.path_idx,
        };
        app.history.snapshot(&app.state.project);
        let Asset::Vector(vector) = app
            .state
            .project
            .assets
            .iter_mut()
            .find(|asset| asset.id() == 77)
            .unwrap()
        else {
            unreachable!()
        };
        for anchor in &mut vector.paths[0].anchors {
            anchor.point.x *= 2.0;
            anchor.point.y *= 1.5;
            if let Some(handle) = &mut anchor.in_handle {
                handle.x *= 2.0;
                handle.y *= 1.5;
            }
            if let Some(handle) = &mut anchor.out_handle {
                handle.x *= 2.0;
                handle.y *= 1.5;
            }
        }

        app.handle(&Context::default(), Action::Undo);

        assert_eq!(
            app.session.selection,
            Selection::Path {
                q0rg_id: selected.q0rg_id,
                layer_id: selected.layer_id,
                placement_idx: selected.placement_idx,
                path_idx: selected.path_idx,
            },
            "undoing a raw geometry transform must keep the same path selected",
        );
        let Asset::Vector(restored) = app
            .state
            .project
            .assets
            .iter()
            .find(|asset| asset.id() == 77)
            .unwrap()
        else {
            unreachable!()
        };
        assert_eq!(restored.paths[0], test_square(0.0, 20.0));
    }
    #[test]
    fn undo_after_break_apart_does_not_reinterpret_path_selection_as_holes() {
        let mut app = EditorApp::default();
        let mut hole = test_square(5.0, 15.0);
        hole.anchors.reverse();
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 77,
            paths: vec![test_square(0.0, 20.0), hole],
            fill: Some(q0s_format::v2::Rgba {
                r: 20,
                g: 30,
                b: 40,
                a: 255,
            }),
            stroke: None,
        }));
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(77),
                transform: Transform2D {
                    tx: 50.0,
                    ty: 25.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            });
        app.session.selection = Selection::Placement {
            q0rg_id: 1,
            layer_id: 1,
            placement_idx: 0,
        };

        app.handle(&Context::default(), Action::BreakApartSelection);
        assert!(matches!(app.session.selection, Selection::Paths(_)));

        app.handle(&Context::default(), Action::Undo);

        assert!(
            matches!(
                app.session.selection,
                Selection::Placement {
                    q0rg_id: 1,
                    layer_id: 1,
                    placement_idx: 0,
                }
            ),
            "undo must return to the object selection, not keep path indices whose backing topology changed"
        );
        let restored = &app.state.project.q0rgs[0].layers[0].placements[0];
        assert_eq!(restored.target, Target::Asset(77));
        assert_eq!(restored.transform.tx, 50.0);
        assert_eq!(restored.transform.ty, 25.0);
    }

    #[test]
    fn break_apart_refuses_to_silently_destroy_instance_fx() {
        let mut app = EditorApp::default();
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 77,
            paths: vec![test_square(0.0, 20.0)],
            fill: Some(q0s_format::v2::Rgba {
                r: 20,
                g: 30,
                b: 40,
                a: 255,
            }),
            stroke: None,
        }));
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(77),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: q0s_format::v2::PlacementFx {
                    glow: Some(q0s_format::v2::GlowFx {
                        color: q0s_format::v2::Rgba {
                            r: 255,
                            g: 30,
                            b: 10,
                            a: 255,
                        },
                        radius_x: 10.0,
                        radius_y: 10.0,
                        strength: 1.25,
                        quality: 3,
                    }),
                    ..Default::default()
                },
            });
        app.session.selection = Selection::Placement {
            q0rg_id: 1,
            layer_id: 1,
            placement_idx: 0,
        };
        let before = app.state.project.clone();

        assert!(!app.can_break_apart_selection());
        app.handle(&Context::default(), Action::BreakApartSelection);

        assert_eq!(app.state.project, before);
        assert!(app.session.status.contains("FX"));
        assert!(app.session.status.contains("losslessly"));
    }

    #[test]
    fn break_apart_preserves_fx_on_lifted_child_placements() {
        let mut app = EditorApp::default();
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 77,
            paths: vec![test_square(0.0, 20.0)],
            fill: Some(q0s_format::v2::Rgba {
                r: 20,
                g: 30,
                b: 40,
                a: 255,
            }),
            stroke: None,
        }));
        app.state.project.q0rgs.push(Q0rg {
            q0rg_id: 2,
            name: "FX child".to_string(),
            frame_count: 1,
            script: String::new(),
            layers: vec![Layer {
                layer_id: 1,
                timeline_frame_count: None,
                name: "Art".to_string(),
                explicit_keyframes: Vec::new(),
                placements: vec![Placement {
                    pivot: None,
                    instance_id: 0,
                    frame: 0,
                    target: Target::Asset(77),
                    transform: Transform2D::IDENTITY,
                    tween: Tween::None,
                    fx: q0s_format::v2::PlacementFx {
                        blur: Some(q0s_format::v2::BlurFx {
                            radius_x: 6.0,
                            radius_y: 6.0,
                            quality: 3,
                        }),
                        ..Default::default()
                    },
                }],
            }],
        });
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Q0rg(2),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            });
        app.session.selection = Selection::Placement {
            q0rg_id: 1,
            layer_id: 1,
            placement_idx: 0,
        };
        let fx = app
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == 2)
            .unwrap()
            .layers[0]
            .placements[0]
            .fx;
        assert!(app.can_break_apart_selection());
        app.handle(&Context::default(), Action::BreakApartSelection);
        let lifted = &app.state.project.q0rgs[0].layers[0].placements[0];
        assert_eq!(lifted.target, Target::Asset(77));
        assert_eq!(lifted.fx, fx);
    }

    #[test]
    fn break_apart_q0rg_flattens_visible_vector_child_at_composed_pose() {
        let mut app = EditorApp::default();
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 77,
            paths: vec![test_square(0.0, 20.0)],
            fill: Some(q0s_format::v2::Rgba {
                r: 1,
                g: 2,
                b: 3,
                a: 255,
            }),
            stroke: None,
        }));
        app.state.project.q0rgs.push(Q0rg {
            q0rg_id: 2,
            name: "Child".to_string(),
            frame_count: 1,
            script: String::new(),
            layers: vec![Layer {
                layer_id: 1,
                timeline_frame_count: None,
                name: "Art".to_string(),
                explicit_keyframes: Vec::new(),
                placements: vec![Placement {
                    pivot: None,
                    instance_id: 0,
                    frame: 0,
                    target: Target::Asset(77),
                    transform: Transform2D {
                        tx: 10.0,
                        ty: 5.0,
                        ..Transform2D::IDENTITY
                    },
                    tween: Tween::None,
                    fx: Default::default(),
                }],
            }],
        });
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Q0rg(2),
                transform: Transform2D {
                    tx: 50.0,
                    ty: 20.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            });
        #[cfg(feature = "appearance-mask-eraser")]
        let expected_glow = {
            app.state
                .project
                .asset_appearances
                .insert(77, test_glow_appearance());
            let Asset::Vector(source) = app
                .state
                .project
                .assets
                .iter()
                .find(|asset| asset.id() == 77)
                .unwrap()
            else {
                unreachable!()
            };
            let appearance = app.state.project.asset_appearances.get(&77).unwrap();
            let composed = Affine::compose(
                Affine::from_transform(
                    app.state.project.q0rgs[0].layers[0].placements[0].transform,
                ),
                Affine::from_transform(
                    app.state.project.q0rgs[1].layers[0].placements[0].transform,
                ),
            );
            crate::appearance::transform_surface(
                &crate::appearance::visible_material_surface_for_vector(source, Some(appearance)),
                composed,
            )
        };
        app.session.selection = Selection::Placement {
            q0rg_id: 1,
            layer_id: 1,
            placement_idx: 0,
        };

        app.handle(&Context::default(), Action::BreakApartSelection);

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert_eq!(layer.placements.len(), 1);
        assert!(!matches!(layer.placements[0].target, Target::Q0rg(_)));
        assert_eq!(layer.placements[0].transform, Transform2D::IDENTITY);
        let Target::Asset(new_id) = layer.placements[0].target else {
            unreachable!()
        };
        let Asset::Vector(vector) = app
            .state
            .project
            .assets
            .iter()
            .find(|asset| asset.id() == new_id)
            .unwrap()
        else {
            unreachable!()
        };
        assert_eq!(vector.paths[0].anchors[0].point, Vec2::new(60.0, 25.0));
        #[cfg(feature = "appearance-mask-eraser")]
        {
            let appearance = app
                .state
                .project
                .asset_appearances
                .get(&new_id)
                .expect("symbol break apart must preserve child vector glow metadata");
            let actual_glow =
                crate::appearance::visible_material_surface_for_vector(vector, Some(appearance));
            let mismatch = expected_glow.difference(&actual_glow).unsigned_area()
                + actual_glow.difference(&expected_glow).unsigned_area();
            assert!(
                mismatch < 0.01,
                "symbol break apart changed the visible glow support: symmetric difference area={mismatch}"
            );
        }
        assert!(matches!(
            app.session.selection,
            Selection::Path { .. } | Selection::Paths(_)
        ));
    }

    #[test]
    fn placing_vector_from_library_reuses_the_existing_asset() {
        let mut app = EditorApp::default();
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 77,
            paths: vec![test_square(0.0, 20.0)],
            fill: Some(q0s_format::v2::Rgba {
                r: 10,
                g: 20,
                b: 30,
                a: 255,
            }),
            stroke: None,
        }));
        let asset_count_before = app.state.project.assets.len();
        let drop = Vec2::new(100.0, 80.0);

        app.handle(
            &Context::default(),
            Action::PlaceLibraryItemAt(LibraryItem::Asset(77), drop),
        );

        assert_eq!(
            app.state.project.assets.len(),
            asset_count_before,
            "placing a library vector must not create another library vector"
        );
        let layer = &app.state.project.q0rgs[0].layers[0];
        let placement = layer.placements.last().expect("placed vector instance");
        assert_eq!(placement.target, Target::Asset(77));
        assert!((placement.transform.tx - 90.0).abs() < 0.001);
        assert!((placement.transform.ty - 70.0).abs() < 0.001);
        assert!(matches!(
            app.session.selection,
            Selection::Placement {
                q0rg_id: 1,
                layer_id: 1,
                placement_idx: 0
            }
        ));
    }

    #[test]
    fn placing_bitmap_from_library_centres_it_under_drop_position() {
        let mut app = EditorApp::default();
        app.state
            .project
            .assets
            .push(Asset::Bitmap(q0s_format::v2::BitmapAsset {
                asset_id: 77,
                width: 20,
                height: 10,
                rgba: vec![255; 20 * 10 * 4].into(),
            }));
        let drop = q0s_format::v2::Vec2::new(100.0, 80.0);

        app.handle(
            &Context::default(),
            Action::PlaceLibraryItemAt(LibraryItem::Asset(77), drop),
        );

        let placement = app.state.project.q0rgs[0].layers[0]
            .placements
            .last()
            .expect("placed bitmap");
        assert_eq!(placement.target, Target::Asset(77));
        assert!((placement.transform.tx - 90.0).abs() < 0.001);
        assert!((placement.transform.ty - 75.0).abs() < 0.001);
        assert_eq!(placement.frame, app.session.current_frame);
    }

    #[test]
    fn shortening_over_content_waits_for_confirmation() {
        let mut app = EditorApp::default();
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 12,
                target: Target::Asset(1),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            });

        app.handle(&Context::default(), Action::SetQ0rgFrameCount(1, 8));

        assert_eq!(app.state.project.q0rgs[0].frame_count, 24);
        assert!(matches!(
            app.pending_frame_truncate,
            Some((1, 8, 1, 0, 0, 0))
        ));
        assert!(!app.state.dirty);
    }

    #[test]
    fn frame_label_add_rename_remove_is_validated_and_undoable() {
        let mut app = EditorApp::default();
        let ctx = Context::default();
        app.handle(&ctx, Action::SetFrameLabel(1, 3, Some(" intro ".into())));
        assert_eq!(app.state.project.runtime.frame_label(1, 3), Some("intro"));
        app.handle(&ctx, Action::SetFrameLabel(1, 5, Some("intro".into())));
        assert_eq!(app.state.project.runtime.frame_label(1, 5), None);
        assert!(app.session.status.contains("already exists"));
        app.handle(&ctx, Action::SetFrameLabel(1, 3, Some("ending".into())));
        assert_eq!(
            app.state.project.runtime.resolve_frame_label(1, "intro"),
            None
        );
        assert_eq!(
            app.state.project.runtime.resolve_frame_label(1, "ending"),
            Some(3)
        );
        app.handle(&ctx, Action::SetFrameLabel(1, 3, None));
        assert_eq!(app.state.project.runtime.frame_label(1, 3), None);
        app.handle(&ctx, Action::Undo);
        assert_eq!(app.state.project.runtime.frame_label(1, 3), Some("ending"));
        app.handle(&ctx, Action::Undo);
        assert_eq!(app.state.project.runtime.frame_label(1, 3), Some("intro"));
    }

    #[test]
    fn shortening_over_labels_waits_for_confirmation_then_removes_them() {
        let mut app = EditorApp::default();
        app.state
            .project
            .runtime
            .frame_labels
            .insert(q0s_format::v2::FrameLabelKey::new(1, 12), "outro".into());
        app.handle(&Context::default(), Action::SetQ0rgFrameCount(1, 8));
        assert!(app.pending_frame_truncate.is_some());
        assert_eq!(app.state.project.runtime.frame_label(1, 12), Some("outro"));
        app.apply_frame_count(1, 8);
        assert!(app.state.project.runtime.frame_labels.is_empty());
        app.handle(&Context::default(), Action::Undo);
        assert_eq!(app.state.project.runtime.frame_label(1, 12), Some("outro"));
    }

    #[test]
    fn preview_resolves_labels_in_current_symbol_and_reports_missing_targets() {
        let mut app = EditorApp::default();
        app.state
            .project
            .runtime
            .frame_labels
            .insert(q0s_format::v2::FrameLabelKey::new(1, 4), "intro".into());
        let mut budget = MAX_PREVIEW_FRAME_SCRIPT_TRANSITIONS;
        app.run_preview_q0lang_source_with_budget("gostop! \"intro\"", &mut budget);
        assert_eq!(app.session.current_frame, 4);
        assert!(!app.session.playing);
        assert!(app.session.preview_script_diagnostics.is_empty());
        app.run_preview_q0lang_source_with_budget("gorun! \"unknown\"", &mut budget);
        assert_eq!(app.session.current_frame, 4);
        assert!(!app.session.playing);
        assert!(app
            .session
            .preview_script_diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("unknown frame label")));
    }
    #[test]
    fn deleting_symbol_removes_instances_and_is_undoable() {
        let mut app = EditorApp::default();
        app.handle(&Context::default(), Action::AddQ0rg);
        assert!(app.state.project.q0rgs.iter().any(|q0rg| q0rg.q0rg_id == 2));
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Q0rg(2),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            });

        app.handle(
            &Context::default(),
            Action::DeleteLibraryItem(LibraryItem::Q0rg(2)),
        );
        assert_eq!(app.pending_q0rg_delete, Some((2, 1)));
        app.apply_q0rg_delete(2);

        assert!(!app.state.project.q0rgs.iter().any(|q0rg| q0rg.q0rg_id == 2));
        assert!(app.state.project.q0rgs[0].layers[0].placements.is_empty());
        q0s_format::v2::validate(&app.state.project).expect("project after symbol delete");

        app.handle(&Context::default(), Action::Undo);
        assert!(app.state.project.q0rgs.iter().any(|q0rg| q0rg.q0rg_id == 2));
        assert!(matches!(
            app.state.project.q0rgs[0].layers[0].placements[0].target,
            Target::Q0rg(2)
        ));
    }

    #[test]
    fn stage_symbol_cannot_be_deleted() {
        let mut app = EditorApp::default();
        app.handle(
            &Context::default(),
            Action::DeleteLibraryItem(LibraryItem::Q0rg(1)),
        );
        assert!(app.state.project.q0rgs.iter().any(|q0rg| q0rg.q0rg_id == 1));
        assert_eq!(app.session.status, "the stage symbol cannot be deleted");
    }

    #[test]
    fn deleting_the_starting_scene_keeps_a_valid_project_and_is_undoable() {
        let ctx = Context::default();
        let mut app = EditorApp::default();
        app.handle(&ctx, Action::AddScene);
        let scenes = app.state.project.scenes();
        let (first, next) = (&scenes[0], &scenes[1]);
        let project = &mut app.state.project;
        let camera = project.default_camera_state();
        project.runtime.camera.enabled = true;
        project.runtime.camera.insert_key(0, camera);
        for scene in &scenes {
            project
                .runtime
                .scene3d
                .setup_mut(
                    scene.q0rg_id,
                    project.meta.stage_width,
                    project.meta.stage_height,
                )
                .camera
                .enabled = true;
        }
        project.q0rgs[1].layers[0].push_placement(Placement {
            pivot: None,
            instance_id: 42,
            frame: 0,
            target: Target::Q0rg(first.q0rg_id),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx: Default::default(),
        });
        let instance = q0s_format::v2::InstanceKey::new(next.q0rg_id, 42);
        project
            .runtime
            .instance_names
            .insert(instance, "former_scene".into());
        app.handle(&ctx, Action::SwitchScene(first.scene_id));
        app.handle(&ctx, Action::OpenQ0Enc);
        app.handle(&ctx, Action::DeleteScene(first.scene_id));
        assert_eq!(app.pending_q0rg_delete.take(), Some((first.q0rg_id, 1)));
        app.apply_q0rg_delete(first.q0rg_id);
        let project = &app.state.project;
        assert_eq!(project.scenes(), vec![next.clone()]);
        assert_eq!(project.meta.entry_q0rg_id, next.q0rg_id);
        assert_eq!(app.session.current_q0rg_id, next.q0rg_id);
        assert_eq!(app.q0enc.starting_scene_q0rg_id, next.q0rg_id);
        assert!(project.q0rgs[0].layers[0].placements.is_empty());
        assert!(!project.runtime.instance_names.contains_key(&instance));
        assert!(project.runtime.scene3d.setup(first.q0rg_id).is_none());
        assert!(
            project
                .runtime
                .scene3d
                .setup(next.q0rg_id)
                .unwrap()
                .camera
                .enabled
        );
        assert_eq!(project.runtime.camera, Default::default());
        q0s_format::v2::validate(project).expect("valid project after deleting the starting scene");

        app.handle(&ctx, Action::DeleteScene(next.scene_id));
        assert!(app.pending_q0rg_delete.is_none());
        app.handle(&ctx, Action::Undo);
        assert_eq!(app.state.project.scenes(), scenes);
        assert_eq!(app.state.project.meta.entry_q0rg_id, first.q0rg_id);
        assert!(app.state.project.runtime.camera.has_keyframe(0));
        assert_eq!(
            app.state.project.runtime.instance_names[&instance],
            "former_scene"
        );
    }

    #[test]
    fn every_scene_has_its_own_camera() {
        let ctx = Context::default();
        let mut app = EditorApp::default();
        app.handle(&ctx, Action::AddScene);
        let scenes = app.state.project.scenes();
        let (first, second) = (scenes[0].q0rg_id, scenes[1].q0rg_id);
        assert_eq!(app.session.current_q0rg_id, second);
        assert!(app.state.project.is_scene_root(second));

        // Switch the second scene's camera on and key it.
        app.camera_mut().enabled = true;
        app.session.camera_track_selected = true;
        assert!(app.camera_track_is_selected(), "the camera is there");
        app.handle(&ctx, Action::InsertKeyframe);
        let project = &app.state.project;
        assert!(project.scene_camera(second).has_keyframe(0));
        assert!(
            !project.runtime.camera.enabled && project.runtime.camera.keys.is_empty(),
            "the first scene's camera is untouched"
        );
        assert!(project.camera_on(second) && !project.camera_on(first));

        let bytes = q0s_format::v2::write(project).expect("write q1s");
        let saved = q0s_format::v2::parse(&bytes).expect("read q1s");
        assert!(saved.scene_camera(second).has_keyframe(0), "saved");

        // With the first scene gone, the second starts the movie and keeps
        // its camera.
        let first_scene = scenes[0].scene_id;
        app.handle(&ctx, Action::DeleteScene(first_scene));
        if app.pending_q0rg_delete.take().is_some() {
            app.apply_q0rg_delete(first);
        }
        let project = &app.state.project;
        assert_eq!(project.meta.entry_q0rg_id, second);
        assert!(project.runtime.camera.has_keyframe(0));
        assert!(project.runtime.scene_cameras.is_empty());
        q0s_format::v2::validate(project).expect("valid after the first scene went");
    }

    #[test]
    fn layer_rename_and_depth_move_are_undoable() {
        let mut app = EditorApp::default();
        app.handle(&Context::default(), Action::AddLayer);
        assert_eq!(
            app.state.project.q0rgs[0]
                .layers
                .iter()
                .map(|layer| layer.layer_id)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );

        app.handle(
            &Context::default(),
            Action::RenameLayer(1, 2, "  Foreground  ".to_string()),
        );
        assert_eq!(app.state.project.q0rgs[0].layers[1].name, "Foreground");

        app.handle(&Context::default(), Action::MoveLayer(1, 1, -1));
        assert_eq!(
            app.state.project.q0rgs[0]
                .layers
                .iter()
                .map(|layer| layer.layer_id)
                .collect::<Vec<_>>(),
            vec![2, 1],
            "moving up in the front-to-back timeline must move later in render order"
        );
        q0s_format::v2::validate(&app.state.project).expect("moved layer project");

        app.handle(&Context::default(), Action::Undo);
        assert_eq!(
            app.state.project.q0rgs[0]
                .layers
                .iter()
                .map(|layer| layer.layer_id)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn folder_owns_contiguous_children_and_cannot_receive_keyframes_or_artwork() {
        let mut app = EditorApp::default();
        app.session.current_layer_id = 1;
        app.handle(&Context::default(), Action::AddLayerFolder);
        let folder_id = app.session.current_layer_id;
        assert_eq!(folder_id, 2);
        assert!(app.state.project.layer_is_folder(1, folder_id));

        app.handle(&Context::default(), Action::IndentLayer(1, 1));
        assert_eq!(app.state.project.layer_parent_folder(1, 1), Some(folder_id));

        app.session.current_layer_id = 1;
        app.handle(&Context::default(), Action::AddLayer);
        let second_child = app.session.current_layer_id;
        assert_eq!(
            app.state.project.layer_parent_folder(1, second_child),
            Some(folder_id)
        );
        assert_eq!(
            app.state.project.q0rgs[0]
                .layers
                .iter()
                .map(|layer| layer.layer_id)
                .collect::<Vec<_>>(),
            vec![1, second_child, folder_id]
        );

        app.handle(&Context::default(), Action::MoveLayer(1, 1, -1));
        assert_eq!(
            app.state.project.q0rgs[0]
                .layers
                .iter()
                .map(|layer| layer.layer_id)
                .collect::<Vec<_>>(),
            vec![second_child, 1, folder_id]
        );

        app.session.current_layer_id = folder_id;
        app.handle(&Context::default(), Action::InsertBlankKeyframe);
        let folder = app.state.project.q0rgs[0]
            .layers
            .iter()
            .find(|layer| layer.layer_id == folder_id)
            .unwrap();
        assert!(folder.explicit_keyframes.is_empty());
        assert!(folder.placements.is_empty());
        assert!(app.state.project.q0rgs[0]
            .layers
            .iter()
            .filter(|layer| layer.layer_id != folder_id)
            .all(|layer| layer.is_blank_keyframe(0)));
        assert!(crate::tools::materialize_layer_keyframe_for_edit(
            &mut app.state.project,
            1,
            folder_id,
            0,
        )
        .is_none());

        q0s_format::v2::validate(&app.state.project).expect("folder project");
        app.request_layer_delete(1, folder_id);
        assert_eq!(app.pending_layer_delete, Some((1, folder_id, 3, 2)));
        app.apply_layer_delete(1, folder_id);
        assert_eq!(app.state.project.q0rgs[0].layers.len(), 1);
        assert!(!app
            .state
            .project
            .layer_is_folder(1, app.state.project.q0rgs[0].layers[0].layer_id));
        q0s_format::v2::validate(&app.state.project).expect("folder deleted project");
    }

    #[test]
    fn drag_drop_moves_layers_between_folders_and_preserves_tree_order() {
        let mut app = EditorApp::default();
        app.state.project.q0rgs[0].layers = vec![
            Layer {
                layer_id: 1,
                timeline_frame_count: None,
                name: "a low".into(),
                explicit_keyframes: Vec::new(),
                placements: Vec::new(),
            },
            Layer {
                layer_id: 2,
                timeline_frame_count: None,
                name: "a high".into(),
                explicit_keyframes: Vec::new(),
                placements: Vec::new(),
            },
            Layer {
                layer_id: 10,
                timeline_frame_count: None,
                name: "folder a".into(),
                explicit_keyframes: Vec::new(),
                placements: Vec::new(),
            },
            Layer {
                layer_id: 3,
                timeline_frame_count: None,
                name: "b child".into(),
                explicit_keyframes: Vec::new(),
                placements: Vec::new(),
            },
            Layer {
                layer_id: 20,
                timeline_frame_count: None,
                name: "folder b".into(),
                explicit_keyframes: Vec::new(),
                placements: Vec::new(),
            },
            Layer {
                layer_id: 5,
                timeline_frame_count: None,
                name: "front".into(),
                explicit_keyframes: Vec::new(),
                placements: Vec::new(),
            },
        ];
        for folder_id in [10, 20] {
            app.state.project.layer_metadata.insert(
                LayerKey::new(1, folder_id),
                LayerMetadata {
                    kind: LayerKind::Folder,
                    parent_folder_id: None,
                    mask_layer_id: None,
                    collapsed: false,
                    hidden: false,
                    locked: false,
                    mask_preview: false,
                    raster: false,
                    fx: Default::default(),
                },
            );
        }
        for (child_id, folder_id) in [(1, 10), (2, 10), (3, 20)] {
            app.state.project.layer_metadata.insert(
                LayerKey::new(1, child_id),
                LayerMetadata {
                    kind: LayerKind::Normal,
                    parent_folder_id: Some(folder_id),
                    mask_layer_id: None,
                    collapsed: false,
                    hidden: false,
                    locked: false,
                    mask_preview: false,
                    raster: false,
                    fx: Default::default(),
                },
            );
        }

        app.handle(
            &Context::default(),
            Action::DropLayer(1, 2, LayerDropTarget::IntoFolder(20)),
        );

        assert_eq!(app.state.project.layer_parent_folder(1, 2), Some(20));
        assert_eq!(
            app.state.project.q0rgs[0]
                .layers
                .iter()
                .map(|layer| layer.layer_id)
                .collect::<Vec<_>>(),
            vec![1, 10, 3, 2, 20, 5]
        );
        q0s_format::v2::validate(&app.state.project).expect("cross-folder drag project");

        app.handle(
            &Context::default(),
            Action::DropLayer(
                1,
                3,
                LayerDropTarget::After {
                    layer_id: 3,
                    parent_folder_id: None,
                },
            ),
        );

        assert_eq!(app.state.project.layer_parent_folder(1, 3), None);
        assert_eq!(
            app.state.project.q0rgs[0]
                .layers
                .iter()
                .map(|layer| layer.layer_id)
                .collect::<Vec<_>>(),
            vec![1, 10, 3, 2, 20, 5]
        );
        q0s_format::v2::validate(&app.state.project).expect("outdented drag project");
    }

    #[test]
    fn nested_folders_can_be_created_moved_as_subtrees_and_cannot_form_cycles() {
        let mut app = EditorApp::default();
        app.handle(&Context::default(), Action::AddLayer);
        let outside_layer = app.session.current_layer_id;

        app.session.current_layer_id = 1;
        app.handle(&Context::default(), Action::AddLayerFolder);
        let outer_folder = app.session.current_layer_id;
        app.handle(&Context::default(), Action::AddLayerFolder);
        let inner_folder = app.session.current_layer_id;
        app.handle(&Context::default(), Action::AddLayer);
        let nested_leaf = app.session.current_layer_id;
        app.handle(
            &Context::default(),
            Action::DropLayer(1, nested_leaf, LayerDropTarget::IntoFolder(inner_folder)),
        );

        assert_eq!(
            app.state.project.layer_parent_folder(1, inner_folder),
            Some(outer_folder)
        );
        assert_eq!(
            app.state.project.layer_parent_folder(1, nested_leaf),
            Some(inner_folder)
        );
        assert_eq!(app.state.project.layer_folder_depth(1, nested_leaf), 2);
        q0s_format::v2::validate(&app.state.project).expect("created nested folder tree");

        app.handle(
            &Context::default(),
            Action::DropLayer(
                1,
                outer_folder,
                LayerDropTarget::Before {
                    layer_id: outside_layer,
                    parent_folder_id: None,
                },
            ),
        );
        assert_eq!(
            app.state.project.layer_parent_folder(1, inner_folder),
            Some(outer_folder)
        );
        assert_eq!(
            app.state.project.layer_parent_folder(1, nested_leaf),
            Some(inner_folder)
        );
        let outer_range = app
            .layer_row_block_range(1, outer_folder)
            .expect("outer subtree range");
        assert_eq!(outer_range.1 - outer_range.0, 3);
        q0s_format::v2::validate(&app.state.project).expect("moved nested folder subtree");

        let before_cycle_attempt = app.state.project.clone();
        app.handle(
            &Context::default(),
            Action::DropLayer(1, outer_folder, LayerDropTarget::IntoFolder(inner_folder)),
        );
        assert_eq!(app.state.project, before_cycle_attempt);
        q0s_format::v2::validate(&app.state.project).expect("cycle attempt rejected");
    }

    #[test]
    fn dragging_a_folder_moves_its_children_as_one_block_and_is_undoable() {
        let mut app = EditorApp::default();
        app.handle(&Context::default(), Action::AddLayerFolder);
        let folder_id = app.session.current_layer_id;
        app.handle(&Context::default(), Action::IndentLayer(1, 1));
        app.session.current_layer_id = folder_id;
        app.handle(&Context::default(), Action::AddLayer);
        let front_layer = app.session.current_layer_id;

        app.handle(
            &Context::default(),
            Action::DropLayer(
                1,
                folder_id,
                LayerDropTarget::Before {
                    layer_id: front_layer,
                    parent_folder_id: None,
                },
            ),
        );

        assert_eq!(
            app.state.project.q0rgs[0]
                .layers
                .iter()
                .map(|layer| layer.layer_id)
                .collect::<Vec<_>>(),
            vec![front_layer, 1, folder_id]
        );
        assert_eq!(app.state.project.layer_parent_folder(1, 1), Some(folder_id));
        q0s_format::v2::validate(&app.state.project).expect("folder drag project");

        app.handle(&Context::default(), Action::Undo);
        assert_eq!(
            app.state.project.q0rgs[0]
                .layers
                .iter()
                .map(|layer| layer.layer_id)
                .collect::<Vec<_>>(),
            vec![1, folder_id, front_layer]
        );
    }

    #[test]
    fn outdented_child_stays_below_the_folder_group() {
        let mut app = EditorApp::default();
        app.handle(&Context::default(), Action::AddLayerFolder);
        let folder_id = app.session.current_layer_id;
        app.handle(&Context::default(), Action::IndentLayer(1, 1));
        app.session.current_layer_id = 1;
        app.handle(&Context::default(), Action::AddLayer);
        let top_child = app.session.current_layer_id;

        app.handle(&Context::default(), Action::OutdentLayer(1, top_child));

        assert_eq!(app.state.project.layer_parent_folder(1, top_child), None);
        assert_eq!(
            app.state.project.q0rgs[0]
                .layers
                .iter()
                .map(|layer| layer.layer_id)
                .collect::<Vec<_>>(),
            vec![top_child, 1, folder_id]
        );
        q0s_format::v2::validate(&app.state.project).expect("outdented project");
    }

    #[test]
    fn delete_selection_removes_subselect_point_keeps_two_point_open_path_and_invalidates_render() {
        let mut app = EditorApp::default();
        let q0rg_id = app.state.project.q0rgs[0].q0rg_id;
        let layer_id = app.state.project.q0rgs[0].layers[0].layer_id;
        let asset_id = 61000;
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id,
            paths: vec![VPath {
                anchors: vec![
                    Anchor {
                        point: Vec2::new(0.0, 0.0),
                        in_handle: None,
                        out_handle: Some(Vec2::new(2.0, 50.0)),
                    },
                    Anchor {
                        point: Vec2::new(10.0, 0.0),
                        in_handle: None,
                        out_handle: None,
                    },
                    Anchor {
                        point: Vec2::new(20.0, 0.0),
                        in_handle: Some(Vec2::new(18.0, -50.0)),
                        out_handle: None,
                    },
                ],
                closed: false,
            }],
            fill: None,
            stroke: Some(q0s_format::v2::Stroke {
                color: q0s_format::v2::Rgba {
                    r: 10,
                    g: 20,
                    b: 30,
                    a: 255,
                },
                width: 2.0,
                cap: q0s_format::geom::CapShape::Round,
                join: q0s_format::geom::JoinShape::Bevel,
            }),
        }));
        app.state.project.q0rgs[0].layers[0].placements = vec![Placement {
            pivot: None,
            instance_id: 0,
            frame: 0,
            target: Target::Asset(asset_id),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx: Default::default(),
        }];
        app.session.current_q0rg_id = q0rg_id;
        app.session.current_layer_id = layer_id;
        app.session.current_frame = 0;

        let ctx = Context::default();
        let rect = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(200.0, 100.0));
        let view = crate::render::StageView {
            origin: egui::pos2(20.0, 20.0),
            scale: 1.0,
            stage_rect: rect,
            edit_transform: q0s_format::transform::Affine::IDENTITY,
        };
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(rect),
                ..Default::default()
            },
            |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::new(
                    egui::Order::Middle,
                    egui::Id::new("subselect-delete-cache-before"),
                ));
                crate::render::render_stage(
                    &painter,
                    &app.state.project,
                    q0rg_id,
                    0,
                    &view,
                    &mut app.textures,
                    ctx,
                );
            },
        );
        let builds_before = app.textures.vector_render_geometry_build_count();
        assert_eq!(builds_before, 1);

        app.session.selection = Selection::SubselectPoints {
            path: PathRef {
                q0rg_id,
                layer_id,
                placement_idx: 0,
                path_idx: 0,
            },
            anchor_indices: vec![1],
            bounds_min: Vec2::new(10.0, 0.0),
            bounds_max: Vec2::new(10.0, 0.0),
        };
        app.handle(&ctx, Action::DeleteSelection);

        let path = match app
            .state
            .project
            .assets
            .iter()
            .find(|asset| asset.id() == asset_id)
            .unwrap()
        {
            Asset::Vector(vector) => &vector.paths[0],
            _ => unreachable!(),
        };
        assert_eq!(path.anchors.len(), 2);
        assert_eq!(path.anchors[0].point, Vec2::new(0.0, 0.0));
        assert_eq!(path.anchors[1].point, Vec2::new(20.0, 0.0));
        assert_eq!(path.anchors[0].out_handle, None);
        assert_eq!(path.anchors[1].in_handle, None);
        assert!(matches!(app.session.selection, Selection::None));
        q0s_format::v2::validate(&app.state.project).expect("two-point open path remains valid");

        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(rect),
                ..Default::default()
            },
            |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::new(
                    egui::Order::Middle,
                    egui::Id::new("subselect-delete-cache-after"),
                ));
                crate::render::render_stage(
                    &painter,
                    &app.state.project,
                    q0rg_id,
                    0,
                    &view,
                    &mut app.textures,
                    ctx,
                );
            },
        );
        assert_eq!(
            app.textures.vector_render_geometry_build_count(),
            builds_before + 1,
            "Delete mutated authored anchors but left the stale vector render cache warm"
        );
    }

    #[test]
    fn delete_selection_routes_library_symbol_through_symbol_delete() {
        let mut app = EditorApp::default();
        app.handle(&Context::default(), Action::AddQ0rg);
        app.session.selection = Selection::Q0rg(2);

        app.handle(&Context::default(), Action::DeleteSelection);

        assert!(!app.state.project.q0rgs.iter().any(|q0rg| q0rg.q0rg_id == 2));
        assert!(matches!(app.session.selection, Selection::None));
    }

    #[test]
    fn timeline_range_delete_never_creates_keys_on_folder_rows() {
        let mut app = EditorApp::default();
        app.handle(&Context::default(), Action::AddLayerFolder);
        let folder_id = app.session.current_layer_id;
        app.session.current_layer_id = 1;
        app.handle(&Context::default(), Action::AddLayer);
        let front_layer = app.session.current_layer_id;
        app.session.timeline_selection = Some(crate::state::TimelineSelection {
            anchor_layer_id: 1,
            anchor_frame: 0,
            focus_layer_id: front_layer,
            focus_frame: 1,
        });

        app.handle(&Context::default(), Action::DeleteSelection);

        let folder = app.state.project.q0rgs[0]
            .layers
            .iter()
            .find(|layer| layer.layer_id == folder_id)
            .unwrap();
        assert!(folder.explicit_keyframes.is_empty());
        assert!(folder.placements.is_empty());
        assert!(app.state.project.q0rgs[0]
            .layers
            .iter()
            .filter(|layer| layer.layer_id != folder_id)
            .all(|layer| layer.is_blank_keyframe(0)));
        q0s_format::v2::validate(&app.state.project).expect("timeline delete with folder");
    }

    #[test]
    fn q0v_file_import_creates_a_named_embedded_library_asset() {
        let path = std::env::temp_dir().join(format!(
            "СЂРµС„РµСЂРµРЅСЃ РІРёРґРµРѕ СЃ РїСЂРѕР±РµР»РѕРј-{}.q0v",
            app_test_nonce()
        ));
        std::fs::write(&path, test_q0v_bytes(24, 2)).expect("write q0v fixture");
        let mut app = EditorApp::default();

        app.handle(
            &Context::default(),
            Action::ImportMediaFromPath(path.clone()),
        );
        for _ in 0..100 {
            app.poll_media_import();
            if app.media_import_job.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.media_import_job.is_none(), "q0v import worker finished");

        let imported = app
            .state
            .project
            .assets
            .iter()
            .find_map(|asset| match asset {
                Asset::Q0v(video) => Some(video),
                _ => None,
            })
            .expect("imported q0v asset");
        let imported_name = app
            .state
            .project
            .asset_names
            .get(&imported.asset_id)
            .expect("imported q0v name");
        assert!(imported_name.starts_with("СЂРµС„РµСЂРµРЅСЃ РІРёРґРµРѕ СЃ РїСЂРѕР±РµР»РѕРј-"));
        assert!(!imported_name.ends_with(".q0v"));
        assert!(matches!(
            app.session.selection,
            Selection::Asset(id) if id == imported.asset_id
        ));
        q0s_format::v2::validate(&app.state.project).expect("imported q0v project");
        std::fs::remove_file(path).expect("cleanup q0v fixture");
    }

    #[test]
    fn audio_only_library_item_cannot_be_placed_on_stage() {
        let mut app = EditorApp::default();
        app.state.project.assets.push(Asset::Q0v(Q0vAsset {
            asset_id: 77,
            bytes: (test_audio_q0v_bytes(48_000, 4_800)).into(),
        }));
        let before: usize = app.state.project.q0rgs[0]
            .layers
            .iter()
            .map(|layer| layer.placements.len())
            .sum();
        app.handle(
            &Context::default(),
            Action::PlaceLibraryItemAt(LibraryItem::Asset(77), Vec2::new(120.0, 80.0)),
        );
        let after: usize = app.state.project.q0rgs[0]
            .layers
            .iter()
            .map(|layer| layer.placements.len())
            .sum();
        assert_eq!(after, before, "audio must never become a stage object");
        assert!(matches!(app.session.selection, Selection::None));
        assert!(app.session.status.contains("timeline"));
    }

    #[test]
    fn audio_timeline_drop_stays_on_target_layer_and_starts_on_a_blank_key() {
        let mut app = EditorApp::default();
        app.state.project.meta.fps = 24;
        app.state.project.q0rgs[0].frame_count = 4;
        app.state.project.q0rgs[0].layers[0]
            .explicit_keyframes
            .clear();
        app.state.project.assets.push(Asset::Q0v(Q0vAsset {
            asset_id: 77,
            bytes: (test_audio_q0v_bytes(48_000, 48_000)).into(),
        }));
        let layer_count_before = app.state.project.q0rgs[0].layers.len();

        app.handle(
            &Context::default(),
            Action::PlaceLibraryItemOnTimeline(LibraryItem::Asset(77), 1, 2),
        );

        assert_eq!(app.state.project.q0rgs[0].layers.len(), layer_count_before);
        let layer = &app.state.project.q0rgs[0].layers[0];
        assert_eq!(layer.layer_id, 1);
        assert!(layer.placements.is_empty());
        assert_eq!(layer.explicit_keyframes, vec![2]);
        assert!(layer.is_blank_keyframe(2));
        assert_eq!(app.state.project.audio_clips.len(), 1);
        let clip = app.state.project.audio_clips[0];
        assert_eq!(clip.q0rg_id, 1);
        assert_eq!(clip.layer_id, 1);
        assert_eq!(clip.start_frame, 2);
        assert_eq!(clip.asset_id, 77);
        assert!(matches!(app.session.selection, Selection::None));
        assert_eq!(
            app.session.timeline_selection,
            Some(crate::state::TimelineSelection::single(1, 2))
        );
        // Animate-style: dropping a long sound never stretches the timeline;
        // it plays as far as the timeline currently reaches and expands automatically
        // when the timeline grows.
        assert_eq!(app.state.project.q0rgs[0].frame_count, 4);
        assert_eq!(
            q0s_format::v2::audio_clip_end_frame(&app.state.project, clip),
            Some(4)
        );
        q0s_format::v2::validate(&app.state.project).expect("audio timeline project");
        app.state.project.q0rgs[0].frame_count = 30;
        assert_eq!(
            q0s_format::v2::audio_clip_end_frame(&app.state.project, clip),
            Some(26)
        );
    }

    #[test]
    fn audio_timeline_range_splits_at_a_keyframe_and_stops_at_a_blank_keyframe() {
        let mut app = EditorApp::default();
        app.state.project.meta.fps = 24;
        app.state.project.q0rgs[0].frame_count = 30;
        app.state.project.q0rgs[0].layers[0]
            .explicit_keyframes
            .clear();
        app.state.project.assets.push(Asset::Q0v(Q0vAsset {
            asset_id: 77,
            bytes: (test_audio_q0v_bytes(48_000, 48_000)).into(),
        }));
        app.handle(
            &Context::default(),
            Action::PlaceLibraryItemOnTimeline(LibraryItem::Asset(77), 1, 2),
        );

        app.session.current_layer_id = 1;
        app.session.current_frame = 8;
        app.session.timeline_selection = Some(crate::state::TimelineSelection::single(1, 8));
        app.handle(&Context::default(), Action::InsertKeyframe);
        app.handle(&Context::default(), Action::InsertBlankKeyframe);

        // F6 splits the pure-audio clip at frame 8 preserving source position;
        // F7 on the next frame stops the second clip cleanly.
        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(layer.placements.is_empty(), "audio keys hold no artwork");
        let clips = &app.state.project.audio_clips;
        assert_eq!(clips.len(), 2);
        assert_eq!(
            (clips[0].start_frame, clips[0].duration_frames),
            (2, Some(6))
        );
        assert_eq!(
            (clips[1].start_frame, clips[1].duration_frames),
            (8, Some(1))
        );
        assert_eq!(clips[1].source_offset_samples, 12_000);
        assert!(app.session.status.contains("audio stopped"));
        q0s_format::v2::validate(&app.state.project).expect("audio keyframe project");
    }

    #[test]
    fn frame_clipboard_paste_coexists_with_audio_on_the_same_layer() {
        let mut app = app_with_one_timeline_object(30);
        app.state.project.q0rgs[0].layers.push(Layer {
            layer_id: 2,
            timeline_frame_count: None,
            name: "audio row".to_string(),
            explicit_keyframes: Vec::new(),
            placements: Vec::new(),
        });
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 77,
            paths: vec![test_square(0.0, 20.0)],
            fill: None,
            stroke: None,
        }));
        app.state.project.assets.push(Asset::Q0v(Q0vAsset {
            asset_id: 78,
            bytes: (test_audio_q0v_bytes(48_000, 48_000)).into(),
        }));
        app.handle(
            &Context::default(),
            Action::PlaceLibraryItemOnTimeline(LibraryItem::Asset(78), 2, 2),
        );

        app.session.current_layer_id = 1;
        app.session.current_frame = 0;
        app.session.timeline_selection = Some(TimelineSelection::single(1, 0));
        app.handle(&Context::default(), Action::CopySelection);

        app.session.current_layer_id = 2;
        app.session.current_frame = 8;
        app.session.timeline_selection = Some(TimelineSelection::single(2, 8));
        app.handle(&Context::default(), Action::Paste);

        // Pasting visual keyframes onto a layer with audio keeps the sound playing
        // uninterrupted alongside the artwork.
        let audio_layer = app.state.project.q0rgs[0]
            .layers
            .iter()
            .find(|layer| layer.layer_id == 2)
            .expect("audio layer");
        assert_eq!(audio_layer.placements.len(), 1);
        assert_eq!(audio_layer.placements[0].frame, 8);
        assert_eq!(app.state.project.audio_clips.len(), 1);
        let clip = crate::audio::audio_clip_ref(&app.state.project, 0).expect("audio clip");
        assert_eq!((clip.start_frame, clip.end_frame_exclusive), (2, 26));
        q0s_format::v2::validate(&app.state.project).expect("audio clipboard project");

        // Artwork can also be pasted directly onto the sound's start frame.
        app.session.current_frame = 2;
        app.session.timeline_selection = Some(TimelineSelection::single(2, 2));
        app.handle(&Context::default(), Action::Paste);
        let audio_layer = app.state.project.q0rgs[0]
            .layers
            .iter()
            .find(|layer| layer.layer_id == 2)
            .expect("audio layer");
        assert!(audio_layer.placements.iter().any(|p| p.frame == 2));
        q0s_format::v2::validate(&app.state.project)
            .expect("audio and artwork share frame cleanly");
    }

    #[test]
    fn remove_frame_columns_shift_or_remove_timeline_audio_clips_safely() {
        let mut app = EditorApp::default();
        app.state.project.meta.fps = 24;
        app.state.project.q0rgs[0].frame_count = 60;
        app.state.project.q0rgs[0].layers[0]
            .explicit_keyframes
            .clear();
        app.state.project.assets.push(Asset::Q0v(Q0vAsset {
            asset_id: 77,
            bytes: (test_audio_q0v_bytes(48_000, 48_000)).into(),
        }));
        app.handle(
            &Context::default(),
            Action::PlaceLibraryItemOnTimeline(LibraryItem::Asset(77), 1, 20),
        );
        assert_eq!(app.state.project.audio_clips[0].start_frame, 20);

        app.session.timeline_selection = Some(TimelineSelection {
            anchor_layer_id: 1,
            anchor_frame: 2,
            focus_layer_id: 1,
            focus_frame: 4,
        });
        app.session.current_frame = 4;
        app.handle(&Context::default(), Action::RemoveFrame);
        assert_eq!(app.state.project.audio_clips.len(), 1);
        assert_eq!(app.state.project.audio_clips[0].start_frame, 17);
        q0s_format::v2::validate(&app.state.project).expect("shifted audio clip project");

        app.session.timeline_selection = Some(TimelineSelection {
            anchor_layer_id: 1,
            anchor_frame: 18,
            focus_layer_id: 1,
            focus_frame: 19,
        });
        app.session.current_frame = 19;
        app.handle(&Context::default(), Action::RemoveFrame);
        assert!(app.state.project.audio_clips.is_empty());
        q0s_format::v2::validate(&app.state.project).expect("cut audio clip project");
    }

    #[test]
    fn q0v_timeline_drop_creates_an_independent_finite_video_layer() {
        let mut app = EditorApp::default();
        app.state.project.meta.fps = 20;
        app.state.project.q0rgs[0].frame_count = 20;
        app.state.project.assets.push(Asset::Q0v(Q0vAsset {
            asset_id: 77,
            bytes: (test_q0v_bytes(10, 4)).into(),
        }));
        app.state
            .project
            .asset_names
            .insert(77, "reference video".to_string());
        let original_layer = app.state.project.q0rgs[0].layers[0].clone();

        app.handle(
            &Context::default(),
            Action::PlaceLibraryItemOnTimeline(LibraryItem::Asset(77), 1, 3),
        );

        assert_eq!(app.state.project.q0rgs[0].layers.len(), 2);
        assert_eq!(app.state.project.q0rgs[0].layers[0], original_layer);
        let video_layer = app.state.project.q0rgs[0]
            .layers
            .iter()
            .find(|layer| layer.layer_id != 1)
            .expect("dedicated video layer");
        assert_eq!(video_layer.name, "reference video");
        assert_eq!(video_layer.placements.len(), 1);
        assert_eq!(video_layer.placements[0].frame, 3);
        assert_eq!(video_layer.placements[0].target, Target::Asset(77));
        assert!(video_layer.is_blank_keyframe(11));
        assert_eq!(app.state.project.q0rgs[0].frame_count, 20);
        assert!(matches!(
            app.session.selection,
            Selection::Placement {
                layer_id,
                placement_idx: 0,
                ..
            } if layer_id == video_layer.layer_id
        ));
        q0s_format::v2::validate(&app.state.project).expect("q0v timeline drop project");
    }

    #[test]
    fn q0v_timeline_drop_extends_a_short_scene_to_the_clip_end() {
        let mut app = EditorApp::default();
        app.state.project.meta.fps = 24;
        app.state.project.q0rgs[0].frame_count = 2;
        app.state.project.assets.push(Asset::Q0v(Q0vAsset {
            asset_id: 77,
            bytes: (test_q0v_bytes(24, 5)).into(),
        }));

        app.handle(
            &Context::default(),
            Action::PlaceLibraryItemOnTimeline(LibraryItem::Asset(77), 1, 1),
        );

        assert_eq!(app.state.project.q0rgs[0].frame_count, 6);
        let video_layer = app.state.project.q0rgs[0]
            .layers
            .iter()
            .find(|layer| layer.layer_id != 1)
            .expect("video layer");
        assert!(video_layer.explicit_keyframes.is_empty());
        q0s_format::v2::validate(&app.state.project).expect("extended q0v scene");
    }
    #[test]
    fn layer_visibility_and_lock_actions_persist_state_and_protect_frame_edits() {
        let mut app = EditorApp::default();
        let q0rg_id = app.session.current_q0rg_id;
        let layer_id = app.session.current_layer_id;

        assert!(app.state.project.layer_is_visible(q0rg_id, layer_id));
        assert!(!app.state.project.layer_is_locked(q0rg_id, layer_id));

        app.handle(
            &Context::default(),
            Action::ToggleLayerVisibility(q0rg_id, layer_id),
        );
        assert!(app.state.project.layer_metadata(q0rg_id, layer_id).hidden);
        assert!(!app.state.project.layer_is_visible(q0rg_id, layer_id));

        app.handle(
            &Context::default(),
            Action::ToggleLayerVisibility(q0rg_id, layer_id),
        );
        assert!(app.state.project.layer_is_visible(q0rg_id, layer_id));

        app.handle(
            &Context::default(),
            Action::ToggleLayerLock(q0rg_id, layer_id),
        );
        assert!(app.state.project.layer_is_locked(q0rg_id, layer_id));
        // A lock keeps the artwork safe, not the frames: keyframes still go
        // in and out, as in Animate.
        app.session.current_frame = 3;
        app.handle(&Context::default(), Action::InsertBlankKeyframe);
        assert!(app.state.project.q0rgs[0].layers[0].has_keyframe(3));
        app.handle(&Context::default(), Action::ClearKeyframe);
        assert!(!app.state.project.q0rgs[0].layers[0].has_keyframe(3));
        // Only a room layer this editor may only watch refuses them.
        q0s_format::v2::set_read_only_layers(Some(std::sync::Arc::new(
            [(q0rg_id, layer_id)].into_iter().collect(),
        )));
        let before = app.state.project.clone();
        app.handle(&Context::default(), Action::InsertBlankKeyframe);
        q0s_format::v2::set_read_only_layers(None);
        assert_eq!(
            app.state.project, before,
            "a watched room layer refuses frame edits"
        );
        assert_eq!(app.session.status, ROOM_READ_ONLY);

        app.handle(
            &Context::default(),
            Action::ToggleLayerLock(q0rg_id, layer_id),
        );
        assert!(!app.state.project.layer_is_locked(q0rg_id, layer_id));
    }

    fn preview_runtime_var(app: &EditorApp, name: &str) -> Option<String> {
        app.session
            .preview_q0lang_runtime
            .vars
            .get(name)
            .map(|value| value.display_lossy())
    }

    #[test]
    fn editor_preview_runs_frame_zero_after_runtime_init() {
        let mut app = EditorApp::default();
        app.state
            .project
            .runtime
            .frame_scripts
            .push(q0s_format::v2::FrameScript {
                q0rg_id: 1,
                layer_id: 1,
                frame: 0,
                source: "init = 7\n".into(),
            });
        app.initialize_preview_q0lang_if_needed();
        assert_eq!(preview_runtime_var(&app, "init").as_deref(), Some("7"));
        assert_eq!(app.session.preview_frame_script_entries, 1);
    }

    #[test]
    fn editor_scrub_does_not_execute_frame_code() {
        let mut app = EditorApp::default();
        app.state
            .project
            .runtime
            .frame_scripts
            .push(q0s_format::v2::FrameScript {
                q0rg_id: 1,
                layer_id: 1,
                frame: 5,
                source: "scrubbed = 1\n".into(),
            });
        app.initialize_preview_q0lang_if_needed();
        app.go_to_frame(5);
        assert_eq!(app.session.current_frame, 5);
        assert!(preview_runtime_var(&app, "scrubbed").is_none());
    }

    #[test]
    fn editor_playback_executes_each_entered_frame_script() {
        let mut app = EditorApp::default();
        app.state
            .project
            .runtime
            .frame_scripts
            .push(q0s_format::v2::FrameScript {
                q0rg_id: 1,
                layer_id: 1,
                frame: 1,
                source: "entered = 1\n".into(),
            });
        app.session.playing = true;
        app.initialize_preview_q0lang_if_needed();
        app.session.last_tick = Instant::now() - Duration::from_secs_f32(1.1 / 24.0);
        app.tick_playback();
        assert_eq!(app.session.current_frame, 1);
        assert_eq!(preview_runtime_var(&app, "entered").as_deref(), Some("1"));
    }

    #[test]
    fn editor_runtime_goto_executes_destination_and_skips_intermediate_scripts() {
        let mut app = EditorApp::default();
        app.state.project.runtime.frame_scripts.extend([
            q0s_format::v2::FrameScript {
                q0rg_id: 1,
                layer_id: 1,
                frame: 1,
                source: "gorun! 3\n".into(),
            },
            q0s_format::v2::FrameScript {
                q0rg_id: 1,
                layer_id: 1,
                frame: 2,
                source: "middle = 1\n".into(),
            },
            q0s_format::v2::FrameScript {
                q0rg_id: 1,
                layer_id: 1,
                frame: 3,
                source: "destination = 1\n".into(),
            },
        ]);
        let mut budget = MAX_PREVIEW_FRAME_SCRIPT_TRANSITIONS;
        app.preview_runtime_transition_to_frame(1, &mut budget);
        assert_eq!(app.session.current_frame, 3);
        assert!(preview_runtime_var(&app, "middle").is_none());
        assert_eq!(
            preview_runtime_var(&app, "destination").as_deref(),
            Some("1")
        );
    }

    #[test]
    fn editor_preview_self_jump_stops_at_transition_budget() {
        let mut app = EditorApp::default();
        app.state
            .project
            .runtime
            .frame_scripts
            .push(q0s_format::v2::FrameScript {
                q0rg_id: 1,
                layer_id: 1,
                frame: 1,
                source: "gorun! 1\n".into(),
            });
        let mut budget = MAX_PREVIEW_FRAME_SCRIPT_TRANSITIONS;
        app.preview_runtime_transition_to_frame(1, &mut budget);
        assert_eq!(app.session.current_frame, 1);
        assert!(app
            .session
            .preview_script_diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("transition budget exceeded")));
    }

    #[test]
    fn editor_preview_orders_same_frame_scripts_by_layer() {
        let mut app = EditorApp::default();
        app.state.project.q0rgs[0].layers.push(Layer {
            layer_id: 2,
            timeline_frame_count: None,
            name: "second".into(),
            explicit_keyframes: Vec::new(),
            placements: Vec::new(),
        });
        app.state.project.runtime.frame_scripts.extend([
            q0s_format::v2::FrameScript {
                q0rg_id: 1,
                layer_id: 2,
                frame: 1,
                source: "order = 2\n".into(),
            },
            q0s_format::v2::FrameScript {
                q0rg_id: 1,
                layer_id: 1,
                frame: 1,
                source: "order = 1\n".into(),
            },
        ]);
        let mut budget = MAX_PREVIEW_FRAME_SCRIPT_TRANSITIONS;
        app.preview_runtime_transition_to_frame(1, &mut budget);
        assert_eq!(preview_runtime_var(&app, "order").as_deref(), Some("2"));
    }

    #[test]
    fn camera_f6_tween_delete_and_undo_never_mutate_artwork_layers() {
        let mut app = EditorApp::default();
        let ctx = Context::default();
        let artwork_before = app.state.project.q0rgs.clone();
        app.state.project.runtime.camera.enabled = true;
        app.session.camera_track_selected = true;

        app.handle(&ctx, Action::InsertKeyframe);
        assert!(app.state.project.runtime.camera.has_keyframe(0));

        app.session.current_frame = 10;
        app.handle(&ctx, Action::InsertKeyframe);
        assert!(app.state.project.runtime.camera.has_keyframe(10));

        app.session.current_frame = 5;
        app.handle(&ctx, Action::CreateMotionTween);
        let source = app
            .state
            .project
            .runtime
            .camera
            .keys
            .iter()
            .find(|key| key.frame == 0)
            .expect("camera source key");
        assert_eq!(source.tween.to_frame(), Some(10));

        app.session.current_frame = 10;
        app.handle(&ctx, Action::DeleteSelection);
        assert!(!app.state.project.runtime.camera.has_keyframe(10));
        assert_eq!(app.state.project.runtime.camera.keys[0].tween, Tween::None);
        assert_eq!(app.state.project.q0rgs, artwork_before);

        app.handle(&ctx, Action::Undo);
        assert!(app.state.project.runtime.camera.has_keyframe(10));
        assert_eq!(app.state.project.q0rgs, artwork_before);
    }

    #[test]
    fn camera_frames_overwrite_come_out_alone_and_the_camera_can_end_early() {
        let mut app = EditorApp::default();
        let ctx = Context::default();
        app.state.project.q0rgs[0].frame_count = 12;
        let artwork_before = app.state.project.q0rgs.clone();
        let rest = app.state.project.default_camera_state();
        let key = |frame: u16, x: f32| q0s_format::v2::CameraKey {
            frame,
            state: q0s_format::v2::CameraState {
                center_x: x,
                ..rest
            },
            tween: Tween::None,
        };
        app.state.project.runtime.camera.enabled = true;
        app.state.project.runtime.camera.keys = vec![key(0, 10.0), key(4, 20.0), key(8, 30.0)];
        app.session.camera_track_selected = true;
        let frames = |app: &EditorApp| {
            app.state
                .project
                .runtime
                .camera
                .keys
                .iter()
                .map(|key| key.frame)
                .collect::<Vec<_>>()
        };

        // A moved key replaces the one where it lands.
        let selection = CameraTimelineSelection::single(4);
        app.session.camera_timeline_selection = Some(selection);
        app.handle(&ctx, Action::MoveCameraFrames(selection, 8));
        assert_eq!(frames(&app), vec![0, 8]);
        assert_eq!(
            app.state.project.runtime.camera.keys[1].state.center_x,
            20.0
        );

        // Shift+F5 takes frames out of the camera only.
        app.session.camera_timeline_selection = Some(CameraTimelineSelection {
            anchor_frame: 2,
            focus_frame: 3,
        });
        app.handle(&ctx, Action::RemoveFrame);
        assert_eq!(frames(&app), vec![0, 6]);
        assert_eq!(app.state.project.runtime.camera.frame_count, Some(10));
        assert_eq!(app.state.project.q0rgs, artwork_before);
        assert_eq!(app.state.project.camera_state_at(10), rest);

        app.set_camera_length(Some(5));
        assert_eq!(frames(&app), vec![0]);
        app.set_camera_length(None);
        assert_eq!(app.state.project.camera_frame_count(1), 12);
        app.handle(&ctx, Action::Undo);
        assert_eq!(app.state.project.runtime.camera.frame_count, Some(5));
    }

    #[test]
    fn camera_frame_range_moves_and_clears_without_becoming_an_artwork_layer() {
        let mut app = EditorApp::default();
        let ctx = Context::default();
        app.state.project.q0rgs[0].frame_count = 20;
        let artwork_before = app.state.project.q0rgs.clone();
        app.state.project.runtime.camera.enabled = true;
        app.state.project.runtime.camera.keys = vec![
            q0s_format::v2::CameraKey {
                frame: 2,
                state: app.state.project.default_camera_state(),
                tween: Tween::Linear { to_frame: 6 },
            },
            q0s_format::v2::CameraKey {
                frame: 6,
                state: q0s_format::v2::CameraState {
                    center_x: 400.0,
                    ..app.state.project.default_camera_state()
                },
                tween: Tween::None,
            },
        ];
        app.session.camera_track_selected = true;
        let selection = CameraTimelineSelection {
            anchor_frame: 2,
            focus_frame: 6,
        };
        app.session.camera_timeline_selection = Some(selection);

        app.handle(&ctx, Action::MoveCameraFrames(selection, 8));

        assert_eq!(
            app.state
                .project
                .runtime
                .camera
                .keys
                .iter()
                .map(|key| key.frame)
                .collect::<Vec<_>>(),
            vec![8, 12]
        );
        assert_eq!(
            app.state.project.runtime.camera.keys[0].tween.to_frame(),
            Some(12)
        );
        assert_eq!(app.state.project.q0rgs, artwork_before);
        assert_eq!(
            app.session.camera_timeline_selection,
            Some(CameraTimelineSelection {
                anchor_frame: 8,
                focus_frame: 12,
            })
        );

        app.handle(&ctx, Action::DeleteSelection);
        assert!(app.state.project.runtime.camera.keys.is_empty());
        assert_eq!(app.state.project.q0rgs, artwork_before);
        q0s_format::v2::validate(&app.state.project).unwrap();
    }

    /// One layer: a small square at frame 0 and a large one at frame 6.
    fn app_with_two_drawings() -> EditorApp {
        let mut app = app_with_one_timeline_object(8);
        for (asset_id, max) in [(77, 10.0), (78, 30.0)] {
            app.state.project.assets.push(Asset::Vector(VectorAsset {
                asset_id,
                paths: vec![test_square(0.0, max)],
                fill: Some(q0s_format::v2::Rgba {
                    r: 200,
                    g: 0,
                    b: 0,
                    a: 255,
                }),
                stroke: None,
            }));
        }
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 6,
                target: Target::Asset(78),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            });
        let layer_id = app.session.current_layer_id;
        app.session.current_frame = 3;
        app.session.timeline_selection = Some(TimelineSelection::single(layer_id, 3));
        app.session.selection = Selection::None;
        app
    }

    fn drawing_width(app: &EditorApp, asset_id: u16) -> f32 {
        let vector = app
            .state
            .project
            .assets
            .iter()
            .find_map(|asset| match asset {
                Asset::Vector(vector) if vector.asset_id == asset_id => Some(vector),
                _ => None,
            })
            .expect("vector asset");
        let xs = vector
            .paths
            .iter()
            .flat_map(|path| path.anchors.iter().map(|anchor| anchor.point.x));
        xs.clone().fold(f32::NEG_INFINITY, f32::max) - xs.fold(f32::INFINITY, f32::min)
    }

    #[test]
    fn shape_tween_command_morphs_the_drawing_between_two_keyframes() {
        let mut app = app_with_two_drawings();

        app.handle(&Context::default(), Action::CreateShapeTween);

        assert_eq!(
            app.state.project.q0rgs[0].layers[0].placements[0].tween,
            Tween::Shape {
                to_frame: 6,
                easing: q0s_format::v2::Easing::Linear,
            }
        );
        assert_eq!(app.session.status, "created shape tween");
        assert!(app.session.tween_warning.is_none());
        // It is still a drawing: brush, eraser, bucket and path selection keep
        // working on it. Only a motion tween turns artwork into an object.
        let tweened = &app.state.project.q0rgs[0].layers[0].placements[0];
        assert!(crate::tools::is_raw_graphics_placement(
            &app.state.project,
            tweened
        ));
        let mut moving = tweened.clone();
        moving.tween = Tween::Linear { to_frame: 6 };
        assert!(!crate::tools::is_raw_graphics_placement(
            &app.state.project,
            &moving
        ));
        assert!(app.state.dirty);
        q0s_format::v2::validate(&app.state.project).expect("shape tween project");

        let layer = &app.state.project.q0rgs[0].layers[0];
        let morph = q0s_format::shape_tween::project_layer_morph(&app.state.project, layer, 3)
            .expect("frame 3 is inside the tween");
        let shape = &morph.for_placement(0).expect("morphed source")[0];
        let widest = shape.paths[0]
            .anchors
            .iter()
            .map(|anchor| anchor.point.x)
            .fold(f32::NEG_INFINITY, f32::max);
        assert!((widest - 20.0).abs() < 0.01, "halfway between 10 and 30");

        // A second tween over the same span is refused, as for motion tweens.
        app.handle(&Context::default(), Action::CreateShapeTween);
        assert!(app.session.tween_warning.is_some());

        app.handle(&Context::default(), Action::Undo);
        app.handle(&Context::default(), Action::Undo);
        assert_eq!(
            app.state.project.q0rgs[0].layers[0].placements[0].tween,
            Tween::None
        );
    }

    #[test]
    fn timeline_menu_offers_to_remove_the_tween_under_the_selection() {
        let mut app = app_with_two_drawings();
        assert_eq!(crate::easing::selected_tween_removal_label(&app), None);

        app.handle(&Context::default(), Action::CreateShapeTween);
        assert_eq!(
            crate::easing::selected_tween_removal_label(&app),
            Some("Remove shape tween")
        );

        crate::easing::remove_selected_tweens(&mut app);
        assert_eq!(
            app.state.project.q0rgs[0].layers[0].placements[0].tween,
            Tween::None
        );
        assert_eq!(crate::easing::selected_tween_removal_label(&app), None);

        // Removal is its own undo step and brings the shape tween back.
        app.handle(&Context::default(), Action::Undo);
        assert!(app.state.project.q0rgs[0].layers[0].placements[0]
            .tween
            .is_shape());

        // The other kind is named for what it is. Both drawings must be the
        // same object for a motion tween.
        crate::easing::remove_selected_tweens(&mut app);
        app.state.project.q0rgs[0].layers[0].placements[1].target = Target::Asset(77);
        app.handle(&Context::default(), Action::CreateMotionTween);
        assert_eq!(
            crate::easing::selected_tween_removal_label(&app),
            Some("Remove motion tween")
        );
    }

    #[test]
    fn shape_tween_theme_colours_follow_motion_until_they_are_pinned() {
        let mut theme = crate::settings::Theme::default();
        assert_eq!(theme.shape_tween_fill, None, "older themes have no value");
        let derived = theme.shape_tween_fill();
        assert_ne!(derived, theme.tween_fill, "shape spans are told apart");
        assert_eq!(theme.shape_tween_arrow(), theme.tween_arrow);

        // Unpinned, the green tracks the theme's motion colour...
        theme.tween_fill = crate::settings::ColorRgb::new(10, 10, 10);
        assert_ne!(theme.shape_tween_fill(), derived);

        // ...pinned (as the theme editor does), the two are independent.
        theme.pin_shape_tween_colors();
        let pinned = theme.shape_tween_fill();
        theme.tween_fill = crate::settings::ColorRgb::new(200, 0, 0);
        theme.tween_arrow = crate::settings::ColorRgb::new(0, 0, 200);
        assert_eq!(theme.shape_tween_fill(), pinned);
        assert_ne!(theme.shape_tween_arrow(), theme.tween_arrow);

        // Saved themes keep the pinned colours and old ones still load.
        let saved = serde_json::to_string(&theme).expect("serialize theme");
        let loaded: crate::settings::Theme = serde_json::from_str(&saved).expect("load theme");
        assert_eq!(loaded.shape_tween_fill(), pinned);
        let old = serde_json::to_value(crate::settings::Theme::default()).unwrap();
        assert!(old.get("shape_tween_fill").is_none());
        let loaded: crate::settings::Theme = serde_json::from_value(old).expect("old theme");
        assert_eq!(loaded.shape_tween_fill, None);
    }

    /// What the brush leaves behind: a new drawing on the current keyframe.
    fn draw_on_keyframe(app: &mut EditorApp, frame: u16, asset_id: u16) -> usize {
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id,
            paths: vec![test_square(0.0, 20.0)],
            fill: None,
            stroke: None,
        }));
        let layer = &mut app.state.project.q0rgs[0].layers[0];
        layer.push_placement(Placement {
            pivot: None,
            instance_id: 0,
            frame,
            target: Target::Asset(asset_id),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx: Default::default(),
        });
        app.state.mark_dirty();
        layer_placement_at(app, frame, asset_id)
    }

    fn layer_placement_at(app: &EditorApp, frame: u16, asset_id: u16) -> usize {
        app.state.project.q0rgs[0].layers[0]
            .placements
            .iter()
            .position(|p| p.frame == frame && p.target == Target::Asset(asset_id))
            .expect("drawing on the keyframe")
    }

    fn shape_to(to_frame: u16) -> Tween {
        Tween::Shape {
            to_frame,
            easing: q0s_format::v2::Easing::Linear,
        }
    }

    #[test]
    fn drawing_on_a_blank_keyframe_inside_a_shape_tween_keeps_it_tweening() {
        let mut app = app_with_two_drawings();
        app.handle(&Context::default(), Action::CreateShapeTween);

        app.handle(&Context::default(), Action::InsertBlankKeyframe);
        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(layer.is_blank_keyframe(3));
        assert_eq!(
            layer.placements[0].tween,
            shape_to(3),
            "ends at the blank key"
        );
        q0s_format::v2::validate(&app.state.project).expect("blank key inside shape tween");

        // Nothing drawn yet: nothing to tween, and the wish is remembered.
        app.continue_shape_tweens();
        assert!(app.shape_tween_continuation.is_some());

        let drawn = draw_on_keyframe(&mut app, 3, 90);
        app.continue_shape_tweens();
        assert_eq!(
            app.state.project.q0rgs[0].layers[0].placements[drawn].tween,
            shape_to(6),
            "the new drawing morphs on into the original destination"
        );
        assert!(app.shape_tween_continuation.is_none());
        q0s_format::v2::validate(&app.state.project).expect("continued shape tween");

        // The second half really morphs again.
        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(
            q0s_format::shape_tween::project_layer_morph(&app.state.project, layer, 4).is_some()
        );
    }

    #[test]
    fn a_stroke_added_to_a_tweened_keyframe_joins_the_tween() {
        let mut app = app_with_two_drawings();
        app.handle(&Context::default(), Action::CreateShapeTween);
        app.continue_shape_tweens();

        let drawn = draw_on_keyframe(&mut app, 0, 91);
        app.continue_shape_tweens();
        assert_eq!(
            app.state.project.q0rgs[0].layers[0].placements[drawn].tween,
            shape_to(6)
        );

        // Removing the tween is respected: later strokes stay plain.
        crate::easing::remove_selected_tweens(&mut app);
        app.continue_shape_tweens();
        let later = draw_on_keyframe(&mut app, 0, 92);
        app.continue_shape_tweens();
        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(layer.placements.iter().all(|p| p.tween == Tween::None));
        assert_eq!(layer.placements[later].tween, Tween::None);
    }

    #[test]
    fn a_forgotten_blank_keyframe_does_not_tween_later_drawings() {
        let mut app = app_with_two_drawings();
        app.handle(&Context::default(), Action::CreateShapeTween);
        app.handle(&Context::default(), Action::InsertBlankKeyframe);
        assert!(app.shape_tween_continuation.is_some());

        // The blank keyframe is undone before anything is drawn on it.
        app.handle(&Context::default(), Action::Undo);
        app.continue_shape_tweens();
        assert!(app.shape_tween_continuation.is_none());
        assert_eq!(
            app.state.project.q0rgs[0].layers[0].placements[0].tween,
            shape_to(6),
            "undo restores the whole tween"
        );
    }

    #[test]
    fn shape_tween_needs_drawn_shapes_on_both_keyframes() {
        let mut app = app_with_two_drawings();
        // The destination keyframe holds a symbol instance, not a drawing.
        app.state.project.q0rgs.push(Q0rg {
            q0rg_id: 9,
            name: "symbol".to_string(),
            frame_count: 1,
            script: String::new(),
            layers: Vec::new(),
        });
        app.state.project.q0rgs[0].layers[0].placements[1].target = Target::Q0rg(9);
        let before = app.state.project.clone();

        app.handle(&Context::default(), Action::CreateShapeTween);

        assert_eq!(app.state.project, before);
        assert!(app
            .session
            .tween_warning
            .as_deref()
            .is_some_and(|message| message.contains("drawn vector shapes")));
    }

    #[test]
    fn keyframe_inside_a_shape_tween_captures_the_in_between_drawing() {
        let mut app = app_with_two_drawings();
        app.handle(&Context::default(), Action::CreateShapeTween);
        let assets_before = app.state.project.assets.len();

        app.handle(&Context::default(), Action::InsertKeyframe);

        let layer = &app.state.project.q0rgs[0].layers[0];
        let new_key = layer
            .placements
            .iter()
            .find(|placement| placement.frame == 3)
            .expect("keyframe at frame 3");
        let Target::Asset(baked) = new_key.target else {
            panic!("the new keyframe holds a drawing");
        };
        assert!(baked != 77 && baked != 78, "a new drawing, not a copy");
        assert_eq!(app.state.project.assets.len(), assets_before + 1);
        assert!((drawing_width(&app, baked) - 20.0).abs() < 0.01);
        // Both halves stay shape tweens: the captured drawing goes on morphing
        // into the original destination.
        assert_eq!(
            new_key.tween,
            Tween::Shape {
                to_frame: 6,
                easing: q0s_format::v2::Easing::Linear,
            }
        );
        assert_eq!(
            layer
                .placements
                .iter()
                .find(|p| p.frame == 0)
                .unwrap()
                .tween,
            Tween::Shape {
                to_frame: 3,
                easing: q0s_format::v2::Easing::Linear,
            }
        );
        q0s_format::v2::validate(&app.state.project).expect("split shape tween project");
        assert!(drawing_width(&app, 77) == 10.0 && drawing_width(&app, 78) == 30.0);
    }

    #[test]
    fn editing_an_in_between_frame_starts_from_the_morphed_drawing() {
        let mut app = app_with_two_drawings();
        app.handle(&Context::default(), Action::CreateShapeTween);
        let layer_id = app.session.current_layer_id;

        let mapping = crate::tools::materialize_layer_keyframe_for_edit(
            &mut app.state.project,
            1,
            layer_id,
            3,
        )
        .expect("materialize the in-between frame");

        let new_index = mapping[&0];
        let placement = &app.state.project.q0rgs[0].layers[0].placements[new_index];
        assert_eq!(placement.frame, 3);
        let Target::Asset(baked) = placement.target else {
            panic!("the new keyframe holds a drawing");
        };
        assert!((drawing_width(&app, baked) - 20.0).abs() < 0.01);
        // Before and after the edited frame the drawing keeps morphing.
        assert_eq!(
            placement.tween,
            Tween::Shape {
                to_frame: 6,
                easing: q0s_format::v2::Easing::Linear,
            }
        );
        assert_eq!(
            app.state.project.q0rgs[0].layers[0].placements[0].tween,
            Tween::Shape {
                to_frame: 3,
                easing: q0s_format::v2::Easing::Linear,
            }
        );
        q0s_format::v2::validate(&app.state.project).expect("edited shape tween project");
    }

    fn app_with_dirty_project(root: &crate::autosave::test_support::TestDir) -> EditorApp {
        let mut app = EditorApp::default();
        crate::autosave::test_support::enable(&mut app, root);
        app.handle(
            &Context::default(),
            Action::CreateProject(NewProjectSpec::default()),
        );
        app.state.project.meta.name = "storm".to_string();
        app.state.mark_dirty();
        app
    }

    #[test]
    fn autosave_snapshots_dirty_projects_and_drops_them_once_clean() {
        let root = crate::autosave::test_support::TestDir::new("app-clean");
        let ctx = Context::default();
        let mut app = app_with_dirty_project(&root);
        let tab_id = app.active_document_tab.expect("project tab");

        crate::autosave::test_support::run_pass(&mut app, &ctx);
        assert_eq!(
            root.files(),
            vec![
                format!("tab-{tab_id}.autosave.json"),
                format!("tab-{tab_id}.autosave.q1s"),
            ]
        );
        assert!(app.state.dirty, "a snapshot is not a save");
        assert!(app.state.file_path.is_none());

        // Saving or discarding clears the flag; the snapshot must follow.
        app.state.dirty = false;
        crate::autosave::tick(&mut app, &ctx);
        assert!(root.files().is_empty());

        crate::autosave::shutdown(&mut app);
        assert_eq!(root.session_count(), 0);
    }

    #[test]
    fn autosave_does_nothing_when_disabled_or_unchanged() {
        let root = crate::autosave::test_support::TestDir::new("app-idle");
        let ctx = Context::default();
        let mut app = app_with_dirty_project(&root);
        let tab_id = app.active_document_tab.expect("project tab");
        app.settings.autosave_enabled = false;
        crate::autosave::test_support::run_pass(&mut app, &ctx);
        assert_eq!(root.session_count(), 0);

        app.settings.autosave_enabled = true;
        crate::autosave::test_support::run_pass(&mut app, &ctx);
        let manifest = root.file(&format!("tab-{tab_id}.autosave.json"));
        let first = std::fs::read(&manifest).expect("first snapshot");
        // The manifest records whole seconds; a rewrite would change it.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        crate::autosave::test_support::run_pass(&mut app, &ctx);
        assert_eq!(
            std::fs::read(&manifest).unwrap(),
            first,
            "an unchanged document is not rewritten"
        );
    }

    #[test]
    fn a_crashed_session_is_recovered_as_an_unsaved_document() {
        let root = crate::autosave::test_support::TestDir::new("app-crash");
        let ctx = Context::default();
        let project_path = root.0.join("storm.q1s");
        let mut crashed = app_with_dirty_project(&root);
        crashed.state.file_path = Some(project_path.clone());
        crate::autosave::test_support::run_pass(&mut crashed, &ctx);
        let lost = crashed.state.project.clone();

        // While the first editor is alive its snapshots belong to it.
        let mut second = EditorApp::default();
        crate::autosave::test_support::enable(&mut second, &root);
        crate::autosave::tick(&mut second, &ctx);
        assert!(second.autosave.recovered().is_empty());

        // No clean shutdown: the process simply stops existing.
        drop(crashed);

        let mut app = EditorApp::default();
        crate::autosave::test_support::enable(&mut app, &root);
        crate::autosave::tick(&mut app, &ctx);
        assert_eq!(app.autosave.recovered().len(), 1);
        assert!(app.session.status.contains("recovered 1 unsaved document"));

        app.open_recovered_document(0);
        assert!(app.autosave.recovered().is_empty());
        assert_eq!(app.state.project, lost);
        assert!(app.state.dirty);
        assert_eq!(app.state.file_path, Some(project_path.clone()));
        assert!(
            !project_path.exists(),
            "recovery never writes the project file by itself"
        );
        assert_eq!(root.files().len(), 2, "kept until the document is safe");

        app.state.dirty = false;
        crate::autosave::tick(&mut app, &ctx);
        assert!(root.files().is_empty());
        assert_eq!(root.session_count(), 0);
    }

    #[test]
    fn a_panic_flushes_work_newer_than_the_last_snapshot() {
        let root = crate::autosave::test_support::TestDir::new("app-panic");
        let ctx = Context::default();
        let mut app = app_with_dirty_project(&root);
        let tab_id = app.active_document_tab.expect("project tab");
        crate::autosave::test_support::run_pass(&mut app, &ctx);

        crate::autosave::emergency_flush(&mut app);
        assert_eq!(root.files().len(), 2, "the timed snapshot is current");

        app.state.project.meta.name = "storm, later".to_string();
        app.state.mark_dirty();
        crate::autosave::emergency_flush(&mut app);
        assert!(root.files().contains(&format!("tab-{tab_id}.crash.q1s")));
        drop(app);

        let mut next = EditorApp::default();
        crate::autosave::test_support::enable(&mut next, &root);
        crate::autosave::tick(&mut next, &ctx);
        assert_eq!(next.autosave.recovered().len(), 2);
    }

    #[test]
    fn recovered_q0lang_sources_keep_their_path_and_text() {
        let root = crate::autosave::test_support::TestDir::new("app-q0l");
        let ctx = Context::default();
        let mut crashed = EditorApp::default();
        crate::autosave::test_support::enable(&mut crashed, &root);
        let path = root.0.join("intro.q0l");
        assert!(crashed.activate_q0lang_document(Q0langDocument {
            path: path.clone(),
            text: "go 4\n".to_string(),
            dirty: true,
            search: String::new(),
            replace: String::new(),
            show_find: false,
            show_replace: false,
        }));
        crate::autosave::test_support::run_pass(&mut crashed, &ctx);
        drop(crashed);

        let mut app = EditorApp::default();
        crate::autosave::test_support::enable(&mut app, &root);
        crate::autosave::tick(&mut app, &ctx);
        app.open_recovered_document(0);
        let document = app.active_q0lang_document().expect("recovered script");
        assert_eq!(document.path, path);
        assert_eq!(document.text, "go 4\n");
        assert!(document.dirty);
    }

    /// A 24 fps project with a one-second sound on layer 1 from frame 2.
    fn app_with_a_sound() -> EditorApp {
        let mut app = EditorApp::default();
        app.state.project.meta.fps = 24;
        app.state.project.q0rgs[0].frame_count = 40;
        app.state.project.q0rgs[0].layers[0]
            .explicit_keyframes
            .clear();
        app.state.project.assets.push(Asset::Q0v(Q0vAsset {
            asset_id: 77,
            bytes: (test_audio_q0v_bytes(48_000, 48_000)).into(),
        }));
        app.handle(
            &Context::default(),
            Action::PlaceLibraryItemOnTimeline(LibraryItem::Asset(77), 1, 2),
        );
        assert_eq!(app.state.project.audio_clips.len(), 1);
        app
    }

    #[test]
    fn a_dragged_sound_moves_along_its_layer() {
        let mut app = app_with_a_sound();
        app.handle(&Context::default(), Action::EditAudioClip(0, 1, 10, 34));
        let clip = app.state.project.audio_clips[0];
        assert_eq!((clip.layer_id, clip.start_frame), (1, 10));
        assert_eq!(clip.source_offset_samples, 0, "a move plays the same sound");
        app.handle(&Context::default(), Action::Undo);
        assert_eq!(app.state.project.audio_clips[0].start_frame, 2);
    }

    #[test]
    fn trimming_a_sound_keeps_the_rest_where_it_plays() {
        let mut app = app_with_a_sound();
        // Its start dragged 4 frames later: those 4 frames of sound go.
        app.handle(&Context::default(), Action::EditAudioClip(0, 1, 6, 26));
        let clip = app.state.project.audio_clips[0];
        assert_eq!(clip.start_frame, 6);
        assert_eq!(clip.source_offset_samples, 4 * 2_000);
        assert_eq!(clip.duration_frames, Some(20));
        // Its end dragged sooner.
        app.handle(&Context::default(), Action::EditAudioClip(0, 1, 6, 12));
        assert_eq!(app.state.project.audio_clips[0].duration_frames, Some(6));
        // And no longer than the sound itself.
        app.handle(&Context::default(), Action::EditAudioClip(0, 1, 6, 39));
        assert_eq!(app.state.project.audio_clips[0].duration_frames, Some(20));
    }

    #[test]
    fn sounds_can_overlap_on_the_same_layer_and_pack_into_visual_lanes() {
        let mut app = app_with_a_sound();
        let layers_before = app.state.project.q0rgs[0].layers.len();
        app.handle(
            &Context::default(),
            Action::PlaceLibraryItemOnTimeline(LibraryItem::Asset(77), 1, 10),
        );
        // Overlapping sounds stay on the target layer without creating extra layers.
        assert_eq!(app.state.project.q0rgs[0].layers.len(), layers_before);
        assert_eq!(app.state.project.audio_clips.len(), 2);
        assert_eq!(app.state.project.audio_clips[1].layer_id, 1);
        assert_eq!(app.state.project.audio_clips[1].start_frame, 10);
        q0s_format::v2::validate(&app.state.project).expect("overlapping clips on one layer");

        // Dragging one clip further onto another is allowed and mixes cleanly.
        app.handle(&Context::default(), Action::EditAudioClip(1, 1, 5, 29));
        assert_eq!(app.state.project.audio_clips[1].start_frame, 5);
        let (lanes, lane_count) =
            crate::audio::audio_clip_lanes_for_layer(&app.state.project, 1, 1, 40);
        assert_eq!(lane_count, 2);
        assert_eq!(lanes.len(), 2);
        assert_ne!(lanes[0].1, lanes[1].1);

        // Undo reverts the move and then the placement cleanly.
        app.handle(&Context::default(), Action::Undo);
        assert_eq!(app.state.project.audio_clips[1].start_frame, 10);
        app.handle(&Context::default(), Action::Undo);
        assert_eq!(app.state.project.audio_clips.len(), 1);
    }

    #[test]
    fn a_sound_dropped_on_a_locked_layer_gets_a_layer_of_its_own() {
        let mut app = app_with_a_sound();
        app.state.project.layer_metadata.insert(
            LayerKey::new(1, 1),
            LayerMetadata {
                locked: true,
                ..Default::default()
            },
        );
        let layers_before = app.state.project.q0rgs[0].layers.len();
        app.handle(
            &Context::default(),
            Action::PlaceLibraryItemOnTimeline(LibraryItem::Asset(77), 1, 10),
        );
        assert_eq!(app.state.project.q0rgs[0].layers.len(), layers_before + 1);
        let clip = *app.state.project.audio_clips.last().unwrap();
        assert_ne!(clip.layer_id, 1);
        assert_eq!(clip.start_frame, 10);
        assert_eq!(clip.duration_frames, None, "played out in full");
        app.handle(&Context::default(), Action::Undo);
        assert_eq!(app.state.project.q0rgs[0].layers.len(), layers_before);
        assert_eq!(app.state.project.audio_clips.len(), 1);
    }

    #[test]
    fn fx_change_keeps_render_revision_and_bounds_cache_warm() {
        let mut app = app_with_one_timeline_object(10);
        let tab_id = app.active_project_tab_id().unwrap_or(0);
        let rev_before = app.state.render_revision();
        let bounds = app
            .textures
            .take_placement_bounds_cache(&app.state.project, (tab_id, rev_before));
        app.textures
            .store_placement_bounds_cache(bounds, (tab_id, rev_before));

        app.state.project.q0rgs[0].layers[0].placements[0]
            .fx
            .opacity = 0.4;
        app.mark_placement_fx_changed(&[(1, 1, 0)]);

        assert_eq!(
            app.state.render_revision(),
            rev_before,
            "live FX edits must not bump render_revision or nuke vector/bounds caches"
        );
        let active = app.textures.scoped_active_placement_states_at(
            &app.state.project,
            (tab_id, rev_before),
            1,
            &app.state.project.q0rgs[0].layers[0],
            0,
        );
        assert!((active[0].fx.opacity - 0.4).abs() < 1.0e-5);
    }

    #[test]
    fn a_sound_dropped_on_the_stage_starts_at_the_playhead() {
        let mut app = app_with_a_sound();
        app.session.current_layer_id = 1;
        app.session.current_frame = 30;
        app.handle(
            &Context::default(),
            Action::PlaceLibraryItemAt(LibraryItem::Asset(77), Vec2::new(10.0, 10.0)),
        );
        assert!(app
            .state
            .project
            .audio_clips
            .iter()
            .any(|clip| clip.start_frame == 30));
    }

    /// One object tweening from x 0 at frame 0 to x 60 at frame 6.
    fn tweened_object() -> EditorApp {
        let mut app = app_with_one_timeline_object(8);
        app.state.project.q0rgs[0].layers[0].placements[0].tween = Tween::Linear { to_frame: 6 };
        let mut end = app.state.project.q0rgs[0].layers[0].placements[0].clone();
        end.frame = 6;
        end.tween = Tween::None;
        end.transform.tx = 60.0;
        app.state.project.q0rgs[0].layers[0].placements.push(end);
        app
    }

    fn x_at(app: &EditorApp, frame: u16) -> f32 {
        let layer = &app.state.project.q0rgs[0].layers[0];
        crate::render::active_placements_at(layer, frame)
            .first()
            .map(|(_, transform)| transform.tx)
            .unwrap()
    }

    #[test]
    fn a_keyframe_made_inside_a_tween_carries_the_tween_on() {
        let mut app = tweened_object();
        let before: Vec<f32> = (0..=6).map(|frame| x_at(&app, frame)).collect();
        app.session.current_frame = 3;
        app.handle(&Context::default(), Action::InsertKeyframe);
        let layer = &app.state.project.q0rgs[0].layers[0];
        let new_key = layer
            .placements
            .iter()
            .find(|placement| placement.frame == 3)
            .expect("key at 3");
        assert_eq!(new_key.tween, Tween::Linear { to_frame: 6 });
        let after: Vec<f32> = (0..=6).map(|frame| x_at(&app, frame)).collect();
        for (frame, (b, a)) in before.iter().zip(&after).enumerate() {
            assert!((b - a).abs() < 1e-3, "frame {frame} moved: {b} -> {a}");
        }
    }

    #[test]
    fn editing_an_in_between_frame_keeps_both_halves_moving() {
        let mut app = tweened_object();
        crate::tools::materialize_layer_keyframe_for_edit(&mut app.state.project, 1, 1, 3)
            .expect("a key at 3");
        let layer = &app.state.project.q0rgs[0].layers[0];
        assert_eq!(layer.placements[0].tween, Tween::Linear { to_frame: 3 });
        let new_key = layer
            .placements
            .iter()
            .find(|placement| placement.frame == 3)
            .unwrap();
        assert_eq!(new_key.tween, Tween::Linear { to_frame: 6 });
        assert!(
            (x_at(&app, 5) - 50.0).abs() < 1e-3,
            "still moving after the new key"
        );
    }

    #[test]
    fn a_camera_key_inside_a_camera_tween_splits_it() {
        let mut track = q0s_format::v2::CameraTrack {
            enabled: true,
            keys: Vec::new(),
            frame_count: None,
        };
        let at = |x: f32| q0s_format::v2::CameraState {
            center_x: x,
            center_y: 0.0,
            zoom: 1.0,
            rotation: 0.0,
        };
        track.keys.push(q0s_format::v2::CameraKey {
            frame: 0,
            state: at(0.0),
            tween: Tween::Linear { to_frame: 10 },
        });
        track.keys.push(q0s_format::v2::CameraKey {
            frame: 10,
            state: at(100.0),
            tween: Tween::None,
        });
        track.insert_key(4, at(40.0));
        assert_eq!(track.keys[0].tween, Tween::Linear { to_frame: 4 });
        assert_eq!(track.keys[1].frame, 4);
        assert_eq!(track.keys[1].tween, Tween::Linear { to_frame: 10 });
    }

    #[test]
    fn break_apart_works_for_multi_and_mixed_selections_in_one_undo_step() {
        let mut app = EditorApp::default();
        let make_rect = |asset_id: u16, x: f32| {
            Asset::Vector(VectorAsset {
                asset_id,
                paths: vec![VPath {
                    anchors: [(x, 0.0), (x + 20.0, 0.0), (x + 20.0, 20.0), (x, 20.0)]
                        .into_iter()
                        .map(|(px, py)| Anchor {
                            point: Vec2::new(px, py),
                            in_handle: None,
                            out_handle: None,
                        })
                        .collect(),
                    closed: true,
                }],
                fill: Some(q0s_format::v2::Rgba {
                    r: 200,
                    g: 50,
                    b: 50,
                    a: 255,
                }),
                stroke: None,
            })
        };
        app.state.project.assets.push(make_rect(10, 0.0));
        app.state.project.assets.push(make_rect(11, 0.0));
        app.state.project.assets.push(make_rect(12, 100.0));
        app.state.project.q0rgs.push(Q0rg {
            q0rg_id: 2,
            name: "SymA".into(),
            frame_count: 1,
            script: String::new(),
            layers: vec![Layer {
                layer_id: 1,
                name: "L".into(),
                placements: vec![Placement {
                    pivot: None,
                    instance_id: 1,
                    frame: 0,
                    target: Target::Asset(10),
                    transform: Transform2D::IDENTITY,
                    tween: Tween::None,
                    fx: q0s_format::v2::PlacementFx::default(),
                }],
                timeline_frame_count: Some(1),
                explicit_keyframes: vec![0],
            }],
        });
        app.state.project.q0rgs.push(Q0rg {
            q0rg_id: 3,
            name: "SymB".into(),
            frame_count: 1,
            script: String::new(),
            layers: vec![Layer {
                layer_id: 1,
                name: "L".into(),
                placements: vec![Placement {
                    pivot: None,
                    instance_id: 2,
                    frame: 0,
                    target: Target::Asset(11),
                    transform: Transform2D::IDENTITY,
                    tween: Tween::None,
                    fx: q0s_format::v2::PlacementFx::default(),
                }],
                timeline_frame_count: Some(1),
                explicit_keyframes: vec![0],
            }],
        });
        let root_layer = &mut app.state.project.q0rgs[0].layers[0];
        root_layer.push_placement(Placement {
            pivot: None,
            instance_id: 10,
            frame: 0,
            target: Target::Q0rg(2),
            transform: Transform2D {
                tx: 10.0,
                ty: 0.0,
                ..Transform2D::IDENTITY
            },
            tween: Tween::None,
            fx: q0s_format::v2::PlacementFx::default(),
        });
        root_layer.push_placement(Placement {
            pivot: None,
            instance_id: 11,
            frame: 0,
            target: Target::Q0rg(3),
            transform: Transform2D {
                tx: 50.0,
                ty: 0.0,
                ..Transform2D::IDENTITY
            },
            tween: Tween::None,
            fx: q0s_format::v2::PlacementFx::default(),
        });
        root_layer.push_placement(Placement {
            pivot: None,
            instance_id: 12,
            frame: 0,
            target: Target::Asset(12),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx: q0s_format::v2::PlacementFx::default(),
        });

        let before = app.state.project.clone();
        // Mixed selection: raw fill (idx 2) + two symbols (idx 0, idx 1).
        app.session.selection = Selection::RawParts {
            fills: vec![PathRef {
                q0rg_id: 1,
                layer_id: 1,
                placement_idx: 2,
                path_idx: 0,
            }],
            strokes: Vec::new(),
            stroke_segments: Vec::new(),
            objects: vec![
                PlacementRef {
                    q0rg_id: 1,
                    layer_id: 1,
                    placement_idx: 0,
                },
                PlacementRef {
                    q0rg_id: 1,
                    layer_id: 1,
                    placement_idx: 1,
                },
            ],
        };
        assert!(app.can_break_apart_selection());
        app.handle(&Context::default(), Action::BreakApartSelection);

        let placements = &app.state.project.q0rgs[0].layers[0].placements;
        assert_eq!(placements.len(), 3);
        assert!(
            placements
                .iter()
                .all(|pl| matches!(pl.target, Target::Asset(_))
                    && pl.transform == Transform2D::IDENTITY),
            "all selected symbols must break apart into identity raw vector assets"
        );
        assert!(
            matches!(&app.session.selection, Selection::Paths(paths) if paths.len() == 3),
            "selection must keep the existing raw fill plus both newly broken-apart raw paths, got {:?}",
            app.session.selection
        );

        // Single undo restores both symbols cleanly.
        app.handle(&Context::default(), Action::Undo);
        assert_eq!(app.state.project, before);
    }

    #[test]
    fn delete_multiple_used_library_items_prompts_once_and_deletes_atomically() {
        let mut app = EditorApp::default();
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 50,
            paths: Vec::new(),
            fill: None,
            stroke: None,
        }));
        app.state.project.q0rgs.push(Q0rg {
            q0rg_id: 2,
            name: "UsedSym".into(),
            frame_count: 1,
            script: String::new(),
            layers: vec![Layer {
                layer_id: 1,
                name: "L".into(),
                placements: Vec::new(),
                timeline_frame_count: Some(1),
                explicit_keyframes: vec![0],
            }],
        });
        let root_layer = &mut app.state.project.q0rgs[0].layers[0];
        root_layer.push_placement(Placement {
            pivot: None,
            instance_id: 1,
            frame: 0,
            target: Target::Q0rg(2),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx: q0s_format::v2::PlacementFx::default(),
        });
        root_layer.push_placement(Placement {
            pivot: None,
            instance_id: 2,
            frame: 0,
            target: Target::Asset(50),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx: q0s_format::v2::PlacementFx::default(),
        });
        let before = app.state.project.clone();

        app.handle(
            &Context::default(),
            Action::DeleteLibraryItems(vec![LibraryItem::Q0rg(2), LibraryItem::Asset(50)]),
        );
        let (pending_items, refs) = app
            .pending_library_items_delete
            .take()
            .expect("used multi-selection must ask for one batch confirmation instead of refusing");
        assert_eq!(pending_items.len(), 2);
        assert_eq!(refs, 2);

        app.apply_library_items_delete(&pending_items);
        assert!(!app.state.project.q0rgs.iter().any(|q| q.q0rg_id == 2));
        assert!(!app.state.project.assets.iter().any(|a| a.id() == 50));
        assert!(app.state.project.q0rgs[0].layers[0].placements.is_empty());

        // Single undo restores both deleted library items and their stage placements.
        app.handle(&Context::default(), Action::Undo);
        assert_eq!(app.state.project, before);
    }

    #[test]
    fn enter_q0rg_in_place_jumps_and_scrolls_to_symbol_current_frame() {
        let mut app = EditorApp::default();
        let stage_id = app.state.project.meta.entry_q0rg_id;
        app.state.project.q0rgs[0].frame_count = 100;

        let mut child = app.state.project.q0rgs[0].clone();
        child.q0rg_id = 2;
        child.name = "LoopSymbol".to_string();
        child.frame_count = 10;
        child.layers[0].layer_id = 10;
        child.layers[0].placements.clear();
        app.state.project.q0rgs.push(child);

        let fx = q0s_format::v2::PlacementFx {
            q0rg_playback: q0s_format::v2::Q0rgPlayback {
                mode: q0s_format::v2::Q0rgPlaybackMode::SingleFrame,
                single_frame: 7,
                ..q0s_format::v2::Q0rgPlayback::default()
            },
            ..q0s_format::v2::PlacementFx::default()
        };
        let layer_id = app.state.project.q0rgs[0].layers[0].layer_id;
        app.state.project.q0rgs[0].layers[0].placements.clear();
        app.state.project.q0rgs[0].layers[0].push_placement(Placement {
            pivot: None,
            instance_id: 1,
            frame: 0,
            target: Target::Q0rg(2),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx,
        });
        // Also place a looping instance at index 1.
        app.state.project.q0rgs[0].layers[0].push_placement(Placement {
            pivot: None,
            instance_id: 2,
            frame: 0,
            target: Target::Q0rg(2),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx: q0s_format::v2::PlacementFx::default(),
        });

        let ctx = Context::default();
        app.session.current_q0rg_id = stage_id;
        app.session.current_frame = 43;

        // 1. SingleFrame(7): entering in place must land on frame 7 and scroll timeline there.
        app.handle(
            &ctx,
            Action::EnterQ0rgInPlace {
                q0rg_id: 2,
                layer_id,
                placement_idx: 0,
            },
        );
        assert_eq!(app.session.current_q0rg_id, 2);
        assert_eq!(app.session.current_frame, 7);
        assert_eq!(app.session.timeline_scroll_to_frame, Some((2, 7)));

        // Exiting returns to parent frame 43 and scrolls timeline back to 43.
        app.handle(&ctx, Action::ExitQ0rg);
        assert_eq!(app.session.current_q0rg_id, stage_id);
        assert_eq!(app.session.current_frame, 43);
        assert_eq!(app.session.timeline_scroll_to_frame, Some((stage_id, 43)));

        // 2. Default looping 10-frame symbol at parent frame 43 -> local frame 43 % 10 = 3.
        app.handle(
            &ctx,
            Action::EnterQ0rgInPlace {
                q0rg_id: 2,
                layer_id,
                placement_idx: 1,
            },
        );
        assert_eq!(app.session.current_q0rg_id, 2);
        assert_eq!(app.session.current_frame, 3);
        assert_eq!(app.session.timeline_scroll_to_frame, Some((2, 3)));
    }

    #[test]
    fn break_apart_and_selection_validation_handle_dense_particle_multi_selection() {
        let mut app = EditorApp {
            project_active: true,
            show_home: false,
            ..Default::default()
        };
        let stage_id = app.state.project.meta.entry_q0rg_id;
        let layer_id = app.state.project.q0rgs[0].layers[0].layer_id;
        app.state.project.q0rgs[0].frame_count = 300;
        let asset_id = 500;
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id,
            fill: Some(q0s_format::v2::Rgba {
                r: 255,
                g: 120,
                b: 40,
                a: 255,
            }),
            stroke: None,
            paths: vec![test_square(0.0, 10.0)],
        }));
        let fx = q0s_format::v2::PlacementFx {
            opacity: 0.5,
            ..Default::default()
        };
        let mut selected = Vec::new();
        let mut next_instance = 1u32;
        for frame in 0..300u16 {
            for slot in 0..40usize {
                let idx = app.state.project.q0rgs[0].layers[0].placements.len();
                app.state.project.q0rgs[0].layers[0].push_placement(Placement {
                    pivot: None,
                    instance_id: next_instance,
                    frame,
                    target: Target::Asset(asset_id),
                    transform: Transform2D {
                        tx: (slot as f32) * 5.0,
                        ty: (frame as f32) * 0.5,
                        ..Transform2D::IDENTITY
                    },
                    tween: Tween::None,
                    fx,
                });
                next_instance += 1;
                if frame == 299 {
                    selected.push(PlacementRef {
                        q0rg_id: stage_id,
                        layer_id,
                        placement_idx: idx,
                    });
                }
            }
        }
        app.session.current_q0rg_id = stage_id;
        app.session.current_frame = 299;
        app.session.selection = Selection::Multi(selected.clone());

        let (can_break, reason) = app.break_apart_selection_state();
        assert!(!can_break);
        assert!(reason.is_some());
        assert_eq!(app.can_break_apart_selection(), can_break);
        assert_eq!(app.break_apart_fx_block_reason(), reason);
        assert_eq!(app.replaceable_symbol_count_in_selection(), 0);

        app.session
            .clear_inactive_frame_selection(&app.state.project);
        assert_eq!(app.session.selection, Selection::Multi(selected));

        // Clearing opacity on one selected placement makes the selection breakable.
        app.state.project.q0rgs[0].layers[0]
            .placements
            .last_mut()
            .unwrap()
            .fx = q0s_format::v2::PlacementFx::default();
        let (can_break, reason) = app.break_apart_selection_state();
        assert!(can_break);
        assert!(reason.is_none());

        // Moving to another frame drops the inactive multi-selection cleanly.
        app.session.current_frame = 100;
        app.session
            .clear_inactive_frame_selection(&app.state.project);
        assert_eq!(app.session.selection, Selection::None);
    }
}

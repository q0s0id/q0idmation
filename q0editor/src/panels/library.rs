use std::collections::{hash_map::DefaultHasher, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use egui::{
    pos2, vec2, Align, Color32, FontId, Layout, Rect, Response, Sense, Stroke, TextStyle, Ui,
    WidgetInfo, WidgetType,
};
use q0s_format::v2::{Asset, Placement, ProjectV2, Rgba, Target, Transform2D, Tween};

use crate::app::{Action, EditorApp, LibrarySelection, LibrarySource, ProjectLibrarySummary};
use crate::render::{active_placements_at, placement_bbox, StageView};
use crate::state::{LibraryDragPayload, LibraryItem, LibraryRename, Selection};
use crate::ui::FitToScreen;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LibraryKey {
    Q0rg(u16),
    Asset(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibraryIcon {
    Folder(bool),
    /// A graphics folder; lit while open.
    Graphics(bool),
    Stage,
    Symbol,
    Vector,
    Bitmap,
    Video,
    Audio,
    Model,
}

impl LibraryIcon {
    fn for_q0rg(q0rg_id: u16, entry_q0rg_id: u16) -> Self {
        if q0rg_id == entry_q0rg_id {
            Self::Stage
        } else {
            Self::Symbol
        }
    }

    fn for_asset(asset: &Asset) -> Self {
        match asset {
            Asset::Vector(_) => Self::Vector,
            Asset::Bitmap(_) => Self::Bitmap,
            Asset::Q0v(media) => {
                if crate::audio::q0v_is_audio_only_bytes(&media.bytes) {
                    Self::Audio
                } else {
                    Self::Video
                }
            }
            Asset::Rig(_) => Self::Symbol,
            Asset::Model(_) => Self::Model,
            Asset::Raster(_) => Self::Bitmap,
        }
    }
}

#[derive(Debug, Clone)]
struct LibraryRow {
    tab_id: u64,
    library_label: String,
    key: LibraryKey,
    icon: LibraryIcon,
    name: String,
    kind: &'static str,
    uses: usize,
    detail: String,
    folder: Option<String>,
    /// The graphics folder this drawing shows in, when it is a graphic.
    graphics: Option<GraphicsHome>,
}

/// A timeline's graphics folder, as a graphic's row knows it.
#[derive(Debug, Clone)]
struct GraphicsHome {
    q0rg_id: u16,
    /// Where the folder sits among the project's graphics folders.
    rank: usize,
    name: Arc<str>,
}

const LIBRARY_ROOT_FILTER: &str = "\0root";
/// `library_folder_filter` while a graphics folder is selected; the q0rg id
/// follows for a timeline's folder.
const GRAPHICS_FILTER: &str = "\0graphics";

#[derive(Clone)]
struct FolderDrag {
    tab_id: u64,
    path: String,
}

#[derive(Debug)]
enum TreeRow {
    Folder {
        tab_id: u64,
        path: Option<String>,
        depth: usize,
    },
    Item {
        index: usize,
        depth: usize,
    },
    Graphics(GraphicsFolderRow),
}

/// The Graphics folder of one library (`owner` None) or a timeline's
/// graphics folder inside it.
#[derive(Debug)]
struct GraphicsFolderRow {
    tab_id: u64,
    owner: Option<u16>,
    depth: usize,
    /// Drawings in it, counting every timeline's for the Graphics folder.
    count: usize,
    name: Arc<str>,
}

impl GraphicsFolderRow {
    fn filter(&self) -> String {
        match self.owner {
            Some(id) => format!("{GRAPHICS_FILTER}/{id}"),
            None => GRAPHICS_FILTER.to_string(),
        }
    }
}

/// Appends the Graphics folder of library `tab_id` and, when it is open,
/// one folder per timeline with drawings in it.
fn graphics_tree(
    app: &EditorApp,
    result: &mut Vec<TreeRow>,
    rows: &[LibraryRow],
    tab_id: u64,
    searching: bool,
) {
    use std::collections::BTreeMap;
    let mut folders: BTreeMap<(usize, u16), (Arc<str>, Vec<usize>)> = BTreeMap::new();
    for (index, row) in rows.iter().enumerate() {
        if let Some(home) = row.graphics.as_ref().filter(|_| row.tab_id == tab_id) {
            folders
                .entry((home.rank, home.q0rg_id))
                .or_insert_with(|| (Arc::clone(&home.name), Vec::new()))
                .1
                .push(index);
        }
    }
    if folders.is_empty() {
        return;
    }
    result.push(TreeRow::Graphics(GraphicsFolderRow {
        tab_id,
        owner: None,
        depth: 0,
        count: folders.values().map(|(_, items)| items.len()).sum(),
        name: Arc::from("Graphics"),
    }));
    // Searching opens every folder with a match, as it does for folders.
    if !searching && !app.library_open_graphics.contains(&(tab_id, None)) {
        return;
    }
    for ((_, q0rg_id), (name, items)) in folders {
        result.push(TreeRow::Graphics(GraphicsFolderRow {
            tab_id,
            owner: Some(q0rg_id),
            depth: 1,
            count: items.len(),
            name,
        }));
        if searching || app.library_open_graphics.contains(&(tab_id, Some(q0rg_id))) {
            result.extend(
                items
                    .into_iter()
                    .map(|index| TreeRow::Item { index, depth: 2 }),
            );
        }
    }
}

fn library_tree(app: &EditorApp, rows: &[LibraryRow], source: LibrarySource) -> Vec<TreeRow> {
    use std::collections::BTreeMap;
    let mut result = Vec::new();
    let searching = !app.library_search.trim().is_empty();
    for library in app.project_library_summaries() {
        if matches!(source, LibrarySource::Project(id) if id != library.tab_id) {
            continue;
        }
        let Some(project) = app.project_for_document_tab(library.tab_id) else {
            continue;
        };
        let mut folders = std::collections::BTreeSet::new();
        for path in project.runtime.library_folders.iter().chain(
            rows.iter()
                .filter(|r| r.tab_id == library.tab_id)
                .filter_map(|r| r.folder.as_ref()),
        ) {
            let mut prefix = String::new();
            for part in path.split('/') {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(part);
                folders.insert(prefix.clone());
            }
        }
        let mut children: BTreeMap<Option<String>, Vec<String>> = BTreeMap::new();
        let mut matching_folders = std::collections::BTreeSet::new();
        if searching {
            for path in rows
                .iter()
                .filter(|r| r.tab_id == library.tab_id)
                .filter_map(|r| r.folder.as_deref())
            {
                let mut prefix = String::new();
                for part in path.split('/') {
                    if !prefix.is_empty() {
                        prefix.push('/');
                    }
                    prefix.push_str(part);
                    matching_folders.insert(prefix.clone());
                }
            }
        }
        for path in folders {
            if searching && !matching_folders.contains(&path) {
                continue;
            }
            let parent = path.rsplit_once('/').map(|(p, _)| p.to_owned());
            children.entry(parent).or_default().push(path);
        }
        let mut items: BTreeMap<Option<String>, Vec<usize>> = BTreeMap::new();
        for (index, row) in rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.tab_id == library.tab_id && row.graphics.is_none())
        {
            items.entry(row.folder.clone()).or_default().push(index);
        }
        #[allow(clippy::too_many_arguments)]
        fn visit(
            app: &EditorApp,
            result: &mut Vec<TreeRow>,
            tab_id: u64,
            path: Option<String>,
            depth: usize,
            children: &BTreeMap<Option<String>, Vec<String>>,
            items: &BTreeMap<Option<String>, Vec<usize>>,
            searching: bool,
        ) {
            result.push(TreeRow::Folder {
                tab_id,
                path: path.clone(),
                depth,
            });
            if !searching
                && path
                    .as_ref()
                    .is_some_and(|p| app.library_collapsed_folders.contains(&(tab_id, p.clone())))
            {
                return;
            }
            if let Some(indices) = items.get(&path) {
                result.extend(indices.iter().map(|index| TreeRow::Item {
                    index: *index,
                    depth: depth + usize::from(path.is_some()),
                }));
            }
            if depth < 64 {
                if let Some(paths) = children.get(&path) {
                    for child in paths {
                        visit(
                            app,
                            result,
                            tab_id,
                            Some(child.clone()),
                            depth + usize::from(path.is_some()),
                            children,
                            items,
                            searching,
                        );
                    }
                }
            }
        }
        visit(
            app,
            &mut result,
            library.tab_id,
            None,
            0,
            &children,
            &items,
            searching,
        );
        graphics_tree(app, &mut result, rows, library.tab_id, searching);
    }
    result
}

/// Whether a graphics folder of library `tab_id` takes `item` back: a plain
/// drawing the user had filed in a folder of the open project.
fn graphics_can_take(app: &EditorApp, tab_id: u64, item: LibraryItem) -> bool {
    let LibraryItem::Asset(id) = item else {
        return false;
    };
    app.active_project_tab_id() == Some(tab_id)
        && app
            .state
            .project
            .runtime
            .library_item_folders
            .contains_key(&q0s_format::v2::LibraryItemReference::Asset(id))
        && crate::graphics::is_plain_drawing(&app.state.project, id)
}

/// A graphics folder row: quiet until pointed at, opened like a folder, and
/// it takes back drawings dragged out of other folders. The caller ends the
/// grid row.
fn graphics_folder_row(
    app: &mut EditorApp,
    ui: &mut Ui,
    folder: &GraphicsFolderRow,
    searching: bool,
    library_label: Option<&str>,
) {
    let key = (folder.tab_id, folder.owner);
    let open = searching || app.library_open_graphics.contains(&key);
    let filter = folder.filter();
    let accent = app.settings.theme.accent.to_color32();
    let dim = app.settings.theme.text_dim.to_color32();
    let response = ui
        .horizontal(|ui| {
            ui.add_space(folder.depth as f32 * 14.0);
            ui.visuals_mut().widgets.inactive.fg_stroke.color = dim;
            library_name_cell(
                ui,
                app.library_folder_filter == filter,
                LibraryIcon::Graphics(open),
                &folder.name,
                accent,
                Sense::click(),
            )
        })
        .inner
        .on_hover_text(match folder.owner {
            None => {
                "Drawings, in a folder for each timeline that uses them.\n\
                 Drawings nothing uses are left out when you save;\n\
                 name one or move it to a folder to keep it."
            }
            Some(_) => "Drawings this timeline uses",
        });
    if response.clicked() {
        app.library_folder_filter = filter;
        app.library_selection = None;
        app.library_multi_selection.clear();
        app.session.selection = Selection::None;
    }
    let clicked_icon = response.clicked()
        && response.interact_pointer_pos().is_some_and(|p| {
            p.x < response.rect.left()
                + ui.spacing().button_padding.x
                + LIBRARY_ICON_SIZE
                + LIBRARY_ICON_GAP
        });
    if !searching
        && (response.double_clicked() || clicked_icon)
        && !app.library_open_graphics.remove(&key)
    {
        app.library_open_graphics.insert(key);
    }
    if response
        .dnd_hover_payload::<LibraryDragPayload>()
        .is_some_and(|payload| {
            payload.source_tab_id == folder.tab_id
                && graphics_can_take(app, folder.tab_id, payload.item)
        })
    {
        ui.painter()
            .rect_stroke(response.rect.expand(2.0), 2.0, Stroke::new(1.5_f32, accent));
    }
    if let Some(payload) = response.dnd_release_payload::<LibraryDragPayload>() {
        if payload.source_tab_id == folder.tab_id {
            let dragged = LibrarySelection {
                tab_id: folder.tab_id,
                item: payload.item,
            };
            let items = if app.library_multi_selection.contains(&dragged) {
                app.library_multi_selection.clone()
            } else {
                vec![dragged]
            };
            // Graphics folders hold only drawings in use; an unused one
            // would vanish from the library the moment it landed.
            let used = q0s_format::graphics::referenced_asset_ids(&app.state.project);
            let drawings: Vec<LibraryItem> = items
                .into_iter()
                .filter(|selected| selected.tab_id == folder.tab_id)
                .map(|selected| selected.item)
                .filter(|item| graphics_can_take(app, folder.tab_id, *item))
                .collect();
            let mut unused = 0;
            for item in drawings {
                if matches!(item, LibraryItem::Asset(id) if used.contains(&id)) {
                    app.queue(Action::MoveLibraryItemToFolder(item, None));
                } else {
                    unused += 1;
                }
            }
            if unused > 0 {
                app.session.status =
                    "a drawing nothing uses stays in its folder: graphics folders hold drawings in use"
                        .to_string();
            }
        }
    }
    let count = folder.count;
    cell(
        ui,
        &format!("{count} drawing{}", if count == 1 { "" } else { "s" }),
    );
    ui.label("");
    ui.label("");
    if let Some(label) = library_label {
        cell(ui, label);
    }
}

fn folder_drop(app: &mut EditorApp, response: &Response, tab_id: u64, destination: Option<String>) {
    if app.active_project_tab_id() != Some(tab_id) {
        return;
    }
    if let Some(payload) = response.dnd_release_payload::<LibraryDragPayload>() {
        if payload.source_tab_id == tab_id {
            let selected = LibrarySelection {
                tab_id,
                item: payload.item,
            };
            let items = if app.library_multi_selection.contains(&selected) {
                app.library_multi_selection.clone()
            } else {
                vec![selected]
            };
            for selected in items.into_iter().filter(|s| s.tab_id == tab_id) {
                app.queue(Action::MoveLibraryItemToFolder(
                    selected.item,
                    destination.clone(),
                ));
            }
        }
    }
    if let Some(payload) = response.dnd_release_payload::<FolderDrag>() {
        if payload.tab_id == tab_id
            && destination
                .as_ref()
                .is_none_or(|d| d != &payload.path && !d.starts_with(&format!("{}/", payload.path)))
        {
            let name = payload.path.rsplit('/').next().unwrap_or(&payload.path);
            let target = destination.map_or_else(|| name.to_owned(), |d| format!("{d}/{name}"));
            if target != payload.path {
                app.queue(Action::RenameLibraryFolder(payload.path.clone(), target));
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct LibraryCache {
    key: u64,
    rows: Arc<Vec<LibraryRow>>,
    tree_key: u64,
    tree_rows: Arc<Vec<TreeRow>>,
    item_keys: HashSet<(u64, LibraryKey)>,
    audio_only_items: HashSet<(u64, LibraryKey)>,
    #[allow(clippy::type_complexity)]
    preview_bounds: Option<(LibraryPreviewBoundsKey, Option<(f32, f32, f32, f32)>)>,
    preview_backgrounds: HashMap<LibraryPreviewBackgroundKey, (PreviewBackground, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LibraryPreviewBoundsKey {
    tab_id: u64,
    item: LibraryKey,
    frame: u16,
    project_revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct LibraryPreviewBackgroundKey {
    tab_id: u64,
    item: LibraryKey,
    frame: u16,
    library_revision: u64,
    /// The backgrounds allowed when it was picked.
    shown: u8,
}

impl LibraryCache {
    /// Drop cached preview bounds only when the currently previewed q0rg
    /// actually contains one of the edited q0rgs. Moving or styling unrelated
    /// objects on stage must not force a heavy selected library item to
    /// recompute its bounds every frame.
    pub(crate) fn invalidate_preview_bounds_for_q0rgs(
        &mut self,
        project: &ProjectV2,
        tab_id: u64,
        edited_q0rgs: &[u16],
    ) {
        let Some((key, _)) = self.preview_bounds else {
            return;
        };
        if key.tab_id != tab_id {
            return;
        }
        if let LibraryKey::Q0rg(preview_q0rg_id) = key.item {
            if crate::render::q0rg_reaches_any_q0rg(project, preview_q0rg_id, edited_q0rgs) {
                self.preview_bounds = None;
            }
        }
    }

    /// Update the collapsed `Graphics` folder drawing count in-place after a
    /// raw brush/eraser edit so the Library panel does not rescan and re-sort
    /// thousands of rows on every stroke. Returns `false` if the `Graphics`
    /// folder appeared or emptied and needs a full `library_revision` rebuild.
    pub(crate) fn adjust_collapsed_graphics_count(&mut self, tab_id: u64, delta: isize) -> bool {
        if self.key == u64::MAX || self.tree_key == u64::MAX {
            return true;
        }
        if delta == 0 {
            return true;
        }
        let Some(tree_rows) = Arc::get_mut(&mut self.tree_rows) else {
            return false;
        };
        for row in tree_rows.iter_mut().rev() {
            if let TreeRow::Graphics(folder) = row {
                if folder.tab_id == tab_id && folder.owner.is_none() {
                    let next = folder.count as isize + delta;
                    if next > 0 {
                        folder.count = next as usize;
                        return true;
                    }
                    return false;
                }
            }
        }
        false
    }
}

impl Default for LibraryCache {
    fn default() -> Self {
        Self {
            key: u64::MAX,
            rows: Arc::new(Vec::new()),
            tree_key: u64::MAX,
            tree_rows: Arc::new(Vec::new()),
            item_keys: HashSet::new(),
            audio_only_items: HashSet::new(),
            preview_bounds: None,
            preview_backgrounds: HashMap::new(),
        }
    }
}

fn library_tree_cache_key(app: &EditorApp, rows_key: u64) -> u64 {
    let mut hasher = DefaultHasher::new();
    rows_key.hash(&mut hasher);
    (!app.library_search.trim().is_empty()).hash(&mut hasher);
    let mut collapsed: Vec<&(u64, String)> = app.library_collapsed_folders.iter().collect();
    collapsed.sort_unstable();
    collapsed.len().hash(&mut hasher);
    for entry in collapsed {
        entry.hash(&mut hasher);
    }
    let mut open_graphics: Vec<&(u64, Option<u16>)> = app.library_open_graphics.iter().collect();
    open_graphics.sort_unstable();
    open_graphics.len().hash(&mut hasher);
    for entry in open_graphics {
        entry.hash(&mut hasher);
    }
    hasher.finish()
}

#[cfg(test)]
fn hash_library_project(project: &ProjectV2, hasher: &mut impl Hasher) {
    project.meta.entry_q0rg_id.hash(hasher);
    project.q0rgs.len().hash(hasher);
    project.assets.len().hash(hasher);
    project.asset_names.len().hash(hasher);
    for q0rg in &project.q0rgs {
        q0rg.q0rg_id.hash(hasher);
        q0rg.name.hash(hasher);
        q0rg.frame_count.hash(hasher);
        q0rg.layers.len().hash(hasher);
        for layer in &q0rg.layers {
            layer.placements.len().hash(hasher);
            for placement in &layer.placements {
                match placement.target {
                    Target::Q0rg(id) => {
                        0_u8.hash(hasher);
                        id.hash(hasher);
                    }
                    Target::Asset(id) => {
                        1_u8.hash(hasher);
                        id.hash(hasher);
                    }
                }
            }
        }
    }
    for asset in &project.assets {
        let id = asset.id();
        id.hash(hasher);
        project.asset_names.get(&id).hash(hasher);
        match asset {
            Asset::Raster(raster) => {
                7_u8.hash(hasher);
                raster.tiles.len().hash(hasher);
            }
            Asset::Bitmap(bitmap) => {
                0_u8.hash(hasher);
                bitmap.width.hash(hasher);
                bitmap.height.hash(hasher);
            }
            Asset::Vector(vector) => {
                1_u8.hash(hasher);
                vector.paths.len().hash(hasher);
            }
            Asset::Q0v(video) => {
                2_u8.hash(hasher);
                video.bytes.len().hash(hasher);
            }
            Asset::Rig(rig) => {
                3_u8.hash(hasher);
                rig.nodes.len().hash(hasher);
                rig.controls.len().hash(hasher);
            }
            Asset::Model(model) => {
                4_u8.hash(hasher);
                (std::sync::Arc::as_ptr(&model.data) as usize).hash(hasher);
            }
        }
    }
}

fn library_rows_cache_key(
    app: &EditorApp,
    source: LibrarySource,
    libraries: &[ProjectLibrarySummary],
) -> u64 {
    let mut hasher = DefaultHasher::new();
    match source {
        LibrarySource::All => 0_u8.hash(&mut hasher),
        LibrarySource::Project(tab_id) => {
            1_u8.hash(&mut hasher);
            tab_id.hash(&mut hasher);
        }
    }
    app.library_search.hash(&mut hasher);
    app.library_sort_ascending.hash(&mut hasher);
    app.library_sort_by_uses.hash(&mut hasher);
    let searching = !app.library_search.trim().is_empty();
    for library in libraries {
        if matches!(source, LibrarySource::Project(tab_id) if tab_id != library.tab_id) {
            continue;
        }
        library.tab_id.hash(&mut hasher);
        library.label.hash(&mut hasher);
        let Some(revision) = app.project_library_revision_for_tab(library.tab_id) else {
            continue;
        };
        revision.hash(&mut hasher);
        let graphics_visible =
            searching || app.library_open_graphics.contains(&(library.tab_id, None));
        graphics_visible.hash(&mut hasher);
        if graphics_visible {
            app.project_raw_graphics_revision_for_tab(library.tab_id)
                .hash(&mut hasher);
        }
    }
    hasher.finish()
}

pub fn render(app: &mut EditorApp, ui: &mut Ui) {
    use crate::ui::{icon_button, icon_button_enabled, Icon};
    let libraries = app.project_library_summaries();
    let active_tab = app.active_project_tab_id();
    remember_view_per_tab(app, ui.ctx(), active_tab, &libraries);
    let source_is_valid = match app.library_source {
        Some(LibrarySource::All) => !libraries.is_empty(),
        Some(LibrarySource::Project(tab_id)) => libraries.iter().any(|lib| lib.tab_id == tab_id),
        None => false,
    };
    if !source_is_valid {
        app.library_source = active_tab
            .filter(|tab_id| libraries.iter().any(|lib| lib.tab_id == *tab_id))
            .map(LibrarySource::Project)
            .or_else(|| {
                libraries
                    .first()
                    .map(|lib| LibrarySource::Project(lib.tab_id))
            });
        app.library_selection = None;
        app.library_multi_selection.clear();
        app.library_selection_anchor = None;
    }

    let source = app.library_source.unwrap_or(LibrarySource::All);
    let selected_source_text = match source {
        LibrarySource::All => "All libraries".to_string(),
        LibrarySource::Project(tab_id) => libraries
            .iter()
            .find(|lib| lib.tab_id == tab_id)
            .map(|lib| lib.label.clone())
            .unwrap_or_else(|| "All libraries".to_string()),
    };
    let mut requested_source = source;
    // One toolbar: which library, then making and bringing in things.
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if icon_button(ui, Icon::Symbol, "Create q0rg symbol").clicked() {
                app.queue(Action::PromptSymbol(
                    crate::symbol_prompt::SymbolRequest::New,
                ));
            }
            if icon_button(
                ui,
                Icon::Import,
                "Import images, audio or video into the library",
            )
            .clicked()
            {
                app.queue(Action::ImportMedia);
            }
            if !libraries.is_empty() {
                egui::ComboBox::from_id_source("library_project_picker")
                    .width(ui.available_width().max(60.0))
                    .wrap(true)
                    .selected_text(selected_source_text)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut requested_source,
                            LibrarySource::All,
                            "All libraries",
                        );
                        ui.separator();
                        for library in &libraries {
                            ui.selectable_value(
                                &mut requested_source,
                                LibrarySource::Project(library.tab_id),
                                &library.label,
                            );
                        }
                    });
            }
        });
    });
    if libraries.is_empty() {
        ui.label(
            egui::RichText::new("No open q1s libraries")
                .small()
                .color(app.settings.theme.text_dim.to_color32()),
        );
        return;
    }
    if requested_source != source {
        app.library_source = Some(requested_source);
        app.library_selection = None;
        app.library_multi_selection.clear();
        app.library_selection_anchor = None;
    }
    let source = app.library_source.unwrap_or(requested_source);
    let showing_all = matches!(source, LibrarySource::All);
    let folder_paths = match source {
        LibrarySource::Project(tab_id) => app
            .project_for_document_tab(tab_id)
            .map(|project| project.runtime.library_folders.clone())
            .unwrap_or_default(),
        LibrarySource::All => Vec::new(),
    };
    if !app.library_folder_filter.is_empty()
        && app.library_folder_filter != LIBRARY_ROOT_FILTER
        && !app.library_folder_filter.starts_with(GRAPHICS_FILTER)
        && !folder_paths.contains(&app.library_folder_filter)
    {
        app.library_folder_filter.clear();
    }
    if !showing_all {
        let selected_folder = app.library_folder_filter.clone();
        let can_manage_folders =
            matches!(source, LibrarySource::Project(tab_id) if Some(tab_id) == active_tab);
        ui.horizontal_wrapped(|ui| {
            if icon_button_enabled(
                ui,
                can_manage_folders,
                Icon::Folder,
                "Create library folder",
            )
            .clicked()
            {
                let parent = if selected_folder.is_empty()
                    || selected_folder == LIBRARY_ROOT_FILTER
                    || selected_folder.starts_with(GRAPHICS_FILTER)
                {
                    None
                } else {
                    Some(selected_folder.clone())
                };
                app.library_folder_draft = Some(crate::app::LibraryFolderDraft {
                    parent,
                    rename_path: None,
                    name: String::new(),
                });
            }
            let rename_selected = can_manage_folders
                && !selected_folder.is_empty()
                && selected_folder != LIBRARY_ROOT_FILTER
                && !selected_folder.starts_with(GRAPHICS_FILTER);
            if icon_button_enabled(ui, rename_selected, Icon::Rename, "Rename selected folder")
                .clicked()
            {
                let current_name = selected_folder
                    .rsplit('/')
                    .next()
                    .unwrap_or(&selected_folder);
                app.library_folder_draft = Some(crate::app::LibraryFolderDraft {
                    parent: selected_folder
                        .rsplit_once('/')
                        .map(|(parent, _)| parent.to_string()),
                    rename_path: Some(selected_folder.clone()),
                    name: current_name.to_string(),
                });
            }
            if icon_button_enabled(
                ui,
                rename_selected,
                Icon::Delete,
                "Remove folder and move its items to the parent folder",
            )
            .clicked()
            {
                app.queue(Action::DeleteLibraryFolder(selected_folder));
                app.library_folder_filter.clear();
            }
        });
    }
    if let Some(draft) = app.library_folder_draft.as_mut() {
        let mut submit = false;
        let mut cancel = false;
        ui.horizontal_wrapped(|ui| {
            ui.label(if draft.rename_path.is_some() {
                "Rename folder"
            } else {
                "New folder"
            });
            let response = ui.add(
                egui::TextEdit::singleline(&mut draft.name)
                    .hint_text("folder name")
                    .desired_width(125.0),
            );
            if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                submit = true;
            }
            if response.has_focus() && ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                cancel = true;
            }
            let valid = !draft.name.trim().is_empty() && !draft.name.contains(['/', '\\']);
            if icon_button_enabled(ui, valid, Icon::Check, "Save folder name").clicked() {
                submit = true;
            }
            if icon_button(ui, Icon::Close, "Cancel folder name").clicked() {
                cancel = true;
            }
        });
        if submit {
            let name = draft.name.trim().to_string();
            if !name.is_empty() && !name.contains('/') && !name.contains('\\') {
                let new_path = draft
                    .parent
                    .as_ref()
                    .map(|parent| format!("{parent}/{name}"))
                    .unwrap_or_else(|| name.clone());
                if let Some(old_path) = draft.rename_path.clone() {
                    app.queue(Action::RenameLibraryFolder(old_path, new_path.clone()));
                } else {
                    app.queue(Action::CreateLibraryFolder(new_path.clone()));
                }
                app.library_folder_filter = new_path;
                app.library_folder_draft = None;
            }
        } else if cancel {
            app.library_folder_draft = None;
        }
    }

    let cache_key = library_rows_cache_key(app, source, &libraries);
    if app.library_cache.key != cache_key {
        let mut rows = collect_rows(app, source, &libraries);
        let needle = app.library_search.trim().to_lowercase();
        if !needle.is_empty() {
            rows.retain(|row| {
                row.name.to_lowercase().contains(&needle)
                    || row.kind.to_lowercase().contains(&needle)
                    || row.detail.to_lowercase().contains(&needle)
                    || row
                        .folder
                        .as_deref()
                        .is_some_and(|folder| folder.to_lowercase().contains(&needle))
                    || row
                        .graphics
                        .as_ref()
                        .is_some_and(|home| home.name.to_lowercase().contains(&needle))
                    || row.library_label.to_lowercase().contains(&needle)
            });
        }
        if app.library_sort_by_uses {
            let ascending = app.library_sort_ascending;
            rows.sort_by_cached_key(|row| {
                let uses_key = if ascending {
                    row.uses
                } else {
                    usize::MAX - row.uses
                };
                (
                    row.folder.as_deref().unwrap_or("").to_lowercase(),
                    uses_key,
                    row.name.to_lowercase(),
                )
            });
        } else {
            rows.sort_by_cached_key(|row| {
                (
                    row.folder.as_deref().unwrap_or("").to_lowercase(),
                    row.name.to_lowercase(),
                    row.library_label.to_lowercase(),
                )
            });
        }
        if !app.library_sort_by_uses && !app.library_sort_ascending {
            rows.reverse();
        }
        let item_keys = rows.iter().map(|row| (row.tab_id, row.key)).collect();
        let audio_only_items = rows
            .iter()
            .filter(|row| row.kind == "audio")
            .map(|row| (row.tab_id, row.key))
            .collect();
        app.library_cache = LibraryCache {
            key: cache_key,
            tree_key: u64::MAX,
            tree_rows: Arc::new(Vec::new()),
            item_keys,
            audio_only_items,
            preview_bounds: None,
            preview_backgrounds: HashMap::new(),
            rows: Arc::new(rows),
        };
    }
    let all_rows = Arc::clone(&app.library_cache.rows);
    let rows = all_rows;
    let tree_key = library_tree_cache_key(app, cache_key);
    if app.library_cache.tree_key != tree_key {
        app.library_cache.tree_rows = Arc::new(library_tree(app, &rows, source));
        app.library_cache.tree_key = tree_key;
    }
    let tree_rows = Arc::clone(&app.library_cache.tree_rows);
    app.library_multi_selection.retain(|selection| {
        app.library_cache
            .item_keys
            .contains(&(selection.tab_id, key_for_item(selection.item)))
    });
    if app
        .library_selection
        .is_some_and(|selection| !app.library_multi_selection.contains(&selection))
    {
        app.library_selection = app.library_multi_selection.last().copied();
    }

    draw_preview(app, ui, app.library_selection);
    preview_grip(app, ui);

    let needle = app.library_search.trim().to_lowercase();

    let selected_single = app
        .library_selection
        .filter(|_| app.library_multi_selection.len() <= 1);
    let selected_audio_only = selected_single.is_some_and(|selection| {
        app.library_cache
            .audio_only_items
            .contains(&(selection.tab_id, key_for_item(selection.item)))
    });
    let mut place_selected: Option<(LibrarySelection, bool)> = None;
    let mut enter_selected = None;
    let mut rename_selected = None;
    let mut delete_selected = None;
    let mut delete_multi_selected = false;
    ui.horizontal_wrapped(|ui| {
        ui.label(
            egui::RichText::new(format!("Items: {}", rows.len()))
                .small()
                .color(app.settings.theme.text_dim.to_color32()),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if app.library_multi_selection.len() > 1 {
                if ui
                    .button(format!(
                        "Delete {} selected",
                        app.library_multi_selection.len()
                    ))
                    .clicked()
                {
                    delete_multi_selected = true;
                }
            } else if let Some(selection) = selected_single {
                let item = selection.item;
                let is_active_tab = Some(selection.tab_id) == active_tab;
                let is_current_q0rg = is_active_tab
                    && matches!(item, LibraryItem::Q0rg(id) if id == app.session.current_q0rg_id);
                let can_place = !is_current_q0rg;
                let place_label = if selected_audio_only {
                    "Place on timeline"
                } else {
                    "Place"
                };
                let place_hint = if selected_audio_only {
                    "Place sound on the active layer at the current frame"
                } else {
                    "Place in the centre of the stage"
                };
                if ui
                    .add_enabled(can_place, egui::Button::new(place_label).small())
                    .on_hover_text(place_hint)
                    .clicked()
                {
                    place_selected = Some((selection, selected_audio_only));
                }
                if is_active_tab {
                    if icon_button_enabled(
                        ui,
                        can_rename_item(app, item),
                        Icon::Rename,
                        "Rename library item (F2)",
                    )
                    .clicked()
                    {
                        rename_selected = Some(item);
                    }
                    let can_delete = !matches!(
                        item,
                        LibraryItem::Q0rg(id) if id == app.state.project.meta.entry_q0rg_id
                    );
                    if icon_button_enabled(ui, can_delete, Icon::Delete, "Delete library item")
                        .clicked()
                    {
                        delete_selected = Some(item);
                    }
                    if let LibraryItem::Q0rg(id) = item {
                        if ui
                            .add_enabled(can_place, egui::Button::new("Edit").small())
                            .clicked()
                        {
                            enter_selected = Some(id);
                        }
                    }
                }
            }
        });
    });

    crate::ui::search_field(ui, &mut app.library_search, "Search library...");
    let scroll_to = step_with_arrows(app, ui, &rows, &tree_rows, active_tab);

    let mut selected: Option<(LibrarySelection, usize, bool, bool, bool)> = None;
    let mut enter: Option<(u64, u16)> = None;
    let mut rename = None;
    let mut delete = None;
    let active_folder_paths = active_tab
        .and_then(|tab_id| app.project_for_document_tab(tab_id))
        .map(|project| project.runtime.library_folders.clone())
        .unwrap_or_default();
    // Share one horizontal viewport for the header and the virtualized rows.
    // Wide names or folder paths should scroll inside the dock, not resize it.
    egui::ScrollArea::horizontal()
        .id_source("library_columns_scroll")
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.add_space(3.0);
            let columns = if showing_all { 5 } else { 4 };
            egui::Grid::new("library_header")
                .num_columns(columns)
                .min_col_width(28.0)
                .spacing([8.0, 3.0])
                .show(ui, |ui| {
                    if header_cell(
                        ui,
                        !app.library_sort_by_uses,
                        if app.library_sort_by_uses {
                            if app.library_sort_ascending {
                                "Uses ↑"
                            } else {
                                "Uses ↓"
                            }
                        } else if app.library_sort_ascending {
                            "Name A-Z"
                        } else {
                            "Name Z-A"
                        },
                    )
                    .on_hover_text("Sort by name; click again to reverse")
                    .clicked()
                    {
                        if app.library_sort_by_uses {
                            app.library_sort_by_uses = false;
                            app.library_sort_ascending = true;
                        } else {
                            app.library_sort_ascending = !app.library_sort_ascending;
                        }
                    }
                    header_label(ui, "Type");
                    if header_cell(ui, app.library_sort_by_uses, "Uses")
                        .on_hover_text("Sort by use count, then by name")
                        .clicked()
                    {
                        if app.library_sort_by_uses {
                            app.library_sort_ascending = !app.library_sort_ascending;
                        } else {
                            app.library_sort_by_uses = true;
                            app.library_sort_ascending = false;
                        }
                    }
                    header_label(ui, "ID");
                    if showing_all {
                        header_label(ui, "Library");
                    }
                    ui.end_row();
                });
            let line = ui.available_rect_before_wrap();
            ui.painter().hline(
                line.x_range(),
                line.top() + 1.5,
                ui.visuals().widgets.noninteractive.bg_stroke,
            );
            ui.add_space(4.0);

            if rows.is_empty() {
                ui.label(
                    egui::RichText::new(if needle.is_empty() {
                        "Import media or create a symbol to get started."
                    } else {
                        "No matching library items"
                    })
                    .small()
                    .color(app.settings.theme.text_dim.to_color32()),
                );
            }

            // Only instantiate widgets for rows intersecting the viewport. A large FLA can
            // contain tens of thousands of library items; building every egui row every
            // frame is pure off-screen work.
            let row_height = ui.spacing().interact_size.y;
            egui::ScrollArea::vertical()
                .id_source(LIBRARY_ITEMS_SCROLL_ID)
                .auto_shrink([false, true])
                .show_rows(ui, row_height, tree_rows.len(), |ui, visible_rows| {
                    if let Some(index) = scroll_to {
                        // `show_rows` places row i at i times this below the top.
                        let pitch = row_height + ui.spacing().item_spacing.y;
                        let top = ui.max_rect().top()
                            + (index as f32 - visible_rows.start as f32) * pitch;
                        ui.scroll_to_rect(
                            Rect::from_min_size(pos2(ui.max_rect().left(), top), vec2(1.0, pitch)),
                            None,
                        );
                    }
                    // Stripes just strong enough to follow a row across.
                    ui.visuals_mut().faint_bg_color = crate::ui::blend(
                        ui.visuals().window_fill,
                        ui.visuals().text_color(),
                        0.035,
                    );
                    // Stripes follow each row's place in the whole list, not
                    // its place among the rows in view, so they hold still
                    // as the list scrolls.
                    egui::Grid::new("library_items")
                        .striped(true)
                        .start_row(visible_rows.start)
                        .num_columns(columns)
                        .min_col_width(28.0)
                        .spacing([8.0, 2.0])
                        .show(ui, |ui| {
                            for tree_index in visible_rows.clone() {
                                let (row_index, depth) = match &tree_rows[tree_index] {
                                    TreeRow::Item { index, depth } => (*index, *depth),
                                    TreeRow::Graphics(folder) => {
                                        graphics_folder_row(
                                            app,
                                            ui,
                                            folder,
                                            !needle.is_empty(),
                                            showing_all.then(|| {
                                                libraries
                                                    .iter()
                                                    .find(|lib| lib.tab_id == folder.tab_id)
                                                    .map(|lib| lib.label.as_str())
                                                    .unwrap_or_default()
                                            }),
                                        );
                                        ui.end_row();
                                        continue;
                                    }
                                    TreeRow::Folder {
                                        tab_id,
                                        path,
                                        depth,
                                    } => {
                                        let tab_id = *tab_id;
                                        let path = path.clone();
                                        let closed = path.as_ref().is_some_and(|p| {
                                            app.library_collapsed_folders
                                                .contains(&(tab_id, p.clone()))
                                        });
                                        let name = path
                                            .as_deref()
                                            .and_then(|p| p.rsplit('/').next())
                                            .unwrap_or("Library root");
                                        let response = ui
                                            .horizontal(|ui| {
                                                ui.add_space(*depth as f32 * 14.0);
                                                library_name_cell(
                                                    ui,
                                                    app.library_folder_filter
                                                        == path.clone().unwrap_or_default(),
                                                    LibraryIcon::Folder(closed),
                                                    name,
                                                    app.settings.theme.accent.to_color32(),
                                                    Sense::click_and_drag(),
                                                )
                                            })
                                            .inner;
                                        if response.clicked() {
                                            app.library_folder_filter =
                                                path.clone().unwrap_or_default();
                                            app.library_selection = None;
                                            app.library_multi_selection.clear();
                                            app.session.selection = Selection::None;
                                        }
                                        let clicked_icon = response.clicked()
                                            && response.interact_pointer_pos().is_some_and(|p| {
                                                p.x < response.rect.left()
                                                    + ui.spacing().button_padding.x
                                                    + LIBRARY_ICON_SIZE
                                                    + LIBRARY_ICON_GAP
                                            });
                                        if response.double_clicked() || clicked_icon {
                                            if let Some(path) = &path {
                                                let key = (tab_id, path.clone());
                                                if !app.library_collapsed_folders.remove(&key) {
                                                    app.library_collapsed_folders.insert(key);
                                                }
                                            }
                                        }
                                        if let Some(path) = &path {
                                            response.dnd_set_drag_payload(FolderDrag {
                                                tab_id,
                                                path: path.clone(),
                                            });
                                        }
                                        if response.dragged() {
                                            draw_library_drag_preview(
                                                ui.ctx(),
                                                LibraryIcon::Folder(closed),
                                                name,
                                                app.settings.theme.accent.to_color32(),
                                            );
                                        }
                                        if response
                                            .dnd_hover_payload::<LibraryDragPayload>()
                                            .is_some()
                                            || response.dnd_hover_payload::<FolderDrag>().is_some()
                                        {
                                            ui.painter().rect_stroke(
                                                response.rect.expand(2.0),
                                                2.0,
                                                Stroke::new(
                                                    1.5_f32,
                                                    app.settings.theme.accent.to_color32(),
                                                ),
                                            );
                                        }
                                        folder_drop(app, &response, tab_id, path.clone());
                                        if Some(tab_id) == active_tab {
                                            response.context_menu(|ui| {
                                                if ui.button("New folder").clicked() {
                                                    app.library_folder_draft =
                                                        Some(crate::app::LibraryFolderDraft {
                                                            parent: path.clone(),
                                                            rename_path: None,
                                                            name: String::new(),
                                                        });
                                                    ui.close_menu();
                                                }
                                                if let Some(path) = &path {
                                                    if ui.button("Rename folder").clicked() {
                                                        app.library_folder_draft =
                                                            Some(crate::app::LibraryFolderDraft {
                                                                parent: path
                                                                    .rsplit_once('/')
                                                                    .map(|(p, _)| p.to_string()),
                                                                rename_path: Some(path.clone()),
                                                                name: name.to_string(),
                                                            });
                                                        ui.close_menu();
                                                    }
                                                    if ui.button("Delete folder").clicked() {
                                                        app.queue(Action::DeleteLibraryFolder(
                                                            path.clone(),
                                                        ));
                                                        ui.close_menu();
                                                    }
                                                }
                                            });
                                        }
                                        cell(ui, "folder");
                                        ui.label("");
                                        ui.label("");
                                        if showing_all {
                                            cell(
                                                ui,
                                                libraries
                                                    .iter()
                                                    .find(|lib| lib.tab_id == tab_id)
                                                    .map(|lib| lib.label.as_str())
                                                    .unwrap_or_default(),
                                            );
                                        }
                                        ui.end_row();
                                        continue;
                                    }
                                };
                                let row = &rows[row_index];
                                let payload = item_for_key(row.key);
                                let row_selection = LibrarySelection {
                                    tab_id: row.tab_id,
                                    item: payload,
                                };
                                let is_selected =
                                    app.library_multi_selection.contains(&row_selection);
                                let row_is_active = Some(row.tab_id) == active_tab;
                                let drag_payload = LibraryDragPayload {
                                    source_tab_id: row.tab_id,
                                    item: payload,
                                };
                                let response = ui
                                    .horizontal(|ui| {
                                        ui.add_space(depth as f32 * 14.0);
                                        library_name_cell(
                                            ui,
                                            is_selected,
                                            row.icon,
                                            &truncate_label(&row.name, 28),
                                            app.settings.theme.accent.to_color32(),
                                            Sense::click_and_drag(),
                                        )
                                    })
                                    .inner;
                                // Every open project is a real source library. The payload
                                // carries its tab id so identical project-local asset/q0rg ids
                                // can never alias during a cross-project drop.
                                response.dnd_set_drag_payload(drag_payload);
                                if response.dragged() {
                                    draw_library_drag_preview(
                                        ui.ctx(),
                                        row.icon,
                                        &row.name,
                                        app.settings.theme.accent.to_color32(),
                                    );
                                }
                                let audio_only = row.kind == "audio";
                                let drag_hint = if audio_only {
                                    if row_is_active {
                                        "Drag onto timeline to place"
                                    } else {
                                        "Drag onto timeline to copy into current project"
                                    }
                                } else if row_is_active {
                                    "Drag onto stage to place"
                                } else {
                                    "Drag onto stage to copy into current project"
                                };
                                let response = response.on_hover_text(format!(
                                    "{}\n{}\n{}\nFolder: {}\n{drag_hint}",
                                    row.name,
                                    row.detail,
                                    row.library_label,
                                    match (&row.folder, &row.graphics) {
                                        (Some(folder), _) => folder.clone(),
                                        (None, Some(home)) => format!("Graphics / {}", home.name),
                                        (None, None) => "Unfoldered".to_string(),
                                    }
                                ));
                                if row_is_active {
                                    response.clone().context_menu(|ui| {
                                        let is_current_q0rg = matches!(
                                            payload,
                                            LibraryItem::Q0rg(id) if id == app.session.current_q0rg_id
                                        );
                                        if !is_current_q0rg {
                                            let label = if audio_only {
                                                "Place on timeline"
                                            } else {
                                                "Place on stage"
                                            };
                                            if ui.button(label).clicked() {
                                                place_selected = Some((row_selection, audio_only));
                                                ui.close_menu();
                                            }
                                        }
                                        if can_rename_item(app, payload)
                                            && ui.button("Rename").clicked()
                                        {
                                            rename = Some(payload);
                                            ui.close_menu();
                                        }
                                        if is_selected
                                            && app.library_multi_selection.len() > 1
                                        {
                                            if ui
                                                .button(format!(
                                                    "Delete {} selected",
                                                    app.library_multi_selection.len()
                                                ))
                                                .clicked()
                                            {
                                                delete_multi_selected = true;
                                                ui.close_menu();
                                            }
                                        } else {
                                            let can_delete = !matches!(
                                                payload,
                                                LibraryItem::Q0rg(id)
                                                    if id == app.state.project.meta.entry_q0rg_id
                                            );
                                            if can_delete && ui.button("Delete").clicked() {
                                                delete = Some(payload);
                                                ui.close_menu();
                                            }
                                        }
                                        ui.menu_button("Move to folder", |ui| {
                                            if ui.button("Unfoldered").clicked() {
                                                app.queue(Action::MoveLibraryItemToFolder(
                                                    payload, None,
                                                ));
                                                ui.close_menu();
                                            }
                                            for folder in &active_folder_paths {
                                                if ui.button(folder).clicked() {
                                                    app.queue(Action::MoveLibraryItemToFolder(
                                                        payload,
                                                        Some(folder.clone()),
                                                    ));
                                                    ui.close_menu();
                                                }
                                            }
                                        });
                                        crate::plugins::menu_items(
                                            app,
                                            ui,
                                            "library_menu",
                                            vec![crate::plugins::library_value(payload)],
                                        );
                                    });
                                }
                                if response.clicked() || response.drag_started() {
                                    let (control, shift) = ui.input(|input| {
                                        (input.modifiers.command, input.modifiers.shift)
                                    });
                                    selected = Some((
                                        row_selection,
                                        row_index,
                                        control,
                                        shift,
                                        response.drag_started(),
                                    ));
                                }
                                if response.double_clicked() {
                                    match row.key {
                                        LibraryKey::Q0rg(id) => enter = Some((row.tab_id, id)),
                                        LibraryKey::Asset(id) if row.icon == LibraryIcon::Model => {
                                            app.queue(crate::app::Action::EditModel(id));
                                        }
                                        LibraryKey::Asset(_) if audio_only => {
                                            place_selected = Some((row_selection, true));
                                        }
                                        LibraryKey::Asset(_) => {}
                                    }
                                }
                                cell(ui, row.kind);
                                cell(ui, &row.uses.to_string());
                                cell(
                                    ui,
                                    &match row.key {
                                        LibraryKey::Q0rg(id) | LibraryKey::Asset(id) => {
                                            id.to_string()
                                        }
                                    },
                                );
                                if showing_all {
                                    cell(ui, &row.library_label);
                                }
                                ui.end_row();
                            }
                        });
                });
        });

    if let Some((selection, row_index, control, shift, dragging)) = selected {
        if dragging {
            if !app.library_multi_selection.contains(&selection) {
                app.library_multi_selection = vec![selection];
            }
            app.library_selection = Some(selection);
            app.library_selection_anchor = Some(selection);
        } else if shift {
            let anchor = app
                .library_selection_anchor
                .filter(|anchor| anchor.tab_id == selection.tab_id);
            let visible_items: Vec<_> = tree_rows
                .iter()
                .filter_map(|r| {
                    if let TreeRow::Item { index, .. } = r {
                        Some(*index)
                    } else {
                        None
                    }
                })
                .collect();
            let anchor_index = anchor.and_then(|anchor| {
                visible_items.iter().position(|index| {
                    let row = &rows[*index];
                    row.tab_id == anchor.tab_id && row.key == key_for_item(anchor.item)
                })
            });
            if let (Some(anchor_index), Some(focus_index)) = (
                anchor_index,
                visible_items.iter().position(|index| *index == row_index),
            ) {
                let start = anchor_index.min(focus_index);
                let end = anchor_index
                    .max(focus_index)
                    .min(visible_items.len().saturating_sub(1));
                app.library_multi_selection = visible_items[start..=end]
                    .iter()
                    .map(|index| &rows[*index])
                    .filter(|row| row.tab_id == selection.tab_id)
                    .map(|row| LibrarySelection {
                        tab_id: row.tab_id,
                        item: item_for_key(row.key),
                    })
                    .collect();
                app.library_selection = Some(selection);
            } else {
                app.library_multi_selection = vec![selection];
                app.library_selection = Some(selection);
                app.library_selection_anchor = Some(selection);
            }
        } else if control {
            if app
                .library_multi_selection
                .iter()
                .any(|selected| selected.tab_id != selection.tab_id)
            {
                app.library_multi_selection.clear();
                app.library_selection_anchor = Some(selection);
            }
            if let Some(index) = app
                .library_multi_selection
                .iter()
                .position(|item| *item == selection)
            {
                app.library_multi_selection.remove(index);
                app.library_selection = app.library_multi_selection.last().copied();
            } else {
                app.library_multi_selection.push(selection);
                app.library_selection = Some(selection);
            }
            if app
                .library_selection_anchor
                .is_none_or(|anchor| anchor.tab_id != selection.tab_id)
            {
                app.library_selection_anchor = Some(selection);
            }
        } else {
            app.library_multi_selection = vec![selection];
            app.library_selection = Some(selection);
            app.library_selection_anchor = Some(selection);
        }

        if app.library_multi_selection.len() == 1 {
            if let Some(selection) = app.library_multi_selection.first().copied() {
                if Some(selection.tab_id) == active_tab {
                    app.session.selection = match selection.item {
                        LibraryItem::Q0rg(id) => Selection::Q0rg(id),
                        LibraryItem::Asset(id) => Selection::Asset(id),
                    };
                }
            }
        } else {
            app.session.selection = Selection::None;
        }
    }
    if let Some((selection, is_audio)) = place_selected {
        let payload = LibraryDragPayload {
            source_tab_id: selection.tab_id,
            item: selection.item,
        };
        if is_audio {
            let max_frame = app
                .state
                .project
                .q0rgs
                .iter()
                .find(|q| q.q0rg_id == app.session.current_q0rg_id)
                .map(|q| q.frame_count.saturating_sub(1))
                .unwrap_or(0);
            let frame = app.session.timeline_frame().min(max_frame);
            app.queue(Action::PlaceLibraryDragOnTimeline(
                payload,
                app.session.current_layer_id,
                frame,
            ));
            if crate::touch::ENABLED {
                app.touch.on_audio_placed();
            }
        } else {
            let center = q0s_format::v2::Vec2::new(
                app.state.project.meta.stage_width as f32 * 0.5,
                app.state.project.meta.stage_height as f32 * 0.5,
            );
            if Some(selection.tab_id) == active_tab {
                app.queue(Action::PlaceLibraryItemAt(selection.item, center));
            } else {
                app.queue(Action::PlaceLibraryDragAt(payload, center));
            }
            if crate::touch::ENABLED {
                app.touch.on_stage_item_placed();
            }
        }
    }
    if let Some((tab_id, id)) = enter {
        if Some(tab_id) != active_tab {
            app.queue(Action::SwitchDocumentTab(tab_id));
        }
        app.queue(Action::EnterQ0rg(id));
    } else if let Some(id) = enter_selected {
        app.queue(Action::EnterQ0rg(id));
    }
    if ui.input(|input| input.key_pressed(egui::Key::F2)) && app.library_multi_selection.len() <= 1
    {
        rename_selected = selected_library_item(app).filter(|item| can_rename_item(app, *item));
    }
    if let Some(item) = rename.or(rename_selected) {
        begin_rename(app, item);
    }
    if let Some(item) = delete.or(delete_selected) {
        app.queue(Action::DeleteLibraryItem(item));
    }
    if delete_multi_selected {
        let items = app
            .library_multi_selection
            .iter()
            .filter(|selection| Some(selection.tab_id) == active_tab)
            .map(|selection| selection.item)
            .collect();
        app.queue(Action::DeleteLibraryItems(items));
    }
    render_rename_dialog(app, ui.ctx());
}

/// Each open project tab keeps the library it last showed, here in the
/// editor only (never in the .q1s), and a tab not seen yet shows its own
/// library. Closing a tab forgets it.
fn remember_view_per_tab(
    app: &mut EditorApp,
    ctx: &egui::Context,
    active_tab: Option<u64>,
    libraries: &[crate::app::ProjectLibrarySummary],
) {
    #[derive(Clone, Default)]
    struct Views {
        shown_for: Option<u64>,
        by_tab: HashMap<u64, (Option<LibrarySource>, String)>,
    }
    let id = egui::Id::new("library_view_per_tab");
    let mut views = ctx.data(|d| d.get_temp::<Views>(id)).unwrap_or_default();
    views
        .by_tab
        .retain(|tab, _| libraries.iter().any(|library| library.tab_id == *tab));
    if views.shown_for != active_tab {
        if let Some(previous) = views.shown_for {
            views.by_tab.insert(
                previous,
                (app.library_source, app.library_folder_filter.clone()),
            );
        }
        if let Some(tab) = active_tab {
            let (source, folder) = views
                .by_tab
                .get(&tab)
                .cloned()
                .unwrap_or((Some(LibrarySource::Project(tab)), String::new()));
            app.library_source = source;
            app.library_folder_filter = folder;
            app.library_selection = None;
            app.library_multi_selection.clear();
            app.library_selection_anchor = None;
        }
        views.shown_for = active_tab;
    }
    ctx.data_mut(|d| d.insert_temp(id, views));
}

/// Up and Down move the selection through the list's items while the
/// pointer is over the library, and nothing is being typed. Returns the
/// tree row to bring into view.
fn step_with_arrows(
    app: &mut EditorApp,
    ui: &mut Ui,
    rows: &[LibraryRow],
    tree_rows: &[TreeRow],
    active_tab: Option<u64>,
) -> Option<usize> {
    if !ui.rect_contains_pointer(ui.max_rect()) || ui.ctx().wants_keyboard_input() {
        return None;
    }
    let step: isize = ui.input_mut(|input| {
        if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
            1
        } else if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
            -1
        } else {
            0
        }
    });
    if step == 0 {
        return None;
    }
    let items: Vec<(usize, usize)> = tree_rows
        .iter()
        .enumerate()
        .filter_map(|(tree_index, row)| match row {
            TreeRow::Item { index, .. } => Some((tree_index, *index)),
            _ => None,
        })
        .collect();
    let last = items.len().checked_sub(1)?;
    let current = app.library_selection.and_then(|selection| {
        items.iter().position(|(_, index)| {
            let row = &rows[*index];
            row.tab_id == selection.tab_id && row.key == key_for_item(selection.item)
        })
    });
    let next = match current {
        Some(position) => position.saturating_add_signed(step).min(last),
        None if step > 0 => 0,
        None => last,
    };
    let (tree_index, row_index) = items[next];
    let row = &rows[row_index];
    let selection = LibrarySelection {
        tab_id: row.tab_id,
        item: item_for_key(row.key),
    };
    app.library_multi_selection = vec![selection];
    app.library_selection = Some(selection);
    app.library_selection_anchor = Some(selection);
    if Some(row.tab_id) == active_tab {
        app.session.selection = match selection.item {
            LibraryItem::Q0rg(id) => Selection::Q0rg(id),
            LibraryItem::Asset(id) => Selection::Asset(id),
        };
    }
    Some(tree_index)
}

fn selected_library_item(app: &EditorApp) -> Option<LibraryItem> {
    let selection = app.library_selection?;
    (Some(selection.tab_id) == app.active_project_tab_id()).then_some(selection.item)
}

fn key_for_item(item: LibraryItem) -> LibraryKey {
    match item {
        LibraryItem::Q0rg(id) => LibraryKey::Q0rg(id),
        LibraryItem::Asset(id) => LibraryKey::Asset(id),
    }
}

fn item_for_key(key: LibraryKey) -> LibraryItem {
    match key {
        LibraryKey::Q0rg(id) => LibraryItem::Q0rg(id),
        LibraryKey::Asset(id) => LibraryItem::Asset(id),
    }
}

pub(crate) fn library_drag_item_is_audio_only(
    app: &EditorApp,
    payload: LibraryDragPayload,
) -> bool {
    app.library_cache
        .audio_only_items
        .contains(&(payload.source_tab_id, key_for_item(payload.item)))
}

fn can_rename_item(app: &EditorApp, item: LibraryItem) -> bool {
    match item {
        LibraryItem::Q0rg(id) => app
            .state
            .project
            .q0rgs
            .iter()
            .any(|q0rg| q0rg.q0rg_id == id),
        LibraryItem::Asset(id) => {
            app.state
                .project
                .assets
                .iter()
                .any(|asset| asset.id() == id && matches!(asset, Asset::Vector(_) | Asset::Q0v(_)))
                && !app
                    .state
                    .project
                    .asset_names
                    .get(&id)
                    .is_some_and(|name| crate::text_tool::decode_source(name).is_some())
        }
    }
}

fn library_item_name(app: &EditorApp, item: LibraryItem) -> Option<String> {
    match item {
        LibraryItem::Q0rg(id) => app
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == id)
            .map(|q0rg| q0rg.name.clone()),
        LibraryItem::Asset(id) => app
            .state
            .project
            .assets
            .iter()
            .find(|asset| asset.id() == id && matches!(asset, Asset::Vector(_) | Asset::Q0v(_)))
            .map(|asset| {
                app.state
                    .project
                    .asset_names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| match asset {
                        Asset::Q0v(media)
                            if crate::audio::q0v_is_audio_only_bytes(&media.bytes) =>
                        {
                            format!("Audio {id}")
                        }
                        Asset::Q0v(_) => format!("Video {id}"),
                        _ => format!("Vector {id}"),
                    })
            }),
    }
}

fn begin_rename(app: &mut EditorApp, item: LibraryItem) {
    let Some(draft) = library_item_name(app, item) else {
        return;
    };
    app.session.library_rename = Some(LibraryRename {
        item,
        draft,
        focus_requested: true,
    });
}

fn render_rename_dialog(app: &mut EditorApp, ctx: &egui::Context) {
    let Some(mut rename) = app.session.library_rename.take() else {
        return;
    };
    let title = match rename.item {
        LibraryItem::Q0rg(_) => "Rename symbol",
        LibraryItem::Asset(_) => "Rename asset",
    };
    let mut open = true;
    let mut submit = false;
    let mut cancel = false;
    crate::dialog::Dialog::new(title)
        .id(egui::Id::new("library_rename_dialog"))
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .collapsible(false)
        .resizable(false)
        .open(&mut open)
        .fit_to_screen(ctx)
        .show(ctx, |ui| {
            let response = ui.add(
                egui::TextEdit::singleline(&mut rename.draft)
                    .desired_width(280.0)
                    .hint_text("Name"),
            );
            if rename.focus_requested {
                response.request_focus();
                rename.focus_requested = false;
            }
            if (response.has_focus() || response.lost_focus())
                && ui.input(|input| input.key_pressed(egui::Key::Enter))
                && !rename.draft.trim().is_empty()
            {
                submit = true;
            }
            if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                cancel = true;
            }
            ui.horizontal(|ui| {
                let valid = !rename.draft.trim().is_empty();
                if ui.add_enabled(valid, egui::Button::new("Rename")).clicked() {
                    submit = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });

    if submit && open && !cancel && !rename.draft.trim().is_empty() {
        app.queue(Action::RenameLibraryItem(rename.item, rename.draft));
    } else if open && !cancel {
        app.session.library_rename = Some(rename);
    }
}

const LIBRARY_ITEMS_SCROLL_ID: &str = "library_items_scroll";

#[cfg(test)]
fn show_library_items_scroll<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    egui::ScrollArea::vertical()
        .id_source(LIBRARY_ITEMS_SCROLL_ID)
        .auto_shrink([false, true])
        .show(ui, add_contents)
        .inner
}
const LIBRARY_ICON_SIZE: f32 = 14.0;
const LIBRARY_ICON_GAP: f32 = 5.0;

fn draw_library_drag_preview(ctx: &egui::Context, icon: LibraryIcon, name: &str, accent: Color32) {
    let Some(pointer) = ctx.pointer_interact_pos() else {
        return;
    };
    let style = ctx.style();
    let visuals = &style.visuals;
    let text_color = visuals.widgets.active.fg_stroke.color;
    let font_id = TextStyle::Button.resolve(&style);
    let label = truncate_label(name, 28);
    let galley = ctx.fonts(|fonts| fonts.layout_no_wrap(label, font_id, text_color));
    let padding = vec2(8.0, 5.0);
    let content_height = galley.size().y.max(LIBRARY_ICON_SIZE);
    let size = vec2(
        padding.x * 2.0 + LIBRARY_ICON_SIZE + LIBRARY_ICON_GAP + galley.size().x,
        padding.y * 2.0 + content_height,
    );
    let rect = Rect::from_min_size(pointer + vec2(12.0, 12.0), size);
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Tooltip,
        egui::Id::new("library_drag_preview"),
    ));
    painter.add(egui::Shape::mesh(
        visuals
            .window_shadow
            .tessellate(rect, visuals.window_rounding),
    ));
    painter.rect(
        rect,
        visuals.window_rounding,
        visuals.window_fill,
        Stroke::new(1.0_f32, accent),
    );
    let content = rect.shrink2(padding);
    let icon_rect = Rect::from_center_size(
        pos2(content.left() + LIBRARY_ICON_SIZE * 0.5, content.center().y),
        vec2(LIBRARY_ICON_SIZE, LIBRARY_ICON_SIZE),
    );
    draw_library_icon(&painter, icon_rect, icon, text_color, accent);
    painter.galley(
        pos2(
            icon_rect.right() + LIBRARY_ICON_GAP,
            content.center().y - galley.size().y * 0.5,
        ),
        galley,
        text_color,
    );
}

/// A sortable column heading: small and quiet, brighter while it sorts.
fn header_cell(ui: &mut Ui, active: bool, text: &str) -> Response {
    let color = if active {
        ui.visuals().strong_text_color()
    } else {
        ui.visuals().weak_text_color()
    };
    ui.add(
        egui::Label::new(egui::RichText::new(text).small().strong().color(color))
            .sense(Sense::click()),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A column heading that does not sort.
fn header_label(ui: &mut Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .small()
            .strong()
            .color(ui.visuals().weak_text_color()),
    );
}

/// A detail cell beside an item's name: smaller and dimmer than the name.
fn cell(ui: &mut Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .small()
            .color(ui.visuals().weak_text_color()),
    );
}

fn library_name_cell(
    ui: &mut Ui,
    selected: bool,
    icon: LibraryIcon,
    name: &str,
    accent: Color32,
    sense: Sense,
) -> Response {
    let button_padding = ui.spacing().button_padding;
    let galley = egui::WidgetText::from(name.to_owned()).into_galley(
        ui,
        None,
        f32::INFINITY,
        TextStyle::Button,
    );
    let content_height = galley.size().y.max(LIBRARY_ICON_SIZE);
    let desired_size = vec2(
        button_padding.x * 2.0 + LIBRARY_ICON_SIZE + LIBRARY_ICON_GAP + galley.size().x,
        (button_padding.y * 2.0 + content_height).max(ui.spacing().interact_size.y),
    );
    let (rect, response) = ui.allocate_at_least(desired_size, sense);
    response.widget_info(|| {
        WidgetInfo::selected(WidgetType::SelectableLabel, selected, name.to_owned())
    });

    if ui.is_rect_visible(response.rect) {
        // The same surface as the tool buttons: an eased hover glow, and
        // the selection gradient with the accent around it.
        crate::ui::paint_control(ui, &response, rect, 5.0, selected);
        let visuals = ui.style().interact_selectable(&response, selected);

        let content = rect.shrink2(button_padding);
        let icon_rect = Rect::from_center_size(
            pos2(content.left() + LIBRARY_ICON_SIZE * 0.5, content.center().y),
            vec2(LIBRARY_ICON_SIZE, LIBRARY_ICON_SIZE),
        );
        draw_library_icon(ui.painter(), icon_rect, icon, visuals.text_color(), accent);
        let text_pos = pos2(
            icon_rect.right() + LIBRARY_ICON_GAP,
            content.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(text_pos, galley, visuals.text_color());
    }

    response
}

fn draw_library_icon(
    painter: &egui::Painter,
    rect: Rect,
    icon: LibraryIcon,
    foreground: Color32,
    accent: Color32,
) {
    let rect = rect.shrink(1.0);
    let strong = Stroke::new(1.35_f32, accent);
    let quiet = Stroke::new(1.1_f32, foreground);

    match icon {
        LibraryIcon::Folder(closed) => {
            crate::panels::timeline::draw_layer_icon(
                painter,
                rect,
                q0s_format::v2::LayerKind::Folder,
                closed,
                foreground,
                accent,
            );
        }
        LibraryIcon::Graphics(open) => {
            crate::ui::paint_icon(
                painter,
                rect,
                crate::ui::Icon::Graphics,
                if open { accent } else { foreground },
            );
        }
        LibraryIcon::Stage => {
            let screen = Rect::from_min_max(rect.min, pos2(rect.max.x, rect.max.y - 3.5));
            painter.rect_stroke(screen, 1.5, strong);
            let stem_top = pos2(screen.center().x, screen.bottom());
            let stem_bottom = pos2(screen.center().x, rect.bottom() - 0.5);
            painter.line_segment([stem_top, stem_bottom], quiet);
            painter.line_segment(
                [
                    pos2(rect.center().x - 3.0, rect.bottom() - 0.5),
                    pos2(rect.center().x + 3.0, rect.bottom() - 0.5),
                ],
                quiet,
            );
        }
        LibraryIcon::Symbol => {
            let rear = Rect::from_min_max(
                pos2(rect.left() + 3.0, rect.top()),
                pos2(rect.right(), rect.bottom() - 3.0),
            );
            let front = Rect::from_min_max(
                pos2(rect.left(), rect.top() + 3.0),
                pos2(rect.right() - 3.0, rect.bottom()),
            );
            painter.rect_stroke(rear, 1.5, quiet);
            painter.rect_stroke(front, 1.5, strong);
        }
        LibraryIcon::Vector => {
            let a = pos2(rect.left() + 0.5, rect.bottom() - 1.0);
            let b = pos2(rect.center().x, rect.top() + 1.0);
            let c = pos2(rect.right() - 0.5, rect.bottom() - 2.0);
            painter.line_segment([a, b], strong);
            painter.line_segment([b, c], strong);
            for point in [a, b, c] {
                painter.circle_filled(point, 1.8, foreground);
                painter.circle_stroke(point, 1.8, Stroke::new(0.8_f32, accent));
            }
        }
        LibraryIcon::Video => {
            painter.rect_stroke(rect, 1.5, quiet);
            let center = rect.center();
            painter.add(egui::Shape::convex_polygon(
                vec![
                    pos2(center.x - 2.0, center.y - 3.5),
                    pos2(center.x - 2.0, center.y + 3.5),
                    pos2(center.x + 4.0, center.y),
                ],
                accent,
                Stroke::NONE,
            ));
        }
        LibraryIcon::Audio => {
            let mid = rect.center().y;
            painter.add(egui::Shape::convex_polygon(
                vec![
                    pos2(rect.left() + 1.0, mid - 2.0),
                    pos2(rect.left() + 4.0, mid - 2.0),
                    pos2(rect.left() + 7.0, mid - 5.0),
                    pos2(rect.left() + 7.0, mid + 5.0),
                    pos2(rect.left() + 4.0, mid + 2.0),
                    pos2(rect.left() + 1.0, mid + 2.0),
                ],
                accent,
                Stroke::NONE,
            ));
            painter.line_segment(
                [
                    pos2(rect.left() + 9.0, mid - 3.5),
                    pos2(rect.left() + 11.0, mid),
                ],
                quiet,
            );
            painter.line_segment(
                [
                    pos2(rect.left() + 11.0, mid),
                    pos2(rect.left() + 9.0, mid + 3.5),
                ],
                quiet,
            );
            painter.line_segment(
                [pos2(rect.left() + 11.0, mid - 5.0), pos2(rect.right(), mid)],
                strong,
            );
            painter.line_segment(
                [pos2(rect.right(), mid), pos2(rect.left() + 11.0, mid + 5.0)],
                strong,
            );
        }
        LibraryIcon::Model => {
            // A cube seen from above a corner.
            let c = rect.center();
            let r = rect.width().min(rect.height()) * 0.42;
            let top = pos2(c.x, c.y - r);
            let left = pos2(c.x - r * 0.87, c.y - r * 0.5);
            let right = pos2(c.x + r * 0.87, c.y - r * 0.5);
            let middle = c;
            let low_left = pos2(c.x - r * 0.87, c.y + r * 0.5);
            let low_right = pos2(c.x + r * 0.87, c.y + r * 0.5);
            let bottom = pos2(c.x, c.y + r);
            painter.add(egui::Shape::convex_polygon(
                vec![top, right, middle, left],
                accent.gamma_multiply(0.55),
                Stroke::NONE,
            ));
            for (a, b) in [
                (top, right),
                (right, low_right),
                (low_right, bottom),
                (bottom, low_left),
                (low_left, left),
                (left, top),
                (left, middle),
                (middle, right),
                (middle, bottom),
            ] {
                painter.line_segment([a, b], strong);
            }
        }
        LibraryIcon::Bitmap => {
            painter.rect_stroke(rect, 1.5, quiet);
            painter.circle_filled(pos2(rect.right() - 3.0, rect.top() + 3.0), 1.4, accent);
            let left = pos2(rect.left() + 1.5, rect.bottom() - 2.0);
            let peak = pos2(rect.left() + 5.0, rect.top() + 5.5);
            let valley = pos2(rect.left() + 7.5, rect.bottom() - 4.0);
            let right = pos2(rect.right() - 1.5, rect.bottom() - 2.0);
            painter.line_segment([left, peak], strong);
            painter.line_segment([peak, valley], strong);
            painter.line_segment([valley, right], strong);
        }
    }
}

fn collect_rows(
    app: &EditorApp,
    source: LibrarySource,
    libraries: &[ProjectLibrarySummary],
) -> Vec<LibraryRow> {
    let mut rows = Vec::new();
    for library in libraries {
        if matches!(source, LibrarySource::Project(tab_id) if tab_id != library.tab_id) {
            continue;
        }
        if let Some(project) = app.project_for_document_tab(library.tab_id) {
            rows.extend(collect_rows_for_project(
                project,
                library.tab_id,
                &library.label,
            ));
        }
    }
    rows
}

fn library_use_counts(project: &ProjectV2) -> (HashMap<u16, usize>, HashMap<u16, usize>) {
    let mut q0rg_uses = HashMap::with_capacity(project.q0rgs.len());
    let mut asset_uses = HashMap::with_capacity(project.assets.len());
    for placement in project
        .q0rgs
        .iter()
        .flat_map(|owner| owner.layers.iter())
        .flat_map(|layer| layer.placements.iter())
    {
        match placement.target {
            Target::Q0rg(id) => *q0rg_uses.entry(id).or_insert(0) += 1,
            Target::Asset(id) => *asset_uses.entry(id).or_insert(0) += 1,
        }
    }
    (q0rg_uses, asset_uses)
}

fn collect_rows_for_project(
    project: &ProjectV2,
    tab_id: u64,
    library_label: &str,
) -> Vec<LibraryRow> {
    // Usage counts used to scan every placement once per library row. On imported
    // FLA projects with thousands of symbols/assets that made Library O(items *
    // placements) every UI frame. Count all targets once instead.
    let (q0rg_uses, asset_uses) = library_use_counts(project);
    let owners = crate::graphics::resolve_graphics_owners(project);
    let homes: HashMap<u16, GraphicsHome> = crate::graphics::folders(project, owners.values())
        .into_iter()
        .enumerate()
        .map(|(rank, (q0rg_id, name))| {
            (
                q0rg_id,
                GraphicsHome {
                    q0rg_id,
                    rank,
                    name: Arc::from(name),
                },
            )
        })
        .collect();
    let mut rows = Vec::with_capacity(project.q0rgs.len() + project.assets.len());
    for q0rg in &project.q0rgs {
        if q0rg.q0rg_id == project.meta.entry_q0rg_id || crate::graphics::is_group_q0rg(q0rg) {
            continue;
        }
        let uses = q0rg_uses.get(&q0rg.q0rg_id).copied().unwrap_or(0);
        rows.push(LibraryRow {
            tab_id,
            library_label: library_label.to_string(),
            key: LibraryKey::Q0rg(q0rg.q0rg_id),
            icon: LibraryIcon::for_q0rg(q0rg.q0rg_id, project.meta.entry_q0rg_id),
            name: q0rg.name.clone(),
            kind: "q0rg",
            uses,
            detail: format!("{} frames / {} layers", q0rg.frame_count, q0rg.layers.len()),
            folder: project
                .runtime
                .library_item_folders
                .get(&q0s_format::v2::LibraryItemReference::Q0rg(q0rg.q0rg_id))
                .cloned(),
            graphics: None,
        });
    }
    for asset in &project.assets {
        if matches!(asset, Asset::Rig(_)) {
            continue;
        }
        let id = asset.id();
        let folder = project
            .runtime
            .library_item_folders
            .get(&q0s_format::v2::LibraryItemReference::Asset(id))
            .cloned();
        // A plain drawing shows in the graphics folder of the timeline that
        // uses it; one nothing uses is left out of the library and the file.
        let graphics = match asset {
            Asset::Vector(_)
                if folder.is_none()
                    && crate::graphics::plain_name(
                        project.asset_names.get(&id).map(String::as_str),
                    ) =>
            {
                let Some(owner) = owners.get(&id) else {
                    continue;
                };
                homes.get(owner).cloned()
            }
            _ => None,
        };
        let uses = asset_uses.get(&id).copied().unwrap_or(0);
        let (name, kind, detail) = match asset {
            Asset::Raster(raster) => (
                project
                    .asset_names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| format!("Raster {id}")),
                "raster",
                format!("{} tiles", raster.tiles.len()),
            ),
            Asset::Bitmap(bitmap) => (
                format!("Bitmap {id}"),
                "bitmap",
                format!("{} x {} px", bitmap.width, bitmap.height),
            ),
            Asset::Vector(vector) => {
                if let Some((name, size)) = project.asset_names.get(&id).and_then(|name| {
                    crate::text_tool::decode_source(name).map(|(_, size)| {
                        (
                            crate::text_tool::display_name(name).unwrap_or_default(),
                            size,
                        )
                    })
                }) {
                    (
                        name,
                        "text",
                        format!("{} px / {} contours", size as u16, vector.paths.len()),
                    )
                } else {
                    (
                        project
                            .asset_names
                            .get(&id)
                            .cloned()
                            .unwrap_or_else(|| format!("Vector {id}")),
                        "vector",
                        format!("{} contours", vector.paths.len()),
                    )
                }
            }
            Asset::Q0v(video) => {
                let header = q0video::q0v::probe_header(&video.bytes).ok();
                if let Some(header) = header
                    .as_ref()
                    .filter(|header| header.spec.audio && !header.spec.video)
                {
                    let seconds = header.audio_samples_per_channel as f64
                        / f64::from(header.spec.audio_sample_rate.max(1));
                    (
                        project
                            .asset_names
                            .get(&id)
                            .cloned()
                            .unwrap_or_else(|| format!("Audio {id}")),
                        "audio",
                        format!(
                            "{seconds:.2}s / {} hz / {} ch",
                            header.spec.audio_sample_rate, header.spec.audio_channels
                        ),
                    )
                } else {
                    (
                        project
                            .asset_names
                            .get(&id)
                            .cloned()
                            .unwrap_or_else(|| format!("Video {id}")),
                        "q0v",
                        header
                            .map(|header| {
                                format!(
                                    "{} x {} px / {} frames / {} fps",
                                    header.spec.width,
                                    header.spec.height,
                                    header.spec.timeline_frames,
                                    header.spec.fps
                                )
                            })
                            .unwrap_or_else(|| "invalid q0v".to_string()),
                    )
                }
            }
            Asset::Rig(rig) => (
                format!("Rig {}", rig.owner_q0rg_id),
                "rig",
                format!(
                    "{} bones / {} controls",
                    rig.nodes.len(),
                    rig.controls.len()
                ),
            ),
            Asset::Model(model) => (
                project
                    .asset_names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| format!("Model {id}")),
                "model",
                format!(
                    "{} verts / {} tris / {} clips",
                    model.data.vertex_count(),
                    model.data.triangle_count(),
                    model.data.clips.len()
                ),
            ),
        };
        rows.push(LibraryRow {
            tab_id,
            library_label: library_label.to_string(),
            key: LibraryKey::Asset(id),
            icon: LibraryIcon::for_asset(asset),
            name,
            kind,
            uses,
            detail,
            folder,
            graphics,
        });
    }
    rows
}

/// The bar under the preview: drag it to make the preview taller or
/// shorter, double-click for the usual height.
fn preview_grip(app: &mut EditorApp, ui: &mut Ui) {
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), 8.0), Sense::click_and_drag());
    let response = response
        .on_hover_cursor(egui::CursorIcon::ResizeVertical)
        .on_hover_text("Drag to resize the preview; double-click for the usual size");
    if response.dragged() {
        app.settings.library_preview_height = (app.settings.library_preview_height
            + response.drag_delta().y)
            .clamp(PREVIEW_HEIGHTS.0, PREVIEW_HEIGHTS.1);
    }
    if response.double_clicked() {
        app.settings.library_preview_height = crate::settings::default_library_preview_height();
    }
    if response.drag_stopped() || response.double_clicked() {
        app.settings.save();
    }
    let lit = ui.ctx().animate_bool_with_time(
        response.id,
        response.hovered() || response.dragged(),
        0.12,
    );
    let theme = &app.settings.theme;
    let color = crate::ui::blend(theme.text_dim.to_color32(), theme.accent.to_color32(), lit);
    ui.painter().rect_filled(
        Rect::from_center_size(rect.center(), vec2(28.0 + 10.0 * lit, 3.0)),
        1.5,
        color.gamma_multiply(0.55 + 0.45 * lit),
    );
}

/// How short and how tall the preview may be dragged.
const PREVIEW_HEIGHTS: (f32, f32) = (48.0, 640.0);

thread_local! {
    /// The preview backgrounds allowed, as `PreviewBackgrounds::mask`, set
    /// as each frame begins.
    static SHOWN_BACKGROUNDS: std::cell::Cell<u8> = const { std::cell::Cell::new(0b111) };
}

/// Takes this frame's allowed preview backgrounds from the settings.
pub(crate) fn set_shown_backgrounds(backgrounds: crate::settings::PreviewBackgrounds) {
    SHOWN_BACKGROUNDS.with(|shown| shown.set(backgrounds.mask()));
}

fn shown_backgrounds() -> u8 {
    SHOWN_BACKGROUNDS.with(std::cell::Cell::get)
}

fn draw_preview(app: &mut EditorApp, ui: &mut Ui, selection: Option<LibrarySelection>) {
    // As tall as asked, but always leaving the list some room under it.
    let room = (ui.clip_rect().bottom() - ui.cursor().top() - 145.0).max(PREVIEW_HEIGHTS.0);
    let height = app
        .settings
        .library_preview_height
        .clamp(PREVIEW_HEIGHTS.0, PREVIEW_HEIGHTS.1)
        .min(room);
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::drag());
    let border = app.settings.theme.stroke_dark.to_color32();
    let text_dim = app.settings.theme.text_dim.to_color32();
    let deep_bg = app.settings.theme.deep_bg.to_color32();
    let window_fill = ui.visuals().window_fill();
    let preview_light = app.settings.theme.library_preview_light.to_color32();
    let preview_dark = app.settings.theme.library_preview_dark.to_color32();
    let painter = ui.painter_at(rect).with_clip_rect(rect);
    painter.rect_filled(rect, 0.0, deep_bg);
    painter.rect_stroke(rect, 0.0, Stroke::new(1.0_f32, border));

    let Some(selection) = selection else {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "Select a library item",
            FontId::proportional(12.0),
            text_dim,
        );
        return;
    };
    let key = key_for_item(selection.item);
    // The picture drags onto the stage or timeline just like the item's name.
    let response = response.on_hover_cursor(egui::CursorIcon::Grab);
    response.dnd_set_drag_payload(LibraryDragPayload {
        source_tab_id: selection.tab_id,
        item: selection.item,
    });
    if response.dragged() {
        if let Some(row) = app
            .library_cache
            .rows
            .iter()
            .find(|row| row.tab_id == selection.tab_id && row.key == key)
        {
            draw_library_drag_preview(
                ui.ctx(),
                row.icon,
                &row.name,
                app.settings.theme.accent.to_color32(),
            );
        }
    }
    let frame = match key {
        LibraryKey::Q0rg(id) => app.project_library_preview_frame(selection.tab_id, id),
        LibraryKey::Asset(_) => 0,
    };
    let bounds_key = LibraryPreviewBoundsKey {
        tab_id: selection.tab_id,
        item: key,
        frame,
        project_revision: app
            .project_render_revision_for_tab(selection.tab_id)
            .unwrap_or(0),
    };
    let cached_bounds = app
        .library_cache
        .preview_bounds
        .filter(|(cached_key, _)| *cached_key == bounds_key)
        .map(|(_, bounds)| bounds);
    let background_key = LibraryPreviewBackgroundKey {
        tab_id: selection.tab_id,
        item: key,
        frame,
        library_revision: app
            .project_library_revision_for_tab(selection.tab_id)
            .unwrap_or(0),
        shown: shown_backgrounds(),
    };
    let cached_background = app
        .library_cache
        .preview_backgrounds
        .get(&background_key)
        .cloned();
    let audio_accent = app.settings.theme.accent.to_color32();
    let ctx = ui.ctx().clone();
    let preview = app.with_project_library_view_mut(
        selection.tab_id,
        |project, _session, textures, render_revision| {
            let (background, label) = cached_background.unwrap_or_else(|| {
                (
                    preview_background_for_key(project, key, frame),
                    preview_label_for_key(project, key),
                )
            });
            painter.text(
                rect.left_top() + vec2(7.0, 6.0),
                egui::Align2::LEFT_TOP,
                label.clone(),
                FontId::proportional(11.0),
                text_dim,
            );

            let content_rect =
                Rect::from_min_max(rect.min + vec2(8.0, 23.0), rect.max - vec2(8.0, 8.0));
            draw_preview_background(
                &painter,
                content_rect,
                background,
                preview_light,
                preview_dark,
            );
            painter.rect_stroke(
                content_rect,
                0.0,
                Stroke::new(1.0_f32, border.gamma_multiply(0.8)),
            );
            if let LibraryKey::Asset(id) = key {
                if crate::audio::asset_is_audio_only(project, id) {
                    painter.rect_filled(content_rect, 3.0, window_fill);
                    if let Some((waveform, complete)) = textures.audio_waveform(project, id) {
                        if !complete {
                            ctx.request_repaint_after(std::time::Duration::from_millis(30));
                        }
                        let waveform_rect = content_rect.shrink2(vec2(8.0, 16.0));
                        let center = waveform_rect.center().y;
                        let amplitude = waveform_rect.height().max(2.0) * 0.45;
                        if waveform.bins.is_empty() {
                            painter.text(
                                content_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                "Preparing waveform…",
                                FontId::proportional(11.0),
                                text_dim,
                            );
                        } else {
                            let columns = (waveform_rect.width().max(1.0) as usize).min(2048);
                            for column in 0..columns {
                                let start = column * waveform.bins.len() / columns;
                                let end = ((column + 1) * waveform.bins.len() / columns)
                                    .max(start + 1)
                                    .min(waveform.bins.len());
                                let (mut min, mut max) = (0.0_f32, 0.0_f32);
                                for &(lo, hi) in &waveform.bins[start..end] {
                                    min = min.min(lo);
                                    max = max.max(hi);
                                }
                                let x = waveform_rect.left()
                                    + (column as f32 + 0.5) * waveform_rect.width()
                                        / columns as f32;
                                painter.line_segment(
                                    [
                                        pos2(x, center - max * amplitude),
                                        pos2(x, center - min * amplitude),
                                    ],
                                    Stroke::new(1.0_f32, audio_accent),
                                );
                            }
                            let seconds = waveform.samples_per_channel as f64
                                / f64::from(waveform.sample_rate.max(1));
                            painter.text(
                                content_rect.left_bottom() + vec2(6.0, -4.0),
                                egui::Align2::LEFT_BOTTOM,
                                format!(
                                    "{seconds:.2}s · {} Hz · {} channels",
                                    waveform.sample_rate, waveform.channels
                                ),
                                FontId::proportional(10.0),
                                text_dim,
                            );
                        }
                    }
                    return (bounds_key, None, background_key, background, label);
                }
            }
            let bbox = cached_bounds.unwrap_or_else(|| match key {
                LibraryKey::Q0rg(id) => crate::render::q0rg_frame_bbox_cached(
                    project,
                    textures,
                    (selection.tab_id, render_revision),
                    id,
                    frame,
                ),
                LibraryKey::Asset(id) => placement_bbox(
                    project,
                    &Placement {
                        pivot: None,
                        instance_id: 0,
                        frame: 0,
                        target: Target::Asset(id),
                        transform: Transform2D::IDENTITY,
                        tween: Tween::None,
                        fx: Default::default(),
                    },
                ),
            });

            let Some(bounds) = bbox else {
                painter.rect_filled(content_rect, 4.0, window_fill);
                painter.text(
                    content_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "No artwork yet",
                    FontId::proportional(12.0),
                    text_dim,
                );
                return (bounds_key, bbox, background_key, background, label);
            };
            let view = preview_view(content_rect, bounds);
            match key {
                LibraryKey::Q0rg(id) => crate::render::render_stage_with_revision(
                    &painter,
                    project,
                    id,
                    frame,
                    &view,
                    textures,
                    &ctx,
                    (selection.tab_id, render_revision),
                ),
                LibraryKey::Asset(id) => crate::render::render_asset_preview_with_revision(
                    &painter,
                    project,
                    id,
                    &view,
                    textures,
                    &ctx,
                    Some((selection.tab_id, render_revision)),
                ),
            }
            (bounds_key, bbox, background_key, background, label)
        },
    );
    if let Some((bounds_key, bounds, background_key, background, label)) = preview {
        app.library_cache.preview_bounds = Some((bounds_key, bounds));
        if app.library_cache.preview_backgrounds.len() >= 256
            && !app
                .library_cache
                .preview_backgrounds
                .contains_key(&background_key)
        {
            app.library_cache.preview_backgrounds.clear();
        }
        app.library_cache
            .preview_backgrounds
            .insert(background_key, (background, label));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewBackground {
    Light,
    Dark,
    Checker,
}

impl PreviewBackground {
    /// Its bit in `PreviewBackgrounds::mask`.
    fn bit(self) -> u8 {
        match self {
            Self::Light => 1,
            Self::Dark => 2,
            Self::Checker => 4,
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct PreviewColorStats {
    visible_weight: f32,
    luminance_sum: f32,
    dark_weight: f32,
    light_weight: f32,
    has_transparency: bool,
}

impl PreviewColorStats {
    fn add(&mut self, color: Rgba, weight: f32) {
        if color.a < 250 {
            self.has_transparency = true;
        }
        let alpha = f32::from(color.a) / 255.0;
        let effective_weight = weight.max(0.0) * alpha;
        if effective_weight <= f32::EPSILON {
            return;
        }
        let luminance = (0.2126 * f32::from(color.r)
            + 0.7152 * f32::from(color.g)
            + 0.0722 * f32::from(color.b))
            / 255.0;
        self.visible_weight += effective_weight;
        self.luminance_sum += luminance * effective_weight;
        if luminance <= 0.35 {
            self.dark_weight += effective_weight;
        }
        if luminance >= 0.65 {
            self.light_weight += effective_weight;
        }
    }

    /// The best background among those `shown` allows. A light background
    /// ruled out gives way to the checkerboard and then dark (it was picked
    /// for dark art), and the other way round; a checkerboard ruled out
    /// gives way to whichever plain one suits the art's average.
    fn background_within(self, shown: u8) -> PreviewBackground {
        let wanted = self.background();
        if shown & wanted.bit() != 0 {
            return wanted;
        }
        let average = if self.visible_weight > f32::EPSILON {
            self.luminance_sum / self.visible_weight
        } else {
            0.5
        };
        let order = match wanted {
            PreviewBackground::Light => [PreviewBackground::Checker, PreviewBackground::Dark],
            PreviewBackground::Dark => [PreviewBackground::Checker, PreviewBackground::Light],
            PreviewBackground::Checker if average >= 0.5 => {
                [PreviewBackground::Dark, PreviewBackground::Light]
            }
            PreviewBackground::Checker => [PreviewBackground::Light, PreviewBackground::Dark],
        };
        order
            .into_iter()
            .find(|background| shown & background.bit() != 0)
            .unwrap_or(wanted)
    }

    fn background(self) -> PreviewBackground {
        if self.visible_weight <= f32::EPSILON {
            return PreviewBackground::Checker;
        }
        let dark_ratio = self.dark_weight / self.visible_weight;
        let light_ratio = self.light_weight / self.visible_weight;
        if self.has_transparency || (dark_ratio >= 0.15 && light_ratio >= 0.15) {
            return PreviewBackground::Checker;
        }
        let average = self.luminance_sum / self.visible_weight;
        if average >= 0.58 {
            PreviewBackground::Dark
        } else if average <= 0.42 {
            PreviewBackground::Light
        } else {
            PreviewBackground::Checker
        }
    }
}

fn preview_background_for_key(
    project: &ProjectV2,
    key: LibraryKey,
    frame: u16,
) -> PreviewBackground {
    let mut stats = PreviewColorStats::default();
    match key {
        LibraryKey::Asset(id) => collect_asset_color_stats(project, id, &mut stats),
        LibraryKey::Q0rg(id) => collect_q0rg_color_stats(project, id, frame, 0, &mut stats),
    }
    stats.background_within(shown_backgrounds())
}

fn preview_label_for_key(project: &ProjectV2, key: LibraryKey) -> String {
    match key {
        LibraryKey::Q0rg(id) => project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == id)
            .map(|q0rg| q0rg.name.clone())
            .unwrap_or_else(|| "Missing q0rg".to_string()),
        LibraryKey::Asset(id) => project
            .assets
            .iter()
            .find(|asset| asset.id() == id)
            .map(|asset| match asset {
                Asset::Vector(_) => project
                    .asset_names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| "Vector asset".to_string()),
                Asset::Bitmap(_) => "Bitmap asset".to_string(),
                Asset::Raster(_) => project
                    .asset_names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| "Raster drawing".to_string()),
                Asset::Q0v(_) => project
                    .asset_names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| "Video asset".to_string()),
                Asset::Rig(_) => "Rig metadata".to_string(),
                Asset::Model(_) => project
                    .asset_names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| "3D model".to_string()),
            })
            .unwrap_or_else(|| "Missing asset".to_string()),
    }
}

fn collect_q0rg_color_stats(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    depth: u8,
    stats: &mut PreviewColorStats,
) {
    if depth > q0s_format::MAX_Q0RG_NESTING_DEPTH {
        return;
    }
    let Some(q0rg) = project.q0rgs.iter().find(|q0rg| q0rg.q0rg_id == q0rg_id) else {
        return;
    };
    let local_frame = if q0rg.frame_count > 0 {
        frame % q0rg.frame_count
    } else {
        0
    };
    for layer in &q0rg.layers {
        for (placement_idx, _) in active_placements_at(layer, local_frame) {
            let Some(placement) = layer.placements.get(placement_idx) else {
                continue;
            };
            match placement.target {
                Target::Asset(id) => collect_asset_color_stats(project, id, stats),
                Target::Q0rg(child_id) if child_id != q0rg_id => {
                    collect_q0rg_color_stats(project, child_id, local_frame, depth + 1, stats);
                }
                Target::Q0rg(_) => {}
            }
        }
    }
}

fn collect_asset_color_stats(project: &ProjectV2, asset_id: u16, stats: &mut PreviewColorStats) {
    let Some(asset) = project.assets.iter().find(|asset| asset.id() == asset_id) else {
        return;
    };
    match asset {
        Asset::Vector(vector) => {
            if let Some(fill) = vector.fill {
                stats.add(fill, 2.0);
            }
            if let Some(stroke) = vector.stroke {
                stats.add(stroke.color, 1.0);
            }
        }
        Asset::Bitmap(bitmap) => {
            let pixel_count = bitmap.rgba.len() / 4;
            let stride = (pixel_count / 1024).max(1);
            for pixel in bitmap.rgba.as_chunks::<4>().0.iter().step_by(stride) {
                stats.add(
                    Rgba {
                        r: pixel[0],
                        g: pixel[1],
                        b: pixel[2],
                        a: pixel[3],
                    },
                    1.0,
                );
            }
        }
        Asset::Q0v(video) => {
            let Ok(header) = q0video::q0v::probe_header(&video.bytes) else {
                return;
            };
            if !header.spec.video {
                return;
            }
            let Ok(media) = q0video::q0v::Q0vFile::parse_shared(video.bytes.clone()) else {
                return;
            };
            let Ok(rgba) = media.decode_frame_rgba(0) else {
                return;
            };
            let pixel_count = rgba.len() / 4;
            let stride = (pixel_count / 1024).max(1);
            for pixel in rgba.as_chunks::<4>().0.iter().step_by(stride) {
                stats.add(
                    Rgba {
                        r: pixel[0],
                        g: pixel[1],
                        b: pixel[2],
                        a: pixel[3],
                    },
                    1.0,
                );
            }
        }
        Asset::Model(model) => {
            for material in &model.data.materials {
                stats.add(material.color, 1.0);
            }
        }
        Asset::Raster(raster) => {
            let stride = (raster.tiles.len() / 64).max(1);
            for tile in raster.tiles.values().step_by(stride) {
                for pixel in tile.pixels().as_chunks::<4>().0.iter().step_by(97) {
                    let mut straight = [pixel[0], pixel[1], pixel[2], pixel[3]];
                    q0s_format::pixels::unpremultiply(&mut straight);
                    stats.add(
                        Rgba {
                            r: straight[0],
                            g: straight[1],
                            b: straight[2],
                            a: straight[3],
                        },
                        1.0,
                    );
                }
            }
        }
        Asset::Rig(_) => {}
    }
}

fn draw_preview_background(
    painter: &egui::Painter,
    rect: Rect,
    background: PreviewBackground,
    light: egui::Color32,
    dark: egui::Color32,
) {
    match background {
        PreviewBackground::Light => {
            painter.rect_filled(rect, 0.0, light);
        }
        PreviewBackground::Dark => {
            painter.rect_filled(rect, 0.0, dark);
        }
        PreviewBackground::Checker => {
            painter.rect_filled(rect, 0.0, light);
            let tile = 12.0_f32;
            let columns = (rect.width() / tile).ceil() as usize;
            let rows = (rect.height() / tile).ceil() as usize;
            for row in 0..rows {
                for column in 0..columns {
                    if (row + column) % 2 == 0 {
                        continue;
                    }
                    let min = pos2(
                        rect.min.x + column as f32 * tile,
                        rect.min.y + row as f32 * tile,
                    );
                    let max = pos2(
                        (min.x + tile).min(rect.max.x),
                        (min.y + tile).min(rect.max.y),
                    );
                    painter.rect_filled(Rect::from_min_max(min, max), 0.0, dark);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct LibraryFramePreview {
    bounds: Option<(f32, f32, f32, f32)>,
    background: PreviewBackground,
    /// The backgrounds allowed when it was picked.
    shown: u8,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_cached_q0rg_frame_preview(
    painter: &egui::Painter,
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    rect: Rect,
    textures: &mut crate::render::TextureCache,
    ctx: &egui::Context,
    revision: (u64, u64),
    light: Color32,
    dark: Color32,
) {
    if !painter.clip_rect().intersects(rect) {
        return;
    }
    if textures.library_frame_preview_revision != Some(revision) {
        textures.library_frame_previews.clear();
        textures.library_frame_preview_revision = Some(revision);
    }
    let key = (q0rg_id, frame);
    if textures
        .library_frame_preview_budget
        .as_ref()
        .is_none_or(|(paint_frame, _)| *paint_frame != ctx.frame_nr())
    {
        textures.library_frame_preview_budget = Some((ctx.frame_nr(), std::time::Instant::now()));
    }
    // Spread cold thumbnail preparation across paints instead of stalling the
    // window while an entire viewport of unfamiliar symbols is inspected.
    if !textures.library_frame_previews.contains_key(&key)
        && textures
            .library_frame_preview_budget
            .as_ref()
            .is_some_and(|(_, start)| start.elapsed() >= std::time::Duration::from_millis(4))
    {
        let waiting = [
            PreviewBackground::Checker,
            PreviewBackground::Light,
            PreviewBackground::Dark,
        ]
        .into_iter()
        .find(|background| shown_backgrounds() & background.bit() != 0)
        .unwrap_or(PreviewBackground::Checker);
        draw_preview_background(painter, rect, waiting, light, dark);
        ctx.request_repaint();
        return;
    }

    if textures.library_frame_previews.len() >= 512
        && !textures.library_frame_previews.contains_key(&key)
    {
        textures.library_frame_previews.clear();
    }
    let shown = shown_backgrounds();
    if !textures.library_frame_previews.contains_key(&key) {
        let bounds =
            crate::render::q0rg_frame_bbox_cached(project, textures, revision, q0rg_id, frame);
        let background = preview_background_for_key(project, LibraryKey::Q0rg(q0rg_id), frame);
        textures.library_frame_previews.insert(
            key,
            LibraryFramePreview {
                bounds,
                background,
                shown,
            },
        );
    }
    let entry = textures
        .library_frame_previews
        .get_mut(&key)
        .expect("library frame preview inserted");
    if entry.shown != shown {
        entry.background = preview_background_for_key(project, LibraryKey::Q0rg(q0rg_id), frame);
        entry.shown = shown;
    }
    let preview = *entry;
    draw_preview_background(painter, rect, preview.background, light, dark);
    if let Some(bounds) = preview.bounds {
        crate::render::render_stage_with_revision(
            painter,
            project,
            q0rg_id,
            frame,
            &preview_view(rect, bounds),
            textures,
            ctx,
            revision,
        );
    } else {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "empty",
            egui::FontId::proportional(10.0),
            ctx.style().visuals.weak_text_color(),
        );
    }
}

pub(crate) fn preview_view(rect: Rect, bounds: (f32, f32, f32, f32)) -> StageView {
    let width = (bounds.2 - bounds.0).abs().max(1.0);
    let height = (bounds.3 - bounds.1).abs().max(1.0);
    let scale = (rect.width() / width).min(rect.height() / height) * 0.82;
    let center_x = (bounds.0 + bounds.2) * 0.5;
    let center_y = (bounds.1 + bounds.3) * 0.5;
    StageView {
        origin: pos2(
            rect.center().x - center_x * scale,
            rect.center().y - center_y * scale,
        ),
        scale,
        stage_rect: rect,
        edit_transform: q0s_format::transform::Affine::IDENTITY,
    }
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut shortened: String = text.chars().take(keep).collect();
    shortened.push_str("...");
    shortened
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_project_fingerprint_changes_with_row_visible_metadata() {
        fn fingerprint(project: &ProjectV2) -> u64 {
            let mut hasher = DefaultHasher::new();
            hash_library_project(project, &mut hasher);
            hasher.finish()
        }

        let mut project = crate::state::default_project();
        let initial = fingerprint(&project);
        assert_eq!(initial, fingerprint(&project));
        project.q0rgs[0].name.push_str(" changed");
        assert_ne!(initial, fingerprint(&project));
    }

    #[test]
    fn library_use_counts_scan_targets_once_and_count_both_kinds() {
        let mut project = crate::state::default_project();
        project
            .assets
            .push(Asset::Vector(q0s_format::v2::VectorAsset {
                asset_id: 77,
                paths: Vec::new(),
                fill: None,
                stroke: None,
            }));
        project.q0rgs.push(q0s_format::v2::Q0rg {
            q0rg_id: 2,
            name: "child".into(),
            frame_count: 1,
            script: String::new(),
            layers: vec![q0s_format::v2::Layer {
                layer_id: 1,
                timeline_frame_count: None,
                name: "child layer".into(),
                explicit_keyframes: Vec::new(),
                placements: Vec::new(),
            }],
        });
        let layer = &mut project.q0rgs[0].layers[0];
        layer.placements.extend([
            Placement {
                pivot: None,
                instance_id: 1,
                frame: 0,
                target: Target::Q0rg(2),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            },
            Placement {
                pivot: None,
                instance_id: 2,
                frame: 0,
                target: Target::Q0rg(2),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            },
            Placement {
                pivot: None,
                instance_id: 3,
                frame: 0,
                target: Target::Asset(77),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            },
        ]);
        let (q0rg_uses, asset_uses) = library_use_counts(&project);
        assert_eq!(q0rg_uses.get(&2), Some(&2));
        assert_eq!(asset_uses.get(&77), Some(&1));
    }

    #[test]
    fn entry_stage_is_not_a_draggable_library_item() {
        let app = EditorApp::default();
        let rows = collect_rows_for_project(&app.state.project, 1, "test.q1s");
        assert!(rows.iter().all(|row| !matches!(
            row.key,
            LibraryKey::Q0rg(id) if id == app.state.project.meta.entry_q0rg_id
        )));
    }

    #[test]
    fn library_item_scroll_offset_stays_stable_across_small_panel_resizes() {
        fn render_at_height(ctx: &egui::Context, height: f32) -> egui::Id {
            let mut scroll_id = None;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(320.0, height))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.add_space(210.0);
                        scroll_id =
                            Some(ui.make_persistent_id(egui::Id::new(LIBRARY_ITEMS_SCROLL_ID)));
                        show_library_items_scroll(ui, |ui| {
                            for row in 0..80 {
                                ui.label(format!("library row {row}"));
                            }
                        });
                    });
                },
            );
            scroll_id.expect("library item scroll id")
        }

        let ctx = egui::Context::default();
        let id = render_at_height(&ctx, 400.0);
        let mut state = egui::scroll_area::State::load(&ctx, id).expect("scroll state");
        state.offset.y = 80.0;
        state.store(&ctx, id);

        for height in [418.0, 404.0, 416.0, 402.0] {
            assert_eq!(render_at_height(&ctx, height), id);
            let state =
                egui::scroll_area::State::load(&ctx, id).expect("scroll state after resize");
            assert!(
                (state.offset.y - 80.0).abs() < 0.01,
                "library list jumped to {} at panel height {height}",
                state.offset.y
            );
        }
    }

    #[test]
    fn library_icons_are_typed_geometry_not_font_glyphs() {
        assert_eq!(LibraryIcon::for_q0rg(1, 1), LibraryIcon::Stage);
        assert_eq!(LibraryIcon::for_q0rg(2, 1), LibraryIcon::Symbol);

        let vector = Asset::Vector(q0s_format::v2::VectorAsset {
            asset_id: 1,
            paths: Vec::new(),
            fill: None,
            stroke: None,
        });
        let bitmap = Asset::Bitmap(q0s_format::v2::BitmapAsset {
            asset_id: 2,
            width: 1,
            height: 1,
            rgba: vec![0, 0, 0, 0].into(),
        });
        assert_eq!(LibraryIcon::for_asset(&vector), LibraryIcon::Vector);
        assert_eq!(LibraryIcon::for_asset(&bitmap), LibraryIcon::Bitmap);
    }

    #[test]
    fn vector_custom_name_is_used_by_library_and_bitmap_stays_non_renamable() {
        let mut app = EditorApp::default();
        app.state
            .project
            .assets
            .push(Asset::Vector(q0s_format::v2::VectorAsset {
                asset_id: 7,
                paths: Vec::new(),
                fill: None,
                stroke: None,
            }));
        app.state
            .project
            .assets
            .push(Asset::Bitmap(q0s_format::v2::BitmapAsset {
                asset_id: 8,
                width: 1,
                height: 1,
                rgba: vec![0, 0, 0, 0].into(),
            }));
        app.state
            .project
            .asset_names
            .insert(7, "hero vector".to_string());

        let rows = collect_rows_for_project(&app.state.project, 1, "test.q1s");
        assert_eq!(
            rows.iter()
                .find(|row| row.key == LibraryKey::Asset(7))
                .map(|row| row.name.as_str()),
            Some("hero vector")
        );
        assert!(can_rename_item(&app, LibraryItem::Asset(7)));
        assert!(!can_rename_item(&app, LibraryItem::Asset(8)));
    }

    #[test]
    fn adaptive_preview_uses_light_background_for_dark_art() {
        let mut stats = PreviewColorStats::default();
        stats.add(
            Rgba {
                r: 0,
                g: 0,
                b: 0,
                a: 255,
            },
            1.0,
        );
        assert_eq!(stats.background(), PreviewBackground::Light);
    }

    #[test]
    fn adaptive_preview_uses_dark_background_for_light_art() {
        let mut stats = PreviewColorStats::default();
        stats.add(
            Rgba {
                r: 255,
                g: 255,
                b: 255,
                a: 255,
            },
            1.0,
        );
        assert_eq!(stats.background(), PreviewBackground::Dark);
    }

    #[test]
    fn adaptive_preview_uses_checker_for_mixed_or_transparent_art() {
        let mut mixed = PreviewColorStats::default();
        mixed.add(
            Rgba {
                r: 0,
                g: 0,
                b: 0,
                a: 255,
            },
            1.0,
        );
        mixed.add(
            Rgba {
                r: 255,
                g: 255,
                b: 255,
                a: 255,
            },
            1.0,
        );
        assert_eq!(mixed.background(), PreviewBackground::Checker);

        let mut transparent = PreviewColorStats::default();
        transparent.add(
            Rgba {
                r: 255,
                g: 255,
                b: 255,
                a: 128,
            },
            1.0,
        );
        assert_eq!(transparent.background(), PreviewBackground::Checker);
        // Without the checkerboard it takes a plain one; with only one
        // allowed it takes that one.
        assert_ne!(
            transparent.background_within(0b011),
            PreviewBackground::Checker
        );
        assert_eq!(
            transparent.background_within(0b010),
            PreviewBackground::Dark
        );
    }

    #[test]
    fn preview_view_centres_non_origin_symbol_bounds() {
        let rect = Rect::from_min_max(pos2(0.0, 0.0), pos2(200.0, 100.0));
        let view = preview_view(rect, (100.0, 50.0, 140.0, 70.0));
        let center = pos2(
            view.origin.x + 120.0 * view.scale,
            view.origin.y + 60.0 * view.scale,
        );
        assert!((center.x - rect.center().x).abs() < 0.01);
        assert!((center.y - rect.center().y).abs() < 0.01);
    }

    #[test]
    fn drawings_sit_in_closed_graphics_folders_of_the_timeline_that_uses_them() {
        let mut app = EditorApp::default();
        app.handle(
            &egui::Context::default(),
            Action::CreateProject(crate::app::NewProjectSpec::default()),
        );
        let tab = app.active_project_tab_id().expect("a project tab");
        let project = &mut app.state.project;
        let mut hero = project.q0rgs[0].clone();
        hero.q0rg_id = 2;
        hero.name = "Hero".to_string();
        hero.layers
            .iter_mut()
            .for_each(|layer| layer.placements.clear());
        project.q0rgs.push(hero);
        for id in 1..=4 {
            project
                .assets
                .push(Asset::Vector(q0s_format::v2::VectorAsset {
                    asset_id: id,
                    paths: Vec::new(),
                    fill: None,
                    stroke: None,
                }));
        }
        // 3 was deleted from the stage; 4 too, but the user named it.
        project.asset_names.insert(4, "Keep me".to_string());
        let mut place = |q0rg: usize, target: Target| {
            project.q0rgs[q0rg].layers[0].push_placement(Placement {
                instance_id: 0,
                frame: 0,
                target,
                transform: Transform2D::IDENTITY,
                pivot: None,
                tween: Tween::None,
                fx: Default::default(),
            });
        };
        place(0, Target::Asset(1));
        place(0, Target::Q0rg(2));
        place(1, Target::Asset(2));

        let source = LibrarySource::Project(tab);
        let rows = collect_rows(&app, source, &app.project_library_summaries());
        let home = |id: u16| {
            rows.iter()
                .find(|row| row.key == LibraryKey::Asset(id))
                .map(|row| row.graphics.as_ref().map(|home| home.q0rg_id))
        };
        assert_eq!(home(1), Some(Some(1)));
        assert_eq!(home(2), Some(Some(2)));
        assert_eq!(home(3), None, "an unused drawing leaves the library");
        assert_eq!(home(4), Some(None), "a named drawing stays a library item");

        let shown = |app: &EditorApp| {
            library_tree(app, &rows, source)
                .iter()
                .map(|row| match row {
                    TreeRow::Folder { .. } => "folder".to_string(),
                    TreeRow::Graphics(folder) => format!("graphics {:?}", folder.owner),
                    TreeRow::Item { index, depth } => {
                        format!("{:?} at {depth}", rows[*index].key)
                    }
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            shown(&app),
            ["folder", "Q0rg(2) at 0", "Asset(4) at 0", "graphics None"],
            "graphics start closed, below everything else"
        );
        app.library_open_graphics.insert((tab, None));
        app.library_open_graphics.insert((tab, Some(2)));
        assert_eq!(
            shown(&app)[3..],
            [
                "graphics None",
                "graphics Some(1)",
                "graphics Some(2)",
                "Asset(2) at 2"
            ]
        );
    }

    #[test]
    fn audio_item_can_be_placed_onto_timeline_from_library_button() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::default();
        app.handle(
            &ctx,
            Action::CreateProject(crate::app::NewProjectSpec::default()),
        );
        let tab = app.active_project_tab_id().expect("a project tab");
        app.state.project.q0rgs[0].frame_count = 30;
        let samples = vec![1000i16; 8_000];
        let spec = q0video::q0v::Q0vSpec {
            width: 0,
            height: 0,
            fps: 8_000,
            timeline_frames: samples.len() as u32,
            video: false,
            audio: true,
            audio_sample_rate: 8_000,
            audio_channels: 1,
        };
        let mut writer =
            q0video::q0v::Q0vWriter::new(std::io::Cursor::new(Vec::new()), spec).unwrap();
        writer.write_audio_pcm_i16(&samples).unwrap();
        let bytes = writer.finish().unwrap().into_inner();
        app.state
            .project
            .assets
            .push(Asset::Q0v(q0s_format::v2::Q0vAsset {
                asset_id: 77,
                bytes: bytes.into(),
            }));
        app.state.project.asset_names.insert(77, "Sfx".to_string());
        app.state.mark_dirty();

        let selection = LibrarySelection {
            tab_id: tab,
            item: LibraryItem::Asset(77),
        };
        app.session.current_frame = 5;

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(340.0, 560.0));
        let run = |app: &mut EditorApp, events: Vec<egui::Event>| {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        render(app, ui);
                    });
                },
            );
            app.flush_pending_actions();
            out
        };

        // Warm one frame so per-tab library view state binds to `tab` first.
        run(&mut app, Vec::new());
        app.library_selection = Some(selection);
        app.library_multi_selection = vec![selection];

        let output = run(&mut app, Vec::new());
        let button_pos = output
            .shapes
            .iter()
            .find_map(|painted| {
                let egui::Shape::Text(text) = &painted.shape else {
                    return None;
                };
                (text.galley.job.text == "Place on timeline")
                    .then(|| text.visual_bounding_rect().center())
            })
            .expect("Place on timeline button must be shown for selected audio");

        run(
            &mut app,
            vec![
                egui::Event::PointerMoved(button_pos),
                egui::Event::PointerButton {
                    pos: button_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: button_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerGone,
            ],
        );

        assert_eq!(app.state.project.audio_clips.len(), 1);
        assert_eq!(app.state.project.audio_clips[0].asset_id, 77);
        assert_eq!(app.state.project.audio_clips[0].start_frame, 5);
    }
}

//! The light editor: lamps that really light the stage. What is drawn
//! under the light layer is multiplied by the light reaching it, so a lamp
//! shows the colours under it where a white disc would only wash them out.
//! Nothing is baked: the editor, exports and q0player all light the frame
//! themselves.
//!
//! Opt-in like physics and particles: while `Settings::light_enabled` is off
//! the window and stage gizmos stay hidden. Lights a project already has
//! keep shining either way.

use egui::{Color32, Context, Painter, RichText, Stroke, Ui};
use q0s_format::lighting::{Light, LightKind, LightSetup};
use q0s_format::runtime_scene::RuntimeSceneState;
use q0s_format::transform::Follow;
use q0s_format::v2::{ProjectV2, Rgba, Vec2};

use crate::app::EditorApp;
use crate::physics::{apply_edit, follow_target, has_selection_on, selection_area, Edit};
use crate::render::StageView;
use crate::state::RigMode;
use crate::ui::FitToScreen;

/// The light layer's name when one is made for a timeline.
const LIGHT_LAYER: &str = "Light";
/// Where the lights' own objects are filed in the library.
const LIGHTS_FOLDER: &str = "q0 lights";
/// The library name of the drawing a light's object shows.
const BULB_NAME: &str = "light";

#[derive(Default)]
pub struct LightSession {
    pub open: bool,
    pub mode: RigMode,
    pub selected: Option<u16>,
    pub filter: String,
    last_layer: Option<(u16, u16)>,
    drag: Option<LightDrag>,
}

/// Which part of a light the pointer holds on the stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Grip {
    Move,
    Radius,
    Aim,
}

#[derive(Debug, Clone, Copy)]
struct LightDrag {
    q0rg_id: u16,
    frame: u16,
    light_id: u16,
    object: Option<LampMove>,
    follow: Option<Follow>,
    last: (Vec2, bool),
    grip: Grip,
    press: Vec2,
    /// Where the light's centre is on the stage.
    centre: [f32; 2],
}

// ------------------------------------------------------------------ helpers

fn rgba(r: u8, g: u8, b: u8) -> Rgba {
    Rgba { r, g, b, a: 255 }
}

/// Where a followed object's middle is on `frame`, and how it is turned.
fn anchor(project: &ProjectV2, q0rg_id: u16, frame: u16, instance_id: u32) -> Option<Follow> {
    anchor_with_cache(project, q0rg_id, frame, instance_id, None)
}

fn anchor_with_cache(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    instance_id: u32,
    cache: Option<&q0s_format::raster::RuntimeBoundsCache>,
) -> Option<Follow> {
    q0s_format::raster::runtime_instance_follow(
        project,
        q0rg_id,
        frame,
        instance_id,
        &RuntimeSceneState::new(),
        cache,
    )
}

/// What `light` follows on `frame`: `None` for a light that stays put,
/// `Some(None)` when its object is not on the stage.
fn light_anchor(
    project: &ProjectV2,
    q0rg_id: u16,
    light: &Light,
    frame: u16,
) -> Option<Option<Follow>> {
    light_anchor_with_cache(project, q0rg_id, light, frame, None)
}

/// What `light` follows on `frame`, reusing `cache` when available.
fn light_anchor_with_cache(
    project: &ProjectV2,
    q0rg_id: u16,
    light: &Light,
    frame: u16,
    cache: Option<&q0s_format::raster::RuntimeBoundsCache>,
) -> Option<Option<Follow>> {
    light
        .follow
        .map(|instance_id| anchor_with_cache(project, q0rg_id, frame, instance_id, cache))
}

/// Where `light`'s centre is on the stage on `frame`.
fn light_centre(project: &ProjectV2, q0rg_id: u16, light: &Light, frame: u16) -> Option<[f32; 2]> {
    resolve_light_on_stage(project, q0rg_id, light, frame, None).map(|(centre, _, _)| centre)
}

/// `light` as it is on `frame`: its keys played into its plain values.
fn on_frame(light: &Light, frame: u16) -> Light {
    let mut shown = light.clone();
    if !light.keys.is_empty() {
        let key = light.animated(frame);
        shown.position = key.position;
        shown.color = key.color;
        shown.intensity = key.intensity;
        shown.radius = key.radius;
        shown.direction = key.direction;
    }
    shown
}

/// Resolves a light's stage centre, follow anchor, and turned light state in
/// one pass instead of querying `runtime_instance_follow` three times.
fn resolve_light_on_stage(
    project: &ProjectV2,
    q0rg_id: u16,
    light: &Light,
    frame: u16,
    cache: Option<&q0s_format::raster::RuntimeBoundsCache>,
) -> Option<([f32; 2], Option<Follow>, q0s_format::lighting::LightKey)> {
    let shown = light.animated(frame);
    let follow = match light_anchor_with_cache(project, q0rg_id, light, frame, cache) {
        Some(Some(anchor)) => Some(anchor),
        Some(None) => return None,
        None => None,
    };
    let centre = match follow {
        Some(anchor) => anchor.place(shown.position),
        None => shown.position,
    };
    let mut staged = shown;
    if let Some(anchor) = follow {
        staged.direction = anchor.turn_degrees(staged.direction);
    }
    Some((centre, follow, staged))
}

/// Stores `light` into `q0rg_id`'s setup. A light with keys keys the
/// change on `frame`, so animated lights are edited where they are.
fn store_light(app: &mut EditorApp, edit: &Edit, q0rg_id: u16, mut light: Light, frame: u16) {
    if !light.keys.is_empty() {
        light.set_key(frame);
    }
    apply_edit(app, edit, |project| {
        let setup = project.runtime.lighting.setup_mut(q0rg_id);
        if let Some(stored) = setup.light_mut(light.light_id) {
            *stored = light;
        }
        project.runtime.lighting.sanitize();
    });
}

fn store_setup(app: &mut EditorApp, edit: &Edit, setup: LightSetup) {
    apply_edit(app, edit, |project| {
        let q0rg_id = setup.q0rg_id;
        *project.runtime.lighting.setup_mut(q0rg_id) = setup;
        project.runtime.lighting.sanitize();
    });
}

// ------------------------------------------------------- lights as objects
//
// Every light rides on an object of its own: a small disc kept at no
// opacity, so nothing of it is ever drawn, on a layer of its own. The
// object is keyed and tweened on the timeline like any other, motion
// tweens and their eases included, and the light goes where it goes and
// turns as it turns. The light's own keys only hold its colour,
// brightness, size and aim.

/// The drawing every light's object shows, made once.
fn bulb_asset(project: &mut ProjectV2) -> Result<u16, String> {
    let existing = project.asset_names.iter().find_map(|(id, name)| {
        (name == BULB_NAME
            && project
                .runtime
                .library_item_folders
                .get(&q0s_format::v2::LibraryItemReference::Asset(*id))
                .is_some_and(|folder| folder == LIGHTS_FOLDER))
        .then_some(*id)
    });
    if let Some(id) = existing.filter(|id| project.assets.iter().any(|asset| asset.id() == *id)) {
        return Ok(id);
    }
    let disc = (0..12)
        .map(|index| {
            let angle = index as f32 * std::f32::consts::TAU / 12.0;
            [angle.cos() * 8.0, angle.sin() * 8.0]
        })
        .collect::<Vec<_>>();
    let mut ids = crate::sim_bake::AssetIds::new(project);
    crate::sim_bake::add_drawing(
        project,
        &mut ids,
        vec![crate::sim_bake::polygon_path(&disc)],
        rgba(255, 214, 150),
        BULB_NAME.to_string(),
        LIGHTS_FOLDER,
    )
}

/// Whether `placement` is a light's own object.
fn is_bulb(project: &ProjectV2, placement: &q0s_format::v2::Placement) -> bool {
    matches!(placement.target, q0s_format::v2::Target::Asset(id)
        if project.asset_names.get(&id).is_some_and(|name| name == BULB_NAME)
            && project
                .runtime
                .library_item_folders
                .get(&q0s_format::v2::LibraryItemReference::Asset(id))
                .is_some_and(|folder| folder == LIGHTS_FOLDER))
}

/// The layer holding `light`'s own object, when it rides on one.
fn own_layer(project: &ProjectV2, q0rg_id: u16, light: &Light) -> Option<u16> {
    let instance_id = light.follow?;
    project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)?
        .layers
        .iter()
        .rev()
        .find(|layer| {
            layer.placements.iter().any(|placement| {
                placement.instance_id == instance_id && is_bulb(project, placement)
            })
        })
        .map(|layer| layer.layer_id)
}

/// A new layer just under `above`, called `name`.
fn layer_below(
    project: &mut ProjectV2,
    q0rg_id: u16,
    above: u16,
    name: &str,
) -> Result<u16, String> {
    let q0rg = project
        .q0rgs
        .iter_mut()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        .ok_or("the timeline is gone")?;
    let layer_id = q0rg
        .layers
        .iter()
        .map(|layer| layer.layer_id)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or("this timeline has no layer ids left")?;
    let at = q0rg
        .layers
        .iter()
        .position(|layer| layer.layer_id == above)
        .unwrap_or(q0rg.layers.len());
    q0rg.layers.insert(
        at,
        q0s_format::v2::Layer {
            layer_id,
            timeline_frame_count: None,
            name: name.to_string(),
            explicit_keyframes: vec![0],
            placements: Vec::new(),
        },
    );
    Ok(layer_id)
}

/// Puts a light that rides on nothing onto the timeline as an object of
/// its own: on the light layer while that is empty, else on a layer of its
/// own just under it, keyed wherever the light was keyed and eased between
/// as it was. The light then rides on it; its keys keep the rest.
fn give_object(project: &mut ProjectV2, q0rg_id: u16, light_id: u16) -> Result<(), String> {
    let Some(light) = project
        .runtime
        .lighting
        .setup(q0rg_id)
        .and_then(|setup| setup.light(light_id))
        .cloned()
    else {
        return Ok(());
    };
    if light.follow.is_some() {
        return Ok(());
    }
    ensure_light_layer(project, q0rg_id);
    let top = project
        .runtime
        .lighting
        .setup(q0rg_id)
        .and_then(|setup| setup.layer_id)
        .ok_or("this timeline has no light layer")?;
    let asset = bulb_asset(project)?;
    let instance_id = project
        .q0rgs
        .iter()
        .flat_map(|q0rg| &q0rg.layers)
        .flat_map(|layer| &layer.placements)
        .map(|placement| placement.instance_id)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or("the project has no object ids left")?;
    let top_empty = project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        .and_then(|q0rg| q0rg.layers.iter().find(|layer| layer.layer_id == top))
        .is_some_and(|layer| layer.placements.is_empty());
    let layer_id = if top_empty {
        top
    } else {
        layer_below(project, q0rg_id, top, &light.name)?
    };
    // Where it was keyed, or where it stands.
    let mut keys: Vec<(u16, [f32; 2])> = if light.keys.is_empty() {
        vec![(0, light.position)]
    } else {
        light
            .keys
            .iter()
            .map(|key| (key.frame, key.position))
            .collect()
    };
    let eased_from = keys[0].0;
    if keys[0].0 > 0 {
        keys.insert(0, (0, keys[0].1));
    }
    for (index, (frame, at)) in keys.iter().enumerate() {
        let tween = match keys.get(index + 1) {
            // Lights always eased softly in and out between their keys.
            Some((next, _)) if *frame >= eased_from => q0s_format::v2::Tween::Eased {
                to_frame: *next,
                easing: q0s_format::v2::Easing::Preset {
                    family: q0s_format::v2::EasingFamily::Sine,
                    mode: q0s_format::v2::EasingMode::InOut,
                },
            },
            _ => q0s_format::v2::Tween::None,
        };
        crate::sim_bake::key_frame(
            project,
            q0rg_id,
            layer_id,
            *frame,
            vec![q0s_format::v2::Placement {
                pivot: None,
                instance_id,
                frame: *frame,
                target: q0s_format::v2::Target::Asset(asset),
                transform: q0s_format::v2::Transform2D {
                    tx: at[0],
                    ty: at[1],
                    ..q0s_format::v2::Transform2D::IDENTITY
                },
                tween,
                fx: q0s_format::v2::PlacementFx {
                    opacity: 0.0,
                    ..Default::default()
                },
            }],
        );
    }
    let last = project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        .map_or(0, |q0rg| q0rg.frame_count.saturating_sub(1));
    crate::sim_bake::reach_frame(project, q0rg_id, layer_id, last);
    if let Some(light) = project
        .runtime
        .lighting
        .setup_mut(q0rg_id)
        .light_mut(light_id)
    {
        light.follow = Some(instance_id);
        light.position = [0.0, 0.0];
        for key in &mut light.keys {
            key.position = [0.0, 0.0];
        }
    }
    Ok(())
}

/// Takes `light`'s own object off the timeline, and its layer with it once
/// that holds nothing else (the light layer itself stays).
fn drop_object(project: &mut ProjectV2, q0rg_id: u16, light: &Light) {
    let (Some(instance_id), Some(layer_id)) = (light.follow, own_layer(project, q0rg_id, light))
    else {
        return;
    };
    let top = project
        .runtime
        .lighting
        .setup(q0rg_id)
        .and_then(|setup| setup.layer_id);
    let bulbs: Vec<bool> = project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        .and_then(|q0rg| q0rg.layers.iter().find(|layer| layer.layer_id == layer_id))
        .map(|layer| {
            layer
                .placements
                .iter()
                .map(|placement| {
                    placement.instance_id == instance_id && is_bulb(project, placement)
                })
                .collect()
        })
        .unwrap_or_default();
    let Some(q0rg) = project
        .q0rgs
        .iter_mut()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
    else {
        return;
    };
    if let Some(layer) = q0rg
        .layers
        .iter_mut()
        .find(|layer| layer.layer_id == layer_id)
    {
        let mut doomed = bulbs.into_iter();
        layer.placements.retain(|_| !doomed.next().unwrap_or(false));
    }
    if Some(layer_id) != top {
        q0rg.layers
            .retain(|layer| layer.layer_id != layer_id || !layer.placements.is_empty());
    }
}

/// Gives every light of `q0rg_id` that rides on nothing an object of its
/// own. Returns whether any got one.
fn give_objects(app: &mut EditorApp, q0rg_id: u16) -> bool {
    let loose: Vec<u16> = app
        .state
        .project
        .runtime
        .lighting
        .setup(q0rg_id)
        .map(|setup| {
            setup
                .lights
                .iter()
                .filter(|light| light.follow.is_none())
                .map(|light| light.light_id)
                .collect()
        })
        .unwrap_or_default();
    if loose.is_empty() {
        return false;
    }
    // A locked light layer takes nothing; try again once it is unlocked
    // rather than on every frame.
    let locked = app
        .state
        .project
        .runtime
        .lighting
        .setup(q0rg_id)
        .and_then(|setup| setup.layer_id)
        .is_some_and(|layer_id| app.state.project.layer_is_locked(q0rg_id, layer_id));
    if locked {
        return false;
    }
    app.history
        .snapshot_with_session(&app.state.project, &app.session);
    for light_id in loose {
        if let Err(error) = give_object(&mut app.state.project, q0rg_id, light_id) {
            app.session.status = format!("lights: {error}");
            break;
        }
    }
    app.state.project.runtime.lighting.sanitize();
    app.state.mark_dirty();
    app.textures.invalidate();
    true
}

/// Picking a lamp targets its own timeline row, never artwork it rides on.
fn select_light(app: &mut EditorApp, q0rg_id: u16, light_id: u16) {
    app.session.lights.selected = Some(light_id);
    app.session.lights.last_layer = Some((q0rg_id, app.session.current_layer_id));
    let project = &app.state.project;
    let Some(layer_id) = project
        .runtime
        .lighting
        .setup(q0rg_id)
        .and_then(|setup| setup.light(light_id))
        .and_then(|light| own_layer(project, q0rg_id, light))
    else {
        return;
    };
    let session = &mut app.session;
    session.current_layer_id = layer_id;
    session.lights.last_layer = Some((q0rg_id, layer_id));
    session.camera_track_selected = false;
    session.camera_timeline_selection = None;
    session.timeline_rig_key_selection = None;
    session.timeline_layer_selection = None;
    session.timeline_cell_selection = None;
    session.pending_timeline_frame = None;
    session.timeline_selection = Some(crate::state::TimelineSelection::single(
        layer_id,
        session.current_frame,
    ));
}

/// When the user switches rows on the main timeline, show that lamp's
/// controls without altering the frame range selected for a tween.
fn sync_lamp_from_layer(app: &mut EditorApp) {
    let row = (app.session.current_q0rg_id, app.session.current_layer_id);
    if app.session.lights.last_layer == Some(row) {
        return;
    }
    app.session.lights.last_layer = Some(row);
    let (q0rg_id, layer_id) = row;
    let project = &app.state.project;
    let Some(setup) = project.runtime.lighting.setup(q0rg_id) else {
        return;
    };
    let Some(layer) = project
        .q0rgs
        .iter()
        .find(|q| q.q0rg_id == q0rg_id)
        .and_then(|q| q.layers.iter().find(|l| l.layer_id == layer_id))
    else {
        return;
    };
    if let Some(lamp) = layer
        .placements
        .iter()
        .find(|p| is_bulb(project, p))
        .and_then(|p| {
            setup
                .lights
                .iter()
                .find(|l| l.follow == Some(p.instance_id))
        })
    {
        app.session.lights.selected = Some(lamp.light_id);
    }
}

/// Resolve the editable pose just once per gesture. The stored transform is in
/// stage space, including a parent or rig, just like a regular object drag.
#[derive(Debug, Clone, Copy)]
struct LampMove {
    layer_id: u16,
    instance_id: u32,
    index: usize,
    start: q0s_format::v2::Transform2D,
}

impl LampMove {
    fn begin(app: &mut EditorApp, layer_id: u16, instance_id: u32, snapshot: bool) -> Option<Self> {
        let q0rg_id = app.session.current_q0rg_id;
        let frame = app.session.current_frame;
        let project = &app.state.project;
        if project.layer_is_locked(q0rg_id, layer_id) {
            return None;
        }
        let layer = project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == q0rg_id)?
            .layers
            .iter()
            .find(|l| l.layer_id == layer_id)?;
        let source = q0s_format::raster::active_placement_motion_at(layer, frame)
            .into_iter()
            .find(|s| layer.placements[s.index].instance_id == instance_id)?
            .index;
        let (start, bound) =
            crate::tools::placement_transform_for_edit(project, q0rg_id, layer_id, source, frame)?;
        if snapshot {
            app.history.snapshot_layers_with_session(
                project,
                &app.session,
                &[(q0rg_id, layer_id)],
                &[q0rg_id],
            );
        }
        // Editing a hold, including the first hold after frame zero, needs
        // its own key. In a tween this also preserves both halves and easing.
        let index = if !bound && layer.placements[source].frame != frame {
            let mapping = crate::tools::materialize_layer_keyframe_for_edit(
                &mut app.state.project,
                q0rg_id,
                layer_id,
                frame,
            )?;
            app.mark_timeline_render_dirty();
            *mapping.get(&source)?
        } else {
            source
        };
        Some(Self {
            layer_id,
            instance_id,
            index,
            start,
        })
    }

    fn translate(&self, app: &mut EditorApp, dx: f32, dy: f32) {
        let q0rg_id = app.session.current_q0rg_id;
        let project = &app.state.project;
        if project.layer_is_locked(q0rg_id, self.layer_id)
            || !project
                .q0rgs
                .iter()
                .find(|q| q.q0rg_id == q0rg_id)
                .and_then(|q| q.layers.iter().find(|l| l.layer_id == self.layer_id))
                .and_then(|layer| layer.placements.get(self.index))
                .is_some_and(|p| p.instance_id == self.instance_id)
        {
            return;
        }
        let mut transform = self.start;
        transform.tx += dx;
        transform.ty += dy;
        if crate::tools::set_placement_transform_for_edit(
            app,
            q0rg_id,
            self.layer_id,
            self.index,
            transform,
        ) {
            app.mark_placement_transforms_changed(&[(q0rg_id, self.layer_id, self.index)]);
            app.textures.lighting_changed(q0rg_id);
        }
    }
}

/// Gives `q0rg_id` a light layer on top if it has none, so lights shine on
/// everything drawn so far and layers added above stay unlit.
fn ensure_light_layer(project: &mut ProjectV2, q0rg_id: u16) {
    let current = project
        .runtime
        .lighting
        .setup(q0rg_id)
        .and_then(|setup| setup.layer_id);
    if let Ok(layer_id) = crate::sim_bake::effect_layer(project, q0rg_id, current, LIGHT_LAYER) {
        project.runtime.lighting.setup_mut(q0rg_id).layer_id = Some(layer_id);
    }
}

fn layer_name(project: &ProjectV2, q0rg_id: u16, layer_id: u16) -> Option<String> {
    project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)?
        .layers
        .iter()
        .find(|layer| layer.layer_id == layer_id)
        .map(|layer| layer.name.clone())
}

// ------------------------------------------------------------------ presets

struct Mood {
    name: &'static str,
    darkness: f32,
    ambient: Rgba,
}

const MOODS: [Mood; 6] = [
    Mood {
        name: "Day",
        darkness: 0.0,
        ambient: Rgba {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        },
    },
    Mood {
        name: "Sunset",
        darkness: 0.35,
        ambient: Rgba {
            r: 255,
            g: 130,
            b: 80,
            a: 255,
        },
    },
    Mood {
        name: "Dusk",
        darkness: 0.6,
        ambient: Rgba {
            r: 90,
            g: 70,
            b: 140,
            a: 255,
        },
    },
    Mood {
        name: "Night",
        darkness: 0.85,
        ambient: Rgba {
            r: 20,
            g: 26,
            b: 52,
            a: 255,
        },
    },
    Mood {
        name: "Underwater",
        darkness: 0.7,
        ambient: Rgba {
            r: 10,
            g: 90,
            b: 120,
            a: 255,
        },
    },
    Mood {
        name: "Cave",
        darkness: 0.97,
        ambient: Rgba {
            r: 0,
            g: 0,
            b: 0,
            a: 255,
        },
    },
];

struct LightPreset {
    name: &'static str,
    hint: &'static str,
    apply: fn(&mut Light),
}

/// Back to a plain lamp, keeping what makes this light this light.
fn plain(light: &mut Light) {
    let kept = light.clone();
    *light = Light::new(kept.light_id, kept.position);
    light.name = kept.name;
    light.follow = kept.follow;
    light.enabled = kept.enabled;
    light.keys = kept.keys;
}

const LIGHT_PRESETS: [LightPreset; 10] = [
    LightPreset {
        name: "Lamp",
        hint: "a warm, steady room light",
        apply: |l| {
            plain(l);
            l.color = rgba(255, 214, 150);
            l.radius = 220.0;
            l.softness = 0.85;
            l.glow = 0.15;
        },
    },
    LightPreset {
        name: "Torch",
        hint: "orange and flickering",
        apply: |l| {
            plain(l);
            l.color = rgba(255, 150, 60);
            l.intensity = 1.2;
            l.radius = 200.0;
            l.softness = 0.8;
            l.glow = 0.35;
            l.flicker = 0.35;
            l.flicker_speed = 10.0;
        },
    },
    LightPreset {
        name: "Candle",
        hint: "small, soft and wavering",
        apply: |l| {
            plain(l);
            l.color = rgba(255, 190, 110);
            l.intensity = 0.9;
            l.radius = 110.0;
            l.softness = 0.9;
            l.glow = 0.4;
            l.flicker = 0.25;
            l.flicker_speed = 14.0;
        },
    },
    LightPreset {
        name: "Campfire",
        hint: "big, warm and restless",
        apply: |l| {
            plain(l);
            l.color = rgba(255, 120, 40);
            l.intensity = 1.4;
            l.radius = 300.0;
            l.softness = 0.85;
            l.glow = 0.4;
            l.flicker = 0.4;
            l.flicker_speed = 7.0;
        },
    },
    LightPreset {
        name: "Neon",
        hint: "a hot pink sign",
        apply: |l| {
            plain(l);
            l.color = rgba(255, 60, 200);
            l.intensity = 1.3;
            l.radius = 160.0;
            l.softness = 0.6;
            l.glow = 0.6;
        },
    },
    LightPreset {
        name: "Ice",
        hint: "a cold cyan glow",
        apply: |l| {
            plain(l);
            l.color = rgba(120, 220, 255);
            l.intensity = 1.1;
            l.radius = 180.0;
            l.softness = 0.7;
            l.glow = 0.3;
        },
    },
    LightPreset {
        name: "Moon",
        hint: "a wide, faint blue wash",
        apply: |l| {
            plain(l);
            l.color = rgba(170, 190, 255);
            l.intensity = 0.7;
            l.radius = 500.0;
            l.softness = 1.0;
            l.glow = 0.05;
        },
    },
    LightPreset {
        name: "Spotlight",
        hint: "a cone of light; drag its arrow to aim it",
        apply: |l| {
            plain(l);
            l.kind = LightKind::Spot;
            l.color = rgba(255, 245, 220);
            l.intensity = 1.4;
            l.radius = 420.0;
            l.softness = 0.5;
            l.direction = 90.0;
            l.cone = 40.0;
            l.cone_softness = 0.35;
            l.glow = 0.1;
        },
    },
    LightPreset {
        name: "Siren",
        hint: "red, blinking on and off",
        apply: |l| {
            plain(l);
            l.color = rgba(255, 40, 40);
            l.intensity = 1.5;
            l.radius = 250.0;
            l.softness = 0.7;
            l.glow = 0.5;
            l.flicker = 1.0;
            l.flicker_speed = 3.0;
        },
    },
    LightPreset {
        name: "Sun",
        hint: "lights nearly everything",
        apply: |l| {
            plain(l);
            l.color = rgba(255, 240, 200);
            l.radius = 900.0;
            l.softness = 1.0;
            l.glow = 0.0;
        },
    },
];

/// Applies the light preset called `name`; false when there is none.
pub fn apply_preset(name: &str, light: &mut Light) -> bool {
    let Some(preset) = LIGHT_PRESETS.iter().find(|preset| preset.name == name) else {
        return false;
    };
    (preset.apply)(light);
    true
}

// ------------------------------------------------------------------- window

pub fn render_window(app: &mut EditorApp, ctx: &Context) {
    if !app.settings.light_enabled || !app.session.lights.open {
        app.session.lights.last_layer = None;
        app.session.lights.drag = None;
        return;
    }
    let mut open = true;
    crate::dialog::Dialog::new("Light")
        .open(&mut open)
        .default_size([380.0, 600.0])
        .default_pos(ctx.screen_rect().right_top() + egui::vec2(-860.0, 90.0))
        .max_height((ctx.screen_rect().height() - 110.0).max(320.0))
        .resizable(true)
        .fit_to_screen(ctx)
        .show(ctx, |ui| render_contents(app, ui));
    if !open {
        app.session.lights.open = false;
    }
}

fn render_contents(app: &mut EditorApp, ui: &mut Ui) {
    let dim = app.settings.theme.text_dim.to_color32();
    let q0rg_id = app.session.current_q0rg_id;
    // Lights from before they were objects, or let go of what they rode
    // on, go onto the timeline.
    if give_objects(app, q0rg_id) {
        app.session.status =
            "lights are objects on the timeline now: key and tween them there".into();
        app.session.lights.last_layer = None;
    }
    sync_lamp_from_layer(app);
    ui.horizontal(|ui| {
        ui.label("Mode");
        for mode in RigMode::ALL {
            ui.selectable_value(&mut app.session.lights.mode, mode, mode.label());
        }
    });
    let mode = app.session.lights.mode;
    ui.label(
        RichText::new(match mode {
            RigMode::Simple => "darken the scene, drop lamps on it, drag them around",
            RigMode::Pro => "spots, flicker, keyframes and which layers get lit",
        })
        .small()
        .color(dim),
    );
    ui.separator();
    render_scene(app, ui, q0rg_id, mode, dim);
    ui.separator();
    render_light_list(app, ui, q0rg_id, dim);
    let frame = app.session.current_frame;
    let Some(light) = app
        .session
        .lights
        .selected
        .and_then(|id| app.state.project.runtime.lighting.setup(q0rg_id)?.light(id))
        .cloned()
    else {
        return;
    };
    ui.separator();
    egui::ScrollArea::vertical()
        .id_source("light_setup")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let mut shown = on_frame(&light, frame);
            let mut edit = Edit::default();
            render_light(app, ui, &mut edit, &mut shown, mode, dim);
            if edit.follow_selection {
                if let Some(instance_id) = follow_target(app, q0rg_id) {
                    // Riding on something else now: its own object goes.
                    let mut before = light.clone();
                    before.follow = shown.follow;
                    if own_layer(&app.state.project, q0rg_id, &before).is_some() {
                        if let Some(centre) =
                            light_centre(&app.state.project, q0rg_id, &before, frame)
                        {
                            shown.position = centre;
                        }
                        drop_object(&mut app.state.project, q0rg_id, &before);
                    }
                    // The light keeps its place and aim, now as an offset
                    // and heading in the object's own space.
                    if let Some(anchor) = anchor(&app.state.project, q0rg_id, frame, instance_id) {
                        let away = [
                            shown.position[0] - anchor.point[0],
                            shown.position[1] - anchor.point[1],
                        ];
                        shown.position = if away[0].hypot(away[1]) > 400.0 {
                            [0.0, 0.0]
                        } else {
                            anchor.offset_of(shown.position)
                        };
                        shown.direction = anchor.unturn_degrees(shown.direction);
                    }
                    shown.follow = Some(instance_id);
                    edit.snapshot = true;
                    edit.changed = true;
                }
            }
            if mode == RigMode::Pro {
                render_keys(app, ui, q0rg_id, &light, frame, dim);
            }
            if edit.changed || edit.snapshot {
                store_light(app, &edit, q0rg_id, shown, frame);
            }
        });
}

/// Darkness, its colour, moods and which layers get lit.
fn render_scene(app: &mut EditorApp, ui: &mut Ui, q0rg_id: u16, mode: RigMode, dim: Color32) {
    let mut setup = app
        .state
        .project
        .runtime
        .lighting
        .setup(q0rg_id)
        .cloned()
        .unwrap_or_else(|| LightSetup::new(q0rg_id));
    let mut edit = Edit::default();
    ui.horizontal(|ui| {
        crate::ui::section_title(ui, "Scene");
        edit.checkbox(ui, &mut setup.enabled, "Lights on");
    });
    ui.horizontal_wrapped(|ui| {
        for mood in &MOODS {
            if ui.small_button(mood.name).clicked() {
                setup.darkness = mood.darkness;
                setup.ambient = mood.ambient;
                edit.snapshot = true;
                edit.changed = true;
            }
        }
    });
    egui::Grid::new("light_scene")
        .num_columns(2)
        .spacing([10.0, 6.0])
        .show(ui, |ui| {
            ui.label("Darkness");
            edit.slider(ui, &mut setup.darkness, 0.0..=1.0, false);
            ui.end_row();
            ui.label("Dark colour");
            ui.horizontal(|ui| {
                edit.color(ui, &mut setup.ambient);
                ui.label(RichText::new("what the dark fades to").small().color(dim));
            });
            ui.end_row();
            if mode == RigMode::Pro {
                ui.label("Lights up to");
                let layers = app
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                    .map(|q0rg| {
                        q0rg.layers
                            .iter()
                            .rev()
                            .map(|layer| (layer.layer_id, layer.name.clone()))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let current = setup
                    .layer_id
                    .and_then(|id| layers.iter().find(|(layer_id, _)| *layer_id == id))
                    .map_or_else(|| "every layer".to_string(), |(_, name)| name.clone());
                egui::ComboBox::from_id_source("light_layer")
                    .selected_text(current)
                    .show_ui(ui, |ui| {
                        edit.choice(ui, &mut setup.layer_id, None, "every layer");
                        for (layer_id, name) in &layers {
                            edit.choice(ui, &mut setup.layer_id, Some(*layer_id), name);
                        }
                    });
                ui.end_row();
            }
        });
    let note = match setup
        .layer_id
        .and_then(|id| layer_name(&app.state.project, q0rg_id, id))
    {
        Some(name) => format!(
            "Layers under \"{name}\" get lit; move layers above it to keep them as drawn (a HUD, say). \
             Hide \"{name}\" to see the scene without lights."
        ),
        None => "Every layer gets lit.".to_string(),
    };
    ui.label(RichText::new(note).small().color(dim));
    if edit.changed || edit.snapshot {
        store_setup(app, &edit, setup);
    }
}

fn render_light_list(app: &mut EditorApp, ui: &mut Ui, q0rg_id: u16, dim: Color32) {
    ui.horizontal(|ui| {
        if ui
            .button("Add light")
            .on_hover_text("A lamp on the selected object, or in the middle of the stage")
            .clicked()
        {
            add_light(app, q0rg_id);
        }
        ui.add(
            egui::TextEdit::singleline(&mut app.session.lights.filter)
                .hint_text("Search lights")
                .desired_width(ui.available_width()),
        );
    });
    let lights = app
        .state
        .project
        .runtime
        .lighting
        .setup(q0rg_id)
        .map(|setup| {
            setup
                .lights
                .iter()
                .map(|light| {
                    (
                        light.light_id,
                        light.name.clone(),
                        light.color,
                        light.enabled,
                    )
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if lights.is_empty() {
        ui.label(
            RichText::new("No lights on this timeline yet. Add one, then pick a look.")
                .small()
                .color(dim),
        );
        return;
    }
    if app
        .session
        .lights
        .selected
        .is_none_or(|selected| !lights.iter().any(|(id, ..)| *id == selected))
    {
        app.session.lights.selected = Some(lights[0].0);
    }
    let filter = app.session.lights.filter.trim().to_lowercase();
    let mut remove = None;
    let mut toggle = None;
    egui::ScrollArea::vertical()
        .id_source("light_list")
        .max_height(130.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let mut shown = 0;
            for (light_id, name, color, enabled) in &lights {
                if !filter.is_empty() && !name.to_lowercase().contains(&filter) {
                    continue;
                }
                shown += 1;
                ui.horizontal(|ui| {
                    let (rect, response) =
                        ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::click());
                    let fill = if *enabled {
                        Color32::from_rgb(color.r, color.g, color.b)
                    } else {
                        Color32::from_gray(70)
                    };
                    ui.painter().circle_filled(rect.center(), 5.5, fill);
                    if response
                        .on_hover_text(if *enabled { "Switch off" } else { "Switch on" })
                        .clicked()
                    {
                        toggle = Some(*light_id);
                    }
                    let selected = app.session.lights.selected == Some(*light_id);
                    if ui.selectable_label(selected, name).clicked() {
                        select_light(app, q0rg_id, *light_id);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Remove").clicked() {
                            remove = Some(*light_id);
                        }
                    });
                });
            }
            if shown == 0 {
                ui.label(RichText::new("No light matches.").small().color(dim));
            }
        });
    if let Some(light_id) = toggle {
        app.history
            .snapshot_with_session(&app.state.project, &app.session);
        if let Some(light) = app
            .state
            .project
            .runtime
            .lighting
            .setup_mut(q0rg_id)
            .light_mut(light_id)
        {
            light.enabled = !light.enabled;
        }
        app.state.mark_dirty();
    }
    if let Some(light_id) = remove {
        app.history
            .snapshot_with_session(&app.state.project, &app.session);
        if let Some(light) = app
            .state
            .project
            .runtime
            .lighting
            .setup(q0rg_id)
            .and_then(|setup| setup.light(light_id))
            .cloned()
        {
            drop_object(&mut app.state.project, q0rg_id, &light);
        }
        app.state
            .project
            .runtime
            .lighting
            .setup_mut(q0rg_id)
            .lights
            .retain(|light| light.light_id != light_id);
        app.textures.invalidate();
        app.state.mark_dirty();
    }
}

fn add_light(app: &mut EditorApp, q0rg_id: u16) {
    let stage = [
        f32::from(app.state.project.meta.stage_width.max(1)),
        f32::from(app.state.project.meta.stage_height.max(1)),
    ];
    let position = selection_area(app).map_or([stage[0] * 0.5, stage[1] * 0.5], |[x, y, w, h]| {
        [x + w * 0.5, y + h * 0.5]
    });
    app.history
        .snapshot_with_session(&app.state.project, &app.session);
    let project = &mut app.state.project;
    let fresh = project.runtime.lighting.setup(q0rg_id).is_none();
    ensure_light_layer(project, q0rg_id);
    let setup = project.runtime.lighting.setup_mut(q0rg_id);
    if fresh {
        // A first light shows best in the dark.
        setup.darkness = 0.75;
    }
    let light_id = setup.next_light_id();
    setup.lights.push(Light::new(light_id, position));
    project.runtime.lighting.sanitize();
    if let Err(error) = give_object(project, q0rg_id, light_id) {
        app.session.status = format!("lights: {error}");
    }
    select_light(app, q0rg_id, light_id);
    app.textures.invalidate();
    app.state.mark_dirty();
}

fn render_light(
    app: &mut EditorApp,
    ui: &mut Ui,
    edit: &mut Edit,
    light: &mut Light,
    mode: RigMode,
    dim: Color32,
) {
    let q0rg_id = app.session.current_q0rg_id;
    let frame = app.session.current_frame;
    crate::ui::section_header(ui, "Looks like");
    ui.horizontal_wrapped(|ui| {
        for preset in &LIGHT_PRESETS {
            if ui
                .small_button(preset.name)
                .on_hover_text(preset.hint)
                .clicked()
            {
                (preset.apply)(light);
                edit.snapshot = true;
                edit.changed = true;
            }
        }
    });
    ui.add_space(4.0);
    let selected = has_selection_on(app, q0rg_id);
    let own_id = own_layer(&app.state.project, q0rg_id, light);
    egui::Grid::new(("light_settings", mode == RigMode::Pro))
        .num_columns(2)
        .spacing([10.0, 6.0])
        .show(ui, |ui| {
            ui.label("Name");
            edit.text(ui, &mut light.name, 160.0);
            ui.end_row();
            ui.label("Colour");
            edit.color(ui, &mut light.color);
            ui.end_row();
            ui.label("Brightness");
            edit.slider(ui, &mut light.intensity, 0.0..=4.0, false);
            ui.end_row();
            ui.label("Size");
            edit.slider(ui, &mut light.radius, 10.0..=2000.0, true);
            ui.end_row();
            ui.label("Softness");
            edit.slider(ui, &mut light.softness, 0.0..=1.0, false);
            ui.end_row();
            ui.label("Glow");
            edit.slider(ui, &mut light.glow, 0.0..=2.0, false);
            ui.end_row();
            ui.label("Flicker");
            edit.slider(ui, &mut light.flicker, 0.0..=1.0, false);
            ui.end_row();
            if mode == RigMode::Pro {
                ui.label("Flicker speed");
                edit.drag(ui, &mut light.flicker_speed, 0.1, 0.0..=60.0, " /s");
                ui.end_row();
                ui.label("Kind");
                ui.horizontal(|ui| {
                    edit.choice(ui, &mut light.kind, LightKind::Point, "All around");
                    edit.choice(ui, &mut light.kind, LightKind::Spot, "Spot");
                });
                ui.end_row();
                if light.kind == LightKind::Spot {
                    ui.label("Aims at");
                    edit.drag(ui, &mut light.direction, 1.0, -36_000.0..=36_000.0, "°");
                    ui.end_row();
                    ui.label("Cone");
                    ui.horizontal(|ui| {
                        edit.drag(ui, &mut light.cone, 0.5, 1.0..=360.0, "° wide");
                        edit.drag(ui, &mut light.cone_softness, 0.01, 0.0..=1.0, " soft");
                    });
                    ui.end_row();
                }
                ui.label(if own_id.is_none() && light.follow.is_some() { "Offset" } else { "Position" });
                ui.horizontal(|ui| {
                    let coordinates = |ui: &mut Ui, edit: &mut Edit, position: &mut [f32; 2]| {
                        edit.drag(ui, &mut position[0], 1.0, -100_000.0..=100_000.0, " x");
                        edit.drag(ui, &mut position[1], 1.0, -100_000.0..=100_000.0, " y");
                    };
                    if let (Some(layer_id), Some(id)) = (own_id, light.follow) {
                        // Show the actual stage coordinates, not the offset on
                        // the invisible carrier. Edit its ordinary keyframe.
                        let rev = (app.active_project_tab_id().unwrap_or(0), app.state.render_revision());
                        let Some((centre, _, _)) = resolve_light_on_stage(
                            &app.state.project, q0rg_id, light, frame,
                            app.textures.cached_runtime_bounds(rev),
                        ) else {
                            ui.weak("Off stage");
                            return;
                        };
                        let mut position = centre;
                        let mut movement = Edit::default();
                        ui.add_enabled_ui(!app.state.project.layer_is_locked(q0rg_id, layer_id), |ui| {
                            coordinates(ui, &mut movement, &mut position);
                        });
                        if movement.snapshot {
                            app.history.snapshot_layers_with_session(
                                &app.state.project, &app.session, &[(q0rg_id, layer_id)], &[q0rg_id],
                            );
                        }
                        if movement.changed {
                            select_light(app, q0rg_id, light.light_id);
                            if let Some(object) = LampMove::begin(app, layer_id, id, false) {
                                object.translate(app, position[0] - centre[0], position[1] - centre[1]);
                            }
                        }
                    } else {
                        coordinates(ui, edit, &mut light.position);
                    }
                });
                ui.end_row();
            }
            ui.label("Follows");
            let own = own_id.and_then(|layer_id| {
                app.state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == q0rg_id)?
                    .layers
                    .iter()
                    .find(|layer| layer.layer_id == layer_id)
                    .map(|layer| layer.name.clone())
            });
            ui.horizontal(|ui| match light.follow {
                Some(_) if own.is_some() => {
                    ui.label(
                        RichText::new(format!(
                            "its own object, on layer \"{}\"",
                            own.as_deref().unwrap_or_default()
                        ))
                        .small()
                        .color(dim),
                    )
                    .on_hover_text(
                        "Key and tween it on the timeline like any object: the light goes where it goes and turns as it turns",
                    );
                    if ui
                        .add_enabled(selected, egui::Button::new("Ride on selected").small())
                        .on_hover_text("Ride along with the selected object instead, like a torch in a hand")
                        .on_disabled_hover_text("Select an object on this timeline first")
                        .clicked()
                    {
                        edit.follow_selection = true;
                    }
                }
                Some(instance_id) => {
                    let name = app
                        .state
                        .project
                        .runtime
                        .instance_names
                        .get(&q0s_format::v2::InstanceKey::new(q0rg_id, instance_id))
                        .cloned()
                        .unwrap_or_else(|| format!("object {instance_id}"));
                    ui.label(name);
                    if ui.small_button("Let go").clicked() {
                        if let Some(Some(anchor)) =
                            light_anchor(&app.state.project, q0rg_id, light, frame)
                        {
                            light.direction = anchor.turn_degrees(light.direction);
                        }
                        if let Some(centre) =
                            light_centre(&app.state.project, q0rg_id, light, frame)
                        {
                            light.position = centre;
                        }
                        light.follow = None;
                        edit.snapshot = true;
                        edit.changed = true;
                    }
                }
                None => {
                    if ui
                        .add_enabled(selected, egui::Button::new("Selected object").small())
                        .on_hover_text(
                            "Ride along with the selected object, like a torch in a hand",
                        )
                        .on_disabled_hover_text("Select an object on this timeline first")
                        .clicked()
                    {
                        edit.follow_selection = true;
                    }
                    ui.label(RichText::new("nothing").small().color(dim));
                }
            });
            ui.end_row();
        });
    ui.label(
        RichText::new(
            "drag the light on the stage to move it, its ring to resize it; its layer on the timeline keys and tweens where it goes",
        )
        .small()
        .color(dim),
    );
}

fn render_keys(
    app: &mut EditorApp,
    ui: &mut Ui,
    q0rg_id: u16,
    light: &Light,
    frame: u16,
    dim: Color32,
) {
    ui.add_space(6.0);
    crate::ui::section_header(ui, "Animation");
    let on_timeline = own_layer(&app.state.project, q0rg_id, light).is_some();
    let keyed_here = light.key_at(frame).is_some();
    ui.horizontal_wrapped(|ui| {
        let mut changed = None;
        if ui
            .add_enabled(!keyed_here, egui::Button::new("Key this frame"))
            .on_hover_text(if on_timeline {
                "Remember colour, brightness, size and aim here"
            } else {
                "Remember offset, colour, brightness, size and aim here"
            })
            .clicked()
        {
            let mut keyed = on_frame(light, frame);
            keyed.set_key(frame);
            changed = Some(keyed);
        }
        if ui
            .add_enabled(keyed_here, egui::Button::new("Remove key"))
            .clicked()
        {
            let mut keyed = light.clone();
            keyed.keys.retain(|key| key.frame != frame);
            changed = Some(keyed);
        }
        if ui
            .add_enabled(!light.keys.is_empty(), egui::Button::new("Clear keys"))
            .on_hover_text("Hold this frame's look on every frame")
            .clicked()
        {
            let mut keyed = on_frame(light, frame);
            keyed.keys.clear();
            changed = Some(keyed);
        }
        if let Some(changed) = changed {
            app.history
                .snapshot_with_session(&app.state.project, &app.session);
            if let Some(stored) = app
                .state
                .project
                .runtime
                .lighting
                .setup_mut(q0rg_id)
                .light_mut(changed.light_id)
            {
                *stored = changed;
            }
            app.state.mark_dirty();
        }
    });
    let frames = light
        .keys
        .iter()
        .map(|key| (key.frame + 1).to_string())
        .collect::<Vec<_>>();
    ui.label(
        RichText::new(if frames.is_empty() && on_timeline {
            "Position uses the main timeline. Use F6 on the lamp layer and add a motion tween between two keys. These controls animate colour, brightness, size and aim.".to_string()
        } else if frames.is_empty() {
            "No keys: the light holds still. Key two frames to move or fade it between them; \
             with keys, edits here and on the stage key the frame you are on."
                .to_string()
        } else {
            format!("Keys on frames {}", frames.join(", "))
        })
        .small()
        .color(dim),
    );
}

// ------------------------------------------------------------- stage gizmos

/// Handles of `light` on the stage: its middle, its ring and, for a spot,
/// the arrow it aims with.
fn grips(
    kind: LightKind,
    shown: &q0s_format::lighting::LightKey,
    centre: [f32; 2],
) -> Vec<(Grip, Vec2)> {
    let mut grips = vec![
        (Grip::Move, Vec2::new(centre[0], centre[1])),
        (Grip::Radius, Vec2::new(centre[0] + shown.radius, centre[1])),
    ];
    if kind == LightKind::Spot {
        let (sin, cos) = shown.direction.to_radians().sin_cos();
        let reach = shown.radius * 0.5;
        grips.push((
            Grip::Aim,
            Vec2::new(centre[0] + cos * reach, centre[1] + sin * reach),
        ));
    }
    grips
}

/// Lamps and their reach on the stage while the window is open.
pub fn paint_stage_overlay(app: &EditorApp, painter: &Painter, view: &StageView) {
    if !app.settings.light_enabled || !app.session.lights.open {
        return;
    }
    let q0rg_id = app.session.current_q0rg_id;
    let frame = app.session.current_frame;
    let Some(setup) = app.state.project.runtime.lighting.setup(q0rg_id) else {
        return;
    };
    let accent = app.settings.theme.accent.to_color32();
    let rev = (
        app.active_project_tab_id().unwrap_or(0),
        app.state.render_revision(),
    );
    let bounds = app.textures.cached_runtime_bounds(rev);
    for light in &setup.lights {
        let Some((centre, follow, shown)) =
            resolve_light_on_stage(&app.state.project, q0rg_id, light, frame, bounds)
        else {
            continue;
        };
        let selected = app.session.lights.selected == Some(light.light_id);
        let lamp = Color32::from_rgb(shown.color.r, shown.color.g, shown.color.b);
        let color = if selected {
            accent
        } else {
            accent.gamma_multiply(0.45)
        };
        let at = view.stage_to_screen(Vec2::new(centre[0], centre[1]));
        let scale = view.effective_scale().abs();
        // A little sun in the light's own colour.
        painter.circle(
            at,
            6.0,
            if light.enabled {
                lamp
            } else {
                Color32::from_gray(60)
            },
            Stroke::new(1.5_f32, color),
        );
        for ray in 0..8 {
            let angle = ray as f32 * std::f32::consts::TAU / 8.0;
            let (sin, cos) = angle.sin_cos();
            painter.line_segment(
                [
                    at + egui::vec2(cos, sin) * 9.0,
                    at + egui::vec2(cos, sin) * 13.0,
                ],
                Stroke::new(1.5_f32, color),
            );
        }
        if selected {
            painter.extend(egui::Shape::dashed_line(
                &(0..=48)
                    .map(|step| {
                        let angle = step as f32 * std::f32::consts::TAU / 48.0;
                        at + egui::vec2(angle.cos(), angle.sin()) * shown.radius * scale
                    })
                    .collect::<Vec<_>>(),
                Stroke::new(1.0_f32, color.gamma_multiply(0.8)),
                6.0,
                5.0,
            ));
            if light.kind == LightKind::Spot {
                for side in [-0.5, 0.5] {
                    let angle = (shown.direction + light.cone * side).to_radians();
                    painter.line_segment(
                        [
                            at,
                            at + egui::vec2(angle.cos(), angle.sin()) * shown.radius * scale,
                        ],
                        Stroke::new(1.0_f32, color.gamma_multiply(0.8)),
                    );
                }
            }
            for (grip, point) in grips(light.kind, &shown, centre) {
                let point = view.stage_to_screen(point);
                match grip {
                    Grip::Move => {}
                    Grip::Radius => {
                        painter.rect(
                            egui::Rect::from_center_size(point, egui::vec2(8.0, 8.0)),
                            0.0,
                            color,
                            Stroke::new(1.0_f32, Color32::from_black_alpha(180)),
                        );
                    }
                    Grip::Aim => {
                        painter.arrow(at, point - at, Stroke::new(2.0_f32, color));
                        painter.circle_filled(point, 4.0, color);
                    }
                }
            }
            if let Some(anchor) = follow {
                let object = view.stage_to_screen(Vec2::new(anchor.point[0], anchor.point[1]));
                painter.line_segment(
                    [object, at],
                    Stroke::new(1.0_f32, color.gamma_multiply(0.6)),
                );
            }
        }
        painter.text(
            at + egui::vec2(12.0, -14.0),
            egui::Align2::LEFT_BOTTOM,
            &light.name,
            egui::FontId::proportional(11.0),
            color,
        );
    }
}

/// The selected lamp has handles. Every visible lamp can be grabbed by its
/// centre, even when a different lamp is selected in the list.
fn hit_lamp(
    app: &mut EditorApp,
    view: &StageView,
    screen: egui::Pos2,
) -> Option<(u16, Grip, [f32; 2], Option<Follow>)> {
    let q0rg_id = app.session.current_q0rg_id;
    let frame = app.session.current_frame;
    let setup = app.state.project.runtime.lighting.setup(q0rg_id)?;
    if setup.lights.is_empty() {
        return None;
    }
    let rev = (
        app.active_project_tab_id().unwrap_or(0),
        app.state.render_revision(),
    );
    let bounds = app
        .textures
        .runtime_bounds_cache(&app.state.project, Some(rev));
    let mut closest = None;
    let mut best = 10.0;
    for light in &setup.lights {
        let Some((centre, follow, staged)) =
            resolve_light_on_stage(&app.state.project, q0rg_id, light, frame, bounds.as_deref())
        else {
            continue;
        };
        let selected = app.session.lights.selected == Some(light.light_id);
        for (grip, point) in grips(light.kind, &staged, centre) {
            if !selected && grip != Grip::Move {
                continue;
            }
            let distance = view.stage_to_screen(point).distance(screen);
            if distance < best || (distance == best && selected) {
                closest = Some((light.light_id, grip, centre, follow));
                best = distance;
            }
        }
    }
    closest
}

/// F6 can be pressed without releasing the lamp. Keep the original grab
/// offset but write further motion to the copy the timeline just made.
pub(crate) fn retarget_drag_after_keyframe(app: &mut EditorApp) {
    let session = &mut app.session;
    let Some(drag) = session.lights.drag.as_mut() else {
        return;
    };
    let Some(object) = drag.object.as_mut() else {
        return;
    };
    if drag.q0rg_id != session.current_q0rg_id || object.layer_id != session.current_layer_id {
        return;
    }
    let frame = session.current_frame;
    let index = app
        .state
        .project
        .q0rgs
        .iter()
        .find(|q| q.q0rg_id == drag.q0rg_id)
        .and_then(|q| q.layers.iter().find(|l| l.layer_id == object.layer_id))
        .and_then(|layer| {
            layer
                .placements
                .iter()
                .position(|p| p.frame == frame && p.instance_id == object.instance_id)
        });
    if let Some(index) = index {
        drag.frame = frame;
        object.index = index;
        session.timeline_selection = Some(crate::state::TimelineSelection::single(
            object.layer_id,
            frame,
        ));
    }
}

pub fn handle_stage(
    app: &mut EditorApp,
    response: &egui::Response,
    cursor: Option<Vec2>,
    view: &StageView,
) -> bool {
    if !app.settings.light_enabled || !app.session.lights.open {
        app.session.lights.drag = None;
        return false;
    }
    let q0rg_id = app.session.current_q0rg_id;
    let frame = app.session.current_frame;
    let primary = egui::PointerButton::Primary;
    if response.drag_started_by(primary) || response.clicked_by(primary) {
        app.session.lights.drag = None;
        let Some(press) = response
            .ctx
            .input(|input| input.pointer.press_origin())
            .or_else(|| response.interact_pointer_pos())
        else {
            return false;
        };
        let Some((light_id, grip, centre, follow)) = hit_lamp(app, view, press) else {
            return false;
        };
        select_light(app, q0rg_id, light_id);
        app.session.selection = crate::state::Selection::None;
        if response.clicked_by(primary) {
            return true;
        }
        let project = &app.state.project;
        let Some(light) = project
            .runtime
            .lighting
            .setup(q0rg_id)
            .and_then(|setup| setup.light(light_id))
        else {
            return true;
        };
        let layer = own_layer(project, q0rg_id, light);
        if layer.is_some_and(|id| project.layer_is_locked(q0rg_id, id)) {
            app.session.status = "unlock the light layer to move this lamp".into();
            return true;
        }
        let object = if let (Grip::Move, Some(layer_id), Some(id)) = (grip, layer, light.follow) {
            let Some(object) = LampMove::begin(app, layer_id, id, true) else {
                return true;
            };
            Some(object)
        } else {
            app.history.snapshot_with_session(project, &app.session);
            None
        };
        let press = view.screen_to_stage(press);
        app.session.lights.drag = Some(LightDrag {
            q0rg_id,
            frame,
            light_id,
            grip,
            press,
            centre,
            object,
            follow,
            last: (press, false),
        });
    }

    let Some(mut drag) = app.session.lights.drag.take() else {
        if let Some((_, grip, _, _)) = response
            .hover_pos()
            .and_then(|pos| hit_lamp(app, view, pos))
        {
            response.ctx.set_cursor_icon(match grip {
                Grip::Move => egui::CursorIcon::Move,
                Grip::Radius => egui::CursorIcon::ResizeHorizontal,
                Grip::Aim => egui::CursorIcon::Alias,
            });
        }
        return false;
    };
    if drag.q0rg_id != q0rg_id
        || drag.frame != frame
        || app.session.lights.selected != Some(drag.light_id)
        || (!response.dragged_by(primary) && !response.drag_stopped_by(primary))
    {
        return true;
    }
    // Include the release position. On quick drags there may be no further
    // pointer move between drag_started and drag_stopped.
    let snap = response.ctx.input(|input| input.modifiers.shift);
    if let Some(cursor) = cursor.filter(|pos| (*pos, snap) != drag.last) {
        update_drag(app, &drag, cursor, snap);
        drag.last = (cursor, snap);
    }
    if !response.drag_stopped_by(primary) {
        app.session.lights.drag = Some(drag);
    }
    true
}

fn update_drag(app: &mut EditorApp, drag: &LightDrag, cursor: Vec2, snap: bool) {
    let mut moved = [
        drag.centre[0] + cursor.x - drag.press.x,
        drag.centre[1] + cursor.y - drag.press.y,
    ];
    if let Some(object) = drag.object {
        if snap {
            moved = moved.map(f32::round);
        }
        object.translate(app, moved[0] - drag.centre[0], moved[1] - drag.centre[1]);
        return;
    }
    let Some(light) = app
        .state
        .project
        .runtime
        .lighting
        .setup_mut(drag.q0rg_id)
        .light_mut(drag.light_id)
    else {
        return;
    };
    let mut key = light.animated(drag.frame);
    match drag.grip {
        Grip::Move => {
            key.position = drag.follow.map_or(moved, |anchor| anchor.offset_of(moved));
            if snap {
                key.position = key.position.map(f32::round);
            }
            key.position = key.position.map(|v| v.clamp(-100_000., 100_000.));
        }
        Grip::Radius => {
            let distance = (cursor.x - drag.centre[0]).hypot(cursor.y - drag.centre[1]);
            key.radius = if snap {
                (distance / 10.).round() * 10.
            } else {
                distance
            }
            .clamp(1., 100_000.);
        }
        Grip::Aim => {
            let mut degrees = (cursor.y - drag.centre[1])
                .atan2(cursor.x - drag.centre[0])
                .to_degrees();
            if snap {
                degrees = (degrees / 15.0).round() * 15.0;
            }
            key.direction = drag
                .follow
                .map_or(degrees, |anchor| anchor.unturn_degrees(degrees));
        }
    }
    light.position = key.position;
    light.radius = key.radius;
    light.direction = key.direction;
    if !light.keys.is_empty() {
        light.color = key.color;
        light.intensity = key.intensity;
        light.set_key(drag.frame);
    }
    app.textures.lighting_changed(drag.q0rg_id);
    app.state.mark_artwork_dirty();
}

#[cfg(test)]
mod tests {
    use super::*;
    use q0s_format::v2::{Layer, ProjectMeta, Q0rg};

    /// A header with its rule to the edge, in a row before a switch, once
    /// made the window wider every frame.
    #[test]
    fn light_window_settles_at_one_width() {
        let ctx = Context::default();
        let mut app = EditorApp::default();
        crate::theme::install(&ctx);
        app.settings.theme.apply(&ctx);
        app.settings.light_enabled = true;
        app.session.lights.open = true;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 1000.0));
        let mut widths = Vec::new();
        for _ in 0..10 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| render_window(&mut app, ctx),
            );
            widths.push(
                ctx.memory(|memory| memory.area_rect(egui::Id::new("Light")))
                    .expect("the Light window")
                    .width(),
            );
        }
        let settled = &widths[3..];
        assert!(
            settled
                .windows(2)
                .all(|pair| (pair[0] - pair[1]).abs() < 0.5),
            "the window kept widening: {widths:?}"
        );
    }

    fn project() -> ProjectV2 {
        ProjectV2 {
            meta: ProjectMeta {
                name: "lights".into(),
                fps: 24,
                stage_width: 400,
                stage_height: 300,
                background_color: rgba(255, 255, 255),
                entry_q0rg_id: 1,
            },
            assets: Vec::new(),
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Stage".into(),
                frame_count: 24,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "art".into(),
                    explicit_keyframes: vec![0],
                    placements: Vec::new(),
                }],
            }],
        }
    }

    fn lamp_editor() -> EditorApp {
        let mut app = EditorApp::default();
        app.state.project = project();
        app.settings.light_enabled = true;
        app.session.lights.open = true;
        app.session.current_q0rg_id = 1;
        app.session.current_layer_id = 1;
        app.session.current_frame = 0;
        app.session.timeline_selection = Some(crate::state::TimelineSelection::single(1, 0));
        add_light(&mut app, 1);
        app
    }

    fn pointer(app: &mut EditorApp, ctx: &Context, x: f32, button: Option<bool>) {
        pointer_event(app, ctx, x, button, false);
    }

    fn pointer_event(
        app: &mut EditorApp,
        ctx: &Context,
        x: f32,
        button: Option<bool>,
        all_tools: bool,
    ) {
        use egui::{pos2, vec2, Event, PointerButton, Rect, Sense};
        let pos = pos2(x, 150.);
        let mut events = vec![Event::PointerMoved(pos)];
        if let Some(pressed) = button {
            events.push(Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            });
        }
        let rect = Rect::from_min_size(egui::Pos2::ZERO, vec2(400., 300.));
        let view = StageView {
            origin: rect.min,
            scale: 1.,
            stage_rect: rect,
            edit_transform: q0s_format::transform::Affine::IDENTITY,
        };
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(rect),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::none())
                    .show(ctx, |ui| {
                        let response = ui.allocate_rect(rect, Sense::click_and_drag());
                        if all_tools {
                            crate::tools::handle(app, &response, ui.painter(), &view, ctx);
                        } else {
                            handle_stage(app, &response, Some(view.screen_to_stage(pos)), &view);
                        }
                        paint_stage_overlay(app, ui.painter(), &view);
                    });
            },
        );
    }

    fn drag_lamp(app: &mut EditorApp, ctx: &Context, from: f32, to: f32) {
        pointer(app, ctx, from, None);
        pointer(app, ctx, from, Some(true));
        pointer(app, ctx, (from + to) * 0.5, None);
        pointer(app, ctx, to, None);
        pointer(app, ctx, to, Some(false));
    }

    fn lamp_x(app: &EditorApp, frame: u16) -> f32 {
        q0s_format::raster::frame_lighting(&app.state.project, 1, frame, &RuntimeSceneState::new())
            .unwrap()
            .lights[0]
            .position[0]
    }

    #[test]
    fn main_timeline_f6_drag_and_motion_tween_move_the_actual_light() {
        use crate::app::Action;
        let mut app = lamp_editor();
        let ctx = Context::default();
        let layer = app.state.project.q0rgs[0].layers.last().unwrap().layer_id;
        assert_eq!(app.session.current_layer_id, layer);
        app.session.current_frame = 10;
        app.handle(&ctx, Action::InsertKeyframe);
        drag_lamp(&mut app, &ctx, 200., 300.);
        assert!((lamp_x(&app, 0) - 200.).abs() < 0.01);
        assert!((lamp_x(&app, 5) - 200.).abs() < 0.01);
        assert!((lamp_x(&app, 10) - 300.).abs() < 0.01);
        app.session.current_frame = 5;
        app.session.timeline_selection = Some(crate::state::TimelineSelection::single(layer, 5));
        app.handle(&ctx, Action::CreateMotionTween);
        assert!(
            (lamp_x(&app, 5) - 250.).abs() < 0.01,
            "{}",
            app.session.status
        );
        assert!(app.state.project.q0rgs[0].layers[0].placements.is_empty());
        assert!(
            app.state.project.runtime.lighting.setup(1).unwrap().lights[0]
                .keys
                .is_empty()
        );
        // Sample the light on the paper, independently of the editor gizmo.
        let pixels = |frame| {
            let rgba = q0s_format::raster::rasterize_q0rg_frame(
                &app.state.project,
                1,
                frame,
                400,
                300,
                1,
                [255; 4],
            );
            [128, 372].map(|x: usize| rgba[(150 * 400 + x) * 4])
        };
        let [left, right] = pixels(0);
        let [middle_left, middle_right] = pixels(5);
        let [end_left, end_right] = pixels(10);
        assert!(left > middle_left && middle_left > end_left);
        assert!(right < middle_right && middle_right < end_right);
        drag_lamp(&mut app, &ctx, 250., 280.);
        assert!((lamp_x(&app, 5) - 280.).abs() < 0.01);
        assert!((lamp_x(&app, 2) - 232.).abs() < 0.01);
        assert!((lamp_x(&app, 8) - 292.).abs() < 0.01);
        app.handle(&ctx, Action::Undo);
        assert!((lamp_x(&app, 5) - 250.).abs() < 0.01);
        app.handle(&ctx, Action::Redo);
        assert!((lamp_x(&app, 5) - 280.).abs() < 0.01);
        let bytes = q0s_format::v2::write(&app.state.project).unwrap();
        app.state.project = q0s_format::v2::parse(&bytes).unwrap();
        assert!((lamp_x(&app, 2) - 232.).abs() < 0.01);
        assert!((lamp_x(&app, 8) - 292.).abs() < 0.01);
    }

    #[test]
    fn f6_while_dragging_a_lamp_keeps_prior_poses_and_follows_the_mouse() {
        let mut app = lamp_editor();
        let ctx = Context::default();
        pointer_event(&mut app, &ctx, 200., None, true);
        pointer_event(&mut app, &ctx, 200., Some(true), true);
        pointer_event(&mut app, &ctx, 230., None, true);
        app.handle(&ctx, crate::app::Action::InsertKeyframe);
        pointer_event(&mut app, &ctx, 260., None, true);
        app.handle(&ctx, crate::app::Action::InsertKeyframe);
        pointer_event(&mut app, &ctx, 285., Some(false), true);
        assert_eq!(app.session.current_frame, 2);
        assert!((lamp_x(&app, 0) - 230.).abs() < 0.01);
        assert!((lamp_x(&app, 1) - 260.).abs() < 0.01);
        assert!((lamp_x(&app, 2) - 285.).abs() < 0.01);
    }

    #[test]
    fn quick_stage_drag_selects_the_right_lamp_and_uses_the_release_position() {
        let mut app = lamp_editor();
        let ctx = Context::default();
        let first = (app.session.current_layer_id, app.session.lights.selected);
        add_light(&mut app, 1);
        let second = (app.session.current_layer_id, app.session.lights.selected);
        assert_ne!(first.0, second.0);
        drag_lamp(&mut app, &ctx, 200., 300.);
        app.session.timeline_cell_selection = Some((1, vec![(1, 0), (1, 3)]));
        for (x, button) in [
            (200., None),
            (200., Some(true)),
            (220., None),
            (250., Some(false)),
        ] {
            pointer_event(&mut app, &ctx, x, button, true);
        }
        assert_eq!(
            (app.session.current_layer_id, app.session.lights.selected),
            first
        );
        assert!(app.session.timeline_cell_selection.is_none());
        let lit =
            q0s_format::raster::frame_lighting(&app.state.project, 1, 0, &RuntimeSceneState::new())
                .unwrap();
        assert!((lit.lights[0].position[0] - 250.).abs() < 0.01);
        assert!((lit.lights[1].position[0] - 300.).abs() < 0.01);
        app.session.current_layer_id = second.0;
        sync_lamp_from_layer(&mut app);
        assert_eq!(app.session.lights.selected, second.1);
    }

    #[test]
    fn locked_lamp_layer_rejects_drag_without_inserting_keys() {
        let mut app = lamp_editor();
        app.session.current_frame = 8;
        let key = q0s_format::v2::LayerKey::new(1, app.session.current_layer_id);
        app.state
            .project
            .layer_metadata
            .entry(key)
            .or_default()
            .locked = true;
        let before = app.state.project.clone();
        drag_lamp(&mut app, &Context::default(), 200., 250.);
        assert_eq!(app.state.project, before);
    }

    #[test]
    fn first_drag_on_a_held_frame_preserves_the_original_light_position() {
        let mut app = lamp_editor();
        let ctx = Context::default();
        app.session.current_frame = 8;
        drag_lamp(&mut app, &ctx, 200., 250.);
        assert!((lamp_x(&app, 0) - 200.).abs() < 0.01);
        assert!((lamp_x(&app, 8) - 250.).abs() < 0.01);
    }

    #[test]
    fn repeated_lamp_motion_keeps_bounds_and_library_warm() {
        let mut app = lamp_editor();
        let ctx = Context::default();
        let rev = (
            app.active_project_tab_id().unwrap_or(0),
            app.state.render_revision(),
        );
        let bounds = app
            .textures
            .runtime_bounds_cache(&app.state.project, Some(rev))
            .unwrap();
        let library = app.state.library_revision();
        drag_lamp(&mut app, &ctx, 200., 300.);
        assert!((lamp_x(&app, 0) - 300.).abs() < 0.01);
        assert_eq!(app.state.library_revision(), library);
        assert_eq!(app.state.render_revision(), rev.1);
        let cached = app.textures.cached_runtime_bounds(rev).unwrap();
        assert!(std::ptr::eq(bounds.as_ref(), cached));
        let lit = q0s_format::raster::frame_lighting_with(
            &app.state.project,
            1,
            0,
            &RuntimeSceneState::new(),
            Some(cached),
        )
        .unwrap();
        assert!((lit.lights[0].position[0] - 300.).abs() < 0.01);
    }

    #[test]
    #[ignore = "release timing of light dragging with unrelated vector assets"]
    fn profile_lamp_drag() {
        let mut app = lamp_editor();
        let ctx = Context::default();
        let q0s_format::v2::Asset::Vector(vector) = &app.state.project.assets[0] else {
            panic!()
        };
        let template = vector.clone();
        for asset_id in 2..=2001 {
            app.state.project.assets.push(q0s_format::v2::Asset::Vector(
                q0s_format::v2::VectorAsset {
                    asset_id,
                    ..template.clone()
                },
            ));
        }
        pointer(&mut app, &ctx, 200., None);
        pointer(&mut app, &ctx, 200., Some(true));
        pointer(&mut app, &ctx, 220., None);
        let mut times = Vec::new();
        for i in 0..115 {
            let x = 221. + i as f32;
            let start = std::time::Instant::now();
            pointer(&mut app, &ctx, x, None);
            let rev = (
                app.active_project_tab_id().unwrap_or(0),
                app.state.render_revision(),
            );
            let bounds = app
                .textures
                .runtime_bounds_cache(&app.state.project, Some(rev));
            let lit = q0s_format::raster::frame_lighting_with(
                &app.state.project,
                1,
                0,
                &RuntimeSceneState::new(),
                bounds.as_deref(),
            )
            .unwrap();
            assert!((lit.lights[0].position[0] - x).abs() < 0.01);
            if i >= 15 {
                times.push(start.elapsed().as_micros());
            }
        }
        times.sort_unstable();
        eprintln!("lamp drag us p50={} p95={}", times[50], times[95]);
    }

    #[test]
    fn a_first_light_gets_a_light_layer_on_top() {
        let mut project = project();
        ensure_light_layer(&mut project, 1);
        let setup = project.runtime.lighting.setup(1).unwrap();
        let layer_id = setup.layer_id.unwrap();
        let layers = &project.q0rgs[0].layers;
        assert_eq!(layers.last().unwrap().layer_id, layer_id);
        assert_eq!(layers.last().unwrap().name, LIGHT_LAYER);
        // A second time reuses it.
        ensure_light_layer(&mut project, 1);
        assert_eq!(project.q0rgs[0].layers.len(), 2);
    }

    #[test]
    fn a_light_follows_a_plain_selected_object_as_it_moves() {
        use q0s_format::v2::{
            Asset, Placement, PlacementFx, Target, Transform2D, Tween, VectorAsset,
        };
        let mut app = EditorApp::default();
        let mut project = project();
        project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 1,
            paths: vec![crate::sim_bake::polygon_path(&[
                [-10.0, -10.0],
                [10.0, -10.0],
                [10.0, 10.0],
                [-10.0, 10.0],
            ])],
            fill: Some(rgba(0, 0, 0)),
            stroke: None,
        }));
        let placed = |frame: u16, x: f32, tween: Tween| Placement {
            pivot: None,
            // No instance id yet, like most drawn objects.
            instance_id: 0,
            frame,
            target: Target::Asset(1),
            transform: Transform2D {
                tx: x,
                ty: 100.0,
                ..Transform2D::IDENTITY
            },
            tween,
            fx: PlacementFx::default(),
        };
        let layer = &mut project.q0rgs[0].layers[0];
        layer
            .placements
            .push(placed(0, 50.0, Tween::Linear { to_frame: 10 }));
        layer.ensure_explicit_keyframe(10);
        layer.push_placement(placed(10, 250.0, Tween::None));
        app.state.project = project;
        app.session.current_q0rg_id = 1;
        app.session.current_frame = 0;
        app.session.selection = crate::state::Selection::Placement {
            q0rg_id: 1,
            layer_id: 1,
            placement_idx: 0,
        };
        let instance_id = follow_target(&mut app, 1).expect("the object gets an id");
        assert_ne!(instance_id, 0);
        let setup = app.state.project.runtime.lighting.setup_mut(1);
        let mut light = Light::new(1, [0.0, -20.0]);
        light.follow = Some(instance_id);
        setup.lights.push(light);
        let at = |frame: u16| {
            q0s_format::raster::frame_lighting(
                &app.state.project,
                1,
                frame,
                &RuntimeSceneState::new(),
            )
            .unwrap()
            .lights[0]
                .position
        };
        assert_eq!(at(0), [50.0, 80.0]);
        assert_eq!(at(10), [250.0, 80.0]);
    }

    #[test]
    fn every_light_preset_shines() {
        for preset in &LIGHT_PRESETS {
            let mut light = Light::new(1, [100.0, 100.0]);
            (preset.apply)(&mut light);
            assert!(
                light.radius > 0.0 && light.intensity > 0.0,
                "{}",
                preset.name
            );
            let mut setup = LightSetup::new(1);
            setup.lights.push(light);
            let lit = setup.frame(0, 24, |_| None).unwrap();
            assert_eq!(lit.lights.len(), 1, "{}", preset.name);
        }
    }

    #[test]
    fn showing_a_keyed_light_plays_its_keys() {
        let mut light = Light::new(1, [0.0, 0.0]);
        light.set_key(0);
        light.position = [80.0, 0.0];
        light.set_key(8);
        let shown = on_frame(&light, 4);
        assert!((shown.position[0] - 40.0).abs() < 0.01);
    }

    #[test]
    fn a_light_rides_on_an_object_keyed_and_tweened_on_the_timeline() {
        let mut app = EditorApp::default();
        app.state.project = project();
        app.session.current_q0rg_id = 1;
        add_light(&mut app, 1);
        let light = app.state.project.runtime.lighting.setup(1).unwrap().lights[0].clone();
        let layer_id = own_layer(&app.state.project, 1, &light).expect("it has an object");
        let layer = app.state.project.q0rgs[0]
            .layers
            .iter()
            .find(|layer| layer.layer_id == layer_id)
            .unwrap();
        assert_eq!(layer.placements.len(), 1);
        assert_eq!(layer.placements[0].fx.opacity, 0.0, "never drawn");
        let centre = light_centre(&app.state.project, 1, &light, 0).unwrap();
        assert!((centre[0] - 200.0).abs() < 0.5 && (centre[1] - 150.0).abs() < 0.5);

        // A light keyed the old way moves onto keyframes of its own object,
        // eased between them as it was.
        let mut old = Light::new(9, [0.0, 0.0]);
        old.set_key(0);
        old.position = [100.0, 0.0];
        old.set_key(10);
        app.state
            .project
            .runtime
            .lighting
            .setup_mut(1)
            .lights
            .push(old);
        assert!(give_objects(&mut app, 1));
        let moved = app
            .state
            .project
            .runtime
            .lighting
            .setup(1)
            .unwrap()
            .light(9)
            .unwrap()
            .clone();
        assert!(own_layer(&app.state.project, 1, &moved).is_some());
        let at = |frame| light_centre(&app.state.project, 1, &moved, frame).unwrap();
        assert!((at(0)[0]).abs() < 0.5, "{:?}", at(0));
        assert!((at(5)[0] - 50.0).abs() < 1.0, "{:?}", at(5));
        assert!((at(10)[0] - 100.0).abs() < 0.5, "{:?}", at(10));
    }
}

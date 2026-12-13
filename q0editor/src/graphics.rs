//! Graphics in the editor: the library's graphics folders and the lean save.
//!
//! A graphic is a drawing the user never named or filed: shapes, strokes,
//! fills and text objects. The library shows each one in the graphics folder
//! of the timeline that uses it, hides the ones nothing uses, and saving
//! leaves those out of the file. They stay in the open project, so undo, the
//! clipboard and online rooms can still bring them back.

use std::collections::{BTreeSet, HashMap, HashSet};

use q0s_format::v2::{Asset, LayerKey, LibraryItemReference, ProjectV2, Q0rg, Target};

/// Internal prefix marking a stage Group q0rg. Groups are stored as ordinary
/// q0rgs so every renderer, exporter and player handles them natively, while
/// the editor hides them from the Library and prunes unused ones on save.
pub(crate) const GROUP_NAME_PREFIX: &str = "\u{1f}q0group";

/// Build the internal name for a stage group with `q0rg_id`.
pub(crate) fn group_name(q0rg_id: u16) -> String {
    format!("{GROUP_NAME_PREFIX}:{q0rg_id}")
}

/// Whether `name` identifies a stage group (never listed in the Library).
pub(crate) fn is_group_name(name: &str) -> bool {
    name == GROUP_NAME_PREFIX
        || name
            .strip_prefix(GROUP_NAME_PREFIX)
            .is_some_and(|rest| rest.starts_with(':'))
}

/// Whether `q0rg` is an internal stage group rather than a Library symbol.
pub(crate) fn is_group_q0rg(q0rg: &Q0rg) -> bool {
    is_group_name(&q0rg.name)
}

/// Whether `q0rg_id` refers to an internal stage group in `project`.
pub(crate) fn is_group_id(project: &ProjectV2, q0rg_id: u16) -> bool {
    project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        .is_some_and(is_group_q0rg)
}

/// Human-facing label for a q0rg (breadcrumbs, headers, inspectors).
pub(crate) fn display_q0rg_name(q0rg: &Q0rg) -> &str {
    if is_group_q0rg(q0rg) {
        "Group"
    } else {
        &q0rg.name
    }
}

/// Whether `q0rg_id` is currently referenced by any placement, rig or particle
/// emitter in `project`.
pub(crate) fn q0rg_is_referenced(project: &ProjectV2, q0rg_id: u16) -> bool {
    for q0rg in &project.q0rgs {
        for layer in &q0rg.layers {
            if layer
                .placements
                .iter()
                .any(|placement| placement.target == Target::Q0rg(q0rg_id))
            {
                return true;
            }
        }
    }
    for asset in &project.assets {
        if let Asset::Rig(rig) = asset {
            if rig
                .variants
                .iter()
                .flat_map(|variant| &variant.choices)
                .any(|choice| choice.target == Target::Q0rg(q0rg_id))
            {
                return true;
            }
        }
    }
    project.runtime.particles.emitters.iter().any(|emitter| {
        emitter.look == q0s_format::particles::ParticleLook::Item(Target::Q0rg(q0rg_id))
    })
}

/// Clone a stage group into a brand-new independent group `Q0rg` (recursively
/// cloning any nested stage groups while keeping Library symbols shared, and
/// duplicating plain drawings inside the group so editing one copy never
/// mutates another).
pub(crate) fn clone_group_q0rg(project: &mut ProjectV2, group_id: u16) -> Option<u16> {
    let mut visited = HashSet::new();
    clone_group_q0rg_inner(project, group_id, &mut visited)
}

fn clone_group_q0rg_inner(
    project: &mut ProjectV2,
    group_id: u16,
    visited: &mut HashSet<u16>,
) -> Option<u16> {
    if !visited.insert(group_id) {
        return None;
    }
    let source = project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == group_id && is_group_q0rg(q0rg))?
        .clone();
    let new_q0rg_id = project
        .q0rgs
        .iter()
        .map(|q0rg| q0rg.q0rg_id)
        .max()
        .unwrap_or(0)
        .checked_add(1)?;

    let mut cloned = source;
    cloned.q0rg_id = new_q0rg_id;
    cloned.name = group_name(new_q0rg_id);

    let mut cloned_assets: HashMap<u16, u16> = HashMap::new();
    let mut cloned_groups: HashMap<u16, u16> = HashMap::new();
    for layer in &mut cloned.layers {
        for placement in &mut layer.placements {
            match placement.target {
                Target::Asset(asset_id) if is_plain_drawing(project, asset_id) => {
                    let fresh_id = if let Some(&mapped) = cloned_assets.get(&asset_id) {
                        mapped
                    } else if let Some(new_id) = clone_plain_asset(project, asset_id) {
                        cloned_assets.insert(asset_id, new_id);
                        new_id
                    } else {
                        asset_id
                    };
                    placement.target = Target::Asset(fresh_id);
                }
                Target::Q0rg(child_id) if is_group_id(project, child_id) => {
                    let fresh_id = if let Some(&mapped) = cloned_groups.get(&child_id) {
                        mapped
                    } else if let Some(new_id) = clone_group_q0rg_inner(project, child_id, visited)
                    {
                        cloned_groups.insert(child_id, new_id);
                        new_id
                    } else {
                        child_id
                    };
                    placement.target = Target::Q0rg(fresh_id);
                }
                _ => {}
            }
        }
    }

    let copied_meta: Vec<(LayerKey, q0s_format::v2::LayerMetadata)> = project
        .layer_metadata
        .iter()
        .filter(|(key, _)| key.q0rg_id == group_id)
        .map(|(key, meta)| {
            (
                LayerKey {
                    q0rg_id: new_q0rg_id,
                    layer_id: key.layer_id,
                },
                *meta,
            )
        })
        .collect();
    for (key, meta) in copied_meta {
        project.layer_metadata.insert(key, meta);
    }

    let copied_parents: Vec<(LayerKey, u16)> = project
        .runtime
        .layer_parents
        .iter()
        .filter(|(key, _)| key.q0rg_id == group_id)
        .map(|(key, &parent)| {
            (
                LayerKey {
                    q0rg_id: new_q0rg_id,
                    layer_id: key.layer_id,
                },
                parent,
            )
        })
        .collect();
    for (key, parent) in copied_parents {
        project.runtime.layer_parents.insert(key, parent);
    }

    let copied_scripts: Vec<_> = project
        .runtime
        .frame_scripts
        .iter()
        .filter(|script| script.q0rg_id == group_id)
        .cloned()
        .map(|mut script| {
            script.q0rg_id = new_q0rg_id;
            script
        })
        .collect();
    project.runtime.frame_scripts.extend(copied_scripts);

    let copied_audio: Vec<_> = project
        .audio_clips
        .iter()
        .filter(|clip| clip.q0rg_id == group_id)
        .copied()
        .map(|mut clip| {
            clip.q0rg_id = new_q0rg_id;
            clip
        })
        .collect();
    project.audio_clips.extend(copied_audio);

    project.q0rgs.push(cloned);
    visited.remove(&group_id);
    Some(new_q0rg_id)
}

fn clone_plain_asset(project: &mut ProjectV2, asset_id: u16) -> Option<u16> {
    let source = project
        .assets
        .iter()
        .find(|asset| asset.id() == asset_id)?
        .clone();
    let new_id = project
        .assets
        .iter()
        .map(Asset::id)
        .max()
        .unwrap_or(0)
        .checked_add(1)?
        .max(1);
    let cloned = match source {
        Asset::Vector(mut vector) => {
            vector.asset_id = new_id;
            Asset::Vector(vector)
        }
        Asset::Raster(mut raster) => {
            raster.asset_id = new_id;
            Asset::Raster(raster)
        }
        _ => return None,
    };
    project.assets.push(cloned);
    if let Some(name) = project.asset_names.get(&asset_id).cloned() {
        project.asset_names.insert(new_id, name);
    }
    if let Some(appearance) = project.asset_appearances.get(&asset_id).cloned() {
        project.asset_appearances.insert(new_id, appearance);
    }
    Some(new_id)
}

/// Resolve each vector asset's owning non-group timeline so drawings inside
/// stage groups appear under their enclosing scene or symbol's Graphics folder
/// instead of creating a hidden-group folder.
pub(crate) fn resolve_graphics_owners(project: &ProjectV2) -> HashMap<u16, u16> {
    let mut owners = q0s_format::graphics::vector_owners(project);
    let group_ids: HashSet<u16> = project
        .q0rgs
        .iter()
        .filter(|q0rg| is_group_q0rg(q0rg))
        .map(|q0rg| q0rg.q0rg_id)
        .collect();
    if group_ids.is_empty() {
        return owners;
    }
    // Map each group to the first timeline that places it (non-group symbols
    // first, then scenes, then other groups so nested groups walk up).
    let mut parent_of: HashMap<u16, u16> = HashMap::new();
    let mut record_parents = |predicate: &dyn Fn(&Q0rg) -> bool| {
        for q0rg in &project.q0rgs {
            if !predicate(q0rg) {
                continue;
            }
            for placement in q0rg.layers.iter().flat_map(|layer| &layer.placements) {
                if let Target::Q0rg(child_id) = placement.target {
                    if group_ids.contains(&child_id) {
                        parent_of.entry(child_id).or_insert(q0rg.q0rg_id);
                    }
                }
            }
        }
    };
    record_parents(&|q| !is_group_q0rg(q) && !project.is_scene_root(q.q0rg_id));
    record_parents(&|q| !is_group_q0rg(q) && project.is_scene_root(q.q0rg_id));
    record_parents(&is_group_q0rg);

    for owner in owners.values_mut() {
        if !group_ids.contains(owner) {
            continue;
        }
        let mut cursor = *owner;
        let mut seen = HashSet::new();
        while group_ids.contains(&cursor) && seen.insert(cursor) {
            let Some(&parent) = parent_of.get(&cursor) else {
                cursor = project.meta.entry_q0rg_id;
                break;
            };
            cursor = parent;
        }
        *owner = cursor;
    }
    owners
}

/// Stage groups that nothing reachable from any scene or Library symbol uses.
pub(crate) fn unused_groups(project: &ProjectV2) -> Vec<u16> {
    let group_ids: HashSet<u16> = project
        .q0rgs
        .iter()
        .filter(|q0rg| is_group_q0rg(q0rg) && q0rg.q0rg_id != project.meta.entry_q0rg_id)
        .map(|q0rg| q0rg.q0rg_id)
        .collect();
    if group_ids.is_empty() {
        return Vec::new();
    }
    let mut children_of: HashMap<u16, Vec<u16>> = HashMap::new();
    for q0rg in &project.q0rgs {
        let mut children = Vec::new();
        for placement in q0rg.layers.iter().flat_map(|layer| &layer.placements) {
            if let Target::Q0rg(child_id) = placement.target {
                children.push(child_id);
            }
        }
        children_of.insert(q0rg.q0rg_id, children);
    }
    let mut reachable: HashSet<u16> = project
        .q0rgs
        .iter()
        .filter(|q0rg| !group_ids.contains(&q0rg.q0rg_id))
        .map(|q0rg| q0rg.q0rg_id)
        .collect();
    let mut queue: Vec<u16> = reachable.iter().copied().collect();
    for asset in &project.assets {
        if let Asset::Rig(rig) = asset {
            for choice in rig.variants.iter().flat_map(|variant| &variant.choices) {
                if let Target::Q0rg(id) = choice.target {
                    if reachable.insert(id) {
                        queue.push(id);
                    }
                }
            }
        }
    }
    for emitter in &project.runtime.particles.emitters {
        if let q0s_format::particles::ParticleLook::Item(Target::Q0rg(id)) = emitter.look {
            if reachable.insert(id) {
                queue.push(id);
            }
        }
    }
    while let Some(id) = queue.pop() {
        if let Some(children) = children_of.get(&id) {
            for &child in children {
                if reachable.insert(child) {
                    queue.push(child);
                }
            }
        }
    }
    let mut unused: Vec<u16> = group_ids
        .into_iter()
        .filter(|id| !reachable.contains(id))
        .collect();
    unused.sort_unstable();
    unused
}

fn drop_unused_groups(project: &mut ProjectV2) {
    let unused: HashSet<u16> = unused_groups(project).into_iter().collect();
    if unused.is_empty() {
        return;
    }
    project.q0rgs.retain(|q0rg| !unused.contains(&q0rg.q0rg_id));
    project
        .layer_metadata
        .retain(|key, _| !unused.contains(&key.q0rg_id));
    project
        .audio_clips
        .retain(|clip| !unused.contains(&clip.q0rg_id));
    let runtime = &mut project.runtime;
    runtime
        .layer_parents
        .retain(|key, _| !unused.contains(&key.q0rg_id));
    runtime.scene_cameras.retain(|id, _| !unused.contains(id));
    runtime
        .scenes
        .retain(|scene| !unused.contains(&scene.q0rg_id));
    runtime
        .frame_labels
        .retain(|key, _| !unused.contains(&key.q0rg_id));
    runtime
        .frame_scripts
        .retain(|script| !unused.contains(&script.q0rg_id));
    runtime
        .instance_names
        .retain(|key, _| !unused.contains(&key.q0rg_id));
    runtime
        .library_item_folders
        .retain(|item, _| !matches!(item, LibraryItemReference::Q0rg(id) if unused.contains(id)));
    runtime
        .physics
        .scenes
        .retain(|scene| !unused.contains(&scene.q0rg_id));
    runtime
        .physics
        .liquids
        .retain(|liquid| !unused.contains(&liquid.q0rg_id));
    runtime
        .physics
        .bodies
        .retain(|body| !unused.contains(&body.q0rg_id));
    runtime
        .physics
        .links
        .retain(|link| !unused.contains(&link.q0rg_id));
    runtime
        .particles
        .emitters
        .retain(|emitter| !unused.contains(&emitter.q0rg_id));
    runtime
        .lighting
        .setups
        .retain(|setup| !unused.contains(&setup.q0rg_id));
}

/// Whether a drawing with this name is still a plain graphic: no name, or a
/// text object's source. A drawing the user named is a library item they
/// chose to keep.
pub(crate) fn plain_name(name: Option<&str>) -> bool {
    name.is_none_or(|name| crate::text_tool::decode_source(name).is_some())
}

/// Whether asset `asset_id` is a plain drawing: a vector that is a graphic
/// whenever it is not filed in a library folder.
pub(crate) fn is_plain_drawing(project: &ProjectV2, asset_id: u16) -> bool {
    project.assets.iter().any(|asset| match asset {
        Asset::Vector(vector) => vector.asset_id == asset_id,
        // A raster layer's frames are its drawings, like raw vectors.
        Asset::Raster(raster) => raster.asset_id == asset_id,
        _ => false,
    }) && plain_name(project.asset_names.get(&asset_id).map(String::as_str))
}

/// Graphics nothing in `project` uses: the ones a save leaves out.
pub(crate) fn unused(project: &ProjectV2) -> Vec<u16> {
    q0s_format::graphics::unused_graphics(project, plain_name)
}

/// `project` as it is written to disk: without unused stage groups or unused
/// graphics. None when there are none, so the caller writes `project` itself.
pub(crate) fn lean_for_save(project: &ProjectV2) -> Option<ProjectV2> {
    if unused_groups(project).is_empty() && unused(project).is_empty() {
        return None;
    }
    let mut lean = project.clone();
    drop_unused_groups(&mut lean);
    q0s_format::graphics::drop_unused_graphics(&mut lean, plain_name);
    Some(lean)
}

/// The graphics folders of the timelines in `q0rg_ids`, in the order the
/// library lists them: scenes first, in scene order, then symbols by name.
/// Each is named after its scene, or its symbol.
pub(crate) fn folders<'a>(
    project: &ProjectV2,
    q0rg_ids: impl IntoIterator<Item = &'a u16>,
) -> Vec<(u16, String)> {
    let scenes = project.scenes();
    let names: HashMap<u16, &str> = project
        .q0rgs
        .iter()
        .map(|q0rg| (q0rg.q0rg_id, display_q0rg_name(q0rg)))
        .collect();
    let ids: BTreeSet<u16> = q0rg_ids.into_iter().copied().collect();
    let mut folders: Vec<(Option<usize>, String, u16)> = ids
        .into_iter()
        .map(|id| {
            let scene = scenes.iter().position(|scene| scene.q0rg_id == id);
            let name = match scene {
                Some(index) => scenes[index].name.clone(),
                None => names
                    .get(&id)
                    .filter(|name| !name.trim().is_empty())
                    .map_or_else(|| format!("q0rg {id}"), |name| name.to_string()),
            };
            (scene, name, id)
        })
        .collect();
    folders.sort_by_cached_key(|(scene, name, id)| {
        (scene.is_none(), *scene, name.to_lowercase(), *id)
    });
    folders
        .into_iter()
        .map(|(_, name, id)| (id, name))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use q0s_format::v2::{
        Anchor, LibraryItemReference, Path, Placement, Q0rg, Rgba, Target, Transform2D, Tween,
        Vec2, VectorAsset,
    };

    fn square(asset_id: u16) -> Asset {
        let corner = |x: f32, y: f32| Anchor {
            point: Vec2::new(x, y),
            in_handle: None,
            out_handle: None,
        };
        Asset::Vector(VectorAsset {
            asset_id,
            paths: vec![Path {
                anchors: vec![
                    corner(0.0, 0.0),
                    corner(10.0, 0.0),
                    corner(10.0, 10.0),
                    corner(0.0, 10.0),
                ],
                closed: true,
            }],
            fill: Some(Rgba {
                r: 200,
                g: 40,
                b: 40,
                a: 255,
            }),
            stroke: None,
        })
    }

    fn place(project: &mut ProjectV2, q0rg_index: usize, target: Target) {
        project.q0rgs[q0rg_index].layers[0].push_placement(Placement {
            instance_id: 0,
            frame: 0,
            target,
            transform: Transform2D::IDENTITY,
            pivot: None,
            tween: Tween::None,
            fx: Default::default(),
        });
    }

    /// The Stage with one symbol on it; vector 1 on the Stage, vector 2 in
    /// the symbol, vector 3 drawn and then deleted.
    fn project() -> ProjectV2 {
        let mut project = crate::state::default_project();
        let mut symbol: Q0rg = project.q0rgs[0].clone();
        symbol.q0rg_id = 2;
        symbol.name = "Hero".into();
        for layer in &mut symbol.layers {
            layer.placements.clear();
        }
        project.q0rgs.push(symbol);
        project.assets.extend([square(1), square(2), square(3)]);
        place(&mut project, 0, Target::Asset(1));
        place(&mut project, 0, Target::Q0rg(2));
        place(&mut project, 1, Target::Asset(2));
        q0s_format::v2::validate(&project).expect("test project is valid");
        project
    }

    #[test]
    fn named_and_filed_drawings_are_kept() {
        let mut project = project();
        project.asset_names.insert(1, "Logo".into());
        project
            .asset_names
            .insert(2, crate::text_tool::encode_source("hi", 24.0));
        project.runtime.library_folders.push("Props".into());
        project
            .runtime
            .library_item_folders
            .insert(LibraryItemReference::Asset(3), "Props".into());
        assert!(!is_plain_drawing(&project, 1), "a named drawing is kept");
        assert!(is_plain_drawing(&project, 2), "text objects are graphics");
        assert!(is_plain_drawing(&project, 3), "unnamed, so plain");
        assert!(!is_plain_drawing(&project, 99), "missing assets are not");
        // Unplace everything: only drawing 2 is unnamed, unfiled and unused.
        for q0rg in &mut project.q0rgs {
            for layer in &mut q0rg.layers {
                layer
                    .placements
                    .retain(|placement| !matches!(placement.target, Target::Asset(_)));
            }
        }
        assert_eq!(unused(&project), vec![2]);
    }

    #[test]
    fn the_lean_save_drops_only_unused_graphics() {
        let project = project();
        assert_eq!(unused(&project), vec![3]);
        let lean = lean_for_save(&project).expect("one graphic is unused");
        let ids: Vec<u16> = lean.assets.iter().map(Asset::id).collect();
        assert_eq!(ids, vec![1, 2]);
        q0s_format::v2::validate(&lean).expect("the lean project is valid");
        // The open project keeps everything, so undo can still use it.
        assert_eq!(project.assets.len(), 3);

        let mut nothing_unused = project.clone();
        place(&mut nothing_unused, 0, Target::Asset(3));
        assert!(lean_for_save(&nothing_unused).is_none());
    }

    #[test]
    fn saving_leaves_unused_graphics_out_and_undo_brings_them_back() {
        let dir = std::env::temp_dir().join(format!(
            "q0editor-graphics-save-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("make test directory");
        let path = dir.join("lean.q1s");

        let mut open = project();
        place(&mut open, 0, Target::Asset(3));
        let mut history = crate::state::History::new();
        history.snapshot(&open);
        // Delete the last use of drawing 3.
        open.q0rgs[0].layers[0]
            .placements
            .retain(|placement| placement.target != Target::Asset(3));

        crate::file_io::save_project(&path, &open).expect("save");
        let saved = crate::file_io::load_project(&path).expect("load");
        assert!(saved.assets.iter().all(|asset| asset.id() != 3));
        assert!(saved.assets.iter().any(|asset| asset.id() == 2));
        assert!(open.assets.iter().any(|asset| asset.id() == 3));

        let open = history.pop_undo(open, |_, _| {}).expect("undo");
        assert!(open.q0rgs[0].layers[0]
            .placements
            .iter()
            .any(|placement| placement.target == Target::Asset(3)));
        crate::file_io::save_project(&path, &open).expect("save again");
        let saved = crate::file_io::load_project(&path).expect("load again");
        assert!(saved.assets.iter().any(|asset| asset.id() == 3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn graphics_folders_list_scenes_first_then_symbols_by_name() {
        let mut project = project();
        let mut walk = project.q0rgs[1].clone();
        walk.q0rg_id = 3;
        walk.name = "arm".into();
        project.q0rgs.push(walk);
        let folders = folders(&project, &[3, 2, 1, 2]);
        assert_eq!(
            folders,
            vec![
                (1, project.scenes()[0].name.clone()),
                (3, "arm".to_string()),
                (2, "Hero".to_string()),
            ]
        );
    }

    #[test]
    fn drawings_belong_to_the_symbol_that_uses_them() {
        let mut project = project();
        // Drawing 2 is also placed on the Stage; the symbol still owns it.
        place(&mut project, 0, Target::Asset(2));
        let owners = q0s_format::graphics::vector_owners(&project);
        assert_eq!(owners.get(&1), Some(&1));
        assert_eq!(owners.get(&2), Some(&2));
        assert_eq!(owners.get(&3), None);
    }

    #[test]
    fn stage_groups_hide_from_library_clone_independently_and_prune_on_save() {
        use crate::app::{Action, EditorApp};
        use crate::hotkeys::{ShortcutChord, ShortcutCommand, ShortcutKey};
        use crate::state::Selection;

        // Verify Shift+Ctrl+G default binding.
        assert_eq!(
            ShortcutCommand::GroupSelection.default_shortcuts(),
            vec![ShortcutChord::cmd_shift(ShortcutKey::G)]
        );

        let mut app = EditorApp::default();
        app.state.project = project();
        let ctx = egui::Context::default();
        app.session.current_q0rg_id = 1;
        app.session.current_layer_id = 1;
        app.session.current_frame = 0;
        app.session.selection = Selection::Placement {
            q0rg_id: 1,
            layer_id: 1,
            placement_idx: 0,
        };

        app.handle(&ctx, Action::GroupSelection);

        let group_id = match app.session.selection {
            Selection::Placement {
                q0rg_id: 1,
                layer_id: 1,
                placement_idx,
            } => match app.state.project.q0rgs[0].layers[0].placements[placement_idx].target {
                Target::Q0rg(id) => id,
                other => panic!("expected group target, got {other:?}"),
            },
            other => panic!("expected placement selection, got {other:?}"),
        };
        assert!(is_group_id(&app.state.project, group_id));
        let group_q0rg = app
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == group_id)
            .expect("group q0rg exists");
        assert_eq!(display_q0rg_name(group_q0rg), "Group");

        // Drawings inside the group roll up to the enclosing Stage timeline.
        let owners = resolve_graphics_owners(&app.state.project);
        assert_eq!(owners.get(&1), Some(&1));

        // Round-trips cleanly through q1s wire format.
        let bytes = q0s_format::v2::write_packed(&app.state.project).expect("write q1s");
        let parsed = q0s_format::v2::parse(&bytes).expect("read q1s");
        assert!(is_group_id(&parsed, group_id));

        // Duplicating a group creates an independent group copy with its own plain vector.
        app.handle(&ctx, Action::DuplicateSelection);
        let dup_group_id = match app.session.selection {
            Selection::Placement {
                q0rg_id: 1,
                layer_id: 1,
                placement_idx,
            } => match app.state.project.q0rgs[0].layers[0].placements[placement_idx].target {
                Target::Q0rg(id) => id,
                other => panic!("expected duplicated group target, got {other:?}"),
            },
            other => panic!("expected duplicated placement selection, got {other:?}"),
        };
        assert_ne!(
            dup_group_id, group_id,
            "duplicate group must get a fresh id"
        );
        assert!(is_group_id(&app.state.project, dup_group_id));
        let orig_asset = app
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == group_id)
            .unwrap()
            .layers[0]
            .placements[0]
            .target;
        let dup_asset = app
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == dup_group_id)
            .unwrap()
            .layers[0]
            .placements[0]
            .target;
        assert_ne!(
            orig_asset, dup_asset,
            "duplicated group should clone plain drawings independently"
        );

        // Break Apart ungroups the duplicated group, and lean_for_save prunes it.
        app.handle(&ctx, Action::BreakApartSelection);
        assert!(unused_groups(&app.state.project).contains(&dup_group_id));
        assert!(!unused_groups(&app.state.project).contains(&group_id));
        let lean = lean_for_save(&app.state.project).expect("lean save drops unused group");
        assert!(lean.q0rgs.iter().all(|q| q.q0rg_id != dup_group_id));
        assert!(lean.q0rgs.iter().any(|q| q.q0rg_id == group_id));
        q0s_format::v2::validate(&lean).expect("lean project validates");
    }
}

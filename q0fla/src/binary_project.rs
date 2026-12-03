use super::*;
use archive::{Archive, Kind};
use q0s_format::v2::{Asset, BitmapAsset, LayerKey, LayerKind, LayerMetadata};

pub(super) fn import(path: &Path) -> Result<ImportedProject, ImportError> {
    let mut compound = CompoundFile::open(File::open(path)?).map_err(|error| {
        ImportError::Invalid(format!("legacy FLA compound container is damaged: {error}"))
    })?;
    let streams = compound
        .walk()
        .filter(|entry| entry.is_stream())
        .map(|entry| StreamInfo {
            name: entry
                .path()
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_owned(),
            path: entry.path().to_owned(),
            len: entry.len(),
        })
        .collect::<Vec<_>>();
    let contents = streams
        .iter()
        .find(|stream| stream.name.eq_ignore_ascii_case("Contents"))
        .map(|stream| read_stream(&mut compound, stream))
        .transpose()?
        .unwrap_or_default();
    let metadata = read_legacy_metadata(&contents);
    let mut pages = streams
        .iter()
        .filter_map(|s| numbered_stream(&s.name, "Page ").map(|n| (n, s)))
        .collect::<Vec<_>>();
    let mut symbols = streams
        .iter()
        .filter_map(|s| numbered_stream(&s.name, "Symbol ").map(|n| (n, s)))
        .collect::<Vec<_>>();
    pages.sort_by_key(|(n, _)| *n);
    symbols.sort_by_key(|(n, _)| *n);
    if pages.is_empty() || pages.len() + symbols.len() >= usize::from(u16::MAX) {
        return Err(ImportError::Invalid(
            "legacy FLA has no scene or too many library symbols".into(),
        ));
    }
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("untitled")
        .to_string();
    let mut project = ProjectV2 {
        meta: ProjectMeta {
            name,
            fps: metadata.fps,
            stage_width: metadata.width,
            stage_height: metadata.height,
            background_color: metadata.background,
            entry_q0rg_id: 1,
        },
        assets: Vec::new(),
        asset_names: HashMap::new(),
        asset_appearances: HashMap::new(),
        layer_metadata: HashMap::new(),
        audio_clips: Vec::new(),
        runtime: ProjectRuntimeData::default(),
        q0rgs: Vec::new(),
    };
    let mut symbol_ids = BTreeMap::new();
    let mut next_q0rg = 1_u16;
    for (i, (number, _)) in pages.iter().enumerate() {
        let name = metadata
            .names
            .scenes
            .get(number)
            .cloned()
            .unwrap_or_else(|| format!("Scene {}", i + 1));
        project.q0rgs.push(Q0rg {
            q0rg_id: next_q0rg,
            name: name.clone(),
            frame_count: 1,
            script: String::new(),
            layers: Vec::new(),
        });
        project.runtime.scenes.push(ProjectScene {
            scene_id: (i + 1) as u16,
            q0rg_id: next_q0rg,
            name,
        });
        next_q0rg += 1;
    }
    for (number, _) in &symbols {
        let name = metadata
            .names
            .symbols
            .get(number)
            .cloned()
            .unwrap_or_else(|| format!("Symbol {number}"));
        let normalized = name.replace('\\', "/");
        if let Some((folder, _)) = normalized.rsplit_once('/') {
            if let Some(folder) = xfl_content::ensure_library_folder_paths(&mut project, folder) {
                project.runtime.library_item_folders.insert(
                    q0s_format::v2::LibraryItemReference::Q0rg(next_q0rg),
                    folder,
                );
            }
        }
        let name = normalized
            .rsplit('/')
            .next()
            .unwrap_or(&normalized)
            .to_owned();
        symbol_ids.insert(*number, next_q0rg);
        project.q0rgs.push(Q0rg {
            q0rg_id: next_q0rg,
            name,
            frame_count: 1,
            script: String::new(),
            layers: Vec::new(),
        });
        next_q0rg += 1;
    }
    project.runtime.library_folders.sort();
    project.runtime.library_folders.dedup();
    let mut warnings = Vec::new();
    let mut pending_text = Vec::new();
    let mut next_asset = 1_u16;
    let mut bitmaps = HashMap::new();
    for stream in &streams {
        let Some(number) = numbered_stream(&stream.name, "Media ") else {
            continue;
        };
        let bytes = read_stream(&mut compound, stream)?;
        if !matches!(bytes.get(..2), Some([3, 3] | [3, 5])) {
            continue;
        }
        match xfl_content::decode_lossless_bitmap_dat(&bytes) {
            Ok((width, height, rgba)) => {
                let id = next_asset;
                next_asset = next_asset
                    .checked_add(1)
                    .ok_or_else(|| ImportError::Invalid("asset id overflow".into()))?;
                project.assets.push(Asset::Bitmap(BitmapAsset {
                    asset_id: id,
                    width,
                    height,
                    rgba: rgba.into(),
                }));
                project.asset_names.insert(id, stream.name.clone());
                bitmaps.insert(number, id);
            }
            Err(error) => warnings.push(format!("{}: {error}", stream.name)),
        }
    }
    let owners = pages
        .iter()
        .enumerate()
        .map(|(i, (_, s))| ((i + 1) as u16, *s))
        .chain(symbols.iter().map(|(n, s)| (symbol_ids[n], *s)))
        .collect::<Vec<_>>();
    for (q0rg_id, stream) in owners {
        let bytes = read_stream(&mut compound, stream)?;
        let owner = project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == q0rg_id)
            .map(|q| q.name.clone())
            .unwrap_or_default();
        match archive::parse(&bytes) {
            Ok(archive) => {
                warnings.extend(archive.warnings.iter().map(|w| format!("{owner}: {w}")));
                let mut converter = Converter {
                    archive: &archive,
                    project: &mut project,
                    symbols: &symbol_ids,
                    bitmaps: &bitmaps,
                    next_asset: &mut next_asset,
                    next_q0rg: &mut next_q0rg,
                    warnings: &mut warnings,
                    pending_text: &mut pending_text,
                    owner: &owner,
                    targets: HashMap::new(),
                };
                converter.timeline(q0rg_id)?;
            }
            Err(error) => {
                warnings.push(format!(
                    "{owner}: {error}; this stream uses static vector recovery"
                ));
                let recovered = recover_shapes(
                    &bytes,
                    MAX_BINARY_SHAPES.saturating_sub(project.assets.len()),
                );
                let mut layer = empty_layer(1, "Recovered artwork");
                add_shapes_to_layer(
                    recovered,
                    0,
                    &owner,
                    &mut layer,
                    &mut project,
                    &mut next_asset,
                    &mut warnings,
                )?;
                project
                    .q0rgs
                    .iter_mut()
                    .find(|q| q.q0rg_id == q0rg_id)
                    .expect("allocated stream")
                    .layers = vec![layer];
            }
        }
    }
    // All library frame counts are now known, including forward references.
    let lengths = project
        .q0rgs
        .iter()
        .map(|q| (q.q0rg_id, q.frame_count))
        .collect::<HashMap<_, _>>();
    for q in &mut project.q0rgs {
        for layer in &mut q.layers {
            for placement in &mut layer.placements {
                if let Target::Q0rg(id) = placement.target {
                    let max = lengths[&id].saturating_sub(1);
                    placement.fx.q0rg_playback.first_frame =
                        placement.fx.q0rg_playback.first_frame.min(max);
                    placement.fx.q0rg_playback.single_frame =
                        placement.fx.q0rg_playback.single_frame.min(max);
                    let playback = &mut placement.fx.q0rg_playback;
                    if !matches!(
                        playback.mode,
                        q0s_format::v2::Q0rgPlaybackMode::SingleFrame
                            | q0s_format::v2::Q0rgPlaybackMode::Manual
                    ) {
                        playback.set_range(
                            playback.first_frame,
                            playback.last_frame.unwrap_or(max),
                            max.saturating_add(1),
                        );
                    }
                }
            }
        }
    }
    warnings.sort();
    warnings.dedup();
    q0s_format::v2::assign_missing_instance_ids(&mut project)
        .map_err(|e| ImportError::Invalid(e.to_string()))?;
    q0s_format::v2::validate(&project).map_err(|error| {
        ImportError::Invalid(format!("converted q1s model failed validation: {error}"))
    })?;
    let imported_layers = project.q0rgs.iter().map(|q| q.layers.len()).sum();
    let imported_keyframes = project
        .q0rgs
        .iter()
        .flat_map(|q| &q.layers)
        .map(|l| l.keyframe_frames().len())
        .sum();
    Ok(ImportedProject {
        project,
        pending_text,
        report: ImportReport {
            source_kind: "legacy binary fla".into(),
            imported_layers,
            imported_keyframes,
            warnings,
        },
    })
}

struct Converter<'a> {
    archive: &'a Archive,
    project: &'a mut ProjectV2,
    symbols: &'a BTreeMap<u32, u16>,
    bitmaps: &'a HashMap<u32, u16>,
    next_asset: &'a mut u16,
    next_q0rg: &'a mut u16,
    warnings: &'a mut Vec<String>,
    pending_text: &'a mut Vec<crate::PendingText>,
    owner: &'a str,
    /// What each node became, and the matrix its placement adds on top of
    /// its parent's.
    targets: HashMap<usize, (Vec<Target>, Affine)>,
}

impl Converter<'_> {
    fn shape_targets(&mut self, shape: &RawShape) -> Result<Vec<Target>, ImportError> {
        let bitmaps = self.bitmaps;
        xfl_content::shape_targets(
            shape,
            self.owner,
            self.project,
            self.next_asset,
            self.next_q0rg,
            self.warnings,
            &|fill| match fill {
                RawFillStyle::Bitmap { reference, .. } => bitmaps.get(reference).copied(),
                _ => None,
            },
        )
    }

    fn allocate_group(&mut self) -> Result<u16, ImportError> {
        let id = *self.next_q0rg;
        *self.next_q0rg = id
            .checked_add(1)
            .ok_or_else(|| ImportError::Invalid("legacy groups exceed q0rg id space".into()))?;
        Ok(id)
    }

    fn timeline(&mut self, q0rg_id: u16) -> Result<(), ImportError> {
        let root = &self.archive.nodes[self.archive.root];
        let mut layer_ids = root
            .children
            .iter()
            .copied()
            .filter(|id| matches!(self.archive.nodes[*id].kind, Kind::Layer(_)))
            .collect::<Vec<_>>();
        // Parent references can deserialize a folder/mask before it appears in
        // the page's child list. Retain those layer nodes as real timeline rows.
        for (id, node) in self.archive.nodes.iter().enumerate() {
            if matches!(node.kind, Kind::Layer(_)) && !layer_ids.contains(&id) {
                layer_ids.push(id);
            }
        }
        let model_ids = layer_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (*id, (i + 1) as u16))
            .collect::<HashMap<_, _>>();
        let mut layers = Vec::new();
        let mut length = 1_u16;
        for node_id in layer_ids {
            let Kind::Layer(info) = &self.archive.nodes[node_id].kind else {
                unreachable!()
            };
            let layer_id = model_ids[&node_id];
            let mut layer = empty_layer(layer_id, &info.name);
            let metadata = LayerMetadata {
                kind: match info.kind {
                    3 => LayerKind::Folder,
                    4 => LayerKind::Mask,
                    _ => LayerKind::Normal,
                },
                locked: info.locked,
                hidden: info.hidden,
                mask_preview: info.kind == 4 && info.locked,
                // A masked layer points at its mask; it sits in the folder
                // its mask sits in.
                parent_folder_id: info
                    .parent
                    .and_then(|parent| match &self.archive.nodes[parent].kind {
                        Kind::Layer(mask) if mask.kind == 4 => mask.parent,
                        _ => Some(parent),
                    })
                    .filter(|parent| matches!(&self.archive.nodes[*parent].kind, Kind::Layer(info) if info.kind == 3))
                    .and_then(|parent| model_ids.get(&parent).copied()),
                mask_layer_id: info
                    .parent
                    .filter(|parent| matches!(&self.archive.nodes[*parent].kind, Kind::Layer(info) if info.kind == 4))
                    .and_then(|parent| model_ids.get(&parent).copied()),
                ..Default::default()
            };
            if metadata != LayerMetadata::default() {
                self.project
                    .layer_metadata
                    .insert(LayerKey::new(q0rg_id, layer_id), metadata);
            }
            let mut frame = 0_u16;
            if info.kind == 3 {
                layer.explicit_keyframes.clear();
                layer.timeline_frame_count = Some(0);
                layers.push(layer);
                continue;
            }
            for child in self.archive.nodes[node_id].children.clone() {
                let Kind::Frame { span } = self.archive.nodes[child].kind else {
                    continue;
                };
                if span == 0
                    && self.archive.nodes[child].shape.is_none()
                    && self.archive.nodes[child].children.is_empty()
                {
                    continue;
                }
                layer.ensure_explicit_keyframe(frame);
                if info.kind != 3 {
                    self.frame_content(child, frame, &mut layer)?;
                }
                frame = frame.checked_add(span).ok_or_else(|| {
                    ImportError::Invalid(format!(
                        "{}: layer timeline exceeds q1s frame range",
                        self.owner
                    ))
                })?;
            }
            length = length.max(frame);
            layer.timeline_frame_count = Some(frame.max(1));
            layers.push(layer);
        }
        if layers.is_empty() {
            layers.push(empty_layer(1, "Artwork"));
        }
        // Binary FLA stores bottom layers first, matching q1s paint order.
        let q = self
            .project
            .q0rgs
            .iter_mut()
            .find(|q| q.q0rg_id == q0rg_id)
            .expect("allocated timeline");
        q.frame_count = length;
        q.layers = layers;
        crate::normalize_folder_layer_order(q, &self.project.layer_metadata);
        Ok(())
    }

    fn frame_content(
        &mut self,
        id: usize,
        frame: u16,
        layer: &mut Layer,
    ) -> Result<(), ImportError> {
        let node = &self.archive.nodes[id];
        // A frame's own shape is its raw artwork; grouped/display children are
        // separate depth entries. Neither the frame nor groups discard children.
        if let Some(shape) = &node.shape {
            let mut shape = shape.clone();
            shape.affine = node.affine;
            for target in self.shape_targets(&shape)? {
                layer.push_placement(Placement {
                    pivot: None,
                    instance_id: 0,
                    frame,
                    target,
                    transform: Transform2D::IDENTITY,
                    tween: Tween::None,
                    fx: PlacementFx::default(),
                });
            }
        }
        for child in node.children.clone() {
            self.place(child, frame, layer, node.affine, 0)?;
        }
        Ok(())
    }

    fn place(
        &mut self,
        id: usize,
        frame: u16,
        layer: &mut Layer,
        parent: Affine,
        depth: usize,
    ) -> Result<(), ImportError> {
        if depth > 256 {
            return Err(ImportError::Invalid(
                "legacy group nesting exceeds limit".into(),
            ));
        }
        let node = &self.archive.nodes[id];
        let (targets, own) = if let Some(cached) = self.targets.get(&id) {
            cached.clone()
        } else {
            let mut targets = Vec::new();
            let mut own = node.affine;
            match &node.kind {
                Kind::Symbol { reference, .. } => {
                    if let Some(id) = self.symbols.get(reference) {
                        targets.push(Target::Q0rg(*id));
                    } else {
                        self.warnings.push(format!(
                            "{}: missing library Symbol {reference}",
                            self.owner
                        ));
                    }
                }
                Kind::Bitmap { reference } => {
                    if let Some(id) = self.bitmaps.get(reference) {
                        targets.push(Target::Asset(*id));
                    } else {
                        self.warnings
                            .push(format!("{}: missing bitmap Media {reference}", self.owner));
                    }
                }
                Kind::Text(text) => {
                    if let Some(id) = xfl_content::text_asset(
                        text,
                        self.owner,
                        self.project,
                        self.next_asset,
                        self.warnings,
                        self.pending_text,
                    )? {
                        targets.push(Target::Asset(id));
                    }
                }
                _ => {
                    if let Some(shape) = &node.shape {
                        if xfl_content::affine_to_transform(node.affine).is_some() {
                            let mut baked = shape.clone();
                            baked.affine = Affine::compose(node.affine, shape.affine);
                            targets.extend(self.shape_targets(&baked)?);
                        } else {
                            self.warnings.push(format!(
                                "{}: degenerate group artwork transform was skipped",
                                self.owner
                            ));
                        }
                    }
                    if !node.children.is_empty() {
                        // Like Animate's XFL groups, a group's matrix is kept
                        // for reference: moving a group moves its members'
                        // own matrices too. Only the group's own artwork is
                        // drawn through it (already baked above).
                        let group_id = self.allocate_group()?;
                        let mut group = empty_layer(1, "Artwork");
                        for target in targets {
                            group.push_placement(Placement {
                                pivot: None,
                                instance_id: 0,
                                frame: 0,
                                target,
                                transform: Transform2D::IDENTITY,
                                tween: Tween::None,
                                fx: PlacementFx::default(),
                            });
                        }
                        for child in node.children.clone() {
                            self.place(child, 0, &mut group, Affine::IDENTITY, depth + 1)?;
                        }
                        self.project.q0rgs.push(Q0rg {
                            q0rg_id: group_id,
                            name: format!("{} / Group {group_id}", self.owner),
                            frame_count: 1,
                            script: String::new(),
                            layers: vec![group],
                        });
                        targets = vec![Target::Q0rg(group_id)];
                        own = Affine::IDENTITY;
                    } else if node.shape.is_some() {
                        own = Affine::IDENTITY;
                    }
                }
            }
            self.targets.insert(id, (targets.clone(), own));
            (targets, own)
        };
        if targets.is_empty() {
            return Ok(());
        }
        let Some(transform) = xfl_content::affine_to_transform(Affine::compose(parent, own)) else {
            self.warnings.push(format!(
                "{}: degenerate display-object transform was skipped",
                self.owner
            ));
            return Ok(());
        };
        for target in targets {
            let mut fx = PlacementFx::default();
            if let Kind::Symbol {
                first_frame,
                mode,
                opacity,
                tint,
                ..
            } = node.kind
            {
                fx.q0rg_playback.placement_relative = true;
                fx.q0rg_playback.first_frame = first_frame;
                fx.q0rg_playback.single_frame = first_frame;
                fx.q0rg_playback.mode = mode;
                fx.opacity = opacity;
                fx.tint = tint;
            }
            layer.push_placement(Placement {
                pivot: None,
                instance_id: 0,
                frame,
                target,
                transform,
                tween: Tween::None,
                fx,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use archive::Node;

    fn moved(tx: f32, ty: f32) -> Affine {
        Affine {
            tx,
            ty,
            ..Affine::IDENTITY
        }
    }

    #[test]
    fn a_group_matrix_is_not_applied_on_top_of_its_members() {
        // A group copied across the stage: Flash moved the member and kept
        // the move on the group as well.
        let archive = Archive {
            nodes: vec![
                Node {
                    kind: Kind::Shape,
                    children: vec![1],
                    affine: moved(-734.5, 218.2),
                    shape: None,
                },
                Node {
                    kind: Kind::Symbol {
                        reference: 7,
                        first_frame: 0,
                        mode: q0s_format::v2::Q0rgPlaybackMode::Loop,
                        opacity: 1.0,
                        tint: None,
                    },
                    children: Vec::new(),
                    affine: moved(79.8, 241.4),
                    shape: None,
                },
            ],
            root: 0,
            warnings: Vec::new(),
        };
        let mut project = ProjectV2 {
            meta: ProjectMeta {
                name: "groups".into(),
                fps: 24,
                stage_width: 550,
                stage_height: 400,
                background_color: Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: Vec::new(),
            asset_names: HashMap::new(),
            asset_appearances: HashMap::new(),
            layer_metadata: HashMap::new(),
            audio_clips: Vec::new(),
            runtime: ProjectRuntimeData::default(),
            q0rgs: Vec::new(),
        };
        let symbols = BTreeMap::from([(7, 2)]);
        let bitmaps = HashMap::new();
        let (mut next_asset, mut next_q0rg) = (1, 3);
        let (mut warnings, mut pending_text) = (Vec::new(), Vec::new());
        let mut converter = Converter {
            archive: &archive,
            project: &mut project,
            symbols: &symbols,
            bitmaps: &bitmaps,
            next_asset: &mut next_asset,
            next_q0rg: &mut next_q0rg,
            warnings: &mut warnings,
            pending_text: &mut pending_text,
            owner: "Scene 1",
            targets: HashMap::new(),
        };
        let mut layer = empty_layer(1, "art");
        converter
            .place(0, 0, &mut layer, Affine::IDENTITY, 0)
            .unwrap();
        let group = &layer.placements[0];
        assert_eq!((group.transform.tx, group.transform.ty), (0.0, 0.0));
        let Target::Q0rg(group_id) = group.target else {
            panic!("the group becomes a q0rg");
        };
        let group = project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == group_id)
            .unwrap();
        let member = &group.layers[0].placements[0];
        assert_eq!(member.target, Target::Q0rg(2));
        assert_eq!(
            (member.transform.tx, member.transform.ty),
            (79.8, 241.4),
            "the member lands where Flash shows it"
        );
    }

    #[test]
    fn empty_zero_span_leading_frame_does_not_shift_timeline() {
        let archive = Archive {
            nodes: vec![
                Node {
                    kind: Kind::Page,
                    children: vec![1],
                    affine: Affine::IDENTITY,
                    shape: None,
                },
                Node {
                    kind: Kind::Layer(archive::LayerInfo {
                        name: "Items".into(),
                        kind: 0,
                        locked: false,
                        hidden: false,
                        parent: None,
                    }),
                    children: vec![2, 3, 4],
                    affine: Affine::IDENTITY,
                    shape: None,
                },
                Node {
                    kind: Kind::Frame { span: 0 },
                    children: Vec::new(),
                    affine: Affine::IDENTITY,
                    shape: None,
                },
                Node {
                    kind: Kind::Frame { span: 2 },
                    children: vec![5],
                    affine: Affine::IDENTITY,
                    shape: None,
                },
                Node {
                    kind: Kind::Frame { span: 3 },
                    children: vec![6],
                    affine: Affine::IDENTITY,
                    shape: None,
                },
                Node {
                    kind: Kind::Symbol {
                        reference: 1,
                        first_frame: 0,
                        mode: q0s_format::v2::Q0rgPlaybackMode::Loop,
                        opacity: 1.0,
                        tint: None,
                    },
                    children: Vec::new(),
                    affine: Affine::IDENTITY,
                    shape: None,
                },
                Node {
                    kind: Kind::Symbol {
                        reference: 2,
                        first_frame: 0,
                        mode: q0s_format::v2::Q0rgPlaybackMode::Loop,
                        opacity: 1.0,
                        tint: None,
                    },
                    children: Vec::new(),
                    affine: Affine::IDENTITY,
                    shape: None,
                },
            ],
            root: 0,
            warnings: Vec::new(),
        };
        let mut project = ProjectV2 {
            meta: ProjectMeta {
                name: "zero-span".into(),
                fps: 12,
                stage_width: 550,
                stage_height: 400,
                background_color: Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: Vec::new(),
            asset_names: HashMap::new(),
            asset_appearances: HashMap::new(),
            layer_metadata: HashMap::new(),
            audio_clips: Vec::new(),
            runtime: ProjectRuntimeData::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Scene 1".into(),
                frame_count: 1,
                script: String::new(),
                layers: Vec::new(),
            }],
        };
        let symbols = BTreeMap::from([(1, 2), (2, 3)]);
        let bitmaps = HashMap::new();
        let (mut next_asset, mut next_q0rg) = (1, 4);
        let (mut warnings, mut pending_text) = (Vec::new(), Vec::new());
        let mut converter = Converter {
            archive: &archive,
            project: &mut project,
            symbols: &symbols,
            bitmaps: &bitmaps,
            next_asset: &mut next_asset,
            next_q0rg: &mut next_q0rg,
            warnings: &mut warnings,
            pending_text: &mut pending_text,
            owner: "Scene 1",
            targets: HashMap::new(),
        };
        converter.timeline(1).unwrap();
        let scene = &project.q0rgs[0];
        assert_eq!(scene.frame_count, 5);
        assert_eq!(scene.layers.len(), 1);
        let layer = &scene.layers[0];
        assert_eq!(layer.explicit_keyframes, vec![0, 2]);
        assert_eq!(layer.placements.len(), 2);
        assert_eq!(layer.placements[0].frame, 0);
        assert_eq!(layer.placements[0].target, Target::Q0rg(2));
        assert_eq!(layer.placements[1].frame, 2);
        assert_eq!(layer.placements[1].target, Target::Q0rg(3));
    }

    #[test]
    fn single_multi_style_shape_bakes_transform_without_wrapping_in_group_symbol() {
        let mut fills = HashMap::new();
        fills.insert(
            1,
            RawFillStyle::Solid(Rgba {
                r: 120,
                g: 120,
                b: 120,
                a: 255,
            }),
        );
        let mut strokes = HashMap::new();
        strokes.insert(
            1,
            q0s_format::v2::Stroke {
                color: Rgba {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 255,
                },
                width: 2.0,
                cap: q0s_format::geom::CapShape::Round,
                join: q0s_format::geom::JoinShape::Round,
            },
        );
        let seg = |x0, y0, x1, y1| crate::xfl_content::Segment {
            start: q0s_format::v2::Vec2 { x: x0, y: y0 },
            end: q0s_format::v2::Vec2 { x: x1, y: y1 },
            control: None,
        };
        let edges = vec![crate::xfl_content::RawEdge {
            fill0: None,
            fill1: Some(1),
            stroke: Some(1),
            segments: vec![
                seg(0.0, 0.0, 10.0, 0.0),
                seg(10.0, 0.0, 10.0, 10.0),
                seg(10.0, 10.0, 0.0, 10.0),
                seg(0.0, 10.0, 0.0, 0.0),
            ],
        }];
        let shape = RawShape {
            affine: Affine::IDENTITY,
            fills,
            strokes,
            edges,
            widths: HashMap::new(),
        };
        let archive = Archive {
            nodes: vec![
                Node {
                    kind: Kind::Page,
                    children: vec![1],
                    affine: Affine::IDENTITY,
                    shape: None,
                },
                Node {
                    kind: Kind::Layer(archive::LayerInfo {
                        name: "L".into(),
                        kind: 0,
                        hidden: false,
                        locked: false,
                        parent: None,
                    }),
                    children: vec![2],
                    affine: Affine::IDENTITY,
                    shape: None,
                },
                Node {
                    kind: Kind::Frame { span: 1 },
                    children: vec![3],
                    affine: Affine::IDENTITY,
                    shape: None,
                },
                Node {
                    kind: Kind::Shape,
                    children: Vec::new(),
                    affine: moved(25.0, -15.0),
                    shape: Some(shape),
                },
            ],
            root: 0,
            warnings: Vec::new(),
        };
        let mut project = ProjectV2 {
            meta: ProjectMeta {
                name: "shape".into(),
                fps: 24,
                stage_width: 550,
                stage_height: 400,
                background_color: Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: Vec::new(),
            asset_names: HashMap::new(),
            asset_appearances: HashMap::new(),
            layer_metadata: HashMap::new(),
            audio_clips: Vec::new(),
            runtime: ProjectRuntimeData::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Head".into(),
                frame_count: 1,
                script: String::new(),
                layers: Vec::new(),
            }],
        };
        let symbols = BTreeMap::new();
        let bitmaps = HashMap::new();
        let (mut next_asset, mut next_q0rg) = (1, 2);
        let (mut warnings, mut pending_text) = (Vec::new(), Vec::new());
        let mut converter = Converter {
            archive: &archive,
            project: &mut project,
            symbols: &symbols,
            bitmaps: &bitmaps,
            next_asset: &mut next_asset,
            next_q0rg: &mut next_q0rg,
            warnings: &mut warnings,
            pending_text: &mut pending_text,
            owner: "Head",
            targets: HashMap::new(),
        };
        converter.timeline(1).unwrap();
        assert_eq!(
            project.q0rgs.len(),
            1,
            "a single shape with fill+stroke must not spawn a Group q0rg"
        );
        let placements = &project.q0rgs[0].layers[0].placements;
        assert_eq!(placements.len(), 2);
        for placement in placements {
            assert!(matches!(placement.target, Target::Asset(_)));
            assert_eq!(
                placement.transform,
                Transform2D::IDENTITY,
                "shape transform must be baked into raw vector coordinates"
            );
        }
    }
}

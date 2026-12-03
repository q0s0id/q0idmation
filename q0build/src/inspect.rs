//! Tools for q0s work beyond packing: what a movie holds, whether its
//! scripts read, and what a built app carries.

use std::path::Path;

use q0s_format::v2::{Asset, ProjectV2};

use crate::runtimes::Target;

pub struct ProjectReport {
    pub name: String,
    pub format: String,
    pub file_bytes: u64,
    pub stage: (u16, u16),
    pub fps: u16,
    /// The stage colour.
    pub background: [u8; 3],
    pub scenes: Vec<String>,
    pub symbols: usize,
    pub layers: usize,
    pub raster_layers: usize,
    pub longest_timeline: u16,
    pub placements: usize,
    pub scripts: usize,
    pub script_lines: usize,
    pub sounds: usize,
    /// Kind, count, bytes.
    pub by_kind: Vec<(&'static str, usize, u64)>,
    /// Name, kind, bytes: the heaviest assets.
    pub largest: Vec<(String, &'static str, u64)>,
}

fn asset_weight(asset: &Asset) -> (&'static str, u64) {
    match asset {
        Asset::Bitmap(bitmap) => ("bitmap", bitmap.rgba.len() as u64),
        Asset::Vector(vector) => (
            "vector",
            vector
                .paths
                .iter()
                .map(|path| path.anchors.len() as u64 * 24)
                .sum::<u64>()
                + 32,
        ),
        Asset::Q0v(video) => ("video", video.bytes.len() as u64),
        Asset::Rig(_) => ("rig", 256),
        Asset::Model(model) => (
            "3D model",
            q0s_format::three::wire::model_to_bytes(&model.data)
                .map_or(4096, |bytes| bytes.len() as u64),
        ),
        Asset::Raster(raster) => (
            "raster",
            (raster.tiles.len() * q0s_format::pixels::TILE_BYTES) as u64,
        ),
    }
}

/// Human-readable description of a `.q0s`/`.q1s` container and its body version.
pub fn format_label(bytes: &[u8]) -> String {
    let version = bytes
        .get(4..6)
        .map(|raw| u16::from_le_bytes([raw[0], raw[1]]))
        .unwrap_or(0);
    if bytes.starts_with(b"Q0S\0") {
        if version == q0s_format::q0s_v2::Q0S_VERSION_PACKED {
            if let Some(body) = bytes
                .get(6..8)
                .map(|raw| u16::from_le_bytes([raw[0], raw[1]]))
            {
                return format!("q0s v{version} (packed, body v{body})");
            }
            return format!("q0s v{version} (packed)");
        }
        return format!("q0s v{version}");
    }
    if bytes.starts_with(b"Q1S\0") {
        if version == q0s_format::v2::Q1S_CONTAINER_PACKED {
            if let Some(body) = bytes
                .get(6..8)
                .map(|raw| u16::from_le_bytes([raw[0], raw[1]]))
            {
                return format!("q1s v{body} (packed)");
            }
            return format!("q1s v{version} (packed)");
        }
        return format!("q1s v{version}");
    }
    if bytes.starts_with(b"Q0V\0") {
        return "q0v media".to_string();
    }
    "unknown".to_string()
}

/// Parses a modern `.q0s` (v2..v42 packed, body up to v51) or `.q1s`
/// (v2..v51 / v900 packed) into a `ProjectV2`.
pub fn parse_project_bytes(bytes: &[u8]) -> Result<ProjectV2, String> {
    if bytes.starts_with(b"Q0S\0") {
        if q0s_format::is_q0s_v2(bytes) {
            return q0s_format::parse_q0s_v2(bytes)
                .map_err(|error| format!("could not read q0s movie ({error})"));
        }
        if bytes.get(4..6) == Some(&1_u16.to_le_bytes()) {
            return Err(
                "legacy q0s v1 bitmap movie: it plays and packs as it is; open and save it in q0editor to see its details here and to re-pack it"
                    .to_string(),
            );
        }
        let version = bytes
            .get(4..6)
            .map(|raw| u16::from_le_bytes([raw[0], raw[1]]))
            .unwrap_or(0);
        return Err(format!("unsupported q0s version v{version}"));
    }
    if bytes.starts_with(b"Q1S\0") {
        if bytes.get(4..6) == Some(&1_u16.to_le_bytes()) {
            return Err(
                "legacy q1s v1 project: it converts and packs as it is; open and save it in q0editor to see its details here"
                    .to_string(),
            );
        }
        return q0s_format::v2::parse(bytes)
            .map_err(|error| format!("could not read q1s project ({error})"));
    }
    Err("not a q0s or q1s movie".to_string())
}

pub fn load_project(path: &Path) -> Result<(ProjectV2, u64, String), String> {
    let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let format = format_label(&bytes);
    let project =
        parse_project_bytes(&bytes).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok((project, bytes.len() as u64, format))
}

pub fn project_report(project: &ProjectV2, file_bytes: u64, format: String) -> ProjectReport {
    let mut by_kind: Vec<(&'static str, usize, u64)> = Vec::new();
    let mut largest: Vec<(String, &'static str, u64)> = Vec::new();
    for asset in &project.assets {
        let (kind, bytes) = asset_weight(asset);
        match by_kind
            .iter_mut()
            .find(|(existing, _, _)| *existing == kind)
        {
            Some(entry) => {
                entry.1 += 1;
                entry.2 += bytes;
            }
            None => by_kind.push((kind, 1, bytes)),
        }
        let name = project
            .asset_names
            .get(&asset.id())
            .cloned()
            .unwrap_or_else(|| format!("{kind} {}", asset.id()));
        largest.push((name, kind, bytes));
    }
    by_kind.sort_by_key(|entry| std::cmp::Reverse(entry.2));
    largest.sort_by_key(|entry| std::cmp::Reverse(entry.2));
    largest.truncate(12);
    let mut scripts = 0;
    let mut script_lines = 0;
    for source in script_sources(project) {
        scripts += 1;
        script_lines += source.1.lines().count();
    }
    let raster_layers = project
        .layer_metadata
        .values()
        .filter(|meta| meta.raster)
        .count();
    ProjectReport {
        name: project.meta.name.clone(),
        format,
        file_bytes,
        stage: (project.meta.stage_width, project.meta.stage_height),
        fps: project.meta.fps,
        background: {
            let color = project.meta.background_color;
            [color.r, color.g, color.b]
        },
        scenes: project
            .scenes()
            .into_iter()
            .map(|scene| scene.name)
            .collect(),
        symbols: project.q0rgs.len(),
        layers: project.q0rgs.iter().map(|q0rg| q0rg.layers.len()).sum(),
        raster_layers,
        longest_timeline: project
            .q0rgs
            .iter()
            .map(|q0rg| q0rg.frame_count)
            .max()
            .unwrap_or(0),
        placements: project
            .q0rgs
            .iter()
            .flat_map(|q0rg| &q0rg.layers)
            .map(|layer| layer.placements.len())
            .sum(),
        scripts,
        script_lines,
        sounds: project.audio_clips.len(),
        by_kind,
        largest,
    }
}

/// Every script in the movie with where it lives.
pub fn script_sources(project: &ProjectV2) -> Vec<(String, String)> {
    let name_of = |id: u16| {
        project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == id)
            .map_or_else(|| format!("symbol {id}"), |q0rg| q0rg.name.clone())
    };
    let mut sources: Vec<(String, String)> = project
        .q0rgs
        .iter()
        .filter(|q0rg| !q0rg.script.trim().is_empty())
        .map(|q0rg| {
            (
                format!("{} (symbol script)", q0rg.name),
                q0rg.script.clone(),
            )
        })
        .collect();
    sources.extend(
        project
            .runtime
            .frame_scripts
            .iter()
            .filter(|script| !script.source.trim().is_empty())
            .map(|script| {
                (
                    format!(
                        "{}, layer {}, frame {}",
                        name_of(script.q0rg_id),
                        script.layer_id,
                        script.frame + 1
                    ),
                    script.source.clone(),
                )
            }),
    );
    sources.extend(
        project
            .runtime
            .project_graph
            .nodes
            .iter()
            .filter(|node| node.kind == q0s_format::v2::ProjectDependencyKind::Q0lang)
            .filter_map(|node| match &node.source {
                q0s_format::v2::ProjectDependencySource::Embedded(bytes) => {
                    let source = String::from_utf8(bytes.clone()).ok()?;
                    (!source.trim().is_empty())
                        .then(|| (format!("{} (embedded q0lang)", node.alias), source))
                }
                q0s_format::v2::ProjectDependencySource::External(_) => None,
            }),
    );
    sources
}

pub struct ScriptIssue {
    pub place: String,
    pub line: usize,
    pub message: String,
    pub text: String,
}

/// What the q0lang parser says about every script.
pub fn check_scripts(project: &ProjectV2) -> (usize, Vec<ScriptIssue>) {
    let sources = script_sources(project);
    let mut issues = Vec::new();
    for (place, source) in &sources {
        let program = q0s_format::q0lang::parser::parse(source);
        for diagnostic in program.diagnostics {
            issues.push(ScriptIssue {
                place: place.clone(),
                line: diagnostic.line,
                message: diagnostic.message,
                text: source
                    .lines()
                    .nth(diagnostic.line.saturating_sub(1))
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
            });
        }
    }
    (sources.len(), issues)
}

/// A built app, read back.
pub struct BuiltApp {
    pub kind: &'static str,
    pub bundle: q0qir::Bundle,
    pub file_bytes: u64,
}

pub fn read_built_app(path: &Path) -> Result<BuiltApp, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let file_bytes = bytes.len() as u64;
    let (kind, target) = if bytes.starts_with(b"PK") {
        ("Android APK", Some(Target::AndroidApk))
    } else if bytes.starts_with(b"\x7fELF") && bytes.get(8..11) == Some(b"AI\x02".as_slice()) {
        ("Linux AppImage", Some(Target::LinuxAppImage))
    } else if bytes.starts_with(b"MZ") {
        ("Windows program", None)
    } else {
        ("QIR bundle", None)
    };
    let bundle = match target {
        Some(target) => crate::builder::verify(target, path)?,
        None => q0qir::Bundle::decode(&bytes, true)
            .map_err(|error| format!("{}: {error}", path.display()))?,
    };
    Ok(BuiltApp {
        kind,
        bundle,
        file_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_problems_name_their_place_and_line() {
        let mut project = q0s_format::v2::ProjectV2 {
            meta: q0s_format::v2::ProjectMeta {
                name: "t".into(),
                fps: 30,
                stage_width: 100,
                stage_height: 100,
                background_color: q0s_format::v2::Rgba {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: Vec::new(),
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![q0s_format::v2::Q0rg {
                q0rg_id: 1,
                name: "Stage".into(),
                frame_count: 1,
                script: "x = 1\nthis is not q0lang at all ((\n".into(),
                layers: Vec::new(),
            }],
        };
        let (count, issues) = check_scripts(&project);
        assert_eq!(count, 1);
        assert!(!issues.is_empty());
        assert_eq!(issues[0].line, 2);
        assert!(issues[0].place.contains("Stage"));
        project.q0rgs[0].script = "x = 1\n".into();
        assert!(check_scripts(&project).1.is_empty());
    }

    #[test]
    fn inspector_reads_latest_v51_packed_q0s_and_q1s_and_embedded_scripts() {
        let mut raster = q0s_format::pixels::RasterAsset::new(5);
        raster.put(
            q0s_format::pixels::PixelRect::new(0, 0, 8, 8),
            &vec![255; 8 * 8 * 4],
        );
        let mut project = q0s_format::v2::ProjectV2 {
            meta: q0s_format::v2::ProjectMeta {
                name: "Latest".into(),
                fps: 30,
                stage_width: 640,
                stage_height: 360,
                background_color: q0s_format::v2::Rgba {
                    r: 12,
                    g: 34,
                    b: 56,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![Asset::Raster(raster)],
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: [(
                q0s_format::v2::LayerKey::new(1, 1),
                q0s_format::v2::LayerMetadata {
                    raster: true,
                    fx: q0s_format::v2::LayerFx {
                        outline: Some(q0s_format::v2::Outline2d {
                            width: 2.0,
                            color: q0s_format::v2::Rgba {
                                r: 0,
                                g: 0,
                                b: 0,
                                a: 255,
                            },
                        }),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![q0s_format::v2::Q0rg {
                q0rg_id: 1,
                name: "Stage".into(),
                frame_count: 1,
                script: String::new(),
                layers: vec![q0s_format::v2::Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "Raster".into(),
                    explicit_keyframes: vec![0],
                    placements: vec![q0s_format::v2::Placement {
                        pivot: None,
                        instance_id: 1,
                        frame: 0,
                        target: q0s_format::v2::Target::Asset(5),
                        transform: q0s_format::v2::Transform2D::IDENTITY,
                        tween: q0s_format::v2::Tween::None,
                        fx: q0s_format::v2::PlacementFx {
                            outline: Some(q0s_format::v2::Outline2d {
                                width: 1.5,
                                color: q0s_format::v2::Rgba {
                                    r: 255,
                                    g: 0,
                                    b: 0,
                                    a: 255,
                                },
                            }),
                            ..Default::default()
                        },
                    }],
                }],
            }],
        };
        project
            .runtime
            .project_graph
            .nodes
            .push(q0s_format::v2::ProjectDependencyNode {
                node_id: 1,
                parent_node_id: None,
                alias: "startup".into(),
                kind: q0s_format::v2::ProjectDependencyKind::Q0lang,
                source: q0s_format::v2::ProjectDependencySource::Embedded(b"x = 1\n".to_vec()),
            });

        let q0s = q0s_format::write_q0s_v2(&project).expect("write q0s v42");
        assert!(format_label(&q0s).contains("body v51"));
        let parsed_q0s = parse_project_bytes(&q0s).expect("parse q0s v42");
        let report = project_report(&parsed_q0s, q0s.len() as u64, format_label(&q0s));
        assert_eq!(report.raster_layers, 1);
        assert_eq!(report.scripts, 1);

        let q1s = q0s_format::v2::write_packed(&project).expect("write q1s v900");
        assert!(format_label(&q1s).contains("v51 (packed)"));
        let parsed_q1s = parse_project_bytes(&q1s).expect("parse q1s v900");
        assert_eq!(check_scripts(&parsed_q1s).0, 1);
    }
}

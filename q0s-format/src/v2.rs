//! .q1s format v2/v3 — vector shapes + recursive q0rg (MovieClip) symbols.
//!
//! Binary layout (little-endian):
//!
//!   Header:
//!     [4]   magic "Q1S\0"
//!     [2]   version = 2 (legacy) | 3 (skew) | 4 (blank keyframes) | 5 (asset names) | 6 (layer folders) | 7 (q0v assets) | 8 (easing) | 9 (vector appearance masks) | 10 (post-material appearance fragments) | 11 (appearance field affine) | 12 (layer visibility/locks) | 13 (nested layer folders) | 14 (placement FX)
//!     [2]   flags: bit 0 = packed paths (written in .q0s only), others reserved = 0
//!     [2]   asset_count
//!     [2]   q0rg_count
//!   Meta: (same in v2 and v3)
//!     [2+N] name (u16 length + utf8)
//!     [2]   fps, stage_w, stage_h, entry_q0rg_id
//!   Assets[asset_count]:
//!     [2]   asset_id
//!     [1]   kind (1=bitmap, 2=vector, 3=q0v)
//!     v5+: [2+N] optional user-facing name (empty = default label)
//!     ...
//!   Q0rgs[q0rg_count]:
//!     [2]   q0rg_id, [2+N] name, [2] frame_count, [2+N] script, [2] layer_count
//!     layers[layer_count]: [2] layer_id, [2+N] name, [2] placement_count,
//!       placements[]: [2] frame, [1] target_kind, [2] target_id,
//!         v2: transform [20]: tx ty sx sy rot (5 × f32)
//!         v3+: transform [28]: tx ty sx sy rot skew_x skew_y (7 × f32)
//!         tween: [1] kind (0=none, 1=linear, 2=eased, 3=shape), [2 if motion] to_frame,
//!           v8 eased: [1] easing kind + payload
//!           v39 shape: [1] easing kind + payload
//!         v14+: placement FX: [1] sparse flags + optional alpha/blend/blur/glow/shadow payloads
//!         v34+: trailing tint flag [1], then RGB [3] + amount f32 when present
//!       v4+: [2] explicit_keyframe_count, explicit_keyframes[]: [2] frame
//!       v32+: [2] layer_frame_count after every layer's keyframe list
//!   v6 layer metadata: [2] entry_count, then entries:
//!     [2] q0rg_id, [2] layer_id, [1] kind, [1] parent flag, [2 if present] parent id, [1] collapsed
//!     v12 appends [1] hidden, [1] locked to every metadata entry
//!   v9 vector appearance metadata: [2] entry_count, then entries:
//!     [2] asset_id, [1] material kind, material payload, [2] erase path count, erase paths[]
//!   v10 post-material fragments append per appearance:
//!     [2] material source path count, source paths[], [2] clip path count, clip paths[]
//!
//! Reading: v2 through the current revision are accepted; v2 placements get
//! skew_x/y = 0, v2/v3 layers get no explicit blank-keyframe markers, v2-v4
//! assets keep deterministic default labels, and v2-v5 projects have ordinary
//! top-level layers without folders.
//!   v11 transformed appearance fields append per appearance:
//!     [24] field affine a11 a12 a21 a22 tx ty (6 x f32)
//! v22 appends frame labels after the project runtime block.
//! v23 appends the authored project camera track.
//! v24 adds the document stage background colour.
//! v25 adds per-instance q0rg playback mode/range data.
//! v26 adds linear/radial vector fill gradients with RGBA stops and an affine
//! gradient transform.
//! v27 stores independent horizontal/vertical blur and glow radii. Older
//! revisions decode isotropic placement effects into matching X/Y radii.
//! v28 adds manually keyframed q0rg playback.
//! v29 stores the ordered Animate-style scene list and each scene's root q0rg.
//! v33 adds held rig poses and keyframed binding corrections. Documents that
//! do not use these features remain writable as v32.

use crate::transform::Affine;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use crate::error::Error;
use crate::io::{write_string_u16, write_zigzag, Cursor};

pub const Q1S_V2_MAGIC: [u8; 4] = *b"Q1S\0";
pub const Q1S_VERSION_LEGACY: u16 = 2;
pub const Q1S_VERSION_SKEW: u16 = 3;
pub const Q1S_VERSION_KEYFRAMES: u16 = 4;
pub const Q1S_VERSION_ASSET_NAMES: u16 = 5;
pub const Q1S_VERSION_LAYER_FOLDERS: u16 = 6;
pub const Q1S_VERSION_Q0V_ASSETS: u16 = 7;
pub const Q1S_VERSION_EASING: u16 = 8;
pub const Q1S_VERSION_APPEARANCE_MASKS: u16 = 9;
pub const Q1S_VERSION_APPEARANCE_FRAGMENTS: u16 = 10;
pub const Q1S_VERSION_APPEARANCE_AFFINE: u16 = 11;
pub const Q1S_VERSION_LAYER_STATE: u16 = 12;
pub const Q1S_VERSION_NESTED_LAYER_FOLDERS: u16 = 13;
pub const Q1S_VERSION_PLACEMENT_FX: u16 = 14;
pub const Q1S_VERSION_RIGGING: u16 = 15;
/// Pro rig extensions: toggle controls, node transform channels and the
/// extended deterministic constraint set. v15 remains the basic rig wire.
pub const Q1S_VERSION_RIG_PRO: u16 = 16;
/// Non-destructive vector rig deformers. v15/v16 rig payloads remain unchanged.
pub const Q1S_VERSION_RIG_DEFORMERS: u16 = 17;
/// Pose drivers, explicit mirror metadata and drawing substitutions.
pub const Q1S_VERSION_RIG_POSE_VARIANTS: u16 = 18;
/// Legacy audio gain/mute stored on media placements.
pub const Q1S_VERSION_AUDIO_CLIP_FX: u16 = 19;
/// Audio leaves display-object placements and becomes independent timeline data.
pub const Q1S_VERSION_AUDIO_TIMELINE_CLIPS: u16 = 20;
/// Linked project graph, frame scripts and stable runtime object names.
pub const Q1S_VERSION_PROJECT_RUNTIME: u16 = 21;
/// Named timeline destinations, scoped to each q0rg.
pub const Q1S_VERSION_FRAME_LABELS: u16 = 22;
/// Project-level authored camera track. The camera is not a display object and
/// does not modify placement transforms; it is evaluated as a final view affine.
pub const Q1S_VERSION_CAMERA_TRACK: u16 = 23;
/// Authored stage underlay colour. It is document metadata, not artwork: transparent
/// exports can still clear to alpha zero while opaque exports/player playback use it.
pub const Q1S_VERSION_STAGE_BACKGROUND: u16 = 24;
/// Per-instance q0rg playback range and direction.
pub const Q1S_VERSION_Q0RG_PLAYBACK: u16 = 25;
/// Per-vector linear/radial fill gradients with RGBA colour stops.
pub const Q1S_VERSION_FILL_GRADIENTS: u16 = 26;
/// Independent horizontal/vertical placement blur and glow radii.
pub const Q1S_VERSION_ANISOTROPIC_FX: u16 = 27;
/// manually selected nested-q0rg frames can be authored independently over
/// the parent animation timeline.
pub const Q1S_VERSION_MANUAL_Q0RG_PLAYBACK: u16 = 28;
/// Named document scenes and their timeline roots.
pub const Q1S_VERSION_SCENES: u16 = 29;
pub const Q1S_VERSION_LIBRARY_FOLDERS: u16 = 30;
/// Timeline mask layers and their masked-layer references.
pub const Q1S_VERSION_TIMELINE_MASKS: u16 = 31;
/// Independent timeline lengths for layers, including empty hold-frame spans.
pub const Q1S_VERSION_LAYER_FRAME_COUNTS: u16 = 32;
pub const Q1S_VERSION_RIG_POSE_KEYS: u16 = 33;
pub const Q1S_VERSION_TINT: u16 = 34;
/// Lossless audio ranges, pan and fade envelopes; v2-v34 remain readable.
pub const Q1S_VERSION_AUDIO_EDITING: u16 = 35;
/// Explicit per-instance clock for automatic symbol playback ranges.
pub const Q1S_VERSION_Q0RG_CLOCK: u16 = 36;
/// Per-instance playback speed in hundredths of the normal rate.
pub const Q1S_VERSION_Q0RG_SPEED: u16 = 37;
/// Media aliases keep library identities while storing an immutable payload once.
pub const Q1S_VERSION_SHARED_MEDIA: u16 = 38;
/// Shape tweens: a keyframe's vector artwork morphs into the next keyframe's.
pub const Q1S_VERSION_SHAPE_TWEENS: u16 = 39;
/// v40: physics setups, appended after library folders.
pub const Q1S_VERSION_PHYSICS: u16 = 40;
/// v41: liquids, worlds q0player runs live, body bounds for it, and particle
/// emitters, appended after the physics block.
pub const Q1S_VERSION_PARTICLES: u16 = 41;
/// v42: per-placement local transform anchors, used by motion interpolation.
pub const Q1S_VERSION_TRANSFORM_PIVOTS: u16 = 42;
pub const Q1S_VERSION_SHADOW_QUALITY: u16 = 43;
/// v44: 3D models, placements in 3D and timeline 3D setups (camera, 3D
/// lights, bone poses), appended after the lighting block.
pub const Q1S_VERSION_THREE_D: u16 = 44;
/// Layers can hang from other layers (Animate's layer parenting).
pub const Q1S_VERSION_LAYER_PARENTS: u16 = 45;
/// Mask layers remember whether the editor previews their clipping.
pub const Q1S_VERSION_MASK_PREVIEW: u16 = 46;
/// Every scene has its own camera, not only the starting one.
pub const Q1S_VERSION_SCENE_CAMERAS: u16 = 47;
/// A camera can end before its scene does; the scene goes on without it.
pub const Q1S_VERSION_CAMERA_LENGTHS: u16 = 48;
/// Raster layers: drawings made of pixels (`Asset::Raster`), and a graphics
/// byte on every layer metadata entry.
pub const Q1S_VERSION_RASTER: u16 = 49;
pub const Q1S_VERSION_LAYER_FX: u16 = 50;
pub const Q1S_VERSION_OUTLINE_FX: u16 = 51;
/// v52: 32-bit placement counts per layer (baked particle layers can exceed u16::MAX).
pub const Q1S_VERSION_WIDE_PLACEMENT_COUNTS: u16 = 52;
pub const Q1S_VERSION_CURRENT: u16 = Q1S_VERSION_WIDE_PLACEMENT_COUNTS;
/// A packed `.q1s`: not a body version but a container around one, as
/// `.q0s` v42 is. After it come the body's own version and length, then the
/// body, with packed paths, deflated. A tenth of the size or less for most
/// drawings, and bitmaps shrink to almost nothing. Body versions stay below
/// it.
pub const Q1S_CONTAINER_PACKED: u16 = 900;
/// Kept as an alias so external code that imported the v2-era constant keeps
/// compiling. It now means "the current write-out version".
pub const Q1S_V2_VERSION: u16 = Q1S_VERSION_CURRENT;

/// Maximum number of q0rg-to-q0rg edges below a render root.
///
/// A root q0rg is at depth 0, so a chain containing nine q0rgs (eight nested
/// edges) is valid. Validation and every renderer must use this same limit so
/// a project can never validate successfully and then lose deeper content.
pub const MAX_Q0RG_NESTING_DEPTH: u8 = 16;
/// Maximum folder-parent edges in one timeline layer tree.
pub const MAX_LAYER_FOLDER_NESTING_DEPTH: usize = 64;

const ASSET_KIND_BITMAP: u8 = 1;
const ASSET_KIND_VECTOR: u8 = 2;
const ASSET_KIND_Q0V: u8 = 3;
const ASSET_KIND_RIG: u8 = 4;
const ASSET_KIND_MODEL: u8 = 6;
const ASSET_KIND_Q0V_REFERENCE: u8 = 5;
const ASSET_KIND_RASTER: u8 = 7;
const TARGET_KIND_ASSET: u8 = 1;
const TARGET_KIND_Q0RG: u8 = 2;
const TWEEN_KIND_NONE: u8 = 0;
const TWEEN_KIND_LINEAR: u8 = 1;
const TWEEN_KIND_EASED: u8 = 2;
const TWEEN_KIND_SHAPE: u8 = 3;
const EASING_KIND_LINEAR: u8 = 0;
const EASING_KIND_PRESET: u8 = 1;
const EASING_KIND_CUBIC_BEZIER: u8 = 2;
const EASING_KIND_HOLD: u8 = 3;
const LAYER_KIND_NORMAL: u8 = 0;
const LAYER_KIND_FOLDER: u8 = 1;
const LAYER_KIND_MASK: u8 = 2;
const VECTOR_MATERIAL_SOLID: u8 = 0;
const VECTOR_MATERIAL_SOFT_HALO: u8 = 1;
const PLACEMENT_FX_OPACITY: u8 = 1 << 0;
const PLACEMENT_FX_BLEND: u8 = 1 << 1;
const PLACEMENT_FX_BLUR: u8 = 1 << 2;
const PLACEMENT_FX_GLOW: u8 = 1 << 3;
const PLACEMENT_FX_SHADOW: u8 = 1 << 4;
const PLACEMENT_FX_AUDIO_GAIN: u8 = 1 << 5;
const PLACEMENT_FX_AUDIO_MUTED: u8 = 1 << 6;
const PLACEMENT_FX_Q0RG_PLAYBACK: u8 = 1 << 7;
const BLEND_MODE_NORMAL: u8 = 0;
const BLEND_MODE_MULTIPLY: u8 = 1;
const BLEND_MODE_SCREEN: u8 = 2;
const BLEND_MODE_ADD: u8 = 3;
const BLEND_MODE_OVERLAY: u8 = 4;
const Q0RG_PLAYBACK_LOOP: u8 = 0;
const Q0RG_PLAYBACK_PLAY_ONCE: u8 = 1;
const Q0RG_PLAYBACK_LOOP_REVERSED: u8 = 2;
const Q0RG_PLAYBACK_PLAY_REVERSED_ONCE: u8 = 3;
const Q0RG_PLAYBACK_SINGLE_FRAME: u8 = 4;
const Q0RG_PLAYBACK_MANUAL: u8 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Vec2 {
    pub x: f32,
    pub y: f32,
}

impl Vec2 {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    pub fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Stroke {
    pub color: Rgba,
    pub width: f32,
    /// Cap shape applied to open paths' endpoints. On-disk the field is
    /// optional (legacy strokes default to `Round`) so old files still
    /// load — see the `flag == 1` vs `flag == 2` branches in the
    /// parser/writer.
    pub cap: crate::geom::CapShape,
    /// How corners are drawn. Strokes saved before joins could be chosen
    /// load as `Bevel`, the way they were drawn.
    pub join: crate::geom::JoinShape,
}

impl Stroke {
    /// Whether this stroke needs q1s v41 to be stored as it is.
    pub fn needs_v41(&self) -> bool {
        self.cap == crate::geom::CapShape::Square || self.join != crate::geom::JoinShape::Bevel
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ProjectMeta {
    pub name: String,
    pub fps: u16,
    pub stage_width: u16,
    pub stage_height: u16,
    pub background_color: Rgba,
    pub entry_q0rg_id: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct BitmapAsset {
    pub asset_id: u16,
    pub width: u16,
    pub height: u16,
    /// Shared between copies of the project (undo steps, previews) until
    /// one of them changes the pixels; see `Arc::make_mut`.
    #[cfg_attr(feature = "serde", serde(with = "crate::serde_support::b64_arc"))]
    pub rgba: Arc<Vec<u8>>,
}

impl BitmapAsset {
    /// Returns `true` when `local` (in bitmap pixel coordinates `[0, width) × [0, height)`)
    /// lands on a pixel with non-zero alpha (`alpha > 0`). Completely transparent
    /// bitmap pixels (`alpha == 0`) are excluded from bitmap hitboxes.
    pub fn hits_local_point(&self, local: Vec2) -> bool {
        if !local.x.is_finite()
            || !local.y.is_finite()
            || local.x < 0.0
            || local.y < 0.0
            || local.x >= f32::from(self.width)
            || local.y >= f32::from(self.height)
        {
            return false;
        }
        let x = local.x.floor() as usize;
        let y = local.y.floor() as usize;
        let offset = (y * usize::from(self.width) + x) * 4 + 3;
        self.rgba.get(offset).copied().unwrap_or(0) > 0
    }
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Anchor {
    pub point: Vec2,
    pub in_handle: Option<Vec2>,
    pub out_handle: Option<Vec2>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Path {
    pub anchors: Vec<Anchor>,
    pub closed: bool,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct VectorAsset {
    pub asset_id: u16,
    pub paths: Vec<Path>,
    pub fill: Option<Rgba>,
    pub stroke: Option<Stroke>,
}

/// Rendering material attached to a vector asset. Geometry stays canonical;
/// material rendering and destructive-looking edits such as the mask eraser
/// live on top of it instead of rewriting the source paths.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum VectorMaterial {
    Solid,
    SoftHalo { radius: f32, opacity: f32 },
}

/// Sparse per-vector appearance state. `erase_mask` is expressed in the
/// vector asset's local coordinates and is applied after material evaluation.
/// `material_source` freezes the pre-split source used by filters, while
/// `clip_mask` partitions that resolved appearance after the filter. `field_transform`
/// transforms that already-resolved field as one affine surface; this is what makes
/// rotate/skew/scale affect the glow itself instead of re-running an axis-aligned blur.
/// Empty source/clip vectors preserve the legacy behaviour: current vector geometry
/// is the material source and the whole finite material support is visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum GradientKind {
    Linear,
    Radial,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GradientStop {
    pub position: f32,
    pub color: Rgba,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GradientFill {
    pub kind: GradientKind,
    /// Sorted stops in the inclusive 0..=1 range. Stop alpha is part of RGBA.
    pub stops: Vec<GradientStop>,
    /// Maps normalized gradient space into the vector asset's local coordinates.
    /// Linear gradients run from x=-1 (0) to x=1 (1). Radial gradients use
    /// radius 1 as position 1.
    pub transform: Affine,
}

impl GradientFill {
    pub fn normalized_point(&self, local: Vec2) -> Option<Vec2> {
        self.transform.inverse().map(|inverse| inverse.apply(local))
    }

    pub fn position_at(&self, local: Vec2) -> Option<f32> {
        let gradient = self.normalized_point(local)?;
        Some(
            match self.kind {
                GradientKind::Linear => (gradient.x + 1.0) * 0.5,
                GradientKind::Radial => (gradient.x * gradient.x + gradient.y * gradient.y).sqrt(),
            }
            .clamp(0.0, 1.0),
        )
    }

    pub fn sample(&self, local: Vec2) -> Rgba {
        let Some(position) = self.position_at(local) else {
            return self.stops.last().map(|stop| stop.color).unwrap_or(Rgba {
                r: 0,
                g: 0,
                b: 0,
                a: 0,
            });
        };
        self.sample_position(position)
    }

    pub fn sample_position(&self, position: f32) -> Rgba {
        let position = position.clamp(0.0, 1.0);
        let Some(first) = self.stops.first() else {
            return Rgba {
                r: 0,
                g: 0,
                b: 0,
                a: 0,
            };
        };
        if position <= first.position {
            return first.color;
        }
        for pair in self.stops.windows(2) {
            let left = pair[0];
            let right = pair[1];
            if position <= right.position {
                let span = right.position - left.position;
                let t = if span.abs() <= f32::EPSILON {
                    1.0
                } else {
                    ((position - left.position) / span).clamp(0.0, 1.0)
                };
                let lerp = |a: u8, b: u8| -> u8 {
                    (f32::from(a) + (f32::from(b) - f32::from(a)) * t)
                        .round()
                        .clamp(0.0, 255.0) as u8
                };
                return Rgba {
                    r: lerp(left.color.r, right.color.r),
                    g: lerp(left.color.g, right.color.g),
                    b: lerp(left.color.b, right.color.b),
                    a: lerp(left.color.a, right.color.a),
                };
            }
        }
        self.stops
            .last()
            .map(|stop| stop.color)
            .unwrap_or(first.color)
    }
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct VectorAppearance {
    pub material: VectorMaterial,
    pub erase_mask: Vec<Path>,
    pub material_source: Vec<Path>,
    pub clip_mask: Vec<Path>,
    pub field_transform: Affine,
    /// Optional native vector fill gradient. The vector's solid `fill` remains
    /// the canonical fill channel/fallback; this paint overrides its visible RGBA.
    pub fill_gradient: Option<GradientFill>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Q0vAsset {
    pub asset_id: u16,
    /// Complete embedded `.q0v` bytes. Projects stay portable and never rely
    /// on an external absolute media path.
    #[cfg_attr(feature = "serde", serde(with = "crate::serde_support::b64_arc"))]
    pub bytes: std::sync::Arc<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RigControlKind {
    Position2D,
    Rotation,
    Slider,
    Toggle,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigBinding {
    /// Persistent identity of the logical display object track. Unlike a
    /// placement vector index or target occurrence this survives reordering,
    /// keyframe materialization and target substitutions.
    pub instance_id: u32,
    /// Matrix from the owning bone's rest-space to the bound display object.
    pub bind_offset: Affine,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigNode {
    pub node_id: u16,
    pub name: String,
    pub parent: Option<u16>,
    pub rest: Transform2D,
    pub length: f32,
    pub binding: Option<RigBinding>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigControl {
    pub control_id: u16,
    pub name: String,
    pub kind: RigControlKind,
    pub target_node: Option<u16>,
    pub rest_x: f32,
    pub rest_y: f32,
    pub rest_value: f32,
    pub min_value: f32,
    pub max_value: f32,
    pub public_in_simple: bool,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RigConstraint {
    RotationLimit {
        constraint_id: u16,
        node_id: u16,
        min_radians: f32,
        max_radians: f32,
    },
    PositionLimit {
        constraint_id: u16,
        node_id: u16,
        min_x: f32,
        max_x: f32,
        min_y: f32,
        max_y: f32,
    },
    Aim {
        constraint_id: u16,
        node_id: u16,
        target_control: u16,
        angle_offset: f32,
        weight: f32,
    },
    Transform {
        constraint_id: u16,
        node_id: u16,
        target_node: u16,
        position_weight: f32,
        rotation_weight: f32,
    },
    Distance {
        constraint_id: u16,
        node_id: u16,
        target_control: u16,
        min_distance: f32,
        max_distance: f32,
        weight: f32,
    },
    TwoBoneIk {
        constraint_id: u16,
        root_node: u16,
        mid_node: u16,
        tip_node: u16,
        target_control: u16,
        pole_control: Option<u16>,
        weight: f32,
        allow_stretch: bool,
        max_stretch: f32,
    },
}

impl RigConstraint {
    pub const fn id(&self) -> u16 {
        match *self {
            Self::RotationLimit { constraint_id, .. }
            | Self::PositionLimit { constraint_id, .. }
            | Self::Aim { constraint_id, .. }
            | Self::Transform { constraint_id, .. }
            | Self::Distance { constraint_id, .. }
            | Self::TwoBoneIk { constraint_id, .. } => constraint_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RigPropertyRef {
    NodeTx(u16),
    NodeTy(u16),
    NodeRotation(u16),
    NodeScaleX(u16),
    NodeScaleY(u16),
    ControlX(u16),
    ControlY(u16),
    ControlValue(u16),
    ConstraintWeight(u16),
    BindingA11(u16),
    BindingA12(u16),
    BindingA21(u16),
    BindingA22(u16),
    BindingTx(u16),
    BindingTy(u16),
}

impl RigPropertyRef {
    pub fn is_binding_correction(self) -> bool {
        self.binding_node_id().is_some()
    }

    pub fn binding_node_id(self) -> Option<u16> {
        match self {
            Self::BindingA11(id)
            | Self::BindingA12(id)
            | Self::BindingA21(id)
            | Self::BindingA22(id)
            | Self::BindingTx(id)
            | Self::BindingTy(id) => Some(id),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigKey {
    pub frame: u16,
    pub value: f32,
    pub easing: Easing,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigChannel {
    pub property: RigPropertyRef,
    pub keys: Vec<RigKey>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigDriver {
    pub driver_id: u16,
    pub source_control: u16,
    pub source_min: f32,
    pub source_max: f32,
    pub target: RigPropertyRef,
    pub target_min: f32,
    pub target_max: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigPoseValue {
    pub property: RigPropertyRef,
    pub value: f32,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigPosePreset {
    pub pose_id: u16,
    pub name: String,
    pub values: Vec<RigPoseValue>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RigPoseBlendMode {
    Override,
    Additive,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigPoseDriver {
    pub driver_id: u16,
    pub source_control: u16,
    pub pose_id: u16,
    pub source_min: f32,
    pub source_max: f32,
    pub weight_min: f32,
    pub weight_max: f32,
    pub mode: RigPoseBlendMode,
}

/// Explicit mirror relation between exact rig properties. Forward mapping is
/// `right = left * multiplier + offset`; reverse uses the algebraic inverse.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigMirrorPair {
    pub left: RigPropertyRef,
    pub right: RigPropertyRef,
    pub multiplier: f32,
    pub offset: f32,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigVariantChoice {
    pub name: String,
    pub target: Target,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigVariantSet {
    pub variant_id: u16,
    pub name: String,
    pub instance_id: u32,
    pub source_control: u16,
    pub choices: Vec<RigVariantChoice>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigSkinBoneBind {
    pub node_id: u16,
    pub inverse_rest_world: Affine,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigSkinWeight {
    pub node_id: u16,
    pub weight: f32,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigSkinAnchorWeights {
    pub path_index: u16,
    pub anchor_index: u16,
    pub weights: Vec<RigSkinWeight>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RigDeformer {
    Skin {
        deformer_id: u16,
        instance_id: u32,
        asset_id: u16,
        bind_transform: Affine,
        bones: Vec<RigSkinBoneBind>,
        anchors: Vec<RigSkinAnchorWeights>,
    },
    Bend {
        deformer_id: u16,
        instance_id: u32,
        asset_id: u16,
        bind_transform: Affine,
        axis_start: Vec2,
        axis_end: Vec2,
        start_control: u16,
        middle_control: u16,
        end_control: u16,
    },
    Cage {
        deformer_id: u16,
        instance_id: u32,
        asset_id: u16,
        bind_transform: Affine,
        rest_min: Vec2,
        rest_max: Vec2,
        controls: [u16; 4],
    },
}

impl RigDeformer {
    pub const fn id(&self) -> u16 {
        match *self {
            Self::Skin { deformer_id, .. }
            | Self::Bend { deformer_id, .. }
            | Self::Cage { deformer_id, .. } => deformer_id,
        }
    }

    pub const fn instance_id(&self) -> u32 {
        match *self {
            Self::Skin { instance_id, .. }
            | Self::Bend { instance_id, .. }
            | Self::Cage { instance_id, .. } => instance_id,
        }
    }

    pub const fn asset_id(&self) -> u16 {
        match *self {
            Self::Skin { asset_id, .. }
            | Self::Bend { asset_id, .. }
            | Self::Cage { asset_id, .. } => asset_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RigAsset {
    pub asset_id: u16,
    pub owner_q0rg_id: u16,
    pub nodes: Vec<RigNode>,
    pub controls: Vec<RigControl>,
    pub constraints: Vec<RigConstraint>,
    pub channels: Vec<RigChannel>,
    pub drivers: Vec<RigDriver>,
    pub poses: Vec<RigPosePreset>,
    pub deformers: Vec<RigDeformer>,
    pub pose_drivers: Vec<RigPoseDriver>,
    pub mirror_pairs: Vec<RigMirrorPair>,
    pub variants: Vec<RigVariantSet>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Asset {
    Bitmap(BitmapAsset),
    Vector(VectorAsset),
    Q0v(Q0vAsset),
    Rig(RigAsset),
    /// A 3D model.
    Model(crate::three::ModelAsset),
    /// A drawing made of pixels: what a raster layer's keyframes hold.
    Raster(crate::pixels::RasterAsset),
}

impl Asset {
    pub fn id(&self) -> u16 {
        match self {
            Asset::Bitmap(b) => b.asset_id,
            Asset::Vector(v) => v.asset_id,
            Asset::Q0v(v) => v.asset_id,
            Asset::Rig(v) => v.asset_id,
            Asset::Model(m) => m.asset_id,
            Asset::Raster(r) => r.asset_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Transform2D {
    pub tx: f32,
    pub ty: f32,
    pub sx: f32,
    pub sy: f32,
    pub rotation: f32,
    /// Horizontal shear in radians: 0 = no skew. Applied in local space along
    /// with sy (i.e. y-coordinates pull horizontally with `tan(skew_x)`).
    pub skew_x: f32,
    /// Vertical shear in radians: 0 = no skew. x-coordinates push vertically
    /// with `tan(skew_y)`.
    pub skew_y: f32,
}

impl Transform2D {
    pub const IDENTITY: Self = Self {
        tx: 0.0,
        ty: 0.0,
        sx: 1.0,
        sy: 1.0,
        rotation: 0.0,
        skew_x: 0.0,
        skew_y: 0.0,
    };
}

impl Default for Transform2D {
    fn default() -> Self {
        Self::IDENTITY
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Target {
    Asset(u16),
    Q0rg(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum EasingFamily {
    Quad = 0,
    Cubic = 1,
    Quart = 2,
    Quint = 3,
    Sine = 4,
    Expo = 5,
    Circ = 6,
    Back = 7,
    Elastic = 8,
    Bounce = 9,
}

impl EasingFamily {
    pub const ALL: [Self; 10] = [
        Self::Quad,
        Self::Cubic,
        Self::Quart,
        Self::Quint,
        Self::Sine,
        Self::Expo,
        Self::Circ,
        Self::Back,
        Self::Elastic,
        Self::Bounce,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Quad => "Quad",
            Self::Cubic => "Cubic",
            Self::Quart => "Quart",
            Self::Quint => "Quint",
            Self::Sine => "Sine",
            Self::Expo => "Expo",
            Self::Circ => "Circ",
            Self::Back => "Back",
            Self::Elastic => "Elastic",
            Self::Bounce => "Bounce",
        }
    }

    fn from_u8(value: u8) -> Option<Self> {
        Self::ALL.get(usize::from(value)).copied()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum EasingMode {
    In = 0,
    Out = 1,
    InOut = 2,
}

impl EasingMode {
    pub const ALL: [Self; 3] = [Self::In, Self::Out, Self::InOut];

    pub const fn label(self) -> &'static str {
        match self {
            Self::In => "Ease In",
            Self::Out => "Ease Out",
            Self::InOut => "Ease In Out",
        }
    }

    fn from_u8(value: u8) -> Option<Self> {
        Self::ALL.get(usize::from(value)).copied()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Easing {
    #[default]
    Linear,
    Hold,
    Preset {
        family: EasingFamily,
        mode: EasingMode,
    },
    CubicBezier {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
    },
}

impl Easing {
    pub fn sample(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Self::Linear => t,
            Self::Hold => {
                if t < 1.0 {
                    0.0
                } else {
                    1.0
                }
            }
            Self::Preset { family, mode } => match mode {
                EasingMode::In => easing_in(family, t),
                EasingMode::Out => 1.0 - easing_in(family, 1.0 - t),
                EasingMode::InOut => {
                    if t < 0.5 {
                        0.5 * easing_in(family, t * 2.0)
                    } else {
                        1.0 - 0.5 * easing_in(family, (1.0 - t) * 2.0)
                    }
                }
            },
            Self::CubicBezier { x1, y1, x2, y2 } => sample_cubic_bezier(x1, y1, x2, y2, t),
        }
    }

    pub fn is_valid(self) -> bool {
        match self {
            Self::Linear | Self::Hold | Self::Preset { .. } => true,
            Self::CubicBezier { x1, y1, x2, y2 } => {
                x1.is_finite()
                    && y1.is_finite()
                    && x2.is_finite()
                    && y2.is_finite()
                    && (0.0..=1.0).contains(&x1)
                    && (0.0..=1.0).contains(&x2)
                    && (-8.0..=8.0).contains(&y1)
                    && (-8.0..=8.0).contains(&y2)
            }
        }
    }
}

fn easing_in(family: EasingFamily, t: f32) -> f32 {
    use std::f32::consts::PI;
    match family {
        EasingFamily::Quad => t * t,
        EasingFamily::Cubic => t * t * t,
        EasingFamily::Quart => t.powi(4),
        EasingFamily::Quint => t.powi(5),
        EasingFamily::Sine => 1.0 - (t * PI * 0.5).cos(),
        EasingFamily::Expo => {
            if t <= 0.0 {
                0.0
            } else {
                2.0_f32.powf(10.0 * t - 10.0)
            }
        }
        EasingFamily::Circ => 1.0 - (1.0 - t * t).max(0.0).sqrt(),
        EasingFamily::Back => {
            const C1: f32 = 1.70158;
            const C3: f32 = C1 + 1.0;
            C3 * t * t * t - C1 * t * t
        }
        EasingFamily::Elastic => {
            if t <= 0.0 || t >= 1.0 {
                t
            } else {
                const C4: f32 = (2.0 * PI) / 3.0;
                -2.0_f32.powf(10.0 * t - 10.0) * ((t * 10.0 - 10.75) * C4).sin()
            }
        }
        EasingFamily::Bounce => 1.0 - bounce_out(1.0 - t),
    }
}

fn bounce_out(t: f32) -> f32 {
    const N1: f32 = 7.5625;
    const D1: f32 = 2.75;
    if t < 1.0 / D1 {
        N1 * t * t
    } else if t < 2.0 / D1 {
        let t = t - 1.5 / D1;
        N1 * t * t + 0.75
    } else if t < 2.5 / D1 {
        let t = t - 2.25 / D1;
        N1 * t * t + 0.9375
    } else {
        let t = t - 2.625 / D1;
        N1 * t * t + 0.984375
    }
}

fn cubic_bezier_coordinate(a: f32, b: f32, t: f32) -> f32 {
    let inv = 1.0 - t;
    3.0 * inv * inv * t * a + 3.0 * inv * t * t * b + t * t * t
}

fn sample_cubic_bezier(x1: f32, y1: f32, x2: f32, y2: f32, x: f32) -> f32 {
    let mut low = 0.0;
    let mut high = 1.0;
    for _ in 0..18 {
        let mid = (low + high) * 0.5;
        if cubic_bezier_coordinate(x1, x2, mid) < x {
            low = mid;
        } else {
            high = mid;
        }
    }
    cubic_bezier_coordinate(y1, y2, (low + high) * 0.5)
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Tween {
    None,
    Linear {
        to_frame: u16,
    },
    Eased {
        to_frame: u16,
        easing: Easing,
    },
    /// Morph this keyframe's vector artwork into the vector artwork of the
    /// keyframe at `to_frame`. The placement itself keeps its transform; the
    /// geometry and paint are interpolated by `crate::shape_tween`.
    Shape {
        to_frame: u16,
        easing: Easing,
    },
}

impl Tween {
    pub const fn to_frame(self) -> Option<u16> {
        match self {
            Self::None => None,
            Self::Linear { to_frame }
            | Self::Eased { to_frame, .. }
            | Self::Shape { to_frame, .. } => Some(to_frame),
        }
    }

    pub const fn easing(self) -> Easing {
        match self {
            Self::Eased { easing, .. } | Self::Shape { easing, .. } => easing,
            Self::None | Self::Linear { .. } => Easing::Linear,
        }
    }

    pub const fn is_shape(self) -> bool {
        matches!(self, Self::Shape { .. })
    }

    /// True for tweens that animate the placement itself. Such a placement
    /// behaves as an object; one that is held or shape-tweened is still the
    /// drawing it was.
    pub const fn is_motion(self) -> bool {
        matches!(self, Self::Linear { .. } | Self::Eased { .. })
    }

    pub const fn with_to_frame(self, to_frame: u16) -> Self {
        match self {
            Self::Eased { easing, .. } => Self::Eased { to_frame, easing },
            Self::Shape { easing, .. } => Self::Shape { to_frame, easing },
            Self::None | Self::Linear { .. } => Self::Linear { to_frame },
        }
    }

    pub const fn with_easing(self, easing: Easing) -> Self {
        match self {
            Self::None => Self::None,
            Self::Shape { to_frame, .. } => Self::Shape { to_frame, easing },
            Self::Linear { to_frame } | Self::Eased { to_frame, .. } => {
                if matches!(easing, Easing::Linear) {
                    Self::Linear { to_frame }
                } else {
                    Self::Eased { to_frame, easing }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum BlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Add,
    Overlay,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct BlurFx {
    pub radius_x: f32,
    pub radius_y: f32,
    pub quality: u8,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GlowFx {
    pub color: Rgba,
    pub radius_x: f32,
    pub radius_y: f32,
    pub strength: f32,
    pub quality: u8,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DropShadowFx {
    pub color: Rgba,
    pub blur_radius: f32,
    pub offset_x: f32,
    pub offset_y: f32,
    pub strength: f32,
    #[cfg_attr(feature = "serde", serde(default = "default_shadow_quality"))]
    pub quality: u8,
}

#[cfg(feature = "serde")]
fn default_shadow_quality() -> u8 {
    3
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Q0rgPlaybackMode {
    #[default]
    Loop,
    PlayOnce,
    LoopReversed,
    PlayReversedOnce,
    SingleFrame,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Q0rgPlayback {
    pub mode: Q0rgPlaybackMode,
    /// Playback rate, where 100 is 1x. Valid authored rates are 1..=10_000.
    pub speed_percent: u16,
    /// Authored playback follows this instance's continuous placement clock.
    /// False preserves the parent-clock behavior of legacy all-default symbols.
    pub placement_relative: bool,
    /// Inclusive first frame of the playback range.
    pub first_frame: u16,
    /// Inclusive last frame. None follows the q0rg's current final frame.
    pub last_frame: Option<u16>,
    /// Frame used when mode is SingleFrame or Manual.
    pub single_frame: u16,
}

impl Default for Q0rgPlayback {
    fn default() -> Self {
        Self {
            mode: Q0rgPlaybackMode::Loop,
            speed_percent: 100,
            placement_relative: false,
            first_frame: 0,
            last_frame: None,
            single_frame: 0,
        }
    }
}

impl Q0rgPlayback {
    /// A full range follows future symbol length changes. Any custom endpoint
    /// freezes both bounds until the user explicitly restores the full range.
    pub fn set_range(&mut self, first: u16, last: u16, frame_count: u16) {
        self.placement_relative = true;
        self.first_frame = first.min(last);
        self.last_frame = if self.first_frame == 0 && last == frame_count.saturating_sub(1) {
            None
        } else {
            Some(last)
        };
    }

    pub fn follows_symbol_length(self) -> bool {
        self.first_frame == 0 && self.last_frame.is_none()
    }

    pub fn resolve(self, parent_frame: u16, placement_frame: u16, frame_count: u16) -> u16 {
        if frame_count == 0 {
            return 0;
        }
        // Old q1s/q0s files had no per-instance playback metadata and rendered
        // nested q0rgs directly on the parent timeline clock. Keep that exact
        // behavior for the all-default value so loading an old project cannot
        // silently retime its existing symbols. Any authored playback/range
        // setting switches to placement-relative time below.
        if self == Self::default() {
            return parent_frame % frame_count;
        }
        let max_frame = frame_count - 1;
        if matches!(
            self.mode,
            Q0rgPlaybackMode::SingleFrame | Q0rgPlaybackMode::Manual
        ) {
            return self.single_frame.min(max_frame);
        }
        let first = self.first_frame.min(max_frame);
        let last = self
            .last_frame
            .unwrap_or(max_frame)
            .min(max_frame)
            .max(first);
        let span = u32::from(last - first) + 1;
        let elapsed = u32::from(parent_frame.saturating_sub(placement_frame))
            * u32::from(self.speed_percent.clamp(1, 10_000))
            / 100;
        match self.mode {
            Q0rgPlaybackMode::Loop => first + (elapsed % span) as u16,
            Q0rgPlaybackMode::PlayOnce => {
                first.saturating_add(elapsed.min(u32::from(last - first)) as u16)
            }
            Q0rgPlaybackMode::LoopReversed => last - (elapsed % span) as u16,
            Q0rgPlaybackMode::PlayReversedOnce => last
                .saturating_sub(elapsed.min(u32::from(last - first)) as u16)
                .max(first),
            Q0rgPlaybackMode::SingleFrame => self.single_frame.min(max_frame),
            Q0rgPlaybackMode::Manual => self.single_frame.min(max_frame),
        }
    }
}

/// Playback origins for continuous display-object tracks. Keyframes capture
/// visual state, but do not restart the same symbol/media instance. An absent
/// instance, changed target or changed playback range starts a new segment.
pub fn placement_playback_start_frames(layer: &Layer) -> Vec<u16> {
    if layer.placements.is_empty() {
        return Vec::new();
    }
    let mut by_frame: Vec<(u16, usize)> = Vec::with_capacity(layer.placements.len());
    let mut is_sorted = true;
    let mut last_frame = 0u16;
    for (index, placement) in layer.placements.iter().enumerate() {
        if placement.frame < last_frame {
            is_sorted = false;
        }
        last_frame = placement.frame;
        by_frame.push((placement.frame, index));
    }
    if !is_sorted {
        by_frame.sort_by_key(|&(frame, _)| frame);
    }

    let mut explicit = layer.explicit_keyframes.clone();
    explicit.sort_unstable();
    explicit.dedup();

    let mut starts = vec![0u16; layer.placements.len()];
    let mut previous = HashMap::<(u32, u8, u16, usize), (usize, u16)>::new();
    let mut current = HashMap::<(u32, u8, u16, usize), (usize, u16)>::new();
    let mut occurrences = HashMap::<(u8, u16), usize>::new();

    let mut explicit_idx = 0usize;
    let mut pos = 0usize;
    while pos < by_frame.len() {
        let frame = by_frame[pos].0;
        let mut saw_empty_explicit = false;
        while explicit
            .get(explicit_idx)
            .is_some_and(|&candidate| candidate < frame)
        {
            saw_empty_explicit = true;
            explicit_idx += 1;
        }
        if saw_empty_explicit {
            previous.clear();
        }
        while explicit.get(explicit_idx) == Some(&frame) {
            explicit_idx += 1;
        }

        let end = by_frame[pos..]
            .iter()
            .position(|&(candidate, _)| candidate != frame)
            .map_or(by_frame.len(), |offset| pos + offset);

        current.clear();
        occurrences.clear();
        for &(_, index) in &by_frame[pos..end] {
            let placement = &layer.placements[index];
            let target = match placement.target {
                Target::Asset(id) => (0, id),
                Target::Q0rg(id) => (1, id),
            };
            let occurrence = occurrences.entry(target).or_default();
            // Legacy id-less placements follow target + occurrence. Persistent
            // identities keep separate copies independent even after reordering.
            let key = if placement.instance_id == 0 {
                (0, target.0, target.1, *occurrence)
            } else {
                (placement.instance_id, 0, 0, 0)
            };
            *occurrence += 1;
            let start = previous
                .get(&key)
                .and_then(|&(previous_index, start)| {
                    let previous = &layer.placements[previous_index];
                    (previous.target == placement.target
                        && previous.fx.q0rg_playback == placement.fx.q0rg_playback)
                        .then_some(start)
                })
                .unwrap_or(placement.frame);
            starts[index] = start;
            current.insert(key, (index, start));
        }
        std::mem::swap(&mut previous, &mut current);
        pos = end;
    }
    starts
}

/// Resolve isolated FX/property queries without losing their host track clock.
pub fn placement_playback_start_frame(
    project: &ProjectV2,
    host_q0rg_id: u16,
    placement: &Placement,
) -> u16 {
    let Some(host) = project.q0rgs.iter().find(|q| q.q0rg_id == host_q0rg_id) else {
        return placement.frame;
    };
    // Normal render queries borrow the original placement. Avoid confusing two
    // identical id-less copies on different layers when finding that source.
    for layer in &host.layers {
        if let Some(index) = layer
            .placements
            .iter()
            .position(|p| std::ptr::eq(p, placement))
        {
            return placement_playback_start_frames(layer)[index];
        }
    }
    if placement.instance_id != 0 {
        for layer in &host.layers {
            if let Some(index) = layer.placements.iter().position(|p| {
                p.instance_id == placement.instance_id
                    && p.frame == placement.frame
                    && p.target == placement.target
            }) {
                return placement_playback_start_frames(layer)[index];
            }
        }
    }
    placement.frame
}

pub fn resolve_q0rg_playback_frame(
    project: &ProjectV2,
    child_q0rg_id: u16,
    parent_frame: u16,
    placement_frame: u16,
    playback: Q0rgPlayback,
) -> u16 {
    let frame_count = project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == child_q0rg_id)
        .map(|q0rg| q0rg.frame_count)
        .unwrap_or(1);
    playback.resolve(parent_frame, placement_frame, frame_count)
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TintFx {
    pub color: Rgba,
    pub amount: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PlacementFx {
    pub opacity: f32,
    pub tint: Option<TintFx>,
    pub blend_mode: BlendMode,
    pub blur: Option<BlurFx>,
    pub glow: Option<GlowFx>,
    pub shadow: Option<DropShadowFx>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub outline: Option<Outline2d>,
    pub audio_gain: f32,
    pub audio_muted: bool,
    pub q0rg_playback: Q0rgPlayback,
    /// Its place in 3D. `None` keeps a drawing flat; a model without one
    /// sits at depth 0, unturned, in its rest pose.
    pub three: Option<crate::three::Space3d>,
}

impl Default for PlacementFx {
    fn default() -> Self {
        Self {
            opacity: 1.0,
            tint: None,
            blend_mode: BlendMode::Normal,
            blur: None,
            glow: None,
            shadow: None,
            outline: None,
            audio_gain: 1.0,
            audio_muted: false,
            q0rg_playback: Q0rgPlayback::default(),
            three: None,
        }
    }
}

impl PlacementFx {
    pub fn is_identity(self) -> bool {
        let blur_identity = self
            .blur
            .is_none_or(|blur| blur.radius_x <= 1.0e-6 && blur.radius_y <= 1.0e-6);
        let glow_identity = self
            .glow
            .is_none_or(|glow| glow.strength <= 1.0e-6 || glow.color.a == 0);
        let shadow_identity = self
            .shadow
            .is_none_or(|shadow| shadow.strength <= 1.0e-6 || shadow.color.a == 0);
        self.tint.is_none_or(|tint| tint.amount <= 1.0e-6)
            && self.opacity >= 0.999_999
            && self.blend_mode == BlendMode::Normal
            && blur_identity
            && glow_identity
            && shadow_identity
            && self
                .outline
                .is_none_or(|outline| outline.width <= 0.0 || outline.color.a == 0)
    }

    pub fn lerp_to(self, target: Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        Self {
            opacity: lerp_f32(self.opacity, target.opacity, t),
            tint: match (self.tint, target.tint) {
                (None, None) => None,
                (a, b) => {
                    let a = a.unwrap_or_else(|| TintFx {
                        color: b.unwrap().color,
                        amount: 0.0,
                    });
                    let b = b.unwrap_or(TintFx {
                        color: a.color,
                        amount: 0.0,
                    });
                    Some(TintFx {
                        color: Rgba {
                            r: lerp_u8(a.color.r, b.color.r, t),
                            g: lerp_u8(a.color.g, b.color.g, t),
                            b: lerp_u8(a.color.b, b.color.b, t),
                            a: 255,
                        },
                        amount: lerp_f32(a.amount, b.amount, t),
                    })
                }
            },
            blend_mode: if t >= 1.0 {
                target.blend_mode
            } else {
                self.blend_mode
            },
            blur: lerp_blur(self.blur, target.blur, t),
            glow: lerp_glow(self.glow, target.glow, t),
            shadow: lerp_shadow(self.shadow, target.shadow, t),
            outline: match (self.outline, target.outline) {
                (None, None) => None,
                (a, b) => {
                    let a = a.unwrap_or_else(|| Outline2d {
                        width: 0.0,
                        ..b.unwrap()
                    });
                    let b = b.unwrap_or(Outline2d { width: 0.0, ..a });
                    Some(Outline2d {
                        width: lerp_f32(a.width, b.width, t),
                        color: Rgba {
                            r: lerp_u8(a.color.r, b.color.r, t),
                            g: lerp_u8(a.color.g, b.color.g, t),
                            b: lerp_u8(a.color.b, b.color.b, t),
                            a: lerp_u8(a.color.a, b.color.a, t),
                        },
                    })
                }
            },
            audio_gain: lerp_f32(self.audio_gain, target.audio_gain, t),
            audio_muted: if t >= 1.0 {
                target.audio_muted
            } else {
                self.audio_muted
            },
            q0rg_playback: if t >= 1.0 {
                target.q0rg_playback
            } else {
                self.q0rg_playback
            },
            three: match (self.three, target.three) {
                (None, None) => None,
                (Some(a), Some(b)) => Some(a.lerp_to(b, t)),
                (None, Some(b)) => Some(
                    crate::three::Space3d {
                        clip: b.clip,
                        clip_time: b.clip_time,
                        clip_speed: b.clip_speed,
                        ..crate::three::Space3d::default()
                    }
                    .lerp_to(b, t),
                ),
                (Some(_), None) if t >= 1.0 => None,
                (Some(a), None) => Some(a.lerp_to(
                    crate::three::Space3d {
                        clip: a.clip,
                        clip_time: a.clip_time,
                        clip_speed: a.clip_speed,
                        ..crate::three::Space3d::default()
                    },
                    t,
                )),
            },
        }
    }
}

fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    lerp_f32(f32::from(a), f32::from(b), t)
        .round()
        .clamp(0.0, 255.0) as u8
}

fn lerp_rgba(a: Rgba, b: Rgba, t: f32) -> Rgba {
    Rgba {
        r: lerp_u8(a.r, b.r, t),
        g: lerp_u8(a.g, b.g, t),
        b: lerp_u8(a.b, b.b, t),
        a: lerp_u8(a.a, b.a, t),
    }
}

fn lerp_blur(a: Option<BlurFx>, b: Option<BlurFx>, t: f32) -> Option<BlurFx> {
    match (a, b) {
        (None, None) => None,
        (Some(a), Some(b)) => Some(BlurFx {
            radius_x: lerp_f32(a.radius_x, b.radius_x, t),
            radius_y: lerp_f32(a.radius_y, b.radius_y, t),
            quality: if t >= 1.0 { b.quality } else { a.quality },
        }),
        (None, Some(b)) => Some(BlurFx {
            radius_x: lerp_f32(0.0, b.radius_x, t),
            radius_y: lerp_f32(0.0, b.radius_y, t),
            quality: b.quality,
        }),
        (Some(a), None) => (t < 1.0).then_some(BlurFx {
            radius_x: lerp_f32(a.radius_x, 0.0, t),
            radius_y: lerp_f32(a.radius_y, 0.0, t),
            quality: a.quality,
        }),
    }
}

fn lerp_glow(a: Option<GlowFx>, b: Option<GlowFx>, t: f32) -> Option<GlowFx> {
    match (a, b) {
        (None, None) => None,
        (Some(a), Some(b)) => Some(GlowFx {
            color: lerp_rgba(a.color, b.color, t),
            radius_x: lerp_f32(a.radius_x, b.radius_x, t),
            radius_y: lerp_f32(a.radius_y, b.radius_y, t),
            strength: lerp_f32(a.strength, b.strength, t),
            quality: if t >= 1.0 { b.quality } else { a.quality },
        }),
        (None, Some(b)) => Some(GlowFx {
            color: b.color,
            radius_x: b.radius_x,
            radius_y: b.radius_y,
            strength: lerp_f32(0.0, b.strength, t),
            quality: b.quality,
        }),
        (Some(a), None) => (t < 1.0).then_some(GlowFx {
            strength: lerp_f32(a.strength, 0.0, t),
            ..a
        }),
    }
}

fn lerp_shadow(a: Option<DropShadowFx>, b: Option<DropShadowFx>, t: f32) -> Option<DropShadowFx> {
    match (a, b) {
        (None, None) => None,
        (Some(a), Some(b)) => Some(DropShadowFx {
            color: lerp_rgba(a.color, b.color, t),
            blur_radius: lerp_f32(a.blur_radius, b.blur_radius, t),
            offset_x: lerp_f32(a.offset_x, b.offset_x, t),
            offset_y: lerp_f32(a.offset_y, b.offset_y, t),
            strength: lerp_f32(a.strength, b.strength, t),
            quality: if t < 0.5 { a.quality } else { b.quality },
        }),
        (None, Some(b)) => Some(DropShadowFx {
            strength: lerp_f32(0.0, b.strength, t),
            ..b
        }),
        (Some(a), None) => (t < 1.0).then_some(DropShadowFx {
            strength: lerp_f32(a.strength, 0.0, t),
            ..a
        }),
    }
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Placement {
    /// Persistent logical display-object identity. Zero means "not assigned"
    /// and is valid for ordinary unrigged content; rig bindings always require
    /// a non-zero id.
    pub instance_id: u32,
    pub frame: u16,
    pub target: Target,
    pub transform: Transform2D,
    /// Authored transform anchor in the target's local coordinates. None keeps
    /// the legacy origin until the editor assigns its default artwork centre.
    pub pivot: Option<Vec2>,
    pub tween: Tween,
    pub fx: PlacementFx,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Layer {
    pub layer_id: u16,
    /// `None` inherits the owning q0rg's shared duration. `Some(n)` stores a
    /// layer-local duration, so trailing held or empty cells can be removed
    /// without changing other layers or manufacturing a blank keyframe.
    pub timeline_frame_count: Option<u16>,
    pub name: String,
    /// Explicit keyframe markers. Placement frames are keyframes implicitly;
    /// this list is what lets a layer contain a real keyframe with no content.
    pub explicit_keyframes: Vec<u16>,
    pub placements: Vec<Placement>,
}

impl Layer {
    /// Sorted, deduplicated union of explicit markers and placement frames.
    pub fn keyframe_frames(&self) -> Vec<u16> {
        let mut frames = self.explicit_keyframes.clone();
        frames.extend(self.placements.iter().map(|placement| placement.frame));
        frames.sort_unstable();
        frames.dedup();
        frames
    }

    pub fn has_keyframe(&self, frame: u16) -> bool {
        self.explicit_keyframes.contains(&frame)
            || self
                .placements
                .iter()
                .any(|placement| placement.frame == frame)
    }

    pub fn is_blank_keyframe(&self, frame: u16) -> bool {
        self.explicit_keyframes.contains(&frame)
            && !self
                .placements
                .iter()
                .any(|placement| placement.frame == frame)
    }

    pub fn ensure_explicit_keyframe(&mut self, frame: u16) {
        self.extend_timeline_through(frame);
        if !self.explicit_keyframes.contains(&frame) {
            self.explicit_keyframes.push(frame);
            self.explicit_keyframes.sort_unstable();
        }
    }

    pub fn extend_timeline_through(&mut self, frame: u16) {
        let needed = frame.saturating_add(1);
        if let Some(frame_count) = &mut self.timeline_frame_count {
            *frame_count = (*frame_count).max(needed);
        }
    }

    pub fn push_placement(&mut self, placement: Placement) {
        self.extend_timeline_through(placement.frame);
        if let Some(to_frame) = placement.tween.to_frame() {
            self.extend_timeline_through(to_frame);
        }
        self.placements.push(placement);
    }

    pub fn remove_keyframe(&mut self, frame: u16) -> usize {
        self.explicit_keyframes
            .retain(|candidate| *candidate != frame);
        let before = self.placements.len();
        self.placements.retain(|placement| placement.frame != frame);
        before - self.placements.len()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LayerKey {
    pub q0rg_id: u16,
    pub layer_id: u16,
}

impl LayerKey {
    pub const fn new(q0rg_id: u16, layer_id: u16) -> Self {
        Self { q0rg_id, layer_id }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum LayerKind {
    #[default]
    Normal,
    Folder,
    Mask,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
// Rooms and the server keep projects as JSON written by every editor version:
// a field an older editor never wrote must read as its default, not fail.
#[cfg_attr(feature = "serde", serde(default))]
pub struct LayerMetadata {
    pub kind: LayerKind,
    pub parent_folder_id: Option<u16>,
    /// Mask layer whose alpha clips this layer. The mask layer itself is a
    /// regular keyed layer with `kind == Mask`; masked children retain their
    /// own independent keyframes and placements.
    pub mask_layer_id: Option<u16>,
    pub collapsed: bool,
    /// Hidden layers are omitted from editor rendering and exported playback.
    /// Missing legacy metadata defaults to visible (`false`).
    pub hidden: bool,
    /// Locked layers remain visible but are excluded from artwork editing and
    /// selection. Folder locks apply effectively to their child layers.
    pub locked: bool,
    /// A mask layer previews its clipping in the editor instead of showing
    /// its own artwork. Locking a mask turns it on, as in Animate. Exported
    /// playback always masks; this is only what the editor shows.
    pub mask_preview: bool,
    /// A raster layer: its keyframes hold pixel drawings, and the raster
    /// tools paint on it. Everything else about it is an ordinary layer.
    pub raster: bool,
    pub fx: LayerFx,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Outline2d {
    /// Thickness in output pixels, independent of the artwork transform.
    pub width: f32,
    pub color: Rgba,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct LayerFx {
    pub filters: PlacementFx,
    pub outline: Option<Outline2d>,
}

impl LayerFx {
    pub fn visual(self) -> PlacementFx {
        PlacementFx {
            outline: self.outline.or(self.filters.outline),
            ..self.filters
        }
    }
    pub fn is_identity(self) -> bool {
        self.filters.is_identity()
            && self
                .outline
                .is_none_or(|outline| outline.width <= 0.0 || outline.color.a == 0)
    }

    pub fn has_effects_beyond_opacity(self) -> bool {
        !Self {
            filters: PlacementFx {
                opacity: 1.0,
                ..self.filters
            },
            ..self
        }
        .is_identity()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AudioClip {
    pub q0rg_id: u16,
    pub layer_id: u16,
    pub start_frame: u16,
    pub asset_id: u16,
    pub gain: f32,
    pub muted: bool,
    /// Offset in the source at the shared 48 kHz audio clock; cuts are lossless.
    pub source_offset_samples: u64,
    pub duration_frames: Option<u16>,
    pub pan: f32,
    pub fade_in_ms: u32,
    pub fade_out_ms: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ProjectDependencyKind {
    Movie,
    Q0lang,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ProjectDependencySource {
    External(String),
    Embedded(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ProjectDependencyNode {
    pub node_id: u16,
    pub parent_node_id: Option<u16>,
    pub alias: String,
    pub kind: ProjectDependencyKind,
    pub source: ProjectDependencySource,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ProjectGraph {
    pub nodes: Vec<ProjectDependencyNode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FrameScript {
    pub q0rg_id: u16,
    pub layer_id: u16,
    pub frame: u16,
    pub source: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct InstanceKey {
    pub q0rg_id: u16,
    pub instance_id: u32,
}

impl InstanceKey {
    pub const fn new(q0rg_id: u16, instance_id: u32) -> Self {
        Self {
            q0rg_id,
            instance_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CameraState {
    /// Camera centre in project stage/world coordinates.
    pub center_x: f32,
    pub center_y: f32,
    /// 1.0 means the camera covers exactly the base stage size. Values above
    /// one zoom in; values below one zoom out.
    pub zoom: f32,
    /// Authored radians. This is intentionally not normalized so a tween from
    /// 0 to TAU performs a full revolution instead of collapsing to no motion.
    pub rotation: f32,
}

impl CameraState {
    pub fn identity_for_stage(stage_width: u16, stage_height: u16) -> Self {
        Self {
            center_x: f32::from(stage_width) * 0.5,
            center_y: f32::from(stage_height) * 0.5,
            zoom: 1.0,
            rotation: 0.0,
        }
    }

    fn lerp(self, other: Self, t: f32) -> Self {
        let lerp = |a: f32, b: f32| a + (b - a) * t;

        // `zoom` is the inverse size of the authored camera viewport. Interpolating
        // zoom itself makes the visible camera rectangle shrink/grow hyperbolically,
        // so a Linear camera tween visibly behaves like ease-out/ease-in even though
        // its numeric zoom percentage is linear. Camera motion is authored in view
        // space: centre and viewport size move linearly, while explicit easing shapes
        // `t` before this interpolation.
        let inv_zoom = lerp(self.zoom.recip(), other.zoom.recip());
        Self {
            center_x: lerp(self.center_x, other.center_x),
            center_y: lerp(self.center_y, other.center_y),
            zoom: inv_zoom.recip(),
            rotation: lerp(self.rotation, other.rotation),
        }
    }
}

impl CameraTrack {
    /// Add a key at `frame` holding `state`, unless one is there. A tween
    /// running across `frame` is split there: it now ends at the new key,
    /// which carries the rest of it on to where it was going, so the camera
    /// keeps moving instead of stopping dead and jumping at the end.
    pub fn insert_key(&mut self, frame: u16, state: CameraState) {
        if self.has_keyframe(frame) {
            return;
        }
        let mut carried = Tween::None;
        for key in &mut self.keys {
            if let Some(to_frame) = key.tween.to_frame() {
                if key.frame < frame && frame <= to_frame {
                    if frame < to_frame {
                        carried = key.tween;
                    }
                    key.tween = key.tween.with_to_frame(frame);
                }
            }
        }
        self.keys.push(CameraKey {
            frame,
            state,
            tween: carried,
        });
        self.keys.sort_by_key(|key| key.frame);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CameraKey {
    pub frame: u16,
    pub state: CameraState,
    pub tween: Tween,
}

#[derive(Debug, Clone, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CameraTrack {
    pub enabled: bool,
    pub keys: Vec<CameraKey>,
    /// How many frames the camera runs for, when it ends before its scene
    /// does. From there on the scene shows as if it had no camera. None:
    /// it runs to the scene's end, however long that grows.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub frame_count: Option<u16>,
}

/// A top-level Animate-style scene. Each scene owns one root q0rg timeline;
/// nested q0rgs remain reusable symbols and are not listed here.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ProjectScene {
    pub scene_id: u16,
    pub q0rg_id: u16,
    pub name: String,
}

impl CameraTrack {
    pub fn has_keyframe(&self, frame: u16) -> bool {
        self.keys.iter().any(|key| key.frame == frame)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ProjectRuntimeData {
    pub project_graph: ProjectGraph,
    pub frame_scripts: Vec<FrameScript>,
    #[cfg_attr(feature = "serde", serde(with = "crate::serde_support::pairs"))]
    pub instance_names: HashMap<InstanceKey, String>,
    /// One label per frame; names are unique within their owning q0rg.
    #[cfg_attr(feature = "serde", serde(with = "crate::serde_support::pairs"))]
    pub frame_labels: HashMap<FrameLabelKey, String>,
    /// Authored project camera. Kept outside q0rg layer/display-object data so
    /// camera animation can never mutate object coordinates or become selectable
    /// artwork.
    pub camera: CameraTrack,
    /// Ordered top-level scenes. Empty means a legacy single-scene project,
    /// whose scene is inferred from `meta.entry_q0rg_id`.
    pub scenes: Vec<ProjectScene>,
    /// Nested library folder paths, stored as slash-separated paths.
    pub library_folders: Vec<String>,
    /// Library item placement within a folder. Missing entries belong to root.
    #[cfg_attr(feature = "serde", serde(with = "crate::serde_support::pairs"))]
    pub library_item_folders: HashMap<LibraryItemReference, String>,
    /// Physics setups. Simulations are baked into keyframes; players only
    /// need the worlds marked live, which q0lang drives.
    pub physics: crate::physics::PhysicsData,
    /// Particle emitters, baked like physics; live ones run in q0player.
    pub particles: crate::particles::ParticleData,
    /// Lights. Never baked: every renderer lights the frame itself.
    pub lighting: crate::lighting::LightingData,
    /// 3D cameras, 3D lights and bone poses per timeline.
    pub scene3d: crate::three::Scene3dData,
    /// Layer parenting: each child layer and the layer it hangs from, on
    /// the key's timeline. See `crate::parenting`.
    #[cfg_attr(
        feature = "serde",
        serde(default, with = "crate::serde_support::pairs")
    )]
    pub layer_parents: HashMap<LayerKey, u16>,
    /// The cameras of the scenes after the starting one, by each scene's
    /// root timeline. The starting scene's camera stays in `camera`, so
    /// files and players that know a single camera keep working.
    #[cfg_attr(feature = "serde", serde(default))]
    pub scene_cameras: std::collections::BTreeMap<u16, CameraTrack>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum LibraryItemReference {
    Q0rg(u16),
    Asset(u16),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FrameLabelKey {
    pub q0rg_id: u16,
    pub frame: u16,
}

impl FrameLabelKey {
    pub const fn new(q0rg_id: u16, frame: u16) -> Self {
        Self { q0rg_id, frame }
    }
}

impl ProjectRuntimeData {
    pub fn frame_label(&self, q0rg_id: u16, frame: u16) -> Option<&str> {
        self.frame_labels
            .get(&FrameLabelKey::new(q0rg_id, frame))
            .map(String::as_str)
    }

    /// Exact, case-sensitive lookup; another symbol's labels are never visible.
    pub fn resolve_frame_label(&self, q0rg_id: u16, name: &str) -> Option<u16> {
        self.frame_labels
            .iter()
            .find_map(|(key, label)| (key.q0rg_id == q0rg_id && label == name).then_some(key.frame))
    }
}

pub fn validate_frame_label_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name.trim() != name || name.chars().any(char::is_control) {
        return Err(Error::Validation(
            "frame label must be non-empty, trimmed, and contain no control characters",
        ));
    }
    if name.len() > usize::from(u16::MAX) {
        return Err(Error::Overflow("frame label exceeds u16 string length"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Q0rg {
    pub q0rg_id: u16,
    pub name: String,
    pub frame_count: u16,
    pub script: String,
    pub layers: Vec<Layer>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ProjectV2 {
    pub meta: ProjectMeta,
    pub assets: Vec<Asset>,
    /// Optional user-facing names for assets. Missing entries keep the
    /// deterministic legacy label (for example `Vector 7`).
    pub asset_names: HashMap<u16, String>,
    /// Sparse appearance state for vector assets. Missing entries render with
    /// the legacy fill/stroke path and preserve old project behaviour exactly.
    pub asset_appearances: HashMap<u16, VectorAppearance>,
    /// Sparse structural metadata for timeline layers. Missing entries are
    /// ordinary top-level layers, preserving legacy project behaviour.
    #[cfg_attr(feature = "serde", serde(with = "crate::serde_support::pairs"))]
    pub layer_metadata: HashMap<LayerKey, LayerMetadata>,
    /// Audio clips live beside the visual timeline rather than inside display
    /// placements, so they can never become stage objects or visual keyframes.
    pub audio_clips: Vec<AudioClip>,
    /// Runtime/project-link metadata introduced after the visual/audio core.
    /// Old files decode this as an empty/default block.
    pub runtime: ProjectRuntimeData,
    pub q0rgs: Vec<Q0rg>,
}

impl ProjectV2 {
    pub fn is_scene_root(&self, q0rg_id: u16) -> bool {
        if self.runtime.scenes.is_empty() {
            q0rg_id == self.meta.entry_q0rg_id
        } else {
            self.runtime
                .scenes
                .iter()
                .any(|scene| scene.q0rg_id == q0rg_id)
        }
    }

    /// Return the explicit ordered scene list, or infer the implicit scene used
    /// by project revisions that predate the scene table.
    pub fn scenes(&self) -> Vec<ProjectScene> {
        if !self.runtime.scenes.is_empty() {
            return self.runtime.scenes.clone();
        }
        self.q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == self.meta.entry_q0rg_id)
            .map(|q0rg| {
                let scene_name =
                    if q0rg.name.trim().is_empty() || q0rg.name.chars().any(char::is_control) {
                        "Stage".to_string()
                    } else {
                        q0rg.name.clone()
                    };
                vec![ProjectScene {
                    scene_id: q0rg.q0rg_id,
                    q0rg_id: q0rg.q0rg_id,
                    name: scene_name,
                }]
            })
            .unwrap_or_default()
    }

    pub fn default_camera_state(&self) -> CameraState {
        CameraState::identity_for_stage(self.meta.stage_width, self.meta.stage_height)
    }

    /// The camera of the scene whose root timeline is `q0rg_id`, and a
    /// switched-off one for any other timeline. The starting scene's camera
    /// is `runtime.camera`; every other scene's is in
    /// `runtime.scene_cameras`.
    pub fn scene_camera(&self, q0rg_id: u16) -> &CameraTrack {
        static NO_CAMERA: CameraTrack = CameraTrack {
            enabled: false,
            keys: Vec::new(),
            frame_count: None,
        };
        if q0rg_id == self.meta.entry_q0rg_id {
            &self.runtime.camera
        } else if self.is_scene_root(q0rg_id) {
            self.runtime
                .scene_cameras
                .get(&q0rg_id)
                .unwrap_or(&NO_CAMERA)
        } else {
            &NO_CAMERA
        }
    }

    /// The camera of the scene whose root timeline is `q0rg_id`, to change;
    /// None for a timeline that is not a scene.
    pub fn scene_camera_mut(&mut self, q0rg_id: u16) -> Option<&mut CameraTrack> {
        if q0rg_id == self.meta.entry_q0rg_id {
            Some(&mut self.runtime.camera)
        } else if self.is_scene_root(q0rg_id) {
            Some(self.runtime.scene_cameras.entry(q0rg_id).or_default())
        } else {
            None
        }
    }

    /// Whether `q0rg_id` is a scene whose camera is switched on.
    pub fn camera_on(&self, q0rg_id: u16) -> bool {
        self.scene_camera(q0rg_id).enabled
    }

    /// How many frames the camera of the scene rooted at `q0rg_id` runs
    /// for: its own length when it ends early, else the whole timeline.
    pub fn camera_frame_count(&self, q0rg_id: u16) -> u16 {
        let timeline = self
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .map_or(0, |q0rg| q0rg.frame_count);
        self.scene_camera(q0rg_id)
            .frame_count
            .map_or(timeline, |count| count.min(timeline))
    }

    /// Makes the scene rooted at `q0rg_id` the one the movie starts with.
    /// Each scene keeps its own camera.
    pub fn set_entry_scene(&mut self, q0rg_id: u16) {
        let old = self.meta.entry_q0rg_id;
        if old == q0rg_id {
            return;
        }
        let incoming = self
            .runtime
            .scene_cameras
            .remove(&q0rg_id)
            .unwrap_or_default();
        let outgoing = std::mem::replace(&mut self.runtime.camera, incoming);
        let old_still_a_scene = self.runtime.scenes.iter().any(|scene| scene.q0rg_id == old);
        if old_still_a_scene && outgoing != CameraTrack::default() {
            self.runtime.scene_cameras.insert(old, outgoing);
        }
        self.meta.entry_q0rg_id = q0rg_id;
    }

    /// Evaluate authored camera animation without mutating any scene object.
    /// Disabled/empty camera tracks are exactly the legacy identity view.
    pub fn camera_state_at(&self, frame: u16) -> CameraState {
        self.camera_state_in(self.meta.entry_q0rg_id, frame)
    }

    /// `camera_state_at` for the camera of the scene rooted at `q0rg_id`.
    pub fn camera_state_in(&self, q0rg_id: u16, frame: u16) -> CameraState {
        let track = self.scene_camera(q0rg_id);
        let fallback = self.default_camera_state();
        if !track.enabled
            || track.keys.is_empty()
            || track.frame_count.is_some_and(|count| frame >= count)
        {
            return fallback;
        }
        let Some(source) = track
            .keys
            .iter()
            .filter(|key| key.frame <= frame)
            .max_by_key(|key| key.frame)
            .copied()
        else {
            return fallback;
        };
        let Some(to_frame) = source.tween.to_frame() else {
            return source.state;
        };
        if to_frame <= source.frame || frame >= to_frame {
            return track
                .keys
                .iter()
                .find(|key| key.frame == to_frame)
                .map_or(source.state, |key| key.state);
        }
        let Some(target) = track.keys.iter().find(|key| key.frame == to_frame) else {
            return source.state;
        };
        let span = f32::from(to_frame - source.frame);
        let raw_t = f32::from(frame - source.frame) / span;
        source
            .state
            .lerp(target.state, source.tween.easing().sample(raw_t))
    }

    /// Where the camera is at `frame`: `camera_state_at` (its own keys), carried
    /// along by the layer it follows, if any (see `parenting::CAMERA_LAYER`).
    pub fn camera_world_state_at(&self, frame: u16) -> CameraState {
        self.camera_world_state_in(self.meta.entry_q0rg_id, frame)
    }

    /// `camera_world_state_at` for the scene rooted at `q0rg_id`.
    pub fn camera_world_state_in(&self, q0rg_id: u16, frame: u16) -> CameraState {
        let mut state = self.camera_state_in(q0rg_id, frame);
        let track = self.scene_camera(q0rg_id);
        if track.enabled && !track.keys.is_empty() {
            if let Some((x, y)) = crate::parenting::camera_offset_in(self, q0rg_id, frame) {
                state.center_x += x;
                state.center_y += y;
            }
        }
        state
    }

    /// World/stage -> camera-stage affine. The identity camera produces the
    /// exact identity matrix, preserving legacy pixels and hit-test geometry.
    pub fn camera_affine_at(&self, frame: u16) -> Affine {
        self.camera_affine_in(self.meta.entry_q0rg_id, frame)
    }

    /// `camera_affine_at` for the scene rooted at `q0rg_id`.
    pub fn camera_affine_in(&self, q0rg_id: u16, frame: u16) -> Affine {
        let state = self.camera_world_state_in(q0rg_id, frame);
        let stage_cx = f32::from(self.meta.stage_width) * 0.5;
        let stage_cy = f32::from(self.meta.stage_height) * 0.5;
        let (sin, cos) = state.rotation.sin_cos();
        let a11 = state.zoom * cos;
        let a12 = state.zoom * sin;
        let a21 = -state.zoom * sin;
        let a22 = state.zoom * cos;
        Affine {
            a11,
            a12,
            a21,
            a22,
            tx: stage_cx - a11 * state.center_x - a12 * state.center_y,
            ty: stage_cy - a21 * state.center_x - a22 * state.center_y,
        }
    }
}

/// Gain envelope shared by editor scrubbing, playback and exported movies.
pub fn audio_clip_channel_gain(
    clip: AudioClip,
    local_sample: u64,
    length: u64,
    sample_rate: u32,
    channel: u16,
) -> f32 {
    let fade_in = u64::from(clip.fade_in_ms).saturating_mul(u64::from(sample_rate)) / 1000;
    let fade_out = u64::from(clip.fade_out_ms).saturating_mul(u64::from(sample_rate)) / 1000;
    let attack = if fade_in == 0 {
        1.0
    } else {
        (local_sample as f64 / fade_in as f64).min(1.0) as f32
    };
    let release = if fade_out == 0 {
        1.0
    } else {
        (length.saturating_sub(local_sample + 1) as f64 / fade_out as f64).min(1.0) as f32
    };
    let balance = if channel == 0 {
        1.0 - clip.pan.max(0.0)
    } else {
        1.0 + clip.pan.min(0.0)
    };
    if clip.muted {
        0.0
    } else {
        clip.gain * balance * attack * release
    }
}
pub fn audio_clip_end_frame(project: &ProjectV2, clip: AudioClip) -> Option<u16> {
    let media = project.assets.iter().find_map(|asset| match asset {
        Asset::Q0v(media) if media.asset_id == clip.asset_id => Some(media),
        _ => None,
    })?;
    let header = q0video::q0v::probe_header(&media.bytes).ok()?;
    if !header.spec.audio || header.spec.video {
        return None;
    }
    let source_samples = header
        .audio_samples_per_channel
        .saturating_mul(48_000)
        .div_ceil(u64::from(header.spec.audio_sample_rate.max(1)));
    let remaining = source_samples.checked_sub(clip.source_offset_samples)?;
    if remaining == 0 {
        return None;
    }
    let frames = remaining
        .saturating_mul(u64::from(project.meta.fps.max(1)))
        .div_ceil(48_000)
        .max(1);
    let duration = clip
        .duration_frames
        .map(u64::from)
        .unwrap_or(frames)
        .min(frames);
    let mut end = u64::from(clip.start_frame)
        .saturating_add(duration)
        .min(u64::from(u16::MAX));
    let q0rg = project.q0rgs.iter().find(|q| q.q0rg_id == clip.q0rg_id)?;
    let layer = q0rg
        .layers
        .iter()
        .find(|layer| layer.layer_id == clip.layer_id)?;
    let layer_end = u64::from(
        layer
            .timeline_frame_count
            .unwrap_or(q0rg.frame_count)
            .min(q0rg.frame_count),
    );
    end = end.min(layer_end).max(u64::from(clip.start_frame));
    u16::try_from(end).ok()
}

/// Return the exact deterministic ordering used by the current q1s/q0s writer.
///
/// Asset ids, q0rg ids, placement frame groups, and explicit keyframe markers
/// have no cross-group ordering semantics in the file format. Layer order and
/// the relative order of placements on the same frame remain untouched because
/// they affect rendering.
#[cfg(test)]
pub(crate) fn canonicalized_for_wire(project: &ProjectV2) -> ProjectV2 {
    let mut canonical = project.clone();
    canonical.assets.sort_by_key(Asset::id);
    canonical
        .audio_clips
        .sort_by_key(|clip| (clip.q0rg_id, clip.layer_id, clip.start_frame, clip.asset_id));
    canonical
        .runtime
        .project_graph
        .nodes
        .sort_by_key(|node| node.node_id);
    canonical
        .runtime
        .frame_scripts
        .sort_by_key(|script| (script.q0rg_id, script.frame, script.layer_id));
    canonical.q0rgs.sort_by_key(|q0rg| q0rg.q0rg_id);
    canonical.runtime.scenes = canonical.scenes();
    canonical.runtime.library_folders.sort();
    for q0rg in &mut canonical.q0rgs {
        for layer in &mut q0rg.layers {
            if layer.timeline_frame_count == Some(q0rg.frame_count) {
                layer.timeline_frame_count = None;
            }
            layer.placements.sort_by_key(|placement| placement.frame);
            layer.explicit_keyframes.sort_unstable();
        }
    }
    canonical
}

/// Compare two projects exactly as the current q1s/q0s wire format represents
/// them, without cloning embedded bitmap or q0v payloads.
/// Deterministically assign persistent display-object identities to placements
/// that came from pre-rig project revisions (or other id-less editor data).
/// Existing non-zero ids are preserved. For legacy data the old display-track
/// semantics were target + occurrence on each authored frame, so the migration
/// uses that exact relation only once to bootstrap stable ids.
pub fn assign_missing_instance_ids(project: &mut ProjectV2) -> Result<(), Error> {
    let mut used = project
        .q0rgs
        .iter()
        .flat_map(|q0rg| &q0rg.layers)
        .flat_map(|layer| &layer.placements)
        .filter_map(|placement| (placement.instance_id != 0).then_some(placement.instance_id))
        .collect::<HashSet<_>>();
    let mut next = 1_u32;
    let mut allocate = || -> Result<u32, Error> {
        while next != 0 && used.contains(&next) {
            next = next
                .checked_add(1)
                .ok_or(Error::Overflow("placement instance id space exhausted"))?;
        }
        if next == 0 {
            return Err(Error::Overflow("placement instance id space exhausted"));
        }
        let id = next;
        used.insert(id);
        next = next.checked_add(1).unwrap_or(0);
        Ok(id)
    };

    for q0rg in &mut project.q0rgs {
        for layer in &mut q0rg.layers {
            let mut ordered = (0..layer.placements.len()).collect::<Vec<_>>();
            ordered.sort_by_key(|index| (layer.placements[*index].frame, *index));
            let mut occurrence_by_target = HashMap::<(u8, u16), u16>::new();
            let mut current_frame = None;
            let mut track_ids = HashMap::<(u8, u16, u16), u32>::new();

            // Learn existing identities first so a partially migrated track
            // propagates its already-persistent id to id-less keyframes.
            for index in &ordered {
                let placement = &layer.placements[*index];
                if current_frame != Some(placement.frame) {
                    current_frame = Some(placement.frame);
                    occurrence_by_target.clear();
                }
                let target = match placement.target {
                    Target::Asset(id) => (0_u8, id),
                    Target::Q0rg(id) => (1_u8, id),
                };
                let occurrence = occurrence_by_target.entry(target).or_insert(0);
                let key = (target.0, target.1, *occurrence);
                *occurrence = occurrence.saturating_add(1);
                if placement.instance_id != 0 {
                    track_ids.entry(key).or_insert(placement.instance_id);
                }
            }

            occurrence_by_target.clear();
            current_frame = None;
            for index in ordered {
                let placement = &mut layer.placements[index];
                if current_frame != Some(placement.frame) {
                    current_frame = Some(placement.frame);
                    occurrence_by_target.clear();
                }
                let target = match placement.target {
                    Target::Asset(id) => (0_u8, id),
                    Target::Q0rg(id) => (1_u8, id),
                };
                let occurrence = occurrence_by_target.entry(target).or_insert(0);
                let key = (target.0, target.1, *occurrence);
                *occurrence = occurrence.saturating_add(1);
                if placement.instance_id == 0 {
                    let id = match track_ids.get(&key).copied() {
                        Some(id) => id,
                        None => {
                            let id = allocate()?;
                            track_ids.insert(key, id);
                            id
                        }
                    };
                    placement.instance_id = id;
                }
            }
        }
    }
    validate(project)
}

pub fn wire_equivalent(left: &ProjectV2, right: &ProjectV2) -> bool {
    if left.meta != right.meta
        || left.asset_names != right.asset_names
        || left.asset_appearances != right.asset_appearances
        || left.layer_metadata != right.layer_metadata
        || {
            let mut left_runtime = left.runtime.clone();
            let mut right_runtime = right.runtime.clone();
            left_runtime
                .project_graph
                .nodes
                .sort_by_key(|node| node.node_id);
            right_runtime
                .project_graph
                .nodes
                .sort_by_key(|node| node.node_id);
            left_runtime
                .frame_scripts
                .sort_by_key(|script| (script.q0rg_id, script.frame, script.layer_id));
            right_runtime
                .frame_scripts
                .sort_by_key(|script| (script.q0rg_id, script.frame, script.layer_id));
            left_runtime.scenes = left.scenes();
            right_runtime.scenes = right.scenes();
            left_runtime.library_folders.sort();
            right_runtime.library_folders.sort();
            left_runtime != right_runtime
        }
        || {
            let mut a = left.audio_clips.clone();
            let mut b = right.audio_clips.clone();
            a.sort_by_key(|c| (c.q0rg_id, c.layer_id, c.start_frame, c.asset_id));
            b.sort_by_key(|c| (c.q0rg_id, c.layer_id, c.start_frame, c.asset_id));
            a != b
        }
        || left.assets.len() != right.assets.len()
        || left.q0rgs.len() != right.q0rgs.len()
    {
        return false;
    }

    let mut left_assets = left.assets.iter().collect::<Vec<_>>();
    let mut right_assets = right.assets.iter().collect::<Vec<_>>();
    left_assets.sort_by_key(|asset| asset.id());
    right_assets.sort_by_key(|asset| asset.id());
    if left_assets != right_assets {
        return false;
    }

    let mut left_q0rgs = left.q0rgs.iter().collect::<Vec<_>>();
    let mut right_q0rgs = right.q0rgs.iter().collect::<Vec<_>>();
    left_q0rgs.sort_by_key(|q0rg| q0rg.q0rg_id);
    right_q0rgs.sort_by_key(|q0rg| q0rg.q0rg_id);
    for (left_q0rg, right_q0rg) in left_q0rgs.into_iter().zip(right_q0rgs) {
        if left_q0rg.q0rg_id != right_q0rg.q0rg_id
            || left_q0rg.name != right_q0rg.name
            || left_q0rg.frame_count != right_q0rg.frame_count
            || left_q0rg.script != right_q0rg.script
            || left_q0rg.layers.len() != right_q0rg.layers.len()
        {
            return false;
        }

        for (left_layer, right_layer) in left_q0rg.layers.iter().zip(&right_q0rg.layers) {
            if left_layer.layer_id != right_layer.layer_id
                || left_layer
                    .timeline_frame_count
                    .unwrap_or(left_q0rg.frame_count)
                    != right_layer
                        .timeline_frame_count
                        .unwrap_or(right_q0rg.frame_count)
                || left_layer.name != right_layer.name
                || left_layer.placements.len() != right_layer.placements.len()
                || left_layer.explicit_keyframes.len() != right_layer.explicit_keyframes.len()
            {
                return false;
            }

            let mut left_keyframes = left_layer.explicit_keyframes.clone();
            let mut right_keyframes = right_layer.explicit_keyframes.clone();
            left_keyframes.sort_unstable();
            right_keyframes.sort_unstable();
            if left_keyframes != right_keyframes {
                return false;
            }

            let mut left_placements = left_layer.placements.iter().collect::<Vec<_>>();
            let mut right_placements = right_layer.placements.iter().collect::<Vec<_>>();
            left_placements.sort_by_key(|placement| placement.frame);
            right_placements.sort_by_key(|placement| placement.frame);
            if left_placements != right_placements {
                return false;
            }
        }
    }
    true
}

impl ProjectV2 {
    pub fn layer_metadata(&self, q0rg_id: u16, layer_id: u16) -> LayerMetadata {
        self.layer_metadata
            .get(&LayerKey::new(q0rg_id, layer_id))
            .copied()
            .unwrap_or_default()
    }

    pub fn layer_is_folder(&self, q0rg_id: u16, layer_id: u16) -> bool {
        self.layer_metadata(q0rg_id, layer_id).kind == LayerKind::Folder
    }

    pub fn layer_is_group(&self, q0rg_id: u16, layer_id: u16) -> bool {
        matches!(
            self.layer_metadata(q0rg_id, layer_id).kind,
            LayerKind::Folder | LayerKind::Mask
        )
    }

    pub fn layer_mask_source(&self, q0rg_id: u16, layer_id: u16) -> Option<u16> {
        self.layer_mask_sources(q0rg_id, layer_id).first().copied()
    }

    pub fn layer_mask_sources(&self, q0rg_id: u16, layer_id: u16) -> Vec<u16> {
        let first = self.layer_metadata(q0rg_id, layer_id);
        if first.mask_layer_id.is_none() && first.parent_folder_id.is_none() {
            return Vec::new();
        }
        let mut pending = vec![layer_id];
        let mut visited = HashSet::new();
        let mut sources = Vec::new();
        let mut seen_sources = HashSet::new();
        while let Some(id) = pending.pop() {
            if !visited.insert(id) {
                continue;
            }
            let metadata = self.layer_metadata(q0rg_id, id);
            if let Some(mask_layer_id) = metadata.mask_layer_id {
                if seen_sources.insert(mask_layer_id) {
                    sources.push(mask_layer_id);
                    pending.push(mask_layer_id);
                }
            }
            pending.extend(metadata.parent_folder_id);
        }
        sources
    }

    /// The masks that cut `layer` when drawn: its mask sources that are
    /// mask layers and visible. A hidden mask stops masking, as a hidden
    /// layer stops existing in an export; it never hides what it masks.
    pub fn layer_clipping_masks(&self, q0rg_id: u16, layer_id: u16) -> Vec<u16> {
        let first = self.layer_metadata(q0rg_id, layer_id);
        if first.mask_layer_id.is_none() && first.parent_folder_id.is_none() {
            return Vec::new();
        }
        self.layer_mask_sources(q0rg_id, layer_id)
            .into_iter()
            .filter(|mask_id| {
                self.layer_metadata(q0rg_id, *mask_id).kind == LayerKind::Mask
                    && self.layer_is_visible(q0rg_id, *mask_id)
            })
            .collect()
    }

    pub fn layer_parent_folder(&self, q0rg_id: u16, layer_id: u16) -> Option<u16> {
        self.layer_metadata(q0rg_id, layer_id).parent_folder_id
    }

    /// Number of containing layer folders. Invalid/cyclic transient editor state
    /// is bounded so UI queries can never loop forever before validation runs.
    pub fn layer_folder_depth(&self, q0rg_id: u16, layer_id: u16) -> usize {
        let mut depth = 0usize;
        let mut current = self.layer_parent_folder(q0rg_id, layer_id);
        let mut visited = HashSet::new();
        while let Some(parent_id) = current {
            if !visited.insert(parent_id) || depth >= MAX_LAYER_FOLDER_NESTING_DEPTH {
                break;
            }
            depth += 1;
            current = self.layer_parent_folder(q0rg_id, parent_id);
        }
        depth
    }

    /// True when `layer_id` lives anywhere below `ancestor_folder_id`.
    pub fn layer_is_descendant_of(
        &self,
        q0rg_id: u16,
        layer_id: u16,
        ancestor_folder_id: u16,
    ) -> bool {
        let mut current = self.layer_parent_folder(q0rg_id, layer_id);
        let mut visited = HashSet::new();
        while let Some(parent_id) = current {
            if parent_id == ancestor_folder_id {
                return true;
            }
            if !visited.insert(parent_id) || visited.len() > MAX_LAYER_FOLDER_NESTING_DEPTH {
                return false;
            }
            current = self.layer_parent_folder(q0rg_id, parent_id);
        }
        false
    }

    /// Whether artwork on this layer should be rendered. Hidden state inherits
    /// through containing folders and the source layer of a mask.
    pub fn layer_is_visible(&self, q0rg_id: u16, layer_id: u16) -> bool {
        let metadata = self.layer_metadata(q0rg_id, layer_id);
        if metadata.hidden {
            return false;
        }
        let Some(mut next_id) = metadata.parent_folder_id else {
            return true;
        };
        let mut visited = [0u16; MAX_LAYER_FOLDER_NESTING_DEPTH * 2 + 2];
        visited[0] = layer_id;
        let mut visited_len = 1usize;
        loop {
            if visited[..visited_len].contains(&next_id) || visited_len >= visited.len() {
                return false;
            }
            visited[visited_len] = next_id;
            visited_len += 1;
            let parent_meta = self.layer_metadata(q0rg_id, next_id);
            if parent_meta.hidden {
                return false;
            }
            // Folders hide what is in them. A mask does not hide what it
            // masks: a hidden mask just stops masking.
            match parent_meta.parent_folder_id {
                Some(parent_id) => next_id = parent_id,
                None => return true,
            }
        }
    }

    /// Whether artwork on this layer is protected from editing. Lock state
    /// inherits through containing folders while preserving local flags.
    /// An embedding editor's read-only overlay also counts as locked.
    pub fn layer_is_locked(&self, q0rg_id: u16, layer_id: u16) -> bool {
        if layer_is_read_only(q0rg_id, layer_id) {
            return true;
        }
        let metadata = self.layer_metadata(q0rg_id, layer_id);
        if metadata.locked {
            return true;
        }
        let Some(mut next_id) = metadata.parent_folder_id else {
            return false;
        };
        let mut visited = [0u16; MAX_LAYER_FOLDER_NESTING_DEPTH * 2 + 2];
        visited[0] = layer_id;
        let mut visited_len = 1usize;
        loop {
            if visited[..visited_len].contains(&next_id) || visited_len >= visited.len() {
                return true;
            }
            visited[visited_len] = next_id;
            visited_len += 1;
            let parent_meta = self.layer_metadata(q0rg_id, next_id);
            if parent_meta.locked {
                return true;
            }
            match parent_meta.parent_folder_id {
                Some(parent_id) => next_id = parent_id,
                None => return false,
            }
        }
    }
}

/// Layers by (q0rg_id, layer_id), shared without copying between frames.
pub type LayerSet = Arc<HashSet<(u16, u16)>>;

std::thread_local! {
    /// Layers the embedding editor treats as read-only on this thread, on top
    /// of their own lock flags: in a shared q0editor room, the layers this
    /// participant may not edit. Keyed by (q0rg_id, layer_id).
    static READ_ONLY_LAYERS: std::cell::RefCell<Option<LayerSet>> =
        const { std::cell::RefCell::new(None) };
}

/// Replace this thread's read-only overlay; `None` clears it.
pub fn set_read_only_layers(layers: Option<LayerSet>) {
    READ_ONLY_LAYERS.with(|overlay| *overlay.borrow_mut() = layers);
}

/// Whether the overlay, not the layer's own lock flag, protects this layer.
pub fn layer_is_read_only(q0rg_id: u16, layer_id: u16) -> bool {
    READ_ONLY_LAYERS.with(|overlay| {
        overlay
            .borrow()
            .as_ref()
            .is_some_and(|layers| layers.contains(&(q0rg_id, layer_id)))
    })
}

fn rig_uses_pro_extensions(rig: &RigAsset) -> bool {
    rig.controls
        .iter()
        .any(|control| control.kind == RigControlKind::Toggle)
        || rig.constraints.iter().any(|constraint| {
            matches!(
                constraint,
                RigConstraint::PositionLimit { .. }
                    | RigConstraint::Aim { .. }
                    | RigConstraint::Transform { .. }
                    | RigConstraint::Distance { .. }
            )
        })
        || rig.channels.iter().any(|channel| {
            matches!(
                channel.property,
                RigPropertyRef::NodeTx(_)
                    | RigPropertyRef::NodeTy(_)
                    | RigPropertyRef::NodeScaleX(_)
                    | RigPropertyRef::NodeScaleY(_)
            )
        })
        || rig.drivers.iter().any(|driver| {
            matches!(
                driver.target,
                RigPropertyRef::NodeTx(_)
                    | RigPropertyRef::NodeTy(_)
                    | RigPropertyRef::NodeScaleX(_)
                    | RigPropertyRef::NodeScaleY(_)
            )
        })
        || rig.poses.iter().any(|pose| {
            pose.values.iter().any(|value| {
                matches!(
                    value.property,
                    RigPropertyRef::NodeTx(_)
                        | RigPropertyRef::NodeTy(_)
                        | RigPropertyRef::NodeScaleX(_)
                        | RigPropertyRef::NodeScaleY(_)
                )
            })
        })
}

fn validate_rig_asset(rig: &RigAsset) -> Result<(), Error> {
    if rig.nodes.len() > usize::from(u16::MAX)
        || rig.controls.len() > usize::from(u16::MAX)
        || rig.constraints.len() > usize::from(u16::MAX)
        || rig.channels.len() > usize::from(u16::MAX)
        || rig.drivers.len() > usize::from(u16::MAX)
        || rig.poses.len() > usize::from(u16::MAX)
        || rig.deformers.len() > usize::from(u16::MAX)
        || rig.pose_drivers.len() > usize::from(u16::MAX)
        || rig.mirror_pairs.len() > usize::from(u16::MAX)
        || rig.variants.len() > usize::from(u16::MAX)
    {
        return Err(Error::Overflow("rig collection count exceeds u16"));
    }

    let node_ids = rig
        .nodes
        .iter()
        .map(|node| node.node_id)
        .collect::<HashSet<_>>();
    if node_ids.len() != rig.nodes.len() {
        return Err(Error::Validation("rig node_id must be unique"));
    }
    let control_ids = rig
        .controls
        .iter()
        .map(|control| control.control_id)
        .collect::<HashSet<_>>();
    if control_ids.len() != rig.controls.len() {
        return Err(Error::Validation("rig control_id must be unique"));
    }
    let constraint_ids = rig
        .constraints
        .iter()
        .map(RigConstraint::id)
        .collect::<HashSet<_>>();
    if constraint_ids.len() != rig.constraints.len() {
        return Err(Error::Validation("rig constraint_id must be unique"));
    }

    let driver_ids = rig
        .drivers
        .iter()
        .map(|driver| driver.driver_id)
        .collect::<HashSet<_>>();
    if driver_ids.len() != rig.drivers.len() {
        return Err(Error::Validation("rig driver_id must be unique"));
    }
    let pose_ids = rig
        .poses
        .iter()
        .map(|pose| pose.pose_id)
        .collect::<HashSet<_>>();
    if pose_ids.len() != rig.poses.len() {
        return Err(Error::Validation("rig pose_id must be unique"));
    }

    let mut binding_ids = HashSet::new();
    for node in &rig.nodes {
        if let Some(binding) = node.binding {
            if binding.instance_id == 0 {
                return Err(Error::Validation(
                    "rig display binding instance_id must be non-zero",
                ));
            }
            if !binding_ids.insert(binding.instance_id) {
                return Err(Error::Validation(
                    "rig display binding instance_id must be unique",
                ));
            }
        }
    }
    let mut direct_drivers = HashSet::new();
    for control in &rig.controls {
        let Some(node_id) = control.target_node else {
            continue;
        };
        let kind = match control.kind {
            RigControlKind::Position2D => Some(0_u8),
            RigControlKind::Rotation => Some(1_u8),
            RigControlKind::Slider | RigControlKind::Toggle => None,
        };
        if let Some(kind) = kind {
            if !direct_drivers.insert((node_id, kind)) {
                return Err(Error::Validation(
                    "rig direct control driver must be unique",
                ));
            }
        }
    }

    for node in &rig.nodes {
        if ![
            node.rest.tx,
            node.rest.ty,
            node.rest.sx,
            node.rest.sy,
            node.rest.rotation,
            node.rest.skew_x,
            node.rest.skew_y,
            node.length,
        ]
        .into_iter()
        .all(f32::is_finite)
        {
            return Err(Error::Validation("rig node transform must be finite"));
        }
        if node.rest.sx <= 0.0 || node.rest.sy <= 0.0 || node.length < 0.0 {
            return Err(Error::Validation("rig node scale/length is invalid"));
        }
        if let Some(parent) = node.parent {
            if parent == node.node_id || !node_ids.contains(&parent) {
                return Err(Error::Validation("rig node parent is invalid"));
            }
        }
        if let Some(binding) = node.binding {
            if ![
                binding.bind_offset.a11,
                binding.bind_offset.a12,
                binding.bind_offset.a21,
                binding.bind_offset.a22,
                binding.bind_offset.tx,
                binding.bind_offset.ty,
            ]
            .into_iter()
            .all(f32::is_finite)
            {
                return Err(Error::Validation("rig binding transform must be finite"));
            }
        }
    }

    // Parent graph must be acyclic.
    for node in &rig.nodes {
        let mut current = node.parent;
        let mut visited = HashSet::new();
        while let Some(parent) = current {
            if !visited.insert(parent) || parent == node.node_id {
                return Err(Error::Validation("rig node parent cycle"));
            }
            current = rig
                .nodes
                .iter()
                .find(|candidate| candidate.node_id == parent)
                .and_then(|candidate| candidate.parent);
        }
    }

    for control in &rig.controls {
        if control
            .target_node
            .is_some_and(|node| !node_ids.contains(&node))
        {
            return Err(Error::Validation("rig control references a missing node"));
        }
        if ![
            control.rest_x,
            control.rest_y,
            control.rest_value,
            control.min_value,
            control.max_value,
        ]
        .into_iter()
        .all(f32::is_finite)
            || control.min_value > control.max_value
        {
            return Err(Error::Validation("rig control range/value is invalid"));
        }
        if control.kind == RigControlKind::Toggle
            && (control.target_node.is_some()
                || control.min_value != 0.0
                || control.max_value != 1.0
                || (control.rest_value != 0.0 && control.rest_value != 1.0))
        {
            return Err(Error::Validation("rig toggle control must use a 0/1 range"));
        }
    }

    for constraint in &rig.constraints {
        let targetless_position_control = |control_id: u16| {
            rig.controls.iter().any(|control| {
                control.control_id == control_id
                    && control.kind == RigControlKind::Position2D
                    && control.target_node.is_none()
            })
        };
        match *constraint {
            RigConstraint::RotationLimit {
                node_id,
                min_radians,
                max_radians,
                ..
            } => {
                if !node_ids.contains(&node_id)
                    || !min_radians.is_finite()
                    || !max_radians.is_finite()
                    || min_radians > max_radians
                {
                    return Err(Error::Validation("rig rotation limit is invalid"));
                }
            }
            RigConstraint::PositionLimit {
                node_id,
                min_x,
                max_x,
                min_y,
                max_y,
                ..
            } => {
                if !node_ids.contains(&node_id)
                    || ![min_x, max_x, min_y, max_y].into_iter().all(f32::is_finite)
                    || min_x > max_x
                    || min_y > max_y
                {
                    return Err(Error::Validation("rig position limit is invalid"));
                }
            }
            RigConstraint::Aim {
                node_id,
                target_control,
                angle_offset,
                weight,
                ..
            } => {
                if !node_ids.contains(&node_id)
                    || !targetless_position_control(target_control)
                    || !angle_offset.is_finite()
                    || !weight.is_finite()
                    || !(0.0..=1.0).contains(&weight)
                {
                    return Err(Error::Validation("rig aim constraint is invalid"));
                }
            }
            RigConstraint::Transform {
                node_id,
                target_node,
                position_weight,
                rotation_weight,
                ..
            } => {
                if !node_ids.contains(&node_id)
                    || !node_ids.contains(&target_node)
                    || node_id == target_node
                    || !position_weight.is_finite()
                    || !rotation_weight.is_finite()
                    || !(0.0..=1.0).contains(&position_weight)
                    || !(0.0..=1.0).contains(&rotation_weight)
                {
                    return Err(Error::Validation("rig transform constraint is invalid"));
                }
            }
            RigConstraint::Distance {
                node_id,
                target_control,
                min_distance,
                max_distance,
                weight,
                ..
            } => {
                if !node_ids.contains(&node_id)
                    || !targetless_position_control(target_control)
                    || !min_distance.is_finite()
                    || !max_distance.is_finite()
                    || min_distance < 0.0
                    || min_distance > max_distance
                    || !weight.is_finite()
                    || !(0.0..=1.0).contains(&weight)
                {
                    return Err(Error::Validation("rig distance constraint is invalid"));
                }
            }
            RigConstraint::TwoBoneIk {
                root_node,
                mid_node,
                tip_node,
                target_control,
                pole_control,
                weight,
                max_stretch,
                ..
            } => {
                if !node_ids.contains(&root_node)
                    || !node_ids.contains(&mid_node)
                    || !node_ids.contains(&tip_node)
                    || root_node == mid_node
                    || mid_node == tip_node
                    || root_node == tip_node
                    || !targetless_position_control(target_control)
                    || pole_control.is_some_and(|id| !targetless_position_control(id))
                    || !weight.is_finite()
                    || !(0.0..=1.0).contains(&weight)
                    || !max_stretch.is_finite()
                    || max_stretch < 1.0
                {
                    return Err(Error::Validation("rig two-bone ik is invalid"));
                }
                let mid = rig
                    .nodes
                    .iter()
                    .find(|node| node.node_id == mid_node)
                    .unwrap();
                let tip = rig
                    .nodes
                    .iter()
                    .find(|node| node.node_id == tip_node)
                    .unwrap();
                if mid.parent != Some(root_node) || tip.parent != Some(mid_node) {
                    return Err(Error::Validation("rig ik chain must be root -> mid -> tip"));
                }
            }
        }
    }

    // The node dependency graph combines hierarchy and transform constraints.
    // A cycle would make evaluation order-dependent, so reject it up front.
    let mut dependencies = rig
        .nodes
        .iter()
        .map(|node| {
            let mut deps = Vec::new();
            if let Some(parent) = node.parent {
                deps.push(parent);
            }
            (node.node_id, deps)
        })
        .collect::<HashMap<_, _>>();
    for constraint in &rig.constraints {
        if let RigConstraint::Transform {
            node_id,
            target_node,
            ..
        } = *constraint
        {
            dependencies.entry(node_id).or_default().push(target_node);
        }
    }
    for start_node in &rig.nodes {
        let mut stack = dependencies
            .get(&start_node.node_id)
            .cloned()
            .unwrap_or_default();
        let mut visited = HashSet::new();
        while let Some(dep) = stack.pop() {
            if dep == start_node.node_id {
                return Err(Error::Validation("rig constraint dependency cycle"));
            }
            if visited.insert(dep) {
                if let Some(next) = dependencies.get(&dep) {
                    stack.extend(next.iter().copied());
                }
            }
        }
    }

    let mut driver_targets = HashSet::new();
    for driver in &rig.drivers {
        let source_is_scalar = rig.controls.iter().any(|control| {
            control.control_id == driver.source_control
                && matches!(
                    control.kind,
                    RigControlKind::Slider | RigControlKind::Toggle
                )
        });
        if !source_is_scalar
            || ![
                driver.source_min,
                driver.source_max,
                driver.target_min,
                driver.target_max,
            ]
            .into_iter()
            .all(f32::is_finite)
            || (driver.source_max - driver.source_min).abs() < 1.0e-9
            || !driver_targets.insert(driver.target)
        {
            return Err(Error::Validation("rig driver is invalid"));
        }
        match driver.target {
            property if property.is_binding_correction() => {
                return Err(Error::Validation(
                    "binding corrections are timeline-only rig properties",
                ));
            }
            RigPropertyRef::NodeTx(id)
            | RigPropertyRef::NodeTy(id)
            | RigPropertyRef::NodeRotation(id)
            | RigPropertyRef::NodeScaleX(id)
            | RigPropertyRef::BindingA11(id)
            | RigPropertyRef::BindingA12(id)
            | RigPropertyRef::BindingA21(id)
            | RigPropertyRef::BindingA22(id)
            | RigPropertyRef::BindingTx(id)
            | RigPropertyRef::BindingTy(id)
            | RigPropertyRef::NodeScaleY(id)
                if !node_ids.contains(&id) =>
            {
                return Err(Error::Validation("rig driver references a missing node"));
            }
            RigPropertyRef::ConstraintWeight(id) if !constraint_ids.contains(&id) => {
                return Err(Error::Validation(
                    "rig driver references a missing constraint",
                ));
            }
            RigPropertyRef::ControlX(_)
            | RigPropertyRef::ControlY(_)
            | RigPropertyRef::ControlValue(_) => {
                return Err(Error::Validation(
                    "rig master drivers cannot target another control",
                ));
            }
            _ => {}
        }
    }
    for pose in &rig.poses {
        if pose.name.trim().is_empty() {
            return Err(Error::Validation("rig pose name must not be empty"));
        }
        if pose.name.len() > usize::from(u16::MAX) {
            return Err(Error::Overflow("rig pose name length exceeds u16"));
        }
        let mut properties = HashSet::new();
        for value in &pose.values {
            if value.property.is_binding_correction() {
                return Err(Error::Validation(
                    "binding corrections are timeline-only rig properties",
                ));
            }
            if !value.value.is_finite() || !properties.insert(value.property) {
                return Err(Error::Validation(
                    "rig pose values must be finite and unique",
                ));
            }
            match value.property {
                RigPropertyRef::ControlX(id)
                | RigPropertyRef::ControlY(id)
                | RigPropertyRef::ControlValue(id)
                    if !control_ids.contains(&id) =>
                {
                    return Err(Error::Validation("rig pose references a missing control"));
                }
                RigPropertyRef::NodeTx(id)
                | RigPropertyRef::NodeTy(id)
                | RigPropertyRef::NodeRotation(id)
                | RigPropertyRef::NodeScaleX(id)
                | RigPropertyRef::BindingA11(id)
                | RigPropertyRef::BindingA12(id)
                | RigPropertyRef::BindingA21(id)
                | RigPropertyRef::BindingA22(id)
                | RigPropertyRef::BindingTx(id)
                | RigPropertyRef::BindingTy(id)
                | RigPropertyRef::NodeScaleY(id)
                    if !node_ids.contains(&id) =>
                {
                    return Err(Error::Validation("rig pose references a missing node"));
                }
                RigPropertyRef::ConstraintWeight(id) if !constraint_ids.contains(&id) => {
                    return Err(Error::Validation(
                        "rig pose references a missing constraint",
                    ));
                }
                _ => {}
            }
        }
    }

    let pose_ids = rig
        .poses
        .iter()
        .map(|pose| pose.pose_id)
        .collect::<HashSet<_>>();
    if pose_ids.len() != rig.poses.len() {
        return Err(Error::Validation("rig pose_id must be unique"));
    }
    let scalar_control = |id: u16| {
        rig.controls.iter().any(|control| {
            control.control_id == id
                && matches!(
                    control.kind,
                    RigControlKind::Slider | RigControlKind::Toggle
                )
        })
    };
    let property_exists = |property: RigPropertyRef| match property {
        property if property.is_binding_correction() => false,
        RigPropertyRef::NodeTx(id)
        | RigPropertyRef::NodeTy(id)
        | RigPropertyRef::NodeRotation(id)
        | RigPropertyRef::NodeScaleX(id)
        | RigPropertyRef::BindingA11(id)
        | RigPropertyRef::BindingA12(id)
        | RigPropertyRef::BindingA21(id)
        | RigPropertyRef::BindingA22(id)
        | RigPropertyRef::BindingTx(id)
        | RigPropertyRef::BindingTy(id)
        | RigPropertyRef::NodeScaleY(id) => node_ids.contains(&id),
        RigPropertyRef::ControlX(id)
        | RigPropertyRef::ControlY(id)
        | RigPropertyRef::ControlValue(id) => control_ids.contains(&id),
        RigPropertyRef::ConstraintWeight(id) => constraint_ids.contains(&id),
    };
    let mut pose_driver_ids = HashSet::new();
    for driver in &rig.pose_drivers {
        if !pose_driver_ids.insert(driver.driver_id)
            || !scalar_control(driver.source_control)
            || !pose_ids.contains(&driver.pose_id)
            || ![
                driver.source_min,
                driver.source_max,
                driver.weight_min,
                driver.weight_max,
            ]
            .into_iter()
            .all(f32::is_finite)
            || (driver.source_max - driver.source_min).abs() < 1.0e-9
            || !(0.0..=1.0).contains(&driver.weight_min)
            || !(0.0..=1.0).contains(&driver.weight_max)
        {
            return Err(Error::Validation("rig pose driver is invalid"));
        }
        let pose = rig
            .poses
            .iter()
            .find(|pose| pose.pose_id == driver.pose_id)
            .unwrap();
        if pose.values.iter().any(|value| {
            matches!(value.property, RigPropertyRef::ControlValue(id) if id == driver.source_control)
        }) {
            return Err(Error::Validation("rig pose driver cannot drive its own source control"));
        }
    }
    let mut mirrored_properties = HashSet::new();
    for pair in &rig.mirror_pairs {
        if pair.left == pair.right
            || !property_exists(pair.left)
            || !property_exists(pair.right)
            || !pair.multiplier.is_finite()
            || pair.multiplier.abs() < 1.0e-6
            || !pair.offset.is_finite()
            || !mirrored_properties.insert(pair.left)
            || !mirrored_properties.insert(pair.right)
        {
            return Err(Error::Validation(
                "rig mirror pair is invalid or overlaps another pair",
            ));
        }
    }
    let mut variant_ids = HashSet::new();
    let mut variant_instances = HashSet::new();
    for variant in &rig.variants {
        if !variant_ids.insert(variant.variant_id)
            || variant.name.trim().is_empty()
            || variant.name.len() > usize::from(u16::MAX)
            || variant.instance_id == 0
            || !variant_instances.insert(variant.instance_id)
            || !scalar_control(variant.source_control)
            || variant.choices.is_empty()
            || variant.choices.len() > usize::from(u16::MAX)
        {
            return Err(Error::Validation("rig variant set is invalid"));
        }
        for choice in &variant.choices {
            if choice.name.trim().is_empty() || choice.name.len() > usize::from(u16::MAX) {
                return Err(Error::Validation("rig variant choice name is invalid"));
            }
        }
    }

    let deformer_ids = rig
        .deformers
        .iter()
        .map(RigDeformer::id)
        .collect::<HashSet<_>>();
    if deformer_ids.len() != rig.deformers.len() {
        return Err(Error::Validation("rig deformer_id must be unique"));
    }
    let mut deformed_instances = HashSet::new();
    let affine_valid = |value: Affine| {
        [
            value.a11, value.a12, value.a21, value.a22, value.tx, value.ty,
        ]
        .into_iter()
        .all(f32::is_finite)
            && value.inverse().is_some()
    };
    let position_control = |id: u16| {
        rig.controls.iter().any(|control| {
            control.control_id == id
                && control.kind == RigControlKind::Position2D
                && control.target_node.is_none()
        })
    };
    for deformer in &rig.deformers {
        if deformer.instance_id() == 0
            || binding_ids.contains(&deformer.instance_id())
            || !deformed_instances.insert(deformer.instance_id())
        {
            return Err(Error::Validation(
                "rig deformer instance_id must be non-zero, unique and not rigid-bound",
            ));
        }
        match deformer {
            RigDeformer::Skin {
                bind_transform,
                bones,
                anchors,
                ..
            } => {
                if !affine_valid(*bind_transform) || bones.is_empty() || anchors.is_empty() {
                    return Err(Error::Validation("rig skin deformer bind data is invalid"));
                }
                let mut skin_nodes = HashSet::new();
                for bone in bones {
                    if !node_ids.contains(&bone.node_id)
                        || !skin_nodes.insert(bone.node_id)
                        || !affine_valid(bone.inverse_rest_world)
                    {
                        return Err(Error::Validation("rig skin bone bind is invalid"));
                    }
                }
                let mut anchor_keys = HashSet::new();
                for anchor in anchors {
                    if !anchor_keys.insert((anchor.path_index, anchor.anchor_index))
                        || anchor.weights.is_empty()
                        || anchor.weights.len() > 4
                    {
                        return Err(Error::Validation("rig skin anchor weights are invalid"));
                    }
                    let mut weighted_nodes = HashSet::new();
                    let mut sum = 0.0_f32;
                    for weight in &anchor.weights {
                        if !skin_nodes.contains(&weight.node_id)
                            || !weighted_nodes.insert(weight.node_id)
                            || !weight.weight.is_finite()
                            || weight.weight <= 0.0
                        {
                            return Err(Error::Validation("rig skin weight is invalid"));
                        }
                        sum += weight.weight;
                    }
                    if !sum.is_finite() || (sum - 1.0).abs() > 1.0e-3 {
                        return Err(Error::Validation("rig skin weights must normalize to one"));
                    }
                }
            }
            RigDeformer::Bend {
                bind_transform,
                axis_start,
                axis_end,
                start_control,
                middle_control,
                end_control,
                ..
            } => {
                let dx = axis_end.x - axis_start.x;
                let dy = axis_end.y - axis_start.y;
                if !affine_valid(*bind_transform)
                    || ![axis_start.x, axis_start.y, axis_end.x, axis_end.y]
                        .into_iter()
                        .all(f32::is_finite)
                    || dx * dx + dy * dy < 1.0e-8
                    || !position_control(*start_control)
                    || !position_control(*middle_control)
                    || !position_control(*end_control)
                    || start_control == middle_control
                    || middle_control == end_control
                    || start_control == end_control
                {
                    return Err(Error::Validation("rig bend deformer is invalid"));
                }
            }
            RigDeformer::Cage {
                bind_transform,
                rest_min,
                rest_max,
                controls,
                ..
            } => {
                let unique = controls.iter().copied().collect::<HashSet<_>>();
                if !affine_valid(*bind_transform)
                    || ![rest_min.x, rest_min.y, rest_max.x, rest_max.y]
                        .into_iter()
                        .all(f32::is_finite)
                    || rest_max.x - rest_min.x <= 1.0e-5
                    || rest_max.y - rest_min.y <= 1.0e-5
                    || unique.len() != 4
                    || controls.iter().any(|id| !position_control(*id))
                {
                    return Err(Error::Validation("rig cage deformer is invalid"));
                }
            }
        }
    }

    if rig
        .variants
        .iter()
        .any(|variant| deformed_instances.contains(&variant.instance_id))
    {
        return Err(Error::Validation(
            "rig variant cannot share an instance with a vector deformer",
        ));
    }
    for variant in &rig.variants {
        if let Some(control) = rig
            .controls
            .iter()
            .find(|control| control.control_id == variant.source_control)
        {
            if control.kind == RigControlKind::Toggle && variant.choices.len() > 2 {
                return Err(Error::Validation(
                    "rig toggle variant cannot have more than two choices",
                ));
            }
        }
    }

    let mut channel_props = HashSet::new();
    for channel in &rig.channels {
        if channel.property.is_binding_correction() {
            let node_id = match channel.property {
                RigPropertyRef::BindingA11(id)
                | RigPropertyRef::BindingA12(id)
                | RigPropertyRef::BindingA21(id)
                | RigPropertyRef::BindingA22(id)
                | RigPropertyRef::BindingTx(id)
                | RigPropertyRef::BindingTy(id) => id,
                _ => unreachable!(),
            };
            if !rig
                .nodes
                .iter()
                .any(|node| node.node_id == node_id && node.binding.is_some())
            {
                return Err(Error::Validation(
                    "rig binding correction references an unbound node",
                ));
            }
        }
        if !channel_props.insert(channel.property) {
            return Err(Error::Validation("rig channel property must be unique"));
        }
        match channel.property {
            RigPropertyRef::ControlX(id)
            | RigPropertyRef::ControlY(id)
            | RigPropertyRef::ControlValue(id)
                if !control_ids.contains(&id) =>
            {
                return Err(Error::Validation(
                    "rig channel references a missing control",
                ));
            }
            RigPropertyRef::NodeTx(id)
            | RigPropertyRef::NodeTy(id)
            | RigPropertyRef::NodeRotation(id)
            | RigPropertyRef::NodeScaleX(id)
            | RigPropertyRef::BindingA11(id)
            | RigPropertyRef::BindingA12(id)
            | RigPropertyRef::BindingA21(id)
            | RigPropertyRef::BindingA22(id)
            | RigPropertyRef::BindingTx(id)
            | RigPropertyRef::BindingTy(id)
            | RigPropertyRef::NodeScaleY(id)
                if !node_ids.contains(&id) =>
            {
                return Err(Error::Validation("rig channel references a missing node"));
            }
            RigPropertyRef::ConstraintWeight(id) if !constraint_ids.contains(&id) => {
                return Err(Error::Validation(
                    "rig channel references a missing constraint",
                ));
            }
            _ => {}
        }
        let mut frames = HashSet::new();
        for key in &channel.keys {
            if !frames.insert(key.frame) || !key.value.is_finite() || !key.easing.is_valid() {
                return Err(Error::Validation("rig key is invalid or duplicated"));
            }
        }
    }
    Ok(())
}

const MAX_PROJECT_GRAPH_DEPTH: usize = 64;
const MAX_EMBEDDED_DEPENDENCY_BYTES: usize = 256 * 1024 * 1024;

fn runtime_alias_is_valid(alias: &str) -> bool {
    let mut chars = alias.chars();
    matches!(chars.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn validate_project_runtime(project: &ProjectV2) -> Result<(), Error> {
    let mut label_names = HashSet::new();
    for (key, label) in &project.runtime.frame_labels {
        validate_frame_label_name(label)?;
        let q0rg = project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == key.q0rg_id)
            .ok_or(Error::Validation("frame label references a missing q0rg"))?;
        if key.frame >= q0rg.frame_count {
            return Err(Error::Validation(
                "frame label is outside the q0rg timeline",
            ));
        }
        if !label_names.insert((key.q0rg_id, label.as_str())) {
            return Err(Error::Validation(
                "frame label names must be unique within a q0rg",
            ));
        }
    }
    let nodes = &project.runtime.project_graph.nodes;
    let mut node_ids = HashSet::new();
    let mut parent_by_id = HashMap::new();
    let mut sibling_aliases = HashSet::new();
    for node in nodes {
        if node.node_id == 0 || !node_ids.insert(node.node_id) {
            return Err(Error::Validation(
                "project dependency node ids must be unique and non-zero",
            ));
        }
        if !runtime_alias_is_valid(&node.alias) {
            return Err(Error::Validation(
                "project dependency alias must be an identifier",
            ));
        }
        if !sibling_aliases.insert((node.parent_node_id, node.alias.clone())) {
            return Err(Error::Validation(
                "project dependency aliases must be unique among siblings",
            ));
        }
        match &node.source {
            ProjectDependencySource::External(path) if path.trim().is_empty() => {
                return Err(Error::Validation(
                    "external project dependency path cannot be empty",
                ));
            }
            ProjectDependencySource::Embedded(bytes)
                if bytes.len() > MAX_EMBEDDED_DEPENDENCY_BYTES =>
            {
                return Err(Error::Validation(
                    "embedded project dependency is too large",
                ));
            }
            _ => {}
        }
        parent_by_id.insert(node.node_id, node.parent_node_id);
    }
    for node in nodes {
        if let Some(parent) = node.parent_node_id {
            if parent == node.node_id || !node_ids.contains(&parent) {
                return Err(Error::Validation(
                    "project dependency parent references a missing/self node",
                ));
            }
        }
        let mut seen = HashSet::new();
        let mut cursor = Some(node.node_id);
        let mut depth = 0usize;
        while let Some(id) = cursor {
            if !seen.insert(id) {
                return Err(Error::Validation("project dependency cycle detected"));
            }
            depth += 1;
            if depth > MAX_PROJECT_GRAPH_DEPTH {
                return Err(Error::Validation("project dependency nesting is too deep"));
            }
            cursor = parent_by_id.get(&id).copied().flatten();
        }
    }

    let mut frame_script_keys = HashSet::new();
    for script in &project.runtime.frame_scripts {
        let q0rg = project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == script.q0rg_id)
            .ok_or(Error::Validation("frame script references a missing q0rg"))?;
        if script.frame >= q0rg.frame_count {
            return Err(Error::Validation(
                "frame script is outside the q0rg timeline",
            ));
        }
        if !q0rg
            .layers
            .iter()
            .any(|layer| layer.layer_id == script.layer_id)
        {
            return Err(Error::Validation("frame script references a missing layer"));
        }
        let layer_frame_count = q0rg
            .layers
            .iter()
            .find(|layer| layer.layer_id == script.layer_id)
            .map(|layer| layer.timeline_frame_count.unwrap_or(q0rg.frame_count))
            .unwrap_or(q0rg.frame_count);
        if script.frame >= layer_frame_count {
            return Err(Error::Validation(
                "frame script is outside the layer timeline",
            ));
        }
        if project.layer_is_folder(script.q0rg_id, script.layer_id) {
            return Err(Error::Validation(
                "frame script cannot live on a folder row",
            ));
        }
        if !frame_script_keys.insert((script.q0rg_id, script.layer_id, script.frame)) {
            return Err(Error::Validation(
                "only one frame script is allowed per timeline cell",
            ));
        }
        if script.source.len() > usize::from(u16::MAX) {
            return Err(Error::Overflow("frame script exceeds u16 source length"));
        }
    }

    let mut names_by_q0rg = HashSet::new();
    for (key, name) in &project.runtime.instance_names {
        if key.instance_id == 0 || name.trim().is_empty() {
            return Err(Error::Validation(
                "runtime instance names require a non-zero instance id and non-empty name",
            ));
        }
        let q0rg = project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == key.q0rg_id)
            .ok_or(Error::Validation(
                "runtime instance name references a missing q0rg",
            ))?;
        if !q0rg
            .layers
            .iter()
            .flat_map(|layer| &layer.placements)
            .any(|placement| placement.instance_id == key.instance_id)
        {
            return Err(Error::Validation(
                "runtime instance name references a missing placement identity",
            ));
        }
        if !names_by_q0rg.insert((key.q0rg_id, name.clone())) {
            return Err(Error::Validation(
                "runtime instance names must be unique within a q0rg",
            ));
        }
    }

    if !project.runtime.scenes.is_empty() {
        let mut scene_ids = HashSet::new();
        let mut scene_q0rg_ids = HashSet::new();
        for scene in &project.runtime.scenes {
            if !scene_ids.insert(scene.scene_id) {
                return Err(Error::Validation("scene ids must be unique"));
            }
            if !scene_q0rg_ids.insert(scene.q0rg_id) {
                return Err(Error::Validation("a q0rg can belong to only one scene"));
            }
            if scene.name.trim().is_empty()
                || scene.name.trim() != scene.name
                || scene.name.chars().any(char::is_control)
            {
                return Err(Error::Validation(
                    "scene name must be non-empty, trimmed, and contain no control characters",
                ));
            }
            if scene.name.len() > usize::from(u16::MAX) {
                return Err(Error::Overflow("scene name exceeds u16 string length"));
            }
            if !project
                .q0rgs
                .iter()
                .any(|q0rg| q0rg.q0rg_id == scene.q0rg_id)
            {
                return Err(Error::Validation("scene references a missing q0rg"));
            }
        }
        if !scene_q0rg_ids.contains(&project.meta.entry_q0rg_id) {
            return Err(Error::Validation(
                "entry q0rg must belong to a project scene",
            ));
        }
    }

    crate::parenting::validate(project)?;
    let mut library_folders = HashSet::with_capacity(project.runtime.library_folders.len());
    for path in &project.runtime.library_folders {
        if !valid_library_folder_path(path) {
            return Err(Error::Validation(
                "library folder path must contain trimmed, non-empty segments",
            ));
        }
        if path.len() > usize::from(u16::MAX) {
            return Err(Error::Overflow(
                "library folder path exceeds u16 string length",
            ));
        }
        if !library_folders.insert(path.as_str()) {
            return Err(Error::Validation("library folder paths must be unique"));
        }
    }
    for path in &project.runtime.library_folders {
        let mut parent = path.as_str();
        while let Some((ancestor, _)) = parent.rsplit_once('/') {
            if !library_folders.contains(ancestor) {
                return Err(Error::Validation(
                    "nested library folders must include their parent folders",
                ));
            }
            parent = ancestor;
        }
    }
    for (item, path) in &project.runtime.library_item_folders {
        if !library_folders.contains(path.as_str()) {
            return Err(Error::Validation(
                "library item references a missing library folder",
            ));
        }
        let exists = match item {
            LibraryItemReference::Q0rg(id) => project.q0rgs.iter().any(|q0rg| q0rg.q0rg_id == *id),
            LibraryItemReference::Asset(id) => project.assets.iter().any(|asset| asset.id() == *id),
        };
        if !exists {
            return Err(Error::Validation(
                "library folder references a missing library item",
            ));
        }
    }

    for &q0rg_id in project.runtime.scene_cameras.keys() {
        if q0rg_id == project.meta.entry_q0rg_id || !project.is_scene_root(q0rg_id) {
            return Err(Error::Validation(
                "a scene camera belongs to a scene after the first",
            ));
        }
    }
    let cameras = std::iter::once((project.meta.entry_q0rg_id, &project.runtime.camera)).chain(
        project
            .runtime
            .scene_cameras
            .iter()
            .map(|(q0rg_id, track)| (*q0rg_id, track)),
    );
    for (scene_q0rg_id, track) in cameras {
        let entry = project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == scene_q0rg_id)
            .ok_or(Error::Validation("entry q0rg is missing"))?;
        let camera_frames = track
            .keys
            .iter()
            .map(|key| key.frame)
            .collect::<HashSet<_>>();
        if camera_frames.len() != track.keys.len() {
            return Err(Error::Validation("camera keyframes must be unique"));
        }
        for key in &track.keys {
            if key.frame >= entry.frame_count {
                return Err(Error::Validation(
                    "camera key is outside the entry timeline",
                ));
            }
            if ![
                key.state.center_x,
                key.state.center_y,
                key.state.zoom,
                key.state.rotation,
            ]
            .into_iter()
            .all(f32::is_finite)
                || key.state.zoom <= 0.0
            {
                return Err(Error::Validation(
                    "camera state must be finite with zoom > 0",
                ));
            }
            if !key.tween.easing().is_valid() {
                return Err(Error::Validation("camera tween easing is invalid"));
            }
            if key.tween.is_shape() {
                return Err(Error::Validation("camera keys cannot use shape tweens"));
            }
            if let Some(to_frame) = key.tween.to_frame() {
                if to_frame <= key.frame
                    || to_frame >= entry.frame_count
                    || !camera_frames.contains(&to_frame)
                {
                    return Err(Error::Validation(
                        "camera tween must target a later camera keyframe",
                    ));
                }
            }
        }
    }
    Ok(())
}

pub fn validate(project: &ProjectV2) -> Result<(), Error> {
    if project.meta.fps == 0 {
        return Err(Error::Validation("fps must be > 0"));
    }
    if project.meta.stage_width == 0 || project.meta.stage_height == 0 {
        return Err(Error::Validation("stage size must be > 0"));
    }
    if project.q0rgs.is_empty() {
        return Err(Error::Validation("at least one q0rg is required"));
    }

    validate_project_runtime(project)?;

    let mut asset_ids = HashSet::new();
    let mut validated_media = HashSet::new();
    for asset in &project.assets {
        if !asset_ids.insert(asset.id()) {
            return Err(Error::Validation("asset_id must be unique"));
        }
        match asset {
            Asset::Bitmap(b) => {
                let expected = usize::from(b.width)
                    .saturating_mul(usize::from(b.height))
                    .saturating_mul(4);
                if b.rgba.len() != expected {
                    return Err(Error::Validation(
                        "bitmap rgba length must match width * height * 4",
                    ));
                }
            }
            Asset::Vector(v) => {
                for path in &v.paths {
                    if path.anchors.is_empty() {
                        return Err(Error::Validation("vector path must have >= 1 anchor"));
                    }
                    for anchor in &path.anchors {
                        if !anchor.point.is_finite() {
                            return Err(Error::Validation("vector anchor point must be finite"));
                        }
                        if anchor
                            .in_handle
                            .into_iter()
                            .chain(anchor.out_handle)
                            .any(|handle| !handle.is_finite())
                        {
                            return Err(Error::Validation("vector anchor handle must be finite"));
                        }
                    }
                }
                if let Some(stroke) = &v.stroke {
                    if !stroke.width.is_finite() {
                        return Err(Error::Validation("stroke width must be finite"));
                    }
                    if stroke.width <= 0.0 {
                        return Err(Error::Validation("stroke width must be > 0"));
                    }
                }
            }
            Asset::Q0v(v) => {
                if validated_media.insert(Arc::as_ptr(&v.bytes) as usize) {
                    q0video::q0v::validate_bytes(&v.bytes)
                        .map_err(|_| Error::Validation("q0v asset payload is invalid"))?;
                }
            }
            Asset::Rig(rig) => validate_rig_asset(rig)?,
            Asset::Model(_) => {}
            Asset::Raster(raster) => {
                if raster.tiles.len() > crate::pixels::MAX_TILES_PER_DRAWING {
                    return Err(Error::Validation("raster drawing holds too many tiles"));
                }
            }
        }
    }

    for rig in project.assets.iter().filter_map(|asset| match asset {
        Asset::Rig(rig) => Some(rig),
        _ => None,
    }) {
        let owner = project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == rig.owner_q0rg_id)
            .ok_or(Error::Validation("rig owner q0rg is missing"))?;
        for deformer in &rig.deformers {
            let Some(Asset::Vector(vector)) = project
                .assets
                .iter()
                .find(|asset| asset.id() == deformer.asset_id())
            else {
                return Err(Error::Validation(
                    "rig deformer must reference a vector asset",
                ));
            };
            let placement_exists =
                owner
                    .layers
                    .iter()
                    .flat_map(|layer| &layer.placements)
                    .any(|placement| {
                        placement.instance_id == deformer.instance_id()
                            && placement.target == Target::Asset(deformer.asset_id())
                    });
            if !placement_exists {
                return Err(Error::Validation(
                    "rig deformer references a missing vector instance",
                ));
            }
            if let RigDeformer::Skin { anchors, .. } = deformer {
                for anchor in anchors {
                    let Some(path) = vector.paths.get(usize::from(anchor.path_index)) else {
                        return Err(Error::Validation("rig skin path index is out of bounds"));
                    };
                    if usize::from(anchor.anchor_index) >= path.anchors.len() {
                        return Err(Error::Validation("rig skin anchor index is out of bounds"));
                    }
                }
            }
        }
    }

    for (&asset_id, name) in &project.asset_names {
        if !asset_ids.contains(&asset_id) {
            return Err(Error::Validation("asset name references a missing asset"));
        }
        if name.trim().is_empty() {
            return Err(Error::Validation("asset name must not be empty"));
        }
        if name.len() > usize::from(u16::MAX) {
            return Err(Error::Overflow("asset name length exceeds u16"));
        }
    }

    for (&asset_id, appearance) in &project.asset_appearances {
        let Some(Asset::Vector(vector)) =
            project.assets.iter().find(|asset| asset.id() == asset_id)
        else {
            return Err(Error::Validation(
                "vector appearance references a missing or non-vector asset",
            ));
        };
        let gradient_only = appearance.fill_gradient.is_some()
            && matches!(appearance.material, VectorMaterial::Solid)
            && appearance.erase_mask.is_empty()
            && appearance.material_source.is_empty()
            && appearance.clip_mask.is_empty();
        if vector.fill.is_none() || (vector.stroke.is_some() && !gradient_only) {
            return Err(Error::Validation(
                "vector appearance requires a fill; stroked vectors only support gradient-only appearance",
            ));
        }
        let field = appearance.field_transform;
        if ![
            field.a11, field.a12, field.a21, field.a22, field.tx, field.ty,
        ]
        .into_iter()
        .all(f32::is_finite)
        {
            return Err(Error::Validation(
                "appearance field transform must be finite",
            ));
        }
        let determinant = field.a11 * field.a22 - field.a12 * field.a21;
        if determinant.abs() < 1.0e-9 {
            return Err(Error::Validation(
                "appearance field transform must be invertible",
            ));
        }
        if field != Affine::IDENTITY && appearance.material_source.is_empty() {
            return Err(Error::Validation(
                "transformed appearance field requires a frozen material source",
            ));
        }
        match appearance.material {
            VectorMaterial::Solid => {}
            VectorMaterial::SoftHalo { radius, opacity } => {
                if !radius.is_finite() || radius <= 0.0 {
                    return Err(Error::Validation("soft halo radius must be finite and > 0"));
                }
                if !opacity.is_finite() || !(0.0..=1.0).contains(&opacity) {
                    return Err(Error::Validation(
                        "soft halo opacity must be finite and between 0 and 1",
                    ));
                }
            }
        }
        if let Some(gradient) = &appearance.fill_gradient {
            if gradient.stops.len() < 2 {
                return Err(Error::Validation(
                    "fill gradient requires at least two colour stops",
                ));
            }
            if gradient.stops.len() > 256 {
                return Err(Error::Validation("fill gradient exceeds 256 colour stops"));
            }
            let transform = gradient.transform;
            if ![
                transform.a11,
                transform.a12,
                transform.a21,
                transform.a22,
                transform.tx,
                transform.ty,
            ]
            .into_iter()
            .all(f32::is_finite)
            {
                return Err(Error::Validation("fill gradient transform must be finite"));
            }
            let determinant = transform.a11 * transform.a22 - transform.a12 * transform.a21;
            if determinant.abs() < 1.0e-9 {
                return Err(Error::Validation(
                    "fill gradient transform must be invertible",
                ));
            }
            let mut previous = -1.0_f32;
            for stop in &gradient.stops {
                if !stop.position.is_finite() || !(0.0..=1.0).contains(&stop.position) {
                    return Err(Error::Validation(
                        "fill gradient stop position must be finite and between 0 and 1",
                    ));
                }
                if stop.position < previous {
                    return Err(Error::Validation(
                        "fill gradient stops must be sorted by position",
                    ));
                }
                previous = stop.position;
            }
        }
        for paths in [
            &appearance.erase_mask,
            &appearance.material_source,
            &appearance.clip_mask,
        ] {
            for path in paths {
                if !path.closed || path.anchors.len() < 3 {
                    return Err(Error::Validation(
                        "appearance paths must be closed with >= 3 anchors",
                    ));
                }
                for anchor in &path.anchors {
                    if !anchor.point.is_finite()
                        || anchor
                            .in_handle
                            .into_iter()
                            .chain(anchor.out_handle)
                            .any(|handle| !handle.is_finite())
                    {
                        return Err(Error::Validation("appearance anchors must be finite"));
                    }
                }
            }
        }
    }

    let mut q0rg_ids = HashSet::new();
    let mut layer_ids_by_q0rg: HashMap<u16, HashSet<u16>> = HashMap::new();
    for q0rg in &project.q0rgs {
        if !q0rg_ids.insert(q0rg.q0rg_id) {
            return Err(Error::Validation("q0rg_id must be unique"));
        }
        if q0rg.frame_count == 0 {
            return Err(Error::Validation("q0rg frame_count must be > 0"));
        }
        let mut layer_ids = HashSet::new();
        let mut instance_layers = HashMap::<u32, u16>::new();
        for layer in &q0rg.layers {
            if !layer_ids.insert(layer.layer_id) {
                return Err(Error::Validation("layer_id must be unique within q0rg"));
            }
            let layer_frame_count = layer.timeline_frame_count.unwrap_or(q0rg.frame_count);
            if layer_frame_count > q0rg.frame_count {
                return Err(Error::Validation(
                    "layer timeline frame_count exceeds q0rg frame_count",
                ));
            }
            let mut explicit_keyframes = HashSet::new();
            for &frame in &layer.explicit_keyframes {
                if frame >= q0rg.frame_count || frame >= layer_frame_count {
                    return Err(Error::Validation(
                        "explicit keyframe is out of layer frame_count bounds",
                    ));
                }
                if !explicit_keyframes.insert(frame) {
                    return Err(Error::Validation(
                        "explicit keyframe frames must be unique within layer",
                    ));
                }
            }
            let mut instance_frames = HashSet::<(u32, u16)>::new();
            for p in &layer.placements {
                if p.instance_id != 0 {
                    if let Some(previous_layer) =
                        instance_layers.insert(p.instance_id, layer.layer_id)
                    {
                        if previous_layer != layer.layer_id {
                            return Err(Error::Validation(
                                "placement instance_id must stay within one layer",
                            ));
                        }
                    }
                    if !instance_frames.insert((p.instance_id, p.frame)) {
                        return Err(Error::Validation(
                            "placement instance_id must be unique on a layer keyframe",
                        ));
                    }
                }
                if p.frame >= q0rg.frame_count || p.frame >= layer_frame_count {
                    return Err(Error::Validation(
                        "placement frame is out of layer frame_count bounds",
                    ));
                }
                if p.pivot
                    .is_some_and(|point| !point.x.is_finite() || !point.y.is_finite())
                {
                    return Err(Error::Validation("transform anchor must be finite"));
                }
                if !p.transform.tx.is_finite() || !p.transform.ty.is_finite() {
                    return Err(Error::Validation("placement translation must be finite"));
                }
                if !p.transform.sx.is_finite() || !p.transform.sy.is_finite() {
                    return Err(Error::Validation("placement scale must be finite"));
                }
                if p.transform.sx == 0.0 || p.transform.sy == 0.0 {
                    return Err(Error::Validation("placement scale must be non-zero"));
                }
                if !p.transform.rotation.is_finite() {
                    return Err(Error::Validation("placement rotation must be finite"));
                }
                if !p.transform.skew_x.is_finite() || !p.transform.skew_y.is_finite() {
                    return Err(Error::Validation("placement skew must be finite"));
                }
                if let Some(tint) = p.fx.tint {
                    if !tint.amount.is_finite()
                        || !(0.0..=1.0).contains(&tint.amount)
                        || tint.color.a != 255
                    {
                        return Err(Error::Validation("invalid placement tint"));
                    }
                }
                if !p.fx.opacity.is_finite() || !(0.0..=1.0).contains(&p.fx.opacity) {
                    return Err(Error::Validation(
                        "placement opacity must be finite and between 0 and 1",
                    ));
                }
                if p.fx
                    .outline
                    .is_some_and(|outline| !(0.0..=64.0).contains(&outline.width))
                {
                    return Err(Error::Validation("invalid placement outline width"));
                }
                if !p.fx.audio_gain.is_finite() || !(0.0..=4.0).contains(&p.fx.audio_gain) {
                    return Err(Error::Validation(
                        "placement audio gain must be finite and between 0 and 4",
                    ));
                }
                if let Target::Q0rg(target_id) = p.target {
                    if !(1..=10_000).contains(&p.fx.q0rg_playback.speed_percent) {
                        return Err(Error::Validation("invalid q0rg playback speed"));
                    }
                    let target_frames = project
                        .q0rgs
                        .iter()
                        .find(|target| target.q0rg_id == target_id)
                        .map(|target| target.frame_count)
                        .unwrap_or(0);
                    if target_frames > 0 {
                        let max_frame = target_frames - 1;
                        // Frozen authored ranges retain their chosen endpoints
                        // if a symbol becomes shorter. Rendering clamps safely;
                        // extending it again restores the original range.
                        if (!p.fx.q0rg_playback.placement_relative
                            && (p.fx.q0rg_playback.first_frame > max_frame
                                || p.fx
                                    .q0rg_playback
                                    .last_frame
                                    .is_some_and(|last| last > max_frame)))
                            || (matches!(
                                p.fx.q0rg_playback.mode,
                                Q0rgPlaybackMode::SingleFrame | Q0rgPlaybackMode::Manual
                            ) && p.fx.q0rg_playback.single_frame > max_frame)
                        {
                            return Err(Error::Validation(
                                "q0rg playback frame is outside target frame_count",
                            ));
                        }
                        if p.fx
                            .q0rg_playback
                            .last_frame
                            .is_some_and(|last| last < p.fx.q0rg_playback.first_frame)
                        {
                            return Err(Error::Validation(
                                "q0rg playback last frame must not precede first frame",
                            ));
                        }
                    }
                }
                if let Some(blur) = p.fx.blur {
                    if !blur.radius_x.is_finite()
                        || !blur.radius_y.is_finite()
                        || !(0.0..=512.0).contains(&blur.radius_x)
                        || !(0.0..=512.0).contains(&blur.radius_y)
                        || !(1..=15).contains(&blur.quality)
                    {
                        return Err(Error::Validation(
                            "placement blur radii must be finite and between 0 and 512 with quality 1..=15",
                        ));
                    }
                }
                if let Some(glow) = p.fx.glow {
                    if !glow.radius_x.is_finite()
                        || !glow.radius_y.is_finite()
                        || !(0.0..=512.0).contains(&glow.radius_x)
                        || !(0.0..=512.0).contains(&glow.radius_y)
                        || !(1..=15).contains(&glow.quality)
                    {
                        return Err(Error::Validation(
                            "placement glow radii must be finite and between 0 and 512 with quality 1..=15",
                        ));
                    }
                    if !glow.strength.is_finite() || !(0.0..=4.0).contains(&glow.strength) {
                        return Err(Error::Validation(
                            "placement glow strength must be finite and between 0 and 4",
                        ));
                    }
                }
                if let Some(shadow) = p.fx.shadow {
                    if !shadow.blur_radius.is_finite()
                        || !(0.0..=512.0).contains(&shadow.blur_radius)
                        || !(1..=15).contains(&shadow.quality)
                    {
                        return Err(Error::Validation(
                            "placement shadow blur must be finite and between 0 and 512 with quality 1..=15",
                        ));
                    }
                    if !shadow.offset_x.is_finite() || !shadow.offset_y.is_finite() {
                        return Err(Error::Validation("placement shadow offset must be finite"));
                    }
                    if !shadow.strength.is_finite() || !(0.0..=4.0).contains(&shadow.strength) {
                        return Err(Error::Validation(
                            "placement shadow strength must be finite and between 0 and 4",
                        ));
                    }
                }
                match p.target {
                    Target::Asset(id) => {
                        if !asset_ids.contains(&id) {
                            return Err(Error::Validation("placement references unknown asset_id"));
                        }
                        if project
                            .assets
                            .iter()
                            .any(|asset| matches!(asset, Asset::Rig(rig) if rig.asset_id == id))
                        {
                            return Err(Error::Validation("placement cannot target rig metadata"));
                        }
                    }
                    Target::Q0rg(id) => {
                        if id == q0rg.q0rg_id {
                            return Err(Error::Validation("q0rg cannot reference itself"));
                        }
                    }
                }
                if let Some(to_frame) = p.tween.to_frame() {
                    if to_frame <= p.frame {
                        return Err(Error::Validation("tween to_frame must be > frame"));
                    }
                    if to_frame >= q0rg.frame_count || to_frame >= layer_frame_count {
                        return Err(Error::Validation(
                            "tween to_frame is out of layer frame_count bounds",
                        ));
                    }
                    if !p.tween.easing().is_valid() {
                        return Err(Error::Validation("invalid tween easing curve"));
                    }
                }
            }
        }
        layer_ids_by_q0rg.insert(q0rg.q0rg_id, layer_ids);
    }

    for &clip in &project.audio_clips {
        if !clip.pan.is_finite()
            || !(-1.0..=1.0).contains(&clip.pan)
            || clip.duration_frames == Some(0)
        {
            return Err(Error::Validation("invalid audio pan or duration"));
        }
        if !clip.gain.is_finite() || !(0.0..=4.0).contains(&clip.gain) {
            return Err(Error::Validation(
                "audio clip gain must be finite and between 0 and 4",
            ));
        }
        let q0rg = project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == clip.q0rg_id)
            .ok_or(Error::Validation("audio clip references a missing q0rg"))?;
        let _layer = q0rg
            .layers
            .iter()
            .find(|layer| layer.layer_id == clip.layer_id)
            .ok_or(Error::Validation("audio clip references a missing layer"))?;
        if project.layer_is_folder(clip.q0rg_id, clip.layer_id) {
            return Err(Error::Validation("audio clip cannot live on a folder row"));
        }
        if clip.start_frame >= q0rg.frame_count {
            return Err(Error::Validation(
                "audio clip start is outside the timeline",
            ));
        }
        let Some(end_frame) = audio_clip_end_frame(project, clip) else {
            return Err(Error::Validation(
                "audio clip must reference an audio-only q0v asset",
            ));
        };
        if end_frame > q0rg.frame_count {
            return Err(Error::Validation("audio clip extends past the timeline"));
        }
    }

    for (&key, &metadata) in &project.layer_metadata {
        let Some(layer_ids) = layer_ids_by_q0rg.get(&key.q0rg_id) else {
            return Err(Error::Validation(
                "layer metadata references a missing q0rg",
            ));
        };
        if !layer_ids.contains(&key.layer_id) {
            return Err(Error::Validation(
                "layer metadata references a missing layer",
            ));
        }
        let q0rg = project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == key.q0rg_id)
            .expect("validated q0rg metadata key");
        let layer = q0rg
            .layers
            .iter()
            .find(|layer| layer.layer_id == key.layer_id)
            .expect("validated layer metadata key");
        match metadata.kind {
            LayerKind::Folder => {
                if !layer.explicit_keyframes.is_empty() || !layer.placements.is_empty() {
                    return Err(Error::Validation("layer folder must not contain keyframes"));
                }
            }
            LayerKind::Normal => {
                if metadata.collapsed {
                    return Err(Error::Validation("ordinary layer cannot be collapsed"));
                }
            }
            LayerKind::Mask => {}
        }
        if let Some(parent_id) = metadata.parent_folder_id {
            let parent = project.layer_metadata(key.q0rg_id, parent_id);
            if parent.kind != LayerKind::Folder {
                return Err(Error::Validation("layer parent must reference a folder"));
            }
        }
        if let Some(mask_layer_id) = metadata.mask_layer_id {
            if mask_layer_id == key.layer_id
                || project.layer_metadata(key.q0rg_id, mask_layer_id).kind != LayerKind::Mask
            {
                return Err(Error::Validation(
                    "layer mask reference must point to a different mask layer",
                ));
            }
        }
    }

    for q0rg in &project.q0rgs {
        let index_by_id = q0rg
            .layers
            .iter()
            .enumerate()
            .map(|(index, layer)| (layer.layer_id, index))
            .collect::<HashMap<_, _>>();

        // Name a pure folder cycle for what it is: the dependency walk below
        // follows folder parents as well and would blame the masks instead.
        for layer in &q0rg.layers {
            let mut visited = HashSet::from([layer.layer_id]);
            let mut current_id = layer.layer_id;
            while let Some(parent_id) = project.layer_parent_folder(q0rg.q0rg_id, current_id) {
                if !visited.insert(parent_id) {
                    return Err(Error::Validation("layer folder parent cycle"));
                }
                current_id = parent_id;
            }
        }

        let mut dependency_state = HashMap::<u16, u8>::new();
        for layer in &q0rg.layers {
            if dependency_state.get(&layer.layer_id) == Some(&2) {
                continue;
            }
            let mut pending = vec![(layer.layer_id, false)];
            while let Some((layer_id, leaving)) = pending.pop() {
                if leaving {
                    dependency_state.insert(layer_id, 2);
                    continue;
                }
                match dependency_state.get(&layer_id).copied() {
                    Some(1) => {
                        return Err(Error::Validation("layer mask dependencies form a cycle"));
                    }
                    Some(2) => continue,
                    _ => {}
                }
                dependency_state.insert(layer_id, 1);
                pending.push((layer_id, true));
                let metadata = project.layer_metadata(q0rg.q0rg_id, layer_id);
                if let Some(mask_layer_id) = metadata.mask_layer_id {
                    pending.push((mask_layer_id, false));
                }
                if let Some(parent_folder_id) = metadata.parent_folder_id {
                    pending.push((parent_folder_id, false));
                }
            }
        }

        for (index, layer) in q0rg.layers.iter().enumerate() {
            let mut current_id = layer.layer_id;
            let mut visited = HashSet::new();
            let mut depth = 0usize;
            while let Some(parent_id) = project.layer_parent_folder(q0rg.q0rg_id, current_id) {
                if !visited.insert(parent_id) || parent_id == layer.layer_id {
                    return Err(Error::Validation("layer folder parent cycle"));
                }
                depth += 1;
                if depth > MAX_LAYER_FOLDER_NESTING_DEPTH {
                    return Err(Error::Validation("layer folder nesting depth exceeds 64"));
                }
                let Some(&parent_index) = index_by_id.get(&parent_id) else {
                    return Err(Error::Validation(
                        "layer parent references a missing folder",
                    ));
                };
                if parent_index <= index {
                    return Err(Error::Validation(
                        "folder child layers must immediately precede their folder",
                    ));
                }
                current_id = parent_id;
            }
        }

        for (folder_index, folder) in q0rg
            .layers
            .iter()
            .enumerate()
            .filter(|(_, layer)| project.layer_is_folder(q0rg.q0rg_id, layer.layer_id))
        {
            let descendant_indices = q0rg
                .layers
                .iter()
                .enumerate()
                .filter(|(_, layer)| {
                    project.layer_is_descendant_of(q0rg.q0rg_id, layer.layer_id, folder.layer_id)
                })
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            if descendant_indices.len() > folder_index {
                return Err(Error::Validation(
                    "folder child layers must immediately precede their folder",
                ));
            }
            let expected_start = folder_index - descendant_indices.len();
            if descendant_indices
                .iter()
                .copied()
                .ne(expected_start..folder_index)
            {
                return Err(Error::Validation(
                    "folder child layers must immediately precede their folder",
                ));
            }
        }
    }

    let mut rig_owners = HashSet::new();
    for asset in &project.assets {
        if let Asset::Rig(rig) = asset {
            if !rig_owners.insert(rig.owner_q0rg_id) {
                return Err(Error::Validation("only one rig is allowed per q0rg"));
            }
            if !q0rg_ids.contains(&rig.owner_q0rg_id) {
                return Err(Error::Validation("rig references a missing owner q0rg"));
            }
            let owner = project
                .q0rgs
                .iter()
                .find(|q0rg| q0rg.q0rg_id == rig.owner_q0rg_id)
                .expect("validated rig owner");
            for channel in &rig.channels {
                if channel
                    .keys
                    .iter()
                    .any(|key| key.frame >= owner.frame_count)
                {
                    return Err(Error::Validation(
                        "rig key is out of owner q0rg frame bounds",
                    ));
                }
            }
            let owner_instance_ids = owner
                .layers
                .iter()
                .flat_map(|layer| &layer.placements)
                .filter_map(|placement| {
                    (placement.instance_id != 0).then_some(placement.instance_id)
                })
                .collect::<HashSet<_>>();
            for node in &rig.nodes {
                if let Some(binding) = node.binding {
                    if !owner_instance_ids.contains(&binding.instance_id) {
                        return Err(Error::Validation(
                            "rig binding references a missing placement instance_id",
                        ));
                    }
                }
            }
            for variant in &rig.variants {
                if !owner_instance_ids.contains(&variant.instance_id) {
                    return Err(Error::Validation(
                        "rig variant references a missing placement instance_id",
                    ));
                }
                for choice in &variant.choices {
                    match choice.target {
                        Target::Asset(id) => {
                            let Some(asset) = project.assets.iter().find(|asset| asset.id() == id)
                            else {
                                return Err(Error::Validation(
                                    "rig variant references a missing asset",
                                ));
                            };
                            if matches!(asset, Asset::Rig(_)) {
                                return Err(Error::Validation(
                                    "rig variant cannot target rig metadata",
                                ));
                            }
                        }
                        Target::Q0rg(id) => {
                            if id == rig.owner_q0rg_id || !q0rg_ids.contains(&id) {
                                return Err(Error::Validation(
                                    "rig variant q0rg target is invalid",
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    if !q0rg_ids.contains(&project.meta.entry_q0rg_id) {
        return Err(Error::Validation(
            "entry_q0rg_id must reference an existing q0rg",
        ));
    }

    // q0rg target ids exist + stack-safe cycle/depth validation.
    let mut q0rg_index: HashMap<u16, usize> = HashMap::with_capacity(project.q0rgs.len());
    for (i, q) in project.q0rgs.iter().enumerate() {
        q0rg_index.insert(q.q0rg_id, i);
    }
    validate_q0rg_graph(project, &q0rg_index, None)?;

    Ok(())
}

/// Check symbol references before inserting artwork, frames or layers. This
/// uses the same stack-safe graph rules as file validation, including rig
/// variants and the maximum nesting depth, without cloning or mutating artwork.
pub fn validate_q0rg_insertions(
    project: &ProjectV2,
    parent_q0rg_id: u16,
    targets: impl IntoIterator<Item = Target>,
) -> Result<(), Error> {
    let children: Vec<u16> = targets
        .into_iter()
        .filter_map(|target| match target {
            Target::Q0rg(id) => Some(id),
            Target::Asset(_) => None,
        })
        .collect();
    if children.is_empty() {
        return Ok(());
    }
    let index = project
        .q0rgs
        .iter()
        .enumerate()
        .map(|(index, q0rg)| (q0rg.q0rg_id, index))
        .collect();
    validate_q0rg_graph(project, &index, Some((parent_q0rg_id, &children)))
}

fn validate_q0rg_graph(
    project: &ProjectV2,
    index: &HashMap<u16, usize>,
    insertions: Option<(u16, &[u16])>,
) -> Result<(), Error> {
    let q0rgs = &project.q0rgs;
    let mut children = vec![Vec::<usize>::new(); q0rgs.len()];
    let mut indegree = vec![0usize; q0rgs.len()];

    for (parent, q0rg) in q0rgs.iter().enumerate() {
        for layer in &q0rg.layers {
            for placement in &layer.placements {
                if let Target::Q0rg(id) = placement.target {
                    let child = index
                        .get(&id)
                        .copied()
                        .ok_or(Error::Validation("placement references unknown q0rg_id"))?;
                    children[parent].push(child);
                    indegree[child] = indegree[child].saturating_add(1);
                }
            }
        }
    }
    for rig in project.assets.iter().filter_map(|asset| match asset {
        Asset::Rig(rig) => Some(rig),
        _ => None,
    }) {
        let parent = index
            .get(&rig.owner_q0rg_id)
            .copied()
            .ok_or(Error::Validation("rig owner q0rg is missing"))?;
        for variant in &rig.variants {
            for choice in &variant.choices {
                if let Target::Q0rg(id) = choice.target {
                    let child = index
                        .get(&id)
                        .copied()
                        .ok_or(Error::Validation("rig variant references unknown q0rg_id"))?;
                    children[parent].push(child);
                    indegree[child] = indegree[child].saturating_add(1);
                }
            }
        }
    }

    if let Some((parent_id, child_ids)) = insertions {
        let parent = index
            .get(&parent_id)
            .copied()
            .ok_or(Error::Validation("insertion parent q0rg is missing"))?;
        for id in child_ids {
            let child = index
                .get(id)
                .copied()
                .ok_or(Error::Validation("placement references unknown q0rg_id"))?;
            children[parent].push(child);
            indegree[child] = indegree[child].saturating_add(1);
        }
    }

    // Kahn's algorithm detects cycles without recursing through attacker-owned
    // graph depth and also gives us the order needed for longest-path depth.
    let mut ready = VecDeque::new();
    for (node, &degree) in indegree.iter().enumerate() {
        if degree == 0 {
            ready.push_back(node);
        }
    }

    let mut order = Vec::with_capacity(q0rgs.len());
    while let Some(node) = ready.pop_front() {
        order.push(node);
        for &child in &children[node] {
            indegree[child] -= 1;
            if indegree[child] == 0 {
                ready.push_back(child);
            }
        }
    }
    if order.len() != q0rgs.len() {
        return Err(Error::Validation("q0rg cycle detected"));
    }

    let mut depth = vec![0usize; q0rgs.len()];
    for node in order {
        for &child in &children[node] {
            let child_depth = depth[node] + 1;
            if child_depth > usize::from(MAX_Q0RG_NESTING_DEPTH) {
                return Err(Error::Validation("q0rg nesting depth exceeds 16"));
            }
            depth[child] = depth[child].max(child_depth);
        }
    }

    Ok(())
}

fn media_hash(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Makes every video asset with the same bytes share one buffer, as loading
/// a saved project does. Copies made while editing can each bring their own
/// buffer of the same clip; sharing it keeps one copy in memory and lets
/// players and editors decode each frame once for all of them. Returns how
/// many buffers were merged away.
pub fn share_identical_media(project: &mut ProjectV2) -> usize {
    let mut contents: HashMap<(usize, u64), Vec<Arc<Vec<u8>>>> = HashMap::new();
    let mut by_pointer: HashMap<usize, Arc<Vec<u8>>> = HashMap::new();
    let mut merged = 0;
    for asset in &mut project.assets {
        let Asset::Q0v(video) = asset else {
            continue;
        };
        let pointer = Arc::as_ptr(&video.bytes) as usize;
        if let Some(shared) = by_pointer.get(&pointer) {
            video.bytes = Arc::clone(shared);
            continue;
        }
        let bucket = contents
            .entry((video.bytes.len(), media_hash(&video.bytes)))
            .or_default();
        let shared = match bucket
            .iter()
            .find(|other| other.as_slice() == video.bytes.as_slice())
        {
            Some(original) => {
                merged += 1;
                Arc::clone(original)
            }
            None => {
                bucket.push(Arc::clone(&video.bytes));
                Arc::clone(&video.bytes)
            }
        };
        video.bytes = Arc::clone(&shared);
        by_pointer.insert(pointer, shared);
    }
    merged
}

fn shared_media_references(project: &ProjectV2) -> HashMap<u16, u16> {
    let mut videos: Vec<_> = project
        .assets
        .iter()
        .filter_map(|asset| match asset {
            Asset::Q0v(video) => Some(video),
            _ => None,
        })
        .collect();
    videos.sort_by_key(|video| video.asset_id);
    let mut pointers = HashMap::new();
    let mut contents: HashMap<u64, Vec<&Q0vAsset>> = HashMap::new();
    let mut references = HashMap::new();
    for video in videos {
        let pointer = Arc::as_ptr(&video.bytes) as usize;
        if let Some(&original) = pointers.get(&pointer) {
            references.insert(video.asset_id, original);
            continue;
        }
        let bucket = contents.entry(media_hash(&video.bytes)).or_default();
        let original = bucket
            .iter()
            .find(|other| other.bytes.as_slice() == video.bytes.as_slice());
        let source_id = if let Some(original) = original {
            references.insert(video.asset_id, original.asset_id);
            original.asset_id
        } else {
            bucket.push(video);
            video.asset_id
        };
        pointers.insert(pointer, source_id);
    }
    references
}

#[derive(Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct MediaPayloads {
    contents: HashMap<u64, Vec<Arc<Vec<u8>>>>,
    by_id: HashMap<u16, Arc<Vec<u8>>>,
    unique_bytes: usize,
    /// Raster tiles read so far, in file order, for tiles that repeat.
    #[cfg_attr(feature = "serde", serde(skip))]
    tiles: Vec<Arc<crate::pixels::RasterTile>>,
}

impl MediaPayloads {
    fn read_payload(&mut self, bytes: &[u8]) -> Result<Arc<Vec<u8>>, Error> {
        let bucket = self.contents.entry(media_hash(bytes)).or_default();
        if let Some(payload) = bucket.iter().find(|payload| payload.as_slice() == bytes) {
            return Ok(Arc::clone(payload));
        }
        // Legacy files can contain gigabytes of repeated media. Only unique
        // payloads are allocated, with a bound independent of encoded file size.
        self.unique_bytes = self
            .unique_bytes
            .checked_add(bytes.len())
            .ok_or(Error::Overflow("shared media size overflow"))?;
        if self.unique_bytes > 1024 * 1024 * 1024 {
            return Err(Error::Validation("unique media payloads exceed 1 GiB"));
        }
        let payload = Arc::new(bytes.to_vec());
        bucket.push(Arc::clone(&payload));
        Ok(payload)
    }
}

pub fn write(project: &ProjectV2) -> Result<Vec<u8>, Error> {
    write_with(project, false)
}

/// How hard a packed `.q1s` is deflated. Saving happens often, autosave
/// included, so it is quick rather than smallest; drawings and bitmaps still
/// shrink by most of their size, and media that is compressed already
/// passes through fast.
const Q1S_PACK_LEVEL: u8 = 3;

/// `write`, packed: what a saved `.q1s` holds (see [`Q1S_CONTAINER_PACKED`]).
/// Reads back to exactly the same project.
pub fn write_packed(project: &ProjectV2) -> Result<Vec<u8>, Error> {
    let body = write_with(project, true)?;
    if body.len() < 6 {
        return Err(Error::Validation("v2 writer returned a short buffer"));
    }
    let body_version = u16::from_le_bytes([body[4], body[5]]);
    let raw = &body[6..];
    let len = u32::try_from(raw.len()).map_err(|_| Error::Overflow("q1s body exceeds 4 GiB"))?;
    let packed = miniz_oxide::deflate::compress_to_vec(raw, Q1S_PACK_LEVEL);
    let mut out = Vec::with_capacity(12 + packed.len());
    out.extend_from_slice(&Q1S_V2_MAGIC);
    out.extend_from_slice(&Q1S_CONTAINER_PACKED.to_le_bytes());
    out.extend_from_slice(&body_version.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&packed);
    Ok(out)
}

/// Inflate a packed body that says it is `len` bytes long.
pub(crate) fn inflate_body(packed: &[u8], len: usize, offset: usize) -> Result<Vec<u8>, Error> {
    // Deflate shrinks at most about a thousandfold, so a size past that is
    // a lie, and is not allocated.
    if len > packed.len().saturating_mul(1032).saturating_add(64) {
        return Err(Error::Validation("packed body is too large"));
    }
    let mut body = vec![0; len];
    let mut state =
        miniz_oxide::inflate::stream::InflateState::new_boxed(miniz_oxide::DataFormat::Raw);
    let result = miniz_oxide::inflate::stream::inflate(
        &mut state,
        packed,
        &mut body,
        miniz_oxide::MZFlush::Finish,
    );
    if result.status != Ok(miniz_oxide::MZStatus::StreamEnd) || result.bytes_written != len {
        return Err(Error::Validation("packed body is damaged"));
    }
    if result.bytes_consumed != packed.len() {
        return Err(Error::TrailingBytes {
            offset: offset + result.bytes_consumed,
            remaining: packed.len() - result.bytes_consumed,
        });
    }
    Ok(body)
}

/// Body flag: vector paths are packed (see `write_packed_paths`).
pub(crate) const BODY_FLAG_PACKED_PATHS: u16 = 1;

/// `write`, optionally packing vector paths. Packed bodies are for .q0s.
pub(crate) fn write_with(project: &ProjectV2, packed: bool) -> Result<Vec<u8>, Error> {
    let version = if has_wide_placement_count(project) {
        Q1S_VERSION_WIDE_PLACEMENT_COUNTS
    } else if has_instance_outline(project) {
        Q1S_VERSION_OUTLINE_FX
    } else if project
        .layer_metadata
        .values()
        .any(|layer| layer.fx != LayerFx::default())
    {
        Q1S_VERSION_LAYER_FX
    } else if uses_raster(project) {
        Q1S_VERSION_RASTER
    } else if has_camera_lengths(project) {
        Q1S_VERSION_CAMERA_LENGTHS
    } else if has_scene_cameras(project) {
        Q1S_VERSION_SCENE_CAMERAS
    } else if project
        .layer_metadata
        .values()
        .any(|metadata| metadata.mask_preview)
    {
        Q1S_VERSION_MASK_PREVIEW
    } else if !project.runtime.layer_parents.is_empty() {
        Q1S_VERSION_LAYER_PARENTS
    } else if uses_three_d(project) {
        Q1S_VERSION_THREE_D
    } else if project
        .q0rgs
        .iter()
        .flat_map(|q| &q.layers)
        .flat_map(|layer| &layer.placements)
        .any(|placement| {
            placement
                .fx
                .shadow
                .is_some_and(|shadow| shadow.quality != 3)
        })
    {
        Q1S_VERSION_SHADOW_QUALITY
    } else if crate::motion_tween::needs_pivot_wire_version(project) {
        // An authored absent anchor must stay absent. Emitting a legacy body
        // would run pivot recovery on parse-back and change the modern project.
        Q1S_VERSION_TRANSFORM_PIVOTS
    } else if project.runtime.physics.uses_v41()
        || !project.runtime.particles.is_empty()
        || !project.runtime.lighting.is_empty()
        || project.assets.iter().any(|asset| match asset {
            Asset::Vector(vector) => vector.stroke.is_some_and(|stroke| stroke.needs_v41()),
            _ => false,
        })
    {
        Q1S_VERSION_PARTICLES
    } else if !project.runtime.physics.is_empty() {
        Q1S_VERSION_PHYSICS
    } else if uses_shape_tweens(project) {
        Q1S_VERSION_SHAPE_TWEENS
    } else if !shared_media_references(project).is_empty() {
        Q1S_VERSION_SHARED_MEDIA
    } else if uses_q0rg_speed(project) {
        Q1S_VERSION_Q0RG_SPEED
    } else if project
        .q0rgs
        .iter()
        .flat_map(|q| &q.layers)
        .flat_map(|layer| &layer.placements)
        .any(|placement| placement.fx.q0rg_playback != Q0rgPlayback::default())
    {
        Q1S_VERSION_Q0RG_CLOCK
    } else if uses_audio_editing(project) {
        Q1S_VERSION_AUDIO_EDITING
    } else if uses_tint(project) {
        Q1S_VERSION_TINT
    } else if uses_rig_pose_keys(project) {
        Q1S_VERSION_RIG_POSE_KEYS
    } else {
        Q1S_VERSION_LAYER_FRAME_COUNTS
    };
    write_version_with(project, version, packed)
}

fn has_wide_placement_count(project: &ProjectV2) -> bool {
    project
        .q0rgs
        .iter()
        .flat_map(|q| &q.layers)
        .any(|layer| layer.placements.len() > usize::from(u16::MAX))
}

fn uses_three_d(project: &ProjectV2) -> bool {
    !project.runtime.scene3d.is_empty()
        || project
            .assets
            .iter()
            .any(|asset| matches!(asset, Asset::Model(_)))
        || project
            .q0rgs
            .iter()
            .flat_map(|q| &q.layers)
            .flat_map(|layer| &layer.placements)
            .any(|placement| placement.fx.three.is_some())
}

fn uses_shape_tweens(project: &ProjectV2) -> bool {
    project
        .q0rgs
        .iter()
        .flat_map(|q| &q.layers)
        .flat_map(|layer| &layer.placements)
        .any(|placement| placement.tween.is_shape())
}

fn uses_q0rg_speed(project: &ProjectV2) -> bool {
    project
        .q0rgs
        .iter()
        .flat_map(|q| &q.layers)
        .flat_map(|layer| &layer.placements)
        .any(|placement| placement.fx.q0rg_playback.speed_percent != 100)
}

pub(crate) fn uses_audio_editing(project: &ProjectV2) -> bool {
    project.audio_clips.iter().any(|clip| {
        clip.source_offset_samples != 0
            || clip.duration_frames.is_some()
            || clip.pan != 0.0
            || clip.fade_in_ms != 0
            || clip.fade_out_ms != 0
    })
}

pub(crate) fn uses_tint(project: &ProjectV2) -> bool {
    project
        .q0rgs
        .iter()
        .flat_map(|q| &q.layers)
        .flat_map(|layer| &layer.placements)
        .any(|placement| placement.fx.tint.is_some())
}

fn uses_rig_pose_keys(project: &ProjectV2) -> bool {
    project.assets.iter().any(|asset| {
        matches!(asset, Asset::Rig(rig) if
        rig.channels.iter().any(|channel| channel.property.is_binding_correction()
            || channel.keys.iter().any(|key| key.easing == Easing::Hold)))
    }) || project
        .q0rgs
        .iter()
        .flat_map(|q0rg| &q0rg.layers)
        .flat_map(|layer| &layer.placements)
        .any(|placement| placement.tween.easing() == Easing::Hold)
        || project
            .runtime
            .camera
            .keys
            .iter()
            .any(|key| key.tween.easing() == Easing::Hold)
}

#[cfg(test)]
pub(crate) fn write_version(project: &ProjectV2, version: u16) -> Result<Vec<u8>, Error> {
    write_version_with(project, version, false)
}

fn write_version_with(project: &ProjectV2, version: u16, packed: bool) -> Result<Vec<u8>, Error> {
    validate(project)?;
    if version < Q1S_VERSION_THREE_D && uses_three_d(project) {
        return Err(Error::Validation("legacy q1s versions cannot store 3D"));
    }
    if version < Q1S_VERSION_SHADOW_QUALITY
        && project
            .q0rgs
            .iter()
            .flat_map(|q| &q.layers)
            .flat_map(|layer| &layer.placements)
            .any(|p| p.fx.shadow.is_some_and(|shadow| shadow.quality != 3))
    {
        return Err(Error::Validation(
            "legacy q1s version cannot store shadow quality",
        ));
    }
    if version < Q1S_VERSION_TRANSFORM_PIVOTS
        && project
            .q0rgs
            .iter()
            .flat_map(|q| &q.layers)
            .flat_map(|layer| &layer.placements)
            .any(|placement| placement.pivot.is_some())
    {
        return Err(Error::Validation(
            "legacy q1s version cannot store transform anchors",
        ));
    }
    if version < Q1S_VERSION_Q0RG_SPEED && uses_q0rg_speed(project) {
        return Err(Error::Validation(
            "legacy q1s versions cannot store q0rg playback speed",
        ));
    }
    if version < Q1S_VERSION_Q0RG_CLOCK
        && project
            .q0rgs
            .iter()
            .flat_map(|q| &q.layers)
            .flat_map(|layer| &layer.placements)
            .any(|placement| placement.fx.q0rg_playback.placement_relative)
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store explicit q0rg clocks",
        ));
    }
    if version < Q1S_VERSION_SHAPE_TWEENS && uses_shape_tweens(project) {
        return Err(Error::Validation(
            "legacy q1s versions cannot store shape tweens",
        ));
    }
    if version < Q1S_VERSION_AUDIO_EDITING && uses_audio_editing(project) {
        return Err(Error::Validation(
            "legacy q1s versions cannot store audio edits",
        ));
    }
    if version < Q1S_VERSION_TINT && uses_tint(project) {
        return Err(Error::Validation(
            "legacy q1s versions cannot store tint color effects",
        ));
    }
    if version < Q1S_VERSION_RIG_POSE_KEYS && uses_rig_pose_keys(project) {
        return Err(Error::Validation(
            "legacy q1s versions cannot store held rig pose keys",
        ));
    }
    if version != Q1S_VERSION_LEGACY
        && version != Q1S_VERSION_SKEW
        && version != Q1S_VERSION_KEYFRAMES
        && version != Q1S_VERSION_ASSET_NAMES
        && version != Q1S_VERSION_LAYER_FOLDERS
        && version != Q1S_VERSION_Q0V_ASSETS
        && version != Q1S_VERSION_EASING
        && version != Q1S_VERSION_APPEARANCE_MASKS
        && version != Q1S_VERSION_APPEARANCE_FRAGMENTS
        && version != Q1S_VERSION_APPEARANCE_AFFINE
        && version != Q1S_VERSION_LAYER_STATE
        && version != Q1S_VERSION_NESTED_LAYER_FOLDERS
        && version != Q1S_VERSION_PLACEMENT_FX
        && version != Q1S_VERSION_RIGGING
        && version != Q1S_VERSION_RIG_PRO
        && version != Q1S_VERSION_RIG_DEFORMERS
        && version != Q1S_VERSION_RIG_POSE_VARIANTS
        && version != Q1S_VERSION_AUDIO_CLIP_FX
        && version != Q1S_VERSION_AUDIO_TIMELINE_CLIPS
        && version != Q1S_VERSION_PROJECT_RUNTIME
        && version != Q1S_VERSION_FRAME_LABELS
        && version != Q1S_VERSION_CAMERA_TRACK
        && version != Q1S_VERSION_STAGE_BACKGROUND
        && version != Q1S_VERSION_Q0RG_PLAYBACK
        && version != Q1S_VERSION_FILL_GRADIENTS
        && version != Q1S_VERSION_ANISOTROPIC_FX
        && version != Q1S_VERSION_MANUAL_Q0RG_PLAYBACK
        && version != Q1S_VERSION_SCENES
        && version != Q1S_VERSION_LIBRARY_FOLDERS
        && version != Q1S_VERSION_TIMELINE_MASKS
        && version != Q1S_VERSION_LAYER_FRAME_COUNTS
        && version != Q1S_VERSION_RIG_POSE_KEYS
        && version != Q1S_VERSION_TINT
        && version != Q1S_VERSION_AUDIO_EDITING
        && version != Q1S_VERSION_Q0RG_CLOCK
        && version != Q1S_VERSION_Q0RG_SPEED
        && version != Q1S_VERSION_SHARED_MEDIA
        && version != Q1S_VERSION_SHAPE_TWEENS
        && version != Q1S_VERSION_PHYSICS
        && version != Q1S_VERSION_PARTICLES
        && version != Q1S_VERSION_TRANSFORM_PIVOTS
        && version != Q1S_VERSION_SHADOW_QUALITY
        && version != Q1S_VERSION_THREE_D
        && version != Q1S_VERSION_LAYER_PARENTS
        && version != Q1S_VERSION_MASK_PREVIEW
        && version != Q1S_VERSION_SCENE_CAMERAS
        && version != Q1S_VERSION_CAMERA_LENGTHS
        && version != Q1S_VERSION_RASTER
        && version != Q1S_VERSION_LAYER_FX
        && version != Q1S_VERSION_OUTLINE_FX
        && version != Q1S_VERSION_WIDE_PLACEMENT_COUNTS
    {
        return Err(Error::UnsupportedVersion(version));
    }
    if version < Q1S_VERSION_LAYER_FX
        && project
            .layer_metadata
            .values()
            .any(|layer| layer.fx != LayerFx::default())
    {
        return Err(Error::Validation(
            "legacy versions cannot store layer effects",
        ));
    }
    if version < Q1S_VERSION_OUTLINE_FX && has_instance_outline(project) {
        return Err(Error::Validation(
            "legacy versions cannot store instance outlines",
        ));
    }
    if version < Q1S_VERSION_RASTER && uses_raster(project) {
        return Err(Error::Validation(
            "legacy q1s versions cannot store raster layers",
        ));
    }
    if version < Q1S_VERSION_PARTICLES
        && (project.runtime.physics.uses_v41()
            || !project.runtime.particles.is_empty()
            || !project.runtime.lighting.is_empty())
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store liquids, live physics, particles or lights",
        ));
    }
    if version < Q1S_VERSION_PHYSICS && !project.runtime.physics.is_empty() {
        return Err(Error::Validation(
            "legacy q1s versions cannot store physics",
        ));
    }
    if version < Q1S_VERSION_LAYER_FOLDERS && !project.layer_metadata.is_empty() {
        return Err(Error::Validation(
            "legacy q1s versions cannot store layer folders",
        ));
    }
    if version < Q1S_VERSION_NESTED_LAYER_FOLDERS
        && project.layer_metadata.values().any(|metadata| {
            metadata.kind == LayerKind::Folder && metadata.parent_folder_id.is_some()
        })
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store nested layer folders",
        ));
    }
    if version < Q1S_VERSION_LAYER_STATE
        && project
            .layer_metadata
            .values()
            .any(|metadata| metadata.hidden || metadata.locked)
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store layer visibility or locks",
        ));
    }
    if version < Q1S_VERSION_TIMELINE_MASKS
        && project
            .layer_metadata
            .values()
            .any(|metadata| metadata.kind == LayerKind::Mask || metadata.mask_layer_id.is_some())
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store timeline masks",
        ));
    }
    if version < Q1S_VERSION_MASK_PREVIEW
        && project
            .layer_metadata
            .values()
            .any(|metadata| metadata.mask_preview)
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store mask previews",
        ));
    }
    if version < Q1S_VERSION_LAYER_FRAME_COUNTS
        && project.q0rgs.iter().any(|q0rg| {
            q0rg.layers.iter().any(|layer| {
                layer
                    .timeline_frame_count
                    .is_some_and(|frame_count| frame_count != q0rg.frame_count)
            })
        })
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store layer timeline lengths",
        ));
    }
    if version < Q1S_VERSION_PLACEMENT_FX
        && project
            .q0rgs
            .iter()
            .flat_map(|q0rg| &q0rg.layers)
            .flat_map(|layer| &layer.placements)
            .any(|placement| !placement.fx.is_identity())
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store placement effects",
        ));
    }
    if version < Q1S_VERSION_AUDIO_CLIP_FX
        && project
            .q0rgs
            .iter()
            .flat_map(|q0rg| &q0rg.layers)
            .flat_map(|layer| &layer.placements)
            .any(|placement| {
                (placement.fx.audio_gain - 1.0).abs() > 1.0e-6 || placement.fx.audio_muted
            })
    {
        return Err(Error::Validation(
            "q1s v18 cannot store audio clip gain or mute",
        ));
    }
    if version < Q1S_VERSION_Q0RG_PLAYBACK
        && project
            .q0rgs
            .iter()
            .flat_map(|q0rg| &q0rg.layers)
            .flat_map(|layer| &layer.placements)
            .any(|placement| placement.fx.q0rg_playback != Q0rgPlayback::default())
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store q0rg playback settings",
        ));
    }
    if version < Q1S_VERSION_MANUAL_Q0RG_PLAYBACK
        && project
            .q0rgs
            .iter()
            .flat_map(|q0rg| &q0rg.layers)
            .flat_map(|layer| &layer.placements)
            .any(|placement| placement.fx.q0rg_playback.mode == Q0rgPlaybackMode::Manual)
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store manual q0rg playback",
        ));
    }
    if version < Q1S_VERSION_AUDIO_TIMELINE_CLIPS && !project.audio_clips.is_empty() {
        return Err(Error::Validation(
            "q1s v19 cannot store timeline audio clips",
        ));
    }
    let mut runtime_without_scenes = project.runtime.clone();
    runtime_without_scenes.scenes.clear();
    if version < Q1S_VERSION_PROJECT_RUNTIME
        && runtime_without_scenes != ProjectRuntimeData::default()
    {
        return Err(Error::Validation(
            "q1s v20 cannot store project runtime metadata",
        ));
    }
    if version < Q1S_VERSION_FRAME_LABELS && !project.runtime.frame_labels.is_empty() {
        return Err(Error::Validation(
            "q1s v21 and earlier cannot store frame labels",
        ));
    }
    if version < Q1S_VERSION_CAMERA_TRACK && project.runtime.camera != CameraTrack::default() {
        return Err(Error::Validation(
            "q1s v22 and earlier cannot store camera animation",
        ));
    }
    if version < Q1S_VERSION_SCENES {
        let scenes = project.scenes();
        let explicit_scenes = !project.runtime.scenes.is_empty();
        if scenes.len() > 1
            || scenes.first().is_some_and(|scene| {
                scene.q0rg_id != project.meta.entry_q0rg_id
                    || (explicit_scenes
                        && project
                            .q0rgs
                            .iter()
                            .find(|q0rg| q0rg.q0rg_id == scene.q0rg_id)
                            .is_none_or(|q0rg| q0rg.name != scene.name))
            })
        {
            return Err(Error::Validation(
                "legacy q1s versions cannot store multiple or separately named scenes",
            ));
        }
    }
    if version < Q1S_VERSION_LIBRARY_FOLDERS
        && (!project.runtime.library_folders.is_empty()
            || !project.runtime.library_item_folders.is_empty())
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store library folders",
        ));
    }
    if version < Q1S_VERSION_SCENE_CAMERAS && has_scene_cameras(project) {
        return Err(Error::Validation(
            "legacy q1s versions cannot store scene cameras",
        ));
    }
    if version < Q1S_VERSION_CAMERA_LENGTHS && has_camera_lengths(project) {
        return Err(Error::Validation(
            "legacy q1s versions cannot store camera lengths",
        ));
    }
    if version < Q1S_VERSION_LAYER_PARENTS && !project.runtime.layer_parents.is_empty() {
        return Err(Error::Validation(
            "legacy q1s versions cannot store layer parents",
        ));
    }
    if version < Q1S_VERSION_RIGGING
        && project
            .assets
            .iter()
            .any(|asset| matches!(asset, Asset::Rig(_)))
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store rigging",
        ));
    }
    if version < Q1S_VERSION_RIG_PRO
        && project.assets.iter().any(|asset| match asset {
            Asset::Rig(rig) => rig_uses_pro_extensions(rig),
            _ => false,
        })
    {
        return Err(Error::Validation("q1s v15 cannot store pro rig extensions"));
    }
    if version < Q1S_VERSION_RIG_DEFORMERS
        && project.assets.iter().any(|asset| match asset {
            Asset::Rig(rig) => !rig.deformers.is_empty(),
            _ => false,
        })
    {
        return Err(Error::Validation("q1s v16 cannot store rig deformers"));
    }
    if version < Q1S_VERSION_RIG_POSE_VARIANTS
        && project.assets.iter().any(|asset| match asset {
            Asset::Rig(rig) => {
                !rig.pose_drivers.is_empty()
                    || !rig.mirror_pairs.is_empty()
                    || !rig.variants.is_empty()
            }
            _ => false,
        })
    {
        return Err(Error::Validation(
            "q1s v17 cannot store pose drivers, mirror pairs or variants",
        ));
    }
    if version < Q1S_VERSION_RIGGING
        && project
            .q0rgs
            .iter()
            .flat_map(|q0rg| &q0rg.layers)
            .flat_map(|layer| &layer.placements)
            .any(|placement| placement.instance_id != 0)
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store placement instance identities",
        ));
    }
    if version < Q1S_VERSION_KEYFRAMES
        && project
            .q0rgs
            .iter()
            .flat_map(|q0rg| &q0rg.layers)
            .any(|layer| !layer.explicit_keyframes.is_empty())
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store explicit keyframes",
        ));
    }
    if version < Q1S_VERSION_ASSET_NAMES && !project.asset_names.is_empty() {
        return Err(Error::Validation(
            "legacy q1s versions cannot store asset names",
        ));
    }
    if version < Q1S_VERSION_Q0V_ASSETS
        && project
            .assets
            .iter()
            .any(|asset| matches!(asset, Asset::Q0v(_)))
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store q0v assets",
        ));
    }
    if version < Q1S_VERSION_APPEARANCE_MASKS && !project.asset_appearances.is_empty() {
        return Err(Error::Validation(
            "legacy q1s versions cannot store vector appearance masks",
        ));
    }
    if version < Q1S_VERSION_APPEARANCE_FRAGMENTS
        && project.asset_appearances.values().any(|appearance| {
            !appearance.material_source.is_empty() || !appearance.clip_mask.is_empty()
        })
    {
        return Err(Error::Validation(
            "q1s v9 cannot store post-material appearance fragments",
        ));
    }
    if version < Q1S_VERSION_APPEARANCE_AFFINE
        && project
            .asset_appearances
            .values()
            .any(|appearance| appearance.field_transform != Affine::IDENTITY)
    {
        return Err(Error::Validation(
            "q1s v10 cannot store transformed appearance fields",
        ));
    }

    if version < Q1S_VERSION_FILL_GRADIENTS
        && project
            .asset_appearances
            .values()
            .any(|appearance| appearance.fill_gradient.is_some())
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store vector fill gradients",
        ));
    }

    if version < Q1S_VERSION_ANISOTROPIC_FX
        && project
            .q0rgs
            .iter()
            .flat_map(|q0rg| &q0rg.layers)
            .flat_map(|layer| &layer.placements)
            .any(|placement| {
                placement.fx.blur.is_some_and(|blur| {
                    (blur.radius_x - blur.radius_y).abs() > 1.0e-6 || blur.quality != 3
                }) || placement.fx.glow.is_some_and(|glow| {
                    (glow.radius_x - glow.radius_y).abs() > 1.0e-6 || glow.quality != 3
                })
            })
    {
        return Err(Error::Validation(
            "q1s v26 and earlier cannot store anisotropic blur/glow or filter quality",
        ));
    }

    if version < Q1S_VERSION_EASING
        && project
            .q0rgs
            .iter()
            .flat_map(|q0rg| &q0rg.layers)
            .flat_map(|layer| &layer.placements)
            .any(|placement| matches!(placement.tween, Tween::Eased { .. }))
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store easing curves",
        ));
    }

    if version < Q1S_VERSION_STAGE_BACKGROUND
        && project.meta.background_color
            != (Rgba {
                r: 255,
                g: 255,
                b: 255,
                a: 255,
            })
    {
        return Err(Error::Validation(
            "legacy q1s versions cannot store a non-white stage background",
        ));
    }

    let asset_count = u16::try_from(project.assets.len())
        .map_err(|_| Error::Overflow("asset count exceeds u16"))?;
    let q0rg_count = u16::try_from(project.q0rgs.len())
        .map_err(|_| Error::Overflow("q0rg count exceeds u16"))?;

    let mut out = Vec::new();
    out.extend_from_slice(&Q1S_V2_MAGIC);
    out.extend_from_slice(&version.to_le_bytes());
    let flags = if packed { BODY_FLAG_PACKED_PATHS } else { 0 };
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&asset_count.to_le_bytes());
    out.extend_from_slice(&q0rg_count.to_le_bytes());

    write_string_u16(&mut out, &project.meta.name)?;
    out.extend_from_slice(&project.meta.fps.to_le_bytes());
    out.extend_from_slice(&project.meta.stage_width.to_le_bytes());
    out.extend_from_slice(&project.meta.stage_height.to_le_bytes());
    out.extend_from_slice(&project.meta.entry_q0rg_id.to_le_bytes());
    if version >= Q1S_VERSION_STAGE_BACKGROUND {
        out.extend_from_slice(&[
            project.meta.background_color.r,
            project.meta.background_color.g,
            project.meta.background_color.b,
            project.meta.background_color.a,
        ]);
    }

    let mut assets: Vec<&Asset> = project.assets.iter().collect();
    assets.sort_by_key(|a| a.id());
    let media_references = if version >= Q1S_VERSION_SHARED_MEDIA {
        shared_media_references(project)
    } else {
        HashMap::new()
    };
    let mut path_memory = packed.then(PathMemory::default);
    let mut tile_memory = crate::pixels::TileWriteMemory::default();
    for asset in assets {
        if let Asset::Raster(raster) = asset {
            out.extend_from_slice(&raster.asset_id.to_le_bytes());
            out.push(ASSET_KIND_RASTER);
            write_string_u16(
                &mut out,
                project
                    .asset_names
                    .get(&raster.asset_id)
                    .map(String::as_str)
                    .unwrap_or(""),
            )?;
            crate::pixels::write_raster(&mut out, raster, &mut tile_memory)?;
            continue;
        }
        if let Some(original) = media_references.get(&asset.id()) {
            out.extend_from_slice(&asset.id().to_le_bytes());
            out.push(ASSET_KIND_Q0V_REFERENCE);
            write_string_u16(
                &mut out,
                project
                    .asset_names
                    .get(&asset.id())
                    .map(String::as_str)
                    .unwrap_or(""),
            )?;
            out.extend_from_slice(&original.to_le_bytes());
            continue;
        }
        write_asset(
            &mut out,
            asset,
            project.asset_names.get(&asset.id()).map(String::as_str),
            version,
            path_memory.as_mut(),
        )?;
    }

    let mut q0rgs: Vec<&Q0rg> = project.q0rgs.iter().collect();
    q0rgs.sort_by_key(|q| q.q0rg_id);
    for q0rg in q0rgs {
        write_q0rg(&mut out, q0rg, version)?;
    }

    if version >= Q1S_VERSION_LAYER_FOLDERS {
        let metadata_count = u16::try_from(project.layer_metadata.len())
            .map_err(|_| Error::Overflow("layer metadata count exceeds u16"))?;
        out.extend_from_slice(&metadata_count.to_le_bytes());
        let mut metadata: Vec<_> = project.layer_metadata.iter().collect();
        metadata.sort_by_key(|(key, _)| **key);
        for (key, value) in metadata {
            out.extend_from_slice(&key.q0rg_id.to_le_bytes());
            out.extend_from_slice(&key.layer_id.to_le_bytes());
            out.push(match value.kind {
                LayerKind::Normal => LAYER_KIND_NORMAL,
                LayerKind::Folder => LAYER_KIND_FOLDER,
                LayerKind::Mask => LAYER_KIND_MASK,
            });
            match value.parent_folder_id {
                Some(parent_id) => {
                    out.push(1);
                    out.extend_from_slice(&parent_id.to_le_bytes());
                }
                None => out.push(0),
            }
            out.push(u8::from(value.collapsed));
            if version >= Q1S_VERSION_LAYER_STATE {
                out.push(u8::from(value.hidden));
                out.push(u8::from(value.locked));
            }
            if version >= Q1S_VERSION_TIMELINE_MASKS {
                match value.mask_layer_id {
                    Some(mask_layer_id) => {
                        out.push(1);
                        out.extend_from_slice(&mask_layer_id.to_le_bytes());
                    }
                    None => out.push(0),
                }
            }
            if version >= Q1S_VERSION_MASK_PREVIEW {
                out.push(u8::from(value.mask_preview));
            }
            if version >= Q1S_VERSION_RASTER {
                out.push(u8::from(value.raster));
            }
            if version >= Q1S_VERSION_LAYER_FX {
                write_placement_fx(&mut out, value.fx.filters, version);
                if let Some(outline) = value.fx.outline {
                    if !outline.width.is_finite() || !(0.0..=64.0).contains(&outline.width) {
                        return Err(Error::Validation("invalid layer outline width"));
                    }
                    out.push(1);
                    out.extend_from_slice(&outline.width.to_le_bytes());
                    out.extend_from_slice(&[
                        outline.color.r,
                        outline.color.g,
                        outline.color.b,
                        outline.color.a,
                    ]);
                } else {
                    out.push(0);
                }
            }
        }
    }

    if version >= Q1S_VERSION_APPEARANCE_MASKS {
        let appearance_count = u16::try_from(project.asset_appearances.len())
            .map_err(|_| Error::Overflow("vector appearance count exceeds u16"))?;
        out.extend_from_slice(&appearance_count.to_le_bytes());
        let mut appearances: Vec<_> = project.asset_appearances.iter().collect();
        appearances.sort_by_key(|(asset_id, _)| **asset_id);
        for (asset_id, appearance) in appearances {
            out.extend_from_slice(&asset_id.to_le_bytes());
            match appearance.material {
                VectorMaterial::Solid => out.push(VECTOR_MATERIAL_SOLID),
                VectorMaterial::SoftHalo { radius, opacity } => {
                    out.push(VECTOR_MATERIAL_SOFT_HALO);
                    out.extend_from_slice(&radius.to_le_bytes());
                    out.extend_from_slice(&opacity.to_le_bytes());
                }
            }
            let path_count = u16::try_from(appearance.erase_mask.len())
                .map_err(|_| Error::Overflow("appearance erase path count exceeds u16"))?;
            out.extend_from_slice(&path_count.to_le_bytes());
            for path in &appearance.erase_mask {
                write_mask_path(&mut out, path)?;
            }
            if version >= Q1S_VERSION_APPEARANCE_FRAGMENTS {
                let source_count =
                    u16::try_from(appearance.material_source.len()).map_err(|_| {
                        Error::Overflow("appearance material source path count exceeds u16")
                    })?;
                out.extend_from_slice(&source_count.to_le_bytes());
                for path in &appearance.material_source {
                    write_mask_path(&mut out, path)?;
                }
                let clip_count = u16::try_from(appearance.clip_mask.len())
                    .map_err(|_| Error::Overflow("appearance clip path count exceeds u16"))?;
                out.extend_from_slice(&clip_count.to_le_bytes());
                for path in &appearance.clip_mask {
                    write_mask_path(&mut out, path)?;
                }
            }
            if version >= Q1S_VERSION_APPEARANCE_AFFINE {
                for value in [
                    appearance.field_transform.a11,
                    appearance.field_transform.a12,
                    appearance.field_transform.a21,
                    appearance.field_transform.a22,
                    appearance.field_transform.tx,
                    appearance.field_transform.ty,
                ] {
                    out.extend_from_slice(&value.to_le_bytes());
                }
            }
            if version >= Q1S_VERSION_FILL_GRADIENTS {
                match &appearance.fill_gradient {
                    None => out.push(0),
                    Some(gradient) => {
                        out.push(match gradient.kind {
                            GradientKind::Linear => 1,
                            GradientKind::Radial => 2,
                        });
                        let stop_count = u16::try_from(gradient.stops.len())
                            .map_err(|_| Error::Overflow("gradient stop count exceeds u16"))?;
                        out.extend_from_slice(&stop_count.to_le_bytes());
                        for stop in &gradient.stops {
                            out.extend_from_slice(&stop.position.to_le_bytes());
                            out.extend_from_slice(&[
                                stop.color.r,
                                stop.color.g,
                                stop.color.b,
                                stop.color.a,
                            ]);
                        }
                        for value in [
                            gradient.transform.a11,
                            gradient.transform.a12,
                            gradient.transform.a21,
                            gradient.transform.a22,
                            gradient.transform.tx,
                            gradient.transform.ty,
                        ] {
                            out.extend_from_slice(&value.to_le_bytes());
                        }
                    }
                }
            }
        }
    }

    if version >= Q1S_VERSION_AUDIO_TIMELINE_CLIPS {
        let clip_count = u16::try_from(project.audio_clips.len())
            .map_err(|_| Error::Overflow("audio clip count exceeds u16"))?;
        out.extend_from_slice(&clip_count.to_le_bytes());
        let mut clips = project.audio_clips.clone();
        clips.sort_by_key(|clip| (clip.q0rg_id, clip.layer_id, clip.start_frame, clip.asset_id));
        for clip in clips {
            out.extend_from_slice(&clip.q0rg_id.to_le_bytes());
            out.extend_from_slice(&clip.layer_id.to_le_bytes());
            out.extend_from_slice(&clip.start_frame.to_le_bytes());
            out.extend_from_slice(&clip.asset_id.to_le_bytes());
            out.extend_from_slice(&clip.gain.to_le_bytes());
            out.push(u8::from(clip.muted));
            if version >= Q1S_VERSION_AUDIO_EDITING {
                out.extend_from_slice(&clip.source_offset_samples.to_le_bytes());
                out.extend_from_slice(&clip.duration_frames.unwrap_or(0).to_le_bytes());
                out.extend_from_slice(&clip.pan.to_le_bytes());
                out.extend_from_slice(&clip.fade_in_ms.to_le_bytes());
                out.extend_from_slice(&clip.fade_out_ms.to_le_bytes());
            }
        }
    }

    if version >= Q1S_VERSION_PROJECT_RUNTIME {
        let node_count = u16::try_from(project.runtime.project_graph.nodes.len())
            .map_err(|_| Error::Overflow("project dependency node count exceeds u16"))?;
        out.extend_from_slice(&node_count.to_le_bytes());
        let mut nodes = project
            .runtime
            .project_graph
            .nodes
            .iter()
            .collect::<Vec<_>>();
        nodes.sort_by_key(|node| node.node_id);
        for node in nodes {
            out.extend_from_slice(&node.node_id.to_le_bytes());
            match node.parent_node_id {
                Some(parent) => {
                    out.push(1);
                    out.extend_from_slice(&parent.to_le_bytes());
                }
                None => out.push(0),
            }
            write_string_u16(&mut out, &node.alias)?;
            out.push(match node.kind {
                ProjectDependencyKind::Movie => 0,
                ProjectDependencyKind::Q0lang => 1,
            });
            match &node.source {
                ProjectDependencySource::External(path) => {
                    out.push(0);
                    write_string_u16(&mut out, path)?;
                }
                ProjectDependencySource::Embedded(bytes) => {
                    out.push(1);
                    let len = u32::try_from(bytes.len())
                        .map_err(|_| Error::Overflow("embedded dependency exceeds u32"))?;
                    out.extend_from_slice(&len.to_le_bytes());
                    out.extend_from_slice(bytes);
                }
            }
        }

        let script_count = u16::try_from(project.runtime.frame_scripts.len())
            .map_err(|_| Error::Overflow("frame script count exceeds u16"))?;
        out.extend_from_slice(&script_count.to_le_bytes());
        let mut scripts = project.runtime.frame_scripts.iter().collect::<Vec<_>>();
        scripts.sort_by_key(|script| (script.q0rg_id, script.frame, script.layer_id));
        for script in scripts {
            out.extend_from_slice(&script.q0rg_id.to_le_bytes());
            out.extend_from_slice(&script.layer_id.to_le_bytes());
            out.extend_from_slice(&script.frame.to_le_bytes());
            write_string_u16(&mut out, &script.source)?;
        }

        let name_count = u16::try_from(project.runtime.instance_names.len())
            .map_err(|_| Error::Overflow("runtime instance name count exceeds u16"))?;
        out.extend_from_slice(&name_count.to_le_bytes());
        let mut names = project.runtime.instance_names.iter().collect::<Vec<_>>();
        names.sort_by_key(|(key, _)| (key.q0rg_id, key.instance_id));
        for (key, name) in names {
            out.extend_from_slice(&key.q0rg_id.to_le_bytes());
            out.extend_from_slice(&key.instance_id.to_le_bytes());
            write_string_u16(&mut out, name)?;
        }
    }

    if version >= Q1S_VERSION_FRAME_LABELS {
        let count = u16::try_from(project.runtime.frame_labels.len())
            .map_err(|_| Error::Overflow("frame label count exceeds u16"))?;
        out.extend_from_slice(&count.to_le_bytes());
        let mut labels = project.runtime.frame_labels.iter().collect::<Vec<_>>();
        labels.sort_by_key(|(key, _)| (key.q0rg_id, key.frame));
        for (key, label) in labels {
            out.extend_from_slice(&key.q0rg_id.to_le_bytes());
            out.extend_from_slice(&key.frame.to_le_bytes());
            write_string_u16(&mut out, label)?;
        }
    }
    if version >= Q1S_VERSION_CAMERA_TRACK {
        write_camera_track(&mut out, &project.runtime.camera)?;
    }
    if version >= Q1S_VERSION_SCENES {
        let scenes = project.scenes();
        let count =
            u16::try_from(scenes.len()).map_err(|_| Error::Overflow("scene count exceeds u16"))?;
        out.extend_from_slice(&count.to_le_bytes());
        for scene in scenes {
            out.extend_from_slice(&scene.scene_id.to_le_bytes());
            out.extend_from_slice(&scene.q0rg_id.to_le_bytes());
            write_string_u16(&mut out, &scene.name)?;
        }
    }
    if version >= Q1S_VERSION_LIBRARY_FOLDERS {
        let count = u16::try_from(project.runtime.library_folders.len())
            .map_err(|_| Error::Overflow("library folder count exceeds u16"))?;
        out.extend_from_slice(&count.to_le_bytes());
        let mut folders = project.runtime.library_folders.iter().collect::<Vec<_>>();
        folders.sort();
        for path in folders {
            write_string_u16(&mut out, path)?;
        }
        let count = u16::try_from(project.runtime.library_item_folders.len())
            .map_err(|_| Error::Overflow("library item folder count exceeds u16"))?;
        out.extend_from_slice(&count.to_le_bytes());
        let mut items = project
            .runtime
            .library_item_folders
            .iter()
            .collect::<Vec<_>>();
        items.sort_by_key(|(item, _)| **item);
        for (item, path) in items {
            match item {
                LibraryItemReference::Q0rg(id) => {
                    out.push(0);
                    out.extend_from_slice(&id.to_le_bytes());
                }
                LibraryItemReference::Asset(id) => {
                    out.push(1);
                    out.extend_from_slice(&id.to_le_bytes());
                }
            }
            write_string_u16(&mut out, path)?;
        }
    }
    if version >= Q1S_VERSION_PHYSICS {
        crate::physics::write(
            &mut out,
            &project.runtime.physics,
            version >= Q1S_VERSION_PARTICLES,
        )?;
    }
    if version >= Q1S_VERSION_PARTICLES {
        crate::particles::write(&mut out, &project.runtime.particles)?;
        crate::lighting::write(&mut out, &project.runtime.lighting)?;
    }
    if version >= Q1S_VERSION_THREE_D {
        crate::three::wire::write_scene(&mut out, &project.runtime.scene3d)?;
    }
    if version >= Q1S_VERSION_LAYER_PARENTS {
        crate::parenting::write(&mut out, project)?;
    }
    if version >= Q1S_VERSION_SCENE_CAMERAS {
        let cameras = project
            .runtime
            .scene_cameras
            .iter()
            .filter(|(_, track)| **track != CameraTrack::default())
            .collect::<Vec<_>>();
        let count = u16::try_from(cameras.len())
            .map_err(|_| Error::Overflow("scene camera count exceeds u16"))?;
        out.extend_from_slice(&count.to_le_bytes());
        for (q0rg_id, track) in cameras {
            out.extend_from_slice(&q0rg_id.to_le_bytes());
            write_camera_track(&mut out, track)?;
        }
    }
    if version >= Q1S_VERSION_CAMERA_LENGTHS {
        write_camera_lengths(&mut out, project)?;
    }
    Ok(out)
}

/// Whether any camera ends before its scene does.
/// Whether the project has raster layers or drawings, which need q1s v49.
pub fn uses_raster(project: &ProjectV2) -> bool {
    project
        .layer_metadata
        .values()
        .any(|metadata| metadata.raster)
        || project
            .assets
            .iter()
            .any(|asset| matches!(asset, Asset::Raster(_)))
}

fn has_camera_lengths(project: &ProjectV2) -> bool {
    project.runtime.camera.frame_count.is_some()
        || project
            .runtime
            .scene_cameras
            .values()
            .any(|track| track.frame_count.is_some())
}

/// The starting scene's camera length (a flag, then the length when it has
/// one), then how many other scenes' cameras end early and, for each, its
/// scene and length.
fn write_camera_lengths(out: &mut Vec<u8>, project: &ProjectV2) -> Result<(), Error> {
    match project.runtime.camera.frame_count {
        Some(count) => {
            out.push(1);
            out.extend_from_slice(&count.to_le_bytes());
        }
        None => out.push(0),
    }
    let ended = project
        .runtime
        .scene_cameras
        .iter()
        .filter_map(|(q0rg_id, track)| track.frame_count.map(|count| (*q0rg_id, count)))
        .collect::<Vec<_>>();
    let count = u16::try_from(ended.len())
        .map_err(|_| Error::Overflow("camera length count exceeds u16"))?;
    out.extend_from_slice(&count.to_le_bytes());
    for (q0rg_id, frames) in ended {
        out.extend_from_slice(&q0rg_id.to_le_bytes());
        out.extend_from_slice(&frames.to_le_bytes());
    }
    Ok(())
}

fn read_camera_lengths(c: &mut Cursor, runtime: &mut ProjectRuntimeData) -> Result<(), Error> {
    runtime.camera.frame_count = match c.read_u8()? {
        0 => None,
        1 => Some(c.read_u16()?),
        _ => return Err(Error::Validation("invalid camera length flag")),
    };
    let count = c.read_u16()?;
    for _ in 0..count {
        let q0rg_id = c.read_u16()?;
        let frames = c.read_u16()?;
        runtime
            .scene_cameras
            .entry(q0rg_id)
            .or_default()
            .frame_count = Some(frames);
    }
    Ok(())
}

/// Whether any scene besides the starting one has a camera worth saving.
fn has_scene_cameras(project: &ProjectV2) -> bool {
    project
        .runtime
        .scene_cameras
        .values()
        .any(|track| *track != CameraTrack::default())
}

fn write_camera_track(out: &mut Vec<u8>, track: &CameraTrack) -> Result<(), Error> {
    out.push(u8::from(track.enabled));
    let count = u16::try_from(track.keys.len())
        .map_err(|_| Error::Overflow("camera key count exceeds u16"))?;
    out.extend_from_slice(&count.to_le_bytes());
    let mut keys = track.keys.clone();
    keys.sort_by_key(|key| key.frame);
    for key in keys {
        out.extend_from_slice(&key.frame.to_le_bytes());
        out.extend_from_slice(&key.state.center_x.to_le_bytes());
        out.extend_from_slice(&key.state.center_y.to_le_bytes());
        out.extend_from_slice(&key.state.zoom.to_le_bytes());
        out.extend_from_slice(&key.state.rotation.to_le_bytes());
        match key.tween {
            Tween::None => out.push(TWEEN_KIND_NONE),
            Tween::Linear { to_frame } => {
                out.push(TWEEN_KIND_LINEAR);
                out.extend_from_slice(&to_frame.to_le_bytes());
            }
            Tween::Eased { to_frame, easing } | Tween::Shape { to_frame, easing } => {
                out.push(TWEEN_KIND_EASED);
                out.extend_from_slice(&to_frame.to_le_bytes());
                write_easing(out, easing);
            }
        }
    }
    Ok(())
}

fn read_camera_track(c: &mut Cursor) -> Result<CameraTrack, Error> {
    let mut track = CameraTrack {
        enabled: match c.read_u8()? {
            0 => false,
            1 => true,
            _ => return Err(Error::Validation("invalid camera enabled flag")),
        },
        keys: Vec::new(),
        frame_count: None,
    };
    let count = c.read_u16()?;
    track.keys.reserve(usize::from(count));
    for _ in 0..count {
        let frame = c.read_u16()?;
        let state = CameraState {
            center_x: c.read_f32()?,
            center_y: c.read_f32()?,
            zoom: c.read_f32()?,
            rotation: c.read_f32()?,
        };
        let tween = match c.read_u8()? {
            TWEEN_KIND_NONE => Tween::None,
            TWEEN_KIND_LINEAR => Tween::Linear {
                to_frame: c.read_u16()?,
            },
            TWEEN_KIND_EASED => Tween::Eased {
                to_frame: c.read_u16()?,
                easing: read_easing(c)?,
            },
            _ => return Err(Error::Validation("invalid camera tween kind")),
        };
        track.keys.push(CameraKey {
            frame,
            state,
            tween,
        });
    }
    Ok(track)
}

fn write_asset<'a>(
    out: &mut Vec<u8>,
    asset: &'a Asset,
    asset_name: Option<&str>,
    version: u16,
    packed: Option<&mut PathMemory<'a>>,
) -> Result<(), Error> {
    match asset {
        Asset::Bitmap(b) => {
            out.extend_from_slice(&b.asset_id.to_le_bytes());
            out.push(ASSET_KIND_BITMAP);
            if version >= Q1S_VERSION_ASSET_NAMES {
                write_string_u16(out, asset_name.unwrap_or(""))?;
            }
            out.extend_from_slice(&b.width.to_le_bytes());
            out.extend_from_slice(&b.height.to_le_bytes());
            let payload_len = u32::try_from(b.rgba.len())
                .map_err(|_| Error::Overflow("bitmap payload length exceeds u32"))?;
            out.extend_from_slice(&payload_len.to_le_bytes());
            out.extend_from_slice(&b.rgba);
        }
        Asset::Vector(v) => {
            out.extend_from_slice(&v.asset_id.to_le_bytes());
            out.push(ASSET_KIND_VECTOR);
            if version >= Q1S_VERSION_ASSET_NAMES {
                write_string_u16(out, asset_name.unwrap_or(""))?;
            }

            match &v.fill {
                Some(c) => {
                    out.push(1);
                    out.extend_from_slice(&[c.r, c.g, c.b, c.a]);
                }
                None => out.push(0),
            }
            match &v.stroke {
                Some(s) => {
                    // Flag 2 = "stroke + explicit cap byte"; flag 3 adds a
                    // join byte (q1s v41). Flag 1 is the legacy
                    // (round-cap-implicit) form, still accepted by the
                    // reader but never emitted.
                    let joins = version >= Q1S_VERSION_PARTICLES;
                    out.push(if joins { 3 } else { 2 });
                    out.extend_from_slice(&[s.color.r, s.color.g, s.color.b, s.color.a]);
                    out.extend_from_slice(&s.width.to_le_bytes());
                    out.push(match s.cap {
                        crate::geom::CapShape::Round => 0,
                        crate::geom::CapShape::Butt => 1,
                        // Older files know no square nib; flat is closest.
                        crate::geom::CapShape::Square if !joins => 1,
                        crate::geom::CapShape::Square => 2,
                    });
                    if joins {
                        out.push(match s.join {
                            crate::geom::JoinShape::Bevel => 0,
                            crate::geom::JoinShape::Miter => 1,
                            crate::geom::JoinShape::Round => 2,
                        });
                    }
                }
                None => out.push(0),
            }

            let path_count = u16::try_from(v.paths.len())
                .map_err(|_| Error::Overflow("path count exceeds u16"))?;
            if let Some(memory) = packed {
                match memory.earlier(v.asset_id, &v.paths) {
                    Some(earlier) => {
                        out.push(PACKED_PATHS_REPEATED);
                        out.extend_from_slice(&earlier.to_le_bytes());
                    }
                    None => {
                        out.push(PACKED_PATHS_HERE);
                        out.extend_from_slice(&path_count.to_le_bytes());
                        write_packed_paths(out, &v.paths)?;
                    }
                }
            } else {
                out.extend_from_slice(&path_count.to_le_bytes());
                for path in &v.paths {
                    out.push(if path.closed { 1 } else { 0 });
                    let anchor_count = u16::try_from(path.anchors.len())
                        .map_err(|_| Error::Overflow("anchor count exceeds u16"))?;
                    out.extend_from_slice(&anchor_count.to_le_bytes());
                    for anchor in &path.anchors {
                        out.extend_from_slice(&anchor.point.x.to_le_bytes());
                        out.extend_from_slice(&anchor.point.y.to_le_bytes());
                        write_optional_vec2(out, anchor.in_handle);
                        write_optional_vec2(out, anchor.out_handle);
                    }
                }
            }
        }
        Asset::Q0v(v) => {
            out.extend_from_slice(&v.asset_id.to_le_bytes());
            out.push(ASSET_KIND_Q0V);
            if version >= Q1S_VERSION_ASSET_NAMES {
                write_string_u16(out, asset_name.unwrap_or(""))?;
            }
            let payload_len = u32::try_from(v.bytes.len())
                .map_err(|_| Error::Overflow("q0v payload length exceeds u32"))?;
            out.extend_from_slice(&payload_len.to_le_bytes());
            out.extend_from_slice(&v.bytes);
        }
        Asset::Rig(rig) => {
            if version < Q1S_VERSION_RIGGING {
                return Err(Error::Validation(
                    "legacy q1s versions cannot store rigging",
                ));
            }
            write_rig_asset(out, rig, asset_name, version)?;
        }
        Asset::Model(model) => {
            if version < Q1S_VERSION_THREE_D {
                return Err(Error::Validation("legacy q1s versions cannot store 3D"));
            }
            out.extend_from_slice(&model.asset_id.to_le_bytes());
            out.push(ASSET_KIND_MODEL);
            write_string_u16(out, asset_name.unwrap_or(""))?;
            crate::three::wire::write_model(out, &model.data)?;
        }
        // Written by the asset loop, which keeps the file's tile memory.
        Asset::Raster(_) => {
            return Err(Error::Validation(
                "raster drawings are written with their file's tiles",
            ))
        }
    }
    Ok(())
}

// Packed paths. Flash, SWF and imported FLA artwork sit on a grid of
// twentieths of a pixel, and points split from their curves on fortieths. A
// point on that grid is stored as whole steps from the point before, a byte
// or two each instead of four. A handle is stored as steps from its point,
// or, when it came from one of Flash's quadratic curves, as that curve's
// control point: the handle is worked out from it exactly as the importer
// did, and the next point's handle reuses it. Artwork moved after import
// sits a hair off the grid; it is stored as grid steps plus how many float
// steps it is off. Anything else stays a plain float, so packing never moves
// a point.
/// A packed drawing's paths follow.
const PACKED_PATHS_HERE: u8 = 0;
/// A packed drawing has the same paths as an earlier one, by asset id.
const PACKED_PATHS_REPEATED: u8 = 1;

/// The paths a packed file has written so far, so a drawing that is repeated
/// as another asset, as frame-by-frame imports often do, is stored once.
#[derive(Default)]
struct PathMemory<'a> {
    written: HashMap<u64, Vec<(u16, &'a [Path])>>,
}

impl<'a> PathMemory<'a> {
    /// The asset that already wrote these exact paths, or `None` after
    /// remembering them as `asset_id`'s.
    fn earlier(&mut self, asset_id: u16, paths: &'a [Path]) -> Option<u16> {
        use std::hash::{Hash, Hasher};
        let bits = |paths: &[Path]| {
            paths
                .iter()
                .flat_map(|path| {
                    std::iter::once(u32::from(path.closed))
                        .chain(std::iter::once(path.anchors.len() as u32))
                        .chain(path.anchors.iter().flat_map(|anchor| {
                            [Some(anchor.point), anchor.in_handle, anchor.out_handle]
                                .into_iter()
                                .flat_map(|point| match point {
                                    Some(point) => [1, point.x.to_bits(), point.y.to_bits()],
                                    None => [0, 0, 0],
                                })
                        }))
                })
                .collect::<Vec<u32>>()
        };
        let mine = bits(paths);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        mine.hash(&mut hasher);
        let same = self.written.entry(hasher.finish()).or_default();
        if let Some((earlier, _)) = same.iter().find(|(_, other)| bits(other) == mine) {
            return Some(*earlier);
        }
        same.push((asset_id, paths));
        None
    }
}

const PACKED_HAS_IN: u8 = 1;
const PACKED_HAS_OUT: u8 = 2;
const PACKED_POINT_ON_GRID: u8 = 4;
const PACKED_IN_SHIFT: u8 = 3;
const PACKED_OUT_SHIFT: u8 = 5;
/// Grid values in this anchor carry their float-step corrections.
const PACKED_NUDGED: u8 = 0x80;
const PACKED_GRID: f32 = 40.0;
/// The most float steps a value may be off the grid and still count as on it.
const PACKED_MAX_NUDGE: i32 = 1 << 10;

/// How a handle is stored.
const HANDLE_RAW: u8 = 0;
/// Steps from its point.
const HANDLE_ON_GRID: u8 = 1;
/// A quadratic control point, in steps from the point.
const HANDLE_QUADRATIC: u8 = 2;
/// The control point the previous point's out handle came from.
const HANDLE_SHARED: u8 = 3;

fn packed_value(steps: i32) -> f32 {
    steps as f32 / PACKED_GRID
}

/// `value` as grid steps and how many float steps it is off them, when it
/// is on or near the grid.
fn packed_steps(value: f32) -> Option<(i32, i32)> {
    let steps = (value * PACKED_GRID).round();
    // Kept small enough that a step between two points fits an i32.
    if !steps.is_finite() || steps.abs() > (1 << 26) as f32 {
        return None;
    }
    let steps = steps as i32;
    let base = packed_value(steps);
    if base.to_bits() == value.to_bits() {
        return Some((steps, 0));
    }
    // Float steps only count between values of one sign.
    if base == 0.0 || base.is_sign_negative() != value.is_sign_negative() {
        return None;
    }
    let nudge = i64::from(value.to_bits()) - i64::from(base.to_bits());
    (nudge.abs() <= i64::from(PACKED_MAX_NUDGE)).then_some((steps, nudge as i32))
}

fn nudged(steps: i32, nudge: i32) -> Result<f32, Error> {
    let base = packed_value(steps);
    if nudge == 0 {
        return Ok(base);
    }
    if base == 0.0 || nudge.abs() > PACKED_MAX_NUDGE {
        return Err(Error::Validation("invalid packed nudge"));
    }
    let bits = i64::from(base.to_bits()) + i64::from(nudge);
    let value = f32::from_bits(bits as u32);
    if value.is_finite() && value.is_sign_negative() == base.is_sign_negative() {
        Ok(value)
    } else {
        Err(Error::Validation("invalid packed nudge"))
    }
}

/// The handle a quadratic curve from `point` through `control` gives it,
/// worked out as the importers do.
fn quadratic_handle(point: f32, control: f32) -> f32 {
    point + (control - point) * (2.0 / 3.0)
}

/// The control point, in steps, that gives `handle` from `point`.
fn quadratic_control(point: f32, handle: f32) -> Option<i32> {
    let guess = ((point + (handle - point) * 1.5) * PACKED_GRID).round();
    if !guess.is_finite() || guess.abs() > (1 << 26) as f32 {
        return None;
    }
    let guess = guess as i32;
    [guess, guess - 1, guess + 1]
        .into_iter()
        .find(|steps| quadratic_handle(point, packed_value(*steps)).to_bits() == handle.to_bits())
}

/// How one handle of a packed anchor is stored.
enum PackedHandle {
    Raw(Vec2),
    OnGrid((i32, i32), (i32, i32)),
    Quadratic((i32, i32)),
    Shared,
}

fn pack_handle(
    point: Vec2,
    handle: Vec2,
    shared: Option<(i32, i32)>,
    may_share: bool,
) -> PackedHandle {
    let from_control = |(x, y): (i32, i32)| {
        quadratic_handle(point.x, packed_value(x)).to_bits() == handle.x.to_bits()
            && quadratic_handle(point.y, packed_value(y)).to_bits() == handle.y.to_bits()
    };
    let grid = packed_steps(handle.x).zip(packed_steps(handle.y));
    if may_share && shared.is_some_and(from_control) {
        return PackedHandle::Shared;
    }
    if let Some(((x, 0), (y, 0))) = grid {
        return PackedHandle::OnGrid((x, y), (0, 0));
    }
    if let Some(control) =
        quadratic_control(point.x, handle.x).zip(quadratic_control(point.y, handle.y))
    {
        return PackedHandle::Quadratic(control);
    }
    match grid {
        Some(((x, nudge_x), (y, nudge_y))) => PackedHandle::OnGrid((x, y), (nudge_x, nudge_y)),
        None => PackedHandle::Raw(handle),
    }
}

fn write_packed_paths(out: &mut Vec<u8>, paths: &[Path]) -> Result<(), Error> {
    let mut previous = (0, 0);
    let mut control: Option<(i32, i32)> = None;
    for path in paths {
        out.push(u8::from(path.closed));
        let anchor_count = u16::try_from(path.anchors.len())
            .map_err(|_| Error::Overflow("anchor count exceeds u16"))?;
        out.extend_from_slice(&anchor_count.to_le_bytes());
        for anchor in &path.anchors {
            let mut header = 0;
            if anchor.in_handle.is_some() {
                header |= PACKED_HAS_IN;
            }
            if anchor.out_handle.is_some() {
                header |= PACKED_HAS_OUT;
            }
            let point = packed_steps(anchor.point.x).zip(packed_steps(anchor.point.y));
            let Some(((x, nudge_x), (y, nudge_y))) = point else {
                // Off the grid: everything plain.
                out.push(header);
                for value in [Some(anchor.point), anchor.in_handle, anchor.out_handle]
                    .into_iter()
                    .flatten()
                {
                    out.extend_from_slice(&value.x.to_le_bytes());
                    out.extend_from_slice(&value.y.to_le_bytes());
                }
                control = None;
                continue;
            };
            header |= PACKED_POINT_ON_GRID;
            let shared = control.take();
            let handles = [
                anchor
                    .in_handle
                    .map(|handle| pack_handle(anchor.point, handle, shared, true)),
                anchor
                    .out_handle
                    .map(|handle| pack_handle(anchor.point, handle, None, false)),
            ];
            let mut nudges = vec![nudge_x, nudge_y];
            for (side, handle) in handles.iter().enumerate() {
                let Some(handle) = handle else {
                    continue;
                };
                let mode = match handle {
                    PackedHandle::Raw(_) => HANDLE_RAW,
                    PackedHandle::OnGrid(_, (nudge_x, nudge_y)) => {
                        nudges.extend([*nudge_x, *nudge_y]);
                        HANDLE_ON_GRID
                    }
                    PackedHandle::Quadratic(steps) => {
                        if side == 1 {
                            control = Some(*steps);
                        }
                        HANDLE_QUADRATIC
                    }
                    PackedHandle::Shared => HANDLE_SHARED,
                };
                header |= mode
                    << if side == 0 {
                        PACKED_IN_SHIFT
                    } else {
                        PACKED_OUT_SHIFT
                    };
            }
            let nudge = nudges.iter().any(|nudge| *nudge != 0);
            if nudge {
                header |= PACKED_NUDGED;
            }
            out.push(header);
            write_zigzag(out, x - previous.0);
            write_zigzag(out, y - previous.1);
            if nudge {
                write_zigzag(out, nudge_x);
                write_zigzag(out, nudge_y);
            }
            previous = (x, y);
            for handle in handles.into_iter().flatten() {
                match handle {
                    PackedHandle::Raw(value) => {
                        out.extend_from_slice(&value.x.to_le_bytes());
                        out.extend_from_slice(&value.y.to_le_bytes());
                    }
                    PackedHandle::OnGrid(steps, nudges) => {
                        write_zigzag(out, steps.0 - x);
                        write_zigzag(out, steps.1 - y);
                        if nudge {
                            write_zigzag(out, nudges.0);
                            write_zigzag(out, nudges.1);
                        }
                    }
                    PackedHandle::Quadratic(steps) => {
                        write_zigzag(out, steps.0 - x);
                        write_zigzag(out, steps.1 - y);
                    }
                    PackedHandle::Shared => {}
                }
            }
        }
    }
    Ok(())
}

fn read_packed_path(
    c: &mut Cursor,
    previous: &mut (i32, i32),
    control: &mut Option<(i32, i32)>,
) -> Result<Path, Error> {
    let closed = match c.read_u8()? {
        0 => false,
        1 => true,
        _ => return Err(Error::Validation("invalid path closed flag")),
    };
    let anchor_count = c.read_u16()?;
    let mut anchors = Vec::with_capacity(usize::from(anchor_count));
    let step = |from: i32, by: i32| {
        from.checked_add(by)
            .ok_or(Error::Validation("packed path step overflows"))
    };
    for _ in 0..anchor_count {
        let header = c.read_u8()?;
        let has = [header & PACKED_HAS_IN != 0, header & PACKED_HAS_OUT != 0];
        let modes = [
            (header >> PACKED_IN_SHIFT) & 3,
            (header >> PACKED_OUT_SHIFT) & 3,
        ];
        for side in 0..2 {
            if !has[side] && modes[side] != HANDLE_RAW {
                return Err(Error::Validation("invalid packed anchor flags"));
            }
        }
        if header & PACKED_POINT_ON_GRID == 0 {
            if modes != [HANDLE_RAW; 2] || header & PACKED_NUDGED != 0 {
                return Err(Error::Validation("invalid packed anchor flags"));
            }
            let point = Vec2::new(c.read_f32()?, c.read_f32()?);
            let mut handles = [None, None];
            for (handle, present) in handles.iter_mut().zip(has) {
                if present {
                    *handle = Some(Vec2::new(c.read_f32()?, c.read_f32()?));
                }
            }
            *control = None;
            anchors.push(Anchor {
                point,
                in_handle: handles[0],
                out_handle: handles[1],
            });
            continue;
        }
        let nudge = header & PACKED_NUDGED != 0;
        let read_nudge = |c: &mut Cursor| -> Result<i32, Error> {
            if nudge {
                c.read_zigzag()
            } else {
                Ok(0)
            }
        };
        let (x, y) = (
            step(previous.0, c.read_zigzag()?)?,
            step(previous.1, c.read_zigzag()?)?,
        );
        *previous = (x, y);
        let at = Vec2::new(nudged(x, read_nudge(c)?)?, nudged(y, read_nudge(c)?)?);
        let shared = control.take();
        let mut handles = [None, None];
        for (side, handle) in handles.iter_mut().enumerate() {
            if !has[side] {
                continue;
            }
            let from_control = |(cx, cy): (i32, i32)| {
                Vec2::new(
                    quadratic_handle(at.x, packed_value(cx)),
                    quadratic_handle(at.y, packed_value(cy)),
                )
            };
            *handle = Some(match modes[side] {
                HANDLE_RAW => Vec2::new(c.read_f32()?, c.read_f32()?),
                HANDLE_ON_GRID => {
                    let steps = (step(x, c.read_zigzag()?)?, step(y, c.read_zigzag()?)?);
                    Vec2::new(
                        nudged(steps.0, read_nudge(c)?)?,
                        nudged(steps.1, read_nudge(c)?)?,
                    )
                }
                HANDLE_QUADRATIC => {
                    let steps = (step(x, c.read_zigzag()?)?, step(y, c.read_zigzag()?)?);
                    if side == 1 {
                        *control = Some(steps);
                    }
                    from_control(steps)
                }
                _ => from_control(
                    shared
                        .filter(|_| side == 0)
                        .ok_or(Error::Validation("packed handle has no curve to share"))?,
                ),
            });
        }
        anchors.push(Anchor {
            point: at,
            in_handle: handles[0],
            out_handle: handles[1],
        });
    }
    Ok(Path { anchors, closed })
}

fn write_rig_asset(
    out: &mut Vec<u8>,
    rig: &RigAsset,
    asset_name: Option<&str>,
    version: u16,
) -> Result<(), Error> {
    out.extend_from_slice(&rig.asset_id.to_le_bytes());
    out.push(ASSET_KIND_RIG);
    write_string_u16(out, asset_name.unwrap_or(""))?;
    out.extend_from_slice(&rig.owner_q0rg_id.to_le_bytes());
    let mut collection_lengths = vec![
        rig.nodes.len(),
        rig.controls.len(),
        rig.constraints.len(),
        rig.channels.len(),
        rig.drivers.len(),
        rig.poses.len(),
    ];
    if version >= Q1S_VERSION_RIG_DEFORMERS {
        collection_lengths.push(rig.deformers.len());
    }
    if version >= Q1S_VERSION_RIG_POSE_VARIANTS {
        collection_lengths.push(rig.pose_drivers.len());
        collection_lengths.push(rig.mirror_pairs.len());
        collection_lengths.push(rig.variants.len());
    }
    for len in collection_lengths {
        out.extend_from_slice(
            &u16::try_from(len)
                .map_err(|_| Error::Overflow("rig collection count exceeds u16"))?
                .to_le_bytes(),
        );
    }
    for node in &rig.nodes {
        out.extend_from_slice(&node.node_id.to_le_bytes());
        write_string_u16(out, &node.name)?;
        write_optional_u16(out, node.parent);
        write_transform2d(out, node.rest);
        out.extend_from_slice(&node.length.to_le_bytes());
        match node.binding {
            None => out.push(0),
            Some(binding) => {
                out.push(1);
                out.extend_from_slice(&binding.instance_id.to_le_bytes());
                write_affine(out, binding.bind_offset);
            }
        }
    }
    for control in &rig.controls {
        out.extend_from_slice(&control.control_id.to_le_bytes());
        write_string_u16(out, &control.name)?;
        out.push(match control.kind {
            RigControlKind::Position2D => 0,
            RigControlKind::Rotation => 1,
            RigControlKind::Slider => 2,
            RigControlKind::Toggle => 3,
        });
        write_optional_u16(out, control.target_node);
        for value in [
            control.rest_x,
            control.rest_y,
            control.rest_value,
            control.min_value,
            control.max_value,
        ] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.push(u8::from(control.public_in_simple));
    }
    for constraint in &rig.constraints {
        match *constraint {
            RigConstraint::RotationLimit {
                constraint_id,
                node_id,
                min_radians,
                max_radians,
            } => {
                out.push(0);
                out.extend_from_slice(&constraint_id.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                out.extend_from_slice(&min_radians.to_le_bytes());
                out.extend_from_slice(&max_radians.to_le_bytes());
            }
            RigConstraint::PositionLimit {
                constraint_id,
                node_id,
                min_x,
                max_x,
                min_y,
                max_y,
            } => {
                out.push(2);
                out.extend_from_slice(&constraint_id.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                out.extend_from_slice(&min_x.to_le_bytes());
                out.extend_from_slice(&max_x.to_le_bytes());
                out.extend_from_slice(&min_y.to_le_bytes());
                out.extend_from_slice(&max_y.to_le_bytes());
            }
            RigConstraint::Aim {
                constraint_id,
                node_id,
                target_control,
                angle_offset,
                weight,
            } => {
                out.push(3);
                out.extend_from_slice(&constraint_id.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                out.extend_from_slice(&target_control.to_le_bytes());
                out.extend_from_slice(&angle_offset.to_le_bytes());
                out.extend_from_slice(&weight.to_le_bytes());
            }
            RigConstraint::Transform {
                constraint_id,
                node_id,
                target_node,
                position_weight,
                rotation_weight,
            } => {
                out.push(4);
                out.extend_from_slice(&constraint_id.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                out.extend_from_slice(&target_node.to_le_bytes());
                out.extend_from_slice(&position_weight.to_le_bytes());
                out.extend_from_slice(&rotation_weight.to_le_bytes());
            }
            RigConstraint::Distance {
                constraint_id,
                node_id,
                target_control,
                min_distance,
                max_distance,
                weight,
            } => {
                out.push(5);
                out.extend_from_slice(&constraint_id.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                out.extend_from_slice(&target_control.to_le_bytes());
                out.extend_from_slice(&min_distance.to_le_bytes());
                out.extend_from_slice(&max_distance.to_le_bytes());
                out.extend_from_slice(&weight.to_le_bytes());
            }
            RigConstraint::TwoBoneIk {
                constraint_id,
                root_node,
                mid_node,
                tip_node,
                target_control,
                pole_control,
                weight,
                allow_stretch,
                max_stretch,
            } => {
                out.push(1);
                out.extend_from_slice(&constraint_id.to_le_bytes());
                out.extend_from_slice(&root_node.to_le_bytes());
                out.extend_from_slice(&mid_node.to_le_bytes());
                out.extend_from_slice(&tip_node.to_le_bytes());
                out.extend_from_slice(&target_control.to_le_bytes());
                write_optional_u16(out, pole_control);
                out.extend_from_slice(&weight.to_le_bytes());
                out.push(u8::from(allow_stretch));
                out.extend_from_slice(&max_stretch.to_le_bytes());
            }
        }
    }
    for channel in &rig.channels {
        write_rig_property_ref(out, channel.property);
        out.extend_from_slice(
            &u16::try_from(channel.keys.len())
                .map_err(|_| Error::Overflow("rig key count exceeds u16"))?
                .to_le_bytes(),
        );
        let mut keys = channel.keys.clone();
        keys.sort_by_key(|key| key.frame);
        for key in keys {
            out.extend_from_slice(&key.frame.to_le_bytes());
            out.extend_from_slice(&key.value.to_le_bytes());
            write_easing(out, key.easing);
        }
    }
    for driver in &rig.drivers {
        out.extend_from_slice(&driver.driver_id.to_le_bytes());
        out.extend_from_slice(&driver.source_control.to_le_bytes());
        out.extend_from_slice(&driver.source_min.to_le_bytes());
        out.extend_from_slice(&driver.source_max.to_le_bytes());
        write_rig_property_ref(out, driver.target);
        out.extend_from_slice(&driver.target_min.to_le_bytes());
        out.extend_from_slice(&driver.target_max.to_le_bytes());
    }
    for pose in &rig.poses {
        out.extend_from_slice(&pose.pose_id.to_le_bytes());
        write_string_u16(out, &pose.name)?;
        out.extend_from_slice(
            &u16::try_from(pose.values.len())
                .map_err(|_| Error::Overflow("rig pose value count exceeds u16"))?
                .to_le_bytes(),
        );
        for value in &pose.values {
            write_rig_property_ref(out, value.property);
            out.extend_from_slice(&value.value.to_le_bytes());
        }
    }
    if version >= Q1S_VERSION_RIG_DEFORMERS {
        for deformer in &rig.deformers {
            match deformer {
                RigDeformer::Skin {
                    deformer_id,
                    instance_id,
                    asset_id,
                    bind_transform,
                    bones,
                    anchors,
                } => {
                    out.push(0);
                    out.extend_from_slice(&deformer_id.to_le_bytes());
                    out.extend_from_slice(&instance_id.to_le_bytes());
                    out.extend_from_slice(&asset_id.to_le_bytes());
                    write_affine(out, *bind_transform);
                    out.extend_from_slice(
                        &u16::try_from(bones.len())
                            .map_err(|_| Error::Overflow("rig skin bone count exceeds u16"))?
                            .to_le_bytes(),
                    );
                    for bone in bones {
                        out.extend_from_slice(&bone.node_id.to_le_bytes());
                        write_affine(out, bone.inverse_rest_world);
                    }
                    out.extend_from_slice(
                        &u16::try_from(anchors.len())
                            .map_err(|_| Error::Overflow("rig skin anchor count exceeds u16"))?
                            .to_le_bytes(),
                    );
                    for anchor in anchors {
                        out.extend_from_slice(&anchor.path_index.to_le_bytes());
                        out.extend_from_slice(&anchor.anchor_index.to_le_bytes());
                        out.push(
                            u8::try_from(anchor.weights.len())
                                .map_err(|_| Error::Overflow("rig skin weight count exceeds u8"))?,
                        );
                        for weight in &anchor.weights {
                            out.extend_from_slice(&weight.node_id.to_le_bytes());
                            out.extend_from_slice(&weight.weight.to_le_bytes());
                        }
                    }
                }
                RigDeformer::Bend {
                    deformer_id,
                    instance_id,
                    asset_id,
                    bind_transform,
                    axis_start,
                    axis_end,
                    start_control,
                    middle_control,
                    end_control,
                } => {
                    out.push(1);
                    out.extend_from_slice(&deformer_id.to_le_bytes());
                    out.extend_from_slice(&instance_id.to_le_bytes());
                    out.extend_from_slice(&asset_id.to_le_bytes());
                    write_affine(out, *bind_transform);
                    for point in [axis_start, axis_end] {
                        out.extend_from_slice(&point.x.to_le_bytes());
                        out.extend_from_slice(&point.y.to_le_bytes());
                    }
                    for control in [start_control, middle_control, end_control] {
                        out.extend_from_slice(&control.to_le_bytes());
                    }
                }
                RigDeformer::Cage {
                    deformer_id,
                    instance_id,
                    asset_id,
                    bind_transform,
                    rest_min,
                    rest_max,
                    controls,
                } => {
                    out.push(2);
                    out.extend_from_slice(&deformer_id.to_le_bytes());
                    out.extend_from_slice(&instance_id.to_le_bytes());
                    out.extend_from_slice(&asset_id.to_le_bytes());
                    write_affine(out, *bind_transform);
                    for point in [rest_min, rest_max] {
                        out.extend_from_slice(&point.x.to_le_bytes());
                        out.extend_from_slice(&point.y.to_le_bytes());
                    }
                    for control in controls {
                        out.extend_from_slice(&control.to_le_bytes());
                    }
                }
            }
        }
    }
    if version >= Q1S_VERSION_RIG_POSE_VARIANTS {
        for driver in &rig.pose_drivers {
            out.extend_from_slice(&driver.driver_id.to_le_bytes());
            out.extend_from_slice(&driver.source_control.to_le_bytes());
            out.extend_from_slice(&driver.pose_id.to_le_bytes());
            out.extend_from_slice(&driver.source_min.to_le_bytes());
            out.extend_from_slice(&driver.source_max.to_le_bytes());
            out.extend_from_slice(&driver.weight_min.to_le_bytes());
            out.extend_from_slice(&driver.weight_max.to_le_bytes());
            out.push(match driver.mode {
                RigPoseBlendMode::Override => 0,
                RigPoseBlendMode::Additive => 1,
            });
        }
        for pair in &rig.mirror_pairs {
            write_rig_property_ref(out, pair.left);
            write_rig_property_ref(out, pair.right);
            out.extend_from_slice(&pair.multiplier.to_le_bytes());
            out.extend_from_slice(&pair.offset.to_le_bytes());
        }
        for variant in &rig.variants {
            out.extend_from_slice(&variant.variant_id.to_le_bytes());
            write_string_u16(out, &variant.name)?;
            out.extend_from_slice(&variant.instance_id.to_le_bytes());
            out.extend_from_slice(&variant.source_control.to_le_bytes());
            out.extend_from_slice(
                &u16::try_from(variant.choices.len())
                    .map_err(|_| Error::Overflow("rig variant choice count exceeds u16"))?
                    .to_le_bytes(),
            );
            for choice in &variant.choices {
                write_string_u16(out, &choice.name)?;
                match choice.target {
                    Target::Asset(id) => {
                        out.push(0);
                        out.extend_from_slice(&id.to_le_bytes());
                    }
                    Target::Q0rg(id) => {
                        out.push(1);
                        out.extend_from_slice(&id.to_le_bytes());
                    }
                }
            }
        }
    }
    Ok(())
}

fn write_rig_property_ref(out: &mut Vec<u8>, property: RigPropertyRef) {
    let (kind, id) = match property {
        RigPropertyRef::ControlX(id) => (0, id),
        RigPropertyRef::ControlY(id) => (1, id),
        RigPropertyRef::ControlValue(id) => (2, id),
        RigPropertyRef::NodeRotation(id) => (3, id),
        RigPropertyRef::ConstraintWeight(id) => (4, id),
        RigPropertyRef::NodeTx(id) => (5, id),
        RigPropertyRef::NodeTy(id) => (6, id),
        RigPropertyRef::NodeScaleX(id) => (7, id),
        RigPropertyRef::NodeScaleY(id) => (8, id),
        RigPropertyRef::BindingA11(id) => (9, id),
        RigPropertyRef::BindingA12(id) => (10, id),
        RigPropertyRef::BindingA21(id) => (11, id),
        RigPropertyRef::BindingA22(id) => (12, id),
        RigPropertyRef::BindingTx(id) => (13, id),
        RigPropertyRef::BindingTy(id) => (14, id),
    };
    out.push(kind);
    out.extend_from_slice(&id.to_le_bytes());
}

fn write_optional_u16(out: &mut Vec<u8>, value: Option<u16>) {
    match value {
        Some(value) => {
            out.push(1);
            out.extend_from_slice(&value.to_le_bytes());
        }
        None => out.push(0),
    }
}

fn write_transform2d(out: &mut Vec<u8>, transform: Transform2D) {
    for value in [
        transform.tx,
        transform.ty,
        transform.sx,
        transform.sy,
        transform.rotation,
        transform.skew_x,
        transform.skew_y,
    ] {
        out.extend_from_slice(&value.to_le_bytes());
    }
}

fn write_affine(out: &mut Vec<u8>, affine: Affine) {
    for value in [
        affine.a11, affine.a12, affine.a21, affine.a22, affine.tx, affine.ty,
    ] {
        out.extend_from_slice(&value.to_le_bytes());
    }
}

fn write_mask_path(out: &mut Vec<u8>, path: &Path) -> Result<(), Error> {
    out.push(u8::from(path.closed));
    let anchor_count = u16::try_from(path.anchors.len())
        .map_err(|_| Error::Overflow("appearance mask anchor count exceeds u16"))?;
    out.extend_from_slice(&anchor_count.to_le_bytes());
    for anchor in &path.anchors {
        out.extend_from_slice(&anchor.point.x.to_le_bytes());
        out.extend_from_slice(&anchor.point.y.to_le_bytes());
        write_optional_vec2(out, anchor.in_handle);
        write_optional_vec2(out, anchor.out_handle);
    }
    Ok(())
}

fn write_optional_vec2(out: &mut Vec<u8>, v: Option<Vec2>) {
    match v {
        Some(p) => {
            out.push(1);
            out.extend_from_slice(&p.x.to_le_bytes());
            out.extend_from_slice(&p.y.to_le_bytes());
        }
        None => out.push(0),
    }
}

fn write_easing(out: &mut Vec<u8>, easing: Easing) {
    match easing {
        Easing::Linear => out.push(EASING_KIND_LINEAR),
        Easing::Hold => out.push(EASING_KIND_HOLD),
        Easing::Preset { family, mode } => {
            out.push(EASING_KIND_PRESET);
            out.push(family as u8);
            out.push(mode as u8);
        }
        Easing::CubicBezier { x1, y1, x2, y2 } => {
            out.push(EASING_KIND_CUBIC_BEZIER);
            out.extend_from_slice(&x1.to_le_bytes());
            out.extend_from_slice(&y1.to_le_bytes());
            out.extend_from_slice(&x2.to_le_bytes());
            out.extend_from_slice(&y2.to_le_bytes());
        }
    }
}

fn has_instance_outline(project: &ProjectV2) -> bool {
    project
        .q0rgs
        .iter()
        .flat_map(|symbol| &symbol.layers)
        .flat_map(|layer| &layer.placements)
        .any(|placement| placement.fx.outline.is_some())
        || project
            .layer_metadata
            .values()
            .any(|layer| layer.fx.filters.outline.is_some())
}

fn write_placement_fx(out: &mut Vec<u8>, fx: PlacementFx, version: u16) {
    let mut flags = 0u8;
    if (fx.opacity - 1.0).abs() > 1.0e-6 {
        flags |= PLACEMENT_FX_OPACITY;
    }
    if fx.blend_mode != BlendMode::Normal {
        flags |= PLACEMENT_FX_BLEND;
    }
    if fx.blur.is_some() {
        flags |= PLACEMENT_FX_BLUR;
    }
    if fx.glow.is_some() {
        flags |= PLACEMENT_FX_GLOW;
    }
    if fx.shadow.is_some() {
        flags |= PLACEMENT_FX_SHADOW;
    }
    if version >= Q1S_VERSION_AUDIO_CLIP_FX {
        if (fx.audio_gain - 1.0).abs() > 1.0e-6 {
            flags |= PLACEMENT_FX_AUDIO_GAIN;
        }
        if fx.audio_muted {
            flags |= PLACEMENT_FX_AUDIO_MUTED;
        }
    }
    if version >= Q1S_VERSION_Q0RG_PLAYBACK && fx.q0rg_playback != Q0rgPlayback::default() {
        flags |= PLACEMENT_FX_Q0RG_PLAYBACK;
    }
    out.push(flags);
    if flags & PLACEMENT_FX_OPACITY != 0 {
        out.extend_from_slice(&fx.opacity.to_le_bytes());
    }
    if flags & PLACEMENT_FX_BLEND != 0 {
        out.push(match fx.blend_mode {
            BlendMode::Normal => BLEND_MODE_NORMAL,
            BlendMode::Multiply => BLEND_MODE_MULTIPLY,
            BlendMode::Screen => BLEND_MODE_SCREEN,
            BlendMode::Add => BLEND_MODE_ADD,
            BlendMode::Overlay => BLEND_MODE_OVERLAY,
        });
    }
    if let Some(blur) = fx.blur {
        out.extend_from_slice(&blur.radius_x.to_le_bytes());
        if version >= Q1S_VERSION_ANISOTROPIC_FX {
            out.extend_from_slice(&blur.radius_y.to_le_bytes());
            out.push(blur.quality);
        }
    }
    if let Some(glow) = fx.glow {
        out.extend_from_slice(&[glow.color.r, glow.color.g, glow.color.b, glow.color.a]);
        out.extend_from_slice(&glow.radius_x.to_le_bytes());
        if version >= Q1S_VERSION_ANISOTROPIC_FX {
            out.extend_from_slice(&glow.radius_y.to_le_bytes());
        }
        out.extend_from_slice(&glow.strength.to_le_bytes());
        if version >= Q1S_VERSION_ANISOTROPIC_FX {
            out.push(glow.quality);
        }
    }
    if flags & PLACEMENT_FX_AUDIO_GAIN != 0 {
        out.extend_from_slice(&fx.audio_gain.to_le_bytes());
    }
    if let Some(shadow) = fx.shadow {
        out.extend_from_slice(&[
            shadow.color.r,
            shadow.color.g,
            shadow.color.b,
            shadow.color.a,
        ]);
        out.extend_from_slice(&shadow.blur_radius.to_le_bytes());
        out.extend_from_slice(&shadow.offset_x.to_le_bytes());
        out.extend_from_slice(&shadow.offset_y.to_le_bytes());
        out.extend_from_slice(&shadow.strength.to_le_bytes());
        if version >= Q1S_VERSION_SHADOW_QUALITY {
            out.push(shadow.quality);
        }
    }
    if flags & PLACEMENT_FX_Q0RG_PLAYBACK != 0 {
        out.push(match fx.q0rg_playback.mode {
            Q0rgPlaybackMode::Loop => Q0RG_PLAYBACK_LOOP,
            Q0rgPlaybackMode::PlayOnce => Q0RG_PLAYBACK_PLAY_ONCE,
            Q0rgPlaybackMode::LoopReversed => Q0RG_PLAYBACK_LOOP_REVERSED,
            Q0rgPlaybackMode::PlayReversedOnce => Q0RG_PLAYBACK_PLAY_REVERSED_ONCE,
            Q0rgPlaybackMode::SingleFrame => Q0RG_PLAYBACK_SINGLE_FRAME,
            Q0rgPlaybackMode::Manual => Q0RG_PLAYBACK_MANUAL,
        });
        out.extend_from_slice(&fx.q0rg_playback.first_frame.to_le_bytes());
        match fx.q0rg_playback.last_frame {
            Some(last) => {
                out.push(1);
                out.extend_from_slice(&last.to_le_bytes());
            }
            None => out.push(0),
        }
        out.extend_from_slice(&fx.q0rg_playback.single_frame.to_le_bytes());
        if version >= Q1S_VERSION_Q0RG_CLOCK {
            out.push(u8::from(fx.q0rg_playback.placement_relative));
        }
        if version >= Q1S_VERSION_Q0RG_SPEED {
            out.extend_from_slice(&fx.q0rg_playback.speed_percent.to_le_bytes());
        }
    }
    if version >= Q1S_VERSION_TINT {
        match fx.tint {
            None => out.push(0),
            Some(tint) => {
                out.push(1);
                out.extend_from_slice(&[tint.color.r, tint.color.g, tint.color.b]);
                out.extend_from_slice(&tint.amount.to_le_bytes());
            }
        }
    }
    if version >= Q1S_VERSION_THREE_D {
        crate::three::wire::write_space(out, fx.three);
    }
    if version >= Q1S_VERSION_OUTLINE_FX {
        out.push(u8::from(fx.outline.is_some()));
        if let Some(outline) = fx.outline {
            out.extend_from_slice(&outline.width.to_le_bytes());
            out.extend_from_slice(&[
                outline.color.r,
                outline.color.g,
                outline.color.b,
                outline.color.a,
            ]);
        }
    }
}

fn read_placement_fx(c: &mut Cursor<'_>, version: u16) -> Result<PlacementFx, Error> {
    let flags = c.read_u8()?;
    let mut allowed_flags = PLACEMENT_FX_OPACITY
        | PLACEMENT_FX_BLEND
        | PLACEMENT_FX_BLUR
        | PLACEMENT_FX_GLOW
        | PLACEMENT_FX_SHADOW;
    if version >= Q1S_VERSION_AUDIO_CLIP_FX {
        allowed_flags |= PLACEMENT_FX_AUDIO_GAIN | PLACEMENT_FX_AUDIO_MUTED;
    }
    if version >= Q1S_VERSION_Q0RG_PLAYBACK {
        allowed_flags |= PLACEMENT_FX_Q0RG_PLAYBACK;
    }
    if flags & !allowed_flags != 0 {
        return Err(Error::Validation("invalid placement fx flags"));
    }
    let opacity = if flags & PLACEMENT_FX_OPACITY != 0 {
        c.read_f32()?
    } else {
        1.0
    };
    let blend_mode = if flags & PLACEMENT_FX_BLEND != 0 {
        match c.read_u8()? {
            BLEND_MODE_NORMAL => BlendMode::Normal,
            BLEND_MODE_MULTIPLY => BlendMode::Multiply,
            BLEND_MODE_SCREEN => BlendMode::Screen,
            BLEND_MODE_ADD => BlendMode::Add,
            BLEND_MODE_OVERLAY => BlendMode::Overlay,
            _ => return Err(Error::Validation("invalid placement blend mode")),
        }
    } else {
        BlendMode::Normal
    };
    let blur = if flags & PLACEMENT_FX_BLUR != 0 {
        let radius_x = c.read_f32()?;
        let (radius_y, quality) = if version >= Q1S_VERSION_ANISOTROPIC_FX {
            (c.read_f32()?, c.read_u8()?)
        } else {
            (radius_x, 3)
        };
        Some(BlurFx {
            radius_x,
            radius_y,
            quality,
        })
    } else {
        None
    };
    let glow = if flags & PLACEMENT_FX_GLOW != 0 {
        let color = Rgba {
            r: c.read_u8()?,
            g: c.read_u8()?,
            b: c.read_u8()?,
            a: c.read_u8()?,
        };
        let radius_x = c.read_f32()?;
        let radius_y = if version >= Q1S_VERSION_ANISOTROPIC_FX {
            c.read_f32()?
        } else {
            radius_x
        };
        let strength = c.read_f32()?;
        let quality = if version >= Q1S_VERSION_ANISOTROPIC_FX {
            c.read_u8()?
        } else {
            3
        };
        Some(GlowFx {
            color,
            radius_x,
            radius_y,
            strength,
            quality,
        })
    } else {
        None
    };
    let audio_gain = if flags & PLACEMENT_FX_AUDIO_GAIN != 0 {
        c.read_f32()?
    } else {
        1.0
    };
    let audio_muted = flags & PLACEMENT_FX_AUDIO_MUTED != 0;
    let shadow = if flags & PLACEMENT_FX_SHADOW != 0 {
        Some(DropShadowFx {
            color: Rgba {
                r: c.read_u8()?,
                g: c.read_u8()?,
                b: c.read_u8()?,
                a: c.read_u8()?,
            },
            blur_radius: c.read_f32()?,
            offset_x: c.read_f32()?,
            offset_y: c.read_f32()?,
            strength: c.read_f32()?,
            quality: if version >= Q1S_VERSION_SHADOW_QUALITY {
                c.read_u8()?
            } else {
                3
            },
        })
    } else {
        None
    };
    let q0rg_playback = if flags & PLACEMENT_FX_Q0RG_PLAYBACK != 0 {
        let mode = match c.read_u8()? {
            Q0RG_PLAYBACK_LOOP => Q0rgPlaybackMode::Loop,
            Q0RG_PLAYBACK_PLAY_ONCE => Q0rgPlaybackMode::PlayOnce,
            Q0RG_PLAYBACK_LOOP_REVERSED => Q0rgPlaybackMode::LoopReversed,
            Q0RG_PLAYBACK_PLAY_REVERSED_ONCE => Q0rgPlaybackMode::PlayReversedOnce,
            Q0RG_PLAYBACK_SINGLE_FRAME => Q0rgPlaybackMode::SingleFrame,
            Q0RG_PLAYBACK_MANUAL if version >= Q1S_VERSION_MANUAL_Q0RG_PLAYBACK => {
                Q0rgPlaybackMode::Manual
            }
            _ => return Err(Error::Validation("invalid q0rg playback mode")),
        };
        let first_frame = c.read_u16()?;
        let last_frame = match c.read_u8()? {
            0 => None,
            1 => Some(c.read_u16()?),
            _ => return Err(Error::Validation("invalid q0rg playback last-frame flag")),
        };
        let single_frame = c.read_u16()?;
        let placement_relative = if version >= Q1S_VERSION_Q0RG_CLOCK {
            match c.read_u8()? {
                0 => false,
                1 => true,
                _ => return Err(Error::Validation("invalid q0rg playback clock flag")),
            }
        } else {
            false
        };
        let speed_percent = if version >= Q1S_VERSION_Q0RG_SPEED {
            let value = c.read_u16()?;
            if !(1..=10_000).contains(&value) {
                return Err(Error::Validation("invalid q0rg playback speed"));
            }
            value
        } else {
            100
        };
        Q0rgPlayback {
            mode,
            speed_percent,
            placement_relative,
            first_frame,
            last_frame,
            single_frame,
        }
    } else {
        Q0rgPlayback::default()
    };
    let tint = if version >= Q1S_VERSION_TINT {
        match c.read_u8()? {
            0 => None,
            1 => Some(TintFx {
                color: Rgba {
                    r: c.read_u8()?,
                    g: c.read_u8()?,
                    b: c.read_u8()?,
                    a: 255,
                },
                amount: c.read_f32()?,
            }),
            _ => return Err(Error::Validation("invalid placement tint flag")),
        }
    } else {
        None
    };
    let three = if version >= Q1S_VERSION_THREE_D {
        crate::three::wire::read_space(c)?
    } else {
        None
    };
    let outline = if version >= Q1S_VERSION_OUTLINE_FX {
        match c.read_u8()? {
            0 => None,
            1 => {
                let width = c.read_f32()?;
                if !width.is_finite() || !(0.0..=64.0).contains(&width) {
                    return Err(Error::Validation("invalid instance outline width"));
                }
                Some(Outline2d {
                    width,
                    color: Rgba {
                        r: c.read_u8()?,
                        g: c.read_u8()?,
                        b: c.read_u8()?,
                        a: c.read_u8()?,
                    },
                })
            }
            _ => return Err(Error::Validation("invalid instance outline flag")),
        }
    } else {
        None
    };
    Ok(PlacementFx {
        opacity,
        tint,
        blend_mode,
        blur,
        glow,
        shadow,
        outline,
        audio_gain,
        audio_muted,
        q0rg_playback,
        three,
    })
}

fn write_q0rg(out: &mut Vec<u8>, q0rg: &Q0rg, version: u16) -> Result<(), Error> {
    out.extend_from_slice(&q0rg.q0rg_id.to_le_bytes());
    write_string_u16(out, &q0rg.name)?;
    out.extend_from_slice(&q0rg.frame_count.to_le_bytes());
    write_string_u16(out, &q0rg.script)?;

    let layer_count =
        u16::try_from(q0rg.layers.len()).map_err(|_| Error::Overflow("layer count exceeds u16"))?;
    out.extend_from_slice(&layer_count.to_le_bytes());

    let mut layers: Vec<&Layer> = q0rg.layers.iter().collect();
    if version < Q1S_VERSION_LAYER_FOLDERS {
        layers.sort_by_key(|layer| layer.layer_id);
    }
    for layer in layers {
        out.extend_from_slice(&layer.layer_id.to_le_bytes());
        write_string_u16(out, &layer.name)?;

        if version >= Q1S_VERSION_WIDE_PLACEMENT_COUNTS {
            let placement_count = u32::try_from(layer.placements.len())
                .map_err(|_| Error::Overflow("placement count exceeds u32"))?;
            out.extend_from_slice(&placement_count.to_le_bytes());
        } else {
            let placement_count = u16::try_from(layer.placements.len())
                .map_err(|_| Error::Overflow("placement count exceeds u16"))?;
            out.extend_from_slice(&placement_count.to_le_bytes());
        }

        let mut placements: Vec<&Placement> = layer.placements.iter().collect();
        placements.sort_by_key(|p| p.frame);
        for p in placements {
            if version >= Q1S_VERSION_RIGGING {
                out.extend_from_slice(&p.instance_id.to_le_bytes());
            }
            out.extend_from_slice(&p.frame.to_le_bytes());
            match p.target {
                Target::Asset(id) => {
                    out.push(TARGET_KIND_ASSET);
                    out.extend_from_slice(&id.to_le_bytes());
                }
                Target::Q0rg(id) => {
                    out.push(TARGET_KIND_Q0RG);
                    out.extend_from_slice(&id.to_le_bytes());
                }
            }
            out.extend_from_slice(&p.transform.tx.to_le_bytes());
            out.extend_from_slice(&p.transform.ty.to_le_bytes());
            out.extend_from_slice(&p.transform.sx.to_le_bytes());
            out.extend_from_slice(&p.transform.sy.to_le_bytes());
            out.extend_from_slice(&p.transform.rotation.to_le_bytes());
            if version >= Q1S_VERSION_SKEW {
                out.extend_from_slice(&p.transform.skew_x.to_le_bytes());
                out.extend_from_slice(&p.transform.skew_y.to_le_bytes());
            }
            match p.tween {
                Tween::None => out.push(TWEEN_KIND_NONE),
                Tween::Linear { to_frame } => {
                    out.push(TWEEN_KIND_LINEAR);
                    out.extend_from_slice(&to_frame.to_le_bytes());
                }
                Tween::Eased { to_frame, easing } => {
                    out.push(TWEEN_KIND_EASED);
                    out.extend_from_slice(&to_frame.to_le_bytes());
                    write_easing(out, easing);
                }
                Tween::Shape { to_frame, easing } => {
                    out.push(TWEEN_KIND_SHAPE);
                    out.extend_from_slice(&to_frame.to_le_bytes());
                    write_easing(out, easing);
                }
            }
            if version >= Q1S_VERSION_PLACEMENT_FX {
                write_placement_fx(out, p.fx, version);
            }
            if version >= Q1S_VERSION_TRANSFORM_PIVOTS {
                out.push(u8::from(p.pivot.is_some()));
                if let Some(pivot) = p.pivot {
                    out.extend_from_slice(&pivot.x.to_le_bytes());
                    out.extend_from_slice(&pivot.y.to_le_bytes());
                }
            }
        }

        if version >= Q1S_VERSION_KEYFRAMES {
            let explicit_keyframe_count = u16::try_from(layer.explicit_keyframes.len())
                .map_err(|_| Error::Overflow("explicit keyframe count exceeds u16"))?;
            out.extend_from_slice(&explicit_keyframe_count.to_le_bytes());
            let mut explicit_keyframes = layer.explicit_keyframes.clone();
            explicit_keyframes.sort_unstable();
            for frame in explicit_keyframes {
                out.extend_from_slice(&frame.to_le_bytes());
            }
        }
        if version >= Q1S_VERSION_LAYER_FRAME_COUNTS {
            out.extend_from_slice(
                &layer
                    .timeline_frame_count
                    .unwrap_or(q0rg.frame_count)
                    .to_le_bytes(),
            );
        }
    }
    Ok(())
}

pub fn parse(bytes: &[u8]) -> Result<ProjectV2, Error> {
    let mut c = Cursor::new(bytes);

    let magic = c.read_exact(4)?;
    let mut magic_arr = [0_u8; 4];
    magic_arr.copy_from_slice(magic);
    if magic_arr != Q1S_V2_MAGIC {
        return Err(Error::InvalidMagic(magic_arr));
    }

    let version = c.read_u16()?;
    if version == Q1S_CONTAINER_PACKED {
        let body_version = c.read_u16()?;
        if !is_known_version(body_version) {
            return Err(Error::UnsupportedVersion(body_version));
        }
        let len = c.read_u32()? as usize;
        let offset = bytes.len() - c.remaining();
        let packed = c.read_exact(c.remaining())?;
        let body = inflate_body(packed, len, offset)?;
        return parse_body_bytes(&body, body_version);
    }
    if !is_known_version(version) {
        return Err(Error::UnsupportedVersion(version));
    }
    parse_body(c, version)
}

/// Whether this reader understands q1s body `version`.
pub(crate) fn is_known_version(version: u16) -> bool {
    !(version != Q1S_VERSION_LEGACY
        && version != Q1S_VERSION_SKEW
        && version != Q1S_VERSION_KEYFRAMES
        && version != Q1S_VERSION_ASSET_NAMES
        && version != Q1S_VERSION_LAYER_FOLDERS
        && version != Q1S_VERSION_Q0V_ASSETS
        && version != Q1S_VERSION_EASING
        && version != Q1S_VERSION_APPEARANCE_MASKS
        && version != Q1S_VERSION_APPEARANCE_FRAGMENTS
        && version != Q1S_VERSION_APPEARANCE_AFFINE
        && version != Q1S_VERSION_LAYER_STATE
        && version != Q1S_VERSION_NESTED_LAYER_FOLDERS
        && version != Q1S_VERSION_PLACEMENT_FX
        && version != Q1S_VERSION_RIGGING
        && version != Q1S_VERSION_RIG_PRO
        && version != Q1S_VERSION_RIG_DEFORMERS
        && version != Q1S_VERSION_RIG_POSE_VARIANTS
        && version != Q1S_VERSION_AUDIO_CLIP_FX
        && version != Q1S_VERSION_AUDIO_TIMELINE_CLIPS
        && version != Q1S_VERSION_PROJECT_RUNTIME
        && version != Q1S_VERSION_FRAME_LABELS
        && version != Q1S_VERSION_CAMERA_TRACK
        && version != Q1S_VERSION_STAGE_BACKGROUND
        && version != Q1S_VERSION_Q0RG_PLAYBACK
        && version != Q1S_VERSION_FILL_GRADIENTS
        && version != Q1S_VERSION_ANISOTROPIC_FX
        && version != Q1S_VERSION_MANUAL_Q0RG_PLAYBACK
        && version != Q1S_VERSION_SCENES
        && version != Q1S_VERSION_LIBRARY_FOLDERS
        && version != Q1S_VERSION_TIMELINE_MASKS
        && version != Q1S_VERSION_LAYER_FRAME_COUNTS
        && version != Q1S_VERSION_RIG_POSE_KEYS
        && version != Q1S_VERSION_TINT
        && version != Q1S_VERSION_AUDIO_EDITING
        && version != Q1S_VERSION_Q0RG_CLOCK
        && version != Q1S_VERSION_Q0RG_SPEED
        && version != Q1S_VERSION_SHARED_MEDIA
        && version != Q1S_VERSION_SHAPE_TWEENS
        && version != Q1S_VERSION_PHYSICS
        && version != Q1S_VERSION_PARTICLES
        && version != Q1S_VERSION_TRANSFORM_PIVOTS
        && version != Q1S_VERSION_SHADOW_QUALITY
        && version != Q1S_VERSION_THREE_D
        && version != Q1S_VERSION_LAYER_PARENTS
        && version != Q1S_VERSION_MASK_PREVIEW
        && version != Q1S_VERSION_SCENE_CAMERAS
        && version != Q1S_VERSION_CAMERA_LENGTHS
        && version != Q1S_VERSION_RASTER
        && version != Q1S_VERSION_LAYER_FX
        && version != Q1S_VERSION_OUTLINE_FX
        && version != Q1S_VERSION_WIDE_PLACEMENT_COUNTS)
}

/// Parse a project body after a six-byte wrapper header without copying the
/// full input. Vector q0s revisions reuse q1s body layouts but have their own
/// public version numbers, so the caller supplies the matching q1s body version.
pub(crate) fn parse_body_after_header(bytes: &[u8], body_version: u16) -> Result<ProjectV2, Error> {
    let mut c = Cursor::new(bytes);
    c.read_exact(6)?;
    parse_body(c, body_version)
}

/// Parse a project body that starts at its flags, as a packed .q0s holds it
/// once inflated.
pub(crate) fn parse_body_bytes(body: &[u8], version: u16) -> Result<ProjectV2, Error> {
    parse_body(Cursor::new(body), version)
}

fn parse_body(mut c: Cursor<'_>, version: u16) -> Result<ProjectV2, Error> {
    let flags = c.read_u16()?;
    if flags & !BODY_FLAG_PACKED_PATHS != 0 {
        return Err(Error::UnsupportedFlags(flags));
    }
    let packed = flags & BODY_FLAG_PACKED_PATHS != 0;
    let asset_count = c.read_u16()?;
    let q0rg_count = c.read_u16()?;

    let name = c.read_string_u16()?;
    let fps = c.read_u16()?;
    let stage_width = c.read_u16()?;
    let stage_height = c.read_u16()?;
    let entry_q0rg_id = c.read_u16()?;
    let background_color = if version >= Q1S_VERSION_STAGE_BACKGROUND {
        Rgba {
            r: c.read_u8()?,
            g: c.read_u8()?,
            b: c.read_u8()?,
            a: c.read_u8()?,
        }
    } else {
        Rgba {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        }
    };

    let mut assets = Vec::with_capacity(usize::from(asset_count));
    let mut asset_names = HashMap::new();
    let mut media_payloads = MediaPayloads::default();
    for _ in 0..asset_count {
        let (asset, asset_name) =
            parse_asset(&mut c, version, packed, &assets, &mut media_payloads)?;
        if let Some(name) = asset_name {
            asset_names.insert(asset.id(), name);
        }
        assets.push(asset);
    }

    let mut q0rgs = Vec::with_capacity(usize::from(q0rg_count));
    for _ in 0..q0rg_count {
        q0rgs.push(parse_q0rg(&mut c, version)?);
    }

    let mut layer_metadata = HashMap::new();
    if version >= Q1S_VERSION_LAYER_FOLDERS {
        let count = c.read_u16()?;
        layer_metadata.reserve(usize::from(count));
        for _ in 0..count {
            let key = LayerKey::new(c.read_u16()?, c.read_u16()?);
            let kind = match c.read_u8()? {
                LAYER_KIND_NORMAL => LayerKind::Normal,
                LAYER_KIND_FOLDER => LayerKind::Folder,
                LAYER_KIND_MASK if version >= Q1S_VERSION_TIMELINE_MASKS => LayerKind::Mask,
                _ => return Err(Error::Validation("invalid layer metadata kind")),
            };
            let parent_folder_id = match c.read_u8()? {
                0 => None,
                1 => Some(c.read_u16()?),
                _ => return Err(Error::Validation("invalid layer parent flag")),
            };
            let collapsed = match c.read_u8()? {
                0 => false,
                1 => true,
                _ => return Err(Error::Validation("invalid layer collapsed flag")),
            };
            let (hidden, locked) = if version >= Q1S_VERSION_LAYER_STATE {
                let hidden = match c.read_u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(Error::Validation("invalid layer hidden flag")),
                };
                let locked = match c.read_u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(Error::Validation("invalid layer locked flag")),
                };
                (hidden, locked)
            } else {
                (false, false)
            };
            let mask_layer_id = if version >= Q1S_VERSION_TIMELINE_MASKS {
                match c.read_u8()? {
                    0 => None,
                    1 => Some(c.read_u16()?),
                    _ => return Err(Error::Validation("invalid layer mask flag")),
                }
            } else {
                None
            };
            let mask_preview = version >= Q1S_VERSION_MASK_PREVIEW
                && match c.read_u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(Error::Validation("invalid layer mask preview flag")),
                };
            let raster = version >= Q1S_VERSION_RASTER
                && match c.read_u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(Error::Validation("invalid layer graphics type")),
                };
            let fx = if version >= Q1S_VERSION_LAYER_FX {
                let filters = read_placement_fx(&mut c, version)?;
                let outline = match c.read_u8()? {
                    0 => None,
                    1 => {
                        let width = c.read_f32()?;
                        if !width.is_finite() || !(0.0..=64.0).contains(&width) {
                            return Err(Error::Validation("invalid layer outline width"));
                        }
                        let color = Rgba {
                            r: c.read_u8()?,
                            g: c.read_u8()?,
                            b: c.read_u8()?,
                            a: c.read_u8()?,
                        };
                        Some(Outline2d { width, color })
                    }
                    _ => return Err(Error::Validation("invalid layer outline flag")),
                };
                LayerFx { filters, outline }
            } else {
                LayerFx::default()
            };
            if layer_metadata
                .insert(
                    key,
                    LayerMetadata {
                        kind,
                        parent_folder_id,
                        mask_layer_id,
                        collapsed,
                        hidden,
                        locked,
                        mask_preview,
                        raster,
                        fx,
                    },
                )
                .is_some()
            {
                return Err(Error::Validation("duplicate layer metadata entry"));
            }
        }
    }

    let mut asset_appearances = HashMap::new();
    if version >= Q1S_VERSION_APPEARANCE_MASKS {
        let count = c.read_u16()?;
        asset_appearances.reserve(usize::from(count));
        for _ in 0..count {
            let asset_id = c.read_u16()?;
            let material = match c.read_u8()? {
                VECTOR_MATERIAL_SOLID => VectorMaterial::Solid,
                VECTOR_MATERIAL_SOFT_HALO => VectorMaterial::SoftHalo {
                    radius: c.read_f32()?,
                    opacity: c.read_f32()?,
                },
                _ => return Err(Error::Validation("invalid vector material kind")),
            };
            let path_count = c.read_u16()?;
            let mut erase_mask = Vec::with_capacity(usize::from(path_count));
            for _ in 0..path_count {
                erase_mask.push(read_mask_path(&mut c)?);
            }
            let (material_source, clip_mask) = if version >= Q1S_VERSION_APPEARANCE_FRAGMENTS {
                let source_count = c.read_u16()?;
                let mut source = Vec::with_capacity(usize::from(source_count));
                for _ in 0..source_count {
                    source.push(read_mask_path(&mut c)?);
                }
                let clip_count = c.read_u16()?;
                let mut clip = Vec::with_capacity(usize::from(clip_count));
                for _ in 0..clip_count {
                    clip.push(read_mask_path(&mut c)?);
                }
                (source, clip)
            } else {
                (Vec::new(), Vec::new())
            };
            let field_transform = if version >= Q1S_VERSION_APPEARANCE_AFFINE {
                Affine {
                    a11: c.read_f32()?,
                    a12: c.read_f32()?,
                    a21: c.read_f32()?,
                    a22: c.read_f32()?,
                    tx: c.read_f32()?,
                    ty: c.read_f32()?,
                }
            } else {
                Affine::IDENTITY
            };
            let fill_gradient = if version >= Q1S_VERSION_FILL_GRADIENTS {
                match c.read_u8()? {
                    0 => None,
                    kind @ (1 | 2) => {
                        let stop_count = c.read_u16()?;
                        let mut stops = Vec::with_capacity(usize::from(stop_count));
                        for _ in 0..stop_count {
                            stops.push(GradientStop {
                                position: c.read_f32()?,
                                color: Rgba {
                                    r: c.read_u8()?,
                                    g: c.read_u8()?,
                                    b: c.read_u8()?,
                                    a: c.read_u8()?,
                                },
                            });
                        }
                        Some(GradientFill {
                            kind: if kind == 1 {
                                GradientKind::Linear
                            } else {
                                GradientKind::Radial
                            },
                            stops,
                            transform: Affine {
                                a11: c.read_f32()?,
                                a12: c.read_f32()?,
                                a21: c.read_f32()?,
                                a22: c.read_f32()?,
                                tx: c.read_f32()?,
                                ty: c.read_f32()?,
                            },
                        })
                    }
                    _ => return Err(Error::Validation("invalid fill gradient kind")),
                }
            } else {
                None
            };
            if asset_appearances
                .insert(
                    asset_id,
                    VectorAppearance {
                        material,
                        erase_mask,
                        material_source,
                        clip_mask,
                        field_transform,
                        fill_gradient,
                    },
                )
                .is_some()
            {
                return Err(Error::Validation("duplicate vector appearance entry"));
            }
        }
    }

    let mut audio_clips = Vec::new();
    if version >= Q1S_VERSION_AUDIO_TIMELINE_CLIPS {
        let count = c.read_u16()?;
        audio_clips.reserve(usize::from(count));
        for _ in 0..count {
            let q0rg_id = c.read_u16()?;
            let layer_id = c.read_u16()?;
            let start_frame = c.read_u16()?;
            let asset_id = c.read_u16()?;
            let gain = c.read_f32()?;
            let muted = match c.read_u8()? {
                0 => false,
                1 => true,
                _ => return Err(Error::Validation("invalid audio clip mute flag")),
            };
            let source_offset_samples = if version >= Q1S_VERSION_AUDIO_EDITING {
                u64::from_le_bytes(c.read_exact(8)?.try_into().expect("eight offset bytes"))
            } else {
                0
            };
            let duration_frames = if version >= Q1S_VERSION_AUDIO_EDITING {
                match c.read_u16()? {
                    0 => None,
                    frames => Some(frames),
                }
            } else {
                None
            };
            let pan = if version >= Q1S_VERSION_AUDIO_EDITING {
                c.read_f32()?
            } else {
                0.0
            };
            let fade_in_ms = if version >= Q1S_VERSION_AUDIO_EDITING {
                c.read_u32()?
            } else {
                0
            };
            let fade_out_ms = if version >= Q1S_VERSION_AUDIO_EDITING {
                c.read_u32()?
            } else {
                0
            };
            audio_clips.push(AudioClip {
                source_offset_samples,
                duration_frames,
                pan,
                fade_in_ms,
                fade_out_ms,
                q0rg_id,
                layer_id,
                start_frame,
                asset_id,
                gain,
                muted,
            });
        }
    }

    let mut runtime = ProjectRuntimeData::default();
    if version >= Q1S_VERSION_PROJECT_RUNTIME {
        let node_count = c.read_u16()?;
        runtime.project_graph.nodes.reserve(usize::from(node_count));
        for _ in 0..node_count {
            let node_id = c.read_u16()?;
            let parent_node_id = match c.read_u8()? {
                0 => None,
                1 => Some(c.read_u16()?),
                _ => return Err(Error::Validation("invalid project dependency parent flag")),
            };
            let alias = c.read_string_u16()?;
            let kind = match c.read_u8()? {
                0 => ProjectDependencyKind::Movie,
                1 => ProjectDependencyKind::Q0lang,
                _ => return Err(Error::Validation("invalid project dependency kind")),
            };
            let source = match c.read_u8()? {
                0 => ProjectDependencySource::External(c.read_string_u16()?),
                1 => {
                    let len = usize::try_from(c.read_u32()?)
                        .map_err(|_| Error::Validation("embedded dependency length is invalid"))?;
                    ProjectDependencySource::Embedded(c.read_exact(len)?.to_vec())
                }
                _ => return Err(Error::Validation("invalid project dependency source kind")),
            };
            runtime.project_graph.nodes.push(ProjectDependencyNode {
                node_id,
                parent_node_id,
                alias,
                kind,
                source,
            });
        }

        let script_count = c.read_u16()?;
        runtime.frame_scripts.reserve(usize::from(script_count));
        for _ in 0..script_count {
            runtime.frame_scripts.push(FrameScript {
                q0rg_id: c.read_u16()?,
                layer_id: c.read_u16()?,
                frame: c.read_u16()?,
                source: c.read_string_u16()?,
            });
        }

        let name_count = c.read_u16()?;
        runtime.instance_names.reserve(usize::from(name_count));
        for _ in 0..name_count {
            let key = InstanceKey::new(c.read_u16()?, c.read_u32()?);
            let name = c.read_string_u16()?;
            if runtime.instance_names.insert(key, name).is_some() {
                return Err(Error::Validation("duplicate runtime instance name entry"));
            }
        }
    }

    if version >= Q1S_VERSION_FRAME_LABELS {
        let count = c.read_u16()?;
        runtime.frame_labels.reserve(usize::from(count));
        for _ in 0..count {
            let key = FrameLabelKey::new(c.read_u16()?, c.read_u16()?);
            let label = c.read_string_u16()?;
            if runtime.frame_labels.insert(key, label).is_some() {
                return Err(Error::Validation("duplicate frame label entry"));
            }
        }
    }
    if version >= Q1S_VERSION_CAMERA_TRACK {
        runtime.camera = read_camera_track(&mut c)?;
    }
    if version >= Q1S_VERSION_SCENES {
        let count = c.read_u16()?;
        if count == 0 {
            return Err(Error::Validation("at least one project scene is required"));
        }
        runtime.scenes.reserve(usize::from(count));
        for _ in 0..count {
            runtime.scenes.push(ProjectScene {
                scene_id: c.read_u16()?,
                q0rg_id: c.read_u16()?,
                name: c.read_string_u16()?,
            });
        }
    }
    if version >= Q1S_VERSION_LIBRARY_FOLDERS {
        let count = c.read_u16()?;
        runtime.library_folders.reserve(usize::from(count));
        for _ in 0..count {
            runtime.library_folders.push(c.read_string_u16()?);
        }
        let count = c.read_u16()?;
        runtime.library_item_folders.reserve(usize::from(count));
        for _ in 0..count {
            let kind = c.read_u8()?;
            let id = c.read_u16()?;
            let item = match kind {
                0 => LibraryItemReference::Q0rg(id),
                1 => LibraryItemReference::Asset(id),
                _ => return Err(Error::Validation("invalid library item reference kind")),
            };
            let path = c.read_string_u16()?;
            if runtime.library_item_folders.insert(item, path).is_some() {
                return Err(Error::Validation("duplicate library item folder entry"));
            }
        }
    }
    if version >= Q1S_VERSION_PHYSICS {
        runtime.physics = crate::physics::read(&mut c, version >= Q1S_VERSION_PARTICLES)?;
    }
    if version >= Q1S_VERSION_PARTICLES {
        runtime.particles = crate::particles::read(&mut c)?;
        // The first particle builds wrote no lighting block.
        if c.remaining() > 0 {
            runtime.lighting = crate::lighting::read(&mut c)?;
        }
    }
    if version >= Q1S_VERSION_THREE_D {
        runtime.scene3d = crate::three::wire::read_scene(&mut c)?;
    }
    if version >= Q1S_VERSION_LAYER_PARENTS {
        runtime.layer_parents = crate::parenting::read(&mut c)?;
    }
    if version >= Q1S_VERSION_SCENE_CAMERAS {
        let count = c.read_u16()?;
        for _ in 0..count {
            let q0rg_id = c.read_u16()?;
            let track = read_camera_track(&mut c)?;
            if runtime.scene_cameras.insert(q0rg_id, track).is_some() {
                return Err(Error::Validation("duplicate scene camera"));
            }
        }
    }
    if version >= Q1S_VERSION_CAMERA_LENGTHS {
        read_camera_lengths(&mut c, &mut runtime)?;
    }
    c.finish()?;

    let mut project = ProjectV2 {
        meta: ProjectMeta {
            name,
            fps,
            stage_width,
            stage_height,
            background_color,
            entry_q0rg_id,
        },
        assets,
        asset_names,
        asset_appearances,
        layer_metadata,
        audio_clips,
        runtime,
        q0rgs,
    };
    if version < Q1S_VERSION_NESTED_LAYER_FOLDERS
        && project.layer_metadata.values().any(|metadata| {
            metadata.kind == LayerKind::Folder && metadata.parent_folder_id.is_some()
        })
    {
        return Err(Error::Validation(
            "legacy q1s file cannot contain nested layer folders",
        ));
    }
    if version < Q1S_VERSION_Q0RG_CLOCK {
        let lengths: HashMap<_, _> = project
            .q0rgs
            .iter()
            .map(|q| (q.q0rg_id, q.frame_count))
            .collect();
        for placement in project
            .q0rgs
            .iter_mut()
            .flat_map(|q| &mut q.layers)
            .flat_map(|layer| &mut layer.placements)
        {
            let Target::Q0rg(id) = placement.target else {
                continue;
            };
            let Some(&frames) = lengths.get(&id) else {
                continue;
            };
            let playback = &mut placement.fx.q0rg_playback;
            if matches!(
                playback.mode,
                Q0rgPlaybackMode::Loop | Q0rgPlaybackMode::LoopReversed
            ) && ((playback.first_frame == 0
                && playback.last_frame == Some(frames.saturating_sub(1)))
                || (playback.first_frame != 0 && playback.last_frame.is_none()))
            {
                playback.set_range(
                    playback.first_frame,
                    playback.last_frame.unwrap_or(frames.saturating_sub(1)),
                    frames,
                );
            }
        }
    }
    validate(&project)?;
    if version < Q1S_VERSION_TRANSFORM_PIVOTS {
        crate::motion_tween::recover_legacy_pivots(&mut project);
    }
    Ok(project)
}

fn parse_asset(
    c: &mut Cursor,
    version: u16,
    packed: bool,
    earlier: &[Asset],
    media: &mut MediaPayloads,
) -> Result<(Asset, Option<String>), Error> {
    let asset_id = c.read_u16()?;
    let kind = c.read_u8()?;
    let asset_name = if version >= Q1S_VERSION_ASSET_NAMES {
        let name = c.read_string_u16()?;
        (!name.is_empty()).then_some(name)
    } else {
        None
    };
    let asset = match kind {
        ASSET_KIND_BITMAP => {
            let width = c.read_u16()?;
            let height = c.read_u16()?;
            let len = usize::try_from(c.read_u32()?)
                .map_err(|_| Error::Validation("asset payload length does not fit usize"))?;
            let rgba = c.read_exact(len)?.to_vec();
            Asset::Bitmap(BitmapAsset {
                asset_id,
                width,
                height,
                rgba: rgba.into(),
            })
        }
        ASSET_KIND_VECTOR => {
            let fill = match c.read_u8()? {
                0 => None,
                1 => {
                    let bytes = c.read_exact(4)?;
                    Some(Rgba {
                        r: bytes[0],
                        g: bytes[1],
                        b: bytes[2],
                        a: bytes[3],
                    })
                }
                _ => return Err(Error::Validation("invalid has_fill flag")),
            };
            let stroke = match c.read_u8()? {
                0 => None,
                // Legacy (pre-cap) stroke — implicit round cap.
                1 => {
                    let bytes = c.read_exact(4)?;
                    let color = Rgba {
                        r: bytes[0],
                        g: bytes[1],
                        b: bytes[2],
                        a: bytes[3],
                    };
                    let width = c.read_f32()?;
                    Some(Stroke {
                        color,
                        width,
                        cap: crate::geom::CapShape::Round,
                        join: crate::geom::JoinShape::Bevel,
                    })
                }
                // Modern: explicit cap byte after width, and from v41 a
                // join byte after it.
                flag @ (2 | 3) => {
                    let bytes = c.read_exact(4)?;
                    let color = Rgba {
                        r: bytes[0],
                        g: bytes[1],
                        b: bytes[2],
                        a: bytes[3],
                    };
                    let width = c.read_f32()?;
                    let cap = match c.read_u8()? {
                        0 => crate::geom::CapShape::Round,
                        1 => crate::geom::CapShape::Butt,
                        2 if flag == 3 => crate::geom::CapShape::Square,
                        _ => return Err(Error::Validation("invalid stroke cap byte")),
                    };
                    let join = if flag == 3 {
                        match c.read_u8()? {
                            0 => crate::geom::JoinShape::Bevel,
                            1 => crate::geom::JoinShape::Miter,
                            2 => crate::geom::JoinShape::Round,
                            _ => return Err(Error::Validation("invalid stroke join byte")),
                        }
                    } else {
                        crate::geom::JoinShape::Bevel
                    };
                    Some(Stroke {
                        color,
                        width,
                        cap,
                        join,
                    })
                }
                _ => return Err(Error::Validation("invalid has_stroke flag")),
            };

            let repeated = packed && {
                match c.read_u8()? {
                    PACKED_PATHS_HERE => false,
                    PACKED_PATHS_REPEATED => true,
                    _ => return Err(Error::Validation("invalid packed paths kind")),
                }
            };
            let path_count = if repeated { 0 } else { c.read_u16()? };
            let mut paths = Vec::with_capacity(usize::from(path_count));
            if repeated {
                let id = c.read_u16()?;
                paths = earlier
                    .iter()
                    .find_map(|asset| match asset {
                        Asset::Vector(vector) if vector.asset_id == id => {
                            Some(vector.paths.clone())
                        }
                        _ => None,
                    })
                    .ok_or(Error::Validation("packed paths repeat a missing drawing"))?;
            }
            let (mut previous, mut control) = ((0, 0), None);
            for _ in 0..path_count {
                if packed {
                    paths.push(read_packed_path(c, &mut previous, &mut control)?);
                    continue;
                }
                let closed = match c.read_u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(Error::Validation("invalid path closed flag")),
                };
                let anchor_count = c.read_u16()?;
                let mut anchors = Vec::with_capacity(usize::from(anchor_count));
                for _ in 0..anchor_count {
                    let point = Vec2::new(c.read_f32()?, c.read_f32()?);
                    let in_handle = read_optional_vec2(c)?;
                    let out_handle = read_optional_vec2(c)?;
                    anchors.push(Anchor {
                        point,
                        in_handle,
                        out_handle,
                    });
                }
                paths.push(Path { anchors, closed });
            }
            Asset::Vector(VectorAsset {
                asset_id,
                paths,
                fill,
                stroke,
            })
        }
        ASSET_KIND_Q0V if version >= Q1S_VERSION_Q0V_ASSETS => {
            let len = usize::try_from(c.read_u32()?)
                .map_err(|_| Error::Validation("q0v payload length does not fit usize"))?;
            Asset::Q0v(Q0vAsset {
                asset_id,
                bytes: media.read_payload(c.read_exact(len)?)?,
            })
        }
        ASSET_KIND_Q0V_REFERENCE if version >= Q1S_VERSION_SHARED_MEDIA => {
            let original = c.read_u16()?;
            let bytes = media
                .by_id
                .get(&original)
                .cloned()
                .ok_or(Error::Validation(
                    "shared media reference must name an earlier media asset",
                ))?;
            Asset::Q0v(Q0vAsset { asset_id, bytes })
        }
        ASSET_KIND_RIG if version >= Q1S_VERSION_RIGGING => {
            Asset::Rig(read_rig_asset(c, asset_id, version)?)
        }
        ASSET_KIND_MODEL if version >= Q1S_VERSION_THREE_D => {
            Asset::Model(crate::three::ModelAsset {
                asset_id,
                data: Arc::new(crate::three::wire::read_model(c)?),
            })
        }
        ASSET_KIND_RASTER if version >= Q1S_VERSION_RASTER => {
            Asset::Raster(crate::pixels::read_raster(c, asset_id, &mut media.tiles)?)
        }
        other => return Err(Error::InvalidAssetKind(other)),
    };
    if let Asset::Q0v(video) = &asset {
        if media
            .by_id
            .insert(asset_id, Arc::clone(&video.bytes))
            .is_some()
        {
            return Err(Error::Validation("duplicate media asset id"));
        }
    }
    Ok((asset, asset_name))
}

fn read_rig_asset(c: &mut Cursor<'_>, asset_id: u16, version: u16) -> Result<RigAsset, Error> {
    let owner_q0rg_id = c.read_u16()?;
    let node_count = c.read_u16()?;
    let control_count = c.read_u16()?;
    let constraint_count = c.read_u16()?;
    let channel_count = c.read_u16()?;
    let driver_count = c.read_u16()?;
    let pose_count = c.read_u16()?;
    let deformer_count = if version >= Q1S_VERSION_RIG_DEFORMERS {
        c.read_u16()?
    } else {
        0
    };
    let (pose_driver_count, mirror_pair_count, variant_count) =
        if version >= Q1S_VERSION_RIG_POSE_VARIANTS {
            (c.read_u16()?, c.read_u16()?, c.read_u16()?)
        } else {
            (0, 0, 0)
        };

    let mut nodes = Vec::with_capacity(usize::from(node_count));
    for _ in 0..node_count {
        let node_id = c.read_u16()?;
        let name = c.read_string_u16()?;
        let parent = read_optional_u16(c)?;
        let rest = read_transform2d(c)?;
        let length = c.read_f32()?;
        let binding = match c.read_u8()? {
            0 => None,
            1 => Some(RigBinding {
                instance_id: c.read_u32()?,
                bind_offset: read_affine(c)?,
            }),
            _ => return Err(Error::Validation("invalid rig binding flag")),
        };
        nodes.push(RigNode {
            node_id,
            name,
            parent,
            rest,
            length,
            binding,
        });
    }

    let mut controls = Vec::with_capacity(usize::from(control_count));
    for _ in 0..control_count {
        let control_id = c.read_u16()?;
        let name = c.read_string_u16()?;
        let kind = match c.read_u8()? {
            0 => RigControlKind::Position2D,
            1 => RigControlKind::Rotation,
            2 => RigControlKind::Slider,
            3 => RigControlKind::Toggle,
            _ => return Err(Error::Validation("invalid rig control kind")),
        };
        let target_node = read_optional_u16(c)?;
        let rest_x = c.read_f32()?;
        let rest_y = c.read_f32()?;
        let rest_value = c.read_f32()?;
        let min_value = c.read_f32()?;
        let max_value = c.read_f32()?;
        let public_in_simple = read_bool(c, "invalid rig control public flag")?;
        controls.push(RigControl {
            control_id,
            name,
            kind,
            target_node,
            rest_x,
            rest_y,
            rest_value,
            min_value,
            max_value,
            public_in_simple,
        });
    }

    let mut constraints = Vec::with_capacity(usize::from(constraint_count));
    for _ in 0..constraint_count {
        let kind = c.read_u8()?;
        let constraint_id = c.read_u16()?;
        constraints.push(match kind {
            0 => RigConstraint::RotationLimit {
                constraint_id,
                node_id: c.read_u16()?,
                min_radians: c.read_f32()?,
                max_radians: c.read_f32()?,
            },
            1 => RigConstraint::TwoBoneIk {
                constraint_id,
                root_node: c.read_u16()?,
                mid_node: c.read_u16()?,
                tip_node: c.read_u16()?,
                target_control: c.read_u16()?,
                pole_control: read_optional_u16(c)?,
                weight: c.read_f32()?,
                allow_stretch: read_bool(c, "invalid rig ik stretch flag")?,
                max_stretch: c.read_f32()?,
            },
            2 => RigConstraint::PositionLimit {
                constraint_id,
                node_id: c.read_u16()?,
                min_x: c.read_f32()?,
                max_x: c.read_f32()?,
                min_y: c.read_f32()?,
                max_y: c.read_f32()?,
            },
            3 => RigConstraint::Aim {
                constraint_id,
                node_id: c.read_u16()?,
                target_control: c.read_u16()?,
                angle_offset: c.read_f32()?,
                weight: c.read_f32()?,
            },
            4 => RigConstraint::Transform {
                constraint_id,
                node_id: c.read_u16()?,
                target_node: c.read_u16()?,
                position_weight: c.read_f32()?,
                rotation_weight: c.read_f32()?,
            },
            5 => RigConstraint::Distance {
                constraint_id,
                node_id: c.read_u16()?,
                target_control: c.read_u16()?,
                min_distance: c.read_f32()?,
                max_distance: c.read_f32()?,
                weight: c.read_f32()?,
            },
            _ => return Err(Error::Validation("invalid rig constraint kind")),
        });
    }

    let mut channels = Vec::with_capacity(usize::from(channel_count));
    for _ in 0..channel_count {
        let property = read_rig_property_ref(c)?;
        let key_count = c.read_u16()?;
        let mut keys = Vec::with_capacity(usize::from(key_count));
        for _ in 0..key_count {
            keys.push(RigKey {
                frame: c.read_u16()?,
                value: c.read_f32()?,
                easing: read_easing(c)?,
            });
        }
        channels.push(RigChannel { property, keys });
    }

    let mut drivers = Vec::with_capacity(usize::from(driver_count));
    for _ in 0..driver_count {
        drivers.push(RigDriver {
            driver_id: c.read_u16()?,
            source_control: c.read_u16()?,
            source_min: c.read_f32()?,
            source_max: c.read_f32()?,
            target: read_rig_property_ref(c)?,
            target_min: c.read_f32()?,
            target_max: c.read_f32()?,
        });
    }
    let mut poses = Vec::with_capacity(usize::from(pose_count));
    for _ in 0..pose_count {
        let pose_id = c.read_u16()?;
        let name = c.read_string_u16()?;
        let value_count = c.read_u16()?;
        let mut values = Vec::with_capacity(usize::from(value_count));
        for _ in 0..value_count {
            values.push(RigPoseValue {
                property: read_rig_property_ref(c)?,
                value: c.read_f32()?,
            });
        }
        poses.push(RigPosePreset {
            pose_id,
            name,
            values,
        });
    }

    let mut deformers = Vec::with_capacity(usize::from(deformer_count));
    for _ in 0..deformer_count {
        let kind = c.read_u8()?;
        let deformer_id = c.read_u16()?;
        let instance_id = c.read_u32()?;
        let target_asset_id = c.read_u16()?;
        let bind_transform = read_affine(c)?;
        deformers.push(match kind {
            0 => {
                let bone_count = c.read_u16()?;
                let mut bones = Vec::with_capacity(usize::from(bone_count));
                for _ in 0..bone_count {
                    bones.push(RigSkinBoneBind {
                        node_id: c.read_u16()?,
                        inverse_rest_world: read_affine(c)?,
                    });
                }
                let anchor_count = c.read_u16()?;
                let mut anchors = Vec::with_capacity(usize::from(anchor_count));
                for _ in 0..anchor_count {
                    let path_index = c.read_u16()?;
                    let anchor_index = c.read_u16()?;
                    let weight_count = c.read_u8()?;
                    let mut weights = Vec::with_capacity(usize::from(weight_count));
                    for _ in 0..weight_count {
                        weights.push(RigSkinWeight {
                            node_id: c.read_u16()?,
                            weight: c.read_f32()?,
                        });
                    }
                    anchors.push(RigSkinAnchorWeights {
                        path_index,
                        anchor_index,
                        weights,
                    });
                }
                RigDeformer::Skin {
                    deformer_id,
                    instance_id,
                    asset_id: target_asset_id,
                    bind_transform,
                    bones,
                    anchors,
                }
            }
            1 => RigDeformer::Bend {
                deformer_id,
                instance_id,
                asset_id: target_asset_id,
                bind_transform,
                axis_start: Vec2::new(c.read_f32()?, c.read_f32()?),
                axis_end: Vec2::new(c.read_f32()?, c.read_f32()?),
                start_control: c.read_u16()?,
                middle_control: c.read_u16()?,
                end_control: c.read_u16()?,
            },
            2 => RigDeformer::Cage {
                deformer_id,
                instance_id,
                asset_id: target_asset_id,
                bind_transform,
                rest_min: Vec2::new(c.read_f32()?, c.read_f32()?),
                rest_max: Vec2::new(c.read_f32()?, c.read_f32()?),
                controls: [c.read_u16()?, c.read_u16()?, c.read_u16()?, c.read_u16()?],
            },
            _ => return Err(Error::Validation("invalid rig deformer kind")),
        });
    }

    let mut pose_drivers = Vec::with_capacity(usize::from(pose_driver_count));
    for _ in 0..pose_driver_count {
        pose_drivers.push(RigPoseDriver {
            driver_id: c.read_u16()?,
            source_control: c.read_u16()?,
            pose_id: c.read_u16()?,
            source_min: c.read_f32()?,
            source_max: c.read_f32()?,
            weight_min: c.read_f32()?,
            weight_max: c.read_f32()?,
            mode: match c.read_u8()? {
                0 => RigPoseBlendMode::Override,
                1 => RigPoseBlendMode::Additive,
                _ => return Err(Error::Validation("invalid rig pose blend mode")),
            },
        });
    }
    let mut mirror_pairs = Vec::with_capacity(usize::from(mirror_pair_count));
    for _ in 0..mirror_pair_count {
        mirror_pairs.push(RigMirrorPair {
            left: read_rig_property_ref(c)?,
            right: read_rig_property_ref(c)?,
            multiplier: c.read_f32()?,
            offset: c.read_f32()?,
        });
    }
    let mut variants = Vec::with_capacity(usize::from(variant_count));
    for _ in 0..variant_count {
        let variant_id = c.read_u16()?;
        let name = c.read_string_u16()?;
        let instance_id = c.read_u32()?;
        let source_control = c.read_u16()?;
        let choice_count = c.read_u16()?;
        let mut choices = Vec::with_capacity(usize::from(choice_count));
        for _ in 0..choice_count {
            let choice_name = c.read_string_u16()?;
            let kind = c.read_u8()?;
            let id = c.read_u16()?;
            let target = match kind {
                0 => Target::Asset(id),
                1 => Target::Q0rg(id),
                _ => return Err(Error::Validation("invalid rig variant target kind")),
            };
            choices.push(RigVariantChoice {
                name: choice_name,
                target,
            });
        }
        variants.push(RigVariantSet {
            variant_id,
            name,
            instance_id,
            source_control,
            choices,
        });
    }

    Ok(RigAsset {
        asset_id,
        owner_q0rg_id,
        nodes,
        controls,
        constraints,
        channels,
        drivers,
        poses,
        deformers,
        pose_drivers,
        mirror_pairs,
        variants,
    })
}

fn read_rig_property_ref(c: &mut Cursor<'_>) -> Result<RigPropertyRef, Error> {
    let kind = c.read_u8()?;
    let id = c.read_u16()?;
    match kind {
        0 => Ok(RigPropertyRef::ControlX(id)),
        1 => Ok(RigPropertyRef::ControlY(id)),
        2 => Ok(RigPropertyRef::ControlValue(id)),
        3 => Ok(RigPropertyRef::NodeRotation(id)),
        4 => Ok(RigPropertyRef::ConstraintWeight(id)),
        5 => Ok(RigPropertyRef::NodeTx(id)),
        6 => Ok(RigPropertyRef::NodeTy(id)),
        7 => Ok(RigPropertyRef::NodeScaleX(id)),
        8 => Ok(RigPropertyRef::NodeScaleY(id)),
        9 => Ok(RigPropertyRef::BindingA11(id)),
        10 => Ok(RigPropertyRef::BindingA12(id)),
        11 => Ok(RigPropertyRef::BindingA21(id)),
        12 => Ok(RigPropertyRef::BindingA22(id)),
        13 => Ok(RigPropertyRef::BindingTx(id)),
        14 => Ok(RigPropertyRef::BindingTy(id)),
        _ => Err(Error::Validation("invalid rig property reference")),
    }
}

fn read_optional_u16(c: &mut Cursor<'_>) -> Result<Option<u16>, Error> {
    match c.read_u8()? {
        0 => Ok(None),
        1 => Ok(Some(c.read_u16()?)),
        _ => Err(Error::Validation("invalid optional u16 flag")),
    }
}

fn read_bool(c: &mut Cursor<'_>, message: &'static str) -> Result<bool, Error> {
    match c.read_u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Error::Validation(message)),
    }
}

fn read_transform2d(c: &mut Cursor<'_>) -> Result<Transform2D, Error> {
    Ok(Transform2D {
        tx: c.read_f32()?,
        ty: c.read_f32()?,
        sx: c.read_f32()?,
        sy: c.read_f32()?,
        rotation: c.read_f32()?,
        skew_x: c.read_f32()?,
        skew_y: c.read_f32()?,
    })
}

fn read_affine(c: &mut Cursor<'_>) -> Result<Affine, Error> {
    Ok(Affine {
        a11: c.read_f32()?,
        a12: c.read_f32()?,
        a21: c.read_f32()?,
        a22: c.read_f32()?,
        tx: c.read_f32()?,
        ty: c.read_f32()?,
    })
}
fn read_mask_path(c: &mut Cursor) -> Result<Path, Error> {
    let closed = match c.read_u8()? {
        0 => false,
        1 => true,
        _ => return Err(Error::Validation("invalid appearance mask closed flag")),
    };
    let anchor_count = c.read_u16()?;
    let mut anchors = Vec::with_capacity(usize::from(anchor_count));
    for _ in 0..anchor_count {
        anchors.push(Anchor {
            point: Vec2::new(c.read_f32()?, c.read_f32()?),
            in_handle: read_optional_vec2(c)?,
            out_handle: read_optional_vec2(c)?,
        });
    }
    Ok(Path { anchors, closed })
}

fn read_optional_vec2(c: &mut Cursor) -> Result<Option<Vec2>, Error> {
    match c.read_u8()? {
        0 => Ok(None),
        1 => Ok(Some(Vec2::new(c.read_f32()?, c.read_f32()?))),
        _ => Err(Error::Validation("invalid optional-vec2 flag")),
    }
}

fn read_easing(c: &mut Cursor) -> Result<Easing, Error> {
    match c.read_u8()? {
        EASING_KIND_LINEAR => Ok(Easing::Linear),
        EASING_KIND_HOLD => Ok(Easing::Hold),
        EASING_KIND_PRESET => {
            let family = EasingFamily::from_u8(c.read_u8()?)
                .ok_or(Error::Validation("invalid easing family"))?;
            let mode = EasingMode::from_u8(c.read_u8()?)
                .ok_or(Error::Validation("invalid easing mode"))?;
            Ok(Easing::Preset { family, mode })
        }
        EASING_KIND_CUBIC_BEZIER => Ok(Easing::CubicBezier {
            x1: c.read_f32()?,
            y1: c.read_f32()?,
            x2: c.read_f32()?,
            y2: c.read_f32()?,
        }),
        _ => Err(Error::Validation("invalid easing kind")),
    }
}

fn parse_q0rg(c: &mut Cursor, version: u16) -> Result<Q0rg, Error> {
    let q0rg_id = c.read_u16()?;
    let name = c.read_string_u16()?;
    let frame_count = c.read_u16()?;
    let script = c.read_string_u16()?;
    let layer_count = c.read_u16()?;

    let mut layers = Vec::with_capacity(usize::from(layer_count));
    for _ in 0..layer_count {
        let layer_id = c.read_u16()?;
        let layer_name = c.read_string_u16()?;
        let placement_count = if version >= Q1S_VERSION_WIDE_PLACEMENT_COUNTS {
            usize::try_from(c.read_u32()?)
                .map_err(|_| Error::Validation("placement count does not fit usize"))?
        } else {
            usize::from(c.read_u16()?)
        };
        let mut placements = Vec::with_capacity(placement_count.min(c.remaining() / 24));
        for _ in 0..placement_count {
            let instance_id = if version >= Q1S_VERSION_RIGGING {
                c.read_u32()?
            } else {
                0
            };
            let frame = c.read_u16()?;
            let target_kind = c.read_u8()?;
            let target_id = c.read_u16()?;
            let target = match target_kind {
                TARGET_KIND_ASSET => Target::Asset(target_id),
                TARGET_KIND_Q0RG => Target::Q0rg(target_id),
                _ => return Err(Error::Validation("invalid target kind")),
            };
            let tx = c.read_f32()?;
            let ty = c.read_f32()?;
            let sx = c.read_f32()?;
            let sy = c.read_f32()?;
            let rotation = c.read_f32()?;
            let (skew_x, skew_y) = if version >= Q1S_VERSION_SKEW {
                (c.read_f32()?, c.read_f32()?)
            } else {
                (0.0, 0.0)
            };
            let transform = Transform2D {
                tx,
                ty,
                sx,
                sy,
                rotation,
                skew_x,
                skew_y,
            };
            let tween_kind = c.read_u8()?;
            let tween = match tween_kind {
                TWEEN_KIND_NONE => Tween::None,
                TWEEN_KIND_LINEAR => Tween::Linear {
                    to_frame: c.read_u16()?,
                },
                TWEEN_KIND_EASED if version >= Q1S_VERSION_EASING => Tween::Eased {
                    to_frame: c.read_u16()?,
                    easing: read_easing(c)?,
                },
                TWEEN_KIND_SHAPE if version >= Q1S_VERSION_SHAPE_TWEENS => Tween::Shape {
                    to_frame: c.read_u16()?,
                    easing: read_easing(c)?,
                },
                _ => return Err(Error::Validation("invalid tween kind")),
            };
            let fx = if version >= Q1S_VERSION_PLACEMENT_FX {
                read_placement_fx(c, version)?
            } else {
                PlacementFx::default()
            };
            let pivot = if version >= Q1S_VERSION_TRANSFORM_PIVOTS {
                match c.read_u8()? {
                    0 => None,
                    1 => Some(Vec2::new(c.read_f32()?, c.read_f32()?)),
                    _ => return Err(Error::Validation("invalid transform anchor flag")),
                }
            } else {
                None
            };
            placements.push(Placement {
                pivot,
                instance_id,
                frame,
                target,
                transform,
                tween,
                fx,
            });
        }
        let explicit_keyframes = if version >= Q1S_VERSION_KEYFRAMES {
            let count = c.read_u16()?;
            let mut frames = Vec::with_capacity(usize::from(count));
            for _ in 0..count {
                frames.push(c.read_u16()?);
            }
            frames
        } else {
            Vec::new()
        };
        let timeline_frame_count = if version >= Q1S_VERSION_LAYER_FRAME_COUNTS {
            let layer_frame_count = c.read_u16()?;
            (layer_frame_count != frame_count).then_some(layer_frame_count)
        } else {
            None
        };
        layers.push(Layer {
            layer_id,
            timeline_frame_count,
            name: layer_name,
            explicit_keyframes,
            placements,
        });
    }

    Ok(Q0rg {
        q0rg_id,
        name,
        frame_count,
        script,
        layers,
    })
}

#[cfg(test)]
mod compatibility_tests {
    use super::*;

    /// The current format always stores the scene table, so a project that relies
    /// on its implicit scene is read back with that scene spelled out.
    fn with_scene_table(project: &ProjectV2) -> ProjectV2 {
        let mut expected = project.clone();
        expected.runtime.scenes = project.scenes();
        expected
    }

    #[test]
    fn modern_unset_pivots_survive_save_while_old_rotation_files_are_recovered() {
        let mut project = legacy_project();
        let Asset::Vector(vector) = &mut project.assets[0] else {
            unreachable!()
        };
        vector.paths.push(Path {
            closed: true,
            anchors: [(0.0, 0.0), (20.0, 0.0), (20.0, 20.0), (0.0, 20.0)]
                .into_iter()
                .map(|(x, y)| Anchor {
                    point: Vec2::new(x, y),
                    in_handle: None,
                    out_handle: None,
                })
                .collect(),
        });
        vector.fill = Some(Rgba {
            r: 255,
            g: 0,
            b: 0,
            a: 255,
        });
        let source = Placement {
            pivot: None,
            instance_id: 0,
            frame: 0,
            target: Target::Asset(1),
            transform: Transform2D::IDENTITY,
            tween: Tween::Linear { to_frame: 1 },
            fx: PlacementFx::default(),
        };
        let destination = Placement {
            frame: 1,
            transform: Transform2D {
                tx: 20.0,
                rotation: std::f32::consts::FRAC_PI_2,
                ..Transform2D::IDENTITY
            },
            tween: Tween::None,
            ..source
        };
        project.q0rgs[0].layers[0].placements = vec![source, destination];
        let bytes = write(&project).unwrap();
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_TRANSFORM_PIVOTS
        );
        let parsed = parse(&bytes).unwrap();
        assert!(wire_equivalent(&project, &parsed));
        assert!(parsed.q0rgs[0].layers[0]
            .placements
            .iter()
            .all(|placement| placement.pivot.is_none()));
        let old = parse(&write_version(&project, Q1S_VERSION_PARTICLES).unwrap()).unwrap();
        for placement in &old.q0rgs[0].layers[0].placements {
            let pivot = placement.pivot.expect("old files retain anchor migration");
            assert!((pivot.x - 10.0).abs() < 0.001 && (pivot.y - 10.0).abs() < 0.001);
        }
        let packed =
            crate::q0s_v2::parse_q0s_v2(&crate::q0s_v2::write_q0s_v2(&project).unwrap()).unwrap();
        assert!(wire_equivalent(&project, &packed));
    }

    fn test_q0v_bytes() -> Vec<u8> {
        let spec = q0video::q0v::Q0vSpec {
            width: 2,
            height: 2,
            fps: 24,
            timeline_frames: 1,
            video: true,
            audio: false,
            audio_sample_rate: 0,
            audio_channels: 0,
        };
        let mut writer = q0video::q0v::Q0vWriter::new(std::io::Cursor::new(Vec::new()), spec)
            .expect("q0v writer");
        writer
            .write_video_frame(0, b"test-png-payload")
            .expect("q0v frame");
        writer.finish().expect("finish q0v").into_inner()
    }

    fn test_audio_q0v_bytes() -> Vec<u8> {
        const SAMPLE_FRAMES: usize = 4_800;
        let spec = q0video::q0v::Q0vSpec {
            width: 0,
            height: 0,
            fps: 48_000,
            timeline_frames: SAMPLE_FRAMES as u32,
            video: false,
            audio: true,
            audio_sample_rate: 48_000,
            audio_channels: 2,
        };
        let mut writer = q0video::q0v::Q0vWriter::new(std::io::Cursor::new(Vec::new()), spec)
            .expect("audio q0v writer");
        writer
            .write_audio_pcm_i16(&vec![0; SAMPLE_FRAMES * 2])
            .expect("audio q0v pcm");
        writer.finish().expect("finish audio q0v").into_inner()
    }

    #[test]
    fn q0s_carries_physics_and_particles() {
        // beta.5 labelled a q0s holding physics as v38, whose reader then
        // found the physics block as trailing bytes.
        let mut project = legacy_project();
        let q0rg = project.meta.entry_q0rg_id;
        project
            .runtime
            .physics
            .scenes
            .push(crate::physics::PhysicsScene::new(q0rg));
        let bytes = crate::q0s_v2::write_q0s_v2(&project).unwrap();
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            crate::q0s_v2::Q0S_VERSION_PACKED
        );
        assert_eq!(
            u16::from_le_bytes([bytes[6], bytes[7]]),
            Q1S_VERSION_PHYSICS
        );
        let parsed = crate::q0s_v2::parse_q0s_v2(&bytes).unwrap();
        assert_eq!(parsed.runtime.physics, project.runtime.physics);

        let mut scene = crate::physics::PhysicsScene::new(q0rg);
        scene.live = true;
        project.runtime.physics.scenes = vec![scene];
        let mut body = crate::physics::PhysicsBody::new(q0rg, 3);
        body.bounds = Some([-10.0, -5.0, 10.0, 5.0]);
        project.runtime.physics.bodies.push(body);
        project
            .runtime
            .physics
            .liquids
            .push(crate::physics::PhysicsLiquid::new(
                q0rg,
                1,
                [0.0, 0.0, 40.0, 20.0],
            ));
        let mut emitter = crate::particles::ParticleEmitter::new(q0rg, 1, [10.0, 20.0]);
        emitter.look = crate::particles::ParticleLook::Item(Target::Asset(1));
        emitter.live = true;
        emitter.layer_id = Some(4);
        project.runtime.particles.emitters.push(emitter);
        let bytes = crate::q0s_v2::write_q0s_v2(&project).unwrap();
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            crate::q0s_v2::Q0S_VERSION_PACKED
        );
        assert_eq!(
            u16::from_le_bytes([bytes[6], bytes[7]]),
            Q1S_VERSION_PARTICLES
        );
        let parsed = crate::q0s_v2::parse_q0s_v2(&bytes).unwrap();
        assert_eq!(parsed.runtime.physics, project.runtime.physics);
        assert_eq!(parsed.runtime.particles, project.runtime.particles);
        let q1s = parse(&write(&project).unwrap()).unwrap();
        assert_eq!(q1s.runtime.particles, project.runtime.particles);
    }

    #[test]
    fn stroke_ends_and_corners_survive_a_save() {
        let mut project = legacy_project();
        project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 999,
            paths: Vec::new(),
            fill: None,
            stroke: None,
        }));
        let Some(Asset::Vector(vector)) = project.assets.last_mut() else {
            unreachable!()
        };
        vector.stroke = Some(Stroke {
            color: Rgba {
                r: 1,
                g: 2,
                b: 3,
                a: 255,
            },
            width: 6.0,
            cap: crate::geom::CapShape::Square,
            join: crate::geom::JoinShape::Miter,
        });
        let bytes = write(&project).unwrap();
        let read = parse(&bytes).unwrap();
        let stroke = read
            .assets
            .iter()
            .find_map(|asset| match asset {
                Asset::Vector(vector) => vector.stroke,
                _ => None,
            })
            .unwrap();
        assert_eq!(stroke.cap, crate::geom::CapShape::Square);
        assert_eq!(stroke.join, crate::geom::JoinShape::Miter);
    }

    #[test]
    fn baked_only_physics_keeps_the_older_q1s_version() {
        let mut project = legacy_project();
        let q0rg = project.meta.entry_q0rg_id;
        project
            .runtime
            .physics
            .scenes
            .push(crate::physics::PhysicsScene::new(q0rg));
        let bytes = write(&project).unwrap();
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_PHYSICS
        );
    }

    #[test]
    fn physics_survives_a_q1s_round_trip() {
        let mut project = legacy_project();
        let q0rg = project.meta.entry_q0rg_id;
        let mut scene = crate::physics::PhysicsScene::new(q0rg);
        scene.gravity = [12.0, -300.0];
        scene.walls = crate::physics::WALLS_ALL;
        project.runtime.physics.scenes.push(scene);
        let mut body = crate::physics::PhysicsBody::new(q0rg, 9);
        body.kind = crate::physics::BodyKind::Animated;
        body.shape = crate::physics::ColliderShape::Circle;
        body.group = 4;
        body.fixed_rotation = true;
        body.momentum = crate::physics::Momentum::Manual {
            velocity: [100.0, -50.0],
            spin: 90.0,
        };
        project.runtime.physics.bodies.push(body);
        project
            .runtime
            .physics
            .bodies
            .push(crate::physics::PhysicsBody::new(q0rg, 10));

        let bytes = write(&project).unwrap();
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_PHYSICS
        );
        let parsed = parse(&bytes).unwrap();
        assert_eq!(parsed.runtime.physics, project.runtime.physics);
    }

    fn legacy_project() -> ProjectV2 {
        ProjectV2 {
            meta: ProjectMeta {
                name: "legacy-v3".to_string(),
                fps: 24,
                stage_width: 64,
                stage_height: 64,
                background_color: Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![Asset::Vector(VectorAsset {
                asset_id: 1,
                paths: Vec::new(),
                fill: None,
                stroke: None,
            })],
            asset_names: std::collections::HashMap::new(),
            asset_appearances: std::collections::HashMap::new(),
            layer_metadata: std::collections::HashMap::new(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Stage".to_string(),
                frame_count: 2,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "Layer".to_string(),
                    explicit_keyframes: Vec::new(),
                    placements: vec![Placement {
                        pivot: None,
                        instance_id: 0,
                        frame: 0,
                        target: Target::Asset(1),
                        transform: Transform2D {
                            skew_x: 0.25,
                            skew_y: -0.5,
                            ..Transform2D::IDENTITY
                        },
                        tween: Tween::None,
                        fx: Default::default(),
                    }],
                }],
            }],
        }
    }

    #[test]
    fn q0rg_playback_modes_resolve_ranges_and_keep_legacy_default_clock() {
        assert_eq!(Q0rgPlayback::default().resolve(7, 5, 4), 3);

        let looped = Q0rgPlayback {
            mode: Q0rgPlaybackMode::Loop,
            speed_percent: 100,
            placement_relative: false,
            first_frame: 1,
            last_frame: Some(3),
            single_frame: 0,
        };
        assert_eq!(looped.resolve(5, 5, 5), 1);
        assert_eq!(looped.resolve(6, 5, 5), 2);
        assert_eq!(looped.resolve(7, 5, 5), 3);
        assert_eq!(looped.resolve(8, 5, 5), 1);

        let once = Q0rgPlayback {
            mode: Q0rgPlaybackMode::PlayOnce,
            ..looped
        };
        assert_eq!(once.resolve(5, 5, 5), 1);
        assert_eq!(once.resolve(6, 5, 5), 2);
        assert_eq!(once.resolve(99, 5, 5), 3);

        let reverse_loop = Q0rgPlayback {
            mode: Q0rgPlaybackMode::LoopReversed,
            ..looped
        };
        assert_eq!(reverse_loop.resolve(5, 5, 5), 3);
        assert_eq!(reverse_loop.resolve(6, 5, 5), 2);
        assert_eq!(reverse_loop.resolve(7, 5, 5), 1);
        assert_eq!(reverse_loop.resolve(8, 5, 5), 3);

        let reverse_once = Q0rgPlayback {
            mode: Q0rgPlaybackMode::PlayReversedOnce,
            ..looped
        };
        assert_eq!(reverse_once.resolve(5, 5, 5), 3);
        assert_eq!(reverse_once.resolve(6, 5, 5), 2);
        assert_eq!(reverse_once.resolve(99, 5, 5), 1);

        let single = Q0rgPlayback {
            mode: Q0rgPlaybackMode::SingleFrame,
            single_frame: 2,
            ..Q0rgPlayback::default()
        };
        assert_eq!(single.resolve(0, 0, 5), 2);
        assert_eq!(single.resolve(99, 50, 5), 2);
    }

    fn project_with_q0rg_playback() -> ProjectV2 {
        let mut project = legacy_project();
        project.meta.background_color = Rgba {
            r: 18,
            g: 52,
            b: 86,
            a: 255,
        };
        project.q0rgs[0].layers[0].placements[0].target = Target::Q0rg(2);
        project.q0rgs[0].layers[0].placements[0].fx.q0rg_playback = Q0rgPlayback {
            mode: Q0rgPlaybackMode::PlayOnce,
            speed_percent: 100,
            placement_relative: false,
            first_frame: 1,
            last_frame: Some(3),
            single_frame: 0,
        };
        project.q0rgs.push(Q0rg {
            q0rg_id: 2,
            name: "Child".to_string(),
            frame_count: 4,
            script: String::new(),
            layers: vec![Layer {
                layer_id: 1,
                timeline_frame_count: None,
                name: "Child layer".to_string(),
                explicit_keyframes: vec![0],
                placements: Vec::new(),
            }],
        });
        project
    }

    #[test]
    fn background_and_q0rg_playback_roundtrip_through_current_q1s_and_q0s() {
        let project = project_with_q0rg_playback();
        validate(&project).expect("new metadata validates");
        let q1s = write(&project).expect("write current q1s");
        let q1s_back = parse(&q1s).expect("parse current q1s");
        assert_eq!(
            q1s_back.meta.background_color,
            project.meta.background_color
        );
        assert_eq!(
            q1s_back.q0rgs[0].layers[0].placements[0].fx.q0rg_playback,
            project.q0rgs[0].layers[0].placements[0].fx.q0rg_playback
        );

        let q0s = crate::q0s_v2::write_q0s_v2(&project).expect("write current q0s");
        let q0s_back = crate::q0s_v2::parse_q0s_v2(&q0s).expect("parse current q0s");
        assert_eq!(
            q0s_back.meta.background_color,
            project.meta.background_color
        );
        assert_eq!(
            q0s_back.q0rgs[0].layers[0].placements[0].fx.q0rg_playback,
            project.q0rgs[0].layers[0].placements[0].fx.q0rg_playback
        );
    }

    #[test]
    fn previous_camera_version_defaults_new_document_metadata_without_retiming() {
        let project = legacy_project();
        let bytes = write_version(&project, Q1S_VERSION_CAMERA_TRACK).expect("write q1s v23");
        let parsed = parse(&bytes).expect("parse q1s v23");
        assert_eq!(
            parsed.meta.background_color,
            Rgba {
                r: 255,
                g: 255,
                b: 255,
                a: 255
            }
        );
        assert_eq!(
            parsed.q0rgs[0].layers[0].placements[0].fx.q0rg_playback,
            Q0rgPlayback::default()
        );
        assert_eq!(Q0rgPlayback::default().resolve(7, 5, 4), 3);
    }

    #[test]
    fn legacy_writers_reject_background_and_playback_instead_of_dropping_them() {
        let mut background = legacy_project();
        background.meta.background_color = Rgba {
            r: 1,
            g: 2,
            b: 3,
            a: 255,
        };
        assert!(write_version(&background, Q1S_VERSION_CAMERA_TRACK).is_err());

        let mut playback = project_with_q0rg_playback();
        playback.meta.background_color = Rgba {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        };
        assert!(write_version(&playback, Q1S_VERSION_STAGE_BACKGROUND).is_err());
    }

    #[test]
    fn current_q1s_preserves_reflected_placement_scale() {
        let mut project = legacy_project();
        project.q0rgs[0].layers[0].placements[0].transform.sx = -1.25;
        project.q0rgs[0].layers[0].placements[0].transform.sy = -0.75;

        validate(&project).expect("reflected placement must validate");
        let bytes = write(&project).expect("write reflected q1s");
        let parsed = parse(&bytes).expect("parse reflected q1s");
        assert_eq!(parsed.q0rgs[0].layers[0].placements[0].transform.sx, -1.25);
        assert_eq!(parsed.q0rgs[0].layers[0].placements[0].transform.sy, -0.75);
    }

    #[test]
    fn current_parser_still_reads_q1s_v3() {
        let project = legacy_project();
        let bytes = write_version(&project, Q1S_VERSION_SKEW).expect("write v3 fixture");
        assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]), Q1S_VERSION_SKEW);
        assert_eq!(parse(&bytes).expect("parse v3 fixture"), project);
    }

    #[test]
    fn q1s_v13_nested_folders_remain_readable_with_identity_fx() {
        let project = legacy_project();
        let bytes = write_version(&project, Q1S_VERSION_NESTED_LAYER_FOLDERS)
            .expect("write q1s v13 fixture");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_NESTED_LAYER_FOLDERS
        );
        let decoded = parse(&bytes).expect("parse q1s v13 fixture");
        assert_eq!(decoded, project);
        assert!(decoded.q0rgs[0].layers[0].placements[0].fx.is_identity());
    }

    #[test]
    fn wire_canonicalization_matches_current_q1s_roundtrip() {
        let mut project = legacy_project();
        project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 2,
            paths: Vec::new(),
            fill: None,
            stroke: None,
        }));
        project.assets.swap(0, 1);
        project.q0rgs[0].frame_count = 4;
        let layer = &mut project.q0rgs[0].layers[0];
        layer.push_placement(Placement {
            pivot: None,
            instance_id: 0,
            frame: 3,
            target: Target::Asset(1),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx: Default::default(),
        });
        layer.placements.swap(0, 1);
        layer.explicit_keyframes = vec![2, 1];

        let bytes = write(&project).expect("write current q1s");
        let parsed = parse(&bytes).expect("parse current q1s");
        assert_eq!(parsed, canonicalized_for_wire(&project));
    }

    #[test]
    fn wire_canonicalization_preserves_same_frame_display_order() {
        let mut project = legacy_project();
        project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 2,
            paths: Vec::new(),
            fill: None,
            stroke: None,
        }));
        let layer = &mut project.q0rgs[0].layers[0];
        layer.placements = vec![
            Placement {
                pivot: None,
                instance_id: 0,
                frame: 2,
                target: Target::Asset(1),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            },
            Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(2),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            },
            Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(1),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            },
        ];
        project.q0rgs[0].frame_count = 3;

        let canonical = canonicalized_for_wire(&project);
        assert!(wire_equivalent(&project, &canonical));
        let targets = canonical.q0rgs[0].layers[0]
            .placements
            .iter()
            .map(|placement| placement.target)
            .collect::<Vec<_>>();
        assert_eq!(
            targets,
            vec![Target::Asset(2), Target::Asset(1), Target::Asset(1)]
        );

        let mut reordered_same_frame = canonical.clone();
        reordered_same_frame.q0rgs[0].layers[0]
            .placements
            .swap(0, 1);
        assert!(!wire_equivalent(&canonical, &reordered_same_frame));
    }

    #[test]
    fn current_parser_still_reads_q1s_v4_blank_keyframes() {
        let mut project = legacy_project();
        project.q0rgs[0].layers[0].explicit_keyframes.push(1);
        let bytes = write_version(&project, Q1S_VERSION_KEYFRAMES).expect("write v4 fixture");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_KEYFRAMES
        );
        assert_eq!(parse(&bytes).expect("parse v4 fixture"), project);
    }

    #[test]
    fn legacy_writer_rejects_unrepresentable_blank_keyframes() {
        let mut project = legacy_project();
        project.q0rgs[0].layers[0].explicit_keyframes.push(1);
        assert_eq!(
            write_version(&project, Q1S_VERSION_SKEW).expect_err("v3 cannot store blank keys"),
            Error::Validation("legacy q1s versions cannot store explicit keyframes")
        );
    }

    #[test]
    fn legacy_writer_rejects_unrepresentable_layer_folders() {
        let mut project = legacy_project();
        project.q0rgs[0].layers[0].placements.clear();
        project.layer_metadata.insert(
            LayerKey::new(1, 1),
            LayerMetadata {
                kind: LayerKind::Folder,
                parent_folder_id: None,
                mask_layer_id: None,
                collapsed: true,
                hidden: false,
                locked: false,
                mask_preview: false,
                raster: false,
                fx: Default::default(),
            },
        );
        assert_eq!(
            write_version(&project, Q1S_VERSION_ASSET_NAMES)
                .expect_err("v5 cannot store layer folders"),
            Error::Validation("legacy q1s versions cannot store layer folders")
        );
    }

    #[test]
    fn a_camera_that_ends_early_saves_its_length_and_lets_go_after_it() {
        let version = |bytes: &[u8]| u16::from_le_bytes([bytes[4], bytes[5]]);
        let mut project = legacy_project();
        project.q0rgs[0].frame_count = 10;
        let rest = project.default_camera_state();
        let mut moved = rest;
        moved.center_x += 50.0;
        project.runtime.camera.enabled = true;
        project.runtime.camera.insert_key(0, moved);
        project.runtime.camera.frame_count = Some(4);
        assert_eq!(project.camera_frame_count(1), 4);
        assert_eq!(project.camera_state_at(3), moved);
        assert_eq!(
            project.camera_state_at(4),
            rest,
            "past its end the scene has no camera"
        );

        let bytes = write(&project).unwrap();
        assert_eq!(version(&bytes), Q1S_VERSION_CAMERA_LENGTHS);
        assert_eq!(
            parse(&bytes).unwrap().runtime.camera,
            project.runtime.camera
        );
        assert_eq!(
            write_version(&project, Q1S_VERSION_SCENE_CAMERAS).expect_err("v47 has no lengths"),
            Error::Validation("legacy q1s versions cannot store camera lengths")
        );
        project.runtime.camera.frame_count = None;
        assert_eq!(project.camera_frame_count(1), 10);
        assert_ne!(
            version(&write(&project).unwrap()),
            Q1S_VERSION_CAMERA_LENGTHS
        );
    }

    #[test]
    fn scene_cameras_save_and_follow_the_starting_scene() {
        let version = |bytes: &[u8]| u16::from_le_bytes([bytes[4], bytes[5]]);
        let mut project = legacy_project();
        let mut second = project.q0rgs[0].clone();
        second.q0rg_id = 2;
        second.name = "Second".into();
        project.q0rgs.push(second);
        project.runtime.scenes = vec![
            ProjectScene {
                scene_id: 1,
                q0rg_id: 1,
                name: "One".into(),
            },
            ProjectScene {
                scene_id: 2,
                q0rg_id: 2,
                name: "Two".into(),
            },
        ];
        let rest = project.default_camera_state();
        let track = project.scene_camera_mut(2).expect("a scene has a camera");
        track.enabled = true;
        track.insert_key(0, rest);
        assert!(project.scene_camera(1).keys.is_empty());
        assert!(project.camera_on(2) && !project.camera_on(1));

        let bytes = write(&project).unwrap();
        assert_eq!(version(&bytes), Q1S_VERSION_SCENE_CAMERAS);
        assert_eq!(
            parse(&bytes).unwrap().runtime.scene_cameras,
            project.runtime.scene_cameras
        );
        assert_eq!(
            write_version(&project, Q1S_VERSION_MASK_PREVIEW).expect_err("v46 has one camera"),
            Error::Validation("legacy q1s versions cannot store scene cameras")
        );

        project.set_entry_scene(2);
        assert!(
            project.runtime.camera.has_keyframe(0),
            "the second scene's camera now starts the movie"
        );
        assert!(
            project.runtime.scene_cameras.is_empty(),
            "the first scene had no camera to keep"
        );
    }

    #[test]
    fn a_mask_preview_is_saved_and_only_raises_the_version_when_on() {
        let version = |bytes: &[u8]| u16::from_le_bytes([bytes[4], bytes[5]]);
        let mut project = legacy_project();
        let mut mask = LayerMetadata {
            kind: LayerKind::Mask,
            ..LayerMetadata::default()
        };
        project.layer_metadata.insert(LayerKey::new(1, 1), mask);
        let bytes = write(&project).unwrap();
        assert!(
            version(&bytes) < Q1S_VERSION_MASK_PREVIEW,
            "without a preview, older builds still open it"
        );

        mask.mask_preview = true;
        project.layer_metadata.insert(LayerKey::new(1, 1), mask);
        let bytes = write(&project).unwrap();
        assert_eq!(version(&bytes), Q1S_VERSION_MASK_PREVIEW);
        assert_eq!(
            parse(&bytes).unwrap().layer_metadata,
            project.layer_metadata
        );
        assert_eq!(
            write_version(&project, Q1S_VERSION_LAYER_PARENTS)
                .expect_err("v45 cannot store a mask preview"),
            Error::Validation("legacy q1s versions cannot store mask previews")
        );
    }

    #[test]
    fn current_parser_still_reads_q1s_v5_asset_names_without_layer_metadata() {
        let mut project = legacy_project();
        project
            .asset_names
            .insert(1, "legacy vector name".to_string());
        let bytes = write_version(&project, Q1S_VERSION_ASSET_NAMES).expect("write v5 fixture");
        let parsed = parse(&bytes).expect("parse v5 fixture");
        assert_eq!(parsed, project);
        assert!(parsed.layer_metadata.is_empty());
    }

    #[test]
    fn legacy_writer_rejects_unrepresentable_asset_names() {
        let mut project = legacy_project();
        project.asset_names.insert(1, "named vector".to_string());
        assert_eq!(
            write_version(&project, Q1S_VERSION_KEYFRAMES)
                .expect_err("v4 cannot store asset names"),
            Error::Validation("legacy q1s versions cannot store asset names")
        );
    }

    #[test]
    fn current_parser_still_reads_q1s_v7_q0v_assets() {
        let mut project = legacy_project();
        project.assets.clear();
        project.assets.push(Asset::Q0v(Q0vAsset {
            asset_id: 7,
            bytes: (test_q0v_bytes()).into(),
        }));
        project
            .asset_names
            .insert(7, "legacy embedded video".to_string());
        project.q0rgs[0].layers[0].placements[0].target = Target::Asset(7);

        let bytes = write_version(&project, Q1S_VERSION_Q0V_ASSETS).expect("write q1s v7 body");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_Q0V_ASSETS
        );
        assert_eq!(parse(&bytes).expect("parse q1s v7"), project);
    }

    #[test]
    fn q1s_v7_writer_rejects_easing_instead_of_dropping_it() {
        let mut project = legacy_project();
        project.q0rgs[0].frame_count = 3;
        project.q0rgs[0].layers[0].placements[0].tween = Tween::Eased {
            to_frame: 2,
            easing: Easing::Preset {
                family: EasingFamily::Cubic,
                mode: EasingMode::InOut,
            },
        };
        let mut target = project.q0rgs[0].layers[0].placements[0].clone();
        target.frame = 2;
        target.tween = Tween::None;
        project.q0rgs[0].layers[0].push_placement(target);

        assert_eq!(
            write_version(&project, Q1S_VERSION_Q0V_ASSETS)
                .expect_err("q1s v7 cannot store easing"),
            Error::Validation("legacy q1s versions cannot store easing curves")
        );
    }

    #[test]
    fn current_q1s_roundtrip_preserves_embedded_q0v_asset() {
        let mut project = legacy_project();
        project.assets.clear();
        project.assets.push(Asset::Q0v(Q0vAsset {
            asset_id: 7,
            bytes: (test_q0v_bytes()).into(),
        }));
        project.asset_names.insert(
            7,
            "reference / Р В Р’В Р В РІР‚В Р В Р’В Р РЋРІР‚ВР В Р’В Р СћРІР‚ВР В Р’В Р вЂ™Р’ВµР В Р’В Р РЋРІР‚Сћ".to_string(),
        );
        project.q0rgs[0].layers[0].placements[0].target = Target::Asset(7);

        let bytes = write(&project).expect("write q0v project");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        assert_eq!(
            parse(&bytes).expect("parse q0v project"),
            with_scene_table(&project)
        );
    }

    fn appearance_project() -> ProjectV2 {
        let mut project = legacy_project();
        let Asset::Vector(vector) = &mut project.assets[0] else {
            unreachable!();
        };
        vector.paths = vec![Path {
            closed: true,
            anchors: vec![
                Anchor {
                    point: Vec2::new(0.0, 0.0),
                    in_handle: None,
                    out_handle: None,
                },
                Anchor {
                    point: Vec2::new(20.0, 0.0),
                    in_handle: None,
                    out_handle: None,
                },
                Anchor {
                    point: Vec2::new(20.0, 20.0),
                    in_handle: None,
                    out_handle: None,
                },
                Anchor {
                    point: Vec2::new(0.0, 20.0),
                    in_handle: None,
                    out_handle: None,
                },
            ],
        }];
        vector.fill = Some(Rgba {
            r: 240,
            g: 120,
            b: 20,
            a: 230,
        });
        vector.stroke = None;
        project.asset_appearances.insert(
            1,
            VectorAppearance {
                material: VectorMaterial::SoftHalo {
                    radius: 9.5,
                    opacity: 0.42,
                },
                erase_mask: vec![Path {
                    closed: true,
                    anchors: vec![
                        Anchor {
                            point: Vec2::new(7.0, 7.0),
                            in_handle: None,
                            out_handle: None,
                        },
                        Anchor {
                            point: Vec2::new(13.0, 7.0),
                            in_handle: None,
                            out_handle: None,
                        },
                        Anchor {
                            point: Vec2::new(13.0, 13.0),
                            in_handle: None,
                            out_handle: None,
                        },
                        Anchor {
                            point: Vec2::new(7.0, 13.0),
                            in_handle: None,
                            out_handle: None,
                        },
                    ],
                }],
                material_source: Vec::new(),
                clip_mask: Vec::new(),
                field_transform: crate::transform::Affine::IDENTITY,
                fill_gradient: None,
            },
        );
        project
    }

    #[test]
    fn current_q1s_roundtrip_preserves_vector_appearance_and_mask() {
        let project = appearance_project();
        let bytes = write(&project).expect("write appearance q1s");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        let parsed = parse(&bytes).expect("parse appearance q1s");
        assert_eq!(parsed, with_scene_table(&project));
        assert_eq!(parsed.asset_appearances[&1], project.asset_appearances[&1]);
    }

    #[test]
    fn q1s_v9_appearance_without_fragments_remains_readable() {
        let project = appearance_project();
        let bytes = write_version(&project, Q1S_VERSION_APPEARANCE_MASKS)
            .expect("write q1s v9 appearance fixture");
        let parsed = parse(&bytes).expect("parse q1s v9 appearance fixture");
        assert_eq!(parsed, project);
        assert!(parsed.asset_appearances[&1].material_source.is_empty());
        assert!(parsed.asset_appearances[&1].clip_mask.is_empty());
    }

    #[test]
    fn current_q1s_roundtrip_preserves_post_material_fragments() {
        let mut project = appearance_project();
        let source = match &project.assets[0] {
            Asset::Vector(vector) => vector.paths.clone(),
            _ => unreachable!(),
        };
        let appearance = project.asset_appearances.get_mut(&1).unwrap();
        appearance.material_source = source;
        appearance.clip_mask = vec![Path {
            closed: true,
            anchors: vec![
                Anchor {
                    point: Vec2::new(10.0, -10.0),
                    in_handle: None,
                    out_handle: None,
                },
                Anchor {
                    point: Vec2::new(30.0, -10.0),
                    in_handle: None,
                    out_handle: None,
                },
                Anchor {
                    point: Vec2::new(30.0, 30.0),
                    in_handle: None,
                    out_handle: None,
                },
                Anchor {
                    point: Vec2::new(10.0, 30.0),
                    in_handle: None,
                    out_handle: None,
                },
            ],
        }];
        let bytes = write(&project).expect("write q1s v10 fragments");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        assert_eq!(
            parse(&bytes).expect("parse current q1s fragments"),
            with_scene_table(&project)
        );
    }

    #[test]
    fn q1s_v10_fragment_body_remains_readable_with_identity_field() {
        let mut project = appearance_project();
        let source = match &project.assets[0] {
            Asset::Vector(vector) => vector.paths.clone(),
            _ => unreachable!(),
        };
        let appearance = project.asset_appearances.get_mut(&1).unwrap();
        appearance.material_source = source.clone();
        appearance.clip_mask = source;
        appearance.field_transform = Affine::IDENTITY;
        let bytes = write_version(&project, Q1S_VERSION_APPEARANCE_FRAGMENTS)
            .expect("write q1s v10 fragment fixture");
        let parsed = parse(&bytes).expect("parse q1s v10 fragment fixture");
        assert_eq!(parsed, project);
        assert_eq!(
            parsed.asset_appearances[&1].field_transform,
            Affine::IDENTITY
        );
    }

    #[test]
    fn current_q1s_roundtrip_preserves_appearance_field_affine() {
        let mut project = appearance_project();
        let source = match &project.assets[0] {
            Asset::Vector(vector) => vector.paths.clone(),
            _ => unreachable!(),
        };
        let field_transform = Affine {
            a11: 0.75,
            a12: 0.5,
            a21: -0.25,
            a22: 1.2,
            tx: 13.0,
            ty: -7.0,
        };
        let appearance = project.asset_appearances.get_mut(&1).unwrap();
        appearance.material_source = source.clone();
        appearance.clip_mask = source;
        appearance.field_transform = field_transform;
        let bytes = write(&project).expect("write affine q1s");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        let parsed = parse(&bytes).expect("parse affine q1s");
        assert_eq!(
            parsed.asset_appearances[&1].field_transform,
            field_transform
        );
        assert_eq!(parsed, with_scene_table(&project));
    }

    #[test]
    fn q1s_v10_writer_rejects_transformed_field_instead_of_dropping_it() {
        let mut project = appearance_project();
        let source = match &project.assets[0] {
            Asset::Vector(vector) => vector.paths.clone(),
            _ => unreachable!(),
        };
        let appearance = project.asset_appearances.get_mut(&1).unwrap();
        appearance.material_source = source;
        appearance.field_transform = Affine {
            a11: 1.0,
            a12: 0.4,
            a21: 0.0,
            a22: 1.0,
            tx: 0.0,
            ty: 0.0,
        };
        assert_eq!(
            write_version(&project, Q1S_VERSION_APPEARANCE_FRAGMENTS)
                .expect_err("q1s v10 cannot store field affine"),
            Error::Validation("q1s v10 cannot store transformed appearance fields")
        );
    }

    #[test]
    fn q1s_v9_writer_rejects_post_material_fragments_instead_of_dropping_them() {
        let mut project = appearance_project();
        project
            .asset_appearances
            .get_mut(&1)
            .unwrap()
            .material_source = match &project.assets[0] {
            Asset::Vector(vector) => vector.paths.clone(),
            _ => unreachable!(),
        };
        assert_eq!(
            write_version(&project, Q1S_VERSION_APPEARANCE_MASKS)
                .expect_err("q1s v9 cannot store appearance fragments"),
            Error::Validation("q1s v9 cannot store post-material appearance fragments")
        );
    }

    #[test]
    fn validation_rejects_invalid_appearance_field_affine() {
        let mut project = appearance_project();
        let source = match &project.assets[0] {
            Asset::Vector(vector) => vector.paths.clone(),
            _ => unreachable!(),
        };
        let appearance = project.asset_appearances.get_mut(&1).unwrap();
        appearance.material_source = source.clone();
        appearance.field_transform.a12 = f32::NAN;
        assert_eq!(
            validate(&project).expect_err("non-finite field affine must fail"),
            Error::Validation("appearance field transform must be finite")
        );

        let mut project = appearance_project();
        let appearance = project.asset_appearances.get_mut(&1).unwrap();
        appearance.material_source = source.clone();
        appearance.field_transform = Affine {
            a11: 1.0,
            a12: 2.0,
            a21: 0.5,
            a22: 1.0,
            tx: 0.0,
            ty: 0.0,
        };
        assert_eq!(
            validate(&project).expect_err("singular field affine must fail"),
            Error::Validation("appearance field transform must be invertible")
        );

        let mut project = appearance_project();
        project
            .asset_appearances
            .get_mut(&1)
            .unwrap()
            .field_transform = Affine {
            a11: 1.0,
            a12: 0.25,
            a21: 0.0,
            a22: 1.0,
            tx: 0.0,
            ty: 0.0,
        };
        assert_eq!(
            validate(&project).expect_err("field affine without frozen source must fail"),
            Error::Validation("transformed appearance field requires a frozen material source")
        );
    }

    #[test]
    fn validation_rejects_invalid_post_material_fragment_paths() {
        let mut project = appearance_project();
        let source = match &project.assets[0] {
            Asset::Vector(vector) => vector.paths.clone(),
            _ => unreachable!(),
        };
        project
            .asset_appearances
            .get_mut(&1)
            .unwrap()
            .material_source = source.clone();
        project
            .asset_appearances
            .get_mut(&1)
            .unwrap()
            .material_source[0]
            .anchors[0]
            .point
            .x = f32::NAN;
        assert_eq!(
            validate(&project).expect_err("non-finite material source must fail"),
            Error::Validation("appearance anchors must be finite")
        );

        let mut project = appearance_project();
        let mut clip = source[0].clone();
        clip.closed = false;
        project.asset_appearances.get_mut(&1).unwrap().clip_mask = vec![clip];
        assert_eq!(
            validate(&project).expect_err("open post-material clip must fail"),
            Error::Validation("appearance paths must be closed with >= 3 anchors")
        );
    }

    #[test]
    fn q1s_v8_remains_readable_and_has_no_appearance_state() {
        let project = legacy_project();
        let bytes = write_version(&project, Q1S_VERSION_EASING).expect("write q1s v8 fixture");
        let parsed = parse(&bytes).expect("parse q1s v8 fixture");
        assert_eq!(parsed, project);
        assert!(parsed.asset_appearances.is_empty());
    }

    #[test]
    fn q1s_v8_writer_rejects_appearance_instead_of_dropping_it() {
        let project = appearance_project();
        assert_eq!(
            write_version(&project, Q1S_VERSION_EASING)
                .expect_err("q1s v8 cannot store appearance masks"),
            Error::Validation("legacy q1s versions cannot store vector appearance masks")
        );
    }

    #[test]
    fn q1s_v6_writer_rejects_q0v_assets_instead_of_losing_them() {
        let mut project = legacy_project();
        project.assets.clear();
        project.assets.push(Asset::Q0v(Q0vAsset {
            asset_id: 7,
            bytes: (test_q0v_bytes()).into(),
        }));
        project.q0rgs[0].layers[0].placements[0].target = Target::Asset(7);

        assert_eq!(
            write_version(&project, Q1S_VERSION_LAYER_FOLDERS).expect_err("v6 cannot store q0v"),
            Error::Validation("legacy q1s versions cannot store q0v assets")
        );
    }
    #[test]
    fn layer_visibility_and_lock_round_trip_and_inherit_from_folder() {
        let mut project = legacy_project();
        project.q0rgs[0].layers.push(Layer {
            layer_id: 9,
            timeline_frame_count: None,
            name: "Folder".to_string(),
            explicit_keyframes: Vec::new(),
            placements: Vec::new(),
        });
        project.layer_metadata.insert(
            LayerKey::new(1, 1),
            LayerMetadata {
                parent_folder_id: Some(9),
                ..Default::default()
            },
        );
        project.layer_metadata.insert(
            LayerKey::new(1, 9),
            LayerMetadata {
                kind: LayerKind::Folder,
                hidden: true,
                locked: true,
                ..Default::default()
            },
        );

        assert!(!project.layer_is_visible(1, 1));
        assert!(project.layer_is_locked(1, 1));

        let bytes = write(&project).expect("write layer state");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        let parsed = parse(&bytes).expect("parse layer state");
        assert_eq!(parsed, with_scene_table(&project));
        assert!(!parsed.layer_is_visible(1, 1));
        assert!(parsed.layer_is_locked(1, 1));
    }

    #[test]
    fn nested_layer_folders_round_trip_and_inherit_state_recursively() {
        let mut project = legacy_project();
        project.q0rgs[0].layers = vec![
            Layer {
                layer_id: 1,
                timeline_frame_count: None,
                name: "leaf".into(),
                explicit_keyframes: vec![0],
                placements: project.q0rgs[0].layers[0].placements.clone(),
            },
            Layer {
                layer_id: 8,
                timeline_frame_count: None,
                name: "inner".into(),
                explicit_keyframes: Vec::new(),
                placements: Vec::new(),
            },
            Layer {
                layer_id: 9,
                timeline_frame_count: None,
                name: "outer".into(),
                explicit_keyframes: Vec::new(),
                placements: Vec::new(),
            },
        ];
        project.layer_metadata.insert(
            LayerKey::new(1, 1),
            LayerMetadata {
                parent_folder_id: Some(8),
                ..Default::default()
            },
        );
        project.layer_metadata.insert(
            LayerKey::new(1, 8),
            LayerMetadata {
                kind: LayerKind::Folder,
                parent_folder_id: Some(9),
                locked: true,
                ..Default::default()
            },
        );
        project.layer_metadata.insert(
            LayerKey::new(1, 9),
            LayerMetadata {
                kind: LayerKind::Folder,
                hidden: true,
                ..Default::default()
            },
        );

        validate(&project).expect("nested folders validate");
        assert_eq!(project.layer_folder_depth(1, 1), 2);
        assert!(project.layer_is_descendant_of(1, 1, 8));
        assert!(project.layer_is_descendant_of(1, 1, 9));
        assert!(!project.layer_is_visible(1, 1));
        assert!(project.layer_is_locked(1, 1));

        let bytes = write(&project).expect("write nested q1s");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        let parsed = parse(&bytes).expect("parse nested q1s");
        assert_eq!(parsed, with_scene_table(&project));

        assert_eq!(
            write_version(&project, Q1S_VERSION_LAYER_STATE)
                .expect_err("q1s v12 cannot represent nested folders"),
            Error::Validation("legacy q1s versions cannot store nested layer folders")
        );
    }

    #[test]
    fn nested_layer_folder_validation_rejects_cycles_and_noncontiguous_subtrees() {
        let mut project = legacy_project();
        project.q0rgs[0].layers.push(Layer {
            layer_id: 8,
            timeline_frame_count: None,
            name: "folder a".into(),
            explicit_keyframes: Vec::new(),
            placements: Vec::new(),
        });
        project.q0rgs[0].layers.push(Layer {
            layer_id: 9,
            timeline_frame_count: None,
            name: "folder b".into(),
            explicit_keyframes: Vec::new(),
            placements: Vec::new(),
        });
        project.layer_metadata.insert(
            LayerKey::new(1, 8),
            LayerMetadata {
                kind: LayerKind::Folder,
                parent_folder_id: Some(9),
                ..Default::default()
            },
        );
        project.layer_metadata.insert(
            LayerKey::new(1, 9),
            LayerMetadata {
                kind: LayerKind::Folder,
                parent_folder_id: Some(8),
                ..Default::default()
            },
        );
        assert_eq!(
            validate(&project).expect_err("folder cycle must fail"),
            Error::Validation("layer folder parent cycle")
        );

        let mut project = legacy_project();
        project.q0rgs[0].layers = vec![
            project.q0rgs[0].layers[0].clone(),
            Layer {
                layer_id: 7,
                timeline_frame_count: None,
                name: "unrelated".into(),
                explicit_keyframes: vec![0],
                placements: Vec::new(),
            },
            Layer {
                layer_id: 8,
                timeline_frame_count: None,
                name: "inner".into(),
                explicit_keyframes: Vec::new(),
                placements: Vec::new(),
            },
            Layer {
                layer_id: 9,
                timeline_frame_count: None,
                name: "outer".into(),
                explicit_keyframes: Vec::new(),
                placements: Vec::new(),
            },
        ];
        project.layer_metadata.insert(
            LayerKey::new(1, 1),
            LayerMetadata {
                parent_folder_id: Some(8),
                ..Default::default()
            },
        );
        project.layer_metadata.insert(
            LayerKey::new(1, 8),
            LayerMetadata {
                kind: LayerKind::Folder,
                parent_folder_id: Some(9),
                ..Default::default()
            },
        );
        project.layer_metadata.insert(
            LayerKey::new(1, 9),
            LayerMetadata {
                kind: LayerKind::Folder,
                ..Default::default()
            },
        );
        assert_eq!(
            validate(&project).expect_err("unrelated row splits folder subtree"),
            Error::Validation("folder child layers must immediately precede their folder")
        );
    }

    #[test]
    fn q1s_v12_layer_state_remains_readable_without_nested_folders() {
        let mut project = legacy_project();
        project.layer_metadata.insert(
            LayerKey::new(1, 1),
            LayerMetadata {
                hidden: true,
                locked: true,
                ..Default::default()
            },
        );
        let bytes = write_version(&project, Q1S_VERSION_LAYER_STATE).expect("write q1s v12");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_STATE
        );
        let parsed = parse(&bytes).expect("parse q1s v12");
        assert_eq!(parsed, project);
        assert!(!parsed.layer_is_visible(1, 1));
        assert!(parsed.layer_is_locked(1, 1));
    }

    #[test]
    fn q1s_v11_defaults_layers_to_visible_unlocked_and_rejects_new_state_on_write() {
        let project = legacy_project();
        let bytes =
            write_version(&project, Q1S_VERSION_APPEARANCE_AFFINE).expect("write q1s v11 fixture");
        let parsed = parse(&bytes).expect("parse q1s v11 fixture");
        assert!(parsed.layer_is_visible(1, 1));
        assert!(!parsed.layer_is_locked(1, 1));

        let mut with_state = project;
        with_state.layer_metadata.insert(
            LayerKey::new(1, 1),
            LayerMetadata {
                hidden: true,
                ..Default::default()
            },
        );
        assert_eq!(
            write_version(&with_state, Q1S_VERSION_APPEARANCE_AFFINE)
                .expect_err("q1s v11 must not silently drop visibility"),
            Error::Validation("legacy q1s versions cannot store layer visibility or locks")
        );
    }
    fn add_test_rig(project: &mut ProjectV2) {
        project.q0rgs[0].layers[0].placements[0].instance_id = 1;
        let mut rig = RigAsset {
            asset_id: 400,
            owner_q0rg_id: 1,
            nodes: vec![
                RigNode {
                    node_id: 1,
                    name: "root".into(),
                    parent: None,
                    rest: Transform2D::IDENTITY,
                    length: 20.0,
                    binding: Some(RigBinding {
                        instance_id: 1,
                        bind_offset: Affine::IDENTITY,
                    }),
                },
                RigNode {
                    node_id: 2,
                    name: "tip".into(),
                    parent: Some(1),
                    rest: Transform2D {
                        tx: 20.0,
                        ..Transform2D::IDENTITY
                    },
                    length: 0.0,
                    binding: None,
                },
            ],
            controls: vec![RigControl {
                control_id: 1,
                name: "root rotate".into(),
                kind: RigControlKind::Rotation,
                target_node: Some(1),
                rest_x: 0.0,
                rest_y: 0.0,
                rest_value: 0.0,
                min_value: -std::f32::consts::PI,
                max_value: std::f32::consts::PI,
                public_in_simple: true,
            }],
            constraints: vec![RigConstraint::RotationLimit {
                constraint_id: 1,
                node_id: 1,
                min_radians: -1.5,
                max_radians: 1.5,
            }],
            channels: vec![RigChannel {
                property: RigPropertyRef::ControlValue(1),
                keys: vec![RigKey {
                    frame: 0,
                    value: 0.25,
                    easing: Easing::Linear,
                }],
            }],
            drivers: Vec::new(),
            poses: Vec::new(),
            deformers: Vec::new(),
            pose_drivers: Vec::new(),
            mirror_pairs: Vec::new(),
            variants: Vec::new(),
        };
        rig.controls.push(RigControl {
            control_id: 2,
            name: "master".into(),
            kind: RigControlKind::Slider,
            target_node: None,
            rest_x: 0.0,
            rest_y: 0.0,
            rest_value: 0.35,
            min_value: 0.0,
            max_value: 1.0,
            public_in_simple: true,
        });
        rig.drivers.push(RigDriver {
            driver_id: 1,
            source_control: 2,
            source_min: 0.0,
            source_max: 1.0,
            target: RigPropertyRef::NodeRotation(2),
            target_min: -0.5,
            target_max: 0.75,
        });
        rig.poses.push(RigPosePreset {
            pose_id: 1,
            name: "tilt".into(),
            values: vec![
                RigPoseValue {
                    property: RigPropertyRef::ControlValue(2),
                    value: 0.8,
                },
                RigPoseValue {
                    property: RigPropertyRef::NodeRotation(2),
                    value: 0.3,
                },
            ],
        });
        project.assets.push(Asset::Rig(rig));
    }

    #[test]
    fn current_q1s_roundtrip_preserves_rigging() {
        let mut project = legacy_project();
        add_test_rig(&mut project);
        let bytes = write(&project).expect("write rigged q1s");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        let parsed = parse(&bytes).expect("parse rigged q1s");
        assert_eq!(parsed, with_scene_table(&project));
        let rig = parsed
            .assets
            .iter()
            .find_map(|asset| match asset {
                Asset::Rig(rig) => Some(rig),
                _ => None,
            })
            .expect("rig asset");
        assert_eq!(rig.nodes.len(), 2);
        assert_eq!(rig.controls.len(), 2);
        assert_eq!(rig.channels[0].keys[0].value, 0.25);
        assert_eq!(rig.drivers.len(), 1);
        assert_eq!(rig.poses.len(), 1);
        assert_eq!(project.q0rgs[0].layers[0].placements[0].instance_id, 1);
        assert_eq!(rig.nodes[0].binding.unwrap().instance_id, 1);
    }

    #[test]
    fn q1s_v14_remains_readable_without_rigging() {
        let project = legacy_project();
        let bytes = write_version(&project, Q1S_VERSION_PLACEMENT_FX).expect("write q1s v14");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_PLACEMENT_FX
        );
        assert_eq!(parse(&bytes).expect("parse q1s v14"), project);
    }

    #[test]
    fn q1s_v14_writer_rejects_rigging_instead_of_dropping_it() {
        let mut project = legacy_project();
        add_test_rig(&mut project);
        assert_eq!(
            write_version(&project, Q1S_VERSION_PLACEMENT_FX)
                .expect_err("q1s v14 cannot store rigs"),
            Error::Validation("legacy q1s versions cannot store rigging")
        );
    }

    #[test]
    fn validation_rejects_rig_key_past_owner_timeline() {
        let mut project = legacy_project();
        add_test_rig(&mut project);
        let rig = project
            .assets
            .iter_mut()
            .find_map(|asset| match asset {
                Asset::Rig(rig) => Some(rig),
                _ => None,
            })
            .unwrap();
        rig.channels[0].keys[0].frame = project.q0rgs[0].frame_count;
        assert_eq!(
            validate(&project).expect_err("rig key must stay in q0rg"),
            Error::Validation("rig key is out of owner q0rg frame bounds")
        );
    }

    #[test]
    fn legacy_identity_bootstrap_is_deterministic_and_tracks_target_occurrence() {
        let mut project = legacy_project();
        project.q0rgs[0].frame_count = 4;
        project.q0rgs[0].layers[0].placements = vec![
            Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(1),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            },
            Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(1),
                transform: Transform2D {
                    tx: 20.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            },
            Placement {
                pivot: None,
                instance_id: 0,
                frame: 2,
                target: Target::Asset(1),
                transform: Transform2D {
                    tx: 5.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            },
            Placement {
                pivot: None,
                instance_id: 0,
                frame: 2,
                target: Target::Asset(1),
                transform: Transform2D {
                    tx: 25.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            },
        ];
        let mut a = project.clone();
        let mut b = project;
        assign_missing_instance_ids(&mut a).expect("bootstrap a");
        assign_missing_instance_ids(&mut b).expect("bootstrap b");
        assert_eq!(a, b, "legacy identity migration must be deterministic");
        let ids = a.q0rgs[0].layers[0]
            .placements
            .iter()
            .map(|placement| placement.instance_id)
            .collect::<Vec<_>>();
        assert_ne!(ids[0], 0);
        assert_ne!(ids[1], 0);
        assert_ne!(ids[0], ids[1]);
        assert_eq!(ids[0], ids[2]);
        assert_eq!(ids[1], ids[3]);
    }

    #[test]
    fn q1s_v15_basic_rig_roundtrip_remains_readable() {
        let mut project = legacy_project();
        add_test_rig(&mut project);
        let bytes = write_version(&project, Q1S_VERSION_RIGGING).expect("write basic rig v15");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_RIGGING
        );
        assert_eq!(parse(&bytes).expect("parse basic rig v15"), project);
    }

    #[test]
    fn q1s_v15_rejects_pro_rig_extensions_instead_of_dropping_them() {
        let mut project = legacy_project();
        add_test_rig(&mut project);
        let rig = project
            .assets
            .iter_mut()
            .find_map(|asset| match asset {
                Asset::Rig(rig) => Some(rig),
                _ => None,
            })
            .expect("rig");
        rig.channels.push(RigChannel {
            property: RigPropertyRef::NodeTx(1),
            keys: vec![RigKey {
                frame: 0,
                value: 2.0,
                easing: Easing::Linear,
            }],
        });
        assert_eq!(
            write_version(&project, Q1S_VERSION_RIGGING).expect_err("v15 must reject pro rig"),
            Error::Validation("q1s v15 cannot store pro rig extensions")
        );
    }

    #[test]
    fn current_q1s_roundtrips_pro_controls_constraints_and_node_channels() {
        let mut project = legacy_project();
        add_test_rig(&mut project);
        let rig = project
            .assets
            .iter_mut()
            .find_map(|asset| match asset {
                Asset::Rig(rig) => Some(rig),
                _ => None,
            })
            .expect("rig");
        rig.controls.push(RigControl {
            control_id: 3,
            name: "aim target".into(),
            kind: RigControlKind::Position2D,
            target_node: None,
            rest_x: 40.0,
            rest_y: 10.0,
            rest_value: 0.0,
            min_value: -1000.0,
            max_value: 1000.0,
            public_in_simple: true,
        });
        rig.controls.push(RigControl {
            control_id: 4,
            name: "toggle".into(),
            kind: RigControlKind::Toggle,
            target_node: None,
            rest_x: 0.0,
            rest_y: 0.0,
            rest_value: 0.0,
            min_value: 0.0,
            max_value: 1.0,
            public_in_simple: true,
        });
        rig.constraints.extend([
            RigConstraint::PositionLimit {
                constraint_id: 2,
                node_id: 1,
                min_x: -10.0,
                max_x: 10.0,
                min_y: -20.0,
                max_y: 20.0,
            },
            RigConstraint::Aim {
                constraint_id: 3,
                node_id: 1,
                target_control: 3,
                angle_offset: 0.1,
                weight: 0.8,
            },
            RigConstraint::Transform {
                constraint_id: 4,
                node_id: 2,
                target_node: 1,
                position_weight: 0.25,
                rotation_weight: 0.5,
            },
            RigConstraint::Distance {
                constraint_id: 5,
                node_id: 2,
                target_control: 3,
                min_distance: 5.0,
                max_distance: 80.0,
                weight: 0.7,
            },
        ]);
        rig.channels.extend([
            RigChannel {
                property: RigPropertyRef::NodeTx(1),
                keys: vec![RigKey {
                    frame: 0,
                    value: 2.0,
                    easing: Easing::Linear,
                }],
            },
            RigChannel {
                property: RigPropertyRef::NodeScaleX(2),
                keys: vec![RigKey {
                    frame: 0,
                    value: 1.2,
                    easing: Easing::Linear,
                }],
            },
        ]);
        rig.drivers.push(RigDriver {
            driver_id: 2,
            source_control: 4,
            source_min: 0.0,
            source_max: 1.0,
            target: RigPropertyRef::NodeScaleY(1),
            target_min: 1.0,
            target_max: 1.5,
        });
        let bytes = write(&project).expect("write pro rig current q1s");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        assert_eq!(
            parse(&bytes).expect("parse pro rig current q1s"),
            with_scene_table(&project)
        );
    }

    #[test]
    fn validation_rejects_transform_constraint_cycle_with_parent_graph() {
        let mut project = legacy_project();
        add_test_rig(&mut project);
        let rig = project
            .assets
            .iter_mut()
            .find_map(|asset| match asset {
                Asset::Rig(rig) => Some(rig),
                _ => None,
            })
            .expect("rig");
        rig.constraints.push(RigConstraint::Transform {
            constraint_id: 2,
            node_id: 1,
            target_node: 2,
            position_weight: 1.0,
            rotation_weight: 1.0,
        });
        assert_eq!(
            validate(&project).expect_err("transform dependency cycle must fail"),
            Error::Validation("rig constraint dependency cycle")
        );
    }

    fn add_test_bend_deformer(project: &mut ProjectV2) {
        project.q0rgs[0].layers[0].push_placement(Placement {
            pivot: None,
            instance_id: 2,
            frame: 0,
            target: Target::Asset(1),
            transform: Transform2D {
                tx: 8.0,
                ..Transform2D::IDENTITY
            },
            tween: Tween::None,
            fx: Default::default(),
        });
        let rig = project
            .assets
            .iter_mut()
            .find_map(|asset| match asset {
                Asset::Rig(rig) => Some(rig),
                _ => None,
            })
            .expect("rig");
        for (control_id, x, y) in [(3, 8.0, 0.0), (4, 13.0, 4.0), (5, 18.0, 0.0)] {
            rig.controls.push(RigControl {
                control_id,
                name: format!("bend {control_id}"),
                kind: RigControlKind::Position2D,
                target_node: None,
                rest_x: x,
                rest_y: y,
                rest_value: 0.0,
                min_value: -1000.0,
                max_value: 1000.0,
                public_in_simple: true,
            });
        }
        rig.deformers.push(RigDeformer::Bend {
            deformer_id: 1,
            instance_id: 2,
            asset_id: 1,
            bind_transform: Affine {
                tx: 8.0,
                ..Affine::IDENTITY
            },
            axis_start: Vec2::new(0.0, 0.0),
            axis_end: Vec2::new(10.0, 0.0),
            start_control: 3,
            middle_control: 4,
            end_control: 5,
        });
    }

    #[test]
    fn current_q1s_roundtrip_preserves_nonempty_rig_deformer() {
        let mut project = legacy_project();
        add_test_rig(&mut project);
        add_test_bend_deformer(&mut project);
        let bytes = write(&project).expect("write deformer q1s");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        assert_eq!(
            parse(&bytes).expect("parse deformer q1s"),
            with_scene_table(&project)
        );
    }

    #[test]
    fn q1s_v16_rejects_deformers_instead_of_dropping_them() {
        let mut project = legacy_project();
        add_test_rig(&mut project);
        add_test_bend_deformer(&mut project);
        assert_eq!(
            write_version(&project, Q1S_VERSION_RIG_PRO).expect_err("v16 cannot store deformers"),
            Error::Validation("q1s v16 cannot store rig deformers")
        );
    }

    fn add_test_pose_variant_features(project: &mut ProjectV2) {
        let rig = project
            .assets
            .iter_mut()
            .find_map(|asset| match asset {
                Asset::Rig(rig) => Some(rig),
                _ => None,
            })
            .expect("rig");
        rig.controls.push(RigControl {
            control_id: 3,
            name: "pose source".into(),
            kind: RigControlKind::Slider,
            target_node: None,
            rest_x: 0.0,
            rest_y: 0.0,
            rest_value: 0.0,
            min_value: 0.0,
            max_value: 1.0,
            public_in_simple: true,
        });
        rig.pose_drivers.push(RigPoseDriver {
            driver_id: 1,
            source_control: 3,
            pose_id: 1,
            source_min: 0.0,
            source_max: 1.0,
            weight_min: 0.1,
            weight_max: 0.9,
            mode: RigPoseBlendMode::Additive,
        });
        rig.mirror_pairs.push(RigMirrorPair {
            left: RigPropertyRef::NodeRotation(1),
            right: RigPropertyRef::NodeRotation(2),
            multiplier: -1.0,
            offset: 0.25,
        });
        rig.variants.push(RigVariantSet {
            variant_id: 1,
            name: "mouth".into(),
            instance_id: 1,
            source_control: 3,
            choices: vec![
                RigVariantChoice {
                    name: "rest".into(),
                    target: Target::Asset(1),
                },
                RigVariantChoice {
                    name: "alt".into(),
                    target: Target::Asset(1),
                },
            ],
        });
    }

    #[test]
    fn current_q1s_roundtrip_preserves_pose_drivers_mirror_pairs_and_variants() {
        let mut project = legacy_project();
        add_test_rig(&mut project);
        add_test_pose_variant_features(&mut project);
        let bytes = write(&project).expect("write v18 rig extensions");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        assert_eq!(
            parse(&bytes).expect("parse current rig extensions"),
            with_scene_table(&project)
        );
    }

    #[test]
    fn current_q1s_roundtrip_preserves_audio_clip_gain_and_mute() {
        let mut project = legacy_project();
        project.q0rgs[0].layers[0].placements[0].fx.audio_gain = 0.375;
        project.q0rgs[0].layers[0].placements[0].fx.audio_muted = true;
        let bytes = write(&project).expect("write audio clip fx");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        assert_eq!(
            parse(&bytes).expect("parse audio clip fx"),
            with_scene_table(&project)
        );
    }

    #[test]
    fn current_q1s_roundtrip_preserves_timeline_audio_clip() {
        let mut project = legacy_project();
        project.meta.fps = 24;
        project.assets = vec![Asset::Q0v(Q0vAsset {
            asset_id: 77,
            bytes: (test_audio_q0v_bytes()).into(),
        })];
        project.q0rgs[0].frame_count = 20;
        project.q0rgs[0].layers[0].placements.clear();
        project.q0rgs[0].layers[0].explicit_keyframes.clear();
        project.audio_clips.push(AudioClip {
            q0rg_id: 1,
            layer_id: 1,
            start_frame: 3,
            asset_id: 77,
            gain: 0.375,
            muted: true,
            ..Default::default()
        });

        let bytes = write(&project).expect("write timeline audio q1s");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        let parsed = parse(&bytes).expect("parse timeline audio q1s");
        assert_eq!(parsed, with_scene_table(&project));
        assert_eq!(parsed.audio_clips, project.audio_clips);
    }

    #[test]
    fn q1s_v19_remains_readable_without_timeline_audio_section() {
        let mut project = legacy_project();
        let bytes =
            write_version(&project, Q1S_VERSION_AUDIO_CLIP_FX).expect("write q1s v19 fixture");
        let parsed = parse(&bytes).expect("parse q1s v19 fixture");
        assert_eq!(parsed, project);
        assert!(parsed.audio_clips.is_empty());

        project.assets = vec![Asset::Q0v(Q0vAsset {
            asset_id: 77,
            bytes: (test_audio_q0v_bytes()).into(),
        })];
        project.q0rgs[0].frame_count = 20;
        project.q0rgs[0].layers[0].placements.clear();
        project.q0rgs[0].layers[0].explicit_keyframes.clear();
        project.audio_clips.push(AudioClip {
            q0rg_id: 1,
            layer_id: 1,
            start_frame: 0,
            asset_id: 77,
            gain: 1.0,
            muted: false,
            ..Default::default()
        });
        assert_eq!(
            write_version(&project, Q1S_VERSION_AUDIO_CLIP_FX)
                .expect_err("q1s v19 must reject timeline audio clips"),
            Error::Validation("q1s v19 cannot store timeline audio clips")
        );
    }

    #[test]
    fn q1s_v18_rejects_audio_clip_fx_instead_of_dropping_them() {
        let mut project = legacy_project();
        project.q0rgs[0].layers[0].placements[0].fx.audio_gain = 0.5;
        assert_eq!(
            write_version(&project, Q1S_VERSION_RIG_POSE_VARIANTS)
                .expect_err("v18 must reject audio clip fx"),
            Error::Validation("q1s v18 cannot store audio clip gain or mute")
        );
    }

    #[test]
    fn q1s_v18_remains_readable_with_default_audio_clip_fx() {
        let project = legacy_project();
        let bytes = write_version(&project, Q1S_VERSION_RIG_POSE_VARIANTS).expect("write q1s v18");
        let parsed = parse(&bytes).expect("parse q1s v18");
        assert_eq!(parsed, project);
        let fx = parsed.q0rgs[0].layers[0].placements[0].fx;
        assert_eq!(fx.audio_gain, 1.0);
        assert!(!fx.audio_muted);
    }

    #[test]
    fn q1s_v17_rejects_pose_variant_features_instead_of_dropping_them() {
        let mut project = legacy_project();
        add_test_rig(&mut project);
        add_test_pose_variant_features(&mut project);
        assert_eq!(
            write_version(&project, Q1S_VERSION_RIG_DEFORMERS)
                .expect_err("v17 must reject phase h"),
            Error::Validation("q1s v17 cannot store pose drivers, mirror pairs or variants")
        );
    }

    #[test]
    fn variant_q0rg_choice_participates_in_cycle_validation() {
        let mut project = legacy_project();
        project.q0rgs.push(Q0rg {
            q0rg_id: 2,
            name: "child".into(),
            frame_count: 1,
            script: String::new(),
            layers: vec![Layer {
                layer_id: 2,
                timeline_frame_count: None,
                name: "child".into(),
                explicit_keyframes: vec![0],
                placements: Vec::new(),
            }],
        });
        project.q0rgs[1].layers[0].push_placement(Placement {
            pivot: None,
            instance_id: 99,
            frame: 0,
            target: Target::Q0rg(1),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx: Default::default(),
        });
        add_test_rig(&mut project);
        let rig = project
            .assets
            .iter_mut()
            .find_map(|asset| match asset {
                Asset::Rig(rig) => Some(rig),
                _ => None,
            })
            .unwrap();
        rig.variants.push(RigVariantSet {
            variant_id: 1,
            name: "cycle".into(),
            instance_id: 1,
            source_control: 2,
            choices: vec![RigVariantChoice {
                name: "child".into(),
                target: Target::Q0rg(2),
            }],
        });
        assert_eq!(
            validate(&project).expect_err("variant cycle must reject"),
            Error::Validation("q0rg cycle detected")
        );
    }

    #[test]
    fn current_q1s_roundtrip_preserves_project_runtime_metadata() {
        let mut project = legacy_project();
        project.q0rgs[0].layers[0].placements[0].instance_id = 42;
        project.runtime.project_graph.nodes = vec![
            ProjectDependencyNode {
                node_id: 1,
                parent_node_id: None,
                alias: "logic".into(),
                kind: ProjectDependencyKind::Q0lang,
                source: ProjectDependencySource::External("scripts/logic.q0l".into()),
            },
            ProjectDependencyNode {
                node_id: 2,
                parent_node_id: Some(1),
                alias: "ui".into(),
                kind: ProjectDependencyKind::Movie,
                source: ProjectDependencySource::Embedded(vec![1, 2, 3, 4]),
            },
        ];
        project.runtime.frame_scripts.push(FrameScript {
            q0rg_id: 1,
            layer_id: 1,
            frame: 0,
            source: "gostop! 0\n".into(),
        });
        project
            .runtime
            .instance_names
            .insert(InstanceKey::new(1, 42), "hero".into());

        let bytes = write(&project).expect("write project runtime q1s");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        assert_eq!(
            parse(&bytes).expect("parse project runtime q1s"),
            with_scene_table(&project)
        );
    }

    #[test]
    fn q1s_v20_remains_readable_with_empty_project_runtime_metadata() {
        let project = legacy_project();
        let bytes = write_version(&project, Q1S_VERSION_AUDIO_TIMELINE_CLIPS)
            .expect("write q1s v20 fixture");
        let parsed = parse(&bytes).expect("parse q1s v20 fixture");
        assert_eq!(parsed, project);
        assert_eq!(parsed.runtime, ProjectRuntimeData::default());
    }

    #[test]
    fn frame_labels_roundtrip_deterministically_and_are_scoped_to_symbols() {
        let mut project = legacy_project();
        let mut child = project.q0rgs[0].clone();
        child.q0rg_id = 2;
        project.q0rgs.push(child);
        project
            .runtime
            .frame_labels
            .insert(FrameLabelKey::new(1, 0), "intro".into());
        project
            .runtime
            .frame_labels
            .insert(FrameLabelKey::new(1, 1), "конец сцены".into());
        project
            .runtime
            .frame_labels
            .insert(FrameLabelKey::new(2, 1), "intro".into());
        let bytes = write(&project).unwrap();
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        let decoded = parse(&bytes).unwrap();
        assert_eq!(decoded, with_scene_table(&project));
        assert_eq!(write(&decoded).unwrap(), bytes);
        assert_eq!(decoded.runtime.resolve_frame_label(1, "intro"), Some(0));
        assert_eq!(decoded.runtime.resolve_frame_label(2, "intro"), Some(1));
        assert_eq!(decoded.runtime.resolve_frame_label(2, "конец сцены"), None);
        assert_eq!(decoded.runtime.resolve_frame_label(1, "Intro"), None);
        assert!(write_version(&project, Q1S_VERSION_PROJECT_RUNTIME).is_err());
    }

    #[test]
    fn q1s_v21_migrates_to_empty_labels_without_losing_frame_code() {
        let mut project = legacy_project();
        project.runtime.frame_scripts.push(FrameScript {
            q0rg_id: 1,
            layer_id: 1,
            frame: 1,
            source: "gostop! 1".into(),
        });
        let legacy = write_version(&project, Q1S_VERSION_PROJECT_RUNTIME).unwrap();
        let decoded = parse(&legacy).unwrap();
        assert_eq!(decoded, project);
        assert!(decoded.runtime.frame_labels.is_empty());
        assert_eq!(
            parse(&write(&decoded).unwrap()).unwrap(),
            with_scene_table(&project)
        );
    }

    #[test]
    fn q1s_v22_migrates_to_identity_camera_and_rejects_camera_downgrade() {
        let mut project = legacy_project();
        project
            .runtime
            .frame_labels
            .insert(FrameLabelKey::new(1, 0), "start".into());
        let legacy = write_version(&project, Q1S_VERSION_FRAME_LABELS).unwrap();
        let decoded = parse(&legacy).unwrap();
        assert_eq!(decoded.runtime.camera, CameraTrack::default());
        assert_eq!(decoded.runtime.frame_labels, project.runtime.frame_labels);
        assert_eq!(decoded.camera_affine_at(0), Affine::IDENTITY);

        project.runtime.camera.enabled = true;
        project.runtime.camera.keys.push(CameraKey {
            frame: 0,
            state: project.default_camera_state(),
            tween: Tween::None,
        });
        assert_eq!(
            write_version(&project, Q1S_VERSION_FRAME_LABELS),
            Err(Error::Validation(
                "q1s v22 and earlier cannot store camera animation"
            ))
        );
    }

    #[test]
    fn frame_label_validation_rejects_duplicates_invalid_names_and_destinations() {
        let mut project = legacy_project();
        project
            .runtime
            .frame_labels
            .insert(FrameLabelKey::new(1, 0), "intro".into());
        project
            .runtime
            .frame_labels
            .insert(FrameLabelKey::new(1, 1), "intro".into());
        assert_eq!(
            validate(&project),
            Err(Error::Validation(
                "frame label names must be unique within a q0rg"
            ))
        );
        for (key, label, expected) in [
            (
                FrameLabelKey::new(99, 0),
                "intro",
                "frame label references a missing q0rg",
            ),
            (
                FrameLabelKey::new(1, 2),
                "intro",
                "frame label is outside the q0rg timeline",
            ),
            (
                FrameLabelKey::new(1, 0),
                "",
                "frame label must be non-empty, trimmed, and contain no control characters",
            ),
            (
                FrameLabelKey::new(1, 0),
                " intro",
                "frame label must be non-empty, trimmed, and contain no control characters",
            ),
            (
                FrameLabelKey::new(1, 0),
                "line\nbreak",
                "frame label must be non-empty, trimmed, and contain no control characters",
            ),
        ] {
            project.runtime.frame_labels.clear();
            project.runtime.frame_labels.insert(key, label.into());
            assert_eq!(validate(&project), Err(Error::Validation(expected)));
        }
    }

    #[test]
    fn duplicate_frame_label_entries_on_wire_are_rejected() {
        // Keep this fixture at v22, where frame labels are the final wire block.
        // v23 appends camera data after them.
        let mut bytes = write_version(&legacy_project(), Q1S_VERSION_FRAME_LABELS).unwrap();
        bytes.truncate(bytes.len() - 2); // Replace the empty label block.
        bytes.extend_from_slice(&2_u16.to_le_bytes());
        for name in ["first", "second"] {
            bytes.extend_from_slice(&1_u16.to_le_bytes());
            bytes.extend_from_slice(&0_u16.to_le_bytes());
            write_string_u16(&mut bytes, name).unwrap();
        }
        assert_eq!(
            parse(&bytes),
            Err(Error::Validation("duplicate frame label entry"))
        );
    }

    #[test]
    fn fill_gradient_roundtrip_preserves_alpha_and_rejects_v25_downgrade() {
        let mut project = legacy_project();
        let Asset::Vector(vector) = &mut project.assets[0] else {
            panic!("legacy fixture vector")
        };
        vector.fill = Some(Rgba {
            r: 10,
            g: 20,
            b: 30,
            a: 255,
        });
        vector.stroke = None;
        project.asset_appearances.insert(
            1,
            VectorAppearance {
                material: VectorMaterial::Solid,
                erase_mask: Vec::new(),
                material_source: Vec::new(),
                clip_mask: Vec::new(),
                field_transform: Affine::IDENTITY,
                fill_gradient: Some(GradientFill {
                    kind: GradientKind::Linear,
                    stops: vec![
                        GradientStop {
                            position: 0.0,
                            color: Rgba {
                                r: 12,
                                g: 34,
                                b: 56,
                                a: 0,
                            },
                        },
                        GradientStop {
                            position: 0.4,
                            color: Rgba {
                                r: 100,
                                g: 110,
                                b: 120,
                                a: 128,
                            },
                        },
                        GradientStop {
                            position: 1.0,
                            color: Rgba {
                                r: 220,
                                g: 230,
                                b: 240,
                                a: 255,
                            },
                        },
                    ],
                    transform: Affine {
                        a11: 30.0,
                        a12: 3.0,
                        a21: -1.0,
                        a22: 20.0,
                        tx: 8.0,
                        ty: 9.0,
                    },
                }),
            },
        );
        let bytes = write(&project).expect("write gradient q1s");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        assert_eq!(
            parse(&bytes).expect("parse gradient q1s"),
            with_scene_table(&project)
        );
        assert_eq!(
            write_version(&project, Q1S_VERSION_Q0RG_PLAYBACK),
            Err(Error::Validation(
                "legacy q1s versions cannot store vector fill gradients"
            ))
        );
    }

    #[test]
    fn current_q1s_roundtrip_preserves_anisotropic_blur_and_glow() {
        let mut project = legacy_project();
        project.q0rgs[0].layers[0].placements[0].fx = PlacementFx {
            blur: Some(BlurFx {
                radius_x: 16.0,
                radius_y: 0.0,
                quality: 3,
            }),
            glow: Some(GlowFx {
                color: Rgba {
                    r: 255,
                    g: 204,
                    b: 51,
                    a: 255,
                },
                radius_x: 2.0,
                radius_y: 7.0,
                strength: 1.0,
                quality: 3,
            }),
            ..PlacementFx::default()
        };
        let bytes = write(&project).expect("write anisotropic fx");
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            Q1S_VERSION_LAYER_FRAME_COUNTS
        );
        assert_eq!(
            parse(&bytes).expect("parse anisotropic fx"),
            with_scene_table(&project)
        );
    }

    #[test]
    fn q1s_v26_keeps_isotropic_fx_and_rejects_anisotropic_fx() {
        let mut isotropic = legacy_project();
        isotropic.q0rgs[0].layers[0].placements[0].fx = PlacementFx {
            blur: Some(BlurFx {
                radius_x: 4.0,
                radius_y: 4.0,
                quality: 3,
            }),
            glow: Some(GlowFx {
                color: Rgba {
                    r: 255,
                    g: 0,
                    b: 0,
                    a: 200,
                },
                radius_x: 8.0,
                radius_y: 8.0,
                strength: 1.25,
                quality: 3,
            }),
            ..PlacementFx::default()
        };
        let bytes = write_version(&isotropic, Q1S_VERSION_FILL_GRADIENTS)
            .expect("q1s v26 must retain old isotropic placement fx wire format");
        assert_eq!(
            parse(&bytes).expect("parse q1s v26 isotropic fx"),
            isotropic
        );

        let mut anisotropic = isotropic;
        anisotropic.q0rgs[0].layers[0].placements[0]
            .fx
            .blur
            .as_mut()
            .unwrap()
            .radius_y = 1.0;
        assert_eq!(
            write_version(&anisotropic, Q1S_VERSION_FILL_GRADIENTS),
            Err(Error::Validation(
                "q1s v26 and earlier cannot store anisotropic blur/glow or filter quality"
            ))
        );
    }

    #[test]
    fn gradient_sampling_interpolates_rgba_for_linear_and_radial_space() {
        let stops = vec![
            GradientStop {
                position: 0.0,
                color: Rgba {
                    r: 0,
                    g: 20,
                    b: 40,
                    a: 0,
                },
            },
            GradientStop {
                position: 1.0,
                color: Rgba {
                    r: 200,
                    g: 220,
                    b: 240,
                    a: 200,
                },
            },
        ];
        let linear = GradientFill {
            kind: GradientKind::Linear,
            stops: stops.clone(),
            transform: Affine::IDENTITY,
        };
        assert_eq!(
            linear.sample(Vec2::new(0.0, 0.0)),
            Rgba {
                r: 100,
                g: 120,
                b: 140,
                a: 100
            }
        );
        let radial = GradientFill {
            kind: GradientKind::Radial,
            stops,
            transform: Affine::IDENTITY,
        };
        assert_eq!(
            radial.sample(Vec2::new(0.5, 0.0)),
            Rgba {
                r: 100,
                g: 120,
                b: 140,
                a: 100
            }
        );
        assert_eq!(radial.sample(Vec2::new(0.0, 0.0)).a, 0);
        assert_eq!(radial.sample(Vec2::new(2.0, 0.0)).a, 200);
    }

    #[test]
    fn project_runtime_validation_rejects_dependency_cycles_and_duplicate_aliases() {
        let mut project = legacy_project();
        project.runtime.project_graph.nodes = vec![
            ProjectDependencyNode {
                node_id: 1,
                parent_node_id: Some(2),
                alias: "a".into(),
                kind: ProjectDependencyKind::Q0lang,
                source: ProjectDependencySource::External("a.q0l".into()),
            },
            ProjectDependencyNode {
                node_id: 2,
                parent_node_id: Some(1),
                alias: "b".into(),
                kind: ProjectDependencyKind::Movie,
                source: ProjectDependencySource::External("b.q0s".into()),
            },
        ];
        assert_eq!(
            validate(&project).expect_err("dependency cycle must fail"),
            Error::Validation("project dependency cycle detected")
        );

        project.runtime.project_graph.nodes = vec![
            ProjectDependencyNode {
                node_id: 1,
                parent_node_id: None,
                alias: "same".into(),
                kind: ProjectDependencyKind::Q0lang,
                source: ProjectDependencySource::External("a.q0l".into()),
            },
            ProjectDependencyNode {
                node_id: 2,
                parent_node_id: None,
                alias: "same".into(),
                kind: ProjectDependencyKind::Movie,
                source: ProjectDependencySource::External("b.q0s".into()),
            },
        ];
        assert_eq!(
            validate(&project).expect_err("duplicate sibling alias must fail"),
            Error::Validation("project dependency aliases must be unique among siblings")
        );
    }

    #[test]
    fn identical_videos_end_up_sharing_one_buffer() {
        let video = |asset_id: u16, bytes: &[u8]| {
            Asset::Q0v(Q0vAsset {
                asset_id,
                bytes: Arc::new(bytes.to_vec()),
            })
        };
        let mut project = legacy_project();
        project.assets = vec![
            video(1, b"clip"),
            video(2, b"clip"),
            video(3, b"other clip"),
            video(4, b"clip"),
        ];
        assert_eq!(share_identical_media(&mut project), 2);
        let buffers: Vec<Arc<Vec<u8>>> = project
            .assets
            .iter()
            .map(|asset| match asset {
                Asset::Q0v(video) => Arc::clone(&video.bytes),
                _ => unreachable!(),
            })
            .collect();
        assert!(Arc::ptr_eq(&buffers[0], &buffers[1]));
        assert!(Arc::ptr_eq(&buffers[0], &buffers[3]));
        assert!(!Arc::ptr_eq(&buffers[0], &buffers[2]));
        assert_eq!(buffers[2].as_slice(), b"other clip");
        assert_eq!(share_identical_media(&mut project), 0, "already shared");
    }

    #[test]
    fn wide_placement_counts_roundtrip_in_q1s_and_q0s() {
        let mut project = legacy_project();
        project.q0rgs[0].frame_count = 700;
        let count = usize::from(u16::MAX) + 123;
        let template = Placement {
            pivot: None,
            instance_id: 0,
            frame: 0,
            target: Target::Asset(1),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx: PlacementFx::default(),
        };
        let layer = &mut project.q0rgs[0].layers[0];
        layer.explicit_keyframes = (0..700).collect();
        layer.placements = (0..count)
            .map(|i| Placement {
                frame: (i % 700) as u16,
                transform: Transform2D {
                    tx: i as f32,
                    ..Transform2D::IDENTITY
                },
                ..template
            })
            .collect();

        // Explicit legacy version still reports u16 overflow.
        assert_eq!(
            write_version(&project, Q1S_VERSION_OUTLINE_FX),
            Err(Error::Overflow("placement count exceeds u16"))
        );

        // Unpacked .q1s upgrades automatically to v52 and roundtrips.
        let unpacked = write(&project).expect("unpacked q1s with >u16::MAX placements");
        assert_eq!(
            u16::from_le_bytes([unpacked[4], unpacked[5]]),
            Q1S_VERSION_WIDE_PLACEMENT_COUNTS
        );
        let parsed = parse(&unpacked).expect("parse unpacked v52 q1s");
        assert_eq!(parsed.q0rgs[0].layers[0].placements.len(), count);
        assert_eq!(parsed.q0rgs[0].layers[0].placements[0].frame, 0);
        assert_eq!(parsed.q0rgs[0].layers[0].placements[count - 1].frame, 699);

        // Packed .q1s and .q0s roundtrip the full count as well.
        let packed = write_packed(&project).expect("packed q1s with >u16::MAX placements");
        let parsed_packed = parse(&packed).expect("parse packed v52 q1s");
        assert_eq!(parsed_packed.q0rgs[0].layers[0].placements.len(), count);

        let q0s = crate::q0s_v2::write_q0s_v2_with_level(&project, 1)
            .expect("q0s with >u16::MAX placements");
        let parsed_q0s = crate::q0s_v2::parse_q0s_v2(&q0s).expect("parse v52 q0s");
        assert_eq!(parsed_q0s.q0rgs[0].layers[0].placements.len(), count);
    }
}

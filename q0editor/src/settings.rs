//! Persistent editor settings: theme, drawing defaults, and script editor options.
//! One JSON blob in `<config>/q0editor/settings.json`. Failures are
//! non-fatal: we fall back to `Default::default()` rather than crash on
//! a malformed file.
//!
//! The `Theme` half mirrors q0player's so the two apps look like
//! siblings; `.q7s` files saved from either app load in the other.

use std::path::{Path, PathBuf};

use base64::Engine as _;
use egui::{Color32, Rounding, Stroke};
use q0theme::{BuiltinTheme, BUILTIN_THEMES, Q0S_SIGNATURE_ID};
use serde::{Deserialize, Serialize};

use crate::advanced_brush::{AdvancedBrushSettings, BrushMode};
use crate::brush::{BrushNib, BrushSettings};
use crate::easing::EasingPreset;
use crate::hotkeys::HotkeySettings;
use crate::l10n::Language;
use q0s_format::geom::{CapShape, JoinShape};
use q0s_format::v2::Rgba;

const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;
const MAX_THEME_BYTES: u64 = 96 * 1024 * 1024;
const MAX_THEME_BACKDROP_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ColorRgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl ColorRgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
    pub fn to_color32(self) -> Color32 {
        Color32::from_rgb(self.r, self.g, self.b)
    }
    pub fn from_color32(c: Color32) -> Self {
        Self {
            r: c.r(),
            g: c.g(),
            b: c.b(),
        }
    }
}

impl From<q0theme::Rgb> for ColorRgb {
    fn from(value: q0theme::Rgb) -> Self {
        Self::new(value.r, value.g, value.b)
    }
}

pub(crate) fn blend(a: ColorRgb, b: ColorRgb, t: f32) -> ColorRgb {
    let mix = |x: u8, y: u8| {
        (x as f32 + (y as f32 - x as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    ColorRgb::new(mix(a.r, b.r), mix(a.g, b.g), mix(a.b, b.b))
}

fn scale(c: ColorRgb, k: f32) -> ColorRgb {
    let m = |x: u8| (x as f32 * k).round().clamp(0.0, 255.0) as u8;
    ColorRgb::new(m(c.r), m(c.g), m(c.b))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Theme {
    // ----- Base widget palette -----
    pub accent: ColorRgb,
    pub panel: ColorRgb,
    pub window: ColorRgb,
    pub deep_bg: ColorRgb,
    pub text: ColorRgb,
    pub text_dim: ColorRgb,
    pub stroke_dark: ColorRgb,

    // ----- Stage area outside the paper (and the paper border / shadow) -----
    // The stage paper itself is always white — it's the user's drawing
    // canvas, not chrome, so we don't expose it as a theme colour.
    /// Colour of the canvas behind the stage paper — what shows in the
    /// margins around the stage when the window is bigger than the
    /// content. Default matches Flash CS3 dark grey.
    #[serde(default = "default_canvas_bg")]
    pub canvas_bg: ColorRgb,
    /// Optional image behind the stage. The path is local settings state;
    /// q7s packages embed the image bytes so themes can be shared.
    #[serde(default)]
    pub canvas_background_image: Option<PathBuf>,
    #[serde(default)]
    pub canvas_background_darkening: u8,
    #[serde(default = "default_stage_border")]
    pub stage_border: ColorRgb,
    /// Overlay used outside the current symbol bounds while editing inside a q0rg.
    /// Stored in .q7s so custom themes control the edit-in-place atmosphere.
    #[serde(default = "default_symbol_edit_mask")]
    pub symbol_edit_mask: ColorRgb,
    /// Light half of the adaptive Library preview background.
    #[serde(default = "default_library_preview_light")]
    pub library_preview_light: ColorRgb,
    /// Dark half of the adaptive Library preview background.
    #[serde(default = "default_library_preview_dark")]
    pub library_preview_dark: ColorRgb,

    // ----- Timeline -----
    /// Per-row separators / very faint vertical grid below the header.
    #[serde(default = "default_timeline_grid")]
    pub timeline_grid: ColorRgb,
    /// Brighter every-5th-frame vertical grid line.
    #[serde(default = "default_timeline_grid_5")]
    pub timeline_grid_5: ColorRgb,
    /// Header strip at the top of the timeline (frame numbers row).
    #[serde(default = "default_timeline_header")]
    pub timeline_header: ColorRgb,
    /// Timeline playhead line. Built-in themes derive it from their accent.
    #[serde(default = "default_playhead")]
    pub playhead: ColorRgb,
    /// Black dot drawn on a keyframe cell.
    #[serde(default = "default_keyframe")]
    pub keyframe: ColorRgb,
    /// Static-span fill (Tween::None hold cells).
    #[serde(default = "default_extension")]
    pub extension: ColorRgb,
    /// Same as `extension` but for the *current* layer — slightly
    /// distinct so the user sees which row the next op lands on.
    #[serde(default = "default_extension_active")]
    pub extension_active: ColorRgb,
    /// Motion-tween fill behind the cells.
    #[serde(default = "default_tween_fill")]
    pub tween_fill: ColorRgb,
    /// Motion-tween direction arrow drawn over the tween fill.
    #[serde(default = "default_tween_arrow")]
    pub tween_arrow: ColorRgb,
    /// Shape-tween fill and arrow. Themes saved before shape tweens existed
    /// have neither; they get a green matched to their motion-tween colours
    /// (see `shape_tween_fill()`) until the user picks their own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape_tween_fill: Option<ColorRgb>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape_tween_arrow: Option<ColorRgb>,
    /// Empty-but-inside-frame_count cell colour (mid grey).
    #[serde(default = "default_empty_inside")]
    pub empty_inside: ColorRgb,
    #[serde(default = "default_empty_inside_active")]
    pub empty_inside_active: ColorRgb,
    /// Beyond-frame_count cells (very dark).
    #[serde(default = "default_empty_beyond")]
    pub empty_beyond: ColorRgb,
    /// Every 5th beyond-frame_count cell — slightly brighter.
    #[serde(default = "default_empty_beyond_5")]
    pub empty_beyond_5: ColorRgb,

    // ----- Onion-skin tints -----
    /// Past-frame ghost tint (cool / blue side by default).
    #[serde(default = "default_onion_past")]
    pub onion_past: ColorRgb,
    /// Future-frame ghost tint (warm / orange side by default).
    #[serde(default = "default_onion_future")]
    pub onion_future: ColorRgb,

    // ----- q0lang editor syntax palette -----
    // The script editor renders source with a real tokenizer; each token
    // class picks its colour from these fields so the entire q0lang
    // editor recolours when the user picks a new theme preset (or saves
    // a custom one to .q7s). All defaults are tuned to read against the
    // CS3-dark base; the `with_timeline_from_base` recompute also rebuilds
    // them whenever a preset is applied.
    #[serde(default = "default_syntax_keyword")]
    pub syntax_keyword: ColorRgb,
    #[serde(default = "default_syntax_builtin")]
    pub syntax_builtin: ColorRgb,
    #[serde(default = "default_syntax_string")]
    pub syntax_string: ColorRgb,
    #[serde(default = "default_syntax_number")]
    pub syntax_number: ColorRgb,
    #[serde(default = "default_syntax_comment")]
    pub syntax_comment: ColorRgb,
    #[serde(default = "default_syntax_operator")]
    pub syntax_operator: ColorRgb,
    #[serde(default = "default_syntax_identifier")]
    pub syntax_identifier: ColorRgb,
    #[serde(default = "default_syntax_signal")]
    pub syntax_signal: ColorRgb,
    /// Gutter (line number column) background.
    #[serde(default = "default_syntax_gutter_bg")]
    pub syntax_gutter_bg: ColorRgb,
    /// Gutter line-number text colour.
    #[serde(default = "default_syntax_gutter_fg")]
    pub syntax_gutter_fg: ColorRgb,
    /// Highlight tint for the line the cursor is on.
    #[serde(default = "default_syntax_current_line")]
    pub syntax_current_line: ColorRgb,

    // ----- Chrome gradients -----
    /// Gradients for bars, panels, hovered buttons and the selection. None
    /// follows the base colours above; editing any stop pins them all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gradients: Option<ThemeGradients>,

    // ----- Mouse pointers -----
    /// The colours of the editor's own pointers. None follows the base
    /// colours above; editing any of them pins them all. q0player has no
    /// pointers of its own and skips them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursors: Option<CursorColors>,

    // ----- UI Typography & Style Packs (saved in .q7s) -----
    /// Installed system font family used across the entire UI (`None` = built-in).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_font: Option<String>,
    /// Base UI font size in points (`None` = 13 pt default, clamped 10..=22).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_font_size: Option<u8>,
    /// Overall chrome architecture pack (tabs, section headers, bevels, controls).
    #[serde(default)]
    pub ui_style: UiStyle,
    /// Ornament in the free space at the end of tab strips.
    #[serde(default)]
    pub surface_style: SurfaceStyle,
    /// Timeline visual pack (cells, spans, keyframe markers, playhead cap).
    #[serde(default)]
    pub timeline_style: TimelineStyle,
    /// Toolbar layout pack (adaptive, Flash 2-column dock, framed trays, compact, labeled, pills).
    #[serde(default)]
    pub toolbar_style: ToolbarStyle,
    /// Stage pasteboard and border treatment.
    #[serde(default)]
    pub stage_style: StageStyle,
    /// Workspace spacing and control density.
    #[serde(default)]
    pub ui_density: UiDensity,
    /// Panel, dock splitter and widget border emphasis.
    #[serde(default)]
    pub panel_borders: PanelBorders,
    /// Corner shape override for buttons, tabs and inputs.
    #[serde(default)]
    pub control_shape: ControlShape,
}

/// Overall UI chrome architecture pack, persisted in `.q7s`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum UiStyle {
    #[default]
    Modern,
    ClassicFlash,
    ProStudio,
    RetroBevel,
    MinimalFlat,
    GlassSoft,
    Industrial,
}

impl UiStyle {
    pub const ALL: [Self; 7] = [
        Self::Modern,
        Self::ClassicFlash,
        Self::ProStudio,
        Self::RetroBevel,
        Self::MinimalFlat,
        Self::GlassSoft,
        Self::Industrial,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Modern => "Modern",
            Self::ClassicFlash => "Classic Flash",
            Self::ProStudio => "Pro Studio",
            Self::RetroBevel => "Retro Bevel",
            Self::MinimalFlat => "Minimal Flat",
            Self::GlassSoft => "Soft Glass",
            Self::Industrial => "Industrial",
        }
    }

    pub const fn hint(self) -> &'static str {
        match self {
            Self::Modern => "Soft modern chrome with accent tab glow and vertical section ticks.",
            Self::ClassicFlash => "Flash 8 / CS3-CS6 style: beveled controls, framed header strips, overlapping folder tabs and sunken pressed tools.",
            Self::ProStudio => "Strict Animate CC / studio look: flush segmented tabs, crisp hairline dividers and recessed input wells.",
            Self::RetroBevel => "Chiselled Macromedia MX / classic 3D double-bevel frames, bold accent title bars and sharp shadows.",
            Self::MinimalFlat => "Ultra-clean Swiss flat surfaces with crisp accent underline tabs and zero visual clutter.",
            Self::GlassSoft => "Floating rounded glass tabs, luminous specular top rims and soft ambient depth.",
            Self::Industrial => "Hardware broadcast console look: recessed keycaps, glowing top LED strips and bracketed headers.",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SurfaceStyle {
    #[default]
    Auto,
    Palette,
    Paper,
    Blueprint,
    Aurora,
    Arcade,
}

impl SurfaceStyle {
    pub const ALL: [Self; 6] = [
        Self::Auto,
        Self::Palette,
        Self::Paper,
        Self::Blueprint,
        Self::Aurora,
        Self::Arcade,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Palette => "Plain",
            Self::Paper => "Paper",
            Self::Blueprint => "Blueprint",
            Self::Aurora => "Aurora",
            Self::Arcade => "Arcade",
        }
    }

    pub const fn hint(self) -> &'static str {
        match self {
            Self::Auto => "Follows the chrome and timeline style.",
            Self::Palette => "Leave the end of the tab strip empty.",
            Self::Paper => "Two ruled lines and a margin mark.",
            Self::Blueprint => "Fine drafting marks along a baseline.",
            Self::Aurora => "A pair of flowing lines.",
            Self::Arcade => "A stepped pixel pattern.",
        }
    }
}

/// Timeline visual architecture pack, persisted in `.q7s`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TimelineStyle {
    #[default]
    Modern,
    ClassicFlash,
    StudioBars,
    CelSheet,
    Filmstrip,
    BlenderDope,
    RetroMX,
    NeonWire,
}

impl TimelineStyle {
    pub const ALL: [Self; 8] = [
        Self::Modern,
        Self::ClassicFlash,
        Self::StudioBars,
        Self::CelSheet,
        Self::Filmstrip,
        Self::BlenderDope,
        Self::RetroMX,
        Self::NeonWire,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Modern => "Modern",
            Self::ClassicFlash => "Classic Flash",
            Self::StudioBars => "Studio Bars",
            Self::CelSheet => "Cel Sheet",
            Self::Filmstrip => "Filmstrip",
            Self::BlenderDope => "Dope Sheet",
            Self::RetroMX => "Retro MX",
            Self::NeonWire => "Neon Wire",
        }
    }

    pub const fn hint(self) -> &'static str {
        match self {
            Self::Modern => "Softly shaded frame blocks, glossy keyframe dots and pill playhead.",
            Self::ClassicFlash => "Strict Flash cells: crisp square frames, hollow end-of-span box, wide boxy shield playhead and classic bold tween arrows.",
            Self::StudioBars => "Clean studio track bars with diamond keyframe markers and a crisp needle playhead.",
            Self::CelSheet => "Traditional animation X-sheet look: framed exposure cells, square cel key badges and a pennant gate playhead.",
            Self::Filmstrip => "35mm NLE filmstrip clips with perforated sprocket edges, ringed frame pips and a trapezoidal playhead.",
            Self::BlenderDope => "Minimal horizontal hold rails with bold jewel diamond keys that stay easy to scan across dozens of layers.",
            Self::RetroMX => "Macromedia MX 2004 chiselled 3D beveled frame cells, recessed end boxes and a classic beveled playhead cap.",
            Self::NeonWire => "High-contrast wireframe spans with glowing accent top rails, reticle key markers and a luminous HUD beam.",
        }
    }
}

/// Toolbar layout and housing pack, persisted in `.q7s`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ToolbarStyle {
    #[default]
    Auto,
    ClassicTwoColumn,
    FramedRack,
    CompactStrip,
    LabeledDock,
    FloatingPills,
}

impl ToolbarStyle {
    pub const ALL: [Self; 6] = [
        Self::Auto,
        Self::ClassicTwoColumn,
        Self::FramedRack,
        Self::CompactStrip,
        Self::LabeledDock,
        Self::FloatingPills,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::ClassicTwoColumn => "Flash 2-Col",
            Self::FramedRack => "Framed Rack",
            Self::CompactStrip => "Compact",
            Self::LabeledDock => "Labeled Dock",
            Self::FloatingPills => "Pill Pods",
        }
    }

    pub const fn hint(self) -> &'static str {
        match self {
            Self::Auto => "Adapts between a single column and wrapped rows as the panel resizes.",
            Self::ClassicTwoColumn => {
                "Classic Flash 2-column tool dock with horizontal dividers and framed swatches."
            }
            Self::FramedRack => {
                "Recessed tool trays grouping Selection, Drawing, Shapes and Paint tools."
            }
            Self::CompactStrip => {
                "Tight high-density 25 px tool cells to save space for the stage."
            }
            Self::LabeledDock => {
                "Studio tool dock showing crisp icons alongside short tool labels when wide enough."
            }
            Self::FloatingPills => {
                "Softly rounded elevated pill pods separating each tool group and paint well."
            }
        }
    }
}

/// Stage pasteboard & frame border treatment, persisted in `.q7s`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum StageStyle {
    #[default]
    Clean,
    ClassicFlash,
    DraftingGrid,
    CinemaFrame,
    DotMatrix,
    Lightbox,
    BroadcastSafe,
    Rulers,
    Aurora,
    PixelGrid,
}

impl StageStyle {
    pub const ALL: [Self; 10] = [
        Self::Clean,
        Self::ClassicFlash,
        Self::DraftingGrid,
        Self::CinemaFrame,
        Self::DotMatrix,
        Self::Lightbox,
        Self::BroadcastSafe,
        Self::Rulers,
        Self::Aurora,
        Self::PixelGrid,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Clean => "Clean",
            Self::ClassicFlash => "Classic Flash",
            Self::DraftingGrid => "Drafting Grid",
            Self::CinemaFrame => "Cinema Frame",
            Self::DotMatrix => "Dot Matrix",
            Self::Lightbox => "Light Table",
            Self::BroadcastSafe => "Broadcast Safe",
            Self::Rulers => "Pixel Rulers",
            Self::Aurora => "Aurora",
            Self::PixelGrid => "Checkerboard",
        }
    }

    pub const fn hint(self) -> &'static str {
        match self {
            Self::Clean => "Flat pasteboard with a thin stage border and soft shadow.",
            Self::ClassicFlash => "Crisp 1 px Flash stage frame, tight paper shadow and outside corner crop ticks.",
            Self::DraftingGrid => "Technical drafting grid over the pasteboard with a quiet W×H stage dimension badge.",
            Self::CinemaFrame => "Corner guides and a running timecode above the stage.",
            Self::DotMatrix => "Modern canvas dot-matrix pasteboard with a soft floating stage shadow and resolution tag.",
            Self::Lightbox => "An animator's light table with a luminous paper rim, registration pegs and a frame counter.",
            Self::BroadcastSafe => "Running timecode, 90% action-safe and 80% title-safe guides with a centre reticle.",
            Self::Rulers => "Rulers track stage pixels as you zoom and pan. Move over the stage to read X and Y.",
            Self::Aurora => "A soft glow along the paper edge.",
            Self::PixelGrid => "Two-tone checkerboard and stepped corners. Move over the stage to read pixel coordinates.",
        }
    }
}

/// Overall UI spacing and control density, persisted in `.q7s`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum UiDensity {
    Compact,
    #[default]
    Normal,
    Roomy,
}

impl UiDensity {
    pub const ALL: [Self; 3] = [Self::Compact, Self::Normal, Self::Roomy];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Compact => "Compact",
            Self::Normal => "Balanced",
            Self::Roomy => "Spacious",
        }
    }

    pub const fn hint(self) -> &'static str {
        match self {
            Self::Compact => {
                "Tighter margins and rows to fit more timeline, layers and properties on screen."
            }
            Self::Normal => "Balanced spacing matched to the chosen UI chrome.",
            Self::Roomy => "Airy padding and taller controls for relaxed browsing.",
        }
    }
}

/// Panel, dock splitter and widget border emphasis, persisted in `.q7s`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PanelBorders {
    #[default]
    Default,
    Soft,
    Crisp,
    Accent,
    Borderless,
}

impl PanelBorders {
    pub const ALL: [Self; 5] = [
        Self::Default,
        Self::Soft,
        Self::Crisp,
        Self::Accent,
        Self::Borderless,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Default => "Chrome Auto",
            Self::Soft => "Soft",
            Self::Crisp => "Crisp",
            Self::Accent => "Accent Tint",
            Self::Borderless => "Borderless",
        }
    }

    pub const fn hint(self) -> &'static str {
        match self {
            Self::Default => "Follows the border weight defined by the active UI chrome.",
            Self::Soft => "Low-contrast gentle panel edges and subtle control outlines.",
            Self::Crisp => "High-contrast architectural dividers and clear dark strokes.",
            Self::Accent => "Subtly tints panel seams and control borders with your theme accent.",
            Self::Borderless => "Seamless minimal surfaces with near-invisible control outlines.",
        }
    }
}

/// Corner rounding override for controls, persisted in `.q7s`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ControlShape {
    #[default]
    Auto,
    Sharp,
    Soft,
    Pill,
}

impl ControlShape {
    pub const ALL: [Self; 4] = [Self::Auto, Self::Sharp, Self::Soft, Self::Pill];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Chrome Auto",
            Self::Sharp => "Sharp",
            Self::Soft => "Rounded",
            Self::Pill => "Pill",
        }
    }

    pub const fn hint(self) -> &'static str {
        match self {
            Self::Auto => "Follows the corner radius of the active UI chrome.",
            Self::Sharp => "Crisp 0 px technical corners on buttons, fields and tool tiles.",
            Self::Soft => "Friendly 6 px rounded corners across controls.",
            Self::Pill => "Smooth full-pill capsule corners for buttons and chips.",
        }
    }
}

/// Two colours a surface fades between, top to bottom.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct GradientStops {
    pub top: ColorRgb,
    pub bottom: ColorRgb,
}

impl From<q0theme::Gradient> for GradientStops {
    fn from(value: q0theme::Gradient) -> Self {
        Self {
            top: value.top.into(),
            bottom: value.bottom.into(),
        }
    }
}

impl GradientStops {
    pub fn to_color32(self) -> [Color32; 2] {
        [self.top.to_color32(), self.bottom.to_color32()]
    }
}

fn gradients_on() -> bool {
    true
}

/// The chrome gradients of a theme, as the theme editor shows them.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThemeGradients {
    /// Off paints every surface in its flat colour.
    #[serde(default = "gradients_on")]
    pub enabled: bool,
    /// Menu bar, tab strips and the timeline's header.
    pub bar: GradientStops,
    /// Behind each panel's contents.
    pub panel: GradientStops,
    /// A button under the pointer.
    pub hover: GradientStops,
    /// The chosen tool and toggles that are on.
    pub selected: GradientStops,
}

impl From<q0theme::ChromeGradients> for ThemeGradients {
    fn from(value: q0theme::ChromeGradients) -> Self {
        Self {
            enabled: true,
            bar: value.bar.into(),
            panel: value.panel.into(),
            hover: value.hover.into(),
            selected: value.selected.into(),
        }
    }
}

/// The colours of the editor's own mouse pointers.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct CursorColors {
    /// The body of every pointer.
    pub fill: ColorRgb,
    /// The line around it, which keeps it readable on any background.
    pub outline: ColorRgb,
    /// Cuffs, pivots, ink, paint and ripples.
    pub accent: ColorRgb,
    /// How dark the drop shadow under a pointer is, 0 to 100.
    #[serde(default = "default_cursor_shadow")]
    pub shadow: u8,
}

fn default_cursor_shadow() -> u8 {
    45
}

// Default-fns for the new fields. Backwards-compat hook: `#[serde(default)]`
// reaches for these when older `settings.json` files are loaded that
// pre-date the timeline+canvas fields.
fn default_canvas_bg() -> ColorRgb {
    ColorRgb::new(0x29, 0x29, 0x29)
}
fn default_stage_border() -> ColorRgb {
    ColorRgb::new(0x80, 0x80, 0x80)
}
fn default_symbol_edit_mask() -> ColorRgb {
    ColorRgb::new(0x18, 0x18, 0x18)
}
fn default_library_preview_light() -> ColorRgb {
    ColorRgb::new(0xE8, 0xE8, 0xE8)
}
fn default_library_preview_dark() -> ColorRgb {
    ColorRgb::new(0x24, 0x24, 0x24)
}
fn default_timeline_grid() -> ColorRgb {
    ColorRgb::new(0x22, 0x22, 0x22)
}
fn default_timeline_grid_5() -> ColorRgb {
    ColorRgb::new(0x3A, 0x3A, 0x3A)
}
fn default_timeline_header() -> ColorRgb {
    ColorRgb::new(0x2A, 0x2A, 0x2A)
}
fn default_playhead() -> ColorRgb {
    q0theme::default_theme().accent.into()
}
fn default_keyframe() -> ColorRgb {
    ColorRgb::new(0x10, 0x10, 0x10)
}
fn default_extension() -> ColorRgb {
    ColorRgb::new(0xCF, 0xCF, 0xCF)
}
fn default_extension_active() -> ColorRgb {
    ColorRgb::new(0xE0, 0xE6, 0xEC)
}
fn default_tween_fill() -> ColorRgb {
    ColorRgb::new(0xC8, 0xB8, 0xE6)
}
fn default_tween_arrow() -> ColorRgb {
    ColorRgb::new(0x3A, 0x1A, 0x55)
}
/// The green animators expect for shape tweens.
const SHAPE_TWEEN_GREEN: ColorRgb = ColorRgb::new(0x4C, 0xB0, 0x6A);

impl Theme {
    /// The chrome gradients: the pinned ones, or those that follow from the
    /// base colours.
    pub fn gradients(&self) -> ThemeGradients {
        self.gradients.unwrap_or_else(|| {
            let rgb = |c: ColorRgb| q0theme::Rgb::new(c.r, c.g, c.b);
            q0theme::ChromeGradients::derive(
                rgb(self.accent),
                rgb(self.panel),
                rgb(self.window),
                rgb(self.deep_bg),
                rgb(self.text),
            )
            .into()
        })
    }

    /// The pointer colours: the pinned ones, or those that follow from the
    /// base colours. Dark themes get light pointers with a dark rim, light
    /// themes dark ones with a light rim, so a pointer reads on the chrome
    /// and on the white stage alike.
    pub fn cursor_colors(&self) -> CursorColors {
        self.cursors.unwrap_or_else(|| {
            let dark = (self.text.r as u16 + self.text.g as u16 + self.text.b as u16) > 384;
            let white = ColorRgb::new(0xFF, 0xFF, 0xFF);
            let black = ColorRgb::new(0x00, 0x00, 0x00);
            if dark {
                CursorColors {
                    fill: blend(self.text, white, 0.6),
                    outline: blend(self.deep_bg, black, 0.55),
                    accent: self.accent,
                    shadow: default_cursor_shadow(),
                }
            } else {
                CursorColors {
                    fill: blend(self.text, black, 0.45),
                    outline: blend(self.panel, white, 0.75),
                    accent: self.accent,
                    shadow: 30,
                }
            }
        })
    }

    /// Shape-tween span fill: the chosen colour, or a green that sits at the
    /// same depth as this theme's motion-tween fill.
    pub fn shape_tween_fill(&self) -> ColorRgb {
        self.shape_tween_fill
            .unwrap_or_else(|| blend(self.tween_fill, SHAPE_TWEEN_GREEN, 0.55))
    }

    /// Shape-tween arrow: the chosen colour, or the motion-tween arrow, which
    /// already contrasts with a fill of that depth.
    pub fn shape_tween_arrow(&self) -> ColorRgb {
        self.shape_tween_arrow.unwrap_or(self.tween_arrow)
    }

    /// Give the shape-tween colours values of their own, so that editing the
    /// motion-tween colours no longer moves them.
    pub fn pin_shape_tween_colors(&mut self) {
        self.shape_tween_fill = Some(self.shape_tween_fill());
        self.shape_tween_arrow = Some(self.shape_tween_arrow());
    }
}

fn default_empty_inside() -> ColorRgb {
    ColorRgb::new(0x40, 0x40, 0x40)
}
fn default_empty_inside_active() -> ColorRgb {
    ColorRgb::new(0x4A, 0x4A, 0x4A)
}
fn default_empty_beyond() -> ColorRgb {
    ColorRgb::new(0x1F, 0x1F, 0x1F)
}
fn default_empty_beyond_5() -> ColorRgb {
    ColorRgb::new(0x2A, 0x2A, 0x2A)
}
fn default_onion_past() -> ColorRgb {
    ColorRgb::new(0x70, 0x90, 0xC8)
}
fn default_onion_future() -> ColorRgb {
    ColorRgb::new(0xC8, 0x90, 0x70)
}
fn default_syntax_keyword() -> ColorRgb {
    ColorRgb::new(0x6F, 0xB1, 0xFF)
}
fn default_syntax_builtin() -> ColorRgb {
    ColorRgb::new(0x9C, 0xDC, 0xFE)
}
fn default_syntax_string() -> ColorRgb {
    ColorRgb::new(0xCE, 0x91, 0x78)
}
fn default_syntax_number() -> ColorRgb {
    ColorRgb::new(0xB5, 0xCE, 0xA8)
}
fn default_syntax_comment() -> ColorRgb {
    ColorRgb::new(0x6A, 0x99, 0x55)
}
fn default_syntax_operator() -> ColorRgb {
    ColorRgb::new(0xD4, 0xD4, 0xD4)
}
fn default_syntax_identifier() -> ColorRgb {
    ColorRgb::new(0xDC, 0xDC, 0xDC)
}
fn default_syntax_signal() -> ColorRgb {
    ColorRgb::new(0xE6, 0x6E, 0x6E)
}
fn default_syntax_gutter_bg() -> ColorRgb {
    ColorRgb::new(0x1A, 0x1A, 0x1A)
}
fn default_syntax_gutter_fg() -> ColorRgb {
    ColorRgb::new(0x70, 0x70, 0x70)
}
fn default_syntax_current_line() -> ColorRgb {
    ColorRgb::new(0x2A, 0x2A, 0x2A)
}

impl Default for Theme {
    fn default() -> Self {
        // The editor's existing CS3-flavoured palette as the baseline.
        Self {
            accent: q0theme::default_theme().accent.into(),
            panel: q0theme::default_theme().panel.into(),
            window: q0theme::default_theme().window.into(),
            deep_bg: q0theme::default_theme().deep_bg.into(),
            text: q0theme::default_theme().text.into(),
            text_dim: q0theme::default_theme().text_dim.into(),
            stroke_dark: q0theme::default_theme().stroke_dark.into(),
            canvas_bg: default_canvas_bg(),
            canvas_background_image: None,
            canvas_background_darkening: 0,
            stage_border: default_stage_border(),
            symbol_edit_mask: default_symbol_edit_mask(),
            library_preview_light: default_library_preview_light(),
            library_preview_dark: default_library_preview_dark(),
            timeline_grid: default_timeline_grid(),
            timeline_grid_5: default_timeline_grid_5(),
            timeline_header: default_timeline_header(),
            playhead: default_playhead(),
            keyframe: default_keyframe(),
            extension: default_extension(),
            extension_active: default_extension_active(),
            tween_fill: default_tween_fill(),
            tween_arrow: default_tween_arrow(),
            shape_tween_fill: None,
            shape_tween_arrow: None,
            empty_inside: default_empty_inside(),
            empty_inside_active: default_empty_inside_active(),
            empty_beyond: default_empty_beyond(),
            empty_beyond_5: default_empty_beyond_5(),
            onion_past: default_onion_past(),
            onion_future: default_onion_future(),
            syntax_keyword: default_syntax_keyword(),
            syntax_builtin: default_syntax_builtin(),
            syntax_string: default_syntax_string(),
            syntax_number: default_syntax_number(),
            syntax_comment: default_syntax_comment(),
            syntax_operator: default_syntax_operator(),
            syntax_identifier: default_syntax_identifier(),
            syntax_signal: default_syntax_signal(),
            syntax_gutter_bg: default_syntax_gutter_bg(),
            syntax_gutter_fg: default_syntax_gutter_fg(),
            syntax_current_line: default_syntax_current_line(),
            gradients: None,
            cursors: None,
            ui_font: None,
            ui_font_size: None,
            ui_style: UiStyle::default(),
            surface_style: SurfaceStyle::default(),
            timeline_style: TimelineStyle::default(),
            toolbar_style: ToolbarStyle::default(),
            stage_style: StageStyle::default(),
            ui_density: UiDensity::default(),
            panel_borders: PanelBorders::default(),
            control_shape: ControlShape::default(),
        }
    }
}

impl Theme {
    pub const DEFAULT_UI_FONT_SIZE: u8 = 13;
    pub const UI_FONT_SIZE_MIN: u8 = 10;
    pub const UI_FONT_SIZE_MAX: u8 = 22;

    pub fn ui_font_size_px(&self) -> u8 {
        self.ui_font_size
            .unwrap_or(Self::DEFAULT_UI_FONT_SIZE)
            .clamp(Self::UI_FONT_SIZE_MIN, Self::UI_FONT_SIZE_MAX)
    }

    /// Copy typography & visual style packs from another theme (used when
    /// switching colour presets so the user keeps their chosen font and chrome).
    pub fn with_style_packs_from(mut self, other: &Theme) -> Self {
        self.ui_font = other.ui_font.clone();
        self.ui_font_size = other.ui_font_size;
        self.ui_style = other.ui_style;
        self.surface_style = other.surface_style;
        self.timeline_style = other.timeline_style;
        self.toolbar_style = other.toolbar_style;
        self.stage_style = other.stage_style;
        self.ui_density = other.ui_density;
        self.panel_borders = other.panel_borders;
        self.control_shape = other.control_shape;
        self
    }
}

impl Theme {
    /// Recompute every "chrome" colour (canvas backdrop, timeline cells,
    /// span fills, etc.) from the current base palette. Each preset
    /// chains this after setting accent/panel/window/text so the timeline
    /// always blends into its theme — no light-blue tween fills bleeding
    /// through Solarized Dark, no CS3-grey strip sitting in the middle
    /// of a Light layout.
    ///
    /// Heuristic: pick canvas/header/grid as scaled tones of `window`,
    /// span/empty cells as blends between `panel` and `text`/`accent`,
    /// keyframe = `text` (always legible), playhead = theme accent.
    /// User-saved overrides via the Settings color-pickers persist on
    /// top — derivation only runs when a preset is picked.
    pub fn with_timeline_from_base(mut self) -> Self {
        let panel = self.panel;
        let window = self.window;
        let text = self.text;
        let stroke_dark = self.stroke_dark;
        let accent = self.accent;
        let dark = (text.r as u16 + text.g as u16 + text.b as u16) > 384;

        // Backdrop / paper border —
        // dark themes get a slightly darkened window; light themes a
        // mid grey so the white paper doesn't fade into the canvas.
        self.canvas_bg = if dark {
            scale(window, 0.88)
        } else {
            ColorRgb::new(0xC4, 0xC4, 0xC4)
        };
        self.stage_border = blend(self.canvas_bg, text, 0.3);
        self.symbol_edit_mask = if dark {
            blend(self.deep_bg, self.accent, 0.08)
        } else {
            blend(self.panel, self.text_dim, 0.18)
        };
        self.library_preview_light = if dark {
            blend(self.panel, self.text, 0.82)
        } else {
            blend(self.panel, self.window, 0.65)
        };
        self.library_preview_dark = if dark {
            blend(self.deep_bg, self.stroke_dark, 0.45)
        } else {
            blend(self.text, self.stroke_dark, 0.35)
        };

        // Header / grid — header reads as a "panel light" stripe over
        // the timeline base; grid is just stroke-dark hairlines.
        self.timeline_header = blend(window, panel, 0.5);
        self.timeline_grid = stroke_dark;
        self.timeline_grid_5 = blend(stroke_dark, panel, 0.6);

        // Span fills — extension is `text * panel` mid (legible on
        // both); active tints toward `accent`. Tween picks up a hint
        // of accent so it stands apart from static spans without
        // losing the theme.
        self.extension = blend(panel, text, 0.55);
        self.extension_active = blend(self.extension, accent, 0.30);
        self.tween_fill = blend(panel, accent, 0.45);
        self.tween_arrow = if dark {
            blend(text, accent, 0.5)
        } else {
            blend(text, accent, 0.7)
        };
        // Re-derived palettes get a matching shape-tween green again.
        self.shape_tween_fill = None;
        self.shape_tween_arrow = None;

        // Keyframe dot — text colour reads as the strongest contrast
        // dot against any cell.
        self.keyframe = text;

        // Empty cells — inside is panel-with-a-touch-of-text so it
        // shows as "blank canvas, drawable". Active layer goes a step
        // brighter to flag the row drawing will land in.
        self.empty_inside = blend(panel, text, 0.10);
        self.empty_inside_active = blend(self.empty_inside, accent, 0.18);
        // Beyond cells — clearly darker than inside so the q0rg edge
        // is unmistakable; every-5th cell takes a small lift.
        self.empty_beyond = scale(window, 0.75);
        self.empty_beyond_5 = blend(self.empty_beyond, panel, 0.4);

        // Timeline focus follows the theme's own identity instead of
        // leaking the dark/q0s-signature red into every preset.
        self.playhead = accent;

        // ----- q0lang syntax palette -----
        // Pick syntax colours by mixing the theme's own accent with
        // text/panel so each preset's editor looks native, not a CS3
        // gradient bolted onto a Solarized chrome. Logic:
        //   keyword  = accent shifted toward text (saturated focal)
        //   builtin  = accent itself (the user's brand colour)
        //   string   = warm complement of accent
        //   number   = blend of text and accent (cool/neutral)
        //   comment  = text_dim slightly tinted toward panel (recedes)
        //   operator = text (full contrast for punctuation)
        //   identifier = text (default reading colour)
        //   signal   = warm red ("Q0Signal UP!", attention markers)
        let warm_complement = ColorRgb::new(
            255u8.saturating_sub(accent.b.saturating_sub(64)),
            255u8.saturating_sub(accent.g.saturating_sub(64)),
            255u8.saturating_sub(accent.r.saturating_sub(64)),
        );
        self.syntax_keyword = blend(accent, text, 0.35);
        self.syntax_builtin = accent;
        self.syntax_string = blend(warm_complement, text, 0.25);
        self.syntax_number = blend(text, accent, 0.45);
        self.syntax_comment = blend(self.text_dim, panel, 0.15);
        self.syntax_operator = text;
        self.syntax_identifier = text;
        self.syntax_signal = ColorRgb::new(0xE6, 0x6E, 0x6E);
        self.syntax_gutter_bg = if dark {
            scale(window, 0.75)
        } else {
            scale(panel, 0.92)
        };
        self.syntax_gutter_fg = self.text_dim;
        self.syntax_current_line = if dark {
            blend(window, accent, 0.10)
        } else {
            blend(panel, accent, 0.12)
        };

        self
    }
}

impl Theme {
    /// All built-in presets, displayed left-to-right in the Settings
    /// dialog. The first entry is the editor's classic CS3 dark.
    pub const PRESETS: &'static [BuiltinTheme] = BUILTIN_THEMES;

    pub fn from_builtin(preset: &BuiltinTheme) -> Self {
        if preset.id == q0theme::default_theme().id {
            return Theme::default();
        }
        let mut theme = Theme {
            accent: preset.accent.into(),
            panel: preset.panel.into(),
            window: preset.window.into(),
            deep_bg: preset.deep_bg.into(),
            text: preset.text.into(),
            text_dim: preset.text_dim.into(),
            stroke_dark: preset.stroke_dark.into(),
            ..Theme::default()
        }
        .with_timeline_from_base();
        theme.gradients = Some(preset.gradients().into());

        if preset.id == "light" {
            // Reworked blue light studio palette: cool slate-blue pasteboard so
            // white stage paper pops crisply, clean ice-blue empty timeline cells,
            // distinct soft-blue filled spans and cobalt tweens.
            theme.canvas_bg = ColorRgb::new(0xC2, 0xD0, 0xE2);
            theme.stage_border = ColorRgb::new(0x6E, 0x89, 0xAB);
            theme.symbol_edit_mask = ColorRgb::new(0xCF, 0xDC, 0xED);
            theme.library_preview_light = ColorRgb::new(0xF6, 0xFA, 0xFF);
            theme.library_preview_dark = ColorRgb::new(0x1B, 0x2F, 0x49);
            theme.timeline_header = ColorRgb::new(0xD9, 0xE5, 0xF4);
            theme.timeline_grid = ColorRgb::new(0xB4, 0xC6, 0xDC);
            theme.timeline_grid_5 = ColorRgb::new(0x88, 0xA3, 0xC4);
            theme.playhead = theme.accent;
            theme.keyframe = ColorRgb::new(0x10, 0x22, 0x3A);
            theme.extension = ColorRgb::new(0xD8, 0xE4, 0xF2);
            theme.extension_active = ColorRgb::new(0xBF, 0xD7, 0xF7);
            theme.tween_fill = ColorRgb::new(0xB7, 0xD3, 0xFB);
            theme.tween_arrow = ColorRgb::new(0x16, 0x4E, 0xA8);
            theme.shape_tween_fill = Some(ColorRgb::new(0xBC, 0xE7, 0xCB));
            theme.shape_tween_arrow = Some(ColorRgb::new(0x19, 0x6B, 0x3A));
            theme.empty_inside = ColorRgb::new(0xF7, 0xFA, 0xFF);
            theme.empty_inside_active = ColorRgb::new(0xE6, 0xF0, 0xFD);
            theme.empty_beyond = ColorRgb::new(0xD1, 0xDC, 0xEA);
            theme.empty_beyond_5 = ColorRgb::new(0xC2, 0xD0, 0xE2);
            theme.onion_past = ColorRgb::new(0x2B, 0x72, 0xD6);
            theme.onion_future = ColorRgb::new(0xD6, 0x6B, 0x2B);
            theme.syntax_keyword = ColorRgb::new(0x15, 0x54, 0xBD);
            theme.syntax_builtin = ColorRgb::new(0x0B, 0x74, 0xB8);
            theme.syntax_string = ColorRgb::new(0xB3, 0x4B, 0x1A);
            theme.syntax_number = ColorRgb::new(0x0D, 0x7A, 0x64);
            theme.syntax_comment = ColorRgb::new(0x6B, 0x81, 0x9C);
            theme.syntax_operator = ColorRgb::new(0x13, 0x24, 0x3B);
            theme.syntax_identifier = ColorRgb::new(0x13, 0x24, 0x3B);
            theme.syntax_signal = ColorRgb::new(0xC9, 0x28, 0x3E);
            theme.syntax_gutter_bg = ColorRgb::new(0xE0, 0xEA, 0xF7);
            theme.syntax_gutter_fg = ColorRgb::new(0x60, 0x78, 0x96);
            theme.syntax_current_line = ColorRgb::new(0xE3, 0xEE, 0xFC);
        }

        if preset.id == Q0S_SIGNATURE_ID {
            theme.canvas_bg = ColorRgb::new(0x09, 0x09, 0x09);
            theme.stage_border = ColorRgb::new(0xC8, 0x10, 0x2E);
            theme.symbol_edit_mask = ColorRgb::new(0x12, 0x02, 0x06);
            theme.library_preview_light = ColorRgb::new(0xF4, 0xE8, 0xEB);
            theme.library_preview_dark = ColorRgb::new(0x17, 0x03, 0x08);
            theme.timeline_header = ColorRgb::new(0x12, 0x04, 0x07);
            theme.timeline_grid = ColorRgb::new(0x2A, 0x0B, 0x10);
            theme.timeline_grid_5 = ColorRgb::new(0x50, 0x0D, 0x18);
            theme.playhead = theme.accent;
            theme.keyframe = ColorRgb::new(0xFF, 0xF0, 0xF3);
            theme.extension = ColorRgb::new(0x4A, 0x1A, 0x22);
            theme.extension_active = ColorRgb::new(0x82, 0x16, 0x2A);
            theme.tween_fill = ColorRgb::new(0x3A, 0x09, 0x13);
            theme.tween_arrow = ColorRgb::new(0xFF, 0x6B, 0x7F);
            theme.empty_inside = ColorRgb::new(0x1C, 0x1C, 0x1C);
            theme.empty_inside_active = ColorRgb::new(0x30, 0x0A, 0x12);
            theme.empty_beyond = ColorRgb::new(0x08, 0x08, 0x08);
            theme.empty_beyond_5 = ColorRgb::new(0x18, 0x05, 0x08);
            theme.syntax_keyword = ColorRgb::new(0xFF, 0x33, 0x55);
            theme.syntax_builtin = ColorRgb::new(0xFF, 0x6B, 0x7F);
            theme.syntax_string = ColorRgb::new(0xFF, 0xC0, 0x66);
            theme.syntax_number = ColorRgb::new(0xFF, 0x8A, 0x9D);
            theme.syntax_comment = ColorRgb::new(0x77, 0x55, 0x5B);
            theme.syntax_operator = ColorRgb::new(0xFF, 0xF0, 0xF3);
            theme.syntax_identifier = ColorRgb::new(0xF4, 0xF4, 0xF4);
            theme.syntax_signal = ColorRgb::new(0xFF, 0x33, 0x55);
            theme.syntax_gutter_bg = ColorRgb::new(0x08, 0x08, 0x08);
            theme.syntax_gutter_fg = ColorRgb::new(0x99, 0x55, 0x61);
            theme.syntax_current_line = ColorRgb::new(0x20, 0x05, 0x0B);
        }
        theme
    }

    /// Push the theme into egui's `Visuals` so every widget — buttons,
    /// frames, scrollbars, popups — picks up the new colours next frame.
    /// Timeline-specific colours stay hardcoded in `theme.rs` constants;
    /// only the global widget chrome flexes here.
    pub fn apply(&self, ctx: &egui::Context) {
        let mut style = (*ctx.style()).clone();
        let chrome = crate::ui::Chrome::from_theme(self);
        let dark = chrome.dark;
        let mut visuals = if dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        let accent = self.accent.to_color32();
        let panel = chrome.panel_flat;
        let window = chrome.window_flat;
        let deep = chrome.deep_flat;
        let text = self.text.to_color32();

        visuals.panel_fill = window;
        visuals.window_fill = window;
        let stroke_dark = chrome.stroke_dark;
        let (mut border, mut quiet, mut widget_round, window_round, mut menu_round) =
            match self.ui_style {
                UiStyle::Modern => (
                    blend(self.window, self.text, 0.16).to_color32(),
                    blend(self.window, self.text, 0.10).to_color32(),
                    6.0_f32,
                    12.0_f32,
                    8.0_f32,
                ),
                UiStyle::ClassicFlash => (
                    stroke_dark,
                    blend(self.stroke_dark, self.panel, 0.35).to_color32(),
                    2.0_f32,
                    3.0_f32,
                    2.0_f32,
                ),
                UiStyle::ProStudio => (
                    blend(self.stroke_dark, self.text, 0.14).to_color32(),
                    blend(self.stroke_dark, self.window, 0.25).to_color32(),
                    2.5_f32,
                    4.0_f32,
                    3.0_f32,
                ),
                UiStyle::RetroBevel => (stroke_dark, stroke_dark, 0.0_f32, 0.0_f32, 0.0_f32),
                UiStyle::MinimalFlat => (
                    blend(self.window, self.text, 0.10).to_color32(),
                    blend(self.window, self.text, 0.06).to_color32(),
                    4.0_f32,
                    6.0_f32,
                    5.0_f32,
                ),
                UiStyle::GlassSoft => (
                    blend(self.window, self.text, 0.20).to_color32(),
                    blend(self.window, self.text, 0.12).to_color32(),
                    8.0_f32,
                    14.0_f32,
                    10.0_f32,
                ),
                UiStyle::Industrial => (
                    stroke_dark,
                    blend(self.stroke_dark, self.text, 0.18).to_color32(),
                    1.0_f32,
                    2.0_f32,
                    2.0_f32,
                ),
            };
        match self.control_shape {
            ControlShape::Auto => {}
            ControlShape::Sharp => {
                widget_round = 0.0;
                menu_round = menu_round.min(2.0);
            }
            ControlShape::Soft => {
                widget_round = 6.0;
                menu_round = menu_round.max(6.0);
            }
            ControlShape::Pill => {
                widget_round = 11.0;
                menu_round = menu_round.max(8.0);
            }
        }
        match self.panel_borders {
            PanelBorders::Default => {}
            PanelBorders::Soft => {
                border = blend(self.window, self.text, 0.11).to_color32();
                quiet = blend(self.window, self.text, 0.07).to_color32();
            }
            PanelBorders::Crisp => {
                border = stroke_dark;
                quiet = blend(self.stroke_dark, self.text, 0.16).to_color32();
            }
            PanelBorders::Accent => {
                border = blend(self.stroke_dark, self.accent, 0.55).to_color32();
                quiet = blend(self.window, self.accent, 0.28).to_color32();
            }
            PanelBorders::Borderless => {
                border = blend(self.window, self.text, 0.05).to_color32();
                quiet = Color32::TRANSPARENT;
            }
        }
        let hover_line = match self.ui_style {
            UiStyle::Modern | UiStyle::GlassSoft => {
                blend(blend(self.window, self.text, 0.16), self.accent, 0.6).to_color32()
            }
            UiStyle::MinimalFlat => blend(self.window, self.accent, 0.45).to_color32(),
            UiStyle::ClassicFlash
            | UiStyle::ProStudio
            | UiStyle::RetroBevel
            | UiStyle::Industrial => accent,
        };
        let hover = blend(self.panel, self.accent, 0.16).to_color32();
        visuals.window_stroke = Stroke::new(1.0_f32, border);
        visuals.menu_rounding = Rounding::same(menu_round);
        visuals.window_rounding = Rounding::same(window_round);
        visuals.extreme_bg_color = deep;
        visuals.faint_bg_color = mid_blend(panel, window);
        visuals.code_bg_color = deep;
        visuals.hyperlink_color = blend(self.accent, self.text, 0.35).to_color32();
        visuals.selection.bg_fill = blend(self.window, self.accent, 0.24).to_color32();
        visuals.selection.stroke = Stroke::new(1.0_f32, text);

        for w in [
            &mut visuals.widgets.noninteractive,
            &mut visuals.widgets.inactive,
        ] {
            w.bg_fill = panel;
            w.weak_bg_fill = panel;
            w.bg_stroke = Stroke::new(1.0_f32, quiet);
            w.fg_stroke = Stroke::new(1.0_f32, text);
            w.rounding = Rounding::same(widget_round);
        }
        visuals.widgets.noninteractive.bg_fill = window;
        visuals.widgets.noninteractive.weak_bg_fill = window;
        visuals.widgets.hovered.bg_fill = hover;
        visuals.widgets.hovered.weak_bg_fill = hover;
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, text);
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, hover_line);
        visuals.widgets.hovered.rounding = Rounding::same(widget_round);
        visuals.widgets.active.bg_fill = hover;
        visuals.widgets.active.weak_bg_fill = visuals.widgets.active.bg_fill;
        visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, text);
        visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, accent);
        visuals.widgets.active.rounding = Rounding::same(widget_round);
        visuals.widgets.open = visuals.widgets.active;
        // Sliders fill up to their knob, like the switches fill with the accent.
        visuals.slider_trailing_fill = true;
        // Shadows follow the active chrome architecture.
        let shadow = if dark { 90 } else { 45 };
        match self.ui_style {
            UiStyle::Modern => {
                visuals.window_shadow = egui::epaint::Shadow {
                    offset: egui::vec2(0.0, 8.0),
                    blur: 28.0,
                    spread: 0.0,
                    color: Color32::from_black_alpha(shadow),
                };
                visuals.popup_shadow = egui::epaint::Shadow {
                    offset: egui::vec2(0.0, 4.0),
                    blur: 14.0,
                    spread: 0.0,
                    color: Color32::from_black_alpha(shadow / 4 * 3),
                };
            }
            UiStyle::GlassSoft => {
                visuals.window_shadow = egui::epaint::Shadow {
                    offset: egui::vec2(0.0, 12.0),
                    blur: 36.0,
                    spread: 2.0,
                    color: Color32::from_black_alpha(if dark { 115 } else { 52 }),
                };
                visuals.popup_shadow = egui::epaint::Shadow {
                    offset: egui::vec2(0.0, 6.0),
                    blur: 20.0,
                    spread: 0.0,
                    color: Color32::from_black_alpha(if dark { 95 } else { 42 }),
                };
            }
            UiStyle::MinimalFlat => {
                visuals.window_shadow = egui::epaint::Shadow {
                    offset: egui::vec2(0.0, 3.0),
                    blur: 10.0,
                    spread: 0.0,
                    color: Color32::from_black_alpha(shadow / 2),
                };
                visuals.popup_shadow = egui::epaint::Shadow {
                    offset: egui::vec2(0.0, 2.0),
                    blur: 6.0,
                    spread: 0.0,
                    color: Color32::from_black_alpha(shadow / 2),
                };
            }
            UiStyle::ClassicFlash | UiStyle::ProStudio | UiStyle::Industrial => {
                visuals.window_shadow = egui::epaint::Shadow {
                    offset: egui::vec2(2.0, 3.0),
                    blur: 8.0,
                    spread: 0.0,
                    color: Color32::from_black_alpha(shadow),
                };
                visuals.popup_shadow = egui::epaint::Shadow {
                    offset: egui::vec2(2.0, 2.0),
                    blur: 6.0,
                    spread: 0.0,
                    color: Color32::from_black_alpha(shadow),
                };
            }
            UiStyle::RetroBevel => {
                visuals.window_shadow = egui::epaint::Shadow {
                    offset: egui::vec2(3.0, 3.0),
                    blur: 0.0,
                    spread: 0.0,
                    color: Color32::from_black_alpha(if dark { 140 } else { 85 }),
                };
                visuals.popup_shadow = egui::epaint::Shadow {
                    offset: egui::vec2(2.0, 2.0),
                    blur: 0.0,
                    spread: 0.0,
                    color: Color32::from_black_alpha(if dark { 130 } else { 80 }),
                };
            }
        }

        style.visuals = visuals;

        // Typography size scales harmoniously across the whole app.
        let base_font = f32::from(self.ui_font_size_px());
        style.text_styles.insert(
            egui::TextStyle::Heading,
            egui::FontId::proportional((base_font * (18.0 / 13.0)).round().max(13.0)),
        );
        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(base_font));
        style.text_styles.insert(
            egui::TextStyle::Button,
            egui::FontId::proportional(base_font),
        );
        style.text_styles.insert(
            egui::TextStyle::Small,
            egui::FontId::proportional((base_font * (11.0 / 13.0)).round().max(9.0)),
        );
        style.text_styles.insert(
            egui::TextStyle::Monospace,
            egui::FontId::monospace((base_font * (12.0 / 13.0)).round().max(9.0)),
        );

        // Density / spacing tuned to the active UI architecture pack and density setting.
        let (mut item_sp, mut btn_pad, mut interact_h, mut menu_m, mut win_m, scroll_w) =
            match self.ui_style {
                UiStyle::Modern => (
                    egui::vec2(6.0, 5.0),
                    egui::vec2(10.0, 5.0),
                    (base_font + 13.0).max(24.0),
                    8.0_f32,
                    16.0_f32,
                    6.0_f32,
                ),
                UiStyle::ClassicFlash => (
                    egui::vec2(5.0, 4.0),
                    egui::vec2(8.0, 3.0),
                    (base_font + 9.0).max(21.0),
                    4.0_f32,
                    10.0_f32,
                    10.0_f32,
                ),
                UiStyle::ProStudio => (
                    egui::vec2(5.0, 4.0),
                    egui::vec2(8.0, 3.5),
                    (base_font + 9.0).max(21.0),
                    5.0_f32,
                    12.0_f32,
                    8.0_f32,
                ),
                UiStyle::RetroBevel => (
                    egui::vec2(4.0, 3.5),
                    egui::vec2(7.0, 3.0),
                    (base_font + 8.0).max(20.0),
                    3.0_f32,
                    8.0_f32,
                    12.0_f32,
                ),
                UiStyle::MinimalFlat => (
                    egui::vec2(6.5, 5.5),
                    egui::vec2(10.0, 4.5),
                    (base_font + 12.0).max(23.0),
                    7.0_f32,
                    14.0_f32,
                    6.0_f32,
                ),
                UiStyle::GlassSoft => (
                    egui::vec2(7.0, 6.0),
                    egui::vec2(11.0, 5.5),
                    (base_font + 14.0).max(25.0),
                    9.0_f32,
                    16.0_f32,
                    6.0_f32,
                ),
                UiStyle::Industrial => (
                    egui::vec2(4.5, 3.5),
                    egui::vec2(7.5, 3.0),
                    (base_font + 8.0).max(20.0),
                    4.0_f32,
                    9.0_f32,
                    9.0_f32,
                ),
            };
        let (density_scale, interact_delta) = match self.ui_density {
            UiDensity::Compact => (0.78_f32, -2.5_f32),
            UiDensity::Normal => (1.0_f32, 0.0_f32),
            UiDensity::Roomy => (1.28_f32, 4.0_f32),
        };
        item_sp *= density_scale;
        btn_pad *= density_scale;
        interact_h = (interact_h + interact_delta).max(18.0);
        menu_m = (menu_m * density_scale).round().max(2.0);
        win_m = (win_m * density_scale).round().max(6.0);
        style.spacing.item_spacing = item_sp;
        style.spacing.button_padding = btn_pad;
        style.spacing.interact_size = egui::vec2(36.0, interact_h);
        style.spacing.menu_margin = egui::Margin::same(menu_m);
        style.spacing.window_margin = egui::Margin::same(win_m);
        style.spacing.scroll.bar_width = scroll_w;

        crate::ui::set_chrome(ctx, chrome);
        // Snappier transitions in strict classic/studio modes; smooth ease in modern/glass.
        style.animation_time = match self.ui_style {
            UiStyle::Modern | UiStyle::GlassSoft => 0.12,
            UiStyle::MinimalFlat => 0.08,
            UiStyle::ProStudio | UiStyle::Industrial => 0.05,
            UiStyle::ClassicFlash | UiStyle::RetroBevel => 0.02,
        };
        // Labels are text to read. Selectable, a drag across one on a touch
        // screen selected text instead of scrolling the panel.
        style.interaction.selectable_labels = false;
        ctx.set_style(style);
    }
}

fn mid_blend(a: Color32, b: Color32) -> Color32 {
    Color32::from_rgb(
        ((a.r() as u16 + b.r() as u16) / 2) as u8,
        ((a.g() as u16 + b.g() as u16) / 2) as u8,
        ((a.b() as u16 + b.b() as u16) / 2) as u8,
    )
}

// ---------------- .q7s persistence ----------------

const Q7S_MAGIC: &str = "q7s";
const Q7S_KIND: &str = "theme";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Q7sFile {
    magic: String,
    version: u8,
    kind: String,
    name: String,
    theme: Theme,
    #[serde(default)]
    canvas_backdrop: Option<Q7sCanvasBackdrop>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Q7sCanvasBackdrop {
    extension: String,
    data_base64: String,
}

impl Theme {
    pub fn write_q7s(&self, path: &Path, name: &str) -> std::io::Result<()> {
        let canvas_backdrop = self
            .canvas_background_image
            .as_deref()
            .map(|image_path| -> std::io::Result<Q7sCanvasBackdrop> {
                let extension = image_path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .map(str::to_ascii_lowercase)
                    .filter(|extension| {
                        matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "webp")
                    })
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "canvas backdrop must be a png, jpg, jpeg, or webp image",
                        )
                    })?;
                let bytes = read_limited(image_path, MAX_THEME_BACKDROP_BYTES, "canvas backdrop")?;
                crate::bitmap_import::decode_bitmap_bytes(&bytes, u16::MAX).map_err(|error| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
                })?;
                Ok(Q7sCanvasBackdrop {
                    extension,
                    data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
                })
            })
            .transpose()?;
        let mut theme = self.clone();
        theme.canvas_background_image = None;
        theme.canvas_background_darkening = theme.canvas_background_darkening.min(100);
        let file = Q7sFile {
            magic: Q7S_MAGIC.to_string(),
            version: 1,
            kind: Q7S_KIND.to_string(),
            name: name.to_string(),
            theme,
            canvas_backdrop,
        };
        let bytes = serde_json::to_vec_pretty(&file)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        crate::file_io::write_bytes_atomic(path, &bytes)
    }

    pub fn read_q7s(path: &Path) -> std::io::Result<(String, Theme)> {
        let bytes = read_limited(path, MAX_THEME_BYTES, "theme")?;
        let parsed: Q7sFile = serde_json::from_slice(&bytes)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if parsed.magic != Q7S_MAGIC {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "not a q7s file",
            ));
        }
        if parsed.kind != Q7S_KIND {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "q7s kind is not 'theme'",
            ));
        }
        if parsed.version != 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unsupported q7s version {}", parsed.version),
            ));
        }
        let mut theme = parsed.theme;
        theme.canvas_background_darkening = theme.canvas_background_darkening.min(100);
        if let Some(backdrop) = parsed.canvas_backdrop {
            if !matches!(backdrop.extension.as_str(), "png" | "jpg" | "jpeg" | "webp") {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "q7s canvas backdrop has an unsupported image extension",
                ));
            }
            let bytes = base64::Engine::decode(
                &base64::engine::general_purpose::STANDARD,
                backdrop.data_base64,
            )
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            if bytes.len() as u64 > MAX_THEME_BACKDROP_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "q7s canvas backdrop exceeds the image size limit",
                ));
            }
            crate::bitmap_import::decode_bitmap_bytes(&bytes, u16::MAX).map_err(|error| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
            })?;
            let image_path = store_q7s_backdrop(&bytes, &backdrop.extension)?;
            theme.canvas_background_image = Some(image_path);
        }
        Ok((parsed.name, theme))
    }
}

fn store_q7s_backdrop(bytes: &[u8], extension: &str) -> std::io::Result<PathBuf> {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    let directory = Settings::path()
        .and_then(|path| path.parent().map(|parent| parent.join("theme-backdrops")))
        .unwrap_or_else(|| std::env::temp_dir().join("q0editor-theme-backdrops"));
    std::fs::create_dir_all(&directory)?;
    let path = directory.join(format!("canvas-{:016x}.{extension}", hasher.finish()));
    crate::file_io::write_bytes_atomic(&path, bytes)?;
    Ok(path)
}

// ---------------- Editor settings ----------------

/// Brush cap shape stored as a serializable copy. We keep a separate
/// type rather than serde-ing `q0s_format::geom::CapShape` directly so
/// q0s-format stays serde-free for downstream callers that don't want
/// the dep.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum BrushCap {
    Round,
    Butt,
    Square,
}

impl From<BrushCap> for CapShape {
    fn from(b: BrushCap) -> Self {
        match b {
            BrushCap::Round => CapShape::Round,
            BrushCap::Butt => CapShape::Butt,
            BrushCap::Square => CapShape::Square,
        }
    }
}
impl From<CapShape> for BrushCap {
    fn from(c: CapShape) -> Self {
        match c {
            CapShape::Round => BrushCap::Round,
            CapShape::Butt => BrushCap::Butt,
            CapShape::Square => BrushCap::Square,
        }
    }
}

/// How big a gap in its outline the paint bucket closes over.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum GapSize {
    /// Only areas closed all the way round fill.
    #[default]
    None,
    Small,
    Medium,
    Large,
}

impl GapSize {
    pub const ALL: [Self; 4] = [Self::None, Self::Small, Self::Medium, Self::Large];

    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "No gaps",
            Self::Small => "Small gaps",
            Self::Medium => "Medium gaps",
            Self::Large => "Large gaps",
        }
    }

    /// The widest gap closed, in stage pixels.
    pub const fn pixels(self) -> f32 {
        match self {
            Self::None => 0.0,
            Self::Small => 3.0,
            Self::Medium => 8.0,
            Self::Large => 18.0,
        }
    }
}

/// Where the brush may lay its paint, as Animate's brush modes do.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum PaintMode {
    /// Everywhere the stroke goes, over fills and lines.
    #[default]
    Normal,
    /// Only where nothing is drawn yet: paint goes behind the drawing.
    Behind,
    /// Only inside the shape or fill the stroke starts in, never over its
    /// lines: colouring in without going over the lines.
    Inside,
    /// Only over fills already there, recolouring them; empty space and
    /// lines are left alone.
    OverFills,
}

impl PaintMode {
    pub const ALL: [Self; 4] = [Self::Normal, Self::Behind, Self::Inside, Self::OverFills];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::Behind => "Behind",
            Self::Inside => "Inside",
            Self::OverFills => "Over fills",
        }
    }

    pub const fn hint(self) -> &'static str {
        match self {
            Self::Normal => "Paint everywhere the brush goes.",
            Self::Behind => "Paint only where nothing is drawn yet, behind the drawing.",
            Self::Inside => {
                "Paint only inside the shape the stroke starts in, never over its lines."
            }
            Self::OverFills => "Paint only over fills already there; lines and empty space stay.",
        }
    }
}

/// Snapping and the drawing tools' own switches.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DrawingAids {
    /// Points snap to nearby anchors, line ends, crossings, object centres
    /// and the stage.
    pub snap: bool,
    /// The Select tool shows its transform box; off, it only moves things.
    pub transform_box: bool,
    /// Rectangles, ovals and lines grow both ways from where the drag
    /// starts. Alt does the same while held.
    pub from_middle: bool,
    pub bucket_gap: GapSize,
    /// New lines are cut where they cross other lines, so each piece can be
    /// picked on its own.
    pub split_crossings: bool,
    /// How wide a cut the knife leaves, in stage pixels.
    pub knife_gap: u8,
    /// The knife cuts along a jagged line instead of the one drawn.
    pub knife_jagged: bool,
    /// Where the brushes may lay paint.
    pub paint_mode: PaintMode,
}

impl Default for DrawingAids {
    fn default() -> Self {
        Self {
            snap: false,
            transform_box: true,
            from_middle: false,
            bucket_gap: GapSize::Small,
            split_crossings: true,
            knife_gap: 2,
            knife_jagged: false,
            paint_mode: PaintMode::Normal,
        }
    }
}

/// Serde mirror of [`JoinShape`]: how new strokes turn their corners.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum BrushJoin {
    Miter,
    #[default]
    Round,
    Bevel,
}

impl From<BrushJoin> for JoinShape {
    fn from(join: BrushJoin) -> Self {
        match join {
            BrushJoin::Miter => JoinShape::Miter,
            BrushJoin::Round => JoinShape::Round,
            BrushJoin::Bevel => JoinShape::Bevel,
        }
    }
}
impl From<JoinShape> for BrushJoin {
    fn from(join: JoinShape) -> Self {
        match join {
            JoinShape::Miter => BrushJoin::Miter,
            JoinShape::Round => BrushJoin::Round,
            JoinShape::Bevel => BrushJoin::Bevel,
        }
    }
}

/// Wrap an f32 in a serde-friendly newtype that hashes / Eqs reasonably so
/// `Settings` can stay `PartialEq`. Floats inside settings are bounded
/// (font size 8..=72) so the float-Eq pitfall is fine here.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PersistFontSize(pub f32);

impl PartialEq for PersistFontSize {
    fn eq(&self, other: &Self) -> bool {
        (self.0 - other.0).abs() < 1e-3
    }
}
impl Eq for PersistFontSize {}

/// How far the arrow keys move a stage selection, in stage pixels.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
pub struct NudgeSteps {
    pub step: f32,
    /// With Shift held.
    pub shift_step: f32,
}

impl NudgeSteps {
    pub const RANGE: std::ops::RangeInclusive<f32> = 0.01..=500.0;

    fn sanitize(&mut self) {
        let fallback = Self::default();
        for (value, default) in [
            (&mut self.step, fallback.step),
            (&mut self.shift_step, fallback.shift_step),
        ] {
            *value = if value.is_finite() {
                value.clamp(*Self::RANGE.start(), *Self::RANGE.end())
            } else {
                default
            };
        }
    }
}

impl Default for NudgeSteps {
    fn default() -> Self {
        Self {
            step: 1.0,
            shift_step: 0.1,
        }
    }
}

impl PartialEq for NudgeSteps {
    fn eq(&self, other: &Self) -> bool {
        (self.step - other.step).abs() < 1e-4 && (self.shift_step - other.shift_step).abs() < 1e-4
    }
}
impl Eq for NudgeSteps {}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ColorRgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl From<Rgba> for ColorRgba {
    fn from(color: Rgba) -> Self {
        Self {
            r: color.r,
            g: color.g,
            b: color.b,
            a: color.a,
        }
    }
}

impl From<ColorRgba> for Rgba {
    fn from(color: ColorRgba) -> Self {
        Self {
            r: color.r,
            g: color.g,
            b: color.b,
            a: color.a,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
pub enum PersistBrushMode {
    #[default]
    Classic,
    Advanced,
}

impl From<BrushMode> for PersistBrushMode {
    fn from(mode: BrushMode) -> Self {
        match mode {
            BrushMode::Classic => Self::Classic,
            BrushMode::Advanced => Self::Advanced,
        }
    }
}

impl From<PersistBrushMode> for BrushMode {
    fn from(mode: PersistBrushMode) -> Self {
        match mode {
            PersistBrushMode::Classic => Self::Classic,
            PersistBrushMode::Advanced => Self::Advanced,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PersistBrushSize(pub f32);

impl PartialEq for PersistBrushSize {
    fn eq(&self, other: &Self) -> bool {
        (self.0 - other.0).abs() < 1e-3
    }
}

impl Eq for PersistBrushSize {}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
pub enum PersistBrushNib {
    #[default]
    Circle,
    Square,
    Horizontal,
    Vertical,
    Slash,
    Backslash,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct BrushPreferences {
    pub color: ColorRgba,
    pub size: PersistBrushSize,
    pub smoothing: u8,
    pub nib: PersistBrushNib,
    pub pressure_size: bool,
    pub velocity_size: bool,
    pub velocity_grows: bool,
    pub dynamics_sensitivity: u8,
    pub dynamics_min_size: PersistBrushSize,
    pub glow: bool,
    pub scale_with_stage: bool,
    pub sync_with_eraser: bool,
}

impl Default for BrushPreferences {
    fn default() -> Self {
        Self::from_runtime(BrushSettings::default())
    }
}

fn default_eraser() -> BrushPreferences {
    BrushPreferences::from_runtime(crate::brush::BrushSettings::eraser_default())
}

impl BrushPreferences {
    pub fn from_runtime(settings: BrushSettings) -> Self {
        Self {
            color: settings.color.into(),
            size: PersistBrushSize(settings.size),
            smoothing: settings.smoothing,
            nib: match settings.nib {
                BrushNib::Circle => PersistBrushNib::Circle,
                BrushNib::Square => PersistBrushNib::Square,
                BrushNib::Horizontal => PersistBrushNib::Horizontal,
                BrushNib::Vertical => PersistBrushNib::Vertical,
                BrushNib::Slash => PersistBrushNib::Slash,
                BrushNib::Backslash => PersistBrushNib::Backslash,
            },
            pressure_size: settings.pressure_size,
            velocity_size: settings.velocity_size,
            velocity_grows: settings.velocity_grows,
            dynamics_sensitivity: settings.dynamics_sensitivity.min(100),
            dynamics_min_size: PersistBrushSize(settings.dynamics_min_size),
            glow: false,
            scale_with_stage: settings.scale_with_stage,
            sync_with_eraser: settings.sync_with_eraser,
        }
    }

    pub fn to_runtime(self) -> BrushSettings {
        let size = if self.size.0.is_finite() {
            self.size.0.clamp(0.1, 512.0)
        } else {
            BrushSettings::default().size
        };
        BrushSettings {
            color: self.color.into(),
            size,
            smoothing: self.smoothing.min(100),
            nib: match self.nib {
                PersistBrushNib::Circle => BrushNib::Circle,
                PersistBrushNib::Square => BrushNib::Square,
                PersistBrushNib::Horizontal => BrushNib::Horizontal,
                PersistBrushNib::Vertical => BrushNib::Vertical,
                PersistBrushNib::Slash => BrushNib::Slash,
                PersistBrushNib::Backslash => BrushNib::Backslash,
            },
            pressure_size: self.pressure_size,
            velocity_size: self.velocity_size,
            velocity_grows: self.velocity_grows,
            dynamics_sensitivity: self.dynamics_sensitivity.min(100),
            dynamics_min_size: if self.dynamics_min_size.0.is_finite() {
                self.dynamics_min_size.0.clamp(0.01, 1.0)
            } else {
                BrushSettings::default().dynamics_min_size
            },
            scale_with_stage: self.scale_with_stage,
            sync_with_eraser: self.sync_with_eraser,
        }
    }

    pub fn update_from_runtime(&mut self, settings: BrushSettings) {
        *self = Self::from_runtime(settings);
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AdvancedBrushPreferences {
    pub color: ColorRgba,
    pub size: PersistBrushSize,
    pub smoothing: u8,
    pub stabilizer: u8,
    pub roundness: PersistBrushSize,
    pub angle_degrees: PersistBrushSize,
    pub auto_angle: bool,
    pub taper_start: PersistBrushSize,
    pub taper_end: PersistBrushSize,
    pub pressure_size: bool,
    pub pressure_min_size: PersistBrushSize,
    pub velocity_size: PersistBrushSize,
    pub glow: bool,
    pub glow_radius: PersistBrushSize,
    pub glow_opacity: PersistBrushSize,
    pub scale_with_stage: bool,
}

impl Default for AdvancedBrushPreferences {
    fn default() -> Self {
        Self::from_runtime(AdvancedBrushSettings::default())
    }
}

impl AdvancedBrushPreferences {
    pub fn from_runtime(settings: AdvancedBrushSettings) -> Self {
        let settings = settings.sanitized();
        Self {
            color: settings.color.into(),
            size: PersistBrushSize(settings.size),
            smoothing: settings.smoothing,
            stabilizer: settings.stabilizer,
            roundness: PersistBrushSize(settings.roundness),
            angle_degrees: PersistBrushSize(settings.angle_degrees),
            auto_angle: settings.auto_angle,
            taper_start: PersistBrushSize(settings.taper_start),
            taper_end: PersistBrushSize(settings.taper_end),
            pressure_size: settings.pressure_size,
            pressure_min_size: PersistBrushSize(settings.pressure_min_size),
            velocity_size: PersistBrushSize(settings.velocity_size),
            glow: settings.glow,
            glow_radius: PersistBrushSize(settings.glow_radius),
            glow_opacity: PersistBrushSize(settings.glow_opacity),
            scale_with_stage: settings.scale_with_stage,
        }
    }

    pub fn to_runtime(self) -> AdvancedBrushSettings {
        AdvancedBrushSettings {
            color: self.color.into(),
            size: self.size.0,
            smoothing: self.smoothing,
            stabilizer: self.stabilizer,
            roundness: self.roundness.0,
            angle_degrees: self.angle_degrees.0,
            auto_angle: self.auto_angle,
            taper_start: self.taper_start.0,
            taper_end: self.taper_end.0,
            pressure_size: self.pressure_size,
            pressure_min_size: self.pressure_min_size.0,
            velocity_size: self.velocity_size.0,
            glow: self.glow,
            glow_radius: self.glow_radius.0,
            glow_opacity: self.glow_opacity.0,
            scale_with_stage: self.scale_with_stage,
        }
        .sanitized()
    }

    pub fn update_from_runtime(&mut self, settings: AdvancedBrushSettings) {
        *self = Self::from_runtime(settings);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AdvancedBrushPreset {
    pub name: String,
    pub settings: AdvancedBrushPreferences,
}

impl Default for AdvancedBrushPreset {
    fn default() -> Self {
        Self {
            name: "Custom".to_string(),
            settings: AdvancedBrushPreferences::default(),
        }
    }
}

fn sanitize_advanced_brush_presets(presets: &mut Vec<AdvancedBrushPreset>) {
    let mut names = std::collections::HashSet::new();
    presets.retain_mut(|preset| {
        preset.name = preset.name.trim().chars().take(48).collect();
        !preset.name.is_empty() && names.insert(preset.name.to_ascii_lowercase())
    });
    presets.truncate(64);
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct OnlineChatSettings {
    pub width: u16,
    pub history_height: u16,
    pub room_sound: Option<std::path::PathBuf>,
    pub dm_sound: Option<std::path::PathBuf>,
}

impl Default for OnlineChatSettings {
    fn default() -> Self {
        Self {
            width: 460,
            history_height: 280,
            room_sound: None,
            dm_sound: None,
        }
    }
}

impl OnlineChatSettings {
    pub const WIDTH: std::ops::RangeInclusive<u16> = 180..=960;
    pub const HISTORY_HEIGHT: std::ops::RangeInclusive<u16> = 96..=600;

    pub fn canvas_size(&self, canvas: egui::Vec2) -> egui::Vec2 {
        let clamp = |value: u16, range: std::ops::RangeInclusive<u16>| {
            f32::from(value.clamp(*range.start(), *range.end()))
        };
        egui::vec2(
            clamp(self.width, Self::WIDTH).min((canvas.x - 24.0).max(80.0)),
            clamp(self.history_height, Self::HISTORY_HEIGHT).min((canvas.y - 114.0).max(48.0)),
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    #[serde(default)]
    pub language: Language,
    pub theme: Theme,
    /// Synchronize native frame presentation with display refresh.
    /// Changes take effect when the native window is recreated on restart.
    pub vertical_sync: bool,
    /// A frame rate counter in the stage's corner.
    #[serde(default)]
    pub show_fps: bool,
    /// Write recovery snapshots of unsaved documents in the background.
    #[serde(default = "default_autosave_enabled")]
    pub autosave_enabled: bool,
    #[serde(default = "default_autosave_interval_secs")]
    pub autosave_interval_secs: u32,
    pub brush_cap: BrushCap,
    /// Corners of new strokes.
    #[serde(default)]
    pub brush_join: BrushJoin,
    #[serde(default)]
    pub brush: BrushPreferences,
    /// The eraser's own nib, size, smoothing and dynamics, used while it is
    /// not synced with the brush.
    #[serde(default = "default_eraser")]
    pub eraser: BrushPreferences,
    /// Freehand pencil smoothing, independent of brush settings.
    pub pencil_smoothing: u8,
    /// How the pencil turns a drawn line into curves.
    #[serde(default)]
    pub pencil_mode: PencilMode,
    /// Drawing behaviour with no place in the Properties panel.
    #[serde(default)]
    pub drawing: DrawingPrefs,
    /// Snapping and the drawing tools' own switches.
    #[serde(default)]
    pub aids: DrawingAids,
    #[serde(default)]
    pub brush_mode: PersistBrushMode,
    #[serde(default)]
    pub advanced_brush: AdvancedBrushPreferences,
    /// User-created Advanced-brush presets shared by every project.
    #[serde(default)]
    pub advanced_brush_presets: Vec<AdvancedBrushPreset>,
    /// User-created easing curves shared by every project.
    #[serde(default)]
    pub easing_presets: Vec<EasingPreset>,
    /// Last panel arrangement and user-created workspace presets, shared by projects.
    #[serde(default)]
    pub workspace_layout: serde_json::Value,
    #[serde(default)]
    pub workspace_layout_presets: Vec<crate::workspace::LayoutPreset>,
    /// Which buttons the timeline bar shows.
    #[serde(default)]
    pub timeline_bar: TimelineBar,
    /// The timeline's layer parenting column.
    #[serde(default)]
    pub timeline_parenting_view: bool,
    pub onion_skin_during_playback: bool,
    /// Turns the scene's lights off while onion skin shows, so ghosts stay
    /// easy to see in a dark scene. 3D stays on either way.
    #[serde(default)]
    pub onion_unlit: bool,
    pub online_chat: OnlineChatSettings,
    /// Show what is being worked on in Discord, while Discord is open.
    #[serde(default = "default_true")]
    pub discord_presence: bool,
    /// Name the project there; off says only "Animating".
    #[serde(default = "default_true")]
    pub discord_show_project: bool,
    /// Another Discord application to show as, for trying one out.
    #[serde(default)]
    pub discord_application_id: String,
    /// How wide a frame is in the timeline (Ctrl+wheel there).
    #[serde(default = "default_timeline_frame_width")]
    pub timeline_frame_width: f32,
    /// How tall a layer row is (drag a row's bottom edge).
    #[serde(default = "default_timeline_row_height")]
    pub timeline_row_height: f32,
    /// How big the whole interface is drawn, 1.0 being the system's own
    /// size: as if the screen had fewer (or more) pixels, without changing
    /// them.
    #[serde(default = "default_ui_scale")]
    pub ui_scale: f32,
    /// How tall the library's preview is; its lower edge drags.
    #[serde(default = "default_library_preview_height")]
    pub library_preview_height: f32,
    /// Which backgrounds the library preview may put behind an item.
    #[serde(default)]
    pub library_backgrounds: PreviewBackgrounds,
    /// The timeline's motion: the playhead gliding, rows and switches
    /// easing, keyframes popping in. Off: everything snaps.
    #[serde(default = "default_true")]
    pub timeline_motion: bool,
    /// How round the corners of the timeline's keyframe blocks are, in
    /// points: 0 is square; past half a row's height they turn into pills.
    #[serde(default = "default_timeline_key_round")]
    pub timeline_key_round: f32,
    /// The little white shine on filled keyframe dots.
    #[serde(default = "default_true")]
    pub timeline_dot_shine: bool,
    /// Font name used inside the q0lang script editor. Resolved via
    /// `q0lang::fonts::resolve` at install time; if the system can't find
    /// it, falls back to bundled monospace and warns once in status.
    #[serde(default = "default_q0lang_font_name")]
    pub q0lang_font_name: String,
    #[serde(default = "default_q0lang_font_size")]
    pub q0lang_font_size: PersistFontSize,
    /// Visible-line-numbers toggle, tab width in spaces.
    #[serde(default = "default_q0lang_show_line_numbers")]
    pub q0lang_show_line_numbers: bool,
    #[serde(default = "default_q0lang_tab_width")]
    pub q0lang_tab_width: u8,
    /// q0lang editors show the code as blocks (Simple) instead of text.
    #[serde(default)]
    pub q0lang_simple: bool,
    /// Most recently opened projects, newest first.
    #[serde(default)]
    pub recent_projects: Vec<PathBuf>,
    /// Last directory chosen in q0enc. Shared by all export formats so the
    /// next dialog opens where the user was actually working.
    #[serde(default)]
    pub last_export_directory: Option<PathBuf>,
    /// PNG sequence ergonomics preference.
    #[serde(default = "default_png_sequence_create_subfolder")]
    pub png_sequence_create_subfolder: bool,
    /// Keyboard shortcut overrides shared by every project.
    #[serde(default)]
    pub hotkeys: HotkeySettings,
    #[serde(default)]
    pub nudge: NudgeSteps,
    /// Width of the timeline's layer-name column, independent of project data.
    #[serde(default = "default_timeline_layer_width")]
    pub timeline_layer_width: u16,
    /// Defaults carried into the next New Project dialog.
    #[serde(default = "default_new_project_width")]
    pub new_project_width: u16,
    #[serde(default = "default_new_project_height")]
    pub new_project_height: u16,
    #[serde(default = "default_new_project_fps")]
    pub new_project_fps: u16,
    #[serde(default = "default_new_project_frame_count")]
    pub new_project_frame_count: u16,
    /// The stage colour a new project starts with, last one chosen.
    #[serde(default = "default_new_project_background")]
    pub new_project_background: [u8; 3],
    /// Opt-in physics editor. While off, nothing of it is shown.
    #[serde(default)]
    pub physics_enabled: bool,
    /// Opt-in particle system. While off, nothing of it is shown.
    #[serde(default)]
    pub particles_enabled: bool,
    /// Opt-in light editor. While off its window and gizmos stay hidden;
    /// lights a project already has still shine.
    #[serde(default)]
    pub light_enabled: bool,
    #[serde(default)]
    pub sweeper: crate::sweeper::SweeperSettings,
    /// Installed plugins that are on, and their settings.
    #[serde(default)]
    pub plugins: crate::plugins::PluginPrefs,
    /// The editor's own mouse pointers and number-drag wrapping.
    #[serde(default)]
    pub cursors: crate::cursors::CursorSettings,
    /// Raster brushes chosen and changed, fill and picker options.
    #[serde(default)]
    pub raster: crate::raster::RasterPrefs,
}

fn default_q0lang_font_name() -> String {
    "Consolas".to_string()
}
fn default_q0lang_font_size() -> PersistFontSize {
    PersistFontSize(16.0)
}
fn default_q0lang_show_line_numbers() -> bool {
    true
}
fn default_autosave_enabled() -> bool {
    true
}
fn default_autosave_interval_secs() -> u32 {
    crate::autosave::DEFAULT_INTERVAL_SECS
}
fn default_q0lang_tab_width() -> u8 {
    4
}
fn default_png_sequence_create_subfolder() -> bool {
    true
}
fn default_new_project_background() -> [u8; 3] {
    [255, 255, 255]
}

fn default_new_project_width() -> u16 {
    crate::state::DEFAULT_STAGE_WIDTH
}
fn default_timeline_layer_width() -> u16 {
    174
}
fn default_new_project_height() -> u16 {
    crate::state::DEFAULT_STAGE_HEIGHT
}
fn default_new_project_fps() -> u16 {
    24
}
fn default_new_project_frame_count() -> u16 {
    24
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: Language::English,
            theme: Theme::default(),
            vertical_sync: true,
            show_fps: false,
            autosave_enabled: default_autosave_enabled(),
            autosave_interval_secs: default_autosave_interval_secs(),
            brush_cap: BrushCap::Round,
            brush_join: BrushJoin::Round,
            brush: BrushPreferences::default(),
            eraser: default_eraser(),
            pencil_smoothing: 50,
            pencil_mode: PencilMode::default(),
            drawing: DrawingPrefs::default(),
            aids: DrawingAids::default(),
            brush_mode: PersistBrushMode::Classic,
            advanced_brush: AdvancedBrushPreferences::default(),
            advanced_brush_presets: Vec::new(),
            easing_presets: Vec::new(),
            workspace_layout: serde_json::Value::Null,
            workspace_layout_presets: Vec::new(),
            timeline_bar: TimelineBar::default(),
            timeline_parenting_view: false,
            onion_skin_during_playback: false,
            onion_unlit: false,
            online_chat: OnlineChatSettings::default(),
            discord_presence: true,
            discord_show_project: true,
            discord_application_id: String::new(),
            timeline_frame_width: default_timeline_frame_width(),
            timeline_row_height: default_timeline_row_height(),
            timeline_motion: true,
            timeline_key_round: default_timeline_key_round(),
            timeline_dot_shine: true,
            ui_scale: default_ui_scale(),
            library_preview_height: default_library_preview_height(),
            library_backgrounds: PreviewBackgrounds::default(),
            q0lang_font_name: default_q0lang_font_name(),
            q0lang_font_size: default_q0lang_font_size(),
            q0lang_show_line_numbers: default_q0lang_show_line_numbers(),
            q0lang_simple: false,
            q0lang_tab_width: default_q0lang_tab_width(),
            recent_projects: Vec::new(),
            last_export_directory: None,
            png_sequence_create_subfolder: default_png_sequence_create_subfolder(),
            hotkeys: HotkeySettings::default(),
            nudge: NudgeSteps::default(),
            timeline_layer_width: default_timeline_layer_width(),
            new_project_width: default_new_project_width(),
            new_project_height: default_new_project_height(),
            new_project_fps: default_new_project_fps(),
            new_project_frame_count: default_new_project_frame_count(),
            new_project_background: default_new_project_background(),
            physics_enabled: false,
            particles_enabled: false,
            light_enabled: false,
            sweeper: Default::default(),
            plugins: Default::default(),
            cursors: Default::default(),
            raster: Default::default(),
        }
    }
}

fn migrate_legacy_timeline_focus_color(theme: &mut Theme) {
    const LEGACY_FIXED_PLAYHEAD: ColorRgb = ColorRgb::new(0xCC, 0x33, 0x33);
    if theme.playhead == LEGACY_FIXED_PLAYHEAD {
        theme.playhead = theme.accent;
    }
}

fn migrate_legacy_brush_glow(settings: &mut Settings) {
    if !settings.brush.glow {
        return;
    }
    let mut advanced = settings.advanced_brush.to_runtime();
    advanced.color = settings.brush.color.into();
    advanced.size = settings.brush.size.0;
    advanced.smoothing = settings.brush.smoothing;
    advanced.glow = true;
    settings.advanced_brush.update_from_runtime(advanced);
    settings.brush_mode = PersistBrushMode::Advanced;
    settings.brush.glow = false;
}

impl Settings {
    pub fn load() -> Self {
        let mut settings = match Self::path()
            .and_then(|path| read_limited(&path, MAX_SETTINGS_BYTES, "settings").ok())
        {
            Some(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            None => Self::default(),
        };
        // Persisted accents are user choices. The old default blue is also the
        // Light preset's accent, so its value cannot identify legacy settings.
        migrate_legacy_timeline_focus_color(&mut settings.theme);
        if settings.q0lang_font_name == "Impact" {
            settings.q0lang_font_name = default_q0lang_font_name();
        }
        if settings.q0lang_font_name.trim().is_empty() {
            settings.q0lang_font_name = default_q0lang_font_name();
        }
        if !settings.q0lang_font_size.0.is_finite() {
            settings.q0lang_font_size = default_q0lang_font_size();
        }
        settings.q0lang_font_size.0 = settings.q0lang_font_size.0.clamp(8.0, 72.0);
        settings.q0lang_tab_width = settings.q0lang_tab_width.clamp(1, 8);
        settings.autosave_interval_secs = settings.autosave_interval_secs.clamp(
            crate::autosave::MIN_INTERVAL_SECS,
            crate::autosave::MAX_INTERVAL_SECS,
        );
        settings.new_project_width = settings.new_project_width.clamp(1, 8192);
        settings.new_project_height = settings.new_project_height.clamp(1, 8192);
        settings.new_project_fps = settings.new_project_fps.clamp(1, 240);
        settings.new_project_frame_count = settings.new_project_frame_count.max(1);
        settings.timeline_layer_width = settings.timeline_layer_width.clamp(112, 520);
        settings.theme.canvas_background_darkening =
            settings.theme.canvas_background_darkening.min(100);
        // The experimental Glow checkbox used to live on Classic. Migrate it
        // once into Advanced instead of keeping a raster material inside the
        // Flash-style classic engine.
        migrate_legacy_brush_glow(&mut settings);
        sanitize_advanced_brush_presets(&mut settings.advanced_brush_presets);
        crate::easing::sanitize_library(&mut settings.easing_presets);
        crate::workspace::sanitize_presets(&mut settings.workspace_layout_presets);
        settings.hotkeys.sanitize();
        settings.nudge.sanitize();
        settings.prune_recent();
        settings
    }

    pub fn save(&self) {
        let _ = self.try_save();
    }

    pub fn try_save(&self) -> std::io::Result<()> {
        let Some(path) = Self::path() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "settings directory is unavailable",
            ));
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        crate::file_io::write_bytes_atomic(&path, &bytes)
    }

    pub fn path() -> Option<PathBuf> {
        // Unit tests drive real editors that save their settings; they must
        // never write over the settings of the person running them.
        if cfg!(test) {
            return None;
        }
        Some(dirs::config_dir()?.join("q0editor").join("settings.json"))
    }

    pub fn push_recent(&mut self, path: &Path) {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.recent_projects.retain(|item| item != &canonical);
        self.recent_projects.insert(0, canonical);
        self.recent_projects.truncate(10);
    }

    pub fn prune_recent(&mut self) {
        let mut seen = std::collections::HashSet::new();
        self.recent_projects
            .retain(|path| path.is_file() && seen.insert(path.clone()));
        self.recent_projects.truncate(10);
    }
}

fn read_limited(path: &Path, max_bytes: u64, label: &str) -> std::io::Result<Vec<u8>> {
    let size = std::fs::metadata(path)?.len();
    if size > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{label} file is too large ({size} bytes; limit is {max_bytes})"),
        ));
    }
    let bytes = std::fs::read(path)?;
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{label} file grew beyond the {max_bytes}-byte limit while it was being read"),
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_buttons_switched_off_survive_a_version_without_them() {
        let bar: TimelineBar =
            serde_json::from_str(r#"{"hidden": ["layer_up", "a_button_from_later"]}"#).unwrap();
        assert!(!bar.shows(TimelineButton::LayerUp));
        assert!(bar.shows(TimelineButton::Play));
        assert!(TimelineButton::ALL
            .iter()
            .all(|button| *button != TimelineButton::Unknown && !button.label().is_empty()));
    }

    #[test]
    fn missing_settings_fields_use_current_defaults() {
        let settings: Settings = serde_json::from_str("{}").expect("deserialize old settings");
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn q7s_roundtrips_typography_style_packs_and_reworked_blue_light_theme() {
        let light_preset = Theme::PRESETS
            .iter()
            .find(|p| p.id == "light")
            .expect("light preset exists");
        let mut theme = Theme::from_builtin(light_preset);
        // Reworked Light theme stays blue with crisp light surfaces and readable spans.
        assert!(theme.accent.b > theme.accent.r);
        assert!(theme.panel.b > theme.panel.r);
        assert!(theme.window.b > theme.window.r);
        assert!(
            theme.extension.b > 0xD0,
            "light span fill should be bright cool blue-grey"
        );

        theme.ui_font = Some("Tahoma".to_string());
        theme.ui_font_size = Some(16);
        theme.ui_style = UiStyle::GlassSoft;
        theme.surface_style = SurfaceStyle::Aurora;
        theme.timeline_style = TimelineStyle::CelSheet;
        theme.toolbar_style = ToolbarStyle::FloatingPills;
        theme.stage_style = StageStyle::Lightbox;
        theme.ui_density = UiDensity::Compact;
        theme.panel_borders = PanelBorders::Accent;
        theme.control_shape = ControlShape::Pill;

        let dir = std::env::temp_dir().join(format!("q0editor_q7s_styles_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("flash_blue.q7s");
        theme.write_q7s(&path, "Flash Blue").expect("write q7s");
        let (name, loaded) = Theme::read_q7s(&path).expect("read q7s");
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(name, "Flash Blue");
        assert_eq!(loaded.ui_font.as_deref(), Some("Tahoma"));
        assert_eq!(loaded.ui_font_size, Some(16));
        assert_eq!(loaded.ui_style, UiStyle::GlassSoft);
        assert_eq!(loaded.surface_style, SurfaceStyle::Aurora);
        assert_eq!(loaded.timeline_style, TimelineStyle::CelSheet);
        assert_eq!(loaded.toolbar_style, ToolbarStyle::FloatingPills);
        assert_eq!(loaded.stage_style, StageStyle::Lightbox);
        assert_eq!(loaded.ui_density, UiDensity::Compact);
        assert_eq!(loaded.panel_borders, PanelBorders::Accent);
        assert_eq!(loaded.control_shape, ControlShape::Pill);

        // Apply exercises every style pack enum variant without panicking.
        let ctx = egui::Context::default();
        for ui_style in UiStyle::ALL {
            for density in UiDensity::ALL {
                for borders in PanelBorders::ALL {
                    for corners in ControlShape::ALL {
                        let mut probe = loaded.clone();
                        probe.ui_style = ui_style;
                        probe.ui_density = density;
                        probe.panel_borders = borders;
                        probe.control_shape = corners;
                        probe.apply(&ctx);
                    }
                }
            }
        }
        loaded.apply(&ctx);
        let body = ctx
            .style()
            .text_styles
            .get(&egui::TextStyle::Body)
            .expect("body style")
            .size;
        assert!(
            (body - 16.0).abs() < 0.01,
            "expected 16 pt body font, got {body}"
        );
    }

    #[test]
    fn gradients_follow_the_palette_until_pinned_and_survive_q7s() {
        let mut theme = Theme::default();
        assert!(theme.gradients.is_none());
        let before = theme.gradients();
        theme.accent = ColorRgb::new(0x10, 0x80, 0xF0);
        assert_ne!(
            theme.gradients().selected,
            before.selected,
            "derived ones follow the accent"
        );

        let mut pinned = theme.gradients();
        pinned.bar.top = ColorRgb::new(1, 2, 3);
        pinned.enabled = false;
        theme.gradients = Some(pinned);
        let encoded = serde_json::to_string(&theme).expect("serialize theme");
        let decoded: Theme = serde_json::from_str(&encoded).expect("deserialize theme");
        assert_eq!(decoded.gradients(), pinned);

        let preset = Theme::from_builtin(
            Theme::PRESETS
                .iter()
                .find(|preset| preset.id == "dracula")
                .expect("dracula"),
        );
        assert!(preset.gradients.is_some(), "presets bring their own");
    }

    #[test]
    fn old_themes_default_to_auto_trim_and_keep_custom_stops() {
        let mut old = serde_json::to_value(Theme::default()).unwrap();
        old.as_object_mut().unwrap().remove("surface_style");
        let mut theme: Theme = serde_json::from_value(old).unwrap();
        assert_eq!(theme.surface_style, SurfaceStyle::Auto);
        theme.ui_style = UiStyle::RetroBevel;
        let mut gradients = theme.gradients();
        gradients.bar.bottom = ColorRgb::new(44, 68, 94);
        theme.gradients = Some(gradients);
        let chrome = crate::ui::Chrome::from_theme(&theme);
        assert_eq!(chrome.bar, gradients.bar.to_color32());
        assert_eq!(chrome.panel, gradients.panel.to_color32());
        assert_eq!(chrome.window_flat, theme.window.to_color32());
    }

    #[test]
    fn symbol_edit_mask_round_trips_and_defaults_for_old_themes() {
        let theme = Theme {
            symbol_edit_mask: ColorRgb::new(7, 8, 9),
            library_preview_light: ColorRgb::new(230, 220, 210),
            library_preview_dark: ColorRgb::new(10, 20, 30),
            ..Theme::default()
        };
        let encoded = serde_json::to_string(&theme).expect("serialize theme");
        let decoded: Theme = serde_json::from_str(&encoded).expect("deserialize theme");
        assert_eq!(decoded.symbol_edit_mask, ColorRgb::new(7, 8, 9));
        assert_eq!(decoded.library_preview_light, ColorRgb::new(230, 220, 210));
        assert_eq!(decoded.library_preview_dark, ColorRgb::new(10, 20, 30));

        let mut value = serde_json::to_value(Theme::default()).expect("theme json");
        let object = value.as_object_mut().expect("theme object");
        object.remove("symbol_edit_mask");
        object.remove("library_preview_light");
        object.remove("library_preview_dark");
        let old: Theme = serde_json::from_value(value).expect("old q7s theme");
        assert_eq!(old.symbol_edit_mask, default_symbol_edit_mask());
        assert_eq!(old.library_preview_light, default_library_preview_light());
        assert_eq!(old.library_preview_dark, default_library_preview_dark());
    }

    #[test]
    fn builtins_follow_the_shared_theme_catalogue() {
        assert_eq!(Theme::PRESETS, q0theme::BUILTIN_THEMES);
        for preset in Theme::PRESETS {
            let theme = Theme::from_builtin(preset);
            assert_eq!(theme.accent, preset.accent.into(), "{} accent", preset.name);
            assert_eq!(theme.playhead, theme.accent, "{} playhead", preset.name);
            assert_eq!(theme.panel, preset.panel.into(), "{} panel", preset.name);
            assert_eq!(theme.window, preset.window.into(), "{} window", preset.name);
            assert_eq!(theme.deep_bg, preset.deep_bg.into(), "{} deep", preset.name);
            assert_eq!(theme.text, preset.text.into(), "{} text", preset.name);
            assert_eq!(
                theme.text_dim,
                preset.text_dim.into(),
                "{} dim",
                preset.name
            );
            assert_eq!(
                theme.stroke_dark,
                preset.stroke_dark.into(),
                "{} stroke",
                preset.name
            );
        }
    }

    #[test]
    fn legacy_fixed_red_playhead_migrates_to_the_current_theme_accent() {
        let mut theme = Theme {
            accent: ColorRgb::new(0x26, 0x8B, 0xD2),
            playhead: ColorRgb::new(0xCC, 0x33, 0x33),
            ..Theme::default()
        };

        migrate_legacy_timeline_focus_color(&mut theme);
        assert_eq!(theme.playhead, theme.accent);

        let custom = ColorRgb::new(0x12, 0x34, 0x56);
        theme.playhead = custom;
        migrate_legacy_timeline_focus_color(&mut theme);
        assert_eq!(theme.playhead, custom);
    }

    #[test]
    fn brush_preferences_round_trip_and_bound_untrusted_values() {
        let runtime = BrushSettings {
            color: Rgba {
                r: 12,
                g: 34,
                b: 56,
                a: 78,
            },
            size: 27.5,
            smoothing: 83,
            nib: BrushNib::Backslash,
            pressure_size: true,
            velocity_size: true,
            velocity_grows: true,
            dynamics_sensitivity: 77,
            dynamics_min_size: 0.15,
            scale_with_stage: false,
            sync_with_eraser: false,
        };
        let encoded = serde_json::to_string(&BrushPreferences::from_runtime(runtime))
            .expect("serialize brush settings");
        let decoded: BrushPreferences =
            serde_json::from_str(&encoded).expect("deserialize brush settings");
        assert_eq!(decoded.to_runtime(), runtime);
        assert!(
            !decoded.glow,
            "new classic preferences never write legacy glow"
        );

        let legacy_without_glow: BrushPreferences = serde_json::from_str(
            r#"{"color":{"r":1,"g":2,"b":3,"a":255},"size":10.0,"smoothing":50,"nib":"Circle","scale_with_stage":true,"sync_with_eraser":true}"#,
        )
        .expect("old brush settings without glow");
        assert!(!legacy_without_glow.glow);

        for nib in BrushNib::ALL {
            let runtime = BrushSettings { nib, ..runtime };
            let encoded = serde_json::to_string(&BrushPreferences::from_runtime(runtime))
                .expect("serialize every nib");
            let decoded: BrushPreferences =
                serde_json::from_str(&encoded).expect("deserialize every nib");
            assert_eq!(decoded.to_runtime().nib, nib);
        }

        let unsafe_values: BrushPreferences = serde_json::from_str(
            r#"{
                "color":{"r":1,"g":2,"b":3,"a":4},
                "size":null,
                "smoothing":255,
                "nib":"Circle",
                "scale_with_stage":true,
                "sync_with_eraser":true
            }"#,
        )
        .unwrap_or_else(|_| BrushPreferences {
            size: PersistBrushSize(f32::NAN),
            smoothing: 255,
            ..BrushPreferences::default()
        });
        let bounded = unsafe_values.to_runtime();
        assert!(bounded.size.is_finite());
        assert!((0.1..=512.0).contains(&bounded.size));
        assert_eq!(bounded.smoothing, 100);
    }

    #[test]
    fn legacy_classic_glow_migrates_into_advanced_mode_once() {
        let mut settings = Settings::default();
        settings.brush.glow = true;
        settings.brush.color = ColorRgba {
            r: 11,
            g: 22,
            b: 33,
            a: 144,
        };
        settings.brush.size = PersistBrushSize(27.0);
        settings.brush.smoothing = 73;

        migrate_legacy_brush_glow(&mut settings);

        assert_eq!(settings.brush_mode, PersistBrushMode::Advanced);
        assert!(!settings.brush.glow);
        let advanced = settings.advanced_brush.to_runtime();
        assert!(advanced.glow);
        assert_eq!(
            advanced.color,
            Rgba {
                r: 11,
                g: 22,
                b: 33,
                a: 144
            }
        );
        assert_eq!(advanced.size, 27.0);
        assert_eq!(advanced.smoothing, 73);

        let once = settings.advanced_brush;
        migrate_legacy_brush_glow(&mut settings);
        assert_eq!(
            settings.advanced_brush, once,
            "migration must be idempotent"
        );
    }

    #[test]
    fn advanced_brush_preferences_round_trip_every_dynamic_field() {
        let runtime = AdvancedBrushSettings {
            color: Rgba {
                r: 12,
                g: 34,
                b: 56,
                a: 178,
            },
            size: 37.5,
            smoothing: 71,
            stabilizer: 63,
            roundness: 0.31,
            angle_degrees: -47.0,
            auto_angle: true,
            taper_start: 0.12,
            taper_end: 0.28,
            pressure_size: true,
            pressure_min_size: 0.16,
            velocity_size: 0.72,
            glow: true,
            glow_radius: 19.0,
            glow_opacity: 0.44,
            scale_with_stage: false,
        };
        let encoded = serde_json::to_string(&AdvancedBrushPreferences::from_runtime(runtime))
            .expect("serialize advanced brush");
        let decoded: AdvancedBrushPreferences =
            serde_json::from_str(&encoded).expect("deserialize advanced brush");
        assert_eq!(decoded.to_runtime(), runtime.sanitized());
    }

    #[test]
    fn advanced_brush_custom_library_round_trips_in_global_settings() {
        let runtime = AdvancedBrushSettings {
            glow: true,
            stabilizer: 88,
            ..AdvancedBrushSettings::default()
        };
        let mut settings = Settings {
            brush_mode: PersistBrushMode::Advanced,
            advanced_brush: AdvancedBrushPreferences::from_runtime(runtime),
            ..Settings::default()
        };
        settings.advanced_brush_presets.push(AdvancedBrushPreset {
            name: "q0 glow ink".to_string(),
            settings: AdvancedBrushPreferences::from_runtime(runtime),
        });
        let encoded = serde_json::to_vec(&settings).expect("serialize settings");
        let decoded: Settings = serde_json::from_slice(&encoded).expect("deserialize settings");
        assert_eq!(decoded.brush_mode, PersistBrushMode::Advanced);
        assert_eq!(
            decoded.advanced_brush_presets,
            settings.advanced_brush_presets
        );
        assert_eq!(decoded.advanced_brush.to_runtime(), runtime.sanitized());
    }

    #[test]
    fn easing_preset_library_survives_settings_roundtrip() {
        let mut settings = Settings::default();
        settings.easing_presets.push(EasingPreset::from_curve(
            "impact bounce",
            crate::easing::CubicCurve {
                x1: 0.15,
                y1: -0.75,
                x2: 0.82,
                y2: 1.5,
            },
        ));
        let bytes = serde_json::to_vec(&settings).expect("serialize settings");
        let decoded: Settings = serde_json::from_slice(&bytes).expect("deserialize settings");
        assert_eq!(decoded.easing_presets, settings.easing_presets);
    }

    #[test]
    fn recent_projects_are_deduplicated_and_capped() {
        let mut settings = Settings::default();
        for index in 0..12 {
            settings.push_recent(Path::new(&format!("project-{index}.q1s")));
        }
        settings.push_recent(Path::new("project-5.q1s"));

        assert_eq!(settings.recent_projects.len(), 10);
        assert!(settings.recent_projects[0].ends_with("project-5.q1s"));
        assert_eq!(
            settings
                .recent_projects
                .iter()
                .filter(|path| path.ends_with("project-5.q1s"))
                .count(),
            1
        );
    }

    #[test]
    fn drawing_rotate_settings_default_and_roundtrip() {
        let legacy: DrawingPrefs =
            serde_json::from_str(r#"{"rotate_size": 2.0}"#).expect("legacy json should load");
        assert_eq!(legacy.rotate_mode, RotateMode::Corners);
        assert_eq!(legacy.rotate_size, 2.0);
        assert!(legacy.rotate_circle_visible);
        assert_eq!(legacy.rotate_circle_size, 1.0);
        assert!(!legacy.rotate_angle_guide);

        // Previous `"circle"` enum value maps cleanly to `OuterCircle`.
        let aliased: DrawingPrefs = serde_json::from_str(r#"{"rotate_mode": "circle"}"#)
            .expect("aliased circle mode should load");
        assert_eq!(aliased.rotate_mode, RotateMode::OuterCircle);

        let custom = DrawingPrefs {
            rotate_mode: RotateMode::CornerCircles,
            rotate_circle_visible: false,
            rotate_circle_size: 1.75,
            rotate_angle_guide: true,
            ..DrawingPrefs::default()
        };
        let json = serde_json::to_string(&custom).expect("serialize drawing prefs");
        let parsed: DrawingPrefs = serde_json::from_str(&json).expect("deserialize drawing prefs");
        assert_eq!(parsed, custom);
    }
}

/// A button on the timeline bar that can be switched off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineButton {
    Camera,
    Delete,
    AddLayer,
    AddFolder,
    AddMask,
    LayerUp,
    LayerDown,
    Indent,
    Outdent,
    NewSymbol,
    InsertFrame,
    Keyframe,
    BlankKeyframe,
    RemoveColumns,
    MotionTween,
    ShapeTween,
    First,
    Previous,
    Play,
    Next,
    Last,
    Record,
    FrameNumber,
    LoopRange,
    Labels,
    Onion,
    EditFrames,
    Fps,
    /// A button a later version has and this one does not.
    #[serde(other)]
    Unknown,
}

impl TimelineButton {
    /// Every button, in the order the bar shows them.
    pub const ALL: [Self; 28] = [
        Self::Camera,
        Self::Delete,
        Self::AddLayer,
        Self::AddFolder,
        Self::AddMask,
        Self::LayerUp,
        Self::LayerDown,
        Self::Indent,
        Self::Outdent,
        Self::NewSymbol,
        Self::InsertFrame,
        Self::Keyframe,
        Self::BlankKeyframe,
        Self::RemoveColumns,
        Self::MotionTween,
        Self::ShapeTween,
        Self::First,
        Self::Previous,
        Self::Play,
        Self::Next,
        Self::Last,
        Self::Record,
        Self::FrameNumber,
        Self::LoopRange,
        Self::Labels,
        Self::Onion,
        Self::EditFrames,
        Self::Fps,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Camera => "Camera track",
            Self::Delete => "Delete",
            Self::AddLayer => "New layer",
            Self::AddFolder => "New folder",
            Self::AddMask => "New mask",
            Self::LayerUp => "Layer up",
            Self::LayerDown => "Layer down",
            Self::Indent => "Into folder",
            Self::Outdent => "Out of folder",
            Self::NewSymbol => "New symbol",
            Self::InsertFrame => "Insert frame",
            Self::Keyframe => "Keyframe",
            Self::BlankKeyframe => "Blank keyframe",
            Self::RemoveColumns => "Remove columns",
            Self::MotionTween => "Motion tween",
            Self::ShapeTween => "Shape tween",
            Self::First => "First frame",
            Self::Previous => "Previous frame",
            Self::Play => "Play",
            Self::Next => "Next frame",
            Self::Last => "Last frame",
            Self::Record => "Record",
            Self::FrameNumber => "Frame number",
            Self::LoopRange => "Loop range",
            Self::Labels => "Labels",
            Self::Onion => "Onion skin",
            Self::EditFrames => "Edit frames",
            Self::Fps => "Frame rate",
            Self::Unknown => "",
        }
    }
}

/// The timeline bar's buttons the person switched off.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TimelineBar {
    pub hidden: std::collections::BTreeSet<TimelineButton>,
}

impl TimelineBar {
    pub fn shows(&self, button: TimelineButton) -> bool {
        !self.hidden.contains(&button)
    }
}

pub(crate) const TIMELINE_FRAME_WIDTHS: std::ops::RangeInclusive<f32> = 4.0..=64.0;
pub(crate) const TIMELINE_ROW_HEIGHTS: std::ops::RangeInclusive<f32> = 16.0..=160.0;

fn default_timeline_frame_width() -> f32 {
    12.0
}

fn default_timeline_row_height() -> f32 {
    26.0
}

fn default_timeline_key_round() -> f32 {
    4.0
}

fn default_ui_scale() -> f32 {
    1.0
}

/// How the pencil turns a drawn line into curves, after Animate's pencil
/// modes.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum PencilMode {
    /// Keeps the line as drawn, wobbles and all, with as few points as that
    /// takes.
    Ink,
    /// Evens the line out into smooth curves, keeping sharp turns.
    #[default]
    Smooth,
    /// Stretches that run nearly straight become straight lines.
    Straighten,
}

/// How the transform box's rotation zone works.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RotateMode {
    /// Four curved rotation zones just outside the transform box's corners (default).
    #[default]
    Corners,
    /// A circle around each corner of the transform box that fades in as the
    /// pointer nears it; dragging inside it (outside the box and handles) turns
    /// the selection.
    CornerCircles,
    /// One large circle around the whole transform box that fades in as the
    /// pointer nears it; dragging inside it (outside the box and handles) turns
    /// the selection.
    #[serde(alias = "circle")]
    OuterCircle,
}

impl RotateMode {
    pub const ALL: [Self; 3] = [Self::Corners, Self::CornerCircles, Self::OuterCircle];

    pub fn label(self) -> &'static str {
        match self {
            Self::Corners => "Corner grips",
            Self::CornerCircles => "Corner circles",
            Self::OuterCircle => "Outer circle",
        }
    }
}

/// Drawing behaviour that has no place in the Properties panel.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DrawingPrefs {
    /// A pencil line that ends where it began closes on itself.
    pub join_ends: bool,
    /// The angle, in degrees, Shift turns things by and points lines along.
    pub shift_angle: f32,
    /// How near, in screen pixels, a point must come to snap.
    pub snap_reach: f32,
    /// How near, in screen pixels, a click must come to pick a thin line.
    pub pick_reach: f32,
    /// A shape or line becomes the selection once it is drawn.
    pub select_drawn: bool,
    /// The Select tool comes back after a rectangle, oval or line.
    pub then_select: bool,
    /// Which transform-box rotation interaction is active.
    pub rotate_mode: RotateMode,
    /// How big the rotate grips past the transform box's corners are, and
    /// how far out they sit: 1 is the size they once had.
    pub rotate_size: f32,
    /// Whether the rotation circle(s) are drawn in circle modes.
    /// Rotation still works inside them when hidden.
    pub rotate_circle_visible: bool,
    /// Size multiplier for the rotation circle(s) in circle modes.
    pub rotate_circle_size: f32,
    /// Show an angle arc and degree readout while actively rotating. Off by default.
    pub rotate_angle_guide: bool,
}

impl Default for DrawingPrefs {
    fn default() -> Self {
        Self {
            join_ends: true,
            shift_angle: 45.0,
            snap_reach: 10.0,
            pick_reach: 3.0,
            select_drawn: false,
            then_select: false,
            rotate_mode: RotateMode::Corners,
            rotate_size: 2.25,
            rotate_circle_visible: true,
            rotate_circle_size: 1.0,
            rotate_angle_guide: false,
        }
    }
}

/// The angles Shift may step by.
pub(crate) const SHIFT_ANGLES: [f32; 5] = [15.0, 22.5, 30.0, 45.0, 90.0];

pub(crate) fn default_library_preview_height() -> f32 {
    142.0
}

/// The backgrounds the library preview picks from to make an item read:
/// light behind dark art, dark behind light art, a checkerboard behind art
/// with both or with see-through parts. Each can be ruled out; the preview
/// then takes the next best one left.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PreviewBackgrounds {
    pub light: bool,
    pub dark: bool,
    pub checker: bool,
}

impl Default for PreviewBackgrounds {
    fn default() -> Self {
        Self {
            light: true,
            dark: true,
            checker: true,
        }
    }
}

impl PreviewBackgrounds {
    /// One bit each: light 1, dark 2, checkerboard 4. None at all counts as
    /// all of them.
    pub(crate) fn mask(self) -> u8 {
        let mask = u8::from(self.light) | u8::from(self.dark) << 1 | u8::from(self.checker) << 2;
        if mask == 0 {
            0b111
        } else {
            mask
        }
    }
}

/// The interface sizes Appearance offers.
pub(crate) const UI_SCALES: [f32; 9] = [0.75, 0.85, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0];

fn default_true() -> bool {
    true
}

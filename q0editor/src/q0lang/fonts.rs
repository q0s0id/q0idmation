//! System font loader for the q0lang editor.
//!
//! egui uses its own font registry rather than resolving family names through
//! the operating system. This module:
//!   1. Maintains a list of well-known Windows and Linux/Unix fonts and their
//!      typical filenames in system and per-user font directories.
//!   2. Reads the file from disk and registers it with egui under a
//!      stable family name (`q0lang`), so the script editor can pick it
//!      up via `FontId::new(size, FontFamily::Name("q0lang".into()))`.
//!   3. Keeps egui's built-in monospace fonts as fallbacks, so missing
//!      glyphs do not turn the editor text into boxes.

#[cfg(not(windows))]
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use egui::{Context, FontData, FontDefinitions, FontFamily};

/// Stable family name registered in egui.  Pick this in any `FontId` and
/// the script editor will render with the user's chosen font.
pub const Q0LANG_FAMILY: &str = "q0lang";

/// Display name → typical font filenames (any of these), tried in order.
/// Filenames vary by OS install (regular vs bold vs variant), so each entry
/// is a best-effort hit list.
pub fn known_fonts() -> &'static [(&'static str, &'static [&'static str])] {
    &[
        ("Impact", &["impact.ttf"]),
        (
            "Arial",
            &[
                "arial.ttf",
                "ariblk.ttf",
                "LiberationSans-Regular.ttf",
                "DejaVuSans.ttf",
            ],
        ),
        ("Arial Black", &["ariblk.ttf"]),
        (
            "Consolas",
            &[
                "consola.ttf",
                "DejaVuSansMono.ttf",
                "LiberationMono-Regular.ttf",
                "NotoSansMono-Regular.ttf",
            ],
        ),
        (
            "Courier New",
            &[
                "cour.ttf",
                "couri.ttf",
                "LiberationMono-Regular.ttf",
                "DejaVuSansMono.ttf",
            ],
        ),
        ("Tahoma", &["tahoma.ttf"]),
        ("Verdana", &["verdana.ttf", "DejaVuSans.ttf"]),
        ("Segoe UI", &["segoeui.ttf"]),
        ("Segoe UI Mono", &["segoeuib.ttf"]),
        (
            "Times New Roman",
            &[
                "times.ttf",
                "LiberationSerif-Regular.ttf",
                "DejaVuSerif.ttf",
            ],
        ),
        ("Comic Sans MS", &["comic.ttf"]),
        ("Trebuchet MS", &["trebuc.ttf"]),
        ("Georgia", &["georgia.ttf"]),
        ("Lucida Console", &["lucon.ttf"]),
        ("Cascadia Mono", &["CascadiaMono.ttf"]),
        ("Cascadia Code", &["CascadiaCode.ttf"]),
        ("DejaVu Sans Mono", &["DejaVuSansMono.ttf"]),
        ("Liberation Mono", &["LiberationMono-Regular.ttf"]),
        ("Noto Sans Mono", &["NotoSansMono-Regular.ttf"]),
        (
            "Ubuntu Mono",
            &["UbuntuMono-R.ttf", "UbuntuMono-Regular.ttf"],
        ),
        ("JetBrains Mono", &["JetBrainsMono-Regular.ttf"]),
        ("Fira Code", &["FiraCode-Regular.ttf", "FiraCode-VF.ttf"]),
        ("DejaVu Sans", &["DejaVuSans.ttf"]),
        ("Liberation Sans", &["LiberationSans-Regular.ttf"]),
        ("Noto Sans", &["NotoSans-Regular.ttf"]),
    ]
}

/// Search paths the current OS uses for installed fonts.
fn font_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(windows)]
    {
        if let Ok(windir) = std::env::var("WINDIR") {
            dirs.push(PathBuf::from(windir).join("Fonts"));
        } else {
            dirs.push(PathBuf::from(r"C:\Windows\Fonts"));
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            dirs.push(
                PathBuf::from(local)
                    .join("Microsoft")
                    .join("Windows")
                    .join("Fonts"),
            );
        }
    }
    #[cfg(not(windows))]
    {
        for dir in [
            "/usr/share/fonts",
            "/usr/local/share/fonts",
            "/System/Library/Fonts",
            "/Library/Fonts",
        ] {
            dirs.push(PathBuf::from(dir));
        }
        #[cfg(target_os = "android")]
        for dir in ["/system/fonts", "/product/fonts", "/system_ext/fonts"] {
            dirs.push(PathBuf::from(dir));
        }
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            dirs.push(home.join(".local/share/fonts"));
            dirs.push(home.join(".fonts"));
            dirs.push(home.join("Library/Fonts"));
        }
    }
    dirs
}

/// On Unix/Linux, fonts live in nested subdirectories like
/// `/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf`. Index them once by
/// lowercase filename so lookups and `available_fonts` stay fast.
#[cfg(not(windows))]
fn font_file_index() -> &'static HashMap<String, PathBuf> {
    static INDEX: OnceLock<HashMap<String, PathBuf>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut map = HashMap::new();
        let mut stack = font_dirs();
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let path = entry.path();
                if kind.is_dir() {
                    stack.push(path);
                } else if kind.is_file() || kind.is_symlink() {
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        map.entry(name.to_ascii_lowercase()).or_insert(path);
                    }
                }
            }
        }
        map
    })
}

fn resolve_font_file(filename: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        for dir in font_dirs() {
            let path = dir.join(filename);
            if path.is_file() {
                return Some(path);
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        font_file_index()
            .get(&filename.to_ascii_lowercase())
            .cloned()
    }
}

/// Try every typical filename of `display_name` against every search dir
/// and return the first hit's bytes.
pub fn load_font_bytes(display_name: &str) -> Option<Vec<u8>> {
    let entries = known_fonts();
    let candidates = entries
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(display_name))
        .map(|(_, files)| *files)
        .unwrap_or(&[]);
    for filename in candidates {
        if let Some(path) = resolve_font_file(filename) {
            if let Ok(bytes) = std::fs::read(&path) {
                return Some(bytes);
            }
        }
    }
    None
}

/// Try to load raw font bytes + face index for any installed system font name,
/// checking the full system font catalogue first and falling back to the fast
/// built-in filename table while the catalogue finishes indexing on startup.
pub fn load_ui_font_bytes(display_name: &str) -> Option<(Vec<u8>, u32)> {
    if let Some(font) = crate::text_fonts::find(display_name) {
        if let Ok(bytes) = std::fs::read(&font.path) {
            return Some((bytes, font.index));
        }
    }
    load_font_bytes(display_name).map(|bytes| (bytes, 0))
}

/// Install a font by display name into the egui context under
/// `Q0LANG_FAMILY`, keeping the default built-in UI font.
pub fn install(ctx: &Context, display_name: &str) -> bool {
    install_with_ui(ctx, None, display_name).1
}

/// Install both the optional application UI font (prepended to `Proportional`
/// with built-in & script fallbacks kept behind it) and the `q0lang` editor
/// font in a single `ctx.set_fonts` call. Returns `(ui_installed, q0lang_installed)`.
pub fn install_with_ui(
    ctx: &Context,
    ui_font: Option<&str>,
    q0lang_display_name: &str,
) -> (bool, bool) {
    let mut defs = FontDefinitions::default();
    add_script_fallbacks(&mut defs);

    let mut ui_installed = ui_font.is_none();
    if let Some(name) = ui_font.map(str::trim).filter(|name| !name.is_empty()) {
        if let Some((bytes, index)) = load_ui_font_bytes(name) {
            let mut data = FontData::from_owned(bytes);
            data.index = index;
            defs.font_data.insert("ui_user".to_string(), data);
            let chain = defs.families.entry(FontFamily::Proportional).or_default();
            chain.retain(|entry| entry != "ui_user");
            chain.insert(0, "ui_user".to_string());
            ui_installed = true;
        }
    }

    let mut q0lang_installed = false;
    if let Some((bytes, index)) = load_ui_font_bytes(q0lang_display_name) {
        let mut data = FontData::from_owned(bytes);
        data.index = index;
        defs.font_data.insert("q0lang_user".to_string(), data);
        let mut chain = vec!["q0lang_user".to_string()];
        if let Some(fallbacks) = defs.families.get(&FontFamily::Monospace) {
            for font in fallbacks {
                if !chain.contains(font) {
                    chain.push(font.clone());
                }
            }
        }
        defs.families
            .insert(FontFamily::Name(Arc::from(Q0LANG_FAMILY)), chain);
        q0lang_installed = true;
    } else {
        let monospace_chain = defs
            .families
            .get(&FontFamily::Monospace)
            .cloned()
            .unwrap_or_default();
        defs.families
            .insert(FontFamily::Name(Arc::from(Q0LANG_FAMILY)), monospace_chain);
    }
    ctx.set_fonts(defs);
    (ui_installed, q0lang_installed)
}

/// System fonts covering scripts egui's own fonts lack, file and face
/// index: Chinese, Japanese and Korean names in imported FLA files, and
/// symbols. Windows first, then Linux, then Android's system fonts.
const SCRIPT_FALLBACKS: [(&str, u32); 11] = [
    ("msyh.ttc", 0),
    ("YuGothR.ttc", 0),
    ("malgun.ttf", 0),
    ("seguisym.ttf", 0),
    ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 0),
    ("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc", 0),
    (
        "/usr/share/fonts/truetype/noto/NotoSansSymbols-Regular.ttf",
        0,
    ),
    ("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", 0),
    ("/system/fonts/NotoSansCJK-Regular.ttc", 0),
    ("/system/fonts/NotoSansSymbols-Regular-Subsetted.ttf", 0),
    ("/system/fonts/DroidSansFallback.ttf", 0),
];

/// egui 0.27 clones owned font bytes both when it keeps the definitions and
/// when it parses them. The large CJK collections must instead have one stable
/// backing store. This bounded cache lives as long as egui's borrowed slices.
static SCRIPT_FALLBACK_DATA: [OnceLock<Option<FallbackFontBytes>>; SCRIPT_FALLBACKS.len()] =
    [const { OnceLock::new() }; SCRIPT_FALLBACKS.len()];

enum FallbackFontBytes {
    #[cfg(windows)]
    Mapped {
        bytes: memmap2::Mmap,
        // Keep the share-mode guard alive as long as the borrowed mapping.
        _file: std::fs::File,
    },
    Owned(Box<[u8]>),
}

impl FallbackFontBytes {
    fn load(path: &Path) -> std::io::Result<Self> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;

            // FILE_SHARE_READ permits other readers but prevents writes and
            // deletion for the entire lifetime of the mapping and its handle.
            if let Ok(file) = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(path)
            {
                // SAFETY: the retained file handle denies modification and
                // truncation. The mapping is read-only and is never dropped
                // while egui can borrow it from SCRIPT_FALLBACK_DATA.
                if let Ok(bytes) = unsafe { memmap2::Mmap::map(&file) } {
                    return Ok(Self::Mapped { bytes, _file: file });
                }
            }
        }
        // Platforms without mappings, or a file that cannot be mapped, still
        // read once; cloning FontData never duplicates this shared backing.
        std::fs::read(path).map(|bytes| Self::Owned(bytes.into_boxed_slice()))
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            #[cfg(windows)]
            Self::Mapped { bytes, .. } => bytes,
            Self::Owned(bytes) => bytes,
        }
    }
}

fn script_fallback_bytes(slot: usize) -> Option<&'static [u8]> {
    SCRIPT_FALLBACK_DATA[slot]
        .get_or_init(|| {
            let path = Path::new(SCRIPT_FALLBACKS[slot].0);
            if path.is_absolute() {
                FallbackFontBytes::load(path).ok()
            } else {
                resolve_font_file(SCRIPT_FALLBACKS[slot].0)
                    .and_then(|resolved| FallbackFontBytes::load(&resolved).ok())
            }
        })
        .as_ref()
        .map(FallbackFontBytes::as_slice)
}

/// Puts the installed fonts of [`SCRIPT_FALLBACKS`] at the end of every
/// family, so characters the UI fonts lack still show instead of boxes.
pub fn add_script_fallbacks(defs: &mut FontDefinitions) {
    for (slot, (file, index)) in SCRIPT_FALLBACKS.into_iter().enumerate() {
        let Some(bytes) = script_fallback_bytes(slot) else {
            continue;
        };
        let key = format!("q0_fallback_{file}");
        let mut data = FontData::from_static(bytes);
        data.index = index;
        defs.font_data.insert(key.clone(), data);
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            defs.families.entry(family).or_default().push(key.clone());
        }
    }
}

/// What's actually available on this machine — used to populate the font
/// picker so we don't offer fonts that won't render. Always includes the
/// currently selected name even if not detected, so the picker shows it.
pub fn available_fonts(currently_selected: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (display_name, files) in known_fonts() {
        let found = files.iter().any(|f| resolve_font_file(f).is_some());
        if found {
            out.push((*display_name).to_string());
        }
    }
    if !out
        .iter()
        .any(|s| s.eq_ignore_ascii_case(currently_selected))
    {
        out.push(currently_selected.to_string());
    }
    out.sort_by_key(|a| a.to_lowercase());
    out.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_fallbacks_share_bytes_across_contexts_and_definition_clones() {
        let mut first = FontDefinitions::default();
        add_script_fallbacks(&mut first);
        let copy = first.clone();
        let mut second = FontDefinitions::default();
        add_script_fallbacks(&mut second);
        for (key, data) in &first.font_data {
            if !key.starts_with("q0_fallback_") {
                continue;
            }
            assert!(matches!(data.font, std::borrow::Cow::Borrowed(_)));
            assert!(std::ptr::eq(
                data.font.as_ref(),
                copy.font_data[key].font.as_ref()
            ));
            assert!(std::ptr::eq(
                data.font.as_ref(),
                second.font_data[key].font.as_ref()
            ));
        }
    }

    #[test]
    fn shared_script_fallbacks_keep_their_glyph_coverage() {
        let ctx = Context::default();
        install(&ctx, "Consolas");
        let _ = ctx.run(Default::default(), |ctx| {
            ctx.fonts(|fonts| {
                for (slot, (_, index)) in SCRIPT_FALLBACKS.into_iter().enumerate() {
                    let Some(bytes) = script_fallback_bytes(slot) else {
                        continue;
                    };
                    let face = ttf_parser::Face::parse(bytes, index).expect("system font");
                    for ch in "Привет中文日本語한국어♠".chars() {
                        if face.glyph_index(ch).is_some() {
                            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                                assert!(fonts.has_glyph(&egui::FontId::new(13.0, family), ch));
                            }
                        }
                    }
                }
            });
        });
    }
}

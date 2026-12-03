//! Standalone QIR runtime executable for apps packed by Q0Build.
//!
//! Runs only a QIR bundle (appended to this executable, or passed via
//! `--qir FILE` during Q0Build test runs). Never falls back to q0player: any
//! missing, damaged or unreadable bundle opens this runtime's own error screen.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::ffi::OsString;
use std::path::PathBuf;

use q0player::ui::qir_app::{self, QirErrorInfo};

fn load_bundle(arguments: &[OsString]) -> (Result<q0qir::Bundle, QirErrorInfo>, Vec<String>) {
    let (path, skip) = match arguments {
        [flag, path, ..] if flag == "--qir" => (Ok(PathBuf::from(path)), 2),
        _ => (
            std::env::current_exe().map_err(|error| {
                QirErrorInfo::from_error_message(format!(
                    "could not locate executable path: {error}"
                ))
            }),
            0,
        ),
    };
    let args = arguments
        .iter()
        .skip(skip)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let path = match path {
        Ok(path) => path,
        Err(error) => return (Err(error), args),
    };
    let bundle = match q0qir::Bundle::read_from_file(&path, false) {
        Ok(bundle) if bundle.manifest.diagnostics.verify_on_start => {
            q0qir::Bundle::read_from_file(&path, true)
        }
        other => other,
    };
    match bundle {
        Ok(bundle) => (Ok(bundle), args),
        Err(error) => (Err(QirErrorInfo::from_bundle_error(&error)), args),
    }
}

fn main() -> Result<(), eframe::Error> {
    let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    let (bundle, args) = load_bundle(&arguments);
    match bundle {
        Ok(bundle) => qir_app::run_bundle(bundle, args, 8, None),
        Err(error) => qir_app::run_error(error, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_damaged_bundles_open_qir_error_screen_never_player() {
        let dir = std::env::temp_dir().join(format!("q0runtime-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let empty = dir.join("missing.qir");
        std::fs::write(&empty, b"not a bundle").unwrap();
        let (result, _) = load_bundle(&[OsString::from("--qir"), empty.as_os_str().to_os_string()]);
        let err = result.unwrap_err();
        assert!(err.summary.contains("No application package"));
        assert!(!err.diagnostic_report().to_lowercase().contains("q0player"));

        let mut bundle_bytes = q0qir::Bundle {
            manifest: q0qir::Manifest::default(),
            icon_png: None,
            movie: vec![1, 2, 3, 4, 5, 6, 7, 8],
        }
        .encode();
        let corrupt_at = bundle_bytes.len() - q0qir::TRAILER_LEN - 2;
        bundle_bytes[corrupt_at] ^= 0xFF;
        let damaged = dir.join("damaged.qir");
        std::fs::write(&damaged, &bundle_bytes).unwrap();
        let (result, _) =
            load_bundle(&[OsString::from("--qir"), damaged.as_os_str().to_os_string()]);
        let err = result.unwrap_err();
        assert!(err.summary.contains("integrity check"));
        assert!(!err.diagnostic_report().to_lowercase().contains("q0player"));

        std::fs::remove_dir_all(dir).ok();
    }
}

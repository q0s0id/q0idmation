#[path = "../build_support/app_icon.rs"]
mod app_icon;

fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_NATIVE_UI");
    if std::env::var_os("CARGO_FEATURE_NATIVE_UI").is_some() {
        app_icon::configure(
            "q0player.ico",
            "q0player",
            "q0s movie player",
            "q0player.exe",
        );
    }
}

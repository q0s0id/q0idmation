//! GUI scaffolding for q0player and the standalone QIR runtime — kept out of
//! `lib.rs` so the headless `Player` stays embeddable for tests.

#[cfg(feature = "native-ui")]
pub mod analytics;
#[cfg(feature = "native-ui")]
pub mod app;
mod atomic_file;
#[cfg(feature = "native-ui")]
mod chrome;
#[cfg(feature = "native-ui")]
pub mod credits;
#[cfg(feature = "native-ui")]
mod drawer;
#[cfg(feature = "native-ui")]
pub mod launch;
mod perf;
#[cfg(feature = "native-ui")]
mod platform;
pub mod qir;
pub mod qir_app;
#[cfg(feature = "native-ui")]
pub mod recent;
pub mod render;
#[cfg(feature = "native-ui")]
pub mod settings;
#[cfg(feature = "native-ui")]
pub mod theme;

#[cfg(all(windows, feature = "native-ui"))]
pub mod assoc;

#[cfg(feature = "native-ui")]
pub use app::PlayerApp;

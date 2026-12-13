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

fn dispatch_keyboard(player: &mut crate::Player, ctx: &egui::Context) {
    let modifiers = ctx.input(|i| i.modifiers);
    player.set_modifiers(modifiers.shift, modifiers.ctrl, modifiers.alt);
    if !player.listens_for_keys() || ctx.wants_keyboard_input() {
        return;
    }
    let keys = ctx.input(|i| {
        i.events
            .iter()
            .filter_map(|event| match event {
                egui::Event::Key {
                    key,
                    pressed,
                    repeat: false,
                    modifiers,
                    ..
                } => Some((*key, *pressed, *modifiers)),
                _ => None,
            })
            .collect::<Vec<_>>()
    });
    for (key, pressed, m) in keys {
        player.set_modifiers(m.shift, m.ctrl, m.alt);
        player.dispatch_key_event(key.name(), pressed);
    }
    player.set_modifiers(modifiers.shift, modifiers.ctrl, modifiers.alt);
}
#[cfg(feature = "native-ui")]
pub mod settings;
#[cfg(feature = "native-ui")]
pub mod theme;

#[cfg(all(windows, feature = "native-ui"))]
pub mod assoc;

#[cfg(feature = "native-ui")]
pub use app::PlayerApp;

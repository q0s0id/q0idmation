//! q0lang compatibility facade backed by qvm.
//!
//! Source is parsed into the shared AST, compiled to qvm bytecode, and only
//! then executed. Hosts receive semantic actions and decide which capabilities
//! are allowed. There is no direct AST interpreter in this module.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use q0vm::{FunctionBytecode, HostAction, Vm, VmState};

pub use q0vm::{HostQuery, NoHost, DEFAULT_INSTRUCTION_BUDGET};

use super::compiler;
use super::parser::{Diagnostic, Program};

pub use q0vm::{FunctionSignature, Value as RuntimeValue};

const MAX_COMPILED_SOURCE_CACHE_ENTRIES: usize = 4096;
const MAX_CACHED_SOURCE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Runtime {
    pub vars: BTreeMap<String, RuntimeValue>,
    pub listeners: BTreeMap<String, Vec<String>>,
    pub imported_libraries: BTreeSet<String>,
    pub public_functions: BTreeMap<String, FunctionSignature>,
    pub private_functions: BTreeMap<String, FunctionSignature>,
    data: q0vm::IndexedData,
    compiled_functions: BTreeMap<String, FunctionBytecode>,
    compiled_source_cache: BTreeMap<String, Arc<compiler::CompiledProgram>>,
}

impl Runtime {
    pub fn new() -> Self {
        Self {
            vars: BTreeMap::new(),
            listeners: BTreeMap::new(),
            imported_libraries: BTreeSet::new(),
            public_functions: BTreeMap::new(),
            private_functions: BTreeMap::new(),
            data: q0vm::IndexedData::default(),
            compiled_functions: BTreeMap::new(),
            compiled_source_cache: BTreeMap::new(),
        }
    }

    pub fn execute_source(&mut self, source: &str) -> ExecutionReport {
        self.execute_source_with_budget(source, q0vm::DEFAULT_INSTRUCTION_BUDGET)
    }

    pub fn execute_source_with_budget(
        &mut self,
        source: &str,
        instruction_budget: usize,
    ) -> ExecutionReport {
        self.execute_source_with_host(source, instruction_budget, &mut NoHost)
    }

    /// Runs `source`, with `host` answering calls such as
    /// `q0layer.touches(...)` as they come.
    pub fn execute_source_with_host(
        &mut self,
        source: &str,
        instruction_budget: usize,
        host: &mut dyn HostQuery,
    ) -> ExecutionReport {
        let compiled = if let Some(compiled) = self.compiled_source_cache.get(source) {
            Arc::clone(compiled)
        } else {
            let compiled = Arc::new(compiler::compile_source(source));
            if source.len() <= MAX_CACHED_SOURCE_BYTES
                && self.compiled_source_cache.len() < MAX_COMPILED_SOURCE_CACHE_ENTRIES
            {
                self.compiled_source_cache
                    .insert(source.to_string(), Arc::clone(&compiled));
            }
            compiled
        };
        self.execute_compiled(&compiled, instruction_budget, host)
    }

    pub fn execute_program(&mut self, program: &Program) -> ExecutionReport {
        self.execute_program_with_budget(program, q0vm::DEFAULT_INSTRUCTION_BUDGET)
    }

    pub fn execute_program_with_budget(
        &mut self,
        program: &Program,
        instruction_budget: usize,
    ) -> ExecutionReport {
        let compiled = compiler::compile(program);
        self.execute_compiled(&compiled, instruction_budget, &mut NoHost)
    }

    pub fn dispatch_event(
        &mut self,
        event: &str,
        args: &[RuntimeValue],
        instruction_budget: usize,
    ) -> ExecutionReport {
        self.dispatch_event_with_host(event, args, instruction_budget, &mut NoHost)
    }

    pub fn dispatch_event_with_host(
        &mut self,
        event: &str,
        args: &[RuntimeValue],
        instruction_budget: usize,
        host: &mut dyn HostQuery,
    ) -> ExecutionReport {
        let state = VmState {
            data: std::mem::take(&mut self.data),
            vars: std::mem::take(&mut self.vars),
            listeners: std::mem::take(&mut self.listeners),
            imported_libraries: std::mem::take(&mut self.imported_libraries),
            public_functions: std::mem::take(&mut self.public_functions),
            private_functions: std::mem::take(&mut self.private_functions),
            functions: std::mem::take(&mut self.compiled_functions),
        };
        let mut vm = Vm::with_state(state);
        let vm_report = vm.dispatch_event_with_host(event, args, instruction_budget, host);
        self.install_vm_state(vm.state);
        self.translate_vm_report(vm_report, Vec::new())
    }

    fn execute_compiled(
        &mut self,
        compiled: &compiler::CompiledProgram,
        instruction_budget: usize,
        host: &mut dyn HostQuery,
    ) -> ExecutionReport {
        let report = ExecutionReport {
            actions: Vec::new(),
            diagnostics: compiled.diagnostics.clone(),
            instructions_executed: 0,
        };
        if compiled.fatal {
            return report;
        }

        let state = VmState {
            data: std::mem::take(&mut self.data),
            vars: std::mem::take(&mut self.vars),
            listeners: std::mem::take(&mut self.listeners),
            imported_libraries: std::mem::take(&mut self.imported_libraries),
            public_functions: std::mem::take(&mut self.public_functions),
            private_functions: std::mem::take(&mut self.private_functions),
            functions: std::mem::take(&mut self.compiled_functions),
        };
        let mut vm = Vm::with_state(state);
        let vm_report = vm.execute_with_host(&compiled.chunk, instruction_budget, host);
        self.install_vm_state(vm.state);
        self.translate_vm_report(vm_report, report.diagnostics)
    }

    fn translate_vm_report(
        &self,
        vm_report: q0vm::ExecutionReport,
        mut diagnostics: Vec<Diagnostic>,
    ) -> ExecutionReport {
        diagnostics.extend(
            vm_report
                .diagnostics
                .into_iter()
                .map(|diagnostic| Diagnostic {
                    line: diagnostic.line,
                    message: diagnostic.message,
                }),
        );
        let mut report = ExecutionReport {
            actions: Vec::new(),
            diagnostics,
            instructions_executed: vm_report.instructions_executed,
        };
        for action in vm_report.actions {
            match action {
                HostAction::GoRun(target) => report
                    .actions
                    .push(RuntimeAction::GoRun(resolve_timeline_target(target))),
                HostAction::GoStop(target) => report
                    .actions
                    .push(RuntimeAction::GoStop(resolve_timeline_target(target))),
                HostAction::ShellCommand { command, args } => report
                    .actions
                    .push(RuntimeAction::ShellCommand { command, args }),
                HostAction::RigCommand { command, args } => {
                    emit_rig_command(&command, &args, &mut report);
                }
                HostAction::SceneCommand { command, args } => {
                    emit_scene_command(&command, &args, &mut report);
                }
                HostAction::PhysicsCommand { command, args } => {
                    emit_physics_command(&command, &args, &mut report);
                }
                HostAction::ParticlesCommand { command, args } => {
                    emit_particles_command(&command, &args, &mut report);
                }
                HostAction::LightCommand { command, args } => {
                    emit_light_command(&command, &args, &mut report);
                }
                HostAction::LayerCommand { command, args } => {
                    emit_layer_command(&command, &args, &mut report);
                }
                HostAction::WindowCommand { command, args } => {
                    emit_window_command(&command, &args, &mut report);
                }
            }
        }
        report
    }

    fn install_vm_state(&mut self, state: VmState) {
        self.vars = state.vars;
        self.listeners = state.listeners;
        self.imported_libraries = state.imported_libraries;
        self.public_functions = state.public_functions;
        self.private_functions = state.private_functions;
        self.data = state.data;
        self.compiled_functions = state.functions;
    }
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

fn resolve_timeline_target(value: RuntimeValue) -> TimelineTarget {
    match value {
        RuntimeValue::String(label) if label == TIMELINE_HERE => TimelineTarget::Here,
        RuntimeValue::String(label) if label == TIMELINE_NEXT => TimelineTarget::Next,
        RuntimeValue::String(label) if label == TIMELINE_PREVIOUS => TimelineTarget::Previous,
        RuntimeValue::Number(number) if number >= 0.0 => TimelineTarget::Frame(number as u16),
        RuntimeValue::String(label) | RuntimeValue::Ident(label) | RuntimeValue::Raw(label) => {
            TimelineTarget::Label(label)
        }
        RuntimeValue::Number(number) => TimelineTarget::Label(number.to_string()),
        RuntimeValue::Bool(value) => TimelineTarget::Label(value.to_string()),
        RuntimeValue::Null => TimelineTarget::Label("null".to_string()),
    }
}

fn runtime_name(value: &RuntimeValue) -> Option<String> {
    match value {
        RuntimeValue::String(name) | RuntimeValue::Ident(name) | RuntimeValue::Raw(name) => {
            Some(name.clone())
        }
        RuntimeValue::Number(_) | RuntimeValue::Bool(_) | RuntimeValue::Null => None,
    }
}

fn scene_pose(command: &str, args: &[RuntimeValue]) -> Option<RuntimeAction> {
    let (target, args) = args.split_first()?;
    let instance = match target {
        RuntimeValue::Number(n) if (1.0..=u32::MAX as f64).contains(n) && n.fract() == 0.0 => {
            InstanceRef::Id(*n as u32)
        }
        _ => InstanceRef::Name(runtime_name(target)?),
    };
    let pose = match (command, args) {
        ("hide", []) => None,
        ("pose", [x, y, sx, sy, rotation, frame, alpha]) => {
            let number =
                |v: &RuntimeValue| finite_number(v).map(|n| n as f32).filter(|n| n.is_finite());
            let frame = finite_number(frame)?;
            if !(0.0..=u16::MAX as f64).contains(&frame) {
                return None;
            }
            Some(SpritePose {
                x: number(x)?,
                y: number(y)?,
                sx: number(sx)?,
                sy: number(sy)?,
                rotation: number(rotation)?,
                frame: frame as u16,
                alpha: number(alpha)?.clamp(0.0, 1.0),
            })
        }
        _ => return None,
    };
    Some(RuntimeAction::ScenePose { instance, pose })
}

#[derive(Debug, Clone, PartialEq)]
pub enum InstanceRef {
    Id(u32),
    Name(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpritePose {
    pub x: f32,
    pub y: f32,
    pub sx: f32,
    pub sy: f32,
    pub rotation: f32,
    pub frame: u16,
    pub alpha: f32,
}

fn emit_scene_command(command: &str, args: &[RuntimeValue], report: &mut ExecutionReport) {
    match (command, args) {
        ("pose" | "hide", _) => {
            match scene_pose(command, args) {
                Some(action) => report.actions.push(action),
                None => report.diagnostics.push(RuntimeDiagnostic::at_line(0,
                    "expected q0scene.hide! instance or q0scene.pose! instance, x, y, sx, sy, radians, frame, alpha")),
            }
        }
        ("switch", [alias]) => {
            if let Some(alias) = runtime_name(alias) {
                report.actions.push(RuntimeAction::SceneSwitch { alias });
            } else {
                report.diagnostics.push(RuntimeDiagnostic::at_line(
                    0,
                    "q0scene.switch! expects a bundled scene alias",
                ));
            }
        }
        ("switch", _) => report.diagnostics.push(RuntimeDiagnostic::at_line(
            0,
            "q0scene.switch! expects: q0scene.switch! scene_alias",
        )),
        _ => report.diagnostics.push(RuntimeDiagnostic::at_line(
            0,
            format!("unknown q0.scene command `q0scene.{command}!`"),
        )),
    }
}

fn finite_number(value: &RuntimeValue) -> Option<f64> {
    match value {
        RuntimeValue::Number(number) if number.is_finite() => Some(*number),
        _ => None,
    }
}

fn emit_physics_command(command: &str, args: &[RuntimeValue], report: &mut ExecutionReport) {
    let named_pair = |args: &[RuntimeValue]| match args {
        [name, x, y] => Some((runtime_name(name)?, finite_number(x)?, finite_number(y)?)),
        _ => None,
    };
    let action = match command {
        "start" if args.is_empty() => Some(PhysicsCommand::Start),
        "pause" if args.is_empty() => Some(PhysicsCommand::Pause),
        "reset" if args.is_empty() => Some(PhysicsCommand::Reset),
        "push" => named_pair(args).map(|(body, x, y)| PhysicsCommand::Push { body, x, y }),
        "velocity" => named_pair(args).map(|(body, x, y)| PhysicsCommand::Velocity { body, x, y }),
        "teleport" => named_pair(args).map(|(body, x, y)| PhysicsCommand::Teleport { body, x, y }),
        "spin" => match args {
            [name, degrees] => runtime_name(name)
                .zip(finite_number(degrees))
                .map(|(body, degrees)| PhysicsCommand::Spin { body, degrees }),
            _ => None,
        },
        "gravity" => match args {
            [x, y] => finite_number(x)
                .zip(finite_number(y))
                .map(|(x, y)| PhysicsCommand::Gravity { x, y }),
            _ => None,
        },
        "cut" => match args {
            [name] => runtime_name(name).map(|link| PhysicsCommand::Cut { link }),
            _ => None,
        },
        _ => {
            report.diagnostics.push(RuntimeDiagnostic::at_line(
                0,
                format!("unknown q0.physics command `q0physics.{command}!`"),
            ));
            return;
        }
    };
    match action {
        Some(action) => report.actions.push(RuntimeAction::Physics(action)),
        None => {
            let usage = match command {
                "push" | "velocity" | "teleport" => {
                    format!("q0physics.{command}! expects: q0physics.{command}! name, x, y")
                }
                "spin" => {
                    "q0physics.spin! expects: q0physics.spin! name, degrees_per_second".to_string()
                }
                "gravity" => "q0physics.gravity! expects: q0physics.gravity! x, y".to_string(),
                "cut" => "q0physics.cut! expects: q0physics.cut! link".to_string(),
                _ => format!("q0physics.{command}! takes no arguments"),
            };
            report
                .diagnostics
                .push(RuntimeDiagnostic::at_line(0, usage));
        }
    }
}

fn emit_light_command(command: &str, args: &[RuntimeValue], report: &mut ExecutionReport) {
    let action = match (command, args) {
        ("on", [name]) => runtime_name(name).map(|light| LightCommand::On { light }),
        ("off", [name]) => runtime_name(name).map(|light| LightCommand::Off { light }),
        ("move", [name, x, y]) => match (runtime_name(name), finite_number(x), finite_number(y)) {
            (Some(light), Some(x), Some(y)) => Some(LightCommand::Move { light, x, y }),
            _ => None,
        },
        ("color", [name, r, g, b]) => match (
            runtime_name(name),
            finite_number(r),
            finite_number(g),
            finite_number(b),
        ) {
            (Some(light), Some(r), Some(g), Some(b)) => {
                Some(LightCommand::Color { light, r, g, b })
            }
            _ => None,
        },
        ("brightness", [name, value]) => runtime_name(name)
            .zip(finite_number(value))
            .map(|(light, value)| LightCommand::Brightness { light, value }),
        ("size", [name, value]) => runtime_name(name)
            .zip(finite_number(value))
            .map(|(light, radius)| LightCommand::Size { light, radius }),
        ("darkness", [value]) => finite_number(value).map(|value| LightCommand::Darkness { value }),
        ("on" | "off" | "move" | "color" | "brightness" | "size" | "darkness", _) => None,
        _ => {
            report.diagnostics.push(RuntimeDiagnostic::at_line(
                0,
                format!("unknown q0.light command `q0light.{command}!`"),
            ));
            return;
        }
    };
    match action {
        Some(action) => report.actions.push(RuntimeAction::Light(action)),
        None => {
            let usage = match command {
                "move" => "q0light.move! expects: q0light.move! light, x, y",
                "color" => {
                    "q0light.color! expects: q0light.color! light, red, green, blue (0 to 255)"
                }
                "brightness" => "q0light.brightness! expects: q0light.brightness! light, value",
                "size" => "q0light.size! expects: q0light.size! light, radius",
                "darkness" => "q0light.darkness! expects: q0light.darkness! value (0 to 1)",
                _ => "expects the light's name",
            };
            report
                .diagnostics
                .push(RuntimeDiagnostic::at_line(0, usage.to_string()));
        }
    }
}

/// A layer named in a script: a name, or a row of the editor's timeline
/// counted from the top.
pub fn layer_ref(value: &RuntimeValue) -> Option<LayerRef> {
    match value {
        RuntimeValue::Number(row) if row.is_finite() && *row >= 1.0 => {
            Some(LayerRef::Row(row.min(f64::from(u16::MAX)) as u16))
        }
        RuntimeValue::String(name) | RuntimeValue::Ident(name) | RuntimeValue::Raw(name)
            if !name.is_empty() =>
        {
            Some(LayerRef::Name(name.clone()))
        }
        _ => None,
    }
}

fn emit_layer_command(command: &str, args: &[RuntimeValue], report: &mut ExecutionReport) {
    let action = match (command, args) {
        ("hide", [layer]) => layer_ref(layer).map(|layer| LayerCommand::Hide { layer }),
        ("show", [layer]) => layer_ref(layer).map(|layer| LayerCommand::Show { layer }),
        ("reset", [layer]) => layer_ref(layer).map(|layer| LayerCommand::Reset { layer }),
        ("move", [layer, x, y]) => match (layer_ref(layer), finite_number(x), finite_number(y)) {
            (Some(layer), Some(x), Some(y)) => Some(LayerCommand::Move { layer, x, y }),
            _ => None,
        },
        ("alpha", [layer, value]) => {
            layer_ref(layer)
                .zip(finite_number(value))
                .map(|(layer, value)| LayerCommand::Alpha {
                    layer,
                    value: value.clamp(0.0, 1.0),
                })
        }
        ("solid", [layer, thing]) => layer_ref(layer)
            .zip(runtime_name(thing))
            .map(|(layer, thing)| LayerCommand::Solid { layer, thing }),
        ("unsolid", [layer, thing]) => layer_ref(layer)
            .zip(runtime_name(thing))
            .map(|(layer, thing)| LayerCommand::Unsolid { layer, thing }),
        ("hide" | "show" | "reset" | "move" | "alpha" | "solid" | "unsolid", _) => None,
        _ => {
            report.diagnostics.push(RuntimeDiagnostic::at_line(
                0,
                format!("unknown q0.layer command `q0layer.{command}!`"),
            ));
            return;
        }
    };
    match action {
        Some(action) => report.actions.push(RuntimeAction::Layer(action)),
        None => {
            let usage = match command {
                "move" => "q0layer.move! expects: q0layer.move! layer, x, y",
                "alpha" => "q0layer.alpha! expects: q0layer.alpha! layer, value (0 to 1)",
                "solid" => "q0layer.solid! expects: q0layer.solid! layer, instance",
                "unsolid" => "q0layer.unsolid! expects: q0layer.unsolid! layer, instance",
                _ => "expects the layer's name, or its row in the timeline counted from the top",
            };
            report
                .diagnostics
                .push(RuntimeDiagnostic::at_line(0, usage.to_string()));
        }
    }
}

fn switch(value: &RuntimeValue) -> Option<bool> {
    match value {
        RuntimeValue::Bool(on) => Some(*on),
        RuntimeValue::Number(number) if number.is_finite() => Some(*number != 0.0),
        RuntimeValue::String(word) | RuntimeValue::Ident(word) => {
            match word.to_ascii_lowercase().as_str() {
                "on" | "yes" | "true" => Some(true),
                "off" | "no" | "false" => Some(false),
                _ => None,
            }
        }
        _ => None,
    }
}

fn emit_window_command(command: &str, args: &[RuntimeValue], report: &mut ExecutionReport) {
    let action = match (command, args) {
        ("fullscreen", [on]) => switch(on).map(WindowCommand::Fullscreen),
        ("fullscreen", []) => Some(WindowCommand::Fullscreen(true)),
        ("ui", [on]) => switch(on).map(WindowCommand::Ui),
        ("hotkeys", [on]) => switch(on).map(WindowCommand::Hotkeys),
        ("top", [on]) => switch(on).map(WindowCommand::OnTop),
        ("move", [x, y]) => finite_number(x)
            .zip(finite_number(y))
            .map(|(x, y)| WindowCommand::Move { x, y }),
        ("size", [width, height]) => finite_number(width)
            .zip(finite_number(height))
            .filter(|(width, height)| *width >= 1.0 && *height >= 1.0)
            .map(|(width, height)| WindowCommand::Size { width, height }),
        ("center", []) => Some(WindowCommand::Center),
        ("title", [text]) => Some(WindowCommand::Title(text.display_lossy())),
        ("decorations" | "titlebar", [on]) => switch(on).map(WindowCommand::Decorations),
        ("icon", []) | ("icon", [RuntimeValue::Null]) => Some(WindowCommand::Icon(None)),
        ("icon", [asset]) if matches!(asset, RuntimeValue::String(_) | RuntimeValue::Ident(_)) => {
            Some(WindowCommand::Icon(Some(asset.display_lossy())))
        }
        ("icon", [RuntimeValue::Number(id)])
            if id.is_finite() && *id >= 1.0 && *id <= 65535.0 && id.fract() == 0.0 =>
        {
            Some(WindowCommand::Icon(Some(format!("{id:.0}"))))
        }
        ("minimize", []) => Some(WindowCommand::Minimize),
        ("perf", []) => Some(WindowCommand::PerformanceLog),
        ("quit", []) => Some(WindowCommand::Quit),
        ("background", []) | ("background", [RuntimeValue::Null]) => {
            Some(WindowCommand::Background(Backdrop::Default))
        }
        ("background", [choice]) => backdrop(choice).map(WindowCommand::Background),
        ("background", [r, g, b]) => [r, g, b]
            .map(finite_number)
            .into_iter()
            .collect::<Option<Vec<f64>>>()
            .filter(|channels| {
                channels
                    .iter()
                    .all(|channel| (0.0..=255.0).contains(channel))
            })
            .map(|channels| {
                WindowCommand::Background(Backdrop::Color([
                    channels[0] as u8,
                    channels[1] as u8,
                    channels[2] as u8,
                ]))
            }),
        ("app.save", [key, value]) => save_key(key).map(|key| WindowCommand::AppSave {
            key,
            value: value.clone(),
        }),
        ("app.forget", []) => Some(WindowCommand::AppForget(None)),
        ("app.forget", [key]) => save_key(key).map(|key| WindowCommand::AppForget(Some(key))),
        (super::parser::ROOT_RUN | super::parser::ROOT_STOP, []) => {
            Some(WindowCommand::RootTimeline {
                play: command == super::parser::ROOT_RUN,
                target: TimelineTarget::Here,
            })
        }
        (super::parser::ROOT_RUN | super::parser::ROOT_STOP, [target]) => {
            Some(WindowCommand::RootTimeline {
                play: command == super::parser::ROOT_RUN,
                target: resolve_timeline_target(target.clone()),
            })
        }
        ("app.open", [url]) => {
            let url = url.display_lossy();
            (url.starts_with("https://") || url.starts_with("http://"))
                .then_some(WindowCommand::AppOpen(url))
        }
        ("app.log", values) if !values.is_empty() => Some(WindowCommand::AppLog(
            values
                .iter()
                .map(RuntimeValue::display_lossy)
                .collect::<Vec<_>>()
                .join(" "),
        )),
        (
            "fullscreen" | "ui" | "hotkeys" | "top" | "move" | "size" | "center" | "title"
            | "minimize" | "perf" | "quit" | "icon" | "decorations" | "titlebar" | "background"
            | "app.save" | "app.forget" | "app.open" | "app.log" | "root.run" | "root.stop",
            _,
        ) => None,
        _ if command.starts_with(super::parser::APP_COMMAND_PREFIX) => {
            report.diagnostics.push(RuntimeDiagnostic::at_line(
                0,
                format!(
                    "unknown q0.app command `q0app.{}!`",
                    &command[super::parser::APP_COMMAND_PREFIX.len()..]
                ),
            ));
            return;
        }
        _ => {
            report.diagnostics.push(RuntimeDiagnostic::at_line(
                0,
                format!("unknown q0.window command `q0window.{command}!`"),
            ));
            return;
        }
    };
    match action {
        Some(action) => report.actions.push(RuntimeAction::Window(action)),
        None => {
            if let Some(app) = command.strip_prefix(super::parser::APP_COMMAND_PREFIX) {
                let usage = match app {
                    "save" => "expects a name and a value: q0app.save! \"best\", score",
                    "forget" => "expects a saved name, or nothing to forget every save",
                    "open" => "expects a web address starting with https:// or http://",
                    _ => "expects something to write",
                };
                report.diagnostics.push(RuntimeDiagnostic::at_line(
                    0,
                    format!("q0app.{app}! {usage}"),
                ));
                return;
            }
            let usage = match command {
                "move" => "q0window.move! expects: q0window.move! x, y",
                "size" => "q0window.size! expects: q0window.size! width, height",
                "title" => "q0window.title! expects: q0window.title! text",
                "background" => {
                    "expects a colour: \"#101820\", r, g, b (0-255), \"stage\", \"black\", or null for the app's own"
                }
                "icon" => "expects a library bitmap name/id, or null to restore the player icon",
                "fullscreen" | "ui" | "hotkeys" | "top" | "decorations" | "titlebar" => {
                    "expects on or off: true, false, \"on\" or \"off\""
                }
                _ => "takes no values",
            };
            report.diagnostics.push(RuntimeDiagnostic::at_line(
                0,
                format!("q0window.{command}! {usage}"),
            ));
        }
    }
}

fn emit_particles_command(command: &str, args: &[RuntimeValue], report: &mut ExecutionReport) {
    let action = match (command, args) {
        ("start", [name]) => runtime_name(name).map(|emitter| ParticlesCommand::Start { emitter }),
        ("stop", [name]) => runtime_name(name).map(|emitter| ParticlesCommand::Stop { emitter }),
        ("clear", [name]) => runtime_name(name).map(|emitter| ParticlesCommand::Clear { emitter }),
        ("burst", [name, count]) => runtime_name(name)
            .zip(finite_number(count))
            .map(|(emitter, count)| ParticlesCommand::Burst { emitter, count }),
        ("move", [name, x, y]) => match (runtime_name(name), finite_number(x), finite_number(y)) {
            (Some(emitter), Some(x), Some(y)) => Some(ParticlesCommand::Move { emitter, x, y }),
            _ => None,
        },
        ("start" | "stop" | "clear" | "burst" | "move", _) => None,
        _ => {
            report.diagnostics.push(RuntimeDiagnostic::at_line(
                0,
                format!("unknown q0.particles command `q0particles.{command}!`"),
            ));
            return;
        }
    };
    match action {
        Some(action) => report.actions.push(RuntimeAction::Particles(action)),
        None => {
            let usage = match command {
                "burst" => "q0particles.burst! expects: q0particles.burst! emitter, count",
                "move" => "q0particles.move! expects: q0particles.move! emitter, x, y",
                "start" => "q0particles.start! expects: q0particles.start! emitter",
                "stop" => "q0particles.stop! expects: q0particles.stop! emitter",
                _ => "q0particles.clear! expects: q0particles.clear! emitter",
            };
            report
                .diagnostics
                .push(RuntimeDiagnostic::at_line(0, usage));
        }
    }
}

fn emit_rig_command(command: &str, args: &[RuntimeValue], report: &mut ExecutionReport) {
    let control_name = runtime_name;
    match (command, args) {
        ("position", [name, RuntimeValue::Number(x), RuntimeValue::Number(y)]) => {
            if let Some(control) = control_name(name) {
                report.actions.push(RuntimeAction::RigSetPosition {
                    control,
                    x: *x,
                    y: *y,
                });
            } else {
                report.diagnostics.push(RuntimeDiagnostic::at_line(
                    0,
                    "q0rig.position! expects a control name followed by x, y numbers",
                ));
            }
        }
        ("value", [name, RuntimeValue::Number(value)]) => {
            if let Some(control) = control_name(name) {
                report.actions.push(RuntimeAction::RigSetValue {
                    control,
                    value: *value,
                });
            } else {
                report.diagnostics.push(RuntimeDiagnostic::at_line(
                    0,
                    "q0rig.value! expects a control name followed by a number",
                ));
            }
        }
        ("reset", [name]) => {
            if let Some(control) = control_name(name) {
                report.actions.push(RuntimeAction::RigReset { control });
            } else {
                report.diagnostics.push(RuntimeDiagnostic::at_line(
                    0,
                    "q0rig.reset! expects a control name",
                ));
            }
        }
        ("pose", [name, RuntimeValue::Number(weight)]) => {
            if let Some(pose) = control_name(name) {
                if weight.is_finite() {
                    report.actions.push(RuntimeAction::RigSetPose {
                        pose,
                        weight: weight.clamp(0.0, 1.0),
                    });
                } else {
                    report.diagnostics.push(RuntimeDiagnostic::at_line(
                        0,
                        "q0rig.pose! weight must be finite",
                    ));
                }
            } else {
                report.diagnostics.push(RuntimeDiagnostic::at_line(
                    0,
                    "q0rig.pose! expects a pose name followed by a weight",
                ));
            }
        }
        ("pose_reset", [name]) => {
            if let Some(pose) = control_name(name) {
                report.actions.push(RuntimeAction::RigResetPose { pose });
            } else {
                report.diagnostics.push(RuntimeDiagnostic::at_line(
                    0,
                    "q0rig.pose_reset! expects a pose name",
                ));
            }
        }
        ("position", _) => report.diagnostics.push(RuntimeDiagnostic::at_line(
            0,
            "q0rig.position! expects: q0rig.position! control, x, y",
        )),
        ("value", _) => report.diagnostics.push(RuntimeDiagnostic::at_line(
            0,
            "q0rig.value! expects: q0rig.value! control, value",
        )),
        ("reset", _) => report.diagnostics.push(RuntimeDiagnostic::at_line(
            0,
            "q0rig.reset! expects: q0rig.reset! control",
        )),
        ("pose", _) => report.diagnostics.push(RuntimeDiagnostic::at_line(
            0,
            "q0rig.pose! expects: q0rig.pose! pose, weight",
        )),
        ("pose_reset", _) => report.diagnostics.push(RuntimeDiagnostic::at_line(
            0,
            "q0rig.pose_reset! expects: q0rig.pose_reset! pose",
        )),
        _ => report.diagnostics.push(RuntimeDiagnostic::at_line(
            0,
            format!("unknown q0.rig command `q0rig.{command}!`"),
        )),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RuntimeAction {
    GoRun(TimelineTarget),
    GoStop(TimelineTarget),
    ShellCommand {
        command: String,
        args: Vec<RuntimeValue>,
    },
    ScenePose {
        instance: InstanceRef,
        pose: Option<SpritePose>,
    },
    SceneSwitch {
        alias: String,
    },
    RigSetPosition {
        control: String,
        x: f64,
        y: f64,
    },
    RigSetValue {
        control: String,
        value: f64,
    },
    RigReset {
        control: String,
    },
    RigSetPose {
        pose: String,
        weight: f64,
    },
    RigResetPose {
        pose: String,
    },
    /// Drives the live physics world of the movie (q0.physics).
    Physics(PhysicsCommand),
    /// Drives a live particle emitter (q0.particles).
    Particles(ParticlesCommand),
    /// Changes the lights while the movie plays (q0.light).
    Light(LightCommand),
    /// Hides, moves or fades a whole layer, or makes it solid (q0.layer).
    Layer(LayerCommand),
    /// Asks q0player's window to change (q0.window).
    Window(WindowCommand),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LayerRef {
    Name(String),
    /// A row of the editor's timeline, counted from the top, starting at 1.
    Row(u16),
}

impl std::fmt::Display for LayerRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Name(name) => write!(f, "{name:?}"),
            Self::Row(row) => write!(f, "{row}"),
        }
    }
}

/// What a script does to a layer: everything on it, drawn shapes and placed
/// symbols alike.
#[derive(Debug, Clone, PartialEq)]
pub enum LayerCommand {
    Hide {
        layer: LayerRef,
    },
    Show {
        layer: LayerRef,
    },
    /// Shifts the whole layer this far from where it is drawn, in stage px.
    Move {
        layer: LayerRef,
        x: f64,
        y: f64,
    },
    Alpha {
        layer: LayerRef,
        value: f64,
    },
    /// Back to the layer as authored.
    Reset {
        layer: LayerRef,
    },
    /// The named instance cannot move into anything drawn on the layer.
    Solid {
        layer: LayerRef,
        thing: String,
    },
    Unsolid {
        layer: LayerRef,
        thing: String,
    },
}

/// What a script asks of the player's window. Sizes and places are in
/// screen points.
#[derive(Debug, Clone, PartialEq)]
pub enum WindowCommand {
    /// Fullscreen with only the movie, as F9 does.
    Fullscreen(bool),
    /// The menu bar and status line around the movie.
    Ui(bool),
    /// Whether F9 and F4 still work.
    Hotkeys(bool),
    OnTop(bool),
    Move {
        x: f64,
        y: f64,
    },
    Size {
        width: f64,
        height: f64,
    },
    Center,
    Title(String),
    /// Desktop system frame, including the title bar and window buttons.
    Decorations(bool),
    /// Library bitmap name/id; None restores the player's own icon.
    Icon(Option<String>),
    Minimize,
    /// Copies the performance log, as F4 does.
    PerformanceLog,
    Quit,
    /// `q0app.save!`: keeps a value in the app's save file; scripts read it
    /// back as `save.<key>`, this run and the next.
    AppSave {
        key: String,
        value: RuntimeValue,
    },
    /// `q0app.forget!`: one saved value, or every one.
    AppForget(Option<String>),
    /// `q0app.open!`: a web page in the system browser.
    AppOpen(String),
    /// `rootrun!` / `rootstop!`: the main timeline, from any script, the way
    /// Flash code says `_root.gotoAndPlay(...)`.
    RootTimeline {
        play: bool,
        target: TimelineTarget,
    },
    /// `q0app.log!`: a line in the app's log and console.
    AppLog(String),
    /// `q0window.background!`: the colour around the movie.
    Background(Backdrop),
}

/// What shows around the movie when the window's shape is not the stage's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backdrop {
    /// The app's own choice (its manifest), or the player's theme.
    Default,
    /// The movie's stage colour.
    Stage,
    Color([u8; 3]),
}

/// `"#rrggbb"`, `"#rgb"`, `"stage"` or `"black"`.
fn backdrop(value: &RuntimeValue) -> Option<Backdrop> {
    let text = value.display_lossy();
    let text = text.trim();
    match text.to_ascii_lowercase().as_str() {
        "stage" => return Some(Backdrop::Stage),
        "black" => return Some(Backdrop::Color([0, 0, 0])),
        "white" => return Some(Backdrop::Color([255, 255, 255])),
        _ => {}
    }
    let hex = text.strip_prefix('#')?;
    let channel = |digits: &str| u8::from_str_radix(digits, 16).ok();
    match hex.len() {
        6 => Some(Backdrop::Color([
            channel(&hex[0..2])?,
            channel(&hex[2..4])?,
            channel(&hex[4..6])?,
        ])),
        3 => {
            let short = |at: usize| channel(&hex[at..at + 1]).map(|value| value * 17);
            Some(Backdrop::Color([short(0)?, short(1)?, short(2)?]))
        }
        _ => None,
    }
}

/// A save name scripts can read back as `save.<name>`.
fn save_key(value: &RuntimeValue) -> Option<String> {
    let key = value.display_lossy();
    super::parser::is_name(&key).then_some(key)
}

/// Lights are named by the name given in the light editor; colours run 0
/// to 255 and darkness 0 to 1.
#[derive(Debug, Clone, PartialEq)]
pub enum LightCommand {
    On {
        light: String,
    },
    Off {
        light: String,
    },
    Move {
        light: String,
        x: f64,
        y: f64,
    },
    Color {
        light: String,
        r: f64,
        g: f64,
        b: f64,
    },
    Brightness {
        light: String,
        value: f64,
    },
    Size {
        light: String,
        radius: f64,
    },
    Darkness {
        value: f64,
    },
}

/// Bodies are named by their instance names; velocities are in stage pixels
/// per second and spins in degrees per second, clockwise.
#[derive(Debug, Clone, PartialEq)]
pub enum PhysicsCommand {
    /// Runs the world from where everything is now; resumes after a pause.
    Start,
    /// Holds every body where it is.
    Pause,
    /// Stops the world and hands the bodies back to the timeline.
    Reset,
    /// Adds to a body's velocity.
    Push {
        body: String,
        x: f64,
        y: f64,
    },
    Velocity {
        body: String,
        x: f64,
        y: f64,
    },
    Spin {
        body: String,
        degrees: f64,
    },
    Teleport {
        body: String,
        x: f64,
        y: f64,
    },
    Gravity {
        x: f64,
        y: f64,
    },
    /// Cuts a rope in its middle, or undoes any other link.
    Cut {
        link: String,
    },
}

/// Emitters are named by the name given in the particle editor.
#[derive(Debug, Clone, PartialEq)]
pub enum ParticlesCommand {
    Start { emitter: String },
    Stop { emitter: String },
    Burst { emitter: String, count: f64 },
    Move { emitter: String, x: f64, y: f64 },
    Clear { emitter: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineTarget {
    Frame(u16),
    Label(String),
    /// `stop!` / `play!`: stay on the current frame without running it again.
    Here,
    /// `gonext!`: the frame after the current one.
    Next,
    /// `goprev!`: the frame before the current one.
    Previous,
}

/// Reserved targets `stop!`, `play!`, `gonext!` and `goprev!` compile to.
/// They start with a control character, so no label can collide with them.
pub const TIMELINE_HERE: &str = "\u{1}here";
pub const TIMELINE_NEXT: &str = "\u{1}next";
pub const TIMELINE_PREVIOUS: &str = "\u{1}previous";

#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionReport {
    pub actions: Vec<RuntimeAction>,
    pub diagnostics: Vec<RuntimeDiagnostic>,
    pub instructions_executed: usize,
}

pub type RuntimeDiagnostic = Diagnostic;

trait RuntimeDiagnosticExt {
    fn at_line(line: usize, message: impl Into<String>) -> RuntimeDiagnostic;
}

impl RuntimeDiagnosticExt for RuntimeDiagnostic {
    fn at_line(line: usize, message: impl Into<String>) -> RuntimeDiagnostic {
        RuntimeDiagnostic {
            line,
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_data_is_sparse_and_survives_calls_and_events() {
        let mut r = Runtime::new();
        let init = r.execute_source(
            r#"import q0.data
q0data.set("hp", 4294967295, 3)
pb func hurt key {
  q0data.set("hp", 4294967295, q0data.get("hp", 4294967295) - 1)
}
pb func angle {
  return atan2(1, 0)
}
listen key.down hurt
"#,
        );
        assert!(init.diagnostics.is_empty(), "{:?}", init.diagnostics);
        assert!(Arc::ptr_eq(
            &r.compiled_functions["hurt"].chunk,
            &r.compiled_functions["angle"].chunk
        ));
        let event = r.dispatch_event("key.down", &[RuntimeValue::String("a".into())], 100);
        assert!(event.diagnostics.is_empty());
        let result = r.execute_source(
            r#"hp = q0data.get("hp", 4294967295)
q0data.set("hp", 4294967295, null)
empty = q0data.get("hp", 4294967295)
a = angle()"#,
        );
        assert!(result.diagnostics.is_empty());
        assert_eq!(r.vars["hp"], RuntimeValue::Number(2.0));
        assert_eq!(r.vars["empty"], RuntimeValue::Null);
        assert_eq!(
            r.vars["a"],
            RuntimeValue::Number(std::f64::consts::FRAC_PI_2)
        );
        for bad in [
            r#"q0data.get("hp", -1)"#,
            r#"q0data.set("hp", 0.1, 3)"#,
            "q0scene.pose! 0, 1, 1, 1, 1, 0, 0, 1",
            "q0scene.pose! 1, 1, 1, 1, 1, 0, -1, 1",
        ] {
            assert!(!r.execute_source(bad).diagnostics.is_empty(), "{bad}");
        }
    }

    #[test]
    fn executes_assignments_and_timeline_actions() {
        let mut runtime = Runtime::new();
        let report = runtime.execute_source(
            r#"start = 2
label = "intro"
gorun! start
gostop! label
"#,
        );

        assert_eq!(report.diagnostics, Vec::new());
        assert_eq!(runtime.vars["start"], RuntimeValue::Number(2.0));
        assert_eq!(
            report.actions,
            vec![
                RuntimeAction::GoRun(TimelineTarget::Frame(2)),
                RuntimeAction::GoStop(TimelineTarget::Label("intro".to_string())),
            ]
        );
    }

    #[test]
    fn flash_style_stop_play_and_steps_stay_or_step_without_a_target() {
        let source = "stop!
play!
gonext!
goprev!
";
        let mut runtime = Runtime::new();
        let report = runtime.execute_source(source);
        assert_eq!(report.diagnostics, Vec::new());
        assert_eq!(
            report.actions,
            vec![
                RuntimeAction::GoStop(TimelineTarget::Here),
                RuntimeAction::GoRun(TimelineTarget::Here),
                RuntimeAction::GoStop(TimelineTarget::Next),
                RuntimeAction::GoStop(TimelineTarget::Previous),
            ]
        );
        let program = crate::q0lang::parser::parse(source);
        assert_eq!(
            crate::q0lang::printer::print_program(&program.statements).0,
            source
        );
    }

    #[test]
    fn root_run_and_stop_reach_the_main_timeline_on_the_window_channel() {
        let source = "rootrun! \"intro\"
rootstop!
";
        let mut runtime = Runtime::new();
        let report = runtime.execute_source(source);
        assert_eq!(report.diagnostics, Vec::new());
        assert_eq!(
            report.actions,
            vec![
                RuntimeAction::Window(WindowCommand::RootTimeline {
                    play: true,
                    target: resolve_timeline_target(RuntimeValue::String("intro".into())),
                }),
                RuntimeAction::Window(WindowCommand::RootTimeline {
                    play: false,
                    target: TimelineTarget::Here,
                }),
            ]
        );
        let program = crate::q0lang::parser::parse(source);
        assert_eq!(
            crate::q0lang::printer::print_program(&program.statements).0,
            source
        );
    }

    #[test]
    fn tracks_listeners_without_duplicates_and_removes_them() {
        let mut runtime = Runtime::new();
        let report = runtime.execute_source(
            r#"listen mouse.click onClick
listen mouse.click onClick
listen mouse.move onMove
xlisten mouse.click onClick
"#,
        );

        assert_eq!(report.diagnostics, Vec::new());
        assert!(!runtime.listeners.contains_key("mouse.click"));
        assert_eq!(runtime.listeners["mouse.move"], vec!["onMove".to_string()]);
    }

    #[test]
    fn executes_do_blocks() {
        let mut runtime = Runtime::new();
        let report = runtime.execute_source(
            r#"do! {
  frame = 3 + 4
  gorun! frame
}
"#,
        );

        assert_eq!(report.diagnostics, Vec::new());
        assert_eq!(runtime.vars["frame"], RuntimeValue::Number(7.0));
        assert_eq!(
            report.actions,
            vec![RuntimeAction::GoRun(TimelineTarget::Frame(7))]
        );
    }

    #[test]
    fn evaluates_math_core_without_timeline_host() {
        let mut runtime = Runtime::new();
        let report = runtime.execute_source(
            r#"import q0.math
x = sin(pi / 2)
y = clamp(lerp(0, 10, 0.75), 2, 6)
name = "Q0" + " tools"
"#,
        );

        assert_eq!(report.diagnostics, Vec::new());
        match runtime.vars["x"] {
            RuntimeValue::Number(n) => assert!((n - 1.0).abs() < 0.000001),
            _ => panic!("x should be a number"),
        }
        assert_eq!(runtime.vars["y"], RuntimeValue::Number(6.0));
        assert_eq!(
            runtime.vars["name"],
            RuntimeValue::String("Q0 tools".to_string())
        );
    }

    #[test]
    fn emits_q0shell_actions_without_touching_filesystem() {
        let mut runtime = Runtime::new();
        let report = runtime.execute_source(
            r#"q0shell.write! "out.txt", "frame=" + round(1.5)
q0shell.delete! "old.txt"
"#,
        );

        assert_eq!(report.diagnostics, Vec::new());
        assert_eq!(
            report.actions,
            vec![
                RuntimeAction::ShellCommand {
                    command: "write".to_string(),
                    args: vec![
                        RuntimeValue::String("out.txt".to_string()),
                        RuntimeValue::String("frame=2".to_string()),
                    ],
                },
                RuntimeAction::ShellCommand {
                    command: "delete".to_string(),
                    args: vec![RuntimeValue::String("old.txt".to_string())],
                },
            ]
        );
    }

    #[test]
    fn registers_function_signatures_and_imports() {
        let mut runtime = Runtime::new();
        let report = runtime.execute_source(
            r#"import q0.mouse
pb func openDoor actor speed
pr func cacheFrame frame
"#,
        );

        assert_eq!(report.diagnostics, Vec::new());
        assert!(runtime.imported_libraries.contains("q0.mouse"));
        assert_eq!(
            runtime.public_functions["openDoor"].params,
            vec!["actor".to_string(), "speed".to_string()]
        );
        assert_eq!(
            runtime.private_functions["cacheFrame"].params,
            vec!["frame".to_string()]
        );
    }

    #[test]
    fn emits_semantic_scene_switch_action() {
        let mut runtime = Runtime::new();
        let report =
            runtime.execute_source("import q0.scene\nq0scene.switch! \"startinggamepart2\"\n");
        assert_eq!(report.diagnostics, Vec::new());
        assert_eq!(
            report.actions,
            vec![RuntimeAction::SceneSwitch {
                alias: "startinggamepart2".into(),
            }]
        );
    }

    #[test]
    fn scene_switch_inside_function_emits_when_the_function_is_called() {
        let mut runtime = Runtime::new();
        let report = runtime.execute_source(
            "pb func leave_room x {\n  q0scene.switch! \"room_2\"\n  return x\n}\nvalue = leave_room(7)\n",
        );
        assert_eq!(report.diagnostics, Vec::new());
        assert_eq!(
            report.actions,
            vec![RuntimeAction::SceneSwitch {
                alias: "room_2".into(),
            }]
        );
        assert_eq!(runtime.vars["value"], RuntimeValue::Number(7.0));
    }

    #[test]
    fn rejects_non_name_scene_switch_argument() {
        let mut runtime = Runtime::new();
        let report = runtime.execute_source("q0scene.switch! 12\n");
        assert!(report.actions.is_empty());
        assert_eq!(report.diagnostics.len(), 1);
        assert!(report.diagnostics[0]
            .message
            .contains("q0scene.switch! expects"));
    }

    #[test]
    fn emits_semantic_rig_runtime_actions() {
        let mut runtime = Runtime::new();
        let report = runtime.execute_source(
            r#"import q0.rig
base = 10
q0rig.position! "look", base + 2, 7
q0rig.value! "arm blend", 0.75
q0rig.reset! "look"
q0rig.pose! "wave", 0.6
q0rig.pose_reset! "wave"
"#,
        );
        assert_eq!(report.diagnostics, Vec::new());
        assert_eq!(
            report.actions,
            vec![
                RuntimeAction::RigSetPosition {
                    control: "look".into(),
                    x: 12.0,
                    y: 7.0,
                },
                RuntimeAction::RigSetValue {
                    control: "arm blend".into(),
                    value: 0.75,
                },
                RuntimeAction::RigReset {
                    control: "look".into(),
                },
                RuntimeAction::RigSetPose {
                    pose: "wave".into(),
                    weight: 0.6,
                },
                RuntimeAction::RigResetPose {
                    pose: "wave".into(),
                },
            ]
        );
    }

    #[test]
    fn reports_bad_rig_runtime_command_arguments_without_emitting_action() {
        let mut runtime = Runtime::new();
        let report = runtime.execute_source("q0rig.position! 12, 'bad'\n");
        assert!(report.actions.is_empty());
        assert_eq!(report.diagnostics.len(), 1);
        assert!(report.diagnostics[0]
            .message
            .contains("q0rig.position! expects"));
    }

    #[test]
    fn runtime_errors_report_qvm_source_line() {
        let mut runtime = Runtime::new();
        let report = runtime.execute_source("ok = 1\nbad = -\"text\"\n");
        assert_eq!(runtime.vars["ok"], RuntimeValue::Number(1.0));
        assert_eq!(report.diagnostics.len(), 1);
        assert_eq!(report.diagnostics[0].line, 2);
        assert!(report.diagnostics[0].message.contains("cannot negate"));
    }

    #[test]
    fn source_bytecode_is_cached_across_repeated_frame_style_execution() {
        let mut runtime = Runtime::new();
        let source = "counter = counter + 1\n";
        runtime
            .vars
            .insert("counter".into(), RuntimeValue::Number(0.0));
        assert!(runtime.execute_source(source).diagnostics.is_empty());
        assert_eq!(runtime.compiled_source_cache.len(), 1);
        let first = Arc::clone(
            runtime
                .compiled_source_cache
                .get(source)
                .expect("cached chunk"),
        );
        assert!(runtime.execute_source(source).diagnostics.is_empty());
        let second = Arc::clone(
            runtime
                .compiled_source_cache
                .get(source)
                .expect("same cached chunk"),
        );
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(runtime.vars["counter"], RuntimeValue::Number(2.0));
    }

    #[test]
    fn executes_if_while_bool_and_real_function_return() {
        let mut runtime = Runtime::new();
        let report = runtime.execute_source(
            r#"pb func climb x limit {
  while x < limit {
    x = x + 1
  }
  if x == limit and not false {
    return x
  }
  return 0
}
result = climb(1, 3)
"#,
        );
        assert_eq!(report.diagnostics, Vec::new(), "{:?}", report.diagnostics);
        assert_eq!(runtime.vars["result"], RuntimeValue::Number(3.0));
        assert!(!runtime.vars.contains_key("x"));
        assert!(!runtime.vars.contains_key("limit"));
    }

    #[test]
    fn executable_function_survives_into_later_frame_style_source() {
        let mut runtime = Runtime::new();
        let init = runtime.execute_source(
            r#"pb func plus_one x {
  return x + 1
}
"#,
        );
        assert_eq!(init.diagnostics, Vec::new(), "{:?}", init.diagnostics);
        assert!(runtime.compiled_functions.contains_key("plus_one"));

        let frame = runtime.execute_source("result = plus_one(9)\n");
        assert_eq!(frame.diagnostics, Vec::new(), "{:?}", frame.diagnostics);
        assert_eq!(runtime.vars["result"], RuntimeValue::Number(10.0));
    }

    #[test]
    fn boolean_short_circuit_skips_unreached_function_call() {
        let mut runtime = Runtime::new();
        let report = runtime
            .execute_source("a = false and missing_function()\nb = true or missing_function()\n");
        assert_eq!(report.diagnostics, Vec::new(), "{:?}", report.diagnostics);
        assert_eq!(runtime.vars["a"], RuntimeValue::Bool(false));
        assert_eq!(runtime.vars["b"], RuntimeValue::Bool(true));
    }

    #[test]
    fn recursive_function_is_bounded_by_qvm_instruction_budget() {
        let mut runtime = Runtime::new();
        let report = runtime.execute_source_with_budget(
            r#"pr func forever {
  return forever()
}
result = forever()
"#,
            48,
        );
        assert!(report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("instruction budget exceeded")));
    }
}

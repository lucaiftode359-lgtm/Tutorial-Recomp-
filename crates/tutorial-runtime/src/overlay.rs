use std::path::PathBuf;

use egui::{ComboBox, Slider, Ui, Window};
use tutorial_core::config::{
    Clouds, GraphicsBackend, Particles, RecompConfig, SmoothLighting, VideoSettings,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Video,
    Graphics,
    Shaders,
    Mods,
}

#[derive(Default)]
pub struct OverlayState {
    pub visible: bool,
    pub tab: Tab,
}

/// Requests produced by the overlay. The runtime applies them after the frame is presented.
#[derive(Default)]
pub struct OverlayOutput {
    pub settings_changed: bool,
    pub backend: Option<GraphicsBackend>,
    pub shader: Option<Option<PathBuf>>,
    pub mods_changed: bool,
}

const GUI_SCALE: &[(u8, &str)] = &[(0, "Auto"), (1, "1x"), (2, "2x"), (3, "3x"), (4, "4x")];
const SMOOTH: &[(SmoothLighting, &str)] = &[
    (SmoothLighting::Off, "Off"),
    (SmoothLighting::Minimum, "Minimum"),
    (SmoothLighting::Maximum, "Maximum"),
];
const CLOUDS: &[(Clouds, &str)] = &[
    (Clouds::Off, "Off"),
    (Clouds::Fast, "Fast"),
    (Clouds::Fancy, "Fancy"),
];
const PARTICLES: &[(Particles, &str)] = &[
    (Particles::All, "All"),
    (Particles::Decreased, "Decreased"),
    (Particles::Minimal, "Minimal"),
];
const BACKENDS: &[(GraphicsBackend, &str)] = &[
    (GraphicsBackend::Auto, "Auto"),
    (GraphicsBackend::Vulkan, "Vulkan 1.1+"),
    (GraphicsBackend::Dx12, "DirectX 12"),
    (GraphicsBackend::Dx11, "DirectX 11 (OpenGL)"),
    (GraphicsBackend::OpenGl, "OpenGL ES 3.0"),
];

/// Draws the in-game settings window. Returns the requested changes.
pub fn draw(
    ctx: &egui::Context,
    state: &mut OverlayState,
    config: &mut RecompConfig,
    shader_options: &[PathBuf],
    available_mods: &[String],
    adapter_name: &str,
) -> OverlayOutput {
    let mut out = OverlayOutput::default();
    if !state.visible {
        return out;
    }

    let mut open = true;
    Window::new("Settings")
        .open(&mut open)
        .default_width(420.0)
        .resizable(true)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut state.tab, Tab::Video, "Video");
                ui.selectable_value(&mut state.tab, Tab::Graphics, "Graphics");
                ui.selectable_value(&mut state.tab, Tab::Shaders, "Shaders");
                ui.selectable_value(&mut state.tab, Tab::Mods, "Mods");
            });
            ui.separator();

            match state.tab {
                Tab::Video => {
                    if video_tab(ui, &mut config.video) {
                        out.settings_changed = true;
                    }
                }
                Tab::Graphics => {
                    let mut selected = config.graphics_backend;
                    if enum_combo(ui, "Graphics API", &mut selected, BACKENDS)
                        && selected != config.graphics_backend
                    {
                        out.backend = Some(selected);
                    }
                    ui.label(format!("Active adapter: {adapter_name}"));
                    ui.label("Switching the API rebuilds the GPU device.");
                }
                Tab::Shaders => {
                    let current = config.shader_pack.clone();
                    if ui
                        .selectable_label(current.is_none(), "Built-in passthrough")
                        .clicked()
                    {
                        out.shader = Some(None);
                    }
                    for path in shader_options {
                        let label = path.file_name().and_then(|n| n.to_str()).unwrap_or("?");
                        if ui
                            .selectable_label(current.as_ref() == Some(path), label)
                            .clicked()
                        {
                            out.shader = Some(Some(path.clone()));
                        }
                    }
                    if shader_options.is_empty() {
                        ui.label("Add .zip or folder packs to packs/shaders.");
                    }
                }
                Tab::Mods => {
                    if available_mods.is_empty() {
                        ui.label("No .wasm mods found in mods/.");
                    }
                    for name in available_mods {
                        let mut enabled = config.mods.contains(name);
                        if ui.checkbox(&mut enabled, name.as_str()).changed() {
                            if enabled {
                                config.mods.push(name.clone());
                            } else {
                                config.mods.retain(|m| m != name);
                            }
                            out.mods_changed = true;
                        }
                    }
                    ui.label("Enabled mods load when the mod list is applied.");
                }
            }
        });

    if !open {
        state.visible = false;
    }
    out
}

fn video_tab(ui: &mut Ui, v: &mut VideoSettings) -> bool {
    let mut c = false;
    c |= ui
        .add(Slider::new(&mut v.render_distance, 2..=64).text("Render Distance"))
        .changed();
    c |= ui
        .add(Slider::new(&mut v.simulation_distance, 2..=64).text("Simulation Distance"))
        .changed();
    c |= ui.add(Slider::new(&mut v.fov, 30..=110).text("FOV")).changed();
    c |= ui.checkbox(&mut v.dynamic_fov, "Dynamic FOV").changed();
    c |= enum_combo(ui, "GUI Scale", &mut v.gui_scale, GUI_SCALE);

    let mut unlimited = v.max_framerate == 0;
    if ui.checkbox(&mut unlimited, "Unlimited framerate").changed() {
        v.max_framerate = if unlimited { 0 } else { 60 };
        c = true;
    }
    if !unlimited {
        c |= ui
            .add(Slider::new(&mut v.max_framerate, 30..=240).text("Max Framerate"))
            .changed();
    }

    c |= ui
        .add(Slider::new(&mut v.resolution_scale, 0.5..=2.0).text("Resolution Scale").step_by(0.05))
        .changed();
    c |= ui.checkbox(&mut v.vsync, "VSync").changed();
    c |= enum_combo(ui, "Smooth Lighting", &mut v.smooth_lighting, SMOOTH);
    c |= enum_combo(ui, "Clouds", &mut v.clouds, CLOUDS);
    c |= enum_combo(ui, "Particles", &mut v.particles, PARTICLES);
    c |= ui.checkbox(&mut v.entity_shadows, "Entity Shadows").changed();
    c |= ui
        .add(Slider::new(&mut v.mipmap_levels, 0..=4).text("Mipmap Levels"))
        .changed();
    c |= ui
        .add(Slider::new(&mut v.chunk_builder_threads, 1..=16).text("Chunk Builder Threads"))
        .changed();
    c
}

fn enum_combo<T: PartialEq + Copy>(
    ui: &mut Ui,
    label: &str,
    value: &mut T,
    options: &[(T, &str)],
) -> bool {
    let current = options
        .iter()
        .find(|(v, _)| *v == *value)
        .map(|(_, l)| *l)
        .unwrap_or("?");
    let mut changed = false;
    ComboBox::from_label(label)
        .selected_text(current)
        .show_ui(ui, |ui| {
            for (v, l) in options {
                if ui.selectable_value(&mut *value, *v, *l).changed() {
                    changed = true;
                }
            }
        });
    changed
}

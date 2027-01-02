pub mod blit;
pub mod gpu;
pub mod overlay;
pub mod shaders;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tutorial_core::config::{GraphicsBackend, InputKind, RecompConfig, VideoSettings};
use tutorial_core::memory::{AobPattern, Perms, VirtualMemory};
use tutorial_core::mods::{ModManager, ResourceVfs};
use std::sync::atomic::AtomicU32;

use blit::Blit;
use tutorial_core::host::{AudioQueue, FrameSlot, HostModule, InputState};
use tutorial_core::posix::{PosixModule, HEAP_BASE, HEAP_SIZE};
use tutorial_core::shims::{LogShim, ShimRegistry};
use tutorial_recomp::{generated, StepOutcome};
use tutorial_core::{pkg, CpuContext};

use gpu::{create_color_target, GpuContext, SurfaceSource};
use overlay::{OverlayOutput, OverlayState};
use shaders::{PostChain, ShaderPack};

pub const GUEST_BASE: u64 = 0x0040_0000;
pub const STACK_BASE: u64 = 0x7000_0000;
pub const STACK_SIZE: usize = 0x0010_0000;
pub const MODS_DIR: &str = "mods";
pub const SHADER_DIR: &str = "packs/shaders";

/// What the guest is doing. Only `Running` is stepped; the window stays open in every state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuestState {
    /// Built without the `lifted` feature.
    NotLifted,
    /// Lifted code is present but no guest image was mapped.
    NoImage,
    Running,
    Halted,
    Faulted,
}

struct AobSite {
    name: String,
    addr: u64,
}

pub struct Runtime {
    pub config: RecompConfig,
    pub config_path: PathBuf,
    pub overlay: OverlayState,
    pub mem: VirtualMemory,
    pub mods: ModManager,
    pub vfs: Arc<ResourceVfs>,
    pub frames: FrameSlot,
    pub input: InputState,
    pub audio: AudioQueue,
    blit: Blit,
    pub cpu: CpuContext,
    pub shims: ShimRegistry,
    pub egui_ctx: egui::Context,
    source: SurfaceSource,
    size: (u32, u32),
    gpu: GpuContext,
    egui_renderer: egui_wgpu::Renderer,
    scene_view: wgpu::TextureView,
    chain: PostChain,
    aob_sites: Vec<AobSite>,
    available_mods: Vec<String>,
    shader_options: Vec<PathBuf>,
    overlay_was_visible: bool,
    frame_count: u64,
    guest: GuestState,
}

impl Runtime {
    pub fn new(
        config: RecompConfig,
        config_path: PathBuf,
        source: SurfaceSource,
        size: (u32, u32),
    ) -> Result<Self> {
        let mut mem = VirtualMemory::new();
        mem.map("stack", STACK_BASE, STACK_SIZE, Perms::RW)?;
        mem.map("heap", HEAP_BASE, HEAP_SIZE, Perms::RW)?;
        let mut cpu = CpuContext::new(0, STACK_BASE + STACK_SIZE as u64 - 16);

        let image_path = config.extracted_elf.clone().or_else(|| {
            (config.input_kind == InputKind::RawElf).then(|| config.input_path.clone())
        });
        if let Some(path) = image_path {
            match fs::read(&path) {
                Ok(bytes) => {
                    let image = pkg::load_elf(&bytes, &mut mem, GUEST_BASE)?;
                    cpu.rip = image.entry;
                    log::info!("guest image mapped, entry 0x{:016X}", image.entry);
                }
                Err(e) => log::warn!("guest image unavailable ({}): {e}", path.display()),
            }
        }

        let mut mods = ModManager::new();
        if let Err(e) = mods.load_enabled(Path::new(MODS_DIR), &config.mods, &mut mem) {
            log::warn!("mods: {e:#}");
        }

        let mut vfs = ResourceVfs::new();
        for pack in &config.resource_packs {
            if pack.extension().and_then(|e| e.to_str()) == Some("zip") {
                let bytes = fs::read(pack)
                    .with_context(|| format!("cannot read {}", pack.display()))?;
                vfs.mount_zip(&bytes)?;
            } else {
                vfs.mount_folder(pack)?;
            }
        }

        let vfs = Arc::new(vfs);
        let frames: FrameSlot = Default::default();
        let input: InputState = Arc::new(AtomicU32::new(0));
        let audio: AudioQueue = Default::default();

        let mut shims = ShimRegistry::new();
        shims.register(Box::new(LogShim));
        shims.register(Box::new(PosixModule::new(vfs.clone())));
        shims.register(Box::new(HostModule::new(frames.clone(), input.clone(), audio.clone())));
        shims.bind_imports(generated::IMPORTS.iter().map(|import| import.name).collect());

        let gpu = GpuContext::new(config.graphics_backend, &source, size, config.video.vsync)?;
        log::info!("gpu: {} ({:?})", gpu.adapter_name, gpu.format());
        let egui_renderer = egui_wgpu::Renderer::new(&gpu.device, gpu.format(), None, 1);
        let scene_view = create_color_target(
            &gpu.device,
            gpu.format(),
            scaled_size(size, config.video.resolution_scale),
            "scene",
        );
        let chain = build_chain(&gpu.device, gpu.format(), config.shader_pack.as_deref(), size);
        let blit = Blit::new(&gpu.device, gpu.format());

        let guest = if !generated::LIFTED {
            GuestState::NotLifted
        } else if cpu.rip == 0 {
            GuestState::NoImage
        } else {
            GuestState::Running
        };
        log::info!("guest state: {guest:?}");

        let mut this = Self {
            config,
            config_path,
            overlay: OverlayState::default(),
            mem,
            mods,
            vfs,
            frames,
            input,
            audio,
            blit,
            cpu,
            shims,
            egui_ctx: egui::Context::default(),
            source,
            size,
            gpu,
            egui_renderer,
            scene_view,
            chain,
            aob_sites: Vec::new(),
            available_mods: ModManager::available(Path::new(MODS_DIR)).unwrap_or_default(),
            shader_options: shaders::discover(Path::new(SHADER_DIR)),
            overlay_was_visible: false,
            frame_count: 0,
            guest,
        };
        this.apply_aob_bindings()?;
        Ok(this)
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 {
            return Ok(());
        }
        self.size = (width, height);
        self.gpu.resize(width, height);
        self.rebuild_targets();
        Ok(())
    }

    /// Advances the guest by one block budget. A fault (unsupported instruction, missing block,
    /// unresolved import) stops the guest and is logged once, without closing the window.
    fn step_guest(&mut self) {
        if self.guest != GuestState::Running {
            return;
        }
        match tutorial_recomp::step(&mut self.cpu, &mut self.mem, &mut self.shims) {
            Ok(StepOutcome::Continue | StepOutcome::Presented) => {}
            Ok(StepOutcome::Halted) => {
                log::info!("guest halted on host frame {}", self.frame_count);
                self.guest = GuestState::Halted;
            }
            Err(e) => {
                log::error!(
                    "guest stopped on host frame {} at rip 0x{:016X}: {e:#}",
                    self.frame_count,
                    self.cpu.rip
                );
                self.guest = GuestState::Faulted;
            }
        }
    }

    /// Runs one frame: guest step, mods, scene, shader chain, overlay. Returns platform output for egui-winit.
    pub fn frame(&mut self, mut input: egui::RawInput) -> Result<egui::PlatformOutput> {
        self.step_guest();
        self.mods.tick_all(&mut self.mem)?;
        // The guest presents at most one frame per host frame; the newest one wins.
        let pending = self.frames.lock().ok().and_then(|mut slot| slot.take());
        if let Some(frame) = pending {
            self.blit.upload(&self.gpu.device, &self.gpu.queue, &frame)?;
        }

        if input.screen_rect.is_none() {
            input.screen_rect = Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(self.size.0 as f32, self.size.1 as f32),
            ));
        }

        if self.overlay.visible && !self.overlay_was_visible {
            self.shader_options = shaders::discover(Path::new(SHADER_DIR));
        }
        self.overlay_was_visible = self.overlay.visible;

        let Some(surface_tex) = self.gpu.acquire()? else {
            return Ok(egui::PlatformOutput::default());
        };
        let view = surface_tex.texture.create_view(&Default::default());

        let mut out = OverlayOutput::default();
        let full = self.egui_ctx.run(input, |ctx| {
            out = overlay::draw(
                ctx,
                &mut self.overlay,
                &mut self.config,
                &self.shader_options,
                &self.available_mods,
                &self.gpu.adapter_name,
            );
        });

        let egui::FullOutput {
            platform_output,
            textures_delta,
            shapes,
            pixels_per_point,
            ..
        } = full;

        let device = &self.gpu.device;
        let queue = &self.gpu.queue;
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("frame"),
        });

        self.draw_scene(&mut enc);
        self.chain.render(device, &mut enc, &self.scene_view, &view);

        let paint = self.egui_ctx.tessellate(shapes, pixels_per_point);
        for (id, delta) in &textures_delta.set {
            self.egui_renderer.update_texture(device, queue, *id, delta);
        }
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.size.0, self.size.1],
            pixels_per_point,
        };
        let extra = self
            .egui_renderer
            .update_buffers(device, queue, &mut enc, &paint, &screen);
        {
            let mut pass = enc
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("egui"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                });
            self.egui_renderer.render(&mut pass, &paint, &screen);
        }
        for id in &textures_delta.free {
            self.egui_renderer.free_texture(id);
        }

        queue.submit(extra.into_iter().chain(std::iter::once(enc.finish())));
        surface_tex.present();
        self.frame_count = self.frame_count.wrapping_add(1);

        self.apply_overlay(out)?;
        Ok(platform_output)
    }

    /// Clears the scene target, then draws the newest guest frame over it. Until the guest
    /// presents one, the clear color shows its state.
    fn draw_scene(&self, enc: &mut wgpu::CommandEncoder) {
        let clear = match self.guest {
            GuestState::Running => wgpu::Color::BLACK,
            GuestState::Faulted => wgpu::Color { r: 0.25, g: 0.01, b: 0.01, a: 1.0 },
            GuestState::NotLifted | GuestState::NoImage | GuestState::Halted => {
                wgpu::Color { r: 0.01, g: 0.01, b: 0.05, a: 1.0 }
            }
        };
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("scene"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &self.scene_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(clear),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        self.blit.draw(&mut pass);
    }

    fn apply_overlay(&mut self, out: OverlayOutput) -> Result<()> {
        let mut dirty = false;

        if let Some(backend) = out.backend {
            self.switch_backend(backend);
            dirty = true;
        }
        if let Some(shader) = out.shader {
            self.config.shader_pack = shader;
            self.rebuild_chain();
            dirty = true;
        }
        if out.settings_changed {
            self.config.video = std::mem::take(&mut self.config.video).sanitized();
            self.gpu.set_vsync(self.config.video.vsync);
            self.apply_aob_bindings()?;
            self.rebuild_targets();
            dirty = true;
        }
        if out.mods_changed {
            self.reload_mods()?;
            dirty = true;
        }
        if dirty {
            self.config.save(&self.config_path)?;
        }
        Ok(())
    }

    fn switch_backend(&mut self, backend: GraphicsBackend) {
        match GpuContext::new(backend, &self.source, self.size, self.config.video.vsync) {
            Ok(gpu) => {
                self.gpu = gpu;
                self.blit = Blit::new(&self.gpu.device, self.gpu.format());
                self.config.graphics_backend = backend;
                self.egui_renderer =
                    egui_wgpu::Renderer::new(&self.gpu.device, self.gpu.format(), None, 1);
                self.rebuild_chain();
                self.rebuild_targets();
            }
            Err(e) => log::warn!("{backend:?} unavailable, keeping current API: {e:#}"),
        }
    }

    fn rebuild_chain(&mut self) {
        self.chain = build_chain(
            &self.gpu.device,
            self.gpu.format(),
            self.config.shader_pack.as_deref(),
            self.size,
        );
    }

    fn rebuild_targets(&mut self) {
        let scene = scaled_size(self.size, self.config.video.resolution_scale);
        self.scene_view = create_color_target(&self.gpu.device, self.gpu.format(), scene, "scene");
        self.chain.resize(&self.gpu.device, self.size);
    }

    fn reload_mods(&mut self) -> Result<()> {
        let mut mods = ModManager::new();
        if let Err(e) = mods.load_enabled(Path::new(MODS_DIR), &self.config.mods, &mut self.mem) {
            log::warn!("mods: {e:#}");
        }
        self.mods = mods;
        self.available_mods = ModManager::available(Path::new(MODS_DIR))?;
        Ok(())
    }

    /// Applies Java-style video options to guest memory. The first successful match of each
    /// binding's signature is recorded so later changes rewrite the same address.
    fn apply_aob_bindings(&mut self) -> Result<()> {
        for binding in &self.config.aob_bindings {
            let pattern = AobPattern::parse(&binding.pattern)
                .with_context(|| format!("binding '{}'", binding.name))?;
            let replacement = render_replacement(
                &binding.replacement,
                &self.config.video,
                &binding.name,
                pattern.len(),
            )?;

            let known = self
                .aob_sites
                .iter()
                .find(|site| site.name == binding.name)
                .map(|site| site.addr);

            let addr = match known {
                Some(addr) => addr,
                None => {
                    let hits = self.mem.aob_scan(&pattern);
                    match hits.as_slice() {
                        [addr] => {
                            self.aob_sites.push(AobSite {
                                name: binding.name.clone(),
                                addr: *addr,
                            });
                            *addr
                        }
                        [] => {
                            log::warn!("AOB '{}' not found in guest image", binding.name);
                            continue;
                        }
                        many => bail!(
                            "'{}' matched {} times; refusing ambiguous patch",
                            binding.name,
                            many.len()
                        ),
                    }
                }
            };
            self.mem.poke(addr, &replacement)?;
        }
        Ok(())
    }
}

fn scaled_size(size: (u32, u32), scale: f32) -> (u32, u32) {
    let s = |v: u32| ((v as f32 * scale).round().max(1.0)) as u32;
    (s(size.0), s(size.1))
}

fn build_chain(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    shader: Option<&Path>,
    size: (u32, u32),
) -> PostChain {
    let pack = match shader {
        Some(path) => ShaderPack::load(path).unwrap_or_else(|e| {
            log::warn!("shaders: {e:#}; using built-in passthrough");
            ShaderPack::builtin()
        }),
        None => ShaderPack::builtin(),
    };
    match PostChain::new(device, format, &pack, size) {
        Ok(chain) => chain,
        Err(e) => {
            log::warn!("shaders: {e:#}; falling back to built-in passthrough");
            PostChain::new(device, format, &ShaderPack::builtin(), size)
                .expect("built-in passthrough must compile")
        }
    }
}

/// Builds the bytes for one AOB replacement. The template is whitespace-separated hex bytes,
/// where `VAL` is replaced by the byte value of the named setting.
fn render_replacement(
    template: &str,
    video: &VideoSettings,
    name: &str,
    len: usize,
) -> Result<Vec<u8>> {
    let value = setting_byte(name, video);
    let mut out = Vec::new();
    for token in template.split_whitespace() {
        if token.eq_ignore_ascii_case("VAL") {
            out.push(value.with_context(|| format!("no byte value for setting '{name}'"))?);
        } else {
            out.push(
                u8::from_str_radix(token, 16)
                    .with_context(|| format!("bad byte '{token}' in binding '{name}'"))?,
            );
        }
    }
    if out.len() != len {
        bail!("replacement for '{name}' is {} bytes, pattern is {len}", out.len());
    }
    Ok(out)
}

fn setting_byte(name: &str, v: &VideoSettings) -> Option<u8> {
    use tutorial_core::config::{Clouds, Particles, SmoothLighting};
    Some(match name {
        "render_distance" => v.render_distance,
        "simulation_distance" => v.simulation_distance,
        "fov" => v.fov,
        "dynamic_fov" => v.dynamic_fov as u8,
        "gui_scale" => v.gui_scale,
        "vsync" => v.vsync as u8,
        "smooth_lighting" => match v.smooth_lighting {
            SmoothLighting::Off => 0,
            SmoothLighting::Minimum => 1,
            SmoothLighting::Maximum => 2,
        },
        "clouds" => match v.clouds {
            Clouds::Off => 0,
            Clouds::Fast => 1,
            Clouds::Fancy => 2,
        },
        "particles" => match v.particles {
            Particles::All => 0,
            Particles::Decreased => 1,
            Particles::Minimal => 2,
        },
        "entity_shadows" => v.entity_shadows as u8,
        "mipmap_levels" => v.mipmap_levels,
        "chunk_builder_threads" => v.chunk_builder_threads,
        _ => return None,
    })
}

/// Asks which graphics API to start with, on every launch. Enter keeps `current`.
/// Reads from stdin, so it works in the console that `start.bat` opens.
pub fn choose_backend(current: GraphicsBackend) -> Result<GraphicsBackend> {
    use std::io::{self, BufRead, Write};

    let mut options = vec![
        (GraphicsBackend::Vulkan, "Vulkan 1.1+"),
        (GraphicsBackend::Dx12, "DirectX 12 (Windows)"),
        (GraphicsBackend::Dx11, "DirectX 11 (runs on OpenGL)"),
        (GraphicsBackend::OpenGl, "DirectX 10 / OpenGL ES 3.0"),
        (GraphicsBackend::Auto, "Auto (Vulkan, DX12, then OpenGL)"),
    ];
    if !cfg!(windows) {
        options.retain(|(backend, _)| *backend != GraphicsBackend::Dx12);
    }

    let stdin = io::stdin();
    loop {
        println!("Graphics API:");
        for (index, (backend, label)) in options.iter().enumerate() {
            let marker = if *backend == current { " (current)" } else { "" };
            println!("  {}. {label}{marker}", index + 1);
        }
        print!("Choose 1-{} [Enter keeps the current one]: ", options.len());
        io::stdout().flush()?;

        let mut line = String::new();
        if stdin.lock().read_line(&mut line)? == 0 {
            return Ok(current);
        }
        let choice = line.trim();
        if choice.is_empty() {
            return Ok(current);
        }
        match choice.parse::<usize>() {
            Ok(n) if (1..=options.len()).contains(&n) => return Ok(options[n - 1].0),
            _ => println!("Not a valid choice, try again."),
        }
    }
}

#[cfg(not(target_os = "android"))]
pub fn run_desktop(config_path: &Path) -> Result<()> {
    use winit::event::{ElementState, Event, KeyEvent, WindowEvent};
    use winit::event_loop::ControlFlow;
    use winit::keyboard::{KeyCode, PhysicalKey};

    let mut config = RecompConfig::load(config_path)?;
    config.graphics_backend = choose_backend(config.graphics_backend)?;
    let event_loop = winit::event_loop::EventLoop::new()?;
    let window = Arc::new(
        winit::window::WindowBuilder::new()
            .with_title("Tutorial-Recomp")
            .with_inner_size(winit::dpi::LogicalSize::new(1280.0, 720.0))
            .build(&event_loop)?,
    );
    let size = window.inner_size();
    let source = SurfaceSource::Window(window.clone());
    let mut rt = Runtime::new(
        config,
        config_path.to_path_buf(),
        source,
        (size.width, size.height),
    )?;

    let mut egui_state = egui_winit::State::new(
        rt.egui_ctx.clone(),
        egui::ViewportId::ROOT,
        &event_loop,
        Some(window.scale_factor() as f32),
        None,
    );

    let mut next_frame = Instant::now();
    let failure = std::rc::Rc::new(std::cell::Cell::new(None::<anyhow::Error>));
    let failure_in_loop = failure.clone();
    event_loop.run(move |event, elwt| match event {
        Event::WindowEvent { event, .. } => {
            let response = egui_state.on_window_event(&window, &event);
            match event {
                WindowEvent::CloseRequested => {
                    log::info!("window close requested");
                    elwt.exit();
                }
                WindowEvent::Resized(s) => {
                    if let Err(e) = rt.resize(s.width, s.height) {
                        log::error!("resize failed: {e:#}");
                    }
                }
                WindowEvent::KeyboardInput {
                    event:
                        KeyEvent {
                            physical_key: PhysicalKey::Code(KeyCode::F1 | KeyCode::Escape),
                            state: ElementState::Pressed,
                            repeat: false,
                            ..
                        },
                    ..
                } => rt.overlay.visible = !rt.overlay.visible,
                WindowEvent::RedrawRequested => {
                    let input = egui_state.take_egui_input(&window);
                    match rt.frame(input) {
                        Ok(platform_output) => {
                            egui_state.handle_platform_output(&window, platform_output)
                        }
                        Err(e) => {
                            log::error!("frame failed, closing: {e:#}");
                            failure_in_loop.set(Some(e));
                            elwt.exit();
                        }
                    }
                }
                _ => {}
            }
            if response.repaint {
                window.request_redraw();
            }
        }
        Event::AboutToWait => {
            let fps = rt.config.video.max_framerate;
            if fps == 0 {
                elwt.set_control_flow(ControlFlow::Poll);
                window.request_redraw();
            } else {
                let interval = Duration::from_secs_f64(1.0 / fps as f64);
                let now = Instant::now();
                if now >= next_frame {
                    next_frame = now + interval;
                    window.request_redraw();
                }
                elwt.set_control_flow(ControlFlow::WaitUntil(next_frame));
            }
        }
        Event::LoopExiting => log::info!(
            "exiting after {} frames, guest state {:?}",
            rt.frame_count,
            rt.guest
        ),
        _ => {}
    })?;
    match failure.take() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(target_os = "android")]
mod android {
    use super::*;
    use jni::objects::{JClass, JObject, JString};
    use jni::sys::{jboolean, jint, jlong};
    use jni::JNIEnv;

    struct AndroidState {
        rt: Runtime,
        window: *mut ndk_sys::ANativeWindow,
    }

    fn backend_from_int(v: jint) -> GraphicsBackend {
        match v {
            0 => GraphicsBackend::Dx12,
            1 => GraphicsBackend::Vulkan,
            2 => GraphicsBackend::Auto,
            3 => GraphicsBackend::Dx11,
            _ => GraphicsBackend::OpenGl,
        }
    }

    unsafe fn state_mut(handle: jlong) -> Option<&'static mut AndroidState> {
        (handle as usize as *mut AndroidState).as_mut()
    }

    /// `NativeBridge.nativeInit(surface, width, height, backend, configPath): Long`
    #[no_mangle]
    pub extern "system" fn Java_com_tutorial_recomp_NativeBridge_nativeInit(
        mut env: JNIEnv,
        _class: JClass,
        surface: JObject,
        width: jint,
        height: jint,
        backend: jint,
        config_path: JString,
    ) -> jlong {
        tutorial_core::logging::init();
        let path: String = match env.get_string(&config_path) {
            Ok(s) => s.into(),
            Err(e) => {
                log::error!("android: bad config path: {e}");
                return 0;
            }
        };
        let window = unsafe {
            ndk_sys::ANativeWindow_fromSurface(env.get_raw() as _, surface.as_raw() as _)
        };
        if window.is_null() {
            log::error!("android: ANativeWindow_fromSurface returned null");
            return 0;
        }

        let result = (|| -> Result<Runtime> {
            let mut config = RecompConfig::load(Path::new(&path))?;
            config.graphics_backend = backend_from_int(backend);
            Runtime::new(
                config,
                PathBuf::from(&path),
                SurfaceSource::AndroidNativeWindow(window as usize),
                (width.max(1) as u32, height.max(1) as u32),
            )
        })();

        match result {
            Ok(rt) => Box::into_raw(Box::new(AndroidState { rt, window })) as usize as jlong,
            Err(e) => {
                log::error!("android: init failed: {e:#}");
                unsafe { ndk_sys::ANativeWindow_release(window) };
                0
            }
        }
    }

    /// `NativeBridge.nativeResize(handle, width, height)`
    #[no_mangle]
    pub extern "system" fn Java_com_tutorial_recomp_NativeBridge_nativeResize(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
        width: jint,
        height: jint,
    ) {
        if let Some(state) = unsafe { state_mut(handle) } {
            if let Err(e) = state.rt.resize(width.max(1) as u32, height.max(1) as u32) {
                log::error!("android: resize failed: {e:#}");
            }
        }
    }

    /// `NativeBridge.nativeFrame(handle): Boolean`
    #[no_mangle]
    pub extern "system" fn Java_com_tutorial_recomp_NativeBridge_nativeFrame(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jboolean {
        match unsafe { state_mut(handle) } {
            Some(state) => match state.rt.frame(egui::RawInput::default()) {
                Ok(_) => 1,
                Err(e) => {
                    log::error!("android: frame failed: {e:#}");
                    0
                }
            },
            None => 0,
        }
    }

    /// `NativeBridge.nativeSetOverlay(handle, visible)`
    #[no_mangle]
    pub extern "system" fn Java_com_tutorial_recomp_NativeBridge_nativeSetOverlay(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
        visible: jboolean,
    ) {
        if let Some(state) = unsafe { state_mut(handle) } {
            state.rt.overlay.visible = visible != 0;
        }
    }

    /// `NativeBridge.nativeDestroy(handle)`
    #[no_mangle]
    pub extern "system" fn Java_com_tutorial_recomp_NativeBridge_nativeDestroy(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) {
        if handle == 0 {
            return;
        }
        let state = unsafe { Box::from_raw(handle as usize as *mut AndroidState) };
        let window = state.window;
        drop(state);
        unsafe { ndk_sys::ANativeWindow_release(window) };
    }
}
           
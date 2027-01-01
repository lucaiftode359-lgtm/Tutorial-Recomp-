use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use raw_window_handle::{
    AndroidDisplayHandle, AndroidNdkWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use tutorial_core::config::GraphicsBackend;

/// Where the presentation surface comes from: a desktop window or an Android ANativeWindow.
pub enum SurfaceSource {
    Window(Arc<winit::window::Window>),
    AndroidNativeWindow(usize),
}

pub fn backends_for(backend: GraphicsBackend) -> wgpu::Backends {
    match backend {
        GraphicsBackend::Auto => wgpu::Backends::all(),
        GraphicsBackend::Vulkan => wgpu::Backends::VULKAN,
        GraphicsBackend::Dx12 => wgpu::Backends::DX12,
        // wgpu has no native DX11 backend; DX11-era GPUs run through OpenGL.
        GraphicsBackend::Dx11 | GraphicsBackend::OpenGl => wgpu::Backends::GL,
    }
}

/// The APIs to try, in order. An explicit choice only tries itself, so a wrong pick is reported
/// rather than silently replaced. `Auto` walks Vulkan, then DX12 (Windows), then OpenGL.
fn fallback_chain(requested: GraphicsBackend) -> Vec<GraphicsBackend> {
    match requested {
        GraphicsBackend::Auto => {
            let mut chain = vec![GraphicsBackend::Vulkan];
            if cfg!(windows) {
                chain.push(GraphicsBackend::Dx12);
            }
            chain.push(GraphicsBackend::OpenGl);
            chain
        }
        // DX11 is implemented by the OpenGL path; the backend keeps its name for the UI.
        other => vec![other],
    }
}

fn dbg_err<E: std::fmt::Debug>(e: E) -> anyhow::Error {
    anyhow!("{e:?}")
}

fn create_surface(
    instance: &wgpu::Instance,
    source: &SurfaceSource,
) -> Result<wgpu::Surface<'static>> {
    match source {
        SurfaceSource::Window(window) => instance.create_surface(window.clone()).map_err(dbg_err),
        SurfaceSource::AndroidNativeWindow(raw) => {
            let ptr = NonNull::new(*raw as *mut c_void).context("null ANativeWindow")?;
            let target = wgpu::SurfaceTargetUnsafe::RawHandle {
                raw_display_handle: RawDisplayHandle::Android(AndroidDisplayHandle::new()),
                raw_window_handle: RawWindowHandle::AndroidNdk(AndroidNdkWindowHandle::new(ptr)),
            };
            unsafe { instance.create_surface_unsafe(target) }.map_err(dbg_err)
        }
    }
}

pub struct GpuContext {
    pub backend: GraphicsBackend,
    pub adapter_name: String,
    pub instance: wgpu::Instance,
    pub surface: wgpu::Surface<'static>,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub config: wgpu::SurfaceConfiguration,
    supports_immediate: bool,
}

impl GpuContext {
    /// Creates the device for the chosen API. `Auto` tries Vulkan, DX12 (Windows), then OpenGL ES.
    /// Any other choice is used exactly as picked: if that API is missing, the error says so.
    /// The returned context's `backend` is the API that actually initialised.
    pub fn new(
        backend: GraphicsBackend,
        source: &SurfaceSource,
        size: (u32, u32),
        vsync: bool,
    ) -> Result<Self> {
        let mut failures = Vec::new();
        for candidate in fallback_chain(backend) {
            match Self::try_new(candidate, source, size, vsync) {
                Ok(ctx) => return Ok(ctx),
                Err(e) => failures.push(format!("{candidate:?}: {e:#}")),
            }
        }
        Err(anyhow!(
            "no usable graphics API on this device ({})",
            failures.join("; ")
        ))
    }

    fn try_new(
        backend: GraphicsBackend,
        source: &SurfaceSource,
        size: (u32, u32),
        vsync: bool,
    ) -> Result<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: backends_for(backend),
            flags: wgpu::InstanceFlags::from_build_config(),
            dx12_shader_compiler: wgpu::Dx12Compiler::default(),
            gles_minor_version: wgpu::Gles3MinorVersion::default(),
        });

        let surface = create_surface(&instance, source)?;

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .with_context(|| format!("no adapter available for {backend:?} on this device"))?;

        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("tutorial-runtime"),
                required_features: wgpu::Features::empty(),
                required_limits: adapter.limits(),
            },
            None,
        ))
        .map_err(dbg_err)?;

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .context("surface reports no texture formats")?;
        let supports_immediate = caps.present_modes.contains(&wgpu::PresentMode::Immediate);
        let alpha_mode = caps
            .alpha_modes
            .first()
            .copied()
            .context("surface reports no alpha modes")?;

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.0.max(1),
            height: size.1.max(1),
            present_mode: if vsync || !supports_immediate {
                wgpu::PresentMode::Fifo
            } else {
                wgpu::PresentMode::Immediate
            },
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: vec![],
        };
        surface.configure(&device, &config);

        let info = adapter.get_info();
        Ok(Self {
            backend,
            adapter_name: format!("{} [{:?}]", info.name, info.backend),
            instance,
            surface,
            device,
            queue,
            config,
            supports_immediate,
        })
    }

    pub fn format(&self) -> wgpu::TextureFormat {
        self.config.format
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        self.config.width = width.max(1);
        self.config.height = height.max(1);
        self.surface.configure(&self.device, &self.config);
    }

    pub fn set_vsync(&mut self, on: bool) {
        self.config.present_mode = if on || !self.supports_immediate {
            wgpu::PresentMode::Fifo
        } else {
            wgpu::PresentMode::Immediate
        };
        self.surface.configure(&self.device, &self.config);
    }

    /// Acquires the next frame. Returns `None` when the frame should be skipped and the surface was reconfigured.
    pub fn acquire(&mut self) -> Result<Option<wgpu::SurfaceTexture>> {
        match self.surface.get_current_texture() {
            Ok(texture) => Ok(Some(texture)),
            Err(wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Lost) => {
                self.surface.configure(&self.device, &self.config);
                Ok(None)
            }
            Err(wgpu::SurfaceError::Timeout) => Ok(None),
            Err(e) => Err(dbg_err(e)),
        }
    }
}

pub fn create_color_target(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    size: (u32, u32),
    label: &str,
) -> wgpu::TextureView {
    device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: size.0.max(1),
                height: size.1.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
        .create_view(&Default::default())
}

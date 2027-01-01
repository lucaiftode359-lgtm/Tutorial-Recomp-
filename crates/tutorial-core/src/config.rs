use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const CONFIG_FILE: &str = "recomp_config.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    Pkg,
    RawElf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphicsBackend {
    /// Tries Vulkan, then DX12 (Windows), then OpenGL ES. Each API is tried in turn.
    Auto,
    /// Vulkan 1.1 or newer; the driver must expose it.
    Vulkan,
    /// Direct3D 12 (Windows only).
    Dx12,
    /// Direct3D 11-era GPUs. wgpu has no native DX11 backend, so this runs on OpenGL.
    Dx11,
    /// OpenGL ES 3.0 (`gl` is accepted as an alias).
    #[serde(alias = "gl")]
    OpenGl,
}

impl GraphicsBackend {
    /// Parses the names used on the command line and in `recomp_config.json`.
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "vulkan" => Self::Vulkan,
            "dx12" => Self::Dx12,
            "dx11" => Self::Dx11,
            "gl" | "opengl" | "open_gl" => Self::OpenGl,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildTarget {
    Pc,
    Android,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmoothLighting {
    Off,
    Minimum,
    Maximum,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Clouds {
    Off,
    Fast,
    Fancy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Particles {
    All,
    Decreased,
    Minimal,
}

/// Java-style video and performance options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoSettings {
    /// Chunks, 2..=64.
    pub render_distance: u8,
    /// Chunks, 2..=64.
    pub simulation_distance: u8,
    /// 30..=110.
    pub fov: u8,
    pub dynamic_fov: bool,
    /// 0 = Auto, 1..=4 = fixed scale.
    pub gui_scale: u8,
    /// 0 = Unlimited, otherwise 30..=240.
    pub max_framerate: u16,
    pub vsync: bool,
    /// 0.5..=2.0 multiplier on the render target size.
    pub resolution_scale: f32,
    pub smooth_lighting: SmoothLighting,
    pub clouds: Clouds,
    pub particles: Particles,
    pub entity_shadows: bool,
    /// 0..=4.
    pub mipmap_levels: u8,
    /// 1..=16.
    pub chunk_builder_threads: u8,
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self {
            render_distance: 12,
            simulation_distance: 8,
            fov: 70,
            dynamic_fov: false,
            gui_scale: 0,
            max_framerate: 0,
            vsync: false,
            resolution_scale: 1.0,
            smooth_lighting: SmoothLighting::Minimum,
            clouds: Clouds::Fancy,
            particles: Particles::All,
            entity_shadows: true,
            mipmap_levels: 4,
            chunk_builder_threads: 4,
        }
    }
}

impl VideoSettings {
    pub fn sanitized(mut self) -> Self {
        self.render_distance = self.render_distance.clamp(2, 64);
        self.simulation_distance = self.simulation_distance.clamp(2, 64);
        self.fov = self.fov.clamp(30, 110);
        self.gui_scale = self.gui_scale.min(4);
        self.max_framerate = if self.max_framerate == 0 {
            0
        } else {
            self.max_framerate.clamp(30, 240)
        };
        self.resolution_scale = self.resolution_scale.clamp(0.5, 2.0);
        self.mipmap_levels = self.mipmap_levels.min(4);
        self.chunk_builder_threads = self.chunk_builder_threads.clamp(1, 16);
        self
    }
}

/// Binds a named setting to guest code via an AOB signature and replacement bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AobBinding {
    pub name: String,
    pub pattern: String,
    pub replacement: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecompConfig {
    pub input_path: PathBuf,
    pub input_kind: InputKind,
    pub extracted_elf: Option<PathBuf>,
    pub entry_point: u64,
    pub graphics_backend: GraphicsBackend,
    pub build_target: BuildTarget,
    #[serde(default)]
    pub video: VideoSettings,
    #[serde(default)]
    pub aob_bindings: Vec<AobBinding>,
    #[serde(default)]
    pub mods: Vec<String>,
    #[serde(default)]
    pub resource_packs: Vec<PathBuf>,
    #[serde(default)]
    pub shader_pack: Option<PathBuf>,
}

impl RecompConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let mut config: Self = serde_json::from_str(&text)
            .with_context(|| format!("cannot parse {}", path.display()))?;
        config.video = std::mem::take(&mut config.video).sanitized();
        Ok(config)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_string_pretty(self)?;
        fs::write(path, json).with_context(|| format!("cannot write {}", path.display()))?;
        Ok(())
    }
}

use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use naga::ShaderStage;

use crate::gpu::create_color_target;

/// Fullscreen triangle. Passes receive `uv` at `@location(0)`.
pub const BUILTIN_VERTEX_WGSL: &str = r#"
struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> VsOut {
    let p = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    let xy = p[i];
    var out: VsOut;
    out.pos = vec4<f32>(xy, 0.0, 1.0);
    out.uv = vec2<f32>(xy.x * 0.5 + 0.5, 0.5 - xy.y * 0.5);
    return out;
}
"#;

/// Pass contract: texture at group 0 binding 0, sampler at group 0 binding 1.
pub const PASSTHROUGH_WGSL: &str = r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_samp: sampler;

@fragment
fn fs_main(@location(0) uv: vec2<f32>) -> @location(0) vec4<f32> {
    return textureSample(src_tex, src_samp, uv);
}
"#;

#[derive(Debug, Clone)]
pub struct ShaderPass {
    pub name: String,
    pub wgsl: String,
    pub fragment_entry: String,
}

#[derive(Debug, Clone)]
pub struct ShaderPack {
    pub name: String,
    pub passes: Vec<ShaderPass>,
}

impl ShaderPack {
    pub fn builtin() -> Self {
        Self {
            name: "built-in passthrough".into(),
            passes: vec![ShaderPass {
                name: "passthrough".into(),
                wgsl: PASSTHROUGH_WGSL.into(),
                fragment_entry: "fs_main".into(),
            }],
        }
    }

    /// Loads a `.zip` pack or a folder. Shader files are `.wgsl`, `.glsl` or `.frag`, sorted by name.
    pub fn load(path: &Path) -> Result<Self> {
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("pack")
            .to_string();

        let mut sources = if path.is_dir() {
            read_dir_sources(path)?
        } else {
            let bytes =
                fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
            read_zip_sources(&bytes)?
        };
        sources.sort_by(|a, b| a.0.cmp(&b.0));

        let passes = sources
            .iter()
            .map(|(n, s)| compile_pass(n, s))
            .collect::<Result<Vec<_>>>()?;
        if passes.is_empty() {
            bail!("shader pack '{name}' contains no .wgsl, .glsl or .frag passes");
        }
        Ok(Self { name, passes })
    }

    /// Lists candidate packs (folders and `.zip` files) in `dir`.
    pub fn discover(dir: &Path) -> Vec<PathBuf> {
        discover(dir)
    }
}

pub fn discover(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(read) = fs::read_dir(dir) {
        for entry in read.flatten() {
            let path = entry.path();
            let is_zip = path.extension().and_then(|e| e.to_str()) == Some("zip");
            if path.is_dir() || is_zip {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn is_shader_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".wgsl") || lower.ends_with(".glsl") || lower.ends_with(".frag")
}

fn read_dir_sources(dir: &Path) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if path.is_file() && is_shader_name(name) {
            let src = fs::read_to_string(&path)
                .with_context(|| format!("cannot read {}", path.display()))?;
            out.push((name.to_string(), src));
        }
    }
    Ok(out)
}

fn read_zip_sources(bytes: &[u8]) -> Result<Vec<(String, String)>> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).context("shader pack is not a valid zip")?;
    let mut out = Vec::new();
    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        if file.is_dir() {
            continue;
        }
        let name = file.name().replace('\\', "/");
        if !is_shader_name(&name) {
            continue;
        }
        let mut src = String::new();
        file.read_to_string(&mut src)?;
        out.push((name, src));
    }
    Ok(out)
}

fn compile_pass(name: &str, src: &str) -> Result<ShaderPass> {
    let lower = name.to_ascii_lowercase();
    let module = if lower.ends_with(".wgsl") {
        naga::front::wgsl::parse_str(src)
            .map_err(|e| anyhow!("{}", e.emit_to_string(src)))
            .with_context(|| format!("WGSL pass '{name}'"))?
    } else if lower.ends_with(".glsl") || lower.ends_with(".frag") {
        let mut frontend = naga::front::glsl::Frontend::default();
        frontend
            .parse(
                &naga::front::glsl::Options::from(ShaderStage::Fragment),
                src,
            )
            .map_err(|e| anyhow!("{e:?}"))
            .with_context(|| format!("GLSL pass '{name}'"))?
    } else {
        bail!("unsupported shader file '{name}'");
    };

    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    )
    .validate(&module)
    .map_err(|e| anyhow!("{e:?}"))
    .with_context(|| format!("validation of pass '{name}'"))?;

    validate_bindings(&module, name)?;

    let fragment_entry = module
        .entry_points
        .iter()
        .find(|ep| ep.stage == ShaderStage::Fragment)
        .map(|ep| ep.name.clone())
        .with_context(|| format!("pass '{name}' has no fragment entry point"))?;

    let wgsl = naga::back::wgsl::write_string(&module, &info, naga::back::wgsl::WriterFlags::empty())
        .map_err(|e| anyhow!("{e:?}"))
        .with_context(|| format!("WGSL emit for pass '{name}'"))?;

    Ok(ShaderPass {
        name: name.to_string(),
        wgsl,
        fragment_entry,
    })
}

/// Confirms the pass exposes the texture at binding 0 and the sampler at binding 1 of group 0.
fn validate_bindings(module: &naga::Module, name: &str) -> Result<()> {
    let mut has_texture = false;
    let mut has_sampler = false;
    for (_, var) in module.global_variables.iter() {
        let Some(rb) = &var.binding else {
            continue;
        };
        if rb.group != 0 {
            continue;
        }
        match (rb.binding, &module.types[var.ty].inner) {
            (0, naga::TypeInner::Image { .. }) => has_texture = true,
            (1, naga::TypeInner::Sampler { .. }) => has_sampler = true,
            _ => {}
        }
    }
    if !has_texture || !has_sampler {
        bail!(
            "pass '{name}' must bind the input texture at group 0 binding 0 and the sampler at group 0 binding 1"
        );
    }
    Ok(())
}

/// Runs a shader pack as a chain of fullscreen passes. The first pass reads the scene,
/// each later pass reads the previous output, and the last pass writes the surface.
pub struct PostChain {
    format: wgpu::TextureFormat,
    vertex: wgpu::ShaderModule,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    passes: Vec<(String, wgpu::RenderPipeline)>,
    intermediates: Vec<wgpu::TextureView>,
}

impl PostChain {
    pub fn new(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        pack: &ShaderPack,
        size: (u32, u32),
    ) -> Result<Self> {
        let vertex = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("builtin-fullscreen-vs"),
            source: wgpu::ShaderSource::Wgsl(BUILTIN_VERTEX_WGSL.into()),
        });

        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("post-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("post-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("post-pl"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });

        let mut passes = Vec::with_capacity(pack.passes.len());
        for pass in &pack.passes {
            device.push_error_scope(wgpu::ErrorFilter::Validation);
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(pass.name.as_str()),
                source: wgpu::ShaderSource::Wgsl(pass.wgsl.clone().into()),
            });
            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(pass.name.as_str()),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &vertex,
                    entry_point: "vs_main",
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: pass.fragment_entry.as_str(),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview: None,
            });
            if let Some(err) = pollster::block_on(device.pop_error_scope()) {
                bail!("pass '{}' failed pipeline validation: {err}", pass.name);
            }
            passes.push((pass.name.clone(), pipeline));
        }

        let mut chain = Self {
            format,
            vertex,
            layout,
            sampler,
            passes,
            intermediates: Vec::new(),
        };
        chain.resize(device, size);
        Ok(chain)
    }

    pub fn resize(&mut self, device: &wgpu::Device, size: (u32, u32)) {
        let count = self.passes.len().saturating_sub(1);
        self.intermediates = (0..count)
            .map(|i| create_color_target(device, self.format, size, &format!("post-{i}")))
            .collect();
    }

    pub fn render(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        input: &wgpu::TextureView,
        output: &wgpu::TextureView,
    ) {
        let n = self.passes.len();
        let mut src: &wgpu::TextureView = input;
        for (i, (name, pipeline)) in self.passes.iter().enumerate() {
            let dst: &wgpu::TextureView = if i + 1 == n {
                output
            } else {
                &self.intermediates[i]
            };

            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(name.as_str()),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(src),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });

            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(name.as_str()),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: dst,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..3, 0..1);
            drop(pass);

            src = dst;
        }
    }
}

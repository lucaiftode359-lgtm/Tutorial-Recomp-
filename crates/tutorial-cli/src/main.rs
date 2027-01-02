//! Static lifter: x86-64 ELF in, Rust basic blocks out.
#![forbid(unsafe_code)]

mod analyze;
mod decode;
mod emit;
mod image;
mod ir;

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use tutorial_core::config::{
    BuildTarget, GraphicsBackend, InputKind, RecompConfig, VideoSettings, CONFIG_FILE,
};

const USAGE: &str = "usage: tutorial-cli [INPUT.elf] [--backend dx12|vulkan|opengl] \
[--target pc|android] [--out DIR] [--every-instruction]";

#[derive(Default)]
struct Args {
    input: Option<PathBuf>,
    backend: Option<GraphicsBackend>,
    target: Option<BuildTarget>,
    out: Option<PathBuf>,
    every_instruction: bool,
}

fn parse_args(mut argv: impl Iterator<Item = OsString>) -> Result<Option<Args>> {
    let mut args = Args::default();
    while let Some(arg) = argv.next() {
        let mut value = || argv.next().context(USAGE);
        match arg.to_str() {
            Some("-h" | "--help") => return Ok(None),
            Some("--backend") => {
                args.backend = Some(
                    value()?
                        .to_str()
                        .and_then(GraphicsBackend::parse)
                        .context(USAGE)?,
                )
            }
            Some("--target") => {
                args.target = Some(match value()?.to_str() {
                    Some("pc") => BuildTarget::Pc,
                    Some("android") => BuildTarget::Android,
                    _ => bail!(USAGE),
                })
            }
            Some("--out") => args.out = Some(value()?.into()),
            Some("--every-instruction") => args.every_instruction = true,
            Some(flag) if flag.starts_with('-') => bail!(USAGE),
            _ if args.input.is_none() => args.input = Some(arg.into()),
            _ => bail!(USAGE),
        }
    }
    Ok(Some(args))
}

fn prompt_line(label: &str) -> Result<String> {
    print!("{label}");
    io::stdout().flush()?;
    let mut line = String::new();
    if io::stdin().read_line(&mut line)? == 0 {
        bail!("stdin closed before input was provided");
    }
    Ok(line.trim().trim_matches('"').to_string())
}

fn prompt_choice<T: Copy>(title: &str, options: &[(&str, T)]) -> Result<T> {
    println!("\n{title}");
    for (i, (label, _)) in options.iter().enumerate() {
        println!("  [{}] {label}", i + 1);
    }
    loop {
        let input = prompt_line(&format!("Select 1-{}: ", options.len()))?;
        let choice = input
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| options.get(i));
        match choice {
            Some((_, value)) => return Ok(*value),
            None => println!("Invalid choice, try again."),
        }
    }
}

/// Removes output from an earlier run, then writes the new files.
fn write_generated(dir: &Path, files: &[(String, String)]) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let stale = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("blocks_") && n.ends_with(".rs"));
        if stale {
            fs::remove_file(&path)?;
        }
    }
    for (name, contents) in files {
        let path = dir.join(name);
        fs::write(&path, contents).with_context(|| format!("cannot write {}", path.display()))?;
    }
    Ok(())
}

/// Updates lifter-owned fields and keeps the user's video, mod and pack settings.
fn save_config(
    input: PathBuf,
    entry: u64,
    backend: GraphicsBackend,
    target: BuildTarget,
) -> Result<()> {
    let path = Path::new(CONFIG_FILE);
    let config = if path.exists() {
        let mut config = RecompConfig::load(path)?;
        config.input_path = input;
        config.input_kind = InputKind::RawElf;
        config.extracted_elf = None;
        config.entry_point = entry;
        config.graphics_backend = backend;
        config.build_target = target;
        config
    } else {
        RecompConfig {
            input_path: input,
            input_kind: InputKind::RawElf,
            extracted_elf: None,
            entry_point: entry,
            graphics_backend: backend,
            build_target: target,
            video: VideoSettings::default(),
            aob_bindings: Vec::new(),
            mods: Vec::new(),
            resource_packs: Vec::new(),
            shader_pack: None,
        }
    };
    config.save(path)
}

/// The generated module inside the workspace: relative to the current directory when run from
/// the repository root (as `start.bat` does), otherwise relative to this crate's source tree.
fn default_out_dir() -> PathBuf {
    let relative = PathBuf::from("crates/tutorial-recomp/src/generated");
    if relative.is_dir() {
        relative
    } else {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../tutorial-recomp/src/generated")
    }
}

fn write_blob_bundle(out_dir: &Path, output: &emit::Output, meta: &image::Meta) -> Result<()> {
    let bundle_dir = out_dir.join("bundle");
    fs::create_dir_all(&bundle_dir)?;
    let mut index = Vec::with_capacity(output.stats.blocks * 24);
    for block in &output.blocks {
        index.extend_from_slice(&block.start.to_le_bytes());
        index.extend_from_slice(&block.end.to_le_bytes());
        index.extend_from_slice(&block.offset.to_le_bytes());
    }
    fs::write(bundle_dir.join("blocks.idx"), &index)?;
    fs::write(bundle_dir.join("blocks.bin"), &output.bytecode)?;
    fs::write(bundle_dir.join("tls.bin"), &meta.tls_image)?;
    Ok(())
}

fn main() -> Result<()> {
    let Some(args) = parse_args(std::env::args_os().skip(1))? else {
        println!("{USAGE}");
        return Ok(());
    };
    let input = match args.input {
        Some(path) => path,
        None => PathBuf::from(prompt_line("Path to x86-64 ELF binary: ")?),
    };
    let input = fs::canonicalize(&input)
        .with_context(|| format!("cannot open {}", input.display()))?;
    let bytes = fs::read(&input).with_context(|| format!("cannot read {}", input.display()))?;
    let image = image::load(&bytes)?;

    let backend = match args.backend {
        Some(b) => b,
        None => prompt_choice(
            "Graphics backend:",
            &[
                ("Auto (Vulkan, then DX12, then OpenGL)", GraphicsBackend::Auto),
                ("Vulkan 1.1+", GraphicsBackend::Vulkan),
                ("DirectX 12 (Windows)", GraphicsBackend::Dx12),
                ("DirectX 11 era (runs on OpenGL)", GraphicsBackend::Dx11),
                ("OpenGL ES 3.0", GraphicsBackend::OpenGl),
            ],
        )?,
    };
    let target = match args.target {
        Some(t) => t,
        None => prompt_choice(
            "Build target:",
            &[
                ("PC (native desktop)", BuildTarget::Pc),
                ("Android (arm64-v8a)", BuildTarget::Android),
            ],
        )?,
    };

    let mut program = analyze::discover(
        &analyze::Input {
            code: &image.code,
            data: &image.data,
            seeds: &image.seeds,
        },
        |ip| image.bytes_at(ip).and_then(|bytes| decode::decode(bytes, ip)),
    );
    if args.every_instruction {
        let all: Vec<u64> = program.insns.keys().copied().collect();
        program.leaders.extend(all);
    }

    let output = emit::generate(&program, &image.meta);
    let out_dir = args.out.unwrap_or_else(default_out_dir);
    write_generated(&out_dir, &output.files)?;
    write_blob_bundle(&out_dir, &output, &image.meta)?;
    let entry = image.meta.load_bias.wrapping_add(image.meta.entry);
    save_config(input, entry, backend, target)?;

    for warning in &image.warnings {
        eprintln!("warning: {warning}");
    }
    let stats = &output.stats;
    println!(
        "Lifted {} instructions in {} blocks into {}",
        stats.instructions,
        stats.blocks,
        out_dir.display()
    );
    println!(
        "Entry 0x{entry:X}, load bias 0x{:X}, {} imports, {} relative relocations",
        image.meta.load_bias,
        image.meta.imports.len(),
        image.meta.relative_relocs.len()
    );
    if !stats.unsupported.is_empty() {
        println!("Unsupported instructions (these fault only if executed):");
        for (mnemonic, count) in &stats.unsupported {
            println!("  {mnemonic:<12} {count}");
        }
    }
    println!("Saved {CONFIG_FILE}. Run it with: cargo run --release -p tutorial-runtime --features lifted");
    Ok(())
}
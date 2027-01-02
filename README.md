Educational Rust multi-crate workspace for static recompilation and a PC runtime prototype targeting Minecraft: PlayStation 4 Edition (intro/tutorial), built via GitHub Actions for Windows x86_64 (tutorial-cli, tutorial-core, tutorial-recomp, tutorial-runtime).

EDUCATIONAL PURPOSES ONLY!

## Build

- Stub build (default, no lifted code): `cargo run --release -p tutorial-runtime`
- Lift a binary: `cargo run --release -p tutorial-cli -- path/to/input.elf`
- Run the lifted code: `cargo run --release -p tutorial-runtime --features lifted`

Set `TUTORIAL_LOG` to `debug`, `info`, `warn` or `error` to change the log level.
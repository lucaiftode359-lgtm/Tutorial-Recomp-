use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let config_path = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("recomp_config.json"));

    eprintln!("[runtime] config: {}", config_path.display());
    match tutorial_runtime::run_desktop(&config_path) {
        Ok(()) => {
            eprintln!("[runtime] exited cleanly");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("[runtime] error: {err:#}");
            ExitCode::FAILURE
        }
    }
}
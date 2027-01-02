use std::path::PathBuf;
use anyhow::Result;

fn main() -> Result<()> {
    tutorial_core::logging::init();
    let config_path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("recomp_config.json"));

    tutorial_runtime::run_desktop(&config_path)
}
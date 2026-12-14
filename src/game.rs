use anyhow::{Context, Result, ensure};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

pub fn discover() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        for parent in exe.ancestors().skip(1).take(8) {
            candidates.push(parent.join("AZUPRO_JP"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        for parent in cwd.ancestors().take(8) {
            candidates.push(parent.join("AZUPRO_JP"));
        }
    }
    candidates
        .into_iter()
        .find(|path| path.join("manifest.json").is_file())
}

pub fn launch(root: &Path) -> Result<()> {
    let exe = crate::manifest::checked_path(root, "AzurPromiliaJP.exe")?;
    ensure!(exe.is_file(), "AzurPromiliaJP.exe was not found");
    Command::new(exe)
        .arg("-start=azurpromilia_launcher")
        .current_dir(root)
        .spawn()
        .context("could not start the game")?;
    Ok(())
}

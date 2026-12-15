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
    candidates.into_iter().find(|path| {
        path.join("manifest.json").is_file() || path.join(".better-azupro/manifest.json").is_file()
    })
}

pub fn ensure_stopped(root: &Path) -> Result<()> {
    if !root.join("AzurPromiliaJP.exe").exists() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let output = Command::new("tasklist.exe")
            .args([
                "/FI",
                "IMAGENAME eq AzurPromiliaJP.exe",
                "/FO",
                "CSV",
                "/NH",
            ])
            .creation_flags(0x08000000)
            .output()
            .context("could not check running games")?;
        ensure!(output.status.success(), "could not check running games");
        ensure!(
            !String::from_utf8_lossy(&output.stdout)
                .to_ascii_lowercase()
                .contains("\"azurpromiliajp.exe\""),
            "close the game before updating"
        );
    }
    Ok(())
}

pub fn launch(root: &Path) -> Result<()> {
    let _lock = crate::install::lock(root)?;
    ensure!(
        !crate::install::pending(root),
        "resume the unfinished update before playing"
    );
    let exe = crate::manifest::checked_path(root, "AzurPromiliaJP.exe")?;
    ensure!(exe.is_file(), "AzurPromiliaJP.exe was not found");
    Command::new(exe)
        .arg("-start=azurpromilia_launcher")
        .current_dir(root)
        .spawn()
        .context("could not start the game")?;
    Ok(())
}

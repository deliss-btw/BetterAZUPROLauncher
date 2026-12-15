use crate::{api::Release, manifest::checked_path, storage};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Default, Deserialize, Serialize)]
pub struct Settings {
    pub game_dir: Option<PathBuf>,
}

pub fn directory() -> Result<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA").context("could not find the settings folder")?;
    Ok(PathBuf::from(local).join("BetterAZUPROLauncher"))
}

impl Settings {
    fn path() -> Result<PathBuf> {
        Ok(directory()?.join("settings.json"))
    }

    pub fn load() -> Result<Self> {
        Ok(storage::read_json(&Self::path()?)?.unwrap_or_default())
    }

    pub fn remember(root: &Path) -> Result<()> {
        let path = Self::path()?;
        let settings = Self {
            game_dir: Some(root.to_owned()),
        };
        std::fs::create_dir_all(path.parent().unwrap())?;
        storage::write_json(&path, &settings).context("could not save the game folder")
    }
}

#[derive(Deserialize, Serialize)]
pub struct PendingUpdate {
    pub release: Arc<Release>,
    pub damaged: HashSet<String>,
}

pub fn path(root: &Path, name: &str) -> Result<PathBuf> {
    checked_path(root, &format!(".better-azupro/{name}"))
}

pub fn pending(root: &Path) -> Result<Option<PendingUpdate>> {
    let pending: Option<PendingUpdate> = storage::read_json(&path(root, "pending.json")?)?;
    if let Some(pending) = &pending {
        pending.release.manifest.validate()?;
        for url in std::iter::once(&pending.release.base).chain(pending.release.backup.iter()) {
            #[cfg(test)]
            if url.scheme() == "http" && url.host_str() == Some("127.0.0.1") {
                continue;
            }
            crate::api::official_url(url)?;
        }
    }
    Ok(pending)
}

pub fn save_pending(root: &Path, release: Arc<Release>, damaged: HashSet<String>) -> Result<()> {
    storage::write_json(
        &path(root, "pending.json")?,
        &PendingUpdate { release, damaged },
    )
}

pub fn clear_pending(root: &Path) -> Result<()> {
    storage::remove_file(&path(root, "pending.json")?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_the_selected_folder_and_pending_release() {
        let root = crate::test_support::Directory::new();
        let settings = root.join("settings.json");
        storage::write_json(
            &settings,
            &Settings {
                game_dir: Some(root.to_path_buf()),
            },
        )
        .unwrap();
        let loaded: Settings = storage::read_json(&settings).unwrap().unwrap();
        assert_eq!(loaded.game_dir.as_deref(), Some(&*root));
        std::fs::create_dir(root.join(".better-azupro")).unwrap();
        let release =
            crate::test_support::release("1", vec![crate::test_support::entry("data.bin", b"abc")]);
        save_pending(&root, Arc::new(release), HashSet::from(["data.bin".into()])).unwrap();
        let pending = pending(&root).unwrap().unwrap();
        assert_eq!(pending.release.manifest.version, "1");
        assert!(pending.damaged.contains("data.bin"));
    }
}

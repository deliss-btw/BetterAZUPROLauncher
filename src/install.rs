use crate::{
    download::part_path,
    manifest::{Entry, Manifest, checked_path},
    state, storage,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
};

#[derive(Deserialize, Serialize)]
struct Change {
    entry: Entry,
    remove: bool,
    had_original: bool,
}

#[derive(Deserialize, Serialize)]
struct Journal {
    previous: Option<Manifest>,
    changes: Vec<Change>,
    committed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    Clean,
    RolledBack,
    Committed,
}

pub fn lock(root: &Path) -> Result<File> {
    fs::create_dir_all(checked_path(root, ".better-azupro")?)?;
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    options
        .open(state::path(root, "update.lock")?)
        .context("could not lock the game folder")
}

pub fn pending(root: &Path) -> bool {
    root.join(".better-azupro/journal.json").exists()
}

fn backup(root: &Path, entry: &Entry) -> Result<PathBuf> {
    state::path(
        root,
        &format!("backup/{}", entry.path.trim_start_matches('/')),
    )
}

pub fn recover(root: &Path) -> Result<Recovery> {
    let path = state::path(root, "journal.json")?;
    if !path.exists() {
        return Ok(Recovery::Clean);
    }
    ensure!(
        fs::metadata(&path)?.len() <= 32 * 1024 * 1024,
        "invalid update journal"
    );
    let journal: Journal = serde_json::from_reader(File::open(&path)?)?;
    crate::diagnostics::record(
        "recovery",
        if journal.committed {
            "cleaning up a committed update"
        } else {
            "rolling back an interrupted update"
        },
    );
    if !journal.committed {
        for change in journal.changes.iter().rev() {
            let target = checked_path(root, &change.entry.path)?;
            let staged = part_path(root, &change.entry)?;
            let old = backup(root, &change.entry)?;
            if old.exists() {
                if target.is_file() {
                    ensure!(
                        !change.remove && !staged.exists(),
                        "cannot recover an externally changed file"
                    );
                    fs::create_dir_all(staged.parent().unwrap())?;
                    fs::rename(&target, &staged)?;
                    prune_empty(target.parent().unwrap(), root);
                }
                if target.is_dir() {
                    fs::remove_dir(&target)?;
                }
                fs::create_dir_all(target.parent().unwrap())?;
                fs::rename(old, target)?;
            } else if change.had_original {
                ensure!(
                    target.is_file(),
                    "original file is missing during recovery: {}",
                    change.entry.path
                );
            } else if !change.remove && !staged.exists() && target.is_file() {
                fs::create_dir_all(staged.parent().unwrap())?;
                fs::rename(&target, staged)?;
                prune_empty(target.parent().unwrap(), root);
            }
        }
        let manifest_path = state::path(root, "manifest.json")?;
        if let Some(previous) = &journal.previous {
            storage::write_json(&manifest_path, previous)?;
        } else if manifest_path.exists() {
            fs::remove_file(manifest_path)?;
        }
    }
    for change in &journal.changes {
        let old = backup(root, &change.entry)?;
        if old.exists() {
            fs::remove_file(&old)?;
            prune_empty(old.parent().unwrap(), &root.join(".better-azupro"));
        }
    }
    if journal.committed {
        state::clear_pending(root)?;
    }
    fs::remove_file(path)?;
    crate::diagnostics::record("recovery", "finished");
    Ok(if journal.committed {
        Recovery::Committed
    } else {
        Recovery::RolledBack
    })
}

fn prune_empty(mut directory: &Path, root: &Path) {
    while directory != root && directory.starts_with(root) {
        if fs::remove_dir(directory).is_err() {
            break;
        }
        let Some(parent) = directory.parent() else {
            break;
        };
        directory = parent;
    }
}

pub fn apply(
    root: &Path,
    manifest: &Manifest,
    downloads: &[Entry],
    removals: &[Entry],
) -> Result<()> {
    apply_with(root, manifest, downloads, removals, |_| Ok(()))
}

pub(crate) fn apply_with(
    root: &Path,
    manifest: &Manifest,
    downloads: &[Entry],
    removals: &[Entry],
    mut checkpoint: impl FnMut(usize) -> Result<()>,
) -> Result<()> {
    manifest.validate()?;
    ensure!(!pending(root), "an unfinished update needs recovery");
    let previous_path = state::path(root, "manifest.json")?;
    let previous = if previous_path.exists() {
        Some(serde_json::from_reader(File::open(&previous_path)?)?)
    } else {
        None
    };
    let mut changes = Vec::with_capacity(downloads.len() + removals.len());
    for (entries, remove) in [(removals, true), (downloads, false)] {
        for entry in entries {
            let target = checked_path(root, &entry.path)?;
            if target.is_dir() {
                ensure!(!remove, "managed file became a directory: {}", entry.path);
            }
            ensure!(!backup(root, entry)?.exists(), "stale update backup");
            changes.push(Change {
                entry: entry.clone(),
                remove,
                had_original: target.is_file(),
            });
        }
    }
    let mut journal = Journal {
        previous,
        changes,
        committed: false,
    };
    let journal_path = state::path(root, "journal.json")?;
    storage::write_json(&journal_path, &journal)?;
    crate::diagnostics::record(
        "install",
        &format!(
            "committing version {}, {} changes",
            manifest.version,
            journal.changes.len()
        ),
    );
    let result = (|| -> Result<()> {
        for (index, change) in journal.changes.iter().enumerate() {
            let target = checked_path(root, &change.entry.path)?;
            if change.had_original {
                let old = backup(root, &change.entry)?;
                fs::create_dir_all(old.parent().unwrap())?;
                fs::rename(&target, old)?;
                prune_empty(target.parent().unwrap(), root);
            }
            if !change.remove {
                if target.is_dir() {
                    fs::remove_dir(&target)?;
                }
                fs::create_dir_all(target.parent().unwrap())?;
                checked_path(root, &change.entry.path)?;
                fs::rename(part_path(root, &change.entry)?, target)?;
            }
            checkpoint(index)?;
        }
        storage::write_json(&previous_path, manifest)?;
        journal.committed = true;
        storage::write_json(&journal_path, &journal)?;
        Ok(())
    })();
    match result {
        Ok(()) => recover(root).map(|_| ()),
        Err(error) => {
            crate::diagnostics::error("install", &error);
            recover(root).context(format!("update failed ({error:#}); rollback also failed"))?;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_restores_original_and_keeps_download() {
        let root = crate::test_support::Directory::new();
        let _lock = lock(&root).unwrap();
        let entry = Entry {
            path: "game.bin".into(),
            size: "3".into(),
            hash: "0".into(),
        };
        let old = backup(&root, &entry).unwrap();
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, b"old").unwrap();
        fs::write(root.join("game.bin"), b"new").unwrap();
        let journal = Journal {
            previous: None,
            changes: vec![Change {
                entry: entry.clone(),
                remove: false,
                had_original: true,
            }],
            committed: false,
        };
        storage::write_json(&state::path(&root, "journal.json").unwrap(), &journal).unwrap();
        recover(&root).unwrap();
        assert_eq!(fs::read(root.join("game.bin")).unwrap(), b"old");
        assert_eq!(fs::read(part_path(&root, &entry).unwrap()).unwrap(), b"new");
        assert!(!pending(&root));
    }

    #[test]
    fn commits_files_before_version() {
        let root = crate::test_support::Directory::new();
        let _lock = lock(&root).unwrap();
        let entry = Entry {
            path: "game.bin".into(),
            size: "3".into(),
            hash: "0".into(),
        };
        let stage = part_path(&root, &entry).unwrap();
        fs::create_dir_all(stage.parent().unwrap()).unwrap();
        fs::write(stage, b"new").unwrap();
        fs::write(root.join("game.bin"), b"old").unwrap();
        let manifest = Manifest {
            name: "AZUPRO_JP".into(),
            version: "2".into(),
            files: vec![entry.clone()],
        };
        apply(&root, &manifest, &[entry], &[]).unwrap();
        assert_eq!(Manifest::load(&root).unwrap().version, "2");
        assert_eq!(fs::read(root.join("game.bin")).unwrap(), b"new");
        assert!(!pending(&root));
    }
    #[test]
    fn rolls_back_if_a_staged_file_is_missing() {
        let root = crate::test_support::Directory::new();
        let _lock = lock(&root).unwrap();
        let entry = |path: &str| Entry {
            path: path.into(),
            size: "3".into(),
            hash: "0".into(),
        };
        let first = entry("first.bin");
        let second = entry("second.bin");
        let stage = part_path(&root, &first).unwrap();
        fs::create_dir_all(stage.parent().unwrap()).unwrap();
        fs::write(stage, b"new").unwrap();
        fs::write(root.join("first.bin"), b"old").unwrap();
        fs::write(root.join("second.bin"), b"old").unwrap();
        let manifest = Manifest {
            name: "AZUPRO_JP".into(),
            version: "2".into(),
            files: vec![first.clone(), second.clone()],
        };
        assert!(apply(&root, &manifest, &[first, second], &[]).is_err());
        assert_eq!(fs::read(root.join("first.bin")).unwrap(), b"old");
        assert_eq!(fs::read(root.join("second.bin")).unwrap(), b"old");
        assert!(!root.join(".better-azupro/manifest.json").exists());
        assert!(!pending(&root));
    }

    #[test]
    fn recovers_a_new_file_before_metadata_was_committed() {
        let root = crate::test_support::Directory::new();
        let _lock = lock(&root).unwrap();
        let entry = Entry {
            path: "new.bin".into(),
            size: "3".into(),
            hash: "0".into(),
        };
        fs::write(root.join("new.bin"), b"new").unwrap();
        let journal = Journal {
            previous: None,
            changes: vec![Change {
                entry: entry.clone(),
                remove: false,
                had_original: false,
            }],
            committed: false,
        };
        storage::write_json(&state::path(&root, "journal.json").unwrap(), &journal).unwrap();
        recover(&root).unwrap();
        assert!(!root.join("new.bin").exists());
        assert_eq!(fs::read(part_path(&root, &entry).unwrap()).unwrap(), b"new");
    }

    #[test]
    #[cfg(windows)]
    fn only_one_updater_can_hold_the_folder() {
        let root = crate::test_support::Directory::new();
        let guard = lock(&root).unwrap();
        assert!(lock(&root).is_err());
        drop(guard);
        assert!(lock(&root).is_ok());
    }
    #[test]
    fn removes_obsolete_managed_files_and_preserves_unmanaged_files() {
        let root = crate::test_support::Directory::new();
        let _lock = lock(&root).unwrap();
        let obsolete = Entry {
            path: "obsolete.bin".into(),
            size: "3".into(),
            hash: "0".into(),
        };
        fs::write(root.join("obsolete.bin"), b"old").unwrap();
        fs::write(root.join("notes.txt"), b"keep").unwrap();
        let manifest = Manifest {
            name: "AZUPRO_JP".into(),
            version: "2".into(),
            files: vec![Entry {
                path: "kept.bin".into(),
                size: "3".into(),
                hash: "0".into(),
            }],
        };
        fs::write(root.join("kept.bin"), b"new").unwrap();
        apply(&root, &manifest, &[], &[obsolete]).unwrap();
        assert!(!root.join("obsolete.bin").exists());
        assert_eq!(fs::read(root.join("notes.txt")).unwrap(), b"keep");
        assert!(!pending(&root));
    }

    #[test]
    fn a_committed_journal_only_needs_cleanup() {
        let root = crate::test_support::Directory::new();
        let _lock = lock(&root).unwrap();
        let entry = Entry {
            path: "game.bin".into(),
            size: "3".into(),
            hash: "0".into(),
        };
        let old = backup(&root, &entry).unwrap();
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, b"old").unwrap();
        fs::write(root.join("game.bin"), b"new").unwrap();
        let manifest = Manifest {
            name: "AZUPRO_JP".into(),
            version: "2".into(),
            files: vec![entry.clone()],
        };
        storage::write_json(&state::path(&root, "manifest.json").unwrap(), &manifest).unwrap();
        state::save_pending(
            &root,
            std::sync::Arc::new(crate::test_support::release("2", vec![entry.clone()])),
            std::collections::HashSet::new(),
        )
        .unwrap();
        let journal = Journal {
            previous: None,
            changes: vec![Change {
                entry,
                remove: false,
                had_original: true,
            }],
            committed: true,
        };
        storage::write_json(&state::path(&root, "journal.json").unwrap(), &journal).unwrap();
        recover(&root).unwrap();
        assert_eq!(fs::read(root.join("game.bin")).unwrap(), b"new");
        assert_eq!(Manifest::load(&root).unwrap().version, "2");
        assert!(!old.exists());
        assert!(!pending(&root));
        assert!(state::pending(&root).unwrap().is_none());
    }
}

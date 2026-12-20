use crate::{
    api::{self, Release},
    disk::{self, Space},
    download::{self, Transfer},
    game, install,
    manifest::{Entry, Manifest, checked_path},
    state,
    verify::Progress,
};
use anyhow::{Context, Result};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::task::JoinSet;

pub struct Plan {
    pub downloads: Vec<Entry>,
    pub removals: Vec<Entry>,
    pub bytes: u64,
    pub space: Space,
}

pub enum Event {
    Status(String),
    Installing,
    Progress(Progress),
}

fn key(path: &str) -> String {
    path.trim_start_matches('/').to_lowercase()
}

pub fn installed(root: &Path) -> Result<Option<Manifest>> {
    if root.join(".better-azupro/manifest.json").exists() || root.join("manifest.json").exists() {
        Ok(Some(Manifest::load(root)?))
    } else {
        Ok(None)
    }
}

impl Plan {
    pub fn build(
        root: &Path,
        current: Option<&Manifest>,
        latest: &Manifest,
        damaged: &HashSet<String>,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        let old: HashMap<_, _> = current
            .into_iter()
            .flat_map(|m| &m.files)
            .map(|entry| (key(&entry.path), entry))
            .collect();
        let new: HashSet<_> = latest.files.iter().map(|entry| key(&entry.path)).collect();
        let damaged: HashSet<_> = damaged.iter().map(|path| key(path)).collect();
        let mut downloads = Vec::new();
        let mut bytes = 0u64;
        for entry in &latest.files {
            anyhow::ensure!(!cancel.load(Ordering::Relaxed), "update check stopped");
            let path = checked_path(root, &entry.path)?;
            let same = old
                .get(&key(&entry.path))
                .is_some_and(|old| old.hash == entry.hash && old.size == entry.size);
            let valid_size = match std::fs::metadata(path) {
                Ok(meta) => meta.is_file() && meta.len() == entry.size()?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(error.into()),
            };
            if !same || !valid_size || damaged.contains(&key(&entry.path)) {
                bytes = bytes
                    .checked_add(entry.size()?)
                    .context("download size overflow")?;
                downloads.push(entry.clone());
            }
        }
        let removals = old
            .into_iter()
            .filter(|(path, _)| !new.contains(path))
            .map(|(_, entry)| entry.clone())
            .collect();
        let space = Space::for_plan(root, &downloads, latest, cancel)?;
        Ok(Self {
            space,
            downloads,
            removals,
            bytes,
        })
    }
}

pub fn restore(root: &Path) -> Result<(Option<Manifest>, Option<state::PendingUpdate>)> {
    if install::pending(root) {
        let _lock = install::lock(root)?;
        game::ensure_stopped(root)?;
        install::recover(root)?;
    }
    Ok((installed(root)?, state::pending(root)?))
}

pub fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?)
}

pub async fn prepare(
    root: &Path,
    cancel: &AtomicBool,
    damaged: &HashSet<String>,
) -> Result<(Release, Plan)> {
    let _lock = install::lock(root)?;
    let recovered = if install::pending(root) {
        game::ensure_stopped(root)?;
        install::recover(root)?
    } else {
        install::Recovery::Clean
    };
    let empty = HashSet::new();
    let damaged = if recovered == install::Recovery::Committed {
        &empty
    } else {
        damaged
    };
    let client = api::client()?;
    let release = download::interrupt(cancel, api::latest(&client)).await??;
    let current = installed(root)?;
    let plan = Plan::build(root, current.as_ref(), &release.manifest, damaged, cancel)?;
    if plan.downloads.is_empty()
        && plan.removals.is_empty()
        && current
            .as_ref()
            .is_some_and(|m| m.version == release.manifest.version)
    {
        state::clear_pending(root)?;
    }
    Ok((release, plan))
}

pub async fn run(
    root: &Path,
    release: Arc<Release>,
    damaged: &HashSet<String>,
    cancel: Arc<AtomicBool>,
    send: impl FnMut(Event),
) -> Result<Option<Manifest>> {
    execute(root, release, damaged, cancel, send, api::client()?).await
}

pub(crate) async fn execute(
    root: &Path,
    release: Arc<Release>,
    damaged: &HashSet<String>,
    cancel: Arc<AtomicBool>,
    send: impl FnMut(Event),
    client: reqwest::Client,
) -> Result<Option<Manifest>> {
    execute_with(root, release, damaged, cancel, send, client, install::apply).await
}

pub(crate) async fn execute_with(
    root: &Path,
    release: Arc<Release>,
    damaged: &HashSet<String>,
    cancel: Arc<AtomicBool>,
    mut send: impl FnMut(Event),
    client: reqwest::Client,
    apply: impl FnOnce(&Path, &Manifest, &[Entry], &[Entry]) -> Result<()>,
) -> Result<Option<Manifest>> {
    let _lock = install::lock(root)?;
    game::ensure_stopped(root)?;
    let recovered = install::recover(root)?;
    let empty = HashSet::new();
    let damaged = if recovered == install::Recovery::Committed {
        &empty
    } else {
        damaged
    };
    let current = installed(root)?;
    let plan = Plan::build(root, current.as_ref(), &release.manifest, damaged, &cancel)?;
    plan.space.ensure()?;
    state::save_pending(root, release.clone(), damaged.clone())?;
    let count = plan.downloads.len();
    drop(current);
    let mut queue = plan.downloads.iter();
    let transfer = Arc::new(Transfer::default());
    let mut tasks = JoinSet::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(120));
    let mut checked_space = Instant::now();
    send(Event::Status("downloading game files".into()));
    loop {
        while !cancel.load(Ordering::Relaxed) && tasks.len() < 4 {
            let Some(entry) = queue.next().cloned() else {
                break;
            };
            let client = client.clone();
            let urls = release.file_urls(&entry)?;
            let root = root.to_owned();
            let cancel = cancel.clone();
            let transfer = transfer.clone();
            tasks.spawn(async move {
                download::file(&client, &urls, &root, &entry, &cancel, &transfer)
                    .await
                    .with_context(|| format!("could not download {}", entry.path))
            });
        }
        if tasks.is_empty() {
            break;
        }
        tokio::select! {
            result = tasks.join_next() => {
                if let Some(result) = result {
                    let result = result.context("download worker failed").and_then(|result| result);
                    if let Err(error) = result {
                        let stopped = cancel.swap(true, Ordering::Relaxed);
                        while tasks.join_next().await.is_some() {}
                        if stopped { return Ok(None); }
                        return Err(error);
                    }
                }
            }
            _ = ticker.tick() => {
                if checked_space.elapsed() >= Duration::from_secs(1) {
                    let free = disk::available(root).and_then(|available| Space { available, required: plan.space.reserve, ..Space::default() }.ensure());
                    if let Err(error) = free {
                        cancel.store(true, Ordering::Relaxed);
                        while tasks.join_next().await.is_some() {}
                        return Err(error);
                    }
                    checked_space = Instant::now();
                }
                send(Event::Progress(snapshot(&transfer, plan.bytes, count)));
            },
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    send(Event::Progress(snapshot(&transfer, plan.bytes, count)));
    send(Event::Installing);
    game::ensure_stopped(root)?;
    apply(root, &release.manifest, &plan.downloads, &plan.removals)?;
    Ok(Some(release.manifest.clone()))
}

fn snapshot(transfer: &Transfer, total: u64, files: usize) -> Progress {
    Progress {
        network: transfer.network.load(Ordering::Relaxed),
        bytes: transfer.bytes.load(Ordering::Relaxed),
        total,
        checked: transfer.completed.load(Ordering::Relaxed),
        files,
        damaged: 0,
        current: transfer.current.lock().unwrap().clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_changed_missing_and_damaged_files() {
        let root = crate::test_support::Directory::new();
        let entry = |path: &str, hash: &str| Entry {
            path: path.into(),
            hash: hash.into(),
            size: "3".into(),
        };
        let current = Manifest {
            name: "AZUPRO_JP".into(),
            version: "1".into(),
            files: vec![
                entry("same", "1"),
                entry("changed", "1"),
                entry("missing", "1"),
                entry("bad", "1"),
                entry("obsolete", "1"),
            ],
        };
        for name in ["same", "changed", "bad", "unmanaged"] {
            std::fs::write(root.join(name), b"old").unwrap();
        }
        let latest = Manifest {
            name: "AZUPRO_JP".into(),
            version: "2".into(),
            files: vec![
                entry("same", "1"),
                entry("changed", "2"),
                entry("missing", "1"),
                entry("bad", "1"),
            ],
        };
        let plan = Plan::build(
            &root,
            Some(&current),
            &latest,
            &HashSet::from(["bad".into()]),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            plan.downloads
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            ["changed", "missing", "bad"]
        );
        assert_eq!(plan.removals.len(), 1);
        assert_eq!(plan.bytes, 9);
        assert!(root.join("unmanaged").exists());
    }
}

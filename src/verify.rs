use crate::{
    crc64,
    manifest::{Manifest, checked_path},
};
use anyhow::Result;
use std::{
    fs::File,
    io,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
pub struct Progress {
    pub network: u64,
    pub bytes: u64,
    pub total: u64,
    pub checked: usize,
    pub files: usize,
    pub damaged: usize,
    pub current: String,
}

pub enum Event {
    Progress(Progress),
    Finished(Progress, Vec<String>),
    Cancelled,
    Error(String),
}

pub fn run(
    root: &Path,
    manifest: &Manifest,
    cancel: &AtomicBool,
    mut send: impl FnMut(Event),
) -> Result<()> {
    let mut progress = Progress {
        total: manifest.total_size()?,
        files: manifest.files.len(),
        ..Default::default()
    };
    let mut last_update = Instant::now();
    let mut damaged = Vec::new();
    for entry in &manifest.files {
        if cancel.load(Ordering::Relaxed) {
            send(Event::Cancelled);
            return Ok(());
        }
        progress.current.clone_from(&entry.path);
        let start = progress.bytes;
        let expected = entry.size()?;
        let result = (|| -> Result<bool> {
            let path = checked_path(root, &entry.path)?;
            let file = File::open(path)?;
            if file.metadata()?.len() != expected {
                return Ok(false);
            }
            let hash = crc64::read(file, |count| {
                if cancel.load(Ordering::Relaxed) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                progress.bytes = progress.bytes.saturating_add(count as u64);
                if last_update.elapsed() >= Duration::from_millis(120) {
                    send(Event::Progress(progress.clone()));
                    last_update = Instant::now();
                }
                Ok(())
            })?;
            Ok(hash == entry.hash()?)
        })();
        if cancel.load(Ordering::Relaxed) {
            send(Event::Cancelled);
            return Ok(());
        }
        if !matches!(result, Ok(true)) {
            progress.damaged += 1;
            if progress.damaged <= 100 {
                match result {
                    Err(error) => {
                        crate::diagnostics::record("verify", &format!("{}: {error:#}", entry.path))
                    }
                    _ => crate::diagnostics::record(
                        "verify",
                        &format!("{}: size or crc64 mismatch", entry.path),
                    ),
                }
            }
            damaged.push(entry.path.clone());
        }
        progress.bytes = start + expected;
        progress.checked += 1;
        if last_update.elapsed() >= Duration::from_millis(120) {
            send(Event::Progress(progress.clone()));
            last_update = Instant::now();
        }
    }
    crate::diagnostics::record(
        "verify",
        &format!(
            "{} files checked, {} need repair (first 100 logged)",
            progress.checked, progress.damaged
        ),
    );
    send(Event::Finished(progress, damaged));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Entry;

    #[test]
    fn detects_missing_and_same_size_corruption() {
        let root = std::env::temp_dir().join(format!("azupro-verify-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("good"), b"123456789").unwrap();
        std::fs::write(root.join("bad"), b"123456780").unwrap();
        let manifest = Manifest {
            name: "AZUPRO_JP".into(),
            version: "test".into(),
            files: ["good", "bad", "missing"]
                .into_iter()
                .map(|path| Entry {
                    path: path.into(),
                    size: "9".into(),
                    hash: "11051210869376104954".into(),
                })
                .collect(),
        };
        let mut result = None;
        run(&root, &manifest, &AtomicBool::new(false), |event| {
            if let Event::Finished(progress, _) = event {
                result = Some(progress);
            }
        })
        .unwrap();
        let result = result.unwrap();
        assert_eq!(result.damaged, 2);
        assert_eq!(result.checked, 3);
        assert_eq!(result.bytes, 27);
        for name in ["good", "bad"] {
            std::fs::remove_file(root.join(name)).unwrap();
        }
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn cancellation_never_reports_success() {
        let manifest = Manifest {
            name: "AZUPRO_JP".into(),
            version: "test".into(),
            files: vec![Entry {
                path: "missing".into(),
                size: "1".into(),
                hash: "0".into(),
            }],
        };
        let mut cancelled = false;
        run(
            Path::new("."),
            &manifest,
            &AtomicBool::new(true),
            |event| match event {
                Event::Cancelled => cancelled = true,
                Event::Finished(_, _) => panic!("cancelled verification reported success"),
                _ => {}
            },
        )
        .unwrap();
        assert!(cancelled);
    }
}

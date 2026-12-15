use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    pub files: Vec<Entry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Entry {
    pub path: String,
    pub hash: String,
    pub size: String,
}

impl Entry {
    pub fn size(&self) -> Result<u64> {
        self.size.parse().context("invalid file size")
    }

    pub fn hash(&self) -> Result<u64> {
        self.hash.parse().context("invalid crc64")
    }
}

impl Manifest {
    pub fn load(root: &Path) -> Result<Self> {
        let cached = root.join(".better-azupro/manifest.json");
        let path = if cached.is_file() {
            cached
        } else {
            root.join("manifest.json")
        };
        let file = File::open(path).context("manifest.json was not found")?;
        let manifest: Self =
            serde_json::from_reader(BufReader::new(file)).context("could not read the manifest")?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<()> {
        let manifest = self;
        ensure!(
            manifest.name == "AZUPRO_JP",
            "this is not an azur promilia jp installation"
        );
        ensure!(
            !manifest.version.trim().is_empty(),
            "the manifest has no game version"
        );
        ensure!(!manifest.files.is_empty(), "the manifest contains no files");
        let mut paths = HashSet::with_capacity(manifest.files.len());
        for entry in &manifest.files {
            let path = relative_path(&entry.path)?;
            ensure!(
                !path
                    .components()
                    .next()
                    .unwrap()
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(".better-azupro"),
                "manifest uses the launcher's state directory"
            );
            ensure!(
                paths.insert(path.to_string_lossy().to_lowercase()),
                "duplicate path: {}",
                entry.path
            );
            entry.size()?;
            entry.hash()?;
        }
        for path in &paths {
            let mut parent = Path::new(path).parent();
            while let Some(directory) = parent {
                ensure!(
                    !paths.contains(&directory.to_string_lossy().to_lowercase()),
                    "file conflicts with directory: {path}"
                );
                parent = directory.parent();
            }
        }
        manifest.total_size()?;
        Ok(())
    }

    pub fn total_size(&self) -> Result<u64> {
        self.files.iter().try_fold(0u64, |sum, entry| {
            sum.checked_add(entry.size()?)
                .context("manifest size overflow")
        })
    }
}

pub fn relative_path(raw: &str) -> Result<PathBuf> {
    // a single leading slash is part of the official manifest format.
    let raw = raw.strip_prefix('/').unwrap_or(raw);
    ensure!(!raw.is_empty(), "empty path");
    let mut path = PathBuf::new();
    for part in raw.split('/') {
        ensure!(
            !part.is_empty() && part != "." && part != "..",
            "invalid path: {raw}"
        );
        ensure!(!part.ends_with([' ', '.']), "ambiguous path: {raw}");
        ensure!(
            !part
                .chars()
                .any(|c| c.is_control() || "\\:<>\"|?*".contains(c)),
            "invalid filename: {raw}"
        );
        let stem = part
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.as_bytes()[3].is_ascii_digit()
                && stem.as_bytes()[3] != b'0')
        {
            bail!("reserved filename: {raw}");
        }
        path.push(part);
    }
    Ok(path)
}

pub fn checked_path(root: &Path, raw: &str) -> Result<PathBuf> {
    let relative = relative_path(raw)?;
    let mut current = root.to_path_buf();
    for part in relative.components() {
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    ensure!(
                        meta.file_attributes() & 0x400 == 0,
                        "linked path: {}",
                        current.display()
                    );
                }
                ensure!(!meta.is_symlink(), "linked path: {}", current.display());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(root.join(relative))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_paths_are_relative() {
        assert_eq!(
            relative_path("/data/file.bin").unwrap(),
            PathBuf::from("data").join("file.bin")
        );
    }

    #[test]
    fn rejects_ambiguous_windows_paths() {
        for path in [
            "../a",
            "//server/a",
            "C:/a",
            "a\\b",
            "a:stream",
            "a/./b",
            "nul.txt",
            "com1",
            "a.",
            "a/",
            "",
        ] {
            assert!(relative_path(path).is_err(), "{path}");
        }
    }
}

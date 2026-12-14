use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    collections::HashSet,
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    pub files: Vec<Entry>,
}

#[derive(Deserialize)]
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
        let file = File::open(root.join("manifest.json")).context("manifest.json was not found")?;
        let manifest: Self =
            serde_json::from_reader(BufReader::new(file)).context("could not read the manifest")?;
        ensure!(
            manifest.name == "AZUPRO_JP",
            "this is not an azur promilia jp installation"
        );
        ensure!(!manifest.files.is_empty(), "the manifest contains no files");
        let mut paths = HashSet::with_capacity(manifest.files.len());
        for entry in &manifest.files {
            let path = relative_path(&entry.path)?;
            ensure!(
                paths.insert(path.to_string_lossy().to_lowercase()),
                "duplicate path: {}",
                entry.path
            );
            entry.size()?;
            entry.hash()?;
        }
        manifest.total_size()?;
        Ok(manifest)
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

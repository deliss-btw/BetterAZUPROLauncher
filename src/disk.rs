use crate::{
    download::part_path,
    manifest::{Entry, Manifest},
};
use anyhow::{Context, Result, ensure};
use std::{
    io,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
use windows_sys::Win32::{
    Foundation::{GetLastError, SetLastError},
    Storage::FileSystem::{
        GetCompressedFileSizeW, GetDiskFreeSpaceExW, GetDiskFreeSpaceW, GetVolumePathNameW,
    },
};

#[derive(Clone, Copy, Default)]
pub struct Space {
    pub available: u64,
    pub required: u64,
    pub reserve: u64,
    pub reused: u64,
}

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

pub fn available(root: &Path) -> Result<u64> {
    let mut free = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide(root).as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    ensure!(ok != 0, io::Error::last_os_error());
    Ok(free)
}

fn cluster_size(root: &Path) -> Result<u64> {
    let mut volume = vec![0u16; 32768];
    let mut sectors = 0;
    let mut bytes = 0;
    let ok = unsafe {
        GetVolumePathNameW(
            wide(root).as_ptr(),
            volume.as_mut_ptr(),
            volume.len() as u32,
        )
    };
    ensure!(ok != 0, io::Error::last_os_error());
    let ok = unsafe {
        GetDiskFreeSpaceW(
            volume.as_ptr(),
            &mut sectors,
            &mut bytes,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    ensure!(ok != 0, io::Error::last_os_error());
    let cluster = sectors as u64 * bytes as u64;
    ensure!(cluster > 0, "invalid disk allocation size");
    Ok(cluster)
}

fn allocated(path: &Path) -> Result<u64> {
    let mut high = 0;
    let low = unsafe {
        SetLastError(0);
        GetCompressedFileSizeW(wide(path).as_ptr(), &mut high)
    };
    if low == u32::MAX {
        let error = unsafe { GetLastError() };
        ensure!(error == 0, io::Error::from_raw_os_error(error as i32));
    }
    Ok((high as u64) << 32 | low as u64)
}

fn rounded(size: u64, cluster: u64) -> Result<u64> {
    size.checked_add(cluster - 1)
        .map(|size| size / cluster * cluster)
        .context("disk size overflow")
}

impl Space {
    pub fn for_plan(
        root: &Path,
        entries: &[Entry],
        manifest: &Manifest,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        let cluster = cluster_size(root)?;
        let mut required = 0u64;
        let mut reused = 0u64;
        for entry in entries {
            ensure!(!cancel.load(Ordering::Relaxed), "update check stopped");
            let needed = rounded(entry.size()?, cluster)?;
            let part = part_path(root, entry)?;
            let existing = match std::fs::metadata(&part) {
                Ok(meta) => {
                    ensure!(meta.is_file(), "staging path is not a file");
                    reused += meta.len().min(entry.size()?);
                    rounded(allocated(&part)?, cluster)?.min(needed)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
                Err(error) => return Err(error.into()),
            };
            required = required
                .checked_add(needed - existing)
                .context("disk size overflow")?;
        }
        let manifest_size = serde_json::to_vec(manifest)?.len() as u64;
        // existing resources and backups share the same allocation... only staged data needs extra space
        let reserve = 32 * 1024 * 1024 + manifest_size * 6 + entries.len() as u64 * cluster * 2;
        Ok(Self {
            available: available(root)?,
            required: required
                .checked_add(reserve)
                .context("disk size overflow")?,
            reserve,
            reused,
        })
    }

    pub fn ensure(self) -> Result<()> {
        ensure!(
            self.available >= self.required,
            "not enough disk space: {:.2} GB needed, {:.2} GB available; free some space and try again",
            self.required as f64 / 1e9,
            self.available as f64 / 1e9
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_for_existing_parts_and_cluster_boundaries() {
        let root = crate::test_support::Directory::new();
        let entry = crate::test_support::entry("data.bin", &vec![7; 20000]);
        let manifest = crate::test_support::release("1", vec![entry.clone()]).manifest;
        let cancel = AtomicBool::new(false);
        let empty =
            Space::for_plan(&root, std::slice::from_ref(&entry), &manifest, &cancel).unwrap();
        let part = part_path(&root, &entry).unwrap();
        std::fs::create_dir_all(part.parent().unwrap()).unwrap();
        std::fs::write(part, vec![7; 8192]).unwrap();
        let resumed = Space::for_plan(&root, &[entry], &manifest, &cancel).unwrap();
        assert_eq!(resumed.reused, 8192);
        assert!(resumed.required < empty.required);
        assert!(
            Space {
                available: 1,
                ..resumed
            }
            .ensure()
            .is_err()
        );
        assert!(
            Space {
                available: resumed.required,
                ..resumed
            }
            .ensure()
            .is_ok()
        );
        assert_eq!(rounded(4097, 4096).unwrap(), 8192);
    }
}

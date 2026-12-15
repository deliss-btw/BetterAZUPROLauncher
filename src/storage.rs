use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::Path,
};

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        file.metadata()?.len() <= 32 * 1024 * 1024,
        "saved state is too large"
    );
    Ok(Some(
        serde_json::from_reader(io::BufReader::new(file)).context("could not read saved state")?,
    ))
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let temp = path.with_extension("new");
    ensure!(
        !fs::symlink_metadata(&temp).is_ok_and(|meta| meta.is_symlink()),
        "linked metadata path"
    );
    let file = File::create(&temp)?;
    let mut writer = io::BufWriter::with_capacity(128 * 1024, file);
    serde_json::to_writer(&mut writer, value)?;
    writer.flush()?;
    writer.get_ref().sync_all()?;
    drop(writer);
    fs::rename(temp, path)?;
    Ok(())
}

pub fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub fn message(error: &anyhow::Error) -> String {
    for cause in error.chain() {
        let Some(error) = cause.downcast_ref::<io::Error>() else {
            continue;
        };
        match error.raw_os_error() {
            Some(32 | 33) => {
                return "a game file is in use; close the game and other launchers, then resume"
                    .into();
            }
            Some(15 | 21 | 53 | 67) => return "the game drive or folder is unavailable; reconnect it or choose another folder".into(),
            Some(39 | 112) => {
                return "the disk is full; free some space, then resume the download".into();
            }
            _ => {}
        }
        match error.kind() {
            io::ErrorKind::NotFound => {
                return "a required file or folder was not found; check the selected game folder"
                    .into();
            }
            io::ErrorKind::StorageFull => {
                return "the disk is full; free some space, then resume the download".into();
            }
            io::ErrorKind::PermissionDenied => {
                return "access denied; choose a writable game folder or check its permissions"
                    .into();
            }
            _ => {}
        }
    }
    format!("{error:#}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explains_storage_errors_inside_context() {
        for (code, expected) in [
            (112, "disk is full"),
            (5, "access denied"),
            (32, "file is in use"),
        ] {
            let error =
                anyhow::Error::new(io::Error::from_raw_os_error(code)).context("failed to update");
            assert!(message(&error).contains(expected));
        }
    }

    #[test]
    fn malformed_state_is_not_silently_discarded() {
        let root = crate::test_support::Directory::new();
        let path = root.join("state.json");
        fs::write(&path, b"{broken").unwrap();
        assert!(read_json::<serde_json::Value>(&path).is_err());
        write_json(&path, &vec!["saved"]).unwrap();
        assert_eq!(read_json::<Vec<String>>(&path).unwrap().unwrap(), ["saved"]);
    }
}

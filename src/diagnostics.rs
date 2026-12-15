use anyhow::{Context, Result};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

const LIMIT: u64 = 1024 * 1024;
static LOG: OnceLock<Mutex<Log>> = OnceLock::new();
static FAILURE: OnceLock<String> = OnceLock::new();

struct Log {
    path: PathBuf,
    file: Option<File>,
    size: u64,
}

impl Log {
    fn open(path: PathBuf) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            path,
            file: Some(file),
            size,
        })
    }

    fn write(&mut self, line: &str) -> io::Result<()> {
        if self.size + line.len() as u64 > LIMIT {
            self.file.take();
            let previous = self.path.with_extension("previous.log");
            match fs::remove_file(&previous) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            fs::rename(&self.path, previous)?;
            self.size = 0;
        }
        if self.file.is_none() {
            self.file = Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)?,
            );
        }
        self.file.as_mut().unwrap().write_all(line.as_bytes())?;
        self.size += line.len() as u64;
        Ok(())
    }
}

pub fn folder() -> Result<PathBuf> {
    Ok(crate::state::directory()?.join("logs"))
}

pub fn init() {
    let result = (|| -> Result<Log> {
        let folder = folder()?;
        fs::create_dir_all(&folder)?;
        Ok(Log::open(folder.join("launcher.log"))?)
    })();
    match result {
        Ok(log) => {
            let _ = LOG.set(Mutex::new(log));
        }
        Err(error) => {
            let _ = FAILURE.set(format!("{error:#}"));
        }
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        record("panic", &info.to_string());
        previous(info);
    }));
    record(
        "startup",
        &format!("launcher {}", env!("CARGO_PKG_VERSION")),
    );
}

pub fn failure() -> Option<&'static str> {
    FAILURE.get().map(String::as_str)
}

pub fn record(stage: &str, message: &str) {
    let Some(log) = LOG.get() else {
        return;
    };
    let Ok(mut log) = log.lock() else {
        return;
    };
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let line = format!("{timestamp} [{stage}] {}\n", single_line(message));
    if let Err(error) = log.write(&line) {
        let _ = FAILURE.set(error.to_string());
    }
}

fn single_line(message: &str) -> String {
    message
        .chars()
        .take(8192)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

pub fn error(stage: &str, error: &anyhow::Error) {
    record(stage, &format!("{error:#}"));
}

pub fn report(stage: &str, error: &anyhow::Error) -> String {
    self::error(stage, error);
    crate::storage::message(error)
}

pub fn http(stage: &str, url: &reqwest::Url, status: reqwest::StatusCode) {
    record(
        stage,
        &format!(
            "http {} {}{}",
            status.as_u16(),
            url.host_str().unwrap_or_default(),
            url.path()
        ),
    );
}

pub fn open_folder() -> Result<()> {
    let folder = folder()?;
    fs::create_dir_all(&folder)?;
    open(&folder)
}

pub fn open_licenses() -> Result<()> {
    let folder = crate::state::directory()?;
    fs::create_dir_all(&folder)?;
    let path = folder.join("LICENSES.txt");
    fs::write(
        &path,
        format!(
            "{}\n\n{}",
            include_str!("../LICENSE"),
            include_str!("../THIRD-PARTY-NOTICES.txt")
        ),
    )?;
    open(&path)
}

fn open(path: &Path) -> Result<()> {
    Command::new("explorer.exe")
        .arg(path)
        .spawn()
        .context("could not open the file or folder")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_without_losing_the_previous_log() {
        let root = crate::test_support::Directory::new();
        let path = root.join("launcher.log");
        fs::write(&path, vec![b'x'; LIMIT as usize]).unwrap();
        let mut log = Log::open(path.clone()).unwrap();
        log.write("next run\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "next run\n");
        assert_eq!(
            fs::metadata(path.with_extension("previous.log"))
                .unwrap()
                .len(),
            LIMIT
        );
        log.size = LIMIT;
        log.write("another run\n").unwrap();
        assert_eq!(
            fs::read_to_string(path.with_extension("previous.log")).unwrap(),
            "next run\n"
        );
    }

    #[test]
    fn messages_cannot_forge_log_lines_or_grow_without_bound() {
        assert_eq!(
            single_line("error\n[startup]\r\ttext"),
            "error [startup]  text"
        );
        assert_eq!(single_line(&"x".repeat(9000)).len(), 8192);
    }
}

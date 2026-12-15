use crate::{
    crypto::{self, Sha256},
    diagnostics,
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::Client;
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const REPO: &str = "deliss-btw/BetterAZUPROLauncher";
const ASSET: &str = "better-azupro-launcher.exe";
const METADATA: &str = "launcher-update.json";
const DIRECTORY: &str = ".better-azupro-launcher-update";
const LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Signed {
    manifest: String,
    signature: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Available {
    pub version: Version,
    target: String,
    size: u64,
    sha256: String,
    url: String,
    #[serde(skip)]
    signed: Option<Signed>,
}

impl Signed {
    fn verify(&self) -> Result<Available> {
        let key = crypto::unhex(include_str!("../assets/update-key.pub").trim())?;
        self.verify_with(&key)
    }

    fn verify_with(&self, key: &[u8; 64]) -> Result<Available> {
        crypto::verify(
            key,
            self.manifest.as_bytes(),
            &crypto::unhex(&self.signature)?,
        )
        .context("the launcher update signature is invalid")?;
        let mut update: Available = serde_json::from_str(&self.manifest)?;
        ensure!(
            update.target == "x86_64-pc-windows-msvc",
            "unsupported launcher update target"
        );
        ensure!(
            update.version.pre.is_empty() && update.version.build.is_empty(),
            "expected a stable launcher version"
        );
        ensure!(
            update.size > 0 && update.size <= LIMIT,
            "invalid launcher update size"
        );
        crypto::unhex::<32>(&update.sha256)?;
        ensure!(
            update.url == asset_url(&update.version, ASSET),
            "unexpected launcher update URL"
        );
        update.signed = Some(self.clone());
        Ok(update)
    }
}

fn asset_url(version: &Version, name: &str) -> String {
    format!("https://github.com/{REPO}/releases/download/v{version}/{name}")
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("BetterAZUPROLauncher/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let url = attempt.url();
            if attempt.previous().len() < 5
                && url.scheme() == "https"
                && url.port_or_known_default() == Some(443)
                && url.username().is_empty()
                && url.password().is_none()
                && matches!(
                    url.host_str(),
                    Some(
                        "github.com"
                            | "release-assets.githubusercontent.com"
                            | "objects.githubusercontent.com"
                    )
                )
            {
                attempt.follow()
            } else {
                attempt.error("unexpected launcher update redirect")
            }
        }))
        .build()?)
}

async fn bytes(client: &Client, url: &str, limit: usize) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .timeout(Duration::from_secs(30))
        .send()
        .await?;
    diagnostics::http("launcher update", response.url(), response.status());
    let mut response = response.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= limit,
            "launcher update metadata is too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub async fn latest() -> Result<Option<Available>> {
    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
        draft: bool,
        prerelease: bool,
    }
    let client = client()?;
    let response = client
        .get(format!(
            "https://api.github.com/repos/{REPO}/releases/latest"
        ))
        .timeout(Duration::from_secs(30))
        .send()
        .await?;
    diagnostics::http("launcher update", response.url(), response.status());
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let mut response = response.error_for_status()?;
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            data.len() + chunk.len() <= 2 * 1024 * 1024,
            "release response is too large"
        );
        data.extend_from_slice(&chunk);
    }
    let release: Release = serde_json::from_slice(&data)?;
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let version = Version::parse(
        release
            .tag_name
            .strip_prefix('v')
            .context("invalid release tag")?,
    )?;
    if version <= Version::parse(env!("CARGO_PKG_VERSION"))? {
        return Ok(None);
    }
    let signed: Signed =
        serde_json::from_slice(&bytes(&client, &asset_url(&version, METADATA), 64 * 1024).await?)?;
    let update = signed.verify()?;
    ensure!(
        update.version == version,
        "release and update versions differ"
    );
    Ok(Some(update))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    target: PathBuf,
    parent: u32,
    previous_hash: String,
    signed: Signed,
}

pub struct Prepared {
    _lock: File,
}

fn lock(directory: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .share_mode(0)
        .open(directory.join("update.lock"))
        .context("another launcher update is in progress")
}

fn checked_directory(target: &Path) -> Result<PathBuf> {
    ensure!(
        target.is_absolute() && target.is_file(),
        "the launcher executable was not found"
    );
    let parent = target.parent().context("invalid launcher folder")?;
    let directory = crate::manifest::checked_path(parent, DIRECTORY)?;
    fs::create_dir_all(&directory)
        .context("the launcher folder is not writable; move the launcher to a writable folder")?;
    for name in [
        "update.lock",
        "plan.json",
        "download.exe",
        "helper.exe",
        "helper.ready",
        "started",
        "previous.exe",
    ] {
        crate::manifest::checked_path(parent, &format!("{DIRECTORY}/{name}"))?;
    }
    Ok(directory)
}

fn hash_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new()?;
    let mut buffer = vec![0; 256 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count])?;
    }
    Ok(crypto::hex(&hash.finish()?))
}

pub async fn prepare(
    update: Available,
    cancel: &AtomicBool,
    progress: impl Fn(u64, u64),
) -> Result<Prepared> {
    let target = std::env::current_exe()?.canonicalize()?;
    let directory = checked_directory(&target)?;
    let guard = lock(&directory)?;
    let signed = update.signed.context("missing launcher update signature")?;
    let update = signed.verify()?;
    ensure!(
        update.version > Version::parse(env!("CARGO_PKG_VERSION"))?,
        "the launcher update is not newer"
    );
    let available = crate::disk::available(&directory)?;
    let required = update.size + fs::metadata(&target)?.len() + 4 * 1024 * 1024;
    ensure!(
        available >= required,
        "not enough space for the launcher update"
    );
    for name in ["helper.ready", "started"] {
        crate::storage::remove_file(&directory.join(name))?;
    }
    let path = directory.join("download.exe");
    let result = download(&client()?, &update, &path, cancel, &progress).await;
    if result.is_err() {
        let _ = fs::remove_file(&path);
    }
    result?;
    ensure!(!cancel.load(Ordering::Relaxed), "launcher update stopped");
    let plan = Plan {
        target: target.clone(),
        parent: std::process::id(),
        previous_hash: hash_file(&target)?,
        signed,
    };
    crate::storage::write_json(&directory.join("plan.json"), &plan)?;
    fs::copy(&target, directory.join("helper.exe"))?;
    let mut helper = command(&directory.join("helper.exe"))
        .arg("--apply-launcher-update")
        .arg(directory.join("plan.json"))
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !directory.join("helper.ready").is_file() {
        if let Some(status) = helper.try_wait()? {
            bail!("the launcher updater exited: {status}");
        }
        if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
            let _ = helper.kill();
            let _ = helper.wait();
            bail!("the launcher updater did not become ready");
        }
        thread::sleep(Duration::from_millis(25));
    }
    diagnostics::record("launcher update", "download verified, restarting");
    Ok(Prepared { _lock: guard })
}

async fn download(
    client: &Client,
    update: &Available,
    path: &Path,
    cancel: &AtomicBool,
    progress: &impl Fn(u64, u64),
) -> Result<()> {
    let response = crate::download::interrupt(
        cancel,
        client
            .get(&update.url)
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .send(),
    )
    .await??;
    diagnostics::http("launcher download", response.url(), response.status());
    let mut response = response.error_for_status()?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "unexpected launcher download response"
    );
    if let Some(size) = response.content_length() {
        ensure!(size == update.size, "unexpected launcher download size");
    }
    let mut file = std::io::BufWriter::with_capacity(256 * 1024, File::create(path)?);
    let mut hash = Sha256::new()?;
    let mut downloaded = 0;
    let mut last_report = Instant::now();
    while let Some(chunk) = crate::download::interrupt(cancel, response.chunk()).await?? {
        downloaded += chunk.len() as u64;
        ensure!(
            downloaded <= update.size,
            "launcher update exceeds its signed size"
        );
        file.write_all(&chunk)?;
        hash.update(&chunk)?;
        if last_report.elapsed() >= Duration::from_millis(120) || downloaded == update.size {
            progress(downloaded, update.size);
            last_report = Instant::now();
        }
    }
    ensure!(
        downloaded == update.size,
        "launcher download was interrupted; try again"
    );
    ensure!(
        crypto::hex(&hash.finish()?) == update.sha256.to_ascii_lowercase(),
        "launcher update sha256 mismatch"
    );
    file.flush()?;
    file.get_ref().sync_all()?;
    Ok(())
}

fn command(exe: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    let mut command = Command::new(exe);
    command
        .current_dir(exe.parent().unwrap())
        .creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn replace(target: &Path, replacement: &Path, backup: Option<&Path>) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let target = wide(target);
    let replacement = wide(replacement);
    let backup = backup.map(wide);
    let result = unsafe {
        windows_sys::Win32::Storage::FileSystem::ReplaceFileW(
            target.as_ptr(),
            replacement.as_ptr(),
            backup
                .as_ref()
                .map_or(std::ptr::null(), |path| path.as_ptr()),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if result == 0 {
        return Err(std::io::Error::last_os_error())
            .context("could not replace the launcher executable");
    }
    Ok(())
}

struct Parent(windows_sys::Win32::Foundation::HANDLE);
impl Parent {
    fn open(pid: u32) -> Result<Self> {
        let handle = unsafe {
            windows_sys::Win32::System::Threading::OpenProcess(
                windows_sys::Win32::System::Threading::PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        ensure!(
            !handle.is_null(),
            "could not wait for the current launcher: {}",
            std::io::Error::last_os_error()
        );
        Ok(Self(handle))
    }
    fn wait(&self) -> Result<()> {
        let result =
            unsafe { windows_sys::Win32::System::Threading::WaitForSingleObject(self.0, 120_000) };
        ensure!(
            result == windows_sys::Win32::Foundation::WAIT_OBJECT_0,
            "the current launcher did not close"
        );
        Ok(())
    }
}
impl Drop for Parent {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

fn apply(plan_path: &Path) -> Result<()> {
    apply_with_key(
        plan_path,
        &crypto::unhex(include_str!("../assets/update-key.pub").trim())?,
    )
}

fn apply_with_key(plan_path: &Path, key: &[u8; 64]) -> Result<()> {
    let helper = std::env::current_exe()?.canonicalize()?;
    let directory = helper.parent().context("invalid updater folder")?;
    ensure!(
        plan_path.canonicalize()? == directory.join("plan.json"),
        "unexpected update plan path"
    );
    let plan: Plan =
        crate::storage::read_json(plan_path)?.context("missing launcher update plan")?;
    ensure!(
        plan.target.parent() == directory.parent(),
        "unexpected launcher destination"
    );
    ensure!(
        checked_directory(&plan.target)? == directory,
        "unexpected updater folder"
    );
    ensure!(
        helper.file_name().is_some_and(|name| name == "helper.exe"),
        "unexpected updater executable"
    );
    ensure!(
        hash_file(&helper)? == plan.previous_hash,
        "the update plan does not match this launcher"
    );
    let update = plan.signed.verify_with(key)?;
    ensure!(
        update.version > Version::parse(env!("CARGO_PKG_VERSION"))?,
        "the launcher update is not newer"
    );
    let parent = Parent::open(plan.parent)?;
    fs::write(directory.join("helper.ready"), b"ready")?;
    parent.wait()?;
    let result = (|| -> Result<()> {
        let _guard = lock(directory)?;
        commit(&plan, directory, &update, || {
            start_updated(&plan.target, directory, &update.version)
        })?;
        diagnostics::record(
            "launcher update",
            &format!("running version {}", update.version),
        );
        crate::storage::remove_file(plan_path)?;
        Ok(())
    })();
    if let Err(error) = result {
        if recover_original(&plan, directory).context(format!(
            "launcher update failed ({error:#}); recovery also failed"
        ))? {
            command(&plan.target)
                .arg("--launcher-update-failed")
                .spawn()?;
        }
        return Err(error);
    }
    Ok(())
}

fn recover_original(plan: &Plan, directory: &Path) -> Result<bool> {
    if !plan.target.exists() {
        let previous = directory.join("previous.exe");
        ensure!(
            hash_file(&previous)? == plan.previous_hash,
            "the launcher backup changed"
        );
        fs::rename(previous, &plan.target)?;
    }
    Ok(hash_file(&plan.target)? == plan.previous_hash)
}

fn commit(
    plan: &Plan,
    directory: &Path,
    update: &Available,
    start: impl FnOnce() -> Result<()>,
) -> Result<()> {
    ensure!(
        hash_file(&plan.target)? == plan.previous_hash,
        "the launcher changed while the update was downloading"
    );
    let downloaded = directory.join("download.exe");
    ensure!(
        fs::metadata(&downloaded)?.len() == update.size
            && hash_file(&downloaded)? == update.sha256.to_ascii_lowercase(),
        "the verified launcher download changed"
    );
    let previous = directory.join("previous.exe");
    crate::storage::remove_file(&previous)?;
    replace(&plan.target, &downloaded, Some(&previous))?;
    if let Err(error) = start() {
        diagnostics::error("launcher rollback", &error);
        replace(&plan.target, &previous, None)
            .context("could not restore the previous launcher")?;
        return Err(error);
    }
    Ok(())
}

fn start_updated(target: &Path, directory: &Path, version: &Version) -> Result<()> {
    let mut child = command(target)
        .arg("--launcher-update-ready")
        .arg(directory)
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let result = (|| {
        loop {
            if let Some(status) = child.try_wait()? {
                bail!("the updated launcher could not start: {status}");
            }
            if fs::read_to_string(directory.join("started"))
                .is_ok_and(|value| value == format!("{version}\n{}", child.id()))
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("the updated launcher did not open its window");
            }
            thread::sleep(Duration::from_millis(50));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        child.wait()?;
    }
    result
}

pub fn helper_mode() -> Option<Result<()>> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--apply-launcher-update")) {
        return None;
    }
    Some((|| {
        let path = args.next().context("missing launcher update plan")?;
        ensure!(args.next().is_none(), "unexpected updater arguments");
        apply(Path::new(&path))
    })())
}

pub fn announce_ready() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--launcher-update-ready")) {
        return;
    }
    let result = (|| -> Result<()> {
        let supplied =
            PathBuf::from(args.next().context("missing updater folder")?).canonicalize()?;
        let target = std::env::current_exe()?.canonicalize()?;
        ensure!(
            supplied == checked_directory(&target)?,
            "unexpected updater acknowledgement folder"
        );
        fs::write(
            supplied.join("started"),
            format!("{}\n{}", env!("CARGO_PKG_VERSION"), std::process::id()),
        )?;
        Ok(())
    })();
    if let Err(error) = result {
        diagnostics::error("launcher startup", &error);
    }
}

#[cfg(test)]
#[path = "launcher_update_tests.rs"]
mod tests;

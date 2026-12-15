use crate::{
    api::Release,
    download, install,
    manifest::Manifest,
    state::{self, Settings},
    storage,
    test_support::{self, Directory, Server},
    update, verify,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Write,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

type Package = Arc<HashMap<String, Vec<u8>>>;

fn package(version: &str, files: &[(&str, Vec<u8>)]) -> (Release, Package) {
    let entries = files
        .iter()
        .map(|(path, bytes)| test_support::entry(path, bytes))
        .collect();
    let data = Arc::new(
        files
            .iter()
            .map(|(path, bytes)| (path.to_string(), bytes.clone()))
            .collect(),
    );
    (test_support::release(version, entries), data)
}

fn reply(request: &str, files: &Package) -> Vec<u8> {
    let path = request
        .split_whitespace()
        .nth(1)
        .unwrap()
        .trim_start_matches('/');
    let Some(bytes) = files.get(path) else {
        return test_support::response("404 Not Found", "Content-Length: 0\r\n", b"");
    };
    let start: usize = request
        .lines()
        .find_map(|line| line.strip_prefix("range: bytes="))
        .and_then(|range| range.trim_end_matches('-').parse().ok())
        .unwrap_or(0);
    if start >= bytes.len() {
        return test_support::response("416 Range Not Satisfiable", "Content-Length: 0\r\n", b"");
    }
    let mut headers = format!(
        "Content-Length: {}\r\nETag: \"fixture\"\r\n",
        bytes.len() - start
    );
    let status = if start > 0 {
        headers.push_str(&format!(
            "Content-Range: bytes {start}-{}/{}\r\n",
            bytes.len() - 1,
            bytes.len()
        ));
        "206 Partial Content"
    } else {
        "200 OK"
    };
    test_support::response(status, &headers, &bytes[start..])
}

fn start(root: &Path, mode: &str) -> Child {
    use std::os::windows::process::CommandExt;
    let log = fs::File::create(root.join("worker.log")).unwrap();
    Command::new(std::env::current_exe().unwrap())
        .creation_flags(0x08000000)
        .args(["--exact", "e2e::worker", "--ignored", "--nocapture"])
        .env("AZUPRO_SCENARIO_ROOT", root)
        .env("AZUPRO_SCENARIO_MODE", mode)
        .env("LOCALAPPDATA", root.join("preferences"))
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log))
        .spawn()
        .unwrap()
}

fn wait_for(child: &mut Child, condition: impl Fn() -> bool, root: &Path) {
    let deadline = Instant::now() + Duration::from_secs(25);
    while !condition() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "worker exited ({status}): {}",
                fs::read_to_string(root.join("worker.log")).unwrap_or_default()
            );
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "worker timed out: {}",
                fs::read_to_string(root.join("worker.log")).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn finish(child: &mut Child, root: &Path) {
    wait_for(child, || root.join("worker-done").exists(), root);
    assert!(
        child.wait().unwrap().success(),
        "{}",
        fs::read_to_string(root.join("worker.log")).unwrap_or_default()
    );
}

fn check(root: &Path, files: &Package, version: &str) {
    let manifest = Manifest::load(root).unwrap();
    assert_eq!(manifest.version, version);
    for (path, bytes) in files.iter() {
        assert_eq!(&fs::read(root.join(path)).unwrap(), bytes, "{path}");
    }
    let mut report = None;
    verify::run(root, &manifest, &AtomicBool::new(false), |event| {
        if let verify::Event::Finished(progress, _) = event {
            report = Some(progress);
        }
    })
    .unwrap();
    assert_eq!(report.unwrap().damaged, 0);
    assert!(state::pending(root).unwrap().is_none());
    assert!(!install::pending(root));
}

#[test]
#[ignore = "child process for the isolated installation scenarios"]
fn worker() -> Result<()> {
    let root = std::path::PathBuf::from(
        std::env::var_os("AZUPRO_SCENARIO_ROOT").context("missing scenario root")?,
    )
    .canonicalize()?;
    let mode = std::env::var("AZUPRO_SCENARIO_MODE")?;
    let (release, damaged) = if mode == "resume" {
        ensure!(
            Settings::load()?.game_dir.as_deref() == Some(&root),
            "selected folder was not restored"
        );
        let (installed, pending) = update::restore(&root)?;
        if root.join("expect-rollback").exists() {
            ensure!(
                installed.context("missing recovered version")?.version == "1",
                "version was not rolled back"
            );
            ensure!(
                fs::read(root.join("a.bin"))? == b"old",
                "original resource was not restored"
            );
        }
        let pending = pending.context("missing saved download")?;
        (pending.release, pending.damaged)
    } else {
        Settings::remember(&root)?;
        let release: Release =
            storage::read_json(&root.join("release.json"))?.context("missing test release")?;
        (Arc::new(release), HashSet::new())
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let client = test_support::http_client();
    let result = update::runtime()?.block_on(update::execute_with(
        &root,
        release,
        &damaged,
        cancel,
        |_| {},
        client,
        |root, manifest, downloads, removals| {
            install::apply_with(root, manifest, downloads, removals, |index| {
                if mode == "commit" && index == removals.len() {
                    fs::write(root.join("commit-ready"), b"ready")?;
                    let deadline = Instant::now() + Duration::from_secs(25);
                    while Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    anyhow::bail!("commit checkpoint was not interrupted");
                }
                Ok(())
            })
        },
    ))?;
    ensure!(result.is_some(), "worker did not finish installation");
    fs::write(root.join("worker-done"), b"done")?;
    Ok(())
}

#[test]
fn installs_after_a_hard_exit_and_resumes_the_saved_folder() {
    let root = Directory::new();
    let (mut release, files) = package(
        "1",
        &[
            ("data/large.bin", vec![83; 2 * 1024 * 1024]),
            ("extra.bin", vec![3; 32000]),
            ("data/second.bin", vec![42; 128000]),
            ("data/empty.bin", Vec::new()),
        ],
    );
    let payload = files.clone();
    let sent_prefix = Arc::new(AtomicBool::new(false));
    let interrupted = sent_prefix.clone();
    let close = Arc::new(AtomicBool::new(false));
    let close_connection = close.clone();
    let server = Server::stream(move |request, _, stream| {
        if request.starts_with("get /data/large.bin ") && !interrupted.swap(true, Ordering::Relaxed)
        {
            stream
                .write_all(&test_support::response(
                    "200 OK",
                    "Content-Length: 2097152\r\n",
                    &vec![83; 512 * 1024],
                ))
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(25);
            while !close_connection.load(Ordering::Relaxed) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        } else {
            let _ = stream.write_all(&reply(request, &payload));
        }
    });
    release.base = server.url.join("/").unwrap();
    storage::write_json(&root.join("release.json"), &release).unwrap();
    let part = download::part_path(&root, &release.manifest.files[0]).unwrap();
    let mut child = start(&root, "install");
    wait_for(
        &mut child,
        || fs::metadata(&part).is_ok_and(|meta| meta.len() >= 256 * 1024),
        &root,
    );
    child.kill().unwrap();
    child.wait().unwrap();
    close.store(true, Ordering::Relaxed);
    assert!(!root.join("data/large.bin").exists());
    assert!(state::pending(&root).unwrap().is_some());
    let mut resumed = start(&root, "resume");
    finish(&mut resumed, &root);
    check(&root, &files, "1");
    assert!(
        server
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.starts_with("get /data/large.bin ")
                && request.contains("range: bytes="))
    );
}

#[test]
fn rolls_back_a_killed_commit_and_reuses_verified_downloads() {
    let root = Directory::new();
    let old = test_support::release(
        "1",
        vec![
            test_support::entry("a.bin", b"old"),
            test_support::entry("obsolete.bin", b"old"),
        ],
    );
    {
        let _lock = install::lock(&root).unwrap();
        storage::write_json(&state::path(&root, "manifest.json").unwrap(), &old.manifest).unwrap();
    }
    fs::write(root.join("a.bin"), b"old").unwrap();
    fs::write(root.join("obsolete.bin"), b"old").unwrap();
    fs::write(root.join("notes.txt"), b"keep").unwrap();
    let (mut release, files) = package(
        "2",
        &[("a.bin", b"new".to_vec()), ("data/b.bin", vec![19; 300000])],
    );
    let payload = files.clone();
    let server = Server::new(move |request, _| reply(request, &payload));
    release.base = server.url.join("/").unwrap();
    storage::write_json(&root.join("release.json"), &release).unwrap();
    let mut child = start(&root, "commit");
    wait_for(&mut child, || root.join("commit-ready").exists(), &root);
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(fs::read(root.join("a.bin")).unwrap(), b"new");
    assert_eq!(Manifest::load(&root).unwrap().version, "1");
    assert!(install::pending(&root));
    let requests = server.requests.lock().unwrap().len();
    fs::write(root.join("expect-rollback"), b"yes").unwrap();
    let mut resumed = start(&root, "resume");
    finish(&mut resumed, &root);
    check(&root, &files, "2");
    assert_eq!(server.requests.lock().unwrap().len(), requests);
    assert_eq!(fs::read(root.join("notes.txt")).unwrap(), b"keep");
    assert!(!root.join("obsolete.bin").exists());
}

#[test]
fn repairs_same_size_corruption_through_the_update_pipeline() {
    let root = Directory::new();
    let (mut release, files) = package("1", &[("data.bin", b"good".to_vec())]);
    {
        let _lock = install::lock(&root).unwrap();
        storage::write_json(
            &state::path(&root, "manifest.json").unwrap(),
            &release.manifest,
        )
        .unwrap();
    }
    fs::write(root.join("data.bin"), b"bad!").unwrap();
    let mut damaged = HashSet::new();
    verify::run(&root, &release.manifest, &AtomicBool::new(false), |event| {
        if let verify::Event::Finished(_, paths) = event {
            damaged = paths.into_iter().collect();
        }
    })
    .unwrap();
    assert_eq!(damaged.len(), 1);
    let payload = files.clone();
    let server = Server::new(move |request, _| reply(request, &payload));
    release.base = server.url.join("/").unwrap();
    update::runtime()
        .unwrap()
        .block_on(update::execute(
            &root,
            Arc::new(release),
            &damaged,
            Arc::new(AtomicBool::new(false)),
            |_| {},
            test_support::http_client(),
        ))
        .unwrap()
        .unwrap();
    check(&root, &files, "1");
}

#[test]
fn locked_file_rolls_back_with_a_readable_error() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = Directory::new();
    let (mut release, files) = package(
        "2",
        &[("a.bin", b"new".to_vec()), ("b.bin", b"new".to_vec())],
    );
    fs::write(root.join("a.bin"), b"old").unwrap();
    fs::write(root.join("b.bin"), b"old").unwrap();
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(root.join("b.bin"))
        .unwrap();
    let payload = files.clone();
    let server = Server::new(move |request, _| reply(request, &payload));
    release.base = server.url.join("/").unwrap();
    let error = update::runtime()
        .unwrap()
        .block_on(update::execute(
            &root,
            Arc::new(release),
            &HashSet::new(),
            Arc::new(AtomicBool::new(false)),
            |_| {},
            test_support::http_client(),
        ))
        .unwrap_err();
    assert!(
        storage::message(&error).contains("file is in use"),
        "{error:#}"
    );
    drop(held);
    assert_eq!(fs::read(root.join("a.bin")).unwrap(), b"old");
    assert_eq!(fs::read(root.join("b.bin")).unwrap(), b"old");
    assert!(!install::pending(&root));
    let requests = server.requests.lock().unwrap().len();
    let (_, pending) = update::restore(&root).unwrap();
    let pending = pending.unwrap();
    update::runtime()
        .unwrap()
        .block_on(update::execute(
            &root,
            pending.release,
            &pending.damaged,
            Arc::new(AtomicBool::new(false)),
            |_| {},
            test_support::http_client(),
        ))
        .unwrap()
        .unwrap();
    check(&root, &files, "2");
    assert_eq!(server.requests.lock().unwrap().len(), requests);
}

#[test]
fn permission_error_keeps_a_resumable_job() {
    let root = Directory::new();
    let (mut release, files) = package("1", &[("data.bin", b"good".to_vec())]);
    let stage = download::part_path(&root, &release.manifest.files[0]).unwrap();
    fs::create_dir_all(stage.parent().unwrap()).unwrap();
    fs::write(&stage, b"go").unwrap();
    let original_permissions = fs::metadata(&stage).unwrap().permissions();
    let mut read_only = original_permissions.clone();
    read_only.set_readonly(true);
    fs::set_permissions(&stage, read_only).unwrap();
    let payload = files.clone();
    let server = Server::new(move |request, _| reply(request, &payload));
    release.base = server.url.join("/").unwrap();
    let result = update::runtime().unwrap().block_on(update::execute(
        &root,
        Arc::new(release),
        &HashSet::new(),
        Arc::new(AtomicBool::new(false)),
        |_| {},
        test_support::http_client(),
    ));
    fs::set_permissions(&stage, original_permissions).unwrap();
    let error = result.unwrap_err();
    assert!(
        storage::message(&error).contains("access denied"),
        "{error:#}"
    );
    assert!(state::pending(&root).unwrap().is_some());
    assert!(!root.join("data.bin").exists());
    assert_eq!(fs::read(stage).unwrap(), b"go");
    let (_, pending) = update::restore(&root).unwrap();
    let pending = pending.unwrap();
    update::runtime()
        .unwrap()
        .block_on(update::execute(
            &root,
            pending.release,
            &pending.damaged,
            Arc::new(AtomicBool::new(false)),
            |_| {},
            test_support::http_client(),
        ))
        .unwrap()
        .unwrap();
    check(&root, &files, "1");
}

#[test]
fn insufficient_space_blocks_the_job_before_any_download() {
    let root = Directory::new();
    let server = Server::new(|_, _| {
        test_support::response("500 Unexpected Request", "Content-Length: 0\r\n", b"")
    });
    let mut release = test_support::release(
        "1",
        vec![crate::manifest::Entry {
            path: "large.bin".into(),
            size: (u64::MAX / 4).to_string(),
            hash: "0".into(),
        }],
    );
    release.base = server.url.join("/").unwrap();
    let result = update::runtime().unwrap().block_on(update::execute(
        &root,
        Arc::new(release),
        &HashSet::new(),
        Arc::new(AtomicBool::new(false)),
        |_| {},
        test_support::http_client(),
    ));
    assert!(storage::message(&result.unwrap_err()).contains("not enough disk space"));
    assert!(server.requests.lock().unwrap().is_empty());
    assert!(state::pending(&root).unwrap().is_none());
    assert!(!root.join("large.bin").exists());
}

use super::*;
use crate::test_support::{self, Directory, Server};
use std::sync::OnceLock;

fn manifest(bytes: &[u8]) -> serde_json::Value {
    let mut version = Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
    version.patch += 1;
    let mut hash = Sha256::new().unwrap();
    hash.update(bytes).unwrap();
    serde_json::json!({
        "version": version.to_string(), "target": "x86_64-pc-windows-msvc",
        "size": bytes.len(), "sha256": crypto::hex(&hash.finish().unwrap()),
        "url": asset_url(&version, ASSET),
    })
}

fn signed(value: &serde_json::Value) -> (Signed, [u8; 64]) {
    let manifest = value.to_string();
    let (key, signature) = crypto::test_signature(manifest.as_bytes());
    (
        Signed {
            manifest,
            signature: crypto::hex(&signature),
        },
        key,
    )
}

#[test]
fn rejects_changed_manifests_and_untrusted_keys() {
    let (mut envelope, key) = signed(&manifest(b"launcher"));
    assert!(envelope.verify_with(&key).is_ok());
    assert!(envelope.verify().is_err());
    envelope.manifest.push(' ');
    assert!(envelope.verify_with(&key).is_err());
}

#[test]
fn rejects_signed_updates_for_other_targets_or_download_locations() {
    for (name, value) in [
        ("target", serde_json::json!("aarch64-pc-windows-msvc")),
        ("url", serde_json::json!("https://example.com/launcher.exe")),
        ("size", serde_json::json!(LIMIT + 1)),
        ("sha256", serde_json::json!("invalid")),
    ] {
        let mut body = manifest(b"launcher");
        body[name] = value;
        let (signed, key) = signed(&body);
        assert!(signed.verify_with(&key).is_err(), "{name}");
    }
}

fn staged(root: &Path) -> (Plan, Available, PathBuf) {
    let target = root.join("launcher.exe");
    fs::write(&target, b"old launcher").unwrap();
    let directory = checked_directory(&target).unwrap();
    fs::write(directory.join("download.exe"), b"new launcher").unwrap();
    let (signed, key) = signed(&manifest(b"new launcher"));
    let update = signed.verify_with(&key).unwrap();
    (
        Plan {
            target,
            parent: std::process::id(),
            previous_hash: hash_file(&root.join("launcher.exe")).unwrap(),
            signed,
        },
        update,
        directory,
    )
}

#[test]
fn atomically_replaces_the_launcher_and_keeps_a_backup() {
    let root = Directory::new();
    let (plan, update, directory) = staged(&root);
    commit(&plan, &directory, &update, || {
        assert_eq!(fs::read(&plan.target)?, b"new launcher");
        Ok(())
    })
    .unwrap();
    assert_eq!(
        fs::read(directory.join("previous.exe")).unwrap(),
        b"old launcher"
    );
}

#[test]
fn restores_the_previous_launcher_if_startup_fails() {
    let root = Directory::new();
    let (plan, update, directory) = staged(&root);
    assert!(commit(&plan, &directory, &update, || bail!("startup failed")).is_err());
    assert_eq!(fs::read(plan.target).unwrap(), b"old launcher");
}

#[test]
fn recovers_a_missing_destination_from_a_verified_backup() {
    let root = Directory::new();
    let (plan, _, directory) = staged(&root);
    fs::rename(&plan.target, directory.join("previous.exe")).unwrap();
    assert!(recover_original(&plan, &directory).unwrap());
    assert_eq!(fs::read(plan.target).unwrap(), b"old launcher");
}

#[test]
fn refuses_a_changed_download_or_destination() {
    for tamper_download in [true, false] {
        let root = Directory::new();
        let (plan, update, directory) = staged(&root);
        let path = if tamper_download {
            directory.join("download.exe")
        } else {
            plan.target.clone()
        };
        fs::write(&path, b"tampered exe").unwrap();
        assert!(commit(&plan, &directory, &update, || panic!("must not start")).is_err());
        let expected = if tamper_download {
            b"old launcher"
        } else {
            b"tampered exe"
        };
        assert_eq!(fs::read(plan.target).unwrap(), expected);
    }
}

#[test]
fn a_locked_launcher_can_be_retried_without_losing_the_download() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = Directory::new();
    let (plan, update, directory) = staged(&root);
    let locked = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&plan.target)
        .unwrap();
    assert!(commit(&plan, &directory, &update, || Ok(())).is_err());
    assert_eq!(fs::read(&plan.target).unwrap(), b"old launcher");
    drop(locked);
    commit(&plan, &directory, &update, || Ok(())).unwrap();
}

#[tokio::test]
async fn verifies_the_download_while_streaming_and_rejects_corruption() {
    for corrupt in [false, true] {
        let root = Directory::new();
        let data = if corrupt {
            b"bad launcher"
        } else {
            b"new launcher"
        };
        let server = Server::new(move |_, _| {
            test_support::response("200 OK", "Content-Length: 12\r\n", data)
        });
        let (signed, key) = signed(&manifest(b"new launcher"));
        let mut update = signed.verify_with(&key).unwrap();
        update.url = server.url.to_string();
        let path = root.join("download.exe");
        let result = download(
            &test_support::http_client(),
            &update,
            &path,
            &AtomicBool::new(false),
            &|_, _| {},
        )
        .await;
        assert_eq!(result.is_err(), corrupt);
        if !corrupt {
            assert_eq!(fs::read(path).unwrap(), b"new launcher");
        }
    }
}

#[test]
#[ignore = "requires a signed release fixture produced by the PowerShell signing script"]
fn accepts_powershell_release_signature() {
    let path = std::env::var_os("LAUNCHER_UPDATE_FIXTURE").expect("set LAUNCHER_UPDATE_FIXTURE");
    let signed: Signed = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let update = signed.verify().unwrap();
    assert_eq!(update.version.to_string(), env!("CARGO_PKG_VERSION"));
    assert_eq!(
        hash_file(Path::new("target/release/better-azupro-launcher.exe")).unwrap(),
        update.sha256
    );
}

fn fixture() -> &'static Path {
    static FIXTURE: OnceLock<PathBuf> = OnceLock::new();
    FIXTURE.get_or_init(|| {
        let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
        let source = folder.join(format!("launcher-fixture-{}.rs", std::process::id()));
        let exe = source.with_extension("exe");
        fs::write(&source, r#"
fn main() {
    use std::{env, fs, path::PathBuf, thread, time::{Duration, Instant}};
    if env::var_os("AZUPRO_FIXTURE_CRASH").is_some() { std::process::exit(1); }
    let directory = PathBuf::from(env::args_os().nth(2).unwrap());
    fs::write(directory.join("started"), format!("{}\n{}", env::var("AZUPRO_FIXTURE_VERSION").unwrap(), std::process::id())).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !directory.join("fixture.stop").exists() && Instant::now() < deadline { thread::sleep(Duration::from_millis(20)); }
    fs::write(directory.join("fixture.exited"), b"done").unwrap();
}
"#).unwrap();
        let output = Command::new("rustc").args(["--edition=2024", "--crate-name", "launcher_fixture"])
            .arg(&source).arg("-o").arg(&exe).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        exe
    })
}

#[test]
#[ignore = "isolated subprocess used by launcher replacement tests"]
#[allow(
    clippy::zombie_processes,
    reason = "the helper outlives this parent; the outer test waits for it"
)]
fn process_worker() {
    let root = PathBuf::from(std::env::var_os("AZUPRO_LAUNCHER_TEST_ROOT").unwrap());
    let target = root.join("launcher.exe").canonicalize().unwrap();
    let directory = checked_directory(&target).unwrap();
    if std::env::var("AZUPRO_LAUNCHER_TEST_MODE").unwrap() == "parent" {
        let _guard = lock(&directory).unwrap();
        let data = fs::read(std::env::var_os("AZUPRO_LAUNCHER_TEST_FIXTURE").unwrap()).unwrap();
        let body = manifest(&data);
        let version = body["version"].as_str().unwrap();
        let (signed, key) = signed(&body);
        fs::write(directory.join("test.pub"), key).unwrap();
        fs::write(directory.join("download.exe"), data).unwrap();
        let plan = Plan {
            target: target.clone(),
            parent: std::process::id(),
            previous_hash: hash_file(&target).unwrap(),
            signed,
        };
        crate::storage::write_json(&directory.join("plan.json"), &plan).unwrap();
        let helper = directory.join("helper.exe");
        fs::copy(&target, &helper).unwrap();
        let mut child = command(&helper)
            .args([
                "--exact",
                "launcher_update::tests::process_worker",
                "--ignored",
                "--nocapture",
            ])
            .env("AZUPRO_LAUNCHER_TEST_MODE", "helper")
            .env("AZUPRO_FIXTURE_VERSION", version)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !directory.join("helper.ready").exists() {
            assert!(child.try_wait().unwrap().is_none(), "helper exited");
            assert!(Instant::now() < deadline, "helper handshake timed out");
            thread::sleep(Duration::from_millis(20));
        }
    } else {
        fs::write(directory.join("test.pid"), std::process::id().to_string()).unwrap();
        let key = fs::read(directory.join("test.pub"))
            .unwrap()
            .try_into()
            .unwrap();
        let result = apply_with_key(&directory.join("plan.json"), &key);
        fs::write(
            directory.join("test.done"),
            match result {
                Ok(()) => "ok".into(),
                Err(error) => format!("{error:#}"),
            },
        )
        .unwrap();
    }
}

fn process_scenario(crash: bool) {
    let root = Directory::new();
    let target = root.join("launcher.exe");
    fs::copy(std::env::current_exe().unwrap(), &target).unwrap();
    let old_hash = hash_file(&target).unwrap();
    let mut parent_command = command(&target);
    parent_command
        .args([
            "--exact",
            "launcher_update::tests::process_worker",
            "--ignored",
            "--nocapture",
        ])
        .env("AZUPRO_LAUNCHER_TEST_ROOT", &*root)
        .env("AZUPRO_LAUNCHER_TEST_MODE", "parent")
        .env("AZUPRO_LAUNCHER_TEST_FIXTURE", fixture());
    if crash {
        parent_command.env("AZUPRO_FIXTURE_CRASH", "1");
    }
    let mut parent = parent_command.spawn().unwrap();
    let directory = root.join(DIRECTORY);
    let deadline = Instant::now() + Duration::from_secs(25);
    while !directory.join("test.done").exists() {
        if let Some(status) = parent.try_wait().unwrap() {
            assert!(status.success(), "parent failed");
        }
        assert!(Instant::now() < deadline, "updater timed out");
        thread::sleep(Duration::from_millis(25));
    }
    let result = fs::read_to_string(directory.join("test.done")).unwrap();
    let pid = fs::read_to_string(directory.join("test.pid"))
        .unwrap()
        .parse()
        .unwrap();
    if let Ok(helper) = Parent::open(pid) {
        helper.wait().unwrap();
    }
    if crash {
        assert!(result.contains("could not start"), "{result}");
        assert_eq!(hash_file(&target).unwrap(), old_hash);
    } else {
        assert_eq!(result, "ok");
        assert_eq!(hash_file(&target).unwrap(), hash_file(fixture()).unwrap());
        assert_eq!(
            hash_file(&directory.join("previous.exe")).unwrap(),
            old_hash
        );
        fs::write(directory.join("fixture.stop"), b"stop").unwrap();
        while !directory.join("fixture.exited").exists() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        }
    }
    assert!(parent.wait().unwrap().success());
}

#[test]
fn replaces_a_running_launcher_after_its_process_exits() {
    process_scenario(false);
}

#[test]
fn a_crashing_new_process_restores_the_previous_executable() {
    process_scenario(true);
}

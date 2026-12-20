use crate::{
    crc64::Crc64,
    manifest::{Entry, checked_path},
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, StatusCode, Url, header};
use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    fs::{self, OpenOptions},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter},
};

#[derive(Default)]
pub struct Transfer {
    pub network: AtomicU64,
    pub bytes: AtomicU64,
    pub completed: AtomicUsize,
    pub current: Mutex<String>,
    preferred_cdn: AtomicUsize,
}

impl Transfer {
    fn failover(&self, failed: usize, count: usize) {
        if count > 1 {
            let _ = self.preferred_cdn.compare_exchange(
                failed,
                (failed + 1) % count,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
    }
}

pub async fn interrupt<F: Future>(cancel: &AtomicBool, future: F) -> Result<F::Output> {
    tokio::select! {
        result = future => Ok(result),
        _ = async {
            while !cancel.load(Ordering::Relaxed) { tokio::time::sleep(Duration::from_millis(100)).await; }
        } => bail!("download stopped"),
    }
}

pub fn part_path(root: &Path, entry: &Entry) -> Result<PathBuf> {
    checked_path(
        root,
        &format!(
            ".better-azupro/staging/{}.{}-{}.part",
            entry.path.trim_start_matches('/'),
            entry.hash()?,
            entry.size()?
        ),
    )
}

pub async fn file(
    client: &Client,
    urls: &[Url],
    root: &Path,
    entry: &Entry,
    cancel: &AtomicBool,
    progress: &Arc<Transfer>,
) -> Result<()> {
    ensure!(!urls.is_empty(), "no resource URLs");
    let path = part_path(root, entry)?;
    fs::create_dir_all(path.parent().context("invalid staging path")?).await?;
    ensure!(path == part_path(root, entry)?, "staging path changed");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .await?;
    let size = entry.size()?;
    let expected_hash = entry.hash()?;
    let mut offset = file.metadata().await?.len();
    if offset > size {
        file.set_len(0).await?;
        offset = 0;
    }
    let mut crc = Crc64::new();
    // only a prefix left by an earlier process needs to be read; retries keep the crc in memory.
    if offset > 0 {
        let mut remaining = offset;
        let mut buffer = vec![0; offset.min(256 * 1024) as usize];
        while remaining > 0 {
            let count = remaining.min(buffer.len() as u64) as usize;
            interrupt(cancel, file.read_exact(&mut buffer[..count])).await??;
            crc.update(&buffer[..count]);
            remaining -= count as u64;
            progress.bytes.fetch_add(count as u64, Ordering::Relaxed);
        }
    }
    file.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut file = BufWriter::with_capacity(256 * 1024, file);
    *progress.current.lock().unwrap() = entry.path.clone();
    let mut validator = None;
    let first_cdn = progress.preferred_cdn.load(Ordering::Relaxed) % urls.len();
    for attempt in 0..4 {
        if offset == size && crc.clone().finish() == expected_hash {
            file.flush().await?;
            file.get_ref().sync_all().await?;
            progress.completed.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        if offset == size {
            reset(&mut file, &mut offset, &mut crc, progress).await?;
        }
        if attempt > 0 {
            interrupt(
                cancel,
                tokio::time::sleep(Duration::from_millis(500 << (attempt - 1))),
            )
            .await?;
        }
        let cdn = (first_cdn + attempt) % urls.len();
        let mut request = client
            .get(urls[cdn].clone())
            .header(header::ACCEPT_ENCODING, "identity");
        if offset > 0 {
            request = request.header(header::RANGE, format!("bytes={offset}-"));
            if let Some(etag) = &validator {
                request = request.header(header::IF_RANGE, etag);
            }
        }
        let response = interrupt(cancel, request.send()).await?;
        let mut response = match response {
            Ok(response) => response,
            Err(error) => {
                crate::diagnostics::record(
                    "download retry",
                    &format!(
                        "{} at byte {offset}, attempt {}: {error}",
                        entry.path,
                        attempt + 1
                    ),
                );
                progress.failover(cdn, urls.len());
                if attempt == 3 {
                    return Err(error.into());
                }
                continue;
            }
        };
        if !response.status().is_success() {
            crate::diagnostics::http("download", response.url(), response.status());
            crate::diagnostics::record(
                "download retry",
                &format!("{} at byte {offset}, attempt {}", entry.path, attempt + 1),
            );
        }
        if response.status() == StatusCode::RANGE_NOT_SATISFIABLE {
            reset(&mut file, &mut offset, &mut crc, progress).await?;
            continue;
        }
        if (response.status().is_server_error()
            || response.status() == StatusCode::TOO_MANY_REQUESTS)
            && attempt < 3
        {
            progress.failover(cdn, urls.len());
            continue;
        }
        response.error_for_status_ref()?;
        let response_size = match response.status() {
            StatusCode::OK => {
                if offset > 0 {
                    reset(&mut file, &mut offset, &mut crc, progress).await?;
                }
                size
            }
            StatusCode::PARTIAL_CONTENT => {
                let range = response
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .context("missing content-range")?
                    .to_str()?;
                content_range(range, offset, size)?
            }
            status => bail!("unexpected CDN response: {status}"),
        };
        ensure!(
            response
                .headers()
                .get(header::CONTENT_ENCODING)
                .is_none_or(|encoding| encoding == "identity"),
            "CDN returned encoded resource bytes"
        );
        if let Some(length) = response.content_length() {
            ensure!(length == response_size, "unexpected response length");
        }
        validator = response
            .headers()
            .get(header::ETAG)
            .and_then(|etag| etag.to_str().ok())
            .filter(|etag| !etag.starts_with("W/"))
            .map(str::to_owned);
        let start = offset;
        let mut network_error = None;
        loop {
            let chunk = match interrupt(cancel, response.chunk()).await {
                Ok(Ok(Some(chunk))) => chunk,
                Ok(Ok(None)) => break,
                Ok(Err(error)) => {
                    crate::diagnostics::record(
                        "download interrupted",
                        &format!("{} at byte {offset}: {error}", entry.path),
                    );
                    network_error = Some(error.into());
                    break;
                }
                Err(error) => {
                    file.flush().await?;
                    return Err(error);
                }
            };
            ensure!(
                offset - start + chunk.len() as u64 <= response_size,
                "CDN sent too many bytes"
            );
            progress
                .network
                .fetch_add(chunk.len() as u64, Ordering::Relaxed);
            file.write_all(&chunk).await?;
            crc.update(&chunk);
            offset += chunk.len() as u64;
            progress
                .bytes
                .fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        file.flush().await?;
        if offset == size && crc.clone().finish() == expected_hash {
            file.get_ref().sync_all().await?;
            let _ = progress.preferred_cdn.compare_exchange(
                first_cdn,
                cdn,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
            progress.completed.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        if offset == size {
            crate::diagnostics::record("crc64 mismatch", &entry.path);
            reset(&mut file, &mut offset, &mut crc, progress).await?;
            validator = None;
            if attempt == 3 {
                bail!("crc64 mismatch: {}", entry.path);
            }
        } else if attempt == 3 {
            return Err(network_error
                .unwrap_or_else(|| anyhow::anyhow!("incomplete download: {}", entry.path)));
        }
    }
    bail!("could not download {} after 4 attempts", entry.path)
}

async fn reset(
    file: &mut BufWriter<tokio::fs::File>,
    offset: &mut u64,
    crc: &mut Crc64,
    progress: &Transfer,
) -> Result<()> {
    file.flush().await?;
    file.get_mut().set_len(0).await?;
    file.seek(std::io::SeekFrom::Start(0)).await?;
    progress.bytes.fetch_sub(*offset, Ordering::Relaxed);
    *offset = 0;
    *crc = Crc64::new();
    Ok(())
}

fn content_range(value: &str, offset: u64, size: u64) -> Result<u64> {
    let (range, total) = value
        .strip_prefix("bytes ")
        .and_then(|value| value.split_once('/'))
        .context("invalid content-range")?;
    let (start, end) = range.split_once('-').context("invalid content-range")?;
    let (start, end, total): (u64, u64, u64) = (start.parse()?, end.parse()?, total.parse()?);
    ensure!(
        start == offset && total == size && start <= end && end < total,
        "CDN returned a different byte range"
    );
    Ok(end - start + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_resumed_ranges() {
        assert_eq!(content_range("bytes 4-8/9", 4, 9).unwrap(), 5);
        for range in ["bytes 0-8/9", "bytes 4-8/10", "bytes 4-9/9", "bytes */9"] {
            assert!(content_range(range, 4, 9).is_err(), "{range}");
        }
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use crate::test_support::{Directory, Server, response};

    fn entry() -> Entry {
        Entry {
            path: "/data/file.r".into(),
            size: "9".into(),
            hash: "11051210869376104954".into(),
        }
    }

    fn stage(root: &Path, bytes: &[u8]) {
        let path = part_path(root, &entry()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[tokio::test]
    async fn resumes_a_dropped_connection() {
        use std::io::Write;
        let root = Directory::new();
        let progress = Arc::new(Transfer::default());
        let received = progress.clone();
        let server = Server::stream(move |request, count, stream| {
            if count == 1 {
                stream
                    .write_all(&response(
                        "200 OK",
                        "Content-Length: 9\r\nETag: \"release-1\"\r\n",
                        b"1234",
                    ))
                    .unwrap();
                crate::test_support::wait_for_bytes(&received, 4);
            } else {
                assert!(request.contains("range: bytes=4-"), "{request}");
                assert!(request.contains("if-range: \"release-1\""));
                stream
                    .write_all(&response(
                        "206 Partial Content",
                        "Content-Length: 5\r\nContent-Range: bytes 4-8/9\r\n",
                        b"56789",
                    ))
                    .unwrap();
            }
        });
        file(
            &crate::test_support::http_client(),
            std::slice::from_ref(&server.url),
            &root,
            &entry(),
            &AtomicBool::new(false),
            &progress,
        )
        .await
        .unwrap_or_else(|error| {
            panic!(
                "{error:#}; requests: {:?}; bytes: {}",
                server.requests.lock().unwrap(),
                progress.bytes.load(Ordering::Relaxed)
            )
        });
        assert_eq!(
            std::fs::read(part_path(&root, &entry()).unwrap()).unwrap(),
            b"123456789"
        );
        assert_eq!(progress.bytes.load(Ordering::Relaxed), 9);
        assert_eq!(server.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn restarts_when_the_server_ignores_range() {
        let root = Directory::new();
        stage(&root, b"1234");
        let server = Server::new(|request, _| {
            assert!(request.contains("range: bytes=4-"), "{request}");
            response("200 OK", "Content-Length: 9\r\n", b"123456789")
        });
        let progress = Arc::new(Transfer::default());
        file(
            &crate::test_support::http_client(),
            std::slice::from_ref(&server.url),
            &root,
            &entry(),
            &AtomicBool::new(false),
            &progress,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(part_path(&root, &entry()).unwrap()).unwrap(),
            b"123456789"
        );
        assert_eq!(progress.bytes.load(Ordering::Relaxed), 9);
    }

    #[tokio::test]
    async fn rejects_a_different_content_range_without_appending() {
        let root = Directory::new();
        stage(&root, b"1234");
        let server = Server::new(|_, _| {
            response(
                "206 Partial Content",
                "Content-Length: 9\r\nContent-Range: bytes 0-8/9\r\n",
                b"123456789",
            )
        });
        assert!(
            file(
                &crate::test_support::http_client(),
                std::slice::from_ref(&server.url),
                &root,
                &entry(),
                &AtomicBool::new(false),
                &Arc::new(Transfer::default())
            )
            .await
            .is_err()
        );
        assert_eq!(
            std::fs::read(part_path(&root, &entry()).unwrap()).unwrap(),
            b"1234"
        );
    }

    #[tokio::test]
    async fn rejects_bad_crc_without_touching_the_game() {
        let root = Directory::new();
        std::fs::write(root.join("original.bin"), b"original").unwrap();
        let server = Server::new(|_, _| response("200 OK", "Content-Length: 9\r\n", b"xxxxxxxxx"));
        assert!(
            file(
                &crate::test_support::http_client(),
                std::slice::from_ref(&server.url),
                &root,
                &entry(),
                &AtomicBool::new(false),
                &Arc::new(Transfer::default())
            )
            .await
            .is_err()
        );
        assert_eq!(
            std::fs::read(root.join("original.bin")).unwrap(),
            b"original"
        );
        assert_eq!(
            std::fs::metadata(part_path(&root, &entry()).unwrap())
                .unwrap()
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn keeps_partial_bytes_when_paused() {
        use std::io::Write;
        let root = Directory::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Transfer::default());
        let received = progress.clone();
        let server = Server::stream(move |_, _, stream| {
            stream
                .write_all(&response("200 OK", "Content-Length: 9\r\n", b"1234"))
                .unwrap();
            crate::test_support::wait_for_bytes(&received, 4);
        });
        let stop = cancel.clone();
        let bytes = progress.clone();
        let pause = async move {
            tokio::time::timeout(Duration::from_secs(10), async {
                while bytes.bytes.load(Ordering::Relaxed) < 4 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            stop.store(true, Ordering::Relaxed);
        };
        let client = crate::test_support::http_client();
        let entry = entry();
        let (result, _) = tokio::join!(
            file(
                &client,
                std::slice::from_ref(&server.url),
                &root,
                &entry,
                &cancel,
                &progress
            ),
            pause
        );
        assert!(result.is_err());
        assert_eq!(
            std::fs::read(part_path(&root, &entry).unwrap()).unwrap(),
            b"1234"
        );
    }

    #[tokio::test]
    async fn resets_a_rejected_range() {
        let root = Directory::new();
        stage(&root, b"1234");
        let server = Server::new(|request, count| {
            if count == 1 {
                response("416 Range Not Satisfiable", "Content-Length: 0\r\n", b"")
            } else {
                assert!(!request.contains("range:"));
                response("200 OK", "Content-Length: 9\r\n", b"123456789")
            }
        });
        file(
            &crate::test_support::http_client(),
            std::slice::from_ref(&server.url),
            &root,
            &entry(),
            &AtomicBool::new(false),
            &Arc::new(Transfer::default()),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(part_path(&root, &entry()).unwrap()).unwrap(),
            b"123456789"
        );
    }
    #[tokio::test]
    async fn switches_to_the_backup_cdn() {
        let root = Directory::new();
        let primary =
            Server::new(|_, _| response("503 Service Unavailable", "Content-Length: 0\r\n", b""));
        let backup = Server::new(|_, _| response("200 OK", "Content-Length: 9\r\n", b"123456789"));
        let urls = [primary.url.clone(), backup.url.clone()];
        let client = crate::test_support::http_client();
        let progress = Arc::new(Transfer::default());
        file(
            &client,
            &urls,
            &root,
            &entry(),
            &AtomicBool::new(false),
            &progress,
        )
        .await
        .unwrap();
        assert_eq!(progress.preferred_cdn.load(Ordering::Relaxed), 1);
        let mut next = entry();
        next.path = "/data/next.r".into();
        file(
            &client,
            &urls,
            &root,
            &next,
            &AtomicBool::new(false),
            &progress,
        )
        .await
        .unwrap();
        assert!(backup.requests.lock().unwrap().len() >= 2);
        assert_eq!(
            std::fs::read(part_path(&root, &entry()).unwrap()).unwrap(),
            b"123456789"
        );
    }
}

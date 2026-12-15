use std::{
    ops::Deref,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub struct Directory(PathBuf);

impl Directory {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "azupro-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Deref for Directory {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Server {
    pub url: reqwest::Url,
    pub requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    pub fn new(reply: impl Fn(&str, usize) -> Vec<u8> + Send + Sync + 'static) -> Self {
        Self::stream(move |request, count, stream| {
            use std::io::Write;
            stream.write_all(&reply(request, count)).unwrap();
        })
    }

    pub fn stream(
        reply: impl Fn(&str, usize, &mut std::net::TcpStream) + Send + Sync + 'static,
    ) -> Self {
        use std::{
            io::Read,
            net::TcpListener,
            sync::{Arc, Mutex, atomic::AtomicBool},
            time::Duration,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = reqwest::Url::parse(&format!("http://{}/file", listener.local_addr().unwrap()))
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let worker_stop = stop.clone();
        let worker_requests = requests.clone();
        let reply = Arc::new(reply);
        let thread = std::thread::spawn(move || {
            let mut connections = Vec::new();
            while !worker_stop.load(Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(_) => break,
                };
                let worker_requests = worker_requests.clone();
                let reply = reply.clone();
                connections.push(std::thread::spawn(move || {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                        let mut byte = [0];
                        if stream.read_exact(&mut byte).is_err() {
                            break;
                        }
                        request.push(byte[0]);
                    }
                    if !request.starts_with(b"GET ") || !request.ends_with(b"\r\n\r\n") {
                        return;
                    }
                    let request = String::from_utf8_lossy(&request).to_lowercase();
                    let count = {
                        let mut requests = worker_requests.lock().unwrap();
                        requests.push(request.clone());
                        requests.len()
                    };
                    reply(&request, count, &mut stream);
                }));
            }
            for connection in connections {
                let _ = connection.join();
            }
        });
        Self {
            url,
            requests,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn response(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut reply = format!("HTTP/1.1 {status}\r\nConnection: close\r\n{headers}\r\n").into_bytes();
    reply.extend_from_slice(body);
    reply
}

pub fn wait_for_bytes(progress: &crate::download::Transfer, count: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while progress.bytes.load(Ordering::Relaxed) < count {
        assert!(
            std::time::Instant::now() < deadline,
            "client did not consume the response prefix"
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .pool_max_idle_per_host(0)
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap()
}

pub fn entry(path: &str, bytes: &[u8]) -> crate::manifest::Entry {
    let mut crc = crate::crc64::Crc64::new();
    crc.update(bytes);
    crate::manifest::Entry {
        path: path.into(),
        size: bytes.len().to_string(),
        hash: crc.finish().to_string(),
    }
}

pub fn release(version: &str, files: Vec<crate::manifest::Entry>) -> crate::api::Release {
    crate::api::Release {
        manifest: crate::manifest::Manifest {
            name: "AZUPRO_JP".into(),
            version: version.into(),
            files,
        },
        base: reqwest::Url::parse("https://fixture.yo-star.com/game/").unwrap(),
        backup: None,
    }
}

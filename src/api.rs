use crate::manifest::{Entry, Manifest, relative_path};
use anyhow::{Context, Result, ensure};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize)]
pub struct Release {
    pub manifest: Manifest,
    pub base: Url,
    pub backup: Option<Url>,
}

#[derive(Deserialize)]
struct RemoteManifest {
    source: String,
    file: Vec<Entry>,
}

pub fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("BetterAZUPROLauncher/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 || official_url(attempt.url()).is_err() {
                attempt.error("redirect outside the official CDN")
            } else {
                attempt.follow()
            }
        }))
        .build()?)
}

pub fn official_url(url: &Url) -> Result<()> {
    let host = url.host_str().unwrap_or_default();
    ensure!(
        url.scheme() == "https"
            && host.ends_with(".yo-star.com")
            && url.username().is_empty()
            && url.password().is_none()
            && url.port_or_known_default() == Some(443),
        "use an https URL from the official yo-star CDN"
    );
    Ok(())
}

const API: &str = "https://api-launcher-jp.yo-star.com";
const PROTOCOL_VERSION: &str = "1.8.1";
const CLIENT_SALT: &str = "DE7108E9B2842FD460F4777702727869";

#[derive(Deserialize)]
struct Envelope {
    code: u32,
    data: serde_json::Value,
    #[serde(default)]
    msg: String,
}

#[derive(Deserialize)]
struct GameConfig {
    game_latest_version: String,
    game_latest_file_path: String,
}

#[derive(Deserialize)]
struct CdnConfig {
    primary_cdn: String,
    back_up_cdn: String,
}

#[derive(Deserialize)]
struct ManifestAddress {
    url: String,
}

fn authorization(timestamp: u64) -> String {
    let head = serde_json::json!({"game_tag": "AZUPRO_JP", "time": timestamp, "version": PROTOCOL_VERSION});
    let sign = format!("{:x}", md5::compute(format!("{head}{CLIENT_SALT}")));
    serde_json::json!({"head": head, "sign": sign}).to_string()
}

async fn request<T: DeserializeOwned>(
    client: &Client,
    route: &str,
    query: &[(&str, &str)],
) -> Result<T> {
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let response = client
        .get(format!("{API}{route}"))
        .timeout(Duration::from_secs(30))
        .query(query)
        .header(reqwest::header::AUTHORIZATION, authorization(timestamp))
        .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/json;charset=UTF-8",
        )
        .send()
        .await?;
    crate::diagnostics::http("api", response.url(), response.status());
    let response = response.error_for_status()?;
    let bytes = read_response(response, 2 * 1024 * 1024).await?;
    let envelope: Envelope = serde_json::from_slice(&bytes)?;
    ensure!(
        envelope.code == 200,
        "official API error {}: {}",
        envelope.code,
        envelope.msg
    );
    serde_json::from_value(envelope.data).context("unexpected official API response")
}

async fn read_response(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(bytes.len() + chunk.len() <= limit, "response is too large");
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub async fn latest(client: &Client) -> Result<Release> {
    let (game, cdn) = tokio::try_join!(
        request::<GameConfig>(client, "/api/launcher/game/config", &[]),
        request::<CdnConfig>(client, "/api/launcher/advanced/game/download/cdn", &[]),
    )?;
    let address: ManifestAddress = request(
        client,
        "/api/launcher/game/config/json",
        &[
            ("version", &game.game_latest_version),
            ("file_path", &game.game_latest_file_path),
        ],
    )
    .await?;
    let mut alternate = Url::parse(&address.url)?;
    let backup_origin = Url::parse(&cdn.back_up_cdn)?;
    alternate.set_host(backup_origin.host_str())?;
    let mut release = match fetch_manifest(client, &address.url, &game.game_latest_version).await {
        Ok(release) => release,
        Err(primary_error) => fetch_manifest(client, alternate.as_str(), &game.game_latest_version)
            .await
            .context(format!(
                "primary manifest request failed: {primary_error:#}"
            ))?,
    };
    let primary = Url::parse(&cdn.primary_cdn)?.join(release.base.path())?;
    let backup = Url::parse(&cdn.back_up_cdn)?.join(release.base.path())?;
    official_url(&primary)?;
    official_url(&backup)?;
    release.base = primary;
    if backup != release.base {
        release.backup = Some(backup);
    }
    Ok(release)
}

async fn fetch_manifest(client: &Client, address: &str, version: &str) -> Result<Release> {
    let mut url = Url::parse(address.trim()).context("invalid manifest URL")?;
    official_url(&url)?;
    url.query_pairs_mut().append_pair(
        "nocache",
        &SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_millis()
            .to_string(),
    );
    let response = client
        .get(url.clone())
        .timeout(Duration::from_secs(120))
        .header(reqwest::header::CACHE_CONTROL, "no-cache")
        .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
        .send()
        .await?;
    crate::diagnostics::http("manifest", response.url(), response.status());
    let response = response.error_for_status()?;
    let bytes = read_response(response, 32 * 1024 * 1024).await?;
    parse(&bytes, &url, version)
}

fn parse(bytes: &[u8], origin: &Url, version: &str) -> Result<Release> {
    let remote: RemoteManifest =
        serde_json::from_slice(bytes).context("invalid official manifest")?;
    let mut base = if remote.source.starts_with("https://") {
        Url::parse(&remote.source)?
    } else {
        relative_path(remote.source.trim_matches('/'))?;
        origin.join(&format!("/{}", remote.source.trim_matches('/')))?
    };
    official_url(&base)?;
    ensure!(
        base.query().is_none() && base.fragment().is_none(),
        "invalid resource base URL"
    );
    if !base.path().ends_with('/') {
        base.set_path(&format!("{}/", base.path()));
    }
    let manifest = Manifest {
        name: "AZUPRO_JP".into(),
        version: version.to_owned(),
        files: remote.file,
    };
    manifest.validate()?;
    Ok(Release {
        manifest,
        base,
        backup: None,
    })
}

impl Release {
    pub fn file_urls(&self, entry: &Entry) -> Result<Vec<Url>> {
        let mut urls = vec![self.file_url(&self.base, entry)?];
        if let Some(backup) = &self.backup {
            urls.push(self.file_url(backup, entry)?);
        }
        Ok(urls)
    }

    fn file_url(&self, base: &Url, entry: &Entry) -> Result<Url> {
        let path = relative_path(&entry.path)?;
        let mut url = base.clone();
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid CDN URL"))?;
        segments.pop_if_empty();
        for part in path.components() {
            segments.push(&part.as_os_str().to_string_lossy());
        }
        drop(segments);
        Ok(url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_official_file_manifest() {
        let origin =
            Url::parse("https://launcher-pkg-azupro-jp.yo-star.com/config/release.json").unwrap();
        let release = parse(br#"{"source":"AZUPRO_JP-1.0.2-game","file":[{"path":"/data/a b.r","hash":"0","size":"0"}]}"#, &origin, "1.0.2").unwrap();
        assert_eq!(release.manifest.version, "1.0.2");
        assert_eq!(
            release.file_urls(&release.manifest.files[0]).unwrap()[0].path(),
            "/AZUPRO_JP-1.0.2-game/data/a%20b.r"
        );
    }

    #[test]
    fn rejects_unofficial_sources() {
        for address in [
            "http://launcher-pkg-azupro-jp.yo-star.com/a",
            "https://yo-star.com.evil.test/a",
            "https://user@cdn.yo-star.com/a",
        ] {
            assert!(official_url(&Url::parse(address).unwrap()).is_err());
        }
    }
    #[test]
    fn matches_the_official_request_signature() {
        let header: serde_json::Value =
            serde_json::from_str(&authorization(1_700_000_000)).unwrap();
        assert_eq!(header["sign"], "4b0b8680109e8b584aeb58c6a6864be4");
        assert_eq!(header["head"]["game_tag"], "AZUPRO_JP");
    }

    #[tokio::test]
    #[ignore = "contacts the official update API and downloads one small game resource"]
    async fn downloads_a_real_official_resource() {
        let client = client().unwrap();
        let release = tokio::time::timeout(Duration::from_secs(150), latest(&client))
            .await
            .unwrap()
            .unwrap();
        let entry = release
            .manifest
            .files
            .iter()
            .find(|entry| {
                let size = entry.size().unwrap();
                size > 0 && size <= 1024
            })
            .unwrap();
        let root = crate::test_support::Directory::new();
        let progress = std::sync::Arc::new(crate::download::Transfer::default());
        let urls = release.file_urls(entry).unwrap();
        crate::download::file(
            &client,
            &urls,
            &root,
            entry,
            &std::sync::atomic::AtomicBool::new(false),
            &progress,
        )
        .await
        .unwrap();
        let file = std::fs::File::open(crate::download::part_path(&root, entry).unwrap()).unwrap();
        assert_eq!(
            crate::crc64::read(file, |_| Ok(())).unwrap(),
            entry.hash().unwrap()
        );
        println!(
            "official version {}, {} files; downloaded {} ({} bytes)",
            release.manifest.version,
            release.manifest.files.len(),
            entry.path,
            entry.size
        );
    }
}

//! Builds published as GitHub releases (`.github/workflows/release.yml`):
//! finding a newer Windows installer and downloading it. Calls are blocking
//! (ureq): run them on a blocking thread.

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const RELEASES: &str = "https://api.github.com/repos/FruitieX/oriel/releases?per_page=10";
const DOWNLOADS: &str = "https://github.com/FruitieX/oriel/releases/download/";
const INSTALLER_PREFIX: &str = "oriel-windows-x64-setup-";
/// Installers are around 50 MB; a runaway download stops here.
const MAX_SIZE: u64 = 500 * 1024 * 1024;

/// A published build with a Windows installer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Release {
    /// The number of commits on `main`, counting up with every build.
    pub build: u64,
    /// Its page on GitHub.
    pub page: String,
    installer: String,
    size: u64,
    sha256: String,
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    html_url: String,
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    size: u64,
    browser_download_url: String,
    /// "sha256:<hex>", computed by GitHub on upload.
    digest: Option<String>,
}

fn agent(body_timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .user_agent("oriel")
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(20)))
        .timeout_recv_body(Some(body_timeout))
        .build()
        .into()
}

/// The newest build with a Windows installer.
pub fn latest() -> Result<Release> {
    let releases: Vec<ApiRelease> = agent(Duration::from_secs(20))
        .get(RELEASES)
        .header("accept", "application/vnd.github+json")
        .call()
        .context("ask GitHub for the newest build")?
        .body_mut()
        .read_json()
        .context("read GitHub's answer")?;
    newest(releases).context("no published build has a Windows installer")
}

/// A build whose Windows half failed has no installer: skip those.
fn newest(releases: Vec<ApiRelease>) -> Option<Release> {
    releases
        .into_iter()
        .filter_map(|r| {
            // main-<build>-<commit>
            let build = r.tag_name.strip_prefix("main-")?.split('-').next()?;
            let asset = r.assets.into_iter().find(|a| {
                a.name.starts_with(INSTALLER_PREFIX)
                    && a.name.ends_with(".exe")
                    && a.browser_download_url.starts_with(DOWNLOADS)
            })?;
            Some(Release {
                build: build.parse().ok()?,
                page: r.html_url,
                installer: asset.browser_download_url,
                size: asset.size,
                sha256: asset.digest?.strip_prefix("sha256:")?.to_ascii_lowercase(),
            })
        })
        .max_by_key(|r| r.build)
}

/// A downloaded installer, checked against its published hash. On Windows
/// nothing can write to the file while this exists.
pub struct Installer {
    pub path: PathBuf,
    _lock: std::fs::File,
}

/// Download the installer into `dir`, which is emptied first. `progress` is
/// called with every new percentage.
pub fn download(release: &Release, dir: &Path, progress: impl FnMut(u8)) -> Result<Installer> {
    ensure!(release.size <= MAX_SIZE, "the installer is too large");
    clean(dir);
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(format!("oriel-setup-{}.exe", release.build));
    let mut response = agent(Duration::from_secs(30 * 60))
        .get(&release.installer)
        .call()
        .context("download the installer")?;
    let result = save(
        response.body_mut().as_reader(),
        &path,
        release.size,
        progress,
    )
    .and_then(|()| verify(&path, &release.sha256));
    match result {
        Ok(lock) => Ok(Installer { path, _lock: lock }),
        Err(e) => {
            clean(dir);
            Err(e)
        }
    }
}

/// Remove an earlier download.
pub fn clean(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

fn save(from: impl Read, path: &Path, size: u64, mut progress: impl FnMut(u8)) -> Result<()> {
    // One byte more shows a file that is too long.
    let mut from = from.take(size + 1);
    let mut file =
        std::fs::File::create(path).with_context(|| format!("create {}", path.display()))?;
    let mut buf = vec![0; 64 * 1024];
    let (mut done, mut shown) = (0u64, 0u8);
    loop {
        let n = from.read(&mut buf).context("download the installer")?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).context("save the installer")?;
        done += n as u64;
        let percent = (done * 100 / size.max(1)).min(100) as u8;
        if percent != shown {
            shown = percent;
            progress(percent);
        }
    }
    ensure!(done == size, "the download is incomplete");
    file.sync_all().context("save the installer")
}

/// Hash the file through a handle that keeps others from changing it, and
/// return the handle.
fn verify(path: &Path, sha256: &str) -> Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    let mut file = options.open(path).context("open the installer")?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = file.read(&mut buf).context("read the installer")?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    if hex::encode(hash.finalize()) != sha256 {
        bail!("the downloaded installer does not match its published checksum");
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, asset: &str, url: &str, digest: Option<&str>) -> ApiRelease {
        serde_json::from_value(serde_json::json!({
            "tag_name": tag,
            "html_url": format!("https://github.com/FruitieX/oriel/releases/tag/{tag}"),
            "assets": [
                { "name": "SHA256SUMS.txt", "size": 1, "browser_download_url": "x", "digest": null },
                { "name": asset, "size": 3, "browser_download_url": url, "digest": digest },
            ],
        }))
        .unwrap()
    }

    #[test]
    fn newest_build_with_an_installer() {
        let setup = "oriel-windows-x64-setup-main-1-abc.exe";
        let url = format!("{DOWNLOADS}x/{setup}");
        let digest = Some("sha256:AB");
        let found = newest(vec![
            // By number, not by order or as text.
            release("main-99-abc", setup, &url, digest),
            release("main-100-abc", setup, &url, digest),
            // Unusable: no installer, no checksum, elsewhere, another tag.
            release("main-104-abc", "oriel-android.apk", &url, digest),
            release("main-103-abc", setup, &url, None),
            release("main-102-abc", setup, "https://example.com/x.exe", digest),
            release("android-main-101-abc", setup, &url, digest),
        ])
        .unwrap();
        assert_eq!(found.build, 100);
        assert_eq!(found.sha256, "ab");
        assert_eq!(newest(Vec::new()), None);
    }

    #[test]
    fn checks_size_and_hash() {
        let dir = std::env::temp_dir().join(format!("oriel-release-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("setup.exe");
        let mut percents = Vec::new();
        save(&b"abc"[..], &path, 3, |p| percents.push(p)).unwrap();
        assert_eq!(percents, [100]);
        let sha = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        drop(verify(&path, sha).unwrap());
        assert!(verify(&path, &sha.replace('b', "c")).is_err());
        assert!(save(&b"ab"[..], &path, 3, |_| {}).is_err(), "too short");
        assert!(save(&b"abcd"[..], &path, 3, |_| {}).is_err(), "too long");
        clean(&dir);
        assert!(!dir.exists());
    }

    /// Needs the network: `cargo test -p oriel-net -- --ignored release`.
    #[test]
    #[ignore]
    fn downloads_the_published_installer() {
        let release = latest().unwrap();
        let dir = std::env::temp_dir().join(format!("oriel-download-test-{}", std::process::id()));
        let installer = download(&release, &dir, |_| {}).unwrap();
        assert!(std::fs::read(&installer.path).unwrap().starts_with(b"MZ"));
        drop(installer);
        clean(&dir);
    }
}

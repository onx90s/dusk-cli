//! Installs Google's official Antigravity CLI (`agy`) from Google's release manifest, verified by
//! SHA-512, into `~/.local/bin/agy` (Unix) or `%LOCALAPPDATA%\agy\bin\agy.exe` (Windows).

use std::path::{Path, PathBuf};

use futures::StreamExt;
use ring::digest::{Context, SHA512};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

const MANIFEST_BASE_URL: &str = "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";

#[derive(Debug, Deserialize)]
struct Manifest {
    version: String,
    url: String,
    sha512: String,
}

/// Platform slug expected by Google's Antigravity CLI release manifest endpoint.
pub(crate) fn platform() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("darwin_arm64"),
        ("macos", "x86_64") => Some("darwin_amd64"),
        ("linux", "x86_64") => Some(if is_musl_linux() { "linux_amd64_musl" } else { "linux_amd64" }),
        ("linux", "aarch64") => Some(if is_musl_linux() { "linux_arm64_musl" } else { "linux_arm64" }),
        ("windows", "x86_64") => Some("windows_amd64"),
        ("windows", "aarch64") => Some("windows_arm64"),
        _ => None,
    }
}

fn is_musl_linux() -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new("/lib/libc.musl-x86_64.so.1").exists() || Path::new("/lib/libc.musl-aarch64.so.1").exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Target directory for the official `agy` CLI binary.
pub(crate) fn install_dir() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|value| !value.is_empty()) {
            return Ok(PathBuf::from(local).join("agy").join("bin"));
        }
        let home = std::env::var_os("USERPROFILE")
            .filter(|value| !value.is_empty())
            .ok_or("Cannot find LOCALAPPDATA or USERPROFILE")?;
        Ok(PathBuf::from(home).join("AppData").join("Local").join("agy").join("bin"))
    }
    #[cfg(not(windows))]
    {
        let home =
            std::env::var_os("HOME").filter(|value| !value.is_empty()).ok_or("Cannot find the home directory")?;
        Ok(PathBuf::from(home).join(".local").join("bin"))
    }
}

fn binary_name() -> &'static str {
    if cfg!(windows) { "agy.exe" } else { "agy" }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

async fn fetch_manifest(manifest_url: &str, cancel: &CancellationToken) -> Result<Manifest, String> {
    let request = crate::registry::http_client().get(manifest_url).send();
    let response = tokio::select! {
        () = cancel.cancelled() => return Err("Install cancelled".into()),
        result = request => result.map_err(|error| format!("Manifest download failed: {error}"))?,
    };
    if !response.status().is_success() {
        return Err(format!("Manifest download failed: HTTP {} from {manifest_url}", response.status().as_u16()));
    }
    response.json::<Manifest>().await.map_err(|error| format!("Invalid Antigravity CLI manifest: {error}")).and_then(
        |manifest| {
            if manifest.url.trim().is_empty() || manifest.sha512.trim().is_empty() {
                Err("Antigravity CLI manifest is missing url or sha512".into())
            } else {
                Ok(manifest)
            }
        },
    )
}

async fn download_verified(
    url: &str,
    expected_sha512: &str,
    to: &Path,
    progress: &(dyn Fn(String) + Send + Sync),
    cancel: &CancellationToken,
) -> Result<(), String> {
    let response = tokio::select! {
        () = cancel.cancelled() => return Err("Install cancelled".into()),
        result = crate::registry::http_client().get(url).send() => {
            result.map_err(|error| format!("Download failed: {error}"))?
        }
    };
    if !response.status().is_success() {
        return Err(format!("Download failed: HTTP {} from {url}", response.status().as_u16()));
    }
    let total = response.content_length().unwrap_or(0);
    let mut file =
        tokio::fs::File::create(to).await.map_err(|error| format!("Cannot write {}: {error}", to.display()))?;
    let (mut hash, mut written, mut reported) = (Context::new(&SHA512), 0u64, 0u64);
    let mut body = response.bytes_stream();
    loop {
        let chunk = tokio::select! {
            () = cancel.cancelled() => return Err("Install cancelled".into()),
            chunk = body.next() => chunk,
        };
        let Some(chunk) = chunk else { break };
        let chunk = chunk.map_err(|error| format!("Download failed: {error}"))?;
        hash.update(&chunk);
        file.write_all(&chunk).await.map_err(|error| format!("Cannot write {}: {error}", to.display()))?;
        written += chunk.len() as u64;
        if let Some(percent) = (written.saturating_mul(100)).checked_div(total) {
            if percent >= reported + 10 {
                reported = percent - percent % 10;
                progress(format!("Downloading Antigravity CLI (agy): {reported}%"));
            }
        }
    }
    file.flush().await.map_err(|error| error.to_string())?;
    let actual = hex(hash.finish().as_ref());
    if !actual.eq_ignore_ascii_case(expected_sha512.trim()) {
        return Err(
            "The downloaded Antigravity CLI does not match the manifest SHA-512; Dusk did not install it".into()
        );
    }
    Ok(())
}

async fn extract_tar_gz(archive: &Path, into: &Path) -> Result<PathBuf, String> {
    let mut cmd = tokio::process::Command::new("tar");
    cmd.args(["-xzf"]).arg(archive).arg("-C").arg(into).arg("antigravity");
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let status = cmd.status().await.map_err(|error| format!("Cannot unpack Antigravity CLI archive: {error}"))?;
    if !status.success() {
        return Err("Cannot unpack Antigravity CLI archive with tar".into());
    }
    let extracted = into.join("antigravity");
    if !extracted.is_file() {
        return Err("Antigravity CLI archive did not contain the expected binary".into());
    }
    Ok(extracted)
}

/// Replaces `dest` with `ready`, handling Windows where `rename` fails if `dest` already exists.
fn replace_installed_binary(ready: &Path, dest: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        if dest.exists() {
            let backup = dest.with_extension(format!("exe.old-{}", std::process::id()));
            let _ = std::fs::remove_file(&backup);
            std::fs::rename(dest, &backup)
                .map_err(|error| format!("Cannot move existing {} aside: {error}", dest.display()))?;
            if let Err(error) = std::fs::rename(ready, dest) {
                let _ = std::fs::rename(&backup, dest);
                return Err(format!("Cannot install agy to {}: {error}", dest.display()));
            }
            let _ = std::fs::remove_file(&backup);
            return Ok(());
        }
    }
    std::fs::rename(ready, dest).map_err(|error| format!("Cannot install agy to {}: {error}", dest.display()))
}

/// Downloads, verifies by SHA-512, and installs the official `agy` CLI into `target_dir`.
pub(crate) async fn install_agy(
    target_dir: &Path,
    platform: &str,
    progress: &(dyn Fn(String) + Send + Sync),
    cancel: &CancellationToken,
) -> Result<PathBuf, String> {
    let manifest_url = format!("{MANIFEST_BASE_URL}/{platform}.json");
    install_from_manifest(target_dir, &manifest_url, progress, cancel).await
}

async fn install_from_manifest(
    target_dir: &Path,
    manifest_url: &str,
    progress: &(dyn Fn(String) + Send + Sync),
    cancel: &CancellationToken,
) -> Result<PathBuf, String> {
    progress("Checking latest Antigravity CLI (agy) release".into());
    let manifest = fetch_manifest(manifest_url, cancel).await?;
    progress(format!("Downloading Antigravity CLI v{}", manifest.version));
    std::fs::create_dir_all(target_dir).map_err(|error| format!("Cannot create {}: {error}", target_dir.display()))?;
    let staging = target_dir.join(format!(".agy.install-{}", crate::auth::oauth::random_uuid()));
    std::fs::create_dir_all(&staging).map_err(|error| format!("Cannot create {}: {error}", staging.display()))?;
    let is_tar_gz = manifest.url.contains(".tar.gz");
    let payload = staging.join(if is_tar_gz { "agy.tar.gz" } else { binary_name() });
    let dest = target_dir.join(binary_name());
    let result = async {
        download_verified(&manifest.url, &manifest.sha512, &payload, progress, cancel).await?;
        let ready = if is_tar_gz {
            progress("Unpacking Antigravity CLI".into());
            extract_tar_gz(&payload, &staging).await?
        } else {
            payload.clone()
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&ready, std::fs::Permissions::from_mode(0o755))
                .map_err(|error| error.to_string())?;
        }
        replace_installed_binary(&ready, &dest)?;
        Ok::<PathBuf, String>(dest.clone())
    }
    .await;
    let _ = std::fs::remove_dir_all(&staging);
    result
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::providers::http_mock::{Reply, RouteServer};

    #[tokio::test]
    async fn installs_a_verified_agy_binary_and_rejects_a_tampered_one() {
        let payload = b"#!/bin/sh\necho 1.5.28\n".to_vec();
        let sha512 = hex(ring::digest::digest(&SHA512, &payload).as_ref());
        let body = payload.clone();
        let binary_server =
            RouteServer::start(move |_| Reply::new(200, "application/octet-stream", body.clone())).await;
        let good_manifest = serde_json::json!({
            "version": "1.5.28",
            "url": format!("{}/agy", binary_server.base_url),
            "sha512": sha512,
        })
        .to_string();
        let bad_manifest = serde_json::json!({
            "version": "1.5.28",
            "url": format!("{}/agy", binary_server.base_url),
            "sha512": "00".repeat(64),
        })
        .to_string();
        let manifest_server = RouteServer::start(move |req| {
            let body = if req.path.contains("bad") { bad_manifest.clone() } else { good_manifest.clone() };
            Reply::new(200, "application/json", body)
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let path =
            install_from_manifest(dir.path(), &format!("{}/good.json", manifest_server.base_url), &|_| {}, &cancel)
                .await
                .unwrap();
        assert_eq!(path, dir.path().join("agy"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o755);

        let other = tempfile::tempdir().unwrap();
        let err =
            install_from_manifest(other.path(), &format!("{}/bad.json", manifest_server.base_url), &|_| {}, &cancel)
                .await
                .unwrap_err();
        assert!(err.contains("SHA-512"), "{err}");
        assert!(!other.path().join("agy").exists());
    }
}

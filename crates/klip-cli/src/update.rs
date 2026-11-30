use std::io::{self, BufRead, Cursor, IsTerminal, Write};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::blocking::Client;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

const LATEST_RELEASE_URL: &str = "https://api.github.com/repos/kidgokugoku/klip/releases/latest";

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}

fn target_asset_and_bin() -> Result<(&'static str, &'static str)> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Ok(("klip-aarch64-apple-darwin.tar.gz", "klip"))
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Ok(("klip-x86_64-pc-windows-msvc.zip", "klip.exe"))
    } else {
        bail!(
            "self-update is not supported on {}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    }
}

pub fn run_update(check_only: bool, yes: bool) -> Result<()> {
    let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
    let (asset_name, bin_name) = target_asset_and_bin()?;

    let client = Client::builder()
        .timeout(Duration::from_secs(60))
        .user_agent(format!("klip-cli/{current}"))
        .build()?;

    let release: GithubRelease = client
        .get(LATEST_RELEASE_URL)
        .header("Accept", "application/vnd.github+json")
        .send()
        .context("failed to query GitHub releases")?
        .error_for_status()
        .context("GitHub release API returned error")?
        .json()
        .context("failed to parse GitHub release JSON")?;

    let latest_str = release.tag_name.trim_start_matches('v');
    let latest = Version::parse(latest_str)
        .with_context(|| format!("invalid release version '{}'", release.tag_name))?;

    if latest <= current {
        println!("klip is already up to date (v{current})");
        return Ok(());
    }

    if check_only {
        println!("update available: v{current} -> v{latest}");
        return Ok(());
    }

    let asset = release
        .assets
        .iter()
        .find(|a| a.name == asset_name)
        .with_context(|| format!("release v{latest} has no asset '{asset_name}'"))?;

    if !yes {
        if !io::stdin().is_terminal() {
            bail!("pass --yes to update non-interactively (v{current} -> v{latest})");
        }
        print!("Update klip v{current} -> v{latest}? [y/N] ");
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        let ans = line.trim().to_ascii_lowercase();
        if ans != "y" && ans != "yes" {
            println!("aborted");
            return Ok(());
        }
    }

    println!("downloading {asset_name} (v{latest})...");
    let bytes = client
        .get(&asset.browser_download_url)
        .send()
        .context("failed to download release asset")?
        .error_for_status()
        .context("release asset download returned error")?
        .bytes()
        .context("failed to read release asset body")?;

    if let Some(expected) = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
    {
        let actual = hex_lower(&Sha256::digest(&bytes));
        if actual != expected.to_ascii_lowercase() {
            bail!("checksum mismatch for {asset_name}: expected {expected}, got {actual}");
        }
    }

    let mut tmp = NamedTempFile::new().context("failed to create temporary file")?;
    extract_binary(&bytes, bin_name, tmp.as_file_mut())?;
    tmp.as_file_mut().flush()?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(tmp.path(), perms)?;
    }

    self_replace::self_replace(tmp.path()).context("failed to replace klip executable")?;
    println!("updated klip: v{current} -> v{latest}");
    Ok(())
}

#[cfg(unix)]
fn extract_binary(archive_bytes: &[u8], bin_name: &str, out: &mut std::fs::File) -> Result<()> {
    use flate2::read::GzDecoder;
    use tar::Archive;

    let gz = GzDecoder::new(Cursor::new(archive_bytes));
    let mut archive = Archive::new(gz);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?;
        if path.file_name().and_then(|n| n.to_str()) == Some(bin_name) {
            io::copy(&mut entry, out)?;
            return Ok(());
        }
    }
    bail!("binary '{bin_name}' not found in archive")
}

#[cfg(windows)]
fn extract_binary(archive_bytes: &[u8], bin_name: &str, out: &mut std::fs::File) -> Result<()> {
    use zip::ZipArchive;

    let mut archive = ZipArchive::new(Cursor::new(archive_bytes))?;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        let matches = file
            .enclosed_name()
            .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(|n| n == bin_name))
            .unwrap_or(false);
        if matches {
            io::copy(&mut file, out)?;
            return Ok(());
        }
    }
    bail!("binary '{bin_name}' not found in zip archive")
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_lower_encodes_bytes() {
        assert_eq!(hex_lower(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
    }

    #[cfg(unix)]
    #[test]
    fn extract_binary_reads_matching_tar_gz_entry() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Read;
        use tar::Builder;

        let payload = b"#!/bin/sh\necho ok\n";
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut tar = Builder::new(&mut enc);
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, "klip", &payload[..]).unwrap();
            tar.finish().unwrap();
        }
        let gz_bytes = enc.finish().unwrap();

        let mut tmp = NamedTempFile::new().unwrap();
        extract_binary(&gz_bytes, "klip", tmp.as_file_mut()).unwrap();
        tmp.as_file_mut().flush().unwrap();

        let mut got = Vec::new();
        std::fs::File::open(tmp.path())
            .unwrap()
            .read_to_end(&mut got)
            .unwrap();
        assert_eq!(got, payload);
    }
}

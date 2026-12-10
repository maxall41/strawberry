use std::fmt;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use num_traits::ToPrimitive;
use reqwest::Client;
use sha2::{Digest, Sha256};
use tokio::fs::{self, File};
use tokio::io::AsyncWriteExt;

use super::github::{ReleaseAsset, validate_url};

const MAX_CHECKSUMS_BYTES: usize = 1024 * 1024;
const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;
const PROGRESS_REPORT_INTERVAL: Duration = Duration::from_millis(100);
const PROGRESS_REPORT_STEP: f32 = 0.02;

/// A validated 256-bit SHA-256 digest.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    /// Parse a 64-character lowercase or uppercase hexadecimal SHA-256 string.
    pub fn parse_hex(hex: &str) -> Result<Self> {
        let trimmed = hex.trim();
        if trimmed.len() != 64 {
            bail!(
                "Expected a 64-character SHA-256 hex digest, got {} bytes",
                trimmed.len()
            );
        }
        let (pairs, _) = trimmed.as_bytes().as_chunks::<2>();
        let mut bytes = [0u8; 32];
        for (slot, &[high, low]) in bytes.iter_mut().zip(pairs.iter()) {
            let high_nibble = decode_hex_nibble(high)?;
            let low_nibble = decode_hex_nibble(low)?;
            *slot = (high_nibble << 4) | low_nibble;
        }
        Ok(Self(bytes))
    }

    /// Wrap raw digest bytes computed by `Sha256`.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

impl fmt::Display for Sha256Digest {
    /// Format this digest as a 64-character lowercase hexadecimal string.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Sha256Digest {
    /// Format this digest as its hexadecimal string for diagnostics.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Decode a single ASCII hexadecimal byte into its 4-bit numeric value.
fn decode_hex_nibble(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte.saturating_sub(b'0')),
        b'a'..=b'f' => Ok(byte.saturating_sub(b'a').saturating_add(10)),
        b'A'..=b'F' => Ok(byte.saturating_sub(b'A').saturating_add(10)),
        _ => bail!("Invalid hexadecimal character in SHA-256 digest"),
    }
}

/// Extract the expected SHA-256 digest for `asset_name` from a `sha256sum` manifest.
pub fn parse_sha256_sums(contents: &str, asset_name: &str) -> Result<Sha256Digest> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((digest_hex, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let filename = rest.trim_start();
        let filename = filename.strip_prefix('*').unwrap_or(filename);
        let filename = filename.strip_prefix("./").unwrap_or(filename);
        if filename == asset_name {
            return Sha256Digest::parse_hex(digest_hex)
                .with_context(|| format!("Invalid SHA-256 entry for {asset_name}"));
        }
    }
    bail!("No SHA-256 checksum entry found for {asset_name}")
}

/// Download `SHA256SUMS.txt` and return the expected digest for `asset_name`.
pub async fn fetch_expected_checksum(
    client: &Client,
    checksums_asset: &ReleaseAsset,
    asset_name: &str,
    allow_http: bool,
) -> Result<Sha256Digest> {
    validate_url(&checksums_asset.download_url, allow_http)?;
    let response = client
        .get(&checksums_asset.download_url)
        .send()
        .await
        .context("Failed to download SHA256SUMS.txt")?;
    let status = response.status();
    if !status.is_success() {
        bail!("Downloading SHA256SUMS.txt failed with HTTP {status}");
    }

    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("Failed while reading SHA256SUMS.txt")?;
        if body.len().saturating_add(chunk.len()) > MAX_CHECKSUMS_BYTES {
            bail!("SHA256SUMS.txt exceeds maximum expected size");
        }
        body.extend_from_slice(&chunk);
    }

    let text = String::from_utf8(body).context("SHA256SUMS.txt is not valid UTF-8")?;
    parse_sha256_sums(&text, asset_name)
}

/// Stream a release asset to `dest_path`, reporting throttled progress and verifying its SHA-256.
pub async fn download_and_verify_asset<F>(
    client: &Client,
    asset: &ReleaseAsset,
    expected_digest: Sha256Digest,
    dest_path: &Path,
    allow_http: bool,
    mut on_progress: F,
) -> Result<()>
where
    F: FnMut(Option<f32>),
{
    validate_url(&asset.download_url, allow_http)?;

    let result =
        download_to_path(client, asset, expected_digest, dest_path, &mut on_progress).await;
    if result.is_err() {
        let _ = fs::remove_file(dest_path).await;
    }
    result
}

/// Perform the streaming download and SHA-256 digest check without cleaning up on error.
async fn download_to_path<F>(
    client: &Client,
    asset: &ReleaseAsset,
    expected_digest: Sha256Digest,
    dest_path: &Path,
    on_progress: &mut F,
) -> Result<()>
where
    F: FnMut(Option<f32>),
{
    let response = client
        .get(&asset.download_url)
        .send()
        .await
        .with_context(|| format!("Failed to download {}", asset.name))?;
    let status = response.status();
    if !status.is_success() {
        bail!("Downloading {} failed with HTTP {status}", asset.name);
    }

    let total_bytes = response
        .content_length()
        .filter(|&length| length > 0)
        .or_else(|| (asset.size > 0).then_some(asset.size));
    if let Some(total) = total_bytes
        && total > MAX_ASSET_BYTES
    {
        bail!("Release asset {} exceeds maximum allowed size", asset.name);
    }

    let mut file = File::create(dest_path)
        .await
        .with_context(|| format!("Failed to create temporary file {}", dest_path.display()))?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut last_reported_progress: Option<f32> = None;
    let mut last_reported_at = Instant::now();

    on_progress(total_bytes.map(|_| 0.0));

    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("Failed while downloading {}", asset.name))?;
        let chunk_len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
        downloaded = downloaded.saturating_add(chunk_len);
        if downloaded > MAX_ASSET_BYTES {
            bail!("Release asset {} exceeded maximum allowed size", asset.name);
        }

        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .context("Failed to write downloaded update bytes")?;

        if let Some(progress) = compute_fraction(downloaded, total_bytes) {
            let step_reached = last_reported_progress
                .is_none_or(|previous| (progress - previous).abs() >= PROGRESS_REPORT_STEP);
            if step_reached || last_reported_at.elapsed() >= PROGRESS_REPORT_INTERVAL {
                on_progress(Some(progress));
                last_reported_progress = Some(progress);
                last_reported_at = Instant::now();
            }
        }
    }

    file.flush()
        .await
        .context("Failed to flush downloaded update file")?;
    file.sync_all()
        .await
        .context("Failed to sync downloaded update file")?;

    on_progress(total_bytes.map(|_| 1.0));

    let actual_bytes: [u8; 32] = hasher.finalize().into();
    let actual_digest = Sha256Digest::from_bytes(actual_bytes);
    if actual_digest != expected_digest {
        bail!(
            "SHA-256 mismatch for {}: expected {expected_digest}, got {actual_digest}",
            asset.name
        );
    }

    Ok(())
}

/// Convert downloaded and total byte counts into a clamped `0.0..=1.0` fraction.
fn compute_fraction(downloaded: u64, total_bytes: Option<u64>) -> Option<f32> {
    let total = total_bytes.filter(|&total| total > 0)?;
    let downloaded_f = downloaded.to_f32()?;
    let total_f = total.to_f32()?;
    Some((downloaded_f / total_f).clamp(0.0, 1.0))
}

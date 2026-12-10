use std::path::Path;
use std::str;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use num_traits::ToPrimitive;
use reqwest::Client;
use sha2::{Digest, Sha256};
use tokio::fs::{self, File};
use tokio::io::AsyncWriteExt;

use super::checksum::{Sha256Digest, parse_sha256_sums};
use super::github::{METADATA_TIMEOUT, ReleaseAsset, validate_https_url};
use super::signature::verify_checksums_signature;

const PROGRESS_REPORT_INTERVAL: Duration = Duration::from_millis(100);
const PROGRESS_REPORT_STEP: f32 = 0.02;
/// Fixed allowance added to every asset download's wall-clock limit.
const DOWNLOAD_BASE_TIMEOUT: Duration = Duration::from_secs(300);
/// Slowest sustained throughput tolerated before an asset download is abandoned.
const MIN_DOWNLOAD_BYTES_PER_SEC: u64 = 64 * 1024;

/// Download `SHA256SUMS.txt` and its ML-DSA-87 signature, verify it, and return the expected digest.
pub async fn fetch_expected_checksum(
    client: &Client,
    checksums_asset: &ReleaseAsset,
    signature_asset: &ReleaseAsset,
    asset_name: &str,
) -> Result<Sha256Digest> {
    let checksums_bytes = fetch_asset_bytes(client, checksums_asset).await?;
    let signature_bytes = fetch_asset_bytes(client, signature_asset).await?;
    verify_checksums_signature(&checksums_bytes, &signature_bytes)?;

    let text = str::from_utf8(&checksums_bytes).context("SHA256SUMS.txt is not valid UTF-8")?;
    parse_sha256_sums(text, asset_name)
}

/// Download a small release metadata asset completely into memory over HTTPS.
async fn fetch_asset_bytes(client: &Client, asset: &ReleaseAsset) -> Result<Vec<u8>> {
    validate_https_url(&asset.download_url)?;
    let response = client
        .get(&asset.download_url)
        .timeout(METADATA_TIMEOUT)
        .send()
        .await
        .with_context(|| format!("Failed to download {}", asset.name))?;
    let status = response.status();
    if !status.is_success() {
        bail!("Downloading {} failed with HTTP {status}", asset.name);
    }

    let bytes = response
        .bytes()
        .await
        .with_context(|| format!("Failed while reading {}", asset.name))?;
    Ok(bytes.to_vec())
}

/// Download a release asset to `dest_path`, verify its SHA-256 digest, and remove it on error.
pub async fn download_and_verify_asset<F>(
    client: &Client,
    asset: &ReleaseAsset,
    expected_digest: Sha256Digest,
    dest_path: &Path,
    mut on_progress: F,
) -> Result<()>
where
    F: FnMut(Option<f32>),
{
    validate_https_url(&asset.download_url)?;

    let result = async {
        let actual_digest = download_to_path(client, asset, dest_path, &mut on_progress).await?;
        if actual_digest != expected_digest {
            bail!(
                "SHA-256 mismatch for {}: expected {expected_digest}, got {actual_digest}",
                asset.name
            );
        }
        Ok(())
    }
    .await;

    if result.is_err() {
        let _ = fs::remove_file(dest_path).await;
    }
    result
}

/// Stream a release asset to `dest_path`, reporting throttled progress and returning its SHA-256.
async fn download_to_path<F>(
    client: &Client,
    asset: &ReleaseAsset,
    dest_path: &Path,
    on_progress: &mut F,
) -> Result<Sha256Digest>
where
    F: FnMut(Option<f32>),
{
    let response = client
        .get(&asset.download_url)
        .timeout(compute_download_timeout(asset.size))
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
    Ok(Sha256Digest::from_bytes(actual_bytes))
}

/// Convert downloaded and total byte counts into a clamped `0.0..=1.0` fraction.
fn compute_fraction(downloaded: u64, total_bytes: Option<u64>) -> Option<f32> {
    let total = total_bytes.filter(|&total| total > 0)?;
    let downloaded_f = downloaded.to_f32()?;
    let total_f = total.to_f32()?;
    Some((downloaded_f / total_f).clamp(0.0, 1.0))
}

/// Return the wall-clock limit for downloading an asset of `size` bytes at the slowest tolerated rate.
const fn compute_download_timeout(size: u64) -> Duration {
    DOWNLOAD_BASE_TIMEOUT.saturating_add(Duration::from_secs(
        size.saturating_div(MIN_DOWNLOAD_BYTES_PER_SEC),
    ))
}

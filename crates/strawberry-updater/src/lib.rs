mod checksum;
mod download;
mod github;
mod install;
mod signature;

use std::env;
use std::path::PathBuf;

use anyhow::{Context, Result};
use reqwest::Client;
use tokio::sync::mpsc;

use download::{download_and_verify_asset, fetch_expected_checksum};
use github::{
    CHECKSUMS_ASSET_NAME, CHECKSUMS_SIGNATURE_ASSET_NAME, FetchReleaseOutcome,
    LatestReleaseResponse, ReleaseMetadata, build_http_client, fetch_latest_release,
};
use install::{InstallerDir, ReplaceableInstall, install_verified_asset};

pub use install::{InstallLocation, detect_install_location};
pub use semver::Version;

/// Environment variable that disables automatic background update polling when truthy.
const DISABLE_AUTO_UPDATE_ENV: &str = "STRAWBERRY_DISABLE_AUTO_UPDATE";

/// Progress or terminal outcome emitted by the background update worker.
#[derive(Clone, Debug, PartialEq)]
pub enum WorkerUpdate {
    UpToDate {
        etag: Option<String>,
    },
    ExternalAvailable {
        version: Version,
        release_url: String,
        etag: Option<String>,
    },
    Downloading {
        version: Version,
        progress: Option<f32>,
    },
    Installing {
        version: Version,
    },
    Installed {
        version: Version,
        restart_path: PathBuf,
        etag: Option<String>,
    },
    Failed(String),
}

/// Parse Strawberry's compiled workspace version from `CARGO_PKG_VERSION`.
#[must_use]
pub fn parse_current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or_else(|_| Version::new(0, 0, 0))
}

/// Return whether background polling should run for `install_location` and environment settings.
#[must_use]
pub fn should_poll_automatically(install_location: &InstallLocation) -> bool {
    if is_auto_update_disabled_by_env() {
        return false;
    }
    !matches!(install_location, InstallLocation::Development)
}

/// Check whether `STRAWBERRY_DISABLE_AUTO_UPDATE` disables automatic update checks.
fn is_auto_update_disabled_by_env() -> bool {
    env::var(DISABLE_AUTO_UPDATE_ENV).is_ok_and(|value| {
        let normalized = value.trim().to_ascii_lowercase();
        matches!(normalized.as_str(), "1" | "true" | "yes" | "on")
    })
}

/// Execute the full check, checksum fetch, streaming download, and install flow on Tokio.
pub async fn run_update_worker(
    current_version: Version,
    baseline_version: Version,
    install_location: InstallLocation,
    etag: Option<String>,
    tx: mpsc::UnboundedSender<WorkerUpdate>,
) {
    if let Err(error) = run_update_steps(
        &current_version,
        &baseline_version,
        &install_location,
        etag.as_deref(),
        &tx,
    )
    .await
    {
        let _ = tx.send(WorkerUpdate::Failed(format!("{error:#}")));
    }
}

/// Perform one update check and install pass, returning any fatal error to the coordinator.
async fn run_update_steps(
    current_version: &Version,
    baseline_version: &Version,
    install_location: &InstallLocation,
    etag: Option<&str>,
    tx: &mpsc::UnboundedSender<WorkerUpdate>,
) -> Result<()> {
    let client = build_http_client(current_version)?;

    let FetchReleaseOutcome {
        response,
        etag: next_etag,
    } = fetch_latest_release(&client, etag).await?;

    let release = match response {
        LatestReleaseResponse::NotModified | LatestReleaseResponse::NoStableRelease => {
            let _ = tx.send(WorkerUpdate::UpToDate { etag: next_etag });
            return Ok(());
        }
        LatestReleaseResponse::Release(release) => release,
    };

    if release.version <= *baseline_version {
        let _ = tx.send(WorkerUpdate::UpToDate { etag: next_etag });
        return Ok(());
    }

    match install_location {
        InstallLocation::Replaceable(target) => {
            stage_and_install_release(&client, target, *release, next_etag, tx).await
        }
        InstallLocation::External | InstallLocation::Development => {
            let _ = tx.send(WorkerUpdate::ExternalAvailable {
                version: release.version,
                release_url: release.html_url,
                etag: next_etag,
            });
            Ok(())
        }
    }
}

/// Download, verify, and install `release` into a writable installation target.
async fn stage_and_install_release(
    client: &Client,
    target: &ReplaceableInstall,
    release: ReleaseMetadata,
    etag: Option<String>,
    tx: &mpsc::UnboundedSender<WorkerUpdate>,
) -> Result<()> {
    let asset = release.asset.with_context(|| {
        format!(
            "Release {} does not include a package for this platform",
            release.tag_name
        )
    })?;
    let checksums_asset = release.checksums_asset.with_context(|| {
        format!(
            "Release {} is missing {CHECKSUMS_ASSET_NAME}",
            release.tag_name
        )
    })?;
    let checksums_signature_asset = release.checksums_signature_asset.with_context(|| {
        format!(
            "Release {} is missing {CHECKSUMS_SIGNATURE_ASSET_NAME}",
            release.tag_name
        )
    })?;

    let expected_digest = fetch_expected_checksum(
        client,
        &checksums_asset,
        &checksums_signature_asset,
        &asset.name,
    )
    .await?;

    let installer_dir = InstallerDir::create()?;
    let downloaded_path = installer_dir.path().join(&asset.name);

    let version_for_progress = release.version.clone();
    let _ = tx.send(WorkerUpdate::Downloading {
        version: version_for_progress.clone(),
        progress: None,
    });

    download_and_verify_asset(
        client,
        &asset,
        expected_digest,
        &downloaded_path,
        |progress| {
            let _ = tx.send(WorkerUpdate::Downloading {
                version: version_for_progress.clone(),
                progress,
            });
        },
    )
    .await?;

    let _ = tx.send(WorkerUpdate::Installing {
        version: release.version.clone(),
    });
    let restart_path = install_verified_asset(target, &installer_dir, &downloaded_path).await?;

    let _ = tx.send(WorkerUpdate::Installed {
        version: release.version,
        restart_path,
        etag,
    });
    Ok(())
}

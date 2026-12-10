use std::env;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::header::{ACCEPT, ETAG, HeaderMap, HeaderValue, IF_NONE_MATCH, USER_AGENT};
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode, Url};
use semver::Version;
use serde::Deserialize;

/// GitHub Releases API endpoint for Strawberry's latest stable release.
pub const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/maxall41/strawberry/releases/latest";

/// Checksum manifest filename attached to every GitHub release by CI.
pub const CHECKSUMS_ASSET_NAME: &str = "SHA256SUMS.txt";

/// Optional environment variable overriding the release API URL for local testing.
pub const UPDATE_URL_ENV: &str = "STRAWBERRY_UPDATE_URL";

const GITHUB_API_VERSION_HEADER: &str = "X-GitHub-Api-Version";
const GITHUB_API_VERSION: &str = "2022-11-28";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REDIRECTS: usize = 10;

/// A single downloadable file attached to a GitHub release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub download_url: String,
    pub size: u64,
}

/// Parsed metadata for the latest stable GitHub release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseMetadata {
    pub version: Version,
    pub tag_name: String,
    pub html_url: String,
    pub asset: Option<ReleaseAsset>,
    pub checksums_asset: Option<ReleaseAsset>,
}

/// Result of querying the GitHub Releases API for the latest stable release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LatestReleaseResponse {
    NotModified,
    NoStableRelease,
    Release(ReleaseMetadata),
}

/// Parsed API response together with any updated `ETag` header for conditional polling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchReleaseOutcome {
    pub response: LatestReleaseResponse,
    pub etag: Option<String>,
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

/// Resolved GitHub API endpoint together with whether local HTTP testing is enabled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseEndpoint {
    pub api_url: String,
    pub allow_http: bool,
}

/// Resolve the GitHub release API URL and whether plain HTTP is permitted for local testing.
#[must_use]
pub fn resolve_release_endpoint() -> ReleaseEndpoint {
    if let Ok(override_url) = env::var(UPDATE_URL_ENV) {
        let trimmed = override_url.trim();
        if !trimmed.is_empty() {
            return ReleaseEndpoint {
                api_url: trimmed.to_owned(),
                allow_http: true,
            };
        }
    }
    ReleaseEndpoint {
        api_url: LATEST_RELEASE_URL.to_owned(),
        allow_http: false,
    }
}

/// Build an HTTP client configured with Strawberry's `User-Agent`, HTTPS enforcement, and timeouts.
pub fn build_http_client(current_version: &Version, allow_http: bool) -> Result<Client> {
    let mut headers = HeaderMap::new();
    let user_agent = HeaderValue::from_str(&format!("Strawberry/{current_version}"))
        .context("Failed to format updater User-Agent header")?;
    headers.insert(USER_AGENT, user_agent);
    let mut builder = Client::builder()
        .default_headers(headers)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .https_only(!allow_http);
    if allow_http {
        builder = builder.redirect(Policy::custom(|attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                return attempt.error("Too many redirects while contacting update server");
            }
            if let Err(error) = validate_parsed_url(attempt.url(), true) {
                return attempt.error(error);
            }
            attempt.follow()
        }));
    }
    builder
        .build()
        .context("Failed to initialize updater HTTP client")
}

/// Query the GitHub Releases API for the latest stable release using optional `ETag` caching.
pub async fn fetch_latest_release(
    client: &Client,
    api_url: &str,
    etag: Option<&str>,
    allow_http: bool,
) -> Result<FetchReleaseOutcome> {
    validate_url(api_url, allow_http)?;

    let mut request = client
        .get(api_url)
        .header(ACCEPT, "application/vnd.github+json")
        .header(GITHUB_API_VERSION_HEADER, GITHUB_API_VERSION);
    if let Some(etag) = etag {
        request = request.header(IF_NONE_MATCH, etag);
    }

    let response = request
        .send()
        .await
        .context("Failed to reach GitHub Releases")?;

    let response_etag = response
        .headers()
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);

    match response.status() {
        StatusCode::NOT_MODIFIED => Ok(FetchReleaseOutcome {
            response: LatestReleaseResponse::NotModified,
            etag: response_etag.or_else(|| etag.map(str::to_owned)),
        }),
        StatusCode::NOT_FOUND => Ok(FetchReleaseOutcome {
            response: LatestReleaseResponse::NoStableRelease,
            etag: response_etag,
        }),
        status if status.is_success() => {
            let release: GitHubRelease = response
                .json()
                .await
                .context("Failed to parse GitHub release metadata")?;
            let metadata = parse_release_metadata(release, allow_http)?;
            Ok(FetchReleaseOutcome {
                response: metadata.map_or(
                    LatestReleaseResponse::NoStableRelease,
                    LatestReleaseResponse::Release,
                ),
                etag: response_etag,
            })
        }
        status => bail!("GitHub Releases returned HTTP {status}"),
    }
}

/// Build the release asset filename expected for this OS and CPU architecture.
#[must_use]
pub fn build_expected_asset_filename(tag_name: &str) -> Option<String> {
    let suffix = get_target_asset_suffix()?;
    Some(format!("Strawberry-{tag_name}-{suffix}"))
}

/// Return the platform-specific asset suffix produced by `.github/workflows/release.yml`.
#[must_use]
pub const fn get_target_asset_suffix() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("macos-aarch64.dmg")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("macos-x86_64.dmg")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("linux-x86_64.AppImage")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("windows-x86_64.exe")
    } else {
        None
    }
}

/// Verify that a parsed URL uses HTTPS unless local HTTP testing on loopback is enabled.
fn validate_parsed_url(parsed: &Url, allow_http: bool) -> Result<()> {
    if parsed.scheme() == "https" {
        return Ok(());
    }
    if allow_http
        && parsed.scheme() == "http"
        && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
    {
        return Ok(());
    }
    bail!("Refusing insecure update URL: {parsed}")
}

/// Verify that a release or asset URL uses HTTPS unless local HTTP testing is enabled.
pub fn validate_url(url: &str, allow_http: bool) -> Result<()> {
    let parsed = Url::parse(url).with_context(|| format!("Invalid update URL: {url}"))?;
    validate_parsed_url(&parsed, allow_http)
}

/// Convert a raw GitHub release payload into validated metadata, ignoring drafts and prereleases.
fn parse_release_metadata(
    release: GitHubRelease,
    allow_http: bool,
) -> Result<Option<ReleaseMetadata>> {
    if release.draft || release.prerelease {
        return Ok(None);
    }

    let raw_version = release
        .tag_name
        .strip_prefix('v')
        .unwrap_or(&release.tag_name);
    let version = Version::parse(raw_version).with_context(|| {
        format!(
            "Invalid semantic version in release tag {}",
            release.tag_name
        )
    })?;
    if !version.pre.is_empty() {
        return Ok(None);
    }

    validate_url(&release.html_url, allow_http)?;

    let expected_name = build_expected_asset_filename(&release.tag_name);
    let mut asset = None;
    let mut checksums_asset = None;

    for entry in release.assets {
        if expected_name.as_deref() == Some(entry.name.as_str()) {
            validate_url(&entry.browser_download_url, allow_http)?;
            asset = Some(ReleaseAsset {
                name: entry.name,
                download_url: entry.browser_download_url,
                size: entry.size,
            });
        } else if entry.name == CHECKSUMS_ASSET_NAME {
            validate_url(&entry.browser_download_url, allow_http)?;
            checksums_asset = Some(ReleaseAsset {
                name: entry.name,
                download_url: entry.browser_download_url,
                size: entry.size,
            });
        }
    }

    Ok(Some(ReleaseMetadata {
        version,
        tag_name: release.tag_name,
        html_url: release.html_url,
        asset,
        checksums_asset,
    }))
}

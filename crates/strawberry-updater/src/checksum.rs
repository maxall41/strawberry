use std::fmt;

use anyhow::{Context, Result, bail};

/// A validated 256-bit SHA-256 digest.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    /// Parse a 64-character lowercase or uppercase hexadecimal SHA-256 string.
    fn parse_hex(hex: &str) -> Result<Self> {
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

use anyhow::{Context, Result, anyhow, bail};
use aws_lc_rs::signature::{ML_DSA_87, ParsedPublicKey};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

const RELEASE_PUBLIC_KEYS_PEM: &str = include_str!("../keys/release.pub.pem");
const PUBLIC_KEY_PEM_LABEL: &str = "PUBLIC KEY";
const ML_DSA_87_SIGNATURE_LEN: usize = 4627;

/// Verify an ML-DSA-87 signature over `SHA256SUMS.txt` bytes using the embedded release public keys.
pub fn verify_checksums_signature(message: &[u8], signature: &[u8]) -> Result<()> {
    if signature.len() != ML_DSA_87_SIGNATURE_LEN {
        bail!(
            "Invalid ML-DSA-87 signature length for SHA256SUMS.txt: expected {ML_DSA_87_SIGNATURE_LEN} bytes, got {}",
            signature.len()
        );
    }

    let public_keys = parse_public_keys_pem(RELEASE_PUBLIC_KEYS_PEM)?;
    for public_key in &public_keys {
        if public_key.verify_sig(message, signature).is_ok() {
            return Ok(());
        }
    }

    bail!("Invalid ML-DSA-87 signature for SHA256SUMS.txt")
}

/// Parse one or more X.509 SPKI PEM blocks into validated ML-DSA-87 public keys.
fn parse_public_keys_pem(contents: &str) -> Result<Vec<ParsedPublicKey>> {
    let der_blocks = decode_pem_blocks(contents, PUBLIC_KEY_PEM_LABEL)?;
    if der_blocks.is_empty() {
        bail!(
            "Release signing public key is not configured in crates/strawberry-updater/keys/release.pub.pem"
        );
    }

    let mut keys = Vec::with_capacity(der_blocks.len());
    for der in der_blocks {
        let key = ParsedPublicKey::new(&ML_DSA_87, der)
            .map_err(|_| anyhow!("Embedded release public key is not a valid ML-DSA-87 key"))?;
        keys.push(key);
    }
    Ok(keys)
}

/// Extract and base64-decode every PEM block matching `label` from `contents`.
fn decode_pem_blocks(contents: &str, label: &str) -> Result<Vec<Vec<u8>>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");

    let mut blocks = Vec::new();
    let mut current: Option<String> = None;

    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed == begin {
            if current.is_some() {
                bail!("Nested {begin} marker found");
            }
            current = Some(String::new());
        } else if trimmed == end {
            let Some(body) = current.take() else {
                bail!("Unexpected {end} marker without matching {begin}");
            };
            let decoded = STANDARD
                .decode(body)
                .with_context(|| format!("Invalid base64 inside {label} PEM block"))?;
            blocks.push(decoded);
        } else if let Some(body) = current.as_mut() {
            body.push_str(trimmed);
        }
    }

    if current.is_some() {
        bail!("Unterminated {begin} PEM block");
    }
    Ok(blocks)
}

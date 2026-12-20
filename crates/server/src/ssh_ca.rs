use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use agent_devbox_protocol::workspace_ssh_principal;
use chrono::{DateTime, TimeZone, Utc};
use ssh_key::certificate::{Builder as CertBuilder, CertType};
use ssh_key::rand_core::OsRng;
use ssh_key::{Algorithm, LineEnding, PrivateKey, PublicKey};
use thiserror::Error;

pub const DEFAULT_USER_CERT_TTL_SECS: u64 = 300;

#[derive(Debug, Error)]
pub enum SshCaError {
    #[error("ssh key operation failed: {0}")]
    SshKey(#[from] ssh_key::Error),
    #[error("failed to read CA private key: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid user public key: {0}")]
    InvalidPublicKey(String),
    #[error("system clock error: {0}")]
    Clock(String),
}

#[derive(Debug, Clone)]
pub struct SignedUserCert {
    pub certificate: String,
    pub principal: String,
    pub expires_at: DateTime<Utc>,
}

/// OpenSSH ed25519 User Certificate Authority.
///
/// Signs short-lived (default 5 min) user certificates bound to a single opaque
/// per-workspace/generation principal (`ws-<id>-g<gen>`). No Host CA is used in v1;
/// each workspace receives its own pinned ed25519 host keypair.
///
/// PORT: In production, delegate signing to an isolated Key Vault / HSM signer
/// so the API process never holds a raw long-lived CA private key.
#[derive(Clone)]
pub struct SshCa {
    private_key: PrivateKey,
    public_key_openssh: String,
}

impl SshCa {
    pub fn generate() -> Result<Self, SshCaError> {
        let private_key = PrivateKey::random(&mut OsRng, Algorithm::Ed25519)?;
        let public_key_openssh = private_key.public_key().to_openssh()?;
        Ok(Self {
            private_key,
            public_key_openssh,
        })
    }

    pub fn from_openssh_str(pem: &str) -> Result<Self, SshCaError> {
        let private_key = PrivateKey::from_openssh(pem)?;
        let public_key_openssh = private_key.public_key().to_openssh()?;
        Ok(Self {
            private_key,
            public_key_openssh,
        })
    }

    pub fn from_file(path: &Path) -> Result<Self, SshCaError> {
        let raw = std::fs::read_to_string(path)?;
        Self::from_openssh_str(&raw)
    }

    pub fn public_key_openssh(&self) -> &str {
        &self.public_key_openssh
    }

    /// Signs an OpenSSH user certificate with a single opaque principal
    /// (`ws-<workspace_id>-g<generation>`), `CertType::User`, `ttl_secs` validity,
    /// `permit-pty` and `permit-port-forwarding`, and explicitly NO agent or X11 forwarding.
    pub fn sign_user_cert(
        &self,
        user_pubkey_line: &str,
        workspace_id: &str,
        generation: u64,
        ttl_secs: u64,
    ) -> Result<SignedUserCert, SshCaError> {
        let user_pubkey = PublicKey::from_openssh(user_pubkey_line.trim())
            .map_err(|e| SshCaError::InvalidPublicKey(e.to_string()))?;

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| SshCaError::Clock(e.to_string()))?
            .as_secs();
        let ttl = if ttl_secs == 0 {
            DEFAULT_USER_CERT_TTL_SECS
        } else {
            ttl_secs
        };
        let valid_after = now_secs;
        let valid_before = now_secs.saturating_add(ttl);
        let principal = workspace_ssh_principal(workspace_id, generation);
        let serial: u64 = rand::random();

        let mut builder =
            CertBuilder::new_with_random_nonce(&mut OsRng, user_pubkey, valid_after, valid_before)?;
        builder.serial(serial)?;
        builder.key_id(&principal)?;
        builder.cert_type(CertType::User)?;
        builder.valid_principal(&principal)?;
        builder.extension("permit-pty", "")?;
        builder.extension("permit-port-forwarding", "")?;

        let cert = builder.sign(&self.private_key)?;
        let certificate = cert.to_openssh()?;
        let expires_at = Utc
            .timestamp_opt(valid_before as i64, 0)
            .single()
            .ok_or_else(|| SshCaError::Clock("valid_before out of range".to_string()))?;

        Ok(SignedUserCert {
            certificate,
            principal,
            expires_at,
        })
    }
}

/// Generates a per-workspace ed25519 host keypair (no Host CA in v1).
/// Returns `(openssh_private_pem, openssh_public_line)`.
pub fn generate_host_keypair() -> Result<(String, String), SshCaError> {
    let private_key = PrivateKey::random(&mut OsRng, Algorithm::Ed25519)?;
    let private_pem = private_key.to_openssh(LineEnding::LF)?.to_string();
    let public_line = private_key.public_key().to_openssh()?;
    Ok((private_pem, public_line))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssh_key::Certificate;

    #[test]
    fn signs_user_cert_with_single_principal_and_restricted_extensions() {
        let ca = SshCa::generate().unwrap();
        let (_user_priv, user_pub) = generate_host_keypair().unwrap();

        let signed = ca
            .sign_user_cert(&user_pub, "01j9x7k2ab", 3, DEFAULT_USER_CERT_TTL_SECS)
            .unwrap();
        assert_eq!(signed.principal, "ws-01j9x7k2ab-g3");

        let parsed = Certificate::from_openssh(&signed.certificate).unwrap();
        assert_eq!(parsed.cert_type(), CertType::User);
        assert_eq!(parsed.valid_principals(), &["ws-01j9x7k2ab-g3".to_string()]);
        assert_eq!(
            parsed.valid_before() - parsed.valid_after(),
            DEFAULT_USER_CERT_TTL_SECS
        );
        assert!(parsed.extensions().contains_key("permit-pty"));
        assert!(parsed.extensions().contains_key("permit-port-forwarding"));
        assert!(!parsed.extensions().contains_key("permit-agent-forwarding"));
        assert!(!parsed.extensions().contains_key("permit-X11-forwarding"));
        assert!(!parsed.extensions().contains_key("permit-user-rc"));

        // Verify signature against CA public key fingerprint
        let ca_pub = PublicKey::from_openssh(ca.public_key_openssh()).unwrap();
        let fp = ca_pub.fingerprint(ssh_key::HashAlg::Sha256);
        parsed
            .validate(std::slice::from_ref(&fp))
            .expect("certificate must validate against CA");
    }

    #[test]
    fn rejects_invalid_user_pubkey() {
        let ca = SshCa::generate().unwrap();
        let err = ca
            .sign_user_cert("not-a-key", "01j9x7k2ab", 1, 300)
            .unwrap_err();
        assert!(matches!(err, SshCaError::InvalidPublicKey(_)));
    }
}

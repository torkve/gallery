//! Server-side secret key material (DESIGN.md §10 "Secrets at rest"): the versioned
//! password pepper and the key that encrypts TOTP secrets in the database.
//!
//! Both are read from systemd credentials (`$CREDENTIALS_DIRECTORY/gallery-pepper`,
//! `$CREDENTIALS_DIRECTORY/gallery-totp-key`, e.g. via `LoadCredentialEncrypted=`) or
//! from explicitly configured files, which take precedence. A configured file that
//! cannot be read is an error. Without any source the pepper is absent (version 0)
//! and TOTP secrets are stored unencrypted; the server logs a warning. The key
//! material never appears in `Debug` output or logs.
//!
//! Pepper file format: one key per line, `<version>:<material>` with versions ≥ 1 (the
//! highest is current; older ones stay to verify existing hashes until users log in
//! again and are re-hashed). A file with a single line without `<version>:` is
//! version 1. Blank lines and lines starting with `#` are ignored. Material is at least
//! 16 bytes after trimming. The TOTP key file holds one line of material (≥ 16 bytes).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::crypto::random_bytes;
use crate::error::{AuthError, AuthResult};

/// systemd credential name of the pepper.
pub const PEPPER_CREDENTIAL: &str = "gallery-pepper";
/// systemd credential name of the TOTP secret key.
pub const TOTP_KEY_CREDENTIAL: &str = "gallery-totp-key";

const MIN_MATERIAL: usize = 16;
const TOTP_AAD: &[u8] = b"gallery totp secret v1";
const FORMAT_PLAIN: u8 = 0;
const FORMAT_XCHACHA: u8 = 1;

/// Where to look for secrets.
#[derive(Debug, Clone, Default)]
pub struct SecretSources {
    /// `$CREDENTIALS_DIRECTORY`, if set.
    pub credentials_dir: Option<PathBuf>,
    /// Explicit pepper file (`auth.pepper_file`).
    pub pepper_file: Option<PathBuf>,
    /// Explicit TOTP key file (`auth.totp_key_file`).
    pub totp_key_file: Option<PathBuf>,
}

impl SecretSources {
    /// Explicit files plus `$CREDENTIALS_DIRECTORY` from the environment.
    pub fn from_env(pepper_file: Option<PathBuf>, totp_key_file: Option<PathBuf>) -> Self {
        Self {
            credentials_dir: std::env::var_os("CREDENTIALS_DIRECTORY")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            pepper_file,
            totp_key_file,
        }
    }
}

/// Secret loading failed (the message names files, never contents).
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SecretsError(pub String);

/// Loaded key material.
pub struct Secrets {
    peppers: BTreeMap<u32, Vec<u8>>,
    totp_key: Option<[u8; 32]>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secrets")
            .field("pepper_versions", &self.peppers.keys().collect::<Vec<_>>())
            .field("totp_key", &self.totp_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

fn read_source(
    explicit: Option<&Path>,
    credentials_dir: Option<&Path>,
    credential: &str,
) -> Result<Option<(String, PathBuf)>, SecretsError> {
    let path = match (explicit, credentials_dir) {
        (Some(p), _) => p.to_path_buf(),
        (None, Some(dir)) => {
            let p = dir.join(credential);
            if !p.exists() {
                return Ok(None);
            }
            p
        }
        (None, None) => return Ok(None),
    };
    let bytes = std::fs::read(&path)
        .map_err(|e| SecretsError(format!("cannot read {}: {e}", path.display())))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| SecretsError(format!("{} is not UTF-8 text", path.display())))?;
    Ok(Some((text, path)))
}

fn parse_peppers(text: &str, path: &Path) -> Result<BTreeMap<u32, Vec<u8>>, SecretsError> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    let bad = |what: &str| SecretsError(format!("{}: {what}", path.display()));
    let mut out = BTreeMap::new();
    for line in &lines {
        let (version, material) = match line.split_once(':') {
            Some((v, m)) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => {
                let v: u32 = v.parse().map_err(|_| bad("pepper version out of range"))?;
                (v, m.trim())
            }
            _ if lines.len() == 1 => (1, *line),
            _ => return Err(bad("every line must be <version>:<material>")),
        };
        if version == 0 {
            return Err(bad("pepper versions start at 1"));
        }
        if material.len() < MIN_MATERIAL {
            return Err(bad("pepper material must be at least 16 bytes"));
        }
        if out.insert(version, material.as_bytes().to_vec()).is_some() {
            return Err(bad("duplicate pepper version"));
        }
    }
    if out.is_empty() {
        return Err(bad("no pepper defined"));
    }
    Ok(out)
}

fn derive_totp_key(material: &[u8]) -> AuthResult<[u8; 32]> {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(material)
        .map_err(|e| AuthError::internal(format!("hmac key: {e}")))?;
    mac.update(b"gallery totp secret encryption key");
    Ok(mac.finalize().into_bytes().into())
}

impl Secrets {
    /// No pepper, no TOTP key.
    pub fn none() -> Secrets {
        Secrets {
            peppers: BTreeMap::new(),
            totp_key: None,
        }
    }

    /// Secrets from in-memory material (tests).
    pub fn from_material(peppers: &[(u32, &[u8])], totp_key: Option<&[u8]>) -> AuthResult<Secrets> {
        Ok(Secrets {
            peppers: peppers.iter().map(|(v, m)| (*v, m.to_vec())).collect(),
            totp_key: totp_key.map(derive_totp_key).transpose()?,
        })
    }

    /// Loads from the configured sources (see module docs).
    pub fn load(sources: &SecretSources) -> Result<Secrets, SecretsError> {
        let peppers = match read_source(
            sources.pepper_file.as_deref(),
            sources.credentials_dir.as_deref(),
            PEPPER_CREDENTIAL,
        )? {
            Some((text, path)) => parse_peppers(&text, &path)?,
            None => BTreeMap::new(),
        };
        let totp_key = match read_source(
            sources.totp_key_file.as_deref(),
            sources.credentials_dir.as_deref(),
            TOTP_KEY_CREDENTIAL,
        )? {
            Some((text, path)) => {
                let material = text.trim();
                if material.len() < MIN_MATERIAL {
                    return Err(SecretsError(format!(
                        "{}: key material must be at least 16 bytes",
                        path.display()
                    )));
                }
                Some(
                    derive_totp_key(material.as_bytes())
                        .map_err(|e| SecretsError(e.to_string()))?,
                )
            }
            None => None,
        };
        Ok(Secrets { peppers, totp_key })
    }

    /// Current pepper version (0 = no pepper).
    pub fn current_pepper_version(&self) -> u32 {
        self.peppers.keys().next_back().copied().unwrap_or(0)
    }

    /// Pepper material of `version`; version 0 is the empty pepper. `None` when that
    /// version is not loaded.
    pub fn pepper(&self, version: u32) -> Option<&[u8]> {
        if version == 0 {
            return Some(&[]);
        }
        self.peppers.get(&version).map(Vec::as_slice)
    }

    /// Whether TOTP secrets are encrypted at rest.
    pub fn has_totp_key(&self) -> bool {
        self.totp_key.is_some()
    }

    /// Encodes a TOTP secret for storage (encrypted when a key is loaded).
    pub fn seal_totp(&self, secret: &[u8]) -> AuthResult<Vec<u8>> {
        let Some(key) = &self.totp_key else {
            let mut out = Vec::with_capacity(secret.len() + 1);
            out.push(FORMAT_PLAIN);
            out.extend_from_slice(secret);
            return Ok(out);
        };
        let cipher = XChaCha20Poly1305::new_from_slice(key)
            .map_err(|e| AuthError::internal(format!("aead key: {e}")))?;
        let nonce_bytes = random_bytes::<24>()?;
        let nonce = XNonce::try_from(&nonce_bytes[..])
            .map_err(|e| AuthError::internal(format!("aead nonce: {e}")))?;
        let ct = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: secret,
                    aad: TOTP_AAD,
                },
            )
            .map_err(|e| AuthError::internal(format!("aead seal: {e}")))?;
        let mut out = Vec::with_capacity(1 + 24 + ct.len());
        out.push(FORMAT_XCHACHA);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    /// Decodes a stored TOTP secret.
    pub fn open_totp(&self, blob: &[u8]) -> AuthResult<Vec<u8>> {
        match blob.split_first() {
            Some((&FORMAT_PLAIN, rest)) => Ok(rest.to_vec()),
            Some((&FORMAT_XCHACHA, rest)) if rest.len() > 24 => {
                let key = self.totp_key.as_ref().ok_or_else(|| {
                    AuthError::internal("an encrypted TOTP secret exists but no TOTP key is loaded")
                })?;
                let cipher = XChaCha20Poly1305::new_from_slice(key)
                    .map_err(|e| AuthError::internal(format!("aead key: {e}")))?;
                let (nonce, ct) = rest.split_at(24);
                let nonce = XNonce::try_from(nonce)
                    .map_err(|e| AuthError::internal(format!("aead nonce: {e}")))?;
                cipher
                    .decrypt(
                        &nonce,
                        Payload {
                            msg: ct,
                            aad: TOTP_AAD,
                        },
                    )
                    .map_err(|_| {
                        AuthError::internal("TOTP secret does not decrypt with the loaded key")
                    })
            }
            _ => Err(AuthError::internal("malformed stored TOTP secret")),
        }
    }

    /// Whether a stored blob needs the TOTP key.
    pub fn is_sealed(blob: &[u8]) -> bool {
        blob.first() == Some(&FORMAT_XCHACHA)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pepper_file_formats() {
        let p = Path::new("/x");
        let single = parse_peppers("  0123456789abcdef0123  \n", p).unwrap();
        assert_eq!(single.keys().copied().collect::<Vec<_>>(), vec![1]);
        let multi = parse_peppers(
            "# keys\n1:aaaaaaaaaaaaaaaaaaaa\n3:bbbbbbbbbbbbbbbbbbbbbb\n",
            p,
        )
        .unwrap();
        assert_eq!(multi.keys().copied().collect::<Vec<_>>(), vec![1, 3]);
        assert!(parse_peppers("1:short\n", p).is_err());
        assert!(parse_peppers("0:aaaaaaaaaaaaaaaaaaaa\n", p).is_err());
        assert!(parse_peppers("1:aaaaaaaaaaaaaaaaaaaa\n1:bbbbbbbbbbbbbbbbbbbbbb\n", p).is_err());
        assert!(parse_peppers("aaaaaaaaaaaaaaaaaaaa\nbbbbbbbbbbbbbbbbbbbbbbbbb\n", p).is_err());
        assert!(parse_peppers("", p).is_err());
    }

    #[test]
    fn loads_from_credentials_dir_and_explicit_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(PEPPER_CREDENTIAL),
            "2:pepper-material-0123456789\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(TOTP_KEY_CREDENTIAL),
            "totp-key-material-0123456789",
        )
        .unwrap();
        let s = Secrets::load(&SecretSources {
            credentials_dir: Some(dir.path().into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(s.current_pepper_version(), 2);
        assert!(s.has_totp_key());
        let dbg = format!("{s:?}");
        assert!(
            !dbg.contains("pepper-material") && !dbg.contains("totp-key"),
            "{dbg}"
        );

        let missing = Secrets::load(&SecretSources {
            pepper_file: Some(dir.path().join("nope")),
            ..Default::default()
        });
        assert!(missing.is_err(), "a configured file must exist");

        let none = Secrets::load(&SecretSources::default()).unwrap();
        assert_eq!(none.current_pepper_version(), 0);
        assert_eq!(none.pepper(0), Some(&[][..]));
        assert_eq!(none.pepper(1), None);
    }

    #[test]
    fn totp_sealing() {
        let plain = Secrets::none();
        let blob = plain.seal_totp(b"secret").unwrap();
        assert!(!Secrets::is_sealed(&blob));
        assert_eq!(plain.open_totp(&blob).unwrap(), b"secret");

        let keyed = Secrets::from_material(&[], Some(b"0123456789abcdef0123")).unwrap();
        let sealed = keyed.seal_totp(b"secret").unwrap();
        assert!(Secrets::is_sealed(&sealed));
        assert!(!sealed.windows(6).any(|w| w == b"secret"));
        assert_eq!(keyed.open_totp(&sealed).unwrap(), b"secret");
        assert_eq!(
            keyed.open_totp(&blob).unwrap(),
            b"secret",
            "plain blobs stay readable"
        );
        assert!(plain.open_totp(&sealed).is_err(), "no key");
        let other = Secrets::from_material(&[], Some(b"another-key-material-xx")).unwrap();
        assert!(other.open_totp(&sealed).is_err(), "wrong key");
    }

    #[test]
    fn startup_check_rejects_a_different_totp_key() {
        use crate::service::check_secret_usage;
        let key = Secrets::from_material(&[], Some(b"totp-key-material-0123")).unwrap();
        let sealed = key.seal_totp(b"secret").unwrap();
        assert!(check_secret_usage(&key, &[], Some(&sealed)).is_ok());
        assert!(check_secret_usage(&key, &[], None).is_ok());
        assert!(check_secret_usage(&Secrets::none(), &[], Some(&sealed)).is_err());
        let other = Secrets::from_material(&[], Some(b"another-key-material-xx")).unwrap();
        let err = check_secret_usage(&other, &[], Some(&sealed)).unwrap_err();
        assert!(err.to_string().contains("do not decrypt"), "{err}");
    }
}

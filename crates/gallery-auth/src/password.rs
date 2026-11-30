//! Password hashing: Argon2id with memory-hard parameters and a versioned pepper
//! (the Argon2 secret input), on dedicated threads bounded by a semaphore.
//!
//! The semaphore permit moves into the hashing thread, so a cancelled request cannot
//! release it while its hash still runs: at most `max_concurrent` hashes (and their
//! memory) exist at any time. Waiting for a permit is bounded; a full queue answers
//! [`AuthError::Busy`].

use std::sync::Arc;
use std::time::Duration;

use argon2::{
    Algorithm, Argon2, Params, PasswordHash, PasswordHasher as _, PasswordVerifier, Version,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

use crate::crypto::random_bytes;
use crate::error::{AuthError, AuthResult};
use crate::secrets::Secrets;

/// Shortest accepted new password, in characters.
pub const MIN_PASSWORD_CHARS: usize = 12;
/// Longest accepted password, in bytes.
pub const MAX_PASSWORD_BYTES: usize = 1024;

/// Argon2id cost parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasswordParams {
    /// Memory, KiB.
    pub memory_kib: u32,
    /// Iterations.
    pub iterations: u32,
    /// Lanes.
    pub parallelism: u32,
}

impl PasswordParams {
    /// Production parameters: 64 MiB, 3 passes, 1 lane (RFC 9106 second
    /// recommendation's memory with a single lane).
    pub const STRONG: PasswordParams = PasswordParams {
        memory_kib: 64 * 1024,
        iterations: 3,
        parallelism: 1,
    };

    /// Cheap parameters for tests (`dev.weak_password_hashing`, debug builds only).
    pub const WEAK: PasswordParams = PasswordParams {
        memory_kib: 1024,
        iterations: 1,
        parallelism: 1,
    };
}

/// Checks a new password against the policy.
pub fn validate_new_password(password: &str) -> AuthResult<()> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(AuthError::Validation("password is too long".into()));
    }
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(AuthError::Validation(format!(
            "password must have at least {MIN_PASSWORD_CHARS} characters"
        )));
    }
    Ok(())
}

/// A stored password hash and the pepper version it was made with.
#[derive(Debug, Clone)]
pub struct StoredPassword {
    /// PHC string.
    pub hash: String,
    /// Pepper version.
    pub pepper_version: u32,
}

/// Outcome of [`Hasher::verify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verified {
    /// The password matched.
    pub ok: bool,
    /// The hash should be replaced (older pepper or parameters).
    pub needs_rehash: bool,
}

/// The Argon2id hasher.
pub struct Hasher {
    params: PasswordParams,
    secrets: Arc<Secrets>,
    permits: Arc<Semaphore>,
    queue_timeout: Duration,
    dummy: String,
}

impl std::fmt::Debug for Hasher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hasher")
            .field("params", &self.params)
            .finish_non_exhaustive()
    }
}

fn argon2<'k>(params: PasswordParams, pepper: &'k [u8]) -> AuthResult<Argon2<'k>> {
    let p = Params::new(
        params.memory_kib,
        params.iterations,
        params.parallelism,
        None,
    )
    .map_err(|e| AuthError::internal(format!("argon2 params: {e}")))?;
    if pepper.is_empty() {
        Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, p))
    } else {
        Argon2::new_with_secret(pepper, Algorithm::Argon2id, Version::V0x13, p)
            .map_err(|e| AuthError::internal(format!("argon2 secret: {e}")))
    }
}

fn hash_blocking(params: PasswordParams, pepper: &[u8], password: &[u8]) -> AuthResult<String> {
    let salt = random_bytes::<16>()?;
    let h = argon2(params, pepper)?
        .hash_password_with_salt(password, &salt)
        .map_err(|e| AuthError::internal(format!("argon2 hash: {e}")))?;
    Ok(h.to_string())
}

fn params_of(hash: &PasswordHash) -> Option<PasswordParams> {
    let p = Params::try_from(hash).ok()?;
    Some(PasswordParams {
        memory_kib: p.m_cost(),
        iterations: p.t_cost(),
        parallelism: p.p_cost(),
    })
}

impl Hasher {
    /// A hasher running at most `max_concurrent` hashes at once. Computes the dummy
    /// hash used for unknown users (blocking, once).
    pub fn new(
        params: PasswordParams,
        secrets: Arc<Secrets>,
        max_concurrent: usize,
    ) -> AuthResult<Hasher> {
        let dummy = hash_blocking(params, &[], b"gallery dummy password")?;
        Ok(Hasher {
            params,
            secrets,
            permits: Arc::new(Semaphore::new(max_concurrent.max(1))),
            queue_timeout: Duration::from_secs(10),
            dummy,
        })
    }

    async fn permit(&self) -> AuthResult<OwnedSemaphorePermit> {
        match tokio::time::timeout(self.queue_timeout, self.permits.clone().acquire_owned()).await {
            Ok(Ok(p)) => Ok(p),
            Ok(Err(_)) => Err(AuthError::internal("hasher semaphore closed")),
            Err(_) => Err(AuthError::Busy),
        }
    }

    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> AuthResult<T> + Send + 'static,
    ) -> AuthResult<T> {
        let permit = self.permit().await?;
        let (tx, rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("argon2".into())
            .spawn(move || {
                let _permit = permit;
                let _ = tx.send(f());
            })
            .map_err(|e| AuthError::internal(format!("spawning a hashing thread: {e}")))?;
        rx.await
            .map_err(|_| AuthError::internal("hashing thread panicked"))?
    }

    /// Hashes a new password with the current pepper.
    pub async fn hash(&self, password: &str) -> AuthResult<StoredPassword> {
        let version = self.secrets.current_pepper_version();
        let secrets = self.secrets.clone();
        let params = self.params;
        let password = password.as_bytes().to_vec();
        let hash = self
            .run(move || {
                let pepper = secrets
                    .pepper(version)
                    .ok_or_else(|| AuthError::internal("current pepper missing"))?;
                hash_blocking(params, pepper, &password)
            })
            .await?;
        Ok(StoredPassword {
            hash,
            pepper_version: version,
        })
    }

    /// Verifies `password` against `stored`; with `None` (unknown user, no password)
    /// the same work is done against a dummy hash and the result is a mismatch.
    pub async fn verify(
        &self,
        password: &str,
        stored: Option<StoredPassword>,
    ) -> AuthResult<Verified> {
        if password.len() > MAX_PASSWORD_BYTES {
            // Still burn the same time, so the length check is not an oracle; and fail
            // the same way (busy, internal error) as a normal verification would.
            self.verify_inner(b"x".to_vec(), None).await?;
            return Ok(Verified {
                ok: false,
                needs_rehash: false,
            });
        }
        self.verify_inner(password.as_bytes().to_vec(), stored)
            .await
    }

    async fn verify_inner(
        &self,
        password: Vec<u8>,
        stored: Option<StoredPassword>,
    ) -> AuthResult<Verified> {
        let secrets = self.secrets.clone();
        let dummy = self.dummy.clone();
        let params = self.params;
        let current = self.secrets.current_pepper_version();
        self.run(move || {
            let real = stored.is_some();
            let (hash, version) = match stored {
                Some(s) => (s.hash, s.pepper_version),
                None => (dummy, 0),
            };
            let pepper = match secrets.pepper(version) {
                Some(p) => p,
                None => {
                    tracing::error!(
                        version,
                        "password hash uses a pepper version that is not loaded"
                    );
                    return Ok(Verified {
                        ok: false,
                        needs_rehash: false,
                    });
                }
            };
            let parsed = match PasswordHash::new(&hash) {
                Ok(p) => p,
                Err(_) => {
                    tracing::error!("stored password hash is malformed");
                    return Ok(Verified {
                        ok: false,
                        needs_rehash: false,
                    });
                }
            };
            let ok = argon2(params, pepper)?
                .verify_password(&password, &parsed)
                .is_ok();
            let needs_rehash = ok && (version != current || params_of(&parsed) != Some(params));
            Ok(Verified {
                ok: ok && real,
                needs_rehash,
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hasher(secrets: Secrets) -> Hasher {
        Hasher::new(PasswordParams::WEAK, Arc::new(secrets), 2).unwrap()
    }

    #[tokio::test]
    async fn hash_verify_and_rehash() {
        let s = Secrets::from_material(&[(1, b"pepper-one-0123456789")], None).unwrap();
        let h = hasher(s);
        let stored = h.hash("correct horse battery").await.unwrap();
        assert_eq!(stored.pepper_version, 1);
        assert!(stored.hash.starts_with("$argon2id$"));
        let v = h
            .verify("correct horse battery", Some(stored.clone()))
            .await
            .unwrap();
        assert_eq!(
            v,
            Verified {
                ok: true,
                needs_rehash: false
            }
        );
        let v = h.verify("wrong", Some(stored.clone())).await.unwrap();
        assert!(!v.ok);
        assert!(!h.verify("anything", None).await.unwrap().ok);

        // A new pepper version makes old hashes verify but ask for a rehash.
        let s2 = Secrets::from_material(
            &[(1, b"pepper-one-0123456789"), (2, b"pepper-two-0123456789")],
            None,
        )
        .unwrap();
        let h2 = hasher(s2);
        let v = h2
            .verify("correct horse battery", Some(stored.clone()))
            .await
            .unwrap();
        assert_eq!(
            v,
            Verified {
                ok: true,
                needs_rehash: true
            }
        );

        // The pepper matters: without it the hash does not verify.
        let h0 = hasher(Secrets::from_material(&[(1, b"different-pepper-012345")], None).unwrap());
        assert!(
            !h0.verify("correct horse battery", Some(stored))
                .await
                .unwrap()
                .ok
        );
    }

    #[tokio::test]
    async fn overlong_passwords_fail_like_any_other_verification() {
        let h = hasher(Secrets::none());
        let long = "x".repeat(MAX_PASSWORD_BYTES + 1);
        assert!(!h.verify(&long, None).await.unwrap().ok);
        // A hasher that cannot run reports that, not a mere mismatch.
        h.permits.close();
        assert!(h.verify(&long, None).await.is_err());
        assert!(h.verify("short", None).await.is_err());
    }

    #[test]
    fn policy() {
        assert!(validate_new_password("short").is_err());
        assert!(validate_new_password("twelve chars").is_ok());
        assert!(validate_new_password(&"x".repeat(MAX_PASSWORD_BYTES + 1)).is_err());
    }
}

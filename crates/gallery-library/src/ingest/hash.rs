//! Streaming content hashes: SHA-256 (the content hash) and MD5 (legacy, Shotwell
//! matching) in one pass, never holding the file in memory. Blocking: run on a CPU pool.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use md5::Md5;
use sha2::{Digest, Sha256};

use gallery_types::Sha256Digest;

/// Read buffer of the hashing passes.
const BUF: usize = 1 << 20;

/// Digests of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Digests {
    /// SHA-256.
    pub sha256: Sha256Digest,
    /// MD5.
    pub md5: [u8; 16],
    /// Bytes hashed.
    pub size: u64,
}

struct Hasher {
    sha: Sha256,
    md5: Md5,
    size: u64,
}

impl Hasher {
    fn new() -> Self {
        Self {
            sha: Sha256::new(),
            md5: Md5::new(),
            size: 0,
        }
    }

    fn update(&mut self, data: &[u8]) {
        self.sha.update(data);
        self.md5.update(data);
        self.size += data.len() as u64;
    }

    fn finish(self) -> Digests {
        Digests {
            sha256: Sha256Digest(self.sha.finalize().into()),
            md5: self.md5.finalize().into(),
            size: self.size,
        }
    }
}

/// Hashes everything `r` yields.
pub fn hash_reader(mut r: impl Read) -> io::Result<Digests> {
    let mut h = Hasher::new();
    let mut buf = vec![0u8; BUF];
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        h.update(&buf[..n]);
    }
    Ok(h.finish())
}

/// Hashes the file at `path`.
pub fn hash_file(path: &Path) -> io::Result<Digests> {
    hash_reader(File::open(path)?)
}

/// Copies `src` into `dst` (flushed to disk) while hashing the bytes.
pub fn copy_hashed(mut src: impl Read, dst: &mut File) -> io::Result<Digests> {
    let mut h = Hasher::new();
    let mut buf = vec![0u8; BUF];
    loop {
        let n = match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        dst.write_all(&buf[..n])?;
        h.update(&buf[..n]);
    }
    dst.sync_all()?;
    Ok(h.finish())
}

/// SHA-256 of a byte slice (tests, small inputs).
pub fn sha256_of(data: &[u8]) -> Sha256Digest {
    Sha256Digest(Sha256::digest(data).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_digests() {
        let d = hash_reader(&b"abc"[..]).unwrap();
        assert_eq!(
            d.sha256.to_string(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let md5: String = d.md5.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(md5, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(d.size, 3);
        assert_eq!(sha256_of(b"abc"), d.sha256);
    }
}

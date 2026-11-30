//! Resource caps enforced before any decoder touches the data.

use std::fs::File;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{MediaError, Result};

/// Caps applied to every decode. Both are checked *before* decoding: the file size from
/// the file system, the pixel count from the container header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Largest image (width × height) that will be decoded.
    pub max_pixels: u64,
    /// Largest still-image file (RAW included) that will be read.
    pub max_file_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            // 200 MP: above medium-format backs (150 MP), far below what would exhaust
            // the worker's address-space limit at 4 bytes per pixel plus resize buffers.
            max_pixels: 200_000_000,
            max_file_bytes: 1 << 30,
        }
    }
}

impl Limits {
    /// Fails with [`MediaError::TooManyPixels`] when `width × height` exceeds the cap.
    pub fn check_pixels(&self, width: u64, height: u64) -> Result<()> {
        if width == 0 || height == 0 {
            return Err(MediaError::Decode(format!(
                "image has zero dimension {width}x{height}"
            )));
        }
        if width.saturating_mul(height) > self.max_pixels {
            return Err(MediaError::TooManyPixels {
                width,
                height,
                limit: self.max_pixels,
            });
        }
        Ok(())
    }

    /// Opens `path` and fails with [`MediaError::FileTooLarge`] when it exceeds the cap.
    pub fn open_checked(&self, path: &Path) -> Result<(File, u64)> {
        let file = File::open(path).map_err(|e| MediaError::io(path, e))?;
        let size = file.metadata().map_err(|e| MediaError::io(path, e))?.len();
        if size > self.max_file_bytes {
            return Err(MediaError::FileTooLarge {
                size,
                limit: self.max_file_bytes,
            });
        }
        Ok((file, size))
    }

    /// Reads the whole file after the size check.
    pub fn read_checked(&self, path: &Path) -> Result<Vec<u8>> {
        use std::io::Read;
        let (file, size) = self.open_checked(path)?;
        let mut buf = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
        // `take` guards against a file that grows between the check and the read.
        file.take(self.max_file_bytes.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|e| MediaError::io(path, e))?;
        if buf.len() as u64 > self.max_file_bytes {
            return Err(MediaError::FileTooLarge {
                size: buf.len() as u64,
                limit: self.max_file_bytes,
            });
        }
        Ok(buf)
    }
}

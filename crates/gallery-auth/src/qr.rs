//! QR codes as SVG (pairing payloads and otpauth URIs).

use qrcode::render::svg;
use qrcode::{EcLevel, QrCode};

use crate::error::{AuthError, AuthResult};

/// Renders `data` as a standalone SVG document (black on white, with a quiet zone).
pub fn svg(data: &str) -> AuthResult<String> {
    let code = QrCode::with_error_correction_level(data.as_bytes(), EcLevel::M)
        .map_err(|e| AuthError::internal(format!("qr encode: {e}")))?;
    Ok(code
        .render::<svg::Color<'_>>()
        .min_dimensions(256, 256)
        .quiet_zone(true)
        .build())
}

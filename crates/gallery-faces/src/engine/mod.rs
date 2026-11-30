//! The `FaceEngine` trait (DESIGN.md §3.1: a consumer-defined trait) and its
//! implementations:
//!
//! * [`tract`] (feature `tract`, default): pure-Rust ONNX inference of the catalogued
//!   models ([`crate::models`]);
//! * [`ort`] (feature `ort`): ONNX Runtime loaded dynamically at run time
//!   (status: feature `ort` compiles and is lint-clean; it has never been executed; the default pure-Rust tract engine is the tested one);
//! * [`fake::FakeEngine`]: deterministic, model-free, for tests.
//!
//! Engines are pure functions of pixels: they never touch the database, the network or
//! files other than the model files they were built from. All methods block and are
//! called on the job engine's CPU pool.

use image::RgbImage;

use crate::geometry::PixelRect;

pub mod fake;
#[cfg(feature = "ort")]
pub mod ort;
#[cfg(feature = "tract")]
pub mod tract;
pub mod yunet;

/// A detected face in pixels of the image given to [`FaceEngine::detect`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Detection {
    /// Box.
    pub rect: PixelRect,
    /// Left eye, right eye, nose tip, left and right mouth corner (image-left first).
    pub landmarks: [[f32; 2]; 5],
    /// Detector confidence, 0…1.
    pub score: f32,
}

/// What the recogniser expects and produces.
#[derive(Debug, Clone, PartialEq)]
pub struct RecognizerInfo {
    /// Model id stored with every embedding (`face_embeddings.model_id`).
    pub id: String,
    /// Embedding dimension.
    pub dim: usize,
    /// Side of the square canonical crop.
    pub crop_size: u32,
    /// Landmark positions in the canonical crop (see [`crate::align`]).
    pub template: [[f32; 2]; 5],
}

/// Errors of an engine.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    /// A model file is missing, has the wrong checksum, or cannot be loaded.
    #[error("model: {0}")]
    Model(String),
    /// The input cannot be processed (empty image, wrong crop size).
    #[error("input: {0}")]
    Input(String),
    /// Inference failed.
    #[error("inference: {0}")]
    Inference(String),
}

/// Face detection and embedding.
pub trait FaceEngine: Send + Sync + 'static {
    /// Detector model id (`faces.detector_model`, `face_scans.detector`).
    fn detector_id(&self) -> &str;

    /// Recogniser description.
    fn recognizer(&self) -> &RecognizerInfo;

    /// Finds faces in an RGB image (any size; the engine scales internally).
    fn detect(&self, img: &RgbImage) -> Result<Vec<Detection>, EngineError>;

    /// Embeds an aligned canonical crop (`crop_size × crop_size`, RGB). The result is
    /// L2-normalised and finite.
    fn embed(&self, aligned: &RgbImage) -> Result<Vec<f32>, EngineError>;
}

/// Normalises and checks an engine output vector.
pub fn finish_embedding(mut v: Vec<f32>, dim: usize) -> Result<Vec<f32>, EngineError> {
    if v.len() != dim {
        return Err(EngineError::Inference(format!(
            "embedding has {} values, expected {dim}",
            v.len()
        )));
    }
    if !crate::vectors::normalize(&mut v) {
        return Err(EngineError::Inference(
            "embedding is zero or not finite".into(),
        ));
    }
    Ok(v)
}

/// Reads a model file and checks its pinned checksum.
pub fn read_verified(
    dir: &std::path::Path,
    spec: &crate::models::ModelSpec,
) -> Result<Vec<u8>, EngineError> {
    let path = dir.join(spec.file);
    let bytes = std::fs::read(&path).map_err(|e| {
        EngineError::Model(format!(
            "{}: {e} (run `gallery models fetch`)",
            path.display()
        ))
    })?;
    let actual =
        crate::models::sha256_hex(&bytes[..]).map_err(|e| EngineError::Model(e.to_string()))?;
    if actual != spec.sha256 {
        return Err(EngineError::Model(format!(
            "{}: SHA-256 {actual} does not match the pinned {}",
            path.display(),
            spec.sha256
        )));
    }
    Ok(bytes)
}

/// Inference back-end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// `tract-onnx` (feature `tract`).
    Tract,
    /// ONNX Runtime (feature `ort`).
    Ort,
}

/// Loads the engine for `detector` + `recognizer` (catalogue ids) from `dir`.
/// `ort_library` is the ONNX Runtime shared library for [`Backend::Ort`].
pub fn load(
    backend: Backend,
    dir: &std::path::Path,
    detector: &str,
    recognizer: &str,
    params: yunet::YuNetParams,
    ort_library: Option<&std::path::Path>,
) -> Result<std::sync::Arc<dyn FaceEngine>, EngineError> {
    let det = crate::models::find(detector)
        .ok_or_else(|| EngineError::Model(format!("unknown detector model {detector:?}")))?;
    let rec = crate::models::find(recognizer)
        .ok_or_else(|| EngineError::Model(format!("unknown recogniser model {recognizer:?}")))?;
    let _ = (&det, &rec, &params, dir, ort_library);
    match backend {
        #[cfg(feature = "tract")]
        Backend::Tract => Ok(std::sync::Arc::new(tract::TractEngine::load(
            dir, det, rec, params,
        )?)),
        #[cfg(feature = "ort")]
        Backend::Ort => Ok(std::sync::Arc::new(ort::OrtEngine::load(
            dir,
            det,
            rec,
            params,
            ort_library,
        )?)),
        #[allow(unreachable_patterns)]
        other => Err(EngineError::Model(format!(
            "this build has no {other:?} engine (cargo feature not enabled)"
        ))),
    }
}

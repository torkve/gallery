//! ONNX Runtime engine (feature `ort`), with the runtime library loaded dynamically
//! at run time: from `ort_library` (config `faces.ort_library`) or `ORT_DYLIB_PATH`.
//! Nothing is downloaded or bundled at build time.
//!
//! Status: feature `ort` compiles and is lint-clean; it has never been executed; the default pure-Rust tract engine is the tested one.
//!
//! Each model gets a few sessions (ONNX Runtime's `run` needs exclusive access),
//! each with one intra-op and one inter-op thread, so parallelism stays bounded by
//! the job engine's CPU pool.

use std::path::Path;
use std::sync::{Mutex, OnceLock};

use image::RgbImage;
use ort::environment::Environment;
use ort::session::Session;
use ort::value::Tensor;

use super::yunet::{self, YuNetParams};
use super::{Detection, EngineError, FaceEngine, RecognizerInfo, finish_embedding};
use crate::align::ARCFACE_112;
use crate::models::{Family, ModelSpec, PixelInput};

static ENV: OnceLock<Result<Environment, String>> = OnceLock::new();

fn environment(library: Option<&Path>) -> Result<&'static Environment, EngineError> {
    let env = ENV.get_or_init(|| {
        let path = library
            .map(Path::to_path_buf)
            .or_else(|| std::env::var_os("ORT_DYLIB_PATH").map(Into::into))
            .ok_or_else(|| {
                "no ONNX Runtime library: set faces.ort_library or ORT_DYLIB_PATH".to_owned()
            })?;
        ort::init_from(&path)
            .map_err(|e| format!("loading {}: {e}", path.display()))?
            .with_name("gallery-faces")
            .build()
            .map_err(|e| e.to_string())
    });
    env.as_ref().map_err(|e| EngineError::Model(e.clone()))
}

fn err(e: impl std::fmt::Display) -> EngineError {
    EngineError::Inference(e.to_string())
}

/// A small pool of sessions of one model.
struct Sessions(Vec<Mutex<Session>>);

impl Sessions {
    fn new(env: &Environment, bytes: &[u8], n: usize) -> Result<Self, EngineError> {
        let mut v = Vec::with_capacity(n);
        for _ in 0..n.max(1) {
            let s = Session::builder(env)
                .map_err(|e| EngineError::Model(e.to_string()))?
                .with_intra_threads(1)
                .map_err(|e| EngineError::Model(e.to_string()))?
                .with_inter_threads(1)
                .map_err(|e| EngineError::Model(e.to_string()))?
                .commit_from_memory(bytes)
                .map_err(|e| EngineError::Model(e.to_string()))?;
            v.push(Mutex::new(s));
        }
        Ok(Self(v))
    }

    fn with<T>(
        &self,
        f: impl FnOnce(&mut Session) -> Result<T, EngineError>,
    ) -> Result<T, EngineError> {
        for m in &self.0 {
            if let Ok(mut s) = m.try_lock() {
                return f(&mut s);
            }
        }
        let mut s = self.0[0].lock().map_err(|_| err("session poisoned"))?;
        f(&mut s)
    }
}

/// YuNet + an ArcFace-style recogniser on ONNX Runtime.
pub struct OrtEngine {
    detector: &'static ModelSpec,
    fixed_input: Option<u32>,
    params: YuNetParams,
    det: Sessions,
    rec: Sessions,
    recognizer: RecognizerInfo,
    rec_input: PixelInput,
}

impl std::fmt::Debug for OrtEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrtEngine")
            .field("detector", &self.detector.id)
            .field("recognizer", &self.recognizer.id)
            .finish_non_exhaustive()
    }
}

impl OrtEngine {
    /// Loads both models from `dir` (checksums verified).
    pub fn load(
        dir: &Path,
        detector: &'static ModelSpec,
        recognizer: &'static ModelSpec,
        params: YuNetParams,
        library: Option<&Path>,
    ) -> Result<Self, EngineError> {
        let Family::YuNet { fixed_input } = detector.family else {
            return Err(EngineError::Model(format!(
                "{} is not a YuNet detector",
                detector.id
            )));
        };
        let Family::ArcFace112 { dim, input } = recognizer.family else {
            return Err(EngineError::Model(format!(
                "{} is not a recogniser",
                recognizer.id
            )));
        };
        let det_bytes = super::read_verified(dir, detector)?;
        let rec_bytes = super::read_verified(dir, recognizer)?;
        let env = environment(library)?;
        let n = std::thread::available_parallelism()
            .map_or(2, usize::from)
            .clamp(1, 4);
        Ok(Self {
            detector,
            fixed_input,
            params,
            det: Sessions::new(env, &det_bytes, n)?,
            rec: Sessions::new(env, &rec_bytes, n)?,
            recognizer: RecognizerInfo {
                id: recognizer.id.to_owned(),
                dim,
                crop_size: 112,
                template: ARCFACE_112,
            },
            rec_input: input,
        })
    }
}

impl FaceEngine for OrtEngine {
    fn detector_id(&self) -> &str {
        self.detector.id
    }

    fn recognizer(&self) -> &RecognizerInfo {
        &self.recognizer
    }

    fn detect(&self, img: &RgbImage) -> Result<Vec<Detection>, EngineError> {
        let input = yunet::prepare(img, self.params.input_edge, self.fixed_input)?;
        let shape = [1usize, 3, input.height as usize, input.width as usize];
        let tensor = Tensor::from_array((shape, input.data.clone())).map_err(err)?;
        self.det.with(|s| {
            let out = s.run(ort::inputs![tensor]).map_err(err)?;
            let mut views: Vec<&[f32]> = Vec::with_capacity(12);
            for name in yunet::OUTPUTS {
                let v = out
                    .get(name)
                    .ok_or_else(|| EngineError::Model(format!("detector has no output {name}")))?;
                views.push(v.try_extract_tensor::<f32>().map_err(err)?.1);
            }
            let heads: [&[f32]; 12] = views.try_into().map_err(|_| err("expected 12 outputs"))?;
            yunet::decode(&heads, &input, &self.params)
        })
    }

    fn embed(&self, aligned: &RgbImage) -> Result<Vec<f32>, EngineError> {
        if aligned.dimensions() != (112, 112) {
            return Err(EngineError::Input(format!(
                "crop is {:?}, expected 112×112",
                aligned.dimensions()
            )));
        }
        let plane = 112 * 112;
        let mut data = vec![0.0f32; 3 * plane];
        for (x, y, p) in aligned.enumerate_pixels() {
            let i = (y * 112 + x) as usize;
            data[i] = self.rec_input.value(p.0[0]);
            data[plane + i] = self.rec_input.value(p.0[1]);
            data[2 * plane + i] = self.rec_input.value(p.0[2]);
        }
        let tensor = Tensor::from_array(([1usize, 3, 112, 112], data)).map_err(err)?;
        let v = self.rec.with(|s| {
            let out = s.run(ort::inputs![tensor]).map_err(err)?;
            Ok(out[0].try_extract_tensor::<f32>().map_err(err)?.1.to_vec())
        })?;
        finish_embedding(v, self.recognizer.dim)
    }
}

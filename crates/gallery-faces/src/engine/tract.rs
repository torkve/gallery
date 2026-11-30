//! The default engine: pure-Rust ONNX inference with `tract-onnx`.
//!
//! Model files are read once, checked against their pinned SHA-256, and compiled into
//! optimised plans for concrete input shapes. YuNet is compiled per padded input size
//! (a handful of sizes occur: the aspect ratios of the library), kept in a small
//! cache; SFace has a fixed 112 × 112 input.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use image::RgbImage;
use tract_onnx::prelude::*;

use super::yunet::{self, YuNetParams};
use super::{Detection, EngineError, FaceEngine, RecognizerInfo, finish_embedding};
use crate::align::ARCFACE_112;
use crate::models::{Family, ModelKind, ModelSpec, PixelInput};

type Plan = Arc<TypedRunnableModel>;

/// A compiled detector: input size, plan, output index of each head of [`yunet::OUTPUTS`].
type CachedPlan = ((u32, u32), Plan, [usize; 12]);

/// Detector plans kept for distinct input sizes.
const PLAN_CACHE: usize = 12;

fn model_err(e: impl std::fmt::Display) -> EngineError {
    EngineError::Model(e.to_string())
}

fn infer_err(e: impl std::fmt::Display) -> EngineError {
    EngineError::Inference(e.to_string())
}

fn compile(bytes: &[u8], shape: [usize; 4]) -> Result<(Plan, Vec<String>), EngineError> {
    let model = tract_onnx::onnx()
        .model_for_read(&mut &bytes[..])
        .map_err(model_err)?
        .with_input_fact(0, f32::fact(shape).into())
        .map_err(model_err)?;
    let names: Vec<String> = model
        .output_outlets()
        .map_err(model_err)?
        .iter()
        .map(|o| {
            model
                .outlet_label(*o)
                .map(str::to_owned)
                .unwrap_or_else(|| model.node(o.node).name.clone())
        })
        .collect();
    let plan = model
        .into_optimized()
        .map_err(model_err)?
        .into_runnable()
        .map_err(model_err)?;
    Ok((plan, names))
}

/// YuNet + an ArcFace-style recogniser on tract.
pub struct TractEngine {
    detector: &'static ModelSpec,
    detector_bytes: Vec<u8>,
    fixed_input: Option<u32>,
    params: YuNetParams,
    plans: Mutex<VecDeque<CachedPlan>>,
    recognizer: RecognizerInfo,
    rec_input: PixelInput,
    rec_plan: Plan,
}

impl std::fmt::Debug for TractEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TractEngine")
            .field("detector", &self.detector.id)
            .field("recognizer", &self.recognizer.id)
            .finish_non_exhaustive()
    }
}

impl TractEngine {
    /// Loads and compiles both models from `dir`.
    pub fn load(
        dir: &Path,
        detector: &'static ModelSpec,
        recognizer: &'static ModelSpec,
        params: YuNetParams,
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
        if detector.kind != ModelKind::Detector || recognizer.kind != ModelKind::Recognizer {
            return Err(EngineError::Model(
                "detector/recogniser kinds swapped".into(),
            ));
        }
        if !recognizer.engines.contains(&"tract") || !detector.engines.contains(&"tract") {
            return Err(EngineError::Model(format!(
                "{} / {} cannot run on tract (use the ort engine)",
                detector.id, recognizer.id
            )));
        }
        let detector_bytes = super::read_verified(dir, detector)?;
        let rec_bytes = super::read_verified(dir, recognizer)?;
        let (rec_plan, _) = compile(&rec_bytes, [1, 3, 112, 112])?;
        let engine = Self {
            detector,
            detector_bytes,
            fixed_input,
            params,
            plans: Mutex::new(VecDeque::new()),
            recognizer: RecognizerInfo {
                id: recognizer.id.to_owned(),
                dim,
                crop_size: 112,
                template: ARCFACE_112,
            },
            rec_input: input,
            rec_plan,
        };
        Ok(engine)
    }

    fn plan_for(&self, w: u32, h: u32) -> Result<(Plan, [usize; 12]), EngineError> {
        {
            let plans = self
                .plans
                .lock()
                .map_err(|_| infer_err("plan cache poisoned"))?;
            if let Some((_, p, order)) = plans.iter().find(|(k, _, _)| *k == (w, h)) {
                return Ok((p.clone(), *order));
            }
        }
        let (plan, names) = compile(&self.detector_bytes, [1, 3, h as usize, w as usize])?;
        let mut order = [0usize; 12];
        for (i, want) in yunet::OUTPUTS.iter().enumerate() {
            order[i] = names.iter().position(|n| n == want).ok_or_else(|| {
                EngineError::Model(format!("detector has no output {want}: {names:?}"))
            })?;
        }
        let mut plans = self
            .plans
            .lock()
            .map_err(|_| infer_err("plan cache poisoned"))?;
        if !plans.iter().any(|(k, _, _)| *k == (w, h)) {
            if plans.len() >= PLAN_CACHE {
                plans.pop_front();
            }
            plans.push_back(((w, h), plan.clone(), order));
        }
        Ok((plan, order))
    }
}

impl FaceEngine for TractEngine {
    fn detector_id(&self) -> &str {
        self.detector.id
    }

    fn recognizer(&self) -> &RecognizerInfo {
        &self.recognizer
    }

    fn detect(&self, img: &RgbImage) -> Result<Vec<Detection>, EngineError> {
        let input = yunet::prepare(img, self.params.input_edge, self.fixed_input)?;
        let (plan, order) = self.plan_for(input.width, input.height)?;
        let tensor = Tensor::from_shape(
            &[1, 3, input.height as usize, input.width as usize],
            &input.data,
        )
        .map_err(infer_err)?;
        let out = plan.run(tvec!(tensor.into())).map_err(infer_err)?;
        let mut views: Vec<&[f32]> = Vec::with_capacity(12);
        for &i in &order {
            let t = out
                .get(i)
                .ok_or_else(|| infer_err(format!("missing output {i}")))?;
            views.push(
                t.try_as_plain_ram()
                    .map_err(infer_err)?
                    .as_slice::<f32>()
                    .map_err(infer_err)?,
            );
        }
        let heads: [&[f32]; 12] = views
            .try_into()
            .map_err(|_| infer_err("expected 12 outputs"))?;
        yunet::decode(&heads, &input, &self.params)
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
        let tensor = Tensor::from_shape(&[1, 3, 112, 112], &data).map_err(infer_err)?;
        let out = self.rec_plan.run(tvec!(tensor.into())).map_err(infer_err)?;
        let v = out
            .first()
            .ok_or_else(|| infer_err("no output"))?
            .try_as_plain_ram()
            .map_err(infer_err)?
            .as_slice::<f32>()
            .map_err(infer_err)?
            .to_vec();
        finish_embedding(v, self.recognizer.dim)
    }
}

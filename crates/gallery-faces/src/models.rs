//! The model catalogue (`gallery models list|fetch|verify`) and model-file checks.
//!
//! Every entry is pinned by URL (a fixed commit) and SHA-256; the licence is recorded
//! as stated at the source (checksums are the git-LFS object ids of the pinned
//! commit). This module never touches the network: the CLI downloads and hands the bytes to
//! [`install`], which verifies them before the file appears under its final name.
//! Engines verify the checksum again when they load a model ([`verify_file`]).

use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// What a model does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelKind {
    /// Face detector with five landmarks.
    Detector,
    /// Face embedding.
    Recognizer,
}

/// Pre/post-processing family (how an engine runs the model).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// OpenCV YuNet: BGR 0…255 NCHW input padded to a multiple of 32; twelve output
    /// heads `cls/obj/bbox/kps × stride 8/16/32` (see [`crate::engine::yunet`]).
    YuNet {
        /// Fixed input side, or `None` when the model accepts any H × W.
        fixed_input: Option<u32>,
    },
    /// ArcFace-style recogniser: RGB NCHW 112 × 112, aligned onto the ArcFace template;
    /// output not normalised.
    ArcFace112 {
        /// Embedding dimension.
        dim: usize,
        /// What the graph expects as pixel values.
        input: PixelInput,
    },
}

/// Pixel values a recogniser's graph expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelInput {
    /// 0…255; the graph normalises itself (OpenCV Zoo SFace, ONNX Zoo ArcFace).
    Raw255,
    /// `(v − 127.5) / 127.5`, i.e. −1…1, applied before the graph (InsightFace).
    Centered,
}

impl PixelInput {
    /// The value fed to the graph for an 8-bit channel value.
    pub fn value(self, byte: u8) -> f32 {
        match self {
            PixelInput::Raw255 => f32::from(byte),
            PixelInput::Centered => (f32::from(byte) - 127.5) / 127.5,
        }
    }
}

/// Default thresholds of a recogniser (cosine similarity).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RecognizerDefaults {
    /// Suggest above this.
    pub match_threshold: f32,
    /// Cluster graph edges above this.
    pub cluster_threshold: f32,
}

/// One catalogued model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelSpec {
    /// Id (config value, `face_embeddings.model_id`, `faces.detector_model`).
    pub id: &'static str,
    /// Kind.
    pub kind: ModelKind,
    /// Engine family.
    pub family: Family,
    /// File name in the models directory.
    pub file: &'static str,
    /// Download URL, pinned to a commit.
    pub url: &'static str,
    /// SHA-256 of the file (lowercase hex).
    pub sha256: &'static str,
    /// Size in bytes.
    pub size: u64,
    /// Licence as stated at the source.
    pub licence: &'static str,
    /// Where the licence is stated.
    pub licence_url: &'static str,
    /// Caveats shown by `gallery models list`.
    pub note: &'static str,
    /// Engines that can run it (`tract`, `ort`).
    pub engines: &'static [&'static str],
    /// Recogniser thresholds.
    pub defaults: Option<RecognizerDefaults>,
}

/// The catalogue. The default detector is `yunet-2026may` (same weights as 2023mar,
/// dynamic input size); the default recogniser `sface-2021dec`.
pub const CATALOGUE: &[ModelSpec] = &[
    ModelSpec {
        id: "yunet-2026may",
        kind: ModelKind::Detector,
        family: Family::YuNet { fixed_input: None },
        file: "face_detection_yunet_2026may.onnx",
        url: "https://media.githubusercontent.com/media/opencv/opencv_zoo/48b10fa505aeb51fbd127fc60a5c660040e823b7/models/face_detection_yunet/face_detection_yunet_2026may.onnx",
        sha256: "ebafce4e3c118d6554634be5c27ab333b4c047a9a8c3faf1d7cf93101c22f0f0",
        size: 229_738,
        licence: "MIT (Copyright (c) 2020 Shiqi Yu)",
        licence_url: "https://github.com/opencv/opencv_zoo/blob/48b10fa505aeb51fbd127fc60a5c660040e823b7/models/face_detection_yunet/LICENSE",
        note: "OpenCV Zoo YuNet; weights identical to 2023mar, input H×W dynamic",
        engines: &["tract", "ort"],
        defaults: None,
    },
    ModelSpec {
        id: "yunet-2023mar",
        kind: ModelKind::Detector,
        family: Family::YuNet {
            fixed_input: Some(640),
        },
        file: "face_detection_yunet_2023mar.onnx",
        url: "https://media.githubusercontent.com/media/opencv/opencv_zoo/48b10fa505aeb51fbd127fc60a5c660040e823b7/models/face_detection_yunet/face_detection_yunet_2023mar.onnx",
        sha256: "8f2383e4dd3cfbb4553ea8718107fc0423210dc964f9f4280604804ed2552fa4",
        size: 232_589,
        licence: "MIT (Copyright (c) 2020 Shiqi Yu)",
        licence_url: "https://github.com/opencv/opencv_zoo/blob/48b10fa505aeb51fbd127fc60a5c660040e823b7/models/face_detection_yunet/LICENSE",
        note: "OpenCV Zoo YuNet; input fixed at 640×640 (letterboxed)",
        engines: &["tract", "ort"],
        defaults: None,
    },
    ModelSpec {
        id: "sface-2021dec",
        kind: ModelKind::Recognizer,
        family: Family::ArcFace112 {
            dim: 128,
            input: PixelInput::Raw255,
        },
        file: "face_recognition_sface_2021dec.onnx",
        url: "https://media.githubusercontent.com/media/opencv/opencv_zoo/48b10fa505aeb51fbd127fc60a5c660040e823b7/models/face_recognition_sface/face_recognition_sface_2021dec.onnx",
        sha256: "0ba9fbfa01b5270c96627c4ef784da859931e02f04419c829e83484087c34e79",
        size: 38_696_353,
        licence: "Apache-2.0",
        licence_url: "https://github.com/opencv/opencv_zoo/blob/48b10fa505aeb51fbd127fc60a5c660040e823b7/models/face_recognition_sface/LICENSE",
        note: "OpenCV Zoo SFace (128-d); upstream zhongyy/SFace has no licence file, the grant is OpenCV Zoo's",
        engines: &["tract", "ort"],
        defaults: Some(RecognizerDefaults {
            match_threshold: 0.42,
            cluster_threshold: 0.48,
        }),
    },
    ModelSpec {
        id: "arcface-r100-int8",
        kind: ModelKind::Recognizer,
        family: Family::ArcFace112 {
            dim: 512,
            input: PixelInput::Raw255,
        },
        file: "arcfaceresnet100-11-int8.onnx",
        url: "https://huggingface.co/onnxmodelzoo/arcfaceresnet100-11-int8/resolve/c0ec783c5907f34e089495d6d0428e847fcededa/arcfaceresnet100-11-int8.onnx",
        sha256: "c625ca68a422418c48aa84f73341337e0a92b111f327909005d1eec07c95f936",
        size: 65_764_892,
        licence: "Apache-2.0 (as stated by the ONNX Model Zoo)",
        licence_url: "https://github.com/onnx/models/blob/main/validated/vision/body_analysis/arcface/README.md",
        note: "ONNX Model Zoo ArcFace LResNet100E-IR (512-d, int8 QLinear ops: ONNX Runtime only); \
               trained on MS-Celeb-1M, provenance relative to InsightFace's non-commercial \
               weights unclear — owner opt-in",
        engines: &["ort"],
        defaults: Some(RecognizerDefaults {
            match_threshold: 0.40,
            cluster_threshold: 0.42,
        }),
    },
    ModelSpec {
        id: "arcface-w600k-r50",
        kind: ModelKind::Recognizer,
        family: Family::ArcFace112 {
            dim: 512,
            input: PixelInput::Centered,
        },
        file: "w600k_r50.onnx",
        url: "https://huggingface.co/public-data/insightface/resolve/33c1063c49c785b7652d3fd529f86fa4f149392b/models/buffalo_l/w600k_r50.onnx",
        sha256: "4c06341c33c2ca1f86781dab0e829f88ad5b64be9fba56e56bc9ebdefc619e43",
        size: 174_383_860,
        licence: "InsightFace model licence: non-commercial research use only",
        licence_url: "https://github.com/deepinsight/insightface#license",
        note: "InsightFace buffalo_l recogniser (ArcFace ResNet-50 trained on WebFace600K, 512-d); \
               the file is byte-identical to the one in the official buffalo_l.zip; owner \
               opt-in because of the licence",
        engines: &["tract", "ort"],
        // Measured with `examples/faces_eval` (tract): impostor pairs reach 0.24
        // (identical twins 0.71), genuine pairs have a median of 0.66.
        defaults: Some(RecognizerDefaults {
            match_threshold: 0.35,
            cluster_threshold: 0.45,
        }),
    },
];

/// Default detector id.
pub const DEFAULT_DETECTOR: &str = "yunet-2026may";
/// Default recogniser id.
pub const DEFAULT_RECOGNIZER: &str = "sface-2021dec";

/// The catalogue entry `id`.
pub fn find(id: &str) -> Option<&'static ModelSpec> {
    CATALOGUE.iter().find(|m| m.id == id)
}

/// State of a model file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileState {
    /// Not present.
    Missing,
    /// Present with the pinned checksum.
    Ok,
    /// Present with another checksum.
    Mismatch {
        /// Its SHA-256.
        actual: String,
    },
}

/// Lowercase hex SHA-256 of a reader.
pub fn sha256_hex(mut r: impl Read) -> io::Result<String> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Path of `spec` in `dir`.
pub fn path_in(dir: &Path, spec: &ModelSpec) -> PathBuf {
    dir.join(spec.file)
}

/// Checks the file of `spec` in `dir`.
pub fn verify_file(dir: &Path, spec: &ModelSpec) -> io::Result<FileState> {
    let p = path_in(dir, spec);
    let f = match File::open(&p) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(FileState::Missing),
        Err(e) => return Err(e),
    };
    let actual = sha256_hex(BufReader::new(f))?;
    Ok(if actual == spec.sha256 {
        FileState::Ok
    } else {
        FileState::Mismatch { actual }
    })
}

/// Writes `r` to the file of `spec` in `dir` atomically: into a temporary file in
/// `dir` (at most `spec.size` bytes), verified against the pinned SHA-256, fsynced,
/// then renamed. A mismatch leaves no file behind.
pub fn install(dir: &Path, spec: &ModelSpec, r: impl Read) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".download-")
        .tempfile_in(dir)?;
    let mut h = Sha256::new();
    let mut limited = r.take(spec.size + 1);
    let mut buf = vec![0u8; 1 << 16];
    let mut total = 0u64;
    loop {
        let n = limited.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        h.update(&buf[..n]);
        tmp.write_all(&buf[..n])?;
    }
    if total != spec.size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: got {total} bytes, expected {}", spec.id, spec.size),
        ));
    }
    let actual: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if actual != spec.sha256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{}: SHA-256 {actual} does not match the pinned {}",
                spec.id, spec.sha256
            ),
        ));
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path_in(dir, spec)).map_err(|e| e.error)?;
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_is_consistent() {
        for m in CATALOGUE {
            assert_eq!(m.sha256.len(), 64, "{}", m.id);
            assert!(
                m.sha256
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            );
            assert!(m.url.starts_with("https://"));
            assert_eq!(
                m.kind == ModelKind::Recognizer,
                m.defaults.is_some(),
                "{}",
                m.id
            );
            assert_eq!(CATALOGUE.iter().filter(|o| o.id == m.id).count(), 1);
        }
        assert!(find(DEFAULT_DETECTOR).is_some_and(|m| m.kind == ModelKind::Detector));
        assert!(find(DEFAULT_RECOGNIZER).is_some_and(|m| m.kind == ModelKind::Recognizer));
    }

    #[test]
    fn pixel_input_scales_as_the_graph_expects() {
        assert_eq!(PixelInput::Raw255.value(0), 0.0);
        assert_eq!(PixelInput::Raw255.value(255), 255.0);
        assert_eq!(PixelInput::Centered.value(0), -1.0);
        assert_eq!(PixelInput::Centered.value(255), 1.0);
        assert!(PixelInput::Centered.value(128).abs() < 0.005);
        // The InsightFace recogniser normalises outside the graph; the OpenCV Zoo
        // and ONNX Zoo ones inside it.
        let input = |id: &str| match find(id).map(|m| m.family) {
            Some(Family::ArcFace112 { input, .. }) => input,
            other => panic!("{id}: {other:?}"),
        };
        assert_eq!(input("arcface-w600k-r50"), PixelInput::Centered);
        assert_eq!(input("sface-2021dec"), PixelInput::Raw255);
        assert_eq!(input("arcface-r100-int8"), PixelInput::Raw255);
    }

    #[test]
    fn install_verifies_and_is_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let data = b"hello model".to_vec();
        let spec = ModelSpec {
            id: "test",
            kind: ModelKind::Detector,
            family: Family::YuNet { fixed_input: None },
            file: "m.onnx",
            url: "https://example.invalid/m.onnx",
            sha256: "e7f3e9b04d8bfa2d0f2a0d0c9bd8b6a5f1d5c2e3b9b0a1c8d7e6f5a4b3c2d1e0",
            size: data.len() as u64,
            licence: "",
            licence_url: "",
            note: "",
            engines: &[],
            defaults: None,
        };
        assert!(install(dir.path(), &spec, &data[..]).is_err());
        assert_eq!(verify_file(dir.path(), &spec).unwrap(), FileState::Missing);
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "no temp file left"
        );
        let good = ModelSpec {
            sha256: Box::leak(sha256_hex(&data[..]).unwrap().into_boxed_str()),
            ..spec
        };
        install(dir.path(), &good, &data[..]).unwrap();
        assert_eq!(verify_file(dir.path(), &good).unwrap(), FileState::Ok);
        let longer = [&data[..], b"x"].concat();
        assert!(install(dir.path(), &good, &longer[..]).is_err());
        std::fs::write(path_in(dir.path(), &good), b"tampered").unwrap();
        assert!(matches!(
            verify_file(dir.path(), &good).unwrap(),
            FileState::Mismatch { .. }
        ));
    }
}

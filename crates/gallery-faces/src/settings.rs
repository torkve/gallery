//! Run-time settings of the faces domain (from `[faces]` in `gallery.toml`; the
//! server maps its configuration onto this struct).

use crate::quality::QualityParams;

/// Recognition and clustering thresholds of one recogniser model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Thresholds {
    /// Cosine similarity to a confirmed face above which a face is suggested.
    pub match_threshold: f32,
    /// Stricter similarity above which a suggestion is confirmed automatically
    /// (`None`: never).
    pub auto_confirm_threshold: Option<f32>,
    /// Cosine similarity for an edge of the clustering kNN graph.
    pub cluster_threshold: f32,
}

/// Settings of the faces domain.
#[derive(Debug, Clone, PartialEq)]
pub struct FacesSettings {
    /// Recognition and clustering thresholds (for the configured recogniser).
    pub thresholds: Thresholds,
    /// Faces below this quality are stored but neither clustered nor matched.
    pub min_quality: f32,
    /// Smallest cluster shown (and kept) by clustering.
    pub min_cluster_size: usize,
    /// Neighbours per face in the clustering graph.
    pub cluster_k: usize,
    /// Longest edge of the oriented image the pipeline analyses.
    pub analysis_edge: u32,
    /// Quality ramps.
    pub quality: QualityParams,
    /// Longest edge of `GET /faces/{id}/crop`.
    pub crop_size: u32,
}

impl Default for FacesSettings {
    fn default() -> Self {
        Self {
            thresholds: Thresholds {
                match_threshold: 0.42,
                auto_confirm_threshold: None,
                cluster_threshold: 0.48,
            },
            min_quality: 0.45,
            min_cluster_size: 3,
            cluster_k: 16,
            analysis_edge: 2048,
            quality: QualityParams::default(),
            crop_size: 256,
        }
    }
}

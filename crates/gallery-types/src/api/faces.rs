//! `/faces*` and `POST /media/{id}/faces` (DESIGN.md §8, §9.3).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::common::Cursor;
use crate::example::Example;
use crate::faces::{FaceBox, FaceSource, FaceState};
use crate::ids::{FaceClusterId, FaceId, MediaId, PersonId};

/// A face.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FaceInfo {
    /// Id.
    pub id: FaceId,
    /// Media item.
    pub media_id: MediaId,
    /// Box in the oriented, uncropped original.
    #[serde(rename = "box")]
    pub bbox: FaceBox,
    /// State.
    pub state: FaceState,
    /// Origin.
    pub source: FaceSource,
    /// Assigned (confirmed/manual) or suggested person.
    pub person_id: Option<PersonId>,
    /// Name of `person_id`.
    pub person_name: Option<String>,
    /// Similarity of a suggestion, 0…1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f32>,
    /// Detector quality, 0…1 (low-quality faces are not clustered).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<f32>,
}

impl Example for FaceInfo {
    fn example() -> Self {
        Self {
            id: FaceId(311),
            media_id: MediaId(1201),
            bbox: FaceBox::example(),
            state: FaceState::Confirmed,
            source: FaceSource::Detector,
            person_id: Some(PersonId(5)),
            person_name: Some("Мария".into()),
            score: None,
            quality: Some(0.92),
        }
    }
}

/// `GET /faces/clusters` query and `GET /faces/suggestions` query.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FacesQuery {
    /// Suggestions only for this person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<PersonId>,
    /// Page size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Cursor>,
}

impl Example for FacesQuery {
    fn example() -> Self {
        Self {
            person: Some(PersonId(5)),
            ..Self::default()
        }
    }
}

/// An unnamed cluster of similar faces (largest first).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FaceCluster {
    /// Cluster label (stable until the next re-clustering).
    pub id: FaceClusterId,
    /// Faces in the cluster.
    pub size: u64,
    /// Up to 12 representative faces.
    pub sample: Vec<FaceInfo>,
}

impl Example for FaceCluster {
    fn example() -> Self {
        let mut f = FaceInfo::example();
        f.state = FaceState::Detected;
        f.person_id = None;
        f.person_name = None;
        Self {
            id: FaceClusterId(19),
            size: 57,
            sample: vec![f],
        }
    }
}

/// `POST /faces/{id}/confirm` body: confirm the suggestion, or assign to
/// `person_id` when given.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfirmFaceRequest {
    /// Person to confirm as (default: the suggested person).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_id: Option<PersonId>,
}

impl Example for ConfirmFaceRequest {
    fn example() -> Self {
        Self::default()
    }
}

/// `POST /faces/{id}/assign`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AssignFaceRequest {
    /// Person.
    pub person_id: PersonId,
}

impl Example for AssignFaceRequest {
    fn example() -> Self {
        Self {
            person_id: PersonId(5),
        }
    }
}

/// `POST /media/{id}/faces`: a manual box, optionally assigned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CreateFaceRequest {
    /// Box in the oriented, uncropped original.
    #[serde(rename = "box")]
    pub bbox: FaceBox,
    /// Person to assign.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_id: Option<PersonId>,
}

impl Example for CreateFaceRequest {
    fn example() -> Self {
        Self {
            bbox: FaceBox::example(),
            person_id: Some(PersonId(5)),
        }
    }
}

/// `GET /faces/clusters/{id}/faces` query: the cluster's faces, best quality first.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ClusterFacesQuery {
    /// Page size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Cursor>,
}

impl Example for ClusterFacesQuery {
    fn example() -> Self {
        Self {
            limit: Some(100),
            cursor: None,
        }
    }
}

/// `POST /faces/clusters/{id}/assign`: assign every face of the cluster to an
/// existing person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AssignClusterRequest {
    /// Person.
    pub person_id: PersonId,
}

impl Example for AssignClusterRequest {
    fn example() -> Self {
        Self {
            person_id: PersonId(5),
        }
    }
}

/// `POST /faces/clusters/{id}/assign` response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AssignClusterResponse {
    /// The person after the assignment.
    pub person: crate::api::people::PersonSummary,
    /// Faces confirmed for the person.
    pub assigned: u64,
    /// Faces left alone because they were rejected for this person earlier (they
    /// stay unassigned).
    pub skipped_rejected: u64,
}

impl Example for AssignClusterResponse {
    fn example() -> Self {
        Self {
            person: crate::api::people::PersonSummary::example(),
            assigned: 56,
            skipped_rejected: 1,
        }
    }
}

/// `POST /faces/clusters/{id}/dismiss` and `POST /faces/clusters/{id}/restore`
/// response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClusterDismissResponse {
    /// Cluster label.
    pub cluster_id: FaceClusterId,
    /// Faces dismissed (or restored).
    pub faces: u64,
}

impl Example for ClusterDismissResponse {
    fn example() -> Self {
        Self {
            cluster_id: FaceClusterId(19),
            faces: 57,
        }
    }
}

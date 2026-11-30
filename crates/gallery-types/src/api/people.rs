//! `/people*` (DESIGN.md §8, §9.3, §11.3 "People").

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::common::{Cursor, double_option};
use crate::example::{Example, example_time};
use crate::ids::{DeviceId, FaceClusterId, FaceId, PersonId};
use crate::time::Timestamp;

/// `GET /people` query.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PeopleQuery {
    /// Include hidden people (default false).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    /// Name substring.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q: Option<String>,
    /// Page size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Cursor>,
}

impl Example for PeopleQuery {
    fn example() -> Self {
        Self::default()
    }
}

/// A person in lists (ordered by name).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PersonSummary {
    /// Id.
    pub id: PersonId,
    /// Name.
    pub name: String,
    /// Hidden from the People view.
    pub hidden: bool,
    /// Face used as the avatar (`GET /faces/{id}/crop`).
    pub cover_face_id: Option<FaceId>,
    /// Confirmed faces.
    pub face_count: u64,
    /// Pending suggestions.
    pub suggestion_count: u64,
}

impl Example for PersonSummary {
    fn example() -> Self {
        Self {
            id: PersonId(5),
            name: "Мария".into(),
            hidden: false,
            cover_face_id: Some(FaceId(311)),
            face_count: 412,
            suggestion_count: 17,
        }
    }
}

string_enum! {
    /// Kind of external identity linked to a person (`person_links.source`).
    pub enum PersonLinkSource {
        /// A phone contact (`external_id` = contact identifier on `device_id`).
        Contact => "contact",
        /// A phone album declared "this is the person" (`external_id` = album id).
        Album => "album",
        /// A macOS Photos person (`external_id` = Photos person UUID).
        Apple => "apple",
    }
}

/// A link between a person and an external identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PersonLink {
    /// Kind.
    pub source: PersonLinkSource,
    /// External identifier.
    pub external_id: String,
    /// Device the identifier belongs to (contacts, albums).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<DeviceId>,
    /// Display label (contact or album name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl Example for PersonLink {
    fn example() -> Self {
        Self {
            source: PersonLinkSource::Album,
            external_id: "B84E1E5C-3E0A-4F1B-9D7E-2C1A3B4D5E6F/L0/040".into(),
            device_id: Some(DeviceId(3)),
            label: Some("Маша".into()),
        }
    }
}

/// `DELETE /people/{id}/links` query: the identity of the link to remove.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PersonLinkQuery {
    /// Kind.
    pub source: PersonLinkSource,
    /// External identifier.
    pub external_id: String,
    /// Device the identifier belongs to (contacts, albums).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<DeviceId>,
}

impl Example for PersonLinkQuery {
    fn example() -> Self {
        let l = PersonLink::example();
        Self {
            source: l.source,
            external_id: l.external_id,
            device_id: l.device_id,
        }
    }
}

/// `GET /people/{id}` and mutation responses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PersonDetail {
    /// Summary.
    #[serde(flatten)]
    pub summary: PersonSummary,
    /// External links.
    pub links: Vec<PersonLink>,
    /// Creation time.
    pub created_at: Timestamp,
}

impl Example for PersonDetail {
    fn example() -> Self {
        Self {
            summary: PersonSummary::example(),
            links: vec![PersonLink::example()],
            created_at: example_time(-86_400 * 100),
        }
    }
}

/// `POST /people`: create a named person from a cluster and/or faces; the faces
/// become confirmed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CreatePersonRequest {
    /// Name.
    pub name: String,
    /// Confirm every face of this cluster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster_id: Option<FaceClusterId>,
    /// Confirm these faces.
    #[serde(default)]
    pub faces: Vec<FaceId>,
}

impl Example for CreatePersonRequest {
    fn example() -> Self {
        Self {
            name: "Мария".into(),
            cluster_id: Some(FaceClusterId(19)),
            faces: Vec::new(),
        }
    }
}

/// `PATCH /people/{id}`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UpdatePersonRequest {
    /// Rename.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Hide / unhide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    /// Choose the cover face (`null` = automatic).
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub cover_face_id: Option<Option<FaceId>>,
}

impl Example for UpdatePersonRequest {
    fn example() -> Self {
        Self {
            name: Some("Мария Иванова".into()),
            ..Self::default()
        }
    }
}

/// `POST /people/merge`: faces and links of `people` move to `into`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MergePeopleRequest {
    /// People to merge.
    pub people: Vec<PersonId>,
    /// Surviving person.
    pub into: PersonId,
}

impl Example for MergePeopleRequest {
    fn example() -> Self {
        Self {
            people: vec![PersonId(9)],
            into: PersonId(5),
        }
    }
}

/// `GET /people/{id}/faces` query: the person's faces, newest first.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PersonFacesQuery {
    /// Only faces in this state: `confirmed`, `manual` (a box drawn by a user) or
    /// `suggested`. Default: all three.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<crate::faces::FaceState>,
    /// Page size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Cursor>,
}

impl Example for PersonFacesQuery {
    fn example() -> Self {
        Self {
            state: Some(crate::faces::FaceState::Confirmed),
            ..Self::default()
        }
    }
}

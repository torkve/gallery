//! `/events*` (DESIGN.md §7.2, §9.2).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::common::{Cursor, double_option};
use crate::api::media::SortOrder;
use crate::example::{Example, example_time};
use crate::ids::{EventId, MediaId};
use crate::time::Timestamp;

/// `GET /events` query (newest first unless `order=asc`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EventListQuery {
    /// Name substring (case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q: Option<String>,
    /// Direction by earliest capture time (default `desc`); events without dated media
    /// come last in both directions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<SortOrder>,
    /// Page size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Cursor>,
}

impl Example for EventListQuery {
    fn example() -> Self {
        Self {
            q: Some("ночи".into()),
            ..Self::default()
        }
    }
}

/// An event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EventInfo {
    /// Id.
    pub id: EventId,
    /// Name; `null` = unnamed (UI shows the date range).
    pub name: Option<String>,
    /// Comment.
    pub comment: Option<String>,
    /// Cover media.
    pub primary_media_id: Option<MediaId>,
    /// Earliest capture time of its media.
    pub start: Option<Timestamp>,
    /// Latest capture time of its media.
    pub end: Option<Timestamp>,
    /// Number of (non-trashed) media.
    pub media_count: u64,
    /// Created automatically by the event rule (joinable by later imports of the day).
    pub auto: bool,
    /// Creation time.
    pub created_at: Timestamp,
}

impl Example for EventInfo {
    fn example() -> Self {
        Self {
            id: EventId(77),
            name: Some("Белые ночи".into()),
            comment: None,
            primary_media_id: Some(MediaId(1201)),
            start: Some(example_time(-3600)),
            end: Some(example_time(7200)),
            media_count: 143,
            auto: true,
            created_at: example_time(3600),
        }
    }
}

/// `POST /events`: create an event from a selection (media move out of their
/// previous events).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CreateEventRequest {
    /// Name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Comment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    /// Members (may be empty).
    #[serde(default)]
    #[schemars(length(max = 10000))]
    pub media: Vec<MediaId>,
}

impl Example for CreateEventRequest {
    fn example() -> Self {
        Self {
            name: Some("Дача, июнь".into()),
            comment: None,
            media: vec![MediaId(1201), MediaId(1202)],
        }
    }
}

/// `PATCH /events/{id}`: absent = unchanged, `null` = clear.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UpdateEventRequest {
    /// Name.
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<Option<String>>,
    /// Comment.
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub comment: Option<Option<String>>,
}

impl Example for UpdateEventRequest {
    fn example() -> Self {
        Self {
            name: Some(Some("Белые ночи 2024".into())),
            comment: None,
        }
    }
}

/// `POST /events/merge`: moves all media of `events` into `into` and deletes the
/// others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MergeEventsRequest {
    /// Events to merge (may include `into`).
    pub events: Vec<EventId>,
    /// Surviving event.
    pub into: EventId,
}

impl Example for MergeEventsRequest {
    fn example() -> Self {
        Self {
            events: vec![EventId(77), EventId(78)],
            into: EventId(77),
        }
    }
}

/// `POST /events/{id}/split`: moves `media` into a new event; returns the new event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SplitEventRequest {
    /// Media (members of the event) to move.
    #[schemars(length(max = 10000))]
    pub media: Vec<MediaId>,
    /// Name of the new event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Example for SplitEventRequest {
    fn example() -> Self {
        Self {
            media: vec![MediaId(1250), MediaId(1251)],
            name: Some("Вечер".into()),
        }
    }
}

/// `POST /events/{id}/primary`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SetPrimaryRequest {
    /// A member of the event.
    pub media_id: MediaId,
}

impl Example for SetPrimaryRequest {
    fn example() -> Self {
        Self {
            media_id: MediaId(1202),
        }
    }
}

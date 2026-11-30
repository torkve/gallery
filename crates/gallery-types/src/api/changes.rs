//! `GET /changes?since=` — change-log feed (DESIGN.md §4.2, §9.4).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::changes::{ChangeEntity, ChangeOp, ChangeSeq};
use crate::example::{Example, example_time};
use crate::time::Timestamp;

/// Query: changes with `seq > since`, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ChangesQuery {
    /// Last sequence number the client has applied (0 = from the beginning).
    #[serde(default)]
    pub since: ChangeSeq,
    /// Page size (1…500, default 100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl Example for ChangesQuery {
    fn example() -> Self {
        Self {
            since: ChangeSeq(10_412),
            limit: Some(500),
        }
    }
}

/// One change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Change {
    /// Sequence number.
    pub seq: ChangeSeq,
    /// Entity kind.
    pub entity: ChangeEntity,
    /// Entity id.
    pub id: i64,
    /// Operation.
    pub op: ChangeOp,
    /// When.
    pub at: Timestamp,
}

/// Response. Unlike keyset lists, the position is the integer `cursor`, which the
/// client stores and sends back as `since`. When `reset` is true the log was
/// truncated past `since`: the client must reload everything and continue from
/// `cursor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChangesResponse {
    /// Changes, oldest first.
    pub items: Vec<Change>,
    /// Sequence number to send as `since` next time.
    pub cursor: ChangeSeq,
    /// More changes are available right away.
    pub more: bool,
    /// The client's position is older than the retained log.
    pub reset: bool,
}

impl Example for ChangesResponse {
    fn example() -> Self {
        Self {
            items: vec![Change {
                seq: ChangeSeq(10_413),
                entity: ChangeEntity::Media,
                id: 1201,
                op: ChangeOp::Update,
                at: example_time(10),
            }],
            cursor: ChangeSeq(10_413),
            more: false,
            reset: false,
        }
    }
}

/// `GET /changes/head`: the newest position of the change log. A client that has just
/// loaded its state starts polling `/changes?since=<cursor>` from here instead of
/// walking the whole log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChangesHead {
    /// Sequence number of the newest change (`0` when the log is empty).
    pub cursor: ChangeSeq,
}

impl Example for ChangesHead {
    fn example() -> Self {
        Self {
            cursor: ChangeSeq(10_413),
        }
    }
}

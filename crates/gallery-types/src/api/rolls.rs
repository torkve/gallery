//! `/rolls` — import rolls ("last import", DESIGN.md §9.2).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::example::{Example, example_time};
use crate::ids::{DeviceId, ImportRollId, UserId};
use crate::time::Timestamp;

string_enum! {
    /// Where an import roll came from (`import_rolls.source`).
    pub enum RollSource {
        /// Shotwell import.
        Shotwell => "shotwell",
        /// Web upload.
        Web => "web",
        /// Phone upload.
        Device => "device",
        /// `gallery import`.
        Cli => "cli",
        /// Filesystem reconcile / watcher.
        Reconcile => "reconcile",
    }
}

/// An import roll (newest first).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ImportRoll {
    /// Id.
    pub id: ImportRollId,
    /// Start time.
    pub started_at: Timestamp,
    /// Source.
    pub source: RollSource,
    /// Importing user.
    pub user_id: Option<UserId>,
    /// Uploading device.
    pub device_id: Option<DeviceId>,
    /// Media in the roll.
    pub media_count: u64,
}

impl Example for ImportRoll {
    fn example() -> Self {
        Self {
            id: ImportRollId(5),
            started_at: example_time(3600),
            source: RollSource::Device,
            user_id: Some(UserId(1)),
            device_id: Some(DeviceId(3)),
            media_count: 42,
        }
    }
}

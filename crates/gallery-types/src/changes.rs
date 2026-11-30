//! Change-log vocabulary (`change_log(seq, entity, entity_id, op)`, DESIGN.md §4.2).
//!
//! Every mutation appends a row in the same transaction. Clients use the feed
//! (`GET /changes?since=`) for incremental refresh; the server uses it for cache
//! invalidation.

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

string_enum! {
    /// The kind of entity a change-log row refers to; `entity_id` is that table's id.
    pub enum ChangeEntity {
        /// `media` row, including its tags, faces summary, edits and files.
        Media => "media",
        /// `events` row.
        Event => "event",
        /// `tags` row (rename, re-parent, delete).
        Tag => "tag",
        /// `persons` row.
        Person => "person",
        /// `faces` row.
        Face => "face",
        /// `saved_searches` row.
        SavedSearch => "saved_search",
        /// `places` row.
        Place => "place",
        /// `import_rolls` row.
        ImportRoll => "import_roll",
        /// `users` row (admin views).
        User => "user",
        /// `devices` row.
        Device => "device",
        /// `settings` row (entity id 0).
        Setting => "setting",
    }
}

string_enum! {
    /// What happened to the entity.
    pub enum ChangeOp {
        /// Created.
        Insert => "insert",
        /// Modified (any field or relation).
        Update => "update",
        /// Removed. For media this means purged, not trashed (trashing is an update).
        Delete => "delete",
    }
}

/// A change-log sequence number (`change_log.seq`). `ChangeSeq(0)` is "before the first
/// change".
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize)]
#[serde(transparent)]
pub struct ChangeSeq(pub i64);

impl<'de> Deserialize<'de> for ChangeSeq {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = i64::deserialize(d)?;
        if raw < 0 {
            return Err(serde::de::Error::custom("ChangeSeq must not be negative"));
        }
        Ok(Self(raw))
    }
}

impl JsonSchema for ChangeSeq {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "ChangeSeq".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "integer",
            "format": "int64",
            "minimum": 0,
            "description": "Change-log sequence number; 0 = before the first change",
        })
    }
}

#[cfg(feature = "sqlite")]
mod sql {
    use rusqlite::types::{FromSql, FromSqlResult, ToSql, ToSqlOutput, ValueRef};

    use super::ChangeSeq;

    impl ToSql for ChangeSeq {
        fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
            Ok(ToSqlOutput::from(self.0))
        }
    }

    impl FromSql for ChangeSeq {
        fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
            value.as_i64().map(Self)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_seq_is_non_negative() {
        assert_eq!(
            serde_json::from_str::<ChangeSeq>("0").unwrap(),
            ChangeSeq(0)
        );
        assert!(serde_json::from_str::<ChangeSeq>("-1").is_err());
    }
}

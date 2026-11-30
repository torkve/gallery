//! The search query AST (DESIGN.md §4.2 "Saved searches").
//!
//! Saved searches store this AST as `saved_searches.query_json`, and the `/media`
//! filter parameters are translated into the same AST, so there is one query builder.
//! It covers every Shotwell saved-search criterion (text fields, media type, flag,
//! modified, rating, date) plus the server's own filters.
//!
//! Wire form: an object with an `"op"` discriminator, e.g.
//! `{"op":"all","of":[{"op":"rating","cmp":"gte","value":3},{"op":"flagged","value":true}]}`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::InvalidValue;
use crate::geo::BBox;
use crate::ids::{EventId, ImportRollId, PersonId, PlaceId, TagId};
use crate::media::{MediaFormat, Rating};
use crate::time::LocalDate;

/// Maximum nesting depth accepted by [`SearchQuery::validate`].
pub const MAX_DEPTH: usize = 16;
/// Maximum number of nodes accepted by [`SearchQuery::validate`].
pub const MAX_NODES: usize = 256;

/// A boolean search expression over media.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SearchQuery {
    /// Every sub-expression matches (empty = everything).
    All {
        /// Operands.
        of: Vec<SearchQuery>,
    },
    /// At least one sub-expression matches (empty = nothing).
    Any {
        /// Operands.
        of: Vec<SearchQuery>,
    },
    /// The sub-expression does not match.
    Not {
        /// Operand.
        of: Box<SearchQuery>,
    },
    /// Text criterion (Shotwell "text" search).
    Text {
        /// Which text to look at.
        field: TextField,
        /// How to compare.
        mode: TextMode,
        /// Comparison value (ignored by `is_set` / `is_not_set`). Compared by
        /// [`crate::tags::name_key`] (case-insensitive, Unicode-aware).
        #[serde(default)]
        value: String,
    },
    /// Media kind (`raw` = photos whose master format is RAW).
    Kind {
        /// Wanted kind.
        kind: KindFilter,
    },
    /// Master file format.
    Format {
        /// Wanted format.
        format: MediaFormat,
    },
    /// Flag state.
    Flagged {
        /// Wanted state.
        value: bool,
    },
    /// Whether the item has non-identity edits or an edited version.
    Modified {
        /// Wanted state.
        value: bool,
    },
    /// One kind of modification (Shotwell's "internal" / "external" changes):
    /// non-identity edits, or an externally edited version.
    ModifiedBy {
        /// Which modification.
        change: ModifiedChange,
        /// Wanted state.
        value: bool,
    },
    /// Rating comparison.
    Rating {
        /// Comparison operator.
        cmp: Cmp,
        /// Right-hand side.
        value: Rating,
    },
    /// Capture date (local calendar day of `taken_local`).
    Taken {
        /// Date criterion.
        cmp: DateCmp,
        /// First date (`on`, `after`, `before`, `between`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        date: Option<LocalDate>,
        /// Second date (`between`, inclusive).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<LocalDate>,
    },
    /// Attached to a tag; `descendants` includes the tag's subtree.
    Tag {
        /// The tag.
        tag: TagId,
        /// Include descendants of `tag`.
        #[serde(default = "default_true")]
        descendants: bool,
    },
    /// No tag attached.
    Untagged,
    /// Member of an event.
    Event {
        /// The event.
        event: EventId,
    },
    /// Not in any event.
    NoEvent,
    /// Shows a confirmed face of a person.
    Person {
        /// The person.
        person: PersonId,
    },
    /// Reverse-geocoded to a place.
    Place {
        /// The place.
        place: PlaceId,
    },
    /// Located inside a bounding box.
    Within {
        /// The box.
        bbox: BBox,
    },
    /// Has (or lacks) a location.
    HasLocation {
        /// Wanted state.
        value: bool,
    },
    /// Imported in an import roll.
    Roll {
        /// The roll.
        roll: ImportRollId,
    },
}

fn default_true() -> bool {
    true
}

string_enum! {
    /// Text a [`SearchQuery::Text`] criterion inspects.
    pub enum TextField {
        /// Any of the fields below.
        Any => "any",
        /// `media.title`.
        Title => "title",
        /// `media.comment`.
        Comment => "comment",
        /// Names of attached tags (and their ancestors).
        Tag => "tag",
        /// Event name.
        EventName => "event_name",
        /// Master file name.
        FileName => "file_name",
        /// Person names of confirmed faces.
        Person => "person",
        /// Place name.
        Place => "place",
    }
}

string_enum! {
    /// Text comparison mode (Shotwell's text search contexts).
    pub enum TextMode {
        /// Substring.
        Contains => "contains",
        /// Whole-value equality.
        IsExactly => "is_exactly",
        /// Prefix.
        StartsWith => "starts_with",
        /// Suffix.
        EndsWith => "ends_with",
        /// Not a substring.
        DoesNotContain => "does_not_contain",
        /// Field is set and non-empty.
        IsSet => "is_set",
        /// Field is unset or empty.
        IsNotSet => "is_not_set",
    }
}

string_enum! {
    /// Media kind filter.
    pub enum KindFilter {
        /// Photos (including RAW).
        Photo => "photo",
        /// Videos.
        Video => "video",
        /// Photos whose master is a RAW file.
        Raw => "raw",
    }
}

string_enum! {
    /// Which modification a [`SearchQuery::ModifiedBy`] criterion looks at.
    pub enum ModifiedChange {
        /// Edits made in the application (non-identity `edits_json`; Shotwell
        /// `INTERNAL_CHANGES`).
        Edits => "edits",
        /// An externally edited version (`edited` file; Shotwell `EXTERNAL_CHANGES`).
        EditedVersion => "edited_version",
    }
}

string_enum! {
    /// Numeric comparison.
    pub enum Cmp {
        /// Equal.
        Eq => "eq",
        /// Greater than or equal ("and higher").
        Gte => "gte",
        /// Less than or equal ("and lower").
        Lte => "lte",
    }
}

string_enum! {
    /// Date comparison.
    pub enum DateCmp {
        /// On `date`.
        On => "on",
        /// Strictly after `date`.
        After => "after",
        /// Strictly before `date`.
        Before => "before",
        /// From `date` to `until`, inclusive.
        Between => "between",
        /// No capture time recorded.
        Unset => "unset",
    }
}

impl SearchQuery {
    /// Checks size limits and that date criteria carry the dates they need.
    pub fn validate(&self) -> Result<(), InvalidValue> {
        let mut nodes = 0usize;
        self.validate_inner(1, &mut nodes)
    }

    fn validate_inner(&self, depth: usize, nodes: &mut usize) -> Result<(), InvalidValue> {
        *nodes += 1;
        if depth > MAX_DEPTH {
            return Err(InvalidValue::new("SearchQuery", "nested too deeply"));
        }
        if *nodes > MAX_NODES {
            return Err(InvalidValue::new("SearchQuery", "too many nodes"));
        }
        match self {
            Self::All { of } | Self::Any { of } => {
                for q in of {
                    q.validate_inner(depth + 1, nodes)?;
                }
                Ok(())
            }
            Self::Not { of } => of.validate_inner(depth + 1, nodes),
            Self::Taken { cmp, date, until } => {
                let ok = match cmp {
                    DateCmp::Unset => true,
                    DateCmp::Between => matches!((date, until), (Some(a), Some(b)) if a <= b),
                    DateCmp::On | DateCmp::After | DateCmp::Before => date.is_some(),
                };
                if ok {
                    Ok(())
                } else {
                    Err(InvalidValue::new(
                        "SearchQuery",
                        "date criterion is incomplete",
                    ))
                }
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ast_round_trip() {
        let q = SearchQuery::All {
            of: vec![
                SearchQuery::Rating {
                    cmp: Cmp::Gte,
                    value: Rating::new(3).unwrap(),
                },
                SearchQuery::Not {
                    of: Box::new(SearchQuery::Text {
                        field: TextField::Tag,
                        mode: TextMode::Contains,
                        value: "дача".into(),
                    }),
                },
                SearchQuery::Taken {
                    cmp: DateCmp::Between,
                    date: Some("2020-01-01".parse().unwrap()),
                    until: Some("2020-12-31".parse().unwrap()),
                },
                SearchQuery::Untagged,
            ],
        };
        q.validate().unwrap();
        let v = serde_json::to_value(&q).unwrap();
        assert_eq!(v["op"], "all");
        assert_eq!(
            v["of"][0],
            serde_json::json!({"op":"rating","cmp":"gte","value":3})
        );
        assert_eq!(v["of"][3], serde_json::json!({"op":"untagged"}));
        assert_eq!(serde_json::from_value::<SearchQuery>(v).unwrap(), q);
    }

    #[test]
    fn tag_descendants_defaults_to_true() {
        let q: SearchQuery = serde_json::from_str(r#"{"op":"tag","tag":4}"#).unwrap();
        assert_eq!(
            q,
            SearchQuery::Tag {
                tag: TagId(4),
                descendants: true
            }
        );
    }

    #[test]
    fn limits() {
        let mut q = SearchQuery::Untagged;
        for _ in 0..MAX_DEPTH {
            q = SearchQuery::Not { of: Box::new(q) };
        }
        assert!(q.validate().is_err());
        let bad = SearchQuery::Taken {
            cmp: DateCmp::On,
            date: None,
            until: None,
        };
        assert!(bad.validate().is_err());
    }
}

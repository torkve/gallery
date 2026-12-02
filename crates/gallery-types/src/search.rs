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
use crate::ids::{DeviceId, EventId, ImportRollId, PersonId, PlaceId, RootId, TagId};
use crate::media::{MediaFormat, MediaOrigin, Rating};
use crate::time::LocalDate;

/// Maximum nesting depth accepted by [`SearchQuery::validate`].
pub const MAX_DEPTH: usize = 16;
/// Maximum number of nodes accepted by [`SearchQuery::validate`].
pub const MAX_NODES: usize = 256;
/// Longest accepted [`SearchQuery::Folder`] path, in characters.
pub const MAX_FOLDER_PATH_CHARS: usize = 1024;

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
    /// Whether the master file is missing from disk (Shotwell's "missing files").
    Offline {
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
    /// Master file in a directory of a library root.
    Folder {
        /// The library root.
        root: RootId,
        /// Directory relative to the root, `/`-separated, without leading or trailing
        /// `/`; `""` is the root itself.
        path: String,
        /// Include the directory's subdirectories.
        #[serde(default)]
        recursive: bool,
    },
    /// Where the item was imported from; `device` narrows `origin: device` to one
    /// paired device (only with that origin).
    Origin {
        /// The origin.
        origin: MediaOrigin,
        /// The uploading device (`origin` must be `device`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<DeviceId>,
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
            Self::Folder { path, .. } => {
                if path.chars().count() > MAX_FOLDER_PATH_CHARS {
                    Err(InvalidValue::new("SearchQuery", "folder path is too long"))
                } else if path.starts_with('/') || path.ends_with('/') || path.contains("//") {
                    Err(InvalidValue::new(
                        "SearchQuery",
                        "folder path must be relative, without empty segments or a trailing `/`",
                    ))
                } else {
                    Ok(())
                }
            }
            Self::Origin {
                origin,
                device: Some(_),
            } if *origin != MediaOrigin::Device => Err(InvalidValue::new(
                "SearchQuery",
                "an origin device requires origin `device`",
            )),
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
                SearchQuery::Offline { value: true },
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
        assert_eq!(v["of"][4], serde_json::json!({"op":"offline","value":true}));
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
    fn folder_paths() {
        let folder = |path: &str| SearchQuery::Folder {
            root: RootId(1),
            path: path.into(),
            recursive: false,
        };
        for ok in ["", "2024", "2024/05", "Дача/Лето 2024"] {
            assert!(folder(ok).validate().is_ok(), "{ok:?}");
        }
        for bad in ["/2024", "2024/", "2024//05", "/"] {
            assert!(folder(bad).validate().is_err(), "{bad:?}");
        }
        assert!(
            folder(&"я".repeat(MAX_FOLDER_PATH_CHARS))
                .validate()
                .is_ok()
        );
        assert!(
            folder(&"я".repeat(MAX_FOLDER_PATH_CHARS + 1))
                .validate()
                .is_err()
        );
        let q: SearchQuery =
            serde_json::from_str(r#"{"op":"folder","root":1,"path":"2024"}"#).unwrap();
        assert_eq!(
            q,
            SearchQuery::Folder {
                root: RootId(1),
                path: "2024".into(),
                recursive: false
            }
        );
    }

    #[test]
    fn origin_round_trip_and_validate() {
        let q = SearchQuery::Origin {
            origin: MediaOrigin::Device,
            device: Some(DeviceId(3)),
        };
        q.validate().unwrap();
        let v = serde_json::to_value(&q).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"op":"origin","origin":"device","device":3})
        );
        assert_eq!(serde_json::from_value::<SearchQuery>(v).unwrap(), q);
        // Without a device the field is absent on the wire and optional on input.
        let plain = SearchQuery::Origin {
            origin: MediaOrigin::Shotwell,
            device: None,
        };
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            serde_json::json!({"op":"origin","origin":"shotwell"})
        );
        let parsed: SearchQuery =
            serde_json::from_str(r#"{"op":"origin","origin":"shotwell"}"#).unwrap();
        assert_eq!(parsed, plain);
        for origin in MediaOrigin::ALL {
            let any = SearchQuery::Origin {
                origin: *origin,
                device: None,
            };
            assert!(any.validate().is_ok(), "{origin:?}");
            let with_device = SearchQuery::Origin {
                origin: *origin,
                device: Some(DeviceId(1)),
            };
            assert_eq!(
                with_device.validate().is_ok(),
                *origin == MediaOrigin::Device,
                "{origin:?} with a device"
            );
        }
        assert!(serde_json::from_str::<SearchQuery>(r#"{"op":"origin","origin":"nope"}"#).is_err());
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

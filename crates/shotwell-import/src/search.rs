//! Saved searches: `SavedSearchDBTable` and its six criteria tables
//! (`db/SavedSearchDBTable.vala`, `searches/SearchBoolean.vala`).

use crate::ids::SavedSearchId;
use crate::model::{Rating, ShotwellTime};

macro_rules! db_enum {
    ($(#[$doc:meta])* $name:ident { $($(#[$vdoc:meta])* $variant:ident = $text:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($(#[$vdoc])* $variant),+
        }

        impl $name {
            /// Decodes the text stored by Shotwell (`from_string`); `None` if unknown.
            pub fn from_db(text: &str) -> Option<Self> {
                match text {
                    $($text => Some(Self::$variant),)+
                    _ => None,
                }
            }

            /// The text Shotwell stores (`to_string`).
            pub fn as_db(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }
        }
    };
}

db_enum!(
    /// `SavedSearchDBTable.operator` (`SearchOperator`).
    SearchOperator {
        /// Any condition matches.
        Any = "ANY",
        /// All conditions match.
        All = "ALL",
        /// No condition matches.
        None = "NONE",
    }
);

db_enum!(
    /// `search_type` column of every criteria table (`SearchCondition.SearchType`).
    SearchType {
        /// Any text field.
        AnyText = "ANY_TEXT",
        /// Title.
        Title = "TITLE",
        /// Tag name.
        Tag = "TAG",
        /// Comment.
        Comment = "COMMENT",
        /// Event name.
        EventName = "EVENT_NAME",
        /// File name.
        FileName = "FILE_NAME",
        /// Face (person) name.
        Face = "FACE",
        /// Media type.
        MediaType = "MEDIA_TYPE",
        /// Flag state.
        FlagState = "FLAG_STATE",
        /// Modification state.
        ModifiedState = "MODIFIED_STATE",
        /// Rating.
        Rating = "RATING",
        /// Exposure date.
        Date = "DATE",
    }
);

db_enum!(
    /// `SavedSearchDBTable_Text.context` (`SearchConditionText.Context`).
    TextContext {
        /// Contains.
        Contains = "CONTAINS",
        /// Equals.
        IsExactly = "IS_EXACTLY",
        /// Prefix.
        StartsWith = "STARTS_WITH",
        /// Suffix.
        EndsWith = "ENDS_WITH",
        /// Does not contain.
        DoesNotContain = "DOES_NOT_CONTAIN",
        /// Field empty.
        IsNotSet = "IS_NOT_SET",
        /// Field non-empty.
        IsSet = "IS_SET",
    }
);

db_enum!(
    /// `SavedSearchDBTable_MediaType.context`.
    MediaTypeContext {
        /// Is.
        Is = "IS",
        /// Is not.
        IsNot = "IS_NOT",
    }
);

db_enum!(
    /// `SavedSearchDBTable_MediaType.type`.
    SearchMediaType {
        /// Any photo.
        PhotoAll = "PHOTO_ALL",
        /// RAW photos.
        PhotoRaw = "PHOTO_RAW",
        /// Videos.
        Video = "VIDEO",
    }
);

db_enum!(
    /// `SavedSearchDBTable_Flagged.flag_state`.
    FlagState {
        /// Flagged.
        Flagged = "FLAGGED",
        /// Not flagged.
        Unflagged = "UNFLAGGED",
    }
);

db_enum!(
    /// `SavedSearchDBTable_Modified.context`.
    ModifiedContext {
        /// Has.
        Has = "HAS",
        /// Has not.
        HasNo = "HAS_NO",
    }
);

db_enum!(
    /// `SavedSearchDBTable_Modified.modified_state`.
    ModifiedState {
        /// Any modification.
        Modified = "MODIFIED",
        /// Edited inside Shotwell.
        InternalChanges = "INTERNAL_CHANGES",
        /// Edited externally.
        ExternalChanges = "EXTERNAL_CHANGES",
    }
);

db_enum!(
    /// `SavedSearchDBTable_Rating.context`.
    RatingContext {
        /// ≥.
        AndHigher = "AND_HIGHER",
        /// =.
        Only = "ONLY",
        /// ≤.
        AndLower = "AND_LOWER",
    }
);

db_enum!(
    /// `SavedSearchDBTable_Date.context`.
    DateContext {
        /// Same local day as `date_one`.
        Exact = "EXACT",
        /// On or after `date_one`.
        After = "AFTER",
        /// On or before `date_one`.
        Before = "BEFORE",
        /// Between `date_one` and `date_two`.
        Between = "BETWEEN",
        /// No exposure time.
        IsNotSet = "IS_NOT_SET",
    }
);

/// One criterion. `row_id` is the id in its criteria table; `search_type` is the stored
/// `search_type` column (for the text table it selects the field).
#[derive(Debug, Clone, PartialEq)]
pub enum SearchCondition {
    /// `SavedSearchDBTable_Text`.
    Text {
        /// Row id.
        row_id: i64,
        /// Field searched.
        search_type: SearchType,
        /// Match mode.
        context: TextContext,
        /// `text` (NULL is `None`).
        text: Option<String>,
    },
    /// `SavedSearchDBTable_MediaType`.
    MediaType {
        /// Row id.
        row_id: i64,
        /// Stored search type (normally `MEDIA_TYPE`).
        search_type: SearchType,
        /// Is / is not.
        context: MediaTypeContext,
        /// Media type.
        media_type: SearchMediaType,
    },
    /// `SavedSearchDBTable_Flagged`.
    Flagged {
        /// Row id.
        row_id: i64,
        /// Stored search type (normally `FLAG_STATE`).
        search_type: SearchType,
        /// State.
        state: FlagState,
    },
    /// `SavedSearchDBTable_Modified`.
    Modified {
        /// Row id.
        row_id: i64,
        /// Stored search type (normally `MODIFIED_STATE`).
        search_type: SearchType,
        /// Has / has not.
        context: ModifiedContext,
        /// Which modification.
        state: ModifiedState,
    },
    /// `SavedSearchDBTable_Rating`.
    Rating {
        /// Row id.
        row_id: i64,
        /// Stored search type (normally `RATING`).
        search_type: SearchType,
        /// Rating (clamped like `Rating.unserialize`).
        rating: Rating,
        /// Comparison.
        context: RatingContext,
    },
    /// `SavedSearchDBTable_Date`.
    Date {
        /// Row id.
        row_id: i64,
        /// Stored search type (normally `DATE`).
        search_type: SearchType,
        /// Comparison.
        context: DateContext,
        /// `date_one`: a Unix time; Shotwell interprets it in the local zone
        /// (`DateTime.from_unix_local`).
        date_one: ShotwellTime,
        /// `date_two` (only used by `BETWEEN`; Shotwell swaps the two if reversed).
        date_two: ShotwellTime,
    },
}

/// A saved search with its conditions, in Shotwell's load order: text, media type,
/// flagged, modified, rating, date criteria, each by row id.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedSearch {
    /// `id`.
    pub id: SavedSearchId,
    /// `name`.
    pub name: String,
    /// `operator`.
    pub operator: SearchOperator,
    /// Conditions.
    pub conditions: Vec<SearchCondition>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_roundtrip() {
        for t in [
            "ANY_TEXT",
            "TITLE",
            "TAG",
            "COMMENT",
            "EVENT_NAME",
            "FILE_NAME",
            "FACE",
            "MEDIA_TYPE",
            "FLAG_STATE",
            "MODIFIED_STATE",
            "RATING",
            "DATE",
        ] {
            assert_eq!(SearchType::from_db(t).map(SearchType::as_db), Some(t));
        }
        assert_eq!(SearchOperator::from_db("NONE"), Some(SearchOperator::None));
        assert_eq!(SearchOperator::from_db("any"), None);
        assert_eq!(DateContext::from_db("BETWEEN"), Some(DateContext::Between));
    }
}

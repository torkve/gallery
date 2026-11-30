//! Shotwell saved searches → [`SearchQuery`] (`searches/SearchBoolean.vala`).
//!
//! Operators: `ALL` → `all`, `ANY` → `any`, `NONE` → `not(any)`. Criteria:
//!
//! | Shotwell | Query |
//! |---|---|
//! | text (title, tag, comment, event name, file name, face, any) × 7 contexts | `text` with the same field and mode (`FACE` → `person`) |
//! | media type `IS` / `IS_NOT` photo / RAW / video | `kind`, negated by `not` |
//! | flagged / unflagged | `flagged` |
//! | modified `HAS` / `HAS_NO` any / internal / external | `modified` / `modified_by` (`HAS_NO` only matches photos, as in Shotwell) |
//! | rating `AND_HIGHER` / `ONLY` / `AND_LOWER` | `rating` `gte` / `eq` / `lte` |
//! | date `EXACT` / `AFTER` / `BEFORE` / `BETWEEN` / `IS_NOT_SET` | `taken` `on` / `after` (day before) / `before` / `between` / `unset` |
//!
//! Shotwell's dates are local midnights (`DateTime.local(y, m, d, 0, 0, 0)`), compared
//! with the instant of the exposure time; the query compares local calendar days, which
//! is the same thing for midnights in the library zone. Other differences are reported.

use gallery_types::media::Rating;
use gallery_types::search::{
    Cmp, DateCmp, KindFilter, ModifiedChange, SearchQuery, TextField, TextMode,
};
use shotwell_import::{
    DateContext, FlagState, MediaTypeContext, ModifiedContext, ModifiedState, RatingContext,
    SavedSearch, SearchCondition, SearchMediaType, SearchOperator, SearchType, ShotwellTime,
    TextContext,
};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use super::clock::Clock;

/// Converts one saved search; lossy details go to `notes`.
pub(crate) fn convert(s: &SavedSearch, clock: &Clock, notes: &mut Vec<String>) -> SearchQuery {
    let of: Vec<SearchQuery> = s
        .conditions
        .iter()
        .map(|c| condition(c, clock, notes))
        .collect();
    match s.operator {
        SearchOperator::All => SearchQuery::All { of },
        SearchOperator::Any => SearchQuery::Any { of },
        SearchOperator::None => SearchQuery::Not {
            of: Box::new(SearchQuery::Any { of }),
        },
    }
}

fn not(q: SearchQuery) -> SearchQuery {
    SearchQuery::Not { of: Box::new(q) }
}

const NOTHING: SearchQuery = SearchQuery::Any { of: Vec::new() };
const EVERYTHING: SearchQuery = SearchQuery::All { of: Vec::new() };

fn text_field(t: SearchType) -> Option<TextField> {
    Some(match t {
        SearchType::AnyText => TextField::Any,
        SearchType::Title => TextField::Title,
        SearchType::Tag => TextField::Tag,
        SearchType::Comment => TextField::Comment,
        SearchType::EventName => TextField::EventName,
        SearchType::FileName => TextField::FileName,
        SearchType::Face => TextField::Person,
        _ => return None,
    })
}

fn text_mode(c: TextContext) -> TextMode {
    match c {
        TextContext::Contains => TextMode::Contains,
        TextContext::IsExactly => TextMode::IsExactly,
        TextContext::StartsWith => TextMode::StartsWith,
        TextContext::EndsWith => TextMode::EndsWith,
        TextContext::DoesNotContain => TextMode::DoesNotContain,
        TextContext::IsNotSet => TextMode::IsNotSet,
        TextContext::IsSet => TextMode::IsSet,
    }
}

fn has_diacritics(s: &str) -> bool {
    s.nfd().any(is_combining_mark)
}

fn date(
    clock: &Clock,
    t: ShotwellTime,
    what: &str,
    notes: &mut Vec<String>,
) -> Option<gallery_types::LocalDate> {
    match clock.local_date(t) {
        Some((d, midnight)) => {
            if !midnight {
                notes.push(format!(
                    "{what} {} is not a local midnight in {}; compared by its day {d}",
                    t.0,
                    clock.name()
                ));
            }
            Some(d)
        }
        None => {
            notes.push(format!("{what} {} is out of range", t.0));
            None
        }
    }
}

fn condition(c: &SearchCondition, clock: &Clock, notes: &mut Vec<String>) -> SearchQuery {
    match c {
        SearchCondition::Text {
            row_id,
            search_type,
            context,
            text,
        } => {
            let mode = text_mode(*context);
            let Some(field) = text_field(*search_type) else {
                // Shotwell's text predicate looks at no field for other search types.
                notes.push(format!(
                    "text criterion #{row_id} has search type {}: it never matches in Shotwell",
                    search_type.as_db()
                ));
                return if mode == TextMode::DoesNotContain {
                    EVERYTHING
                } else {
                    NOTHING
                };
            };
            let value = text.clone().unwrap_or_default();
            if has_diacritics(&value) {
                notes.push(format!(
                    "text criterion #{row_id} {value:?}: Shotwell ignores diacritics, the \
                     gallery compares them"
                ));
            }
            if field == TextField::Any {
                notes.push(format!(
                    "text criterion #{row_id}: \"any text\" also searches place names"
                ));
            }
            SearchQuery::Text { field, mode, value }
        }
        SearchCondition::MediaType {
            context,
            media_type,
            ..
        } => {
            let kind = match media_type {
                SearchMediaType::PhotoAll => KindFilter::Photo,
                SearchMediaType::PhotoRaw => KindFilter::Raw,
                SearchMediaType::Video => KindFilter::Video,
            };
            let q = SearchQuery::Kind { kind };
            match context {
                MediaTypeContext::Is => q,
                MediaTypeContext::IsNot => not(q),
            }
        }
        SearchCondition::Flagged { state, .. } => SearchQuery::Flagged {
            value: *state == FlagState::Flagged,
        },
        SearchCondition::Modified { context, state, .. } => {
            let value = *context == ModifiedContext::Has;
            let q = match state {
                ModifiedState::Modified => SearchQuery::Modified { value },
                ModifiedState::InternalChanges => SearchQuery::ModifiedBy {
                    change: ModifiedChange::Edits,
                    value,
                },
                ModifiedState::ExternalChanges => SearchQuery::ModifiedBy {
                    change: ModifiedChange::EditedVersion,
                    value,
                },
            };
            if value {
                q
            } else {
                // Shotwell's modified predicate is false for every video.
                SearchQuery::All {
                    of: vec![
                        SearchQuery::Kind {
                            kind: KindFilter::Photo,
                        },
                        q,
                    ],
                }
            }
        }
        SearchCondition::Rating {
            rating, context, ..
        } => {
            let value = Rating::new(rating.get()).unwrap_or_default();
            let cmp = match context {
                RatingContext::AndHigher => Cmp::Gte,
                RatingContext::Only => Cmp::Eq,
                RatingContext::AndLower => Cmp::Lte,
            };
            SearchQuery::Rating { cmp, value }
        }
        SearchCondition::Date {
            row_id,
            context,
            date_one,
            date_two,
            ..
        } => {
            let what = format!("date criterion #{row_id}");
            match context {
                DateContext::IsNotSet => SearchQuery::Taken {
                    cmp: DateCmp::Unset,
                    date: None,
                    until: None,
                },
                DateContext::Exact => match date(clock, *date_one, &what, notes) {
                    Some(d) => SearchQuery::Taken {
                        cmp: DateCmp::On,
                        date: Some(d),
                        until: None,
                    },
                    None => NOTHING,
                },
                DateContext::After => match date(clock, *date_one, &what, notes) {
                    // On or after `d` = strictly after the day before.
                    Some(d) => match d.0.previous_day() {
                        Some(prev) => SearchQuery::Taken {
                            cmp: DateCmp::After,
                            date: Some(gallery_types::LocalDate(prev)),
                            until: None,
                        },
                        None => EVERYTHING,
                    },
                    None => NOTHING,
                },
                DateContext::Before => match date(clock, *date_one, &what, notes) {
                    Some(d) => SearchQuery::Taken {
                        cmp: DateCmp::Before,
                        date: Some(d),
                        until: None,
                    },
                    None => NOTHING,
                },
                DateContext::Between => {
                    // Shotwell swaps the dates unless the second is later.
                    let (a, b) = if date_two.0 > date_one.0 {
                        (*date_one, *date_two)
                    } else {
                        (*date_two, *date_one)
                    };
                    match (date(clock, a, &what, notes), date(clock, b, &what, notes)) {
                        (Some(a), Some(b)) => SearchQuery::Taken {
                            cmp: DateCmp::Between,
                            date: Some(a.min(b)),
                            until: Some(a.max(b)),
                        },
                        _ => NOTHING,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shotwell_import::SavedSearchId;

    fn clock() -> Clock {
        Clock::new("Europe/Moscow").unwrap()
    }

    fn search(op: SearchOperator, conditions: Vec<SearchCondition>) -> SavedSearch {
        SavedSearch {
            id: SavedSearchId(1),
            name: "s".into(),
            operator: op,
            conditions,
        }
    }

    fn json(q: &SearchQuery) -> serde_json::Value {
        serde_json::to_value(q).unwrap()
    }

    #[test]
    fn operators_and_simple_criteria() {
        let s = search(
            SearchOperator::None,
            vec![
                SearchCondition::Flagged {
                    row_id: 1,
                    search_type: SearchType::FlagState,
                    state: FlagState::Unflagged,
                },
                SearchCondition::MediaType {
                    row_id: 2,
                    search_type: SearchType::MediaType,
                    context: MediaTypeContext::IsNot,
                    media_type: SearchMediaType::PhotoRaw,
                },
                SearchCondition::Rating {
                    row_id: 3,
                    search_type: SearchType::Rating,
                    rating: shotwell_import::Rating::clamped(-1),
                    context: RatingContext::AndLower,
                },
            ],
        );
        let mut notes = Vec::new();
        let q = convert(&s, &clock(), &mut notes);
        q.validate().unwrap();
        assert_eq!(
            json(&q),
            serde_json::json!({"op": "not", "of": {"op": "any", "of": [
                {"op": "flagged", "value": false},
                {"op": "not", "of": {"op": "kind", "kind": "raw"}},
                {"op": "rating", "cmp": "lte", "value": -1},
            ]}})
        );
        assert!(notes.is_empty());
    }

    #[test]
    fn modified_and_dates() {
        let midnight = ShotwellTime(1_563_051_600); // 2019-07-14 00:00 MSK
        let later = ShotwellTime(1_577_826_000); // 2020-01-01 00:00 MSK
        let s = search(
            SearchOperator::All,
            vec![
                SearchCondition::Modified {
                    row_id: 1,
                    search_type: SearchType::ModifiedState,
                    context: ModifiedContext::HasNo,
                    state: ModifiedState::ExternalChanges,
                },
                SearchCondition::Date {
                    row_id: 2,
                    search_type: SearchType::Date,
                    context: DateContext::After,
                    date_one: midnight,
                    date_two: ShotwellTime(0),
                },
                SearchCondition::Date {
                    row_id: 3,
                    search_type: SearchType::Date,
                    context: DateContext::Between,
                    date_one: later,
                    date_two: midnight,
                },
            ],
        );
        let mut notes = Vec::new();
        let q = convert(&s, &clock(), &mut notes);
        q.validate().unwrap();
        assert_eq!(
            json(&q)["of"],
            serde_json::json!([
                {"op": "all", "of": [
                    {"op": "kind", "kind": "photo"},
                    {"op": "modified_by", "change": "edited_version", "value": false}]},
                {"op": "taken", "cmp": "after", "date": "2019-07-13"},
                {"op": "taken", "cmp": "between", "date": "2019-07-14", "until": "2020-01-01"},
            ])
        );
        assert!(notes.is_empty(), "{notes:?}");
    }

    #[test]
    fn text_criteria_and_notes() {
        let s = search(
            SearchOperator::Any,
            vec![
                SearchCondition::Text {
                    row_id: 1,
                    search_type: SearchType::Face,
                    context: TextContext::IsSet,
                    text: None,
                },
                SearchCondition::Text {
                    row_id: 2,
                    search_type: SearchType::Rating,
                    context: TextContext::Contains,
                    text: Some("x".into()),
                },
                SearchCondition::Text {
                    row_id: 3,
                    search_type: SearchType::Title,
                    context: TextContext::Contains,
                    text: Some("ёлка".into()),
                },
            ],
        );
        let mut notes = Vec::new();
        let q = convert(&s, &clock(), &mut notes);
        assert_eq!(
            json(&q)["of"],
            serde_json::json!([
                {"op": "text", "field": "person", "mode": "is_set", "value": ""},
                {"op": "any", "of": []},
                {"op": "text", "field": "title", "mode": "contains", "value": "ёлка"},
            ])
        );
        assert_eq!(notes.len(), 2, "{notes:?}");
    }
}

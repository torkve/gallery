//! The validation report produced alongside the model.

use serde::Serialize;

/// How serious a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Informational: nothing was lost (unknown extra columns, unused backing files…).
    Info,
    /// The row was imported but something in it was dropped, defaulted or interpreted the
    /// way Shotwell does (dangling reference, locale-comma number, clamped rating,
    /// non-UTF-8 name, file outside the library root…).
    Warning,
    /// A whole row could not be decoded and is missing from the model ("unmapped").
    Error,
}

/// What kind of finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueKind {
    /// The schema version is not one this reader was built against (20, 24).
    UnsupportedSchema,
    /// A Shotwell table does not exist.
    MissingTable,
    /// A known column does not exist (its value is treated as NULL).
    MissingColumn,
    /// The table has a column this reader does not know.
    UnknownColumn,
    /// A required value is NULL or a value has the wrong type.
    InvalidValue,
    /// A text column is not valid UTF-8 (decoded lossily).
    NonUtf8Text,
    /// A file name is not valid UTF-8 (kept byte-exact).
    NonUtf8Path,
    /// A file path is not absolute or contains `..`.
    SuspiciousPath,
    /// A file is outside the configured library root.
    OutsideLibraryRoot,
    /// A reference to a row that does not exist.
    DanglingReference,
    /// A media source id that is not `thumb%016x` / `video-%016x`.
    InvalidSourceId,
    /// A token in a tag's `photo_id_list` Shotwell would ignore.
    InvalidIdListToken,
    /// A tag name Shotwell would delete (empty after preparation).
    InvalidTagName,
    /// A tag name was normalised the way Shotwell's `prep_tag_name` does (NFC, strip,
    /// CR/LF, length).
    TagNameNormalized,
    /// A hierarchical tag whose parent path has no row; the parent was synthesised.
    SynthesizedTagParent,
    /// Two rows map to the same tag path (e.g. `A` and `/A`); they were merged.
    MergedTagRows,
    /// A child tag has media its parent lacks (Shotwell would reap the child on load).
    TagInconsistency,
    /// `backlinks` that could not be decoded or are ignored.
    Backlinks,
    /// The `transformations` key file cannot be parsed (Shotwell aborts on it).
    KeyFileParse,
    /// A transformation group or value could not be decoded.
    TransformationDecode,
    /// A number whose text was only partially consumed (`4,77419` read as 4).
    NumberQuirk,
    /// An unknown transformation group (kept verbatim).
    UnknownTransformation,
    /// Flag bits Shotwell does not define.
    UnknownFlags,
    /// `file_format` outside 0…5.
    UnknownFileFormat,
    /// `orientation` outside 1…8.
    OrientationOutOfRange,
    /// `rating` outside −1…5 (clamped).
    RatingOutOfRange,
    /// `developer` is not SHOTWELL/CAMERA/EMBEDDED.
    UnknownDeveloper,
    /// A backing photo no photo refers to, or one shared by several photos.
    BackingPhotoUsage,
    /// Face geometry that cannot be decoded.
    FaceGeometry,
    /// A saved search or criterion that cannot be decoded.
    SavedSearch,
}

/// One finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Issue {
    /// Severity.
    pub severity: Severity,
    /// Kind.
    pub kind: IssueKind,
    /// Shotwell table.
    pub table: &'static str,
    /// Row id in that table, if the finding is about one row.
    pub row_id: Option<i64>,
    /// Column, if the finding is about one column.
    pub column: Option<String>,
    /// Human-readable explanation.
    pub message: String,
    /// The original stored text, where useful (lossy for non-UTF-8 bytes).
    pub raw: Option<String>,
}

/// Rows in a table versus rows present in the model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct EntityCount {
    /// Rows read from the database.
    pub rows: usize,
    /// Rows decoded into the model.
    pub decoded: usize,
}

/// Per-entity counts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    /// `PhotoTable`.
    pub photos: EntityCount,
    /// `VideoTable`.
    pub videos: EntityCount,
    /// `BackingPhotoTable`.
    pub backing_photos: EntityCount,
    /// `EventTable`.
    pub events: EntityCount,
    /// `TagTable`.
    pub tags: EntityCount,
    /// Nodes of the tag tree (including synthesised parents).
    pub tag_nodes: usize,
    /// Deepest tag attachments.
    pub tag_attachments: usize,
    /// `FaceTable`.
    pub faces: EntityCount,
    /// `FaceLocationTable`.
    pub face_locations: EntityCount,
    /// `SavedSearchDBTable`.
    pub saved_searches: EntityCount,
    /// All six criteria tables together.
    pub saved_search_conditions: EntityCount,
    /// `TombstoneTable`.
    pub tombstones: EntityCount,
}

/// The validation report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    /// `VersionTable.schema_version`.
    pub schema_version: Option<i64>,
    /// `VersionTable.app_version`.
    pub app_version: Option<String>,
    /// Counts per entity.
    pub counts: Counts,
    /// Every finding, in the order found.
    pub issues: Vec<Issue>,
}

impl Report {
    /// Findings of exactly this severity.
    pub fn with_severity(&self, severity: Severity) -> impl Iterator<Item = &Issue> {
        self.issues.iter().filter(move |i| i.severity == severity)
    }

    /// Findings of this kind.
    pub fn of_kind(&self, kind: IssueKind) -> impl Iterator<Item = &Issue> {
        self.issues.iter().filter(move |i| i.kind == kind)
    }

    /// Number of rows that could not be decoded at all. Several errors about one row
    /// count once; a row skipped because it has no integer id counts as one row; a
    /// missing required column is about the table, not a row, and is not counted.
    pub fn unmapped_rows(&self) -> usize {
        let mut with_id = std::collections::BTreeSet::new();
        let mut without_id = 0;
        for issue in self.with_severity(Severity::Error) {
            match issue.row_id {
                Some(row) => {
                    with_id.insert((issue.table, row));
                }
                None if issue.kind != IssueKind::MissingColumn => without_id += 1,
                None => {}
            }
        }
        with_id.len() + without_id
    }

    pub(crate) fn push(&mut self, issue: Issue) {
        self.issues.push(issue);
    }
}

/// Builder used by the reader.
pub(crate) struct IssueBuilder {
    issue: Issue,
}

impl IssueBuilder {
    pub(crate) fn new(severity: Severity, kind: IssueKind, table: &'static str) -> Self {
        Self {
            issue: Issue {
                severity,
                kind,
                table,
                row_id: None,
                column: None,
                message: String::new(),
                raw: None,
            },
        }
    }

    pub(crate) fn row(mut self, row_id: Option<i64>) -> Self {
        self.issue.row_id = row_id;
        self
    }

    pub(crate) fn column(mut self, column: &str) -> Self {
        self.issue.column = Some(column.to_owned());
        self
    }

    pub(crate) fn raw(mut self, raw: impl Into<String>) -> Self {
        self.issue.raw = Some(raw.into());
        self
    }

    pub(crate) fn message(mut self, message: impl Into<String>) -> Issue {
        self.issue.message = message.into();
        self.issue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmapped_rows_counts_distinct_rows_only() {
        let mut report = Report::default();
        let error = |table, row| {
            IssueBuilder::new(Severity::Error, IssueKind::MissingColumn, table)
                .row(row)
                .message("x")
        };
        // Two errors about one row, one about another row, one about a whole table, and
        // the same row id in a different table.
        report.push(error("PhotoTable", Some(1)));
        report.push(error("PhotoTable", Some(1)));
        report.push(error("PhotoTable", Some(2)));
        report.push(error("PhotoTable", None));
        report.push(error("VideoTable", Some(1)));
        // Two rows skipped because they have no integer id: each is a row.
        for _ in 0..2 {
            report.push(
                IssueBuilder::new(Severity::Error, IssueKind::MissingTable, "TagTable")
                    .row(None)
                    .message("row without an integer id skipped"),
            );
        }
        report.push(
            IssueBuilder::new(Severity::Warning, IssueKind::MissingColumn, "PhotoTable")
                .row(Some(9))
                .message("x"),
        );
        assert_eq!(report.unmapped_rows(), 5);
    }
}

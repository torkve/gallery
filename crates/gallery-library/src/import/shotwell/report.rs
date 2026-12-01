//! The import report: what was read, what became of every row, and everything that
//! was lossy, missing or kept because the server-side value had changed.

use std::fmt::Write as _;

use serde::Serialize;

/// What happened to the rows of one Shotwell table (or one derived entity).
///
/// `read == inserted + updated + unchanged + deleted_on_server + skipped + unmapped`
/// ([`EntityStats::is_balanced`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct EntityStats {
    /// Rows in the Shotwell table (including rows the reader could not decode).
    pub read: usize,
    /// New gallery rows created.
    pub inserted: usize,
    /// Already imported; at least one field or relation was updated.
    pub updated: usize,
    /// Already imported; nothing to do.
    pub unchanged: usize,
    /// Imported by an earlier run, then deleted on the server: not recreated.
    pub deleted_on_server: usize,
    /// Not imported by rule (nothing to attach to, no hash…), with a reason in
    /// [`ImportReport::skipped`].
    pub skipped: usize,
    /// Could not be imported (corrupt row), with a reason in [`ImportReport::unmapped`].
    pub unmapped: usize,
}

impl EntityStats {
    /// Rows that are (now) represented in the gallery.
    pub fn mapped(&self) -> usize {
        self.inserted + self.updated + self.unchanged
    }

    /// Whether every read row is accounted for exactly once.
    pub fn is_balanced(&self) -> bool {
        self.read == self.mapped() + self.deleted_on_server + self.skipped + self.unmapped
    }
}

/// Per-entity statistics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ImportCounts {
    /// `PhotoTable` → `media` (kind photo).
    pub photos: EntityStats,
    /// `VideoTable` → `media` (kind video).
    pub videos: EntityStats,
    /// `BackingPhotoTable` → `media_files`.
    pub backing_photos: EntityStats,
    /// Distinct `import_id`s → `import_rolls` (`read` = distinct ids).
    pub import_rolls: EntityStats,
    /// `EventTable` → `events`.
    pub events: EntityStats,
    /// `TagTable` rows → `tags` (several rows can share one tag, e.g. `A` and `/A`).
    pub tags: EntityStats,
    /// Tag tree nodes without a row of their own (synthesised parents) → `tags`.
    pub synthesized_tags: EntityStats,
    /// Deepest tag attachments (tag lists and backlinks) → `media_tags`.
    pub tag_attachments: EntityStats,
    /// `FaceTable` → `persons`.
    pub persons: EntityStats,
    /// `FaceLocationTable` → `faces` (confirmed, source `shotwell`).
    pub faces: EntityStats,
    /// `SavedSearchDBTable` → `saved_searches`.
    pub saved_searches: EntityStats,
    /// `TombstoneTable` → `ignored_hashes`.
    pub tombstones: EntityStats,
}

impl ImportCounts {
    /// Every entity with its report name.
    pub fn entries(&self) -> [(&'static str, &EntityStats); 12] {
        [
            ("photos", &self.photos),
            ("videos", &self.videos),
            ("backing_photos", &self.backing_photos),
            ("import_rolls", &self.import_rolls),
            ("events", &self.events),
            ("tags", &self.tags),
            ("synthesized_tags", &self.synthesized_tags),
            ("tag_attachments", &self.tag_attachments),
            ("persons", &self.persons),
            ("faces", &self.faces),
            ("saved_searches", &self.saved_searches),
            ("tombstones", &self.tombstones),
        ]
    }
}

/// One finding about one row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    /// Shotwell table (`PhotoTable`, …) or a derived entity (`TagTree`).
    pub table: &'static str,
    /// Row id in that table.
    pub row_id: Option<i64>,
    /// Explanation.
    pub message: String,
    /// Original value (path, key-file text, name…), where useful.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
}

impl Finding {
    /// A finding without a raw value.
    pub fn new(table: &'static str, row_id: Option<i64>, message: impl Into<String>) -> Self {
        Self {
            table,
            row_id,
            message: message.into(),
            raw: None,
        }
    }

    /// Adds the original value.
    pub fn with_raw(mut self, raw: impl Into<String>) -> Self {
        self.raw = Some(raw.into());
        self
    }
}

/// The full report of one run (`--dry-run` or real).
#[derive(Debug, Clone, Default, Serialize)]
pub struct ImportReport {
    /// True when nothing was written to `gallery.db`.
    pub dry_run: bool,
    /// `VersionTable.schema_version` of the Shotwell database.
    pub schema_version: Option<i64>,
    /// `VersionTable.app_version`.
    pub app_version: Option<String>,
    /// IANA zone used for exposure times and saved-search dates.
    pub timezone: String,
    /// Counts per entity.
    pub counts: ImportCounts,
    /// Directories registered as extra (`companion`) roots for files outside every
    /// configured library root.
    pub extra_roots: Vec<String>,
    /// Rows that could not be imported at all, including saved-search criteria rows
    /// (which have no entity count of their own).
    pub unmapped: Vec<Finding>,
    /// Rows not imported by rule (unreferenced backing files, tombstones without a
    /// hash, shared files…).
    pub skipped: Vec<Finding>,
    /// Media and backing files that do not exist (imported with `offline = 1`).
    pub missing_files: Vec<Finding>,
    /// Files outside every configured library root.
    pub outside_roots: Vec<Finding>,
    /// Values that could not be carried over exactly (dropped, clamped, interpreted).
    pub lossy: Vec<Finding>,
    /// Fields changed in Shotwell since the last run whose server-side value had also
    /// changed: the server value was kept.
    pub kept_server_changes: Vec<Finding>,
    /// Shotwell ids now naming a different row than at the last run.
    pub id_reuse: Vec<Finding>,
    /// Informational notes (adopted existing rows, synthesised tags…).
    pub notes: Vec<Finding>,
    /// `backfill` jobs enqueued (SHA-256 and metadata of newly imported or changed
    /// media).
    pub jobs_enqueued: usize,
    /// Media this run made hidden because Shotwell shows them as rejected (rating −1):
    /// new rejected items and re-imported ones rejected in Shotwell since the last run.
    pub rejected_hidden: usize,
    /// Media this run made visible again because Shotwell no longer shows them as
    /// rejected.
    pub rejected_unhidden: usize,
    /// The reader's own validation report (every decoding finding).
    pub reader: shotwell_import::Report,
}

impl ImportReport {
    /// Rows that could not be imported, over all entities.
    pub fn unmapped_rows(&self) -> usize {
        self.counts.entries().iter().map(|(_, s)| s.unmapped).sum()
    }

    /// Whether every entity's counts add up.
    pub fn is_balanced(&self) -> bool {
        self.counts.entries().iter().all(|(_, s)| s.is_balanced())
    }

    /// A human-readable summary (the CLI prints it; the JSON report has the details).
    pub fn summary(&self) -> String {
        let mut out = String::new();
        let mode = if self.dry_run {
            "DRY RUN — gallery.db was not modified"
        } else {
            "import finished"
        };
        let _ = writeln!(out, "Shotwell import: {mode}");
        let _ = writeln!(
            out,
            "source schema {} (Shotwell {}), time zone {}",
            self.schema_version
                .map_or_else(|| "?".to_owned(), |v| v.to_string()),
            self.app_version.as_deref().unwrap_or("?"),
            self.timezone
        );
        let _ = writeln!(
            out,
            "\n{:<18} {:>7} {:>8} {:>8} {:>9} {:>8} {:>8} {:>8}",
            "entity", "read", "inserted", "updated", "unchanged", "deleted", "skipped", "unmapped"
        );
        for (name, s) in self.counts.entries() {
            let _ = writeln!(
                out,
                "{:<18} {:>7} {:>8} {:>8} {:>9} {:>8} {:>8} {:>8}",
                name,
                s.read,
                s.inserted,
                s.updated,
                s.unchanged,
                s.deleted_on_server,
                s.skipped,
                s.unmapped
            );
        }
        let _ = writeln!(out);
        let sections: [(&str, &[Finding]); 8] = [
            ("unmapped rows", &self.unmapped),
            ("skipped rows", &self.skipped),
            ("missing files (imported offline)", &self.missing_files),
            ("files outside the library roots", &self.outside_roots),
            ("lossy conversions", &self.lossy),
            ("server-side changes kept", &self.kept_server_changes),
            ("Shotwell ids reused", &self.id_reuse),
            ("notes", &self.notes),
        ];
        for (title, findings) in sections {
            let _ = writeln!(out, "{title}: {}", findings.len());
            for f in findings.iter().take(20) {
                let id = f.row_id.map_or_else(String::new, |i| format!(" #{i}"));
                let _ = writeln!(out, "  {}{id}: {}", f.table, f.message);
            }
            if findings.len() > 20 {
                let _ = writeln!(out, "  … {} more in the JSON report", findings.len() - 20);
            }
        }
        if !self.extra_roots.is_empty() {
            let _ = writeln!(out, "extra roots registered: {}", self.extra_roots.len());
            for r in &self.extra_roots {
                let _ = writeln!(out, "  {r}");
            }
        }
        let _ = writeln!(
            out,
            "rejected in Shotwell: {} hidden, {} unhidden",
            self.rejected_hidden, self.rejected_unhidden
        );
        let _ = writeln!(out, "backfill jobs enqueued: {}", self.jobs_enqueued);
        let _ = writeln!(
            out,
            "reader findings: {} ({} rows the reader could not decode)",
            self.reader.issues.len(),
            self.reader.unmapped_rows()
        );
        out
    }
}

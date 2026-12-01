# Moving from Shotwell: the cut-over runbook

`gallery import-shotwell` reads Shotwell's `photo.db` and creates the same library in
`gallery.db`: media, RAW developments and external edits, events, tags, ratings, flags,
titles, comments, trash, edits, saved searches, people and face boxes, import rolls and
the "do not re-import" list. It never writes to Shotwell's database and never moves,
renames or modifies a photo: the gallery references the files where they are.

The import can be repeated as often as you like. Each run adds what is new in Shotwell
and carries over Shotwell-side changes, but never overwrites a change made in the gallery
(see [Re-running during a transition period](#re-running-during-a-transition-period)).

## 0. Before you start

You need:

- the gallery installed and `gallery.toml` written (see `deploy/gallery.example.toml`);
- the photo files reachable from the server under their final path;
- the time zone your Shotwell library was kept in (the zone of the computer Shotwell
  ran on), as an IANA name such as `Europe/Moscow`.

In `gallery.toml`:

```toml
[library]
roots = ["/srv/photos"]            # where the photos are on the server

[import]
shotwell_db = "/srv/import/photo.db"   # a COPY of Shotwell's database (step 2)
shotwell_timezone = "Europe/Moscow"    # required; the server's own zone is never assumed

# Only if Shotwell saw the files under another path than the server does:
[[import.path_map]]
from = "/home/me/Pictures"
to = "/srv/photos"
```

`shotwell_timezone` matters because Shotwell stores the capture time as an instant
computed in its computer's zone and shows it in that zone. The gallery keeps the instant
(`taken_utc`) and recomputes the wall-clock time Shotwell displayed (`taken_local`) with
this zone, so every photo shows the same date and time as in Shotwell, including around
DST changes. If you moved between zones over the years, all photos are shown in this one
zone, exactly as Shotwell showed them on its last computer. Without the setting (or
`--timezone`) the command refuses to run.

## 1. Close Shotwell

Quit Shotwell completely (check that no `shotwell` process is left). Shotwell has no
database busy timeout: even the importer's brief read lock could make a write Shotwell
does at the same moment fail.

## 2. Back up

```sh
# Shotwell: the database and everything next to it
cp -a ~/.local/share/shotwell ~/shotwell-backup-$(date +%F)
# the copy the importer will read
install -D -m 0644 ~/.local/share/shotwell/data/photo.db /srv/import/photo.db
# the gallery database, if one exists already
gallery backup        # or: copy <data_dir>/gallery.db while the server is stopped
```

The importer itself also works on a private snapshot of the file you give it, but keep
the copy: the dry run and the real run should read the same data.

## 3. Dry run

```sh
gallery import-shotwell --db /srv/import/photo.db --dry-run --report /srv/import/report.json
```

The dry run performs the complete import into a temporary copy of `gallery.db` (or an
empty database) in the system temp directory and then deletes it. `gallery.db` is only
read. The summary on the terminal and the JSON report show exactly what a real run will
do.

Options: `--path-map FROM=TO` (repeatable, added to `import.path_map`; the most specific
prefix wins, prefixes match whole path components) and `--timezone Zone` (overrides
`import.shotwell_timezone`).

## 4. Read the report

The summary starts with one line per entity:

| column | meaning |
|---|---|
| `read` | rows in the Shotwell table (distinct import ids for `import_rolls`, deepest tag attachments for `tag_attachments`) |
| `inserted` / `updated` / `unchanged` | new gallery rows / rows changed by this run / nothing to do |
| `deleted` | imported by an earlier run and since deleted in the gallery: not recreated |
| `skipped` | not imported by rule (see the `skipped` section) |
| `unmapped` | could not be imported (see the `unmapped` section) |

`read` always equals the sum of the other columns. Then come the sections (the terminal
shows the first 20 entries of each; the JSON report has everything, including the
reader's own validation findings under `reader`):

- **unmapped rows** — rows that cannot be imported: corrupt rows Shotwell itself would
  drop or crash on (an empty tag name, a face location of a photo that does not exist, a
  saved search with an unknown operator), and media whose file name is not valid UTF-8.
  For the latter, rename the file to a UTF-8 name, let Shotwell pick it up (or import the
  file into the gallery later), and re-run.
- **skipped rows** — backing files no photo uses, tombstones without an MD5, faces whose
  person was not imported.
- **missing files** — files that do not exist under the (mapped) path. They are
  imported with `offline = 1`, like Shotwell's offline photos; all their curation is
  kept, and the server's reconcile job marks them online when the file appears. Many
  missing files usually mean a missing `--path-map`.
- **files outside the library roots** — their directory is registered as an extra
  (`companion`) root, so the file is still served (typical for RAW developments Shotwell
  wrote to its own data directory). Nested directories collapse into the outermost one.
  If these are real photos, consider adding their directory to `library.roots` instead.
- **lossy conversions** — values that could not be carried over exactly: an MD5 that is
  not a hex digest, an out-of-range edit value that was clamped, a straighten angle
  beyond ±45°, an unknown file format guessed from the extension, a saved-search date that
  is not a midnight, text criteria with diacritics (Shotwell ignores diacritics, the
  gallery compares them), and every photo whose edits contain numbers with a locale comma
  (`shadows=4,77419`). Shotwell reads those as `4`; the gallery does the same, so the
  photo looks exactly as it did in Shotwell, and the report keeps the original text.
- **server-side changes kept**, **Shotwell ids reused**, **notes** — only relevant for
  re-runs (below) and for rows that already existed in the gallery ("adopted").

A line `rejected in Shotwell: N hidden, M unhidden` counts the photos and videos this
run hid because Shotwell shows them as rejected (rating −1), and those it made visible
again because they are no longer rejected there (JSON: `rejected_hidden`,
`rejected_unhidden`). Hidden items are shown to administrators only.

**Check before the real run:** the trash. Items in Shotwell's trash are imported into
the gallery trash with the import time as their trash time, and the gallery empties its
trash after `library.trash_retention_days` (30 by default): their files are then
deleted (unlinked) — they do **not** pass through the server trash directory, which only
holds files of items removed with "delete files". Restore everything you want to keep in
Shotwell (or empty Shotwell's trash deliberately) before importing.

## 5. Real run

```sh
gallery import-shotwell --db /srv/import/photo.db --report /srv/import/report-real.json
```

Run it before starting the server for the first time, so the server's reconcile job does
not import the same files as anonymous new items first. (If it did, the importer adopts
those rows: Shotwell's values fill every field nobody set in the gallery.)

The import writes in short transactions of a few hundred rows and prints progress.
Interrupting it (Ctrl-C, a crash, a full disk) is safe: every committed chunk is complete
and consistent, and running the same command again continues where it stopped.

## 6. Start the server

```sh
systemctl start gallery
```

What happens next, in the background and at low priority:

- `sha256_backfill` hashes every imported file (SHA-256 is the gallery's content hash;
  Shotwell only had MD5s) — needed for duplicate detection and for recognising phone
  uploads of photos the library already has. Offline files are skipped until they are
  back.
- Thumbnails and previews are generated by the server (Shotwell's thumbnail cache is
  not used); edits are rendered from the imported edit data.
- The reconcile job compares the configured library roots with the database: files that
  appear are imported, files that disappear are marked offline. Extra (`companion`)
  roots are not scanned.
- Face detection (when enabled) treats the imported Shotwell faces as confirmed examples
  of their persons.

The import roll of every Shotwell import batch appears under "last import".

## Re-running during a transition period

You can keep using Shotwell for a while and re-run the import (always with Shotwell
closed, always on a fresh copy of `photo.db`; a dry run first shows what will change):

```sh
cp ~/.local/share/shotwell/data/photo.db /srv/import/photo.db
gallery import-shotwell --dry-run && gallery import-shotwell
```

The server may keep running during a re-run. Rules:

- **New in Shotwell** — photos, videos, events, tags, tag attachments, people, faces,
  saved searches, tombstones — is added.
- **Changed in Shotwell** — a field changes in the gallery only if its gallery value is
  still the one the previous run imported. If you changed it in the gallery too, the
  gallery value stays and the report lists it under "server-side changes kept"; later
  runs keep it as well. Fields: path, capture time, GPS (schema 24), import roll, event,
  title, comment, rating, flag, hidden, trash state, edits, RAW developer and current version;
  event name, comment and cover; tag name and parent; person name; face box and person;
  saved-search query. Tag attachments are merged one by one: an attachment
  removed in Shotwell is removed in the gallery unless you removed it there already; one
  you removed in the gallery is not re-added.
- **Hidden follows "rejected" in Shotwell** — an item rejected in Shotwell becomes
  hidden, and one un-rejected there becomes visible again, under the same rule: only
  while its hidden state in the gallery is still the one the previous run left, and only
  when the rating it ends up with agrees (rejected ⇔ hidden). If you re-rated or
  unhid it in the gallery, the gallery state stays and the report lists `hidden` under
  "server-side changes kept". Rejecting or un-rejecting an item in the gallery itself
  never hides or unhides it. A library imported by a version before this rule converges
  on its first re-run: its rejected items become hidden unless re-rated in the gallery.
- **File properties** (size, MD5, format, dimensions, orientation in the file, mtime,
  offline state) are written on the first import only; afterwards the server measures
  them itself. Shotwell keeps no display rotation for videos, so each newly imported
  video gets a `video_probe` job that replaces its dimensions, orientation and duration
  with the media worker's reading (a portrait phone video would otherwise show as
  landscape). Photos keep Shotwell's values.
- **Deleted in the gallery** — never recreated. **Deleted in Shotwell** — nothing is
  deleted in the gallery.
- **Shotwell id reuse** — Shotwell reuses row ids after a deletion. Each imported row is
  remembered with its id and its Shotwell creation time; a row with a known id but
  another creation time is a different item and is imported as new (a file at the same
  path is recognised as the same item). Saved searches have no creation time: a search
  renamed in Shotwell is imported as a new search.

Changes made in the gallery are never written back to Shotwell. Once you stop using
Shotwell, the gallery is the only copy of your curation: keep its daily backups.

## What is carried over

| Shotwell | Gallery |
|---|---|
| photos and videos, path, size, dimensions, MD5 | media rows referencing the files in place (SHA-256 by the backfill) |
| file format (JPEG, RAW, PNG, TIFF, BMP, GIF; videos by extension) | format |
| capture time, file mtime, import time | `taken_utc` / `taken_local` (offset unknown), `file_mtime`, `imported_at` |
| import batches | import rolls |
| rating (−1…5; the legacy "hidden" flag becomes rejected, "favourite" 5 stars, as Shotwell shows them) | rating; rejected (−1) items are also imported hidden (visible to administrators only) |
| flagged, trash, offline | flagged, trash, offline |
| title, comment | title, comment |
| rotation / mirroring | orientation edit |
| crop, straighten, red-eye, colour adjustments (exposure, contrast, saturation, tint, temperature, shadows, highlights, levels) | edits, rendered in Shotwell's order |
| externally edited copies, RAW developments (Shotwell, camera JPEG, embedded) and the chosen developer | files of the media item (`edited`, `raw_development`), current version, developer |
| events, their names, comments and cover | events (manual, not automatic) |
| hierarchical tags and attachments, including those of trashed items | tag tree; only the deepest attachments are stored (parents are implied) |
| people and their face boxes | persons and confirmed faces (geometry converted to the displayed orientation) |
| saved searches, every criterion and operator | saved searches |
| tombstones ("removed, do not re-import") with an MD5 | ignored content |
| GPS position (Shotwell 0.32) | location |

Not carried over:

- Shotwell's thumbnail cache (regenerated).
- The legacy "hidden" photo flag as a flag of its own: Shotwell 0.30 itself turns it
  into a rejected rating, and so does the import — which then hides the item like
  every other rejected one.
- Publishing accounts, plugin settings, the import history beyond the import rolls, and
  other Shotwell preferences.
- Face embeddings and "guess" values of Shotwell 0.32 (faces are re-embedded by the
  gallery's own engine).
- Tombstones without an MD5, backing files no photo uses, rows Shotwell itself would
  delete or crash on (listed as skipped or unmapped).
- Any change made in the gallery, back into Shotwell.

Shotwell's repairs on load are not repeated: a tag whose parent row is missing keeps its
parent (created as a normal tag and listed in the notes), and `A` and `/A` become one tag.

## Moving the library later

Paths are stored relative to their root (`roots` table), so a library can move to
another directory or mount point without a re-import. Stop the server, move (or remount)
the files, update `library.roots` in `gallery.toml`, then re-point the root:

```sh
gallery root list                                # registered roots
gallery root move /srv/photos /mnt/photos        # OLD NEW
```

`root move` also moves the companion roots nested below the old path (Shotwell
developments inside the tree), refuses while a gallery process is running, when the new
path is not a directory, or when another root with media is already registered there
(an empty one, registered by a server started with the new configuration first, is
replaced). Without it, the server logs a hint at start-up when a root with media has
vanished and a new root is configured — the daily reconcile would otherwise mark the old
items offline and import the files again as new items. Companion roots outside the
library tree are moved with their own `gallery root move`.

## Troubleshooting

- *"the time zone the Shotwell library was kept in is not configured"* — set
  `import.shotwell_timezone` or pass `--timezone`.
- *"database is locked"* during a re-run while the server is busy — run it again; every
  committed chunk stays committed and the re-run continues.
- Many *missing files* — compare a path from the report with where the file is on the
  server and add a `--path-map`.
- Schema 24 (Shotwell 0.32) databases are read through column discovery; their support
  is best-effort until verified against a real 0.32 library.

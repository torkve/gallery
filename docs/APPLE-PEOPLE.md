# Apple Photos People import (experimental)

**Apple offers no public iOS API for the Photos "People" data** (person names and face
regions), so the iPhone app cannot read it. This optional path reads it on a Mac whose
Photos library syncs the same iCloud library, and maps it onto the server's people.
**It is experimental and has never been verified against a real Photos library**: it
was tested only with synthetic exports and generated libraries.

## Steps

1. On the Mac, export with the project's own tool (it opens a private, read-only copy
   of the undocumented `Photos.sqlite`; see `ios/README.md`):

   ```sh
   cd ios/tools/ApplePeopleExport
   swift run apple-people-export "$HOME/Pictures/Photos Library.photoslibrary" people.json
   ```

2. Copy `people.json` to the server and look at the dry run first:

   ```sh
   gallery apple-people import people.json --dry-run
   ```

3. Import:

   ```sh
   gallery apple-people import people.json
   ```

   The server's job engine embeds new faces afterwards (≤ 1 minute until it notices).

Options: `--match-filename` also matches assets by a unique original file name;
`--y-origin-top` if the face centres turn out to count from the top.

## Input

`format: "gallery-apple-people/v0-experimental"`, `persons[{uuid, name,
faces[{asset_uuid, cloud_guid, original_filename, center_x, center_y, size}]}]`
(written by `PeopleExporter.export`). Anything else is refused.

## Which assets match

Only photos not in the trash. Keys, in this order; the first key that names exactly one
photo wins, a key naming several photos is reported as ambiguous:

| Export field | Library field | How |
|---|---|---|
| `cloud_guid` (`ZASSET.ZCLOUDASSETGUID`) | `asset_links.cloud_id` (the `PHCloudIdentifier` string a phone reported in `/sync/assets`) | each side compared whole and by its part before the first `:` |
| `asset_uuid` (`ZASSET.ZUUID`) | `asset_links.local_id` (`PHAsset.localIdentifier`, `<uuid>/L0/001`) | each side compared whole and by its part before the first `/` |
| `original_filename` (only with `--match-filename`) | `media.file_name` | case-insensitive, only when exactly one photo has the name |

Content hashes cannot be used: the export carries none. How the Mac's `ZCLOUDASSETGUID`
and `ZUUID` relate to the identifiers an iPhone reports is **unverified** — local
identifiers differ between devices, so the `asset_uuid` key will rarely match, and the
`cloud_guid` key depends on an assumed prefix relation. Every asset that matched nothing
(or several photos) is listed in the report.

## What it writes

- **People.** An `apple` person link (`external_id` = the Photos person uuid) names the
  person. Without one, the single existing person with the same (case- and
  accent-folded) name is linked; with none, a person is created and linked. When several
  people share the name, that person is skipped and reported.
- **Faces.** The box comes from the face centre and size. Assumed (unverified): both are
  normalised to the displayed image, the centre's y counts from the bottom, and `size` is
  the face's side relative to the longest image edge.
  - A box that overlaps an existing face is **snapped** to it: an unreviewed detection
    (or an automatic decision) becomes a confirmed face of the person with source
    `apple`, keeping its detector box, landmarks and embedding.
  - A box that overlaps nothing becomes a new confirmed face with source `apple`. The
    `faces` job then embeds it through the normal pipeline, so it acts as a recognition
    seed.
  - User decisions win. A face confirmed for someone else, rejected for this person, or
    rejected as "not a face" is left alone and counted in the report.
- **Snap rate.** The report gives the share of faces that snapped to an existing
  detection. On photos the server has already scanned, a low rate means the coordinate
  assumptions are wrong.

Re-running is idempotent: faces already confirmed for the person answer "unchanged".
Each person is written in one transaction.

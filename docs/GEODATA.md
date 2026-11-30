# Reverse-geocoding data

The server names places offline from an embedded snapshot of [GeoNames](https://www.geonames.org/)
data: `crates/gallery-library/src/geo/data/geonames.tsv` (≈ 2 MB, compiled into the binary).

## Attribution and licence

GeoNames data is licensed under [Creative Commons Attribution 4.0](https://creativecommons.org/licenses/by/4.0/).
The required attribution — *"Place names: GeoNames (https://www.geonames.org/), licensed under
CC BY 4.0"* — is exposed to clients as `places_attribution` of `GET /api/v1/map/config` and must
be shown wherever place names are displayed (the web map shows it next to the tile attribution).
The snapshot is a modified extract (selected columns, filtered feature codes, one Russian name
per entry).

## Contents

| Record | Source | Fields |
|---|---|---|
| `K` country | `countryInfo.txt` | ISO code, geonameid, English name, Russian name, coordinates of the capital (`PPLC`) or most populous place |
| `A` first-level division | `admin1CodesASCII.txt` | country, admin1 code, geonameid, name, Russian name, coordinates of its seat (`PPLA`) or most populous place |
| `P` populated place | `cities15000.txt` (population ≥ 15 000) | geonameid, lat, lon, country, admin1 code, name (local form), ASCII name when different, Russian name |

Excluded feature codes: `PPLX` (sections of populated places, e.g. Moscow districts), `PPLH`,
`PPLQ`, `PPLW`, `PPLCH` (historical, abandoned, destroyed). Russian names come from
`alternateNamesV2.txt` (`isolanguage = ru`; not colloquial or historic; preferred and not short
first). Only countries and divisions that contain at least one place are included.

Lookup rules (`gallery_library::geo::geocoder`): the nearest place on the sphere (k-d tree over
unit vectors, great-circle distance); a location within 30 km of it is attributed to that place,
within 150 km only to its country, farther away to no place ("at sea"). Without country polygons
the country is that of the nearest place, which can be wrong close to borders. GeoNames lists
some city districts as places of their own (the Paris arrondissements, Rio's neighbourhoods);
they are kept, grouped under their division.

## Why embedded

GeoNames republishes its dump files daily, so a `gallery geodata fetch` with a checksum pinned in
the source could never verify a download from the upstream URL. The embedded snapshot is
reviewed and versioned with the code, needs no network on the server and makes geocoding
deterministic (the snapshot version is stored with every geocoded item, and a newer snapshot
re-geocodes the library through the backfill).

## Current snapshot

`#dataset 20261128`, built from the dump of 2026-11-28:

| File | SHA-256 |
|---|---|
| `cities15000.zip` | `6d84df3446bbe194ecdf21018b3e14f0d9775ae403916fdfa1528a437bb8aa47` |
| `cities15000.txt` (unzipped) | `33f201438d409bfcf2fd9e674f85983a948d83622e515249834a81e5d0e02d53` |
| `admin1CodesASCII.txt` | `2e4867f5397acb056ea26377601b57af37cb4c81399770225018e9e439e91ad3` |
| `countryInfo.txt` | `79f8f59ea01cbb40438bf1856dd6c2ff201f03f8fc72d0530b2646aaf603ef04` |
| `alternateNamesV2.zip` | `1a8950e43c0757611ca40d4bb9cf7d12e925fa64ab6623699d85cb30a45c495c` |
| `ru.tsv` (its `ru` rows) | `c2bb8ae33e745505c4e3a20ee292405dc215f53dc17cc005778eff9aeab9280f` |

## Regenerating

```sh
base=https://download.geonames.org/export/dump
mkdir -p /tmp/geonames && cd /tmp/geonames
curl -fO $base/cities15000.zip -fO $base/admin1CodesASCII.txt -fO $base/countryInfo.txt \
     -fO $base/alternateNamesV2.zip
unzip -o cities15000.zip
unzip -p alternateNamesV2.zip alternateNamesV2.txt | awk -F'\t' '$3=="ru"' > ru.tsv
cd ~/workspace/gallery
cargo run -p gallery-library --bin gallery-geodata-build -- --dataset YYYYMMDD \
    --cities /tmp/geonames/cities15000.txt --admin1 /tmp/geonames/admin1CodesASCII.txt \
    --countries /tmp/geonames/countryInfo.txt --alternate /tmp/geonames/ru.tsv \
    > crates/gallery-library/src/geo/data/geonames.tsv
cargo test -p gallery-library geo
```

Update the table above with the new checksums. The output is deterministic for the same inputs.

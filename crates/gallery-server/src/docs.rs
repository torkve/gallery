//! Generation of `docs/API.md`, `docs/api-schema.json` and `docs/api-examples/*.json`
//! from the route catalogue (`gallery_types::api::catalog`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use schemars::generate::SchemaSettings;
use serde_json::Value;

use gallery_types::api::catalog::{AuthRequirement, Body, RouteSpec, TypeDoc, routes};
use gallery_types::api::{API_PREFIX, ErrorCode, ErrorEnvelope};
use gallery_types::example::Example;

/// One generated file, relative to the docs directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocFile {
    /// Path relative to the docs directory.
    pub path: PathBuf,
    /// Contents.
    pub contents: String,
}

/// Directory of the example files, relative to the docs directory.
pub const EXAMPLES_DIR: &str = "api-examples";

fn slug(route: &RouteSpec) -> String {
    let mut s = route.method.as_str().to_ascii_lowercase();
    for seg in route.path.split('/').filter(|s| !s.is_empty()) {
        s.push('_');
        s.extend(
            seg.chars()
                .filter(|c| *c != '{' && *c != '}')
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }),
        );
    }
    s
}

fn group(path: &str) -> &'static str {
    match path.split('/').nth(1).unwrap_or_default() {
        "health" => "Health",
        "auth" => "Authentication",
        "account" => "Account",
        "devices" => "Devices",
        "admin" => "Administration",
        "media" | "export" | "duplicates" => "Media",
        "events" => "Events",
        "tags" => "Tags",
        "searches" => "Saved searches",
        "rolls" => "Import rolls",
        "people" => "People",
        "faces" => "Faces",
        "map" | "places" => "Map and places",
        "uploads" => "Uploads",
        "sync" | "changes" => "Sync and changes",
        _ => "Other",
    }
}

fn anchor(name: &str) -> String {
    format!(
        "type-{}",
        name.chars()
            .map(|c| if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            })
            .collect::<String>()
    )
}

fn route_anchor(route: &RouteSpec) -> String {
    format!("route-{}", slug(route).replace('_', "-"))
}

/// Markdown for a schema reference: a link for `$ref`s, inline JSON otherwise.
fn type_ref(schema: &Value) -> String {
    if let Some(r) = schema.get("$ref").and_then(Value::as_str)
        && schema.as_object().is_some_and(|o| o.len() == 1)
        && let Some(name) = r.strip_prefix("#/$defs/")
    {
        return format!("[`{name}`](#{})", anchor(name));
    }
    if schema.get("type").and_then(Value::as_str) == Some("array")
        && let Some(items) = schema.get("items")
    {
        return format!("array of {}", type_ref(items));
    }
    format!("`{}`", serde_json::to_string(schema).unwrap_or_default())
}

fn pretty(v: &Value) -> String {
    let mut s = serde_json::to_string_pretty(v).unwrap_or_default();
    s.push('\n');
    s
}

fn query_string(v: &Value) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    if let Some(obj) = v.as_object() {
        for (k, val) in obj {
            let text = match val {
                Value::String(s) => s.clone(),
                Value::Null => continue,
                other => other.to_string(),
            };
            ser.append_pair(k, &text);
        }
    }
    ser.finish()
}

fn example_path(route: &RouteSpec, part: &str) -> String {
    format!("{EXAMPLES_DIR}/{}.{part}.json", slug(route))
}

struct Docs {
    files: Vec<DocFile>,
    md: String,
}

/// Generates every documentation file (deterministic).
pub fn generate() -> Vec<DocFile> {
    let routes = routes();
    let mut generator = SchemaSettings::draft2020_12().into_generator();
    let mut refs: Vec<[Option<Value>; 3]> = Vec::with_capacity(routes.len());
    for r in &routes {
        let mut schema_of = |t: Option<TypeDoc>| t.map(|t| (t.schema)(&mut generator).to_value());
        refs.push([
            schema_of(r.query),
            schema_of(body_type(r.request)),
            schema_of(body_type(r.response)),
        ]);
    }
    let envelope_ref = generator.subschema_for::<ErrorEnvelope>().to_value();
    let defs: BTreeMap<String, Value> = generator.take_definitions(true).into_iter().collect();

    let mut docs = Docs {
        files: Vec::new(),
        md: String::new(),
    };
    write_header(&mut docs.md, &envelope_ref);
    write_index(&mut docs.md, &routes);
    write_routes(&mut docs, &routes, &refs);
    write_error_codes(&mut docs.md, &defs);
    write_types(&mut docs.md, &defs);

    let mut schema_doc = serde_json::Map::new();
    schema_doc.insert(
        "$schema".into(),
        Value::from("https://json-schema.org/draft/2020-12/schema"),
    );
    schema_doc.insert("title".into(), Value::from("Gallery API v1 types"));
    schema_doc.insert("$defs".into(), Value::Object(defs.into_iter().collect()));
    docs.files.push(DocFile {
        path: "api-schema.json".into(),
        contents: pretty(&Value::Object(schema_doc)),
    });
    docs.files.push(DocFile {
        path: "API.md".into(),
        contents: docs.md,
    });
    docs.files.sort_by(|a, b| a.path.cmp(&b.path));
    docs.files
}

fn body_type(b: Body) -> Option<TypeDoc> {
    match b {
        Body::Json(t) => Some(t),
        _ => None,
    }
}

fn write_header(md: &mut String, envelope_ref: &Value) {
    let example = serde_json::to_string_pretty(&ErrorEnvelope::example()).unwrap_or_default();
    let _ = write!(
        md,
        r#"# Gallery HTTP API v1

<!-- Generated by `cargo run -p gallery-server -- gen-api-docs`; do not edit. -->

Generated from `gallery_types::api` (route catalogue `api::catalog`). Wire protocols
that span several requests — device pairing, DPoP tokens, resumable uploads, phone
sync — are specified in [PROTOCOL.md](PROTOCOL.md). JSON Schemas of every type are in
[`api-schema.json`](api-schema.json); every example below is also a file in
[`{EXAMPLES_DIR}/`]({EXAMPLES_DIR}/).

## Conventions

- Base path: `{API_PREFIX}`. Bodies are JSON (UTF-8) unless stated otherwise; field
  names are snake_case; unknown request fields are ignored.
- Ids are positive integers (one exception: the negative per-link handle a device may
  get as `media_id` from `POST /uploads` or `finish`, PROTOCOL.md §6.2). Timestamps are RFC 3339 UTC strings (`2024-05-17T09:30:00Z`);
  in query strings use the `Z` form or percent-encode `+`.
- Auth column: **public** — no credential; **browser session** — `__Host-gallery`
  cookie, device tokens refused; **role ≥ R** — session (or device token with the
  `library` scope) of a user with at least role R; **device scope S** — device access
  token with scope S, or a browser session of an editor/admin; **`Upload-Token`** —
  the upload's token only; **DPoP proof** — a proof signed by the device key.
  Device-token requests carry `Authorization: DPoP <token>` and a `DPoP` proof header
  (PROTOCOL.md).
- Browser requests that change state must send `X-Requested-With: gallery` and a
  same-origin `Origin`; otherwise `403 csrf_rejected`.
- Routes marked *recent re-auth* fail with `403 reauth_required` unless the session
  authenticated strongly within `auth.reauth_minutes`.
- Lists: `?limit=&cursor=` → `{{"items": [...], "next": "<cursor>" | null}}`; pass
  `next` back unchanged as `cursor`. Collections that are always small are returned
  as one page with `next: null`.
- `PATCH` bodies: an absent field is unchanged; `null` clears a nullable field.
- Bulk selections are `{{"media": [1, 2, …]}}` (at most 10 000 ids).
- Any request may be refused before routing by the global limits (`[limits]`):
  `429 rate_limited` (per-client rate or concurrency), `503 service_unavailable`
  (server-wide concurrency cap), both with `Retry-After`, and `413 payload_too_large`
  (body size).
- Errors use one envelope ({envelope}); the HTTP status is determined by the code
  (table below):

```json
{example}
```

"#,
        envelope = type_ref(envelope_ref),
    );
}

fn write_index(md: &mut String, routes: &[RouteSpec]) {
    md.push_str("## Index\n\n| Method | Path | Auth | Summary |\n|---|---|---|---|\n");
    for r in routes {
        let _ = writeln!(
            md,
            "| `{}` | [`{}`](#{}) | {}{} | {} |",
            r.method.as_str(),
            r.path,
            route_anchor(r),
            r.auth.describe(),
            if r.recent_auth {
                ", recent re-auth"
            } else {
                ""
            },
            r.summary
        );
    }
    md.push('\n');
}

fn write_routes(docs: &mut Docs, routes: &[RouteSpec], refs: &[[Option<Value>; 3]]) {
    let mut current_group = "";
    for (r, [query, request, response]) in routes.iter().zip(refs) {
        let g = group(r.path);
        if g != current_group {
            let _ = writeln!(docs.md, "## {g}\n");
            current_group = g;
        }
        let md = &mut docs.md;
        let _ = writeln!(
            md,
            "<a id=\"{}\"></a>\n### `{} {}{}`\n\n{}\n",
            route_anchor(r),
            r.method.as_str(),
            API_PREFIX,
            r.path,
            r.summary
        );
        let auth = match r.auth {
            AuthRequirement::Public => "public".to_owned(),
            other => other.describe(),
        };
        let _ = writeln!(
            md,
            "- **Auth:** {auth}{}",
            if r.recent_auth {
                " (recent re-auth)"
            } else {
                ""
            }
        );
        if let Some(q) = query {
            let _ = writeln!(md, "- **Query:** {}", type_ref(q));
        }
        match (r.request, request) {
            (Body::Json(_), Some(s)) => {
                let _ = writeln!(md, "- **Request:** `application/json` {}", type_ref(s));
            }
            (Body::Binary(ct), _) => {
                let _ = writeln!(md, "- **Request:** raw bytes, `{ct}`");
            }
            _ => {}
        }
        match (r.response, response) {
            (Body::Json(_), Some(s)) => {
                let _ = writeln!(
                    md,
                    "- **Response:** `{}`, `application/json` {}",
                    r.status,
                    type_ref(s)
                );
            }
            (Body::Binary(ct), _) => {
                let _ = writeln!(md, "- **Response:** `{}`, raw bytes, `{ct}`", r.status);
            }
            _ => {
                let _ = writeln!(md, "- **Response:** `{}`, no body", r.status);
            }
        }
        if !r.notes.is_empty() {
            let _ = writeln!(md, "- **Notes:** {}", r.notes);
        }
        md.push('\n');

        let mut target = format!("{API_PREFIX}{}", r.path);
        if let Some(q) = r.query {
            let example = (q.example)();
            let qs = query_string(&example);
            if !qs.is_empty() {
                target.push('?');
                target.push_str(&qs);
            }
            docs.files.push(DocFile {
                path: example_path(r, "query").into(),
                contents: pretty(&example),
            });
        }
        let _ = writeln!(
            docs.md,
            "Example request:\n\n```http\n{} {target}\n```\n",
            r.method.as_str()
        );
        if let Body::Json(t) = r.request {
            let example = (t.example)();
            let _ = writeln!(docs.md, "```json\n{}```\n", pretty(&example));
            docs.files.push(DocFile {
                path: example_path(r, "request").into(),
                contents: pretty(&example),
            });
        }
        if let Body::Json(t) = r.response {
            let example = (t.example)();
            let _ = writeln!(
                docs.md,
                "Example response (`{}`):\n\n```json\n{}```\n",
                r.status,
                pretty(&example)
            );
            docs.files.push(DocFile {
                path: example_path(r, "response").into(),
                contents: pretty(&example),
            });
        }
    }
}

fn write_error_codes(md: &mut String, defs: &BTreeMap<String, Value>) {
    md.push_str("## Error codes\n\n| Code | HTTP | Meaning |\n|---|---|---|\n");
    let descriptions: BTreeMap<String, String> = defs
        .get("ErrorCode")
        .and_then(|s| s.get("oneOf"))
        .and_then(Value::as_array)
        .map(|variants| {
            variants
                .iter()
                .filter_map(|v| {
                    let code = v.get("const")?.as_str()?.to_owned();
                    let desc = v
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    Some((code, desc.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    for code in ErrorCode::ALL {
        let desc = descriptions
            .get(code.as_str())
            .map(String::as_str)
            .unwrap_or_default();
        // Descriptions start with "NNN: "; the status already has its own column.
        let desc = desc
            .split_once(": ")
            .map_or(desc, |(_, rest)| rest)
            .replace('\n', " ");
        let _ = writeln!(
            md,
            "| `{}` | {} | {} |",
            code.as_str(),
            code.http_status(),
            desc
        );
    }
    md.push('\n');
}

fn write_types(md: &mut String, defs: &BTreeMap<String, Value>) {
    md.push_str("## Types\n\nJSON Schema (draft 2020-12) of every named type; `$ref`s point into this list.\n\n");
    for (name, schema) in defs {
        let _ = writeln!(
            md,
            "<a id=\"{}\"></a>\n### `{name}`\n\n```json\n{}```\n",
            anchor(name),
            pretty(schema)
        );
    }
}

/// Writes the generated files below `out_dir`, removing example files that are no
/// longer generated. Returns the number of files written.
pub fn write(out_dir: &Path) -> std::io::Result<usize> {
    let files = generate();
    let examples = out_dir.join(EXAMPLES_DIR);
    std::fs::create_dir_all(&examples)?;
    let keep: std::collections::HashSet<PathBuf> =
        files.iter().map(|f| out_dir.join(&f.path)).collect();
    for entry in std::fs::read_dir(&examples)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "json") && !keep.contains(&path) {
            std::fs::remove_file(&path)?;
        }
    }
    for f in &files {
        std::fs::write(out_dir.join(&f.path), &f.contents)?;
    }
    Ok(files.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_are_unique_and_safe() {
        let mut seen = std::collections::HashSet::new();
        for r in routes() {
            let s = slug(&r);
            assert!(
                s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "{s}"
            );
            assert!(seen.insert(s.clone()), "duplicate slug {s}");
        }
        let r = routes()
            .into_iter()
            .find(|r| r.path == "/media/{id}/thumb/{size}")
            .unwrap();
        assert_eq!(slug(&r), "get_media_id_thumb_size");
    }

    #[test]
    fn generation_is_deterministic() {
        assert_eq!(generate(), generate());
    }
}

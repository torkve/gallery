//! `docs/API.md`, `docs/api-schema.json` and `docs/api-examples/` match the DTOs.

use std::path::Path;

use gallery_server::docs::{EXAMPLES_DIR, generate};

#[test]
fn generated_docs_are_up_to_date() {
    let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
    let files = generate();
    let mut stale = Vec::new();
    for f in &files {
        let on_disk = std::fs::read_to_string(docs.join(&f.path)).unwrap_or_default();
        if on_disk != f.contents {
            stale.push(f.path.display().to_string());
        }
    }
    let generated: std::collections::HashSet<_> =
        files.iter().map(|f| docs.join(&f.path)).collect();
    for entry in std::fs::read_dir(docs.join(EXAMPLES_DIR)).expect("docs/api-examples exists") {
        let path = entry.unwrap().path();
        if !generated.contains(&path) {
            stale.push(format!("{} (no longer generated)", path.display()));
        }
    }
    assert!(
        stale.is_empty(),
        "generated docs are stale; run `cargo run -p gallery-server -- gen-api-docs`:\n{}",
        stale.join("\n")
    );
}

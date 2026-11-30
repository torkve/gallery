# gallery-faces

People domain, face pipeline and the `FaceEngine` trait of the gallery server
(DESIGN.md §8): detection, alignment, embedding, quality, recognition (confirmed faces
and person-level reference embeddings as seeds), clustering, the people operations
behind `/people*` and `/faces*`, and the experimental Apple People import
(`docs/APPLE-PEOPLE.md`).

Engines: feature `ort` compiles and is lint-clean; it has never been executed; the default pure-Rust tract engine is the tested one.

Face data never leaves the machine. Models are fetched only by the explicit
`gallery models fetch` command (pinned SHA-256); a running server loads them as soon
as they appear, without a restart.

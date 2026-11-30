//! Test-only media worker for this crate's ingest tests: exactly `gallery media-worker`
//! (integration tests cannot depend on the `gallery` binary of `gallery-server`).

fn main() -> std::process::ExitCode {
    gallery_media::worker::main()
}

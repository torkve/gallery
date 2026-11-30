//! Test-only media worker: `gallery media-worker` plus the debug hooks the crash,
//! timeout and sandbox tests use. This crate's integration tests cannot depend on the
//! `gallery` binary; production always runs `gallery media-worker`.

fn main() -> std::process::ExitCode {
    gallery_media::worker::main_with_debug_hooks()
}

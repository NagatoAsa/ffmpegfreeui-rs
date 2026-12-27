//! Process commands are not available in the browser; callers must use the
//! remote service instead. This wrapper keeps the existing UI modules compiling.

/// Build a standard command (will fail to spawn in wasm).
#[must_use]
pub fn new(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    std::process::Command::new(program)
}

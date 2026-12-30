//! Workspace-side Go test provider. It has no UI or settings handlers.
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use go_support_backend::go_test;
use lithe_plugin_sdk::{Backend, PluginError};

fn main() {
    std::process::exit(provider());
}

/// The build provider: no views, marks or editor actions, only the tests of
/// the workspace the host started it for.
fn provider() -> i32 {
    let workspace: Arc<OnceLock<PathBuf>> = Arc::new(OnceLock::new());
    let mut backend = Backend::new("go-support").version(env!("CARGO_PKG_VERSION"));
    let root = Arc::clone(&workspace);
    backend.on_initialize(move |initialize| {
        // A build provider's rootUri is the workspace and its working
        // directory the same folder; the working directory covers a host
        // that sends no rootUri.
        if let Some(path) = initialize
            .root_path()
            .or_else(|| std::env::current_dir().ok())
        {
            let _ = root.set(path);
        }
        Ok(())
    });
    backend.build_test(move |params, context| {
        let workspace = workspace.get().ok_or_else(|| {
            PluginError::new(
                "go.test.noWorkspace",
                "The build provider has no workspace.",
            )
        })?;
        go_test::answer(workspace, &params, context)
    });
    backend.listen()
}

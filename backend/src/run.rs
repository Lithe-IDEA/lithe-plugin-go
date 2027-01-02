//! Connects Go declarations to host-owned sessions. A main package reuses
//! an editable Go Build configuration where supported. A test function runs as
//! a native test run of the Go build system (API-29 `tests/start`) where the
//! host offers one, so its cases land in the Tests window and its ▶ shows the
//! last result; other mains, benchmarks, fuzz targets, a file's tests together, and
//! tests on a host without native runs start as Run sessions. No user process
//! is started in this backend; the host owns output, cancellation and reruns.

use crate::go_test::module_path;
use crate::markers::{folder_of, Markers};
use crate::run_targets::{self, Target};
use lithe_plugin_sdk::{
    Backend, BackendHandle, Cancellation, Context, FunctionError, Subscription, WorkspaceContext,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

const COLLECT: &str = "go.collectActions";
const INVOKE: &str = "go.runAction";
const RERUN: &str = "go.rerun";
const ENSURE_CONFIGURATION: &str = "lithe/host/run/ensureConfiguration";
/// The `onFinish` function of the native test runs this backend starts.
const FINISHED: &str = "go.testsFinished";
/// Pages of 16 rows cover Core's 10,000 cases in 625 reads.
const MAX_RESULT_PAGES: usize = 640;

pub struct Runs {
    handle: BackendHandle,
    stop: Cancellation,
    bindings: Mutex<HashMap<String, (u64, Subscription)>>,
}

impl Runs {
    pub fn register(backend: &mut Backend) -> Result<Arc<Self>, FunctionError> {
        let runs = Arc::new(Self {
            handle: backend.handle(),
            stop: Cancellation::new(),
            bindings: Mutex::new(HashMap::new()),
        });
        let markers = Arc::new(Markers::default());
        let collecting = Arc::clone(&markers);
        backend
            .function(COLLECT, move |params, context| {
                collect(params, context, &collecting)
            })?
            .suppress_success_diagnostics(COLLECT)?;
        let clicks = Arc::clone(&markers);
        let reruns = Arc::clone(&markers);
        backend
            .function(INVOKE, move |params, context| {
                invoke(params, context, &clicks)
            })?
            .function(RERUN, move |params, context| {
                rerun(params, context, &reruns)
            })?
            .function(FINISHED, move |params, context| {
                finished(params, context, &markers)
            })?;
        backend.on_ready({
            let runs = Arc::clone(&runs);
            move || {
                if runs.handle.host().negotiated() {
                    runs.sync_reporting();
                }
                Ok(())
            }
        });
        backend.on_shutdown({
            let runs = Arc::clone(&runs);
            move || runs.close()
        });
        Ok(runs)
    }

    pub fn sync_reporting(&self) {
        if self.stop.is_cancelled() {
            return;
        }
        if let Err(error) = self.sync() {
            if !self.stop.is_cancelled() && error.code() != "plugin.host.contextExpired" {
                let _ = self.handle.diagnostics().degraded(
                    "notification",
                    "go.run.registrationFailed",
                    Some(1),
                );
            }
        }
    }

    fn sync(&self) -> Result<(), lithe_plugin_sdk::SdkError> {
        let host = self.handle.host().with_cancellation(&self.stop);
        if !host.supports("lithe/host/editor/registerActions")?
            || !host.supports("lithe/host/run/start")?
        {
            return Ok(());
        }
        // Serialize the snapshot with its updates. A context change can arrive
        // while the ready hook is still waiting for its first list response.
        // Collect stale subscriptions and dispose them after dropping the lock:
        // Subscription::dispose ignores self.stop, so holding self.bindings
        // across dispose could deadlock with shutdown's Runs::close on the reader thread.
        let mut stale = Vec::new();
        let sync_result: Result<(), lithe_plugin_sdk::SdkError> = (|| {
            let mut bindings = self.bindings.lock().unwrap();
            let contexts = host.workspace().list_contexts()?;
            let mut seen = HashSet::new();
            for context in contexts["contexts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|context| context["authority"]["kind"] == "local")
                .take(32)
            {
                let reference = WorkspaceContext::from_value(context)?;
                let id = reference.context_id().to_owned();
                seen.insert(id.clone());
                if bindings
                    .get(&id)
                    .is_some_and(|(generation, _)| *generation == reference.generation())
                {
                    continue;
                }
                if let Some((_, old)) = bindings.remove(&id) {
                    stale.push(old);
                }
                let subscription = host.editor().register_actions(
                    &reference,
                    json!({
                        "id": "goRunActions", "function": COLLECT,
                        "selector": {"fileExtensions": ["go"], "fileNames": []}
                    }),
                )?;
                bindings.insert(id, (reference.generation(), subscription));
            }
            let gone: Vec<_> = bindings
                .keys()
                .filter(|id| !seen.contains(*id))
                .cloned()
                .collect();
            for id in gone {
                if let Some((_, old)) = bindings.remove(&id) {
                    stale.push(old);
                }
            }
            Ok(())
        })();
        let mut first_err = sync_result.err();
        for old in stale {
            if let Err(err) = old.dispose() {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn close(&self) {
        self.stop.cancel();
        // The host withdraws all session bindings atomically at shutdown.
        self.bindings.lock().unwrap().clear();
    }
}

pub fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

// The desktop presents its translated editor-action failure; no plugin UI text is returned.
fn invalid() -> FunctionError {
    FunctionError::internal("go.run.invalidTarget")
}

fn collect(params: Value, context: &Context, markers: &Markers) -> Result<Value, FunctionError> {
    context.check_cancelled()?;
    let path = params["document"]["path"]
        .as_str()
        .filter(|path| safe_path(path))
        .ok_or_else(invalid)?;
    let source = params["text"].as_str().ok_or_else(invalid)?;
    let owner = context
        .workspace_context()
        .map(|reference| reference.context_id().to_owned());
    let actions: Vec<_> = run_targets::discover(path, source).iter().take(1000).enumerate().map(|(index, target)| {
        // Symbol names and file paths are user content, independent of UI locale.
        let title: String = target.name.chars().take(200).collect();
        let icon = match target.kind {
            "main" => "run",
            "all" => "run-all",
            "test" => owner
                .as_deref()
                .and_then(|owner| markers.collect(owner, path, &params["document"], &target.name))
                .unwrap_or("test"),
            _ => "test",
        };
        json!({"id": format!("go-{index}"), "title": title, "icon": icon,
            "range": {"start": {"line": target.line, "column": 1}, "end": {"line": target.line, "column": 1}},
            "invoke": {"functionID": INVOKE, "params": {"path": path, "kind": target.kind, "name": target.name}}})
    }).collect();
    Ok(json!({"actions": actions}))
}

fn invoke(params: Value, context: &Context, markers: &Markers) -> Result<Value, FunctionError> {
    context.check_cancelled()?;
    let reference = context.workspace_context().ok_or_else(invalid)?;
    let host = context.host();
    let document = params["documentID"].as_str().ok_or_else(invalid)?;
    let snapshot = host
        .documents()
        .get_snapshot(reference, json!({"documentID": document}))?;
    if snapshot["document"]["version"] != params["expectedVersion"]
        || snapshot["document"]["path"] != params["data"]["path"]
    {
        return Err(invalid());
    }
    let data = &params["data"];
    let path = data["path"]
        .as_str()
        .filter(|path| safe_path(path))
        .ok_or_else(invalid)?;
    let source = snapshot["text"].as_str().ok_or_else(invalid)?;
    let target = select(path, source, data)?;
    host.documents().save(
        reference,
        json!({"documentID": document, "expectedVersion": params["expectedVersion"]}),
    )?;
    let started = match target.kind {
        "main" => start_main(path, context)?,
        "test" => start_test(path, &target, context, markers)?,
        _ => None,
    };
    match started {
        Some(answer) => Ok(answer),
        None => start(path, &target, context),
    }
}

fn select(path: &str, source: &str, data: &Value) -> Result<Target, FunctionError> {
    run_targets::discover(path, source)
        .into_iter()
        .find(|target| data["name"] == target.name && data["kind"] == target.kind)
        .ok_or_else(invalid)
}

fn rerun(data: Value, context: &Context, markers: &Markers) -> Result<Value, FunctionError> {
    // Rerun reopens the live document and revalidates it, rather than trusting
    // a stored command line from a previous version of the source.
    let reference = context.workspace_context().ok_or_else(invalid)?;
    let documents = context.host().documents().list(reference)?;
    let document = documents["documents"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|doc| doc["path"] == data["path"])
        .ok_or_else(invalid)?;
    invoke(
        json!({"documentID": document["documentID"], "expectedVersion": document["version"], "data": data}),
        context,
        markers,
    )
}

fn start(path: &str, target: &Target, context: &Context) -> Result<Value, FunctionError> {
    context.check_cancelled()?;
    let reference = context.workspace_context().ok_or_else(invalid)?;
    let directory = folder_of(path);
    let data = json!({"path": path, "kind": target.kind, "name": target.name});
    Ok(context.host().request("lithe/host/run/start", json!({
        "context": reference.to_value(), "label": target.name.chars().take(256).collect::<String>(),
        "process": {"executable": {"kind": "tool", "tool": "go"},
            "arguments": run_targets::arguments(target), "workingDirectory": directory, "environment": {"GO111MODULE": "auto"}},
        "rerun": {"function": RERUN, "data": data}
    }))?)
}

/// Use the workspace-relative package directory as the target, independent
/// of the working directory and arguments the user can edit later. The host
/// starts the configuration itself; a refusal must never trigger a second run.
fn start_main(path: &str, context: &Context) -> Result<Option<Value>, FunctionError> {
    let host = context.host();
    if !host.supports(ENSURE_CONFIGURATION)? {
        return Ok(None);
    }
    // A declared Go Build needs a module. Standalone packages keep `go run .`.
    let Some((_, module, _)) = workspace_package(context, path)? else {
        return Ok(None);
    };
    let reference = context.workspace_context().ok_or_else(invalid)?;
    let directory = folder_of(path);
    let name = if directory == "." { &module } else { directory };
    // Core limits the name to 256 bytes. Keep the package end of long paths.
    let name = &name[name.ceil_char_boundary(name.len().saturating_sub(256))..];
    context.check_cancelled()?;
    Ok(Some(host.request(
        ENSURE_CONFIGURATION,
        json!({
            "context": reference.to_value(), "buildSystemID": "go", "type": "build",
            "name": name, "cwd": directory,
            "values": {"runKind": "directory", "directory": directory},
            "matchFields": ["runKind", "directory"], "select": true, "start": "run",
        }),
    )?))
}

/// Starts one test function as a native test run of the Go build system
/// instance that holds its file, or answers `None` to start it as a Run
/// session: the host offers no native runs, the file lies outside every
/// module, or the host has no Go instance there (detection skipped it).
fn start_test(
    path: &str,
    target: &Target,
    context: &Context,
    markers: &Markers,
) -> Result<Option<Value>, FunctionError> {
    let reference = context.workspace_context().ok_or_else(invalid)?;
    let host = context.host();
    if !host.supports("lithe/host/tests/start")? {
        return Ok(None);
    }
    let Some((root, module, suite)) = workspace_package(context, path)? else {
        return Ok(None);
    };
    markers.module(reference.context_id(), &root, &module);
    let started = host.tests().start(
        reference,
        json!({"buildSystemID": "go", "root": root, "suite": suite, "case": target.name, "onFinish": FINISHED}),
    );
    match started {
        Ok(answer) => Ok(Some(answer)),
        Err(error)
            if matches!(
                error.code(),
                "plugin.host.notFound" | "plugin.host.preconditionFailed"
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

fn workspace_package(
    context: &Context,
    path: &str,
) -> Result<Option<(String, String, String)>, FunctionError> {
    let reference = context.workspace_context().ok_or_else(invalid)?;
    let folders = context.host().workspace().get_folders(reference)?;
    Ok(folders["folders"][0]["path"]
        .as_str()
        .and_then(|workspace| package(Path::new(workspace), path)))
}

/// The instance root, module path and package import path of the Go file at
/// workspace-relative `path`: the nearest `go.mod` at or above its folder.
fn package(workspace: &Path, path: &str) -> Option<(String, String, String)> {
    let folder = folder_of(path);
    let parts: Vec<&str> = if folder == "." {
        vec![]
    } else {
        folder.split('/').collect()
    };
    (0..=parts.len()).rev().find_map(|depth| {
        let root = parts[..depth].join("/");
        let go_mod = std::fs::read_to_string(workspace.join(&root).join("go.mod")).ok()?;
        let module = module_path(&go_mod)?;
        let inner = parts[depth..].join("/");
        let suite = if inner.is_empty() {
            module.clone()
        } else {
            format!("{module}/{inner}")
        };
        Some((
            if root.is_empty() { ".".into() } else { root },
            module,
            suite,
        ))
    })
}

/// A native test run ended: record its top-level statuses and name the open
/// test files whose markers changed, so the host draws them again.
fn finished(params: Value, context: &Context, markers: &Markers) -> Result<Value, FunctionError> {
    let reference = context.workspace_context().ok_or_else(invalid)?;
    let run = params["runID"].as_str().ok_or_else(invalid)?;
    let host = context.host();
    let mut rows = Vec::new();
    let mut offset = Some(0u64);
    for _ in 0..MAX_RESULT_PAGES {
        let Some(at) = offset else { break };
        context.check_cancelled()?;
        let page = host
            .tests()
            .results(reference, json!({"runID": run, "offset": at}))?;
        rows.extend(page["tests"].as_array().into_iter().flatten().cloned());
        offset = page["nextOffset"].as_u64();
    }
    let capabilities = host.capabilities()?;
    let drawn = |token: &str| {
        capabilities["services"]["editor"]["options"]["actionIcons"]
            .as_array()
            .is_some_and(|icons| icons.iter().any(|icon| icon == token))
    };
    let tests = rows.iter().filter_map(|row| {
        Some((
            row["suite"].as_str()?,
            row["case"].as_str()?,
            row["status"].as_str()?,
        ))
    });
    let documents = markers.finish(reference.context_id(), tests, &drawn);
    Ok(if documents.is_empty() {
        json!({})
    } else {
        json!({"documents": documents})
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_cannot_escape_or_become_options() {
        for path in [
            "",
            "../main.go",
            "/main.go",
            "a/../main.go",
            "C:/main.go",
            "a\\main.go",
            "a\n.go",
        ] {
            assert!(!safe_path(path), "{path}");
        }
        assert!(safe_path("项目/with spaces/main.go"));
    }

    #[test]
    fn a_test_file_belongs_to_the_nearest_module() {
        let workspace = std::env::temp_dir().join(format!("go-run-package-{}", std::process::id()));
        std::fs::create_dir_all(workspace.join("nested/pkg/deep")).unwrap();
        std::fs::write(workspace.join("go.mod"), "module example.com/top\n").unwrap();
        std::fs::write(workspace.join("nested/go.mod"), "module example.com/n\n").unwrap();
        let found = |path| package(&workspace, path);
        assert_eq!(
            found("a_test.go"),
            Some((
                ".".into(),
                "example.com/top".into(),
                "example.com/top".into()
            ))
        );
        assert_eq!(
            found("cmd/x/a_test.go"),
            Some((
                ".".into(),
                "example.com/top".into(),
                "example.com/top/cmd/x".into()
            ))
        );
        assert_eq!(
            found("nested/pkg/deep/a_test.go"),
            Some((
                "nested".into(),
                "example.com/n".into(),
                "example.com/n/pkg/deep".into()
            ))
        );
        std::fs::remove_dir_all(&workspace).unwrap();
    }
}

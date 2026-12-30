//! The editor's test markers: the last status of each test function a native
//! test run reported (API-29 `tests/start`), drawn as the ▶ beside it
//! (`test-passed`, `test-failed`, `test-skipped`). State lives for the
//! backend session only; a restarted backend draws plain `test` again.
//!
//! A run reports suites as package import paths. The module each run
//! started in maps them back to package folders, which key both the statuses
//! and the open test files the host recollects actions for.

use go_support_backend::go_test::package_folder;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;

/// Statuses kept at most; past it the oldest session state is dropped whole.
const MAX_STATUSES: usize = 20_000;
/// Core recollects at most 128 documents per callback.
const MAX_DOCUMENTS: usize = 128;
/// Module roots kept at most per session.
const MAX_MODULES: usize = 256;

type Folder = (String, String);

#[derive(Default)]
pub struct Markers {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// (context, instance root) → module path.
    modules: HashMap<Folder, String>,
    /// (context, package folder) → test name → status.
    statuses: HashMap<Folder, HashMap<String, &'static str>>,
    count: usize,
    /// (context, package folder) → open test documents seen while collecting.
    documents: HashMap<Folder, BTreeSet<String>>,
}

/// The editor icon for a reported status, if the host draws one.
fn icon(status: &str) -> Option<&'static str> {
    match status {
        "passed" => Some("test-passed"),
        "failed" | "error" => Some("test-failed"),
        "skipped" => Some("test-skipped"),
        _ => None,
    }
}

/// The folder of a workspace-relative file.
pub fn folder_of(path: &str) -> &str {
    path.rsplit_once('/').map_or(".", |(folder, _)| folder)
}

impl Markers {
    /// Remembers the module a run starts in, so its suites map to folders.
    pub fn module(&self, context: &str, root: &str, module: &str) {
        let mut state = self.state.lock().unwrap();
        if state.modules.len() >= MAX_MODULES {
            state.modules.clear();
        }
        state
            .modules
            .insert((context.into(), root.into()), module.into());
    }

    /// The icon of test `name` in the file at `path`, recording the open
    /// document so a finished run can ask the host to draw it again.
    pub fn collect(
        &self,
        context: &str,
        path: &str,
        document: &Value,
        name: &str,
    ) -> Option<&'static str> {
        let key = (context.to_string(), folder_of(path).to_string());
        let mut state = self.state.lock().unwrap();
        if let Some(id) = document_id(document) {
            let documents = state.documents.entry(key.clone()).or_default();
            if documents.len() < MAX_DOCUMENTS || documents.contains(&id) {
                documents.insert(id);
            }
        }
        state.statuses.get(&key)?.get(name).copied()
    }

    /// Records a finished run's statuses and answers the open documents to
    /// recollect. Subtests share their function's marker, so only top-level
    /// tests count.
    pub fn finish<'r>(
        &self,
        context: &str,
        tests: impl IntoIterator<Item = (&'r str, &'r str, &'r str)>,
        icons: &dyn Fn(&str) -> bool,
    ) -> Vec<String> {
        let mut state = self.state.lock().unwrap();
        let mut touched = BTreeSet::new();
        for (suite, case, status) in tests {
            if case.contains('/') {
                continue;
            }
            let Some(folder) = state.folder(context, suite) else {
                continue;
            };
            let key = (context.to_string(), folder);
            let marker = icon(status).filter(|token| icons(token));
            if state.count >= MAX_STATUSES {
                state.statuses.clear();
                state.count = 0;
            }
            let statuses = state.statuses.entry(key.clone()).or_default();
            let before = statuses.len();
            match marker {
                Some(token) => {
                    statuses.insert(case.to_string(), token);
                }
                None => {
                    statuses.remove(case);
                }
            }
            let after = statuses.len();
            state.count = (state.count + after).saturating_sub(before);
            touched.insert(key);
        }
        touched
            .iter()
            .filter_map(|key| state.documents.get(key))
            .flatten()
            .take(MAX_DOCUMENTS)
            .cloned()
            .collect()
    }
}

impl State {
    /// The workspace-relative folder of package `suite`, from the module
    /// whose path holds it; the longest module path wins for nested modules.
    fn folder(&self, context: &str, suite: &str) -> Option<String> {
        self.modules
            .iter()
            .filter(|((owner, _), _)| owner == context)
            .filter_map(|((_, root), module)| {
                let inner = package_folder(module, suite)?;
                let folder = [root.as_str(), inner.as_str()]
                    .into_iter()
                    .filter(|part| !part.is_empty() && *part != ".")
                    .collect::<Vec<_>>()
                    .join("/");
                Some((
                    module.len(),
                    if folder.is_empty() {
                        ".".into()
                    } else {
                        folder
                    },
                ))
            })
            .max()
            .map(|(_, folder)| folder)
    }
}

/// The document service's ID unchanged, a numeric handle as its decimal
/// string.
fn document_id(document: &Value) -> Option<String> {
    match &document["documentID"] {
        Value::String(id) if !id.is_empty() => Some(id.clone()),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_finished_run_marks_its_tests_and_names_their_open_files() {
        let markers = Markers::default();
        markers.module("c", ".", "example.com/a");
        markers.module("c", "nested", "example.com/n");
        assert_eq!(
            markers.collect("c", "cmd/x_test.go", &json!({"documentID": "d1"}), "TestA"),
            None
        );
        markers.collect("c", "nested/x_test.go", &json!({"documentID": 7}), "TestN");
        markers.collect(
            "c",
            "other/y_test.go",
            &json!({"documentID": "d3"}),
            "TestO",
        );
        let documents = markers.finish(
            "c",
            [
                ("example.com/a/cmd", "TestA", "passed"),
                ("example.com/a/cmd", "TestB", "failed"),
                ("example.com/a/cmd", "TestB/sub", "failed"),
                ("example.com/n", "TestN", "skipped"),
                ("example.com/elsewhere", "TestZ", "passed"),
            ],
            &|_| true,
        );
        assert_eq!(documents, ["d1", "7"]);
        let icon = |path, name| markers.collect("c", path, &Value::Null, name);
        assert_eq!(icon("cmd/x_test.go", "TestA"), Some("test-passed"));
        assert_eq!(icon("cmd/other_test.go", "TestB"), Some("test-failed"));
        assert_eq!(icon("nested/x_test.go", "TestN"), Some("test-skipped"));
        assert_eq!(
            markers.collect("other", "cmd/x_test.go", &Value::Null, "TestA"),
            None
        );
    }

    #[test]
    fn a_later_run_replaces_a_marker_and_an_unknown_status_clears_it() {
        let markers = Markers::default();
        markers.module("c", ".", "m");
        markers.finish("c", [("m", "TestA", "failed")], &|_| true);
        markers.finish("c", [("m", "TestA", "passed")], &|_| true);
        assert_eq!(
            markers.collect("c", "a_test.go", &Value::Null, "TestA"),
            Some("test-passed")
        );
        markers.finish("c", [("m", "TestA", "notRun")], &|_| true);
        assert_eq!(
            markers.collect("c", "a_test.go", &Value::Null, "TestA"),
            None
        );
    }

    #[test]
    fn a_host_without_the_status_icons_keeps_plain_markers() {
        let markers = Markers::default();
        markers.module("c", ".", "m");
        markers.finish("c", [("m", "TestA", "passed")], &|token| token == "test");
        assert_eq!(
            markers.collect("c", "a_test.go", &Value::Null, "TestA"),
            None
        );
    }
}

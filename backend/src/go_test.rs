//! The workspace build provider handles `lithe/build/test` separately from
//! the UI backend. One request runs one `go test -json` in the instance
//! folder with the go the host resolved, streams what the tests print, and
//! answers an inline `litheTestResults` report read from the test2json
//! events, so the Tests window shows every test and subtest with its
//! status, duration, failure output and source line.
//!
//! | Selection | Packages | `-run` |
//! | --- | --- | --- |
//! | none | `./...` | — |
//! | project | `./<project>/...` | — |
//! | target | the target's import path | — |
//! | suite | the suite, a package import path | — |
//! | case | as above | each `/` level anchored, `-count=1` |
//!
//! A suite is the import path test2json reports as `Package`, and a case the
//! `Test` name, subtests included (`TestA/sub`), so a row of the Tests window
//! runs again exactly. A selector the module cannot hold is refused rather
//! than widened.

use crate::process::{self, Invocation, Pipe, Utf8};
use lithe_plugin_sdk::{BuildContext, FunctionError, PluginError};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

pub fn regex_literal(name: &str) -> String {
    let mut escaped = String::new();
    for ch in name.chars() {
        if "\\.+*?()|[]{}^$".contains(ch) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    format!("^{escaped}$")
}

const OPERATION: &str = "lithe/build/test";
/// Core keeps 32 MiB of final output; the rest is cut with a note.
const OUTPUT_LIMIT: usize = 32 * 1024 * 1024 - 4 * 1024;
/// Core's bounds on an inline report.
const MAX_CASES: usize = 10_000;
const MAX_NAME_BYTES: usize = 4096;
const MAX_MESSAGE_BYTES: usize = 64 * 1024 - 64;
/// The messages of one report together, well below Core's 8 MiB report.
const MESSAGE_BUDGET: usize = 4 * 1024 * 1024;
/// One test2json line at most; a longer one is shown, not decoded.
const MAX_EVENT_LINE: usize = 1024 * 1024;

/// The params of one test request.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Request {
    /// Workspace-relative instance folder, `.` for the workspace.
    pub root: String,
    pub option_arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub tool: Option<PathBuf>,
    pub user_arguments: Vec<String>,
    /// Workspace-relative folder of the selected project.
    pub project: Option<String>,
    /// Import path of the selected target.
    pub target: Option<String>,
    pub suite: Option<String>,
    pub case: Option<String>,
    pub results: bool,
}

impl Request {
    pub fn parse(params: &Value) -> Result<Self, PluginError> {
        let root = params["root"]
            .as_str()
            .filter(|root| *root == "." || safe_path(root))
            .ok_or_else(|| invalid("The request names no Go module folder."))?
            .to_string();
        let selection = |field: &str, part: &str| -> Result<Option<String>, PluginError> {
            match &params[field] {
                Value::Null => Ok(None),
                value => value[part]
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .map(|text| Some(text.to_string()))
                    .ok_or_else(|| invalid("The selected project or package is incomplete.")),
            }
        };
        let filter = |field: &str| -> Result<Option<String>, PluginError> {
            match &params[field] {
                Value::Null => Ok(None),
                Value::String(text)
                    if !text.is_empty()
                        && text.len() <= MAX_NAME_BYTES
                        && !text.chars().any(char::is_control) =>
                {
                    Ok(Some(text.clone()))
                }
                _ => Err(invalid("The test filter is not valid.")),
            }
        };
        Ok(Self {
            root,
            option_arguments: strings(&params["optionArguments"]),
            environment: params["environment"]
                .as_object()
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string())))
                        .collect()
                })
                .unwrap_or_default(),
            tool: params["tool"]["executable"]
                .as_str()
                .map(PathBuf::from)
                .filter(|path| path.is_absolute()),
            user_arguments: strings(&params["userArguments"]),
            project: selection("project", "path")?,
            target: selection("target", "name")?,
            suite: filter("suite")?,
            case: filter("case")?,
            results: params["testResults"] == true,
        })
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect()
}

fn invalid(message: &str) -> PluginError {
    PluginError::new("go.test.invalidRequest", message)
}

fn unsupported(message: &str) -> PluginError {
    PluginError::new("go.test.unsupportedSelector", message)
}

/// The `module` directive of a `go.mod`, unquoted.
pub fn module_path(go_mod: &str) -> Option<String> {
    go_mod.lines().find_map(|line| {
        let line = line.split("//").next()?.trim();
        let rest = line.strip_prefix("module")?;
        if !rest.starts_with([' ', '\t', '"', '`']) {
            return None;
        }
        let path = rest.trim().trim_matches(|c| c == '"' || c == '`');
        (!path.is_empty()).then(|| path.to_string())
    })
}

/// The folder of `import_path` relative to the module root, `""` for the
/// module's own package, or `None` when the module does not hold it.
pub fn package_folder(module: &str, import_path: &str) -> Option<String> {
    if import_path == module {
        return Some(String::new());
    }
    let rest = import_path.strip_prefix(module)?.strip_prefix('/')?;
    safe_path(rest).then(|| rest.to_string())
}

/// An import path go reads as one: no option, space or control character.
fn import_path(text: &str) -> bool {
    !text.starts_with('-')
        && !text.contains([' ', '\\'])
        && !text.chars().any(char::is_control)
        && text.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// `-run` for one exact test: every subtest level anchored on its own.
pub fn case_pattern(case: &str) -> Option<String> {
    let parts: Vec<_> = case.split('/').collect();
    if parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    Some(
        parts
            .into_iter()
            .map(regex_literal)
            .collect::<Vec<_>>()
            .join("/"),
    )
}

/// The arguments after `go`.
pub fn arguments(request: &Request, module: &str) -> Result<Vec<String>, PluginError> {
    let mut arguments = vec!["test".to_string()];
    arguments.extend(request.option_arguments.iter().cloned());
    arguments.push("-json".into());
    if let Some(case) = &request.case {
        let pattern = case_pattern(case)
            .ok_or_else(|| unsupported("The test name has an empty subtest level."))?;
        arguments.extend(["-count=1".into(), "-run".into(), pattern]);
    }
    let package = match (&request.suite, &request.target) {
        (Some(suite), Some(target)) if suite != target => {
            return Err(unsupported("The test suite is not the selected package."))
        }
        (Some(package), _) | (None, Some(package)) => Some(package),
        (None, None) => None,
    };
    match package {
        Some(package) => {
            if !import_path(package) || package_folder(module, package).is_none() {
                return Err(unsupported("The package is not part of this Go module."));
            }
            arguments.push(package.clone());
        }
        None => arguments.push(project_pattern(request)?),
    }
    arguments.extend(request.user_arguments.iter().cloned());
    Ok(arguments)
}

/// `./...` below the selected project, which lies inside the instance.
fn project_pattern(request: &Request) -> Result<String, PluginError> {
    let Some(project) = &request.project else {
        return Ok("./...".into());
    };
    // Core names projects workspace-relative; `.` is the instance itself.
    let relative = if request.root == "." || project == "." {
        Some(project.as_str())
    } else if project == &request.root {
        Some(".")
    } else {
        project
            .strip_prefix(request.root.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
    };
    match relative {
        Some(".") | Some("") => Ok("./...".into()),
        Some(rest) if safe_path(rest) => Ok(format!("./{rest}/...")),
        _ => Err(unsupported("The project is not inside this Go module.")),
    }
}

pub fn answer(
    workspace: &Path,
    params: &Value,
    context: &BuildContext,
) -> Result<Value, FunctionError> {
    let request = Request::parse(params)?;
    let folder = if request.root == "." {
        workspace.to_path_buf()
    } else {
        workspace.join(&request.root)
    };
    let go_mod = std::fs::read_to_string(folder.join("go.mod"))
        .map_err(|_| PluginError::new("go.test.noModule", "The folder has no readable go.mod."))?;
    let module = module_path(&go_mod)
        .ok_or_else(|| PluginError::new("go.test.noModule", "go.mod names no module."))?;
    let arguments = arguments(&request, &module)?;
    let program = request.tool.clone().unwrap_or_else(|| PathBuf::from("go"));
    let mut console = Console::new(context);
    console.write(&format!("> go {}\n", shown(&arguments)));
    let mut events = Events::new(&request.root, &module);
    let code = process::run(
        &Invocation {
            program,
            arguments: arguments.iter().map(OsString::from).collect(),
            directory: folder,
            environment: request
                .environment
                .iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        },
        context.cancellation(),
        |pipe, bytes| {
            match pipe {
                Pipe::Stdout => events.push(bytes, &mut console),
                Pipe::Stderr => console.push(bytes),
            }
            Ok(())
        },
    )?;
    events.finish(&mut console);
    let (output, truncated) = console.finish();
    if truncated {
        let _ = context
            .diagnostics()
            .degraded(OPERATION, "go.test.outputTruncated", None);
    }
    let (tests, dropped) = events.report();
    let lost = dropped as u64 + events.undecoded;
    if lost > 0 {
        let _ = context
            .diagnostics()
            .degraded(OPERATION, "go.test.reportTruncated", Some(lost));
    }
    let mut answer = json!({ "exitCode": code, "output": output });
    if request.results {
        answer["testResults"] =
            json!({ "format": "litheTestResults", "version": 0, "tests": tests });
    }
    Ok(answer)
}

/// The command line as the output shows it.
fn shown(arguments: &[String]) -> String {
    arguments
        .iter()
        .map(|argument| {
            if argument.is_empty() || argument.contains([' ', '"', '\'']) {
                format!("\"{}\"", argument.replace('"', "\\\""))
            } else {
                argument.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// What go prints, for the host: streamed as progress output as it arrives
/// and kept for the final answer up to Core's bound.
struct Console<'c> {
    context: Option<&'c BuildContext>,
    text: String,
    truncated: bool,
    stderr: Utf8,
}

impl<'c> Console<'c> {
    fn new(context: &'c BuildContext) -> Self {
        Self {
            context: Some(context),
            text: String::new(),
            truncated: false,
            stderr: Utf8::default(),
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let text = self.stderr.push(bytes);
        self.write(&text);
    }

    fn write(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(context) = self.context {
            context.output(text);
        }
        if self.truncated {
            return;
        }
        if self.text.len() + text.len() > OUTPUT_LIMIT {
            let mut end = OUTPUT_LIMIT.saturating_sub(self.text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            self.text.push_str(&text[..end]);
            self.text.push_str("\n…\n");
            self.truncated = true;
        } else {
            self.text.push_str(text);
        }
    }

    fn finish(mut self) -> (String, bool) {
        let rest = self.stderr.finish();
        self.write(&rest);
        (self.text, self.truncated)
    }
}

/// One test as its events describe it so far.
#[derive(Debug, Default)]
struct Case {
    package: String,
    name: String,
    status: Option<&'static str>,
    elapsed: Option<f64>,
    output: String,
}

/// The test2json stream of one run, decoded line by line.
struct Events {
    root: String,
    module: String,
    line: Vec<u8>,
    overflow: bool,
    cases: Vec<Case>,
    index: HashMap<(String, String), usize>,
    dropped: usize,
    /// Lines too long to decode, shown in the output instead.
    undecoded: u64,
}

impl Events {
    fn new(root: &str, module: &str) -> Self {
        Self {
            root: root.to_string(),
            module: module.to_string(),
            line: Vec::new(),
            overflow: false,
            cases: Vec::new(),
            index: HashMap::new(),
            dropped: 0,
            undecoded: 0,
        }
    }

    fn push(&mut self, bytes: &[u8], console: &mut Console<'_>) {
        for &byte in bytes {
            if byte == b'\n' {
                let line = std::mem::take(&mut self.line);
                if self.overflow {
                    self.overflow = false;
                } else {
                    self.event(&line, console);
                }
            } else if self.line.len() < MAX_EVENT_LINE {
                self.line.push(byte);
            } else if !self.overflow {
                // Too long to decode: shown as it is and not decoded.
                self.overflow = true;
                self.undecoded += 1;
                let line = std::mem::take(&mut self.line);
                console.write(&String::from_utf8_lossy(&line));
                console.write("…\n");
            }
        }
    }

    fn finish(&mut self, console: &mut Console<'_>) {
        let line = std::mem::take(&mut self.line);
        if !line.is_empty() && !self.overflow {
            self.event(&line, console);
        }
    }

    fn event(&mut self, line: &[u8], console: &mut Console<'_>) {
        let Ok(Value::Object(event)) = serde_json::from_slice::<Value>(line) else {
            // go prints build failures and the like as plain lines.
            console.write(&String::from_utf8_lossy(line));
            console.write("\n");
            return;
        };
        let text = |key: &str| event.get(key).and_then(Value::as_str).unwrap_or_default();
        let action = text("Action");
        if matches!(action, "output" | "build-output") {
            console.write(text("Output"));
        }
        let (package, test) = (text("Package"), text("Test"));
        if package.is_empty() || test.is_empty() {
            return;
        }
        let Some(index) = self.case(package, test) else {
            return;
        };
        let case = &mut self.cases[index];
        match action {
            "output" => {
                if case.output.len() < MAX_MESSAGE_BYTES {
                    case.output.push_str(text("Output"));
                }
            }
            "pass" | "fail" | "skip" => {
                case.status = Some(match action {
                    "pass" => "passed",
                    "fail" => "failed",
                    _ => "skipped",
                });
                case.elapsed = event.get("Elapsed").and_then(Value::as_f64);
            }
            _ => {}
        }
    }

    fn case(&mut self, package: &str, test: &str) -> Option<usize> {
        let key = (package.to_string(), test.to_string());
        if let Some(&index) = self.index.get(&key) {
            return Some(index);
        }
        if self.cases.len() >= MAX_CASES
            || package.len() > MAX_NAME_BYTES
            || test.len() > MAX_NAME_BYTES
        {
            self.dropped += 1;
            return None;
        }
        self.cases.push(Case {
            package: key.0.clone(),
            name: key.1.clone(),
            ..Case::default()
        });
        self.index.insert(key, self.cases.len() - 1);
        Some(self.cases.len() - 1)
    }

    /// The report's cases and how many tests did not fit. A test that
    /// started but never ended, as when the binary crashed, is an error.
    fn report(&self) -> (Vec<Value>, usize) {
        let mut budget = MESSAGE_BUDGET;
        let tests = self
            .cases
            .iter()
            .map(|case| {
                let status = case.status.unwrap_or("error");
                let mut entry = Map::new();
                entry.insert("suite".into(), json!(case.package));
                entry.insert("case".into(), json!(case.name));
                entry.insert("status".into(), json!(status));
                if let Some(millis) = case
                    .elapsed
                    .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                    .map(|seconds| (seconds * 1000.0).round() as u64)
                {
                    entry.insert("durationMillis".into(), json!(millis));
                }
                if status != "passed" {
                    let message = message(&case.output);
                    if !message.is_empty() && message.len() <= budget {
                        budget -= message.len();
                        entry.insert("message".into(), json!(message));
                    }
                    if let Some((path, line)) = self.location(case) {
                        entry.insert("path".into(), json!(path));
                        entry.insert("line".into(), json!(line));
                    }
                }
                Value::Object(entry)
            })
            .collect();
        (tests, self.dropped)
    }

    /// The first `file_test.go:12:` line of the test's output, as a
    /// workspace-relative path inside the instance.
    fn location(&self, case: &Case) -> Option<(String, u64)> {
        let folder = package_folder(&self.module, &case.package)?;
        case.output.lines().find_map(|line| {
            let (file, rest) = line.trim_start().split_once(':')?;
            let number: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let line = number.parse::<u64>().ok().filter(|line| *line > 0)?;
            if !rest[number.len()..].starts_with(':')
                || !file.ends_with(".go")
                || !safe_path(file)
                || file.contains('/')
            {
                return None;
            }
            let path = [self.root.as_str(), folder.as_str(), file]
                .into_iter()
                .filter(|part| !part.is_empty() && *part != ".")
                .collect::<Vec<_>>()
                .join("/");
            Some((path, line))
        })
    }
}

/// The test's own output without go's `=== RUN` and `--- FAIL` headers,
/// within Core's bound.
fn message(output: &str) -> String {
    let mut text = String::new();
    for line in output.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("=== ") || trimmed.starts_with("--- ") {
            continue;
        }
        if text.len() + line.len() + 1 > MAX_MESSAGE_BYTES {
            break;
        }
        text.push_str(line.trim_end());
        text.push('\n');
    }
    text.replace('\0', "").trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet() -> Console<'static> {
        Console {
            context: None,
            text: String::new(),
            truncated: false,
            stderr: Utf8::default(),
        }
    }

    #[test]
    fn the_module_directive_is_read_with_quotes_and_comments() {
        assert_eq!(
            module_path("// x\nmodule example.com/a // c\n\ngo 1.23\n").as_deref(),
            Some("example.com/a")
        );
        assert_eq!(
            module_path("module \"example.com/q\"\n").as_deref(),
            Some("example.com/q")
        );
        assert_eq!(module_path("modules x\n"), None);
        assert_eq!(module_path("go 1.23\n"), None);
    }

    #[test]
    fn packages_resolve_to_folders_of_the_module_only() {
        assert_eq!(
            package_folder("example.com/a", "example.com/a").as_deref(),
            Some("")
        );
        assert_eq!(
            package_folder("example.com/a", "example.com/a/cmd/x").as_deref(),
            Some("cmd/x")
        );
        assert_eq!(package_folder("example.com/a", "example.com/ab"), None);
        assert_eq!(package_folder("example.com/a", "example.com/a/../b"), None);
    }

    #[test]
    fn a_case_runs_exactly_its_subtest_levels() {
        assert_eq!(case_pattern("TestA").as_deref(), Some("^TestA$"));
        assert_eq!(
            case_pattern("TestA/b.c_(1)").as_deref(),
            Some("^TestA$/^b\\.c_\\(1\\)$")
        );
        assert_eq!(case_pattern("TestA//x"), None);
    }

    fn request(params: Value) -> Request {
        Request::parse(&params).unwrap()
    }

    #[test]
    fn selections_become_packages_and_filters() {
        let module = "example.com/a";
        let base = json!({"root": ".", "optionArguments": ["-race"], "userArguments": ["-v"]});
        assert_eq!(
            arguments(&request(base.clone()), module).unwrap(),
            ["test", "-race", "-json", "./...", "-v"]
        );
        let mut project = base.clone();
        project["project"] = json!({"name": "example.com/a/sub", "path": "sub"});
        assert_eq!(
            arguments(&request(project), module).unwrap()[3],
            "./sub/..."
        );
        let mut case = base.clone();
        case["suite"] = json!("example.com/a/cmd");
        case["case"] = json!("TestX/y");
        assert_eq!(
            arguments(&request(case), module).unwrap(),
            [
                "test",
                "-race",
                "-json",
                "-count=1",
                "-run",
                "^TestX$/^y$",
                "example.com/a/cmd",
                "-v"
            ]
        );
        let mut target = base.clone();
        target["target"] = json!({"name": "example.com/a/cmd", "path": "cmd"});
        target["case"] = json!("TestX");
        assert_eq!(
            arguments(&request(target), module).unwrap()[6],
            "example.com/a/cmd"
        );
    }

    #[test]
    fn selectors_outside_the_module_are_refused_not_widened() {
        let module = "example.com/a";
        for params in [
            json!({"root": ".", "suite": "example.com/other"}),
            json!({"root": ".", "suite": "-exec=evil"}),
            json!({"root": ".", "suite": "example.com/a/x", "target": {"name": "example.com/a/y", "path": "y"}}),
            json!({"root": "mod", "project": {"name": "p", "path": "elsewhere"}}),
        ] {
            let error = arguments(&request(params.clone()), module).unwrap_err();
            assert_eq!(error.code(), "go.test.unsupportedSelector", "{params}");
        }
        assert!(Request::parse(&json!({"root": "../x"})).is_err());
        assert!(Request::parse(&json!({"root": ".", "case": "a\nb"})).is_err());
    }

    #[test]
    fn a_nested_instance_runs_its_projects_relative_to_its_root() {
        let request = request(json!({"root": "mod", "project": {"name": "p", "path": "mod/sub"}}));
        assert_eq!(
            arguments(&request, "example.com/m").unwrap()[2],
            "./sub/..."
        );
        let module =
            Request::parse(&json!({"root": "mod", "project": {"name": "p", "path": "mod"}}))
                .unwrap();
        assert_eq!(arguments(&module, "example.com/m").unwrap()[2], "./...");
    }

    #[test]
    fn events_become_cases_with_failure_output_and_location() {
        let stream = [
            r#"{"Action":"start","Package":"example.com/a/cmd"}"#,
            r#"{"Action":"run","Package":"example.com/a/cmd","Test":"TestOK"}"#,
            r#"{"Action":"output","Package":"example.com/a/cmd","Test":"TestOK","Output":"=== RUN   TestOK\n"}"#,
            r#"{"Action":"pass","Package":"example.com/a/cmd","Test":"TestOK","Elapsed":0.012}"#,
            r#"{"Action":"run","Package":"example.com/a/cmd","Test":"TestBad/sub"}"#,
            r#"{"Action":"output","Package":"example.com/a/cmd","Test":"TestBad/sub","Output":"    main_test.go:9: want 1\n"}"#,
            r#"{"Action":"output","Package":"example.com/a/cmd","Test":"TestBad/sub","Output":"--- FAIL: TestBad/sub (0.00s)\n"}"#,
            r#"{"Action":"fail","Package":"example.com/a/cmd","Test":"TestBad/sub","Elapsed":0}"#,
            r#"{"Action":"run","Package":"example.com/a/cmd","Test":"TestSkip"}"#,
            r#"{"Action":"skip","Package":"example.com/a/cmd","Test":"TestSkip","Elapsed":0}"#,
            r#"{"Action":"run","Package":"example.com/a/cmd","Test":"TestCrash"}"#,
            "# example.com/a/broken",
            r#"{"Action":"fail","Package":"example.com/a/cmd","Elapsed":0.2}"#,
        ]
        .join("\n");
        let mut console = quiet();
        let mut events = Events::new("mod", "example.com/a");
        let (first, second) = stream.as_bytes().split_at(97);
        events.push(first, &mut console);
        events.push(second, &mut console);
        events.finish(&mut console);
        let (tests, dropped) = events.report();
        assert_eq!(dropped, 0);
        assert_eq!(
            Value::Array(tests),
            json!([
                {"suite": "example.com/a/cmd", "case": "TestOK", "status": "passed", "durationMillis": 12},
                {"suite": "example.com/a/cmd", "case": "TestBad/sub", "status": "failed", "durationMillis": 0,
                 "message": "    main_test.go:9: want 1", "path": "mod/cmd/main_test.go", "line": 9},
                {"suite": "example.com/a/cmd", "case": "TestSkip", "status": "skipped", "durationMillis": 0},
                {"suite": "example.com/a/cmd", "case": "TestCrash", "status": "error"},
            ])
        );
        let (output, _) = console.finish();
        assert!(output.contains("=== RUN   TestOK\n"));
        assert!(output.contains("# example.com/a/broken\n"));
    }

    #[test]
    fn the_report_stays_within_cores_bounds() {
        let mut console = quiet();
        let mut events = Events::new(".", "m");
        for index in 0..MAX_CASES + 5 {
            let line = format!(
                "{{\"Action\":\"pass\",\"Package\":\"m\",\"Test\":\"T{index}\",\"Elapsed\":0}}\n"
            );
            events.push(line.as_bytes(), &mut console);
        }
        let long = "x".repeat(MAX_MESSAGE_BYTES * 2);
        let mut overflow = Events::new(".", "m");
        let line = json!({"Action":"output","Package":"m","Test":"T","Output":long}).to_string();
        overflow.push(format!("{line}\n").as_bytes(), &mut console);
        let (tests, dropped) = events.report();
        assert_eq!((tests.len(), dropped), (MAX_CASES, 5));
        assert_eq!(overflow.undecoded, 0);
        let huge = format!("{}\n", "y".repeat(MAX_EVENT_LINE + 1));
        overflow.push(huge.as_bytes(), &mut console);
        assert_eq!(overflow.undecoded, 1);
        let (tests, _) = overflow.report();
        assert!(tests[0]
            .get("message")
            .is_none_or(|m| m.as_str().unwrap().len() <= MAX_MESSAGE_BYTES));
    }
}

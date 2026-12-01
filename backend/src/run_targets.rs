//! Go's runnable declarations, read from the live buffer by tree-sitter-go.
//! Collection never imports a package or executes the user's code.

use serde_json::{json, Value};
use tree_sitter::{Node, Parser};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub kind: &'static str,
    pub name: String,
    pub line: usize,
    pub filter: String,
    pub benchmarks: String,
}

fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    node.utf8_text(source.as_bytes()).unwrap_or_default()
}

/// Only top-level functions with the signatures recognized by `go test` get
/// actions. Methods, comments, strings and generic functions are excluded.
pub fn discover(path: &str, source: &str) -> Vec<Target> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .expect("pinned Go grammar");
    let Some(tree) = parser.parse(source, None) else {
        return vec![];
    };
    let root = tree.root_node();
    let mut cursor = root.walk();
    let nodes: Vec<_> = root.named_children(&mut cursor).collect();
    let package = nodes.iter().find(|node| node.kind() == "package_clause");
    let main_package = package
        .and_then(|node| node.named_child(0))
        .is_some_and(|node| text(node, source) == "main");
    let test_file = path.ends_with("_test.go");
    let mut imports = Vec::new();
    fn testing_imports(node: Node<'_>, source: &str, imports: &mut Vec<String>) {
        if node.kind() == "import_spec" {
            if node
                .child_by_field_name("path")
                .is_some_and(|n| matches!(text(n, source), "\"testing\"" | "`testing`"))
            {
                imports.push(
                    node.child_by_field_name("name")
                        .map(|n| text(n, source))
                        .unwrap_or("testing")
                        .to_owned(),
                );
            }
            return;
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            testing_imports(child, source, imports);
        }
    }
    for node in &nodes {
        if node.kind() == "import_declaration" {
            testing_imports(*node, source, &mut imports);
        }
    }
    let mut targets = Vec::new();
    for node in nodes
        .iter()
        .filter(|node| node.kind() == "function_declaration")
    {
        if node.has_error()
            || node.child_by_field_name("type_parameters").is_some()
            || node.child_by_field_name("result").is_some()
            || node.child_by_field_name("body").is_none()
        {
            continue;
        }
        let Some(name) = node.child_by_field_name("name") else {
            continue;
        };
        let Some(parameters) = node.child_by_field_name("parameters") else {
            continue;
        };
        let name = text(name, source);
        let kind = if !test_file
            && main_package
            && name == "main"
            && parameters.named_child_count() == 0
        {
            "main"
        } else if test_file {
            let expected = [
                ("Test", "test", "T"),
                ("Benchmark", "benchmark", "B"),
                ("Fuzz", "fuzz", "F"),
            ]
            .into_iter()
            .find(|(prefix, _, _)| {
                name.strip_prefix(prefix)
                    .is_some_and(|suffix| !suffix.chars().next().is_some_and(char::is_lowercase))
            });
            let Some((_, kind, parameter_type)) = expected else {
                continue;
            };
            if parameters.named_child_count() != 1 {
                continue;
            }
            let parameter = parameters.named_child(0).unwrap();
            if parameter.kind() != "parameter_declaration" {
                continue;
            }
            let mut cursor = parameter.walk();
            if parameter
                .children_by_field_name("name", &mut cursor)
                .count()
                > 1
            {
                continue;
            }
            let Some(pointer) = parameter.child_by_field_name("type") else {
                continue;
            };
            if pointer.kind() != "pointer_type" {
                continue;
            }
            let Some(ty) = pointer.named_child(0) else {
                continue;
            };
            let valid_type = match ty.kind() {
                "qualified_type" => {
                    ty.child_by_field_name("package")
                        .is_some_and(|n| imports.iter().any(|alias| alias == text(n, source)))
                        && ty
                            .child_by_field_name("name")
                            .is_some_and(|n| text(n, source) == parameter_type)
                }
                "type_identifier" => {
                    imports.iter().any(|alias| alias == ".") && text(ty, source) == parameter_type
                }
                _ => false,
            };
            if !valid_type {
                continue;
            }
            kind
        } else {
            continue;
        };
        targets.push(Target {
            kind,
            name: name.to_owned(),
            line: node.start_position().row + 1,
            filter: regex_literal(name),
            benchmarks: String::new(),
        });
    }
    if test_file && !targets.is_empty() {
        let names = |benchmark| {
            targets
                .iter()
                .filter(|t| (t.kind == "benchmark") == benchmark)
                .map(|t| t.filter.as_str())
                .collect::<Vec<_>>()
                .join("|")
        };
        let filter = names(false);
        let benchmarks = names(true);
        targets.insert(
            0,
            Target {
                kind: "all",
                name: path.to_owned(),
                filter,
                benchmarks,
                line: package.map_or(1, |node| node.start_position().row + 1),
            },
        );
    }
    targets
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

/// Run the package so sibling files and imports participate. A benchmark or
/// fuzz target must not silently run the package's other tests.
pub fn arguments(target: &Target) -> Value {
    match target.kind {
        "main" => json!(["run", "."]),
        "all" => {
            let filter = if target.filter.is_empty() {
                "^$"
            } else {
                &target.filter
            };
            if target.benchmarks.is_empty() {
                json!(["test", "-count=1", "-run", filter, "."])
            } else {
                json!([
                    "test",
                    "-count=1",
                    "-run",
                    filter,
                    "-bench",
                    target.benchmarks,
                    "."
                ])
            }
        }
        "benchmark" => json!([
            "test",
            "-run",
            "^$",
            "-bench",
            regex_literal(&target.name),
            "."
        ]),
        "fuzz" => json!(["test", "-count=1", "-run", regex_literal(&target.name), "."]),
        _ => json!(["test", "-count=1", "-run", regex_literal(&target.name), "."]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_requires_a_real_top_level_entrypoint() {
        for source in [
            "package other\nfunc main() {}",
            "package main\n// func main() {}",
            "package main\nvar s = `func main() {}`",
            "package main\nfunc (x T) main() {}",
            "package main\nfunc main(x int) {}",
            "package main\nfunc main() int { return 1 }",
        ] {
            assert!(discover("main.go", source).is_empty(), "{source}");
        }
        let targets = discover(
            "cmd/hello world/main.go",
            "package main\nfunc main() { helper() }",
        );
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].line, 2);
        assert_eq!(arguments(&targets[0]), json!(["run", "."]));
    }

    #[test]
    fn tests_require_go_testing_names_and_signatures() {
        let source = r#"package demo_test
import check "testing"
// func TestComment(t *check.T) {}
func TestOne(t *check.T) {}
func TestOther(t *check.T) {}
func Testlower(t *check.T) {}
func TestHelper() {}
func TestWrong(t *other.T) {}
func TestGeneric[T any](t *check.T) {}
func BenchmarkOne(b *check.B) {}
func FuzzOne(f *check.F) {}
"#;
        let targets = discover("demo_test.go", source);
        assert_eq!(
            targets.iter().map(|t| t.kind).collect::<Vec<_>>(),
            ["all", "test", "test", "benchmark", "fuzz"]
        );
        assert_eq!(
            arguments(&targets[1]),
            json!(["test", "-count=1", "-run", "^TestOne$", "."])
        );
        assert_eq!(
            arguments(&targets[3]),
            json!(["test", "-run", "^$", "-bench", "^BenchmarkOne$", "."])
        );
        assert_eq!(
            arguments(&targets[0]),
            json!([
                "test",
                "-count=1",
                "-run",
                "^TestOne$|^TestOther$|^FuzzOne$",
                "-bench",
                "^BenchmarkOne$",
                "."
            ])
        );
        assert!(discover("helper.go", source).is_empty());
    }
}

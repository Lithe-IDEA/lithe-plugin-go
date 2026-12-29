//! API-35 v1. Only the Dependencies panel may relay calls. Neither the
//! project nor the caller supplies a URL, filesystem path or executable.
use crate::modules::{find_go_mods, module_dirs, single_local_root};
use lithe_plugin_sdk::{Backend, Context, FunctionError, WorkspaceContext};
use semver::Version;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::time::{Duration, Instant};

mod metadata;

const INVENTORY: &str = "dependencies.inventory";
const UPDATE: &str = "dependencies.update";
const PANEL: &str = "dev.lithe.dependencies";
// Exact names, never a domain/prefix heuristic. Only these constants can
// enter a proxy request, even if a manifest contains an arbitrary path.
const PUBLIC: &[&str] = &[
    "golang.org/x/text",
    "golang.org/x/net",
    "golang.org/x/sys",
    "golang.org/x/crypto",
    "golang.org/x/mod",
    "golang.org/x/sync",
    "golang.org/x/tools",
    "golang.org/x/time",
    "golang.org/x/term",
    "github.com/google/uuid",
    "github.com/stretchr/testify",
];

pub fn register(backend: &mut Backend) -> Result<(), FunctionError> {
    backend
        .function(INVENTORY, inventory)?
        .suppress_success_diagnostics(INVENTORY)?
        .function(UPDATE, update)?;
    Ok(())
}

fn authorized(ctx: &Context) -> Result<&WorkspaceContext, FunctionError> {
    ctx.check_cancelled()?;
    ctx.workspace_context()
        .filter(|_| ctx.caller().is_some_and(|c| c.plugin_id() == PANEL))
        .ok_or_else(|| FunctionError::internal("go.dependencies.denied"))
}

fn stable(v: &str) -> Option<Version> {
    let v = Version::parse(v.strip_prefix('v')?).ok()?;
    (v.pre.is_empty() && v.build.is_empty() && v.major <= 1).then_some(v)
}

// A deliberately small subset of go.mod. Process replacements before
// granting any lookups, including replacements below the require block.
fn declarations(text: &str) -> Option<Vec<(&str, &str, bool, &'static str)>> {
    let mut block = None;
    let mut replaced = HashSet::new();
    let mut requires = Vec::new();
    let mut module = None;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let (code, comment) = line.split_once("//").unwrap_or((line, ""));
        let code = code.trim();
        if code.is_empty() {
            continue;
        }
        if let Some(op) = code.strip_suffix('(') {
            if block.replace(op.trim()).is_some() {
                return None;
            }
            continue;
        }
        if code == ")" {
            block.take()?;
            continue;
        }
        let mut tokens = code.split_whitespace();
        let op = match block {
            Some(op) => op,
            None => tokens.next()?,
        };
        let name = tokens.next()?;
        let name = name
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(name);
        match op {
            "module" => {
                if module.replace(name).is_some() {
                    return None;
                }
            }
            "replace" | "exclude" => {
                if name.contains(['"', '`', '\\']) {
                    return None;
                }
                replaced.insert(name);
            }
            "require" => {
                let version = tokens.next()?;
                if tokens.next().is_some()
                    || name.is_empty()
                    || name.len() > 1024
                    || version.len() > 1024
                {
                    return None;
                }
                let indirect = matches!(
                    comment.split_whitespace().next(),
                    Some("indirect" | "indirect;")
                );
                requires.push((name, version, indirect));
            }
            "go" | "toolchain" | "godebug" | "tool" | "retract" | "ignore" => (),
            _ => return None,
        }
    }
    if block.is_some() {
        return None;
    }
    let module = module?;
    Some(
        requires
            .into_iter()
            .map(|(name, version, indirect)| {
                let reason = if replaced.contains(name) || name == module {
                    "replace"
                } else if !PUBLIC.contains(&name) {
                    "private"
                } else if stable(version).is_none() {
                    "unsupported"
                } else {
                    ""
                };
                (name, version, indirect, reason)
            })
            .collect(),
    )
}

fn rows(reference: &WorkspaceContext, root: &str, path: &str, text: &str) -> Option<Vec<Value>> {
    let digest = Sha256::digest(text.as_bytes());
    let scope = json!([reference.to_value(), root, path]).to_string();
    Some(
        declarations(text)?
            .into_iter()
            .enumerate()
            .map(|(index, (name, version, indirect, reason))| {
                let lookup = if reason.is_empty() {
                    let hash = Sha256::new()
                        .chain_update(&scope)
                        .chain_update(digest)
                        .chain_update((index as u64).to_be_bytes())
                        .finalize();
                    format!("{hash:x}")
                } else {
                    String::new()
                };
                json!({"name":name,"version":version,"source":path,"ecosystem":"Go",
            "kind":if indirect {"indirect"} else {"direct"},"lookup":lookup,"reason":reason})
            })
            .collect(),
    )
}

fn read(
    ctx: &Context,
    reference: &WorkspaceContext,
    root: &str,
    path: &str,
) -> Result<Option<String>, FunctionError> {
    ctx.check_cancelled()?;
    let file = match ctx.host().workspace().read_file(
        reference,
        json!({
            "resource":{"rootID":root,"path":path},"maximumBytes":131072
        }),
    ) {
        Err(err) if err.code() == "plugin.host.notFound" => return Ok(None),
        result => result?,
    };
    if file["isTruncated"] != true {
        if let Some(text) = file["text"].as_str() {
            return Ok(Some(text.to_owned()));
        }
    }
    Err(FunctionError::internal("go.dependencies.invalidFile"))
}

fn scan(
    ctx: &Context,
    reference: &WorkspaceContext,
    expired: impl Fn() -> bool,
) -> Result<(String, Vec<Value>, bool), FunctionError> {
    let host = ctx.host();
    let contexts = host.workspace().list_contexts()?;
    let Some(root) = contexts["contexts"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| WorkspaceContext::from_value(c).as_ref().ok() == Some(reference))
        .and_then(single_local_root)
    else {
        return Ok((String::new(), vec![], false));
    };
    if expired() {
        return Ok((String::new(), vec![], true));
    }
    let found = find_go_mods(&host, reference, root)?;
    let dirs = module_dirs(found.paths.iter().map(String::as_str));
    let mut limited = found.truncated || dirs.len() > 31;
    let mut output = Vec::new();
    let mut budget = 250_000usize;
    // Always try the root even while the workspace search index is warming.
    let paths = std::iter::once("go.mod".to_owned())
        .chain(dirs.into_iter().take(31).map(|d| format!("{d}/go.mod")));
    'files: for path in paths {
        if expired() {
            limited = true;
            break;
        }
        if path.len() > 1024 || path.contains(['\\', ':']) || path.chars().any(char::is_control) {
            limited = true;
            continue;
        }
        let Some(text) = read(ctx, reference, root, &path)? else {
            continue;
        };
        let Some(items) = rows(reference, root, &path, &text) else {
            limited = true;
            continue;
        };
        for row in items {
            let size = row.to_string().len() + 1;
            if output.len() == 256 || size > budget {
                limited = true;
                break 'files;
            }
            budget -= size;
            output.push(row);
        }
    }
    ctx.check_cancelled()?;
    Ok((root.to_string(), output, limited))
}

fn inventory(_: Value, ctx: &Context) -> Result<Value, FunctionError> {
    let (_, rows, limited) = scan(ctx, authorized(ctx)?, || false)?;
    if limited {
        ctx.diagnostics()
            .degraded(INVENTORY, "go.dependencies.partial", None)?;
    }
    Ok(json!({"rows":rows,"limited":limited,"warnings":[],"issue":""}))
}

fn outcome(status: &str) -> Value {
    json!({"status":status,"strategy":"none","latest":"","suggested":""})
}

fn timeout(elapsed: Duration, cap: u64) -> Option<u64> {
    // Leave time for SDK round trips and serialization within the 6s budget.
    let remaining = Duration::from_millis(5800)
        .checked_sub(elapsed)?
        .as_millis() as u64;
    (remaining >= 250).then_some(remaining.min(cap))
}

fn update(params: Value, ctx: &Context) -> Result<Value, FunctionError> {
    let started = Instant::now();
    let reference = authorized(ctx)?;
    let Some(key) = params["lookup"]
        .as_str()
        .filter(|s| s.len() == 64 && params["confirmed"] == true)
    else {
        return Ok(outcome("denied"));
    };
    let expired = || timeout(started.elapsed(), 3500).is_none();
    let (root, rows, _) = scan(ctx, reference, expired)?;
    ctx.check_cancelled()?;
    if expired() {
        return Ok(outcome("failed"));
    }
    let Some(row) = rows
        .iter()
        .find(|r| r["lookup"] == key && r["reason"] == "")
    else {
        return Ok(outcome("stale"));
    };
    let Some(name) = PUBLIC.iter().find(|&&n| row["name"] == n) else {
        return Ok(outcome("denied"));
    };
    // Workspace replacements override go.mod. Don't resolve local targets.
    let mut path = row["source"].as_str().unwrap_or_default();
    loop {
        if expired() {
            return Ok(outcome("failed"));
        }
        let parent = path.rsplit_once('/').map(|(dir, _)| dir);
        let work = parent.map_or_else(|| "go.work".to_owned(), |dir| format!("{dir}/go.work"));
        if read(ctx, reference, &root, &work)?.is_some_and(|s| s.contains("replace")) {
            return Ok(outcome("unsupported"));
        }
        let Some(dir) = parent else {
            break;
        };
        path = dir;
    }
    let get = |url: String, ms: u64| {
        ctx.host().network().request(
            reference,
            json!({
                "url":url,"method":"GET","timeoutMilliseconds":ms,"maximumResponseBytes":131072
            }),
        )
    };
    ctx.check_cancelled()?;
    let Some(ms) = timeout(started.elapsed(), 3500) else {
        return Ok(outcome("failed"));
    };
    let response = get(format!("https://proxy.golang.org/{name}/@v/list"), ms)?;
    ctx.check_cancelled()?;
    let mut result = compare(row, &response);
    if let Some(source) = metadata::source(name, &result) {
        if let Some(ms) = timeout(started.elapsed(), 2500) {
            ctx.check_cancelled()?;
            let reply = get(source.url(), ms);
            ctx.check_cancelled()?;
            match reply {
                Ok(value) => source.attach(&mut result, &value),
                Err(_) => {
                    let _ = ctx.diagnostics().degraded(
                        UPDATE,
                        "go.dependencies.metadataUnavailable",
                        None,
                    );
                }
            }
        }
    }
    ctx.check_cancelled()?;
    Ok(result)
}

fn compare(row: &Value, response: &Value) -> Value {
    if matches!(response["status"].as_u64(), Some(404 | 410)) {
        return outcome("notFound");
    }
    if response["status"] != 200 || response["encoding"] != "utf8" {
        return outcome("failed");
    }
    let Some(current) = row["version"].as_str().and_then(stable) else {
        return outcome("unsupported");
    };
    let versions = response["body"]
        .as_str()
        .unwrap_or_default()
        .lines()
        .filter_map(stable);
    let Some(latest) = versions.clone().max() else {
        return outcome("unknown");
    };
    let mut result = outcome(if latest == current {
        "current"
    } else {
        "ahead"
    });
    result["latest"] = json!(format!("v{latest}"));
    if latest > current {
        if let Some(name) = PUBLIC.iter().find(|&&n| row["name"] == n) {
            let url = format!("https://proxy.golang.org/{name}/@v/list");
            let mut candidates =
                vec![json!({"version":result["latest"],"kind":"latest","url":url})];
            if let Some(patch) = versions
                .filter(|v| v.major == current.major && v.minor == current.minor && *v > current)
                .max()
                .filter(|v| *v != latest)
            {
                candidates
                    .push(json!({"version":format!("v{patch}"),"kind":"sameMinor","url":url}));
            }
            result["candidates"] = Value::Array(candidates);
        }
        let indirect = row["kind"] == "indirect";
        result["status"] = json!(if latest.major != current.major {
            "major"
        } else if latest.minor != current.minor {
            "minor"
        } else {
            "patch"
        });
        result["strategy"] = json!(if indirect { "parent" } else { "review" });
        result["advice"] = json!(if indirect {
            "先检查引入该模块的直接依赖。Review the direct dependency that pulls in this module."
        } else {
            "升级前核对 API 兼容性和最低 Go 版本，并运行测试。Check API compatibility and the minimum Go version, then run tests before upgrading."
        });
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "module example.org/app\n\ngo 1.23\nrequire golang.org/x/text v0.22.0\n";

    fn parse(path: &str, text: &str) -> Vec<Value> {
        rows(
            &WorkspaceContext::new("fixture", 1).unwrap(),
            "root",
            path,
            text,
        )
        .unwrap()
    }

    #[test]
    fn lookup_binds_manifest_not_module_domain() {
        let row = &parse("go.mod", SAMPLE)[0];
        assert_eq!(row["name"], "golang.org/x/text");
        assert_eq!(row["kind"], "direct");
        assert_eq!(row["lookup"].as_str().unwrap().len(), 64);
        assert_eq!(*row, parse("go.mod", SAMPLE)[0]);
        assert_ne!(row["lookup"], parse("sub/go.mod", SAMPLE)[0]["lookup"]);
        assert_ne!(
            row["lookup"],
            parse("go.mod", &SAMPLE.replace("22", "23"))[0]["lookup"]
        );
    }

    #[test]
    fn block_and_late_replacement_disable_queries() {
        let text = format!("{SAMPLE}require (\ncorp.internal/team v1.2.3 // indirect\ngolang.org/x/text/secret v0.1.0\ngolang.org/x/net v0.2.0-rc.1\n)\nreplace (\n\"golang.org/x/text\" => ../local\n)\n");
        let rows = parse("go.mod", &text);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0]["reason"], "replace");
        assert_eq!(rows[1]["kind"], "indirect");
        assert_eq!(rows[2]["reason"], "private");
        assert_eq!(rows[3]["reason"], "unsupported");
        assert!(rows.iter().all(|r| r["lookup"] == ""));
        assert!(!rows[0].to_string().contains("../local"));
        assert!(declarations(&format!("{SAMPLE}replace (\n")).is_none());
    }

    fn response(body: &str) -> Value {
        json!({"status":200,"encoding":"utf8","body":body})
    }

    #[test]
    fn candidates_are_upgrades_not_recommendations() {
        let row = &parse("go.mod", SAMPLE)[0];
        let result = compare(
            row,
            &response("v0.23.0\nv0.22.10\nv0.22.9\nv0.22.12-rc.1\nv0.22.10"),
        );
        assert_eq!(
            result["candidates"],
            json!([
                {"kind":"latest","version":"v0.23.0","url":"https://proxy.golang.org/golang.org/x/text/@v/list"},
                {"kind":"sameMinor","version":"v0.22.10","url":"https://proxy.golang.org/golang.org/x/text/@v/list"}
            ])
        );
        assert_eq!(result["suggested"], "");
        let patch = compare(row, &response("v0.22.1\nv0.22.2"));
        assert_eq!(patch["candidates"].as_array().unwrap().len(), 1);
        for version in ["v0.22.0", "v0.21.9", "v0.23.0-rc.1", ""] {
            let result = compare(row, &response(version));
            assert!(result.get("candidates").is_none());
            assert!(metadata::source("golang.org/x/text", &result).is_none());
        }
    }

    #[test]
    fn exact_release_or_unchanged_versions() {
        // Simulated publisher payloads, not live release assertions.
        let name = "github.com/google/uuid";
        let row = json!({"name":name,"version":"v1.5.0"});
        let base = compare(&row, &response("v1.6.0"));
        let source = metadata::source(name, &base).unwrap();
        assert_eq!(
            source.url(),
            "https://api.github.com/repos/google/uuid/releases/tags/v1.6.0"
        );
        assert_eq!(
            metadata::source("github.com/stretchr/testify", &base)
                .unwrap()
                .url(),
            "https://api.github.com/repos/stretchr/testify/releases/tags/v1.6.0"
        );
        assert!(metadata::source("github.com/google/uuid/sub", &base).is_none());
        let url = "https://github.com/google/uuid/releases/tag/v1.6.0";
        let payload = json!({"tag_name":"v1.6.0","html_url":url,"draft":false,"prerelease":false,
            "name":"UUID release","body":"## What's Changed\n* Fix: Preserve `UUID` formatting by @author in https://github.com/google/uuid/pull/1\n- Review security notes\n```\nFeature: not prose\n```"});
        let mut result = base.clone();
        source.attach(&mut result, &response(&payload.to_string()));
        assert_eq!(
            result["release"],
            json!({"version":"v1.6.0","url":url,"recommendation":"","title":"UUID release","summary":"Fix: Preserve UUID formatting Review security notes"})
        );
        assert_eq!(
            result["changes"],
            json!([{"version":"v1.6.0","kind":"fix","summary":"Fix: Preserve UUID formatting","url":url}])
        );
        assert_eq!(result["suggested"], "");
        for (key, value) in [
            ("tag_name", json!("v1.6.1")),
            ("draft", json!(true)),
            ("prerelease", json!(true)),
            ("draft", Value::Null),
            (
                "html_url",
                json!("https://github.com/other/uuid/releases/tag/v1.6.0"),
            ),
            ("body", Value::Null),
            (
                "body",
                json!("## What's Changed\n<script>bad text</script>"),
            ),
        ] {
            let mut invalid = payload.clone();
            invalid[key] = value;
            let mut result = base.clone();
            source.attach(&mut result, &response(&invalid.to_string()));
            assert_eq!(result, base);
        }
        for reply in [
            response("not json"),
            json!({"status":404}),
            json!({"status":429}),
        ] {
            let mut result = base.clone();
            source.attach(&mut result, &reply);
            assert_eq!(result, base);
        }
    }

    #[test]
    fn target_mod_requires_matching_module_and_one_go_directive() {
        let row = &parse("go.mod", SAMPLE)[0];
        let base = compare(row, &response("v0.30.0"));
        let source = metadata::source("golang.org/x/text", &base).unwrap();
        assert_eq!(
            source.url(),
            "https://proxy.golang.org/golang.org/x/text/@v/v0.30.0.mod"
        );
        let mut result = base.clone();
        source.attach(
            &mut result,
            &response("module golang.org/x/text\n\ngo 1.24.0\ntoolchain go1.25.0"),
        );
        assert_eq!(
            result["compatibility"],
            json!({"version":"v0.30.0","minimumRuntime":"Go 1.24.0","url":source.url()})
        );
        assert!(result.get("release").is_none());
        for body in [
            "module golang.org/x/net\ngo 1.24",
            "module golang.org/x/text\n// go 1.24",
            "module golang.org/x/text\ngo 1.24rc1",
            "module golang.org/x/text\ngo 1.24\ngo 1.23",
        ] {
            let mut result = base.clone();
            source.attach(&mut result, &response(body));
            assert_eq!(result, base);
        }
        let mut wrong = response("module golang.org/x/text\ngo 1.24");
        wrong["url"] = json!("https://proxy.golang.org/golang.org/x/text/@v/v0.29.0.mod");
        let mut result = base.clone();
        source.attach(&mut result, &wrong);
        assert_eq!(result, base);
    }

    #[test]
    fn one_budget_includes_workspace_and_list_time() {
        assert_eq!(timeout(Duration::ZERO, 3500), Some(3500));
        assert_eq!(timeout(Duration::from_millis(3900), 2500), Some(1900));
        assert_eq!(timeout(Duration::from_millis(5600), 2500), None);
        assert_eq!(timeout(Duration::from_secs(6), 3500), None);
    }

    #[test]
    fn stable_versions_only_and_no_invented_release() {
        let response = json!({"status":200,"encoding":"utf8","body":"v0.32.0\nv0.9.0\nv1.0.0-rc.1\nv2.0.0+incompatible\n"});
        let mut row = parse("go.mod", SAMPLE).remove(0);
        let result = compare(&row, &response);
        assert_eq!(result["latest"], "v0.32.0");
        assert_eq!(result["status"], "minor");
        assert_eq!(result["strategy"], "review");
        assert_eq!(result["suggested"], "");
        assert!(result.get("release").is_none());
        row["kind"] = json!("indirect");
        assert_eq!(compare(&row, &response)["strategy"], "parent");
        row["version"] = json!("v0.32.0");
        assert_eq!(compare(&row, &response)["status"], "current");
        assert_eq!(compare(&row, &json!({"status":404})), outcome("notFound"));
        assert_eq!(compare(&row, &json!({"status":302})), outcome("failed"));
    }
}

//! Optional evidence for the exact upgrade target, never a version selector.
use super::{stable, PUBLIC};
use semver::Version;
use serde_json::{json, Value};

pub(super) struct Source {
    module: &'static str,
    repo: Option<&'static str>,
    version: String,
}

pub(super) fn source(name: &str, result: &Value) -> Option<Source> {
    let module = *PUBLIC.iter().find(|&&n| n == name)?;
    let repo = match module {
        "github.com/stretchr/testify" => Some("stretchr/testify"),
        "github.com/google/uuid" => Some("google/uuid"),
        n if n.starts_with("golang.org/x/") => None,
        _ => return None,
    };
    let version = result["candidates"][0]["version"].as_str()?;
    stable(version)?;
    (result["latest"] == version).then(|| Source {
        module,
        repo,
        version: version.into(),
    })
}

impl Source {
    pub(super) fn url(&self) -> String {
        let tag = &self.version;
        match self.repo {
            Some(repo) => format!("https://api.github.com/repos/{repo}/releases/tags/{tag}"),
            None => format!("https://proxy.golang.org/{}/@v/{tag}.mod", self.module),
        }
    }

    pub(super) fn attach(&self, result: &mut Value, response: &Value) {
        if response["status"] != 200
            || response["encoding"] != "utf8"
            || response["isTruncated"] == true
            || response["truncated"] == true
            || ["url", "finalUrl", "finalURL"]
                .iter()
                .any(|k| response.get(k).is_some_and(|url| url != &self.url()))
        {
            return;
        }
        let Some(body) = response["body"].as_str() else {
            return;
        };
        let version = &self.version;
        if let Some(repo) = self.repo {
            let url = format!("https://github.com/{repo}/releases/tag/{version}");
            if let Some((title, summary, changes)) = release(body, version, &url) {
                result["release"] = json!({"version":version,"title":title,"summary":summary,"recommendation":"","url":url});
                if !changes.is_empty() {
                    result["changes"] = Value::Array(changes);
                }
            }
        } else if let Some(go) = minimum_go(body, self.module) {
            result["compatibility"] =
                json!({"version":version,"minimumRuntime":format!("Go {go}"),"url":self.url()});
        }
    }
}

fn minimum_go<'a>(body: &'a str, expected: &str) -> Option<&'a str> {
    let mut module = None;
    let mut go = None;
    let mut block = false;
    for line in body.lines() {
        let code = line.split("//").next()?.trim();
        if code.is_empty() {
            continue;
        }
        if block {
            block = code != ")";
            continue;
        }
        let mut fields = code.split_whitespace();
        match fields.next()? {
            "module" if module.is_none() => module = Some(fields.next()?),
            "go" if go.is_none() => go = Some(fields.next()?),
            "module" | "go" => return None,
            _ => {
                block = code.ends_with('(');
                continue;
            }
        }
        if fields.next().is_some() {
            return None;
        }
    }
    let go = go?;
    if block
        || module? != expected
        || !go.starts_with("1.")
        || !go.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return None;
    }
    match go.matches('.').count() {
        1 => Version::parse(&format!("{go}.0")),
        2 => Version::parse(go),
        _ => return None,
    }
    .ok()?;
    Some(go)
}

// Keep whole prose lines, not Markdown headings, code, HTML or link targets.
fn prose(line: &str) -> Option<String> {
    let line = line.trim();
    let line = ["* ", "- ", "+ "]
        .iter()
        .find_map(|p| line.strip_prefix(p))
        .unwrap_or(line);
    let line = line
        .split_once(" by @")
        .filter(|(_, attribution)| attribution.contains(" in https://github.com/"))
        .map_or(line, |(text, _)| text.trim());
    if line.starts_with(['#', '>', '|'])
        || line.contains("~~")
        || line.contains(['<', '>', '[', ']', '\u{fffd}'])
        || line.contains("://")
        || line.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return None;
    }
    let text = line.replace("**", "").replace('`', "");
    (text.split_whitespace().count() >= 2 && text.chars().any(char::is_alphabetic)).then_some(text)
}

fn release(body: &str, version: &str, url: &str) -> Option<(String, String, Vec<Value>)> {
    let data: Value = serde_json::from_str(body).ok()?;
    if data["tag_name"] != version
        || data["html_url"] != url
        || data["draft"] != false
        || data["prerelease"] != false
    {
        return None;
    }
    let mut lines = Vec::new();
    let mut changes = Vec::new();
    for line in data["body"].as_str()?.lines() {
        if line.trim_start().starts_with("```")
            || line.trim_start().starts_with("~~~")
            || line.contains("<!--")
        {
            break;
        }
        if line.starts_with("    ") || line.starts_with('\t') {
            continue;
        }
        let Some(text) = prose(line) else { continue };
        if text.len() > 480 || lines.iter().any(|s: &String| s.eq_ignore_ascii_case(&text)) {
            continue;
        }
        // Only explicit publisher labels, never keywords found in prose.
        if let Some((label, detail)) = text.split_once(": ") {
            let kind = match label {
                "Breaking change" | "BREAKING CHANGE" => Some("breaking"),
                "Fix" | "Bug fix" => Some("fix"),
                "Feature" => Some("feature"),
                "Security fix" => Some("security"),
                _ => None,
            };
            if let Some(kind) = kind.filter(|_| !detail.trim().is_empty()) {
                changes.push(json!({"version":version,"kind":kind,"summary":text,"url":url}));
            }
        }
        lines.push(text);
        if lines.len() == 3 {
            break;
        }
    }
    if lines.is_empty() {
        return None;
    }
    let title = data["name"]
        .as_str()
        .filter(|s| s.len() <= 160)
        .and_then(prose)
        .unwrap_or_else(|| version.to_owned());
    Some((title, lines.join(" "), changes))
}

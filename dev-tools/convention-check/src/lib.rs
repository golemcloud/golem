// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use anyhow::{Context, Result, bail, ensure};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

pub const MAX_PACKET_BYTES: usize = 48_000;
pub const MAX_CHECKS: usize = 64;
const MAX_SOURCE_BYTES: usize = 1_000_000;
const AST_GREP_VERSION: &str = "ast-grep 0.51.4";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub paths: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextRule {
    pub role: String,
    pub paths: Vec<String>,
    pub selector: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub id: String,
    pub language: String,
    pub scope: Scope,
    pub selector: Value,
    pub policy: String,
    pub exceptions: Vec<String>,
    pub context: Vec<ContextRule>,
}

fn globs(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        ensure!(
            !pattern.is_empty() && !pattern.starts_with('/'),
            "Use nonempty repository-relative globs"
        );
        ensure!(
            !pattern.split('/').any(|p| p == ".."),
            "Parent paths are not allowed"
        );
        builder.add(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .backslash_escape(false)
                .build()?,
        );
    }
    Ok(builder.build()?)
}

pub fn applies(rule: &Rule, path: &str) -> Result<bool> {
    let extensions: &[&str] = match rule.language.as_str() {
        "Rust" => &["rs"],
        "TypeScript" => &["ts", "mts", "cts"],
        "Tsx" => &["tsx"],
        "JavaScript" => &["js", "mjs", "cjs"],
        "Jsx" => &["jsx"],
        "Python" => &["py", "pyi"],
        "Go" => &["go"],
        "Scala" => &["scala", "sc"],
        "Java" => &["java"],
        "C" => &["c", "h"],
        "Cpp" => &["cpp", "cc", "hpp"],
        "CSharp" => &["cs"],
        _ => bail!("Unsupported language {}", rule.language),
    };
    Ok(Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| extensions.contains(&e))
        && globs(&rule.scope.paths)?.is_match(path)
        && !globs(&rule.scope.exclude)?.is_match(path))
}

pub fn parse_rule(text: &str) -> Result<Rule> {
    let rule: Rule = serde_yaml::from_str(text)?;
    ensure!(
        !rule.id.is_empty()
            && rule
                .id
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
        "Invalid rule ID"
    );
    ensure!(
        !rule.scope.paths.is_empty() && !rule.policy.trim().is_empty(),
        "A rule needs paths and a policy"
    );
    ensure!(
        rule.selector.is_object(),
        "selector must be an ast-grep rule object"
    );
    globs(&rule.scope.paths)?;
    globs(&rule.scope.exclude)?;
    applies(&rule, "validation.rs")?;
    let mut roles = BTreeSet::new();
    for context in &rule.context {
        ensure!(
            !context.role.is_empty() && roles.insert(&context.role),
            "Duplicate or empty context role"
        );
        ensure!(
            !context.paths.is_empty() && context.selector.is_object(),
            "A context role needs paths and a selector"
        );
        globs(
            &context
                .paths
                .iter()
                .filter(|p| p.as_str() != "$FILE")
                .cloned()
                .collect::<Vec<_>>(),
        )?;
    }
    Ok(rule)
}

pub fn sha256(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes.as_ref()))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Evidence {
    pub id: String,
    pub role: String,
    pub path: String,
    pub source_sha256: String,
    pub start_line: usize,
    pub end_line: usize,
    pub text: String,
}

pub fn packet(
    rule: &Rule,
    candidate: Evidence,
    context: Vec<Evidence>,
    mut missing: Vec<String>,
) -> Result<Value> {
    for role in &rule.context {
        if !context.iter().any(|e| e.role == role.role) {
            missing.push(format!("Missing context role: {}", role.role));
        }
    }
    let state = json!({"rule":rule, "candidate":candidate, "context":context});
    let bytes = serde_json::to_vec(&state)?;
    if bytes.len() > MAX_PACKET_BYTES {
        missing.push(format!(
            "Packet exceeds {MAX_PACKET_BYTES} UTF-8 bytes; no truncation or inference"
        ));
    }
    missing.sort();
    missing.dedup();
    Ok(json!({"id":sha256(&bytes), "state":state, "incomplete":missing}))
}

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git").current_dir(root).args(args).output()?;
    ensure!(
        output.status.success(),
        "git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn paths(bytes: &[u8]) -> Result<Vec<String>> {
    bytes
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| {
            let p = std::str::from_utf8(p)?.to_owned();
            ensure!(
                Path::new(&p)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_))),
                "Unsafe repository path {p}"
            );
            Ok(p)
        })
        .collect()
}

fn revision(root: &Path, value: &str) -> Result<String> {
    Ok(String::from_utf8(git(
        root,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{value}^{{commit}}"),
        ],
    )?)?
    .trim()
    .to_owned())
}

struct Source<'a> {
    root: &'a Path,
    head: Option<&'a str>,
    cache: BTreeMap<String, String>,
}

impl Source<'_> {
    fn read(&mut self, path: &str) -> Result<String> {
        if let Some(text) = self.cache.get(path) {
            return Ok(text.clone());
        }
        let bytes = if let Some(head) = self.head {
            git(self.root, &["show", &format!("{head}:{path}")])?
        } else {
            let target = self.root.join(path);
            let mut ancestor = target.as_path();
            while ancestor != self.root {
                ensure!(
                    !fs::symlink_metadata(ancestor)?.file_type().is_symlink(),
                    "Symlink evidence is unsupported: {path}"
                );
                ancestor = ancestor.parent().context("Path escapes repository")?;
            }
            ensure!(
                fs::metadata(&target)?.len() <= MAX_SOURCE_BYTES as u64,
                "Source exceeds byte limit: {path}"
            );
            fs::read(target)?
        };
        ensure!(
            bytes.len() <= MAX_SOURCE_BYTES,
            "Source exceeds byte limit: {path}"
        );
        let text = String::from_utf8(bytes).context("Source is not UTF-8")?;
        self.cache.insert(path.to_owned(), text.clone());
        Ok(text)
    }
}

struct Scanner {
    binary: String,
    cache: BTreeMap<String, Vec<Value>>,
}

impl Scanner {
    fn scan(&mut self, language: &str, selector: &Value, text: &str) -> Result<Vec<Value>> {
        let config = json!({"id":"candidate", "language":language,"message":"convention source","severity":"hint","rule":selector});
        let config = serde_json::to_string(&config)?;
        let key = sha256(format!("{config}\0{text}"));
        if let Some(nodes) = self.cache.get(&key) {
            return Ok(nodes.clone());
        }
        let mut child = Command::new(&self.binary)
            .args([
                "scan",
                "--inline-rules",
                &config,
                "--stdin",
                "--json=compact",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("Install ast-grep 0.51.4 or pass --ast-grep PATH")?;
        child
            .stdin
            .take()
            .context("No scanner stdin")?
            .write_all(text.as_bytes())?;
        let output = child.wait_with_output()?;
        ensure!(
            output.status.success()
                || output.status.code() == Some(1) && output.stdout.starts_with(b"["),
            "ast-grep failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut nodes: Vec<Value> = serde_json::from_slice(&output.stdout)?;
        nodes.sort_by_key(|n| n["range"]["byteOffset"]["start"].as_u64());
        self.cache.insert(key, nodes.clone());
        Ok(nodes)
    }

    fn evidence(
        &mut self,
        source: &mut Source<'_>,
        language: &str,
        selector: &Value,
        path: &str,
        role: &str,
    ) -> Result<Vec<Evidence>> {
        let text = source.read(path)?;
        ensure!(
            self.scan(language, &json!({"kind":"ERROR"}), &text)?
                .is_empty(),
            "Parse errors in {path}"
        );
        self.scan(language, selector, &text)?
            .iter()
            .map(|node| {
                let start = node["range"]["byteOffset"]["start"]
                    .as_u64()
                    .context("Missing start")? as usize;
                let end = node["range"]["byteOffset"]["end"]
                    .as_u64()
                    .context("Missing end")? as usize;
                let excerpt = text.get(start..end).context("Invalid scanner range")?;
                ensure!(
                    node["text"].as_str() == Some(excerpt),
                    "Scanner/source mismatch"
                );
                Ok(Evidence {
                    id: sha256(format!("{path}\0{start}\0{end}\0{text}")),
                    role: role.to_owned(),
                    path: path.to_owned(),
                    source_sha256: sha256(&text),
                    start_line: text[..start].bytes().filter(|b| *b == b'\n').count() + 1,
                    end_line: text[..end].bytes().filter(|b| *b == b'\n').count() + 1,
                    text: excerpt.to_owned(),
                })
            })
            .collect()
    }
}

fn context_for(
    rule: &Rule,
    path: &str,
    all: &BTreeSet<String>,
    source: &mut Source<'_>,
    scanner: &mut Scanner,
) -> Result<(Vec<Evidence>, Vec<String>)> {
    let mut context = Vec::new();
    let mut missing = Vec::new();
    for definition in &rule.context {
        let patterns = globs(
            &definition
                .paths
                .iter()
                .filter(|p| p.as_str() != "$FILE")
                .cloned()
                .collect::<Vec<_>>(),
        )?;
        let selected: Vec<_> = all
            .iter()
            .filter(|p| {
                patterns.is_match(p)
                    || p.as_str() == path && definition.paths.iter().any(|p| p == "$FILE")
            })
            .collect();
        if selected.len() > 32 {
            missing.push(format!("Context role {} exceeds 32 files", definition.role));
            continue;
        }
        for path in selected {
            match scanner.evidence(
                source,
                &rule.language,
                &definition.selector,
                path,
                &definition.role,
            ) {
                Ok(nodes) => context.extend(nodes),
                Err(error) => missing.push(format!("Context {}: {error:#}", definition.role)),
            }
        }
    }
    Ok((context, missing))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Fixture {
    name: String,
    rule: String,
    path: String,
    sources: BTreeMap<String, String>,
    candidates: usize,
    incomplete: bool,
    policy_label: String,
}

fn fixtures(
    root: &Path,
    directory: &Path,
    rules: &[Rule],
    scanner: &mut Scanner,
) -> Result<String> {
    let mut files = fs::read_dir(directory)?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    files.sort();
    let mut results = Vec::new();
    for file in files
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "yaml"))
    {
        let fixtures: Vec<Fixture> = serde_yaml::from_str(&fs::read_to_string(file)?)?;
        for fixture in fixtures {
            let rule = rules
                .iter()
                .find(|r| r.id == fixture.rule)
                .context("Unknown fixture rule")?;
            ensure!(
                applies(rule, &fixture.path)?,
                "Fixture path must match its rule: {}",
                fixture.name
            );
            ensure!(
                fixture.sources.contains_key(&fixture.path),
                "Fixture candidate source missing"
            );
            ensure!(
                ["compliant", "violation", "insufficient_context"]
                    .contains(&fixture.policy_label.as_str()),
                "Invalid provisional policy label"
            );
            ensure!(
                fixture
                    .sources
                    .values()
                    .all(|text| text.len() <= MAX_SOURCE_BYTES),
                "Fixture source too large"
            );
            let all = fixture.sources.keys().cloned().collect();
            let mut source = Source {
                root,
                head: None,
                cache: fixture.sources,
            };
            let candidates = scanner.evidence(
                &mut source,
                &rule.language,
                &rule.selector,
                &fixture.path,
                "candidate",
            )?;
            let (context, missing) = context_for(rule, &fixture.path, &all, &mut source, scanner)?;
            let checks = candidates
                .into_iter()
                .map(|c| packet(rule, c, context.clone(), missing.clone()))
                .collect::<Result<Vec<_>>>()?;
            ensure!(
                checks.len() == fixture.candidates,
                "Fixture {}: expected {} candidates, got {}",
                fixture.name,
                fixture.candidates,
                checks.len()
            );
            ensure!(
                checks
                    .iter()
                    .any(|c| !c["incomplete"].as_array().unwrap().is_empty())
                    == fixture.incomplete,
                "Fixture {}: unexpected evidence completeness",
                fixture.name
            );
            results.push(json!({"name":fixture.name,"rule":fixture.rule,"candidates":checks.len(),"incomplete":fixture.incomplete,"provisionalPolicyLabel":fixture.policy_label,"semanticAssessment":"Not run; label is for human/model evaluation only"}));
        }
    }
    ensure!(!results.is_empty(), "No fixtures found");
    Ok(serde_json::to_string_pretty(&results)?)
}

pub fn run(args: Vec<String>) -> Result<String> {
    let Some(command) = args.first() else {
        return Ok(help());
    };
    if command == "--help" || command == "help" {
        return Ok(help());
    }
    ensure!(
        ["validate", "prepare", "fixtures"].contains(&command.as_str()),
        "Unknown command; use --help"
    );
    let mut options = BTreeMap::new();
    ensure!(
        (args.len() - 1).is_multiple_of(2),
        "Options need values; use --help"
    );
    for pair in args[1..].chunks(2) {
        ensure!(
            ["--base", "--head", "--ast-grep", "--rules", "--fixtures"].contains(&pair[0].as_str()),
            "Unknown option {}",
            pair[0]
        );
        ensure!(
            options.insert(pair[0].as_str(), pair[1].as_str()).is_none(),
            "Duplicate option {}",
            pair[0]
        );
    }
    let root = PathBuf::from(
        String::from_utf8(git(Path::new("."), &["rev-parse", "--show-toplevel"])?)?.trim(),
    );
    let rules_path = root.join(
        options
            .get("--rules")
            .copied()
            .unwrap_or("conventions/rules"),
    );
    let mut files = fs::read_dir(&rules_path)?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    files.sort();
    let mut rules = Vec::new();
    let mut ids = BTreeSet::new();
    let mut scanner = Scanner {
        binary: options
            .get("--ast-grep")
            .copied()
            .unwrap_or("ast-grep")
            .to_owned(),
        cache: BTreeMap::new(),
    };
    let version = Command::new(&scanner.binary)
        .arg("--version")
        .output()
        .context("Install ast-grep 0.51.4 or pass --ast-grep PATH")?;
    ensure!(
        version.status.success()
            && String::from_utf8_lossy(&version.stdout).trim() == AST_GREP_VERSION,
        "Requires {AST_GREP_VERSION}"
    );
    for file in files
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "yaml"))
    {
        let rule = parse_rule(&fs::read_to_string(&file)?)
            .with_context(|| format!("Invalid rule {}", file.display()))?;
        ensure!(ids.insert(rule.id.clone()), "Duplicate rule ID {}", rule.id);
        scanner.scan(&rule.language, &rule.selector, "")?;
        for context in &rule.context {
            scanner.scan(&rule.language, &context.selector, "")?;
        }
        rules.push(rule);
    }
    ensure!(!rules.is_empty(), "No YAML rules found");
    if command == "validate" {
        return Ok(serde_json::to_string_pretty(
            &json!({"rules":rules.iter().map(|r| &r.id).collect::<Vec<_>>(),"astGrep":AST_GREP_VERSION}),
        )?);
    }
    if command == "fixtures" {
        return fixtures(
            &root,
            &root.join(
                options
                    .get("--fixtures")
                    .copied()
                    .unwrap_or("conventions/fixtures"),
            ),
            &rules,
            &mut scanner,
        );
    }
    let base = revision(&root, options.get("--base").copied().unwrap_or("HEAD"))?;
    let head = options
        .get("--head")
        .map(|h| revision(&root, h))
        .transpose()?;
    let mut diff_args = vec![
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--name-only",
        "-z",
        &base,
    ];
    if let Some(head) = &head {
        diff_args.push(head);
    }
    diff_args.push("--");
    let mut changed: BTreeSet<String> = paths(&git(&root, &diff_args)?)?.into_iter().collect();
    let mut all: BTreeSet<String> = paths(&git(
        &root,
        &[
            "ls-tree",
            "-rz",
            "--name-only",
            "--full-tree",
            head.as_deref().unwrap_or("HEAD"),
        ],
    )?)?
    .into_iter()
    .collect();
    if head.is_none() {
        let untracked = paths(&git(
            &root,
            &["ls-files", "--others", "--exclude-standard", "-z"],
        )?)?;
        changed.extend(untracked.clone());
        all.extend(untracked);
        all.extend(paths(&git(&root, &["ls-files", "--cached", "-z"])?)?);
    }
    let mut source = Source {
        root: &root,
        head: head.as_deref(),
        cache: BTreeMap::new(),
    };
    let mut checks = Vec::new();
    let mut ledger = Vec::new();
    for path in changed {
        let matched: Vec<_> = rules
            .iter()
            .filter_map(|r| match applies(r, &path) {
                Ok(true) => Some(Ok(r)),
                Ok(false) => None,
                Err(e) => Some(Err(e)),
            })
            .collect::<Result<_>>()?;
        let mut entry = json!({"path":path,"rules":matched.iter().map(|r| &r.id).collect::<Vec<_>>(),"checks":[],"unavailable":[],"coverage":"No applicable rule; not reviewed"});
        for rule in matched {
            let candidates = match scanner.evidence(
                &mut source,
                &rule.language,
                &rule.selector,
                &path,
                "candidate",
            ) {
                Ok(nodes) => nodes,
                Err(error) => {
                    entry["unavailable"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!(format!("{}: {error:#}", rule.id)));
                    continue;
                }
            };
            if candidates.is_empty() {
                continue;
            }
            let (context, missing) = context_for(rule, &path, &all, &mut source, &mut scanner)?;
            for candidate in candidates {
                if checks.len() == MAX_CHECKS {
                    entry["unavailable"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!(format!(
                            "{}: check limit {MAX_CHECKS} reached",
                            rule.id
                        )));
                    break;
                }
                let check = packet(rule, candidate, context.clone(), missing.clone())?;
                entry["checks"]
                    .as_array_mut()
                    .unwrap()
                    .push(check["id"].clone());
                checks.push(check);
            }
        }
        if !entry["rules"].as_array().unwrap().is_empty() {
            entry["coverage"] =
                json!("Scoped candidates only; unmatched code and deleted source are not reviewed");
        }
        ledger.push(entry);
    }
    if head.is_none() {
        for (path, text) in &source.cache {
            ensure!(
                fs::read(root.join(path))? == text.as_bytes(),
                "Source changed during preparation: {path}; rerun"
            );
        }
    }
    let sources: BTreeMap<_, _> = source.cache.iter().map(|(p, t)| (p, sha256(t))).collect();
    Ok(serde_json::to_string_pretty(
        &json!({"base":base,"head":head,"sourceMode":if head.is_some(){"revision"}else{"worktree"},"rulesSHA256":sha256(serde_json::to_vec(&rules)?),"astGrep":AST_GREP_VERSION,"sources":sources,"checks":checks,"ledger":ledger,"limits":{"packetBytes":MAX_PACKET_BYTES,"checks":MAX_CHECKS}}),
    )?)
}

fn help() -> String {
    "convention-check validate|fixtures|prepare [--base REV] [--head REV] [--rules DIR] [--fixtures DIR] [--ast-grep PATH]\nDefault: compare HEAD to tracked, staged, unstaged and untracked working-tree files.\n--head selects immutable committed source. Output is JSON; no inference is performed.\nSelectors inspect every matching declaration in changed files, not only changed lines.\nfixtures checks selection/completeness only, not provisional semantic labels.\n".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule() -> Rule {
        parse_rule("id: scoped\nlanguage: Rust\nscope:\n  paths: ['cli/**/*.rs']\n  exclude: ['**/generated/**']\nselector: {kind: struct_item}\npolicy: Keep state private\nexceptions: []\ncontext:\n  - role: owner\n    paths: ['$FILE']\n    selector: {kind: impl_item}\n").unwrap()
    }

    fn evidence(role: &str, text: &str) -> Evidence {
        Evidence {
            id: sha256(text),
            role: role.into(),
            path: "cli/example.rs".into(),
            source_sha256: sha256(text),
            start_line: 1,
            end_line: 1,
            text: text.into(),
        }
    }

    #[test]
    fn scopes_combine_language_paths_and_exclusions() {
        let r = rule();
        assert!(applies(&r, "cli/context.rs").unwrap());
        assert!(applies(&r, "cli/with space/é.rs").unwrap());
        for p in [
            "sdks/rust/context.rs",
            "cli/context.ts",
            "cli/generated/context.rs",
            "cli/deep/generated/context.rs",
        ] {
            assert!(!applies(&r, p).unwrap(), "{p}");
        }
        let mut ts = r.clone();
        ts.language = "TypeScript".into();
        ts.scope.paths = vec!["sdks/ts/**/*.ts".into()];
        assert!(applies(&ts, "sdks/ts/src/agent.ts").unwrap());
        assert!(!applies(&ts, "sdks/effect/src/agent.ts").unwrap());
        ts.language = "Python".into();
        ts.scope.paths = vec!["sdks/python/**/*.py".into()];
        assert!(applies(&ts, "sdks/python/pkg/agent.py").unwrap());
    }

    #[test]
    fn incomplete_evidence_is_retained_and_cannot_be_eligible() {
        let r = rule();
        let missing = packet(
            &r,
            evidence("candidate", "pub struct Context;"),
            vec![],
            vec![],
        )
        .unwrap();
        assert_eq!(
            missing["incomplete"],
            json!(["Missing context role: owner"])
        );
        let complete = packet(
            &r,
            evidence("candidate", "pub struct Context;"),
            vec![evidence("owner", "impl Context {}")],
            vec![],
        )
        .unwrap();
        assert_eq!(complete["incomplete"], json!([]));
        let text = "é".repeat(MAX_PACKET_BYTES / 2);
        let large = packet(
            &r,
            evidence("candidate", &text),
            vec![evidence("owner", "impl Context {}")],
            vec![],
        )
        .unwrap();
        assert!(!large["incomplete"].as_array().unwrap().is_empty());
        assert_eq!(large["state"]["candidate"]["text"], text);
        assert_ne!(complete["id"], missing["id"]);
    }

    #[test]
    fn invalid_configuration_fails_closed() {
        let yaml = serde_yaml::to_string(&rule()).unwrap();
        assert!(parse_rule(&(yaml.clone() + "command: 'echo arbitrary'\n")).is_err());
        assert!(parse_rule(&yaml.replace("cli/**/*.rs", "../outside/*.rs")).is_err());
        assert!(parse_rule(&yaml.replace("Rust", "UnknownLanguage")).is_err());
        assert!(parse_rule(&yaml.replace("id: scoped", "id: Scoped")).is_err());
        assert!(
            parse_rule(
                &yaml
                    .replace("Rust", "TypeScript")
                    .replace("cli/**/*.rs", "[invalid")
            )
            .is_err()
        );
    }
}

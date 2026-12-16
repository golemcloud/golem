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

mod config;
use config::{Config, Execution, Preparation, calibration_hash, merge};

const AST_GREP_VERSION: &str = "ast-grep 0.51.4";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub paths: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ContextRule {
    pub role: String,
    #[serde(default)]
    pub paths: Vec<String>,
    pub selector: Option<Value>,
    #[serde(default = "nodes")]
    pub selection: String,
    #[serde(default = "candidate_source")]
    pub source: String,
    pub lines: Option<[usize; 2]>,
    pub max_distance: Option<usize>,
}

fn nodes() -> String {
    "nodes".into()
}
fn candidate_source() -> String {
    "candidate".into()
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
    #[serde(default)]
    pub execution: BTreeMap<String, Value>,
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
            !context.paths.is_empty()
                && (context.selection == "text"
                    || context.selector.as_ref().is_some_and(Value::is_object)),
            "A context role needs paths and a selector (except text)"
        );
        ensure!(
            ["nodes", "enclosing", "nearby", "text"].contains(&context.selection.as_str()),
            "Unknown context selection"
        );
        ensure!(
            ["candidate", "base"].contains(&context.source.as_str()),
            "Unknown context source"
        );
        ensure!(
            context.selection != "text" || context.selector.is_none(),
            "Text context cannot have a selector"
        );
        ensure!(
            context.lines.is_none() || context.selection == "text",
            "lines only applies to text context"
        );
        ensure!(
            context.lines.is_none_or(|[a, b]| a > 0 && b >= a),
            "Invalid text line range"
        );
        ensure!(
            context.max_distance.is_none() || context.selection == "nearby",
            "maxDistance only applies to nearby context"
        );
        ensure!(
            context.selection != "nearby" || context.max_distance.is_some_and(|v| v > 0),
            "Nearby context needs a positive maxDistance"
        );
        ensure!(
            !["nearby", "enclosing"].contains(&context.selection.as_str())
                || (context.source == "candidate" && context.paths == ["$FILE"]),
            "Enclosing/nearby context requires candidate $FILE"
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
    pub snapshot: String,
    pub selection_reason: String,
    pub start_byte: usize,
    pub end_byte: usize,
}

pub fn packet(
    rule: &Rule,
    candidate: Evidence,
    context: Vec<Evidence>,
    mut missing: Vec<String>,
    execution: &Execution,
    limits: &Preparation,
) -> Result<Value> {
    for role in &rule.context {
        if !context.iter().any(|e| e.role == role.role) {
            missing.push(format!("Missing context role: {}", role.role));
        }
    }
    let state = json!({"rule":rule, "candidate":candidate, "context":context});
    let bytes = serde_json::to_vec(&state)?;
    if bytes.len() > limits.max_packet_bytes {
        missing.push(format!(
            "Packet exceeds {} UTF-8 bytes; no truncation or inference",
            limits.max_packet_bytes
        ));
    }
    missing.sort();
    missing.dedup();
    Ok(
        json!({"id":sha256(&bytes), "state":state, "incomplete":missing, "execution":execution, "calibrationHash":calibration_hash(rule, execution)?}),
    )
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
    max_bytes: usize,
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
                fs::metadata(&target)?.len() <= self.max_bytes as u64,
                "Source exceeds byte limit: {path}"
            );
            fs::read(target)?
        };
        ensure!(
            bytes.len() <= self.max_bytes,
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
        let config = json!({"id":"candidate", "language":language,"message":"lint source","severity":"hint","rule":selector});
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
                    id: sha256(format!(
                        "{}\0{role}\0{path}\0{start}\0{end}\0{text}",
                        source.head.unwrap_or("worktree")
                    )),
                    role: role.to_owned(),
                    path: path.to_owned(),
                    source_sha256: sha256(&text),
                    start_line: text[..start].bytes().filter(|b| *b == b'\n').count() + 1,
                    end_line: text[..end].bytes().filter(|b| *b == b'\n').count() + 1,
                    text: excerpt.to_owned(),
                    snapshot: source.head.unwrap_or("worktree").to_owned(),
                    selection_reason: format!("Syntax selector for {role}"),
                    start_byte: start,
                    end_byte: end,
                })
            })
            .collect()
    }
}

fn context_for(
    rule: &Rule,
    candidate: &Evidence,
    all: &BTreeSet<String>,
    source: &mut Source<'_>,
    scanner: &mut Scanner,
    limit: usize,
    source_kind: &str,
) -> Result<(Vec<Evidence>, Vec<String>)> {
    let mut context = Vec::new();
    let mut missing = Vec::new();
    for definition in rule.context.iter().filter(|d| d.source == source_kind) {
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
                    || p.as_str() == candidate.path && definition.paths.iter().any(|p| p == "$FILE")
            })
            .collect();
        if selected.len() > limit {
            missing.push(format!(
                "Context role {} exceeds {limit} files",
                definition.role
            ));
            continue;
        }
        for path in selected {
            let result = if definition.selection == "text" {
                text_evidence(source, path, definition)
            } else {
                scanner.evidence(
                    source,
                    &rule.language,
                    definition.selector.as_ref().unwrap(),
                    path,
                    &definition.role,
                )
            };
            match result {
                Ok(nodes) => context.extend(
                    nodes
                        .into_iter()
                        .filter(|node| match definition.selection.as_str() {
                            "enclosing" => {
                                node.start_byte <= candidate.start_byte
                                    && node.end_byte >= candidate.end_byte
                            }
                            "nearby" => {
                                (node.end_byte <= candidate.start_byte
                                    || node.start_byte >= candidate.end_byte)
                                    && node.start_line.abs_diff(candidate.start_line)
                                        <= definition.max_distance.unwrap()
                            }
                            _ => true,
                        })
                        .map(|mut node| {
                            node.selection_reason = format!(
                                "{}: {} context from {}",
                                definition.role, definition.selection, definition.source
                            );
                            node
                        }),
                ),
                Err(error) => missing.push(format!("Context {}: {error:#}", definition.role)),
            }
        }
    }
    Ok((context, missing))
}

fn text_evidence(
    source: &mut Source<'_>,
    path: &str,
    definition: &ContextRule,
) -> Result<Vec<Evidence>> {
    let text = source.read(path)?;
    let lines: Vec<_> = text.lines().collect();
    let [start, end] = definition.lines.unwrap_or([1, lines.len()]);
    ensure!(
        start > 0 && end >= start && end <= lines.len(),
        "Text context line range unavailable: {path}"
    );
    let start_byte = text
        .split_inclusive('\n')
        .take(start - 1)
        .map(str::len)
        .sum();
    let end_byte = text.split_inclusive('\n').take(end).map(str::len).sum();
    let excerpt = text[start_byte..end_byte].to_owned();
    Ok(vec![Evidence {
        id: sha256(format!(
            "{}\0{}\0{path}\0{start}\0{end}\0{text}",
            source.head.unwrap_or("worktree"),
            definition.role
        )),
        role: definition.role.clone(),
        path: path.into(),
        source_sha256: sha256(&text),
        start_line: start,
        end_line: end,
        text: excerpt,
        snapshot: source.head.unwrap_or("worktree").into(),
        selection_reason: "Text guidance".into(),
        start_byte,
        end_byte,
    }])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Fixture {
    name: String,
    rule: String,
    path: String,
    sources: BTreeMap<String, String>,
    #[serde(default)]
    base_sources: BTreeMap<String, String>,
    candidates: usize,
    incomplete: bool,
    policy_label: String,
}

fn fixtures(
    root: &Path,
    directory: &Path,
    rules: &[Rule],
    scanner: &mut Scanner,
    config: &Config,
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
                    .chain(fixture.base_sources.values())
                    .all(|text| text.len() <= config.preparation.max_source_bytes),
                "Fixture source too large"
            );
            let all = fixture.sources.keys().cloned().collect();
            let base_all = fixture.base_sources.keys().cloned().collect();
            let mut base_source = Source {
                root,
                head: Some("fixture-base"),
                cache: fixture.base_sources,
                max_bytes: config.preparation.max_source_bytes,
            };
            let mut source = Source {
                root,
                head: None,
                cache: fixture.sources,
                max_bytes: config.preparation.max_source_bytes,
            };
            let candidates = scanner.evidence(
                &mut source,
                &rule.language,
                &rule.selector,
                &fixture.path,
                "candidate",
            )?;
            let execution = resolve_rule(config, rule, &BTreeMap::new())?;
            let checks = candidates
                .into_iter()
                .map(|c| {
                    let (mut context, mut missing) = context_for(
                        rule,
                        &c,
                        &all,
                        &mut source,
                        scanner,
                        config.preparation.max_context_files,
                        "candidate",
                    )?;
                    let (base_context, base_missing) = context_for(
                        rule,
                        &c,
                        &base_all,
                        &mut base_source,
                        scanner,
                        config.preparation.max_context_files,
                        "base",
                    )?;
                    context.extend(base_context);
                    missing.extend(base_missing);
                    packet(rule, c, context, missing, &execution, &config.preparation)
                })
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
        ["validate", "prepare", "fixtures", "explain"].contains(&command.as_str()),
        "Unknown command; use --help"
    );
    let mut options = BTreeMap::new();
    ensure!(
        (args.len() - 1).is_multiple_of(2),
        "Options need values; use --help"
    );
    for pair in args[1..].chunks(2) {
        ensure!(
            [
                "--base",
                "--head",
                "--ast-grep",
                "--rules",
                "--fixtures",
                "--config",
                "--preset",
                "--execution",
                "--max-calls",
                "--mode",
                "--pr",
                "--file"
            ]
            .contains(&pair[0].as_str()),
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
    let mut config: Config = serde_yaml::from_str(&fs::read_to_string(
        root.join(
            options
                .get("--config")
                .copied()
                .unwrap_or("jev-lint/config.yaml"),
        ),
    )?)?;
    if let Some(max_calls) = options.get("--max-calls") {
        config.run.max_calls = max_calls.parse()?;
    }
    config.validate()?;
    for value in config.context_presets.values() {
        let mut value = value.clone();
        value
            .as_object_mut()
            .context("Context preset must be an object")?
            .insert("role".into(), json!("validation"));
        let mut rule = json!({"id":"validate", "language":"Rust", "scope":{"paths":["**/*.rs"]}, "selector":{"kind":"function_item"}, "policy":"validate", "exceptions":[], "context":[]});
        rule["context"] = json!([value]);
        parse_rule(&serde_json::to_string(&rule)?)?;
    }
    let directories = options
        .get("--rules")
        .map(|p| vec![p.to_string()])
        .unwrap_or_else(|| config.rule_dirs.clone());
    ensure!(!directories.is_empty(), "Configure ruleDirs");
    let mut files = Vec::new();
    for directory in directories {
        files.extend(
            fs::read_dir(root.join(directory))?
                .map(|e| e.map(|e| e.path()))
                .collect::<std::io::Result<Vec<_>>>()?,
        );
    }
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
        let mut raw: Value = serde_yaml::from_str(&fs::read_to_string(&file)?)?;
        if let Some(context) = raw["context"].as_array_mut() {
            for definition in context {
                if let Some(name) = definition.as_object_mut().and_then(|d| d.remove("preset")) {
                    let preset = config
                        .context_presets
                        .get(name.as_str().context("Context preset must be a name")?)
                        .context("Unknown context preset")?;
                    let mut expanded = preset.clone();
                    merge(&mut expanded, definition);
                    *definition = expanded;
                }
            }
        }
        let rule = parse_rule(&serde_json::to_string(&raw)?)
            .with_context(|| format!("Invalid rule {}", file.display()))?;
        ensure!(ids.insert(rule.id.clone()), "Duplicate rule ID {}", rule.id);
        scanner.scan(&rule.language, &rule.selector, "")?;
        for context in &rule.context {
            if let Some(selector) = &context.selector {
                scanner.scan(&rule.language, selector, "")?;
            }
        }
        resolve_rule(&config, &rule, &options)?;
        rules.push(rule);
    }
    ensure!(!rules.is_empty(), "No YAML rules found");
    if command == "explain" {
        let path = options
            .get("--file")
            .context("explain requires --file PATH")?;
        let rules = rules.iter().map(|rule| Ok(json!({"rule":rule, "applies":applies(rule, path)?, "execution":resolve_rule(&config, rule, &options)?, "calibrationHash":calibration_hash(rule, &resolve_rule(&config, rule, &options)?)?}))).collect::<Result<Vec<Value>>>()?;
        return Ok(serde_json::to_string_pretty(
            &json!({"path":path,"config":config,"rules":rules,"precedence":["tool defaults","project defaults","selected preset","rule overrides","run overrides"]}),
        )?);
    }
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
                    .unwrap_or("jev-lint/fixtures"),
            ),
            &rules,
            &mut scanner,
            &config,
        );
    }
    let mode = options
        .get("--mode")
        .copied()
        .unwrap_or(if options.contains_key("--head") {
            "range"
        } else {
            "worktree"
        });
    ensure!(
        ["worktree", "staged", "range", "pr"].contains(&mode),
        "Unknown source mode"
    );
    ensure!(
        mode == "pr" || !options.contains_key("--pr"),
        "--pr needs --mode pr"
    );
    ensure!(
        mode == "range" || !options.contains_key("--head"),
        "--head needs range mode"
    );
    let (base, head, pr) = if mode == "pr" {
        ensure!(
            !options.contains_key("--base"),
            "PR mode resolves its own base"
        );
        let number = options
            .get("--pr")
            .context("PR mode requires --pr NUMBER or URL")?;
        let number = number
            .strip_prefix("https://github.com/golemcloud/golem/pull/")
            .unwrap_or(number);
        ensure!(
            !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()),
            "Expected a Golem PR number or URL"
        );
        let output = Command::new("gh")
            .current_dir(&root)
            .args([
                "pr",
                "view",
                number,
                "--repo",
                "golemcloud/golem",
                "--json",
                "baseRefOid,headRefOid,url",
            ])
            .output()?;
        ensure!(
            output.status.success(),
            "Cannot resolve PR: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let pr: Value = serde_json::from_slice(&output.stdout)?;
        let base = pr["baseRefOid"].as_str().context("Missing PR base")?;
        let head = pr["headRefOid"].as_str().context("Missing PR head")?;
        for sha in [base, head] {
            ensure!(
                sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
                "Invalid PR revision"
            );
            if revision(&root, sha).is_err() {
                git(
                    &root,
                    &[
                        "fetch",
                        "--no-tags",
                        "https://github.com/golemcloud/golem.git",
                        sha,
                    ],
                )?;
            }
        }
        let merge_base = String::from_utf8(
            git(&root, &["merge-base", base, head])
                .context("PR history unavailable; fetch sufficient history")?,
        )?
        .trim()
        .to_owned();
        ensure!(
            !merge_base.is_empty(),
            "PR history unavailable; fetch sufficient history"
        );
        (merge_base, Some(head.to_owned()), Some(pr))
    } else {
        let base = revision(&root, options.get("--base").copied().unwrap_or("HEAD"))?;
        let head = match mode {
            "staged" => Some(
                String::from_utf8(git(&root, &["write-tree"])?)?
                    .trim()
                    .to_owned(),
            ),
            "range" => Some(revision(
                &root,
                options
                    .get("--head")
                    .context("Range mode requires --head")?,
            )?),
            _ => None,
        };
        (base, head, None)
    };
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
        max_bytes: config.preparation.max_source_bytes,
    };
    let base_all: BTreeSet<_> = paths(&git(
        &root,
        &["ls-tree", "-rz", "--name-only", "--full-tree", &base],
    )?)?
    .into_iter()
    .collect();
    let mut base_source = Source {
        root: &root,
        head: Some(&base),
        cache: BTreeMap::new(),
        max_bytes: config.preparation.max_source_bytes,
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
            let execution = resolve_rule(&config, rule, &options)?;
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
            for candidate in candidates {
                if checks.len() == config.preparation.max_checks {
                    entry["unavailable"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!(format!(
                            "{}: check limit {} reached",
                            rule.id, config.preparation.max_checks
                        )));
                    break;
                }
                let (mut context, mut missing) = context_for(
                    rule,
                    &candidate,
                    &all,
                    &mut source,
                    &mut scanner,
                    config.preparation.max_context_files,
                    "candidate",
                )?;
                let (base_context, base_missing) = context_for(
                    rule,
                    &candidate,
                    &base_all,
                    &mut base_source,
                    &mut scanner,
                    config.preparation.max_context_files,
                    "base",
                )?;
                context.extend(base_context);
                missing.extend(base_missing);
                let check = packet(
                    rule,
                    candidate,
                    context,
                    missing,
                    &execution,
                    &config.preparation,
                )?;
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
        &json!({"base":base,"head":head,"sourceMode":mode,"pr":pr,"config":config,"configSHA256":sha256(serde_json::to_vec(&json!({"config":config,"rules":rules,"overrides":options}))?),"rulesSHA256":sha256(serde_json::to_vec(&rules)?),"astGrep":AST_GREP_VERSION,"sources":sources,"baseSources":base_source.cache.iter().map(|(p,t)| (p,sha256(t))).collect::<BTreeMap<_,_>>(),"checks":checks,"ledger":ledger}),
    )?)
}

fn help() -> String {
    "jev-lint validate|fixtures|prepare|explain [--config PATH] [--mode worktree|staged|range|pr] [--base REV] [--head REV] [--pr NUMBER_OR_URL] [--preset NAME] [--execution JSON] [--max-calls N] [--file PATH] [--rules DIR] [--fixtures DIR] [--ast-grep PATH]\nDefault: HEAD versus tracked, staged, unstaged and untracked worktree files. Staged reads an immutable index tree; range requires --head; pr resolves the merge base and exact head. PR mode can fetch objects but never checks out source. Rules/config come from the local checkout. explain requires --file and makes no model calls. All commands emit JSON; no inference. Selectors inspect all matching declarations in changed files. fixtures checks selection/completeness, not semantic labels.\n".to_owned()
}

fn resolve_rule(config: &Config, rule: &Rule, options: &BTreeMap<&str, &str>) -> Result<Execution> {
    let mut patch = serde_json::to_value(&rule.execution)?;
    let preset = patch.as_object_mut().unwrap().remove("preset");
    let preset = preset
        .as_ref()
        .map(|v| v.as_str().context("Execution preset must be a name"))
        .transpose()?;
    let overrides = options
        .get("--execution")
        .map(|v| serde_json::from_str(v))
        .transpose()?
        .unwrap_or(json!({}));
    config.resolve(
        options.get("--preset").copied().or(preset),
        &patch,
        &overrides,
    )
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
            snapshot: "fixture".into(),
            selection_reason: "Fixture".into(),
            start_byte: 0,
            end_byte: text.len(),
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
            &Execution::default(),
            &Preparation::default(),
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
            &Execution::default(),
            &Preparation::default(),
        )
        .unwrap();
        assert_eq!(complete["incomplete"], json!([]));
        let text = "é".repeat(Preparation::default().max_packet_bytes / 2);
        let large = packet(
            &r,
            evidence("candidate", &text),
            vec![evidence("owner", "impl Context {}")],
            vec![],
            &Execution::default(),
            &Preparation::default(),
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

    #[test]
    fn settings_resolve_presets_rule_and_run_overrides_without_merging_answers() {
        let config: Config = serde_yaml::from_str("defaultPreset: shadow\ndefaults:\n  reasoning: {effort: low, maxTokens: 1024}\npresets:\n  shadow:\n    reasoning: {effort: high, maxTokens: 2048}\n").unwrap();
        config.validate().unwrap();
        let mut r = rule();
        r.execution
            .insert("reasoning".into(), json!({"effort":"medium"}));
        let execution = resolve_rule(
            &config,
            &r,
            &BTreeMap::from([("--execution", "{\"reasoning\":{\"maxTokens\":3072}}")]),
        )
        .unwrap();
        assert_eq!(execution.reasoning.effort, "medium");
        assert_eq!(execution.reasoning.max_tokens, 3072);
        let choices = json!({"decision":{"choices":{"routed":"Uses helpers","direct":"Bypasses helpers","unclear":"Missing evidence"},"outcomes":{"routed":"compliant","direct":"violation","unclear":"insufficient_context"}}});
        let custom = config.resolve(None, &choices, &json!({})).unwrap();
        assert_eq!(custom.decision.choices.len(), 3);
        assert!(!custom.decision.choices.contains_key("compliant"));
        let hash = calibration_hash(&r, &custom).unwrap();
        r.policy.push_str(" with documented exceptions");
        assert_ne!(hash, calibration_hash(&r, &custom).unwrap());
        for patch in [
            json!({"run":{"maxCalls":100}}),
            json!({"reasoning":{"effrot":"high"}}),
            json!({"decision":{"outcomes":{"missing":"compliant"}}}),
            json!({"decision":{"choices":{"yes":"Fits","no":"Does not fit"},"outcomes":{"yes":"compliant","no":"violation"}}}),
            json!({"routing":{"skipCompliant":true}}),
        ] {
            assert!(config.resolve(None, &patch, &json!({})).is_err(), "{patch}");
        }
        assert!(
            config
                .resolve(
                    None,
                    &json!({"reasoning":false}),
                    &json!({"reasoning":{"effort":"low"}})
                )
                .is_err()
        );
        assert!(
            config
                .resolve(Some("missing"), &json!({}), &json!({}))
                .is_err()
        );
    }
}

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

use super::{Output, TestContext, cmd, flag};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use golem_cli::{fs, versions};
use indoc::{formatdoc, indoc};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use test_r::{test, timeout};
use tokio::sync::oneshot;

const MARKER: &str = "ox-marker-5531";
const APP_NAME: &str = "ox-export-app";
const PROBE: &str = "ExportProbe(\"ox-marker-5531-ctor\")";
const PANIC_PROBE: &str = "ExportProbe(\"panic-probe\")";
const LARGE_PROBE: &str = "ExportProbe(\"large-probe\")";
const LONG_PROBE: &str = "ExportProbe(\"long-probe\")";
const RECREATED_PROBE: &str = "ExportProbe(\"recreated-probe\")";
const KEPT_NUMBER: &str = "7391204117";

const PROBE_SOURCE: &str = indoc! { r#"
    use golem_rust::agentic::Config;
    use golem_rust::http::{self, Request};
    use golem_rust::{agent_definition, agent_implementation, ConfigSchema};

    #[derive(ConfigSchema)]
    pub struct ProbeConfig {
        pub mark: String,
    }

    #[agent_definition]
    pub trait ExportProbe {
        fn new(name: String, #[agent_config] config: Config<ProbeConfig>) -> Self;
        fn echo(&self, text: String) -> String;
        async fn fetch(&self, port: u16, text: String) -> u16;
        async fn fetch_unreachable(&self, text: String) -> bool;
        fn log_line(&self, text: String);
        fn fail(&self, text: String) -> String;
        async fn call_helper(&self, text: String) -> u64;
        fn read_env(&self) -> u64;
        fn record(&self, n: u64, items: Vec<String>, bytes: Vec<u8>) -> u64;
        fn large(&self, size: u64) -> String;
        fn log_many(&self, n: u32);
    }

    struct ExportProbeImpl {
        name: String,
        #[allow(dead_code)]
        config: Config<ProbeConfig>,
    }

    #[agent_implementation]
    impl ExportProbe for ExportProbeImpl {
        fn new(name: String, #[agent_config] config: Config<ProbeConfig>) -> Self {
            Self { name, config }
        }

        fn echo(&self, text: String) -> String {
            format!("{}:{text}", self.name)
        }

        async fn fetch(&self, port: u16, text: String) -> u16 {
            let request = Request::post(format!("http://localhost:{port}/{text}?probe={text}"))
                .header("x-probe", text.as_str())
                .body(text.clone().into_bytes())
                .unwrap();
            let response = http::send(request).await.unwrap();
            response.status().as_u16()
        }

        async fn fetch_unreachable(&self, text: String) -> bool {
            let request = Request::get(format!("http://{text}.invalid/{text}?probe={text}"))
                .body(Vec::new())
                .unwrap();
            http::send(request).await.is_ok()
        }

        fn log_line(&self, text: String) {
            println!("{text}");
        }

        fn fail(&self, text: String) -> String {
            panic!("{text}")
        }

        async fn call_helper(&self, text: String) -> u64 {
            ExportHelperClient::upsert("helper".to_string()).measure(text).await
        }

        fn read_env(&self) -> u64 {
            std::env::var("OX_PROBE_SECRET").unwrap_or_default().len() as u64
        }

        fn record(&self, n: u64, items: Vec<String>, bytes: Vec<u8>) -> u64 {
            n + items.len() as u64 + bytes.len() as u64
        }

        fn large(&self, size: u64) -> String {
            "x".repeat(size as usize)
        }

        fn log_many(&self, n: u32) {
            for i in 0..n {
                println!("line {i}");
            }
        }
    }

    #[agent_definition]
    pub trait ExportHelper {
        fn new(name: String) -> Self;
        fn measure(&self, text: String) -> u64;
    }

    struct ExportHelperImpl;

    #[agent_implementation]
    impl ExportHelper for ExportHelperImpl {
        fn new(_name: String) -> Self {
            Self
        }

        fn measure(&self, text: String) -> u64 {
            text.len() as u64
        }
    }
"# };

/// Forwards every request unchanged to the router and records its method, path and query.
pub(super) struct RecordingProxy {
    pub(super) url: String,
    router: String,
    requests: Arc<Mutex<Vec<String>>>,
    hold: Arc<Mutex<Option<Hold>>>,
}

/// Holds one request before it is forwarded: the first request that `matches` accepts after
/// `skip` accepted ones.
struct Hold {
    matches: fn(&str) -> bool,
    skip: usize,
    held: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
    after_response: bool,
}

impl RecordingProxy {
    pub(super) async fn start(target: String) -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let hold = Arc::new(Mutex::new(None::<Hold>));
        let recorded = requests.clone();
        let holds = hold.clone();
        let client = reqwest::Client::new();
        let router = target.clone();
        let proxy = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let recorded = recorded.clone();
            let holds = holds.clone();
            let client = client.clone();
            let target = target.clone();
            async move {
                let (parts, body) = request.into_parts();
                let line = format!("{} {}", parts.method, parts.uri);
                let release = {
                    let mut holds = holds.lock().unwrap();
                    match holds.as_mut() {
                        Some(rule) if (rule.matches)(&line) && rule.skip > 0 => {
                            rule.skip -= 1;
                            None
                        }
                        Some(rule) if (rule.matches)(&line) => holds.take(),
                        _ => None,
                    }
                };
                recorded.lock().unwrap().push(line);
                let (before, after) = match release {
                    Some(rule) if rule.after_response => (None, Some(rule)),
                    Some(rule) => (Some(rule), None),
                    None => (None, None),
                };
                if let Some(rule) = before {
                    let _ = rule.held.send(());
                    let _ = rule.release.await;
                }
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                let mut headers = parts.headers.clone();
                headers.remove(reqwest::header::HOST);
                let response = client
                    .request(parts.method, format!("{target}{}", parts.uri))
                    .headers(headers)
                    .body(body)
                    .send()
                    .await
                    .unwrap();
                let status = response.status();
                let mut headers = response.headers().clone();
                for name in [
                    reqwest::header::CONTENT_LENGTH,
                    reqwest::header::CONTENT_ENCODING,
                    reqwest::header::TRANSFER_ENCODING,
                ] {
                    headers.remove(name);
                }
                let body = response.bytes().await.unwrap();
                if let Some(rule) = after {
                    let _ = rule.held.send(());
                    let _ = rule.release.await;
                }
                let mut response = axum::response::Response::new(axum::body::Body::from(body));
                *response.status_mut() = status;
                *response.headers_mut() = headers;
                response
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, proxy).await.unwrap() });
        Self {
            url: format!("http://127.0.0.1:{port}"),
            router,
            requests,
            hold,
        }
    }

    /// Holds the request that `matches` accepts after `skip` accepted ones. The first receiver
    /// fires when the request arrives; the request is forwarded when the sender fires or drops.
    fn hold(
        &self,
        matches: fn(&str) -> bool,
        skip: usize,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (held, on_held) = oneshot::channel();
        let (release, on_release) = oneshot::channel();
        *self.hold.lock().unwrap() = Some(Hold {
            matches,
            skip,
            held,
            release: on_release,
            after_response: false,
        });
        (on_held, release)
    }

    /// Holds the response after the upstream read has completed.
    pub(super) fn hold_response(
        &self,
        matches: fn(&str) -> bool,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let result = self.hold(matches, 0);
        self.hold.lock().unwrap().as_mut().unwrap().after_response = true;
        result
    }

    /// The environment of a CLI call that goes to the router directly. An invocation needs it:
    /// its session is a WebSocket, which the proxy does not forward.
    pub(super) fn bypass(&self) -> [(&str, &str); 1] {
        [("GOLEM_BUILTIN_LOCAL_URL", self.router.as_str())]
    }

    pub(super) fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

/// A local HTTP server that answers every request with status 207.
async fn start_multi_status_server() -> u16 {
    let app = axum::Router::new().fallback(|| async {
        (
            axum::http::StatusCode::MULTI_STATUS,
            format!("{MARKER} response"),
        )
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

/// Deploys the probe app on a server that keeps oplog entries above 64 KiB out of oplog pages,
/// fills the probe agents, and points the CLI at a recording proxy in front of the router.
async fn setup_probe_app(ctx: &mut TestContext) -> RecordingProxy {
    let config_file = ctx.working_dir.join("golem-server.toml");
    std::fs::write(
        &config_file,
        indoc! { r#"
            [advanced.worker_executor.limits]
            max_inline_oplog_entry_size = 65536
        "# },
    )
    .unwrap();
    ctx.add_server_args(["--config", config_file.to_str().unwrap()]);
    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, APP_NAME, flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd(APP_NAME);

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! { r#"
            manifestVersion: {MANIFEST_VERSION}

            app: {APP_NAME}

            environments:
              local:
                server: local
                componentPresets: debug

            components:
              {APP_NAME}:rust-main:
                templates: rust
                env:
                  OX_PROBE_SECRET: {MARKER}-env

            agents:
              ExportProbe:
                config:
                  mark: ''
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST },
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("src/counter_agent.rs"), PROBE_SOURCE).unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let config = format!("mark=\"{MARKER}-config\"");
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::CREATE,
            PROBE,
            "--keyed",
            "--config",
            &config,
        ])
        .await;
    assert!(outputs.success_or_dump());

    let port = start_multi_status_server().await.to_string();
    let marker_text = format!("\"{MARKER}\"");
    let record_args = [KEPT_NUMBER, "[\"a\", \"b\", \"c\"]", "[1, 2, 3, 4, 5]"];
    let mut calls: Vec<(&str, Vec<&str>)> = vec![
        (PROBE, vec!["echo", &marker_text]),
        (PROBE, vec!["fetch", &port, &marker_text]),
        (PROBE, vec!["fetch_unreachable", &marker_text]),
        (PROBE, vec!["log_line", &marker_text]),
        (PROBE, vec!["call_helper", &marker_text]),
        (PROBE, vec!["read_env"]),
    ];
    let mut record = vec!["record"];
    record.extend(record_args);
    calls.push((PROBE, record.clone()));
    calls.push((PROBE, vec!["echo", "\"between the records\""]));
    calls.push((PROBE, record));
    calls.push((LARGE_PROBE, vec!["large", "200000"]));
    calls.push((LARGE_PROBE, vec!["large", "600000"]));
    calls.push((LONG_PROBE, vec!["log_many", "200"]));
    for (agent, method_and_args) in calls {
        let mut args = vec![flag::YES, cmd::AGENT, cmd::INVOKE, agent];
        args.extend(method_and_args);
        let outputs = ctx.cli(args).await;
        assert!(outputs.success_or_dump());
    }
    let panic_text = format!("\"{MARKER} panic\"");
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            PANIC_PROBE,
            "fail",
            &panic_text,
        ])
        .await;
    assert!(!outputs.success(), "the panicking invocation must fail");

    let router = ctx.env_mut()["GOLEM_BUILTIN_LOCAL_URL"].clone();
    let proxy = RecordingProxy::start(router).await;
    ctx.add_env_var("GOLEM_BUILTIN_LOCAL_URL", proxy.url.clone());
    proxy
}

/// Texts that must not appear in an obfuscated report of `agent`: the marker as text, as base64
/// (standard and URL-safe, at the three byte alignments) and as its decimal byte sequence, and
/// the identity of the agent.
async fn forbidden_texts(ctx: &TestContext, agent: &str) -> Vec<String> {
    let mut forbidden = vec![
        MARKER.to_string(),
        agent.to_string(),
        serde_json::to_string(agent)
            .unwrap()
            .trim_matches('"')
            .to_string(),
        format!("{APP_NAME}:rust-main"),
    ];
    for offset in 0..3usize {
        let mut bytes = vec![0u8; offset];
        bytes.extend(MARKER.as_bytes());
        let start = (offset * 8).div_ceil(6);
        let end = bytes.len() * 8 / 6;
        for engine in [STANDARD_NO_PAD, URL_SAFE_NO_PAD] {
            forbidden.push(engine.encode(&bytes)[start..end].to_string());
        }
    }
    let decimal = MARKER.bytes().map(|b| b.to_string()).collect::<Vec<_>>();
    forbidden.push(decimal.join(","));
    forbidden.push(decimal.join(", "));

    let mut ids = Vec::new();
    for args in [
        [cmd::AGENT, cmd::GET, agent, flag::FORMAT, "json"].as_slice(),
        [cmd::COMPONENT, cmd::GET, flag::FORMAT, "json"].as_slice(),
    ] {
        let outputs = ctx.cli(args).await;
        assert!(outputs.success_or_dump());
        for document in outputs.stdout_json::<Value>() {
            collect_ids(&document, &mut ids);
        }
    }
    for key in ["componentId", "environmentId"] {
        assert!(
            ids.iter().any(|(found, _)| found == key),
            "no {key} in the agent and component metadata"
        );
    }
    forbidden.extend(ids.into_iter().map(|(_, id)| id));
    forbidden
}

/// The component and environment IDs in `value`, with their key.
fn collect_ids(value: &Value, ids: &mut Vec<(String, String)>) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                match (key.as_str(), value) {
                    ("componentId" | "environmentId", Value::String(id)) => {
                        ids.push((key.clone(), id.clone()))
                    }
                    _ => collect_ids(value, ids),
                }
            }
        }
        Value::Array(values) => values.iter().for_each(|value| collect_ids(value, ids)),
        _ => {}
    }
}

fn assert_no_leak(text: &str, forbidden: &[String], context: &str) {
    for needle in forbidden {
        assert!(
            !text.contains(needle.as_str()),
            "{context}: the report contains {needle:?}"
        );
    }
}

fn documents_of_type<'a>(documents: &'a [Value], document_type: &str) -> Vec<&'a Value> {
    documents
        .iter()
        .filter(|document| document["$type"] == document_type)
        .collect()
}

/// Every JSON object in `value`, depth first.
fn objects(value: &Value) -> Vec<&serde_json::Map<String, Value>> {
    let mut found = Vec::new();
    let mut stack = vec![value];
    while let Some(value) = stack.pop() {
        match value {
            Value::Object(map) => {
                found.push(map);
                stack.extend(map.values());
            }
            Value::Array(values) => stack.extend(values),
            _ => {}
        }
    }
    found
}

/// The value of the first report field named `name` in `node`.
fn report_field<'a>(node: &'a Value, name: &str) -> Option<&'a Value> {
    objects(node)
        .into_iter()
        .find(|object| object.get("name") == Some(&Value::String(name.to_string())))
        .and_then(|object| object.get("value"))
}

/// Replaces every keyed token (`<domain>:<32 hex chars>`) with its domain.
fn without_tokens(value: &Value) -> Value {
    match value {
        Value::String(text) => match text.rsplit_once(':') {
            Some((domain, hex))
                if hex.len() == 32 && hex.chars().all(|c| c.is_ascii_hexdigit()) =>
            {
                Value::String(format!("{domain}:*"))
            }
            _ => value.clone(),
        },
        Value::Array(values) => Value::Array(values.iter().map(without_tokens).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), without_tokens(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

async fn plain_dump(ctx: &TestContext, agent: &str) -> Vec<Value> {
    let outputs = ctx
        .cli([cmd::AGENT, "oplog", agent, flag::FORMAT, "json"])
        .await;
    assert!(outputs.success_or_dump());
    outputs.stdout_json::<Value>()
}

async fn export(ctx: &TestContext, agent: &str, extra: &[&str]) -> Output {
    let mut args = vec![cmd::AGENT, "oplog", agent, "--obfuscate"];
    args.extend(extra);
    let outputs = ctx.cli(args).await;
    assert!(outputs.success_or_dump());
    outputs
}

async fn export_json(ctx: &TestContext, agent: &str, extra: &[&str]) -> Vec<Value> {
    let mut args = extra.to_vec();
    args.extend([flag::FORMAT, "json"]);
    export(ctx, agent, &args).await.stdout_json::<Value>()
}

fn entry_indices(documents: &[Value], document_type: &str) -> Vec<u64> {
    documents_of_type(documents, document_type)
        .into_iter()
        .map(|document| document["index"].as_u64().unwrap())
        .collect()
}

/// The indices of the plain dump entries that started an invocation of `method`.
fn invocation_indices(plain: &[Value], method: &str) -> Vec<u64> {
    plain
        .iter()
        .filter(|document| {
            document["entry"]["type"] == "AgentInvocationStarted"
                && document["entry"]["invocation"]["methodName"] == method
        })
        .map(|document| document["index"].as_u64().unwrap())
        .collect()
}

fn entry_at(documents: &[Value], index: u64) -> &Value {
    documents
        .iter()
        .find(|document| {
            document["$type"] == "agent.oplog-export-entry" && document["index"] == index
        })
        .unwrap_or_else(|| panic!("no export entry at index {index}"))
}

/// The value of the query parameter `name` of a recorded request.
fn query_param<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request
        .split_once('?')?
        .1
        .split('&')
        .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
}

fn served_url(serving_line: &str) -> String {
    serving_line[serving_line.find("http://").unwrap()..]
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

#[test]
#[timeout("40 minutes")]
async fn oplog_export_hides_customer_data() {
    let mut ctx = TestContext::new();
    let proxy = setup_probe_app(&mut ctx).await;

    for address in [
        format!("\"{MARKER}"),
        format!("Missing{MARKER}(\"{MARKER}\")"),
        "00000000-0000-0000-0000-000000000001".to_string(),
        format!("ExportProbe(\"{MARKER}\", \"extra\")"),
    ] {
        let plain = ctx.cli([cmd::AGENT, "oplog", &address]).await;
        assert!(!plain.success(), "invalid address must fail: {address}");
        let hidden = ctx
            .cli([cmd::AGENT, "oplog", &address, "--obfuscate"])
            .await;
        assert!(!hidden.success(), "invalid address must fail: {address}");
        assert!(
            hidden.stderr_text().contains("A read of the agent failed"),
            "{}",
            hidden.stderr_text()
        );
        assert_no_leak(
            &hidden.stdout_text(),
            &[MARKER.to_string()],
            "invalid address stdout",
        );
        assert_no_leak(
            &hidden.stderr_text(),
            &[MARKER.to_string()],
            "invalid address stderr",
        );
    }

    // Control: the marker is in the oplog, also in the agent config and in the URL of the failed
    // HTTP call, and the query matches entries.
    let plain = plain_dump(&ctx, PROBE).await;
    let plain_text = serde_json::to_string(&plain).unwrap();
    for marked in [
        format!("{MARKER}-ctor"),
        format!("{MARKER}-config"),
        format!("{MARKER}-env"),
        format!("{MARKER}.invalid"),
    ] {
        assert!(
            plain_text.contains(&marked),
            "{marked} is not in {plain_text}"
        );
    }
    let queried = export_json(&ctx, PROBE, &["--query", MARKER]).await;
    assert!(!documents_of_type(&queried, "agent.oplog-export-entry").is_empty());
    assert_eq!(
        documents_of_type(&queried, "agent.oplog-export-header")[0]["filtered"],
        true
    );

    // No leak, in every format and with and without a query or kept scalars.
    for agent in [PROBE, PANIC_PROBE] {
        let forbidden = forbidden_texts(&ctx, agent).await;
        for selection in [&[][..], &["--query", MARKER][..]] {
            for keep in [&[][..], &["--keep-scalars"][..]] {
                let mut flags = selection.to_vec();
                flags.extend(keep);
                for format in ["json", "yaml", "text"] {
                    let mut args = flags.clone();
                    args.extend([flag::FORMAT, format]);
                    let outputs = export(&ctx, agent, &args).await;
                    assert_no_leak(
                        &outputs.stdout_text(),
                        &forbidden,
                        &format!("{agent} {args:?}"),
                    );
                }
                let html_path = ctx.cwd_path_join("report/export.html");
                let mut args = flags.clone();
                args.extend(["--html", html_path.to_str().unwrap()]);
                let outputs = export(&ctx, agent, &args).await;
                assert_no_leak(&outputs.stdout_text(), &forbidden, &format!("{args:?}"));
                assert_no_leak(
                    &fs::read_to_string(&html_path).unwrap(),
                    &forbidden,
                    &format!("{agent} {args:?} page"),
                );
            }
        }
    }

    // Document order.
    let documents = export_json(&ctx, PROBE, &[]).await;
    assert_eq!(documents[0]["$type"], "agent.oplog-export-header");

    // The agent IDs are in clear: the root with its agent type, other agents without one.
    let metadata = ctx
        .cli([cmd::AGENT, cmd::GET, PROBE, flag::FORMAT, "json"])
        .await;
    assert!(metadata.success_or_dump());
    let metadata = metadata
        .stdout_json::<Value>()
        .into_iter()
        .find(|document| document["$type"] == "agent.get")
        .unwrap()["metadata"]
        .clone();
    let root_id = metadata["agentId"].as_str().unwrap().to_string();
    let root = &documents[0]["root"];
    assert_eq!(root["agentId"], root_id.as_str(), "{root}");
    assert_eq!(root["agentType"], "ExportProbe", "{root}");
    let create = documents_of_type(&documents, "agent.oplog-export-entry")
        .into_iter()
        .find(|document| document["kind"] == "Create")
        .unwrap();
    assert_eq!(
        report_field(create, "agentId").unwrap(),
        &serde_json::json!({
            "kind": "agent",
            "agentId": root_id,
            "agentType": "ExportProbe",
        })
    );
    assert_eq!(report_field(create, "instanceId").unwrap()["kind"], "text");
    assert_eq!(
        report_field(create, "instanceId").unwrap()["value"],
        metadata["fingerprint"]
    );
    let agent_nodes = objects(&serde_json::to_value(&documents).unwrap())
        .into_iter()
        .filter(|object| object.get("kind") == Some(&Value::from("agent")))
        .map(|object| Value::Object(object.clone()))
        .collect::<Vec<_>>();
    assert!(
        agent_nodes
            .iter()
            .any(|node| node["agentId"] != root_id.as_str() && node.get("agentType").is_none()),
        "no RPC target reference in {agent_nodes:?}"
    );
    assert!(
        agent_nodes
            .iter()
            .all(|node| node["agentId"] == root_id.as_str() || node.get("agentType").is_none()),
        "{agent_nodes:?}"
    );
    let label = format!("ExportProbe[{root_id}]");
    let text_output = export(&ctx, PROBE, &[flag::FORMAT, "text"]).await;
    assert!(
        text_output.stdout_text().contains(&label),
        "{}",
        text_output.stdout_text()
    );
    let label_page = ctx.cwd_path_join("report/label.html");
    export(&ctx, PROBE, &["--html", label_page.to_str().unwrap()]).await;
    let page = fs::read_to_string(&label_page).unwrap();
    assert!(page.contains(&format!("<title>Golem oplog · {label}</title>")));
    assert_eq!(
        documents.last().unwrap()["$type"],
        "agent.oplog-export-coverage"
    );
    let indices = entry_indices(&documents, "agent.oplog-export-entry");
    assert_eq!(indices.len(), documents.len() - 2);
    assert!(indices.windows(2).all(|pair| pair[0] < pair[1]));

    // --keep-scalars and --keep-shape at the arguments of `record`.
    let record_index = invocation_indices(&plain, "record")[0];
    let default_record = entry_at(&documents, record_index);

    // The caller of `record`: the kinds stay, the issuer and the subject are tokens.
    let plain_record = plain
        .iter()
        .find(|document| document["index"] == record_index)
        .unwrap();
    let original = &plain_record["entry"]["invocation"]["caller"]["original"];
    assert_eq!(original["kind"], "account", "{plain_record}");
    let exported_record = serde_json::to_string(default_record).unwrap();
    for pair_text in [&original["pair"]["issuer"], &original["pair"]["subject"]] {
        let pair_text = pair_text.as_str().unwrap();
        assert!(
            !exported_record.contains(pair_text),
            "{pair_text} in {exported_record}"
        );
    }
    assert!(
        objects(default_record)
            .iter()
            .any(|object| object.get("case") == Some(&Value::from("account"))),
        "{default_record}"
    );
    assert!(
        !serde_json::to_string(&documents)
            .unwrap()
            .contains(KEPT_NUMBER)
    );
    assert!(
        objects(default_record)
            .iter()
            .all(|object| !object.contains_key("length")),
        "{default_record}"
    );
    let kept_scalars = export_json(&ctx, PROBE, &["--keep-scalars"]).await;
    assert!(
        objects(entry_at(&kept_scalars, record_index))
            .iter()
            .any(|object| object.get("kind") == Some(&Value::from("scalar"))
                && object.get("value") == Some(&Value::from(7391204117u64))),
        "{}",
        entry_at(&kept_scalars, record_index)
    );
    let kept_shape = export_json(&ctx, PROBE, &["--keep-shape"]).await;
    let shaped_record = objects(entry_at(&kept_shape, record_index));
    assert!(
        shaped_record
            .iter()
            .any(|object| object.get("length") == Some(&Value::from(3))),
        "{}",
        entry_at(&kept_shape, record_index)
    );
    let bytes_node = shaped_record
        .iter()
        .find(|object| object.get("length") == Some(&Value::from(5)))
        .unwrap_or_else(|| panic!("{}", entry_at(&kept_shape, record_index)));
    assert!(!bytes_node.contains_key("elements"), "{bytes_node:?}");

    // --keep-error-text. The guest panic writes its message to stderr `Log` entries, which stay
    // tokens; the `Error` entry holds the trap text, a token by default and in clear with the flag.
    let error_text = |documents: &[Value]| {
        let errors = documents_of_type(documents, "agent.oplog-export-entry")
            .into_iter()
            .filter(|document| document["kind"] == "Error")
            .collect::<Vec<_>>();
        assert_eq!(errors.len(), 1, "{documents:?}");
        report_field(errors[0], "error").unwrap().clone()
    };
    let panic_default = export_json(&ctx, PANIC_PROBE, &[]).await;
    let default_error = error_text(&panic_default);
    assert_eq!(default_error["kind"], "str", "{default_error}");
    assert!(default_error.get("value").is_none(), "{default_error}");
    assert!(
        !serde_json::to_string(&panic_default)
            .unwrap()
            .contains("wasm trap")
    );
    let panic_kept = export_json(&ctx, PANIC_PROBE, &["--keep-error-text"]).await;
    let kept_error = error_text(&panic_kept);
    assert!(
        kept_error["value"]
            .as_str()
            .is_some_and(|text| text.contains("wasm trap")),
        "{kept_error}"
    );
    assert!(!serde_json::to_string(&panic_kept).unwrap().contains(MARKER));

    // Hydration within and above --max-entry-bytes.
    let entry_reads = |requests: &[String]| {
        requests
            .iter()
            .filter_map(|request| {
                let path = request.split_whitespace().nth(1)?.split('?').next()?;
                let (prefix, index) = path.rsplit_once('/')?;
                prefix
                    .ends_with("/oplog")
                    .then(|| index.parse::<u64>().ok())?
            })
            .collect::<Vec<_>>()
    };
    proxy.take();
    let limited = export_json(&ctx, LARGE_PROBE, &["--max-entry-bytes", "400000"]).await;
    let limited_reads = entry_reads(&proxy.take());
    let omitted = documents_of_type(&limited, "agent.oplog-export-entry")
        .into_iter()
        .filter(|document| document.get("omitted").is_some())
        .collect::<Vec<_>>();
    // The 600000-byte result is above the limit, and the 200000-byte result is within it. A
    // session-carried result also has a `StreamSession` record, so more than one entry can be
    // above the limit.
    let finished_omitted = omitted
        .iter()
        .filter(|document| document["kind"] == "AgentInvocationFinished")
        .count();
    assert_eq!(finished_omitted, 1, "{limited:?}");
    let omitted_indices = omitted
        .iter()
        .map(|document| document["index"].as_u64().unwrap())
        .collect::<Vec<_>>();
    let coverage = documents_of_type(&limited, "agent.oplog-export-coverage")[0];
    for document in &omitted {
        assert_eq!(document["omitted"]["reason"], "tooLarge");
        assert!(document["omitted"]["size"].as_u64().unwrap() > 400000);
        assert!(
            coverage["hydrationFailures"]["shown"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["index"] == document["index"]),
            "{coverage}"
        );
    }
    assert_eq!(coverage["incomplete"], true);
    assert!(
        limited_reads
            .iter()
            .any(|index| entry_at(&limited, *index)["kind"] == "AgentInvocationFinished"),
        "{limited_reads:?}"
    );
    for index in &limited_reads {
        assert!(!omitted_indices.contains(index), "{limited_reads:?}");
        assert!(entry_at(&limited, *index).get("body").is_some());
    }

    let unlimited = export_json(&ctx, LARGE_PROBE, &[]).await;
    let mut unlimited_reads = entry_reads(&proxy.take());
    unlimited_reads.sort();
    let mut expected_reads = [limited_reads.clone(), omitted_indices.clone()].concat();
    expected_reads.sort();
    assert_eq!(unlimited_reads, expected_reads);
    assert!(
        documents_of_type(&unlimited, "agent.oplog-export-entry")
            .iter()
            .all(|document| document.get("body").is_some())
    );

    // An `End` read without its `Start` keeps the outcome of the HTTP call.
    let http_end = plain
        .iter()
        .filter(|document| document["entry"]["type"] == "End")
        .find(|document| {
            let start = document["entry"]["startIndex"].as_u64();
            plain.iter().any(|candidate| {
                candidate["entry"]["type"] == "Start"
                    && candidate["index"].as_u64() == start
                    && candidate["entry"]["functionName"] == "http::client::send"
            })
        })
        .unwrap_or_else(|| panic!("no End of an HTTP call in {plain:?}"));
    let end_index = http_end["index"].as_u64().unwrap();
    let start_index = http_end["entry"]["startIndex"].as_u64().unwrap();
    let from_end = export_json(&ctx, PROBE, &["--from", &end_index.to_string()]).await;
    let requests = proxy.take();
    let end_entry = entry_at(&from_end, end_index);
    assert!(
        objects(end_entry)
            .iter()
            .any(|object| object.values().any(|value| value == &Value::from(207))),
        "{end_entry}"
    );
    let start_index = start_index.to_string();
    let start_reads = requests
        .iter()
        .filter(|request| {
            query_param(request, "from") == Some(start_index.as_str())
                && query_param(request, "count") == Some("1")
        })
        .count();
    assert_eq!(start_reads, 1, "{requests:?}");

    // A long oplog is read page by page to its end.
    ctx.add_env_var("GOLEM_HTTP_BATCH_SIZE", "2");
    let long_plain = plain_dump(&ctx, LONG_PROBE).await;
    proxy.take();
    let long_export = export_json(&ctx, LONG_PROBE, &[]).await;
    let long_requests = proxy.take();
    ctx.env_mut().remove("GOLEM_HTTP_BATCH_SIZE");
    assert_eq!(
        entry_indices(&long_export, "agent.oplog-export-entry"),
        entry_indices(&long_plain, "agent.oplog"),
    );
    assert!(
        long_requests
            .iter()
            .filter(|request| query_param(request, "cursor").is_some())
            .count()
            > 100,
        "{}",
        long_requests.len()
    );

    // The plain command is unchanged.
    let plain_again = plain_dump(&ctx, PROBE).await;
    assert!(
        plain_again
            .iter()
            .all(|document| document["$type"] == "agent.oplog")
    );
    assert_eq!(
        entry_indices(&plain_again, "agent.oplog"),
        entry_indices(&plain, "agent.oplog")
    );
    let outputs = ctx
        .cli([
            cmd::AGENT,
            "oplog",
            LARGE_PROBE,
            "--omit-payloads",
            flag::FORMAT,
            "json",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_text().contains("Omitted"));
    assert!(
        proxy
            .take()
            .iter()
            .all(|request| query_param(request, "from") != Some("1")
                || query_param(request, "count") != Some("1")),
    );

    // --html with --format json writes the page and the documents.
    let html_path = ctx.cwd_path_join("report/structured.html");
    let documents = export_json(&ctx, PROBE, &["--html", html_path.to_str().unwrap()]).await;
    for document_type in [
        "agent.oplog-export-header",
        "agent.oplog-export-entry",
        "agent.oplog-export-coverage",
    ] {
        assert!(!documents_of_type(&documents, document_type).is_empty());
    }
    assert!(html_path.is_file());

    // A root that is deleted and created again during a one-shot export fails the export, and
    // the existing page stays unchanged. The proxy holds the second page read, which sends the
    // fingerprint of the pinned root, until the agent is recreated.
    let outputs = ctx
        .cli_with_env(
            [
                flag::YES,
                cmd::AGENT,
                cmd::INVOKE,
                RECREATED_PROBE,
                "echo",
                "\"first\"",
            ],
            &proxy.bypass(),
        )
        .await;
    assert!(outputs.success_or_dump());
    let html_path = ctx.cwd_path_join("report/recreated.html");
    let html_arg = html_path.to_str().unwrap();
    export(&ctx, RECREATED_PROBE, &["--html", html_arg]).await;
    let page_before = fs::read_to_string(&html_path).unwrap();
    let report_files = || {
        let mut names = std::fs::read_dir(html_path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    let files_before = report_files();
    ctx.add_env_var("GOLEM_HTTP_BATCH_SIZE", "2");
    let is_pinned_next_page = |request: &str| {
        request
            .split_whitespace()
            .nth(1)
            .and_then(|uri| uri.split('?').next())
            .is_some_and(|path| path.ends_with("/oplog"))
            && query_param(request, "cursor").is_some()
            && query_param(request, "expectedFingerprint").is_some()
    };
    let (held, release) = proxy.hold(is_pinned_next_page, 0);
    let failed_export = ctx.cli([
        cmd::AGENT,
        "oplog",
        RECREATED_PROBE,
        "--obfuscate",
        "--html",
        html_arg,
        flag::FORMAT,
        "json",
    ]);
    let recreate = async {
        tokio::time::timeout(std::time::Duration::from_secs(300), held)
            .await
            .expect("the export never read a second page")
            .unwrap();
        let outputs = ctx
            .cli([flag::YES, cmd::AGENT, "delete", RECREATED_PROBE])
            .await;
        assert!(outputs.success_or_dump());
        let outputs = ctx
            .cli_with_env(
                [
                    flag::YES,
                    cmd::AGENT,
                    cmd::INVOKE,
                    RECREATED_PROBE,
                    "echo",
                    "\"second\"",
                ],
                &proxy.bypass(),
            )
            .await;
        assert!(outputs.success_or_dump());
        release.send(()).unwrap();
    };
    let (outputs, ()) = tokio::join!(failed_export, recreate);
    assert!(
        !outputs.success(),
        "the export of a recreated root must fail"
    );
    assert!(
        outputs
            .stderr_text()
            .contains("deleted and created again during the export"),
        "{}",
        outputs.stderr_text()
    );
    ctx.env_mut().remove("GOLEM_HTTP_BATCH_SIZE");
    assert!(
        outputs
            .stdout_json::<Value>()
            .iter()
            .all(|document| document["$type"] != "agent.oplog-export-coverage"),
        "{}",
        outputs.stdout_text()
    );
    assert_eq!(fs::read_to_string(&html_path).unwrap(), page_before);
    assert_eq!(report_files(), files_before);
}

#[test]
#[timeout("40 minutes")]
async fn oplog_export_serves_obfuscated_pages() {
    let mut ctx = TestContext::new();
    let proxy = setup_probe_app(&mut ctx).await;
    let plain = plain_dump(&ctx, PROBE).await;
    let record_indices = invocation_indices(&plain, "record");
    assert_eq!(record_indices.len(), 2);
    let forbidden = forbidden_texts(&ctx, PROBE).await;

    let serve = [
        cmd::AGENT,
        "oplog",
        PROBE,
        "--obfuscate",
        "--serve",
        "--port",
        "0",
        "--no-open",
    ];
    let client = reqwest::Client::new();
    let get = async |url: &str| client.get(url).send().await.unwrap();

    // The `functionInput` of each `record` call, read page by page.
    let record_inputs = async |url: &str| {
        let mut inputs = Vec::new();
        let mut query = String::new();
        loop {
            let page: Value = get(&format!("{url}api/oplog?count=2{query}"))
                .await
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_no_leak(&page.to_string(), &forbidden, "served page");
            for entry in page["entries"].as_array().unwrap() {
                if record_indices.contains(&entry["index"].as_u64().unwrap()) {
                    inputs.push(report_field(entry, "functionInput").unwrap().clone());
                }
            }
            let next = &page["next"];
            if !next.is_object() {
                break;
            }
            query = format!(
                "&cursorIndex={}&cursorRevision={}&cursorQueryHash={}",
                next["nextOplogIndex"],
                next["currentComponentRevision"],
                url::form_urlencoded::byte_serialize(
                    next["queryHash"].as_str().unwrap().as_bytes()
                )
                .collect::<String>()
            );
        }
        inputs
    };

    let (mut server, serving_line) = ctx
        .cli_process_after_line(serve, "Serving oplog viewer at")
        .await;
    let url = served_url(&serving_line);

    let page = get(&url).await.text().await.unwrap();
    assert_no_leak(&page, &forbidden, "served viewer");
    let document = super::agents::embedded_oplog_viewer_document(&page);
    assert_eq!(document["mode"], "liveexport");
    for field in ["agentId", "componentName", "componentId"] {
        assert!(document.get(field).is_none(), "{document}");
    }

    let first: Value = get(&format!("{url}api/oplog?count=2"))
        .await
        .json()
        .await
        .unwrap();
    let again: Value = get(&format!("{url}api/oplog?count=2"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(first, again);

    let inputs = record_inputs(&url).await;
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0], inputs[1]);

    let metadata = get(&format!("{url}api/agent")).await.text().await.unwrap();
    assert_no_leak(&metadata, &forbidden, "api/agent");
    let metadata: Value = serde_json::from_str(&metadata).unwrap();
    assert!(metadata.get("lastError").is_none(), "{metadata}");
    assert!(metadata.get("agentId").is_none(), "{metadata}");

    // Another process uses another key.
    let (mut second, second_line) = ctx
        .cli_process_after_line(serve, "Serving oplog viewer at")
        .await;
    let second_inputs = record_inputs(&served_url(&second_line)).await;
    assert_ne!(second_inputs[0], inputs[0]);
    assert_eq!(
        without_tokens(&second_inputs[0]),
        without_tokens(&inputs[0])
    );
    second.start_kill().unwrap();
    second.wait().await.unwrap();
    let one_shot = export_json(&ctx, PROBE, &[]).await;
    let one_shot_input =
        report_field(entry_at(&one_shot, record_indices[0]), "functionInput").unwrap();
    assert_ne!(one_shot_input, &inputs[0]);

    // A recreated agent is not mixed into the pages of the first one. The proxy holds the main
    // read of the page, after the root check before it, until the agent is recreated, so only the
    // root check after the read can see the change.
    let (held, release) = proxy.hold(
        |request| {
            request
                .split_whitespace()
                .nth(1)
                .and_then(|uri| uri.split('?').next())
                .is_some_and(|path| path.ends_with("/oplog"))
                && query_param(request, "count") == Some("2")
                && query_param(request, "from").is_none()
        },
        0,
    );
    let page_url = format!("{url}api/oplog?count=2");
    let page_during_recreation = get(&page_url);
    let recreate = async {
        tokio::time::timeout(std::time::Duration::from_secs(300), held)
            .await
            .expect("the served viewer never read the page")
            .unwrap();
        let outputs = ctx.cli([flag::YES, cmd::AGENT, "delete", PROBE]).await;
        assert!(outputs.success_or_dump());
        let outputs = ctx
            .cli_with_env(
                [flag::YES, cmd::AGENT, cmd::INVOKE, PROBE, "read_env"],
                &proxy.bypass(),
            )
            .await;
        assert!(outputs.success_or_dump());
        release.send(()).unwrap();
    };
    let (response, ()) = tokio::join!(page_during_recreation, recreate);
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
    let response = get(&format!("{url}api/agent")).await;
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);

    // A failed read answers a fixed text: the read of a deleted agent quotes its ID upstream. A
    // page read of the deleted agent finds no agent, and the status read fails upstream.
    let outputs = ctx.cli([flag::YES, cmd::AGENT, "delete", PROBE]).await;
    assert!(outputs.success_or_dump());
    for (endpoint, status) in [
        ("api/oplog?count=2", reqwest::StatusCode::NOT_FOUND),
        ("api/agent", reqwest::StatusCode::BAD_GATEWAY),
    ] {
        let response = get(&format!("{url}{endpoint}")).await;
        assert_eq!(response.status(), status, "{endpoint}");
        assert_no_leak(&response.text().await.unwrap(), &forbidden, endpoint);
    }
    let outputs = ctx
        .cli([
            cmd::AGENT,
            "oplog",
            PROBE,
            "--obfuscate",
            flag::FORMAT,
            "json",
        ])
        .await;
    assert!(
        !outputs.success(),
        "the export of a deleted agent must fail"
    );
    assert_no_leak(&outputs.stdout_text(), &forbidden, "failed export stdout");
    assert_no_leak(&outputs.stderr_text(), &forbidden, "failed export stderr");
    assert!(
        outputs.stderr_text().contains("A read of the agent failed"),
        "{}",
        outputs.stderr_text()
    );

    server.start_kill().unwrap();
    server.wait().await.unwrap();
}

const GRAPH_SOURCE: &str = indoc! { r#"
    use golem_rust::{agent_definition, agent_implementation};

    #[agent_definition]
    pub trait GraphRoot {
        fn new(name: String) -> Self;
        async fn call_relay(&self, text: String) -> u64;
        async fn call_leaves(&self, text: String) -> u64;
    }

    struct GraphRootImpl;

    #[agent_implementation]
    impl GraphRoot for GraphRootImpl {
        fn new(_name: String) -> Self {
            Self
        }

        async fn call_relay(&self, text: String) -> u64 {
            GraphRelayClient::upsert("relay".to_string()).relay(text).await
        }

        async fn call_leaves(&self, text: String) -> u64 {
            let mut total = 0;
            for name in ["one", "two", "three"] {
                total += GraphLeafClient::upsert(name.to_string())
                    .measure(text.clone())
                    .await;
            }
            total
        }
    }

    #[agent_definition]
    pub trait GraphRelay {
        fn new(name: String) -> Self;
        async fn relay(&self, text: String) -> u64;
    }

    struct GraphRelayImpl;

    #[agent_implementation]
    impl GraphRelay for GraphRelayImpl {
        fn new(_name: String) -> Self {
            Self
        }

        async fn relay(&self, text: String) -> u64 {
            GraphLeafClient::upsert("leaf".to_string()).measure(text).await
        }
    }

    #[agent_definition]
    pub trait GraphLeaf {
        fn new(name: String) -> Self;
        fn measure(&self, text: String) -> u64;
    }

    struct GraphLeafImpl;

    #[agent_implementation]
    impl GraphLeaf for GraphLeafImpl {
        fn new(_name: String) -> Self {
            Self
        }

        fn measure(&self, text: String) -> u64 {
            text.len() as u64
        }
    }
"# };

const GRAPH_ROOT: &str = "GraphRoot(\"root\")";
const GRAPH_FAN: &str = "GraphRoot(\"fan\")";
const GRAPH_RELAY: &str = "GraphRelay(\"relay\")";
const GRAPH_LEAF: &str = "GraphLeaf(\"leaf\")";

/// The `Create` entry of a plain oplog dump.
fn plain_create(plain: &[Value]) -> &Value {
    &plain
        .iter()
        .find(|document| document["entry"]["type"] == "Create")
        .expect("a Create entry")["entry"]
}

/// The agent ID and the fingerprint of `agent`, from its `Create` entry.
async fn identity(ctx: &TestContext, agent: &str) -> (String, String) {
    let plain = plain_dump(ctx, agent).await;
    let create = plain_create(&plain);
    (
        create["agentId"].as_str().unwrap().to_string(),
        create["instanceId"].as_str().unwrap().to_string(),
    )
}

async fn graph_export(ctx: &TestContext, agent: &str, extra: &[&str]) -> Vec<Value> {
    let mut args = vec![cmd::AGENT, "oplog", agent];
    args.extend(extra);
    args.extend([flag::FORMAT, "json"]);
    let outputs = ctx.cli(args).await;
    assert!(outputs.success_or_dump());
    outputs.stdout_json::<Value>()
}

/// The text output of a graph export of the root.
async fn graph_text(ctx: &TestContext, extra: &[&str]) -> String {
    let mut args = vec![cmd::AGENT, "oplog", GRAPH_ROOT];
    args.extend(extra);
    args.extend([flag::FORMAT, "text"]);
    let outputs = ctx.cli(args).await;
    assert!(outputs.success_or_dump());
    outputs.stdout_text()
}

fn count_lines(text: &str, needle: &str) -> usize {
    text.lines().filter(|line| line.contains(needle)).count()
}

/// The agents of the agent documents, each once, in the order of their first document.
fn exported_agents(documents: &[Value]) -> Vec<String> {
    let mut agents = Vec::new();
    for document in documents_of_type(documents, "agent.oplog-export-agent") {
        let agent_id = document["agent"]["agentId"].as_str().unwrap().to_string();
        if !agents.contains(&agent_id) {
            agents.push(agent_id);
        }
    }
    agents
}

/// The link documents of `kind` to `target` that follow an agent document of `source`.
fn links<'a>(documents: &'a [Value], source: &str, target: &str, kind: &str) -> Vec<&'a Value> {
    let mut owner = None;
    let mut found = Vec::new();
    for document in documents {
        if document["$type"] == "agent.oplog-export-agent" {
            owner = document["agent"]["agentId"].as_str();
        } else if document["$type"] == "agent.oplog-export-link"
            && owner == Some(source)
            && document["target"] == target
            && document["kind"] == kind
        {
            found.push(document);
        }
    }
    found
}

fn link<'a>(documents: &'a [Value], source: &str, target: &str, kind: &str) -> &'a Value {
    let found = links(documents, source, target, kind);
    assert_eq!(
        found.len(),
        1,
        "{kind} links from {source} to {target}: {found:?}"
    );
    found[0]
}

/// The text of the entries of the agent document of `agent_id`.
fn agent_entries_text(documents: &[Value], agent_id: &str) -> String {
    let mut owner = None;
    let mut text = String::new();
    for document in documents {
        if document["$type"] == "agent.oplog-export-agent" {
            owner = document["agent"]["agentId"].as_str().map(str::to_string);
        } else if document["$type"] == "agent.oplog-export-entry"
            && owner.as_deref() == Some(agent_id)
        {
            text.push_str(&document.to_string());
        }
    }
    text
}

/// Every keyed token in `text`.
fn tokens(text: &str) -> std::collections::HashSet<String> {
    let mut found = std::collections::HashSet::new();
    let bytes = text.as_bytes();
    for (start, _) in text.match_indices(':') {
        let hex = &bytes[start + 1..(start + 33).min(bytes.len())];
        if hex.len() == 32 && hex.iter().all(|b| b.is_ascii_hexdigit()) {
            let domain_start = text[..start]
                .rfind(|c: char| !(c.is_ascii_lowercase() || c == ':'))
                .map_or(0, |i| i + 1);
            found.insert(text[domain_start..start + 33].to_string());
        }
    }
    found
}

#[test]
#[timeout("40 minutes")]
async fn oplog_export_follows_the_agent_graph() {
    let mut ctx = TestContext::new();
    ctx.start_server().await;
    let outputs = ctx
        .cli([flag::YES, cmd::NEW, APP_NAME, flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd(APP_NAME);
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! { r#"
            manifestVersion: {MANIFEST_VERSION}

            app: {APP_NAME}

            environments:
              local:
                server: local
                componentPresets: debug

            components:
              {APP_NAME}:rust-main:
                templates: rust
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST },
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("src/counter_agent.rs"), GRAPH_SOURCE).unwrap();
    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let marker_text = format!("\"{MARKER}\"");
    for (agent, method) in [(GRAPH_ROOT, "call_relay"), (GRAPH_FAN, "call_leaves")] {
        let outputs = ctx
            .cli([
                flag::YES,
                cmd::AGENT,
                cmd::INVOKE,
                agent,
                method,
                &marker_text,
            ])
            .await;
        assert!(outputs.success_or_dump());
    }

    let (root, root_fingerprint) = identity(&ctx, GRAPH_ROOT).await;
    let (relay, relay_fingerprint) = identity(&ctx, GRAPH_RELAY).await;
    let (leaf, leaf_fingerprint) = identity(&ctx, GRAPH_LEAF).await;
    let relay_plain = plain_dump(&ctx, GRAPH_RELAY).await;
    let relay_started = invocation_indices(&relay_plain, "relay");
    assert_eq!(relay_started.len(), 1, "{relay_plain:?}");

    // Depth 1, obfuscated: the root and, nested at its call, the invocation of the relay, with
    // the same tokens and no customer data.
    let obfuscated = graph_export(&ctx, GRAPH_ROOT, &["--obfuscate", "--follow-rpc"]).await;
    assert_eq!(
        exported_agents(&obfuscated),
        vec![root.clone(), relay.clone()]
    );
    assert_eq!(obfuscated[0]["$type"], "agent.oplog-export-header");
    assert_eq!(obfuscated[0]["obfuscate"], true);
    let create = link(&obfuscated, &root, &relay, "rpcCreate");
    assert!(create.get("notExported").is_none(), "{create}");
    assert!(create.get("pairing").is_none(), "{create}");
    let invoke = link(&obfuscated, &root, &relay, "rpcInvoke");
    assert!(invoke.get("notExported").is_none(), "{invoke}");
    assert_eq!(
        invoke["pairing"],
        serde_json::json!({
            "kind": "paired",
            "calleeIndex": relay_started[0],
        })
    );
    // The invocation of the relay starts right after the link of the call that started it.
    let nested = obfuscated
        .iter()
        .position(|document| std::ptr::eq(document, invoke))
        .unwrap();
    assert_eq!(obfuscated[nested + 1]["$type"], "agent.oplog-export-agent");
    assert_eq!(obfuscated[nested + 1]["agent"]["agentId"], relay.as_str());
    assert_eq!(
        obfuscated[nested + 1]["call"]["callerAgentId"],
        root.as_str()
    );
    assert_eq!(obfuscated[nested + 2]["index"], relay_started[0]);
    // The relay's caller is where the walk came from: the walk shows it and goes no further up.
    let parents = links(&obfuscated, &relay, &root, "parent");
    assert!(!parents.is_empty());
    assert!(
        parents
            .iter()
            .all(|parent| parent["notExported"] == "notFollowed"),
        "{parents:?}"
    );
    let create_leaf = link(&obfuscated, &relay, &leaf, "rpcCreate");
    assert!(create_leaf.get("notExported").is_none(), "{create_leaf}");
    let to_leaf = link(&obfuscated, &relay, &leaf, "rpcInvoke");
    assert_eq!(to_leaf["notExported"], "depth", "{to_leaf}");
    assert_eq!(
        link(&obfuscated, &relay, &leaf, "rpcInvoke")["pairing"],
        serde_json::json!({"kind": "notPaired", "reason": "notExported"})
    );
    let coverage = obfuscated.last().unwrap();
    assert_eq!(coverage["$type"], "agent.oplog-export-coverage");
    assert_eq!(
        coverage["followRpc"],
        serde_json::json!({"requested": 1, "reached": 1})
    );
    assert_eq!(coverage["incomplete"], false);
    let mut forbidden = forbidden_texts(&ctx, GRAPH_ROOT).await;
    let text = obfuscated
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert_no_leak(&text, &forbidden, "obfuscated graph export");
    let shared: Vec<String> = tokens(&agent_entries_text(&obfuscated, &root))
        .intersection(&tokens(&agent_entries_text(&obfuscated, &relay)))
        .filter(|token| token.starts_with("str"))
        .cloned()
        .collect();
    assert!(
        !shared.is_empty(),
        "the root and the relay share no str token"
    );

    // The same graph in clear: the same agents and links, and the marker in both agents.
    let raw = graph_export(&ctx, GRAPH_ROOT, &["--follow-rpc"]).await;
    assert_eq!(raw[0]["obfuscate"], false);
    for document_type in ["agent.oplog-export-agent", "agent.oplog-export-link"] {
        assert_eq!(
            documents_of_type(&raw, document_type),
            documents_of_type(&obfuscated, document_type)
        );
    }
    assert!(agent_entries_text(&raw, &root).contains(MARKER));
    assert!(agent_entries_text(&raw, &relay).contains(MARKER));

    // No identity or graph field holds a component ID, an environment ID or a fingerprint.
    forbidden.retain(|text| text.len() == 36 && text.chars().filter(|c| *c == '-').count() == 4);
    forbidden.extend([
        root_fingerprint.clone(),
        relay_fingerprint.clone(),
        leaf_fingerprint.clone(),
    ]);
    for documents in [&obfuscated, &raw] {
        let mut graph_text = String::new();
        for document in documents {
            if document["$type"] == "agent.oplog-export-agent"
                || document["$type"] == "agent.oplog-export-link"
            {
                graph_text.push_str(&document.to_string());
            }
        }
        let coverage = documents.last().unwrap();
        for field in [
            "followRpc",
            "truncatedAgents",
            "notExported",
            "linksUnknown",
            "notPaired",
        ] {
            graph_text.push_str(&coverage[field].to_string());
        }
        graph_text.push_str(&documents[0]["root"].to_string());
        assert_no_leak(&graph_text, &forbidden, "graph fields");
    }

    // Depth 2 reaches the leaf and pairs the relay's call.
    let deep = graph_export(&ctx, GRAPH_ROOT, &["--obfuscate", "--follow-rpc=2"]).await;
    assert_eq!(
        exported_agents(&deep),
        vec![root.clone(), relay.clone(), leaf.clone()]
    );
    assert_eq!(deep.last().unwrap()["followRpc"]["reached"], 2);
    assert_eq!(
        link(&deep, &relay, &leaf, "rpcInvoke")["pairing"]["kind"],
        "paired"
    );

    // The agent limit cuts the calls after it, each at its call.
    let (fan, _) = identity(&ctx, GRAPH_FAN).await;
    let (one, _) = identity(&ctx, "GraphLeaf(\"one\")").await;
    let limited = graph_export(
        &ctx,
        GRAPH_FAN,
        &["--obfuscate", "--follow-rpc", "--max-agents", "2"],
    )
    .await;
    assert_eq!(exported_agents(&limited), vec![fan.clone(), one]);
    for name in ["two", "three"] {
        let (target, _) = identity(&ctx, &format!("GraphLeaf(\"{name}\")")).await;
        assert_eq!(
            link(&limited, &fan, &target, "rpcInvoke")["notExported"],
            "limit"
        );
    }
    assert_eq!(limited.last().unwrap()["incomplete"], true);

    // The relay's export shows its parent links and follows only its calls down.
    let up = graph_export(&ctx, GRAPH_RELAY, &["--obfuscate", "--follow-rpc"]).await;
    assert_eq!(exported_agents(&up), vec![relay.clone(), leaf.clone()]);
    let parents = links(&up, &relay, &root, "parent");
    assert!(!parents.is_empty());
    assert!(
        parents
            .iter()
            .all(|parent| parent["notExported"] == "notFollowed"),
        "{parents:?}"
    );
    assert_eq!(up.last().unwrap()["incomplete"], false);

    // The text output prints each agent with its label, its links and the marks of the call.
    let root_label = format!("GraphRoot[{root}]");
    let relay_label = format!("GraphRelay[{relay}]");
    let leaf_label = format!("GraphLeaf[{leaf}]");
    let call = link(&deep, &root, &relay, "rpcInvoke")["oplogIndex"]
        .as_u64()
        .unwrap();
    let text = graph_text(&ctx, &["--obfuscate", "--follow-rpc=2"]).await;
    for heading in [
        format!("AGENT {root_label} (depth 0)"),
        format!("AGENT {relay_label} (depth 1)"),
        format!("AGENT {leaf_label} (depth 2)"),
    ] {
        assert_eq!(count_lines(&text, &heading), 1, "{heading} in {text}");
    }
    let paired = format!(
        "link #{call} rpcInvoke → {relay_label}, paired → {relay_label} #{}",
        relay_started[0]
    );
    assert_eq!(count_lines(&text, &paired), 1, "{paired} in {text}");
    let called_as = format!("called as {relay_label} #{}", relay_started[0]);
    assert_eq!(count_lines(&text, &called_as), 2, "{called_as} in {text}");
    let called_by = format!("called by {root_label} #{call}");
    assert_eq!(count_lines(&text, &called_by), 1, "{called_by} in {text}");
    assert!(!text.contains("GraphRelay(\"relay\")"), "{text}");
    assert!(!text.contains(MARKER), "{text}");
    let shallow = graph_text(&ctx, &["--obfuscate", "--follow-rpc"]).await;
    assert_eq!(
        shallow
            .lines()
            .filter(|line| line.contains(&format!("rpcInvoke → {leaf_label}"))
                || line.contains(&format!("rpcInvoke → {leaf}")))
            .filter(|line| line.contains("not exported: depth, not paired: notExported"))
            .count(),
        1,
        "{shallow}"
    );
    let unselected = graph_text(
        &ctx,
        &[
            "--obfuscate",
            "--follow-rpc",
            "--query",
            "no-such-entry-text",
        ],
    )
    .await;
    assert!(
        unselected.contains("callees can be missing"),
        "{unselected}"
    );

    // `--html` writes the page of every agent, obfuscated or in clear.
    let html = ctx.cwd_path_join("graph.html");
    let page = |extra: &[&str]| {
        let mut args = vec![cmd::AGENT, "oplog", GRAPH_ROOT, "--follow-rpc=2"];
        args.extend(extra.iter().copied());
        args.extend(["--html", html.to_str().unwrap()]);
        args.into_iter().map(str::to_string).collect::<Vec<_>>()
    };
    let forbidden = forbidden_texts(&ctx, GRAPH_ROOT).await;
    let mut token_agents = None;
    for keep in [&[][..], &["--keep-scalars"][..]] {
        let mut extra = vec!["--obfuscate"];
        extra.extend(keep);
        let outputs = ctx.cli(page(&extra)).await;
        assert!(outputs.success_or_dump());
        let page_text = fs::read_to_string(&html).unwrap();
        assert!(
            page_text.contains(&format!("<title>Golem oplog · {root_label}</title>")),
            "{keep:?}"
        );
        assert_no_leak(&page_text, &forbidden, &format!("graph page {keep:?}"));
        let document = super::agents::embedded_oplog_viewer_document(&page_text);
        let agents: Vec<&Value> = document["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|agent| &agent["agent"]["agent"])
            .collect();
        assert_eq!(
            agents
                .iter()
                .map(|agent| agent["agentId"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![root.as_str(), relay.as_str(), leaf.as_str()]
        );
        for key in ["agentId", "componentName", "componentId", "entries"] {
            assert!(document.get(key).is_none(), "{key}");
        }
        token_agents = Some(document["agents"].clone());
    }
    let outputs = ctx.cli(page(&[])).await;
    assert!(outputs.success_or_dump());
    let raw_page = fs::read_to_string(&html).unwrap();
    assert!(raw_page.contains(MARKER));
    let raw_agents = super::agents::embedded_oplog_viewer_document(&raw_page)["agents"].clone();
    let graph_of = |agents: &Value| -> Vec<(Value, Value)> {
        agents
            .as_array()
            .unwrap()
            .iter()
            .map(|agent| (agent["agent"].clone(), agent["links"].clone()))
            .collect()
    };
    assert_eq!(graph_of(&raw_agents), graph_of(&token_agents.unwrap()));

    // `--serve` refuses `--follow-rpc` before it reads or serves.
    let outputs = ctx
        .cli([
            cmd::AGENT,
            "oplog",
            GRAPH_ROOT,
            "--follow-rpc",
            "--serve",
            "--no-open",
        ])
        .await;
    assert!(!outputs.success());
    assert!(
        outputs.stderr_text().contains(
            "`--serve` does not support `--follow-rpc`. Use `--html FILE` to view a graph export."
        ),
        "{}",
        outputs.stderr_text()
    );
    assert!(!outputs.stdout_text().contains("Serving"));

    // A relay that was deleted and created again is not the one that the root reached.
    let outputs = ctx
        .cli([flag::YES, cmd::AGENT, "delete", GRAPH_RELAY])
        .await;
    assert!(outputs.success_or_dump());
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            GRAPH_RELAY,
            "relay",
            "\"again\"",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let (recreated, recreated_fingerprint) = identity(&ctx, GRAPH_RELAY).await;
    assert_eq!(recreated, relay);
    assert_ne!(recreated_fingerprint, relay_fingerprint);
    let replaced = graph_export(&ctx, GRAPH_ROOT, &["--obfuscate", "--follow-rpc"]).await;
    assert_eq!(exported_agents(&replaced), vec![root.clone()]);
    assert!(
        link(&replaced, &root, &relay, "rpcCreate")
            .get("notExported")
            .is_none()
    );
    let invoke = link(&replaced, &root, &relay, "rpcInvoke");
    assert_eq!(invoke["notExported"], "replaced");
    assert_eq!(
        invoke["pairing"],
        serde_json::json!({"kind": "notPaired", "reason": "notExported"})
    );
}

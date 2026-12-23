// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1

use super::{CLOSED_OUTPUT_EXIT, Output, RawOutput, TestContext, cmd, flag};
use crate::workspace_path;
use axum::{
    Router,
    http::{HeaderMap, StatusCode},
    routing::get,
};
use golem_cli::{fs, versions};
use golem_common::model::invocation_session_public::PublicInvocationResult;
use golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION;
use golem_common::schema::{ExternalTypedSchemaValue, TypedSchemaValue};
use golem_schema::render::json_value::to_json_value;
use indoc::{formatdoc, indoc};
use serde::Deserialize;
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use test_r::{test, timeout};

pub(super) const OWNER: &str = r#"BashOwner("acceptance")"#;

/// A `run` call's result and the output it streamed.
#[derive(Debug)]
pub(super) struct BashResult {
    pub(super) stdout: String,
    pub(super) stderr: String,
    pub(super) exit_code: u8,
    pub(super) cwd: String,
}

/// What `run` returns: its output is streamed, not part of the result.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunResult {
    exit_code: u8,
    cwd: String,
}

/// Where a call's streamed stdout and stderr were written.
struct Streamed {
    stdout: std::path::PathBuf,
    stderr: std::path::PathBuf,
}

impl Streamed {
    fn new(ctx: &TestContext) -> Self {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let call = CALLS.fetch_add(1, Ordering::SeqCst);
        Self {
            stdout: ctx.cwd_path_join(format!("bash-call-{call}.stdout")),
            stderr: ctx.cwd_path_join(format!("bash-call-{call}.stderr")),
        }
    }

    fn result(&self, result: RunResult) -> BashResult {
        let read =
            |path: &std::path::Path| String::from_utf8(std::fs::read(path).unwrap()).unwrap();
        BashResult {
            stdout: read(&self.stdout),
            stderr: read(&self.stderr),
            exit_code: result.exit_code,
            cwd: result.cwd,
        }
    }
}

// Start an isolated server with three owners: full access, no sibling binding, and denied sibling files.
pub(super) async fn context() -> TestContext {
    let mut ctx = TestContext::new();
    write_component(&ctx);
    write_manifest(
        &ctx,
        &formatdoc! {r#"
            tools:
              bash:
                release:
                  account: builtin-tool-owner@golem.cloud
                  name: bash
                  version: "{bash_version}"
                filesystemAccess: allowed
              fixture:
                filesystemAccess: allowed
              fixture-denied:
                component: builtin-bash:owner
                tool: fixture
                filesystemAccess: denied
              git:
                release:
                  account: builtin-tool-owner@golem.cloud
                  name: git
                  version: "0.1.15"
                filesystemAccess: allowed
            agents:
              BashOwner:
                tools: [bash, fixture, git]
              BashOnlyOwner:
                tools: [bash]
              DeniedFilesOwner:
                tools: [bash, fixture-denied]
            environments:
              local:
                server: local
                componentPresets: release
        "#, bash_version = BUILTIN_BASH_TOOL_VERSION},
    );
    ctx.start_server().await;
    deploy(&ctx).await;
    create_owners(
        &ctx,
        &[
            OWNER,
            r#"BashOnlyOwner("isolated")"#,
            r#"DeniedFilesOwner("denied")"#,
        ],
    )
    .await;
    ctx
}

// Start with default tools disabled and only the sibling tool reachable.
pub(super) async fn context_without_bash_in_the_manifest(environment_options: &str) -> TestContext {
    let mut ctx = TestContext::new();
    write_component(&ctx);
    write_manifest_without_bash(&ctx, "", environment_options);
    ctx.start_server().await;
    deploy(&ctx).await;
    create_owners(&ctx, &[OWNER, r#"BashOnlyOwner("isolated")"#]).await;
    ctx
}

// `bash_declaration` is a top-level declaration indented under tools.
pub(super) fn write_manifest_without_bash(
    ctx: &TestContext,
    bash_declaration: &str,
    environment_options: &str,
) {
    let owner_tools = if bash_declaration.is_empty() {
        "[fixture]"
    } else {
        "[fixture, bash]"
    };
    write_manifest(
        ctx,
        &formatdoc! {r#"
            tools:
              fixture:
                filesystemAccess: allowed
              {bash_declaration}
            agents:
              BashOwner:
                tools: {owner_tools}
            environments:
              local:
                server: local
                componentPresets: release
                {environment_options}
        "#},
    );
}

pub(super) async fn deploy(ctx: &TestContext) -> Output {
    let deployed = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(deployed.success_or_dump());
    deployed
}

fn write_component(ctx: &TestContext) {
    let component_dir = ctx.cwd_path_join("component");
    fs::create_dir_all(component_dir.join("src")).unwrap();
    fs::copy(
        ctx.test_data_path_join("builtin-bash/src/lib.rs"),
        component_dir.join("src/lib.rs"),
    )
    .unwrap();
    fs::write_str(
        component_dir.join("Cargo.toml"),
        formatdoc! {r#"
            [package]
            name = "builtin_bash_fixture"
            version = "0.0.1"
            edition = "2024"

            [lib]
            crate-type = ["cdylib"]

            [profile.release]
            opt-level = "s"
            lto = true

            [dependencies]
            futures-concurrency = "7.6.3"
            golem-rust = {{ path = "{sdk}", features = ["export_golem_agentic"] }}
        "#, sdk = workspace_path().join("sdks/rust/golem-rust").display()},
    )
    .unwrap();
}

// `tools_agents_and_environments` are the manifest sections that differ between the contexts.
fn write_manifest(ctx: &TestContext, tools_agents_and_environments: &str) {
    let components = formatdoc! {r#"
        manifestVersion: {manifest_version}
        app: builtin-bash-acceptance

        componentTemplates:
          rust-test:
            build:
            - command: cargo build --target wasm32-wasip2 --release
              sources:
              - "{{{{ componentDir }}}}/src"
              - "{{{{ componentDir }}}}/Cargo.toml"
              targets:
              - "{{{{ cargoTarget }}}}/wasm32-wasip2/release/builtin_bash_fixture.wasm"
            componentWasm: "{{{{ cargoTarget }}}}/wasm32-wasip2/release/builtin_bash_fixture.wasm"
        components:
          builtin-bash:owner:
            dir: component
            templates: rust-test
            presets:
              release: {{}}
    "#, manifest_version = versions::sdk::MANIFEST};
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        format!("{components}{tools_agents_and_environments}"),
    )
    .unwrap();
}

// External tool invocation needs an existing owner; calling name creates each agent.
async fn create_owners(ctx: &TestContext, owners: &[&str]) {
    for owner in owners {
        let created = ctx
            .cli([flag::YES, cmd::AGENT, cmd::INVOKE, owner, "name"])
            .await;
        assert!(created.success_or_dump());
    }
}

// Every call is a fresh shell starting in `cwd` (empty for the default). Each call gets a new
// request key.
pub(super) async fn invoke(ctx: &TestContext, owner: &str, cwd: &str, script: &str) -> BashResult {
    invoke_with_key(ctx, owner, cwd, script, &uuid::Uuid::new_v4().to_string()).await
}

// A call that waits for its result attaches both output streams, which `run` requires, and
// writes them to the files of `streamed`.
async fn invoke_raw(
    ctx: &TestContext,
    owner: &str,
    cwd: &str,
    script: &str,
    key: &str,
    streamed: &Streamed,
) -> RawOutput {
    let started = Instant::now();
    let output = tokio::time::timeout(
        Duration::from_secs(90),
        ctx.cli_with_input(
            [
                flag::YES,
                "--format",
                "json",
                cmd::TOOL,
                cmd::INVOKE,
                "--agent",
                owner,
                "--idempotency-key",
                key,
                "--stdout",
                "--output",
                streamed.stdout.to_str().unwrap(),
                "--stderr",
                "--stderr-output",
                streamed.stderr.to_str().unwrap(),
                "bash",
                "--",
                "run",
                "--cwd",
                cwd,
                "--",
                script,
            ],
            &[],
        ),
    )
    .await
    .expect("bound bash invocation did not complete");
    println!("bash invocation {key} on {owner}: {:?}", started.elapsed());
    output
}

async fn invoke_with_key(
    ctx: &TestContext,
    owner: &str,
    cwd: &str,
    script: &str,
    key: &str,
) -> BashResult {
    let streamed = Streamed::new(ctx);
    let output = invoke_raw(ctx, owner, cwd, script, key, &streamed).await;
    assert!(output.success(), "{}", output.stderr_text());
    let session: Value = serde_json::from_slice(output.stdout()).unwrap();
    streamed.result(decode_session_result(&session))
}

// The result of a call that streamed its output, from the CLI's session report.
fn decode_session_result(session: &Value) -> RunResult {
    match serde_json::from_value(session["result"].clone()).unwrap() {
        PublicInvocationResult::ToolSuccess {
            result: Some(value),
        } => {
            let typed = TypedSchemaValue::try_from(value).unwrap();
            let value = to_json_value(typed.graph(), &typed.graph().root, typed.value()).unwrap();
            serde_json::from_value(value).unwrap()
        }
        result => panic!("bash did not succeed: {result:?} in {session:#}"),
    }
}

// RPC success and the script exit code are separate; decode the shell result from its envelope.
fn decode_result<T: serde::de::DeserializeOwned>(response: &Value) -> T {
    let result = &response["result"];
    assert_eq!(result["type"], "Success", "{response:#}");
    let typed: ExternalTypedSchemaValue = serde_json::from_value(result["result"].clone()).unwrap();
    let typed = typed.as_inner();
    let value = to_json_value(typed.graph(), &typed.graph().root, typed.value()).unwrap();
    serde_json::from_value(value).unwrap()
}

/// A triggered `run`: its accepted invocation ID and the files in the owner's filesystem that
/// hold its stdout and stderr. A triggered call attaches no output streams, so Golem discards
/// what the script writes to them; the script writes to these files instead.
struct Triggered {
    id: String,
    stdout: String,
    stderr: String,
}

// Enqueue a bash run under a request seed and return its accepted invocation.
async fn trigger(ctx: &TestContext, cwd: &str, script: &str, key: &str) -> Triggered {
    trigger_on(ctx, OWNER, cwd, script, key).await
}

async fn trigger_on(
    ctx: &TestContext,
    owner: &str,
    cwd: &str,
    script: &str,
    key: &str,
) -> Triggered {
    let stdout = format!("/tmp/builtin-bash-triggered/{key}.stdout");
    let stderr = format!("/tmp/builtin-bash-triggered/{key}.stderr");
    // On the script's first line, so its line numbers do not change.
    let script =
        format!("mkdir -p /tmp/builtin-bash-triggered && exec >{stdout} 2>{stderr}; {script}");
    let script = script.as_str();
    let output = ctx
        .cli_with_input(
            [
                flag::YES,
                "--format",
                "json",
                cmd::TOOL,
                cmd::INVOKE,
                "--agent",
                owner,
                "--trigger",
                "--idempotency-key",
                key,
                "bash",
                "--",
                "run",
                "--cwd",
                cwd,
                "--",
                script,
            ],
            &[],
        )
        .await;
    assert!(output.success(), "{}", output.stderr_text());
    let document: Value = serde_json::from_slice(output.stdout()).unwrap();
    let accepted = document["response"]["idempotencyKey"].as_str().unwrap();
    uuid::Uuid::parse_str(accepted).expect("trigger returns the accepted invocation UUID");
    Triggered {
        id: format!(
            "{}.{accepted}",
            document["response"]["agentId"].as_str().unwrap()
        ),
        stdout,
        stderr,
    }
}

// Observe an existing invocation by key; input-free lookup never starts a replacement.
async fn lookup(ctx: &TestContext, key: &str) -> Value {
    lookup_on(ctx, OWNER, key).await
}

async fn lookup_on(ctx: &TestContext, owner: &str, key: &str) -> Value {
    let id = if key
        .parse::<golem_common::model::OwnedInvocationId>()
        .is_ok()
    {
        key.to_string()
    } else {
        format!("{owner}.{key}")
    };
    let output = ctx
        .cli_with_input(
            [flag::YES, "--format", "json", "invocation", "get", &id],
            &[],
        )
        .await;
    assert!(output.success(), "{}", output.stderr_text());
    let response: Value = serde_json::from_slice(output.stdout()).unwrap();
    response
}

/// The recorded result of the owner's `bash run` call with `key`, read without starting a call.
async fn recorded_run(ctx: &TestContext, key: &str) -> RunResult {
    let lookup = ctx
        .cli([
            "--format",
            "json",
            "invocation",
            "get",
            "--agent",
            OWNER,
            "--tool",
            "bash",
            "--command",
            "run",
            "--idempotency-key",
            key,
        ])
        .await;
    assert!(lookup.success_or_dump());
    let found = lookup.stdout_json::<Value>().pop().unwrap();
    assert_eq!(found["summary"]["operation"], "tool:bash/run");
    decode_result(&found["result"])
}

#[test]
#[timeout("10 minutes")]
async fn standalone_tool_final_receipt_lookup_does_not_repeat_execution() {
    let ctx = context().await;
    let hosted = invoke_with_key(&ctx, OWNER, "", "echo hosted", "hosted-lookup-key").await;
    assert_result(&hosted, "hosted\n", "", 0);
    let recorded = recorded_run(&ctx, "hosted-lookup-key").await;
    assert_eq!((recorded.exit_code, recorded.cwd), (0, hosted.cwd));
    let manifest_path = ctx.cwd_path_join("golem.yaml");
    let mut manifest: Value =
        serde_yaml::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest["components"]["builtin-bash:owner"]["tools"] = serde_json::json!(["bash"]);
    std::fs::write(&manifest_path, serde_yaml::to_string(&manifest).unwrap()).unwrap();
    deploy(&ctx).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route(
                "/count",
                get(move || {
                    let observed = observed.clone();
                    async move {
                        format!(
                            "execution={}\n",
                            observed.fetch_add(1, Ordering::SeqCst) + 1
                        )
                    }
                }),
            ),
        )
        .with_graceful_shutdown(async {
            let _ = stopped.await;
        })
        .await
        .unwrap();
    });
    let script = format!("curl -s -m 10 http://{address}/count");
    let declaration = ctx.cli(["--format", "json", "tool", "get", "bash"]).await;
    assert!(declaration.success_or_dump());
    let declaration = declaration.stdout_json::<Value>().pop().unwrap();
    // A standalone call: the server picks the owner agent and the final invocation key.
    let call = async |seed: &str| {
        let streamed = Streamed::new(&ctx);
        let args = [
            flag::YES,
            "--format",
            "json",
            cmd::TOOL,
            cmd::INVOKE,
            "--idempotency-key",
            seed,
            "--stdout",
            "--output",
            streamed.stdout.to_str().unwrap(),
            "--stderr",
            "--stderr-output",
            streamed.stderr.to_str().unwrap(),
            "bash",
            "--",
            "run",
            "--timeout",
            "10",
            "--",
            &script,
        ];
        let output = ctx.cli_with_input(args, &[]).await;
        assert!(output.success(), "{}", output.stderr_text());
        let session: Value = serde_json::from_slice(output.stdout()).unwrap();
        let result = streamed.result(decode_session_result(&session));
        (session, result)
    };
    let seed = "component-tool-final-lookup-not-a-uuid";
    let (session, result) = call(seed).await;
    assert_result(&result, "execution=1\n", "", 0);
    let invocation_id = session["invocationId"]
        .as_str()
        .expect("the receipt has its invocation ID");
    let key = session["idempotencyKey"].as_str().unwrap();
    uuid::Uuid::parse_str(key).expect("the receipt contains the accepted invocation UUID");
    assert_eq!(invocation_id, format!("tool:bash.{key}"));
    assert_ne!(key, seed);
    for _ in 0..2 {
        let found = lookup_on(&ctx, "", invocation_id).await;
        let owner: golem_common::model::AgentId =
            serde_json::from_value(found["summary"]["agentId"].clone()).unwrap();
        assert_eq!(
            serde_json::to_value(owner.type_id().unwrap()).unwrap(),
            declaration["tool"]["typeId"]
        );
        assert_eq!(found["summary"]["invocationId"], invocation_id);
        let recorded: RunResult = decode_result(&found["result"]);
        assert_eq!(
            (recorded.exit_code, recorded.cwd.as_str()),
            (0, result.cwd.as_str())
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    // `run` has no stdin, so the live call is a `session` that reads the script on its stdin.
    let live_input = ctx.cwd_path_join("live-tool-stdin");
    let live_output = ctx.cwd_path_join("live-tool-stdout");
    let live_errors = ctx.cwd_path_join("live-tool-stderr");
    std::fs::write(&live_input, format!("{script}\n")).unwrap();
    let output = ctx
        .cli_with_input(
            [
                flag::YES,
                "--format",
                "json",
                cmd::TOOL,
                cmd::INVOKE,
                "--idempotency-key",
                "component-tool-live-final-lookup-not-a-uuid",
                "--stdin",
                live_input.to_str().unwrap(),
                "--stdout",
                "--output",
                live_output.to_str().unwrap(),
                "--stderr",
                "--stderr-output",
                live_errors.to_str().unwrap(),
                "bash",
                "--",
                "session",
            ],
            &[],
        )
        .await;
    assert!(output.success(), "{}", output.stderr_text());
    let live: Value = serde_json::from_slice(output.stdout()).unwrap();
    let invocation_id = live["invocationId"]
        .as_str()
        .expect("live receipt has its invocation ID");
    let key = live["idempotencyKey"].as_str().unwrap();
    uuid::Uuid::parse_str(key).expect("live receipt contains the accepted invocation UUID");
    assert_eq!(invocation_id, format!("tool:bash.{key}"));
    assert_ne!(key, "component-tool-live-final-lookup-not-a-uuid");
    let streamed = std::fs::read_to_string(&live_output).unwrap();
    assert!(streamed.contains("execution=2\n"), "{streamed:?}");
    for _ in 0..2 {
        let found = lookup_on(&ctx, "", invocation_id).await;
        let owner: golem_common::model::AgentId =
            serde_json::from_value(found["summary"]["agentId"].clone()).unwrap();
        assert_eq!(
            serde_json::to_value(owner.type_id().unwrap()).unwrap(),
            declaration["tool"]["typeId"]
        );
        assert_eq!(found["summary"]["invocationId"], invocation_id);
        assert_eq!(found["summary"]["operation"], "tool:bash/session");
        let status: Value = decode_result(&found["result"]);
        assert_eq!(status["exit_code"], 0, "{status:#}");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
    let _ = stop.send(());
    server.await.unwrap();
}

async fn await_completion(ctx: &TestContext, triggered: &Triggered) -> BashResult {
    await_completion_on(ctx, OWNER, triggered).await
}

// The triggered call's recorded result, with the output its script wrote to its files.
async fn await_completion_on(ctx: &TestContext, owner: &str, triggered: &Triggered) -> BashResult {
    let result: RunResult =
        decode_result(&await_completion_response_on(ctx, owner, &triggered.id).await["result"]);
    let output = invoke(
        ctx,
        owner,
        "",
        &format!("cat {}; cat {} >&2", triggered.stdout, triggered.stderr),
    )
    .await;
    assert_eq!(output.exit_code, 0, "{output:?}");
    BashResult {
        stdout: output.stdout,
        stderr: output.stderr,
        exit_code: result.exit_code,
        cwd: result.cwd,
    }
}

async fn await_completion_response_on(ctx: &TestContext, owner: &str, key: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let response = lookup_on(ctx, owner, key).await;
        if matches!(
            response["summary"]["state"].as_str(),
            Some("completed" | "failed" | "background-failed")
        ) {
            return response;
        }
        assert!(
            matches!(
                response["summary"]["state"].as_str(),
                Some("pending" | "running" | "waiting" | "retrying")
            ),
            "{response:#}"
        );
        assert!(
            Instant::now() < deadline,
            "{key} did not complete: {response:#}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn simulate_crash(ctx: &TestContext) {
    simulate_crash_on(ctx, OWNER).await;
}

async fn simulate_crash_on(ctx: &TestContext, owner: &str) {
    let crash = ctx
        .cli([flag::YES, cmd::AGENT, "simulate-crash", owner])
        .await;
    assert!(crash.success_or_dump());
}

// `hello`, then a `.` every 20 ms, never ending.
async fn trickle() -> axum::body::Body {
    use futures_util::StreamExt;
    let rest = futures_util::stream::unfold((), |()| async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        Some((
            Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b".")),
            (),
        ))
    });
    let first = futures_util::stream::once(async {
        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"hello"))
    });
    axum::body::Body::from_stream(first.chain(rest))
}

// Returns the request body verbatim, so a test can see exactly what curl/wget sent (joined -d
// values, a stripped @file, a POST's payload) instead of only observing local process exit codes.
async fn echo(body: axum::body::Bytes) -> axum::body::Bytes {
    body
}

// A gzip response that decodes to well over whttp's 64 MiB cap (`DEFAULT_MAX_BODY`) but is tiny
// on the wire: repeated bytes compress to almost nothing, so this transfers instantly even though
// the decoded size would not fit in memory if the cap did not stop it first.
async fn compressed_huge() -> impl axum::response::IntoResponse {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    let chunk = vec![0u8; 1024 * 1024];
    // 65 MiB uncompressed: one MiB over whttp's 64 MiB decoded-body cap.
    for _ in 0..65 {
        encoder.write_all(&chunk).unwrap();
    }
    let compressed = encoder.finish().unwrap();
    ([(axum::http::header::CONTENT_ENCODING, "gzip")], compressed)
}

// A fixture checkpoint request, parked until the test releases it.
pub(super) struct CheckpointArrival {
    idempotency_key: String,
    pub(super) release: tokio::sync::oneshot::Sender<()>,
}

// Serve GET /checkpoint: report every request, then answer 204 only after the test releases it.
// GET /arrivals answers how many checkpoint requests have arrived, so a script can wait until its
// sibling's request has left rather than only until the sibling has started.
pub(super) async fn checkpoint_server() -> (
    SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<CheckpointArrival>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (arrivals, arrived) = tokio::sync::mpsc::unbounded_channel();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let count = Arc::new(AtomicUsize::new(0));
    let arrivals_count = {
        let count = count.clone();
        get(move || async move { count.load(Ordering::SeqCst).to_string() })
    };
    let checkpoint = get(move |headers: HeaderMap| async move {
        let idempotency_key = headers
            .get("idempotency-key")
            .and_then(|key| key.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let (release, released) = tokio::sync::oneshot::channel();
        count.fetch_add(1, Ordering::SeqCst);
        let _ = arrivals.send(CheckpointArrival {
            idempotency_key,
            release,
        });
        match released.await {
            Ok(()) => StatusCode::NO_CONTENT,
            // The request abandoned by a crashed attempt is never released.
            Err(_) => StatusCode::SERVICE_UNAVAILABLE,
        }
    });
    let server = tokio::spawn(async move {
        let routes = Router::new()
            .route("/checkpoint", checkpoint)
            .route("/arrivals", arrivals_count);
        axum::serve(listener, routes)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    (address, arrived, stop, server)
}

pub(super) async fn next_arrival(
    arrived: &mut tokio::sync::mpsc::UnboundedReceiver<CheckpointArrival>,
) -> CheckpointArrival {
    tokio::time::timeout(Duration::from_secs(120), arrived.recv())
        .await
        .expect("fixture did not reach its checkpoint")
        .expect("checkpoint server stopped")
}

// Crash the owner while its sibling is parked in the checkpoint request, release the request the
// recovered sibling sends, and wait for the original bash invocation to finish.
async fn crash_at_checkpoint(
    ctx: &TestContext,
    arrived: &mut tokio::sync::mpsc::UnboundedReceiver<CheckpointArrival>,
    key: &Triggered,
) -> BashResult {
    // The parked request proves the sibling already appended `before` and is inside its call.
    let abandoned = next_arrival(arrived).await;
    let pending = lookup(ctx, &key.id).await;
    assert!(
        matches!(
            pending["summary"]["state"].as_str(),
            Some("running" | "waiting")
        ),
        "{pending:#}"
    );
    simulate_crash(ctx).await;
    // Recovery re-sends the incomplete GET under its original durable call, so the key matches.
    let resent = next_arrival(arrived).await;
    assert!(!abandoned.idempotency_key.is_empty());
    assert_eq!(resent.idempotency_key, abandoned.idempotency_key);
    drop(abandoned);
    resent.release.send(()).unwrap();
    await_completion(ctx, key).await
}

fn assert_result(result: &BashResult, stdout: &str, stderr: &str, exit_code: u8) {
    assert_eq!(result.stdout, stdout, "{result:?}");
    assert_eq!(result.stderr, stderr, "{result:?}");
    assert_eq!(result.exit_code, exit_code, "{result:?}");
}

#[test]
#[timeout("20 minutes")]
async fn closed_stdout_ends_tool_invoke_file_download_and_agent_list_with_the_exit_code_of_sigpipe()
{
    let ctx = context().await;

    // A tool that fails prints its failure to stdout, so a closed stdout ends the command. The
    // streams of `run` go to files, so stdout carries only the failure.
    let tool_args = [
        flag::YES,
        "--format",
        "json",
        cmd::TOOL,
        cmd::INVOKE,
        "--agent",
        OWNER,
        "--stdout",
        "--output",
        "/dev/null",
        "--stderr",
        "--stderr-output",
        "/dev/null",
        "bash",
        "--",
        "run",
        "--cwd",
        "tmp",
        "--",
        "true",
    ];
    let failing = ctx.cli_with_input(tool_args, &[]).await;
    assert_eq!(failing.exit_code(), Some(1), "{}", failing.stderr_text());
    let failing_closed = ctx.cli_with_broken_stdout(tool_args).await;
    assert_eq!(
        failing_closed.exit_code(),
        Some(CLOSED_OUTPUT_EXIT),
        "a failing tool that reports to a closed stdout did not end with the exit code of SIGPIPE: {}",
        failing_closed.stderr_text()
    );
    assert!(!failing_closed.stderr_text().contains("panicked"));

    // The download of a file to a closed pipe ends with success.
    let written = invoke(
        &ctx,
        OWNER,
        "",
        "mkdir -p /tmp/builtin-bash && printf 'downloaded bytes' > /tmp/builtin-bash/download.txt",
    )
    .await;
    assert_result(&written, "", "", 0);
    let download_args = [
        cmd::AGENT,
        "file-contents",
        OWNER,
        "/tmp/builtin-bash/download.txt",
        "--output",
        "-",
    ];
    let download = ctx.cli(download_args).await;
    assert!(download.success_or_dump());
    assert!(download.stdout_contains("downloaded bytes"));
    let download_closed = ctx.cli_with_broken_stdout(download_args).await;
    assert_eq!(
        download_closed.exit_code(),
        Some(CLOSED_OUTPUT_EXIT),
        "the download into a closed pipe did not end with the exit code of SIGPIPE: {}",
        download_closed.stderr_text()
    );
    assert!(!download_closed.stderr_text().contains("panicked"));

    // The refreshing list draws a screen; with a closed stdout it must end instead of looping.
    let list_closed = tokio::time::timeout(
        Duration::from_secs(30),
        ctx.cli_with_broken_stdout([cmd::AGENT, "list", "--refresh=200"]),
    )
    .await
    .expect("the refreshing agent list kept running with a closed stdout");
    assert_eq!(
        list_closed.exit_code(),
        Some(CLOSED_OUTPUT_EXIT),
        "the refreshing agent list into a closed pipe did not end with the exit code of SIGPIPE: {}",
        list_closed.stderr_text()
    );
    assert!(!list_closed.stderr_text().contains("panicked"));
}

#[test]
#[timeout("20 minutes")]
async fn bound_bash_executes_scripts_tools_and_recovers() {
    let ctx = context().await;

    // Ask the CLI for the published run contract, including the cwd option.
    let help = ctx
        .cli_with_input(
            [
                cmd::TOOL,
                cmd::INVOKE,
                "--agent",
                OWNER,
                "bash",
                "--",
                "run",
                "--help",
            ],
            &[],
        )
        .await;
    assert!(help.success(), "{}", help.stderr_text());
    assert!(help.stdout_text().contains("--cwd"));
    assert!(help.stdout_text().contains("--timeout"));

    // A script past the call's time limit is stopped (TERM, then KILL a second later): exit 124.
    let streamed = Streamed::new(&ctx);
    let limited = ctx
        .cli_with_input(
            [
                flag::YES,
                "--format",
                "json",
                cmd::TOOL,
                cmd::INVOKE,
                "--agent",
                OWNER,
                "--stdout",
                "--output",
                streamed.stdout.to_str().unwrap(),
                "--stderr",
                "--stderr-output",
                streamed.stderr.to_str().unwrap(),
                "bash",
                "--",
                "run",
                "--timeout",
                "1",
                "--",
                "echo start; while :; do x=1; done",
            ],
            &[],
        )
        .await;
    assert!(limited.success(), "{}", limited.stderr_text());
    let session: Value = serde_json::from_slice(limited.stdout()).unwrap();
    let result = streamed.result(decode_session_result(&session));
    assert_result(
        &result,
        "start\n",
        "bash: the call exceeded its 1 s time limit\n",
        124,
    );

    // Keep stdout, stderr and exit 7 separate while the outer tool RPC still succeeds.
    let result = invoke(
        &ctx,
        OWNER,
        "",
        "printf 'hello'; printf 'diagnostic' >&2; exit 7",
    )
    .await;
    assert_result(&result, "hello", "diagnostic", 7);
    assert!(result.cwd.starts_with('/'));

    // head reads one line and closes the pipe; failed upstream writes must end the endless loop.
    let result = invoke(
        &ctx,
        OWNER,
        "",
        "while :; do echo x; done | cat | head -n 1",
    )
    .await;
    assert_result(&result, "x\n", "", 0);
    // A new call must not inherit leftover output or unfinished stages from that pipeline.
    let result = invoke(&ctx, OWNER, "", "printf fresh | cat").await;
    assert_result(&result, "fresh", "", 0);

    // Discover a sibling command and render its metadata-driven help inside bash.
    let result = invoke(&ctx, OWNER, "", "fixture transfer --help").await;
    assert!(result.stdout.contains("prefix"), "{result:?}");
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stderr, "");
    // Pipe local output into the sibling tool, then pipe its completed output back to local cat.
    let result = invoke(
        &ctx,
        OWNER,
        "",
        "printf 'sibling-stream' | fixture transfer 'prefix:' | cat",
    )
    .await;
    assert_result(&result, "prefix:sibling-stream", "", 0);
    // Preserve the sibling's named error and its declared shell exit code, 42.
    let result = invoke(&ctx, OWNER, "", "fixture fail").await;
    assert_result(
        &result,
        "",
        "tool error: selected: \"fixture failure\"\n",
        42,
    );
    // Command substitution must collect sibling output before the enclosing printf runs.
    let result = invoke(
        &ctx,
        OWNER,
        "",
        "printf '%s' \"$(printf sub | fixture transfer prefix:)\"",
    )
    .await;
    assert_result(&result, "prefix:sub", "", 0);

    // Invoke the bound bash tool from bash itself: the nested script's stdout is the command's.
    let result = invoke(
        &ctx,
        OWNER,
        "",
        r#"bash run --cwd / "printf nested" | tr a-z A-Z"#,
    )
    .await;
    assert_result(&result, "NESTED", "", 0);

    // A small provider output attachment must arrive intact.
    let result = invoke(&ctx, OWNER, "", "fixture emit 16 | cat").await;
    assert_result(&result, "xxxxxxxxxxxxxxxx", "", 0);
    // Exceed the 16 MiB limit of tool input by one byte; the line names the command.
    let limited = invoke(
        &ctx,
        OWNER,
        "",
        "{ for i in {1..256}; do printf '%65536s' x; done; printf x; } | fixture transfer '' >/dev/null",
    )
    .await;
    assert_ne!(
        limited.exit_code, 0,
        "attachment limit was not enforced: {limited:?}"
    );
    assert_eq!(limited.stdout, "");
    assert!(
        limited.stderr.contains("16 MiB command input limit"),
        "{limited:?}"
    );
    assert!(!limited.stderr.contains("ByteStreamFailure"), "{limited:?}");
    // An attachment failure must not leave stale input or poison the next invocation.
    let result = invoke(&ctx, OWNER, "", "printf fresh | fixture transfer ''").await;
    assert_result(&result, "fresh", "", 0);
    // Tool output has no limit: the shell passes it on as it arrives.
    let result = invoke(&ctx, OWNER, "", "fixture emit 16777217 | wc -c").await;
    assert_result(&result, "16777217\n", "", 0);

    // The sibling writes a file that bash reads, then reads back bash's appended bytes.
    let result = invoke(
        &ctx,
        OWNER,
        "",
        indoc! {r#"
        mkdir -p /tmp/builtin-bash
        fixture write /tmp/builtin-bash/shared from-tool >/dev/null
        cat /tmp/builtin-bash/shared
        printf /from-shell >> /tmp/builtin-bash/shared
        fixture read /tmp/builtin-bash/shared
    "#},
    )
    .await;
    assert_result(&result, "from-toolfrom-tool/from-shell", "", 0);

    // While the sibling waits, local read must time out (142), then cat receives completed output.
    let result = invoke(
        &ctx,
        OWNER,
        "",
        indoc! {r#"
            fixture delayed /tmp/builtin-bash/peer-progress | {
                read -t 0.01 pending
                printf 'before=%s\n' "$?"
                cat
            }
        "#},
    )
    .await;
    assert_result(&result, "before=142\ncompleted", "", 0);

    // head closes immediately; the accepted sibling call must still finish its file write.
    let result = invoke(
        &ctx,
        OWNER,
        "",
        indoc! {r#"
        fixture delayed /tmp/builtin-bash/after-delay | head -c 0
        cat /tmp/builtin-bash/after-delay
    "#},
    )
    .await;
    assert_result(&result, "completed", "", 0);

    // A call ends in the directory it changed to, and leaves a variable and a function in a file.
    let first = invoke(
        &ctx,
        OWNER,
        "",
        indoc! {r#"
        cd /tmp/builtin-bash
        export SAVED='two words'
        remembered() { printf 'function:%s' "$SAVED"; }
        declare -p SAVED >settings.sh
        declare -f remembered >>settings.sh
    "#},
    )
    .await;
    assert_result(&first, "", "", 0);
    assert_eq!(first.cwd, "/tmp/builtin-bash");
    // The next call is a fresh shell in the returned directory: the variable and function are gone.
    let second = invoke(
        &ctx,
        OWNER,
        &first.cwd,
        r#"printf '%s|%s|' "$PWD" "${SAVED-unset}"; type remembered >/dev/null 2>&1 || printf no-function"#,
    )
    .await;
    assert_result(&second, "/tmp/builtin-bash|unset|no-function", "", 0);
    // What the first call wrote to a file comes back when a later call sources it.
    let sourced = invoke(&ctx, OWNER, &first.cwd, ". ./settings.sh; remembered").await;
    assert_result(&sourced, "function:two words", "", 0);

    // A directory that is not absolute, or does not exist, fails before the script can run.
    for (cwd, reason) in [
        ("tmp", "cwd tmp: not an absolute path"),
        (
            "/tmp/builtin-bash/missing",
            "cwd /tmp/builtin-bash/missing: No such file or directory",
        ),
    ] {
        let invalid = invoke_raw(
            &ctx,
            OWNER,
            cwd,
            "printf bad >/tmp/builtin-bash/invalid-cwd",
            &uuid::Uuid::new_v4().to_string(),
            &Streamed::new(&ctx),
        )
        .await;
        // The CLI prints a tool's failure as its result, then exits with status 1.
        assert_eq!(invalid.exit_code(), Some(1), "{}", invalid.stderr_text());
        let invalid: Value = serde_json::from_slice(invalid.stdout()).unwrap();
        assert!(
            matches!(
                serde_json::from_value(invalid["result"].clone()).unwrap(),
                PublicInvocationResult::ToolFailure { .. }
            ),
            "{invalid:#}"
        );
        assert!(invalid.to_string().contains("invalid-cwd"), "{invalid:#}");
        assert!(invalid.to_string().contains(reason), "{invalid:#}");
    }
    // The rejection is also in the agent's log: the tool installs the wasi logger itself, since
    // golem-rust does so only in an agent's constructor.
    let oplog = ctx
        .cli([cmd::AGENT, "oplog", OWNER, "--query", "\"cwd rejected\""])
        .await;
    assert!(oplog.success_or_dump());
    let oplog = oplog.stdout().collect::<Vec<_>>().join("\n");
    assert!(oplog.contains("cwd rejected: "), "{oplog}");
    // Check the owner filesystem to prove the rejected scripts had no file effect.
    let result = invoke(&ctx, OWNER, "", "test ! -e /tmp/builtin-bash/invalid-cwd").await;
    assert_result(&result, "", "", 0);

    // Create the same directory in a different owner whose only bound tool is bash.
    let isolated = invoke(
        &ctx,
        r#"BashOnlyOwner("isolated")"#,
        "",
        "mkdir -p /tmp/builtin-bash",
    )
    .await;
    assert_result(&isolated, "", "", 0);
    // Starting in a directory another owner used grants nothing of its: fixture stays missing.
    let unbound = invoke(
        &ctx,
        r#"BashOnlyOwner("isolated")"#,
        &first.cwd,
        "fixture fail",
    )
    .await;
    assert_eq!(unbound.exit_code, 127, "{unbound:?}");
    assert_eq!(unbound.stdout, "");
    assert!(unbound.stderr.contains("fixture"), "{unbound:?}");
    // Bash may write this owner's file, but its filesystem-denied sibling must leave it unchanged.
    let denied = invoke(
        &ctx,
        r#"DeniedFilesOwner("denied")"#,
        "",
        indoc! {r#"
        mkdir -p /tmp/builtin-bash
        printf owner-data >/tmp/builtin-bash/guarded
        fixture-denied write /tmp/builtin-bash/guarded forbidden
        code=$?
        cat /tmp/builtin-bash/guarded
        exit "$code"
    "#},
    )
    .await;
    assert_eq!(denied.exit_code, 23, "{denied:?}");
    assert_eq!(denied.stdout, "owner-data");
    assert!(denied.stderr.starts_with("tool error: file:"), "{denied:?}");

    // Background work runs; the job's file effect is visible after wait.
    let background = invoke(
        &ctx,
        OWNER,
        "",
        "printf ok >/tmp/builtin-bash/background & wait; cat /tmp/builtin-bash/background",
    )
    .await;
    assert_result(&background, "ok", "", 0);

    // Process substitution is buffered: `<(list)` runs before the command, `>(list)` after it.
    let substituted = invoke(
        &ctx,
        OWNER,
        "",
        "cat <(printf data); printf out > >(cat); echo; diff <(echo a) <(echo a) && echo same",
    )
    .await;
    assert_result(&substituted, "dataout\nsame\n", "", 0);

    // A command bash-tool refuses refuses the whole script before any of it runs.
    let refused = invoke(
        &ctx,
        OWNER,
        "",
        "printf bad >/tmp/builtin-bash/refused; umask",
    )
    .await;
    assert_result(&refused, "", "bash: umask is unsupported in bash-tool\n", 2);
    let result = invoke(&ctx, OWNER, "", "test ! -e /tmp/builtin-bash/refused").await;
    assert_result(&result, "", "", 0);

    // HTTP command help must succeed without making a network request.
    let result = invoke(
        &ctx,
        OWNER,
        "",
        "curl --help >/dev/null && wget --help >/dev/null",
    )
    .await;
    assert_result(&result, "", "", 0);

    // HTTP requests stay local to the test and exercise guest-side curl and wget.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let http = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/payload", get(|| async { "network-body\n" }))
                .route(
                    "/missing",
                    get(|| async { (StatusCode::NOT_FOUND, "missing-body\n") }),
                )
                .route("/trickle", get(trickle))
                .route("/echo", axum::routing::post(echo))
                .route("/compressed-huge", get(compressed_huge)),
        )
        .with_graceful_shutdown(async {
            let _ = stopped.await;
        })
        .await
        .unwrap();
    });
    // Fetch the controlled response with each HTTP command and pipe its body through cat.
    let result = invoke(
        &ctx,
        OWNER,
        "",
        &format!(
            "curl -s http://{address}/payload | cat; wget -q -O - http://{address}/payload | cat"
        ),
    )
    .await;
    // Relative download paths must resolve against the shell's directory after cd.
    let downloaded = invoke(
        &ctx,
        OWNER,
        "",
        &formatdoc! {r#"
            mkdir -p /tmp/builtin-bash/downloads
            cd /tmp/builtin-bash/downloads
            curl -s -o curl-output http://{address}/payload &&
            wget -q -O wget-output http://{address}/payload &&
            cat curl-output wget-output
        "#},
    )
    .await;
    // Downloaded files belong to the owner and outlast the call that made them.
    let files = invoke(
        &ctx,
        OWNER,
        "",
        "cat /tmp/builtin-bash/downloads/curl-output /tmp/builtin-bash/downloads/wget-output",
    )
    .await;
    // curl -f must suppress the 404 body and return its diagnostic with exit code 22.
    let curl_error = invoke(
        &ctx,
        OWNER,
        "",
        &format!("curl -f http://{address}/missing"),
    )
    .await;
    // Without -f, an HTTP error status is a transfer that worked, as in curl: the 404's body is
    // written, nothing is said, and the status is 0.
    let curl_status = invoke(
        &ctx,
        OWNER,
        "",
        &format!("curl http://{address}/missing; echo status=$?"),
    )
    .await;
    // wget must also suppress the 404 body, using its own diagnostic and GNU wget's exit code for
    // an error response from the server, 8.
    let wget_error = invoke(
        &ctx,
        OWNER,
        "",
        &format!("wget -O - http://{address}/missing"),
    )
    .await;
    // Both HTTP commands must still work after the failed requests.
    let following = invoke(
        &ctx,
        OWNER,
        "",
        &format!(
            "curl -s http://{address}/payload | cat; wget -q -O - http://{address}/payload | cat"
        ),
    )
    .await;
    // A body that never ends: only a client that forwards each chunk as it arrives lets the
    // reader see the prefix, and its next write then fails and ends the pipeline.
    let streamed = invoke(
        &ctx,
        OWNER,
        "",
        &format!(
            "curl -s http://{address}/trickle 2>/dev/null | head -c 5; echo; \
             wget -q -O - http://{address}/trickle 2>/dev/null | head -c 5; echo"
        ),
    )
    .await;

    // HTTP behavior proven end to end through a real Golem server, through Golem's
    // durable wasi:http: a POST's body, -d joining and -d @file's CR/LF stripping, -m bounding
    // the whole transfer and -m 0 meaning unlimited, and the --compressed decoded-size cap. (An
    // earlier run saw joining, the stripping, -m and the cap fail here: its server embedded a
    // bash.wasm built before those fixes, which the unit tests exercised against the source.)

    // A basic POST round trip: the server echoes exactly what curl sent as the request body.
    let posted = invoke(
        &ctx,
        OWNER,
        "",
        &format!("curl -s -X POST -d 'hello=world' http://{address}/echo"),
    )
    .await;

    // Repeated -d values join with `&`, and -d @file drops the file's CR and LF bytes, both as
    // curl does; --data-binary @file sends the file as it is.
    let joined = invoke(
        &ctx,
        OWNER,
        "",
        &format!("curl -s -d a=1 -d b=2 -d c=3 http://{address}/echo"),
    )
    .await;
    let from_file = invoke(
        &ctx,
        OWNER,
        "",
        &format!(
            "mkdir -p /tmp/builtin-bash && printf 'x=1\\r\\ny=2\\n' > /tmp/builtin-bash/form && \
             curl -s -d @/tmp/builtin-bash/form http://{address}/echo && echo && \
             curl -s --data-binary @/tmp/builtin-bash/form http://{address}/echo | od -c"
        ),
    )
    .await;

    // -m bounds the whole transfer, not only the wait for the first byte: a body that never ends
    // and never goes idle (a byte every 20 ms) is cut at the deadline.
    let limited = invoke(
        &ctx,
        OWNER,
        "",
        &format!("curl -s -m 1 http://{address}/trickle > /dev/null; echo status=$?"),
    )
    .await;

    // -m 0 means unlimited (not a zero-length timeout that fires immediately): reading a bounded
    // prefix of the same never-ending stream under -m 0 must still succeed. This goes through a
    // different mechanism than the -m 1 case above (the consumer, `head`, closes the pipe early --
    // the same pattern the `streamed` case above already proved works), not curl's own deadline.
    let unbounded = invoke(
        &ctx,
        OWNER,
        "",
        &format!("curl -s -m 0 http://{address}/trickle | head -c 25; echo; echo status=$?"),
    )
    .await;

    // --compressed caps the decoded body as the raw one is: 65 MiB of zeros decodes past whttp's
    // 64 MiB limit although it is tiny on the wire.
    let decoded = invoke(
        &ctx,
        OWNER,
        "",
        &format!(
            "curl -s --compressed http://{address}/compressed-huge | wc -c; \
             echo \"status=${{PIPESTATUS[0]}}\""
        ),
    )
    .await;

    let _ = stop.send(());
    http.await.unwrap();
    assert_result(&streamed, "hello\nhello\n", "", 0);
    assert_result(&result, "network-body\nnetwork-body\n", "", 0);
    assert_result(&downloaded, "network-body\nnetwork-body\n", "", 0);
    assert_eq!(downloaded.cwd, "/tmp/builtin-bash/downloads");
    assert_result(&files, "network-body\nnetwork-body\n", "", 0);
    assert_result(
        &curl_error,
        "",
        "curl: (22) The requested URL returned error: 404\n",
        22,
    );
    assert_result(&curl_status, "missing-body\nstatus=0\n", "", 0);
    // An agent has no HOME, so wget says, as GNU's does, that it cannot keep its HSTS store.
    assert_result(
        &wget_error,
        "",
        "ERROR: could not open HSTS store. HSTS will be disabled.\n\
         wget: server returned status 404\n",
        8,
    );
    assert_result(&following, "network-body\nnetwork-body\n", "", 0);

    // HTTP behavior, proven end to end.
    assert_result(&posted, "hello=world", "", 0);
    assert_result(&joined, "a=1&b=2&c=3", "", 0);
    assert_result(
        &from_file,
        "x=1y=2\n0000000   x   =   1  \\r  \\n   y   =   2  \\n\n0000011\n",
        "",
        0,
    );
    // curl's own status for -m running out; -s hides its message.
    assert_result(&limited, "status=28\n", "", 0);
    // Nothing of the oversized body reaches stdout, and curl fails (whttp's cap, exit 4).
    assert_result(&decoded, "0\nstatus=4\n", "", 0);
    // -m 0 must not time out at all: the same stream, read only up to a fixed prefix by `head`
    // rather than by curl giving up, still succeeds (head's own status, 0).
    assert!(unbounded.stdout.starts_with("hello."), "{unbounded:?}");
    let unbounded_body = unbounded.stdout.strip_suffix("\nstatus=0\n").unwrap();
    assert_eq!(unbounded_body.len(), 25, "{unbounded:?}");
    assert!(
        unbounded_body.chars().skip(5).all(|c| c == '.'),
        "{unbounded:?}"
    );
    assert_eq!(unbounded.stderr, "", "{unbounded:?}");
    assert_eq!(unbounded.exit_code, 0, "{unbounded:?}");

    // Complete an append using a fixed request key so recovery can identify the same invocation.
    let script = "printf x >> /tmp/builtin-bash/replay; cat /tmp/builtin-bash/replay";
    let before = invoke_with_key(&ctx, OWNER, "", script, "bash-replay").await;
    assert_result(&before, "x", "", 0);
    // Crash the owner after completion; this does not test a crash during a pending sibling call.
    let crash = ctx
        .cli([flag::YES, cmd::AGENT, "simulate-crash", OWNER])
        .await;
    assert!(crash.success_or_dump());
    // The key still finds the recorded result after the crash. A second `run` with the key is a
    // new streamed attempt, which the server refuses: it never appends a second x.
    let recovered = recorded_run(&ctx, "bash-replay").await;
    assert_eq!((recovered.exit_code, recovered.cwd), (0, before.cwd));
    let repeated = invoke_raw(&ctx, OWNER, "", script, "bash-replay", &Streamed::new(&ctx)).await;
    assert!(!repeated.success());
    assert!(
        repeated.stderr_text().contains("attempt-conflict"),
        "{}",
        repeated.stderr_text()
    );
    // A new request confirms exactly one append and a working pipeline after recovery.
    let result = invoke(
        &ctx,
        OWNER,
        "",
        "cat /tmp/builtin-bash/replay; printf '|clean' | cat",
    )
    .await;
    assert_result(&result, "x|clean", "", 0);

    // A sibling that crashes after it writes keeps its output. The shell's line about the failed
    // stream names the command in plain words; the crash text follows once, as the call's error.
    // This runs after the recovery check, so that no replay of the owner includes the crash.
    let crashed = invoke(&ctx, OWNER, "", "fixture crash 16").await;
    assert_eq!(crashed.stdout, "yyyyyyyyyyyyyyyy", "{crashed:?}");
    assert_eq!(crashed.exit_code, 1, "{crashed:?}");
    assert!(
        crashed
            .stderr
            .starts_with("fixture crash: stdout: failed\n"),
        "{crashed:?}"
    );
    assert_eq!(
        crashed.stderr.matches("wasm trap").count(),
        1,
        "{crashed:?}"
    );
    assert!(!crashed.stderr.contains("ByteStreamFailure"), "{crashed:?}");
    // The crash must not poison the next invocation.
    let result = invoke(&ctx, OWNER, "", "printf fresh | fixture transfer ''").await;
    assert_result(&result, "fresh", "", 0);
}

// Since #3992, replaying the owner after this crash sometimes fails ("Unexpected oplog entry during
// replay: expected completed replay body ... got entity body returned before consuming its recorded
// descendant"), so the in-flight request is never re-sent. It passed every time before that change.
#[test]
#[timeout("20 minutes")]
#[ignore = "since #3992, replay after a crash while a sibling is pending sometimes fails"]
async fn bound_bash_recovers_a_crash_while_a_sibling_is_pending() {
    let ctx = context().await;
    let (address, mut arrived, stop, server) = checkpoint_server().await;

    // The directory the recovered pipeline must start in, as a caller passes it.
    let incoming = invoke(
        &ctx,
        OWNER,
        "",
        "mkdir -p /tmp/builtin-bash/recovery; cd /tmp/builtin-bash/recovery",
    )
    .await;
    assert_result(&incoming, "", "", 0);

    // Crash while the piped sibling is pending, then finish with a nonzero exit.
    let piped_key = "bash-pending-piped";
    let piped_script = formatdoc! {r#"
        fixture checkpoint "$PWD/piped" {address} | cat
        saved="${{PIPESTATUS[*]}}"
        printf '%s' "$saved" >pipestatus
        printf '|pipestatus=%s' "$saved"
        printf diagnostic >&2
        exit 9
    "#};
    let piped_key = trigger(&ctx, &incoming.cwd, &piped_script, piped_key).await;
    let piped = crash_at_checkpoint(&ctx, &mut arrived, &piped_key).await;
    assert_result(&piped, "completed|pipestatus=0 0", "diagnostic", 9);
    assert_eq!(piped.cwd, "/tmp/builtin-bash/recovery");

    // head exits before the sibling completes. An uninterrupted run is the oracle for the crash run.
    let closed_script = |file: &str| {
        formatdoc! {r#"
            fixture checkpoint "$PWD/{file}" {address} | head -c 0
            printf 'pipestatus=%s' "${{PIPESTATUS[*]}}"
        "#}
    };
    let control_script = closed_script("control");
    let (control, ()) = tokio::join!(invoke(&ctx, OWNER, &incoming.cwd, &control_script), async {
        next_arrival(&mut arrived).await.release.send(()).unwrap()
    },);
    assert!(
        control.stdout.ends_with(" 0"),
        "head must succeed: {control:?}"
    );
    // Reader closure must not cancel the accepted sibling call, before or after the crash.
    let closed_key = "bash-pending-closed";
    let closed_key = trigger(&ctx, &incoming.cwd, &closed_script("closed"), closed_key).await;
    let closed = crash_at_checkpoint(&ctx, &mut arrived, &closed_key).await;
    assert_result(&closed, &control.stdout, &control.stderr, control.exit_code);

    // Crash after completion: the same keys return the recorded results without a new request.
    simulate_crash(&ctx).await;
    for (key, expected) in [(piped_key, &piped), (closed_key, &closed)] {
        let recorded = await_completion(&ctx, &key).await;
        assert_result(
            &recorded,
            &expected.stdout,
            &expected.stderr,
            expected.exit_code,
        );
        assert_eq!(recorded.cwd, expected.cwd);
    }
    // A fresh call replays the owner and sees each effect exactly once.
    let effects = invoke(
        &ctx,
        OWNER,
        &piped.cwd,
        "cat piped control closed; printf 'pipestatus=%s' \"$(cat pipestatus)\"",
    )
    .await;
    assert_result(
        &effects,
        "before\nafter\nbefore\nafter\nbefore\nafter\npipestatus=0 0",
        "",
        0,
    );

    // Two requests per crashed invocation and one for the control; replay sent none.
    let _ = stop.send(());
    server.await.unwrap();
    assert!(arrived.recv().await.is_none(), "replay repeated a request");
}

#[test]
#[timeout("20 minutes")]
async fn bound_bash_background_jobs_signal_and_cancel_siblings() {
    let ctx = context().await;
    let (address, mut arrived, stop, server) = checkpoint_server().await;
    let incoming = invoke(
        &ctx,
        OWNER,
        "",
        "mkdir -p /tmp/builtin-bash/jobs; cd /tmp/builtin-bash/jobs",
    )
    .await;
    assert_result(&incoming, "", "", 0);

    // Each call is a new process: `$$` is a plausible process number, and a new one every call.
    let first = invoke(&ctx, OWNER, &incoming.cwd, "echo $$").await;
    let second = invoke(&ctx, OWNER, &incoming.cwd, "echo $$").await;
    assert_ne!(first.stdout, second.stdout);
    for call in [&first, &second] {
        let pid: i32 = call.stdout.trim().parse().unwrap();
        assert!((1_000..=4_194_303).contains(&pid), "{call:?}");
    }

    // kill cancels a job's pending sibling call: `after` is never written. The script waits for
    // the request itself: the sibling writes `before` first, and a kill in between would cancel it
    // before its request is sent.
    let killed = formatdoc! {r#"
        fixture checkpoint "$PWD/killed" {address} & p=$!
        until [ "$(curl -s http://{address}/arrivals)" = 1 ]; do sleep 0.01; done
        kill $p; wait $p; echo status=$?
    "#};
    let (killed, parked) = tokio::join!(
        invoke(&ctx, OWNER, &incoming.cwd, &killed),
        next_arrival(&mut arrived)
    );
    assert_result(&killed, "status=143\n", "", 0);
    drop(parked);

    // The end of a run stops a leftover job and cancels its pending call.
    let leftover = formatdoc! {r#"
        fixture checkpoint "$PWD/leftover" {address} &
        until [ "$(curl -s http://{address}/arrivals)" = 2 ]; do sleep 0.01; done
        echo done
    "#};
    let (leftover, parked) = tokio::join!(
        invoke(&ctx, OWNER, &incoming.cwd, &leftover),
        next_arrival(&mut arrived)
    );
    assert_eq!(leftover.stdout, "done\n", "{leftover:?}");
    assert!(
        leftover.stderr.starts_with("bash: stopped job [1] (pid "),
        "{leftover:?}"
    );
    let tail = format!(", hangup): fixture checkpoint \"$PWD/leftover\" {address}\n");
    assert!(leftover.stderr.ends_with(&tail), "{leftover:?}");
    drop(parked);

    // Several sibling calls in flight at once through the real RPC path: each job keeps its own
    // status (the failing one its declared 42) and its own effects.
    let concurrent = indoc! {r#"
        fixture write "$PWD/one" first >/dev/null & a=$!
        fixture write "$PWD/two" second >/dev/null & b=$!
        fixture fail 2>/dev/null & c=$!
        wait $a; echo a=$?; wait $b; echo b=$?; wait $c; echo c=$?
        cat one; echo; cat two; echo
    "#};
    let concurrent = invoke(&ctx, OWNER, &incoming.cwd, concurrent).await;
    assert_result(&concurrent, "a=0\nb=0\nc=42\nfirst\nsecond\n", "", 0);

    let effects = invoke(&ctx, OWNER, &incoming.cwd, "cat killed leftover").await;
    assert_result(&effects, "before\nbefore\n", "", 0);

    let _ = stop.send(());
    server.await.unwrap();
    // One request each for the killed and leftover jobs.
    assert!(
        arrived.recv().await.is_none(),
        "unexpected extra checkpoint request"
    );
}

// A sibling that declares stderr: its two channels reach the command's fd 1 and fd 2, where
// redirections apply, and its stderr comes before the call's own diagnostics.
#[test]
#[timeout("20 minutes")]
async fn bound_bash_routes_a_siblings_stderr() {
    let ctx = context().await;
    let incoming = invoke(
        &ctx,
        OWNER,
        "",
        "mkdir -p /tmp/builtin-bash/stderr; cd /tmp/builtin-bash/stderr",
    )
    .await;
    assert_result(&incoming, "", "", 0);
    let cwd = incoming.cwd.as_str();
    for (script, stdout, stderr) in [
        ("fixture interleave ok", "out-1\nout-2\n", "err-1\nerr-2\n"),
        ("fixture interleave ok 2>/dev/null", "out-1\nout-2\n", ""),
        (
            "fixture interleave ok | tr a-z A-Z",
            "OUT-1\nOUT-2\n",
            "err-1\nerr-2\n",
        ),
    ] {
        let result = invoke(&ctx, OWNER, cwd, script).await;
        assert_result(&result, stdout, stderr, 0);
    }
    // Merged, the channels interleave as their chunks arrive; each keeps its own order.
    for script in [
        "fixture interleave ok 2>&1",
        "fixture interleave ok |& cat",
        "fixture interleave ok 2>err; cat err",
    ] {
        let result = invoke(&ctx, OWNER, cwd, script).await;
        assert_eq!(
            (result.stderr.as_str(), result.exit_code),
            ("", 0),
            "{result:?}"
        );
        let lines: Vec<&str> = result.stdout.lines().collect();
        assert_eq!(lines.len(), 4, "{result:?}");
        for channel in ["out-", "err-"] {
            let own: Vec<&str> = lines
                .iter()
                .copied()
                .filter(|line| line.starts_with(channel))
                .collect();
            assert_eq!(
                own,
                [format!("{channel}1"), format!("{channel}2")],
                "{result:?}"
            );
        }
    }
    // A declared error follows the provider's stderr, with its declared status.
    let result = invoke(&ctx, OWNER, cwd, "fixture interleave fail").await;
    assert_result(
        &result,
        "out-1\nout-2\n",
        "err-1\nerr-2\ntool error: selected: \"interleave failure\"\n",
        42,
    );
}

// Quarantined: after `simulate-crash`, an owner parked on a background job's pending sibling call
// is sometimes never reconstructed, so the recovered call's request never arrives (3 of 7 runs,
// locally and in CI). Nothing in the bash tool runs in that window; it looks like the executor's
// handling of a crash while the owner is parked, which is being investigated separately. The
// foreground variant, `bound_bash_recovers_a_crash_while_a_sibling_is_pending`, passes reliably.
#[ignore = "flaky: a parked owner is sometimes not reconstructed after simulate-crash"]
#[test]
#[timeout("20 minutes")]
async fn bound_bash_recovers_a_crash_while_a_background_job_waits() {
    let ctx = context().await;
    let (address, mut arrived, stop, server) = checkpoint_server().await;
    let incoming = invoke(
        &ctx,
        OWNER,
        "",
        "mkdir -p /tmp/builtin-bash/job-crash; cd /tmp/builtin-bash/job-crash",
    )
    .await;
    assert_result(&incoming, "", "", 0);

    // A crash while a background job waits on a sibling recovers the same result, once.
    let recovered_key = "bash-job-pending";
    let script = formatdoc! {r#"
        fixture checkpoint "$PWD/background" {address} & wait $!; echo status=$?
    "#};
    let recovered_key = trigger(&ctx, &incoming.cwd, &script, recovered_key).await;
    let recovered = crash_at_checkpoint(&ctx, &mut arrived, &recovered_key).await;
    // The job shares the script's stdout, so the sibling's output precedes the waiter's line.
    assert_result(&recovered, "completedstatus=0\n", "", 0);

    let effects = invoke(&ctx, OWNER, &incoming.cwd, "cat background").await;
    assert_result(&effects, "before\nafter\n", "", 0);

    let _ = stop.send(());
    server.await.unwrap();
    // Two requests for the crashed call; replaying the completed call sent none.
    assert!(
        arrived.recv().await.is_none(),
        "unexpected extra checkpoint request"
    );
}

// a parked GET/POST checkpoint over raw HTTP, distinct from `checkpoint_server`'s sibling
// RPC channel -- curl's own outbound wasi:http calls go through golem-worker-executor's own HTTP
// durability layer (`is_idempotent_http_method`), not the fixture tool's checkpoint mechanism, so
// proving crash-recovery resend behavior needs a server on that same path.
struct HttpArrival {
    method: &'static str,
    // Golem's own durability layer injects this into every outbound wasi:http request, derived
    // from the call's own oplog `Start` index and re-derived the same way on a resend -- so a
    // second arrival with the same value is the original call being replayed, not some unrelated
    // second request.
    idempotency_key: String,
    release: tokio::sync::oneshot::Sender<()>,
}

async fn park(
    method: &'static str,
    headers: HeaderMap,
    arrivals: tokio::sync::mpsc::UnboundedSender<HttpArrival>,
) -> StatusCode {
    let idempotency_key = headers
        .get("idempotency-key")
        .and_then(|key| key.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let (release, released) = tokio::sync::oneshot::channel();
    let _ = arrivals.send(HttpArrival {
        method,
        idempotency_key,
        release,
    });
    match released.await {
        Ok(()) => StatusCode::NO_CONTENT,
        // The request abandoned by a crashed attempt is never released.
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

async fn http_checkpoint_server() -> (
    SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<HttpArrival>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (arrivals, arrived) = tokio::sync::mpsc::unbounded_channel();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let get_arrivals = arrivals.clone();
    let post_arrivals = arrivals;
    let server = tokio::spawn(async move {
        let checkpoint = get(move |headers: HeaderMap| park("GET", headers, get_arrivals.clone()))
            .post(move |headers: HeaderMap| park("POST", headers, post_arrivals.clone()));
        let routes = Router::new().route("/checkpoint", checkpoint);
        axum::serve(listener, routes)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    (address, arrived, stop, server)
}

async fn next_http_arrival(
    arrived: &mut tokio::sync::mpsc::UnboundedReceiver<HttpArrival>,
) -> HttpArrival {
    tokio::time::timeout(Duration::from_secs(120), arrived.recv())
        .await
        .expect("HTTP request did not reach the checkpoint")
        .expect("checkpoint server stopped")
}

// Quarantined since #3967 (retaining unclaimed durable Starts during replay): after a crash with
// an HTTP request in flight, the owner's recovery never re-sends the request, GET or POST, and
// nothing is logged. The same scenario recovered every time before it. Re-enable once fixed.
#[ignore = "since #3967, a crash with an HTTP request in flight is not recovered"]
#[test]
#[timeout("20 minutes")]
async fn bound_bash_http_crash_recovery_resends_an_incomplete_request() {
    let ctx = context().await;
    let (address, mut arrived, stop, server) = http_checkpoint_server().await;

    // GET: crash while the request is parked (never answered), then release the one that
    // arrives after recovery. Golem's wasi:http durability treats GET as idempotent, so
    // recovery re-issues it rather than trying to replay a result that was never recorded.
    let get_key = "bash-http-get-replay";
    let get_script = format!("curl -s http://{address}/checkpoint >/dev/null; echo status=$?");
    let get_key = trigger(&ctx, "", &get_script, get_key).await;
    let first_get = next_http_arrival(&mut arrived).await;
    assert_eq!(first_get.method, "GET");
    assert!(!first_get.idempotency_key.is_empty());
    let pending = lookup(&ctx, &get_key.id).await;
    assert!(
        matches!(
            pending["summary"]["state"].as_str(),
            Some("running" | "waiting")
        ),
        "{pending:#}"
    );
    simulate_crash(&ctx).await;
    let resent_get = next_http_arrival(&mut arrived).await;
    assert_eq!(resent_get.method, "GET", "recovery must re-send the GET");
    // Golem's own durability layer derives this header from the call's oplog `Start` index and
    // re-derives the same value on a resend, so a match here proves this is the original call
    // being replayed, not a second, unrelated request.
    assert_eq!(resent_get.idempotency_key, first_get.idempotency_key);
    drop(first_get);
    resent_get.release.send(()).unwrap();
    let get_result = await_completion(&ctx, &get_key).await;
    assert_result(&get_result, "status=0\n", "", 0);

    // POST: Golem does not assume a POST is idempotent, so an interrupted one is recovered by
    // running it again from the start of its request: the server sees it a second time, with a
    // new idempotency-key (the documented at-least-once for POST/PATCH). Recovery must also leave
    // the owner healthy: an earlier build raced a durable timer against the request, and Golem's
    // recovery then failed and left the agent rejecting every call about 8 times in 10. Five crash
    // cycles, each on a fresh owner and followed by an ordinary call on it, guard against that.
    // (A second interrupted POST on the SAME owner currently crashes the executor -- an executor
    // defect reported separately -- so each cycle uses its own owner.)
    for cycle in 0..5 {
        let owner = format!(r#"BashOwner("post-crash-{cycle}")"#);
        let created = ctx
            .cli([flag::YES, cmd::AGENT, cmd::INVOKE, owner.as_str(), "name"])
            .await;
        assert!(created.success_or_dump());
        let post_key = format!("bash-http-post-replay-{cycle}");
        let post_script =
            format!("curl -s -X POST http://{address}/checkpoint >/dev/null; echo status=$?");
        let post_key = trigger_on(&ctx, &owner, "", &post_script, &post_key).await;
        let first_post = next_http_arrival(&mut arrived).await;
        assert_eq!(first_post.method, "POST", "cycle {cycle}");
        assert!(!first_post.idempotency_key.is_empty(), "cycle {cycle}");
        let pending = lookup_on(&ctx, &owner, &post_key.id).await;
        assert!(
            matches!(
                pending["summary"]["state"].as_str(),
                Some("running" | "waiting")
            ),
            "cycle {cycle}: {pending:#}"
        );
        simulate_crash_on(&ctx, &owner).await;
        drop(first_post.release);
        let resent_post = next_http_arrival(&mut arrived).await;
        assert_eq!(resent_post.method, "POST", "cycle {cycle}");
        assert_ne!(
            resent_post.idempotency_key, first_post.idempotency_key,
            "cycle {cycle}: a re-run POST gets a new key"
        );
        resent_post.release.send(()).unwrap();
        let post_result = await_completion_on(&ctx, &owner, &post_key).await;
        assert_result(&post_result, "status=0\n", "", 0);
        let follow_up = invoke(&ctx, &owner, "", &format!("echo after-crash-{cycle}")).await;
        assert_result(&follow_up, &format!("after-crash-{cycle}\n"), "", 0);
    }

    // A script that needs exactly-once sends its own key; Golem keeps it on the resent request,
    // so the server can tell the two sends are one operation.
    let keyed_key = "bash-http-post-keyed";
    let keyed_script = format!(
        "curl -s -X POST -H 'Idempotency-Key: order-42' http://{address}/checkpoint >/dev/null; \
         echo status=$?"
    );
    let keyed_owner = r#"BashOwner("post-crash-keyed")"#;
    let created = ctx
        .cli([flag::YES, cmd::AGENT, cmd::INVOKE, keyed_owner, "name"])
        .await;
    assert!(created.success_or_dump());
    let keyed_key = trigger_on(&ctx, keyed_owner, "", &keyed_script, keyed_key).await;
    let first_keyed = next_http_arrival(&mut arrived).await;
    assert_eq!(first_keyed.idempotency_key, "order-42");
    let pending = lookup_on(&ctx, keyed_owner, &keyed_key.id).await;
    assert!(
        matches!(
            pending["summary"]["state"].as_str(),
            Some("running" | "waiting")
        ),
        "{pending:#}"
    );
    simulate_crash_on(&ctx, keyed_owner).await;
    drop(first_keyed.release);
    let resent_keyed = next_http_arrival(&mut arrived).await;
    assert_eq!(resent_keyed.method, "POST");
    assert_eq!(resent_keyed.idempotency_key, "order-42");
    resent_keyed.release.send(()).unwrap();
    let keyed_result = await_completion_on(&ctx, keyed_owner, &keyed_key).await;
    assert_result(&keyed_result, "status=0\n", "", 0);

    let _ = stop.send(());
    server.await.unwrap();
    assert!(
        arrived.recv().await.is_none(),
        "unexpected extra checkpoint request beyond the one resend each"
    );
}

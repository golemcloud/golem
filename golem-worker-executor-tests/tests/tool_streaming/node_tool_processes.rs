// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::support::{
    CALLER_AGENT_TYPE, ENTITY_INVOKE_FN, ToolCallerFixture, assert_no_error_entries,
    describe_public_entry, merge_deployment, set_filesystem_access,
};
use super::*;
use crate::socket_replay::driver_reconnect::{
    HOST, LineSession, NODE_NET_RECEIVE, NODE_NET_RECEIVE_LOSS, REQUESTS, assert_settled_history,
    assert_the_driver_reconnected_once, grant_only_localhost, line_peer,
    wait_for_the_pending_reply,
};
use golem_common::model::Timestamp;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::PublicDurableFunctionType;
use golem_common::model::oplog::public_oplog_entry::{CancelledParams, EndParams, StartParams};
use golem_schema::Empty;
use golem_test_framework::oplog::{Calls, Count, OplogRules, OplogView, Terminals};
use golem_worker_executor_test_utils::Teardown;
use std::io::ErrorKind;
use test_r::test;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const TCP_SEND_FN: &str = "sockets::types::tcp-socket::send";
const TCP_SEND_CHUNK_FN: &str = "sockets::types::tcp-socket::send-chunk";
const AFTER_RESTART_SCRIPT: &str = "console.log('after-restart')";

/// A `ToolStreamingCaller` agent whose deployment binds every tool of the built-in JavaScript
/// tools component with owner filesystem access.
struct NodeToolOwner {
    fixture: ToolCallerFixture,
    agent_name: String,
    worker_id: OwnedAgentId,
}

impl NodeToolOwner {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        caller: &PrecompiledComponent,
        javascript_tools: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
        agent_name: String,
    ) -> anyhow::Result<Self> {
        let fixture = ToolCallerFixture::start(deps, last_unique_id, caller, overrides).await?;
        Self::start_in(fixture, deps, javascript_tools, agent_name).await
    }

    /// Starts the owner in `fixture`, with the tools of `javascript_tools` bound to it.
    async fn start_in(
        fixture: ToolCallerFixture,
        deps: &WorkerExecutorTestDependencies,
        javascript_tools: &PrecompiledComponent,
        agent_name: String,
    ) -> anyhow::Result<Self> {
        let provider = fixture.store_provider(deps, javascript_tools).await?;
        let mut deployment = provider.deployment(fixture.context.account_id, CALLER_AGENT_TYPE);
        set_filesystem_access(&mut deployment, ToolFilesystemAccess::Allowed);
        fixture.deploy(deployment);
        let worker_id = fixture
            .executor
            .start_agent(
                &fixture.caller.id,
                agent_key!(CALLER_AGENT_TYPE, agent_name.clone()),
            )
            .await?;
        Ok(Self {
            fixture,
            agent_name,
            worker_id,
        })
    }

    async fn run_node(&self, script: &str) -> anyhow::Result<CliToolEvidence> {
        run_node(
            &self.fixture.executor,
            &self.fixture.caller,
            &self.agent_name,
            script,
        )
        .await
    }
}

/// Runs `node -e script` in `/workspace` through the caller's `builtin_cli`.
async fn run_node(
    executor: &TestWorkerExecutor,
    caller_component: &ComponentDto,
    agent_name: &str,
    script: &str,
) -> anyhow::Result<CliToolEvidence> {
    invoke_cli_tool(
        executor,
        caller_component,
        agent_name,
        "node",
        "/workspace",
        vec!["-e", script],
    )
    .await
}

/// Asserts that nobody connected to `listener` after its last accepted connection.
fn assert_no_new_connection(listener: TcpListener, what: &str) -> anyhow::Result<()> {
    let listener = listener.into_std()?;
    listener.set_nonblocking(true)?;
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock,
        "completed tool replay must not reconnect ({what})",
    );
    Ok(())
}

/// A Node tool body opens one TCP connection with agent sockets off, so the connect fails with
/// `AccessDenied`. After a restart the completed body replays without a new connection.
#[test]
#[timeout("5m")]
async fn builtin_node_tcp_is_denied_without_agent_sockets_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    node_tcp_replays_after_restart(last_unique_id, deps, caller, javascript_tools, false).await
}

/// A Node tool body opens one TCP connection with agent sockets on and exchanges one request
/// and reply. After a restart the completed body replays without a new connection.
#[test]
#[timeout("5m")]
async fn builtin_node_tcp_connects_with_agent_sockets_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    node_tcp_replays_after_restart(last_unique_id, deps, caller, javascript_tools, true).await
}

async fn node_tcp_replays_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
    javascript_tools: &PrecompiledComponent,
    enabled: bool,
) -> anyhow::Result<()> {
    let mut owner = NodeToolOwner::start(
        deps,
        last_unique_id,
        caller,
        javascript_tools,
        TestExecutorOverrides::configured(move |config| {
            config.agent_sockets.enabled = enabled;
            config.retry.max_attempts = 0;
        }),
        format!("node-tcp-{enabled}"),
    )
    .await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;

    the_tool_connects_or_is_denied(&owner, &listener, enabled).await?;

    owner
        .fixture
        .executor
        .commit_oplog(&owner.worker_id.agent_id)
        .await?;
    owner.fixture.executor = owner.fixture.executor.restart(Teardown::Drop).await?;
    the_next_call_runs_after_the_replay(&owner, &format!("enabled={enabled}")).await?;

    let oplog = owner
        .fixture
        .executor
        .get_oplog(&owner.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_no_error_entries(
        &oplog,
        &format!("the replay with sockets enabled={enabled}"),
    );
    assert_collector_history_settled(&oplog);
    assert_no_new_connection(listener, &format!("enabled={enabled}"))
}

async fn the_tool_connects_or_is_denied(
    owner: &NodeToolOwner,
    listener: &TcpListener,
    enabled: bool,
) -> anyhow::Result<()> {
    let port = listener.local_addr()?.port();
    let script = format!(
        r#"
const net = require('node:net');
await new Promise((resolve, reject) => {{
    const socket = net.createConnection({{host: '127.0.0.1', port: {port}}});
    let response = '';
    socket.on('connect', () => socket.end('request-17\n'));
    socket.on('data', chunk => {{ response += chunk.toString(); }});
    socket.on('error', reject);
    socket.on('close', hadError => {{
        if (!hadError) console.log(response.trim());
        resolve();
    }});
}});
"#
    );
    let invocation = owner.run_node(&script);
    let peer = async {
        if enabled {
            let (mut connection, _) = listener.accept().await?;
            let mut request = Vec::new();
            connection.read_to_end(&mut request).await?;
            assert_eq!(request, b"request-17\n");
            connection.write_all(b"response-29\n").await?;
            connection.shutdown().await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let (result, ()) = tokio::try_join!(invocation, peer)?;
    if enabled {
        assert_eq!(result.exit_code, 0, "{result:?}");
        assert_eq!(result.stdout, b"response-29\n");
        assert!(result.stderr.is_empty(), "{result:?}");
    } else {
        assert_eq!(result.exit_code, 1, "{result:?}");
        assert!(result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains("AccessDenied"));
    }
    Ok(())
}

/// Runs a second Node tool body after a restart; it succeeds only if the owner replayed.
async fn the_next_call_runs_after_the_replay(
    owner: &NodeToolOwner,
    what: &str,
) -> anyhow::Result<()> {
    let next = owner.run_node(AFTER_RESTART_SCRIPT).await?;
    assert_eq!(next.exit_code, 0, "{what}: {next:?}");
    assert_eq!(next.stdout, b"after-restart\n");
    assert!(next.stderr.is_empty(), "{what}: {next:?}");
    Ok(())
}

/// P3 TCP send in a tool entity Store. One Node tool body exchanges three request/reply pairs
/// on one connection, so its send stream stays open while the body waits for each reply. Each
/// write is one `send-chunk` child under the send parent, and the oplog holds no sent bytes.
/// After a restart, the completed body replays its writes from the recorded byte counts: the
/// peer sees no new connection and no byte twice.
#[test]
#[timeout("5m")]
async fn builtin_node_tcp_send_parks_between_writes_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut owner = NodeToolOwner::start(
        deps,
        last_unique_id,
        caller,
        javascript_tools,
        TestExecutorOverrides::configured(|config| {
            config.agent_sockets.enabled = true;
            config.retry.max_attempts = 0;
        }),
        "node-tcp-send-parks".to_string(),
    )
    .await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;

    the_body_exchanges_three_requests(&owner, &listener).await?;

    owner
        .fixture
        .executor
        .commit_oplog(&owner.worker_id.agent_id)
        .await?;
    let oplog = owner
        .fixture
        .executor
        .get_oplog(&owner.worker_id, OplogIndex::INITIAL)
        .await?;
    each_write_is_one_send_chunk_without_bytes(&oplog);

    owner.fixture.executor = owner.fixture.executor.restart(Teardown::Drop).await?;
    let next = owner.run_node(AFTER_RESTART_SCRIPT).await?;
    assert_eq!(next.exit_code, 0, "{next:?}");
    assert_eq!(next.stdout, b"after-restart\n");
    let oplog = owner
        .fixture
        .executor
        .get_oplog(&owner.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_no_error_entries(&oplog, "the replay of the completed tool body");
    assert_collector_history_settled(&oplog);
    assert_no_new_connection(listener, "send parks")
}

async fn the_body_exchanges_three_requests(
    owner: &NodeToolOwner,
    listener: &TcpListener,
) -> anyhow::Result<()> {
    let port = listener.local_addr()?.port();
    let script = format!(
        r#"
const net = require('node:net');
await new Promise((resolve, reject) => {{
    const requests = ['one-4b1d\n', 'two-4b1d\n', 'three-4b1d\n'];
    const replies = [];
    let buffered = '';
    const socket = net.createConnection({{host: '127.0.0.1', port: {port}}});
    socket.on('connect', () => socket.write(requests.shift()));
    socket.on('data', chunk => {{
        buffered += chunk.toString();
        let end;
        while ((end = buffered.indexOf('\n')) >= 0) {{
            replies.push(buffered.slice(0, end));
            buffered = buffered.slice(end + 1);
            const next = requests.shift();
            if (next === undefined) socket.end(); else socket.write(next);
        }}
    }});
    socket.on('error', reject);
    socket.on('close', hadError => {{
        if (!hadError) console.log(replies.join(','));
        resolve();
    }});
}});
"#
    );
    let invocation = owner.run_node(&script);
    let peer = async {
        let (connection, _) = listener.accept().await?;
        let (read, mut write) = connection.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut received = Vec::new();
        while let Some(line) = lines.next_line().await? {
            write.write_all(format!("ack-{line}\n").as_bytes()).await?;
            received.push(line);
        }
        write.shutdown().await?;
        Ok::<_, anyhow::Error>(received)
    };
    let (result, received) = tokio::try_join!(invocation, peer)?;
    assert_eq!(result.exit_code, 0, "{result:?}");
    assert_eq!(result.stdout, b"ack-one-4b1d,ack-two-4b1d,ack-three-4b1d\n");
    assert_eq!(received, vec!["one-4b1d", "two-4b1d", "three-4b1d"]);
    Ok(())
}

/// The `node:net` line client as a Node tool script, the same client as the `LineClient`
/// agents: it sends each request as one line, reads one reply line for it, and connects again
/// and resends the request after a connection error. It prints the session as JSON.
const LINE_CLIENT_SCRIPT: &str = r#"
const dns = require('node:dns');
const net = require('node:net');
const ATTEMPTS_PER_REQUEST = 3;
// The runtime's `dns.lookup` answers `localhost` itself, so the executor would see no lookup
// for the hostname grant; `resolve4` always asks the host resolver.
const lookup = (hostname, options, callback) => dns.resolve4(hostname, (error, addresses) => {
    if (error) callback(error);
    else if (options.all) callback(null, addresses.map(address => ({ address, family: 4 })));
    else callback(null, addresses[0], 4);
});
const open = () => new Promise((resolve, reject) => {
    const socket = net.createConnection({ host: __HOST__, port: __PORT__, lookup });
    const connection = { socket, buffered: '', failure: undefined, waiting: undefined };
    const fail = error => {
        connection.failure ??= error;
        const waiting = connection.waiting;
        connection.waiting = undefined;
        waiting?.reject(connection.failure);
    };
    socket.setEncoding('utf8');
    socket.on('data', chunk => { connection.buffered += chunk; deliver(connection); });
    socket.on('error', fail);
    socket.on('close', () => fail(new Error('the peer closed the connection before the reply')));
    connection.waiting = { resolve: () => {}, reject };
    socket.once('connect', () => { connection.waiting = undefined; resolve(connection); });
});
const deliver = connection => {
    const end = connection.buffered.indexOf('\n');
    if (end < 0 || !connection.waiting) return;
    const line = connection.buffered.slice(0, end);
    connection.buffered = connection.buffered.slice(end + 1);
    const waiting = connection.waiting;
    connection.waiting = undefined;
    waiting.resolve(line);
};
const request = (connection, line) => new Promise((resolve, reject) => {
    if (connection.failure) { reject(connection.failure); return; }
    connection.waiting = { resolve, reject };
    connection.socket.write(`${line}\n`);
    deliver(connection);
});
const session = { replies: [], errors: [], connections: 0 };
let connection;
for (const line of __REQUESTS__) {
    for (let attempt = 1; ; attempt++) {
        try {
            if (!connection) { connection = await open(); session.connections++; }
            session.replies.push(await request(connection, line));
            break;
        } catch (error) {
            session.errors.push(`${error.code ?? error.name}: ${error.message}`);
            connection?.socket.destroy();
            connection = undefined;
            if (attempt === ATTEMPTS_PER_REQUEST) throw new Error(`request ${line} failed: ${session.errors}`);
        }
    }
}
connection?.socket.destroy();
console.log(JSON.stringify(session));
"#;

/// The `node:net` line client in a Node tool body, crashed with its owner while it waits for the
/// reply to the held request. After the restart the tool body replays the first exchange, gets
/// the error of the lost connection, reconnects through its `localhost` grant and completes.
#[test]
#[timeout("5m")]
async fn builtin_node_net_tool_reconnects_after_a_crash_between_request_and_reply(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = line_peer().await?;
    let port = peer.port;
    // A tool body connects with the grants of its owner, so the owner's only network grant is
    // the hostname grant.
    let fixture = ToolCallerFixture::start_with_caller(
        deps,
        last_unique_id,
        caller,
        TestExecutorOverrides::agent_sockets_enabled(),
        |builder| {
            builder.update_agent_provision_config(CALLER_AGENT_TYPE, |config| {
                grant_only_localhost(&mut config.initial_permissions, port)
            })
        },
    )
    .await?;
    let owner = NodeToolOwner::start_in(
        fixture,
        deps,
        javascript_tools,
        "node-net-tool-reconnect".to_string(),
    )
    .await?;
    let script = |requests: &[&str]| {
        LINE_CLIENT_SCRIPT
            .replace("__HOST__", &format!("'{HOST}'"))
            .replace("__PORT__", &port.to_string())
            .replace("__REQUESTS__", &format!("{requests:?}"))
    };
    // The JavaScript tools component starts far slower than the peer waits for a request. An
    // empty session returns once the tool runs and opens no connection.
    let empty = owner.run_node(&script(&[])).await?;
    assert_eq!(empty.exit_code, 0, "{empty:?}");
    assert_eq!(
        serde_json::from_slice::<LineSession>(&empty.stdout)?,
        LineSession::default(),
        "an empty session"
    );
    assert!(
        peer.connections().is_empty(),
        "an empty session connects to nobody"
    );

    let session_script = script(&REQUESTS);
    let invocation = owner.run_node(&session_script);
    let crash = async {
        let receive = wait_for_the_pending_reply(
            &peer,
            &owner.fixture.executor,
            &owner.worker_id,
            NODE_NET_RECEIVE,
        )
        .await?;
        owner
            .fixture
            .executor
            .simulated_crash(&owner.worker_id)
            .await?;
        Ok::<_, anyhow::Error>(receive)
    };
    let (result, receive) = tokio::try_join!(invocation, crash)?;

    assert_eq!(result.exit_code, 0, "{result:?}");
    assert!(result.stderr.is_empty(), "{result:?}");
    let session: LineSession = serde_json::from_slice(&result.stdout)?;
    assert_the_driver_reconnected_once(&session, NODE_NET_RECEIVE_LOSS, &peer).await?;
    let oplog = assert_settled_history(&owner.fixture.executor, &owner.worker_id).await?;
    assert_no_error_entries(&oplog, "the recovery of the tool body");
    let bodies = oplog.starts_of(ENTITY_INVOKE_FN);
    let (before_crash, after_crash): (Vec<&PublicOplogEntryWithIndex>, Vec<_>) = bodies
        .into_iter()
        .partition(|start| start.oplog_index < receive);
    assert!(
        after_crash.is_empty(),
        "the recovery continues the tool body that the crash interrupted: {}",
        oplog.describe()
    );
    let interrupted = before_crash
        .last()
        .expect("the session's tool body")
        .oplog_index;
    assert_eq!(
        oplog.call(interrupted).terminal_count(),
        1,
        "the interrupted tool body has one terminal"
    );
    Ok(())
}

/// The index and parent of a `Start` entry.
fn start_and_parent(entry: &PublicOplogEntryWithIndex) -> (OplogIndex, Option<OplogIndex>) {
    match &entry.entry {
        PublicOplogEntry::Start(start) => (entry.oplog_index, start.parent_start_index),
        _ => unreachable!("starts_of returns only Start entries"),
    }
}

fn each_write_is_one_send_chunk_without_bytes(oplog: &[PublicOplogEntryWithIndex]) {
    let send_parent = oplog
        .starts_of(TCP_SEND_FN)
        .first()
        .copied()
        .map(start_and_parent)
        .expect("the tool body opens one send parent");
    assert!(
        send_parent.1.is_some(),
        "the send parent belongs to the tool entity"
    );
    let chunks: Vec<_> = oplog
        .starts_of(TCP_SEND_CHUNK_FN)
        .into_iter()
        .map(start_and_parent)
        .collect();
    assert_eq!(
        chunks.iter().map(|(_, parent)| *parent).collect::<Vec<_>>(),
        vec![Some(send_parent.0); 3],
        "each write is one child of the send parent"
    );
    let send_entries: Vec<_> = oplog
        .iter()
        .filter(|entry| match &entry.entry {
            PublicOplogEntry::Start(_) => {
                entry.oplog_index == send_parent.0
                    || chunks.iter().any(|(index, _)| *index == entry.oplog_index)
            }
            PublicOplogEntry::End(end) => {
                end.start_index == send_parent.0
                    || chunks.iter().any(|(index, _)| *index == end.start_index)
            }
            _ => false,
        })
        .collect();
    assert_eq!(
        send_entries.len(),
        8,
        "the send parent and its chunks complete"
    );
    for (chunk, _) in &chunks {
        assert!(
            !oplog.call(*chunk).deliveries.is_empty(),
            "the guest delivery of send-chunk {chunk} is recorded, so replay releases it at the \
             same point relative to the body's other calls"
        );
    }
    let rendered = format!("{send_entries:?}");
    assert!(
        !rendered.contains("4b1d"),
        "a P3 TCP send records no bytes: {rendered}"
    );
}

#[test]
#[timeout("3m")]
async fn builtin_node_and_npm_dispatch_bound_tools(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    exercise_builtin_tool_dispatch(
        last_unique_id,
        deps,
        caller,
        streaming,
        javascript_tools,
        bash,
        false,
    )
    .await
}

/// Join asynchronous bound-tool calls before an npm lifecycle child finishes.
#[test]
#[timeout("3m")]
async fn builtin_npm_async_node_child_dispatch_bound_tools(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    exercise_builtin_tool_dispatch(
        last_unique_id,
        deps,
        caller,
        streaming,
        javascript_tools,
        bash,
        true,
    )
    .await
}

const DISPATCH_SYNCHRONOUS_SCRIPT: &str = r#"
const assert = require('node:assert/strict');
const { spawnSync, execFile } = require('node:child_process');
const args = ['dual-reconstruct', 'redaction-terminals'];
const shell = spawnSync('printf shell-out; printf shell-err >&2; exit 9', [], {
    shell: true, encoding: 'utf8',
});
assert.equal(shell.error, undefined);
assert.equal(shell.status, 9);
assert.equal(shell.stdout, 'shell-out');
assert.equal(shell.stderr, 'shell-err');

const timed = spawnSync('native-streaming', ['run', 'wait-cancel'], {
    encoding: 'utf8', timeout: 1000, killSignal: 'SIGINT',
});
assert.equal(timed.error.code, 'ETIMEDOUT');
assert.equal(timed.status, null);
assert.equal(timed.signal, 'SIGINT');
assert.equal(timed.stdout, 'native:started');
assert.ok(timed.stderr.startsWith('diagnostic:started'));

const declared = spawnSync('streaming', ['run', 'declared-error'], { encoding: 'utf8' });
assert.equal(declared.error, undefined);
assert.equal(declared.status, 7);
assert.equal(declared.stdout, 'marker:');
assert.ok(declared.stderr.length > 0);

const trapped = spawnSync('streaming', ['run', 'trap'], { encoding: 'utf8' });
assert.equal(trapped.error.code, 'EIO');
assert.equal(trapped.status, null);
assert.equal(trapped.stdout, 'marker:');
assert.ok(trapped.stderr.length > 0);

const sync = spawnSync('streaming', args, { encoding: 'utf8' });
assert.equal(sync.error, undefined);
assert.equal(sync.status, 0);
assert.equal(sync.stdout, 'marker:');
assert.equal(sync.stderr, 'stderr-visible');
"#;

const DISPATCH_ASYNCHRONOUS_SCRIPT: &str = r#"
await new Promise((resolve, reject) => execFile('streaming', args, { encoding: 'utf8' }, (error, stdout, stderr) => {
    if (error) return reject(error);
    try {
        assert.equal(stdout, 'marker:');
        assert.equal(stderr, 'stderr-visible');
        resolve();
    } catch (error) { reject(error); }
}));
console.log('bound tools passed');
"#;

async fn exercise_builtin_tool_dispatch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
    streaming: &PrecompiledComponent,
    javascript_tools: &PrecompiledComponent,
    bash: &PrecompiledComponent,
    async_lifecycle: bool,
) -> anyhow::Result<()> {
    let mut native_streaming = native_streaming_tool_metadata();
    native_streaming.commands.nodes[0].name = "native-streaming".to_string();
    let fixture = ToolCallerFixture::start(
        deps,
        last_unique_id,
        caller,
        TestExecutorOverrides {
            native_tool_metadata: Some(native_streaming.clone()),
            ..TestExecutorOverrides::configured(|config| {
                config.retry.max_attempts = 0;
            })
        },
    )
    .await?;
    let mut deployment = builtin_tool_deployment(
        &fixture.executor,
        deps,
        &fixture.context,
        javascript_tools,
        streaming,
        bash,
    )
    .await?;
    merge_deployment(
        &mut deployment,
        native_deployment_state(
            fixture.context.account_id,
            CALLER_AGENT_TYPE,
            native_streaming,
            native_test_tool_metadata(),
        ),
    );
    set_filesystem_access(&mut deployment, ToolFilesystemAccess::Allowed);
    fixture.deploy(deployment);

    let agent = "builtin-node-tool-dispatch";
    let script = format!("{DISPATCH_SYNCHRONOUS_SCRIPT}{DISPATCH_ASYNCHRONOUS_SCRIPT}");
    let node = run_node(&fixture.executor, &fixture.caller, agent, &script).await?;
    assert_eq!(node.exit_code, 0, "{node:?}");
    assert_eq!(node.stdout, b"bound tools passed\n");
    assert!(node.stderr.is_empty(), "{node:?}");

    let lifecycle = if async_lifecycle {
        script
    } else {
        format!("{DISPATCH_SYNCHRONOUS_SCRIPT} console.log('bound tools passed');")
    };
    let setup = format!(
        "require('node:fs').writeFileSync('/workspace/dispatch.cjs', {}); require('node:fs').writeFileSync('/workspace/package.json', JSON.stringify({{name: 'bound-tool-dispatch', scripts: {{verify: 'node dispatch.cjs'}}}}));",
        serde_json::to_string(&format!(
            "(async () => {{ {lifecycle} }})().catch(error => {{ console.error(error); process.exitCode = 1; }});"
        ))?,
    );
    let setup = run_node(&fixture.executor, &fixture.caller, agent, &setup).await?;
    assert_eq!(setup.exit_code, 0, "{setup:?}");
    assert!(setup.stdout.is_empty());
    assert!(setup.stderr.is_empty(), "{setup:?}");
    let npm = invoke_cli_tool(
        &fixture.executor,
        &fixture.caller,
        agent,
        "npm",
        "/workspace",
        vec!["run", "verify", "--silent"],
    )
    .await?;
    assert_eq!(npm.exit_code, 0, "{npm:?}");
    assert_eq!(npm.stdout, b"bound tools passed\n");
    assert!(npm.stderr.is_empty(), "{npm:?}");
    Ok(())
}

/// Binds the built-in JavaScript tools, the streaming provider and Bash to the caller.
async fn builtin_tool_deployment(
    executor: &TestWorkerExecutor,
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    javascript_tools: &PrecompiledComponent,
    streaming: &PrecompiledComponent,
    bash: &PrecompiledComponent,
) -> anyhow::Result<ToolDeploymentState> {
    let mut deployment: Option<ToolDeploymentState> = None;
    for (component, package) in [
        (javascript_tools, "golem:javascript-tools"),
        (streaming, "golem-it:tool-streaming-rust-provider"),
        (bash, "golem:bash"),
    ] {
        let provider = executor
            .component_dep(&context.default_environment_id, component)
            .store()
            .await?;
        let metadata = extract_component_metadata(
            &deps
                .component_directory
                .join(format!("{}.wasm", component.wasm_name)),
            false,
            true,
        )
        .await?;
        let mut next = ToolDeployment::new(context.account_id, &provider)
            .tools(metadata.tools)
            .filesystem_access("capable-streaming", ToolFilesystemAccess::Allowed)
            .bound_to("ToolStreamingCaller");
        // The registry marks the built-in `bash` release as the shell.
        if package == "golem:bash" {
            next = next.shell("bash");
        }
        let next = next.build();
        if let Some(current) = deployment.as_mut() {
            merge_deployment(current, next);
        } else {
            deployment = Some(next);
        }
    }
    Ok(deployment.unwrap())
}

/// Crash the owner while built-in `node` holds a bound-tool call with partial output on
/// both channels.
#[test]
#[timeout("5m")]
async fn builtin_node_crash_during_pending_tool_output(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    crash_during_pending_tool_attachments(
        last_unique_id,
        deps,
        caller,
        streaming,
        javascript_tools,
        bash,
        false,
        false,
    )
    .await
}

/// Crash the owner while an npm lifecycle script's local Node child holds a bound-tool call
/// with partial output on both channels.
#[test]
#[timeout("5m")]
async fn builtin_npm_lifecycle_crash_during_pending_tool_output(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    crash_during_pending_tool_attachments(
        last_unique_id,
        deps,
        caller,
        streaming,
        javascript_tools,
        bash,
        true,
        false,
    )
    .await
}

/// Crash the owner while built-in `node` also holds a second bound-tool call with an open
/// stdin.
///
/// The crash fences the owner while a `tool-stdin-closed::wait` is pending. That wait's `Start`
/// must stay incomplete rather than record the fence's `Cancelled` as a closed stdin, so after
/// recovery the script's final stdin write and end still reach the provider.
#[test]
#[timeout("5m")]
async fn builtin_node_crash_during_open_tool_stdin(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    crash_during_pending_tool_attachments(
        last_unique_id,
        deps,
        caller,
        streaming,
        javascript_tools,
        bash,
        false,
        true,
    )
    .await
}

/// Run the open-stdin crash cut in an npm lifecycle script's local Node child.
#[test]
#[timeout("5m")]
async fn builtin_npm_lifecycle_crash_during_open_tool_stdin(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    crash_during_pending_tool_attachments(
        last_unique_id,
        deps,
        caller,
        streaming,
        javascript_tools,
        bash,
        true,
        true,
    )
    .await
}

const CRASH_CUT_PRELUDE: &str = r#"
const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const capture = child => {
    const output = { stdout: [], stderr: [] };
    let progress = () => {};
    for (const name of ['stdout', 'stderr'])
        child[name].on('data', bytes => { output[name].push(...bytes); progress(); });
    const done = new Promise((resolve, reject) => {
        child.once('error', reject);
        child.once('close', (status, signal) => resolve({ status, signal, ...output }));
    });
    const stdout = length => new Promise(resolve => {
        progress = () => output.stdout.length >= length && resolve();
        progress();
    });
    return { done, stdout };
};
const hex = bytes => Buffer.from(bytes).toString('hex');
"#;

/// `marker-echo` writes its marker, then echoes stdin until it ends. The script writes one
/// stdin chunk and waits for its echo, so that call holds an open stdin and stdout while the
/// script awaits the held call.
const OPEN_STDIN_CRASH_CUT: &str = r#"
const echo = spawn('streaming', ['run', 'marker-echo']);
const echoed = capture(echo);
await echoed.stdout(7);
echo.stdin.write(Uint8Array.from([0, 255, 1]));
await echoed.stdout(10);
const held = await capture(spawn('streaming', ['dual-reconstruct', 'after-both-partial'])).done;
echo.stdin.end(Uint8Array.from([128, 13]));
const tail = await echoed.done;
assert.deepEqual([held.status, held.signal, tail.status, tail.signal], [0, null, 0, null]);
console.log(`held:${Buffer.from(held.stdout)}|${Buffer.from(held.stderr)} echo:${hex(tail.stdout)}|${hex(tail.stderr)}`);
"#;
const OPEN_STDIN_CRASH_CUT_OUTPUT: &[u8] =
    b"held:stdout-firststdout-last|stderr-firststderr-last echo:6d61726b65723a00ff01800d|\n";

/// `dual-reconstruct` records one HTTP effect, writes partial stdout and stderr and holds at
/// the `after-both-partial` crash checkpoint before either output terminal.
const OUTPUT_CRASH_CUT: &str = r#"
const held = await capture(spawn('streaming', ['dual-reconstruct', 'after-both-partial'])).done;
assert.deepEqual([held.status, held.signal], [0, null]);
console.log(`held:${Buffer.from(held.stdout)}|${Buffer.from(held.stderr)}`);
"#;
const OUTPUT_CRASH_CUT_OUTPUT: &[u8] = b"held:stdout-firststdout-last|stderr-firststderr-last\n";

const CRASH_CUT_CHECKPOINT: &str = "after-both-partial";
const CRASH_CUT_EFFECT: &str = "dual-reconstruct-after-both-partial";

/// Reaching the checkpoint runs, and after a crash replays, the JavaScript tools component and
/// its Node process, which takes far longer than a Rust provider on a loaded runner.
const CRASH_CUT_CHECKPOINT_TIMEOUT: Duration = Duration::from_secs(90);

async fn next_crash_cut_checkpoint(
    checkpoints: &mut CrashCheckpointServer,
    phase: &str,
) -> anyhow::Result<CrashCheckpoint> {
    let arrival = tokio::time::timeout(CRASH_CUT_CHECKPOINT_TIMEOUT, checkpoints.recv())
        .await
        .map_err(|_| {
            anyhow::anyhow!("timed out waiting for `{CRASH_CUT_CHECKPOINT}` checkpoint {phase}")
        })?
        .ok_or_else(|| {
            anyhow::anyhow!("checkpoint server stopped before `{CRASH_CUT_CHECKPOINT}` {phase}")
        })?;
    assert_eq!(arrival.name, CRASH_CUT_CHECKPOINT);
    Ok(arrival)
}

const FOLLOW_UP_SCRIPT: &str = r#"
const { spawnSync } = require('node:child_process');
const result = spawnSync('streaming', ['dual-reconstruct', 'redaction-terminals'], { encoding: 'utf8' });
console.log(`follow-up:${result.status}:${result.stdout}|${result.stderr}`);
"#;
const FOLLOW_UP_OUTPUT: &[u8] = b"follow-up:0:marker:|stderr-visible\n";

async fn crash_during_pending_tool_attachments(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
    streaming: &PrecompiledComponent,
    javascript_tools: &PrecompiledComponent,
    bash: &PrecompiledComponent,
    lifecycle: bool,
    open_stdin: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment.clone()),
            configure: Some(Arc::new(|config| {
                config.retry.max_attempts = 0;
                config.oplog.default_snapshotting =
                    golem_worker_executor::services::golem_config::SnapshotPolicy::Disabled;
            })),
            ..Default::default()
        }
        .with_agent_sockets(),
    )
    .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let mut deployment =
        builtin_tool_deployment(&executor, deps, &context, javascript_tools, streaming, bash)
            .await?;
    // The JavaScript tools need the owner filesystem. A capable `streaming` call defers its
    // body, so it would not echo while the script keeps its stdin open. The provider stays
    // incapable, as in the probe deployment.
    let streaming_tool = ToolName::try_from("streaming").expect("valid streaming tool name");
    for (name, tool) in deployment.registered_tools.iter_mut() {
        if *name != streaming_tool {
            tool.registration.configuration.binding.filesystem_access =
                ToolFilesystemAccess::Allowed;
        }
    }
    environment.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let mut checkpoints = CrashCheckpointServer::start().await?;
    let (effect_port, mut effects, effect_server) = support::start_probe_effect_server().await;
    let name = format!(
        "{}-tool-process-crash-cut-{}",
        if lifecycle { "npm" } else { "node" },
        if open_stdin { "stdin" } else { "output" }
    );
    let agent = agent_key!("ToolStreamingCaller", name.clone());
    let worker = executor
        .start_agent_with(
            &caller_component.id,
            agent.clone(),
            checkpoints
                .agent_env("")
                .into_iter()
                .chain([(
                    "MIDDLEWARE_PROBE_EFFECT_PORT".to_string(),
                    effect_port.to_string(),
                )])
                .collect::<HashMap<_, _>>(),
            Vec::new(),
        )
        .await?;
    let owner = worker.clone();

    let (body, expected) = if open_stdin {
        (OPEN_STDIN_CRASH_CUT, OPEN_STDIN_CRASH_CUT_OUTPUT)
    } else {
        (OUTPUT_CRASH_CUT, OUTPUT_CRASH_CUT_OUTPUT)
    };
    let script = format!("{CRASH_CUT_PRELUDE}{body}");
    let (tool, args) = if lifecycle {
        let module = |body: &str| {
            serde_json::to_string(&format!(
                "(async () => {{ {body} }})().catch(error => {{ console.error(error); process.exitCode = 1; }});"
            ))
        };
        let setup = format!(
            "const fs = require('node:fs'); fs.writeFileSync('/workspace/crash-cut.cjs', {}); fs.writeFileSync('/workspace/follow-up.cjs', {}); fs.writeFileSync('/workspace/package.json', JSON.stringify({{name: 'tool-process-crash-cut', scripts: {{'crash-cut': 'node crash-cut.cjs', 'follow-up': 'node follow-up.cjs'}}}}));",
            module(&script)?,
            module(FOLLOW_UP_SCRIPT)?,
        );
        let setup = invoke_cli_tool(
            &executor,
            &caller_component,
            &name,
            "node",
            "/workspace",
            vec!["-e", &setup],
        )
        .await?;
        assert_eq!(setup.exit_code, 0, "{setup:?}");
        assert!(
            setup.stdout.is_empty() && setup.stderr.is_empty(),
            "{setup:?}"
        );
        ("npm", vec!["run", "crash-cut", "--silent"])
    } else {
        ("node", vec!["-e", script.as_str()])
    };
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &caller_component,
            &agent,
            &key,
            "builtin_cli",
            data_value!(tool, "/workspace", args.clone()),
        )
        .await?;

    let Ok(effect) = tokio::time::timeout(Duration::from_secs(60), effects.recv()).await else {
        let metadata = executor.get_worker_metadata(&worker).await?;
        let active = executor.active_entity_metadata(&owner).await;
        anyhow::bail!(
            "the held provider did not record its effect; status {:?}, last error {:?}; active: {active:#?}",
            metadata.status,
            metadata.last_error
        );
    };
    assert_eq!(effect.as_deref(), Some(CRASH_CUT_EFFECT));
    let original = next_crash_cut_checkpoint(&mut checkpoints, "before the crash").await?;
    let recorded_before =
        persist_pending_tool_attachments(&executor, &worker.agent_id, &owner, open_stdin).await?;

    executor.simulated_crash(&worker).await?;
    drop(original);
    // Replay re-executes the JavaScript process and its calls up to the same checkpoint. The
    // interrupted gate read fails there, so the provider announces the checkpoint again.
    let replayed = next_crash_cut_checkpoint(&mut checkpoints, "during replay").await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), effects.recv())
            .await
            .is_err(),
        "replay repeated the recorded provider effect"
    );
    replayed
        .release()
        .map_err(|_| anyhow::anyhow!("the replayed checkpoint gate was dropped"))?;

    let result = tokio::time::timeout(
        Duration::from_secs(60),
        executor.invoke_and_await_agent_with_key(
            &caller_component,
            &agent,
            &key,
            "builtin_cli",
            data_value!(tool, "/workspace", args),
        ),
    )
    .await;
    let Ok(result) = result else {
        let metadata = executor.get_worker_metadata(&worker).await?;
        let active = executor.active_entity_metadata(&owner).await;
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        anyhow::bail!(
            "the recovered invocation did not complete; status {:?}, last error {:?}; active: {active:#?}; oplog:\n{}",
            metadata.status,
            metadata.last_error,
            describe_history(&oplog)
        );
    };
    let result: CliToolEvidence = result?.into_typed()?;
    assert_eq!(result.exit_code, 0, "{result:?}");
    assert_eq!(
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(expected)
    );
    assert!(result.stderr.is_empty(), "{result:?}");
    // The effect End was committed before the crash, so replay must not resend it.
    assert!(
        effects.try_recv().is_err(),
        "unexpected additional live effect"
    );
    assert!(
        checkpoints.try_next().is_none(),
        "the checkpoint was reached more than once after the crash"
    );

    let recorded_after = executor.stored_oplog(&worker.agent_id).await;
    assert!(recorded_after.len() >= recorded_before.len());
    for (index, (before, after)) in recorded_before.iter().zip(&recorded_after).enumerate() {
        assert_eq!(
            before,
            after,
            "recorded prefix changed at entry {}",
            index + 1
        );
    }
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_collector_history_settled(&history);
    let stored_key = executor
        .external_invocation_key(&worker.agent_id, &key, "builtin_cli")
        .await?;
    assert_eq!(
        history
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(
                        &started.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.invocation_id == stored_key
                    )
            ))
            .count(),
        1,
        "recovery must complete the original invocation exactly once"
    );
    assert!(
        history
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Error(_))),
        "recovery must not record an owner error"
    );
    let metadata = executor.get_worker_metadata(&worker).await?;
    assert_eq!(metadata.retry_count, 0);
    assert_ne!(metadata.status, AgentStatus::Failed);

    let (tool, args) = if lifecycle {
        ("npm", vec!["run", "follow-up", "--silent"])
    } else {
        ("node", vec!["-e", FOLLOW_UP_SCRIPT])
    };
    let next = invoke_cli_tool(
        &executor,
        &caller_component,
        &name,
        tool,
        "/workspace",
        args,
    )
    .await?;
    assert_eq!(next.exit_code, 0, "after recovery: {next:?}");
    assert_eq!(
        String::from_utf8_lossy(&next.stdout),
        String::from_utf8_lossy(FOLLOW_UP_OUTPUT)
    );
    assert!(next.stderr.is_empty(), "after recovery: {next:?}");
    assert_collector_history_settled(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?);
    assert!(effects.try_recv().is_err() && checkpoints.try_next().is_none());
    drop(checkpoints);
    effect_server.abort();
    Ok(())
}

/// Waits until the held calls expose their open attachments, commits the owner oplog and
/// checks that the provider effect is complete while the calls are still open. Returns the
/// stored oplog at that point.
async fn persist_pending_tool_attachments(
    executor: &TestWorkerExecutor,
    worker: &golem_common::model::AgentId,
    owner: &OwnedAgentId,
    open_stdin: bool,
) -> anyhow::Result<Vec<golem_common::model::oplog::OplogEntry>> {
    let open =
        |attachment: &Option<golem_worker_executor::durable_host::tool::ToolAttachmentMetadata>,
         bytes: u64| {
            attachment.as_ref().is_some_and(|attachment| {
                attachment.accepted_bytes >= bytes && !attachment.terminal_selected
            })
        };
    let mut last = None;
    let attachments =
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                last = executor.active_entity_metadata(owner).await;
                if let Some(active) = &last {
                    // `marker-echo` has echoed one stdin chunk and waits for the rest.
                    let echo = !open_stdin
                        || active.tool_operations.operations.iter().any(|operation| {
                            open(&operation.stdin, 3) && open(&operation.stdout, 10)
                        });
                    // `dual-reconstruct` holds partial output on both channels.
                    let held = active.tool_operations.operations.iter().any(|operation| {
                        open(&operation.stdout, 12) && open(&operation.stderr, 12)
                    });
                    if echo && held {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    if attachments.is_err() {
        anyhow::bail!("the held calls did not expose open attachments: {last:#?}");
    }
    executor.commit_oplog(worker).await?;
    let oplog = executor.get_oplog(owner, OplogIndex::INITIAL).await?;
    let terminated = |start: OplogIndex| {
        oplog.iter().any(|entry| match &entry.entry {
            PublicOplogEntry::End(end) => end.start_index == start,
            PublicOplogEntry::Cancelled(cancelled) => cancelled.start_index == start,
            _ => false,
        })
    };
    let starts = |function_name: &str| {
        oplog
            .iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == function_name)
            })
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>()
    };
    // The effect and the checkpoint announcement have both completed.
    let sends = starts("http::client::send");
    anyhow::ensure!(
        sends.len() == 2 && sends.iter().all(|send| terminated(*send)),
        "expected two completed HTTP sends at the checkpoint:\n{}",
        describe_history(&oplog)
    );
    // The JavaScript tool and the held provider calls are still open.
    let expected = 2 + usize::from(open_stdin);
    let open_entities = starts("golem::entity::invoke")
        .into_iter()
        .filter(|start| !terminated(*start))
        .count();
    anyhow::ensure!(
        open_entities == expected,
        "expected {expected} open entity invocations at the checkpoint, found {open_entities}:\n{}",
        describe_history(&oplog)
    );
    Ok(executor.stored_oplog(worker).await)
}

fn describe_history(history: &[PublicOplogEntryWithIndex]) -> String {
    history
        .iter()
        .map(|entry| {
            format!(
                "{} {}",
                entry.oplog_index,
                describe_public_entry(&entry.entry)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Checks a collector owner's history: invocations run one at a time and the last one finishes;
/// every `Start` has exactly one terminal unless its cancelled entity body abandoned it; and every
/// `Start`, `End` and `Cancelled` has an index below the last `AgentInvocationFinished`.
fn assert_collector_history_settled(history: &[PublicOplogEntryWithIndex]) {
    let last_finished = history
        .iter()
        .rfind(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .expect("the owner has completed an invocation")
        .oplog_index;
    let owned = history.to_vec();
    OplogRules::of(history)
        .serial_invocations()
        .calls(Calls::matching(
            "Starts that no cancelled entity abandoned",
            move |entry, _| !collector_call_abandoned_by_entity(&owned, entry),
        ))
        .each_has(Terminals::exactly(1))
        .calls(Calls::all())
        .each_before(last_finished)
        .count_indexed(
            "End or Cancelled at or after last_finished",
            Count::exactly(0),
            move |e| {
                e.oplog_index >= last_finished
                    && matches!(
                        e.entry,
                        PublicOplogEntry::End(_) | PublicOplogEntry::Cancelled(_)
                    )
            },
        )
        .check();
}

fn collector_call_abandoned_by_entity(
    history: &[PublicOplogEntryWithIndex],
    call: &PublicOplogEntryWithIndex,
) -> bool {
    let PublicOplogEntry::Start(start) = &call.entry else {
        return false;
    };
    if !matches!(
        start.function_name.as_str(),
        "golem::tool::streams::tool-output-writer::write" | "clocks::monotonic-clock::wait-for"
    ) || history.iter().any(|entry| match &entry.entry {
        PublicOplogEntry::End(end) => end.start_index == call.oplog_index,
        PublicOplogEntry::Cancelled(cancelled) => cancelled.start_index == call.oplog_index,
        _ => false,
    }) {
        return false;
    }
    let Some(parent) = start
        .parent_start_index
        .filter(|parent| *parent < call.oplog_index)
    else {
        return false;
    };
    if !history.iter().any(|entry| entry.oplog_index == parent &&
        matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == "golem::entity::invoke"))
    {
        return false;
    }
    // A cancelled body owns its abandoned subtree, including a write or timer
    // whose future was destroyed with the body. A normal End cannot own it.
    let mut terminals = history.iter().filter(|entry| match &entry.entry {
        PublicOplogEntry::End(end) => end.start_index == parent,
        PublicOplogEntry::Cancelled(cancelled) => cancelled.start_index == parent,
        _ => false,
    });
    matches!(terminals.next(), Some(entry) if entry.oplog_index > call.oplog_index &&
        matches!(&entry.entry, PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == parent))
        && terminals.next().is_none()
}

#[test]
fn collector_abandonment_requires_the_owning_entity_cancellation() {
    let entry = |index, entry| PublicOplogEntryWithIndex {
        oplog_index: OplogIndex::from_u64(index),
        attribution: PublicOplogEntryAttribution::agent(),
        entry,
    };
    let start = |index, parent: Option<u64>, function: &str| {
        entry(
            index,
            PublicOplogEntry::Start(StartParams {
                timestamp: Timestamp::now_utc(),
                parent_start_index: parent.map(OplogIndex::from_u64),
                function_name: function.to_string(),
                invocation_id: None,
                observational_owner: None,
                request: None,
                durable_function_type: PublicDurableFunctionType::ReadLocal(Empty {}),
                span_started: None,
                denial: None,
            }),
        )
    };
    let cancel = |index, start| {
        entry(
            index,
            PublicOplogEntry::Cancelled(CancelledParams {
                timestamp: Timestamp::now_utc(),
                start_index: OplogIndex::from_u64(start),
                partial: None,
                span_finished: None,
            }),
        )
    };
    let end = |index, start| {
        entry(
            index,
            PublicOplogEntry::End(EndParams {
                timestamp: Timestamp::now_utc(),
                start_index: OplogIndex::from_u64(start),
                response: None,
                forced_commit: false,
                span_finished: None,
                span_attributes: None,
            }),
        )
    };
    for function in [
        "golem::tool::streams::tool-output-writer::write",
        "clocks::monotonic-clock::wait-for",
    ] {
        let parent = start(1, None, "golem::entity::invoke");
        let call = start(2, Some(1), function);
        let history = vec![parent.clone(), call.clone(), cancel(3, 1)];
        assert!(collector_call_abandoned_by_entity(&history, &call));
        assert!(!collector_call_abandoned_by_entity(&history[..2], &call));
        assert!(!collector_call_abandoned_by_entity(&history[1..], &call));
        assert!(!collector_call_abandoned_by_entity(
            &[parent.clone(), call.clone(), end(3, 1)],
            &call
        ));
        assert!(!collector_call_abandoned_by_entity(
            &[parent.clone(), call.clone(), cancel(3, 99)],
            &call
        ));
        assert!(!collector_call_abandoned_by_entity(
            &[parent.clone(), call.clone(), cancel(3, 1), cancel(4, 1)],
            &call
        ));
        assert!(!collector_call_abandoned_by_entity(
            &[parent.clone(), call.clone(), cancel(3, 1), end(4, 2)],
            &call
        ));
        assert!(!collector_call_abandoned_by_entity(
            &[start(1, None, "unrelated"), call.clone(), cancel(3, 1)],
            &call
        ));
        assert!(!collector_call_abandoned_by_entity(
            &history,
            &start(2, None, function)
        ));
        assert!(!collector_call_abandoned_by_entity(
            &history,
            &start(4, Some(1), function)
        ));
        assert!(!collector_call_abandoned_by_entity(
            &history,
            &start(2, Some(1), "unrelated")
        ));
    }
}

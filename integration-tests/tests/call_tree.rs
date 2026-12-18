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

//! `golem invocation trace` over a real tree: Chat I-1 awaits Billing I-2, which calls the
//! `streaming` tool (T-3) and schedules Receipt S-4.

use crate::Tracing;
use golem_cli::call_tree::{
    CallTree, CallTreeCall, CallTreeNode, CallTreeNodeState, CallTreeStop, CallTreeStopReason,
    CallTreeWalk,
};
use golem_cli::oplog_export::export::DEFAULT_MAX_ENTRY_BYTES;
use golem_client::api::InvocationClient;
use golem_client::model::InvocationState;
use golem_common::model::auth::TokenSecret;
use golem_common::model::component::ComponentDto;
use golem_common::model::environment::Environment;
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
    PublicParentInvocation, PublicParentInvocationId,
};
use golem_common::model::{OwnedAgentId, OwnedInvocationId};
use golem_common::{agent_key, data_value};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::registry::{env_path, share_permissions};
use pretty_assertions::assert_eq;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

const MAX_NODES: usize = 100;
const PAGE_SIZE: u64 = 100;
/// How long the test waits for the scheduled receipt to run.
const RECEIPT_WAIT: Duration = Duration::from_secs(60);

struct CallTreeFixture {
    user: TestUserContext<EnvBasedTestDependencies>,
    env: Environment,
    caller: ComponentDto,
    chat: OwnedAgentId,
    billing: OwnedAgentId,
    receipt: OwnedAgentId,
    /// I-1, the `ask` invocation of Chat.
    root: OwnedInvocationId,
    /// I-2 and S-4 as the invocation API lists them in their own agents.
    charge: String,
    send: String,
}

async fn call_tree_fixture(deps: &EnvBasedTestDependencies) -> anyhow::Result<CallTreeFixture> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let caller = user
        .component(&env.id, "golem_it_tool_streaming_rust_caller_release")
        .name("call-tree:caller")
        .store()
        .await?;
    user.component(&env.id, "golem_it_tool_streaming_rust_provider_release")
        .name("call-tree:provider")
        .with_tool_agent_binding("streaming", "TraceBilling")?
        .store()
        .await?;
    let chat_key = agent_key!("TraceChat", "chat");
    let chat = user.start_agent(&caller.id, chat_key.clone()).await?;
    let billing = user
        .start_agent(&caller.id, agent_key!("TraceBilling", "billing"))
        .await?;
    let receipt = user
        .start_agent(&caller.id, agent_key!("TraceReceipt", "receipt"))
        .await?;
    user.invoke_and_await_agent(
        &caller,
        &chat_key,
        "ask",
        data_value!("billing".to_string(), "receipt".to_string()),
    )
    .await?;

    let invocations = deps
        .worker_service()
        .invocation_http_client(&user.token)
        .await;
    let root = invocation_of(&invocations, &env, &chat, "ask").await?;
    let charge = invocation_of(&invocations, &env, &billing, "charge").await?;
    let started = tokio::time::Instant::now();
    let send = loop {
        let page = invocations
            .list_invocations(
                &env.id.0,
                &receipt.agent_id.0,
                Some("send"),
                Some(&[InvocationState::Completed]),
                None,
                None,
                None,
                None,
                None,
            )
            .await?;
        if let Some(send) = page.invocations.first() {
            break send.invocation_id.clone();
        }
        anyhow::ensure!(
            started.elapsed() < RECEIPT_WAIT,
            "the scheduled receipt did not run"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    Ok(CallTreeFixture {
        user,
        env,
        caller,
        chat,
        billing,
        receipt,
        root: root.parse().map_err(anyhow::Error::msg)?,
        charge,
        send,
    })
}

/// The ID of the only invocation of `operation` that the invocation API lists for `agent`.
async fn invocation_of(
    client: &impl InvocationClient,
    env: &Environment,
    agent: &OwnedAgentId,
    operation: &str,
) -> anyhow::Result<String> {
    let page = client
        .list_invocations(
            &env.id.0,
            &agent.agent_id.0,
            Some(operation),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await?;
    let [invocation] = page.invocations.as_slice() else {
        anyhow::bail!(
            "{agent} has {} {operation} invocations",
            page.invocations.len()
        );
    };
    Ok(invocation.invocation_id.clone())
}

/// The call tree below I-1, or the call tree from the root of `from_root`.
async fn trace(
    deps: &EnvBasedTestDependencies,
    fixture: &CallTreeFixture,
    token: &TokenSecret,
    from_root: Option<&str>,
) -> anyhow::Result<CallTree> {
    let client = deps.worker_service().worker_http_client(token).await;
    let walk = CallTreeWalk {
        reads: &client,
        range_reads: &client,
        environment_id: fixture.env.id.0,
        max_nodes: MAX_NODES,
        page_size: PAGE_SIZE,
        max_entry_bytes: DEFAULT_MAX_ENTRY_BYTES,
    };
    match from_root {
        None => walk.walk(&fixture.root).await,
        Some(traced) => {
            walk.walk_from_root(&traced.parse().map_err(anyhow::Error::msg)?)
                .await
        }
    }
}

/// Gives `viewer` the views that a trace needs, and `oplog : read` on `readable`.
async fn share_oplogs(
    fixture: &CallTreeFixture,
    viewer: &TestUserContext<EnvBasedTestDependencies>,
    name: &str,
    readable: &[&OwnedAgentId],
) -> anyhow::Result<()> {
    let prefix = env_path(&fixture.user, &fixture.env);
    let email = viewer.account_email.as_str();
    let mut grants = vec![
        format!("environment({prefix}) @ {email} : view :"),
        format!("component({prefix}/*) @ {email} : view : *"),
        format!("agent({prefix}/*/*) @ {email} : view : *"),
    ];
    grants.extend(readable.iter().map(|agent| {
        format!(
            "oplog({prefix}/{}/{}) @ {email} : read : *",
            fixture.caller.component_name.0, agent.agent_id
        )
    }));
    share_permissions(&fixture.user, viewer, name, grants).await?;
    Ok(())
}

/// The children of `node`, without their own children and start indexes, which the checks of
/// the child nodes cover.
fn shallow(node: &CallTreeNode) -> Vec<CallTreeNode> {
    node.children
        .iter()
        .map(|child| CallTreeNode {
            children: vec![],
            start_index: None,
            ..child.clone()
        })
        .collect()
}

/// The parent that the pending entry and the start of `invocation` record in `oplog`, in this
/// order. `invocation` is `<agent ID>.<UUID>`.
fn recorded_parents(
    oplog: &[PublicOplogEntryWithIndex],
    invocation: &str,
) -> anyhow::Result<Vec<(&'static str, Option<PublicParentInvocation>)>> {
    let invocation: OwnedInvocationId = invocation.parse().map_err(anyhow::Error::msg)?;
    Ok(oplog
        .iter()
        .filter_map(|entry| {
            let (kind, invocation_record) = match &entry.entry {
                PublicOplogEntry::PendingAgentInvocation(pending) => {
                    ("pending", &pending.invocation)
                }
                PublicOplogEntry::AgentInvocationStarted(started) => {
                    ("started", &started.invocation)
                }
                _ => return None,
            };
            match invocation_record {
                PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.invocation_id == invocation.id() =>
                {
                    Some((kind, method.parent_invocation.clone()))
                }
                _ => None,
            }
        })
        .collect())
}

fn parent(invocation_id: &str) -> Option<PublicParentInvocation> {
    Some(PublicParentInvocation::Invocation(
        PublicParentInvocationId {
            invocation_id: invocation_id.to_string(),
        },
    ))
}

#[test]
#[timeout("8m")]
async fn an_invocation_records_the_invocation_whose_code_called_it(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = call_tree_fixture(deps).await?;

    let billing = fixture
        .user
        .get_oplog(&fixture.billing, OplogIndex::INITIAL)
        .await?;
    let receipt = fixture
        .user
        .get_oplog(&fixture.receipt, OplogIndex::INITIAL)
        .await?;

    assert_eq!(
        recorded_parents(&billing, &fixture.charge)?,
        vec![
            ("pending", parent(&fixture.root.to_string())),
            ("started", parent(&fixture.root.to_string())),
        ],
        "I-2 names I-1, which awaited it, before and after it starts"
    );
    assert_eq!(
        recorded_parents(&receipt, &fixture.send)?,
        vec![
            ("pending", parent(&fixture.charge)),
            ("started", parent(&fixture.charge)),
        ],
        "S-4 names I-2, which scheduled it, before and after it starts"
    );
    Ok(())
}

#[test]
#[timeout("8m")]
async fn trace_shows_the_whole_tree_through_a_tool_and_a_schedule(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = call_tree_fixture(deps).await?;

    let tree = trace(deps, &fixture, &fixture.user.token, None).await?;

    assert!(tree.complete);
    let chat = &tree.root;
    assert_eq!(
        (
            chat.call,
            chat.agent_id,
            chat.operation.as_deref(),
            chat.state
        ),
        (
            None,
            fixture.chat.agent_id,
            Some("ask"),
            CallTreeNodeState::Read
        )
    );
    assert_eq!(
        shallow(chat),
        vec![CallTreeNode {
            call: Some(CallTreeCall::Await),
            agent_id: fixture.billing.agent_id,
            invocation_id: Some(fixture.charge.clone()),
            operation: Some("charge".to_string()),
            start_index: None,
            state: CallTreeNodeState::Read,
            traced: false,
            children: vec![],
        }],
        "the awaited call derives the invocation ID that Billing lists"
    );
    let billing = &chat.children[0];
    assert_eq!(
        shallow(billing),
        vec![
            CallTreeNode {
                call: Some(CallTreeCall::Tool),
                agent_id: fixture.billing.agent_id,
                invocation_id: None,
                operation: Some("tool:streaming/no-stream".to_string()),
                start_index: None,
                state: CallTreeNodeState::Read,
                traced: false,
                children: vec![],
            },
            CallTreeNode {
                call: Some(CallTreeCall::Schedule),
                agent_id: fixture.receipt.agent_id,
                invocation_id: Some(fixture.send.clone()),
                operation: Some("send".to_string()),
                start_index: None,
                state: CallTreeNodeState::Read,
                traced: false,
                children: vec![],
            },
        ],
        "the tree continues through the tool call and the schedule of Billing"
    );
    assert!(
        billing.children[0].start_index > billing.start_index,
        "the tool node is the entity Start in the oplog of Billing"
    );
    Ok(())
}

#[test]
#[timeout("8m")]
async fn trace_shows_a_node_without_oplog_read_as_opaque(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = call_tree_fixture(deps).await?;
    let viewer = deps.user().await?;
    // Every agent is visible, and every oplog but Billing's is readable: the receipt that
    // Billing schedules is readable on its own.
    share_oplogs(
        &fixture,
        &viewer,
        "call-tree-without-billing",
        &[&fixture.chat, &fixture.receipt],
    )
    .await?;

    let tree = trace(deps, &fixture, &viewer.token, None).await?;

    assert!(tree.complete);
    assert_eq!(
        (tree.root.operation.as_deref(), tree.root.state),
        (Some("ask"), CallTreeNodeState::Read),
        "Chat stays visible"
    );
    assert_eq!(
        tree.root.children,
        vec![CallTreeNode {
            call: Some(CallTreeCall::Await),
            agent_id: fixture.billing.agent_id,
            invocation_id: None,
            operation: Some("charge".to_string()),
            start_index: None,
            state: CallTreeNodeState::Opaque,
            traced: false,
            children: vec![],
        }],
        "Billing shows only how Chat called it, and neither the tool nor the receipt below it"
    );
    Ok(())
}

#[test]
#[timeout("8m")]
async fn trace_from_root_shows_the_whole_tree_of_a_scheduled_invocation(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = call_tree_fixture(deps).await?;

    let from_root = trace(deps, &fixture, &fixture.user.token, Some(&fixture.send)).await?;
    let mut expected = trace(deps, &fixture, &fixture.user.token, None).await?;
    expected.root.children[0].children[1].traced = true;

    assert_eq!(
        from_root, expected,
        "the climb from S-4 reaches I-1, and the tree is the tree of I-1 with S-4 traced"
    );
    Ok(())
}

#[test]
#[timeout("8m")]
async fn trace_from_root_stops_below_a_parent_without_oplog_read(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = call_tree_fixture(deps).await?;
    let without_billing = deps.user().await?;
    share_oplogs(
        &fixture,
        &without_billing,
        "call-tree-from-root-without-billing",
        &[&fixture.chat, &fixture.receipt],
    )
    .await?;
    let without_chat = deps.user().await?;
    share_oplogs(
        &fixture,
        &without_chat,
        "call-tree-from-root-without-chat",
        &[&fixture.billing, &fixture.receipt],
    )
    .await?;

    let tree = trace(deps, &fixture, &without_billing.token, Some(&fixture.send)).await?;

    assert_eq!(
        tree.stopped_at,
        Some(CallTreeStop {
            agent_id: Some(fixture.billing.agent_id),
            invocation_id: Some(fixture.charge.clone()),
            reason: CallTreeStopReason::Opaque,
        }),
        "the climb names I-2, which S-4 records as its parent"
    );
    assert_eq!(
        (
            tree.root.invocation_id.as_deref(),
            tree.root.traced,
            tree.root.state,
            tree.root.children.len()
        ),
        (
            Some(fixture.send.as_str()),
            true,
            CallTreeNodeState::Read,
            0
        ),
        "S-4 is the root, and the tree shows neither Billing nor Chat above it"
    );

    let tree = trace(deps, &fixture, &without_chat.token, Some(&fixture.send)).await?;

    assert_eq!(
        tree.stopped_at,
        Some(CallTreeStop {
            agent_id: Some(fixture.chat.agent_id),
            invocation_id: Some(fixture.root.to_string()),
            reason: CallTreeStopReason::Opaque,
        })
    );
    let billing = &tree.root;
    assert_eq!(
        (
            billing.call,
            billing.invocation_id.as_deref(),
            billing.traced
        ),
        (None, Some(fixture.charge.as_str()), false),
        "I-2 is the root"
    );
    assert_eq!(
        shallow(billing)
            .iter()
            .map(|child| (child.call, child.traced, child.state))
            .collect::<Vec<_>>(),
        vec![
            (Some(CallTreeCall::Tool), false, CallTreeNodeState::Read),
            (Some(CallTreeCall::Schedule), true, CallTreeNodeState::Read),
        ],
        "the tree below I-2 shows the tool and S-4, which it traces"
    );
    Ok(())
}

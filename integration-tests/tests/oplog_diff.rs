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

//! The diff of two agents or of two invocations (7.5, D17), which the CLI core builds from the
//! oplog pages of the worker service.

use crate::Tracing;
use golem_cli::error::service::ServiceError;
use golem_cli::oplog_diff::{
    DiffAlignment, DiffOperand, DiffPage, DiffPair, DiffResult, read_diff_page,
};
use golem_client::api::WorkerClientLive;
use golem_common::model::agent::OwnedAgentId;
use golem_common::model::oplog::payload::HostResponseP3HttpClientSendResult;
use golem_common::model::oplog::payload::types::SerializableP3HttpClientSendResult;
use golem_common::model::oplog::{
    PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{InvocationId, OplogIndex};
use golem_common::schema::{FromSchema, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use golem_test_framework::local_http::{RawHttpServer, read_request_headers};
use pretty_assertions::assert_eq;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use test_r::{inherit_test_dep, test, timeout};
use tokio::io::AsyncWriteExt;

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

/// The size of the oplog pages that the diff reads. It is small, so that the diff aligns the two
/// invocations over many pages, and their items lie on pages that start at other positions.
const PAGE_SIZE: u64 = 7;
/// The requests that each run of `post_each` sends.
const REQUESTS: u64 = 22;
/// The items of a request with an empty response: the calls `send`, `trailers-write`,
/// `body-transmission`, `consume-body`, and the `consume-body-chunk` that reads the end of the
/// body.
const ITEMS_PER_REQUEST: u64 = 5;
/// The items of a run before its first request, the acceptance and the start, and after its last
/// request, the finish and the settlement.
const ITEMS_AROUND_REQUESTS: u64 = 2;
/// The request of the second run whose response has a body.
const FAILING_REQUEST: u64 = 8;
/// Where the two runs part, counted in items: the first `consume-body-chunk` of the failing
/// request, which reads the body in the second run and the end of the body in the first.
const PARTING_POSITION: u64 =
    ITEMS_AROUND_REQUESTS + (FAILING_REQUEST - 1) * ITEMS_PER_REQUEST + ITEMS_PER_REQUEST;
/// The items of a run whose responses are all empty.
const ITEMS: u64 = 2 * ITEMS_AROUND_REQUESTS + REQUESTS * ITEMS_PER_REQUEST;

/// Every page of the diff of `a` and `b` aligned by call, followed by its cursors: the common
/// part, and every pair.
async fn whole_diff(
    client: &WorkerClientLive,
    a: &DiffOperand,
    b: &DiffOperand,
) -> anyhow::Result<(u64, Vec<DiffPair>)> {
    whole_diff_aligned(client, DiffAlignment::Call, a, b).await
}

/// Every page of the diff of `a` and `b` aligned by `alignment`, as [`whole_diff`] reads them.
async fn whole_diff_aligned(
    client: &WorkerClientLive,
    alignment: DiffAlignment,
    a: &DiffOperand,
    b: &DiffOperand,
) -> anyhow::Result<(u64, Vec<DiffPair>)> {
    let mut pairs = Vec::new();
    let mut cursor = None;
    loop {
        let DiffPage {
            common,
            pairs: page,
            cursor: next,
            ..
        } = read_diff_page(client, a, b, alignment, cursor.as_ref(), PAGE_SIZE).await?;
        pairs.extend(page);
        match next {
            Some(next) => cursor = Some(next),
            None => return Ok((common, pairs)),
        }
    }
}

/// The IDs of the invocations of `method` that the oplog started, in order, with the indexes of
/// their starts.
fn started(oplog: &[PublicOplogEntryWithIndex], method: &str) -> [(InvocationId, OplogIndex); 2] {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.method_name == method =>
                {
                    Some((call.invocation_id, entry.oplog_index))
                }
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>()
        .try_into()
        .expect("two runs of the method")
}

/// The oplog indexes of the `Start` and the `End` of the first `consume-body-chunk` call of the
/// `nth` HTTP request (from 1) that `oplog` records after `after`.
fn first_chunk_of_request(
    oplog: &[PublicOplogEntryWithIndex],
    after: OplogIndex,
    nth: u64,
) -> (OplogIndex, OplogIndex) {
    let starts = |function: &'static str, after: OplogIndex| {
        oplog.iter().filter(move |entry| {
            entry.oplog_index > after
                && matches!(&entry.entry, PublicOplogEntry::Start(start)
                    if start.function_name == function)
        })
    };
    let send = starts("http::client::send", after)
        .nth(nth as usize - 1)
        .expect("the request has a send")
        .oplog_index;
    let start = starts("http::types::response::consume-body-chunk", send)
        .next()
        .expect("the request reads its body")
        .oplog_index;
    let end = oplog
        .iter()
        .find(
            |entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start),
        )
        .expect("the call has an End")
        .oplog_index;
    (start, end)
}

/// A raw HTTP server that answers each request with `200` and an empty body, and the request
/// whose number (from 1, over all runs) `failing` holds with `200` and the body `no`. The
/// responses have no `content-length`, and the server closes the connection after the body, so
/// the two responses have the same status and headers and differ only in the body that the
/// guest reads.
async fn status_server(failing: Arc<AtomicU64>) -> anyhow::Result<RawHttpServer> {
    let (errors, _) = tokio::sync::mpsc::unbounded_channel::<anyhow::Result<()>>();
    let requests = Arc::new(AtomicU64::new(0));
    RawHttpServer::serve(errors, move |mut stream| {
        let requests = requests.clone();
        let failing = failing.clone();
        async move {
            read_request_headers(&mut stream).await?;
            let number = requests.fetch_add(1, Ordering::SeqCst) + 1;
            let body = if number == failing.load(Ordering::SeqCst) {
                "no"
            } else {
                ""
            };
            let response = format!("HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n{body}");
            stream.write_all(response.as_bytes()).await?;
            stream.shutdown().await?;
            Ok(())
        }
    })
    .await
}

/// Two runs of `post_each` on one agent, which send the same requests to one server.
struct PostEachRuns {
    _server: RawHttpServer,
    client: WorkerClientLive,
    oplog: Vec<PublicOplogEntryWithIndex>,
    /// The statuses that each run returned.
    statuses: [Vec<u16>; 2],
    /// The index of the start of each run.
    started: [OplogIndex; 2],
    /// The diff operand of each run.
    operands: [DiffOperand; 2],
}

/// Runs `post_each` twice on one agent. The server answers the request `failing` of the second
/// run with the body `no`, and every other request with an empty body.
async fn run_post_each_twice(
    deps: &EnvBasedTestDependencies,
    failing: Option<u64>,
) -> anyhow::Result<PostEachRuns> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_sdk_rust_release")
        .name("golem-it:agent-sdk-rust")
        .unique()
        .store()
        .await?;
    let failing_request = Arc::new(AtomicU64::new(0));
    let server = status_server(failing_request.clone()).await?;
    let url = format!("http://localhost:{}/post", server.port());
    let agent = agent_key!("SharedTally", "diff");
    let agent_id = user.start_agent(&component.id, agent.clone()).await?;

    let mut statuses = Vec::new();
    for run in 0..2 {
        if run == 1
            && let Some(failing) = failing
        {
            failing_request.store(REQUESTS + failing, Ordering::SeqCst);
        }
        let run = user
            .invoke_and_await_agent(
                &component,
                &agent,
                "post_each",
                data_value!(url.clone(), REQUESTS),
            )
            .await?
            .into_typed::<Vec<u16>>()?;
        statuses.push(run);
    }

    let oplog = user.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let runs = started(&oplog, "post_each");
    let started = runs.map(|(_, index)| index);
    let operands = runs.map(|(invocation, _)| DiffOperand {
        environment_id: agent_id.environment_id,
        agent_id: agent_id.agent_id,
        invocation: Some(invocation),
    });
    let client = user
        .deps
        .worker_service()
        .worker_http_client(&user.token)
        .await;
    Ok(PostEachRuns {
        _server: server,
        client,
        oplog,
        statuses: statuses.try_into().expect("two runs"),
        started,
        operands,
    })
}

/// Two runs of one method that part at their 42nd item report a common part of 41 and the pair
/// at 42: the runs send the same requests, and the server answers one request of the second run
/// with another body. The pair holds the first body read of that request in each run, with the
/// indexes of its `Start` and its `End`. Every position after it is a pair, also where the runs are equal
/// again.
#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn two_runs_that_part_at_their_42nd_item_have_a_common_part_of_41(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let runs = run_post_each_twice(deps, Some(FAILING_REQUEST)).await?;

    let (common, pairs) = whole_diff(&runs.client, &runs.operands[0], &runs.operands[1]).await?;

    assert_eq!(
        runs.statuses,
        [vec![200; REQUESTS as usize], vec![200; REQUESTS as usize]]
    );

    assert_eq!(common, PARTING_POSITION - 1);
    let first_pair = &pairs[0];
    assert_eq!(first_pair.position, PARTING_POSITION);
    let (a, b) = (
        first_pair.a.as_ref().expect("the first run has the item"),
        first_pair.b.as_ref().expect("the second run has the item"),
    );
    for (run, item) in [a, b].into_iter().enumerate() {
        let (start, end) = first_chunk_of_request(&runs.oplog, runs.started[run], FAILING_REQUEST);
        assert_eq!(
            (item.oplog_index, item.end_index),
            (start, Some(end)),
            "the item of run {run} is the first body read of the request whose response differs"
        );
        assert_eq!(item.kind, "End");
        assert_eq!(
            item.function.as_deref(),
            Some("http::types::response::consume-body-chunk")
        );
        assert!(
            matches!(&item.result, Some(DiffResult::Value(_))),
            "the item holds what the read returned"
        );
    }
    assert_eq!(a.request, b.request, "the runs send the same request");
    assert_ne!(a.result, b.result, "the bodies of the two responses differ");
    assert_eq!(
        pairs.iter().map(|pair| pair.position).collect::<Vec<_>>(),
        (PARTING_POSITION..PARTING_POSITION + pairs.len() as u64).collect::<Vec<_>>(),
        "every position from where the runs part is a pair"
    );
    Ok(())
}

/// Two runs that did the same have no pairs, although the worker records the end of a request
/// and the delivery of its completion in an order that the guest does not decide, so their
/// oplog entries can differ in order. Their common part is every item of a run.
#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn two_runs_that_did_the_same_have_no_pairs(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let runs = run_post_each_twice(deps, None).await?;

    let (common, pairs) = whole_diff(&runs.client, &runs.operands[0], &runs.operands[1]).await?;

    assert_eq!(
        runs.statuses,
        [vec![200; REQUESTS as usize], vec![200; REQUESTS as usize]]
    );
    assert_eq!(pairs, vec![]);
    assert_eq!(common, ITEMS);
    Ok(())
}

/// What a diff aligned by entry compares of an oplog entry, as far as the runs of `post_each`
/// need it: the type of the entry, the distance in entries of the run back to the `Start` of its call,
/// the host function of a `Start`, and the request, response or frame that the entry records.
#[derive(Debug, PartialEq)]
struct EntryKey {
    kind: &'static str,
    call: Option<u64>,
    function: Option<String>,
    payload: Option<serde_json::Value>,
}

/// The key of the entry at `at` of `entries`, the entries of one run in `oplog`. An entry of a
/// call names its call by the distance in entries of the run back to the `Start` of the call, so
/// that the entries of the agent between them do not count. The result of an HTTP `send` counts without
/// `recording_complete_at_end`, which the worker sets by timing, and with its headers in the
/// order of their names, which the worker records in the order of a hash map.
fn entry_key(
    oplog: &[PublicOplogEntryWithIndex],
    entries: &[&PublicOplogEntryWithIndex],
    at: usize,
) -> EntryKey {
    use PublicOplogEntry as E;
    let entry = entries[at];
    let call = |start: OplogIndex| {
        entries
            .iter()
            .position(|other| other.oplog_index == start)
            .map(|start| (at - start) as u64)
    };
    let json = |value: &TypedSchemaValue| Some(serde_json::to_value(value).unwrap());
    let result = |start: OplogIndex, value: &TypedSchemaValue| {
        let send = oplog.iter().any(|other| {
            other.oplog_index == start
                && matches!(&other.entry, E::Start(params) if params.function_name == SEND)
        });
        if !send {
            return json(value);
        }
        let result = HostResponseP3HttpClientSendResult::from_value(value.value())
            .expect("a send records its result")
            .result;
        Some(match result {
            SerializableP3HttpClientSendResult::SuccessWithRecordedRequestBody {
                headers, ..
            } => {
                serde_json::json!({
                    "status": headers.status,
                    "headers": headers.headers.into_iter().collect::<BTreeMap<_, _>>(),
                })
            }
            other => serde_json::Value::String(format!("{other:?}")),
        })
    };
    let (call, function, payload) = match &entry.entry {
        E::Start(start) => (
            None,
            Some(start.function_name.clone()),
            start.request.as_ref().and_then(json),
        ),
        E::End(end) => (
            call(end.start_index),
            None,
            end.response
                .as_ref()
                .and_then(|response| result(end.start_index, response)),
        ),
        E::Cancelled(end) => (
            call(end.start_index),
            None,
            end.partial
                .as_ref()
                .and_then(|partial| result(end.start_index, partial)),
        ),
        E::HostStreamFrame(frame) => (call(frame.parent_start_index), None, json(&frame.payload)),
        E::CompletionDelivered(marker) => (call(marker.start_index), None, None),
        E::CompletionDiscarded(marker) => (call(marker.start_index), None, None),
        _ => (None, None, None),
    };
    EntryKey {
        kind: entry.entry.entry_type(),
        call,
        function,
        payload,
    }
}

/// The host function of an HTTP send.
const SEND: &str = "http::client::send";

/// The invocation of each entry of `oplog` that names one: an invocation entry names its
/// invocation, a `Start` belongs to the record that numbers it, the operation that observes it
/// or the scope that it runs in, and an entry of a call belongs to the `Start` of the call.
fn invocations(oplog: &[PublicOplogEntryWithIndex]) -> HashMap<OplogIndex, InvocationId> {
    use PublicOplogEntry as E;
    let method = |invocation: &PublicAgentInvocation| match invocation {
        PublicAgentInvocation::AgentMethodInvocation(call) => Some(call.invocation_id),
        _ => None,
    };
    let mut of = HashMap::new();
    for entry in oplog {
        let invocation = match &entry.entry {
            E::PendingAgentInvocation(params) => method(&params.invocation),
            E::AgentInvocationStarted(params) => method(&params.invocation),
            E::AgentInvocationReturned(params) => Some(params.invocation_id),
            E::AgentInvocationFinished(params) => Some(params.invocation_id),
            E::AgentInvocationFailed(params) => Some(params.invocation_id),
            E::AgentInvocationSettled(params) => Some(params.invocation_id),
            E::Start(params) => params
                .invocation_id
                .map(|id| id.anchor)
                .or(params.observational_owner)
                .or(params.parent_start_index)
                .and_then(|owner| of.get(&owner).copied()),
            E::End(params) => of.get(&params.start_index).copied(),
            E::Cancelled(params) => of.get(&params.start_index).copied(),
            E::HostStreamFrame(params) => of.get(&params.parent_start_index).copied(),
            E::CompletionDelivered(params) => of.get(&params.start_index).copied(),
            E::CompletionDiscarded(params) => of.get(&params.start_index).copied(),
            _ => None,
        };
        if let Some(invocation) = invocation {
            of.insert(entry.oplog_index, invocation);
        }
    }
    of
}

/// The entries of `oplog` that belong to `invocation`, in oplog order.
fn entries_of_run(
    oplog: &[PublicOplogEntryWithIndex],
    invocation: InvocationId,
) -> Vec<&PublicOplogEntryWithIndex> {
    let of = invocations(oplog);
    let entries = oplog
        .iter()
        .filter(|entry| of.get(&entry.oplog_index) == Some(&invocation))
        .collect::<Vec<_>>();
    assert!(
        matches!(
            entries.last().map(|entry| &entry.entry),
            Some(PublicOplogEntry::AgentInvocationSettled(_))
        ),
        "the invocation settles"
    );
    entries
}

/// Aligned by entry, two runs of one method part at the first entry that differs in its type,
/// its call, its host function or what it records, where an entry of a call names its call by
/// the distance back to its `Start`. That entry is at or before the first body read of the
/// request whose response differs. The expectation comes from the raw oplog of both runs.
#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn aligned_by_entry_two_runs_part_at_their_first_entry_that_differs(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let runs = run_post_each_twice(deps, Some(FAILING_REQUEST)).await?;

    let (common, pairs) = whole_diff_aligned(
        &runs.client,
        DiffAlignment::Entry,
        &runs.operands[0],
        &runs.operands[1],
    )
    .await?;

    let entries = runs
        .operands
        .map(|operand| entries_of_run(&runs.oplog, operand.invocation.expect("an invocation")));
    let keys = entries.each_ref().map(|entries| {
        (0..entries.len())
            .map(|at| entry_key(&runs.oplog, entries, at))
            .collect::<Vec<_>>()
    });
    let parting = keys[0]
        .iter()
        .zip(&keys[1])
        .take_while(|(a, b)| a == b)
        .count()
        + 1;
    let (_, failing_read) = first_chunk_of_request(&runs.oplog, runs.started[1], FAILING_REQUEST);
    let failing_position = entries[1]
        .iter()
        .position(|entry| entry.oplog_index == failing_read)
        .expect("the run reads the body")
        + 1;

    assert_eq!(common, parting as u64 - 1);
    let first_pair = &pairs[0];
    assert_eq!(first_pair.position, parting as u64);
    assert_eq!(
        (
            first_pair.a.as_ref().map(|item| item.oplog_index),
            first_pair.b.as_ref().map(|item| item.oplog_index),
        ),
        (
            entries[0].get(parting - 1).map(|entry| entry.oplog_index),
            entries[1].get(parting - 1).map(|entry| entry.oplog_index),
        ),
        "the first pair holds the entries at the position in each run"
    );
    assert_eq!(
        common + pairs.len() as u64,
        entries[0].len().max(entries[1].len()) as u64,
        "the diff aligns every entry of both runs"
    );
    assert!(
        parting <= failing_position,
        "the runs part at {parting}, after the failing body read at {failing_position}"
    );
    Ok(())
}

/// The error of a failed diff, as the service returned it.
fn service_error(error: anyhow::Error) -> (Option<String>, String) {
    let error = error
        .downcast::<ServiceError>()
        .expect("the diff fails with the service's error");
    (error.error_code().map(str::to_string), error.render())
}

/// A diff needs `oplog : read` on both operands: a caller who may read only one of the two
/// agents gets no page, in either order, and the error of a read of the other agent alone.
#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn a_diff_with_oplog_read_on_only_one_operand_is_denied(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let owner = deps.user().await?;
    let caller = deps.user().await?;
    let mut agents = Vec::<OwnedAgentId>::new();
    for user in [&owner, &caller] {
        let (_, env) = user.app_and_env().await?;
        let component = user
            .component(&env.id, "golem_it_agent_sdk_rust_release")
            .name("golem-it:agent-sdk-rust")
            .unique()
            .store()
            .await?;
        let agent = agent_key!("SharedTally", "one-sided");
        agents.push(user.start_agent(&component.id, agent).await?);
    }
    let operand = |agent_id: &OwnedAgentId| DiffOperand {
        environment_id: agent_id.environment_id,
        agent_id: agent_id.agent_id,
        invocation: None,
    };
    let (unreadable, readable) = (operand(&agents[0]), operand(&agents[1]));
    let client = caller
        .deps
        .worker_service()
        .worker_http_client(&caller.token)
        .await;

    let alone = golem_cli::timeline::read_timeline_page(
        &client,
        &unreadable.environment_id,
        &unreadable.agent_id,
        None,
        None,
        PAGE_SIZE,
    )
    .await
    .expect_err("the caller may not read the owner's agent");
    let denied = service_error(alone);

    let (common, pairs) = whole_diff(&client, &readable, &readable).await?;
    assert!(common > 0 && pairs.is_empty(), "an agent equals itself");
    for (a, b) in [(&unreadable, &readable), (&readable, &unreadable)] {
        let error = read_diff_page(&client, a, b, DiffAlignment::Call, None, PAGE_SIZE)
            .await
            .expect_err("a diff with one unreadable operand is denied");
        assert_eq!(service_error(error), denied);
    }
    Ok(())
}

/// A diff cursor expects the incarnation of each agent that the first page read. The cursor of
/// the first page reads the next page, and after either agent is deleted and created again with
/// the same ID, the same cursor fails as `AGENT_NOT_FOUND`.
#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn a_diff_cursor_is_refused_after_one_agent_is_created_again(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_sdk_rust_release")
        .name("golem-it:agent-sdk-rust")
        .unique()
        .store()
        .await?;
    let client = user
        .deps
        .worker_service()
        .worker_http_client(&user.token)
        .await;
    for (recreated, names) in [(0, ["a-first", "b-first"]), (1, ["a-second", "b-second"])] {
        let mut agents = Vec::<OwnedAgentId>::new();
        for name in names {
            agents.push(
                user.start_agent(&component.id, agent_key!("SharedTally", name))
                    .await?,
            );
        }
        let operands = agents
            .iter()
            .map(|agent_id| DiffOperand {
                environment_id: agent_id.environment_id,
                agent_id: agent_id.agent_id,
                invocation: None,
            })
            .collect::<Vec<_>>();
        let (a, b) = (&operands[0], &operands[1]);
        let first = read_diff_page(&client, a, b, DiffAlignment::Entry, None, 1).await?;
        let cursor = first.cursor.expect("the oplogs go on after one entry");
        read_diff_page(&client, a, b, DiffAlignment::Entry, Some(&cursor), 1).await?;

        user.delete_worker(&agents[recreated]).await?;
        user.start_agent(&component.id, agent_key!("SharedTally", names[recreated]))
            .await?;

        let error = read_diff_page(&client, a, b, DiffAlignment::Entry, Some(&cursor), 1)
            .await
            .expect_err("a cursor of the earlier incarnation");
        assert_eq!(
            service_error(error).0.as_deref(),
            Some("AGENT_NOT_FOUND"),
            "agent {recreated}"
        );
    }
    Ok(())
}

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

use super::*;
use crate::error::service::{ServiceErrorKind, ServiceErrorResponse};
use golem_common::model::account::AccountId;
use golem_common::model::caller::{
    AccountAuthentication, Pair, PublicAccountPrincipal, PublicPrincipal,
};
use golem_common::model::card::{PublicInvocationWalletPin, WalletVersionToken};
use golem_common::model::invocation_context::TraceId;
use golem_common::model::lucene::CompiledQuery;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::public_oplog_entry::*;
use golem_common::model::oplog::{
    AgentMethodInvocationParameters, DurableInvocationId, LogLevel, OplogErrorKind,
    PublicAgentEntity, PublicAgentEntityKind, PublicDurableFunctionType, PublicEntityCallMode,
    PublicEntityInvocation, PublicEntityInvocationContext,
};
use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};
use golem_schema::Empty;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use test_r::test;
use uuid::Uuid;

const AGENT: AgentId = AgentId(Uuid::from_u128(0xa6e7));

fn invocation(n: u128) -> InvocationId {
    InvocationId(Uuid::from_u128(n))
}

fn reference(n: u128) -> Option<String> {
    Some(OwnedInvocationId::new(AGENT, invocation(n)).to_string())
}

fn account(n: u128) -> PublicCaller {
    let principal = PublicPrincipal::Account(PublicAccountPrincipal {
        pair: Pair::new("https://golem.example", format!("account:{n}")),
        account_id: AccountId(Uuid::from_u128(n)),
        authentication: AccountAuthentication::ApiToken,
    });
    PublicCaller {
        original: principal.clone(),
        immediate: principal,
        tokens: vec![],
    }
}

fn at(index: u64) -> OplogIndex {
    OplogIndex::from_u64(index)
}

fn timestamp(index: u64) -> Timestamp {
    Timestamp::from(index * 1000)
}

fn method(id: u128, name: &str) -> PublicAgentInvocation {
    PublicAgentInvocation::AgentMethodInvocation(AgentMethodInvocationParameters {
        invocation_id: invocation(id),
        method_name: name.to_string(),
        function_input: TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::string()),
            SchemaValue::String(String::new()),
        ),
        trace_id: TraceId::generate(),
        trace_states: vec![],
        invocation_context: vec![],
        caller: account(1),
    })
}

fn started(index: u64, id: u128, name: &str) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
        timestamp: timestamp(index),
        invocation: method(id, name),
        wallet_pin: PublicInvocationWalletPin {
            wallet_token: WalletVersionToken {
                wallet_id_hash: [0; 32],
                generation: 1,
            },
            scope_card_id: None,
        },
    });
    (at(index), entry)
}

fn scheduled(index: u64, id: u128, name: &str) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
        timestamp: timestamp(index),
        invocation: method(id, name),
        not_before: Some(timestamp(1_000_000)),
    });
    (at(index), entry)
}

fn finished(index: u64, id: u128) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
        timestamp: timestamp(index),
        invocation_id: invocation(id),
        result: golem_common::model::oplog::PublicAgentInvocationResult::ManualUpdate(Empty {}),
        method_name: None,
        consumed_fuel: 0,
        component_revision: golem_common::model::component::ComponentRevision::INITIAL,
    });
    (at(index), entry)
}

/// A `Start` of `function`, numbered under the record at `anchor`.
fn start(index: u64, function: &str, anchor: Option<u64>) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::Start(StartParams {
        timestamp: timestamp(index),
        parent_start_index: None,
        function_name: function.to_string(),
        invocation_id: anchor.map(|anchor| DurableInvocationId::new(at(anchor), 0)),
        observational_owner: None,
        request: None,
        durable_function_type: PublicDurableFunctionType::WriteRemote(Empty {}),
        span_started: None,
        denial: None,
    });
    (at(index), entry)
}

/// A `Start` of `function` without an invocation ID: a call that a custom durable operation
/// observes names that operation's `Start` as its `observational_owner`, and a call of a host
/// task names the scope that it runs in as its `parent_start_index`.
fn owned_start(
    index: u64,
    function: &str,
    observational_owner: Option<u64>,
    parent_start_index: Option<u64>,
) -> (OplogIndex, PublicOplogEntry) {
    let (index, mut entry) = start(index, function, None);
    if let PublicOplogEntry::Start(params) = &mut entry {
        params.observational_owner = observational_owner.map(at);
        params.parent_start_index = parent_start_index.map(at);
    }
    (index, entry)
}

fn interrupted(index: u64, actor: Option<u128>) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::Interrupted(InterruptedParams {
        timestamp: timestamp(index),
        requester: actor.map(account),
    });
    (at(index), entry)
}

fn resumed(index: u64, actor: Option<u128>) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::Resumed(ResumedParams {
        timestamp: timestamp(index),
        requester: actor.map(account),
    });
    (at(index), entry)
}

fn resume_requested(index: u64, actor: u128) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::ResumeRequested(ResumeRequestedParams {
        timestamp: timestamp(index),
        requester: account(actor),
    });
    (at(index), entry)
}

fn crashed(index: u64, actor: u128) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::SimulatedCrash(SimulatedCrashParams {
        timestamp: timestamp(index),
        requester: account(actor),
    });
    (at(index), entry)
}

fn cancelled(index: u64, id: u128, actor: Option<u128>) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::CancelPendingInvocation(CancelPendingInvocationParams {
        timestamp: timestamp(index),
        invocation_id: invocation(id),
        requester: actor.map(account),
    });
    (at(index), entry)
}

fn control(action: &str, actor: u128) -> TimelineEvent {
    TimelineEvent::Control {
        action: action.to_string(),
        actor: account(actor),
    }
}

fn entry(index: u64, invocation_id: Option<u128>, event: TimelineEvent) -> TimelineEntry {
    TimelineEntry {
        oplog_index: at(index),
        timestamp: timestamp(index),
        invocation_id: invocation_id.and_then(reference),
        event,
    }
}

fn step(phase: InvocationPhase, operation: Option<&str>) -> TimelineEvent {
    TimelineEvent::Invocation {
        phase,
        operation: operation.map(str::to_string),
        caller: operation.map(|_| account(1)),
        error: None,
    }
}

fn wait(function: &str) -> TimelineEvent {
    TimelineEvent::Wait {
        function: function.to_string(),
        denial: None,
    }
}

fn call(function: &str) -> TimelineEvent {
    TimelineEvent::Call {
        function: function.to_string(),
        denial: None,
    }
}

/// Builds the timeline of `page`, reading anchors outside it from `oplog`. Returns the
/// timeline and the indexes it read.
async fn build(
    invocation: Option<InvocationId>,
    page: Vec<(OplogIndex, PublicOplogEntry)>,
    oplog: Vec<(OplogIndex, PublicOplogEntry)>,
) -> (Vec<TimelineEntry>, Vec<OplogIndex>) {
    let page = page
        .into_iter()
        .map(|(index, entry)| (index, PublicOplogEntryAttribution::agent(), entry))
        .collect();
    build_attributed(invocation, page, oplog).await
}

/// [`build`] of a page whose entries have their attributions.
async fn build_attributed(
    invocation: Option<InvocationId>,
    page: Vec<(OplogIndex, PublicOplogEntryAttribution, PublicOplogEntry)>,
    oplog: Vec<(OplogIndex, PublicOplogEntry)>,
) -> (Vec<TimelineEntry>, Vec<OplogIndex>) {
    let oplog = oplog.into_iter().collect::<BTreeMap<_, _>>();
    let mut entries = PageEntries::default();
    for (index, attribution, entry) in &page {
        entries.add(*index, attribution, entry);
    }
    let mut reads = Vec::new();
    let timeline = entries
        .into_timeline(AGENT, invocation, async |index| {
            assert!(!reads.contains(&index), "{index} is read twice");
            reads.push(index);
            Ok(oplog.get(&index).cloned())
        })
        .await
        .unwrap();
    (timeline, reads)
}

/// The calls of an invocation keep its ID when another invocation started after it: a call
/// that the first invocation makes after the second started, and a call in the body of a
/// tool that the first invocation called, belong to the first.
#[test]
async fn calls_belong_to_the_invocation_that_numbers_them() {
    let page = vec![
        started(1, 0xa, "first"),
        start(2, "golem::api::get_promise_result", Some(1)),
        started(3, 0xb, "second"),
        start(4, "golem::entity::invoke", Some(1)),
        start(5, "http::client::send", Some(4)),
        start(6, "filesystem::types::descriptor::stat", Some(3)),
        start(7, "clocks::monotonic-clock::wait-for", Some(3)),
        finished(8, 0xa),
        start(9, "io::poll::poll", None),
    ];

    let (timeline, reads) = build(None, page, vec![]).await;

    assert_eq!(
        timeline,
        vec![
            entry(1, Some(0xa), step(InvocationPhase::Started, Some("first"))),
            entry(2, Some(0xa), wait("golem::api::get_promise_result")),
            entry(3, Some(0xb), step(InvocationPhase::Started, Some("second"))),
            entry(4, Some(0xa), call("golem::entity::invoke")),
            entry(5, Some(0xa), call("http::client::send")),
            entry(7, Some(0xb), wait("clocks::monotonic-clock::wait-for")),
            entry(8, Some(0xa), step(InvocationPhase::Finished, None)),
            entry(9, None, wait("io::poll::poll")),
        ]
    );
    assert_eq!(reads, vec![], "every anchor is on the page");
}

/// A call without an invocation ID belongs to the invocation of its owner: the custom durable
/// operation that observes it (`observational_owner`), or else the scope that its host task
/// runs in (`parent_start_index`). The owner can itself be a nested custom operation, on the
/// page or not.
#[test]
async fn calls_without_an_invocation_id_belong_to_the_invocation_of_their_owner() {
    let custom = start(2, "golem-it::woken", Some(1));
    let nested = owned_start(4, "golem-it::nested", Some(2), None);
    let calls = vec![
        started(1, 0xa, "first"),
        started(3, 0xb, "second"),
        owned_start(6, "http::client::send", Some(4), None),
        owned_start(7, "golem::entity::invoke", None, Some(2)),
    ];
    let expected = vec![
        entry(1, Some(0xa), step(InvocationPhase::Started, Some("first"))),
        entry(3, Some(0xb), step(InvocationPhase::Started, Some("second"))),
        entry(6, Some(0xa), call("http::client::send")),
        entry(7, Some(0xa), call("golem::entity::invoke")),
    ];

    let mut page = calls.clone();
    page.extend([custom.clone(), nested.clone()]);
    page.sort_by_key(|(index, _)| *index);
    let (on_page, reads) = build(None, page, vec![]).await;
    assert_eq!(on_page, expected);
    assert_eq!(reads, vec![], "every owner is on the page");

    let oplog = vec![custom, nested];
    let (off_page, reads) = build(None, calls.clone(), oplog.clone()).await;
    assert_eq!(off_page, expected);
    assert_eq!(reads, vec![at(4), at(2)]);

    let (of_invocation, _) = build(Some(invocation(0xa)), calls, oplog).await;
    assert_eq!(
        of_invocation,
        vec![
            expected[0].clone(),
            expected[2].clone(),
            expected[3].clone()
        ]
    );
}

/// An error that an entity body writes belongs to the invocation that called the entity, also
/// when the entity's `Start` is not on the page. An in-function retry inside a tool records the
/// key of the tool's Store as the invocation ID of its error, and that key names no invocation of
/// the agent. An error of the agent keeps the invocation ID that it names.
#[test]
async fn an_error_in_an_entity_belongs_to_the_invocation_that_called_the_entity() {
    let error = |index: u64, invocation_id: u128| {
        PublicOplogEntry::Error(ErrorParams {
            timestamp: timestamp(index),
            kind: OplogErrorKind::Invocation,
            invocation_id: Some(invocation(invocation_id)),
            error: "connection reset".to_string(),
            retry_from: at(index),
            retry_policy_state: None,
            retry_at: None,
            retrying_start_index: Some(at(index - 1)),
        })
    };
    let in_tool = PublicOplogEntryAttribution::entity(PublicEntityInvocationContext {
        invocation: PublicEntityInvocation {
            entity: PublicAgentEntity {
                kind: PublicAgentEntityKind::Tool,
                name: "fetch".to_string(),
            },
            start_index: at(4),
            call_mode: PublicEntityCallMode::Synchronous,
            operation: None,
            env_overlay: None,
        },
        ancestors: vec![],
    });
    let page = vec![
        (
            at(1),
            PublicOplogEntryAttribution::agent(),
            started(1, 0xa, "first").1,
        ),
        (
            at(3),
            PublicOplogEntryAttribution::agent(),
            started(3, 0xb, "second").1,
        ),
        (at(6), in_tool, error(6, 0xe1)),
        (at(7), PublicOplogEntryAttribution::agent(), error(7, 0xb)),
    ];
    let oplog = vec![start(4, "golem::entity::invoke", Some(1))];
    let error_event = TimelineEvent::Error {
        error: "connection reset".to_string(),
    };

    let (agent, reads) = build_attributed(None, page.clone(), oplog.clone()).await;
    assert_eq!(
        agent,
        vec![
            entry(1, Some(0xa), step(InvocationPhase::Started, Some("first"))),
            entry(3, Some(0xb), step(InvocationPhase::Started, Some("second"))),
            entry(6, Some(0xa), error_event.clone()),
            entry(7, Some(0xb), error_event.clone()),
        ]
    );
    assert_eq!(reads, vec![at(4)]);

    let (of_invocation, _) = build_attributed(Some(invocation(0xa)), page, oplog).await;
    assert_eq!(
        of_invocation,
        vec![
            entry(1, Some(0xa), step(InvocationPhase::Started, Some("first"))),
            entry(6, Some(0xa), error_event),
        ]
    );
}

/// An anchor that is not on the page is read by its index, once, and a chain of anchors is
/// followed up to the invocation's start. An anchor below the retained start of the oplog
/// leaves the call without an invocation.
#[test]
async fn anchors_outside_the_page_are_read_by_their_index() {
    let page = vec![
        start(10, "golem::rpc::wasm-rpc::invoke_and_await", Some(7)),
        start(11, "golem::rpc::invocation::await", Some(7)),
        start(12, "http::client::send", Some(1)),
    ];
    let oplog = vec![
        started(2, 0xc, "third"),
        start(7, "custom-durable-invocation", Some(2)),
    ];

    let (timeline, reads) = build(None, page, oplog).await;

    assert_eq!(
        timeline,
        vec![
            entry(
                10,
                Some(0xc),
                call("golem::rpc::wasm-rpc::invoke_and_await")
            ),
            entry(11, Some(0xc), wait("golem::rpc::invocation::await")),
            entry(12, None, call("http::client::send")),
        ]
    );
    assert_eq!(reads, vec![at(7), at(2), at(1)]);
}

/// A chain of anchors ends without an invocation at an anchor that is not an earlier record
/// or not a `Start`, and reads no index twice.
#[test]
async fn a_chain_of_anchors_ends_at_an_anchor_that_does_not_lead_up() {
    let page = vec![
        start(20, "golem::entity::invoke", Some(7)),
        start(21, "golem::entity::invoke", Some(8)),
        start(22, "golem::entity::invoke", Some(9)),
    ];
    let oplog = vec![
        start(7, "custom-durable-invocation", Some(7)),
        start(8, "custom-durable-invocation", Some(11)),
        start(11, "custom-durable-invocation", Some(8)),
        (
            at(9),
            PublicOplogEntry::Log(LogParams {
                timestamp: timestamp(9),
                level: LogLevel::Info,
                context: String::new(),
                message: String::new(),
                trace_context: None,
            }),
        ),
    ];

    let (timeline, reads) = build(None, page, oplog).await;

    assert_eq!(
        timeline,
        vec![
            entry(20, None, call("golem::entity::invoke")),
            entry(21, None, call("golem::entity::invoke")),
            entry(22, None, call("golem::entity::invoke")),
        ]
    );
    assert_eq!(reads, vec![at(7), at(8), at(9)]);
}

fn service_error(code: &str) -> ServiceError {
    ServiceError {
        service_name: "Worker",
        kind: ServiceErrorKind::ErrorResponse(ServiceErrorResponse {
            status_code: 409,
            errors: vec![code.to_string()],
            code: Some(code.to_string()),
            additional_fields: Default::default(),
        }),
    }
}

/// A read of an anchor below the retained start of the oplog gives no entry; any other
/// failed read fails the page.
#[test]
fn only_an_expired_anchor_reads_as_no_entry() {
    let entry = start(7, "golem::entity::invoke", None).1;

    assert_eq!(retained(Ok(entry.clone())).unwrap(), Some(entry));
    assert_eq!(
        retained(Err(service_error(error_code::OPLOG_EXPIRED))).unwrap(),
        None
    );
    let failure = retained(Err(service_error("AGENT_NOT_FOUND"))).unwrap_err();
    assert_eq!(
        failure.downcast_ref::<ServiceError>().unwrap().error_code(),
        Some("AGENT_NOT_FOUND")
    );
}

/// A control is the entry of its effect with a requester. The timeline of an invocation has
/// the entries of that invocation, with the cancel of it and its actor; an interrupt, a resume
/// and a crash of the agent are the agent's own entries. A resume that writes no `Resumed`
/// writes a `ResumeRequested`, which is also a resume of the agent. The executor's own
/// interrupt, resume and cancel have no requester: the interrupt and the resume are not on the
/// timeline, and the cancel is a step of its invocation.
#[test]
async fn the_cancel_of_an_invocation_is_on_its_timeline_with_its_actor() {
    let page = vec![
        started(1, 0xa, "first"),
        scheduled(2, 0xd, "later"),
        scheduled(3, 0xe, "other"),
        interrupted(4, Some(7)),
        interrupted(5, None),
        resumed(6, Some(9)),
        resumed(7, None),
        crashed(8, 6),
        cancelled(9, 0xd, Some(8)),
        cancelled(10, 0xe, None),
        (
            at(11),
            PublicOplogEntry::Log(LogParams {
                timestamp: timestamp(11),
                level: LogLevel::Info,
                context: String::new(),
                message: "control".to_string(),
                trace_context: None,
            }),
        ),
        resume_requested(12, 5),
    ];

    let (agent, _) = build(None, page.clone(), vec![]).await;
    let (of_invocation, _) = build(Some(invocation(0xd)), page, vec![]).await;

    let invocation_entries = vec![
        entry(
            2,
            Some(0xd),
            step(InvocationPhase::Scheduled, Some("later")),
        ),
        entry(9, Some(0xd), control("cancel-invocation", 8)),
    ];
    assert_eq!(
        agent,
        vec![
            entry(1, Some(0xa), step(InvocationPhase::Started, Some("first"))),
            invocation_entries[0].clone(),
            entry(
                3,
                Some(0xe),
                step(InvocationPhase::Scheduled, Some("other"))
            ),
            entry(4, None, control("interrupt", 7)),
            entry(6, None, control("resume", 9)),
            entry(8, None, control("simulate-crash", 6)),
            invocation_entries[1].clone(),
            entry(10, Some(0xe), step(InvocationPhase::Cancelled, None)),
            entry(12, None, control("resume", 5)),
        ]
    );
    assert_eq!(of_invocation, invocation_entries);
}

/// A timeline shows the waits and the calls that the executor records: a websocket receive and
/// the wait for a closed tool input are waits, a rejected tool call is shown as rejected, and
/// the creation of a timer and the observed tool RPC functions are not shown. A denied call
/// shows its denial.
#[test]
fn the_timeline_shows_the_recorded_waits_and_calls() {
    let event = |function: &str, denial: Option<&str>| {
        let (_, mut entry) = start(1, function, None);
        if let PublicOplogEntry::Start(params) = &mut entry {
            params.denial = denial.map(str::to_string);
        }
        classify(&PublicOplogEntryAttribution::agent(), &entry).map(|(event, _)| event)
    };
    let wait = |function: &str| TimelineEvent::Wait {
        function: function.to_string(),
        denial: None,
    };

    for function in [
        "golem:websocket/client::receive",
        "golem:websocket/client::receive-with-timeout",
        "golem::tool::host::tool-stdin-closed::wait",
    ] {
        assert_eq!(event(function, None), Some(wait(function)), "{function}");
    }
    for function in [
        "monotonic_clock::subscribe_duration",
        "golem::tool::host::tool-rpc::invoke-and-await",
        "golem::tool::host::tool-rpc::invoke",
        "golem::tool::host::tool-rpc::async-invoke-and-await",
    ] {
        assert_eq!(event(function, None), None, "{function}");
    }
    assert_eq!(
        event("golem::tool::internal::invocation-rejected", None),
        Some(TimelineEvent::RejectedCall {
            function: "golem::tool::internal::invocation-rejected".to_string(),
            denial: None,
        })
    );
    assert_eq!(
        event("http::client::send", Some("the destination is not allowed")),
        Some(TimelineEvent::Call {
            function: "http::client::send".to_string(),
            denial: Some("the destination is not allowed".to_string()),
        })
    );
}

/// Each function name that a timeline shows is the name of a host function, so a misspelled
/// name cannot hide its calls.
#[test]
fn the_shown_functions_are_host_functions() {
    for name in WAITS.iter().chain(CALLS).chain(REJECTED_CALLS) {
        assert!(
            !matches!(HostFunctionName::from(*name), HostFunctionName::Custom(_)),
            "{name} is not a host function"
        );
    }
}

/// The query of a timeline selects every entry that a timeline shows, and not a call of
/// another function whose name contains a shown one, nor an entry that only quotes a shown
/// name.
#[test]
fn the_query_selects_the_shown_entries() {
    let query = CompiledQuery::parse(&timeline_query()).unwrap();
    let shown = [
        started(1, 0xa, "first").1,
        scheduled(2, 0xd, "later").1,
        finished(3, 0xa).1,
        interrupted(4, Some(7)).1,
        resumed(4, Some(7)).1,
        resume_requested(4, 7).1,
        crashed(4, 7).1,
        cancelled(4, 0xd, Some(7)).1,
        cancelled(4, 0xd, None).1,
        start(5, "golem::api::get_promise_result", Some(1)).1,
        start(6, "http::client::send", Some(1)).1,
    ];
    for entry in &shown {
        assert!(entry.matches(&query), "{entry:?}");
    }
    let log = |message: &str| {
        PublicOplogEntry::Log(LogParams {
            timestamp: timestamp(7),
            level: LogLevel::Info,
            context: String::new(),
            message: message.to_string(),
            trace_context: None,
        })
    };
    let hidden = [
        start(7, "golem::api::get_promise_result_of_other", Some(1)).1,
        log("golem::api::get_promise_result"),
        log("control"),
        interrupted(8, None).1,
        resumed(8, None).1,
    ];
    for entry in &hidden {
        assert!(!entry.matches(&query), "{entry:?}");
    }
}

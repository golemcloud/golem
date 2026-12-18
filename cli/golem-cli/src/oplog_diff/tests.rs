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
use golem_common::model::Timestamp;
use golem_common::model::account::AccountId;
use golem_common::model::caller::{
    AccountAuthentication, Pair, PublicAccountPrincipal, PublicCaller, PublicPrincipal,
};
use golem_common::model::card::{PublicInvocationWalletPin, WalletVersionToken};
use golem_common::model::component::ComponentRevision;
use golem_common::model::invocation_context::TraceId;
use golem_common::model::oplog::payload::types::{
    SerializableHttpErrorCode, SerializableP3HttpClientSendResult,
    SerializableP3HttpRequestBodyFrame, SerializableResponseHeaders,
};
use golem_common::model::oplog::payload::{
    HostRequestP3HttpClientRequestBodyFrame, HostResponseP3HttpClientSendResult,
};
use golem_common::model::oplog::public_oplog_entry::*;
use golem_common::model::oplog::{
    AgentInvocationOutputParameters, AgentMethodInvocationParameters, DurableInvocationId,
    HostStreamKind, PublicAgentInvocation, PublicAgentInvocationResult, PublicDurableFunctionType,
    PublicOplogEntryWithIndex, PublicOplogPageEntry,
};
use golem_common::schema::IntoTypedSchemaValue;
use golem_common::schema::validation::validate_value;
use golem_schema::Empty;
use pretty_assertions::assert_eq;
use sha2::Digest;
use std::collections::BTreeMap;
use test_r::test;
use uuid::Uuid;

fn at(index: u64) -> OplogIndex {
    OplogIndex::from_u64(index)
}

fn text_value(text: &str) -> TypedSchemaValue {
    TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::string()),
        SchemaValue::String(text.to_string()),
    )
}

fn caller(n: u128) -> PublicCaller {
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

// ── Entries of one page ─────────────────────────────────────────────

fn started(index: u64, id: u128, input: &str) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
        timestamp: Timestamp::from(index * 1000 + id as u64),
        invocation_id: InvocationId(Uuid::from_u128(id)),
        invocation: PublicAgentInvocation::AgentMethodInvocation(AgentMethodInvocationParameters {
            invocation_id: InvocationId(Uuid::from_u128(id)),
            method_name: "run".to_string(),
            function_input: text_value(input),
            trace_id: TraceId::generate(),
            trace_states: vec![],
            invocation_context: vec![],
            caller: caller(id),
            parent_invocation: None,
        }),
        wallet_pin: PublicInvocationWalletPin {
            wallet_token: WalletVersionToken {
                wallet_id_hash: [0; 32],
                generation: 1,
            },
            scope_card_id: None,
        },
        ancestors: vec![],
    });
    (at(index), entry)
}

/// A `Start` of `function` with `request`, numbered under the record at `anchor`.
fn start(
    index: u64,
    function: &str,
    request: &str,
    anchor: Option<u64>,
) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::Start(StartParams {
        timestamp: Timestamp::from(index * 1000),
        parent_start_index: None,
        function_name: function.to_string(),
        invocation_id: anchor.map(|anchor| DurableInvocationId::new(at(anchor), 0)),
        observational_owner: None,
        request: Some(text_value(request)),
        durable_function_type: PublicDurableFunctionType::WriteRemote(Empty {}),
        span_started: None,
        denial: None,
    });
    (at(index), entry)
}

fn end(index: u64, start: u64, response: &str) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::End(EndParams {
        timestamp: Timestamp::from(index * 1000),
        start_index: at(start),
        response: Some(text_value(response)),
        forced_commit: false,
        span_finished: None,
        span_attributes: None,
    });
    (at(index), entry)
}

fn suspend(index: u64) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::Suspend(SuspendParams {
        timestamp: Timestamp::from(index * 1000),
    });
    (at(index), entry)
}

fn delivered(index: u64, start: u64) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::CompletionDelivered(CompletionDeliveredParams {
        timestamp: Timestamp::from(index * 1000),
        start_index: at(start),
    });
    (at(index), entry)
}

fn discarded(index: u64, start: u64) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::CompletionDiscarded(CompletionDiscardedParams {
        timestamp: Timestamp::from(index * 1000),
        start_index: at(start),
    });
    (at(index), entry)
}

fn cancelled(index: u64, start: u64, partial: &str) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::Cancelled(CancelledParams {
        timestamp: Timestamp::from(index * 1000),
        start_index: at(start),
        partial: Some(text_value(partial)),
        span_finished: None,
    });
    (at(index), entry)
}

/// The item of a call: its `Start` at `index`, and the entry that ends it at `end`.
fn call(
    index: u64,
    end: Option<u64>,
    kind: &str,
    function: &str,
    request: &str,
    result: Option<&str>,
) -> DiffEntry {
    DiffEntry {
        end_index: end.map(at),
        ..entry(index, kind, function, Some(request), result)
    }
}

/// The item of a send at `index` with `request` that is still open where the diff aligns it:
/// its request body is not compared.
fn open_send(index: u64, request: &str) -> DiffEntry {
    let mut body = RequestBody::default();
    body.finish(None);
    DiffEntry {
        request_body: Some(body),
        ..call(index, None, "Start", "http::client::send", request, None)
    }
}

/// The item of a send at `index` with `request` that `end` ended with `result`, which is not the
/// result of a send and so does not say that the recording of its request body was complete:
/// its request body is not compared.
fn ended_send(index: u64, end: u64, request: &str, result: &str) -> DiffEntry {
    let mut body = RequestBody::default();
    body.finish(None);
    DiffEntry {
        request_body: Some(body),
        ..call(
            index,
            Some(end),
            "End",
            "http::client::send",
            request,
            Some(result),
        )
    }
}

fn entry(
    index: u64,
    kind: &str,
    function: &str,
    request: Option<&str>,
    result: Option<&str>,
) -> DiffEntry {
    DiffEntry {
        oplog_index: at(index),
        end_index: None,
        kind: kind.to_string(),
        function: Some(function.to_string()),
        request: request.map(text_value),
        result: result.map(|result| DiffResult::Value(text_value(result))),
        request_body: None,
        start_offset: None,
        call_compared: true,
    }
}

/// The items of `page` for `invocation`, reading the entries outside the page from `oplog`.
/// Returns the items and the indexes that it read.
async fn entries_of(
    invocation: Option<u128>,
    page: Vec<(OplogIndex, PublicOplogEntry)>,
    oplog: Vec<(OplogIndex, PublicOplogEntry)>,
) -> (Vec<DiffEntry>, Vec<OplogIndex>) {
    let oplog = oplog.into_iter().collect::<BTreeMap<_, _>>();
    let mut entries = OperandEntries::new(DiffAlignment::default(), &BTreeMap::new());
    for (index, entry) in &page {
        entries.add(*index, &PublicOplogEntryAttribution::agent(), entry);
    }
    let mut reads = Vec::new();
    let entries = entries
        .of(
            invocation.map(|id| InvocationId(Uuid::from_u128(id))),
            async |index| {
                assert!(!reads.contains(&index), "{index} is read twice");
                reads.push(index);
                Ok(Some(AnchorLink::of(index, oplog.get(&index))))
            },
        )
        .await
        .unwrap()
        .items;
    (entries, reads)
}

/// A call is one item: its `Start` with the request, and the `End` or `Cancelled` that ends
/// it with the result and its index. The completion hints of the call fold into it, and an
/// entry that ends a call whose `Start` is before the page belongs to an item of an earlier
/// page. Two items are the same when their kind, host function, request and result are,
/// whatever their indexes, timestamps and invocations.
#[test]
async fn a_call_is_one_item_that_compares_by_function_request_and_result() {
    let (first, reads) = entries_of(
        None,
        vec![
            started(4, 0xa, "input"),
            start(5, "http::client::send", "GET /a", Some(4)),
            delivered(6, 5),
            end(7, 5, "200"),
            end(8, 2, "late"),
            start(9, "golem::api::get_promise_result", "promise", Some(4)),
            cancelled(10, 9, "half"),
            delivered(11, 9),
        ],
        vec![start(2, "golem::api::get_promise_result", "promise", None)],
    )
    .await;
    let (second, _) = entries_of(
        None,
        vec![
            started(14, 0xb, "input"),
            start(15, "http::client::send", "GET /a", Some(14)),
            end(16, 15, "500"),
        ],
        vec![],
    )
    .await;

    assert_eq!(reads, vec![]);
    assert_eq!(
        first[1..],
        [
            ended_send(5, 7, "GET /a", "200"),
            call(
                9,
                Some(10),
                "Cancelled",
                "golem::api::get_promise_result",
                "promise",
                Some("half")
            ),
        ]
    );
    assert_eq!(first[0].function.as_deref(), Some("run"));
    assert!(
        first[0].same(&second[0]),
        "two starts of one method with one input"
    );
    assert!(!first[1].same(&second[1]), "two results of one call");
    assert!(
        first[1].same(&DiffEntry {
            result: Some(DiffResult::Value(text_value("200"))),
            ..second[1].clone()
        }),
        "two calls with one request and one result"
    );
}

/// A control is the entry of its effect with a requester. The requested cancel of a pending
/// invocation is an item of that invocation; a requested resume and crash are items of the
/// agent and of no invocation. A resume that continues no interrupted
/// invocation writes a `ResumeRequested`, which is also an item of the agent.
#[test]
async fn a_requested_cancel_is_an_item_of_its_invocation_and_other_controls_of_the_agent() {
    let resumed = PublicOplogEntry::Resumed(ResumedParams {
        timestamp: Timestamp::from(3),
        requester: Some(caller(7)),
    });
    let crashed = PublicOplogEntry::SimulatedCrash(SimulatedCrashParams {
        timestamp: Timestamp::from(4),
        requester: caller(6),
    });
    let resume_requested = PublicOplogEntry::ResumeRequested(ResumeRequestedParams {
        timestamp: Timestamp::from(5),
        requester: caller(7),
    });
    let cancelled = PublicOplogEntry::CancelPendingInvocation(CancelPendingInvocationParams {
        timestamp: Timestamp::from(6),
        invocation_id: InvocationId(Uuid::from_u128(0xd)),
        requester: Some(caller(8)),
        removal_reason: None,
    });
    let started = started(1, 0xa, "input");
    let page = vec![
        started.clone(),
        (at(3), resumed.clone()),
        (at(4), crashed.clone()),
        (at(5), resume_requested.clone()),
        (at(6), cancelled.clone()),
    ];

    let (of_agent, _) = entries_of(None, page.clone(), vec![]).await;
    let (of_running, _) = entries_of(Some(0xa), page.clone(), vec![]).await;
    let (of_cancelled, _) = entries_of(Some(0xd), page, vec![]).await;

    assert_eq!(
        of_agent,
        vec![
            project(started.0, &started.1),
            project(at(3), &resumed),
            project(at(4), &crashed),
            project(at(5), &resume_requested),
            project(at(6), &cancelled),
        ]
    );
    assert_eq!(of_running, vec![project(started.0, &started.1)]);
    assert_eq!(of_cancelled, vec![project(at(6), &cancelled)]);
}

/// The result of an HTTP `send` holds whether the recording of its request body had ended
/// when the call ended. The worker decides that by timing, and the guest does not see it. The
/// item of a send leaves it out, both from the result of an `End` and from the partial
/// result of a `Cancelled`, so two sends that differ only in it are the same; a send with
/// another response is not.
#[test]
async fn the_item_of_a_send_leaves_out_whether_the_request_body_recording_had_ended() {
    for cancelled_send in [false, true] {
        the_item_of_a_send_leaves_out_the_recording_flag(cancelled_send).await;
    }
}

async fn the_item_of_a_send_leaves_out_the_recording_flag(cancelled_send: bool) {
    let send = |index: u64, status: u16, recording_complete_at_end: bool| {
        let response = HostResponseP3HttpClientSendResult {
            result: SerializableP3HttpClientSendResult::SuccessWithRecordedRequestBody {
                headers: SerializableResponseHeaders {
                    status,
                    headers: HashMap::new(),
                },
                recording_complete_at_end,
            },
        }
        .into_typed_schema_value()
        .unwrap();
        let (end_index, mut end) = match cancelled_send {
            false => end(index + 1, index, ""),
            true => cancelled(index + 1, index, ""),
        };
        match &mut end {
            PublicOplogEntry::End(params) => params.response = Some(response),
            PublicOplogEntry::Cancelled(params) => params.partial = Some(response),
            _ => unreachable!(),
        }
        // The terminal frame of the body comes before the end when the flag says the
        // recording was complete, and after it otherwise.
        let terminal = SerializableP3HttpRequestBodyFrame::End;
        let mut send = vec![start(index, "http::client::send", "request", None)];
        if recording_complete_at_end {
            send.extend([
                body_frame(index + 1, index, terminal),
                (end_index.next(), end),
            ]);
        } else {
            send.extend([(end_index, end), body_frame(index + 2, index, terminal)]);
        }
        send
    };

    let (ended, _) = entries_of(None, send(1, 200, true), vec![]).await;
    let (streaming, _) = entries_of(None, send(5, 200, false), vec![]).await;
    let (failed, _) = entries_of(None, send(9, 500, true), vec![]).await;

    assert!(ended[0].same(&streaming[0]), "one request and one response");
    assert!(!ended[0].same(&failed[0]), "two statuses");
    for item in [&ended[0], &streaming[0], &failed[0]] {
        let kind = if cancelled_send { "Cancelled" } else { "End" };
        assert_eq!(item.kind, kind);
        let Some(DiffResult::Value(result)) = &item.result else {
            panic!("the item of a send holds its result: {item:?}");
        };
        validate_value(result.graph(), result.root_type(), result.value()).unwrap();
        let json = serde_json::to_string(result).unwrap();
        assert!(json.contains("SuccessWithRecordedRequestBody"), "{json}");
        assert!(!json.contains("recording_complete_at_end"), "{json}");
    }
}

/// Two calls whose request and result hold equal maps are the same item, whatever order the
/// entries of the maps come in. The order of the values of one key still counts.
#[test]
async fn the_entries_of_a_map_compare_by_key() {
    let map = |pairs: &[(&str, &[&str])]| {
        pairs
            .iter()
            .map(|(key, values)| {
                let values = values.iter().map(|value| value.to_string());
                (key.to_string(), values.collect::<Vec<_>>())
            })
            .collect::<HashMap<_, _>>()
            .into_typed_schema_value()
            .unwrap()
    };
    let reversed = |value: &TypedSchemaValue| {
        let (graph, mut value) = value.clone().into_parts();
        if let SchemaValue::Map { entries } = &mut value {
            entries.reverse();
        }
        TypedSchemaValue::new(graph, value)
    };
    let call = async |index: u64, request: TypedSchemaValue, response: TypedSchemaValue| {
        let (start_index, mut start) = start(index, "f", "", None);
        if let PublicOplogEntry::Start(params) = &mut start {
            params.request = Some(request);
        }
        let (end_index, mut end) = end(index + 1, index, "");
        if let PublicOplogEntry::End(params) = &mut end {
            params.response = Some(response);
        }
        let (items, _) =
            entries_of(None, vec![(start_index, start), (end_index, end)], vec![]).await;
        items[0].clone()
    };
    let headers = map(&[("a", &["1"]), ("b", &["2"]), ("c", &["3", "4"])]);
    let other_order = reversed(&headers);
    assert_ne!(headers, other_order, "the entries come in another order");

    let one = call(1, headers.clone(), headers.clone()).await;
    let other = call(5, other_order.clone(), other_order).await;
    let swapped = map(&[("a", &["1"]), ("b", &["2"]), ("c", &["4", "3"])]);
    let changed = call(9, headers.clone(), swapped.clone()).await;

    assert!(one.same(&other), "two calls with equal maps");
    assert_eq!((&one.request, &one.result), (&other.request, &other.result));
    assert!(
        !one.same(&changed),
        "the values of one key in another order"
    );

    let finished = |index: u64, output: TypedSchemaValue| {
        let entry = PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
            timestamp: Timestamp::from(index * 1000),
            invocation_id: Uuid::from_u128(1).into(),
            result: PublicAgentInvocationResult::AgentMethod(AgentInvocationOutputParameters {
                output,
            }),
            method_name: Some("f".to_string()),
            consumed_fuel: 0,
            component_revision: ComponentRevision::INITIAL,
            awaits_settlement: false,
        });
        project(at(index), &entry)
    };
    let one = finished(1, headers.clone());
    assert!(
        one.same(&finished(2, reversed(&headers))),
        "two invocation results with equal maps"
    );
    assert!(
        !one.same(&finished(3, swapped)),
        "an invocation result with another value"
    );
}

/// The items of an invocation are its own steps and its calls; the calls of an overlapping
/// invocation and the entries of the agent are not.
#[test]
async fn the_items_of_an_invocation_are_its_steps_and_its_calls() {
    let page = vec![
        end(10, 3, "first"),
        started(11, 0xb, "other"),
        start(12, "http::client::send", "mine", Some(3)),
        start(13, "http::client::send", "theirs", Some(11)),
        suspend(14),
        end(15, 13, "theirs"),
        end(16, 12, "mine"),
    ];
    let oplog = vec![
        started(2, 0xa, "input"),
        start(3, "golem::rpc::wasm-rpc::invoke_and_await", "call", Some(2)),
    ];

    let (entries, reads) = entries_of(Some(0xa), page, oplog).await;

    assert_eq!(entries, vec![ended_send(12, 16, "mine", "mine")]);
    assert_eq!(reads, vec![at(3), at(2)]);
}

/// The diff of two oplogs read whole, each on one page.
async fn diff_of(
    a: Vec<(OplogIndex, PublicOplogEntry)>,
    b: Vec<(OplogIndex, PublicOplogEntry)>,
) -> (u64, Vec<DiffPair>) {
    let start = || OperandPosition::At {
        start: PageStart::RetainedStart,
        scanned: None,
        progress: CallProgress::default(),
        end: None,
    };
    let page = async |oplog| OperandPage {
        items: entries_of(None, oplog, vec![]).await.0,
        of_invocation: false,
        starts: Vec::new(),
        ready: usize::MAX,
        ended: true,
        after: start(),
        end: None,
        scanned: None,
        progress: CallProgress::default(),
        resolved_from: None,
        resolved_progress: CallProgress::default(),
        stopped: false,
        point: None,
        anchors: CarriedAnchors::default(),
    };
    let cursor = DiffCursor {
        alignment: DiffAlignment::Call,
        a_fingerprint: Uuid::from_u128(0xf1),
        b_fingerprint: Uuid::from_u128(0xf2),
        a_invocation: None,
        b_invocation: None,
        position: 0,
        common: 0,
        a: start(),
        b: start(),
        a_calls: CallNumbers::default(),
        b_calls: CallNumbers::default(),
        a_scan: OperandScan::default(),
        b_scan: OperandScan::default(),
    };
    let page = align(cursor, page(a).await, page(b).await);
    assert_eq!(page.cursor, None);
    (page.common, page.pairs)
}

/// Two runs that did the same have no pairs, also when the worker recorded the delivery of
/// one call's completion and the end of a concurrent call, or the ends of two concurrent calls,
/// in another order. A delivery always comes after the end of its own call.
#[test]
async fn two_runs_whose_ends_and_completions_reorder_have_no_pairs() {
    let send = "http::client::send";
    let a = vec![
        started(1, 0xa, "input"),
        start(2, send, "1", Some(1)),
        start(3, send, "2", Some(1)),
        end(4, 2, "200"),
        delivered(5, 2),
        end(6, 3, "201"),
        start(7, send, "3", Some(1)),
        start(8, send, "4", Some(1)),
        end(9, 7, "202"),
        end(10, 8, "203"),
    ];
    let b = vec![
        started(11, 0xb, "input"),
        start(12, send, "1", Some(11)),
        start(13, send, "2", Some(11)),
        end(14, 12, "200"),
        end(15, 13, "201"),
        delivered(16, 12),
        start(17, send, "3", Some(11)),
        start(18, send, "4", Some(11)),
        end(19, 18, "203"),
        end(20, 17, "202"),
    ];

    assert_eq!(diff_of(a, b).await, (5, vec![]));
}

/// Where two runs part, the pair holds the item of each run, with the indexes of its
/// `Start` and its `End`.
#[test]
async fn the_pair_where_two_runs_part_holds_both_calls() {
    let send = "http::client::send";
    let a = vec![
        started(1, 0xa, "input"),
        start(2, send, "1", Some(1)),
        delivered(3, 2),
        end(4, 2, "200"),
    ];
    let b = vec![
        started(11, 0xb, "input"),
        start(12, send, "1", Some(11)),
        end(13, 12, "500"),
    ];

    assert_eq!(
        diff_of(a, b).await,
        (
            1,
            vec![DiffPair {
                position: 2,
                a: Some(ended_send(2, 4, "1", "200")),
                b: Some(ended_send(12, 13, "1", "500")),
            }]
        )
    );
}

/// A call whose end is on a later oplog page has its result, and a call that does not end
/// stays a `Start` without a result.
#[test]
async fn a_call_whose_end_is_on_a_later_page_has_its_result() {
    let send = "http::client::send";
    let run = |result: Option<&str>| {
        let mut oplog = vec![start(1, send, "r", None).1];
        oplog.extend(items(&["x", "y"]));
        oplog.extend(result.map(|result| end(4, 1, result).1));
        oplog
    };
    let mut oplogs = FakeOplogs::new(vec![(1, run(Some("a"))), (2, run(Some("b")))]);
    let pages = follow(
        &mut oplogs,
        &agent_operand(1),
        &agent_operand(2),
        |_| 2,
        |_, _| {},
    )
    .await
    .unwrap();
    assert_eq!(
        result(&pages).1[0],
        DiffPair {
            position: 1,
            a: Some(ended_send(1, 4, "r", "a")),
            b: Some(ended_send(1, 4, "r", "b")),
        }
    );

    let mut oplogs = FakeOplogs::new(vec![(1, run(None)), (2, run(Some("b")))]);
    let pages = follow(
        &mut oplogs,
        &agent_operand(1),
        &agent_operand(2),
        |_| 2,
        |_, _| {},
    )
    .await
    .unwrap();
    let (common, pairs) = result(&pages);
    assert_eq!(common, 0);
    assert_eq!(
        pairs[0],
        DiffPair {
            position: 1,
            a: Some(open_send(1, "r")),
            b: Some(ended_send(1, 4, "r", "b")),
        }
    );
}

/// The query of the first entry of an invocation matches the acceptance, the start and the
/// end of that invocation, and not those of another.
#[test]
fn the_query_of_an_invocation_matches_its_entries() {
    use golem_common::model::lucene::CompiledQuery;
    let query =
        CompiledQuery::parse(&invocation_query(InvocationId(Uuid::from_u128(0xa)))).unwrap();
    let finished = |id: u128| {
        PublicOplogEntry::AgentInvocationSettled(AgentInvocationSettledParams {
            timestamp: Timestamp::from(0),
            invocation_id: InvocationId(Uuid::from_u128(id)),
            consumed_fuel: 0,
        })
    };

    assert!(started(1, 0xa, "input").1.matches(&query));
    assert!(finished(0xa).matches(&query));
    assert!(!started(1, 0xb, "input").1.matches(&query));
    assert!(!finished(0xb).matches(&query));
}

// ── Alignment over pages ────────────────────────────────────────────

/// A made-up oplog entry: `result` is what the diff compares, and `mine` says whether it is
/// an entry of the invocation of the operand.
#[derive(Clone)]
struct Fake {
    result: &'static str,
    mine: bool,
}

fn fake(result: &'static str) -> Fake {
    Fake { result, mine: true }
}

fn other() -> Fake {
    Fake {
        result: "other",
        mine: false,
    }
}

/// The oplog of `fakes`: the start of an invocation for each, of invocation `0xa` for the
/// entries of the operand and of `0xb` for the others.
fn oplog_of(fakes: &[Fake]) -> Vec<PublicOplogEntry> {
    fakes
        .iter()
        .map(|fake| item(if fake.mine { 0xa } else { 0xb }, fake.result))
        .collect()
}

/// Follows the cursors of the diff of the invocations `0xa` in `a` and `b` with oplog pages
/// of `count` entries, and returns the common part, every pair and the number of diff pages.
async fn paged(a: &[Fake], b: &[Fake], count: u64) -> (u64, Vec<DiffPair>, usize) {
    let mut oplogs = FakeOplogs::new(vec![(1, oplog_of(a)), (2, oplog_of(b))]);
    let pages = follow(
        &mut oplogs,
        &invocation_operand(1, 0xa),
        &invocation_operand(2, 0xa),
        |_| count,
        |_, _| {},
    )
    .await
    .unwrap();
    let (common, pairs) = result(&pages);
    (common, pairs, pages.len())
}

/// The diff of `a` and `b` read whole: the entries of the operand in each, in order, the
/// length of their equal start, and every position from there as a pair.
fn whole(a: &[Fake], b: &[Fake]) -> (u64, Vec<DiffPair>) {
    let mine = |fakes: &[Fake]| {
        oplog_of(fakes)
            .iter()
            .enumerate()
            .filter(|(index, _)| fakes[*index].mine)
            .map(|(index, entry)| project(at(index as u64 + 1), entry))
            .collect::<Vec<_>>()
    };
    let (a, b) = (mine(a), mine(b));
    let common = a
        .iter()
        .zip(&b)
        .take_while(|(a, b)| a.request == b.request)
        .count();
    let pairs = (common..a.len().max(b.len()))
        .map(|position| DiffPair {
            position: position as u64 + 1,
            a: a.get(position).cloned(),
            b: b.get(position).cloned(),
        })
        .collect();
    (common as u64, pairs)
}

fn run(results: &[&'static str]) -> Vec<Fake> {
    results.iter().map(|result| fake(result)).collect()
}

/// Two operands that part report the length of their common part and every position from
/// the first that differs as a pair, also the positions after it that are equal again.
#[test]
async fn a_diff_reports_the_common_part_and_the_pairs_from_where_the_operands_part() {
    let a = run(&["x", "x", "x", "y", "x"]);
    let b = run(&["x", "x", "x", "z", "x"]);

    let (common, pairs, pages) = paged(&a, &b, 10).await;

    assert_eq!(common, 3);
    assert_eq!(
        pairs.iter().map(|pair| pair.position).collect::<Vec<_>>(),
        vec![4, 5]
    );
    assert_eq!(pages, 1);
    assert_eq!((common, pairs), whole(&a, &b));
}

/// Two equal operands have no pairs, and their common part is their length.
#[test]
async fn equal_operands_have_no_pairs() {
    let a = run(&["x", "y", "z"]);

    assert_eq!(paged(&a, &a, 2).await, (3, vec![], 2));
}

/// Pages of any size give the diff that the whole oplogs give: when the operands' pages hold
/// different numbers of their entries, when one operand ends first, and when the entries of
/// an invocation lie between other entries of its agent.
#[test]
async fn pages_of_any_size_give_the_diff_of_the_whole_oplogs() {
    let mut a = run(&["s", "c", "c", "c", "c", "c", "c", "p", "c", "c"]);
    a.insert(2, other());
    a.insert(3, other());
    a.insert(9, other());
    let b = run(&["s", "c", "c", "c", "c", "c", "c", "q", "c", "c", "c", "c"]);
    let mut sparse = vec![other(); 3];
    for result in ["s", "c", "c", "c"] {
        sparse.push(fake(result));
        sparse.extend([other(), other()]);
    }
    let cases = [
        ("parted, a has gaps", a.clone(), b.clone()),
        ("parted, b is longer", b.clone(), a.clone()),
        ("a ends first", sparse.clone(), b.clone()),
        ("b ends first", b.clone(), sparse.clone()),
    ];
    for (name, a, b) in cases {
        let expected = whole(&a, &b);
        for count in 1..=8 {
            let (common, pairs, _) = paged(&a, &b, count).await;
            assert_eq!((common, pairs), expected, "{name}, pages of {count}");
        }
    }
}

/// A cursor reads back as itself, and a cursor that is not one is refused: also a cursor of a
/// diff aligned by entry that looks ahead for the end of a call.
#[test]
fn a_cursor_reads_back_as_itself() {
    let cursor = DiffCursor {
        alignment: DiffAlignment::Call,
        a_fingerprint: Uuid::from_u128(0xf1),
        b_fingerprint: Uuid::from_u128(0xf2),
        a_invocation: None,
        b_invocation: None,
        position: 41,
        common: 40,
        a: OperandPosition::At {
            start: PageStart::Cursor(OplogCursor {
                next_oplog_index: 101,
                current_component_revision: 2,
                query_hash: String::new(),
            }),
            scanned: Some(cursor_at(205)),
            progress: CallProgress {
                body: Some(Box::new(RequestBody::open(
                    &[7; 100],
                    vec![(
                        60,
                        PageStart::Cursor(OplogCursor {
                            next_oplog_index: 140,
                            current_component_revision: 2,
                            query_hash: String::new(),
                        }),
                    )],
                    120,
                    PageStart::Cursor(OplogCursor {
                        next_oplog_index: 150,
                        current_component_revision: 2,
                        query_hash: String::new(),
                    }),
                ))),
            },
            end: None,
        },
        b: OperandPosition::At {
            start: PageStart::From(at(7)),
            scanned: None,
            progress: CallProgress::default(),
            end: Some(at(9)),
        },
        a_calls: CallNumbers::default(),
        b_calls: CallNumbers::default(),
        a_scan: OperandScan::default(),
        b_scan: OperandScan::default(),
    };
    let seeking = DiffCursor {
        alignment: DiffAlignment::Call,
        a_fingerprint: Uuid::from_u128(0xf1),
        b_fingerprint: Uuid::from_u128(0xf2),
        a_invocation: None,
        b_invocation: None,
        position: 0,
        common: 0,
        a: OperandPosition::Seeking(OplogCursor {
            next_oplog_index: 5,
            current_component_revision: 0,
            query_hash: "0123456789abcdef".to_string(),
        }),
        b: OperandPosition::At {
            start: PageStart::RetainedStart,
            scanned: Some(cursor_at(3)),
            progress: CallProgress {
                body: Some(Box::new(RequestBody::open(
                    b"",
                    vec![],
                    3,
                    PageStart::From(at(2)),
                ))),
            },
            end: None,
        },
        a_calls: CallNumbers::default(),
        b_calls: CallNumbers::default(),
        a_scan: OperandScan::default(),
        b_scan: OperandScan::default(),
    };
    let numbered = DiffCursor {
        alignment: DiffAlignment::Entry,
        a_fingerprint: Uuid::from_u128(0xf1),
        b_fingerprint: Uuid::from_u128(0xf2),
        a_invocation: Some(InvocationId(Uuid::from_u128(0xa))),
        b_invocation: Some(InvocationId(Uuid::from_u128(0xb))),
        position: 12,
        common: 12,
        a: OperandPosition::At {
            start: PageStart::From(at(20)),
            scanned: None,
            progress: CallProgress::default(),
            end: None,
        },
        b: OperandPosition::At {
            start: PageStart::From(at(30)),
            scanned: None,
            progress: CallProgress::default(),
            end: None,
        },
        a_calls: CallNumbers(vec![(at(4), 3), (at(9), 7)]),
        b_calls: CallNumbers::default(),
        a_scan: OperandScan::default(),
        b_scan: OperandScan::default(),
    };

    let progress = cursor.to_string();
    assert!(
        progress.starts_with(&format!("call.{OPERANDS}.41.40.c101-2-.c205-0-~100-"))
            && progress.ends_with("-60@140r2-n-n-120@150r2.n.f7.n.9.n.n.n.n.n.n"),
        "{progress}"
    );
    let seeking_progress = seeking.to_string();
    assert!(
        seeking_progress.starts_with(&format!(
            "call.{OPERANDS}.0.0.s5-0-0123456789abcdef.n.n.r.c3-0-~0-"
        )) && seeking_progress.ends_with("-n-n-n-3@2.n.n.n.n.n.n.n"),
        "{seeking_progress}"
    );
    assert_eq!(
        numbered.to_string(),
        format!(
            "entry.{}.00000000-0000-0000-0000-00000000000a.00000000-0000-0000-0000-00000000000b.\
             12.12.f20.n.n.f30.n.n.4:3,9:7.n.n.n.n.n",
            &OPERANDS[..73]
        )
    );
    for cursor in [cursor, seeking, numbered] {
        assert_eq!(DiffCursor::from_str(&cursor.to_string()), Ok(cursor));
    }
    let state = "6a09e667bb67ae853c6ef372a54ff53a510e527f9b05688c1f83d9ab5be0cd19";
    let held = |held: &str| {
        pinned(&format!(
            "call.1.1.r.c3-0-~3-{state}-0@1-n-n-{held}.n.r.n.n.n.n"
        ))
    };
    assert!(DiffCursor::from_str(&held("4@2")).is_ok());
    let too_many = (0..17).map(|n| format!("{}@2", n + 4)).collect::<Vec<_>>();
    // A frame waits only for bytes after the covered ones, and a body holds at most 16.
    for invalid in [held("3@2"), held(&too_many.join(","))] {
        assert!(DiffCursor::from_str(&invalid).is_err(), "{invalid}");
    }
    // The frames after the last full block, at most 16, are in the order in which their bytes
    // were hashed; the first starts at or before the block, and a body after a full block has
    // none.
    let tail = |length: u64, tail: &str| {
        pinned(&format!(
            "call.1.1.r.c3-0-~{length}-{state}-{tail}-n-n-n.n.r.n.n.n.n"
        ))
    };
    assert!(DiffCursor::from_str(&tail(70, "60@1,64@2")).is_ok());
    assert!(DiffCursor::from_str(&tail(64, "n")).is_ok());
    assert!(DiffCursor::from_str(&tail(70, "60@1,66@2,60@3")).is_ok());
    let seventeen = (0..17).map(|n| format!("{n}@2")).collect::<Vec<_>>();
    for invalid in [
        tail(70, "n"),
        tail(70, "65@1"),
        tail(70, "60@1,70@2"),
        tail(64, "60@1"),
        tail(17, &seventeen.join(",")),
    ] {
        assert!(DiffCursor::from_str(&invalid).is_err(), "{invalid}");
    }
    // Each part of a body and of a call number must read as what it is.
    let body = |body: &str| pinned(&format!("call.0.0.r.c6-0-~{body}.n.r.n.n.n.n"));
    let digest = state;
    for valid in [
        body(&format!("0-{state}-n-n-n-n")),
        body(&format!("1-{state}-0@3-{digest}-f{digest}-n")),
        body(&format!("1-{state}-0@3r2-n-e-n")),
    ] {
        assert!(DiffCursor::from_str(&valid).is_ok(), "{valid}");
    }
    for invalid in [
        pinned("call.0.0.cBAD.n.n.r.n.n.n.n"),
        pinned("entry.5.5.r.n.n.r.n.n.x:1.n"),
        pinned("entry.5.5.r.n.n.r.n.n.2:x.n"),
        body(&format!("x-{state}-n-n-n-n")),
        body("0-zz-n-n-n-n"),
        body("0-00-n-n-n-n"),
        body(&format!("0-{state}-n-zz-n-n")),
        body(&format!("0-{state}-n-00-n-n")),
        body(&format!("0-{state}-n-n-{digest}-n")),
        body(&format!("0-{state}-n-n-fzz-n")),
        body(&format!("0-{state}-n-n-f00-n")),
        body(&format!("1-{state}-oops-n-n-n")),
        body(&format!("1-{state}-0@x-n-n-n")),
        body(&format!("1-{state}-0@3rx-n-n-n")),
        body(&format!("1-{state}-x@3-n-n-n")),
    ] {
        assert!(DiffCursor::from_str(&invalid).is_err(), "{invalid}");
    }
    for invalid in [
        "",
        "1.1.r.n.n.r.n.n.n.n",
        "byte.1.1.r.n.n.r.n.n.n.n",
        "call.1.1.r.n.n.r.n.n.n",
        "call.1.2.r.n.n.r.n.n.n.n",
        "call.1.1.x.n.n.r.n.n.n.n",
        "call.1.1.r.x.n.r.n.n.n.n",
        "call.1.1.r.n.a.r.n.n.n.n",
        "call.1.1.s5-0-.c3-0-.n.r.n.n.n.n",
        "call.1.1.r.c3-0-~n.n.r.n.n.n.n",
        "call.1.1.r.c3-0-~x~n.n.r.n.n.n.n",
        "call.1.1.r.c3-0-~n~0-00-zz-n-c.n.r.n.n.n.n",
        "call.1.1.r.c3-0-~n~n~n.n.r.n.n.n.n",
        // Aligned by entry, the diff never looks ahead for the end of a call.
        "entry.0.0.c1-0-.c3-0-~x.n.r.n.n.n.n",
        "entry.0.0.c1-0-.c3-0-.n.r.n.n.n.n",
        // Aligned by call, the diff numbers no calls.
        "call.1.1.r.n.n.r.n.n.2:1.n",
        // The calls are in the order of their `Start`s and items, and their items come before
        // the position.
        "entry.5.5.r.n.n.r.n.n.4:3,2:4.n",
        "entry.5.5.r.n.n.r.n.n.2:3,4:3.n",
        "entry.5.5.r.n.n.r.n.n.n.2:6",
        "entry.5.5.r.n.n.r.n.n.n.2:0",
        "entry.5.5.r.n.n.r.n.n.n.2",
        "entry.5.5.r.n.n.r.n.n",
    ]
    .map(pinned)
    {
        assert!(DiffCursor::from_str(&invalid).is_err(), "{invalid}");
    }
    // Each operand has the fingerprint of its agent.
    let b_fingerprint = "00000000-0000-0000-0000-0000000000f2";
    for invalid in [
        format!(
            "entry.{}.x.n.n.1.1.r.n.n.r.n.n.n.n.n.n.n.n",
            &OPERANDS[..36]
        ),
        format!("call.x.{b_fingerprint}.n.n.1.1.r.n.n.r.n.n.n.n.n.n.n.n"),
        format!("call.{b_fingerprint}.n.n.1.1.r.n.n.r.n.n.n.n.n.n.n.n"),
        format!("call.n.n.1.1.r.n.n.r.n.n.n.n.n.n.n.n.{b_fingerprint}"),
        // Each invocation is an invocation ID, or `n` for an agent.
        format!("call.{}.x.n.1.1.r.n.n.r.n.n.n.n.n.n.n.n", &OPERANDS[..73]),
        format!("call.{}.n.1.1.r.n.n.r.n.n.n.n.n.n.n.n", &OPERANDS[..73]),
    ] {
        assert!(DiffCursor::from_str(&invalid).is_err(), "{invalid}");
    }
    // A cursor holds at most 64 calls of each operand.
    let calls = |count: u64| {
        let calls = (1..=count)
            .map(|call| format!("{call}:{call}"))
            .collect::<Vec<_>>();
        pinned(&format!("entry.70.70.r.n.n.r.n.n.{}.n", calls.join(",")))
    };
    assert!(DiffCursor::from_str(&calls(64)).is_ok());
    assert!(DiffCursor::from_str(&calls(65)).is_err());
    // The scan of an operand is its point and the links of its anchors, each parent below its
    // anchor.
    let scanned = |point: &str, anchors: &str| {
        format!("call.{OPERANDS}.0.0.r.n.n.r.n.n.n.n.n.n.{point}.{anchors}")
    };
    let invocation = "00000000-0000-0000-0000-00000000000c";
    for valid in [
        scanned("9-0", "n"),
        scanned("n", &format!("21={invocation},27=^21")),
        scanned("3-2", "5=-"),
    ] {
        let cursor = DiffCursor::from_str(&valid).unwrap();
        assert_eq!(cursor.to_string(), valid);
    }
    for invalid in [
        scanned("9", "n"),
        scanned("x-0", "n"),
        scanned("n", ""),
        scanned("n", "21=^27"),
        scanned("n", "21=x"),
    ] {
        assert!(DiffCursor::from_str(&invalid).is_err(), "{invalid}");
    }
}

/// A start whose owner is the call at `parent`, and not an invocation.
fn nested_start(index: u64, parent: u64) -> (OplogIndex, PublicOplogEntry) {
    let (index, mut entry) = start(index, "inner", "q", None);
    if let PublicOplogEntry::Start(params) = &mut entry {
        params.parent_start_index = Some(at(parent));
    }
    (index, entry)
}

/// A cursor whose page carried the anchors of its items goes on with pages of a smaller size:
/// the anchors that a page of 3 entries keeps for the next page do not make a page of 1 entry
/// refuse the cursor, and the diff is the one of a single page.
#[test]
async fn a_cursor_with_carried_anchors_goes_on_with_smaller_pages() {
    let oplog = |entries: Vec<(OplogIndex, PublicOplogEntry)>| {
        entries
            .into_iter()
            .map(|(_, entry)| entry)
            .collect::<Vec<_>>()
    };
    let a = oplog(vec![
        started(1, 0xc, "in"),
        start(2, "outer", "r", Some(1)),
        nested_start(3, 2),
        end(4, 2, "ok"),
        end(5, 3, "ok"),
    ]);
    let mut b = vec![started(1, 0xc, "in"), start(2, "outer", "r", Some(1))];
    b.extend((3..=10).map(suspend));
    b.push(end(11, 2, "ok"));
    let b = oplog(b);
    let (x, y) = (invocation_operand(1, 0xc), invocation_operand(2, 0xc));
    let whole = {
        let mut oplogs = FakeOplogs::new(vec![(1, a.clone()), (2, b.clone())]);
        result(
            &follow(&mut oplogs, &x, &y, |_| ONE_PAGE, |_, _| {})
                .await
                .unwrap(),
        )
    };
    let mut oplogs = FakeOplogs::new(vec![(1, a), (2, b)]);

    let pages = follow(
        &mut oplogs,
        &x,
        &y,
        |page| if page == 0 { 3 } else { 1 },
        |_, _| {},
    )
    .await
    .unwrap();

    assert_eq!(result(&pages), whole);
}

/// The operands of a diff of the agents 1 and 2 in a cursor: the fingerprints that
/// [`FakeOplogs`] gives the agents before they are created again, and no invocation.
const OPERANDS: &str =
    "00000000-0000-0000-0000-0000000000f1.00000000-0000-0000-0000-0000000000f2.n.n";

/// `cursor` with [`OPERANDS`] after its alignment, and with no scan of either operand.
fn pinned(cursor: &str) -> String {
    match cursor.split_once('.') {
        Some((alignment, rest)) => format!("{alignment}.{OPERANDS}.{rest}.n.n.n.n"),
        None => cursor.to_string(),
    }
}

fn cursor_at(index: u64) -> OplogCursor {
    OplogCursor {
        next_oplog_index: index,
        current_component_revision: 0,
        query_hash: String::new(),
    }
}

// ── Pages over oplogs in memory ─────────────────────────────────────

/// Oplogs in memory, one for each agent, with entries from index 1. A read with a query
/// returns the entries that match it, and scans at most `scan` entries. `read` counts the
/// entries that the reads returned.
struct FakeOplogs {
    oplogs: HashMap<AgentId, Vec<PublicOplogEntry>>,
    scan: usize,
    read: usize,
    /// The page reads that started at an index without a cursor, which make the worker scan
    /// the oplog before the index for the component revision without a limit.
    from_reads: usize,
    /// The entries that a read of one entry may scan for its component revision, as the scan
    /// budget of the worker: a read without an allowance gets all of it.
    scan_budget: u64,
    /// The entries that the reads of single entries scanned for their component revisions. As
    /// with a cold status cache of the worker, every read without a revision scans.
    scanned: u64,
    /// The reads of single entries whose allowance was spent before the read.
    spent_reads: usize,
    /// The agents whose oplogs the caller may not read.
    denied: Vec<AgentId>,
    /// The indexes of the entries read one by one, outside an oplog page.
    entries: Vec<OplogIndex>,
    /// How often each agent was deleted and created again.
    incarnations: HashMap<AgentId, u128>,
}

impl FakeOplogs {
    fn new(oplogs: Vec<(u128, Vec<PublicOplogEntry>)>) -> Self {
        Self {
            oplogs: oplogs
                .into_iter()
                .map(|(agent, oplog)| (AgentId(Uuid::from_u128(agent)), oplog))
                .collect(),
            scan: usize::MAX,
            read: 0,
            from_reads: 0,
            scan_budget: u64::MAX,
            scanned: 0,
            spent_reads: 0,
            denied: Vec::new(),
            entries: Vec::new(),
            incarnations: HashMap::new(),
        }
    }

    /// Deletes the agent `agent` and creates it again with `oplog`.
    fn recreate(&mut self, agent: u128, oplog: Vec<PublicOplogEntry>) {
        let agent = AgentId(Uuid::from_u128(agent));
        self.oplogs.insert(agent, oplog);
        *self.incarnations.entry(agent).or_default() += 1;
    }
}

impl FakeOplogs {
    /// The fingerprint of the current incarnation of `agent`.
    fn fingerprint_of(&self, agent: &AgentId) -> Uuid {
        let incarnation = self.incarnations.get(agent).copied().unwrap_or(0);
        Uuid::from_u128(0xf0 + agent.0.as_u128() + (incarnation << 64))
    }

    /// Fails as the worker service does when the agent of `operand` is another incarnation.
    fn check_incarnation(&self, operand: &Incarnation<'_>) -> anyhow::Result<()> {
        if operand.fingerprint != self.fingerprint_of(&operand.agent_id) {
            bail!("agent {} not found", operand.agent_id);
        }
        Ok(())
    }
}

impl OplogReads for FakeOplogs {
    async fn fingerprint(&mut self, operand: &DiffOperand) -> anyhow::Result<Uuid> {
        if self.denied.contains(&operand.agent_id) {
            bail!("denied");
        }
        Ok(self.fingerprint_of(&operand.agent_id))
    }

    async fn page(
        &mut self,
        operand: &Incarnation<'_>,
        start: &PageStart,
        query: Option<&str>,
        count: u64,
    ) -> anyhow::Result<(Vec<PageEntry>, Option<OplogCursor>)> {
        if self.denied.contains(&operand.agent_id) {
            bail!("denied");
        }
        self.check_incarnation(operand)?;
        let oplog = &self.oplogs[&operand.agent_id];
        if let PageStart::From(_) = start {
            self.from_reads += 1;
        }
        let revision_at = |index: usize| revision_before(oplog, index);
        if let PageStart::Cursor(cursor) = start
            && (cursor.next_oplog_index as usize) <= oplog.len()
            && cursor.current_component_revision != revision_at(cursor.next_oplog_index as usize)
        {
            bail!("the cursor {cursor} has the wrong component revision");
        }
        let mut at = match start {
            PageStart::Cursor(cursor) => cursor.next_oplog_index as usize,
            PageStart::From(index) => index.as_u64() as usize,
            PageStart::RetainedStart => 1,
        };
        let query =
            query.map(|query| golem_common::model::lucene::CompiledQuery::parse(query).unwrap());
        let (mut entries, mut scanned) = (Vec::new(), 0);
        while at <= oplog.len() && entries.len() < count as usize && scanned < self.scan {
            let entry = &oplog[at - 1];
            if query.as_ref().is_none_or(|query| entry.matches(query)) {
                entries.push((
                    OplogIndex::from_u64(at as u64),
                    PublicOplogEntryAttribution::agent(),
                    entry.clone(),
                ));
            }
            at += 1;
            scanned += 1;
        }
        self.read += entries.len();
        let next = (at <= oplog.len()).then(|| OplogCursor {
            next_oplog_index: at as u64,
            current_component_revision: revision_at(at),
            query_hash: String::new(),
        });
        Ok((entries, next))
    }

    /// Scans as the worker does: from `resume`, or else from index 1, through the entry before
    /// `index`, and stops with the point where it spent the allowance.
    async fn entry(
        &mut self,
        operand: &Incarnation<'_>,
        index: OplogIndex,
        resume: Option<&OplogRevisionScan>,
        allowance: Option<OplogScanAllowance>,
    ) -> anyhow::Result<Option<PublicOplogEntryRead>> {
        self.check_incarnation(operand)?;
        self.entries.push(index);
        if allowance.is_some_and(|left| left.entries == 0 || left.millis == 0) {
            self.spent_reads += 1;
        }
        if resume.is_some_and(|resume| resume.next_oplog_index > index) {
            bail!("the revision scan continues after the entry {index}");
        }
        let oplog = &self.oplogs[&operand.agent_id];
        let granted = allowance.map_or(self.scan_budget, |left| left.entries.min(self.scan_budget));
        let from = resume.map_or(1, |resume| resume.next_oplog_index.as_u64().max(1));
        let needed = index.as_u64().saturating_sub(from);
        let charged = needed.min(granted);
        self.scanned += charged;
        let stop = if charged == needed {
            index.as_u64()
        } else {
            from + charged
        };
        let found = stop == index.as_u64();
        let millis = allowance.map_or(60_000, |left| left.millis.min(60_000));
        Ok(Some(PublicOplogEntryRead {
            entry: found
                .then(|| oplog.get(index.as_u64() as usize - 1))
                .flatten()
                .map(|entry| PublicOplogEntryWithIndex {
                    oplog_index: index,
                    attribution: PublicOplogEntryAttribution::agent(),
                    entry: entry.clone(),
                }),
            revision_scan: OplogRevisionScan {
                next_oplog_index: OplogIndex::from_u64(stop),
                component_revision: ComponentRevision::new(revision_before(oplog, stop as usize))
                    .unwrap(),
            },
            scan: golem_common::model::oplog::OplogScan {
                limit: OplogScanAllowance {
                    entries: granted,
                    millis,
                },
                charged_entries: charged,
                charged_millis: 0,
                exhausted: !found,
            },
        }))
    }
}

/// The component revision before the entry at `index` of `oplog`: the last that an entry before
/// it set. It does not use `sets_revision`, so that the tests check that function.
fn revision_before(oplog: &[PublicOplogEntry], index: usize) -> u64 {
    oplog[..index.saturating_sub(1).min(oplog.len())]
        .iter()
        .rev()
        .find_map(|entry| match entry {
            PublicOplogEntry::Create(params) => Some(params.component_revision),
            PublicOplogEntry::SuccessfulUpdate(params) => Some(params.target_revision),
            PublicOplogEntry::Revert(params) => Some(params.restored_revision),
            _ => None,
        })
        .map_or(0, u64::from)
}

fn agent_operand(agent: u128) -> DiffOperand {
    DiffOperand {
        environment_id: EnvironmentId(Uuid::from_u128(1)),
        agent_id: AgentId(Uuid::from_u128(agent)),
        invocation: None,
    }
}

fn invocation_operand(agent: u128, invocation: u128) -> DiffOperand {
    DiffOperand {
        invocation: Some(InvocationId(Uuid::from_u128(invocation))),
        ..agent_operand(agent)
    }
}

/// The start of invocation `invocation` with the input `text`.
fn item(invocation: u128, text: &str) -> PublicOplogEntry {
    started(0, invocation, text).1
}

fn items(texts: &[&str]) -> Vec<PublicOplogEntry> {
    texts.iter().map(|text| item(0xa, text)).collect()
}

/// A diff page as `diff_page` reads it, the entries that the page read on oplog pages, and
/// the indexes of the entries that it read one by one.
struct ReadPage {
    page: DiffPage,
    read: usize,
    entries: Vec<OplogIndex>,
    /// The entries that the page scanned for component revisions.
    scanned: u64,
}

/// Follows the cursors of the diff of `a` and `b`, reading the next page with the next of
/// `counts`, and calls `between` with the oplogs after each page. Returns every page.
async fn follow(
    oplogs: &mut FakeOplogs,
    a: &DiffOperand,
    b: &DiffOperand,
    counts: impl FnMut(usize) -> u64,
    between: impl FnMut(usize, &mut FakeOplogs),
) -> anyhow::Result<Vec<ReadPage>> {
    follow_aligned(oplogs, DiffAlignment::Call, a, b, counts, between).await
}

/// The pages of the diff of `a` and `b` aligned by `alignment`, as [`follow`] reads them.
async fn follow_aligned(
    oplogs: &mut FakeOplogs,
    alignment: DiffAlignment,
    a: &DiffOperand,
    b: &DiffOperand,
    mut counts: impl FnMut(usize) -> u64,
    mut between: impl FnMut(usize, &mut FakeOplogs),
) -> anyhow::Result<Vec<ReadPage>> {
    let mut pages = Vec::new();
    let mut cursor = None;
    loop {
        assert!(pages.len() < 1000, "the diff does not end");
        oplogs.read = 0;
        let scanned = oplogs.scanned;
        let page = diff_page(
            oplogs,
            a,
            b,
            alignment,
            cursor.as_ref(),
            counts(pages.len()),
        )
        .await?;
        let next = page.cursor.clone();
        pages.push(ReadPage {
            page,
            read: oplogs.read,
            entries: std::mem::take(&mut oplogs.entries),
            scanned: oplogs.scanned - scanned,
        });
        between(pages.len(), oplogs);
        match next {
            Some(next) => {
                // The next page goes on from the text of the cursor, as the command does.
                let parsed = DiffCursor::from_str(&next.to_string()).unwrap();
                assert_eq!(parsed.to_string(), next.to_string());
                cursor = Some(parsed);
            }
            None => return Ok(pages),
        }
    }
}

/// An item of a diff aligned by entry: the entry at `index` of `kind`, `offset` entries after the
/// `Start` of its call, with `request` and `result`.
fn marker(
    index: u64,
    offset: u64,
    kind: &str,
    request: Option<&str>,
    result: Option<&str>,
) -> DiffEntry {
    DiffEntry {
        function: None,
        start_offset: Some(offset),
        ..entry(index, kind, "", request, result)
    }
}

/// A frame of the request body of the send that started at `start`, with `payload`.
fn frame(index: u64, start: u64, payload: &str) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::HostStreamFrame(HostStreamFrameParams {
        timestamp: Timestamp::from(index * 1000),
        parent_start_index: at(start),
        kind: HostStreamKind::P3HttpRequestBody,
        payload: text_value(payload),
    });
    (at(index), entry)
}

/// The diff of the agents with `a` and `b` aligned by `alignment`, at every page size from 1
/// to 8: the same at each size, with the pages of each size. A page aligned by entry reads one
/// oplog page of each agent and no look-ahead.
async fn paged_aligned(
    alignment: DiffAlignment,
    a: &[(OplogIndex, PublicOplogEntry)],
    b: &[(OplogIndex, PublicOplogEntry)],
) -> (DiffAlignment, u64, Vec<DiffPair>) {
    paged_at(alignment, a, b, 1..=8).await
}

/// The diff of the agents with `a` and `b` aligned by `alignment`, at each page size of `counts`:
/// the same at each size.
async fn paged_at(
    alignment: DiffAlignment,
    a: &[(OplogIndex, PublicOplogEntry)],
    b: &[(OplogIndex, PublicOplogEntry)],
    counts: impl IntoIterator<Item = u64>,
) -> (DiffAlignment, u64, Vec<DiffPair>) {
    let (alignment, common, pairs, _) = paged_operands(
        alignment,
        (&agent_operand(1), &agent_operand(2)),
        a,
        b,
        counts,
    )
    .await;
    (alignment, common, pairs)
}

/// The diff of `operands`, of the agents with `a` and `b`, aligned by `alignment`, at each page
/// size of `counts`, with the positions of the common part that it did not compare all of: the
/// same at each size.
async fn paged_operands(
    alignment: DiffAlignment,
    operands: (&DiffOperand, &DiffOperand),
    a: &[(OplogIndex, PublicOplogEntry)],
    b: &[(OplogIndex, PublicOplogEntry)],
    counts: impl IntoIterator<Item = u64>,
) -> (DiffAlignment, u64, Vec<DiffPair>, Vec<NotCompared>) {
    let oplog = |entries: &[(OplogIndex, PublicOplogEntry)]| {
        entries.iter().map(|(_, entry)| entry.clone()).collect()
    };
    let mut results = Vec::new();
    for count in counts {
        let mut oplogs = FakeOplogs::new(vec![(1, oplog(a)), (2, oplog(b))]);
        let pages = follow_aligned(
            &mut oplogs,
            alignment,
            operands.0,
            operands.1,
            |_| count,
            |_, _| {},
        )
        .await
        .unwrap();
        // The search for the first entry of an invocation reads one entry of its operand.
        let searches = [operands.0, operands.1]
            .iter()
            .filter(|operand| operand.invocation.is_some())
            .count();
        for page in &pages {
            assert_eq!(page.page.alignment, alignment);
            if alignment == DiffAlignment::Entry {
                assert!(
                    page.read <= 2 * count as usize + searches,
                    "a page reads one oplog page of each agent, but read {}",
                    page.read
                );
            }
        }
        // A page reads from a cursor with the component revision there, also a frame of a
        // request body, so that the worker does not scan the oplog before it without a limit.
        assert_eq!(oplogs.from_reads, 0, "page size {count}");
        let (common, pairs) = result(&pages);
        let not_compared = pages
            .iter()
            .flat_map(|page| page.page.not_compared.clone())
            .collect();
        results.push((alignment, common, pairs, not_compared));
    }
    for other in &results[1..] {
        assert_eq!(other, &results[0], "pages of another size");
    }
    results.remove(0)
}

/// Aligned by entry, each oplog entry is an item, also the entries that end or continue a
/// call: an `End` or `Cancelled` with the result of its call, the delivery of a completion, and
/// a frame of a request body with its payload. Two runs that did the same, whose calls end in
/// another order, part at the first end that differs, where the alignment by call has no pairs.
#[test]
async fn aligned_by_entry_each_entry_is_an_item() {
    let send = "http::client::send";
    let a = vec![
        started(1, 0xa, "input"),
        start(2, send, "1", Some(1)),
        start(3, send, "2", Some(1)),
        body_frame(4, 3, SerializableP3HttpRequestBodyFrame::End),
        end(5, 2, "200"),
        delivered(6, 2),
        end(7, 3, "201"),
    ];
    let b = vec![
        started(1, 0xb, "input"),
        start(2, send, "1", Some(1)),
        start(3, send, "2", Some(1)),
        body_frame(4, 3, SerializableP3HttpRequestBodyFrame::End),
        end(5, 3, "201"),
        end(6, 2, "200"),
        delivered(7, 2),
    ];

    assert_eq!(
        paged_at(DiffAlignment::Call, &a, &b, [ONE_PAGE]).await,
        (DiffAlignment::Call, 3, vec![])
    );
    assert_eq!(
        paged_aligned(DiffAlignment::Entry, &a, &b).await,
        (
            DiffAlignment::Entry,
            4,
            vec![
                DiffPair {
                    position: 5,
                    a: Some(marker(5, 3, "End", None, Some("200"))),
                    b: Some(marker(5, 2, "End", None, Some("201"))),
                },
                DiffPair {
                    position: 6,
                    a: Some(marker(6, 4, "CompletionDelivered", None, None)),
                    b: Some(marker(6, 4, "End", None, Some("200"))),
                },
                DiffPair {
                    position: 7,
                    a: Some(marker(7, 4, "End", None, Some("201"))),
                    b: Some(marker(7, 5, "CompletionDelivered", None, None)),
                },
            ]
        )
    );
}

/// Aligned by entry, two runs of controlled entries part at their 42nd entry: each run starts an
/// invocation, then makes calls that each have a `Start`, an `End` and a delivery, and the 14th
/// call ends with another result. The diff reports a common part of 41 and the pair of `End`s
/// at 42, at every page size.
#[test]
async fn aligned_by_entry_two_runs_part_at_their_42nd_entry() {
    let send = "http::client::send";
    let run = |failing: &str| {
        let mut run = vec![started(1, 0xa, "input")];
        for call in 0..20u64 {
            let at = 2 + 3 * call;
            let result = if call == 13 { failing } else { "200" };
            run.extend([
                start(at, send, &format!("request {call}"), Some(1)),
                end(at + 1, at, result),
                delivered(at + 2, at),
            ]);
        }
        run
    };

    let (_, common, pairs) = paged_aligned(DiffAlignment::Entry, &run("200"), &run("500")).await;

    assert_eq!(common, 41);
    assert_eq!(
        pairs[0],
        DiffPair {
            position: 42,
            a: Some(marker(42, 1, "End", None, Some("200"))),
            b: Some(marker(42, 1, "End", None, Some("500"))),
        }
    );
    assert_eq!(pairs.len(), 61 - 41, "every entry from the 42nd is a pair");
}

/// Two calls end in the same order with the same results, but their completions are delivered
/// in another order: A before B in one run, and B before A in the other. Aligned by entry, the
/// diff parts at the first delivery, because the deliveries belong to other calls. Aligned by
/// call, the runs have no pair, although a guest that waits for the first result can take
/// another branch.
#[test]
async fn deliveries_in_another_order_part_only_aligned_by_entry() {
    let send = "http::client::send";
    let run = |first: u64, second: u64| {
        vec![
            started(1, 0xa, "input"),
            start(2, send, "a", Some(1)),
            start(3, send, "b", Some(1)),
            end(4, 2, "200"),
            end(5, 3, "201"),
            delivered(6, first),
            delivered(7, second),
        ]
    };
    let (a, b) = (run(2, 3), run(3, 2));

    assert_eq!(
        paged_aligned(DiffAlignment::Call, &a, &b).await,
        (DiffAlignment::Call, 3, vec![])
    );
    let (alignment, common, pairs) = paged_aligned(DiffAlignment::Entry, &a, &b).await;
    assert_eq!((alignment, common), (DiffAlignment::Entry, 5));
    assert_eq!(
        pairs.iter().map(|pair| pair.position).collect::<Vec<_>>(),
        vec![6, 7],
        "the runs part at the first delivery"
    );
}

/// A log line of the agent, which belongs to no invocation.
fn log(index: u64, message: &str) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::Log(LogParams {
        timestamp: Timestamp::from(index * 1000),
        invocation_id: None,
        level: LogLevel::Info,
        context: String::new(),
        message: message.to_string(),
        trace_context: None,
    });
    (at(index), entry)
}

/// The diff of invocation 0xa of the agents with `a` and `b`, aligned by entry, at every page
/// size from 1 to 8.
async fn invocation_diff(
    a: &[(OplogIndex, PublicOplogEntry)],
    b: &[(OplogIndex, PublicOplogEntry)],
) -> (u64, Vec<u64>, Vec<NotCompared>) {
    let (_, common, pairs, not_compared) = paged_operands(
        DiffAlignment::Entry,
        (&invocation_operand(1, 0xa), &invocation_operand(2, 0xa)),
        a,
        b,
        1..=8,
    )
    .await;
    let positions = pairs.iter().map(|pair| pair.position).collect();
    (common, positions, not_compared)
}

/// Aligned by entry, the deliveries of two calls in another order part an invocation diff, also
/// when log lines of the agent, which are not items of the invocation, lie between them: an entry
/// names its call by the distance in items of the invocation, not in oplog indexes. In one run A
/// is delivered before B and in the other B before A, so that the distances in oplog indexes are
/// the same in both runs.
#[test]
async fn aligned_by_entry_reversed_deliveries_part_an_invocation_diff_across_log_lines() {
    let send = "http::client::send";
    let calls = || {
        vec![
            started(1, 0xa, "input"),
            start(2, send, "a", Some(1)),
            start(3, send, "b", Some(1)),
            end(4, 2, "200"),
            end(5, 3, "201"),
        ]
    };
    let mut a = calls();
    a.extend([delivered(6, 2), log(7, "x"), log(8, "y"), delivered(9, 3)]);
    let mut b = calls();
    b.extend([log(6, "x"), delivered(7, 3), delivered(8, 2)]);

    assert_eq!(invocation_diff(&a, &b).await, (5, vec![6, 7], vec![]));
}

/// Aligned by entry, a log line of the agent between the entries of an invocation does not make
/// the same deliveries of two runs differ.
#[test]
async fn aligned_by_entry_a_log_line_of_the_agent_does_not_part_an_invocation_diff() {
    let send = "http::client::send";
    let calls = || {
        vec![
            started(1, 0xa, "input"),
            start(2, send, "a", Some(1)),
            start(3, send, "b", Some(1)),
            end(4, 2, "200"),
            end(5, 3, "201"),
        ]
    };
    let mut a = calls();
    a.extend([delivered(6, 2), delivered(7, 3)]);
    let mut b = calls();
    b.extend([log(6, "x"), delivered(7, 2), delivered(8, 3)]);

    assert_eq!(invocation_diff(&a, &b).await, (7, vec![], vec![]));
}

/// Aligned by entry, the diff knows the position of at most 64 calls whose entries can still
/// come: a call leaves at its delivery or discard, and the oldest call leaves when a 65th starts.
/// An entry of a call that left names no call: the diff does not compare its call, and the page
/// names its position when it is in the common part.
#[test]
async fn aligned_by_entry_an_entry_of_a_call_past_the_last_64_is_not_compared() {
    let send = "http::client::send";
    // A long call X, then `others` calls that start and end without a delivery, a log line of
    // the agent when `logged`, and then the end of X.
    let run = |others: u64, logged: bool| {
        let mut run = vec![started(1, 0xa, "input"), start(2, send, "x", Some(1))];
        let mut index = 3;
        for call in 0..others {
            run.push(start(index, send, &format!("{call}"), Some(1)));
            run.push(end(index + 1, index, "200"));
            index += 2;
        }
        if logged {
            run.push(log(index, "between"));
            index += 1;
        }
        run.push(end(index, 2, "x"));
        run
    };

    // X and 63 other calls are 64 calls.
    let (common, pairs, not_compared) = invocation_diff(&run(63, false), &run(63, true)).await;
    assert_eq!((pairs, not_compared), (vec![], vec![]));
    assert_eq!(common, run(63, false).len() as u64);

    // 100 other calls whose completions are delivered or discarded leave, so X stays.
    let delivered_run = |logged: bool, marker: fn(u64, u64) -> (OplogIndex, PublicOplogEntry)| {
        let mut run = vec![started(1, 0xa, "input"), start(2, send, "x", Some(1))];
        let mut index = 3;
        for call in 0..100u64 {
            run.extend([
                start(index, send, &format!("{call}"), Some(1)),
                end(index + 1, index, "200"),
                marker(index + 2, index),
            ]);
            index += 3;
        }
        if logged {
            run.push(log(index, "between"));
            index += 1;
        }
        run.push(end(index, 2, "x"));
        run
    };
    for marker in [delivered, discarded] {
        let (common, pairs, not_compared) =
            invocation_diff(&delivered_run(false, marker), &delivered_run(true, marker)).await;
        assert_eq!((pairs, not_compared), (vec![], vec![]));
        assert_eq!(common, delivered_run(false, marker).len() as u64);
    }

    // A 64th other call pushes X out.
    let (a, b) = (run(64, false), run(64, true));
    let (common, pairs, not_compared) = invocation_diff(&a, &b).await;
    let last = a.len() as u64;
    assert_eq!((common, pairs), (last, vec![]));
    assert_eq!(
        not_compared,
        vec![NotCompared {
            position: last,
            a: a.last().unwrap().0,
            b: b.last().unwrap().0,
        }]
    );
}

/// Aligned by entry, two frames of a request body with other payloads differ, and a call that
/// is cancelled differs from one that ends.
#[test]
async fn aligned_by_entry_frames_and_ends_compare_by_payload_and_kind() {
    let send = "http::client::send";
    let run = |payload: &str, cancel: bool| {
        vec![
            start(1, send, "r", None),
            frame(2, 1, payload),
            if cancel {
                cancelled(3, 1, "200")
            } else {
                end(3, 1, "200")
            },
        ]
    };

    assert_eq!(
        paged_aligned(DiffAlignment::Entry, &run("abc", false), &run("abd", false)).await,
        (
            DiffAlignment::Entry,
            1,
            vec![
                DiffPair {
                    position: 2,
                    a: Some(marker(2, 1, "HostStreamFrame", Some("abc"), None)),
                    b: Some(marker(2, 1, "HostStreamFrame", Some("abd"), None)),
                },
                DiffPair {
                    position: 3,
                    a: Some(marker(3, 2, "End", None, Some("200"))),
                    b: Some(marker(3, 2, "End", None, Some("200"))),
                },
            ]
        )
    );
    assert_eq!(
        paged_aligned(DiffAlignment::Entry, &run("abc", false), &run("abc", true)).await,
        (
            DiffAlignment::Entry,
            2,
            vec![DiffPair {
                position: 3,
                a: Some(marker(3, 2, "End", None, Some("200"))),
                b: Some(marker(3, 2, "Cancelled", None, Some("200"))),
            }]
        )
    );
}

/// A frame of the request body of the send that started at `start`, recorded as the worker
/// records it.
fn body_frame(
    index: u64,
    start: u64,
    frame: SerializableP3HttpRequestBodyFrame,
) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::HostStreamFrame(HostStreamFrameParams {
        timestamp: Timestamp::from(index * 1000),
        parent_start_index: at(start),
        kind: HostStreamKind::P3HttpRequestBody,
        payload: HostRequestP3HttpClientRequestBodyFrame { frame }
            .into_typed_schema_value()
            .unwrap(),
    });
    (at(index), entry)
}

fn data(offset: u64, bytes: &str) -> SerializableP3HttpRequestBodyFrame {
    SerializableP3HttpRequestBodyFrame::Data {
        offset,
        bytes: bytes.as_bytes().to_vec(),
    }
}

/// The `End` at `index` of the send that started at `start`: a response with a recorded request
/// body, whose recording had reached its terminal frame when `complete`.
fn send_end(index: u64, start: u64, complete: bool) -> (OplogIndex, PublicOplogEntry) {
    let response = HostResponseP3HttpClientSendResult {
        result: SerializableP3HttpClientSendResult::SuccessWithRecordedRequestBody {
            headers: SerializableResponseHeaders {
                status: 200,
                headers: HashMap::new(),
            },
            recording_complete_at_end: complete,
        },
    }
    .into_typed_schema_value()
    .unwrap();
    let (index, mut entry) = end(index, start, "");
    if let PublicOplogEntry::End(params) = &mut entry {
        params.response = Some(response);
    }
    (index, entry)
}

/// A run that sends a `POST` with `body` in two frames and its terminal frame, each after `gap`
/// other entries, all before the `End` of the send, then has one more item: `3 * gap + 2` items.
fn post(body: &str, gap: usize) -> Vec<(OplogIndex, PublicOplogEntry)> {
    let (first, second) = body.split_at(body.len() / 2);
    let frames = vec![
        data(0, first),
        data(first.len() as u64, second),
        SerializableP3HttpRequestBodyFrame::End,
    ];
    recorded_send(frames, vec![], gap, true)
}

/// A page large enough to hold every entry of a test oplog.
const ONE_PAGE: u64 = 64;

/// A frame of a request body that a page from the retained start holds before an entry that
/// sets the component revision has no cursor there. While the send stays open, the next page
/// reads the frame again from a cursor that the scan finds within the scan budget, and not from
/// its index.
#[test]
async fn a_frame_before_an_update_is_read_again_from_a_cursor() {
    let send = "http::client::send";
    let run = |second: &str| {
        let mut run = vec![
            start(1, send, "POST", None),
            body_frame(2, 1, data(0, "ab")),
            (at(3), update(3, 2)),
        ];
        run.extend((4..13).map(|index| (at(index), item(0xb, "x"))));
        run.push(body_frame(13, 1, data(2, second)));
        run.push(body_frame(14, 1, SerializableP3HttpRequestBodyFrame::End));
        run.push(send_end(15, 1, true));
        run
    };
    let (a, b) = (run("cd"), run("cx"));

    let whole = paged_at(DiffAlignment::Call, &a, &b, [ONE_PAGE]).await;

    assert_eq!(whole.1, 0, "the bodies differ");
    assert_eq!(paged_aligned(DiffAlignment::Call, &a, &b).await, whole);
}

/// Aligned by call, the item of a send holds the request body of its frames, also of frames with
/// other entries between them, and two sends whose bodies have the same length but other bytes
/// differ in it.
/// The output shows the length of the body and its SHA-256, not its bytes.
#[test]
async fn aligned_by_call_a_send_compares_its_whole_request_body() {
    for gap in [0, 9] {
        let (_, common, pairs) = paged_at(
            DiffAlignment::Call,
            &post("abcd", gap),
            &post("abdd", gap),
            [ONE_PAGE],
        )
        .await;

        assert_eq!((common, pairs.len()), (0, 3 * gap + 2), "gap {gap}");
        let (a, b) = (pairs[0].a.as_ref().unwrap(), pairs[0].b.as_ref().unwrap());
        assert_eq!((a.kind.as_str(), b.kind.as_str()), ("End", "End"));
        assert_eq!((&a.request, &a.result), (&b.request, &b.result));
        let json = serde_json::to_value(a).unwrap();
        assert_eq!(json["requestBody"]["length"], 4, "{json}");
        let abcd = sha2::Sha256::digest(b"abcd")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(json["requestBody"]["sha256"], abcd.as_str(), "{json}");
        assert!(!json.to_string().contains("abcd"), "{json}");

        let (_, common, pairs) = paged_at(
            DiffAlignment::Call,
            &post("abcd", gap),
            &post("abcd", gap),
            [ONE_PAGE],
        )
        .await;
        assert_eq!((common, pairs), (3 * gap as u64 + 2, vec![]), "gap {gap}");
    }
}

/// The request body of a send merges its frames by offset: a recording that a restart resumed
/// at an offset that an earlier frame covered gives the body that one recording gives. The
/// trailers and the terminal frame count too. A body without its terminal frame is not
/// compared.
#[test]
async fn the_request_body_of_a_send_merges_its_frames_by_offset() {
    let send = "http::client::send";
    let run = |frames: Vec<SerializableP3HttpRequestBodyFrame>| {
        let mut run = vec![start(1, send, "POST", None)];
        for frame in frames {
            let index = run.len() as u64 + 1;
            run.push(body_frame(index, 1, frame));
        }
        let index = run.len() as u64 + 1;
        run.push(send_end(index, 1, true));
        run
    };
    let end = || SerializableP3HttpRequestBodyFrame::End;
    let once = run(vec![data(0, "abcdef"), end()]);
    let resumed = run(vec![data(0, "abc"), data(0, "abcd"), data(4, "ef"), end()]);
    let trailers = run(vec![
        data(0, "abcdef"),
        SerializableP3HttpRequestBodyFrame::Trailers(Some(HashMap::new())),
        end(),
    ]);
    let unfinished = run(vec![data(0, "abcdef")]);

    assert_eq!(
        paged_at(DiffAlignment::Call, &once, &resumed, [ONE_PAGE]).await,
        (DiffAlignment::Call, 1, vec![])
    );
    let (_, common, pairs) = paged_at(DiffAlignment::Call, &once, &trailers, [ONE_PAGE]).await;
    assert_eq!((common, pairs.len()), (0, 1), "trailers");
    assert_eq!(
        paged_at(DiffAlignment::Call, &once, &unfinished, [ONE_PAGE]).await,
        (DiffAlignment::Call, 1, vec![]),
        "no terminal frame"
    );
}

/// The request body of a send crosses diff pages: at every page size, the diff gives what one
/// page gives, also when frames of its body lie on earlier pages than its `End`, and the next
/// page looks on after them.
#[test]
async fn a_request_body_crosses_diff_pages() {
    for gap in [0, 9] {
        let (abcd, abdd) = (post("abcd", gap), post("abdd", gap));
        for (a, b) in [(&abcd, &abdd), (&abcd, &abcd)] {
            let whole = paged_at(DiffAlignment::Call, a, b, [ONE_PAGE]).await;
            assert_eq!(
                paged_aligned(DiffAlignment::Call, a, b).await,
                whole,
                "gap {gap}"
            );
        }
    }
    let long = "0123456789abcdef".repeat(9);
    let mut other = long.clone().into_bytes();
    other[100] = b'x';
    let other = String::from_utf8(other).unwrap();
    let whole = paged_at(
        DiffAlignment::Call,
        &post(&long, 5),
        &post(&other, 5),
        [ONE_PAGE],
    )
    .await;
    assert_eq!(whole.1, 0, "the bodies differ");
    assert_eq!(
        paged_aligned(DiffAlignment::Call, &post(&long, 5), &post(&other, 5)).await,
        whole,
        "a body of more than one block"
    );

    // One operand finds the end of its send while the other still looks for it, so the first
    // aligns nothing and reads the send again from where its look-ahead started. Its trailers
    // count once.
    let with_trailers = |gap: usize| {
        let mut run = post("abcd", gap);
        let terminal = run.len() - 3;
        let trailers = SerializableP3HttpRequestBodyFrame::Trailers(Some(HashMap::new()));
        run.insert(terminal, body_frame(0, 1, trailers));
        run
    };
    let (near, far) = (with_trailers(0), with_trailers(9));
    let whole = paged_at(DiffAlignment::Call, &near, &far, [ONE_PAGE]).await;
    assert_eq!(whole.1, 1, "the sends are the same");
    assert_eq!(
        paged_aligned(DiffAlignment::Call, &near, &far).await,
        whole,
        "the end of one send is found first"
    );
    // The oplog of one operand ends before the `End` of its send: the send is complete there,
    // and the next page looks ahead again from where this look-ahead started.
    let mut ending = near.clone();
    ending.truncate(near.len() - 2);
    let whole = paged_at(DiffAlignment::Call, &ending, &far, [ONE_PAGE]).await;
    assert_eq!(whole.1, 0, "only one send has its end");
    assert_eq!(
        paged_aligned(DiffAlignment::Call, &ending, &far).await,
        whole,
        "the oplog of one operand ends first"
    );
}

/// A run that sends a `POST` with the frames `before` between its `Start` and its `End`, `gap`
/// other entries before each of them, and the frames `after` after the `End`, whose result has
/// `recording_complete_at_end` set to `complete`. One more item follows.
fn recorded_send(
    before: Vec<SerializableP3HttpRequestBodyFrame>,
    after: Vec<SerializableP3HttpRequestBodyFrame>,
    gap: usize,
    complete: bool,
) -> Vec<(OplogIndex, PublicOplogEntry)> {
    let mut run = vec![start(1, "http::client::send", "POST", None)];
    let next = |run: &Vec<(OplogIndex, PublicOplogEntry)>| run.len() as u64 + 1;
    for frame in before {
        for _ in 0..gap {
            run.push((at(next(&run)), item(0xb, "other")));
        }
        run.push(body_frame(next(&run), 1, frame));
    }
    run.push(send_end(next(&run), 1, complete));
    for frame in after {
        run.push(body_frame(next(&run), 1, frame));
    }
    run.push((at(next(&run)), item(0xa, "after")));
    run
}

/// The request body of the item of the send in `run`, as the output shows it.
async fn shown_body(run: Vec<(OplogIndex, PublicOplogEntry)>) -> serde_json::Value {
    let (items, _) = entries_of(None, run, vec![]).await;
    serde_json::to_value(&items[0]).unwrap()["requestBody"].clone()
}

/// The worker records the frames of a body by concurrent appends, so the oplog can hold them in
/// another order than their offsets, and the terminal frame before the last data frames.
/// Two bodies with the same bytes are the same, and two bodies with other bytes differ, in
/// whatever order their frames were recorded, also when the frames cross diff pages.
#[test]
async fn request_bodies_compare_whatever_order_their_frames_were_recorded_in() {
    let end = || SerializableP3HttpRequestBodyFrame::End;
    for gap in [0, 5] {
        let send = |frames| recorded_send(frames, vec![], gap, true);
        let ordered = send(vec![data(0, "abc"), data(3, "def"), end()]);
        let reordered = send(vec![data(3, "def"), data(0, "abc"), end()]);
        let early_end = send(vec![end(), data(3, "def"), data(0, "abc")]);
        let other = send(vec![data(3, "deX"), data(0, "abc"), end()]);
        let secret = send(vec![end(), data(0, "SECRET")]);
        let different = send(vec![end(), data(0, "OTHER!")]);

        // The send, the other entries before its three frames, and the item after it.
        let items = 3 * gap as u64 + 2;
        for same in [&reordered, &early_end] {
            assert_eq!(
                paged_aligned(DiffAlignment::Call, &ordered, same).await,
                (DiffAlignment::Call, items, vec![]),
                "gap {gap}"
            );
        }
        for (a, b) in [(&ordered, &other), (&secret, &different)] {
            let (_, common, pairs) = paged_aligned(DiffAlignment::Call, a, b).await;
            assert_eq!(common, 0, "gap {gap}");
            let (a, b) = (pairs[0].a.as_ref().unwrap(), pairs[0].b.as_ref().unwrap());
            assert_eq!((&a.request, &a.result), (&b.request, &b.result));
            assert_ne!(a.request_body, b.request_body);
        }
        let json = shown_body(secret).await;
        assert_eq!(json["compared"], true, "{json}");
        assert_eq!(json["length"], 6, "{json}");
    }
}

/// A body counts only where the oplog shows that it is complete: the result of the send says
/// that its recording was complete at the `End`, and the frames before the `End` hold its
/// terminal frame and every byte up to the last. Elsewhere the output marks the body as not
/// compared, and the diff compares the rest of the send.
#[test]
async fn a_request_body_that_the_oplog_does_not_show_complete_is_not_compared() {
    let end = || SerializableP3HttpRequestBodyFrame::End;
    let late = |bytes| recorded_send(vec![], vec![end(), data(0, bytes)], 0, false);
    assert_eq!(
        paged_aligned(DiffAlignment::Call, &late("SECRET"), &late("OTHER!")).await,
        (DiffAlignment::Call, 2, vec![]),
        "the rest of the sends is the same"
    );
    let mut open = recorded_send(vec![data(0, "abc"), end()], vec![], 0, true);
    open.truncate(3);
    for (name, run) in [
        ("finished after the End", late("SECRET")),
        (
            "complete before the End by its frames, but not by its result",
            recorded_send(vec![data(0, "abc"), end()], vec![data(3, "def")], 0, false),
        ),
        (
            "no terminal frame",
            recorded_send(vec![data(0, "abc")], vec![], 0, true),
        ),
        (
            "bytes missing before the last frame",
            recorded_send(vec![data(3, "def"), end()], vec![], 0, true),
        ),
        ("open at the end of the oplog", open),
    ] {
        assert_eq!(
            shown_body(run).await,
            serde_json::json!({ "compared": false }),
            "{name}"
        );
    }
}

/// The positions of the common part that the diff of the agents with `a` and `b` did not compare
/// all of, at every page size from 1 to 8: the same at each size.
async fn not_compared_at_every_size(
    alignment: DiffAlignment,
    a: &[(OplogIndex, PublicOplogEntry)],
    b: &[(OplogIndex, PublicOplogEntry)],
) -> Vec<NotCompared> {
    let oplog = |entries: &[(OplogIndex, PublicOplogEntry)]| {
        entries.iter().map(|(_, entry)| entry.clone()).collect()
    };
    let mut results = Vec::new();
    for count in 1..=8 {
        let mut oplogs = FakeOplogs::new(vec![(1, oplog(a)), (2, oplog(b))]);
        let pages = follow_aligned(
            &mut oplogs,
            alignment,
            &agent_operand(1),
            &agent_operand(2),
            |_| count,
            |_, _| {},
        )
        .await
        .unwrap();
        results.push(
            pages
                .iter()
                .flat_map(|page| page.page.not_compared.clone())
                .collect::<Vec<_>>(),
        );
    }
    for other in &results[1..] {
        assert_eq!(other, &results[0], "pages of another size");
    }
    results.remove(0)
}

/// A body that the diff does not compare does not vanish into the common part: the page names
/// its position and the items of both operands, and the text output prints a line for it. A
/// common item whose body the diff compared is not named.
#[test]
async fn a_request_body_that_is_not_compared_is_named_by_the_page() {
    use crate::model::oplog_diff::DiffPageView;
    let end = || SerializableP3HttpRequestBodyFrame::End;
    let late = |bytes| recorded_send(vec![], vec![end(), data(0, bytes)], 0, false);
    let complete = |bytes| recorded_send(vec![data(0, bytes), end()], vec![], 0, true);

    let named =
        not_compared_at_every_size(DiffAlignment::Call, &late("SECRET"), &late("OTHER!")).await;
    let compared =
        not_compared_at_every_size(DiffAlignment::Call, &complete("abc"), &complete("abc")).await;

    assert_eq!(
        named,
        vec![NotCompared {
            position: 1,
            a: at(1),
            b: at(1),
        }]
    );
    assert_eq!(compared, vec![]);

    let oplog = |run: Vec<(OplogIndex, PublicOplogEntry)>| {
        run.into_iter().map(|(_, entry)| entry).collect::<Vec<_>>()
    };
    let mut oplogs = FakeOplogs::new(vec![(1, oplog(late("SECRET"))), (2, oplog(late("OTHER!")))]);
    let page = diff_page(
        &mut oplogs,
        &agent_operand(1),
        &agent_operand(2),
        DiffAlignment::Call,
        None,
        ONE_PAGE,
    )
    .await
    .unwrap();
    let text = DiffPageView::from(page).text();
    assert!(
        text.iter()
            .any(|line| line.starts_with("Not compared:") && line.contains('1')),
        "{text:?}"
    );
}

/// After the operands part, the text output names a pair whose request body or call the diff
/// did not compare on either side, also next to a part that differs, so that a pair it could
/// not compare does not read as the same. A pair that it compared in full and that is the same
/// names nothing.
#[test]
fn the_text_output_names_the_parts_of_a_pair_that_the_diff_did_not_compare() {
    use crate::model::oplog_diff::DiffPageView;
    let promise = |index: u64| {
        entry(
            index,
            "End",
            "golem::api::get_promise_result",
            Some("p"),
            Some("ok"),
        )
    };
    let call_not_compared = |index: u64| DiffEntry {
        call_compared: false,
        ..promise(index)
    };
    // A send whose empty body the diff compared.
    let compared_send = |index: u64, end: u64| {
        let mut body = RequestBody::default();
        let terminal = HostRequestP3HttpClientRequestBodyFrame {
            frame: SerializableP3HttpRequestBodyFrame::End,
        }
        .into_typed_schema_value()
        .unwrap();
        body.add(at(end - 1), &terminal);
        body.finish(Some(true));
        assert!(body.compared());
        DiffEntry {
            request_body: Some(body),
            ..ended_send(index, end, "r", "200")
        }
    };
    // The rows of a page after the operands part at position 5, with the pairs of `items`.
    let rows = |alignment: DiffAlignment, items: Vec<(DiffEntry, DiffEntry)>| {
        let pairs = items
            .into_iter()
            .enumerate()
            .map(|(at, (a, b))| DiffPair {
                position: 5 + at as u64,
                a: Some(a),
                b: Some(b),
            })
            .collect();
        let text = DiffPageView {
            alignment,
            common: 4,
            pairs,
            not_compared: vec![],
            cursor: None,
            incomplete: false,
        }
        .text();
        text[1].lines().map(str::to_string).collect::<Vec<_>>()
    };
    let row = |rows: &[String], a: &str| {
        rows.iter()
            .find(|line| line.contains(a))
            .unwrap_or_else(|| panic!("no row of {a}: {rows:#?}"))
            .clone()
    };

    let by_call = rows(
        DiffAlignment::Call,
        vec![
            (
                ended_send(101, 111, "r", "200"),
                ended_send(201, 211, "r", "500"),
            ),
            (
                ended_send(102, 112, "r", "200"),
                ended_send(202, 212, "r", "200"),
            ),
            (promise(103), promise(203)),
            (compared_send(104, 114), ended_send(204, 214, "r", "200")),
            (ended_send(105, 115, "r", "200"), compared_send(205, 215)),
            (compared_send(106, 116), compared_send(206, 216)),
        ],
    );
    let by_entry = rows(
        DiffAlignment::Entry,
        vec![
            (call_not_compared(101), call_not_compared(201)),
            (promise(102), promise(202)),
            (call_not_compared(103), promise(203)),
            (promise(104), call_not_compared(204)),
        ],
    );

    // The "Differs in" cell of the row of the item of the first operand at `a`. The table has
    // other separators when the output has colors.
    let differs_in = |rows: &[String], a: &str| {
        let row = row(rows, a);
        row.split(['|', '│', '┆'])
            .nth(4)
            .unwrap_or_else(|| panic!("no cell: {row}"))
            .trim()
            .to_string()
    };
    let body = "request body not compared";
    for (rows, a, cell) in [
        (&by_call, "101-111", "result, request body not compared"),
        (&by_call, "102-112", body),
        (&by_call, "103 End", ""),
        (&by_call, "104-114", body),
        (&by_call, "105-115", body),
        (&by_call, "106-116", ""),
        (&by_entry, "101 End", "call not compared"),
        (&by_entry, "102 End", ""),
        (&by_entry, "103 End", "call not compared"),
        (&by_entry, "104 End", "call not compared"),
    ] {
        assert_eq!(differs_in(rows, a), cell, "row of {a}");
    }
}

/// A send that fails has no `recording_complete_at_end`, and the worker can append the frames
/// of its body after its `End`. The diff does not compare the body of a failed send, so two
/// failed sends with other bodies do not vanish into the common part: the item shows the body
/// as not compared, the page names its position, and the text output prints a line for it.
#[test]
async fn the_request_body_of_a_failed_send_is_not_compared() {
    use crate::model::oplog_diff::DiffPageView;
    let failed = |bytes: &str| {
        let mut run = recorded_send(
            vec![],
            vec![data(0, bytes), SerializableP3HttpRequestBodyFrame::End],
            0,
            true,
        );
        if let PublicOplogEntry::End(params) = &mut run[1].1 {
            params.response = Some(
                HostResponseP3HttpClientSendResult {
                    result: SerializableP3HttpClientSendResult::HttpError(
                        SerializableHttpErrorCode::ConnectionRefused,
                    ),
                }
                .into_typed_schema_value()
                .unwrap(),
            );
        }
        run
    };

    assert_eq!(
        shown_body(failed("SECRET")).await,
        serde_json::json!({ "compared": false })
    );
    assert_eq!(
        not_compared_at_every_size(DiffAlignment::Call, &failed("SECRET"), &failed("OTHER!")).await,
        vec![NotCompared {
            position: 1,
            a: at(1),
            b: at(1),
        }]
    );
    let oplog = |run: Vec<(OplogIndex, PublicOplogEntry)>| {
        run.into_iter().map(|(_, entry)| entry).collect::<Vec<_>>()
    };
    let mut oplogs = FakeOplogs::new(vec![
        (1, oplog(failed("SECRET"))),
        (2, oplog(failed("OTHER!"))),
    ]);
    let page = diff_page(
        &mut oplogs,
        &agent_operand(1),
        &agent_operand(2),
        DiffAlignment::Call,
        None,
        ONE_PAGE,
    )
    .await
    .unwrap();
    let text = DiffPageView::from(page).text();
    assert!(
        text.iter()
            .any(|line| line.starts_with("Not compared:") && line.contains('1')),
        "{text:?}"
    );
}

/// The request body of the item of the first operand in the first pair of a diff of `a` and a
/// `GET`, from `cursor` or from the start, as the output shows it.
async fn body_against_get(
    a: Vec<(OplogIndex, PublicOplogEntry)>,
    cursor: Option<&str>,
) -> serde_json::Value {
    let send = "http::client::send";
    let b = vec![start(1, send, "GET", None).1, send_end(2, 1, true).1];
    let a = a.into_iter().map(|(_, entry)| entry).collect();
    let mut oplogs = FakeOplogs::new(vec![(1, a), (2, b)]);
    let cursor = cursor.map(|cursor| DiffCursor::from_str(cursor).unwrap());
    let page = diff_page(
        &mut oplogs,
        &agent_operand(1),
        &agent_operand(2),
        DiffAlignment::Call,
        cursor.as_ref(),
        ONE_PAGE,
    )
    .await
    .unwrap();
    serde_json::to_value(&page.pairs).unwrap()[0]["a"]["requestBody"].clone()
}

/// A body whose frames do not fit is not compared: a frame that a cursor holds and that a page
/// reads again belongs to the send and has the offset that the cursor saved, and a body holds
/// at most 16 frames while it waits for the bytes before them.
#[test]
async fn a_request_body_whose_frames_do_not_fit_is_not_compared() {
    let send = "http::client::send";
    let end = || SerializableP3HttpRequestBodyFrame::End;
    // The cursor holds the frame at 3 at offset 3, and the look-ahead goes on at 4.
    let state = "6a09e667bb67ae853c6ef372a54ff53a510e527f9b05688c1f83d9ab5be0cd19";
    let cursor = pinned(&format!("call.0.0.r.c4-0-~0-{state}-n-n-n-3@3.n.r.n.n.n.n"));
    let held = |frame: (OplogIndex, PublicOplogEntry)| {
        vec![
            start(1, send, "POST", None),
            start(2, send, "PUT", None),
            frame,
            body_frame(4, 1, data(0, "abc")),
            body_frame(5, 1, end()),
            send_end(6, 1, true),
            send_end(7, 2, true),
        ]
    };
    let mut many = vec![start(1, send, "POST", None)];
    // Full blocks, so that only the held frames, and no frames after the last full block, are
    // more than 16.
    let block = "x".repeat(64);
    for frame in 1..=17 {
        many.push(body_frame(frame + 1, 1, data(frame * 64, &block)));
    }
    many.extend([body_frame(19, 1, data(0, &block)), body_frame(20, 1, end())]);
    many.push(send_end(21, 1, true));

    let fits = body_against_get(held(body_frame(3, 1, data(3, "def"))), Some(&cursor)).await;
    assert_eq!(
        (&fits["compared"], &fits["length"]),
        (&true.into(), &6.into()),
        "{fits}"
    );
    for (name, body) in [
        (
            "a frame of another send",
            body_against_get(held(body_frame(3, 2, data(3, "def"))), Some(&cursor)).await,
        ),
        (
            "a frame at another offset",
            body_against_get(held(body_frame(3, 1, data(4, "def"))), Some(&cursor)).await,
        ),
        ("17 frames that wait", body_against_get(many, None).await),
    ] {
        assert_eq!(body, serde_json::json!({ "compared": false }), "{name}");
    }
}

/// A cursor holds no byte of a request body: a page break after a short data frame and before
/// the send ends gives the digest of the whole body, while each cursor names only the frames
/// that hold the bytes after the last full block of SHA-256, and the next page reads them again.
#[test]
async fn a_cursor_holds_no_byte_of_a_request_body() {
    let end = || SerializableP3HttpRequestBodyFrame::End;
    let send = |second: &str| {
        recorded_send(
            vec![data(0, "SECRET"), data(6, second), end()],
            vec![],
            3,
            true,
        )
    };
    let (a, b) = (send("-BYTES"), send("-OTHER"));
    let hex = |text: &str| {
        text.bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };

    let whole = paged_at(DiffAlignment::Call, &a, &b, [ONE_PAGE]).await;
    assert_eq!(paged_aligned(DiffAlignment::Call, &a, &b).await, whole);
    let shown = serde_json::to_value(whole.2[0].a.as_ref().unwrap()).unwrap();
    let digest = sha2::Sha256::digest(b"SECRET-BYTES")
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(shown["requestBody"]["sha256"], digest.as_str(), "{shown}");

    let oplog = |run: &[(OplogIndex, PublicOplogEntry)]| {
        run.iter().map(|(_, entry)| entry.clone()).collect()
    };
    let mut bodies = 0;
    for count in 1..=8 {
        let mut oplogs = FakeOplogs::new(vec![(1, oplog(&a)), (2, oplog(&b))]);
        let pages = follow(
            &mut oplogs,
            &agent_operand(1),
            &agent_operand(2),
            |_| count,
            |_, _| {},
        )
        .await
        .unwrap();
        for cursor in pages.iter().filter_map(|page| page.page.cursor.as_ref()) {
            let text = cursor.to_string();
            bodies += usize::from(text.contains('~'));
            for secret in ["SECRET", "-BYTES", "-OTHER"] {
                assert!(
                    !text.contains(&hex(secret)) && !text.contains(secret),
                    "{text}"
                );
                let error = DiffCursor::from_str(&format!("{text}.x")).unwrap_err();
                assert!(!error.contains(&hex(secret)), "{error}");
            }
        }
    }
    assert!(bodies > 0, "a cursor holds a body that crosses a page");
}

/// A body holds the references of at most 16 frames for the bytes after the last full block of
/// SHA-256. A body whose bytes there come from more frames is not compared, at every page size,
/// and a body whose bytes there come from 16 frames is.
#[test]
async fn a_request_body_whose_last_bytes_come_from_more_than_16_frames_is_not_compared() {
    let end = || SerializableP3HttpRequestBodyFrame::End;
    let send = |frames: u64, last: &str| {
        let mut body = (0..frames - 1)
            .map(|offset| data(offset, "x"))
            .collect::<Vec<_>>();
        body.extend([data(frames - 1, last), end()]);
        recorded_send(body, vec![], 0, true)
    };

    for (frames, compared) in [(16, true), (17, false)] {
        let (a, b) = (send(frames, "y"), send(frames, "z"));
        let (_, common, pairs) = paged_aligned(DiffAlignment::Call, &a, &b).await;
        assert_eq!(
            (common, pairs.len()),
            if compared { (0, 2) } else { (2, 0) },
            "{frames} frames"
        );
        assert_eq!(shown_body(a).await["compared"], compared, "{frames} frames");
    }
    // The recording of the skipped body is complete, so the text output does not blame the
    // oplog for the part that the diff did not compare.
    let oplog = |run: Vec<(OplogIndex, PublicOplogEntry)>| {
        run.into_iter().map(|(_, entry)| entry).collect::<Vec<_>>()
    };
    let mut oplogs = FakeOplogs::new(vec![(1, oplog(send(17, "y"))), (2, oplog(send(17, "y")))]);
    let page = diff_page(
        &mut oplogs,
        &agent_operand(1),
        &agent_operand(2),
        DiffAlignment::Call,
        None,
        ONE_PAGE,
    )
    .await
    .unwrap();
    let text = crate::model::oplog_diff::DiffPageView::from(page).text();
    let line = text
        .iter()
        .find(|line| line.starts_with("Not compared:"))
        .unwrap_or_else(|| panic!("no Not compared line in {text:?}"));
    assert!(
        line.contains("could not compare") && !line.contains("does not show"),
        "{line}"
    );
}

/// A restart can record a part of a body again while the send stays open across pages, so the
/// frames after the last full block of SHA-256 are not in the order of their offsets. Every
/// cursor that the diff prints reads back, and the diff is the same at every page size.
#[test]
async fn a_request_body_recorded_again_after_a_restart_crosses_diff_pages() {
    let end = || SerializableP3HttpRequestBodyFrame::End;
    let send = |body: &str| {
        let frames = vec![
            data(0, &body[..70]),
            data(66, &body[66..76]),
            data(60, &body[60..80]),
            end(),
        ];
        recorded_send(frames, vec![], 2, true)
    };
    let body = "0123456789".repeat(8);
    let mut other = body.clone().into_bytes();
    other[78] = b'x';
    let other = String::from_utf8(other).unwrap();

    let same = paged_at(DiffAlignment::Call, &send(&body), &send(&body), [ONE_PAGE]).await;
    // The send, two other items before each of its four frames, and the item after it.
    assert_eq!(same.1, 10, "the sends are the same");
    assert_eq!(
        paged_aligned(DiffAlignment::Call, &send(&body), &send(&body)).await,
        same
    );
    let differ = paged_at(DiffAlignment::Call, &send(&body), &send(&other), [ONE_PAGE]).await;
    assert_eq!(differ.1, 0, "the last bytes differ");
    assert_eq!(
        paged_aligned(DiffAlignment::Call, &send(&body), &send(&other)).await,
        differ
    );
}

/// A send that is still open where the diff aligns it has no `End`, so the oplog does not show
/// its request body complete, also before its first frame. The page names its position.
#[test]
async fn an_open_send_without_frames_is_not_compared() {
    let send = "http::client::send";
    let open = vec![start(1, send, "POST", None)];

    assert_eq!(
        not_compared_at_every_size(DiffAlignment::Call, &open, &open).await,
        vec![NotCompared {
            position: 1,
            a: at(1),
            b: at(1),
        }]
    );
    // Aligned by entry, the frames are items of their own, and the `Start` holds no body.
    assert_eq!(
        not_compared_at_every_size(DiffAlignment::Entry, &open, &open).await,
        vec![]
    );
    // Another open call has no request body.
    let clock = vec![start(1, "clock::now", "", None)];
    assert_eq!(
        not_compared_at_every_size(DiffAlignment::Call, &clock, &clock).await,
        vec![]
    );
    assert_eq!(shown_body(clock).await, serde_json::Value::Null);
}

/// A page that reads again the frames that a cursor names for the bytes after the last full
/// block of SHA-256 puts the bytes back only when the frames hold them all, one after the
/// other. A gap between the frames, frames shorter than the body, or an entry that is not a
/// frame of the body there makes the body not compared, and the diff goes on.
#[test]
async fn a_request_body_whose_named_frames_do_not_hold_its_last_bytes_is_not_compared() {
    let send = "http::client::send";
    let end = || SerializableP3HttpRequestBodyFrame::End;
    let state = "6a09e667bb67ae853c6ef372a54ff53a510e527f9b05688c1f83d9ab5be0cd19";
    let cursor = |length: u64, tail: &str, scanned: u64| {
        pinned(&format!(
            "call.0.0.r.c{scanned}-0-~{length}-{state}-{tail}-n-n-n.n.r.n.n.n.n"
        ))
    };
    let run = |entries: Vec<(OplogIndex, PublicOplogEntry)>| {
        let mut run = vec![start(1, send, "POST", None)];
        run.extend(entries);
        let next = run.len() as u64 + 1;
        run.extend([body_frame(next, 1, end()), send_end(next + 1, 1, true)]);
        run
    };

    let whole = body_against_get(
        run(vec![body_frame(2, 1, data(0, "abcdef"))]),
        Some(&cursor(6, "0@2", 3)),
    )
    .await;
    let abcdef = sha2::Sha256::digest(b"abcdef")
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(
        (&whole["compared"], &whole["length"], &whole["sha256"]),
        (&true.into(), &6.into(), &abcdef.as_str().into()),
        "{whole}"
    );
    for (name, body) in [
        (
            "a gap between the frames",
            body_against_get(
                run(vec![
                    body_frame(2, 1, data(0, "abc")),
                    body_frame(3, 1, data(5, "x")),
                    body_frame(4, 1, data(3, "def")),
                ]),
                Some(&cursor(6, "0@2,5@3,3@4", 5)),
            )
            .await,
        ),
        (
            "frames shorter than the body",
            body_against_get(
                run(vec![body_frame(2, 1, data(0, "abc"))]),
                Some(&cursor(6, "0@2", 3)),
            )
            .await,
        ),
        (
            "no frame of the body",
            body_against_get(
                run(vec![(at(2), item(0xb, "other"))]),
                Some(&cursor(3, "0@2", 3)),
            )
            .await,
        ),
    ] {
        assert_eq!(body, serde_json::json!({ "compared": false }), "{name}");
    }
}

/// A body holds 16 frames that wait for the bytes before them, also in a cursor between pages,
/// and is compared when the bytes come: at every page size.
#[test]
async fn a_request_body_with_16_waiting_frames_is_compared_across_pages() {
    let send = "http::client::send";
    let end = || SerializableP3HttpRequestBodyFrame::End;
    let block = "x".repeat(64);
    let run = |first: &str| {
        let mut run = vec![start(1, send, "POST", None)];
        for frame in 1..=16 {
            run.push(body_frame(frame + 1, 1, data(frame * 64, &block)));
        }
        run.extend([
            body_frame(18, 1, data(0, first)),
            body_frame(19, 1, end()),
            send_end(20, 1, true),
        ]);
        run
    };
    let (a, b) = (run(&"y".repeat(64)), run(&"z".repeat(64)));

    let (_, common, pairs) = paged_aligned(DiffAlignment::Call, &a, &b).await;

    assert_eq!((common, pairs.len()), (0, 1), "the first blocks differ");
    let body = serde_json::to_value(pairs[0].a.as_ref().unwrap()).unwrap()["requestBody"].clone();
    assert_eq!(
        (&body["compared"], &body["length"]),
        (&true.into(), &1088.into()),
        "{body}"
    );
}

/// SHA-256 hashes at most `u64::MAX / 8` bytes. A cursor whose body is longer is refused, and a
/// body that a frame makes longer is not compared, so the output never computes its length in
/// bits.
#[test]
async fn a_request_body_longer_than_sha256_hashes_is_not_compared() {
    let state = "6a09e667bb67ae853c6ef372a54ff53a510e527f9b05688c1f83d9ab5be0cd19";
    let cursor = |length: u64| {
        pinned(&format!(
            "call.0.0.r.c2-0-~{length}-{state}-n-n-n-n.n.r.n.n.n.n"
        ))
    };
    assert!(DiffCursor::from_str(&cursor(1 << 61)).is_err());

    let send = "http::client::send";
    let near = (1u64 << 61) - 64;
    let a = vec![
        start(1, send, "POST", None).1,
        body_frame(2, 1, data(near, &"x".repeat(100))).1,
        body_frame(3, 1, SerializableP3HttpRequestBodyFrame::End).1,
        send_end(4, 1, true).1,
    ];
    let b = vec![start(1, send, "GET", None).1, send_end(2, 1, true).1];
    let mut oplogs = FakeOplogs::new(vec![(1, a), (2, b)]);
    let cursor = DiffCursor::from_str(&cursor(near)).unwrap();

    let page = diff_page(
        &mut oplogs,
        &agent_operand(1),
        &agent_operand(2),
        DiffAlignment::Call,
        Some(&cursor),
        ONE_PAGE,
    )
    .await
    .unwrap();

    let json = serde_json::to_value(&page.pairs).unwrap();
    assert_eq!(
        json[0]["a"]["requestBody"],
        serde_json::json!({ "compared": false }),
        "{json}"
    );
}

/// A cursor goes on only with the alignment that made it: a cursor of a diff aligned by entry
/// is refused by a diff aligned by call, and the other way round, before any read.
#[test]
async fn a_cursor_of_one_alignment_is_refused_by_the_other() {
    let oplog = items(&["x", "y", "z"]);
    for (made, used) in [
        (DiffAlignment::Entry, DiffAlignment::Call),
        (DiffAlignment::Call, DiffAlignment::Entry),
    ] {
        let mut oplogs = FakeOplogs::new(vec![(1, oplog.clone()), (2, oplog.clone())]);
        let (a, b) = (agent_operand(1), agent_operand(2));
        let first = diff_page(&mut oplogs, &a, &b, made, None, 1).await.unwrap();
        let cursor = first.cursor.expect("the agents have items after the page");
        assert!(
            cursor.to_string().starts_with(&format!("{made}.")),
            "{cursor}"
        );
        oplogs.read = 0;

        let error = diff_page(&mut oplogs, &a, &b, used, Some(&cursor), 1)
            .await
            .expect_err("a cursor of another alignment");

        assert!(
            error.to_string().contains(&format!("--align {made}")),
            "{error}"
        );
        assert_eq!(oplogs.read, 0, "the diff reads nothing");
    }
}

/// A cursor goes on only with the invocations that made it: a cursor of a diff of invocation
/// 0xb of both agents is refused, before any read, when either operand is another invocation of
/// the same agent or the whole agent. With the same invocations it goes on, also with another
/// page size.
#[test]
async fn a_cursor_of_other_invocations_is_refused() {
    let oplog = |other: u128| {
        [
            started(1, 0xb, "in"),
            start(2, "call", "r", Some(1)),
            end(3, 2, "ok"),
            started(4, other, "in"),
            start(5, "call", "r", Some(4)),
            end(6, 5, "ok"),
        ]
        .map(|(_, entry)| entry)
        .to_vec()
    };
    let mut oplogs = FakeOplogs::new(vec![(1, oplog(0xa)), (2, oplog(0xc))]);
    let (a, b) = (invocation_operand(1, 0xb), invocation_operand(2, 0xb));
    let first = diff_page(&mut oplogs, &a, &b, DiffAlignment::Call, None, 1)
        .await
        .unwrap();
    let cursor = first
        .cursor
        .expect("the invocations have items after the page");

    for (other_a, other_b) in [
        (invocation_operand(1, 0xa), b),
        (a, invocation_operand(2, 0xc)),
        (agent_operand(1), b),
        (a, agent_operand(2)),
    ] {
        oplogs.read = 0;
        let error = diff_page(
            &mut oplogs,
            &other_a,
            &other_b,
            DiffAlignment::Call,
            Some(&cursor),
            1,
        )
        .await
        .expect_err("a cursor of other invocations");

        assert!(error.to_string().contains("other invocations"), "{error}");
        assert_eq!(oplogs.read, 0, "the diff reads nothing");
    }

    // Invocation 0xb has the same two items on both agents: its start and its call.
    let mut cursor = Some(cursor);
    let mut common = 0;
    while let Some(next) = cursor {
        let page = diff_page(&mut oplogs, &a, &b, DiffAlignment::Call, Some(&next), 2)
            .await
            .unwrap();
        assert_eq!(page.pairs, vec![]);
        common = page.common;
        cursor = page.cursor;
    }
    assert_eq!(common, 2);
}

/// A cursor expects the incarnation of each agent that the first page of the diff read: when
/// either agent is deleted and created again between two pages, the next page is refused, also
/// when the new incarnation has the same entries. Without a new incarnation, the same pages
/// read to the end.
#[test]
async fn a_cursor_is_refused_after_either_agent_is_created_again() {
    let oplog = items(&["x", "y", "z"]);
    let (a, b) = (agent_operand(1), agent_operand(2));
    for alignment in [DiffAlignment::Entry, DiffAlignment::Call] {
        let mut oplogs = FakeOplogs::new(vec![(1, oplog.clone()), (2, oplog.clone())]);
        follow_aligned(&mut oplogs, alignment, &a, &b, |_| 1, |_, _| {})
            .await
            .expect("the same incarnations read to the end");
        for recreated in [1, 2] {
            let mut oplogs = FakeOplogs::new(vec![(1, oplog.clone()), (2, oplog.clone())]);
            let Err(error) = follow_aligned(
                &mut oplogs,
                alignment,
                &a,
                &b,
                |_| 1,
                |page, oplogs| {
                    if page == 1 {
                        oplogs.recreate(recreated, oplog.clone());
                    }
                },
            )
            .await
            else {
                panic!("{alignment}, agent {recreated}: a page after the agent was created again");
            };
            assert!(
                error.to_string().contains("not found"),
                "{alignment}, agent {recreated}: {error}"
            );
        }
    }
}

/// The text output tells how to read the next page with the alignment of its cursor, as a
/// cursor goes on only with that alignment.
#[test]
async fn the_text_output_reads_the_next_page_with_the_alignment_of_the_cursor() {
    use crate::model::oplog_diff::DiffPageView;
    let oplog = items(&["x", "y", "z"]);
    for alignment in [DiffAlignment::Entry, DiffAlignment::Call] {
        let mut oplogs = FakeOplogs::new(vec![(1, oplog.clone()), (2, oplog.clone())]);
        let (a, b) = (agent_operand(1), agent_operand(2));
        let page = diff_page(&mut oplogs, &a, &b, alignment, None, 1)
            .await
            .unwrap();
        let cursor = page
            .cursor
            .clone()
            .expect("the agents have items after the page");

        let text = DiffPageView::from(page).text();

        let next = text
            .iter()
            .find(|line| line.starts_with("Next page:"))
            .unwrap_or_else(|| panic!("no next page in {text:?}"));
        assert!(
            next.starts_with(&format!("Next page: --align {alignment} --cursor "))
                && next.contains(&cursor.to_string()),
            "{next}"
        );
    }
}

/// The common part and every pair of a diff.
fn result(pages: &[ReadPage]) -> (u64, Vec<DiffPair>) {
    let common = pages.last().unwrap().page.common;
    let pairs = pages
        .iter()
        .flat_map(|page| page.page.pairs.clone())
        .collect();
    (common, pairs)
}

/// A page of a diff reads a bounded part of each oplog, also behind a call that does not end
/// for a long time, and the call has its result once the diff reads its end.
#[test]
async fn a_page_reads_a_bounded_part_of_each_oplog() {
    let send = "http::client::send";
    let mut oplog = vec![start(1, send, "r", None).1];
    oplog.extend(items(&["x"; 60]));
    oplog.push(end(62, 1, "done").1);
    let mut oplogs = FakeOplogs::new(vec![(1, oplog.clone()), (2, oplog)]);
    let count = 4;

    let pages = follow(
        &mut oplogs,
        &agent_operand(1),
        &agent_operand(2),
        |_| count,
        |_, _| {},
    )
    .await
    .unwrap();

    assert_eq!(result(&pages), (61, vec![]));
    for page in &pages {
        assert!(
            page.read <= 2 * 2 * count as usize,
            "a page reads at most two oplog pages of each operand, but read {}",
            page.read
        );
    }
}

/// A call without an invocation ID belongs to the invocation of its owner: the custom durable
/// operation that observes it, or the scope that its host task runs in. An owner that is not
/// on the oplog page of the call is read by its index, up the chain to the start of the
/// invocation. These reads come on top of the bounded oplog pages of a diff page, and pages
/// of any size give the diff of the whole oplogs.
#[test]
async fn the_calls_of_an_invocation_include_the_calls_of_their_owners_across_pages() {
    let send = "http::client::send";
    let entity = "golem::entity::invoke";
    let owned = |index: u64, function: &str, observer: Option<u64>, scope: Option<u64>| {
        let (_, mut entry) = start(index, function, "req", None);
        if let PublicOplogEntry::Start(params) = &mut entry {
            params.observational_owner = observer.map(at);
            params.parent_start_index = scope.map(at);
        }
        entry
    };
    let run = |response: &str| {
        vec![
            item(0xc, "in"),
            start(2, "golem-it::custom", "c", Some(1)).1,
            end(3, 2, "c").1,
            owned(4, "golem-it::nested", Some(2), None),
            end(5, 4, "n").1,
            owned(6, send, Some(4), None),
            end(7, 6, response).1,
            owned(8, entity, None, Some(2)),
            end(9, 8, "e").1,
            item(0xb, "other"),
        ]
    };
    let operands = (invocation_operand(1, 0xc), invocation_operand(2, 0xc));
    let diff = async |count: u64| {
        let mut oplogs = FakeOplogs::new(vec![(1, run("ok")), (2, run("no"))]);
        follow(&mut oplogs, &operands.0, &operands.1, |_| count, |_, _| {})
            .await
            .unwrap()
    };

    let whole = diff(100).await;
    let paged = diff(2).await;

    assert_eq!(
        result(&whole),
        (
            3,
            vec![
                DiffPair {
                    position: 4,
                    a: Some(ended_send(6, 7, "req", "ok")),
                    b: Some(ended_send(6, 7, "req", "no")),
                },
                DiffPair {
                    position: 5,
                    a: Some(call(8, Some(9), "End", entity, "req", Some("e"))),
                    b: Some(call(8, Some(9), "End", entity, "req", Some("e"))),
                },
            ]
        )
    );
    assert_eq!(result(&paged), result(&whole));
    assert!(
        whole.iter().all(|page| page.entries.is_empty()),
        "every owner is on the page"
    );
    let owners = [at(1), at(2), at(4)];
    let entries = paged
        .iter()
        .flat_map(|page| page.entries.clone())
        .collect::<Vec<_>>();
    assert!(!entries.is_empty(), "an owner is on an earlier page");
    assert!(
        entries.iter().all(|index| owners.contains(index)),
        "only owners are read by their index: {entries:?}"
    );
    for page in &paged {
        assert!(
            page.read <= 2 * (2 + 2) * 2,
            "a page reads at most two oplog pages and two search pages of each operand, but \
             read {}",
            page.read
        );
    }
}

/// Two calls that stay open to the end of oplogs of different lengths are the same item, and
/// the diff goes on to the items after them, at any page size. When the look-ahead of one
/// operand reaches the end of its oplog while the other operand holds the alignment, the next
/// page reads that end again, so the look-aheads do not take turns forever.
#[test]
async fn a_diff_goes_on_when_one_operand_reaches_the_end_of_its_oplog_before_the_other() {
    let send = "http::client::send";
    let run = |after: usize| {
        let mut oplog = items(&["x"]);
        oplog.push(start(2, send, "r", None).1);
        oplog.extend(items(&vec!["x"; after]));
        oplog
    };

    for count in [1, 2, 3, 10] {
        let mut oplogs = FakeOplogs::new(vec![(1, run(4)), (2, run(5))]);

        let pages = follow(
            &mut oplogs,
            &agent_operand(1),
            &agent_operand(2),
            |_| count,
            |_, _| {},
        )
        .await
        .unwrap();

        assert_eq!(
            result(&pages),
            (
                6,
                vec![DiffPair {
                    position: 7,
                    a: None,
                    b: Some(project(at(7), &item(0xa, "x"))),
                }]
            ),
            "pages of {count}"
        );
    }
}

/// A page of no entries would align nothing and never end: the diff refuses it, with a cursor
/// and without one.
#[test]
async fn a_diff_page_of_no_entries_is_refused() {
    let send = "http::client::send";
    let oplog = vec![item(0xa, "x"), start(2, send, "r", None).1, item(0xa, "y")];
    let late = DiffCursor::from_str(&pinned(&format!(
        "call.{}.0.r.c{}.n.r.c{}.n.n.n",
        u64::MAX,
        cursor_at(2),
        cursor_at(2)
    )))
    .unwrap();
    for cursor in [None, Some(&late)] {
        let mut oplogs = FakeOplogs::new(vec![(1, oplog.clone()), (2, oplog.clone())]);

        let error = diff_page(
            &mut oplogs,
            &agent_operand(1),
            &agent_operand(2),
            DiffAlignment::Call,
            cursor,
            0,
        )
        .await
        .expect_err("a page of no entries");

        assert!(error.to_string().contains("page size"), "{error}");
    }
}

/// A cursor whose position the next page could carry past the largest position is invalid, also
/// when the position is just below the largest one, and the diff fails with an invalid-cursor
/// error instead of an overflow.
#[test]
async fn a_cursor_whose_position_would_overflow_is_invalid() {
    let oplog = items(&["x"]);
    for (position, count) in [(u64::MAX, 1), (u64::MAX - 1, 2)] {
        let mut oplogs = FakeOplogs::new(vec![(1, oplog.clone()), (2, oplog.clone())]);
        let cursor =
            DiffCursor::from_str(&pinned(&format!("call.{position}.0.r.n.n.r.n.n.n.n"))).unwrap();

        let error = diff_page(
            &mut oplogs,
            &agent_operand(1),
            &agent_operand(2),
            DiffAlignment::Call,
            Some(&cursor),
            count,
        )
        .await
        .expect_err("the position would overflow");

        assert!(error.to_string().contains("Invalid diff cursor"), "{error}");
    }
}

/// A cursor is long and names where the frames of a request body lie, so an error about an invalid cursor does not
/// repeat it: neither the parser nor a page whose position would overflow.
#[test]
async fn an_error_about_a_cursor_does_not_repeat_it() {
    let state = "6a09e667bb67ae853c6ef372a54ff53a510e527f9b05688c1f83d9ab5be0cd19";
    // The state of the digest of the body stands for any part of the cursor.
    let secret = state;
    let cursor = |position: u64, common: u64| {
        pinned(&format!(
            "call.{position}.{common}.r.c3-0-~6-{state}-0@2-n-n-n.n.r.n.n.n.n"
        ))
    };
    let parsed = DiffCursor::from_str(&cursor(1, 2)).expect_err("common after position");
    assert!(!parsed.contains(secret), "{parsed}");

    let oplog = items(&["x"]);
    let mut oplogs = FakeOplogs::new(vec![(1, oplog.clone()), (2, oplog)]);
    let overflowing = DiffCursor::from_str(&cursor(u64::MAX, 0)).unwrap();
    let error = diff_page(
        &mut oplogs,
        &agent_operand(1),
        &agent_operand(2),
        DiffAlignment::Call,
        Some(&overflowing),
        1,
    )
    .await
    .expect_err("the position would overflow");
    assert!(error.to_string().contains("Invalid diff cursor"), "{error}");
    assert!(!error.to_string().contains(secret), "{error}");
}

/// Two runs that did the same, whose calls end in another order on each side, have no pairs at
/// any page size. When one operand finds the end of its open call while the other still looks
/// for it, the diff aligns nothing on that page, and the next page reads that end again instead
/// of looking for it from the start, so the look-aheads of the operands do not take turns
/// forever.
#[test]
async fn a_diff_goes_on_when_one_operand_finds_the_end_of_its_call_before_the_other() {
    let send = "http::client::send";
    let run = |x_ends_first: bool| {
        let mut oplog = items(&["log"; 48]);
        oplog.push(start(49, send, "x", None).1);
        if x_ends_first {
            oplog.extend([end(50, 49, "x").1, start(51, send, "y", None).1]);
        } else {
            oplog.extend([start(50, send, "y", None).1, end(51, 49, "x").1]);
        }
        oplog.extend(items(&["log"; 98]));
        let y = if x_ends_first { 51 } else { 50 };
        if x_ends_first {
            oplog.extend([delivered(150, 49).1, end(151, y, "y").1]);
        } else {
            oplog.extend([end(150, y, "y").1, delivered(151, 49).1]);
        }
        oplog.extend(items(&["log"; 60]));
        oplog
    };

    for count in [50, 51] {
        let mut oplogs = FakeOplogs::new(vec![(1, run(false)), (2, run(true))]);

        let pages = follow(
            &mut oplogs,
            &agent_operand(1),
            &agent_operand(2),
            |_| count,
            |_, _| {},
        )
        .await
        .unwrap();

        assert_eq!(result(&pages), (208, vec![]), "pages of {count}");
    }
}

/// While the look-ahead for a call that stays open goes on, a call after it whose end the
/// look-ahead passed over still has its end.
#[test]
async fn a_call_after_a_long_open_call_has_its_end() {
    let send = "http::client::send";
    let mut a = vec![
        start(1, send, "r", None).1,
        start(2, send, "s", None).1,
        end(3, 2, "s done").1,
    ];
    a.extend(items(&["x"; 4]));
    a.push(end(8, 1, "r done").1);
    let mut oplogs = FakeOplogs::new(vec![(1, a), (2, items(&["z"]))]);

    let pages = follow(
        &mut oplogs,
        &agent_operand(1),
        &agent_operand(2),
        |_| 2,
        |_, _| {},
    )
    .await
    .unwrap();

    let (common, pairs) = result(&pages);
    assert_eq!(common, 0);
    assert_eq!(
        pairs[..2]
            .iter()
            .map(|pair| pair.a.clone())
            .collect::<Vec<_>>(),
        vec![
            Some(ended_send(1, 8, "r", "r done")),
            Some(ended_send(2, 3, "s", "s done")),
        ]
    );
}

/// An operand whose look-ahead reached the end of its oplog stays ended, also when its agent
/// adds entries before the next page, and also when the other operand holds the alignment
/// before the operand's items.
#[test]
async fn an_operand_whose_look_ahead_reached_the_end_stays_ended() {
    let send = "http::client::send";
    let a = vec![start(1, send, "r", None).1, item(0xa, "old")];
    let others = [
        items(&["b1", "b2", "b3"]),
        vec![
            start(1, send, "r", None).1,
            item(0xa, "b2"),
            item(0xa, "b3"),
            end(4, 1, "x").1,
        ],
    ];
    for b in others {
        let mut oplogs = FakeOplogs::new(vec![(1, a.clone()), (2, b)]);

        let pages = follow(
            &mut oplogs,
            &agent_operand(1),
            &agent_operand(2),
            |_| 1,
            |page, oplogs| {
                if page == 1 {
                    let a = oplogs.oplogs.get_mut(&AgentId(Uuid::from_u128(1))).unwrap();
                    a.extend([end(3, 1, "done").1, item(0xa, "appended")]);
                }
            },
        )
        .await
        .unwrap();

        let (_, pairs) = result(&pages);
        assert_eq!(
            pairs.iter().map(|pair| pair.a.clone()).collect::<Vec<_>>(),
            vec![
                Some(open_send(1, "r")),
                Some(project(at(2), &item(0xa, "old"))),
                None,
            ]
        );
    }
}

/// A text that names an invocation, such as the request of a host call, is not an entry of
/// the invocation: the diff of an invocation that only such texts name fails.
#[test]
async fn a_text_that_names_an_invocation_is_not_its_entry() {
    let named = Uuid::from_u128(0xc).to_string();
    let oplog = vec![
        item(0xa, "x"),
        start(2, "f", &named, None).1,
        item(0xa, "y"),
    ];
    let mut oplogs = FakeOplogs::new(vec![(1, oplog.clone()), (2, oplog)]);

    let diff = follow(
        &mut oplogs,
        &invocation_operand(1, 0xc),
        &invocation_operand(2, 0xc),
        |_| 2,
        |_, _| {},
    )
    .await;

    let error = diff
        .err()
        .expect("the oplog has no entry of the invocation");
    assert!(
        error.to_string().contains("has no entry of invocation"),
        "{error}"
    );
}

/// A diff resumes each operand from the cursor of an oplog page, not from an index: a read
/// from an index makes the worker scan the oplog before it. This holds for the first entry of
/// an invocation, for a call that stays open over many pages, and for an operand that ended.
#[test]
async fn a_diff_resumes_from_cursors_and_not_from_indexes() {
    let send = "http::client::send";
    let run = |result: &str, extra: bool| {
        let mut oplog = vec![
            item(0xb, "o"),
            item(0xc, "in"),
            start(3, send, "r", Some(2)).1,
        ];
        oplog.extend((0..6).map(|_| item(0xb, "x")));
        oplog.push(end(10, 3, result).1);
        oplog.extend(extra.then(|| item(0xc, "extra")));
        oplog
    };
    let mut oplogs = FakeOplogs::new(vec![(1, run("a", false)), (2, run("b", true))]);

    let pages = follow(
        &mut oplogs,
        &invocation_operand(1, 0xc),
        &invocation_operand(2, 0xc),
        |_| 2,
        |_, _| {},
    )
    .await
    .unwrap();

    let (common, pairs) = result(&pages);
    assert_eq!(common, 1);
    assert_eq!(
        pairs.iter().map(|pair| pair.position).collect::<Vec<_>>(),
        vec![2, 3]
    );
    assert_eq!(oplogs.from_reads, 0, "reads from an index");
}

/// The scan budget of the worker for the reads of one page in these tests.
const SCAN_BUDGET: u64 = 8;

/// An oplog of invocation 0xc that starts at index 21, after 20 entries of invocation 0xb, and
/// whose last call, at 33, is under the call at 27: 6 entries of 0xb after each.
fn late_owner(result: &str) -> Vec<PublicOplogEntry> {
    let mut oplog = (0..20).map(|_| item(0xb, "o")).collect::<Vec<_>>();
    oplog.push(item(0xc, "in"));
    oplog.extend((0..5).map(|_| item(0xb, "x")));
    oplog.push(start(27, "outer", "r", Some(21)).1);
    oplog.extend((0..5).map(|_| item(0xb, "y")));
    let mut inner = start(33, "inner", "q", None).1;
    if let PublicOplogEntry::Start(params) = &mut inner {
        params.parent_start_index = Some(at(27));
    }
    oplog.push(inner);
    oplog.push(end(34, 33, result).1);
    oplog.push(end(35, 27, "done").1);
    oplog
}

/// The owner of a call far after the start of its invocation is read within the scan budget of
/// the worker, also when its chain of anchors needs more than one budget: the pages that stop
/// at the budget are incomplete, and the next page goes on from the point of the scan and the
/// anchors that the earlier pages found. Without these anchors, the scan for the outer call
/// would start again on each page and the diff would not end. An operand whose page reaches the
/// end of its oplog but stops at an owner does not end there. Each page scans at most one budget
/// of each operand, and the diff is the one of an unlimited budget.
#[test]
async fn a_late_owner_is_read_within_the_scan_budget() {
    let (a, b) = (invocation_operand(1, 0xc), invocation_operand(2, 0xc));
    // Each operand scans the 20 entries before 21 for the owner of the outer call, then from
    // that point the 6 entries before 27 for the owner of the inner call, and then the 20
    // entries before 21 again for the owner of 27, because a scan cannot go back from a point
    // after the entry. With pages of 3 entries, the page that stops at the inner call reaches
    // the end of the oplog.
    for count in [2, 3] {
        let unlimited = {
            let mut oplogs = FakeOplogs::new(vec![(1, late_owner("p")), (2, late_owner("q"))]);
            result(
                &follow(&mut oplogs, &a, &b, |_| count, |_, _| {})
                    .await
                    .unwrap(),
            )
        };
        let mut oplogs = FakeOplogs::new(vec![(1, late_owner("p")), (2, late_owner("q"))]);
        oplogs.scan_budget = SCAN_BUDGET;

        let pages = follow(&mut oplogs, &a, &b, |_| count, |_, _| {})
            .await
            .unwrap();

        assert_eq!(result(&pages), unlimited, "page size {count}");
        assert_eq!(unlimited.0, 2, "the diff parts at the inner call");
        for page in &pages {
            assert!(
                page.scanned <= 2 * SCAN_BUDGET,
                "a page scanned {}",
                page.scanned
            );
        }
        assert!(pages.iter().any(|page| page.page.incomplete));
        assert_eq!(oplogs.scanned, 2 * (20 + 6 + 20), "page size {count}");
        assert_eq!(oplogs.from_reads, 0, "reads from an index");
    }
}

/// A page whose read of an owner spends the scan budget reads the owner of that owner on the
/// next page, and does not ask the worker for it with a spent allowance: the owner of the inner
/// call at 20 is the outer call at 8, whose read spends the 7 entries of the budget, and the
/// owner of 8 is the start of the invocation at 1.
#[test]
async fn a_page_does_not_read_an_owner_with_a_spent_scan_budget() {
    let oplog = || {
        let mut oplog = vec![item(0xc, "in")];
        oplog.extend((2..8).map(|_| item(0xb, "x")));
        oplog.push(start(8, "outer", "r", Some(1)).1);
        oplog.extend((9..20).map(|_| item(0xb, "y")));
        oplog.push(nested_start(20, 8).1);
        oplog.push(end(21, 20, "ok").1);
        oplog.push(end(22, 8, "done").1);
        oplog
    };
    let (a, b) = (invocation_operand(1, 0xc), invocation_operand(2, 0xc));
    let whole = {
        let mut oplogs = FakeOplogs::new(vec![(1, oplog()), (2, oplog())]);
        result(
            &follow(&mut oplogs, &a, &b, |_| ONE_PAGE, |_, _| {})
                .await
                .unwrap(),
        )
    };
    let mut oplogs = FakeOplogs::new(vec![(1, oplog()), (2, oplog())]);
    oplogs.scan_budget = 7;

    let pages = follow(&mut oplogs, &a, &b, |_| 1, |_, _| {}).await.unwrap();

    assert_eq!(result(&pages), whole);
    assert!(pages.iter().any(|page| page.page.incomplete));
    assert_eq!(oplogs.spent_reads, 0, "reads with a spent allowance");
}

/// The start of an invocation whose only entry is the last entry of the oplog is read within
/// the scan budget of the worker: the search for it has no cursor after it, so the diff reads
/// the component revision there by index, over as many pages as the scan needs.
#[test]
async fn an_invocation_at_the_end_of_the_oplog_starts_within_the_scan_budget() {
    let oplog = |input: &str| {
        let mut oplog = (0..20).map(|_| item(0xb, "o")).collect::<Vec<_>>();
        oplog.push(item(0xc, input));
        oplog
    };
    let (a, b) = (invocation_operand(1, 0xc), invocation_operand(2, 0xc));
    let mut oplogs = FakeOplogs::new(vec![(1, oplog("in")), (2, oplog("other"))]);
    oplogs.scan_budget = SCAN_BUDGET;

    let pages = follow(&mut oplogs, &a, &b, |_| 4, |_, _| {}).await.unwrap();

    let (common, pairs) = result(&pages);
    assert_eq!(common, 0);
    assert_eq!(
        pairs.iter().map(|pair| pair.position).collect::<Vec<_>>(),
        vec![1]
    );
    for page in &pages {
        assert!(
            page.scanned <= 2 * SCAN_BUDGET,
            "a page scanned {}",
            page.scanned
        );
    }
    assert_eq!(oplogs.scanned, 2 * 20);
    assert_eq!(oplogs.from_reads, 0, "reads from an index");
    // The output of an incomplete page says that it is incomplete.
    let incomplete = pages
        .iter()
        .find(|page| page.page.incomplete)
        .expect("a page stops at the scan budget");
    let view = crate::model::oplog_diff::DiffPageView::from(incomplete.page.clone());
    assert_eq!(serde_json::to_value(&view).unwrap()["incomplete"], true);
    let text = view.text();
    assert!(
        text.iter()
            .any(|line| line.starts_with("The scan budget ended")),
        "{text:?}"
    );
}

/// Every page reads both operands, also an operand whose items the diff aligned already: a
/// caller who may no longer read it gets no page.
#[test]
async fn every_page_reads_both_operands() {
    let mut oplogs = FakeOplogs::new(vec![(1, items(&["1"])), (2, items(&["1", "2", "3"]))]);

    let diff = follow(
        &mut oplogs,
        &agent_operand(1),
        &agent_operand(2),
        |_| 1,
        |page, oplogs| {
            if page == 1 {
                oplogs.denied.push(AgentId(Uuid::from_u128(1)));
            }
        },
    )
    .await;

    assert_eq!(
        diff.err().map(|error| error.to_string()).as_deref(),
        Some("denied")
    );
}

fn update(index: u64, revision: u64) -> PublicOplogEntry {
    PublicOplogEntry::SuccessfulUpdate(SuccessfulUpdateParams {
        timestamp: Timestamp::from(index * 1000),
        target_revision: ComponentRevision::new(revision).unwrap(),
        new_component_size: 0,
        new_active_plugins: Default::default(),
        snapshot_assisted_details: None,
        bootstrap: None,
    })
}

fn revert(index: u64, revision: u64) -> PublicOplogEntry {
    PublicOplogEntry::Revert(RevertParams {
        timestamp: Timestamp::from(index * 1000),
        dropped_region: golem_common::model::regions::OplogRegion {
            start: at(1),
            end: at(1),
        },
        restored_revision: ComponentRevision::new(revision).unwrap(),
        requester: caller(1),
    })
}

/// A page that resumes at an item reads it with the component revision at the item: the
/// revision of the entries before it, not of an update or a revert after the last entry
/// that counts, which the agent added after the operand ended.
#[test]
async fn an_item_resumes_with_its_own_component_revision() {
    let send = "http::client::send";
    let mut held = vec![item(0xa, "1"), start(2, send, "r", None).1];
    held.extend(items(&["x"; 12]));
    held.push(end(15, 2, "done").1);
    for (name, changes) in [("update", update(3, 2)), ("revert", revert(3, 3))] {
        let mut oplogs = FakeOplogs::new(vec![(1, items(&["1", "2"])), (2, held.clone())]);

        let diff = follow(
            &mut oplogs,
            &agent_operand(1),
            &agent_operand(2),
            |_| 3,
            |page, oplogs| {
                if page == 1 {
                    let a = oplogs.oplogs.get_mut(&AgentId(Uuid::from_u128(1))).unwrap();
                    a.extend([changes.clone(), item(0xa, "4"), item(0xa, "5")]);
                }
            },
        )
        .await;

        let (common, pairs) = result(&diff.unwrap_or_else(|error| panic!("{name}: {error}")));
        assert_eq!(common, 1, "{name}");
        let a = pairs
            .iter()
            .map(|pair| pair.a.as_ref().map(|a| a.oplog_index))
            .collect::<Vec<_>>();
        let mut expected = vec![None; 13];
        expected[0] = Some(at(2));
        assert_eq!(a, expected, "{name}: the operand ended at its second item");
    }
}

/// The resume points of a page from a cursor follow the revisions that its entries set.
#[test]
fn resume_points_follow_the_revisions_of_the_page() {
    let page = [
        (at(5), item(0xa, "x")),
        (at(6), update(6, 2)),
        (at(7), item(0xa, "y")),
    ]
    .map(|(index, entry)| (index, PublicOplogEntryAttribution::agent(), entry));
    let resume = |revision| {
        resume_starts(
            &PageStart::Cursor(cursor_at(5)),
            &page,
            Some(&OplogCursor {
                next_oplog_index: 8,
                current_component_revision: revision,
                query_hash: String::new(),
            }),
        )
    };
    let starts = resume(2);
    let revision = |index: u64| match &starts[&at(index)] {
        PageStart::Cursor(cursor) => cursor.current_component_revision,
        other => panic!("{other:?}"),
    };
    assert_eq!((revision(5), revision(6), revision(7)), (0, 0, 2));

    let from = resume_starts(&PageStart::From(at(5)), &page, None);
    assert_eq!(
        from[&at(7)],
        PageStart::Cursor(OplogCursor {
            next_oplog_index: 7,
            current_component_revision: 2,
            query_hash: String::new(),
        })
    );
    assert_eq!(from[&at(5)], PageStart::From(at(5)));
}

/// A cursor goes on where the previous page ended, also when the next page has another size.
#[test]
async fn a_cursor_goes_on_with_another_page_size() {
    let send = "http::client::send";
    let a = items(&["1", "2", "3", "4", "5", "6"]);
    let mut b = vec![start(1, send, "r", None).1, end(2, 1, "done").1];
    b.extend(items(&["2", "3", "4", "5", "6"]));
    let whole = {
        let mut oplogs = FakeOplogs::new(vec![(1, a.clone()), (2, b.clone())]);
        result(
            &follow(
                &mut oplogs,
                &agent_operand(1),
                &agent_operand(2),
                |_| 100,
                |_, _| {},
            )
            .await
            .unwrap(),
        )
    };
    assert_eq!(whole.0, 0);
    assert_eq!(whole.1.len(), 6);

    for first in 1..=5 {
        for then in 1..=5 {
            let mut oplogs = FakeOplogs::new(vec![(1, a.clone()), (2, b.clone())]);
            let pages = follow(
                &mut oplogs,
                &agent_operand(1),
                &agent_operand(2),
                |page| if page == 0 { first } else { then },
                |_, _| {},
            )
            .await
            .unwrap();
            assert_eq!(result(&pages), whole, "pages of {first}, then of {then}");
        }
    }
}

/// An operand whose oplog ended has no items after its last one, also when its agent adds
/// entries before the next page.
#[test]
async fn an_operand_that_ended_stays_ended() {
    let mut oplogs = FakeOplogs::new(vec![(1, items(&["1"])), (2, items(&["1", "2", "3"]))]);

    let pages = follow(
        &mut oplogs,
        &agent_operand(1),
        &agent_operand(2),
        |_| 2,
        |page, oplogs| {
            if page == 1 {
                oplogs
                    .oplogs
                    .get_mut(&AgentId(Uuid::from_u128(1)))
                    .unwrap()
                    .push(item(0xa, "2"));
            }
        },
    )
    .await
    .unwrap();

    let (common, pairs) = result(&pages);
    assert_eq!(common, 1);
    assert_eq!(
        pairs
            .iter()
            .map(|pair| (pair.position, pair.a.is_some()))
            .collect::<Vec<_>>(),
        vec![(2, false), (3, false)]
    );
}

/// A diff of an invocation that the oplog does not have fails, also when the search for its
/// first entry ends at its scan budget; an invocation behind the scan budget is found.
#[test]
async fn a_missing_invocation_fails_also_behind_the_scan_budget() {
    let long = items(&["x"; 10]);
    let mut found = long.clone();
    found.push(item(0xc, "mine"));
    for (name, oplog) in [("short", items(&["x"; 3])), ("long", long)] {
        let mut oplogs = FakeOplogs::new(vec![(1, oplog), (2, found.clone())]);
        oplogs.scan = 4;
        let diff = follow(
            &mut oplogs,
            &invocation_operand(1, 0xc),
            &invocation_operand(2, 0xc),
            |_| 3,
            |_, _| {},
        )
        .await;
        let error = diff
            .err()
            .unwrap_or_else(|| panic!("the {name} oplog has no entry of the invocation"));
        assert!(
            error.to_string().contains("has no entry of invocation"),
            "{name}: {error}"
        );
    }

    let mut oplogs = FakeOplogs::new(vec![(1, found.clone()), (2, found)]);
    oplogs.scan = 4;
    let pages = follow(
        &mut oplogs,
        &invocation_operand(1, 0xc),
        &invocation_operand(2, 0xc),
        |_| 3,
        |_, _| {},
    )
    .await
    .unwrap();
    assert_eq!(result(&pages), (1, vec![]));
}

// ── Reads through the worker service ─────────────────────────────────

/// A worker service over the oplogs of agents 1 and 2, each a `Create` entry followed by
/// `entries` from index 2. Its pages omit the entries at `omitted`. Right after the first page
/// without a query that holds the entry at `recreate_at`, it deletes agent 1 and creates it
/// again with the same entries. Like the worker service, it fails a read that expects the
/// fingerprint of another incarnation with `AGENT_NOT_FOUND`, and a page whose cursor is of
/// another query or another incarnation with `STALE_CURSOR`.
struct RecreatingService {
    entries: Vec<PublicOplogEntry>,
    omitted: Vec<u64>,
    recreate_at: Option<u64>,
    recreated: std::sync::atomic::AtomicBool,
}

impl RecreatingService {
    fn new(entries: Vec<(OplogIndex, PublicOplogEntry)>, omitted: Vec<u64>) -> Self {
        Self {
            entries: entries.into_iter().map(|(_, entry)| entry).collect(),
            omitted,
            recreate_at: None,
            recreated: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn fingerprint(&self, agent: &Uuid) -> Uuid {
        let recreated = *agent == Uuid::from_u128(1)
            && self.recreated.load(std::sync::atomic::Ordering::SeqCst);
        Uuid::from_u128(0xf0 + agent.as_u128() + ((recreated as u128) << 64))
    }

    fn entry(&self, agent: &Uuid, index: u64) -> Option<PublicOplogEntryWithIndex> {
        let entry = match index {
            1 => PublicOplogEntry::Create(CreateParams {
                timestamp: Timestamp::from(0),
                agent_id: AgentId(*agent),
                agent_type_name: None,
                owner_kind: Default::default(),
                agent_mode: golem_common::model::agent::AgentMode::Durable,
                component_revision: ComponentRevision::new(0).unwrap(),
                env: Default::default(),
                created_by: AccountId(Uuid::from_u128(0xa0)),
                environment_id: EnvironmentId(Uuid::from_u128(1)),
                parent: None,
                component_size: 0,
                initial_total_linear_memory_size: 0,
                initial_active_plugins: Default::default(),
                local_agent_config: vec![],
                instance_id: self.fingerprint(agent),
                never_live: false,
                standalone_tool: None,
            }),
            index => self.entries.get(index as usize - 2)?.clone(),
        };
        Some(PublicOplogEntryWithIndex {
            oplog_index: at(index),
            attribution: golem_common::model::oplog::PublicOplogEntryAttribution::Agent(Empty {}),
            entry,
        })
    }

    fn check(
        &self,
        agent: &Uuid,
        expected: Option<&Uuid>,
    ) -> Result<(), golem_client::Error<golem_client::api::WorkerError>> {
        match expected {
            Some(expected) if *expected != self.fingerprint(agent) => Err(
                golem_client::Error::Item(golem_client::api::WorkerError::Error404(
                    golem_common::base_model::error::ErrorBody {
                        code: "AGENT_NOT_FOUND".to_string(),
                        error: "agent not found".to_string(),
                        cause: None,
                    },
                )),
            ),
            _ => Ok(()),
        }
    }

    /// The query hash of the cursors of the pages of `query` of agent `agent`.
    fn query_hash(&self, agent: &Uuid, query: Option<&str>) -> String {
        OplogCursor::query_hash(
            golem_common::model::AgentFingerprint(self.fingerprint(agent)),
            query,
        )
    }
}

#[async_trait::async_trait]
impl WorkerClient for RecreatingService {
    async fn get_oplog(
        &self,
        _: &Uuid,
        agent_id: &Uuid,
        from: Option<u64>,
        count: u64,
        cursor: Option<&OplogCursor>,
        query: Option<&str>,
        _: Option<&golem_client::model::OplogInclude>,
        expected_fingerprint: Option<&Uuid>,
        _: Option<u64>,
        _: Option<u64>,
        _: Option<u64>,
    ) -> Result<
        golem_client::model::GetOplogResponse,
        golem_client::Error<golem_client::api::WorkerError>,
    > {
        self.check(agent_id, expected_fingerprint)?;
        if let Some(cursor) = cursor
            && cursor.query_hash != self.query_hash(agent_id, query)
        {
            return Err(golem_client::Error::Item(
                golem_client::api::WorkerError::Error400(
                    golem_common::base_model::error::ErrorsBody {
                        code: "STALE_CURSOR".to_string(),
                        errors: vec![format!("the oplog cursor {cursor} is of another query")],
                        cause: None,
                    },
                ),
            ));
        }
        let query_hash = self.query_hash(agent_id, query);
        let last_index = self.entries.len() as u64 + 1;
        let start = cursor
            .map(|cursor| cursor.next_oplog_index)
            .or(from)
            .unwrap_or(1);
        let query =
            query.map(|query| golem_common::model::lucene::CompiledQuery::parse(query).unwrap());
        let (mut entries, mut index) = (Vec::new(), start);
        while index <= last_index && entries.len() < count as usize {
            let entry = self.entry(agent_id, index).unwrap();
            if query
                .as_ref()
                .is_none_or(|query| entry.entry.matches(query))
            {
                entries.push(match self.omitted.contains(&index) {
                    true => PublicOplogPageEntry::Omitted(
                        golem_common::model::oplog::OmittedOplogEntry {
                            oplog_index: entry.oplog_index,
                            attribution: entry.attribution.clone(),
                            timestamp: entry.entry.timestamp(),
                            entry_type: entry.entry.entry_type().to_string(),
                            size: 1 << 20,
                            component_revision: ComponentRevision::new(0).unwrap(),
                        },
                    ),
                    false => PublicOplogPageEntry::Included(entry),
                });
            }
            index += 1;
        }
        if query.is_none()
            && *agent_id == Uuid::from_u128(1)
            && self
                .recreate_at
                .is_some_and(|recreate_at| (start..index).contains(&recreate_at))
        {
            self.recreated
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(golem_client::model::GetOplogResponse {
            entries,
            next: (index <= last_index).then_some(OplogCursor {
                next_oplog_index: index,
                current_component_revision: 0,
                query_hash,
            }),
            first_index_in_chunk: start,
            last_index,
            scan: None,
        })
    }

    async fn get_oplog_entry(
        &self,
        _: &Uuid,
        agent_id: &Uuid,
        oplog_index: u64,
        _: Option<u64>,
        _: Option<&golem_client::model::OplogInclude>,
        expected_fingerprint: Option<&Uuid>,
        _: Option<&str>,
        _: Option<u64>,
        _: Option<u64>,
    ) -> Result<
        golem_common::model::oplog::PublicOplogEntryRead,
        golem_client::Error<golem_client::api::WorkerError>,
    > {
        self.check(agent_id, expected_fingerprint)?;
        Ok(golem_common::model::oplog::PublicOplogEntryRead {
            revision_scan: golem_common::model::oplog::OplogRevisionScan {
                next_oplog_index: at(oplog_index),
                component_revision: ComponentRevision::INITIAL,
            },
            entry: self.entry(agent_id, oplog_index),
            scan: golem_common::model::oplog::OplogScan {
                limit: golem_common::model::oplog::OplogScanAllowance {
                    entries: 1,
                    millis: 1,
                },
                charged_entries: 0,
                charged_millis: 0,
                exhausted: false,
            },
        })
    }

    async fn get_agent_log(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: u64,
        _: Option<&OplogCursor>,
        _: Option<&Uuid>,
    ) -> Result<
        golem_client::model::AgentLogPage,
        golem_client::Error<golem_client::api::WorkerError>,
    > {
        unimplemented!()
    }

    async fn get_worker_metadata(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
    ) -> Result<
        golem_client::model::AgentMetadataDto,
        golem_client::Error<golem_client::api::WorkerError>,
    > {
        unimplemented!()
    }

    async fn delete_worker(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
    ) -> Result<
        golem_client::model::DeleteWorkerResponse,
        golem_client::Error<golem_client::api::WorkerError>,
    > {
        unimplemented!()
    }

    async fn complete_promise(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: &golem_client::model::CompleteParameters,
    ) -> Result<bool, golem_client::Error<golem_client::api::WorkerError>> {
        unimplemented!()
    }

    async fn simulate_crash(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
    ) -> Result<
        golem_client::model::SimulateCrashResponse,
        golem_client::Error<golem_client::api::WorkerError>,
    > {
        unimplemented!()
    }

    async fn resume_worker(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
    ) -> Result<
        golem_client::model::ResumeResponse,
        golem_client::Error<golem_client::api::WorkerError>,
    > {
        unimplemented!()
    }

    async fn update_worker(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
        _: &golem_client::model::UpdateWorkerRequest,
    ) -> Result<
        golem_client::model::UpdateWorkerResponse,
        golem_client::Error<golem_client::api::WorkerError>,
    > {
        unimplemented!()
    }

    async fn get_files(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: &str,
        _: Option<&Uuid>,
        _: Option<bool>,
    ) -> Result<
        golem_client::model::GetFilesResponse,
        golem_client::Error<golem_client::api::WorkerError>,
    > {
        unimplemented!()
    }

    async fn get_agent_wallet(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
    ) -> Result<
        Vec<golem_client::model::StoredCard>,
        golem_client::Error<golem_client::api::WorkerError>,
    > {
        unimplemented!()
    }

    async fn get_file_content(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: &str,
        _: Option<&Uuid>,
        _: Option<bool>,
    ) -> Result<
        (bytes::Bytes, reqwest::header::HeaderMap),
        golem_client::Error<golem_client::api::WorkerError>,
    > {
        unimplemented!()
    }

    async fn activate_plugin(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: i32,
        _: Option<&Uuid>,
    ) -> Result<
        golem_client::model::ActivatePluginResponse,
        golem_client::Error<golem_client::api::WorkerError>,
    > {
        unimplemented!()
    }

    async fn deactivate_plugin(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: i32,
        _: Option<&Uuid>,
    ) -> Result<
        golem_client::model::DeactivatePluginResponse,
        golem_client::Error<golem_client::api::WorkerError>,
    > {
        unimplemented!()
    }

    async fn revert_worker(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
        _: &golem_client::model::RevertWorkerTarget,
    ) -> Result<
        golem_client::model::RevertWorkerResponse,
        golem_client::Error<golem_client::api::WorkerError>,
    > {
        unimplemented!()
    }

    async fn fork_worker(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
        _: &golem_client::model::ForkWorkerRequest,
    ) -> Result<
        golem_client::model::ForkWorkerResponse,
        golem_client::Error<golem_client::api::WorkerError>,
    > {
        unimplemented!()
    }
}

/// The error code of a failed diff page, as the worker service gave it.
fn error_code(error: anyhow::Error) -> Option<String> {
    error
        .downcast::<crate::error::service::ServiceError>()
        .expect("the diff fails with the service's error")
        .error_code()
        .map(str::to_string)
}

/// A page reads each entry that its oplog page omits for its size in the incarnation that the
/// page expects: when agent 1 is created again between the oplog page and that read, the page
/// fails. Without a new incarnation, the same page succeeds.
#[test]
async fn a_diff_page_refuses_an_omitted_entry_of_a_recreated_agent() {
    let entries = vec![started(2, 0xa, "x"), started(3, 0xa, "y")];
    for recreate_at in [None, Some(2)] {
        let service = RecreatingService {
            recreate_at,
            ..RecreatingService::new(entries.clone(), vec![2])
        };
        let page = read_diff_page(
            &service,
            &agent_operand(1),
            &agent_operand(2),
            DiffAlignment::Entry,
            None,
            3,
        )
        .await;
        match recreate_at {
            None => {
                page.unwrap();
            }
            Some(_) => assert_eq!(
                error_code(page.expect_err("a page of a recreated agent")).as_deref(),
                Some("AGENT_NOT_FOUND")
            ),
        }
    }
}

/// A page of an invocation reads the owner of a call that is not on its oplog page in the
/// incarnation that the cursor expects: when agent 1 is created again between the oplog page
/// and that read, the page fails. Without a new incarnation, the same page succeeds.
#[test]
async fn a_diff_page_refuses_an_owner_of_a_recreated_agent() {
    let entries = vec![
        started(2, 0xa, "x"),
        start(3, "f", "r", Some(2)),
        end(4, 3, "ok"),
    ];
    let (a, b) = (invocation_operand(1, 0xa), invocation_operand(2, 0xa));
    for recreate_at in [None, Some(3)] {
        let service = RecreatingService {
            recreate_at,
            ..RecreatingService::new(entries.clone(), vec![])
        };
        let first = read_diff_page(&service, &a, &b, DiffAlignment::Entry, None, 1)
            .await
            .unwrap();
        let cursor = first.cursor.expect("the invocations go on after one item");
        let second = read_diff_page(&service, &a, &b, DiffAlignment::Entry, Some(&cursor), 1).await;
        match recreate_at {
            None => {
                second.unwrap();
            }
            Some(_) => assert_eq!(
                error_code(second.expect_err("a page of a recreated agent")).as_deref(),
                Some("AGENT_NOT_FOUND")
            ),
        }
    }
}

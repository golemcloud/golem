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
use async_trait::async_trait;
use bytes::Bytes;
use golem_client::api::WorkerError;
use golem_client::model::{
    ActivatePluginResponse, AgentLogPage, AgentMetadataDto, CompleteParameters,
    DeactivatePluginResponse, DeleteWorkerResponse, ForkWorkerRequest, ForkWorkerResponse,
    GetFilesResponse, GetOplogResponse, OplogInclude, ResumeResponse, RevertWorkerResponse,
    RevertWorkerTarget, SimulateCrashResponse, StoredCard, UpdateWorkerRequest,
    UpdateWorkerResponse,
};
use golem_common::base_model::AgentFingerprint;
use golem_common::base_model::error::ErrorBody;
use golem_common::model::account::AccountId;
use golem_common::model::caller::{
    AccountAuthentication, Pair, PublicAccountPrincipal, PublicPrincipal,
};
use golem_common::model::card::{PublicInvocationWalletPin, WalletVersionToken};
use golem_common::model::component::ComponentRevision;
use golem_common::model::invocation_context::TraceId;
use golem_common::model::lucene::CompiledQuery;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::public_oplog_entry::*;
use golem_common::model::oplog::{
    AgentMethodInvocationParameters, DurableInvocationId, LogLevel, OplogErrorKind,
    PublicAgentEntity, PublicAgentEntityKind, PublicDurableFunctionType, PublicEntityCallMode,
    PublicEntityInvocation, PublicEntityInvocationContext,
};
use golem_common::model::oplog::{
    OmittedOplogEntry, OplogScan, PublicOplogEntryRead, PublicOplogEntryWithIndex,
};
use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};
use golem_schema::Empty;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;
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
        invocation_id: invocation(id),
        invocation: method(id, name),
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

fn scheduled(index: u64, id: u128, name: &str) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
        timestamp: timestamp(index),
        invocation: method(id, name),
        not_before: Some(timestamp(1_000_000)),
        ancestors: vec![],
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
        awaits_settlement: false,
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

fn interrupted(index: u64) -> (OplogIndex, PublicOplogEntry) {
    let entry = PublicOplogEntry::Interrupted(InterruptedParams {
        timestamp: timestamp(index),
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
    let mut entries = PageEntries::new(None, &BTreeMap::new());
    for (index, attribution, entry) in &page {
        entries.add(*index, attribution, entry);
    }
    let mut reads = Vec::new();
    entries
        .read_anchors(async |index| {
            assert!(!reads.contains(&index), "{index} is read twice");
            reads.push(index);
            Ok(Some(AnchorLink::of(index, oplog.get(&index))))
        })
        .await
        .unwrap();
    let (timeline, stop) = entries.into_timeline(AGENT, invocation);
    assert_eq!(stop, None);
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

/// A snapshot run has no public ID on its acceptance, but its start and its end carry the ID that
/// the executor recorded for it: the start, the calls under it and its end belong to that
/// invocation.
#[test]
async fn the_start_of_a_snapshot_run_carries_its_invocation() {
    let snapshot = PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
        timestamp: timestamp(1),
        invocation_id: invocation(0xc),
        invocation: PublicAgentInvocation::SaveSnapshot(SaveSnapshotParameters {
            caller: account(1),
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
    let page = vec![
        (at(1), snapshot),
        start(2, "golem::api::get_promise_result", Some(1)),
        finished(3, 0xc),
    ];

    let (timeline, _) = build(None, page.clone(), vec![]).await;

    let started = TimelineEvent::Invocation {
        phase: InvocationPhase::Started,
        operation: Some("save-snapshot".to_string()),
        caller: Some(account(1)),
        error: None,
    };
    assert_eq!(
        timeline,
        vec![
            entry(1, Some(0xc), started.clone()),
            entry(2, Some(0xc), wait("golem::api::get_promise_result")),
            entry(3, Some(0xc), step(InvocationPhase::Finished, None)),
        ]
    );

    let (timeline, reads) = build(
        None,
        vec![start(2, "golem::api::get_promise_result", Some(1))],
        page,
    )
    .await;
    assert_eq!(
        timeline,
        vec![entry(2, Some(0xc), wait("golem::api::get_promise_result"))]
    );
    assert_eq!(reads, vec![at(1)]);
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
    assert_eq!(reads, vec![at(2), at(4)]);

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

const ENVIRONMENT: EnvironmentId = EnvironmentId(Uuid::from_u128(0xe0));

fn create(fingerprint: u128) -> PublicOplogEntry {
    PublicOplogEntry::Create(CreateParams {
        timestamp: timestamp(1),
        agent_id: AGENT,
        agent_type_name: None,
        owner_kind: Default::default(),
        agent_mode: golem_common::model::agent::AgentMode::Durable,
        component_revision: ComponentRevision::INITIAL,
        env: Default::default(),
        created_by: AccountId(Uuid::from_u128(1)),
        environment_id: ENVIRONMENT,
        parent: None,
        component_size: 0,
        initial_total_linear_memory_size: 0,
        initial_active_plugins: Default::default(),
        local_agent_config: vec![],
        instance_id: Uuid::from_u128(fingerprint),
        never_live: false,
        standalone_tool: None,
    })
}

/// A server with the oplog of [`AGENT`]. With `recreated_after`, the agent is deleted and created
/// again after the server answered that many reads: every later read reads the oplog of the new
/// incarnation. A read that expects another incarnation fails as not found.
struct RecreatedAgent {
    earlier: Vec<PublicOplogEntry>,
    later: Vec<PublicOplogEntry>,
    /// The index of the entry that the page omits for its size.
    omitted: Option<u64>,
    recreated_after: Option<usize>,
    reads: AtomicUsize,
    /// The number of entries that the scan of a single-entry read without a component revision
    /// may read: the allowance of a read without one, and the most that a read can ask for.
    scan_budget: u64,
    /// The number of entries that these scans read.
    scanned: AtomicU64,
    /// The time limit of a single-entry read without a component revision, which the server
    /// charges only for its scan.
    scan_millis: u64,
    /// How long a single-entry read without a component revision takes, without a charge.
    anchor_delay: Duration,
}

/// The fingerprint of the incarnation whose oplog is `oplog`.
fn fingerprint_of(oplog: &[PublicOplogEntry]) -> AgentFingerprint {
    let PublicOplogEntry::Create(create) = &oplog[0] else {
        unreachable!("the first entry is Create")
    };
    AgentFingerprint(create.instance_id)
}

impl RecreatedAgent {
    /// The current oplog, whose entry `n` has index `n + 1`.
    fn oplog(
        &self,
        expected_fingerprint: Option<&Uuid>,
    ) -> Result<&[PublicOplogEntry], golem_client::Error<WorkerError>> {
        let reads = self.reads.fetch_add(1, Ordering::SeqCst);
        let oplog = if self.recreated_after.is_some_and(|after| reads >= after) {
            &self.later
        } else {
            &self.earlier
        };
        let PublicOplogEntry::Create(create) = &oplog[0] else {
            unreachable!("the first entry is Create")
        };
        match expected_fingerprint {
            Some(expected) if *expected != create.instance_id => Err(golem_client::Error::Item(
                WorkerError::Error404(ErrorBody {
                    code: "NOT_FOUND".to_string(),
                    error: "not found".to_string(),
                    cause: None,
                }),
            )),
            _ => Ok(oplog),
        }
    }
}

#[async_trait]
impl WorkerClient for RecreatedAgent {
    async fn get_oplog(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<u64>,
        count: u64,
        cursor: Option<&OplogCursor>,
        query: Option<&str>,
        _: Option<&OplogInclude>,
        expected_fingerprint: Option<&Uuid>,
        _: Option<u64>,
        _: Option<u64>,
        _: Option<u64>,
    ) -> Result<GetOplogResponse, golem_client::Error<WorkerError>> {
        let oplog = self.oplog(expected_fingerprint)?;
        let text = query.unwrap();
        let query = CompiledQuery::parse(text).unwrap();
        let start = cursor.map_or(1, |cursor| cursor.next_oplog_index);
        let matches = (1..)
            .zip(oplog)
            .skip((start - 1) as usize)
            .filter(|(_, entry)| entry.matches(&query))
            .take(count as usize)
            .collect::<Vec<_>>();
        let next = matches
            .last()
            .map(|(index, _)| index + 1)
            .filter(|next| *next <= oplog.len() as u64)
            .map(|next| OplogCursor {
                next_oplog_index: next,
                current_component_revision: 0,
                query_hash: OplogCursor::query_hash(fingerprint_of(oplog), Some(text)),
            });
        let entries = matches
            .into_iter()
            .map(|(index, entry)| {
                if self.omitted == Some(index) {
                    PublicOplogPageEntry::Omitted(OmittedOplogEntry {
                        oplog_index: at(index),
                        attribution: PublicOplogEntryAttribution::agent(),
                        timestamp: entry.timestamp(),
                        entry_type: entry.entry_type().to_string(),
                        size: 1 << 20,
                        component_revision: ComponentRevision::INITIAL,
                    })
                } else {
                    PublicOplogPageEntry::Included(PublicOplogEntryWithIndex {
                        oplog_index: at(index),
                        attribution: PublicOplogEntryAttribution::agent(),
                        entry: entry.clone(),
                    })
                }
            })
            .collect();
        Ok(GetOplogResponse {
            entries,
            next,
            first_index_in_chunk: start,
            last_index: oplog.len() as u64,
            scan: None,
        })
    }

    /// Without the component revision, the read scans the entries before the entry, from the
    /// point of an earlier scan or else from the start, as a server without a cached status
    /// does.
    async fn get_oplog_entry(
        &self,
        _: &Uuid,
        _: &Uuid,
        oplog_index: u64,
        component_revision: Option<u64>,
        _: Option<&OplogInclude>,
        expected_fingerprint: Option<&Uuid>,
        revision_scan: Option<&str>,
        scan_entries: Option<u64>,
        scan_millis: Option<u64>,
    ) -> Result<PublicOplogEntryRead, golem_client::Error<WorkerError>> {
        let oplog = self.oplog(expected_fingerprint)?;
        let limit = OplogScanAllowance {
            entries: scan_entries.unwrap_or(u64::MAX).min(self.scan_budget),
            millis: scan_millis.unwrap_or(u64::MAX).min(self.scan_millis),
        };
        if component_revision.is_none() {
            tokio::time::sleep(self.anchor_delay).await;
        }
        let from = revision_scan.map_or(1, |point| {
            point
                .parse::<OplogRevisionScan>()
                .unwrap()
                .next_oplog_index
                .as_u64()
        });
        assert!(from <= oplog_index, "the scan continues after the entry");
        let needed = match component_revision {
            Some(_) => 0,
            None => oplog_index - from,
        };
        let charged = needed.min(limit.entries);
        self.scanned.fetch_add(charged, Ordering::SeqCst);
        let found = needed <= limit.entries;
        Ok(PublicOplogEntryRead {
            entry: found.then(|| PublicOplogEntryWithIndex {
                oplog_index: at(oplog_index),
                attribution: PublicOplogEntryAttribution::agent(),
                entry: oplog[(oplog_index - 1) as usize].clone(),
            }),
            revision_scan: OplogRevisionScan {
                next_oplog_index: at(if found { oplog_index } else { from + charged }),
                component_revision: ComponentRevision::INITIAL,
            },
            scan: OplogScan {
                limit,
                charged_entries: charged,
                charged_millis: 0,
                exhausted: !found,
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
    ) -> Result<AgentLogPage, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn get_worker_metadata(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
    ) -> Result<AgentMetadataDto, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn delete_worker(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
    ) -> Result<DeleteWorkerResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn complete_promise(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: &CompleteParameters,
    ) -> Result<bool, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn simulate_crash(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
    ) -> Result<SimulateCrashResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn resume_worker(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
    ) -> Result<ResumeResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn update_worker(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
        _: &UpdateWorkerRequest,
    ) -> Result<UpdateWorkerResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn get_files(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: &str,
        _: Option<&Uuid>,
        _: Option<bool>,
    ) -> Result<GetFilesResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn get_agent_wallet(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
    ) -> Result<Vec<StoredCard>, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn get_file_content(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: &str,
        _: Option<&Uuid>,
        _: Option<bool>,
    ) -> Result<(Bytes, reqwest::header::HeaderMap), golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn activate_plugin(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: i32,
        _: Option<&Uuid>,
    ) -> Result<ActivatePluginResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn deactivate_plugin(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: i32,
        _: Option<&Uuid>,
    ) -> Result<DeactivatePluginResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn revert_worker(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
        _: &RevertWorkerTarget,
    ) -> Result<RevertWorkerResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn fork_worker(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
        _: &ForkWorkerRequest,
    ) -> Result<ForkWorkerResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }
}

/// The reads of a timeline page expect the incarnation of the agent whose `Create` the page read
/// first. The call at index 4 belongs to `first` through the custom operation at index 3, which
/// the page does not show. When the agent is deleted and created again after the read of its
/// `Create` or after the page, index 3 of the new oplog is the start of another invocation, so a
/// read of the page, of index 3 or of the omitted index 4 without the fingerprint would give the
/// call to that invocation, or leave it out. The page fails instead.
#[test]
async fn the_reads_of_a_page_expect_the_incarnation_that_the_page_read() {
    let earlier = vec![
        create(0xf1),
        started(2, 0xa, "first").1,
        start(3, "golem-it::step", Some(2)).1,
        start(4, "http::client::send", Some(3)).1,
    ];
    let later = vec![
        create(0xf2),
        interrupted(2).1,
        started(3, 0xb, "replacement").1,
        start(4, "http::client::send", Some(3)).1,
    ];
    for omitted in [None, Some(4)] {
        let server = |recreated_after| RecreatedAgent {
            earlier: earlier.clone(),
            later: later.clone(),
            omitted,
            recreated_after,
            reads: AtomicUsize::new(0),
            scan_budget: u64::MAX,
            scanned: AtomicU64::new(0),
            scan_millis: 1000,
            anchor_delay: Duration::ZERO,
        };
        let read = async |recreated_after| {
            read_timeline_page(
                &server(recreated_after),
                &ENVIRONMENT,
                &AGENT,
                Some(invocation(0xa)),
                None,
                10,
            )
            .await
        };

        assert_eq!(
            read(None).await.unwrap().entries,
            vec![
                entry(2, Some(0xa), step(InvocationPhase::Started, Some("first"))),
                entry(4, Some(0xa), call("http::client::send")),
            ],
            "omitted: {omitted:?}"
        );
        for recreated_after in [1, 2] {
            let failure = read(Some(recreated_after)).await.unwrap_err();
            assert_eq!(
                failure
                    .downcast_ref::<ServiceError>()
                    .map(|e| e.error_code()),
                Some(Some("NOT_FOUND")),
                "omitted: {omitted:?}, recreated after {recreated_after} reads: {failure:?}"
            );
        }
    }
}

/// The cursor of a timeline page names the incarnation of the agent that the page read. When the
/// agent is deleted and created again between two pages, the next page fails as not found,
/// instead of showing the entries of the new incarnation after those of the old one.
#[test]
async fn the_cursor_of_a_page_expects_the_incarnation_of_the_earlier_pages() {
    let earlier = vec![
        create(0xf1),
        started(2, 0xa, "first").1,
        start(3, "http::client::send", Some(2)).1,
    ];
    let later = vec![
        create(0xf2),
        started(2, 0xb, "replacement").1,
        start(3, "http::client::send", Some(2)).1,
    ];
    // The first page reads `Create` and the page; the agent is recreated before the second page.
    let server = RecreatedAgent {
        earlier,
        later,
        omitted: None,
        recreated_after: Some(2),
        reads: AtomicUsize::new(0),
        scan_budget: u64::MAX,
        scanned: AtomicU64::new(0),
        scan_millis: 1000,
        anchor_delay: Duration::ZERO,
    };

    let first = read_timeline_page(&server, &ENVIRONMENT, &AGENT, None, None, 1)
        .await
        .unwrap();
    assert_eq!(
        first.entries,
        vec![entry(
            2,
            Some(0xa),
            step(InvocationPhase::Started, Some("first"))
        )]
    );
    let cursor = first.cursor.unwrap();
    assert_eq!(cursor.fingerprint, Uuid::from_u128(0xf1));
    assert_eq!(
        cursor.to_string().parse::<TimelineCursor>(),
        Ok(cursor.clone())
    );

    let failure = read_timeline_page(&server, &ENVIRONMENT, &AGENT, None, Some(&cursor), 1)
        .await
        .unwrap_err();
    assert_eq!(
        failure
            .downcast_ref::<ServiceError>()
            .map(|e| e.error_code()),
        Some(Some("NOT_FOUND")),
        "{failure:?}"
    );
}

/// An anchor that is not on the page is read by its index, once, in index order, and a chain of
/// anchors is followed up to the invocation's start. An anchor below the retained start of the oplog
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
    assert_eq!(reads, vec![at(1), at(7), at(2)]);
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
                invocation_id: None,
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

fn log(index: u64) -> PublicOplogEntry {
    PublicOplogEntry::Log(LogParams {
        timestamp: timestamp(index),
        invocation_id: None,
        level: LogLevel::Info,
        context: String::new(),
        message: String::new(),
        trace_context: None,
    })
}

/// A server whose oplog of `len` entries has `entries` at their indexes, `Create` at index 1 and
/// a `Log` at each other index. Its scans for a component revision read at most `scan_budget`
/// entries each.
fn scanning_server(
    entries: Vec<(OplogIndex, PublicOplogEntry)>,
    len: u64,
    scan_budget: u64,
) -> RecreatedAgent {
    let mut entries = entries.into_iter().collect::<BTreeMap<_, _>>();
    RecreatedAgent {
        earlier: (1..=len)
            .map(|index| match index {
                1 => create(0xf1),
                _ => entries.remove(&at(index)).unwrap_or_else(|| log(index)),
            })
            .collect(),
        later: vec![],
        omitted: None,
        recreated_after: None,
        reads: AtomicUsize::new(0),
        scan_budget,
        scanned: AtomicU64::new(0),
        scan_millis: 1000,
        anchor_delay: Duration::ZERO,
    }
}

/// Reads the timeline of `server` page by page, each page with the text of the cursor of the
/// page before it, and fails after `pages` pages. Returns the entries, and for each page whether
/// it is incomplete and how many entries its scans read.
async fn read_all(
    server: &RecreatedAgent,
    count: u64,
    pages: usize,
) -> (Vec<TimelineEntry>, Vec<(bool, u64)>) {
    let mut entries = Vec::new();
    let mut read = Vec::new();
    let mut cursor: Option<TimelineCursor> = None;
    loop {
        assert!(
            read.len() < pages,
            "the pages make no progress: {read:?}, cursor {}",
            cursor.as_ref().map(ToString::to_string).unwrap_or_default()
        );
        let page = read_timeline_page(server, &ENVIRONMENT, &AGENT, None, cursor.as_ref(), count)
            .await
            .unwrap();
        read.push((page.incomplete, server.scanned.swap(0, Ordering::SeqCst)));
        entries.extend(page.entries);
        match page.cursor {
            Some(next) => cursor = Some(next.to_string().parse().unwrap()),
            None => return (entries, read),
        }
    }
}

/// All scans for the component revisions of the anchors of one page share one scan budget, also
/// when the server has no cached status. The anchors of the second page are the starts on the
/// first page, and reading all of them needs more than one budget. The page ends before the
/// entry whose anchor the budget did not reach, and the next page continues from that entry and
/// from where the scan stopped. Each entry is on the timeline once, with its invocation.
#[test]
async fn the_anchor_reads_of_a_page_share_one_scan_budget() {
    let server = scanning_server(
        vec![
            started(2, 0xa, "first"),
            started(10, 0xb, "second"),
            started(18, 0xc, "third"),
            start(30, "http::client::send", Some(2)),
            start(31, "http::client::send", Some(10)),
            start(32, "http::client::send", Some(18)),
        ],
        32,
        9,
    );

    let (entries, pages) = read_all(&server, 3, 10).await;

    assert_eq!(
        entries,
        vec![
            entry(2, Some(0xa), step(InvocationPhase::Started, Some("first"))),
            entry(
                10,
                Some(0xb),
                step(InvocationPhase::Started, Some("second"))
            ),
            entry(18, Some(0xc), step(InvocationPhase::Started, Some("third"))),
            entry(30, Some(0xa), call("http::client::send")),
            entry(31, Some(0xb), call("http::client::send")),
            entry(32, Some(0xc), call("http::client::send")),
        ]
    );
    // The second page reads the anchors 2 and 10 for 1 and 8 entries of its budget. The third
    // page reads the anchor 18 for 8 entries, from where the scan stopped.
    assert_eq!(pages, vec![(false, 0), (true, 9), (false, 8)]);
}

/// The time of the scan budget bounds the time of all the anchor reads of a page, also when the
/// server charges none of it to a scan. Each anchor read takes 150 ms and the server grants
/// 200 ms, so the second page cannot read its three anchors, which take at least 450 ms; it is
/// incomplete, and the pages after it show the rest. Each entry is on the timeline once.
#[test]
async fn the_time_of_the_scan_budget_bounds_the_anchor_reads_of_a_page() {
    let mut server = scanning_server(
        vec![
            started(2, 0xa, "first"),
            started(10, 0xb, "second"),
            started(18, 0xc, "third"),
            start(30, "http::client::send", Some(2)),
            start(31, "http::client::send", Some(10)),
            start(32, "http::client::send", Some(18)),
        ],
        32,
        u64::MAX,
    );
    server.scan_millis = 200;
    server.anchor_delay = Duration::from_millis(150);

    let (entries, pages) = read_all(&server, 3, 10).await;

    assert_eq!(
        entries,
        vec![
            entry(2, Some(0xa), step(InvocationPhase::Started, Some("first"))),
            entry(
                10,
                Some(0xb),
                step(InvocationPhase::Started, Some("second"))
            ),
            entry(18, Some(0xc), step(InvocationPhase::Started, Some("third"))),
            entry(30, Some(0xa), call("http::client::send")),
            entry(31, Some(0xb), call("http::client::send")),
            entry(32, Some(0xc), call("http::client::send")),
        ]
    );
    assert!(pages[1].0, "the second page is incomplete: {pages:?}");
}

/// The cursor of a page whose budget ends while it follows a chain of anchors keeps what the
/// page found about the chain, so the next page continues the chain instead of reading its
/// anchors again. Reading the anchor 30 needs the whole budget, and its chain leads back through
/// 20 and 15 to the start of the invocation at 2, so each of these anchors starts a new scan at
/// the start of the oplog. Without what the cursor keeps, each page after the first reads 30
/// again and stops at the same point.
#[test]
async fn an_incomplete_page_continues_its_chain_of_anchors_where_it_stopped() {
    let server = scanning_server(
        vec![
            started(2, 0xa, "first"),
            start(15, "custom-durable-invocation", Some(2)),
            start(20, "custom-durable-invocation", Some(15)),
            start(30, "custom-durable-invocation", Some(20)),
            start(40, "http::client::send", Some(30)),
        ],
        40,
        29,
    );

    let (entries, pages) = read_all(&server, 10, 10).await;

    assert_eq!(
        entries,
        vec![
            entry(2, Some(0xa), step(InvocationPhase::Started, Some("first"))),
            entry(40, Some(0xa), call("http::client::send")),
        ]
    );
    assert_eq!(pages, vec![(true, 29), (true, 29), (false, 4)]);
}

/// A page that reads an incomplete page again keeps what the cursor found about an anchor on the
/// page, and does not learn it again from the entry. The entity call at 110 belongs to the
/// invocation that starts at 2, and the HTTP call at 112 in the entity has 110 as its anchor.
/// The second page shows 110 and stops at 111, whose anchor 100 needs more than one budget, and
/// its cursor keeps the invocation of 110 for 112. If a page learned the parent link of 110 again
/// from the page, it would read the anchor 2 with a new scan from the start of the oplog, and
/// every page after it would stop at the same point.
#[test]
async fn a_page_read_again_keeps_the_invocation_that_the_cursor_found_for_an_anchor() {
    let server = scanning_server(
        vec![
            started(2, 0xa, "first"),
            started(100, 0xb, "second"),
            resumed(103, Some(9)),
            start(110, "golem::entity::invoke", Some(2)),
            start(111, "http::client::send", Some(100)),
            start(112, "http::client::send", Some(110)),
        ],
        112,
        10,
    );

    let (entries, _) = read_all(&server, 3, 20).await;

    assert_eq!(
        entries,
        vec![
            entry(2, Some(0xa), step(InvocationPhase::Started, Some("first"))),
            entry(
                100,
                Some(0xb),
                step(InvocationPhase::Started, Some("second"))
            ),
            entry(103, None, control("resume", 9)),
            entry(110, Some(0xa), call("golem::entity::invoke")),
            entry(111, Some(0xb), call("http::client::send")),
            entry(112, Some(0xa), call("http::client::send")),
        ]
    );
}

/// A parent link of a cursor leads to an earlier anchor, as a parent on the oplog does, so that
/// following the links ends. A cursor whose link leads to the same or a later anchor is refused
/// when it is parsed.
#[test]
fn a_cursor_with_a_parent_link_that_does_not_lead_back_is_refused() {
    let fingerprint = Uuid::from_u128(0xf1);
    let cursor = |anchors: &str| format!("{fingerprint}....{anchors}").parse::<TimelineCursor>();

    assert_eq!(
        cursor("7=^6").map(|cursor| cursor.anchors),
        Ok(BTreeMap::from([(at(7), AnchorLink::Parent(at(6)))]))
    );
    for anchors in ["7=^7", "7=^8", "7=^8,8=^7"] {
        assert_eq!(
            cursor(anchors),
            Err("Invalid anchor in the timeline cursor".to_string()),
            "{anchors}"
        );
    }
}

/// A cursor keeps at most one anchor for each entry of a page, so a page refuses a cursor with
/// more anchors than it has entries. The text of a cursor gives the same cursor back.
#[test]
async fn a_cursor_with_more_anchors_than_a_page_has_entries_is_refused() {
    let server = scanning_server(vec![started(2, 0xa, "first")], 2, u64::MAX);
    let cursor = TimelineCursor {
        fingerprint: Uuid::from_u128(0xf1),
        page: Some(OplogCursor {
            next_oplog_index: 2,
            current_component_revision: 0,
            query_hash: OplogCursor::query_hash(
                fingerprint_of(&server.earlier),
                Some(&timeline_query()),
            ),
        }),
        show_from: Some(at(2)),
        revision_scan: Some(OplogRevisionScan {
            next_oplog_index: at(2),
            component_revision: ComponentRevision::INITIAL,
        }),
        anchors: BTreeMap::from([
            (at(1), AnchorLink::Invocation(Some(invocation(0xa)))),
            (at(2), AnchorLink::Invocation(None)),
            (at(3), AnchorLink::Parent(at(1))),
            (at(4), AnchorLink::Parent(at(2))),
        ]),
    };
    assert_eq!(
        cursor.to_string().parse::<TimelineCursor>(),
        Ok(cursor.clone())
    );

    let failure = read_timeline_page(&server, &ENVIRONMENT, &AGENT, None, Some(&cursor), 3)
        .await
        .unwrap_err();
    assert!(
        failure.to_string().starts_with("Invalid timeline cursor"),
        "{failure}"
    );
    assert_eq!(
        read_timeline_page(&server, &ENVIRONMENT, &AGENT, None, Some(&cursor), 4)
            .await
            .unwrap()
            .entries,
        vec![entry(
            2,
            Some(0xa),
            step(InvocationPhase::Started, Some("first"))
        )]
    );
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
        retained::<PublicOplogEntry>(Err(service_error(error_code::OPLOG_EXPIRED))).unwrap(),
        None
    );
    let failure = retained::<PublicOplogEntry>(Err(service_error("AGENT_NOT_FOUND"))).unwrap_err();
    assert_eq!(
        failure.downcast_ref::<ServiceError>().unwrap().error_code(),
        Some("AGENT_NOT_FOUND")
    );
}

/// A control is the entry of its effect with a requester. The timeline of an invocation has
/// the entries of that invocation, with the cancel of it and its actor; a resume and a crash of
/// the agent are the agent's own entries. A resume that writes no `Resumed` writes a
/// `ResumeRequested`, which is also a resume of the agent. An interrupt never has a requester,
/// because only Golem interrupts an agent, and is not on the timeline. The executor's own resume
/// and cancel have no requester: the resume is not on the timeline, and the cancel is a step of
/// its invocation.
#[test]
async fn the_cancel_of_an_invocation_is_on_its_timeline_with_its_actor() {
    let page = vec![
        started(1, 0xa, "first"),
        scheduled(2, 0xd, "later"),
        scheduled(3, 0xe, "other"),
        interrupted(4),
        interrupted(5),
        resumed(6, Some(9)),
        resumed(7, None),
        crashed(8, 6),
        cancelled(9, 0xd, Some(8)),
        cancelled(10, 0xe, None),
        (
            at(11),
            PublicOplogEntry::Log(LogParams {
                timestamp: timestamp(11),
                invocation_id: None,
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
        "golem::tool::host::tool-rpc::trigger",
        "golem::tool::host::tool-rpc::schedule",
    ] {
        assert_eq!(
            event(function, None),
            Some(TimelineEvent::Call {
                function: function.to_string(),
                denial: None,
            }),
            "{function}"
        );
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
        resumed(4, Some(7)).1,
        resume_requested(4, 7).1,
        crashed(4, 7).1,
        cancelled(4, 0xd, Some(7)).1,
        cancelled(4, 0xd, None).1,
        start(5, "golem::api::get_promise_result", Some(1)).1,
        start(6, "http::client::send", Some(1)).1,
        start(7, "golem::tool::host::tool-rpc::trigger", Some(1)).1,
        start(8, "golem::tool::host::tool-rpc::schedule", Some(1)).1,
    ];
    for entry in &shown {
        assert!(entry.matches(&query), "{entry:?}");
    }
    let log = |message: &str| {
        PublicOplogEntry::Log(LogParams {
            timestamp: timestamp(7),
            invocation_id: None,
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
        interrupted(8).1,
        resumed(8, None).1,
    ];
    for entry in &hidden {
        assert!(!entry.matches(&query), "{entry:?}");
    }
}

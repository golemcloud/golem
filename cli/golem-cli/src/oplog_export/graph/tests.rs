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
use crate::oplog_export::export::{OplogPage, OplogRangePage};
use crate::oplog_export::model::{OplogExportHeader, ReportEntry};
use crate::oplog_export::obfuscator::{KeepFlags, TokenKey};
use async_trait::async_trait;
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentMode, AgentTypeName};
use golem_common::model::caller::{Pair, PublicAgentPrincipal, PublicCaller, PublicPrincipal};
use golem_common::model::component::ComponentRevision;
use golem_common::model::lucene::Query;
use golem_common::model::oplog::host_functions::{
    GolemApiFork, GolemApiForkWorker, GolemRpcWasmRpcCreate, GolemRpcWasmRpcGetById,
    GolemRpcWasmRpcInvokeAndAwaitResult, GolemRpcWasmRpcPrepareInvocation, GolemRpcWasmRpcSchedule,
    GolemRpcWasmRpcTrigger, GolemRpcWasmRpcUpsert,
};
use golem_common::model::oplog::payload::types::{SerializableDateTime, SerializableRpcError};
use golem_common::model::oplog::public_oplog_entry::{
    AgentInvocationFailedParams, AgentInvocationFinishedParams, AgentInvocationSettledParams,
    AgentInvocationStartedParams, CancelledParams, CreateParams, EndParams, LogParams,
};
use golem_common::model::oplog::{
    AgentInvocationOutputParameters, AgentMethodInvocationParameters, HostPayloadPair, HostRequest,
    HostRequestGolemApiForkAgent, HostRequestGolemRpcCreate, HostRequestGolemRpcGetById,
    HostRequestGolemRpcInvoke, HostRequestGolemRpcPrepareInvocation,
    HostRequestGolemRpcScheduledInvocation, HostRequestNoInput, HostResponse,
    HostResponseGolemApiFork, HostResponseGolemRpcCreate, HostResponseGolemRpcCreated,
    HostResponseGolemRpcInvocationAccepted, HostResponseGolemRpcPrepareInvocation, LogLevel,
    OmittedOplogEntry, OplogCursor, OplogScanAllowance, PublicAgentEntity, PublicAgentEntityKind,
    PublicAgentInvocationResult, PublicDurableFunctionType, PublicEntityCallMode,
    PublicEntityInvocation, PublicEntityInvocationContext, PublicOplogEntryAttribution,
};
use golem_common::model::{
    ForkResult, IdempotencyKey, InvocationRequestKey, OplogIndex, Timestamp,
};
use golem_common::schema::{IntoTypedSchemaValue, SchemaValue};
use golem_schema::Empty;
use std::sync::{Arc, Mutex};
use test_r::test;
use uuid::Uuid;

const MAX: u64 = 1000;
const REVISION: u64 = 3;
const METHOD: &str = "run";

fn agent(n: u128) -> AgentId {
    AgentId::from_parts(1, 0xA000 + n)
}

fn instance(n: u128) -> Uuid {
    Uuid::from_u128(0xF000 + n)
}

fn environment(n: u128) -> EnvironmentId {
    EnvironmentId(Uuid::from_u128(0xE000 + n))
}

const ROOT: u128 = 0;

#[derive(Debug, Clone, PartialEq)]
enum Event {
    Page {
        agent: AgentId,
        environment: EnvironmentId,
        from: Option<u64>,
        count: u64,
        cursor: Option<u64>,
        query: Option<String>,
        expected: Option<Uuid>,
    },
    Entry {
        agent: AgentId,
        environment: EnvironmentId,
        index: u64,
        expected: Option<Uuid>,
    },
    Sink,
}

impl Event {
    fn agent(&self) -> Option<AgentId> {
        match self {
            Event::Page { agent, .. } | Event::Entry { agent, .. } => Some(*agent),
            Event::Sink => None,
        }
    }

    fn expected(&self) -> Option<Uuid> {
        match self {
            Event::Page { expected, .. } | Event::Entry { expected, .. } => *expected,
            Event::Sink => None,
        }
    }

    /// A read of the `Create` entry without an expected fingerprint: the confirmation read, or
    /// the pin of an agent without a recorded fingerprint.
    fn is_plain_create_read(&self) -> bool {
        matches!(
            self,
            Event::Page {
                from: Some(1),
                count: 1,
                cursor: None,
                query: None,
                expected: None,
                ..
            }
        )
    }
}

#[derive(Clone)]
struct FakeEntry {
    entry: PublicOplogEntryWithIndex,
    omitted_size: Option<u64>,
    /// The component revision that the page gives for the entry when it stays omitted.
    omitted_revision: u64,
    hydration_fails: bool,
}

struct FakeAgent {
    environment: EnvironmentId,
    instance: Uuid,
    entries: Vec<FakeEntry>,
    /// Every read answers with this status.
    status: Option<u16>,
    /// From this read of the agent on, counted from 0, every read answers with this status.
    fail_from: Option<(usize, u16)>,
    /// This read of the agent, counted from 0, answers with this status.
    fail_once: Option<(usize, u16)>,
    /// From this read of the agent on, the agent has this instance.
    recreated: Option<(usize, Uuid)>,
    appended: Option<Appended>,
    /// Pages without a query do not list the entries from this index on, as a page read that
    /// lags behind a search.
    unlisted: Option<u64>,
    reads: usize,
}

/// Entries that an agent appends just before the first read that the function selects.
type Appended = (fn(&Event) -> bool, Vec<FakeEntry>);

type Log = Arc<Mutex<Vec<Event>>>;

/// Agents in memory. A read in another environment than the agent's, of an agent that does not
/// exist, or with an expected fingerprint that is not the current instance finds no agent. A
/// query selects the entries that [`selects`] selects.
#[derive(Clone, Default)]
struct Graph {
    agents: Arc<Mutex<HashMap<AgentId, FakeAgent>>>,
    log: Log,
}

impl Graph {
    fn add(&self, n: u128, entries: Vec<FakeEntry>) {
        self.add_in(n, environment(1), entries);
    }

    fn add_in(&self, n: u128, environment: EnvironmentId, entries: Vec<FakeEntry>) {
        let mut all = vec![create(n)];
        all.extend(entries);
        self.agents.lock().unwrap().insert(
            agent(n),
            FakeAgent {
                environment,
                instance: instance(n),
                entries: all,
                status: None,
                fail_from: None,
                fail_once: None,
                recreated: None,
                appended: None,
                unlisted: None,
                reads: 0,
            },
        );
    }

    fn set(&self, n: u128, change: impl FnOnce(&mut FakeAgent)) {
        change(self.agents.lock().unwrap().get_mut(&agent(n)).unwrap());
    }

    fn events(&self) -> Vec<Event> {
        self.log.lock().unwrap().clone()
    }

    fn reads_of(&self, n: u128) -> Vec<Event> {
        self.events()
            .into_iter()
            .filter(|event| event.agent() == Some(agent(n)))
            .collect()
    }
}

impl OplogReadsFactory for Graph {
    type Reads = AgentReads;

    fn for_agent(&self, environment_id: EnvironmentId, agent_id: AgentId) -> AgentReads {
        AgentReads {
            graph: self.clone(),
            environment_id,
            agent_id,
        }
    }
}

struct AgentReads {
    graph: Graph,
    environment_id: EnvironmentId,
    agent_id: AgentId,
}

impl AgentReads {
    fn read(&self, event: Event) -> Result<(Uuid, Vec<FakeEntry>), ReadError> {
        let expected = event.expected();
        self.graph.log.lock().unwrap().push(event.clone());
        let mut agents = self.graph.agents.lock().unwrap();
        let failed = |status| match status {
            403 | 404 => ReadError::Unavailable { status },
            status => ReadError::Other(OplogExportError::ReadFailed { status }.into()),
        };
        let Some(agent) = agents.get_mut(&self.agent_id) else {
            return Err(failed(404));
        };
        if agent.environment != self.environment_id {
            return Err(failed(404));
        }
        let n = agent.reads;
        agent.reads += 1;
        if agent
            .appended
            .as_ref()
            .is_some_and(|(when, _)| when(&event))
        {
            let (_, entries) = agent.appended.take().unwrap();
            agent.entries.extend(entries);
        }
        if let Some(status) = agent.status {
            return Err(failed(status));
        }
        if let Some((at, status)) = agent.fail_from
            && n >= at
        {
            return Err(failed(status));
        }
        if let Some((at, status)) = agent.fail_once
            && n == at
        {
            return Err(failed(status));
        }
        let current = match agent.recreated {
            Some((at, recreated)) if n >= at => recreated,
            _ => agent.instance,
        };
        if expected.is_some_and(|expected| expected != current) {
            return Err(failed(404));
        }
        let unlisted = match &event {
            Event::Page { query: None, .. } => agent.unlisted,
            _ => None,
        };
        let entries = agent
            .entries
            .iter()
            .filter(|fake| unlisted.is_none_or(|from| fake.entry.oplog_index.as_u64() < from))
            .cloned()
            .map(|mut fake| {
                if let PublicOplogEntry::Create(create) = &mut fake.entry.entry {
                    create.instance_id = current;
                }
                fake
            })
            .collect();
        Ok((current, entries))
    }
}

/// A query is a comma-separated list of the indexes that it selects, or a search that the
/// server's matcher evaluates.
fn selects(query: Option<&str>, fake: &FakeEntry) -> bool {
    let Some(query) = query else {
        return true;
    };
    let indexes: Result<Vec<u64>, _> = query.split(',').map(str::parse).collect();
    match indexes {
        Ok(indexes) => indexes.contains(&fake.entry.oplog_index.as_u64()),
        Err(_) => fake.entry.entry.matches(&Query::parse(query).unwrap()),
    }
}

#[async_trait]
impl OplogReads for AgentReads {
    async fn read_page(
        &self,
        from: Option<u64>,
        count: u64,
        cursor: Option<&OplogCursor>,
        query: Option<&str>,
        expected_fingerprint: Option<Uuid>,
    ) -> Result<OplogPage, ReadError> {
        let (current, entries) = self.read(Event::Page {
            agent: self.agent_id,
            environment: self.environment_id,
            from,
            count,
            cursor: cursor.map(|c| c.next_oplog_index),
            query: query.map(str::to_string),
            expected: expected_fingerprint,
        })?;
        let last_index = entries.len() as u64;
        let start = cursor.map(|c| c.next_oplog_index).or(from).unwrap_or(1);
        let matching: Vec<FakeEntry> = entries
            .into_iter()
            .filter(|e| e.entry.oplog_index.as_u64() >= start)
            .filter(|e| selects(query, e))
            .collect();
        let taken: Vec<FakeEntry> = matching.iter().take(count as usize).cloned().collect();
        let next = (matching.len() > taken.len()).then(|| OplogCursor {
            next_oplog_index: taken.last().unwrap().entry.oplog_index.as_u64() + 1,
            current_component_revision: REVISION,
            query_hash: OplogCursor::query_hash(AgentFingerprint(current), query),
        });
        Ok(OplogPage {
            entries: taken.into_iter().map(page_entry).collect(),
            next,
            last_index,
        })
    }

    async fn read_range_page(
        &self,
        _from: u64,
        _to: u64,
        _count: u64,
        _cursor: Option<&OplogCursor>,
        _allowance: Option<OplogScanAllowance>,
        _expected_fingerprint: Option<Uuid>,
    ) -> Result<OplogRangePage, ReadError> {
        unreachable!("a graph export makes no range read")
    }

    async fn read_entry(
        &self,
        oplog_index: u64,
        _component_revision: ComponentRevision,
        expected_fingerprint: Option<Uuid>,
    ) -> Result<PublicOplogEntryWithIndex, ReadError> {
        let (_, entries) = self.read(Event::Entry {
            agent: self.agent_id,
            environment: self.environment_id,
            index: oplog_index,
            expected: expected_fingerprint,
        })?;
        let fake = entries
            .into_iter()
            .find(|e| e.entry.oplog_index.as_u64() == oplog_index)
            .ok_or_else(|| ReadError::Other(anyhow::anyhow!("no entry")))?;
        if fake.hydration_fails {
            return Err(ReadError::Other(anyhow::anyhow!("read failed")));
        }
        Ok(fake.entry)
    }
}

fn page_entry(fake: FakeEntry) -> PublicOplogPageEntry {
    match fake.omitted_size {
        None => PublicOplogPageEntry::Included(fake.entry),
        Some(size) => PublicOplogPageEntry::Omitted(OmittedOplogEntry {
            oplog_index: fake.entry.oplog_index,
            attribution: fake.entry.attribution.clone(),
            timestamp: Timestamp::from(0),
            entry_type: serde_json::to_value(&fake.entry.entry).unwrap()["type"]
                .as_str()
                .unwrap()
                .to_string(),
            size,
            component_revision: ComponentRevision::new(fake.omitted_revision).unwrap(),
        }),
    }
}

fn full(index: u64, entry: PublicOplogEntry) -> FakeEntry {
    FakeEntry {
        entry: PublicOplogEntryWithIndex {
            oplog_index: OplogIndex::from_u64(index),
            attribution: PublicOplogEntryAttribution::agent(),
            entry,
        },
        omitted_size: None,
        omitted_revision: REVISION,
        hydration_fails: false,
    }
}

fn omitted(mut fake: FakeEntry, size: u64) -> FakeEntry {
    fake.omitted_size = Some(size);
    fake
}

fn create(n: u128) -> FakeEntry {
    full(
        1,
        PublicOplogEntry::Create(CreateParams {
            timestamp: Timestamp::from(0),
            agent_id: agent(n),
            agent_type_name: Some(AgentTypeName("Worker".to_string())),
            owner_kind: Default::default(),
            agent_mode: AgentMode::Durable,
            component_revision: ComponentRevision::new(REVISION).unwrap(),
            env: Default::default(),
            created_by: AccountId(Uuid::from_u128(0x5)),
            environment_id: environment(1),
            parent: None,
            component_size: 10,
            initial_total_linear_memory_size: 20,
            initial_active_plugins: Default::default(),
            local_agent_config: vec![],
            instance_id: instance(n),
            never_live: false,
            standalone_tool: None,
        }),
    )
}

fn log(index: u64, message: &str) -> FakeEntry {
    full(
        index,
        PublicOplogEntry::Log(LogParams {
            timestamp: Timestamp::from(0),
            level: LogLevel::Stdout,
            context: String::new(),
            message: message.to_string(),
            trace_context: None,
            invocation_id: None,
        }),
    )
}

fn start(index: u64, function: &str, request: HostRequest) -> FakeEntry {
    full(
        index,
        PublicOplogEntry::Start(StartParams {
            timestamp: Timestamp::from(0),
            parent_start_index: None,
            function_name: function.to_string(),
            invocation_id: None,
            observational_owner: None,
            request: Some(request.into_typed_schema_value().unwrap()),
            durable_function_type: PublicDurableFunctionType::WriteRemote(Empty {}),
            span_started: None,
            denial: None,
        }),
    )
}

fn end(index: u64, start_index: u64, response: HostResponse) -> FakeEntry {
    full(
        index,
        PublicOplogEntry::End(EndParams {
            timestamp: Timestamp::from(0),
            start_index: OplogIndex::from_u64(start_index),
            response: Some(response.into_typed_schema_value().unwrap()),
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
        }),
    )
}

fn request_key(key: u128) -> InvocationRequestKey {
    InvocationRequestKey::Internal(IdempotencyKey::from_uuid(Uuid::from_u128(key)))
}

fn invoke_request(target: u128, key: u128) -> HostRequest {
    HostRequest::GolemRpcInvoke(HostRequestGolemRpcInvoke {
        remote_agent_id: agent(target),
        request_key: request_key(key),
        method_name: METHOD.into(),
        input: SchemaValue::String("input".into()),
        logical_streaming_origin: None,
        remote_agent_type: None,
        remote_agent_parameters: None,
        scope_card: None,
    })
}

/// An awaited call of `target` with the request key `key`.
fn invoke(index: u64, target: u128, key: u128) -> FakeEntry {
    start(
        index,
        GolemRpcWasmRpcInvokeAndAwaitResult::FQFN,
        invoke_request(target, key),
    )
}

/// The invocation ID that `target` derives from the request key `key` at its fingerprint.
fn derived(target: u128, key: u128, fingerprint: Uuid) -> OwnedInvocationId {
    request_key(key).finalize(agent(target), AgentFingerprint(fingerprint), METHOD)
}

/// A `get-by-id` of `target` whose `End` records `fingerprint`.
fn get_by_id(start_index: u64, end_index: u64, target: u128, fingerprint: Uuid) -> Vec<FakeEntry> {
    vec![
        start(
            start_index,
            GolemRpcWasmRpcGetById::FQFN,
            HostRequest::GolemRpcGetById(HostRequestGolemRpcGetById {
                remote_agent_id: agent(target),
                agent_type_name: AgentTypeName("Worker".to_string()),
            }),
        ),
        end(
            end_index,
            start_index,
            HostResponse::GolemRpcCreated(HostResponseGolemRpcCreated {
                result: Ok((agent(target), AgentFingerprint(fingerprint))),
                agent_type: None,
                target_environment_id: environment(1),
            }),
        ),
    ]
}

/// A `prepare-invocation` of `target` whose `End` records `fingerprint`.
fn prepare(start_index: u64, end_index: u64, target: u128, fingerprint: Uuid) -> Vec<FakeEntry> {
    vec![
        start(
            start_index,
            GolemRpcWasmRpcPrepareInvocation::FQFN,
            HostRequest::GolemRpcPrepareInvocation(HostRequestGolemRpcPrepareInvocation {
                invocation_start_index: OplogIndex::from_u64(1),
                remote_agent_id: agent(target),
                method_name: METHOD.into(),
                request_key: request_key(0x99),
            }),
        ),
        end(
            end_index,
            start_index,
            HostResponse::GolemRpcPrepareInvocation(HostResponseGolemRpcPrepareInvocation {
                result: Ok(AgentFingerprint(fingerprint)),
            }),
        ),
    ]
}

/// An `upsert` of `target` whose `End` records the environment and no fingerprint.
fn upsert(start_index: u64, end_index: u64, target: u128, env: EnvironmentId) -> Vec<FakeEntry> {
    vec![
        start(
            start_index,
            GolemRpcWasmRpcUpsert::FQFN,
            HostRequest::GolemRpcCreate(HostRequestGolemRpcCreate {
                remote_agent_id: agent(target),
            }),
        ),
        end(
            end_index,
            start_index,
            HostResponse::GolemRpcCreate(HostResponseGolemRpcCreate {
                result: Ok(AgentFingerprint(Uuid::nil())),
                target_environment_id: env,
            }),
        ),
    ]
}

fn fork_worker(index: u64, source: u128, target: u128) -> FakeEntry {
    start(
        index,
        GolemApiForkWorker::FQFN,
        HostRequest::GolemApiForkAgent(HostRequestGolemApiForkAgent {
            source_agent_id: agent(source),
            target_agent_id: agent(target),
            oplog_index_cut_off: OplogIndex::from_u64(1),
        }),
    )
}

fn accepted(start_index: u64, end_index: u64, id: OwnedInvocationId) -> FakeEntry {
    end(
        end_index,
        start_index,
        HostResponse::GolemRpcInvocationAccepted(HostResponseGolemRpcInvocationAccepted {
            result: Ok(id),
        }),
    )
}

fn started(index: u64, invocation_id: InvocationId) -> FakeEntry {
    full(
        index,
        PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
            timestamp: Timestamp::from(0),
            invocation_id,
            invocation: PublicAgentInvocation::AgentMethodInvocation(
                AgentMethodInvocationParameters {
                    invocation_id,
                    method_name: METHOD.into(),
                    function_input: "input".to_string().into_typed_schema_value().unwrap(),
                    trace_id: golem_common::model::invocation_context::TraceId::generate(),
                    trace_states: vec![],
                    invocation_context: vec![],
                    caller: PublicCaller {
                        original: PublicPrincipal::Anonymous(Empty {}),
                        immediate: PublicPrincipal::Anonymous(Empty {}),
                        tokens: vec![],
                    },
                },
            ),
            wallet_pin: golem_common::model::card::PublicInvocationWalletPin {
                wallet_token: golem_common::model::card::WalletVersionToken {
                    wallet_id_hash: [0; 32],
                    generation: 1,
                },
                scope_card_id: None,
            },
        }),
    )
}

fn key() -> &'static TokenKey {
    Box::leak(Box::new(TokenKey::from_bytes([7; 32])))
}

fn options() -> OplogExportOptions {
    OplogExportOptions {
        keep: KeepFlags::default(),
        max_entry_bytes: MAX,
        from: None,
        query: None,
        page_size: 2,
        cli_version: "test".to_string(),
        generated_at: "2026-01-01T00:00:00Z".to_string(),
    }
}

fn follow(depth: u32) -> FollowOptions {
    FollowOptions {
        depth,
        max_agents: DEFAULT_MAX_AGENTS,
    }
}

fn settled(index: u64, invocation_id: InvocationId) -> FakeEntry {
    full(
        index,
        PublicOplogEntry::AgentInvocationSettled(AgentInvocationSettledParams {
            timestamp: Timestamp::from(0),
            invocation_id,
            consumed_fuel: 0,
        }),
    )
}

fn finished(index: u64, invocation_id: InvocationId) -> FakeEntry {
    full(
        index,
        PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
            timestamp: Timestamp::from(0),
            invocation_id,
            result: PublicAgentInvocationResult::AgentMethod(AgentInvocationOutputParameters {
                output: "output".to_string().into_typed_schema_value().unwrap(),
            }),
            method_name: Some(METHOD.into()),
            consumed_fuel: 0,
            component_revision: ComponentRevision::new(REVISION).unwrap(),
            awaits_settlement: false,
        }),
    )
}

/// One invocation of `target` for the call with the request key `key`, at its current
/// fingerprint: its start at `index`, a log entry and its settlement.
fn invocation(index: u64, target: u128, key: u128) -> Vec<FakeEntry> {
    let id = derived(target, key, instance(target)).id();
    vec![
        started(index, id),
        log(index + 1, "inside"),
        settled(index + 2, id),
    ]
}

fn set_create(graph: &Graph, n: u128, change: impl FnOnce(&mut CreateParams)) {
    graph.set(n, |a| match &mut a.entries[0].entry.entry {
        PublicOplogEntry::Create(create) => change(create),
        other => panic!("not a Create: {other:?}"),
    });
}

/// An invocation start of `invocation_id` whose immediate caller is the agent `caller`.
fn started_by(index: u64, invocation_id: InvocationId, caller: u128) -> FakeEntry {
    let mut fake = started(index, invocation_id);
    let PublicOplogEntry::AgentInvocationStarted(params) = &mut fake.entry.entry else {
        unreachable!()
    };
    let PublicAgentInvocation::AgentMethodInvocation(invocation) = &mut params.invocation else {
        unreachable!()
    };
    invocation.caller.immediate = PublicPrincipal::Agent(PublicAgentPrincipal {
        pair: Pair::new("golem", "agent"),
        agent_id: agent(caller),
        agent_type: "Worker".to_string(),
        environment_id: environment(1),
    });
    fake
}

fn trigger(index: u64, target: u128, key: u128) -> FakeEntry {
    start(
        index,
        GolemRpcWasmRpcTrigger::FQFN,
        invoke_request(target, key),
    )
}

fn schedule(index: u64, target: u128, key: u128) -> FakeEntry {
    start(
        index,
        GolemRpcWasmRpcSchedule::FQFN,
        HostRequest::GolemRpcScheduledInvocation(HostRequestGolemRpcScheduledInvocation {
            remote_agent_id: agent(target),
            request_key: request_key(key),
            method_name: METHOD.into(),
            input: SchemaValue::String("input".into()),
            datetime: SerializableDateTime {
                seconds: 1_800_000_000,
                nanoseconds: 0,
            },
            remote_agent_type: None,
            remote_agent_parameters: None,
        }),
    )
}

fn not_accepted(start_index: u64, end_index: u64) -> FakeEntry {
    end(
        end_index,
        start_index,
        HostResponse::GolemRpcInvocationAccepted(HostResponseGolemRpcInvocationAccepted {
            result: Err(SerializableRpcError::NotFound {
                details: "gone".into(),
            }),
        }),
    )
}

/// The fingerprint of an earlier incarnation of an agent.
fn earlier(n: u128) -> Uuid {
    Uuid::from_u128(0xD000 + n)
}

#[derive(Debug, Clone)]
enum Document {
    Header(OplogExportHeader),
    Agent(ReportAgentDocument),
    Link(ReportLink),
    Entry(Box<ReportEntry>),
    Coverage(OplogExportCoverage),
}

struct Sink {
    log: Log,
    documents: Vec<Document>,
}

impl Sink {
    fn push(&mut self, document: Document) -> anyhow::Result<()> {
        self.log.lock().unwrap().push(Event::Sink);
        self.documents.push(document);
        Ok(())
    }
}

impl OplogExportSink for Sink {
    fn header(&mut self, header: &OplogExportHeader) -> anyhow::Result<()> {
        self.push(Document::Header(header.clone()))
    }

    fn agent(&mut self, agent: &ReportAgentDocument) -> anyhow::Result<()> {
        self.push(Document::Agent(agent.clone()))
    }

    fn link(&mut self, link: &ReportLink) -> anyhow::Result<()> {
        self.push(Document::Link(link.clone()))
    }

    fn entry(&mut self, entry: &ReportEntry) -> anyhow::Result<()> {
        self.push(Document::Entry(Box::new(entry.clone())))
    }

    fn coverage(&mut self, coverage: &OplogExportCoverage) -> anyhow::Result<()> {
        self.push(Document::Coverage(coverage.clone()))
    }
}

struct Output {
    result: anyhow::Result<()>,
    documents: Vec<Document>,
}

/// The number of the test agent `agent_id`.
fn number(agent_id: AgentId) -> String {
    (0..100)
        .find(|n| agent(*n) == agent_id)
        .map_or_else(|| agent_id.to_string(), |n| n.to_string())
}

fn json_name(value: &impl serde::Serialize) -> String {
    serde_json::to_value(value)
        .unwrap()
        .as_str()
        .unwrap()
        .to_string()
}

impl Output {
    fn ok(self) -> Self {
        if let Err(error) = &self.result {
            panic!("the export failed: {error:#}");
        }
        self
    }

    fn error(&self) -> &OplogExportError {
        self.result
            .as_ref()
            .unwrap_err()
            .downcast_ref::<OplogExportError>()
            .expect("an OplogExportError")
    }

    fn header(&self) -> &OplogExportHeader {
        match &self.documents[0] {
            Document::Header(header) => header,
            other => panic!("not a header: {other:?}"),
        }
    }

    /// Every document in one line: `agent <n> d<depth> [from <n>#<index>]`, the index of an
    /// entry, `link <index> <kind> <target> [<notExported>] [paired <index> | <notPaired>]`.
    fn sequence(&self) -> Vec<String> {
        self.documents
            .iter()
            .map(|document| match document {
                Document::Header(_) => "header".to_string(),
                Document::Agent(agent) => {
                    let mut line =
                        format!("agent {} d{}", number(agent.agent.agent_id), agent.depth);
                    if let Some(call) = agent.call {
                        line.push_str(&format!(
                            " from {}#{}",
                            number(call.caller_agent_id),
                            call.caller_index
                        ));
                    }
                    line
                }
                Document::Link(link) => {
                    let mut line = format!(
                        "link {} {} {}",
                        link.oplog_index,
                        json_name(&link.kind),
                        number(link.target)
                    );
                    if let Some(reason) = link.not_exported {
                        line.push_str(&format!(" {}", json_name(&reason)));
                    }
                    match link.pairing {
                        Some(Pairing::Paired { callee_index }) => {
                            line.push_str(&format!(" paired {callee_index}"));
                        }
                        Some(Pairing::NotPaired { reason }) => {
                            line.push_str(&format!(" {}", json_name(&reason)));
                        }
                        None => {}
                    }
                    line
                }
                Document::Entry(entry) => entry.index.to_string(),
                Document::Coverage(_) => "coverage".to_string(),
            })
            .collect()
    }

    /// The link documents in one line each, as [`Self::sequence`] writes them.
    fn links(&self) -> Vec<String> {
        self.sequence()
            .into_iter()
            .filter(|line| line.starts_with("link "))
            .collect()
    }

    /// The entry with `index` after an agent document of `n`.
    fn entry(&self, n: u128, index: u64) -> &ReportEntry {
        let mut owner = None;
        for document in &self.documents {
            match document {
                Document::Agent(document) => owner = Some(document.agent.agent_id),
                Document::Entry(entry) if owner == Some(agent(n)) && entry.index == index => {
                    return entry;
                }
                _ => {}
            }
        }
        panic!("no entry {index} of {n}")
    }

    fn coverage(&self) -> &OplogExportCoverage {
        match self.documents.last() {
            Some(Document::Coverage(coverage)) => coverage,
            other => panic!("not a coverage: {other:?}"),
        }
    }

    fn graph(&self) -> &GraphCoverage {
        self.coverage().graph.as_deref().expect("graph coverage")
    }

    fn text(&self) -> String {
        self.documents
            .iter()
            .map(|document| match document {
                Document::Header(d) => serde_json::to_string(d),
                Document::Agent(d) => serde_json::to_string(d),
                Document::Link(d) => serde_json::to_string(d),
                Document::Entry(d) => serde_json::to_string(d),
                Document::Coverage(d) => serde_json::to_string(d),
            })
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join("\n")
    }
}

async fn run_with(
    graph: &Graph,
    mode: ExportMode<'static>,
    options: OplogExportOptions,
    follow: FollowOptions,
) -> Output {
    let mut sink = Sink {
        log: graph.log.clone(),
        documents: vec![],
    };
    let environment_id = graph.agents.lock().unwrap()[&agent(ROOT)].environment;
    let result = export_graph(
        graph,
        environment_id,
        agent(ROOT),
        mode,
        options,
        follow,
        &mut sink,
    )
    .await;
    Output {
        result,
        documents: sink.documents,
    }
}

async fn run(graph: &Graph, follow: FollowOptions) -> Output {
    run_with(graph, ExportMode::Tokens(key()), options(), follow).await
}

fn strings(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| line.to_string()).collect()
}

#[test]
async fn a_followed_call_shows_only_the_callee_invocation_nested_at_the_call() {
    let graph = Graph::default();
    let mut root = prepare(2, 3, 1, instance(1));
    root.extend([invoke(4, 1, 0x10), log(5, "after")]);
    graph.add(ROOT, root);
    let called = derived(1, 0x10, instance(1)).id();
    let other = derived(1, 0x99, instance(1)).id();
    graph.add(
        1,
        vec![
            log(2, "before"),
            started(3, other),
            settled(4, other),
            started(5, called),
            log(6, "inside"),
            awaiting_settlement(finished(7, called)),
            log(8, "drain"),
            settled(9, called),
            log(10, "later"),
        ],
    );

    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "1",
            "2",
            "link 2 rpcActivate 1",
            "3",
            "4",
            "link 4 rpcInvoke 1 paired 5",
            "agent 1 d1 from 0#4",
            "5",
            "6",
            "7",
            "8",
            "9",
            "agent 0 d0",
            "5",
            "coverage",
        ])
    );
    assert!(!output.coverage().incomplete);
    assert_eq!(
        output.graph().follow_rpc,
        FollowRpcCoverage {
            requested: 1,
            reached: 1
        }
    );
    // Every read of the callee is of the incarnation that the caller recorded.
    let callee_reads = graph.reads_of(1);
    assert!(!callee_reads.is_empty());
    assert!(
        callee_reads
            .iter()
            .all(|event| event.expected() == Some(instance(1)))
    );
}

#[test]
async fn an_invocation_that_does_not_settle_ends_at_its_terminal_entry() {
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10)]);
    let called = derived(1, 0x10, instance(1)).id();
    let next = derived(1, 0x11, instance(1)).id();
    graph.add(
        1,
        vec![
            started(2, called),
            log(3, "inside"),
            finished(4, called),
            started(5, next),
            settled(6, next),
        ],
    );

    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "1",
            "2",
            "link 2 rpcInvoke 1 paired 2",
            "agent 1 d1 from 0#2",
            "2",
            "3",
            "4",
            "agent 0 d0",
            "coverage",
        ])
    );
}

#[test]
async fn a_call_of_a_callee_nests_one_level_deeper_up_to_the_depth() {
    let build = || {
        let graph = Graph::default();
        graph.add(ROOT, vec![invoke(2, 1, 0x10), log(3, "root")]);
        let a = derived(1, 0x10, instance(1)).id();
        graph.add(1, vec![started(2, a), invoke(3, 2, 0x20), settled(4, a)]);
        graph.add(2, invocation(2, 2, 0x20));
        graph
    };

    let output = run(&build(), follow(2)).await.ok();
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "1",
            "2",
            "link 2 rpcInvoke 1 paired 2",
            "agent 1 d1 from 0#2",
            "2",
            "3",
            "link 3 rpcInvoke 2 paired 2",
            "agent 2 d2 from 1#3",
            "2",
            "3",
            "4",
            "agent 1 d1 from 0#2",
            "4",
            "agent 0 d0",
            "3",
            "coverage",
        ])
    );
    assert_eq!(output.graph().follow_rpc.reached, 2);

    // At depth 1 the call of the callee is cut at the call, which is no gap in what the user
    // asked for.
    let graph = build();
    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(
        output.links(),
        strings(&[
            "link 2 rpcInvoke 1 paired 2",
            "link 3 rpcInvoke 2 depth notExported",
        ])
    );
    assert!(graph.reads_of(2).is_empty());
    assert!(!output.coverage().incomplete);
    assert_eq!(output.graph().not_exported.discovered, 1);

    // Depth 0 shows the calls of the root and follows none.
    let graph = build();
    let output = run(&graph, follow(0)).await.ok();
    assert_eq!(
        output.links(),
        strings(&["link 2 rpcInvoke 1 depth notExported"])
    );
    assert!(graph.reads_of(1).is_empty());
}

#[test]
async fn two_calls_of_one_agent_show_two_invocations() {
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10), invoke(3, 1, 0x11)]);
    let mut callee = invocation(2, 1, 0x10);
    callee.extend(invocation(5, 1, 0x11));
    graph.add(1, callee);

    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "1",
            "2",
            "link 2 rpcInvoke 1 paired 2",
            "agent 1 d1 from 0#2",
            "2",
            "3",
            "4",
            "agent 0 d0",
            "3",
            "link 3 rpcInvoke 1 paired 5",
            "agent 1 d1 from 0#3",
            "5",
            "6",
            "7",
            "agent 0 d0",
            "coverage",
        ])
    );
}

#[test]
async fn the_agent_limit_counts_agents_and_cuts_at_the_call() {
    let graph = Graph::default();
    graph.add(
        ROOT,
        vec![invoke(2, 1, 0x10), invoke(3, 2, 0x20), invoke(4, 1, 0x11)],
    );
    let mut first = invocation(2, 1, 0x10);
    first.extend(invocation(5, 1, 0x11));
    graph.add(1, first);
    graph.add(2, invocation(2, 2, 0x20));

    let output = run(
        &graph,
        FollowOptions {
            depth: 1,
            max_agents: 2,
        },
    )
    .await
    .ok();
    assert_eq!(
        output.links(),
        strings(&[
            "link 2 rpcInvoke 1 paired 2",
            "link 3 rpcInvoke 2 limit notExported",
            // Agent 1 is in the report already, so its second invocation needs no place.
            "link 4 rpcInvoke 1 paired 5",
        ])
    );
    assert!(graph.reads_of(2).is_empty());
    assert!(output.coverage().incomplete);
}

#[test]
async fn a_cut_callee_continues_the_walk_and_makes_the_report_incomplete() {
    let graph = Graph::default();
    graph.add(
        ROOT,
        vec![
            invoke(2, 1, 0x10),
            invoke(3, 2, 0x20),
            invoke(4, 3, 0x30),
            invoke(5, 4, 0x40),
            log(6, "after"),
        ],
    );
    graph.add(1, invocation(2, 1, 0x10));
    graph.set(1, |a| a.status = Some(403));
    // Agent 2 does not exist.
    graph.add(3, invocation(2, 3, 0x30));
    graph.set(3, |a| a.entries[0].omitted_size = Some(MAX + 1));
    graph.add(4, invocation(2, 4, 0x40));

    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "1",
            "2",
            "link 2 rpcInvoke 1 unavailable notExported",
            "3",
            "link 3 rpcInvoke 2 unavailable notExported",
            "4",
            "link 4 rpcInvoke 3 tooLarge notExported",
            "5",
            "link 5 rpcInvoke 4 paired 2",
            "agent 4 d1 from 0#5",
            "2",
            "3",
            "4",
            "agent 0 d0",
            "6",
            "coverage",
        ])
    );
    assert!(output.coverage().incomplete);
    assert_eq!(output.graph().not_exported.discovered, 3);
    // A refused read needs no confirmation read without a recorded fingerprint.
    assert_eq!(graph.reads_of(1).len(), 1);
}

/// The graph of a root with two followed calls, whose second callee is `1`.
fn two_callees(failing_status: Option<u16>) -> Graph {
    let graph = Graph::default();
    graph.add(
        ROOT,
        vec![invoke(2, 1, 0x10), invoke(3, 2, 0x20), log(4, "after")],
    );
    graph.add(1, invocation(2, 1, 0x10));
    graph.set(1, |a| a.status = failing_status);
    graph.add(2, invocation(2, 2, 0x20));
    graph
}

async fn export_page(graph: &Graph, path: &std::path::Path) -> anyhow::Result<(usize, usize)> {
    use crate::command_handler::agent::oplog_export::{
        CliGraphSink, GraphPrint, export_graph_page,
    };
    let environment_id = graph.agents.lock().unwrap()[&agent(ROOT)].environment;
    let mut sink = CliGraphSink::new(GraphPrint::Nothing, true);
    export_graph_page(
        graph,
        environment_id,
        agent(ROOT),
        ExportMode::Tokens(key()),
        options(),
        follow(1),
        &mut sink,
        Some(path),
    )
    .await
}

#[test]
async fn failed_graph_export_leaves_html_file_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph.html");
    std::fs::write(&path, b"OLD").unwrap();
    let error = export_page(&two_callees(Some(500)), &path)
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<OplogExportError>(),
        Some(&OplogExportError::GraphReadsFailed { count: 1 })
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"OLD");
    let files: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(files, vec!["graph.html"]);

    let (agents, entries) = export_page(&two_callees(None), &path).await.unwrap();
    let html = std::fs::read_to_string(&path).unwrap();
    assert!(html.contains(r#""agents":[{"agent":{"agent":{"agentId":""#));
    assert_eq!(agents, 3);
    assert!(entries > 3, "{entries}");
}

#[test]
async fn an_unexpected_read_failure_fails_after_the_coverage() {
    let graph = Graph::default();
    graph.add(
        ROOT,
        vec![invoke(2, 1, 0x10), invoke(3, 2, 0x20), log(4, "after")],
    );
    graph.add(1, invocation(2, 1, 0x10));
    graph.set(1, |a| a.status = Some(500));
    graph.add(2, invocation(2, 2, 0x20));

    let output = run(&graph, follow(1)).await;
    assert_eq!(
        output.error(),
        &OplogExportError::GraphReadsFailed { count: 1 }
    );
    assert_eq!(
        output.links(),
        strings(&[
            "link 2 rpcInvoke 1 readFailed notExported",
            "link 3 rpcInvoke 2 paired 2",
        ])
    );
    assert_eq!(output.sequence().last().unwrap(), "coverage");
    assert!(output.coverage().incomplete);
    assert_eq!(output.entry(ROOT, 4).index, 4);
}

#[test]
async fn a_failed_later_read_of_the_root_keeps_its_entries_and_ends_the_walk() {
    for (status, reason) in [
        (404, TruncationReason::Unavailable),
        (500, TruncationReason::ReadFailed),
    ] {
        let graph = Graph::default();
        graph.add(ROOT, (2..=6).map(|i| log(i, "a")).collect());
        // The pin and the first page succeed.
        graph.set(ROOT, |a| a.fail_from = Some((2, status)));

        let output = run(&graph, follow(1)).await;
        assert_eq!(
            output.sequence(),
            strings(&["header", "agent 0 d0", "1", "2", "coverage"]),
            "{status}"
        );
        assert_eq!(
            output.graph().truncated_agents.shown,
            vec![TruncatedAgent {
                agent_id: agent(ROOT),
                last_exported_index: Some(2),
                reason,
            }]
        );
        assert!(output.coverage().incomplete);
        assert_eq!(output.result.is_err(), status == 500, "{status}");
    }
}

#[test]
async fn a_root_that_changes_during_the_export_is_truncated() {
    let graph = Graph::default();
    graph.add(ROOT, (2..=6).map(|i| log(i, "a")).collect());
    graph.set(ROOT, |a| a.recreated = Some((2, earlier(ROOT))));

    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(
        output.graph().truncated_agents.shown,
        vec![TruncatedAgent {
            agent_id: agent(ROOT),
            last_exported_index: Some(2),
            reason: TruncationReason::Changed,
        }]
    );
}

#[test]
async fn a_failed_read_of_a_callee_truncates_only_its_invocation() {
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10), log(3, "after")]);
    let called = derived(1, 0x10, instance(1)).id();
    graph.add(
        1,
        vec![
            started(2, called),
            log(3, "a"),
            log(4, "b"),
            log(5, "c"),
            settled(6, called),
        ],
    );
    // The pin, the search for the start and the first page of the invocation succeed.
    graph.set(1, |a| a.fail_from = Some((3, 500)));

    let output = run(&graph, follow(1)).await;
    assert_eq!(
        output.error(),
        &OplogExportError::GraphReadsFailed { count: 1 }
    );
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "1",
            "2",
            "link 2 rpcInvoke 1 paired 2",
            "agent 1 d1 from 0#2",
            "2",
            "3",
            "agent 0 d0",
            "3",
            "coverage",
        ])
    );
    assert_eq!(
        output.graph().truncated_agents.shown,
        vec![TruncatedAgent {
            agent_id: agent(1),
            last_exported_index: Some(3),
            reason: TruncationReason::ReadFailed,
        }]
    );
}

#[test]
async fn each_call_is_paired_with_the_fingerprint_recorded_before_it() {
    let graph = Graph::default();
    // The first call reached an earlier incarnation of the callee, the second the current one.
    let mut root = prepare(2, 3, 1, earlier(1));
    root.push(invoke(4, 1, 0x10));
    root.extend(prepare(5, 6, 1, instance(1)));
    root.push(invoke(7, 1, 0x11));
    graph.add(ROOT, root);
    graph.add(1, invocation(2, 1, 0x11));

    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(
        output.links(),
        strings(&[
            "link 2 rpcActivate 1",
            "link 4 rpcInvoke 1 replaced notExported",
            "link 5 rpcActivate 1",
            "link 7 rpcInvoke 1 paired 2",
        ])
    );
    assert!(output.coverage().incomplete);
    // The pin of the first call sends the earlier fingerprint, and one confirmation read tells
    // the replacement.
    let reads = graph.reads_of(1);
    assert_eq!(reads[0].expected(), Some(earlier(1)));
    assert!(reads[1].is_plain_create_read());
}

#[test]
async fn a_trigger_accepted_by_an_earlier_incarnation_is_replaced() {
    let graph = Graph::default();
    graph.add(
        ROOT,
        vec![
            trigger(2, 1, 0x10),
            accepted(2, 3, derived(1, 0x10, earlier(1))),
        ],
    );
    graph.add(1, invocation(2, 1, 0x10));

    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(
        output.links(),
        strings(&["link 2 rpcInvoke 1 replaced notExported"])
    );
}

#[test]
async fn a_missing_callee_invocation_is_no_match_only_for_a_known_incarnation() {
    // Without a recorded fingerprint the callee can be a later incarnation.
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10)]);
    graph.add(1, vec![log(2, "a")]);
    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(output.links(), strings(&["link 2 rpcInvoke 1 incomplete"]));
    assert!(output.coverage().incomplete);

    let graph = Graph::default();
    let mut root = prepare(2, 3, 1, instance(1));
    root.push(invoke(4, 1, 0x10));
    graph.add(ROOT, root);
    graph.add(1, vec![log(2, "a")]);
    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(
        output.links(),
        strings(&["link 2 rpcActivate 1", "link 4 rpcInvoke 1 noMatch"])
    );
    assert!(!output.coverage().incomplete);
    assert_eq!(output.graph().not_paired.discovered, 1);
}

#[test]
async fn an_omitted_start_of_the_callee_invocation_is_incomplete() {
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10)]);
    let mut callee = invocation(2, 1, 0x10);
    callee[0].omitted_size = Some(MAX + 1);
    graph.add(1, callee);

    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(output.links(), strings(&["link 2 rpcInvoke 1 incomplete"]));
}

#[test]
async fn triggers_and_schedules_are_followed_at_their_end() {
    let graph = Graph::default();
    graph.add(
        ROOT,
        vec![
            trigger(2, 1, 0x10),
            log(3, "between"),
            accepted(2, 4, derived(1, 0x10, instance(1))),
            schedule(5, 2, 0x20),
            accepted(5, 6, derived(2, 0x20, instance(2))),
            trigger(7, 1, 0x11),
            not_accepted(7, 8),
            // The End of this trigger is not recorded yet.
            trigger(9, 1, 0x12),
            log(10, "last"),
        ],
    );
    graph.add(1, invocation(2, 1, 0x10));
    graph.add(2, invocation(2, 2, 0x20));

    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "1",
            "2",
            "3",
            "4",
            "link 2 rpcInvoke 1 paired 2",
            "agent 1 d1 from 0#2",
            "2",
            "3",
            "4",
            "agent 0 d0",
            "5",
            "6",
            "link 5 rpcScheduled 2 paired 2",
            "agent 2 d1 from 0#5",
            "2",
            "3",
            "4",
            "agent 0 d0",
            "7",
            "8",
            "link 7 rpcInvoke 1 noMatch",
            "9",
            "10",
            "link 9 rpcInvoke 1 incomplete",
            "coverage",
        ])
    );
    assert!(output.coverage().incomplete);
}

#[test]
async fn a_selected_end_reads_its_start_to_follow_the_call() {
    let graph = Graph::default();
    graph.add(
        ROOT,
        vec![
            trigger(2, 1, 0x10),
            log(3, "x"),
            accepted(2, 4, derived(1, 0x10, instance(1))),
        ],
    );
    graph.add(1, invocation(2, 1, 0x10));

    let output = run_with(
        &graph,
        ExportMode::Tokens(key()),
        OplogExportOptions {
            query: Some("4".to_string()),
            ..options()
        },
        follow(1),
    )
    .await
    .ok();
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "4",
            "link 2 rpcInvoke 1 paired 2",
            "agent 1 d1 from 0#2",
            "2",
            "3",
            "4",
            "agent 0 d0",
            "coverage",
        ])
    );
}

#[test]
async fn a_callee_is_read_in_the_environment_recorded_before_the_call() {
    let graph = Graph::default();
    let mut root = upsert(2, 3, 1, environment(2));
    root.push(invoke(4, 1, 0x10));
    graph.add(ROOT, root);
    graph.add_in(1, environment(2), invocation(2, 1, 0x10));
    // Agent 2 is in the root's environment, and no entry records another one.
    graph.add(2, invocation(2, 2, 0x20));
    graph.set(ROOT, |a| a.entries.push(invoke(5, 2, 0x20)));

    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(
        output.links(),
        strings(&[
            "link 2 rpcCreate 1",
            "link 4 rpcInvoke 1 paired 2",
            "link 5 rpcInvoke 2 paired 2",
        ])
    );
    assert!(graph.reads_of(1).iter().all(|event| matches!(
        event,
        Event::Page { environment: read_in, .. } | Event::Entry { environment: read_in, .. }
            if *read_in == environment(2)
    )));
}

#[test]
async fn only_calls_are_followed_and_parents_are_shown_unfollowed() {
    let graph = Graph::default();
    let called = derived(1, 0x10, instance(1)).id();
    let mut root = vec![invoke(2, 1, 0x10)];
    root.extend(upsert(3, 4, 2, environment(1)));
    root.extend(get_by_id(5, 6, 3, instance(3)));
    root.push(fork_worker(7, ROOT, 4));
    graph.add(ROOT, root);
    set_create(&graph, ROOT, |create| create.parent = Some(agent(5)));
    graph.add(1, vec![started_by(2, called, ROOT), settled(3, called)]);
    for n in 2..=5 {
        graph.add(n, vec![]);
    }

    let output = run(&graph, follow(3)).await.ok();
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "1",
            "link 1 parent 5 notFollowed",
            "2",
            "link 2 rpcInvoke 1 paired 2",
            "agent 1 d1 from 0#2",
            "2",
            // The callee's caller is where the walk came from.
            "link 2 parent 0 notFollowed",
            "3",
            "agent 0 d0",
            "3",
            "link 3 rpcCreate 2",
            "4",
            "5",
            "link 5 rpcActivate 3",
            "6",
            "7",
            "link 7 fork 0",
            "link 7 fork 4",
            "coverage",
        ])
    );
    for n in 2..=5 {
        assert!(graph.reads_of(n).is_empty(), "{n}");
    }
    assert!(!output.coverage().incomplete);
}

#[test]
async fn create_and_fork_name_their_target_in_the_end() {
    let graph = Graph::default();
    graph.add(
        ROOT,
        vec![
            start(
                2,
                GolemRpcWasmRpcCreate::FQFN,
                HostRequest::NoInput(HostRequestNoInput {}),
            ),
            end(
                3,
                2,
                HostResponse::GolemRpcCreated(HostResponseGolemRpcCreated {
                    result: Ok((agent(1), AgentFingerprint(instance(1)))),
                    agent_type: None,
                    target_environment_id: environment(2),
                }),
            ),
            start(
                4,
                GolemApiFork::FQFN,
                HostRequest::NoInput(HostRequestNoInput {}),
            ),
            end(
                5,
                4,
                HostResponse::GolemApiFork(HostResponseGolemApiFork {
                    forked_agent_id: Some(agent(2)),
                    result: Ok(ForkResult::Original),
                }),
            ),
            invoke(6, 1, 0x10),
        ],
    );
    graph.add_in(1, environment(2), invocation(2, 1, 0x10));

    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(
        output.links(),
        strings(&[
            "link 3 rpcCreate 1",
            "link 5 fork 2",
            "link 6 rpcInvoke 1 paired 2",
        ])
    );
    // The create recorded the environment and the fingerprint of the callee.
    assert_eq!(graph.reads_of(1)[0].expected(), Some(instance(1)));
}

#[test]
async fn an_entry_that_can_hold_a_link_and_stays_omitted_makes_the_links_unknown() {
    let graph = Graph::default();
    graph.add(
        ROOT,
        vec![omitted(invoke(2, 1, 0x10), MAX + 1), log(3, "a")],
    );
    graph.add(1, invocation(2, 1, 0x10));

    let output = run(&graph, follow(1)).await.ok();
    assert!(output.links().is_empty());
    let unknown: Vec<_> = output
        .graph()
        .links_unknown
        .shown
        .iter()
        .map(|unknown| (unknown.agent_id, unknown.index, unknown.kind.clone()))
        .collect();
    assert_eq!(unknown, vec![(agent(ROOT), 2, "Start".to_string())]);
    assert!(output.coverage().incomplete);
    assert!(graph.reads_of(1).is_empty());
}

#[test]
async fn the_documents_stream_before_the_walk_reads_the_callee() {
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10), log(3, "after")]);
    graph.add(1, invocation(2, 1, 0x10));

    run(&graph, follow(1)).await.ok();
    let events = graph.events();
    let first_callee_read = events
        .iter()
        .position(|event| event.agent() == Some(agent(1)))
        .unwrap();
    // The header, the agent document and the entries 1 and 2 of the root.
    let sinks_before = events[..first_callee_read]
        .iter()
        .filter(|event| **event == Event::Sink)
        .count();
    assert_eq!(sinks_before, 4);
}

#[test]
async fn a_callee_has_the_tokens_of_the_root() {
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10), log(3, "same value")]);
    graph.add(1, invocation(2, 1, 0x10));
    graph.set(1, |a| a.entries[2] = log(3, "same value"));

    let output = run(&graph, follow(1)).await.ok();
    let root_body = serde_json::to_value(&output.entry(ROOT, 3).body).unwrap();
    let callee_body = serde_json::to_value(&output.entry(1, 3).body).unwrap();
    assert_eq!(root_body, callee_body);
    assert!(!output.text().contains("same value"));
}

fn has_token_key(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => map
            .iter()
            .any(|(key, value)| key == "token" || key.ends_with("Token") || has_token_key(value)),
        serde_json::Value::Array(items) => items.iter().any(has_token_key),
        _ => false,
    }
}

#[test]
async fn a_raw_graph_export_differs_from_the_token_export_only_in_values() {
    let build = || {
        let graph = Graph::default();
        graph.add(ROOT, vec![invoke(2, 1, 0x10), log(3, "raw value")]);
        graph.add(1, invocation(2, 1, 0x10));
        graph
    };
    let tokens = run(&build(), follow(1)).await.ok();
    let raw = run_with(&build(), ExportMode::Raw, options(), follow(1))
        .await
        .ok();
    assert!(!raw.header().obfuscate);
    assert!(tokens.header().obfuscate);
    assert_eq!(raw.sequence(), tokens.sequence());
    assert_eq!(raw.coverage(), tokens.coverage());
    assert!(raw.text().contains("raw value"));
    for document in &raw.documents {
        if let Document::Entry(entry) = document {
            let json = serde_json::to_value(entry).unwrap();
            assert!(!has_token_key(&json), "{json}");
        }
    }
}

#[test]
async fn no_graph_document_holds_a_fingerprint_or_an_environment() {
    for mode in [ExportMode::Raw, ExportMode::Tokens(key())] {
        let graph = Graph::default();
        let mut root = get_by_id(2, 3, 1, instance(1));
        root.extend(upsert(4, 5, 1, environment(2)));
        root.extend(get_by_id(6, 7, 2, instance(42)));
        root.extend([invoke(8, 1, 0x10), invoke(9, 2, 0x20)]);
        graph.add(ROOT, root);
        graph.add_in(1, environment(2), invocation(2, 1, 0x10));
        graph.add(2, vec![]);
        let output = run_with(&graph, mode, options(), follow(1)).await.ok();
        let mut graph_text = String::new();
        for document in &output.documents {
            match document {
                Document::Agent(d) => graph_text.push_str(&serde_json::to_string(d).unwrap()),
                Document::Link(d) => graph_text.push_str(&serde_json::to_string(d).unwrap()),
                _ => {}
            }
        }
        graph_text.push_str(&serde_json::to_string(output.graph()).unwrap());
        assert!(graph_text.contains("paired"), "{graph_text}");
        for forbidden in [
            instance(ROOT),
            instance(1),
            instance(2),
            instance(42),
            environment(1).0,
            environment(2).0,
        ] {
            assert!(
                !graph_text.contains(&forbidden.to_string()),
                "{forbidden} in {graph_text}"
            );
        }
    }
}

#[test]
async fn the_notes_say_why_the_root_has_no_links() {
    let graph = Graph::default();
    graph.add(ROOT, vec![log(2, "a"), invoke(3, 1, 0x10)]);
    graph.add(1, vec![]);

    let note = |output: &Output| output.coverage().notes.clone();
    let whole = Graph::default();
    whole.add(ROOT, vec![log(2, "a")]);
    assert_eq!(
        note(&run(&whole, follow(1)).await.ok()),
        vec![ROOT_WITHOUT_LINKS_NOTE.to_string()]
    );
    assert!(note(&run(&whole, follow(0)).await.ok()).is_empty());
    let filtered = run_with(
        &graph,
        ExportMode::Tokens(key()),
        OplogExportOptions {
            query: Some("2".to_string()),
            ..options()
        },
        follow(1),
    )
    .await
    .ok();
    assert_eq!(note(&filtered), vec![FILTER_WITHOUT_LINKS_NOTE.to_string()]);
    assert!(note(&run(&graph, follow(1)).await.ok()).is_empty());
}

#[test]
async fn a_link_target_that_is_not_an_agent_id_is_no_link() {
    let secret = Uuid::parse_str("019a9e80-1234-7abc-8def-0123456789ab").unwrap();
    assert!(!AgentId(secret).is_issued());
    let graph = Graph::default();
    graph.add(
        ROOT,
        vec![
            start(
                2,
                GolemRpcWasmRpcGetById::FQFN,
                HostRequest::GolemRpcGetById(HostRequestGolemRpcGetById {
                    remote_agent_id: AgentId(secret),
                    agent_type_name: AgentTypeName("Worker".to_string()),
                }),
            ),
            invoke(3, 1, 0x10),
        ],
    );
    graph.add(1, invocation(2, 1, 0x10));

    let output = run(&graph, follow(1)).await.ok();
    assert!(
        !output.text().contains(&secret.to_string()),
        "{}",
        output.text()
    );
    assert_eq!(output.links(), strings(&["link 3 rpcInvoke 1 paired 2"]));
}

fn cancelled(index: u64, start_index: u64) -> FakeEntry {
    full(
        index,
        PublicOplogEntry::Cancelled(CancelledParams {
            timestamp: Timestamp::from(0),
            start_index: OplogIndex::from_u64(start_index),
            partial: None,
            span_finished: None,
        }),
    )
}

#[test]
async fn a_callee_call_uses_the_environment_that_an_earlier_invocation_recorded() {
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10)]);
    let id = derived(1, 0x10, instance(1)).id();
    let mut callee = upsert(2, 3, 2, environment(2));
    callee.extend([started(4, id), invoke(5, 2, 0x20), settled(6, id)]);
    graph.add(1, callee);
    graph.add_in(2, environment(2), invocation(2, 2, 0x20));

    let output = run(&graph, follow(2)).await.ok();
    assert_eq!(
        output.links(),
        strings(&["link 2 rpcInvoke 1 paired 4", "link 5 rpcInvoke 2 paired 2"])
    );
    assert!(!output.coverage().incomplete);
}

#[test]
async fn a_callee_call_uses_the_fingerprint_that_an_earlier_invocation_recorded() {
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10)]);
    let id = derived(1, 0x10, instance(1)).id();
    let mut callee = get_by_id(2, 3, 2, earlier(2));
    callee.extend([started(4, id), invoke(5, 2, 0x20), settled(6, id)]);
    graph.add(1, callee);
    graph.add(2, invocation(2, 2, 0x20));

    let output = run(&graph, follow(2)).await.ok();
    assert_eq!(
        output.links(),
        strings(&[
            "link 2 rpcInvoke 1 paired 4",
            "link 5 rpcInvoke 2 replaced notExported",
        ])
    );
}

#[test]
async fn a_root_call_selected_by_a_query_uses_the_environment_of_an_unselected_entry() {
    let graph = Graph::default();
    let mut root = upsert(2, 3, 1, environment(2));
    root.push(invoke(4, 1, 0x10));
    graph.add(ROOT, root);
    graph.add_in(1, environment(2), invocation(2, 1, 0x10));

    let query = OplogExportOptions {
        query: Some("4".to_string()),
        ..options()
    };
    let output = run_with(&graph, ExportMode::Tokens(key()), query, follow(1))
        .await
        .ok();
    assert_eq!(output.links(), strings(&["link 4 rpcInvoke 1 paired 2"]));
}

#[test]
async fn an_unexpected_hydration_failure_fails_after_the_coverage() {
    let graph = Graph::default();
    let mut failed = omitted(log(2, "hidden"), 10);
    failed.hydration_fails = true;
    graph.add(ROOT, vec![failed, log(3, "after")]);

    let output = run(&graph, follow(1)).await;
    assert_eq!(output.sequence().last().unwrap(), "coverage");
    assert_eq!(output.entry(ROOT, 3).index, 3);
    assert_eq!(
        output.error(),
        &OplogExportError::GraphReadsFailed { count: 1 }
    );
}

#[test]
async fn an_unread_settlement_ends_the_callee_invocation_and_stays_omitted() {
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10), log(3, "after")]);
    let id = derived(1, 0x10, instance(1)).id();
    graph.add(
        1,
        vec![
            started(2, id),
            awaiting_settlement(finished(3, id)),
            log(4, "drain"),
            omitted(settled(5, id), MAX + 1),
            log(6, "later"),
        ],
    );

    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "1",
            "2",
            "link 2 rpcInvoke 1 paired 2",
            "agent 1 d1 from 0#2",
            "2",
            "3",
            "4",
            "5",
            "agent 0 d0",
            "3",
            "coverage",
        ])
    );
    assert!(output.coverage().incomplete);
    assert_eq!(output.coverage().hydration_failures.discovered, 1);
}

#[test]
async fn a_selected_end_follows_its_call_with_the_start_that_rendering_read() {
    let graph = Graph::default();
    graph.add(
        ROOT,
        vec![
            trigger(2, 1, 0x10),
            accepted(2, 3, derived(1, 0x10, instance(1))),
        ],
    );
    graph.add(1, invocation(2, 1, 0x10));

    let query = OplogExportOptions {
        query: Some("3".to_string()),
        ..options()
    };
    let output = run_with(&graph, ExportMode::Tokens(key()), query, follow(1))
        .await
        .ok();
    assert_eq!(output.links(), strings(&["link 2 rpcInvoke 1 paired 2"]));
    let start_reads = graph
        .log
        .lock()
        .unwrap()
        .iter()
        .filter(|event| {
            matches!(
                event,
                Event::Page { agent: a, from: Some(2), query: None, .. } if *a == agent(ROOT)
            )
        })
        .count();
    assert_eq!(start_reads, 1);
}

#[test]
async fn a_callee_without_its_invocation_takes_no_place_of_the_agent_limit() {
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10), invoke(3, 2, 0x20)]);
    graph.add(1, vec![]);
    graph.add(2, invocation(2, 2, 0x20));

    let limit = FollowOptions {
        depth: 1,
        max_agents: 2,
    };
    let output = run(&graph, limit).await.ok();
    assert_eq!(
        output.links(),
        strings(&[
            "link 2 rpcInvoke 1 incomplete",
            "link 3 rpcInvoke 2 paired 2"
        ])
    );
}

#[test]
async fn a_cancelled_trigger_is_incomplete_at_its_cancellation() {
    let graph = Graph::default();
    graph.add(
        ROOT,
        vec![trigger(2, 1, 0x10), cancelled(3, 2), log(4, "after")],
    );
    graph.add(1, invocation(2, 1, 0x10));

    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "1",
            "2",
            "3",
            "link 2 rpcInvoke 1 incomplete",
            "4",
            "coverage",
        ])
    );
}

#[test]
async fn a_fingerprint_in_the_invocation_overrides_only_the_fingerprint_before_it() {
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10)]);
    let id = derived(1, 0x10, instance(1)).id();
    let mut callee = get_by_id(2, 3, 2, earlier(2));
    callee.extend(upsert(4, 5, 2, environment(2)));
    callee.push(started(6, id));
    callee.extend(prepare(7, 8, 2, instance(2)));
    callee.extend([invoke(9, 2, 0x20), settled(10, id)]);
    graph.add(1, callee);
    graph.add_in(2, environment(2), invocation(2, 2, 0x20));

    let output = run(&graph, follow(2)).await.ok();
    assert_eq!(
        output.links(),
        strings(&[
            "link 2 rpcInvoke 1 paired 6",
            "link 7 rpcActivate 2",
            "link 9 rpcInvoke 2 paired 2",
        ])
    );
}

#[test]
async fn an_environment_in_the_invocation_overrides_only_the_environment_before_it() {
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10)]);
    let id = derived(1, 0x10, instance(1)).id();
    let mut callee = get_by_id(2, 3, 2, earlier(2));
    callee.push(started(4, id));
    callee.extend(upsert(5, 6, 2, environment(2)));
    callee.extend([invoke(7, 2, 0x20), settled(8, id)]);
    graph.add(1, callee);
    graph.add_in(2, environment(2), invocation(2, 2, 0x20));

    let output = run(&graph, follow(2)).await.ok();
    assert_eq!(
        output.links(),
        strings(&[
            "link 2 rpcInvoke 1 paired 4",
            "link 5 rpcCreate 2",
            "link 7 rpcInvoke 2 replaced notExported",
        ])
    );
}

#[test]
async fn a_parent_link_records_no_binding_in_any_root_read() {
    let reads = [
        ("whole", None, None),
        ("query", None, Some("7")),
        ("from the upsert", Some(2), None),
        ("from the call", Some(7), None),
    ];
    for (name, from, query) in reads {
        let graph = Graph::default();
        let mut root = upsert(2, 3, 1, environment(2));
        root[1] = omitted(root[1].clone(), MAX + 1);
        let mut called = started_by(4, derived(ROOT, 0x77, instance(ROOT)).id(), 1);
        if let PublicOplogEntry::AgentInvocationStarted(params) = &mut called.entry.entry
            && let PublicAgentInvocation::AgentMethodInvocation(invocation) = &mut params.invocation
            && let PublicPrincipal::Agent(caller) = &mut invocation.caller.immediate
        {
            caller.environment_id = environment(2);
        }
        root.push(called);
        root.extend(prepare(5, 6, 1, instance(1)));
        root.push(invoke(7, 1, 0x10));
        graph.add(ROOT, root);
        graph.add_in(1, environment(2), invocation(2, 1, 0x10));

        let options = OplogExportOptions {
            from,
            query: query.map(str::to_string),
            ..options()
        };
        let output = run_with(&graph, ExportMode::Tokens(key()), options, follow(1))
            .await
            .ok();
        assert_eq!(
            calls(&output),
            strings(&["link 7 rpcInvoke 1 unavailable notExported"]),
            "{name}"
        );
    }
}

#[test]
async fn the_binding_scan_continues_with_the_cursor_of_the_server() {
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10)]);
    let id = derived(1, 0x10, instance(1)).id();
    let mut callee = upsert(2, 3, 2, environment(2));
    callee.extend((4..10).map(|index| log(index, "earlier")));
    callee.extend([started(10, id), invoke(11, 2, 0x20), settled(12, id)]);
    graph.add(1, callee);
    graph.add_in(2, environment(2), invocation(2, 2, 0x20));

    let output = run(&graph, follow(2)).await.ok();
    assert_eq!(
        output.links(),
        strings(&[
            "link 2 rpcInvoke 1 paired 10",
            "link 11 rpcInvoke 2 paired 2"
        ])
    );
    // The pin, the first page of the scan and the first page of the invocation start without a
    // cursor; every other page of the scan continues the cursor.
    let restarts = graph
        .log
        .lock()
        .unwrap()
        .iter()
        .filter(|event| {
            matches!(
                event,
                Event::Page { agent: a, query: None, cursor: None, .. } if *a == agent(1)
            )
        })
        .count();
    assert_eq!(restarts, 3);
}

/// A root in which a trigger of 1 starts after a binding of the current incarnation of 1 and
/// before an older lookup of 1 ends with an earlier incarnation, and whose `End` comes after
/// the `End` of a trigger of 2.
fn overlapping_triggers(graph: &Graph) {
    let mut root = get_by_id(2, 6, 1, earlier(1));
    root.extend(get_by_id(3, 4, 1, instance(1)));
    root.extend([
        trigger(5, 1, 0x10),
        trigger(7, 2, 0x20),
        accepted(7, 8, derived(2, 0x20, instance(2))),
        accepted(5, 9, derived(1, 0x10, instance(1))),
    ]);
    root.sort_by_key(|fake| fake.entry.oplog_index);
    graph.add(ROOT, root);
    graph.add(1, invocation(2, 1, 0x10));
    graph.add(2, invocation(2, 2, 0x20));
}

fn calls(output: &Output) -> Vec<String> {
    output
        .links()
        .into_iter()
        .filter(|link| link.contains("rpcInvoke"))
        .collect()
}

#[test]
async fn each_call_takes_the_binding_before_its_start_in_every_root_read() {
    let reads = [
        ("whole", None, None),
        ("query", None, Some("8,9")),
        ("from the first call", Some(4), None),
        ("from the ends", Some(8), None),
    ];
    for (name, from, query) in reads {
        let graph = Graph::default();
        overlapping_triggers(&graph);
        let options = OplogExportOptions {
            from,
            query: query.map(str::to_string),
            ..options()
        };
        let output = run_with(&graph, ExportMode::Tokens(key()), options, follow(1))
            .await
            .ok();
        assert_eq!(
            calls(&output),
            strings(&["link 7 rpcInvoke 2 paired 2", "link 5 rpcInvoke 1 paired 2"]),
            "{name}"
        );
    }
}

#[test]
async fn a_failed_later_binding_scan_keeps_the_bindings_read_before_it() {
    let graph = Graph::default();
    overlapping_triggers(&graph);
    // The pin, the page of the query and the `Start` of the first `End`, then the scan up to
    // the first call: its third page, at index 5, fails.
    graph.set(ROOT, |a| a.fail_once = Some((5, 500)));
    let query = OplogExportOptions {
        query: Some("8,9".to_string()),
        ..options()
    };
    let output = run_with(&graph, ExportMode::Tokens(key()), query, follow(1)).await;
    assert_eq!(
        calls(&output),
        strings(&[
            "link 7 rpcInvoke 2 incomplete",
            "link 5 rpcInvoke 1 paired 2"
        ])
    );
    assert_eq!(
        output.error(),
        &OplogExportError::GraphReadsFailed { count: 1 }
    );
}

#[test]
fn a_repeated_binding_adds_nothing_to_the_history() {
    let mut history = History::default();
    let current = Recorded {
        fingerprint: Some(AgentFingerprint(instance(1))),
        environment_id: Some(environment(1)),
    };
    for index in 2..1000 {
        history.record(index, agent(1), current.fingerprint, current.environment_id);
    }
    history.record(1000, agent(1), Some(AgentFingerprint(earlier(1))), None);
    assert_eq!(history.0[&agent(1)].len(), 2);
    assert_eq!(history.before(agent(1), 2), Recorded::default());
    assert_eq!(history.before(agent(1), 1000), current);
    assert_eq!(
        history.before(agent(1), 1001),
        Recorded {
            fingerprint: Some(AgentFingerprint(earlier(1))),
            ..current
        }
    );
}

#[test]
async fn a_failed_binding_scan_cuts_only_the_calls_that_need_it() {
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10)]);
    let id = derived(1, 0x10, instance(1)).id();
    let mut callee = vec![started(2, id), invoke(3, 2, 0x20)];
    callee.extend(upsert(4, 5, 3, environment(2)));
    callee.extend(prepare(6, 7, 3, instance(3)));
    callee.extend([invoke(8, 3, 0x30), settled(9, id)]);
    graph.add(1, callee);
    // The pin, the search for the start and the first page of the invocation come before the
    // scan.
    graph.set(1, |a| a.fail_once = Some((3, 500)));
    graph.add_in(3, environment(2), invocation(2, 3, 0x30));

    let output = run(&graph, follow(2)).await;
    assert_eq!(
        output.links(),
        strings(&[
            "link 2 rpcInvoke 1 paired 2",
            "link 3 rpcInvoke 2 incomplete",
            "link 4 rpcCreate 3",
            "link 6 rpcActivate 3",
            "link 8 rpcInvoke 3 paired 2",
        ])
    );
    assert_eq!(
        output.error(),
        &OplogExportError::GraphReadsFailed { count: 1 }
    );
}

/// The terminal `fake`, marked as awaiting an `AgentInvocationSettled` entry.
fn awaiting_settlement(mut fake: FakeEntry) -> FakeEntry {
    match &mut fake.entry.entry {
        PublicOplogEntry::AgentInvocationFinished(finished) => finished.awaits_settlement = true,
        PublicOplogEntry::AgentInvocationFailed(failed) => failed.awaits_settlement = true,
        entry => panic!("not a terminal: {entry:?}"),
    }
    fake
}

fn failed(index: u64, invocation_id: InvocationId, start_index: u64) -> FakeEntry {
    full(
        index,
        PublicOplogEntry::AgentInvocationFailed(AgentInvocationFailedParams {
            timestamp: Timestamp::from(0),
            invocation_id,
            error: "gave up".to_string(),
            start_index: OplogIndex::from_u64(start_index),
            awaits_settlement: false,
        }),
    )
}

#[test]
async fn an_omitted_terminal_without_a_settlement_leaves_the_callee_invocation_open() {
    let id = derived(1, 0x10, instance(1)).id();
    let other = derived(1, 0x99, instance(1)).id();
    // The walk cannot read whether an omitted terminal awaits a settlement, so the background
    // work after it stays in the range whatever the hidden flag says. A full terminal that awaits
    // a settlement leaves the range open too.
    for (terminal, search) in [
        (finished(4, id), "agent-invocation-finished"),
        (failed(4, id, 2), "agent-invocation-failed"),
    ] {
        for (fake, omit) in [
            (omitted(terminal.clone(), MAX + 1), true),
            (
                omitted(awaiting_settlement(terminal.clone()), MAX + 1),
                true,
            ),
            (awaiting_settlement(terminal.clone()), false),
        ] {
            let graph = running_callee(vec![
                fake,
                invoke(5, 2, 0x20),
                omitted(finished(6, other), MAX + 1),
                log(7, "drain"),
            ]);

            let output = run(&graph, follow(2)).await.ok();
            assert_eq!(
                output.sequence(),
                strings(&[
                    "header",
                    "agent 0 d0",
                    "1",
                    "2",
                    "link 2 rpcInvoke 1 paired 2",
                    "agent 1 d1 from 0#2",
                    "2",
                    "3",
                    "4",
                    "5",
                    "link 5 rpcInvoke 2 paired 2",
                    "agent 2 d2 from 1#5",
                    "2",
                    "3",
                    "4",
                    "agent 1 d1 from 0#2",
                    "6",
                    "7",
                    "agent 0 d0",
                    "coverage",
                ])
            );
            assert!(output.graph().truncated_agents.shown.is_empty());
            // The walk knows the terminal of the invocation at #4, so the omitted terminal at #6
            // is another one, and needs no search.
            let expected = if omit {
                vec![
                    "agent-invocation-started",
                    search,
                    "agent-invocation-settled",
                ]
            } else {
                vec!["agent-invocation-started"]
            };
            assert_eq!(searches(&graph, 1), strings(&expected));
        }
    }
}

/// The kinds of the searches that the walk sent to agent `n`, in order.
fn searches(graph: &Graph, n: u128) -> Vec<String> {
    graph
        .reads_of(n)
        .into_iter()
        .filter_map(|event| match event {
            Event::Page {
                query: Some(query), ..
            } if query.starts_with("agent-invocation-") => {
                query.split(' ').next().map(str::to_string)
            }
            _ => None,
        })
        .collect()
}

/// The callee invocation that the root calls at #2: its start at #2 and a log entry, and then
/// `entries`. Agent 2 has the invocation that the callee calls with the key 0x20.
fn running_callee(entries: Vec<FakeEntry>) -> Graph {
    let graph = Graph::default();
    graph.add(ROOT, vec![invoke(2, 1, 0x10)]);
    let mut all = vec![
        started(2, derived(1, 0x10, instance(1)).id()),
        log(3, "inside"),
    ];
    all.extend(entries);
    graph.add(1, all);
    graph.add(2, invocation(2, 2, 0x20));
    graph
}

#[test]
async fn a_terminal_appended_after_the_searches_ends_the_callee_invocation() {
    let id = derived(1, 0x10, instance(1)).id();
    let concurrent = derived(1, 0x98, instance(1)).id();
    let other = derived(1, 0x99, instance(1)).id();
    // The terminal of the concurrent invocation stays omitted in the second round.
    for omit in [false, true] {
        for terminal in [finished(7, id), failed(7, id, 2)] {
            let concurrent_terminal = if omit {
                omitted(finished(5, concurrent), MAX + 1)
            } else {
                finished(5, concurrent)
            };
            let graph = running_callee(vec![]);
            graph.set(1, |callee| {
                callee.appended = Some((
                    |event| {
                        matches!(
                            event,
                            Event::Page {
                                from: Some(2),
                                query: None,
                                cursor: None,
                                ..
                            }
                        )
                    },
                    vec![
                        started(4, concurrent),
                        concurrent_terminal,
                        log(6, "inside"),
                        terminal,
                        started(8, other),
                        invoke(9, 2, 0x20),
                        finished(10, other),
                    ],
                ))
            });

            let output = run(&graph, follow(2)).await.ok();
            assert_eq!(
                output.sequence(),
                strings(&[
                    "header",
                    "agent 0 d0",
                    "1",
                    "2",
                    "link 2 rpcInvoke 1 paired 2",
                    "agent 1 d1 from 0#2",
                    "2",
                    "3",
                    "4",
                    "5",
                    "6",
                    "7",
                    "agent 0 d0",
                    "coverage",
                ])
            );
            assert_eq!(output.coverage().incomplete, omit);
            let mut expected = vec!["agent-invocation-started"];
            if omit {
                expected.push("agent-invocation-finished");
            }
            assert_eq!(searches(&graph, 1), strings(&expected));
        }
    }
}

#[test]
async fn a_failure_of_another_invocation_that_names_the_callee_invocation_does_not_end_it() {
    let called = derived(1, 0x10, instance(1));
    let other = derived(1, 0x99, instance(1)).id();
    let mut failure = failed(4, other, 1);
    if let PublicOplogEntry::AgentInvocationFailed(failed) = &mut failure.entry.entry {
        failed.error = format!("cannot call invocation {}", called.uuid());
    }
    for failure in [failure.clone(), omitted(failure, MAX + 1)] {
        let graph = running_callee(vec![failure, log(5, "inside"), invoke(6, 2, 0x20)]);

        let output = run(&graph, follow(2)).await.ok();
        assert_eq!(
            output.sequence(),
            strings(&[
                "header",
                "agent 0 d0",
                "1",
                "2",
                "link 2 rpcInvoke 1 paired 2",
                "agent 1 d1 from 0#2",
                "2",
                "3",
                "4",
                "5",
                "6",
                "link 6 rpcInvoke 2 paired 2",
                "agent 2 d2 from 1#6",
                "2",
                "3",
                "4",
                "agent 1 d1 from 0#2",
                "agent 0 d0",
                "coverage",
            ])
        );
    }
}

#[test]
async fn an_omitted_entry_of_another_kind_that_names_the_terminal_does_not_end_the_callee() {
    let called = derived(1, 0x10, instance(1));
    let text = format!("agent-invocation-finished {}", called.uuid());
    let graph = running_callee(vec![
        omitted(log(4, &text), MAX + 1),
        log(5, "inside"),
        invoke(6, 2, 0x20),
    ]);

    let output = run(&graph, follow(2)).await.ok();
    assert!(
        output
            .sequence()
            .contains(&"link 6 rpcInvoke 2 paired 2".to_string())
    );
}

#[test]
async fn a_failed_search_for_an_omitted_late_terminal_truncates_the_callee_invocation() {
    let id = derived(1, 0x10, instance(1)).id();
    let other = derived(1, 0x99, instance(1)).id();
    let graph = running_callee(vec![]);
    graph.set(1, |callee| {
        callee.appended = Some((
            |event| {
                matches!(
                    event,
                    Event::Page {
                        from: Some(2),
                        query: None,
                        cursor: None,
                        ..
                    }
                )
            },
            vec![
                omitted(finished(4, id), MAX + 1),
                started(5, other),
                invoke(6, 2, 0x20),
                finished(7, other),
            ],
        ));
        // The pin, the search for the start and the two pages of two entries succeed; the search
        // for the omitted terminal fails.
        callee.fail_once = Some((4, 500));
    });

    let output = run(&graph, follow(2)).await;
    assert_eq!(
        output.error(),
        &OplogExportError::GraphReadsFailed { count: 1 }
    );
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "1",
            "2",
            "link 2 rpcInvoke 1 paired 2",
            "agent 1 d1 from 0#2",
            "2",
            "3",
            "4",
            "agent 0 d0",
            "coverage",
        ])
    );
    assert_eq!(
        output.graph().truncated_agents.shown,
        vec![TruncatedAgent {
            agent_id: agent(1),
            last_exported_index: Some(4),
            reason: TruncationReason::ReadFailed,
        }]
    );
}

#[test]
async fn a_late_end_that_a_search_finds_ends_the_range_without_another_search() {
    let id = derived(1, 0x10, instance(1)).id();
    let concurrent = derived(1, 0x98, instance(1)).id();
    let other = derived(1, 0x99, instance(1)).id();
    let graph = running_callee(vec![]);
    graph.set(1, |callee| {
        callee.appended = Some((
            |event| {
                matches!(
                    event,
                    Event::Page {
                        from: Some(2),
                        query: None,
                        cursor: None,
                        ..
                    }
                )
            },
            vec![
                started(4, concurrent),
                omitted(finished(5, concurrent), MAX + 1),
                log(6, "inside"),
                omitted(awaiting_settlement(finished(7, id)), MAX + 1),
                started(8, other),
                invoke(9, 2, 0x20),
                finished(10, other),
                settled(11, id),
                log(12, "later"),
            ],
        ));
    });

    let output = run(&graph, follow(2)).await.ok();
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "1",
            "2",
            "link 2 rpcInvoke 1 paired 2",
            "agent 1 d1 from 0#2",
            "2",
            "3",
            "4",
            "5",
            "6",
            "7",
            "8",
            "9",
            "link 9 rpcInvoke 2 paired 2",
            "agent 2 d2 from 1#9",
            "2",
            "3",
            "4",
            "agent 1 d1 from 0#2",
            "10",
            "11",
            "agent 0 d0",
            "coverage",
        ])
    );
    // The search at #5 finds the terminal at #7, so the walk does not search for it again there,
    // and the search for the settlement after #7 finds the end at #11.
    assert_eq!(
        searches(&graph, 1),
        strings(&[
            "agent-invocation-started",
            "agent-invocation-finished",
            "agent-invocation-settled",
        ])
    );
}

#[test]
async fn a_failure_that_an_entity_body_records_does_not_end_the_callee_invocation() {
    let id = derived(1, 0x10, instance(1)).id();
    let mut tool_failure = failed(4, id, 3);
    tool_failure.entry.attribution =
        PublicOplogEntryAttribution::entity(PublicEntityInvocationContext {
            invocation: PublicEntityInvocation {
                entity: PublicAgentEntity {
                    kind: PublicAgentEntityKind::Tool,
                    name: "tool".to_string(),
                },
                start_index: OplogIndex::from_u64(3),
                call_mode: PublicEntityCallMode::Synchronous,
                operation: None,
                env_overlay: None,
            },
            ancestors: vec![],
        });
    for tool_failure in [tool_failure.clone(), omitted(tool_failure, MAX + 1)] {
        let graph = running_callee(vec![tool_failure, log(5, "inside"), invoke(6, 2, 0x20)]);

        let output = run(&graph, follow(2)).await.ok();
        assert_eq!(
            output.sequence(),
            strings(&[
                "header",
                "agent 0 d0",
                "1",
                "2",
                "link 2 rpcInvoke 1 paired 2",
                "agent 1 d1 from 0#2",
                "2",
                "3",
                "4",
                "5",
                "6",
                "link 6 rpcInvoke 2 paired 2",
                "agent 2 d2 from 1#6",
                "2",
                "3",
                "4",
                "agent 1 d1 from 0#2",
                "agent 0 d0",
                "coverage",
            ])
        );
        assert_eq!(searches(&graph, 1), strings(&["agent-invocation-started"]));
    }
}

#[test]
async fn an_omitted_terminal_that_awaits_a_settlement_ends_the_callee_invocation_at_the_settlement()
{
    let id = derived(1, 0x10, instance(1)).id();
    for terminal in [finished(4, id), failed(4, id, 2)] {
        let graph = running_callee(vec![
            omitted(awaiting_settlement(terminal), MAX + 1),
            invoke(5, 2, 0x20),
            settled(6, id),
            log(7, "later"),
        ]);

        let output = run(&graph, follow(2)).await.ok();
        assert_eq!(
            output.sequence(),
            strings(&[
                "header",
                "agent 0 d0",
                "1",
                "2",
                "link 2 rpcInvoke 1 paired 2",
                "agent 1 d1 from 0#2",
                "2",
                "3",
                "4",
                "5",
                "link 5 rpcInvoke 2 paired 2",
                "agent 2 d2 from 1#5",
                "2",
                "3",
                "4",
                "agent 1 d1 from 0#2",
                "6",
                "agent 0 d0",
                "coverage",
            ])
        );
        assert!(!output.text().contains("later"));
    }
}

#[test]
async fn omitted_end_entries_of_another_invocation_do_not_end_the_callee_invocation() {
    let id = derived(1, 0x10, instance(1)).id();
    let other = derived(1, 0x99, instance(1)).id();
    // The callee invocation returned and still drains: its settlement is not written yet.
    let graph = running_callee(vec![
        awaiting_settlement(finished(4, id)),
        started(5, other),
        omitted(finished(6, other), MAX + 1),
        omitted(settled(7, other), MAX + 1),
        log(8, "drain"),
    ]);

    let output = run(&graph, follow(1)).await.ok();
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "1",
            "2",
            "link 2 rpcInvoke 1 paired 2",
            "agent 1 d1 from 0#2",
            "2",
            "3",
            "4",
            "5",
            "6",
            "7",
            "8",
            "agent 0 d0",
            "coverage",
        ])
    );
    // The walk read the terminal of the invocation at #4, so the omitted terminal at #6 is
    // another one, and needs no search.
    assert_eq!(
        searches(&graph, 1),
        strings(&["agent-invocation-started", "agent-invocation-settled"])
    );
}

#[test]
async fn the_settlement_of_another_invocation_does_not_end_the_callee_invocation() {
    let id = derived(1, 0x10, instance(1)).id();
    let other = derived(1, 0x99, instance(1)).id();
    for omit_terminal in [false, true] {
        for omit_other in [false, true] {
            let terminal = awaiting_settlement(finished(5, id));
            let other_settled = settled(7, other);
            let graph = running_callee(vec![
                started(4, other),
                if omit_terminal {
                    omitted(terminal, MAX + 1)
                } else {
                    terminal
                },
                awaiting_settlement(finished(6, other)),
                if omit_other {
                    omitted(other_settled, MAX + 1)
                } else {
                    other_settled
                },
                invoke(8, 2, 0x20),
                omitted(settled(9, id), MAX + 1),
                log(10, "later"),
            ]);

            let output = run(&graph, follow(2)).await.ok();
            assert_eq!(
                output.sequence(),
                strings(&[
                    "header",
                    "agent 0 d0",
                    "1",
                    "2",
                    "link 2 rpcInvoke 1 paired 2",
                    "agent 1 d1 from 0#2",
                    "2",
                    "3",
                    "4",
                    "5",
                    "6",
                    "7",
                    "8",
                    "link 8 rpcInvoke 2 paired 2",
                    "agent 2 d2 from 1#8",
                    "2",
                    "3",
                    "4",
                    "agent 1 d1 from 0#2",
                    "9",
                    "agent 0 d0",
                    "coverage",
                ])
            );
            // The search that finds the settlement at #9 is the only one: the walk keeps the
            // index that it found.
            let mut expected = vec!["agent-invocation-started"];
            if omit_terminal {
                expected.push("agent-invocation-finished");
            }
            expected.push("agent-invocation-settled");
            assert_eq!(searches(&graph, 1), strings(&expected));
        }
    }
}

#[test]
async fn a_failed_search_for_the_settlement_of_an_omitted_terminal_truncates_the_callee() {
    let id = derived(1, 0x10, instance(1)).id();
    let graph = running_callee(vec![
        omitted(finished(4, id), MAX + 1),
        invoke(5, 2, 0x20),
        log(6, "drain"),
    ]);
    // The pin, the search for the start, two pages and the search for the terminal succeed; the
    // search for its settlement fails.
    graph.set(1, |callee| callee.fail_once = Some((5, 500)));

    let output = run(&graph, follow(2)).await;
    assert_eq!(
        output.error(),
        &OplogExportError::GraphReadsFailed { count: 1 }
    );
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "1",
            "2",
            "link 2 rpcInvoke 1 paired 2",
            "agent 1 d1 from 0#2",
            "2",
            "3",
            "4",
            "agent 0 d0",
            "coverage",
        ])
    );
    assert_eq!(
        output.graph().truncated_agents.shown,
        vec![TruncatedAgent {
            agent_id: agent(1),
            last_exported_index: Some(4),
            reason: TruncationReason::ReadFailed,
        }]
    );
}

#[test]
async fn a_settlement_appended_during_its_search_after_the_last_page_ends_the_callee_there() {
    let id = derived(1, 0x10, instance(1)).id();
    for terminal in [finished(4, id), failed(4, id, 2)] {
        let graph = running_callee(vec![
            omitted(awaiting_settlement(terminal), MAX + 1),
            log(5, "drain"),
        ]);
        graph.set(1, |callee| {
            callee.appended = Some((
                |event| {
                    matches!(
                        event,
                        Event::Page { query: Some(query), .. }
                            if query.starts_with("agent-invocation-settled")
                    )
                },
                vec![invoke(6, 2, 0x20), settled(7, id), log(8, "later")],
            ))
        });

        let output = run(&graph, follow(2)).await.ok();
        assert_eq!(
            output.sequence(),
            strings(&[
                "header",
                "agent 0 d0",
                "1",
                "2",
                "link 2 rpcInvoke 1 paired 2",
                "agent 1 d1 from 0#2",
                "2",
                "3",
                "4",
                "5",
                "6",
                "link 6 rpcInvoke 2 paired 2",
                "agent 2 d2 from 1#6",
                "2",
                "3",
                "4",
                "agent 1 d1 from 0#2",
                "7",
                "agent 0 d0",
                "coverage",
            ])
        );
        assert!(!output.text().contains("later"));
        assert!(output.graph().truncated_agents.shown.is_empty());
    }
}

#[test]
async fn a_terminal_appended_during_its_search_after_the_last_page_ends_the_callee_there() {
    let id = derived(1, 0x10, instance(1)).id();
    let other = derived(1, 0x99, instance(1)).id();
    let graph = running_callee(vec![omitted(finished(4, other), MAX + 1), log(5, "drain")]);
    graph.set(1, |callee| {
        callee.appended = Some((
            |event| {
                matches!(
                    event,
                    Event::Page { query: Some(query), .. }
                        if query.starts_with("agent-invocation-finished")
                )
            },
            vec![invoke(6, 2, 0x20), finished(7, id), log(8, "later")],
        ))
    });

    let output = run(&graph, follow(2)).await.ok();
    assert_eq!(
        output.sequence(),
        strings(&[
            "header",
            "agent 0 d0",
            "1",
            "2",
            "link 2 rpcInvoke 1 paired 2",
            "agent 1 d1 from 0#2",
            "2",
            "3",
            "4",
            "5",
            "6",
            "link 6 rpcInvoke 2 paired 2",
            "agent 2 d2 from 1#6",
            "2",
            "3",
            "4",
            "agent 1 d1 from 0#2",
            "7",
            "agent 0 d0",
            "coverage",
        ])
    );
    assert!(!output.text().contains("later"));
}

/// The reads of agent `n` that read on after the end of the oplog at `from`.
fn read_ons(graph: &Graph, n: u128, from: u64) -> usize {
    graph
        .reads_of(n)
        .into_iter()
        .filter(|event| {
            matches!(event, Event::Page { from: Some(f), query: None, cursor: None, .. } if *f == from)
        })
        .count()
}

#[test]
async fn a_read_on_that_finds_no_entry_after_a_found_settlement_truncates_the_callee() {
    let id = derived(1, 0x10, instance(1)).id();
    for terminal in [finished(4, id), failed(4, id, 2)] {
        let graph = running_callee(vec![
            omitted(awaiting_settlement(terminal), MAX + 1),
            log(5, "drain"),
            log(6, "hidden"),
            settled(7, id),
        ]);
        // The search finds the settlement at #7, but the page reads end at #5.
        graph.set(1, |callee| callee.unlisted = Some(6));

        let output = run(&graph, follow(2)).await;
        assert_eq!(
            output.error(),
            &OplogExportError::GraphReadsFailed { count: 1 }
        );
        assert_eq!(
            output.sequence(),
            strings(&[
                "header",
                "agent 0 d0",
                "1",
                "2",
                "link 2 rpcInvoke 1 paired 2",
                "agent 1 d1 from 0#2",
                "2",
                "3",
                "4",
                "5",
                "agent 0 d0",
                "coverage",
            ])
        );
        assert_eq!(
            output.graph().truncated_agents.shown,
            vec![TruncatedAgent {
                agent_id: agent(1),
                last_exported_index: Some(5),
                reason: TruncationReason::ReadFailed,
            }]
        );
        assert_eq!(read_ons(&graph, 1, 6), 1);
    }
}

#[test]
async fn an_omitted_terminal_at_the_end_of_the_oplog_ends_the_stream_without_reading_on() {
    let id = derived(1, 0x10, instance(1)).id();
    for terminal in [finished(4, id), failed(4, id, 2)] {
        let graph = running_callee(vec![omitted(awaiting_settlement(terminal), MAX + 1)]);

        let output = run(&graph, follow(2)).await.ok();
        assert_eq!(
            output.sequence(),
            strings(&[
                "header",
                "agent 0 d0",
                "1",
                "2",
                "link 2 rpcInvoke 1 paired 2",
                "agent 1 d1 from 0#2",
                "2",
                "3",
                "4",
                "agent 0 d0",
                "coverage",
            ])
        );
        assert!(output.graph().truncated_agents.shown.is_empty());
        assert_eq!(read_ons(&graph, 1, 5), 0);
    }
}

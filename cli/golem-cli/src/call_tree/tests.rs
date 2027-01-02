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
use crate::oplog_export::export::DEFAULT_MAX_ENTRY_BYTES;
use async_trait::async_trait;
use bytes::Bytes;
use golem_client::model::{
    ActivatePluginResponse, AgentLogPage, AgentMetadataDto, CompleteParameters,
    DeactivatePluginResponse, DeleteWorkerResponse, ForkWorkerRequest, ForkWorkerResponse,
    GetFilesResponse, GetOplogResponse, OplogInclude, ResumeResponse, RevertWorkerResponse,
    RevertWorkerTarget, SimulateCrashResponse, StoredCard, UpdateWorkerRequest,
    UpdateWorkerResponse,
};
use golem_common::base_model::card::{PublicInvocationWalletPin, WalletVersionToken};
use golem_common::base_model::error::{ErrorBody, ErrorsBody};
use golem_common::model::account::AccountId;
use golem_common::model::caller::{PublicCaller, PublicPrincipal};
use golem_common::model::component::ComponentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::TraceId;
use golem_common::model::lucene::CompiledQuery;
use golem_common::model::oplog::host_functions::{
    GolemEntityInvoke, GolemRpcWasmRpcInvokeAndAwaitResult, GolemRpcWasmRpcTrigger,
    GolemToolRpcSchedule, GolemToolRpcTrigger,
};
use golem_common::model::oplog::payload::types::{
    PublicRpcResponse, SerializableDateTime, SerializableRpcError,
};
use golem_common::model::oplog::public_oplog_entry::{
    AgentInvocationFailedParams, AgentInvocationFinishedParams, AgentInvocationSettledParams,
    AgentInvocationStartedParams, CreateParams, EndParams, PendingAgentInvocationParams,
    StartParams,
};
use golem_common::model::oplog::{
    AgentInitializationParameters, AgentInvocationOutputParameters,
    AgentMethodInvocationParameters, DurableInvocationId, ExternalToolInvocationParameters,
    HostRequest, HostRequestGolemRpcInvoke, HostRequestGolemToolInvoke,
    HostRequestGolemToolSchedule, HostResponse, HostResponseGolemRpcInvocationAccepted,
    HostResponseGolemToolInvocationAccepted, OmittedOplogEntry, OplogScan, PublicAgentEntity,
    PublicAgentInvocationResult, PublicDurableFunctionType, PublicEntityCallMode,
    PublicEntityInvocation, PublicEntityInvocationContext,
};
use golem_common::model::{
    IdempotencyKey, InvocationId, InvocationRequestKey, OplogIndex, Timestamp,
};
use golem_common::schema::{IntoTypedSchemaValue, SchemaValue, TypedSchemaValue};
use golem_schema::Empty;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use test_r::test;

const ENVIRONMENT: Uuid = Uuid::from_u128(0xe0);

fn agent(n: u128) -> AgentId {
    AgentId(Uuid::from_u128(n))
}

fn fingerprint(agent_id: AgentId) -> Uuid {
    Uuid::from_u128(agent_id.0.as_u128() + 0x1000)
}

fn not_found() -> golem_client::Error<WorkerError> {
    golem_client::Error::Item(WorkerError::Error404(ErrorBody {
        code: "NOT_FOUND".to_string(),
        error: "not found".to_string(),
        cause: None,
    }))
}

/// A read of `entry` that found its component revision without a scan.
fn found(entry: PublicOplogEntryWithIndex) -> golem_common::model::oplog::PublicOplogEntryRead {
    golem_common::model::oplog::PublicOplogEntryRead {
        revision_scan: golem_common::model::oplog::OplogRevisionScan {
            next_oplog_index: entry.oplog_index,
            component_revision: golem_common::model::component::ComponentRevision::INITIAL,
        },
        entry: Some(entry),
        scan: OplogScan {
            limit: golem_common::model::oplog::OplogScanAllowance {
                entries: 1,
                millis: 1,
            },
            charged_entries: 0,
            charged_millis: 0,
            exhausted: false,
        },
    }
}

fn expired() -> golem_client::Error<WorkerError> {
    golem_client::Error::Item(WorkerError::Error400(ErrorsBody {
        code: "OPLOG_EXPIRED".to_string(),
        errors: vec!["the entries before the retained start expired".to_string()],
        cause: None,
    }))
}

/// The oplog of one agent in the fake server. Entry `n` has index `n + 1`.
struct Oplog {
    entries: Vec<PublicOplogEntryWithIndex>,
    /// The first index that a page may start at; the entries before it expired.
    retained_start: u64,
    /// The reads that the server refuses, although it reads the entries one at a time.
    refused: Option<Refused>,
    /// The fingerprint of an earlier incarnation of the agent. The first read of the `Create`
    /// entry gives it; then the agent is deleted and created again with this oplog.
    earlier_fingerprint: Option<Uuid>,
    /// The oplog after the agent is deleted and created again, which the server gives from the
    /// second read of the `Create` entry on.
    recreated: Option<Box<Oplog>>,
    create_reads: AtomicUsize,
    /// The size in bytes of each entry that pages omit, by its index.
    omitted: HashMap<u64, u64>,
}

#[derive(Clone, Copy, PartialEq)]
enum Refused {
    Search,
    RangeRead,
    /// A range read that continues at a cursor.
    LaterPage,
}

impl Oplog {
    fn new(agent_id: AgentId) -> Self {
        let mut oplog = Self {
            entries: vec![],
            retained_start: 1,
            refused: None,
            earlier_fingerprint: None,
            recreated: None,
            create_reads: AtomicUsize::new(0),
            omitted: HashMap::new(),
        };
        oplog.push(PublicOplogEntry::Create(CreateParams {
            timestamp: Timestamp::from(0),
            agent_id,
            agent_type_name: None,
            owner_kind: Default::default(),
            agent_mode: golem_common::model::agent::AgentMode::Durable,
            component_revision: ComponentRevision::new(0).unwrap(),
            env: Default::default(),
            created_by: AccountId(Uuid::from_u128(0xa0)),
            environment_id: EnvironmentId(ENVIRONMENT),
            parent: None,
            component_size: 0,
            initial_total_linear_memory_size: 0,
            initial_active_plugins: Default::default(),
            local_agent_config: vec![],
            instance_id: fingerprint(agent_id),
            never_live: false,
            standalone_tool: None,
        }));
        oplog
    }

    fn push(&mut self, entry: PublicOplogEntry) -> u64 {
        let index = self.entries.len() as u64 + 1;
        self.entries.push(PublicOplogEntryWithIndex {
            oplog_index: OplogIndex::from_u64(index),
            attribution: PublicOplogEntryAttribution::Agent(Empty {}),
            entry,
        });
        index
    }

    fn last_index(&self) -> u64 {
        self.entries.len() as u64
    }

    /// The entry as a page gives it: omitted when `omitted` has its size.
    fn page_entry(&self, entry: &PublicOplogEntryWithIndex) -> PublicOplogPageEntry {
        match self.omitted.get(&entry.oplog_index.as_u64()) {
            Some(size) => PublicOplogPageEntry::Omitted(OmittedOplogEntry {
                oplog_index: entry.oplog_index,
                attribution: entry.attribution.clone(),
                timestamp: entry.entry.timestamp(),
                entry_type: entry.entry.entry_type().to_string(),
                size: *size,
                component_revision: ComponentRevision::new(0).unwrap(),
            }),
            None => PublicOplogPageEntry::Included(entry.clone()),
        }
    }

    /// Refuses a read that expects another incarnation, as the server does.
    fn check_fingerprint(
        &self,
        expected: Option<&Uuid>,
    ) -> Result<(), golem_client::Error<WorkerError>> {
        let PublicOplogEntry::Create(create) = &self.entries[0].entry else {
            unreachable!("the first entry is Create")
        };
        match expected {
            Some(expected) if *expected != create.instance_id => Err(not_found()),
            _ => Ok(()),
        }
    }

    fn started(&mut self, invocation_id: Uuid, method_name: &str) -> u64 {
        self.started_invocation(
            invocation_id,
            PublicAgentInvocation::AgentMethodInvocation(AgentMethodInvocationParameters {
                invocation_id: InvocationId(invocation_id),
                method_name: method_name.to_string(),
                function_input: empty_input(),
                trace_id: TraceId::generate(),
                trace_states: vec![],
                invocation_context: vec![],
                caller: anonymous(),
                parent_invocation: None,
            }),
        )
    }

    /// The start of an invocation of the tool `tool_name` that a client made on the agent.
    fn started_external_tool(&mut self, invocation_id: Uuid, tool_name: &str) -> u64 {
        self.started_tool_by(invocation_id, tool_name, &[], None)
    }

    /// The start of an invocation of the command `command_path` of the tool `tool_name` that
    /// `parent` requested.
    fn started_tool_by(
        &mut self,
        invocation_id: Uuid,
        tool_name: &str,
        command_path: &[&str],
        parent: Option<ParentInvocation>,
    ) -> u64 {
        self.started_invocation(
            invocation_id,
            PublicAgentInvocation::ExternalTool(ExternalToolInvocationParameters {
                invocation_id: InvocationId(invocation_id),
                tool_name: tool_name.to_string(),
                command_path: command_path.iter().map(|part| part.to_string()).collect(),
                input: empty_input(),
                trace_id: TraceId::generate(),
                trace_states: vec![],
                invocation_context: vec![],
                caller: anonymous(),
                parent_invocation: parent.as_ref().map(PublicParentInvocation::from),
            }),
        )
    }

    /// The start of an invocation of `method_name` that `parent` requested.
    fn started_by(
        &mut self,
        invocation_id: Uuid,
        method_name: &str,
        parent: Option<ParentInvocation>,
    ) -> u64 {
        self.started_invocation(
            invocation_id,
            method_invocation(invocation_id, method_name, parent),
        )
    }

    /// The pending entry of an invocation of `method_name` that `parent` requested.
    fn pending(&mut self, invocation_id: Uuid, method_name: &str, parent: ParentInvocation) -> u64 {
        self.push(PublicOplogEntry::PendingAgentInvocation(
            PendingAgentInvocationParams {
                timestamp: Timestamp::from(0),
                invocation: method_invocation(invocation_id, method_name, Some(parent)),
                not_before: None,
                ancestors: vec![],
            },
        ))
    }

    fn started_invocation(
        &mut self,
        invocation_id: Uuid,
        invocation: PublicAgentInvocation,
    ) -> u64 {
        self.push(PublicOplogEntry::AgentInvocationStarted(
            AgentInvocationStartedParams {
                timestamp: Timestamp::from(0),
                invocation_id: InvocationId(invocation_id),
                invocation,
                wallet_pin: PublicInvocationWalletPin {
                    wallet_token: WalletVersionToken {
                        wallet_id_hash: [0; 32],
                        generation: 1,
                    },
                    scope_card_id: None,
                },
                ancestors: vec![],
            },
        ))
    }

    fn finished(&mut self, invocation_id: Uuid, awaits_settlement: bool) -> u64 {
        self.push(PublicOplogEntry::AgentInvocationFinished(
            AgentInvocationFinishedParams {
                timestamp: Timestamp::from(0),
                invocation_id: InvocationId(invocation_id),
                result: PublicAgentInvocationResult::AgentMethod(AgentInvocationOutputParameters {
                    output: empty_input(),
                }),
                method_name: None,
                consumed_fuel: 0,
                component_revision: ComponentRevision::new(0).unwrap(),
                awaits_settlement,
            },
        ))
    }

    fn failed(&mut self, invocation_id: Uuid, awaits_settlement: bool) -> u64 {
        self.push(PublicOplogEntry::AgentInvocationFailed(
            AgentInvocationFailedParams {
                timestamp: Timestamp::from(0),
                invocation_id: InvocationId(invocation_id),
                error: "failed".to_string(),
                start_index: OplogIndex::from_u64(1),
                awaits_settlement,
            },
        ))
    }

    /// An `AgentInvocationFailed` that the tool body that started at `tool_start` recorded.
    fn tool_failed(&mut self, invocation_id: Uuid, tool_start: u64) -> u64 {
        let index = self.failed(invocation_id, false);
        self.entries[(index - 1) as usize].attribution =
            PublicOplogEntryAttribution::entity(PublicEntityInvocationContext {
                invocation: PublicEntityInvocation {
                    entity: PublicAgentEntity {
                        kind: PublicAgentEntityKind::Tool,
                        name: "tool".to_string(),
                    },
                    start_index: OplogIndex::from_u64(tool_start),
                    call_mode: PublicEntityCallMode::Synchronous,
                    operation: None,
                    env_overlay: None,
                },
                ancestors: vec![],
            });
        index
    }

    fn settled(&mut self, invocation_id: Uuid) -> u64 {
        self.push(PublicOplogEntry::AgentInvocationSettled(
            AgentInvocationSettledParams {
                timestamp: Timestamp::from(0),
                invocation_id: InvocationId(invocation_id),
                consumed_fuel: 0,
            },
        ))
    }

    fn start(&mut self, function_name: &str, owner: Owner, request: TypedSchemaValue) -> u64 {
        let (invocation_id, observational_owner, parent_start_index) = match owner {
            Owner::Anchor(anchor) => (
                Some(DurableInvocationId::new(OplogIndex::from_u64(anchor), 0)),
                None,
                None,
            ),
            Owner::Observed(owner) => (None, Some(OplogIndex::from_u64(owner)), None),
            Owner::Scope(parent) => (None, None, Some(OplogIndex::from_u64(parent))),
        };
        self.push(PublicOplogEntry::Start(StartParams {
            timestamp: Timestamp::from(0),
            parent_start_index,
            function_name: function_name.to_string(),
            invocation_id,
            observational_owner,
            request: Some(request),
            durable_function_type: PublicDurableFunctionType::WriteRemote(Empty {}),
            span_started: None,
            denial: None,
        }))
    }

    /// A host call that is not an agent call, such as the `Start` of a custom durable operation.
    fn host_call(&mut self, owner: Owner, request: &str) -> u64 {
        self.start(
            "golem::api::fork-agent",
            owner,
            request.to_string().into_typed_schema_value().unwrap(),
        )
    }

    /// An awaited call of `method_name` on `callee` with the request key `key`.
    fn awaited_call(&mut self, owner: Owner, callee: AgentId, method_name: &str, key: u128) -> u64 {
        self.agent_call(
            GolemRpcWasmRpcInvokeAndAwaitResult::FQFN,
            owner,
            callee,
            method_name,
            key,
        )
    }

    /// The `End` of the awaited call that started at `start_index`, in the public form of the
    /// server.
    fn await_end(
        &mut self,
        start_index: u64,
        result: Result<SchemaValue, SerializableRpcError>,
    ) -> u64 {
        self.push(PublicOplogEntry::End(EndParams {
            timestamp: Timestamp::from(0),
            start_index: OplogIndex::from_u64(start_index),
            response: Some(
                PublicRpcResponse { result }
                    .into_typed_schema_value()
                    .unwrap(),
            ),
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
        }))
    }

    /// Records on the `Start` at `start_index` that the host denied the call before it ran.
    fn deny(&mut self, start_index: u64) {
        let PublicOplogEntry::Start(start) = &mut self.entries[(start_index - 1) as usize].entry
        else {
            panic!("entry {start_index} is not a Start");
        };
        start.denial = Some("the policy denies the call".to_string());
    }

    /// The `End` of the trigger that started at `start_index`.
    fn trigger_end(
        &mut self,
        start_index: u64,
        result: Result<OwnedInvocationId, SerializableRpcError>,
    ) -> u64 {
        let response =
            HostResponse::GolemRpcInvocationAccepted(HostResponseGolemRpcInvocationAccepted {
                result,
            });
        self.push(PublicOplogEntry::End(EndParams {
            timestamp: Timestamp::from(0),
            start_index: OplogIndex::from_u64(start_index),
            response: Some(response.into_typed_schema_value().unwrap()),
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
        }))
    }

    /// A trigger, or a schedule when `schedule` is true, of the command `command_path` of the tool
    /// `tool_name`.
    fn tool_call(
        &mut self,
        owner: Owner,
        schedule: bool,
        tool_name: &str,
        command_path: &[&str],
    ) -> u64 {
        let invocation = HostRequestGolemToolInvoke {
            tool_name: tool_name.to_string(),
            command_path: command_path.iter().map(|part| part.to_string()).collect(),
            args: vec![],
            input: empty_input(),
            has_stdin: false,
            ancestors: Default::default(),
        };
        let (function_name, request) = if schedule {
            (
                GolemToolRpcSchedule::FQFN,
                HostRequest::GolemToolSchedule(HostRequestGolemToolSchedule {
                    invocation,
                    scheduled_time: SerializableDateTime {
                        seconds: 0,
                        nanoseconds: 0,
                    },
                }),
            )
        } else {
            (
                GolemToolRpcTrigger::FQFN,
                HostRequest::GolemToolInvoke(invocation),
            )
        };
        self.start(
            function_name,
            owner,
            request.into_typed_schema_value().unwrap(),
        )
    }

    /// The `End` of the tool trigger or schedule that started at `start_index`.
    fn tool_call_end(&mut self, start_index: u64, accepted: &OwnedInvocationId) -> u64 {
        let response =
            HostResponse::GolemToolInvocationAccepted(HostResponseGolemToolInvocationAccepted {
                result: Ok(accepted.clone()),
            });
        self.push(PublicOplogEntry::End(EndParams {
            timestamp: Timestamp::from(0),
            start_index: OplogIndex::from_u64(start_index),
            response: Some(response.into_typed_schema_value().unwrap()),
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
        }))
    }

    fn agent_call(
        &mut self,
        function_name: &str,
        owner: Owner,
        callee: AgentId,
        method_name: &str,
        key: u128,
    ) -> u64 {
        let request = HostRequest::GolemRpcInvoke(HostRequestGolemRpcInvoke {
            remote_agent_id: callee,
            request_key: request_key(key),
            method_name: method_name.to_string(),
            input: SchemaValue::Tuple { elements: vec![] },
            logical_streaming_origin: None,
            remote_agent_type: None,
            remote_agent_parameters: None,
            scope_card: None,
            ancestors: Default::default(),
        });
        self.start(
            function_name,
            owner,
            request.into_typed_schema_value().unwrap(),
        )
    }
}

fn method_invocation(
    invocation_id: Uuid,
    method_name: &str,
    parent: Option<ParentInvocation>,
) -> PublicAgentInvocation {
    PublicAgentInvocation::AgentMethodInvocation(AgentMethodInvocationParameters {
        invocation_id: InvocationId(invocation_id),
        method_name: method_name.to_string(),
        function_input: empty_input(),
        trace_id: TraceId::generate(),
        trace_states: vec![],
        invocation_context: vec![],
        caller: anonymous(),
        parent_invocation: parent.as_ref().map(PublicParentInvocation::from),
    })
}

/// Chat runs I-1, which awaits I-2 on Billing. I-2 calls a tool, whose body triggers S-4 on
/// Receipt, and S-4 is pending. Billing has `fan_out` awaited calls to Audit before the tool.
struct Chain {
    chat: AgentId,
    billing: AgentId,
    i1: OwnedInvocationId,
    i2: OwnedInvocationId,
    s4: OwnedInvocationId,
    oplogs: Vec<(AgentId, Oplog)>,
}

impl Chain {
    fn new(fan_out: u128) -> Self {
        let (chat, billing, receipt, audit) = (agent(1), agent(2), agent(3), agent(4));
        let i1 = OwnedInvocationId::new(chat, InvocationId(Uuid::from_u128(0x10)));
        let i2 = awaited_id(billing, "charge", 0x20);
        let s4 = awaited_id(receipt, "send", 0x21);
        let mut chat_oplog = Oplog::new(chat);
        let started = chat_oplog.started(i1.uuid(), "ask");
        chat_oplog.awaited_call(Owner::Anchor(started), billing, "charge", 0x20);
        chat_oplog.settled(i1.uuid());
        let mut billing_oplog = Oplog::new(billing);
        let started = billing_oplog.started_by(
            i2.uuid(),
            "charge",
            Some(ParentInvocation::Invocation(i1.clone())),
        );
        let mut audit_oplog = Oplog::new(audit);
        for key in 0x30..0x30 + fan_out {
            billing_oplog.awaited_call(Owner::Anchor(started), audit, "log", key);
            let callee = awaited_id(audit, "log", key).uuid();
            audit_oplog.started(callee, "log");
            audit_oplog.settled(callee);
        }
        let tool = billing_oplog.start(
            GolemEntityInvoke::FQFN,
            Owner::Anchor(started),
            "tool".to_string().into_typed_schema_value().unwrap(),
        );
        let trigger = billing_oplog.agent_call(
            GolemRpcWasmRpcTrigger::FQFN,
            Owner::Anchor(tool),
            receipt,
            "send",
            0x21,
        );
        billing_oplog.trigger_end(trigger, Ok(s4.clone()));
        billing_oplog.settled(i2.uuid());
        let mut receipt_oplog = Oplog::new(receipt);
        // A call from a tool body names the invocation that called the tool.
        receipt_oplog.pending(s4.uuid(), "send", ParentInvocation::Invocation(i2.clone()));
        Self {
            chat,
            billing,
            i1,
            i2,
            s4,
            oplogs: vec![
                (chat, chat_oplog),
                (billing, billing_oplog),
                (receipt, receipt_oplog),
                (audit, audit_oplog),
            ],
        }
    }

    fn oplog(&mut self, agent_id: AgentId) -> &mut Oplog {
        &mut self
            .oplogs
            .iter_mut()
            .find(|(id, _)| *id == agent_id)
            .unwrap()
            .1
    }

    fn server(self) -> FakeServer {
        FakeServer::new(self.oplogs)
    }
}

/// The invocation IDs of the nodes of `node`'s tree, depth first, with the traced one marked.
fn ids(node: &CallTreeNode) -> Vec<(Option<String>, bool)> {
    let mut ids = vec![(node.invocation_id.clone(), node.traced)];
    for child in &node.children {
        ids.extend(self::ids(child));
    }
    ids
}

/// What a `Start` is numbered under.
#[derive(Clone, Copy)]
enum Owner {
    /// The `invocation_id` of the `Start` has this anchor.
    Anchor(u64),
    /// The `Start` is a physical call of the custom durable operation that started at this index.
    Observed(u64),
    /// A host task wrote the `Start` without an invocation ID, in the scope that started at this
    /// index, as the host does for the tool body of an external tool invocation.
    Scope(u64),
}

fn empty_input() -> TypedSchemaValue {
    SchemaValue::Tuple { elements: vec![] }
        .into_typed_schema_value()
        .unwrap()
}

fn anonymous() -> PublicCaller {
    PublicCaller {
        original: PublicPrincipal::Anonymous(Empty {}),
        immediate: PublicPrincipal::Anonymous(Empty {}),
        tokens: vec![],
    }
}

fn request_key(key: u128) -> InvocationRequestKey {
    InvocationRequestKey::Internal(IdempotencyKey::from_uuid(Uuid::from_u128(key)))
}

/// The invocation ID that `callee` records when it accepts an awaited call with `key`.
fn awaited_id(callee: AgentId, method_name: &str, key: u128) -> OwnedInvocationId {
    request_key(key).finalize(callee, AgentFingerprint(fingerprint(callee)), method_name)
}

/// The oplog of `callee` after it ran the awaited call with `key` to the end.
fn callee_oplog(callee: AgentId, method_name: &str, key: u128) -> Oplog {
    let invocation = awaited_id(callee, method_name, key).uuid();
    let mut oplog = Oplog::new(callee);
    oplog.started(invocation, method_name);
    oplog.settled(invocation);
    oplog
}

/// A worker service in memory that answers the oplog reads of a walk.
///
/// A search returns the entries that the query matches, with the matcher of the server. It stops
/// at `count` matches or after `search_entries` entries, and then gives a cursor. A range read
/// charges at most `scan_entries` entries per request, as the server does: the first request also
/// charges the entries from the retained start to `from`, which it scans for the component
/// revision there.
struct FakeServer {
    oplogs: HashMap<Uuid, Oplog>,
    scan_entries: u64,
    search_entries: u64,
    /// The `max_entry_bytes` of the walk.
    max_entry_bytes: u64,
    /// The `page_size` of the walk.
    page_size: u64,
    /// The agent and the index of every entry that the walk read alone.
    entry_reads: Mutex<Vec<(Uuid, u64)>>,
}

impl FakeServer {
    fn new(oplogs: impl IntoIterator<Item = (AgentId, Oplog)>) -> Self {
        Self {
            oplogs: oplogs
                .into_iter()
                .map(|(agent_id, oplog)| (agent_id.0, oplog))
                .collect(),
            scan_entries: 1000,
            search_entries: 1000,
            max_entry_bytes: DEFAULT_MAX_ENTRY_BYTES,
            page_size: 100,
            entry_reads: Mutex::new(vec![]),
        }
    }

    fn oplog(&self, agent_id: &Uuid) -> Result<&Oplog, golem_client::Error<WorkerError>> {
        let oplog = self.oplogs.get(agent_id).ok_or_else(not_found)?;
        Ok(match &oplog.recreated {
            Some(recreated) if oplog.create_reads.load(Ordering::SeqCst) > 1 => recreated,
            _ => oplog,
        })
    }

    fn walk(&self, max_nodes: usize) -> CallTreeWalk<'_, Self> {
        CallTreeWalk {
            reads: self,
            range_reads: self,
            environment_id: ENVIRONMENT,
            max_nodes,
            page_size: self.page_size,
            max_entry_bytes: self.max_entry_bytes,
        }
    }

    async fn trace(&self, root: &OwnedInvocationId, max_nodes: usize) -> CallTree {
        self.walk(max_nodes).walk(root).await.unwrap()
    }

    async fn trace_from_root(&self, traced: &OwnedInvocationId, max_nodes: usize) -> CallTree {
        self.walk(max_nodes).walk_from_root(traced).await.unwrap()
    }
}

#[async_trait]
impl WorkerClient for FakeServer {
    async fn get_oplog(
        &self,
        environment_id: &Uuid,
        agent_id: &Uuid,
        from: Option<u64>,
        count: u64,
        cursor: Option<&OplogCursor>,
        query: Option<&str>,
        _include: Option<&OplogInclude>,
        expected_fingerprint: Option<&Uuid>,
        to: Option<u64>,
        scan_entries: Option<u64>,
        _scan_millis: Option<u64>,
    ) -> Result<GetOplogResponse, golem_client::Error<WorkerError>> {
        assert_eq!(*environment_id, ENVIRONMENT);
        let oplog = self.oplog(agent_id)?;
        oplog.check_fingerprint(expected_fingerprint)?;
        let last_index = oplog.last_index();
        let start = cursor
            .map(|cursor| cursor.next_oplog_index)
            .or(from)
            .unwrap_or(oplog.retained_start);
        if start < oplog.retained_start {
            return Err(expired());
        }
        let refused = if query.is_some() {
            Refused::Search
        } else {
            Refused::RangeRead
        };
        if oplog.refused == Some(refused)
            || (refused == Refused::RangeRead
                && cursor.is_some()
                && oplog.refused == Some(Refused::LaterPage))
        {
            return Err(not_found());
        }
        let entries_from = |index: u64| oplog.entries[(index - 1) as usize..].iter();
        let cursor_at = |index: u64, query: Option<&str>| OplogCursor {
            next_oplog_index: index,
            current_component_revision: 0,
            query_hash: OplogCursor::query_hash(
                AgentFingerprint(fingerprint(AgentId(*agent_id))),
                query,
            ),
        };
        if let Some(text) = query {
            let query = CompiledQuery::parse(text).unwrap();
            let mut entries = vec![];
            let mut index = start;
            while index <= last_index
                && entries.len() < count as usize
                && index - start < self.search_entries
            {
                let entry = &oplog.entries[(index - 1) as usize];
                if entry.entry.matches(&query) {
                    entries.push(oplog.page_entry(entry));
                }
                index += 1;
            }
            return Ok(GetOplogResponse {
                entries,
                next: (index <= last_index).then(|| cursor_at(index, Some(text))),
                first_index_in_chunk: start,
                last_index,
                scan: None,
            });
        }
        let to = to.unwrap_or(last_index).min(last_index);
        let allowance = scan_entries
            .unwrap_or(self.scan_entries)
            .min(self.scan_entries);
        let page = |entries: Vec<PublicOplogPageEntry>,
                    next: Option<OplogCursor>,
                    charged_entries: u64,
                    exhausted: bool| GetOplogResponse {
            entries,
            next,
            first_index_in_chunk: start,
            last_index,
            scan: Some(OplogScan {
                limit: OplogScanAllowance {
                    entries: allowance,
                    millis: 1000,
                },
                charged_entries,
                charged_millis: 0,
                exhausted,
            }),
        };
        let prefix = match cursor {
            Some(_) => 0,
            None => start - oplog.retained_start,
        };
        if prefix > allowance {
            // The allowance ran out before the read found the component revision at `start`.
            return Ok(page(vec![], None, allowance, true));
        }
        if start > to {
            return Ok(page(vec![], None, prefix, false));
        }
        if prefix == allowance {
            return Ok(page(vec![], Some(cursor_at(start, None)), prefix, true));
        }
        let read = (to + 1 - start).min(count).min(allowance - prefix);
        let end = start + read;
        let complete = end > to;
        Ok(page(
            entries_from(start)
                .take(read as usize)
                .map(|entry| oplog.page_entry(entry))
                .collect(),
            (!complete).then(|| cursor_at(end, None)),
            prefix + read,
            !complete && prefix + read == allowance,
        ))
    }

    async fn get_oplog_entry(
        &self,
        environment_id: &Uuid,
        agent_id: &Uuid,
        oplog_index: u64,
        _component_revision: Option<u64>,
        _include: Option<&OplogInclude>,
        expected_fingerprint: Option<&Uuid>,
        _revision_scan: Option<&str>,
        _scan_entries: Option<u64>,
        _scan_millis: Option<u64>,
    ) -> Result<golem_common::model::oplog::PublicOplogEntryRead, golem_client::Error<WorkerError>>
    {
        assert_eq!(*environment_id, ENVIRONMENT);
        self.entry_reads
            .lock()
            .unwrap()
            .push((*agent_id, oplog_index));
        let first_create_read = oplog_index == 1
            && self
                .oplogs
                .get(agent_id)
                .is_some_and(|oplog| oplog.create_reads.fetch_add(1, Ordering::SeqCst) == 0);
        let oplog = self.oplog(agent_id)?;
        oplog.check_fingerprint(expected_fingerprint)?;
        if first_create_read && let Some(earlier) = oplog.earlier_fingerprint {
            let mut create = oplog.entries[0].clone();
            if let PublicOplogEntry::Create(params) = &mut create.entry {
                params.instance_id = earlier;
            }
            return Ok(found(create));
        }
        // The server reads the `Create` entry also after it expired.
        if oplog_index < oplog.retained_start && oplog_index != 1 {
            return Err(expired());
        }
        oplog
            .entries
            .get((oplog_index - 1) as usize)
            .cloned()
            .map(found)
            .ok_or_else(not_found)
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

#[test]
async fn an_agent_whose_early_entries_expired_is_read() {
    let root_agent = agent(1);
    let invocation = Uuid::from_u128(0x10);
    let mut oplog = Oplog::new(root_agent);
    for _ in 0..3 {
        oplog.host_call(Owner::Anchor(1), "earlier work");
    }
    let started = oplog.started(invocation, "run");
    oplog.retained_start = started;
    let server = FakeServer::new([(root_agent, oplog)]);

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    assert_eq!(tree.root.state, CallTreeNodeState::Read);
    assert_eq!(tree.root.start_index, Some(started));
    assert_eq!(tree.root.operation.as_deref(), Some("run"));
}

#[test]
async fn the_calls_of_a_custom_durable_operation_are_children_of_the_invocation() {
    let root_agent = agent(1);
    let billing = agent(2);
    let receipt = agent(3);
    let invocation = Uuid::from_u128(0x10);
    let mut oplog = Oplog::new(root_agent);
    let started = oplog.started(invocation, "run");
    let operation = oplog.host_call(Owner::Anchor(started), "custom operation");
    oplog.awaited_call(Owner::Observed(operation), billing, "charge", 0x20);
    let nested = oplog.host_call(Owner::Observed(operation), "nested custom operation");
    oplog.awaited_call(Owner::Observed(nested), receipt, "send", 0x21);
    oplog.settled(invocation);
    let server = FakeServer::new([
        (root_agent, oplog),
        (billing, callee_oplog(billing, "charge", 0x20)),
        (receipt, callee_oplog(receipt, "send", 0x21)),
    ]);

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    let children: Vec<_> = tree
        .root
        .children
        .iter()
        .map(|child| (child.invocation_id.clone(), child.state))
        .collect();
    assert_eq!(
        children,
        vec![
            (
                Some(awaited_id(billing, "charge", 0x20).to_string()),
                CallTreeNodeState::Read
            ),
            (
                Some(awaited_id(receipt, "send", 0x21).to_string()),
                CallTreeNodeState::Read
            ),
        ]
    );
}

#[test]
async fn a_host_call_that_the_search_matches_is_not_the_start_of_the_invocation() {
    let root_agent = agent(1);
    let invocation = Uuid::from_u128(0x10);
    let missing = Uuid::from_u128(0x11);
    let mut oplog = Oplog::new(root_agent);
    for uuid in [invocation, missing] {
        oplog.host_call(
            Owner::Anchor(1),
            &format!("agent-invocation-started {uuid}"),
        );
    }
    let started = oplog.started(invocation, "run");
    oplog.settled(invocation);
    let server = FakeServer::new([(root_agent, oplog)]);

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;
    assert_eq!(tree.root.start_index, Some(started));
    assert_eq!(tree.root.operation.as_deref(), Some("run"));
    assert_eq!(tree.root.state, CallTreeNodeState::Read);

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(missing)),
            10,
        )
        .await;
    assert_eq!(tree.root.start_index, None);
    assert_eq!(tree.root.state, CallTreeNodeState::NotStarted);
}

#[test]
async fn an_opaque_awaited_callee_shows_only_how_its_caller_called_it() {
    let root_agent = agent(1);
    let billing = agent(2);
    let receipt = agent(3);
    let invocation = Uuid::from_u128(0x10);
    let mut oplog = Oplog::new(root_agent);
    let started = oplog.started(invocation, "run");
    oplog.awaited_call(Owner::Anchor(started), billing, "charge", 0x20);
    oplog.awaited_call(Owner::Anchor(started), receipt, "send", 0x21);
    oplog.settled(invocation);
    let mut billing_oplog = callee_oplog(billing, "charge", 0x20);
    billing_oplog.refused = Some(Refused::Search);
    let mut receipt_oplog = callee_oplog(receipt, "send", 0x21);
    receipt_oplog.refused = Some(Refused::RangeRead);
    let server = FakeServer::new([
        (root_agent, oplog),
        (billing, billing_oplog),
        (receipt, receipt_oplog),
    ]);

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    let children: Vec<_> = tree
        .root
        .children
        .iter()
        .map(|child| {
            (
                child.agent_id,
                child.invocation_id.clone(),
                child.operation.clone(),
                child.start_index,
                child.state,
            )
        })
        .collect();
    assert_eq!(
        children,
        vec![
            (
                billing,
                None,
                Some("charge".to_string()),
                None,
                CallTreeNodeState::Opaque
            ),
            (
                receipt,
                None,
                Some("send".to_string()),
                None,
                CallTreeNodeState::Opaque
            ),
        ]
    );
}

#[test]
async fn a_trigger_whose_end_the_walk_did_not_read_is_not_reported_as_not_started() {
    let root_agent = agent(1);
    let billing = agent(2);
    let receipt = agent(3);
    let invocation = Uuid::from_u128(0x10);
    let mut oplog = Oplog::new(root_agent);
    let started = oplog.started(invocation, "run");
    let refused = oplog.agent_call(
        GolemRpcWasmRpcTrigger::FQFN,
        Owner::Anchor(started),
        billing,
        "charge",
        0x20,
    );
    oplog.trigger_end(
        refused,
        Err(SerializableRpcError::Denied {
            details: "denied".to_string(),
        }),
    );
    let accepted = oplog.agent_call(
        GolemRpcWasmRpcTrigger::FQFN,
        Owner::Anchor(started),
        receipt,
        "send",
        0x21,
    );
    for _ in 0..3 {
        oplog.host_call(Owner::Anchor(started), "other work");
    }
    // The scan allowance of the server ends before this entry.
    oplog.trigger_end(accepted, Ok(awaited_id(receipt, "send", 0x21)));
    oplog.settled(invocation);
    let mut server = FakeServer::new([
        (root_agent, oplog),
        (billing, callee_oplog(billing, "charge", 0x20)),
        (receipt, callee_oplog(receipt, "send", 0x21)),
    ]);
    // The first range read charges the 2 entries before the calls, then reads 4: the cutoff lies
    // after the accepted trigger's `Start` and before its `End`.
    server.scan_entries = 6;

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    assert_eq!(tree.root.state, CallTreeNodeState::Partial);
    let children: Vec<_> = tree
        .root
        .children
        .iter()
        .map(|child| (child.agent_id, child.invocation_id.clone(), child.state))
        .collect();
    assert_eq!(
        children,
        vec![
            (billing, None, CallTreeNodeState::NotStarted),
            (receipt, None, CallTreeNodeState::Partial),
        ]
    );
}

#[test]
async fn the_node_limit_bounds_the_nodes_of_the_tree() {
    let root_agent = agent(1);
    let billing = agent(2);
    let invocation = Uuid::from_u128(0x10);
    let mut oplog = Oplog::new(root_agent);
    let started = oplog.started(invocation, "run");
    let mut billing_oplog = Oplog::new(billing);
    for key in 0x20..0x25 {
        oplog.awaited_call(Owner::Anchor(started), billing, "charge", key);
        let callee = awaited_id(billing, "charge", key).uuid();
        billing_oplog.started(callee, "charge");
        billing_oplog.settled(callee);
    }
    for _ in 0..3 {
        oplog.start(
            GolemEntityInvoke::FQFN,
            Owner::Anchor(started),
            "tool".to_string().into_typed_schema_value().unwrap(),
        );
    }
    oplog.settled(invocation);
    let server = FakeServer::new([(root_agent, oplog), (billing, billing_oplog)]);
    let root = OwnedInvocationId::new(root_agent, InvocationId(invocation));

    let tree = server.trace(&root, 3).await;
    assert!(!tree.complete);
    assert_eq!(tree.root.state, CallTreeNodeState::Partial);
    let children: Vec<_> = tree
        .root
        .children
        .iter()
        .map(|child| (child.invocation_id.clone(), child.state))
        .collect();
    assert_eq!(
        children,
        vec![
            (
                Some(awaited_id(billing, "charge", 0x20).to_string()),
                CallTreeNodeState::Read
            ),
            (
                Some(awaited_id(billing, "charge", 0x21).to_string()),
                CallTreeNodeState::Read
            ),
        ]
    );

    let tree = server.trace(&root, 9).await;
    assert!(tree.complete);
    assert_eq!(tree.root.state, CallTreeNodeState::Read);
    assert_eq!(tree.root.children.len(), 8);

    let tree = server.trace(&root, 7).await;
    assert!(!tree.complete);
    assert_eq!(tree.root.state, CallTreeNodeState::Partial);
    let calls: Vec<_> = tree.root.children.iter().map(|child| child.call).collect();
    assert_eq!(
        calls,
        [
            [Some(CallTreeCall::Await); 5].as_slice(),
            &[Some(CallTreeCall::Tool)]
        ]
        .concat()
    );
}

#[test]
async fn the_node_limit_stops_the_read_of_a_node_at_the_first_call_that_does_not_fit() {
    let (a, b) = (agent(1), agent(2));
    let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
    for first in ["call", "tool"] {
        // The tree has room for A only. The walk does not read the call after the first one
        // that does not fit.
        let mut a_oplog = Oplog::new(a);
        let started = a_oplog.started(ia.uuid(), "run");
        if first == "call" {
            a_oplog.awaited_call(Owner::Anchor(started), b, "run", 0x21);
        } else {
            a_oplog.start(
                GolemEntityInvoke::FQFN,
                Owner::Anchor(started),
                "tool".to_string().into_typed_schema_value().unwrap(),
            );
        }
        let next = a_oplog.awaited_call(Owner::Anchor(started), b, "run", 0x22);
        a_oplog.omitted.insert(next, 100);
        a_oplog.settled(ia.uuid());
        let server = FakeServer::new([(a, a_oplog)]);

        let tree = server.trace(&ia, 1).await;

        assert!(!tree.complete, "{first}");
        assert_eq!(tree.root.state, CallTreeNodeState::Partial, "{first}");
        assert!(
            !server.entry_reads.lock().unwrap().contains(&(a.0, next)),
            "the walk read on after the {first} that did not fit"
        );
    }
}

#[test]
async fn a_search_that_stops_before_the_start_entry_is_partial() {
    let root_agent = agent(1);
    let invocation = Uuid::from_u128(0x10);
    let root = OwnedInvocationId::new(root_agent, InvocationId(invocation));

    // A full page of matches that are not the start entry.
    let mut oplog = Oplog::new(root_agent);
    for _ in 0..100 {
        oplog.host_call(
            Owner::Anchor(1),
            &format!("agent-invocation-started {invocation}"),
        );
    }
    oplog.started(invocation, "run");
    oplog.settled(invocation);
    let tree = FakeServer::new([(root_agent, oplog)])
        .trace(&root, 10)
        .await;
    assert_eq!(tree.root.start_index, None);
    assert_eq!(tree.root.state, CallTreeNodeState::Partial);

    // The scan budget of the search ends before the start entry.
    let mut oplog = Oplog::new(root_agent);
    for _ in 0..5 {
        oplog.host_call(Owner::Anchor(1), "earlier work");
    }
    oplog.started(invocation, "run");
    oplog.settled(invocation);
    let mut server = FakeServer::new([(root_agent, oplog)]);
    server.search_entries = 3;
    let tree = server.trace(&root, 10).await;
    assert_eq!(tree.root.start_index, None);
    assert_eq!(tree.root.state, CallTreeNodeState::Partial);
}

#[test]
async fn a_range_read_that_spends_its_allowance_before_the_calls_is_partial() {
    let root_agent = agent(1);
    let billing = agent(2);
    let invocation = Uuid::from_u128(0x10);
    let mut oplog = Oplog::new(root_agent);
    for _ in 0..5 {
        oplog.host_call(Owner::Anchor(1), "earlier work");
    }
    let started = oplog.started(invocation, "run");
    oplog.awaited_call(Owner::Anchor(started), billing, "charge", 0x20);
    oplog.settled(invocation);
    let mut server = FakeServer::new([
        (root_agent, oplog),
        (billing, callee_oplog(billing, "charge", 0x20)),
    ]);
    // The scan for the component revision at the first call charges the 6 entries before it.
    server.scan_entries = 4;

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    assert_eq!(tree.root.start_index, Some(started));
    assert_eq!(tree.root.state, CallTreeNodeState::Partial);
    assert!(tree.root.children.is_empty());
}

#[test]
async fn an_agent_created_again_during_its_step_is_opaque() {
    let root_agent = agent(1);
    let billing = agent(2);
    let invocation = Uuid::from_u128(0x10);
    let mut oplog = Oplog::new(root_agent);
    let started = oplog.started(invocation, "run");
    oplog.awaited_call(Owner::Anchor(started), billing, "charge", 0x20);
    oplog.settled(invocation);
    oplog.earlier_fingerprint = Some(Uuid::from_u128(0xf1));
    let server = FakeServer::new([
        (root_agent, oplog),
        (billing, callee_oplog(billing, "charge", 0x20)),
    ]);
    let root = OwnedInvocationId::new(root_agent, InvocationId(invocation));

    let tree = server.trace(&root, 10).await;

    assert_eq!(tree.root.invocation_id, Some(root.to_string()));
    assert_eq!(tree.root.start_index, None);
    assert_eq!(tree.root.state, CallTreeNodeState::Opaque);
    assert!(tree.root.children.is_empty());
}

#[test]
async fn the_calls_of_the_tool_body_of_an_external_tool_invocation_are_in_the_tree() {
    let root_agent = agent(1);
    let billing = agent(2);
    let invocation = Uuid::from_u128(0x10);
    let mut oplog = Oplog::new(root_agent);
    let started = oplog.started_external_tool(invocation, "checkout");
    let body = oplog.start(
        GolemEntityInvoke::FQFN,
        Owner::Scope(started),
        "tool".to_string().into_typed_schema_value().unwrap(),
    );
    oplog.awaited_call(Owner::Anchor(body), billing, "charge", 0x20);
    let server = FakeServer::new([
        (root_agent, oplog),
        (billing, callee_oplog(billing, "charge", 0x20)),
    ]);

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    assert!(tree.complete);
    assert_eq!(tree.root.state, CallTreeNodeState::Read);
    assert_eq!(
        tree.root.operation,
        Some(InvocationOperation::tool_operation(&"checkout", &[]))
    );
    let [tool] = tree.root.children.as_slice() else {
        panic!("expected the tool body, got {:?}", tree.root.children);
    };
    assert_eq!(
        (tool.call, tool.start_index, tool.state),
        (
            Some(CallTreeCall::Tool),
            Some(body),
            CallTreeNodeState::Read
        )
    );
    let children: Vec<_> = tool
        .children
        .iter()
        .map(|child| (child.invocation_id.clone(), child.state))
        .collect();
    assert_eq!(
        children,
        vec![(
            Some(awaited_id(billing, "charge", 0x20).to_string()),
            CallTreeNodeState::Read
        )]
    );
}

/// The largest entry that the walk reads in full in the entry-limit tests.
const ENTRY_LIMIT: u64 = 1000;

/// The walk reads an omitted entry up to its entry limit. A larger entry can be a call of the
/// invocation, so the walk does not read it and leaves the node partial.
#[test]
async fn an_omitted_entry_over_the_entry_limit_is_not_read_and_leaves_its_node_partial() {
    let root_agent = agent(1);
    let billing = agent(2);
    let invocation = Uuid::from_u128(0x10);
    let mut oplog = Oplog::new(root_agent);
    let started = oplog.started(invocation, "run");
    let call = oplog.awaited_call(Owner::Anchor(started), billing, "charge", 0x20);
    let large = oplog.host_call(Owner::Anchor(started), "a large unrelated request");
    oplog.settled(invocation);
    oplog.omitted = HashMap::from([(call, ENTRY_LIMIT), (large, ENTRY_LIMIT + 1)]);
    let mut server = FakeServer::new([
        (root_agent, oplog),
        (billing, callee_oplog(billing, "charge", 0x20)),
    ]);
    server.max_entry_bytes = ENTRY_LIMIT;

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    let reads = server.entry_reads.lock().unwrap().clone();
    assert!(
        reads.contains(&(root_agent.0, call)),
        "the entry at the limit is read: {reads:?}"
    );
    assert!(
        !reads.contains(&(root_agent.0, large)),
        "the entry over the limit is not read: {reads:?}"
    );
    assert_eq!(
        tree.root
            .children
            .iter()
            .map(|child| (child.agent_id, child.state))
            .collect::<Vec<_>>(),
        vec![(billing, CallTreeNodeState::Read)]
    );
    assert_eq!(
        tree.root.state,
        CallTreeNodeState::Partial,
        "the unread entry can be a call"
    );
}

/// The search finds the start of the invocation only as an omitted entry over the entry limit.
/// The walk does not read it, so it cannot tell whether the invocation started.
#[test]
async fn a_start_entry_over_the_entry_limit_leaves_its_node_partial() {
    let root_agent = agent(1);
    let invocation = Uuid::from_u128(0x10);
    let mut oplog = Oplog::new(root_agent);
    let started = oplog.started(invocation, "run");
    oplog.settled(invocation);
    oplog.omitted = HashMap::from([(started, ENTRY_LIMIT + 1)]);
    let mut server = FakeServer::new([(root_agent, oplog)]);
    server.max_entry_bytes = ENTRY_LIMIT;

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    let reads = server.entry_reads.lock().unwrap().clone();
    assert!(!reads.contains(&(root_agent.0, started)), "{reads:?}");
    assert_eq!(
        (tree.root.state, tree.root.start_index),
        (CallTreeNodeState::Partial, None)
    );
}

/// The oplog ends before the invocation settles, after an omitted entry over the entry limit.
/// The walk does not read the entry, which can be a call of the invocation.
#[test]
async fn an_unsettled_invocation_with_an_entry_over_the_entry_limit_is_partial() {
    let root_agent = agent(1);
    let invocation = Uuid::from_u128(0x10);
    let mut oplog = Oplog::new(root_agent);
    let started = oplog.started(invocation, "run");
    let large = oplog.host_call(Owner::Anchor(started), "a large unrelated request");
    oplog.omitted = HashMap::from([(large, ENTRY_LIMIT + 1)]);
    let mut server = FakeServer::new([(root_agent, oplog)]);
    server.max_entry_bytes = ENTRY_LIMIT;

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    let reads = server.entry_reads.lock().unwrap().clone();
    assert!(!reads.contains(&(root_agent.0, large)), "{reads:?}");
    assert_eq!(
        (tree.root.state, tree.root.start_index),
        (CallTreeNodeState::Partial, Some(started))
    );
}

/// The entries of the agent expired up to after the start of the invocation. A search starts at
/// the retained start of the oplog, so it does not find the start, and the walk cannot tell
/// whether the invocation started.
#[test]
async fn an_invocation_whose_start_expired_is_partial() {
    let root_agent = agent(1);
    let invocation = Uuid::from_u128(0x10);
    let missing = Uuid::from_u128(0x11);
    let mut oplog = Oplog::new(root_agent);
    oplog.started(invocation, "run");
    oplog.settled(invocation);
    let later = oplog.host_call(Owner::Anchor(1), "later work");
    oplog.retained_start = later;
    let server = FakeServer::new([(root_agent, oplog)]);

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    assert_eq!(
        (tree.root.state, tree.root.start_index),
        (CallTreeNodeState::Partial, None)
    );

    // Only the `Create` entry expired, which is not the start of an invocation.
    let mut oplog = Oplog::new(root_agent);
    oplog.started(invocation, "run");
    oplog.settled(invocation);
    oplog.retained_start = 2;
    let server = FakeServer::new([(root_agent, oplog)]);

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(missing)),
            10,
        )
        .await;

    assert_eq!(
        (tree.root.state, tree.root.start_index),
        (CallTreeNodeState::NotStarted, None)
    );
}

/// Billing was deleted and created again after Chat called it. The walk derives the callee's
/// invocation ID from Billing's current fingerprint, which is not the fingerprint at the call, so
/// the derived ID is not the ID of the invocation that the call started.
#[test]
async fn an_awaited_callee_created_again_after_the_call_has_no_invocation_id() {
    let root_agent = agent(1);
    let billing = agent(2);
    let invocation = Uuid::from_u128(0x10);
    let mut oplog = Oplog::new(root_agent);
    let started = oplog.started(invocation, "run");
    let call = oplog.awaited_call(Owner::Anchor(started), billing, "charge", 0x20);
    oplog.await_end(call, Ok(SchemaValue::String("charged".into())));
    oplog.settled(invocation);
    // The oplog of the new incarnation of Billing has another invocation only.
    let later = Uuid::from_u128(0x30);
    let mut billing_oplog = Oplog::new(billing);
    billing_oplog.started(later, "charge");
    billing_oplog.settled(later);
    let server = FakeServer::new([(root_agent, oplog), (billing, billing_oplog)]);

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    assert_eq!(tree.root.state, CallTreeNodeState::Read);
    assert_eq!(
        tree.root
            .children
            .iter()
            .map(|child| (child.agent_id, child.invocation_id.clone(), child.state))
            .collect::<Vec<_>>(),
        vec![(billing, None, CallTreeNodeState::Partial)]
    );
}

/// The `Start` of an awaited call records that the host denied the call before it ran, so the
/// callee never received it.
#[test]
async fn a_denied_awaited_call_is_not_started_and_has_no_invocation_id() {
    let root_agent = agent(1);
    let billing = agent(2);
    let invocation = Uuid::from_u128(0x10);
    let mut oplog = Oplog::new(root_agent);
    let started = oplog.started(invocation, "run");
    let call = oplog.awaited_call(Owner::Anchor(started), billing, "charge", 0x20);
    oplog.deny(call);
    oplog.await_end(
        call,
        Err(SerializableRpcError::Denied {
            details: "the policy denies the call".to_string(),
        }),
    );
    oplog.settled(invocation);
    let server = FakeServer::new([(root_agent, oplog), (billing, Oplog::new(billing))]);

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    assert_eq!(tree.root.state, CallTreeNodeState::Read);
    assert_eq!(
        tree.root
            .children
            .iter()
            .map(|child| (child.agent_id, child.invocation_id.clone(), child.state))
            .collect::<Vec<_>>(),
        vec![(billing, None, CallTreeNodeState::NotStarted)]
    );
}

/// The host can deny the result of an awaited call after the callee ran, for example when the
/// caller may not hold a secret that the result returns. The `End` records the denial, but the
/// `Start` does not, so the walk reads the callee.
#[test]
async fn an_awaited_call_whose_result_was_denied_shows_the_callee() {
    let root_agent = agent(1);
    let billing = agent(2);
    let invocation = Uuid::from_u128(0x10);
    let mut oplog = Oplog::new(root_agent);
    let started = oplog.started(invocation, "run");
    let call = oplog.awaited_call(Owner::Anchor(started), billing, "charge", 0x20);
    oplog.await_end(
        call,
        Err(SerializableRpcError::Denied {
            details: "permission denied".to_string(),
        }),
    );
    oplog.settled(invocation);
    let server = FakeServer::new([
        (root_agent, oplog),
        (billing, callee_oplog(billing, "charge", 0x20)),
    ]);

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    assert_eq!(
        tree.root
            .children
            .iter()
            .map(|child| (child.agent_id, child.invocation_id.clone(), child.state))
            .collect::<Vec<_>>(),
        vec![(
            billing,
            Some(awaited_id(billing, "charge", 0x20).to_string()),
            CallTreeNodeState::Read
        )]
    );
}

/// The `End` of a trigger records the callee's invocation ID, which the callee derived from the
/// call's request key and its fingerprint at the call. Billing was deleted and created again
/// after the call, so its current fingerprint derives another ID, and the walk cannot tell
/// whether the recorded invocation started. Receipt is the same incarnation, and its invocation
/// is still pending.
#[test]
async fn a_trigger_callee_created_again_after_the_call_is_partial() {
    let root_agent = agent(1);
    let billing = agent(2);
    let receipt = agent(3);
    let invocation = Uuid::from_u128(0x10);
    let mut oplog = Oplog::new(root_agent);
    let started = oplog.started(invocation, "run");
    let recreated = oplog.agent_call(
        GolemRpcWasmRpcTrigger::FQFN,
        Owner::Anchor(started),
        billing,
        "charge",
        0x20,
    );
    let earlier_incarnation =
        request_key(0x20).finalize(billing, AgentFingerprint(Uuid::from_u128(0x9999)), "charge");
    oplog.trigger_end(recreated, Ok(earlier_incarnation.clone()));
    let pending = oplog.agent_call(
        GolemRpcWasmRpcTrigger::FQFN,
        Owner::Anchor(started),
        receipt,
        "send",
        0x21,
    );
    oplog.trigger_end(pending, Ok(awaited_id(receipt, "send", 0x21)));
    oplog.settled(invocation);
    let server = FakeServer::new([
        (root_agent, oplog),
        (billing, Oplog::new(billing)),
        (receipt, Oplog::new(receipt)),
    ]);

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    assert_eq!(
        tree.root
            .children
            .iter()
            .map(|child| (child.agent_id, child.invocation_id.clone(), child.state))
            .collect::<Vec<_>>(),
        vec![
            (
                billing,
                Some(earlier_incarnation.to_string()),
                CallTreeNodeState::Partial
            ),
            (
                receipt,
                Some(awaited_id(receipt, "send", 0x21).to_string()),
                CallTreeNodeState::NotStarted
            ),
        ]
    );
}

#[test]
async fn a_streaming_method_call_is_read_at_its_terminal_although_a_long_history_follows() {
    let root_agent = agent(1);
    let billing = agent(2);
    let invocation = Uuid::from_u128(0x10);
    let other = Uuid::from_u128(0x11);
    let mut oplog = Oplog::new(root_agent);
    let started = oplog.started(invocation, "stream");
    // Another invocation of the agent ends before the call; its terminal does not end the read.
    oplog.started(other, "ping");
    oplog.finished(other, false);
    oplog.awaited_call(Owner::Anchor(started), billing, "charge", 0x20);
    // A method whose result type contains a stream records its terminal after its work and
    // writes no `AgentInvocationSettled`. The page omits the terminal, as it omits a large result.
    let terminal = oplog.finished(invocation, false);
    oplog.omitted.insert(terminal, 1 << 20);
    for _ in 0..20 {
        oplog.host_call(Owner::Anchor(1), "later work");
    }
    let mut server = FakeServer::new([
        (root_agent, oplog),
        (billing, callee_oplog(billing, "charge", 0x20)),
    ]);
    // The allowance reaches the terminal, and ends long before the end of the oplog.
    server.scan_entries = 8;

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    assert!(tree.complete);
    assert_eq!(tree.root.state, CallTreeNodeState::Read);
    let children: Vec<_> = tree
        .root
        .children
        .iter()
        .map(|child| (child.invocation_id.clone(), child.state))
        .collect();
    assert_eq!(
        children,
        vec![(
            Some(awaited_id(billing, "charge", 0x20).to_string()),
            CallTreeNodeState::Read
        )]
    );
}

#[test]
async fn an_external_tool_invocation_is_read_at_its_terminal_although_a_long_history_follows() {
    let root_agent = agent(1);
    let billing = agent(2);
    let receipt = agent(3);
    let invocation = Uuid::from_u128(0x10);
    let other = Uuid::from_u128(0x11);
    let mut oplog = Oplog::new(root_agent);
    let started = oplog.started_external_tool(invocation, "checkout");
    let body = oplog.start(
        GolemEntityInvoke::FQFN,
        Owner::Scope(started),
        "tool".to_string().into_typed_schema_value().unwrap(),
    );
    oplog.awaited_call(Owner::Anchor(body), billing, "charge", 0x20);
    // The tool body records its own failure, and another invocation of the agent fails; neither
    // entry ends the read.
    oplog.tool_failed(invocation, body);
    oplog.failed(other, false);
    oplog.awaited_call(Owner::Anchor(started), receipt, "send", 0x21);
    // An external tool invocation records its terminal after its work and writes no
    // `AgentInvocationSettled`. The page omits the terminal, as it omits a large entry.
    let terminal = oplog.failed(invocation, false);
    oplog.omitted.insert(terminal, 1 << 20);
    for _ in 0..20 {
        oplog.host_call(Owner::Anchor(1), "later work");
    }
    let mut server = FakeServer::new([
        (root_agent, oplog),
        (billing, callee_oplog(billing, "charge", 0x20)),
        (receipt, callee_oplog(receipt, "send", 0x21)),
    ]);
    // The allowance reaches the terminal, and ends long before the end of the oplog.
    server.scan_entries = 9;

    let tree = server
        .trace(
            &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
            10,
        )
        .await;

    assert!(tree.complete);
    assert_eq!(tree.root.state, CallTreeNodeState::Read);
    let children: Vec<_> = tree
        .root
        .children
        .iter()
        .map(|child| (child.call, child.invocation_id.clone(), child.state))
        .collect();
    assert_eq!(
        children,
        vec![
            (Some(CallTreeCall::Tool), None, CallTreeNodeState::Read),
            (
                Some(CallTreeCall::Await),
                Some(awaited_id(receipt, "send", 0x21).to_string()),
                CallTreeNodeState::Read
            ),
        ]
    );
    assert_eq!(tree.root.children[0].children.len(), 1);
}

/// A terminal that awaits no settlement ends the read, but the walk does not read an entry over
/// its entry limit. The node stays partial when such an entry comes before the terminal, or when
/// the terminal itself is over the limit.
#[test]
async fn a_terminal_that_awaits_no_settlement_does_not_read_an_entry_over_the_entry_limit() {
    for large_terminal in [false, true] {
        let root_agent = agent(1);
        let billing = agent(2);
        let invocation = Uuid::from_u128(0x10);
        let mut oplog = Oplog::new(root_agent);
        let started = oplog.started(invocation, "run");
        oplog.awaited_call(Owner::Anchor(started), billing, "charge", 0x20);
        let large = oplog.host_call(Owner::Anchor(started), "a large request");
        let terminal = oplog.finished(invocation, false);
        for _ in 0..20 {
            oplog.host_call(Owner::Anchor(1), "later work");
        }
        oplog.omitted = if large_terminal {
            HashMap::from([(terminal, ENTRY_LIMIT + 1)])
        } else {
            HashMap::from([(large, ENTRY_LIMIT + 1)])
        };
        let mut server = FakeServer::new([
            (root_agent, oplog),
            (billing, callee_oplog(billing, "charge", 0x20)),
        ]);
        server.max_entry_bytes = ENTRY_LIMIT;
        // The allowance reaches the terminal, and ends long before the end of the oplog.
        server.scan_entries = 8;

        let tree = server
            .trace(
                &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
                10,
            )
            .await;

        let reads = server.entry_reads.lock().unwrap().clone();
        let unread = if large_terminal { terminal } else { large };
        assert!(
            !reads.contains(&(root_agent.0, unread)),
            "large terminal: {large_terminal}, {reads:?}"
        );
        assert_eq!(
            tree.root.state,
            CallTreeNodeState::Partial,
            "large terminal: {large_terminal}"
        );
        assert_eq!(
            tree.root
                .children
                .iter()
                .map(|child| (child.agent_id, child.state))
                .collect::<Vec<_>>(),
            vec![(billing, CallTreeNodeState::Read)]
        );
    }
}

/// The walk cannot tell from the page whose terminal an omitted terminal entry over the entry
/// limit is, but such an entry is no call. The settlement of the invocation, or its terminal that
/// awaits no settlement, still ends the read; only the end of the oplog leaves the node partial,
/// because the unread terminal can await a settlement. An entity body records no terminal of the
/// invocation, so the walk does not read its failure.
#[test]
async fn a_terminal_over_the_entry_limit_does_not_leave_a_closed_node_partial() {
    type Terminal = fn(&mut Oplog, Uuid, bool) -> u64;
    let terminals: [(&str, Terminal); 2] =
        [("finished", Oplog::finished), ("failed", Oplog::failed)];
    let root_agent = agent(1);
    let billing = agent(2);
    let invocation = Uuid::from_u128(0x10);
    let other = Uuid::from_u128(0x11);
    let trace = async |oplog: Oplog| {
        let mut server = FakeServer::new([
            (root_agent, oplog),
            (billing, callee_oplog(billing, "charge", 0x20)),
        ]);
        server.max_entry_bytes = ENTRY_LIMIT;
        server.scan_entries = 10;
        let tree = server
            .trace(
                &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
                10,
            )
            .await;
        let reads = server.entry_reads.lock().unwrap().clone();
        let states = tree
            .root
            .children
            .iter()
            .map(|child| (child.agent_id, child.state))
            .collect::<Vec<_>>();
        (tree.root.state, states, reads)
    };
    let called = vec![(billing, CallTreeNodeState::Read)];

    for (kind, terminal) in terminals {
        // The terminal awaits a settlement, background work makes a call, and the settlement
        // follows.
        let mut oplog = Oplog::new(root_agent);
        let started = oplog.started(invocation, "run");
        let large = terminal(&mut oplog, invocation, true);
        oplog.awaited_call(Owner::Anchor(started), billing, "charge", 0x20);
        oplog.settled(invocation);
        oplog.omitted = HashMap::from([(large, ENTRY_LIMIT + 1)]);
        let (state, children, _) = trace(oplog).await;
        assert_eq!(
            (state, children),
            (CallTreeNodeState::Read, called.clone()),
            "settled after an unread {kind} terminal"
        );

        // The terminal of another invocation comes before the terminal of the invocation.
        let mut oplog = Oplog::new(root_agent);
        let started = oplog.started(invocation, "run");
        oplog.started(other, "ping");
        let large = terminal(&mut oplog, other, true);
        oplog.awaited_call(Owner::Anchor(started), billing, "charge", 0x20);
        oplog.finished(invocation, false);
        for _ in 0..20 {
            oplog.host_call(Owner::Anchor(1), "later work");
        }
        oplog.omitted = HashMap::from([(large, ENTRY_LIMIT + 1)]);
        let (state, children, _) = trace(oplog).await;
        assert_eq!(
            (state, children),
            (CallTreeNodeState::Read, called.clone()),
            "an unread {kind} terminal of another invocation"
        );

        // The oplog ends after the unread terminal, which can await a settlement.
        for awaits_settlement in [false, true] {
            let mut oplog = Oplog::new(root_agent);
            let started = oplog.started(invocation, "run");
            oplog.awaited_call(Owner::Anchor(started), billing, "charge", 0x20);
            let large = terminal(&mut oplog, invocation, awaits_settlement);
            oplog.omitted = HashMap::from([(large, ENTRY_LIMIT + 1)]);
            let (state, children, _) = trace(oplog).await;
            assert_eq!(
                (state, children),
                (CallTreeNodeState::Partial, called.clone()),
                "the oplog ends after an unread {kind} terminal, awaits: {awaits_settlement}"
            );
        }
    }

    // An entity body fails with a large error, and the oplog ends before the terminal of the
    // invocation.
    for size in [ENTRY_LIMIT, ENTRY_LIMIT + 1] {
        let mut oplog = Oplog::new(root_agent);
        let started = oplog.started_external_tool(invocation, "checkout");
        let body = oplog.start(
            GolemEntityInvoke::FQFN,
            Owner::Scope(started),
            "tool".to_string().into_typed_schema_value().unwrap(),
        );
        oplog.awaited_call(Owner::Anchor(body), billing, "charge", 0x20);
        let tool_failed = oplog.tool_failed(invocation, body);
        oplog.omitted = HashMap::from([(tool_failed, size)]);
        let (state, children, reads) = trace(oplog).await;
        assert!(
            !reads.contains(&(root_agent.0, tool_failed)),
            "size {size}: {reads:?}"
        );
        assert_eq!(
            (state, children),
            (
                CallTreeNodeState::Read,
                vec![(root_agent, CallTreeNodeState::Read)]
            ),
            "an entity failure of size {size}"
        );
    }
}

/// A page omits an entry that is larger than the inline limit of the server, also a small one.
/// The walk reads an omitted settlement, and only the settlement of the invocation closes a node
/// whose terminal awaits it. A settlement that the walk cannot read is no call, so it does not
/// leave the node partial. Before the terminal, the walk does not read an omitted settlement.
#[test]
async fn an_omitted_settlement_closes_its_invocation_only() {
    type Terminal = fn(&mut Oplog, Uuid, bool) -> u64;
    let terminals: [(&str, Terminal); 2] =
        [("finished", Oplog::finished), ("failed", Oplog::failed)];
    for (kind, terminal) in terminals {
        for settled in [false, true] {
            let root_agent = agent(1);
            let billing = agent(2);
            let invocation = Uuid::from_u128(0x10);
            let other = Uuid::from_u128(0x11);
            let large = Uuid::from_u128(0x12);
            let early = Uuid::from_u128(0x13);
            let mut oplog = Oplog::new(root_agent);
            let started = oplog.started(invocation, "run");
            oplog.started(other, "ping");
            oplog.started(large, "pong");
            oplog.started(early, "peek");
            let early_settled = oplog.settled(early);
            let terminal_index = terminal(&mut oplog, invocation, true);
            oplog.awaited_call(Owner::Anchor(started), billing, "charge", 0x20);
            let mut omitted = HashMap::from([
                (early_settled, 10),
                (terminal_index, 10),
                (oplog.settled(other), 10),
                (oplog.settled(large), ENTRY_LIMIT + 1),
            ]);
            if settled {
                omitted.insert(oplog.settled(invocation), 10);
            }
            oplog.omitted = omitted;
            let mut server = FakeServer::new([
                (root_agent, oplog),
                (billing, callee_oplog(billing, "charge", 0x20)),
            ]);
            server.max_entry_bytes = ENTRY_LIMIT;

            let tree = server
                .trace(
                    &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
                    10,
                )
                .await;

            let expected = if settled {
                CallTreeNodeState::Read
            } else {
                CallTreeNodeState::Partial
            };
            assert_eq!(
                tree.root.state, expected,
                "{kind} terminal, settled: {settled}"
            );
            assert_eq!(
                tree.root
                    .children
                    .iter()
                    .map(|child| (child.agent_id, child.state))
                    .collect::<Vec<_>>(),
                vec![(billing, CallTreeNodeState::Read)]
            );
            let reads = server.entry_reads.lock().unwrap().clone();
            assert!(
                !reads.contains(&(root_agent.0, early_settled)),
                "{kind} terminal, settled: {settled}: the settlement before the terminal is not read: {reads:?}"
            );
        }
    }
}

#[test]
async fn an_invocation_that_awaits_its_settlement_and_has_none_is_partial() {
    type Terminal = fn(&mut Oplog, Uuid, bool) -> u64;
    let terminals: [(&str, Terminal); 2] =
        [("finished", Oplog::finished), ("failed", Oplog::failed)];
    for (kind, terminal) in terminals {
        for (history, settled) in [("long", false), ("none", false), ("none", true)] {
            let root_agent = agent(1);
            let billing = agent(2);
            let invocation = Uuid::from_u128(0x10);
            let mut oplog = Oplog::new(root_agent);
            let started = oplog.started(invocation, "run");
            oplog.awaited_call(Owner::Anchor(started), billing, "charge", 0x20);
            // The result was recorded at the return: background work of the invocation can
            // follow.
            terminal(&mut oplog, invocation, true);
            if history == "long" {
                for _ in 0..20 {
                    oplog.host_call(Owner::Anchor(1), "later work");
                }
            }
            if settled {
                oplog.settled(invocation);
            }
            let mut server = FakeServer::new([
                (root_agent, oplog),
                (billing, callee_oplog(billing, "charge", 0x20)),
            ]);
            server.scan_entries = 8;

            let tree = server
                .trace(
                    &OwnedInvocationId::new(root_agent, InvocationId(invocation)),
                    10,
                )
                .await;

            let expected = if settled {
                CallTreeNodeState::Read
            } else {
                CallTreeNodeState::Partial
            };
            assert_eq!(
                tree.root.state, expected,
                "{kind} terminal, {history} history after it, settled: {settled}"
            );
            let children: Vec<_> = tree
                .root
                .children
                .iter()
                .map(|child| (child.invocation_id.clone(), child.state))
                .collect();
            assert_eq!(
                children,
                vec![(
                    Some(awaited_id(billing, "charge", 0x20).to_string()),
                    CallTreeNodeState::Read
                )]
            );
        }
    }
}

#[test]
async fn from_root_climbs_from_a_pending_invocation_through_a_tool_body_to_the_root() {
    let chain = Chain::new(0);
    let (i1, s4) = (chain.i1.clone(), chain.s4.clone());
    let server = chain.server();

    let from_root = server.trace_from_root(&s4, 10).await;

    let mut expected = server.trace(&i1, 10).await;
    let tool = &mut expected.root.children[0].children[0];
    assert_eq!(tool.call, Some(CallTreeCall::Tool));
    let receipt = &mut tool.children[0];
    assert_eq!(
        (receipt.invocation_id.clone(), receipt.state),
        (Some(s4.to_string()), CallTreeNodeState::NotStarted)
    );
    receipt.traced = true;
    assert_eq!(from_root, expected);
    assert_eq!(from_root.stopped_at, None);
}

#[test]
async fn from_root_stops_below_a_parent_that_the_reader_may_not_read() {
    for refused in [Some(Refused::Search), None] {
        let mut chain = Chain::new(0);
        let (billing, i2, s4) = (chain.billing, chain.i2.clone(), chain.s4.clone());
        match refused {
            Some(refused) => chain.oplog(billing).refused = Some(refused),
            None => chain.oplogs.retain(|(agent_id, _)| *agent_id != billing),
        }
        let server = chain.server();

        let tree = server.trace_from_root(&s4, 10).await;

        assert_eq!(
            tree.stopped_at,
            Some(CallTreeStop {
                agent_id: Some(billing),
                invocation_id: Some(i2.to_string()),
                reason: CallTreeStopReason::Opaque,
            })
        );
        assert!(tree.complete);
        assert_eq!(ids(&tree.root), vec![(Some(s4.to_string()), true)]);
    }
}

#[test]
async fn from_root_stops_at_a_parent_whose_start_it_does_not_find() {
    let mut chain = Chain::new(0);
    let (chat, i1, i2, s4) = (
        chain.chat,
        chain.i1.clone(),
        chain.i2.clone(),
        chain.s4.clone(),
    );
    // The start of I-1 expired.
    chain.oplog(chat).retained_start = 3;
    let server = chain.server();

    let tree = server.trace_from_root(&s4, 10).await;

    assert_eq!(
        tree.stopped_at,
        Some(CallTreeStop {
            agent_id: Some(chat),
            invocation_id: Some(i1.to_string()),
            reason: CallTreeStopReason::Partial,
        })
    );
    assert_eq!(tree.root.invocation_id, Some(i2.to_string()));
    assert_eq!(
        ids(&tree.root),
        vec![
            (Some(i2.to_string()), false),
            (None, false),
            (Some(s4.to_string()), true)
        ]
    );
}

#[test]
async fn from_root_stops_at_agent_work() {
    let receipt = agent(3);
    let s4 = OwnedInvocationId::new(receipt, InvocationId(Uuid::from_u128(0x40)));
    let mut oplog = Oplog::new(receipt);
    oplog.started_by(
        s4.uuid(),
        "send",
        Some(ParentInvocation::AgentWork(agent(2))),
    );
    oplog.settled(s4.uuid());
    let server = FakeServer::new([(receipt, oplog)]);

    let tree = server.trace_from_root(&s4, 10).await;

    assert_eq!(
        tree.stopped_at,
        Some(CallTreeStop {
            agent_id: Some(agent(2)),
            invocation_id: None,
            reason: CallTreeStopReason::AgentWork,
        })
    );
    assert_eq!(ids(&tree.root), vec![(Some(s4.to_string()), true)]);
}

#[test]
async fn from_root_stops_at_a_standalone_tool() {
    let (a, b) = (agent(1), agent(2));
    let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
    let ib = awaited_id(b, "run", 0x21);
    let tool = OwnedInvocationId::new(
        golem_common::model::InvocationOwner::Tool("search".parse().unwrap()),
        InvocationId(Uuid::from_u128(0x30)),
    );
    let mut a_oplog = Oplog::new(a);
    let started = a_oplog.started_by(
        ia.uuid(),
        "run",
        Some(ParentInvocation::Invocation(tool.clone())),
    );
    a_oplog.awaited_call(Owner::Anchor(started), b, "run", 0x21);
    a_oplog.settled(ia.uuid());
    let mut b_oplog = Oplog::new(b);
    b_oplog.started_by(
        ib.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ia.clone())),
    );
    b_oplog.settled(ib.uuid());
    let server = FakeServer::new([(a, a_oplog), (b, b_oplog)]);

    let tree = server.trace_from_root(&ib, 10).await;

    assert_eq!(
        tree.stopped_at,
        Some(CallTreeStop {
            agent_id: None,
            invocation_id: Some(tool.to_string()),
            reason: CallTreeStopReason::StandaloneTool,
        })
    );
    assert_eq!(
        ids(&tree.root),
        vec![(Some(ia.to_string()), false), (Some(ib.to_string()), true)]
    );
}

#[test]
async fn from_root_stops_at_parents_that_form_a_loop() {
    let (a, b) = (agent(1), agent(2));
    let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
    let ib = OwnedInvocationId::new(b, InvocationId(Uuid::from_u128(0x20)));
    let mut a_oplog = Oplog::new(a);
    a_oplog.started_by(
        ia.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ib.clone())),
    );
    a_oplog.settled(ia.uuid());
    let mut b_oplog = Oplog::new(b);
    b_oplog.started_by(
        ib.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ia.clone())),
    );
    b_oplog.settled(ib.uuid());
    let server = FakeServer::new([(a, a_oplog), (b, b_oplog)]);

    // The climb stops at I-A, which it already passed, and the walk down starts at I-B. The oplog
    // of B has no call to A, so the walk down starts again at I-A, below I-B.
    let tree = server.trace_from_root(&ia, 10).await;

    assert_eq!(
        tree.stopped_at,
        Some(CallTreeStop {
            agent_id: Some(b),
            invocation_id: Some(ib.to_string()),
            reason: CallTreeStopReason::Partial,
        })
    );
    assert_eq!(ids(&tree.root), vec![(Some(ia.to_string()), true)]);
}

#[test]
async fn from_root_stops_at_a_loop_whose_tree_fits_the_node_limit_exactly() {
    let (a, b) = (agent(1), agent(2));
    let ia = awaited_id(a, "run", 0x11);
    let ib = awaited_id(b, "run", 0x21);

    // I-A is its own parent. Its tree has one node, unless I-A calls B, which does not fit.
    for calls_b in [false, true] {
        let mut a_oplog = Oplog::new(a);
        let started = a_oplog.started_by(
            ia.uuid(),
            "run",
            Some(ParentInvocation::Invocation(ia.clone())),
        );
        if calls_b {
            a_oplog.awaited_call(Owner::Anchor(started), b, "run", 0x21);
        }
        a_oplog.settled(ia.uuid());
        let server = FakeServer::new([(a, a_oplog), (b, callee_oplog(b, "run", 0x21))]);

        let tree = server.trace_from_root(&ia, 1).await;

        assert_eq!(
            tree.stopped_at,
            Some(CallTreeStop {
                agent_id: Some(a),
                invocation_id: Some(ia.to_string()),
                reason: CallTreeStopReason::Partial,
            }),
            "calls B: {calls_b}"
        );
        assert_eq!(ids(&tree.root), vec![(Some(ia.to_string()), true)]);
        assert_eq!(tree.complete, !calls_b, "calls B: {calls_b}");
    }

    // The parents of I-A and I-B form a loop, and I-B calls A. The tree of I-B fits two nodes.
    let mut a_oplog = Oplog::new(a);
    a_oplog.started_by(
        ia.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ib.clone())),
    );
    a_oplog.settled(ia.uuid());
    let mut b_oplog = Oplog::new(b);
    let started = b_oplog.started_by(
        ib.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ia.clone())),
    );
    b_oplog.awaited_call(Owner::Anchor(started), a, "run", 0x11);
    b_oplog.settled(ib.uuid());
    let server = FakeServer::new([(a, a_oplog), (b, b_oplog)]);

    let exact = server.trace_from_root(&ia, 2).await;

    assert_eq!(
        ids(&exact.root),
        vec![(Some(ib.to_string()), false), (Some(ia.to_string()), true)]
    );
    assert!(exact.complete);
    assert_eq!(exact, server.trace_from_root(&ia, 10).await);
}

#[test]
async fn from_root_keeps_room_for_the_path_under_the_node_limit() {
    let chain = Chain::new(5);
    let (chat, i1, i2, s4) = (
        chain.chat,
        chain.i1.clone(),
        chain.i2.clone(),
        chain.s4.clone(),
    );
    let first_audit = awaited_id(agent(4), "log", 0x30);
    let server = chain.server();

    // The tree keeps a place for I-2 and S-4, so one call to Audit fits. The tool that holds S-4
    // comes after the calls to Audit, and the tree shows it although it did not fit.
    let tree = server.trace_from_root(&s4, 4).await;
    assert!(!tree.complete);
    assert_eq!(tree.stopped_at, None);
    assert_eq!(tree.root.children[0].state, CallTreeNodeState::Partial);
    assert_eq!(
        ids(&tree.root),
        vec![
            (Some(i1.to_string()), false),
            (Some(i2.to_string()), false),
            (Some(first_audit.to_string()), false),
            (None, false),
            (Some(s4.to_string()), true),
        ]
    );

    // The climb has room for S-4 and I-2 only.
    let tree = server.trace_from_root(&s4, 2).await;
    assert!(!tree.complete);
    assert_eq!(
        tree.stopped_at,
        Some(CallTreeStop {
            agent_id: Some(chat),
            invocation_id: Some(i1.to_string()),
            reason: CallTreeStopReason::Partial,
        })
    );
    assert_eq!(
        ids(&tree.root),
        vec![
            (Some(i2.to_string()), false),
            (None, false),
            (Some(s4.to_string()), true)
        ]
    );
}

#[test]
async fn from_root_shows_a_tool_on_the_path_besides_the_node_limit() {
    let chain = Chain::new(0);
    let (i1, i2, s4) = (chain.i1.clone(), chain.i2.clone(), chain.s4.clone());
    let server = chain.server();

    // The limit has room for the path only. The tool that holds S-4 does not count toward it,
    // and the tree omits no call.
    let tree = server.trace_from_root(&s4, 3).await;

    assert!(tree.complete);
    assert_eq!(tree.root.children[0].state, CallTreeNodeState::Read);
    assert_eq!(
        ids(&tree.root),
        vec![
            (Some(i1.to_string()), false),
            (Some(i2.to_string()), false),
            (None, false),
            (Some(s4.to_string()), true),
        ]
    );
}

#[test]
async fn from_root_does_not_count_a_tool_that_holds_the_path_toward_the_node_limit() {
    // A starts the tool T, which calls B, and then A calls C. The limit counts A, B and C.
    let (a, b, c) = (agent(1), agent(2), agent(3));
    let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
    let ib = awaited_id(b, "run", 0x21);
    let ic = awaited_id(c, "run", 0x31);
    let mut a_oplog = Oplog::new(a);
    let started = a_oplog.started(ia.uuid(), "run");
    let tool = a_oplog.start(
        GolemEntityInvoke::FQFN,
        Owner::Anchor(started),
        "tool".to_string().into_typed_schema_value().unwrap(),
    );
    a_oplog.awaited_call(Owner::Anchor(tool), b, "run", 0x21);
    a_oplog.awaited_call(Owner::Anchor(started), c, "run", 0x31);
    a_oplog.settled(ia.uuid());
    let mut b_oplog = Oplog::new(b);
    b_oplog.started_by(
        ib.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ia.clone())),
    );
    b_oplog.settled(ib.uuid());
    let server = FakeServer::new([
        (a, a_oplog),
        (b, b_oplog),
        (c, callee_oplog(c, "run", 0x31)),
    ]);

    let tree = server.trace_from_root(&ib, 3).await;

    assert!(tree.complete);
    assert_eq!(tree.root.state, CallTreeNodeState::Read);
    assert_eq!(
        ids(&tree.root),
        vec![
            (Some(ia.to_string()), false),
            (None, false),
            (Some(ib.to_string()), true),
            (Some(ic.to_string()), false)
        ]
    );
}

#[test]
async fn from_root_shows_a_call_through_a_custom_durable_operation_of_a_tool_that_holds_the_path() {
    let (a, b, c) = (agent(1), agent(2), agent(3));
    let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
    let ib = awaited_id(b, "run", 0x21);
    let ic = awaited_id(c, "run", 0x31);
    for later in ["call", "tool"] {
        // The tree has room for A and T1 besides the place of B, so it holds T2. A custom
        // durable operation of T2 calls B, which shows T1 and T2 and takes them off the limit,
        // and then makes another call or starts another tool, which fits.
        let mut a_oplog = Oplog::new(a);
        let started = a_oplog.started(ia.uuid(), "run");
        let t1 = a_oplog.start(
            GolemEntityInvoke::FQFN,
            Owner::Anchor(started),
            "outer".to_string().into_typed_schema_value().unwrap(),
        );
        let t2 = a_oplog.start(
            GolemEntityInvoke::FQFN,
            Owner::Anchor(t1),
            "inner".to_string().into_typed_schema_value().unwrap(),
        );
        let operation = a_oplog.host_call(Owner::Anchor(t2), "custom operation");
        a_oplog.awaited_call(Owner::Observed(operation), b, "run", 0x21);
        if later == "call" {
            a_oplog.awaited_call(Owner::Observed(operation), c, "run", 0x31);
        } else {
            a_oplog.start(
                GolemEntityInvoke::FQFN,
                Owner::Observed(operation),
                "later".to_string().into_typed_schema_value().unwrap(),
            );
        }
        a_oplog.settled(ia.uuid());
        let mut b_oplog = Oplog::new(b);
        b_oplog.started_by(
            ib.uuid(),
            "run",
            Some(ParentInvocation::Invocation(ia.clone())),
        );
        b_oplog.settled(ib.uuid());
        let server = FakeServer::new([
            (a, a_oplog),
            (b, b_oplog),
            (c, callee_oplog(c, "run", 0x31)),
        ]);

        let tree = server.trace_from_root(&ib, 3).await;

        assert!(tree.complete, "{later}");
        assert_eq!(tree.root.state, CallTreeNodeState::Read, "{later}");
        let later_node = match later {
            "call" => (Some(ic.to_string()), false),
            _ => (None, false),
        };
        assert_eq!(
            ids(&tree.root),
            vec![
                (Some(ia.to_string()), false),
                (None, false),
                (None, false),
                (Some(ib.to_string()), true),
                later_node,
            ],
            "{later}"
        );
    }
}

#[test]
async fn from_root_reports_a_call_below_a_held_tool_that_the_tree_omits() {
    let (a, b, c) = (agent(1), agent(2), agent(3));
    let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
    let ib = awaited_id(b, "run", 0x21);
    for omitted in ["call", "tool"] {
        // The tree has room for A and B only, so it holds the tool T. T makes another call or
        // starts another tool, and then calls B, which shows T.
        let mut a_oplog = Oplog::new(a);
        let started = a_oplog.started(ia.uuid(), "run");
        let tool = a_oplog.start(
            GolemEntityInvoke::FQFN,
            Owner::Anchor(started),
            "tool".to_string().into_typed_schema_value().unwrap(),
        );
        if omitted == "call" {
            a_oplog.awaited_call(Owner::Anchor(tool), c, "run", 0x31);
        } else {
            a_oplog.start(
                GolemEntityInvoke::FQFN,
                Owner::Anchor(tool),
                "inner".to_string().into_typed_schema_value().unwrap(),
            );
        }
        a_oplog.awaited_call(Owner::Anchor(tool), b, "run", 0x21);
        a_oplog.settled(ia.uuid());
        let mut b_oplog = Oplog::new(b);
        b_oplog.started_by(
            ib.uuid(),
            "run",
            Some(ParentInvocation::Invocation(ia.clone())),
        );
        b_oplog.settled(ib.uuid());
        let server = FakeServer::new([
            (a, a_oplog),
            (b, b_oplog),
            (c, callee_oplog(c, "run", 0x31)),
        ]);

        let tree = server.trace_from_root(&ib, 2).await;

        assert_eq!(
            ids(&tree.root),
            vec![
                (Some(ia.to_string()), false),
                (None, false),
                (Some(ib.to_string()), true)
            ],
            "{omitted}"
        );
        assert!(!tree.complete, "the tree omits the {omitted} below T");
        assert_eq!(tree.root.state, CallTreeNodeState::Partial, "{omitted}");
    }
}

#[test]
async fn from_root_that_reaches_the_node_limit_is_incomplete() {
    let (a, b, c) = (agent(1), agent(2), agent(3));
    let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
    let ib = awaited_id(b, "run", 0x20);
    let ic = awaited_id(c, "run", 0x21);
    let mut a_oplog = Oplog::new(a);
    let started = a_oplog.started(ia.uuid(), "run");
    a_oplog.awaited_call(Owner::Anchor(started), b, "run", 0x20);
    a_oplog.settled(ia.uuid());
    let mut b_oplog = Oplog::new(b);
    let started = b_oplog.started_by(
        ib.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ia.clone())),
    );
    b_oplog.awaited_call(Owner::Anchor(started), c, "run", 0x21);
    b_oplog.settled(ib.uuid());
    let mut c_oplog = Oplog::new(c);
    c_oplog.started_by(
        ic.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ib.clone())),
    );
    c_oplog.settled(ic.uuid());
    let server = FakeServer::new([(a, a_oplog), (b, b_oplog), (c, c_oplog)]);

    let tree = server.trace_from_root(&ic, 2).await;

    assert!(!tree.complete, "the climb had no room for I-A");
    assert_eq!(
        tree.stopped_at,
        Some(CallTreeStop {
            agent_id: Some(a),
            invocation_id: Some(ia.to_string()),
            reason: CallTreeStopReason::Partial,
        })
    );
    assert_eq!(
        ids(&tree.root),
        vec![(Some(ib.to_string()), false), (Some(ic.to_string()), true)]
    );
}

#[test]
async fn from_root_stops_at_a_constructor_whose_create_the_walk_down_does_not_show() {
    let (a, b, c) = (agent(1), agent(2), agent(3));
    let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
    let constructor = OwnedInvocationId::new(
        b,
        InvocationId::constructor(AgentFingerprint(fingerprint(b))),
    );
    let ic = awaited_id(c, "run", 0x21);
    let mut a_oplog = Oplog::new(a);
    a_oplog.started(ia.uuid(), "run");
    a_oplog.settled(ia.uuid());
    let mut b_oplog = Oplog::new(b);
    let started = b_oplog.started_invocation(
        constructor.uuid(),
        PublicAgentInvocation::AgentInitialization(AgentInitializationParameters {
            invocation_id: constructor.id(),
            constructor_parameters: empty_input(),
            trace_id: TraceId::generate(),
            trace_states: vec![],
            invocation_context: vec![],
            caller: anonymous(),
            parent_invocation: Some(PublicParentInvocation::from(&ParentInvocation::Invocation(
                ia.clone(),
            ))),
        }),
    );
    b_oplog.awaited_call(Owner::Anchor(started), c, "run", 0x21);
    b_oplog.settled(constructor.uuid());
    let mut c_oplog = Oplog::new(c);
    c_oplog.started_by(
        ic.uuid(),
        "run",
        Some(ParentInvocation::Invocation(constructor.clone())),
    );
    c_oplog.settled(ic.uuid());
    let server = FakeServer::new([(a, a_oplog), (b, b_oplog), (c, c_oplog)]);
    let stop = Some(CallTreeStop {
        agent_id: Some(a),
        invocation_id: Some(ia.to_string()),
        reason: CallTreeStopReason::Partial,
    });

    // With a limit of 2, the tree of B and C fits exactly: the constructor stops the climb, not
    // the limit.
    for max_nodes in [2, 10] {
        let tree = server.trace_from_root(&ic, max_nodes).await;
        assert_eq!(tree.stopped_at, stop, "max nodes: {max_nodes}");
        assert_eq!(
            ids(&tree.root),
            vec![
                (Some(constructor.to_string()), false),
                (Some(ic.to_string()), true)
            ],
            "the tree starts at the constructor of B and shows the call to C, max nodes: {max_nodes}"
        );
        assert!(tree.complete, "max nodes: {max_nodes}");
    }

    let tree = server.trace_from_root(&constructor, 10).await;
    assert_eq!(tree.stopped_at, stop);
    assert_eq!(
        ids(&tree.root),
        vec![
            (Some(constructor.to_string()), true),
            (Some(ic.to_string()), false)
        ]
    );
}

#[test]
async fn from_root_reads_past_the_settlement_of_a_parent_whose_late_task_made_the_call() {
    let (a, b, c) = (agent(1), agent(2), agent(3));
    let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
    let ib = awaited_id(b, "run", 0x21);
    let mut a_oplog = Oplog::new(a);
    let started = a_oplog.started(ia.uuid(), "run");
    a_oplog.finished(ia.uuid(), true);
    a_oplog.settled(ia.uuid());
    // A task that the invocation left running calls B after the settlement, and the next
    // invocation of A calls C.
    a_oplog.awaited_call(Owner::Anchor(started), b, "run", 0x21);
    let next = a_oplog.started(Uuid::from_u128(0x11), "next");
    a_oplog.awaited_call(Owner::Anchor(next), c, "run", 0x31);
    let mut b_oplog = Oplog::new(b);
    b_oplog.started_by(
        ib.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ia.clone())),
    );
    b_oplog.settled(ib.uuid());
    let server = FakeServer::new([
        (a, a_oplog),
        (b, b_oplog),
        (c, callee_oplog(c, "run", 0x31)),
    ]);

    let tree = server.trace_from_root(&ib, 10).await;
    assert_eq!(tree.stopped_at, None);
    assert!(tree.complete);
    assert_eq!(tree.root.state, CallTreeNodeState::Read);
    assert_eq!(
        ids(&tree.root),
        vec![(Some(ia.to_string()), false), (Some(ib.to_string()), true)],
        "the late call is below the invocation that left the task, and no call of the next \
         invocation is"
    );

    // The oplog of A does not have the call that B names as its parent's.
    let mut a_oplog = Oplog::new(a);
    a_oplog.started(ia.uuid(), "run");
    a_oplog.finished(ia.uuid(), true);
    a_oplog.settled(ia.uuid());
    let mut b_oplog = Oplog::new(b);
    b_oplog.started_by(
        ib.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ia.clone())),
    );
    b_oplog.settled(ib.uuid());
    let server = FakeServer::new([(a, a_oplog), (b, b_oplog)]);

    let tree = server.trace_from_root(&ib, 10).await;
    assert_eq!(
        tree.stopped_at,
        Some(CallTreeStop {
            agent_id: Some(a),
            invocation_id: Some(ia.to_string()),
            reason: CallTreeStopReason::Partial,
        }),
        "the walk down did not find the call on the path"
    );
    assert_eq!(ids(&tree.root), vec![(Some(ib.to_string()), true)]);

    // The late task triggers B, and B calls C.
    let ic = awaited_id(c, "run", 0x31);
    let mut a_oplog = Oplog::new(a);
    let started = a_oplog.started(ia.uuid(), "run");
    a_oplog.finished(ia.uuid(), true);
    a_oplog.settled(ia.uuid());
    let trigger = a_oplog.agent_call(
        GolemRpcWasmRpcTrigger::FQFN,
        Owner::Anchor(started),
        b,
        "run",
        0x21,
    );
    a_oplog.trigger_end(trigger, Ok(ib.clone()));
    let mut b_oplog = Oplog::new(b);
    let b_started = b_oplog.started_by(
        ib.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ia.clone())),
    );
    b_oplog.awaited_call(Owner::Anchor(b_started), c, "run", 0x31);
    b_oplog.settled(ib.uuid());
    let mut c_oplog = Oplog::new(c);
    c_oplog.started_by(
        ic.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ib.clone())),
    );
    c_oplog.settled(ic.uuid());
    let server = FakeServer::new([(a, a_oplog), (b, b_oplog), (c, c_oplog)]);

    let tree = server.trace_from_root(&ic, 10).await;
    assert_eq!(tree.root.state, CallTreeNodeState::Read);
    assert_eq!(
        ids(&tree.root),
        vec![
            (Some(ia.to_string()), false),
            (Some(ib.to_string()), false),
            (Some(ic.to_string()), true)
        ],
        "the tree shows the late trigger and the call of its callee"
    );
}

#[test]
async fn from_root_shows_only_the_late_call_on_the_path() {
    // A task that I-A left running calls a tool, B and C after I-A settled.
    let (a, b, c) = (agent(1), agent(2), agent(3));
    let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
    let ib = awaited_id(b, "run", 0x21);
    let ic = awaited_id(c, "run", 0x31);
    let mut a_oplog = Oplog::new(a);
    let started = a_oplog.started(ia.uuid(), "run");
    a_oplog.finished(ia.uuid(), true);
    a_oplog.settled(ia.uuid());
    a_oplog.start(
        GolemEntityInvoke::FQFN,
        Owner::Anchor(started),
        "tool".to_string().into_typed_schema_value().unwrap(),
    );
    a_oplog.awaited_call(Owner::Anchor(started), b, "run", 0x21);
    a_oplog.awaited_call(Owner::Anchor(started), c, "run", 0x31);
    let mut b_oplog = Oplog::new(b);
    b_oplog.started_by(
        ib.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ia.clone())),
    );
    b_oplog.settled(ib.uuid());
    let mut c_oplog = Oplog::new(c);
    c_oplog.started_by(
        ic.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ia.clone())),
    );
    c_oplog.settled(ic.uuid());
    let server = FakeServer::new([(a, a_oplog), (b, b_oplog), (c, c_oplog)]);

    // The tree of I-A ends at its settlement, and each trace adds only its own path to it.
    for traced in [&ib, &ic] {
        let tree = server.trace_from_root(traced, 10).await;
        assert!(tree.complete);
        assert_eq!(tree.root.state, CallTreeNodeState::Read);
        assert_eq!(
            ids(&tree.root),
            vec![
                (Some(ia.to_string()), false),
                (Some(traced.to_string()), true)
            ]
        );
    }
}

#[test]
async fn from_root_shows_a_trigger_on_the_path_in_a_full_tree() {
    let (a, b, d) = (agent(1), agent(2), agent(4));
    let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
    let ib = awaited_id(b, "run", 0x21);
    for sibling in ["call", "tool"] {
        // A triggers B, and starts another call or a tool before the `End` of the trigger. The
        // tree has room for A and B only.
        let mut a_oplog = Oplog::new(a);
        let started = a_oplog.started(ia.uuid(), "run");
        let trigger = a_oplog.agent_call(
            GolemRpcWasmRpcTrigger::FQFN,
            Owner::Anchor(started),
            b,
            "run",
            0x21,
        );
        if sibling == "call" {
            a_oplog.awaited_call(Owner::Anchor(started), d, "log", 0x41);
        } else {
            a_oplog.start(
                GolemEntityInvoke::FQFN,
                Owner::Anchor(started),
                "tool".to_string().into_typed_schema_value().unwrap(),
            );
        }
        a_oplog.trigger_end(trigger, Ok(ib.clone()));
        a_oplog.settled(ia.uuid());
        let mut b_oplog = Oplog::new(b);
        b_oplog.started_by(
            ib.uuid(),
            "run",
            Some(ParentInvocation::Invocation(ia.clone())),
        );
        b_oplog.settled(ib.uuid());
        let server = FakeServer::new([
            (a, a_oplog),
            (b, b_oplog),
            (d, callee_oplog(d, "log", 0x41)),
        ]);

        let tree = server.trace_from_root(&ib, 2).await;
        assert_eq!(
            ids(&tree.root),
            vec![(Some(ia.to_string()), false), (Some(ib.to_string()), true)],
            "the tree shows B, and not the {sibling} that did not fit"
        );
        assert_eq!(tree.root.state, CallTreeNodeState::Partial, "{sibling}");
        assert_eq!(
            tree.root.children[0].state,
            CallTreeNodeState::Read,
            "{sibling}"
        );
    }
}

#[test]
async fn from_root_crosses_a_trigger_on_the_path_whose_end_is_missing() {
    // A triggers B, and B calls C. B accepted the trigger, but A lost the acceptance before it
    // recorded the `End`, so only the climb gives the invocation of B.
    let (a, b, c) = (agent(1), agent(2), agent(3));
    let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
    let ib = awaited_id(b, "run", 0x21);
    let ic = awaited_id(c, "run", 0x31);
    let mut a_oplog = Oplog::new(a);
    let started = a_oplog.started(ia.uuid(), "run");
    a_oplog.agent_call(
        GolemRpcWasmRpcTrigger::FQFN,
        Owner::Anchor(started),
        b,
        "run",
        0x21,
    );
    a_oplog.settled(ia.uuid());
    let mut b_oplog = Oplog::new(b);
    let b_started = b_oplog.started_by(
        ib.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ia.clone())),
    );
    b_oplog.awaited_call(Owner::Anchor(b_started), c, "run", 0x31);
    b_oplog.settled(ib.uuid());
    let mut c_oplog = Oplog::new(c);
    c_oplog.started_by(
        ic.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ib.clone())),
    );
    c_oplog.settled(ic.uuid());
    let server = FakeServer::new([(a, a_oplog), (b, b_oplog), (c, c_oplog)]);

    let tree = server.trace_from_root(&ic, 10).await;

    assert!(tree.complete);
    assert_eq!(tree.stopped_at, None);
    assert_eq!(tree.root.children[0].state, CallTreeNodeState::Read);
    assert_eq!(
        ids(&tree.root),
        vec![
            (Some(ia.to_string()), false),
            (Some(ib.to_string()), false),
            (Some(ic.to_string()), true)
        ]
    );
}

#[test]
async fn from_root_shows_a_trigger_callee_created_again_after_the_climb_as_partial() {
    // A triggers B, and the climb reads the invocation of B. Then B is deleted and created
    // again, before the walk down reads it.
    let (a, b) = (agent(1), agent(2));
    let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
    let ib = awaited_id(b, "run", 0x21);
    for end in [true, false] {
        let mut a_oplog = Oplog::new(a);
        let started = a_oplog.started(ia.uuid(), "run");
        let trigger = a_oplog.agent_call(
            GolemRpcWasmRpcTrigger::FQFN,
            Owner::Anchor(started),
            b,
            "run",
            0x21,
        );
        if end {
            a_oplog.trigger_end(trigger, Ok(ib.clone()));
        }
        a_oplog.settled(ia.uuid());
        let mut b_oplog = Oplog::new(b);
        b_oplog.started_by(
            ib.uuid(),
            "run",
            Some(ParentInvocation::Invocation(ia.clone())),
        );
        b_oplog.settled(ib.uuid());
        let mut recreated = Oplog::new(b);
        let PublicOplogEntry::Create(create) = &mut recreated.entries[0].entry else {
            unreachable!("the first entry is Create")
        };
        create.instance_id = Uuid::from_u128(0xf2);
        b_oplog.recreated = Some(Box::new(recreated));
        let server = FakeServer::new([(a, a_oplog), (b, b_oplog)]);

        let tree = server.trace_from_root(&ib, 10).await;

        assert_eq!(
            ids(&tree.root),
            vec![(Some(ia.to_string()), false), (Some(ib.to_string()), true)],
            "end: {end}"
        );
        assert_eq!(
            tree.root.children[0].state,
            CallTreeNodeState::Partial,
            "the oplog of B has no start of the invocation because B was created again, end: {end}"
        );
    }
}

/// A calls B after four host calls, at oplog index 7, and B calls C.
struct LateCall {
    ia: OwnedInvocationId,
    ib: OwnedInvocationId,
    ic: OwnedInvocationId,
    oplogs: Vec<(AgentId, Oplog)>,
}

fn late_call() -> LateCall {
    let (a, b, c) = (agent(1), agent(2), agent(3));
    let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
    let ib = awaited_id(b, "run", 0x21);
    let ic = awaited_id(c, "run", 0x31);
    let mut a_oplog = Oplog::new(a);
    let started = a_oplog.started(ia.uuid(), "run");
    for n in 0..4 {
        a_oplog.host_call(Owner::Anchor(started), &format!("host call {n}"));
    }
    assert_eq!(
        a_oplog.awaited_call(Owner::Anchor(started), b, "run", 0x21),
        7
    );
    a_oplog.settled(ia.uuid());
    let mut b_oplog = Oplog::new(b);
    let b_started = b_oplog.started_by(
        ib.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ia.clone())),
    );
    b_oplog.awaited_call(Owner::Anchor(b_started), c, "run", 0x31);
    b_oplog.settled(ib.uuid());
    let mut c_oplog = Oplog::new(c);
    c_oplog.started_by(
        ic.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ib.clone())),
    );
    c_oplog.settled(ic.uuid());
    LateCall {
        ia,
        ib,
        ic,
        oplogs: vec![(a, a_oplog), (b, b_oplog), (c, c_oplog)],
    }
}

#[test]
async fn from_root_walks_down_again_below_a_call_on_the_path_that_the_scan_allowance_did_not_reach()
{
    // The first range read of A charges the 2 entries before its `Start`, so an allowance of 7
    // reaches the call at index 7, and an allowance of 6 stops before it.
    let LateCall { ia, ib, ic, oplogs } = late_call();
    let mut server = FakeServer::new(oplogs);
    server.scan_entries = 7;
    let tree = server.trace_from_root(&ic, 10).await;
    assert_eq!(tree.stopped_at, None);
    assert_eq!(
        ids(&tree.root),
        vec![
            (Some(ia.to_string()), false),
            (Some(ib.to_string()), false),
            (Some(ic.to_string()), true)
        ]
    );

    // The walk down starts again at B, the highest invocation of the path that it did not place.
    let LateCall { ia, ib, ic, oplogs } = late_call();
    let mut server = FakeServer::new(oplogs);
    server.scan_entries = 6;
    let tree = server.trace_from_root(&ic, 10).await;
    assert_eq!(
        tree.stopped_at,
        Some(CallTreeStop {
            agent_id: ia.agent_id().copied(),
            invocation_id: Some(ia.to_string()),
            reason: CallTreeStopReason::Partial,
        })
    );
    assert_eq!(tree.root.state, CallTreeNodeState::Read);
    assert_eq!(
        ids(&tree.root),
        vec![(Some(ib.to_string()), false), (Some(ic.to_string()), true)]
    );
}

/// A path of `parents` invocations and the traced invocation. Each parent awaits `fan_out`
/// siblings from oplog index 3 on, and then calls the next invocation of the path at index
/// `3 + fan_out`. A parent `n` for which `padded(n)` holds instead makes `fan_out + 1` host calls
/// that are not agent calls, and calls the next invocation at index `4 + fan_out`. Gives the
/// invocations of the path, the root first, the siblings, and the oplogs.
fn fan_out_path(
    parents: u128,
    fan_out: u128,
    padded: impl Fn(usize) -> bool,
) -> (Vec<OwnedInvocationId>, Vec<AgentId>, Vec<(AgentId, Oplog)>) {
    let mut path = vec![OwnedInvocationId::new(
        agent(1),
        InvocationId(Uuid::from_u128(0x10)),
    )];
    for n in 1..=parents {
        path.push(awaited_id(agent(n + 1), "run", 0x1000 + n));
    }
    let mut siblings = vec![];
    let mut oplogs = vec![];
    for (n, invocation) in path.iter().enumerate() {
        let agent_id = *invocation.agent_id().unwrap();
        let mut oplog = Oplog::new(agent_id);
        let parent = n
            .checked_sub(1)
            .map(|parent| ParentInvocation::Invocation(path[parent].clone()));
        let started = oplog.started_by(invocation.uuid(), "run", parent);
        if let Some(callee) = path.get(n + 1) {
            if padded(n) {
                for _ in 0..=fan_out {
                    oplog.host_call(Owner::Anchor(started), "padding");
                }
            } else {
                for m in 0..fan_out {
                    let sibling = agent(0x100 * (n as u128 + 1) + m);
                    let key = 0x2000 + 0x100 * n as u128 + m;
                    oplog.awaited_call(Owner::Anchor(started), sibling, "run", key);
                    siblings.push(sibling);
                    oplogs.push((sibling, callee_oplog(sibling, "run", key)));
                }
            }
            let call = oplog.awaited_call(
                Owner::Anchor(started),
                *callee.agent_id().unwrap(),
                "run",
                0x1000 + n as u128 + 1,
            );
            assert_eq!(call as u128, 3 + fan_out + u128::from(padded(n)));
        }
        oplog.settled(invocation.uuid());
        oplogs.push((agent_id, oplog));
    }
    (path, siblings, oplogs)
}

#[test]
async fn from_root_walks_down_again_before_it_reads_the_branches_that_it_discards() {
    for (parents, fan_out) in [(2u128, 3u128), (6, 12)] {
        let size = format!("parents: {parents}, fan out: {fan_out}");
        // An allowance of `3 + fan_out` reaches the call on the path, and one entry less stops
        // after the siblings.
        for allowance in [3 + fan_out, 2 + fan_out] {
            let (path, siblings, oplogs) = fan_out_path(parents, fan_out, |_| false);
            let traced = path.last().unwrap();
            let mut server = FakeServer::new(oplogs);
            server.scan_entries = allowance as u64;

            let tree = server.trace_from_root(traced, 1000).await;

            let reads = server.entry_reads.lock().unwrap().clone();
            let create_reads = reads.iter().filter(|(_, index)| *index == 1).count() as u128;
            let sibling_reads = reads
                .iter()
                .filter(|(agent_id, _)| siblings.iter().any(|sibling| sibling.0 == *agent_id))
                .count();
            let traced_nodes: Vec<_> = ids(&tree.root)
                .into_iter()
                .filter(|(_, traced)| *traced)
                .collect();
            assert_eq!(
                traced_nodes,
                vec![(Some(traced.to_string()), true)],
                "{size}"
            );
            if allowance == 3 + fan_out {
                assert_eq!(tree.stopped_at, None, "{size}");
                assert_eq!(
                    ids(&tree.root).len() as u128,
                    parents + 1 + parents * fan_out,
                    "{size}"
                );
                // The climb reads the `Create` of each invocation of the path, and the walk down
                // reads it once for each node.
                assert_eq!(
                    create_reads,
                    (parents + 1) + (parents + 1 + parents * fan_out),
                    "{size}"
                );
            } else {
                // The read of each parent ends before its call on the path. The walk down starts
                // again below each parent, and reads no sibling of the trees that it discards.
                let parent = &path[path.len() - 2];
                assert_eq!(
                    tree.stopped_at,
                    Some(CallTreeStop {
                        agent_id: parent.agent_id().copied(),
                        invocation_id: Some(parent.to_string()),
                        reason: CallTreeStopReason::Partial,
                    }),
                    "{size}"
                );
                assert_eq!(ids(&tree.root).len(), 1, "{size}");
                assert_eq!(sibling_reads, 0, "{size}");
                // The climb and the walks down each read the `Create` of each invocation of the
                // path once.
                assert_eq!(create_reads, 2 * (parents + 1), "{size}");
            }
        }
    }
}

#[test]
async fn from_root_reads_no_branch_that_it_discards_when_the_scan_cutoffs_alternate() {
    for (parents, fan_out) in [(4u128, 3u128), (10, 12)] {
        let size = format!("parents: {parents}, fan out: {fan_out}");
        // An allowance of `3 + fan_out` reaches the call on the path of each parent with
        // siblings, and stops before the call on the path of each padded parent. The last parent
        // is padded, so the tree holds only the traced invocation.
        let (path, siblings, oplogs) = fan_out_path(parents, fan_out, |n| n % 2 == 1);
        let traced = path.last().unwrap();
        let mut server = FakeServer::new(oplogs);
        server.scan_entries = 3 + fan_out as u64;

        let tree = server.trace_from_root(traced, 1000).await;

        let parent = &path[path.len() - 2];
        assert_eq!(
            tree.stopped_at,
            Some(CallTreeStop {
                agent_id: parent.agent_id().copied(),
                invocation_id: Some(parent.to_string()),
                reason: CallTreeStopReason::Partial,
            }),
            "{size}"
        );
        assert_eq!(
            ids(&tree.root),
            vec![(Some(traced.to_string()), true)],
            "{size}"
        );
        let reads = server.entry_reads.lock().unwrap().clone();
        let sibling_reads = reads
            .iter()
            .filter(|(agent_id, _)| siblings.iter().any(|sibling| sibling.0 == *agent_id))
            .count();
        assert_eq!(sibling_reads, 0, "{size}");
    }
}

#[test]
async fn from_root_walks_down_again_below_a_parent_that_turned_opaque() {
    for refused in [Refused::RangeRead, Refused::LaterPage] {
        // The climb reads A, and then the walk down may not read the calls of A: none of
        // them, or none after the first page, which places B.
        let LateCall {
            ia,
            ib,
            ic,
            mut oplogs,
        } = late_call();
        oplogs[0].1.refused = Some(refused);
        let mut server = FakeServer::new(oplogs);
        server.page_size = 5;

        let tree = server.trace_from_root(&ic, 10).await;

        assert_eq!(
            tree.stopped_at,
            Some(CallTreeStop {
                agent_id: ia.agent_id().copied(),
                invocation_id: Some(ia.to_string()),
                reason: CallTreeStopReason::Opaque,
            })
        );
        assert_eq!(
            ids(&tree.root),
            vec![(Some(ib.to_string()), false), (Some(ic.to_string()), true)]
        );
    }
}

#[test]
async fn from_root_walks_down_again_at_each_invocation_of_the_path_that_it_did_not_place() {
    // The path is A → B → C → D. Without a refusal, A has no call to B and B has no call to C.
    // With a refusal, B calls C on its first page, and the reader may not read its second page.
    for refused in [None, Some(Refused::LaterPage)] {
        let (a, b, c, d) = (agent(1), agent(2), agent(3), agent(4));
        let ia = awaited_id(a, "run", 0x11);
        let ib = awaited_id(b, "run", 0x21);
        let ic = awaited_id(c, "run", 0x31);
        let id = awaited_id(d, "run", 0x41);
        let mut a_oplog = Oplog::new(a);
        let started = a_oplog.started(ia.uuid(), "run");
        if refused.is_some() {
            a_oplog.awaited_call(Owner::Anchor(started), b, "run", 0x21);
        }
        a_oplog.settled(ia.uuid());
        let mut b_oplog = Oplog::new(b);
        let started = b_oplog.started_by(
            ib.uuid(),
            "run",
            Some(ParentInvocation::Invocation(ia.clone())),
        );
        if refused.is_some() {
            b_oplog.awaited_call(Owner::Anchor(started), c, "run", 0x31);
            for n in 0..4 {
                b_oplog.host_call(Owner::Anchor(started), &format!("host call {n}"));
            }
        }
        b_oplog.settled(ib.uuid());
        b_oplog.refused = refused;
        let mut c_oplog = Oplog::new(c);
        let started = c_oplog.started_by(
            ic.uuid(),
            "run",
            Some(ParentInvocation::Invocation(ib.clone())),
        );
        c_oplog.awaited_call(Owner::Anchor(started), d, "run", 0x41);
        c_oplog.settled(ic.uuid());
        let mut d_oplog = Oplog::new(d);
        d_oplog.started_by(
            id.uuid(),
            "run",
            Some(ParentInvocation::Invocation(ic.clone())),
        );
        d_oplog.settled(id.uuid());
        let mut server = FakeServer::new([(a, a_oplog), (b, b_oplog), (c, c_oplog), (d, d_oplog)]);
        server.page_size = 2;

        let tree = server.trace_from_root(&id, 4).await;

        assert_eq!(
            tree.stopped_at,
            Some(CallTreeStop {
                agent_id: Some(b),
                invocation_id: Some(ib.to_string()),
                reason: if refused.is_some() {
                    CallTreeStopReason::Opaque
                } else {
                    CallTreeStopReason::Partial
                },
            }),
            "refused: {}",
            refused.is_some()
        );
        assert_eq!(
            ids(&tree.root),
            vec![(Some(ic.to_string()), false), (Some(id.to_string()), true)],
            "refused: {}",
            refused.is_some()
        );
        assert!(tree.complete, "refused: {}", refused.is_some());
    }
}

#[test]
async fn from_root_does_not_keep_the_node_limit_of_a_climb_that_the_walk_down_left_out() {
    // B has no call to C, so the tree starts at C below B, whether the climb reached the node
    // limit at A or not.
    let LateCall {
        ia,
        ib,
        ic,
        mut oplogs,
    } = late_call();
    let mut b_oplog = Oplog::new(*ib.agent_id().unwrap());
    b_oplog.started_by(ib.uuid(), "run", Some(ParentInvocation::Invocation(ia)));
    b_oplog.settled(ib.uuid());
    oplogs[1].1 = b_oplog;
    let server = FakeServer::new(oplogs);

    for max_nodes in [2, 10] {
        let tree = server.trace_from_root(&ic, max_nodes).await;

        assert_eq!(
            tree.stopped_at,
            Some(CallTreeStop {
                agent_id: ib.agent_id().copied(),
                invocation_id: Some(ib.to_string()),
                reason: CallTreeStopReason::Partial,
            }),
            "max nodes: {max_nodes}"
        );
        assert_eq!(ids(&tree.root), vec![(Some(ic.to_string()), true)]);
        assert!(tree.complete, "max nodes: {max_nodes}");
    }
}

#[test]
async fn from_root_walks_down_again_below_an_invocation_of_the_path_that_a_call_skipped() {
    // The path is A → B → C → D, but A calls C, and C has no call to D.
    let (a, b, c, d) = (agent(1), agent(2), agent(3), agent(4));
    let ia = awaited_id(a, "run", 0x11);
    let ib = awaited_id(b, "run", 0x21);
    let ic = awaited_id(c, "run", 0x31);
    let id = awaited_id(d, "run", 0x41);
    let mut a_oplog = Oplog::new(a);
    let started = a_oplog.started(ia.uuid(), "run");
    a_oplog.awaited_call(Owner::Anchor(started), c, "run", 0x31);
    a_oplog.settled(ia.uuid());
    let mut b_oplog = Oplog::new(b);
    b_oplog.started_by(ib.uuid(), "run", Some(ParentInvocation::Invocation(ia)));
    b_oplog.settled(ib.uuid());
    let mut c_oplog = Oplog::new(c);
    c_oplog.started_by(
        ic.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ib.clone())),
    );
    c_oplog.settled(ic.uuid());
    let mut d_oplog = Oplog::new(d);
    d_oplog.started_by(
        id.uuid(),
        "run",
        Some(ParentInvocation::Invocation(ic.clone())),
    );
    d_oplog.settled(id.uuid());
    let server = FakeServer::new([(a, a_oplog), (b, b_oplog), (c, c_oplog), (d, d_oplog)]);

    let tree = server.trace_from_root(&id, 10).await;

    assert_eq!(
        tree.stopped_at,
        Some(CallTreeStop {
            agent_id: Some(c),
            invocation_id: Some(ic.to_string()),
            reason: CallTreeStopReason::Partial,
        })
    );
    assert_eq!(ids(&tree.root), vec![(Some(id.to_string()), true)]);
}

#[test]
async fn from_root_starts_at_a_fork_whose_caller_called_the_source() {
    // A calls the source agent. The fork copies the invocation of the source, with its parent A
    // and its call to C, and C records the fork as its parent.
    let (a, source, fork, c) = (agent(1), agent(2), agent(3), agent(4));
    let ia = awaited_id(a, "run", 0x11);
    let original = awaited_id(source, "run", 0x21);
    let forked = OwnedInvocationId::new(fork, original.id());
    let ic = awaited_id(c, "run", 0x31);
    let mut a_oplog = Oplog::new(a);
    let started = a_oplog.started(ia.uuid(), "run");
    a_oplog.awaited_call(Owner::Anchor(started), source, "run", 0x21);
    a_oplog.settled(ia.uuid());
    let mut oplogs = vec![(a, a_oplog)];
    for agent_id in [source, fork] {
        let mut oplog = Oplog::new(agent_id);
        let started = oplog.started_by(
            original.uuid(),
            "run",
            Some(ParentInvocation::Invocation(ia.clone())),
        );
        oplog.awaited_call(Owner::Anchor(started), c, "run", 0x31);
        oplog.settled(original.uuid());
        oplogs.push((agent_id, oplog));
    }
    let mut c_oplog = Oplog::new(c);
    c_oplog.started_by(
        ic.uuid(),
        "run",
        Some(ParentInvocation::Invocation(forked.clone())),
    );
    c_oplog.settled(ic.uuid());
    oplogs.push((c, c_oplog));

    let tree = FakeServer::new(oplogs).trace_from_root(&ic, 10).await;

    assert_eq!(
        tree.stopped_at,
        Some(CallTreeStop {
            agent_id: Some(a),
            invocation_id: Some(ia.to_string()),
            reason: CallTreeStopReason::Partial,
        })
    );
    assert_eq!(
        ids(&tree.root),
        vec![
            (Some(forked.to_string()), false),
            (Some(ic.to_string()), true)
        ]
    );
}

#[test]
async fn from_root_shows_a_root_that_was_created_again_after_the_climb_as_partial() {
    // The climb reads the invocation of B. Then B is deleted and created again, before the walk
    // down reads it. B is the root of the tree: the climb found no parent of B, or the walk down
    // from A did not reach A's call to B within the scan allowance.
    for climbed_past in [false, true] {
        let LateCall { ib, mut oplogs, .. } = late_call();
        let b = *ib.agent_id().unwrap();
        if !climbed_past {
            let mut b_oplog = Oplog::new(b);
            b_oplog.started(ib.uuid(), "run");
            b_oplog.settled(ib.uuid());
            oplogs[1].1 = b_oplog;
        }
        let mut recreated = Oplog::new(b);
        let PublicOplogEntry::Create(create) = &mut recreated.entries[0].entry else {
            unreachable!("the first entry is Create")
        };
        create.instance_id = Uuid::from_u128(0xf2);
        oplogs[1].1.recreated = Some(Box::new(recreated));
        let mut server = FakeServer::new(oplogs);
        server.scan_entries = 6;

        let tree = server.trace_from_root(&ib, 10).await;

        assert_eq!(
            ids(&tree.root),
            vec![(Some(ib.to_string()), true)],
            "climbed past: {climbed_past}"
        );
        assert_eq!(
            tree.root.state,
            CallTreeNodeState::Partial,
            "the oplog of B has no start of the invocation because B was created again, climbed past: {climbed_past}"
        );
    }
}

#[test]
async fn from_root_shows_an_awaited_call_on_the_path_by_the_invocation_that_the_climb_read() {
    // A awaits B. The climb reads the invocation of B: from its pending entry, or from its start
    // before B is deleted and created again.
    for recreated in [false, true] {
        let (a, b) = (agent(1), agent(2));
        let ia = awaited_id(a, "run", 0x11);
        let ib = awaited_id(b, "run", 0x21);
        let mut a_oplog = Oplog::new(a);
        let started = a_oplog.started(ia.uuid(), "run");
        a_oplog.awaited_call(Owner::Anchor(started), b, "run", 0x21);
        let mut b_oplog = Oplog::new(b);
        if recreated {
            b_oplog.started_by(
                ib.uuid(),
                "run",
                Some(ParentInvocation::Invocation(ia.clone())),
            );
            b_oplog.settled(ib.uuid());
            let mut replacement = Oplog::new(b);
            let PublicOplogEntry::Create(create) = &mut replacement.entries[0].entry else {
                unreachable!("the first entry is Create")
            };
            create.instance_id = Uuid::from_u128(0xf2);
            b_oplog.recreated = Some(Box::new(replacement));
        } else {
            b_oplog.pending(ib.uuid(), "run", ParentInvocation::Invocation(ia.clone()));
        }
        let server = FakeServer::new([(a, a_oplog), (b, b_oplog)]);

        let tree = server.trace_from_root(&ib, 10).await;

        assert_eq!(
            ids(&tree.root),
            vec![(Some(ia.to_string()), false), (Some(ib.to_string()), true)],
            "recreated: {recreated}"
        );
        assert_eq!(
            tree.root.children[0].state,
            if recreated {
                CallTreeNodeState::Partial
            } else {
                CallTreeNodeState::NotStarted
            },
            "recreated: {recreated}"
        );
    }
}

/// IA on A triggers or schedules the command `run` of the tool `deploy`, after `earlier` calls of
/// the same command whose `End` records the invocations of `earlier_ids`. The tool invocation X
/// runs on A and awaits IB on B. `recorded` is whether A recorded the `End` of the call to X.
struct ToolCallChain {
    ia: OwnedInvocationId,
    x: OwnedInvocationId,
    ib: OwnedInvocationId,
    earlier_ids: Vec<OwnedInvocationId>,
    oplogs: Vec<(AgentId, Oplog)>,
}

fn tool_call_chain(schedule: bool, earlier: u128, recorded: bool) -> ToolCallChain {
    let (a, b) = (agent(1), agent(2));
    let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
    let x = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x77)));
    let ib = awaited_id(b, "run", 0x31);
    let earlier_ids: Vec<_> = (0..earlier)
        .map(|n| OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x60 + n))))
        .collect();
    let mut a_oplog = Oplog::new(a);
    let started = a_oplog.started(ia.uuid(), "run");
    for id in &earlier_ids {
        let call = a_oplog.tool_call(Owner::Anchor(started), schedule, "deploy", &["run"]);
        a_oplog.tool_call_end(call, id);
    }
    let call = a_oplog.tool_call(Owner::Anchor(started), schedule, "deploy", &["run"]);
    if recorded {
        a_oplog.tool_call_end(call, &x);
    }
    a_oplog.settled(ia.uuid());
    let x_started = a_oplog.started_tool_by(
        x.uuid(),
        "deploy",
        &["run"],
        Some(ParentInvocation::Invocation(ia.clone())),
    );
    a_oplog.awaited_call(Owner::Anchor(x_started), b, "run", 0x31);
    a_oplog.settled(x.uuid());
    let mut b_oplog = Oplog::new(b);
    b_oplog.started_by(
        ib.uuid(),
        "run",
        Some(ParentInvocation::Invocation(x.clone())),
    );
    b_oplog.settled(ib.uuid());
    ToolCallChain {
        ia,
        x,
        ib,
        earlier_ids,
        oplogs: vec![(a, a_oplog), (b, b_oplog)],
    }
}

#[test]
async fn trace_shows_a_tool_that_agent_code_triggers_or_schedules() {
    for schedule in [false, true] {
        let ToolCallChain {
            ia, x, ib, oplogs, ..
        } = tool_call_chain(schedule, 0, true);
        let server = FakeServer::new(oplogs);

        let tree = server.trace(&ia, 10).await;

        assert_eq!(
            ids(&tree.root),
            vec![
                (Some(ia.to_string()), false),
                (Some(x.to_string()), false),
                (Some(ib.to_string()), false)
            ],
            "schedule: {schedule}"
        );
        let tool = &tree.root.children[0];
        assert_eq!(
            tool.call,
            Some(if schedule {
                CallTreeCall::Schedule
            } else {
                CallTreeCall::Trigger
            }),
            "schedule: {schedule}"
        );
        assert_eq!(
            tool.operation,
            Some(InvocationOperation::tool_operation(
                &"deploy",
                &["run".to_string()]
            )),
            "schedule: {schedule}"
        );
        assert_eq!(tool.state, CallTreeNodeState::Read, "schedule: {schedule}");
        assert!(tree.complete, "schedule: {schedule}");
    }
}

#[test]
async fn from_root_passes_a_tool_that_agent_code_triggers_or_schedules() {
    for schedule in [false, true] {
        for recorded in [true, false] {
            let case = format!("schedule: {schedule}, recorded: {recorded}");
            let ToolCallChain {
                ia, x, ib, oplogs, ..
            } = tool_call_chain(schedule, 0, recorded);
            let server = FakeServer::new(oplogs);

            let tree = server.trace_from_root(&ib, 10).await;

            assert_eq!(tree.stopped_at, None, "{case}");
            assert_eq!(
                ids(&tree.root),
                vec![
                    (Some(ia.to_string()), false),
                    (Some(x.to_string()), false),
                    (Some(ib.to_string()), true)
                ],
                "{case}"
            );
            assert_eq!(
                tree.root.children[0].state,
                CallTreeNodeState::Read,
                "{case}"
            );
        }
    }
}

#[test]
async fn from_root_places_a_tool_on_the_path_at_its_own_call_of_the_same_command() {
    // An earlier call of the same command started X0. The `End` of the call to X names X, or A
    // did not record it. With a node limit of 3, the root and the path fill the tree, so the
    // call to X0 does not fit.
    for recorded in [true, false] {
        for max_nodes in [10, 3] {
            let case = format!("recorded: {recorded}, max nodes: {max_nodes}");
            let ToolCallChain {
                ia,
                x,
                ib,
                earlier_ids,
                oplogs,
            } = tool_call_chain(false, 1, recorded);
            let server = FakeServer::new(oplogs);

            let tree = server.trace_from_root(&ib, max_nodes).await;

            assert_eq!(tree.stopped_at, None, "{case}");
            let mut expected = vec![(Some(ia.to_string()), false)];
            if max_nodes == 10 {
                expected.push((Some(earlier_ids[0].to_string()), false));
            }
            expected.extend([(Some(x.to_string()), false), (Some(ib.to_string()), true)]);
            assert_eq!(ids(&tree.root), expected, "{case}");
            assert_eq!(tree.complete, max_nodes == 10, "{case}");
        }
    }
}

#[test]
async fn from_root_reads_an_omitted_end_and_skips_a_denied_call_of_the_tool_command() {
    // Either the `End` of the call to X is omitted from its page and readable; or A did not
    // record it, and the host denied an earlier call of the same command below an awaited tool.
    // With a node limit of 3, the root and the path fill the tree, so neither that tool nor the
    // call to X fits.
    for recorded in [true, false] {
        let case = format!("recorded: {recorded}");
        let (a, b) = (agent(1), agent(2));
        let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
        let x = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x77)));
        let ib = awaited_id(b, "run", 0x31);
        let mut a_oplog = Oplog::new(a);
        let started = a_oplog.started(ia.uuid(), "run");
        if !recorded {
            let tool = a_oplog.start(
                GolemEntityInvoke::FQFN,
                Owner::Anchor(started),
                "outer".to_string().into_typed_schema_value().unwrap(),
            );
            let denied = a_oplog.tool_call(Owner::Anchor(tool), false, "deploy", &["run"]);
            a_oplog.deny(denied);
        }
        let call = a_oplog.tool_call(Owner::Anchor(started), false, "deploy", &["run"]);
        if recorded {
            let end = a_oplog.tool_call_end(call, &x);
            a_oplog.omitted.insert(end, 1);
        }
        a_oplog.settled(ia.uuid());
        let x_started = a_oplog.started_tool_by(
            x.uuid(),
            "deploy",
            &["run"],
            Some(ParentInvocation::Invocation(ia.clone())),
        );
        a_oplog.awaited_call(Owner::Anchor(x_started), b, "run", 0x31);
        a_oplog.settled(x.uuid());
        let mut b_oplog = Oplog::new(b);
        b_oplog.started_by(
            ib.uuid(),
            "run",
            Some(ParentInvocation::Invocation(x.clone())),
        );
        b_oplog.settled(ib.uuid());
        let server = FakeServer::new([(a, a_oplog), (b, b_oplog)]);

        let tree = server
            .trace_from_root(&ib, if recorded { 10 } else { 3 })
            .await;

        // The tree does not show the awaited tool: the denied call below it did not start X.
        assert_eq!(
            ids(&tree.root),
            vec![
                (Some(ia.to_string()), false),
                (Some(x.to_string()), false),
                (Some(ib.to_string()), true)
            ],
            "{case}"
        );
        assert_eq!(tree.stopped_at, None, "{case}");
        assert_eq!(tree.complete, recorded, "{case}");
        if recorded {
            // The walk read the `End` that the page omitted, so it stopped at the settlement.
            assert_eq!(tree.root.state, CallTreeNodeState::Read, "{case}");
        }
    }
}

#[test]
async fn from_root_does_not_guess_the_call_of_a_tool_on_the_path_from_a_partial_read() {
    // IA on A schedules the command `run` of the tool `deploy`, which starts X, and then triggers
    // the same command, which starts the traced Y. A records the `End` of both calls. The first
    // range read of A charges the 2 entries before its `Start`, so an allowance of 6 reaches the
    // `End` of the trigger, and an allowance of 3 stops after the `Start` of the schedule. With
    // `large`, both `End` entries are over the entry limit, so a read of every entry reads
    // neither of them.
    for (allowance, large) in [(6, false), (3, false), (1000, true)] {
        let case = format!("allowance: {allowance}, large: {large}");
        let a = agent(1);
        let ia = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x10)));
        let x = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x77)));
        let y = OwnedInvocationId::new(a, InvocationId(Uuid::from_u128(0x78)));
        let mut a_oplog = Oplog::new(a);
        let started = a_oplog.started(ia.uuid(), "run");
        let schedule = a_oplog.tool_call(Owner::Anchor(started), true, "deploy", &["run"]);
        let schedule_end = a_oplog.tool_call_end(schedule, &x);
        let trigger = a_oplog.tool_call(Owner::Anchor(started), false, "deploy", &["run"]);
        let trigger_end = a_oplog.tool_call_end(trigger, &y);
        if large {
            a_oplog.omitted = HashMap::from([
                (schedule_end, ENTRY_LIMIT + 1),
                (trigger_end, ENTRY_LIMIT + 1),
            ]);
        }
        a_oplog.settled(ia.uuid());
        for id in [&x, &y] {
            a_oplog.started_tool_by(
                id.uuid(),
                "deploy",
                &["run"],
                Some(ParentInvocation::Invocation(ia.clone())),
            );
            a_oplog.settled(id.uuid());
        }
        let mut server = FakeServer::new([(a, a_oplog)]);
        server.scan_entries = allowance;
        server.max_entry_bytes = ENTRY_LIMIT;

        let tree = server.trace_from_root(&y, 10).await;

        if allowance == 6 {
            assert_eq!(tree.stopped_at, None, "{case}");
            let calls: Vec<_> = tree
                .root
                .children
                .iter()
                .map(|child| (child.call, child.invocation_id.clone(), child.traced))
                .collect();
            assert_eq!(
                calls,
                vec![
                    (Some(CallTreeCall::Schedule), Some(x.to_string()), false),
                    (Some(CallTreeCall::Trigger), Some(y.to_string()), true),
                ],
                "{case}"
            );
        } else {
            // The walk did not read the `End` that names Y, so the walk down starts again at Y,
            // and names IA where it stopped.
            assert_eq!(
                tree.stopped_at,
                Some(CallTreeStop {
                    agent_id: Some(a),
                    invocation_id: Some(ia.to_string()),
                    reason: CallTreeStopReason::Partial,
                }),
                "{case}"
            );
            assert_eq!(ids(&tree.root), vec![(Some(y.to_string()), true)], "{case}");
        }
    }
}

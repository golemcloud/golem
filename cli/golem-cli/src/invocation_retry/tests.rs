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
use async_trait::async_trait;
use bytes::Bytes;
use golem_client::api::{
    AgentError, InvocationCancelInvocationError, InvocationGetInvocationError,
    InvocationListInvocationsError, InvocationLookupInvocationsError, WorkerError,
};
use golem_client::model::{
    ActivatePluginResponse, AgentInvocationResult, AgentKeyRequest, AgentLogPage, AgentMetadataDto,
    AgentReference, CompleteParameters, CreateAgentRequest, DeactivatePluginResponse,
    DeleteWorkerResponse, ForkWorkerRequest, ForkWorkerResponse, GetFilesResponse,
    GetOplogResponse, Invocation, InvocationLookupResult, InvocationPage, InvocationSummary,
    NativeToolDefinition, NativeToolDescribeRequest, NativeToolInvocationRequest,
    NativeToolInvocationResponse, OplogInclude, ResumeResponse, RevertWorkerResponse,
    RevertWorkerTarget, SimulateCrashResponse, StoredCard, UpdateWorkerRequest,
    UpdateWorkerResponse, WorkersMetadataRequest, WorkersMetadataResponse,
};
use golem_common::base_model::StreamValuePathStep;
use golem_common::base_model::api::error_code;
use golem_common::base_model::card::{PublicInvocationWalletPin, WalletVersionToken};
use golem_common::base_model::error::ErrorBody;
use golem_common::model::Timestamp;
use golem_common::model::account::AccountId;
use golem_common::model::agent::AgentMode;
use golem_common::model::agent::Snapshotting;
use golem_common::model::caller::{PublicCaller, PublicPrincipal};
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::TraceId;
use golem_common::model::lucene::CompiledQuery;
use golem_common::model::oplog::public_oplog_entry::{
    AgentInvocationStartedParams, CancelPendingInvocationParams, CreateParams,
    InvocationCancelDeliveredParams, InvocationCancelRequestedParams, RevertParams, StartParams,
    SuspendParams,
};
use golem_common::model::oplog::{
    AgentMethodInvocationParameters, ExternalToolInvocationParameters, OmittedOplogEntry,
    OplogCursor, OplogIndex, PublicAgentEntity, PublicAgentEntityKind, PublicDurableFunctionType,
    PublicEntityCallMode, PublicEntityInvocationContext, PublicEntityInvocationOperation,
    PublicOplogEntryAttribution, PublicOplogEntryWithIndex, PublicToolInvocationOperation,
};
use golem_common::model::oplog::{
    OplogRevisionScan, OplogScan, OplogScanAllowance, PublicOplogEntryRead,
};
use golem_common::model::regions::OplogRegion;
use golem_common::schema::agent::AgentTypeKind;
use golem_common::schema::{
    AgentConstructorSchema, AgentMethodSchema, InputSchema, IntoTypedSchemaValue, OutputSchema,
    SchemaGraph, SchemaType,
};
use golem_schema::Empty;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use test_r::test;

fn placeholder(kind: HostManagedKind) -> SchemaValue {
    SchemaValue::String(kind.redacted_placeholder().to_string())
}

fn native(value: SchemaValue) -> TypedSchemaValue {
    PublicMethodInput::Native {
        value,
        stream_paths: vec![],
        streams: vec![],
    }
    .into_typed_schema_value()
    .unwrap()
}

fn public_json(raw: &str) -> TypedSchemaValue {
    PublicMethodInput::PublicJson(raw.to_string())
        .into_typed_schema_value()
        .unwrap()
}

fn record(fields: Vec<SchemaValue>) -> SchemaValue {
    SchemaValue::Record { fields }
}

#[test]
fn a_request_keeps_its_parameters() {
    let parameters = record(vec![SchemaValue::S64(5), SchemaValue::String("x".into())]);
    assert_eq!(
        method_parameters(&native(parameters.clone())),
        Ok(parameters)
    );
}

#[test]
fn a_public_json_request_keeps_its_parameters() {
    assert_eq!(
        method_parameters(&public_json(
            r#"{"kind":"record","value":{"fields":[{"kind":"string","value":"x"}]}}"#
        )),
        Ok(record(vec![SchemaValue::String("x".into())]))
    );
}

#[test]
fn a_request_with_a_card_needs_cards() {
    let nested = record(vec![SchemaValue::List {
        elements: vec![SchemaValue::Option {
            inner: Some(Box::new(placeholder(HostManagedKind::PermissionCard))),
        }],
    }]);
    assert_eq!(method_parameters(&native(nested)), Err(Unretryable::Cards));
}

#[test]
fn cards_come_before_host_values() {
    let both = record(vec![
        placeholder(HostManagedKind::Secret),
        placeholder(HostManagedKind::PermissionCard),
    ]);
    assert_eq!(method_parameters(&native(both)), Err(Unretryable::Cards));
}

/// After redaction, the record cannot tell an ordinary string that equals a placeholder from the
/// value that the placeholder replaced, so the retry refuses it too.
#[test]
fn a_string_that_equals_a_placeholder_is_refused() {
    let echoed = record(vec![SchemaValue::String(
        HostManagedKind::Secret.redacted_placeholder().to_string(),
    )]);
    assert_eq!(
        method_parameters(&native(echoed)),
        Err(Unretryable::HostValues)
    );
}

const ENVIRONMENT: Uuid = Uuid::from_u128(0xe0);
const AGENT: AgentId = AgentId(Uuid::from_u128(0xa1));
const FINGERPRINT: Uuid = Uuid::from_u128(0xf1);
const ORIGINAL: Uuid = Uuid::from_u128(0x10);
/// Another invocation of the agent, whose start the search for the original also returns.
const DECOY: Uuid = Uuid::from_u128(0x11);
const AGENT_TYPE: &str = "RustMethodFailure";
const COMPONENT: ComponentId = ComponentId(Uuid::from_u128(0xc0));
/// The component revision that the incarnation runs, older than the current deployment.
const RUNNING_REVISION: ComponentRevision = ComponentRevision::INITIAL;
const METHOD: &str = "fail_once";
const TOOL: &str = "streaming";
const COMMAND: &str = "no-stream";
/// The indexes that one search page scans.
const SEARCH_WINDOW: u64 = 3;
const MAX_ENTRY_BYTES: u64 = 1024;
/// The deployment revision of the tool's description.
const DESCRIBED_REVISION: u64 = 7;
/// The reads after which the fake gives up, so that an unbounded search fails instead of hanging.
const MAX_READS: u64 = 100;

/// The streams that a live attachment fed or read in a hosted tool invocation.
#[derive(Default)]
struct Streams {
    stdin: bool,
    stdout: bool,
    stderr: bool,
}

/// A server with one agent whose oplog holds the original, and the requests the retry sent.
struct Server {
    state: InvocationState,
    cancel_requested: bool,
    /// The last entries, which the oplog gains after the first read of the invocation's state.
    after_state_read: u64,
    state_reads: AtomicU64,
    /// Entry `n` has index `n + 1`; the first one is the `Create` entry.
    entries: Vec<PublicOplogEntryWithIndex>,
    /// The size of each entry that pages omit, by its index.
    omitted: HashMap<u64, u64>,
    /// The entries that the oplog gains on each search read, which never match.
    growth: u64,
    /// The last entries, which the oplog gains after the first search read.
    later: u64,
    searches: AtomicU64,
    /// The plain reads that started at an index instead of at a cursor.
    index_reads: AtomicU64,
    /// The page size of the retry's plain reads.
    page_size: u64,
    /// The first index that the oplog retains. A page that starts before it is expired; the
    /// read of the `Create` entry is not.
    retained_start: u64,
    entry_reads: Mutex<Vec<u64>>,
    invokes: Mutex<Vec<AgentInvocationRequest>>,
    tool_invokes: Mutex<Vec<NativeToolInvocationRequest>>,
    tool_describes: Mutex<Vec<NativeToolDescribeRequest>>,
    /// Whether the selected tool provisions files, so a start that refuses them conflicts.
    tool_provisions_files: bool,
    /// The number of next descriptions that fail as unavailable.
    describe_failures: Mutex<u32>,
    /// The command tree of the described tool.
    described_commands: golem_common::schema::tool::CommandTree,
    /// The agent types of the component revision that the incarnation runs.
    running: Vec<AgentTypeSchema>,
}

impl Server {
    fn new() -> Self {
        let mut server = Self {
            state: InvocationState::Failed,
            cancel_requested: false,
            after_state_read: 0,
            state_reads: AtomicU64::new(0),
            entries: vec![],
            omitted: HashMap::new(),
            growth: 0,
            later: 0,
            searches: AtomicU64::new(0),
            index_reads: AtomicU64::new(0),
            page_size: 100,
            retained_start: 1,
            entry_reads: Mutex::new(vec![]),
            invokes: Mutex::new(vec![]),
            tool_invokes: Mutex::new(vec![]),
            tool_describes: Mutex::new(vec![]),
            tool_provisions_files: false,
            describe_failures: Mutex::new(0),
            described_commands: golem_common::schema::tool::CommandTree { nodes: vec![] },
            running: vec![agent_type(AgentMode::Durable, false)],
        };
        server.push(PublicOplogEntry::Create(CreateParams {
            timestamp: Timestamp::from(0),
            agent_id: AGENT,
            agent_type_name: Some(AgentTypeName(AGENT_TYPE.to_string())),
            owner_kind: Default::default(),
            agent_mode: AgentMode::Durable,
            component_revision: ComponentRevision::new(0).unwrap(),
            env: Default::default(),
            created_by: AccountId(Uuid::from_u128(0xa0)),
            environment_id: EnvironmentId(ENVIRONMENT),
            parent: None,
            component_size: 0,
            initial_total_linear_memory_size: 0,
            initial_active_plugins: Default::default(),
            local_agent_config: vec![],
            instance_id: FINGERPRINT,
            never_live: false,
            standalone_tool: None,
        }));
        server
    }

    /// A server whose oplog has `before` other entries, then the start of the original with
    /// `function_input`.
    fn with_start(before: u64, function_input: TypedSchemaValue) -> Self {
        let mut server = Self::new();
        server.fill(before);
        server.push_start(ORIGINAL, METHOD, function_input);
        server
    }

    /// Makes the agent ephemeral.
    fn set_ephemeral(&mut self) {
        let PublicOplogEntry::Create(create) = &mut self.entries[0].entry else {
            unreachable!("the first entry is the Create entry")
        };
        create.agent_mode = AgentMode::Ephemeral;
    }

    /// Adds the start of the method invocation `invocation_id`.
    fn push_start(&mut self, invocation_id: Uuid, method: &str, function_input: TypedSchemaValue) {
        self.push_started(
            invocation_id,
            PublicAgentInvocation::AgentMethodInvocation(AgentMethodInvocationParameters {
                invocation_id: InvocationId(invocation_id),
                method_name: method.to_string(),
                function_input,
                trace_id: TraceId::generate(),
                trace_states: vec![],
                invocation_context: vec![],
                caller: anonymous(),
            }),
        );
    }

    fn push_started(&mut self, invocation_id: Uuid, invocation: PublicAgentInvocation) {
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
        ));
    }

    /// Adds a `Revert` entry that drops the entries from `start` to `end`.
    fn push_revert(&mut self, start: u64, end: u64) {
        self.push(PublicOplogEntry::Revert(RevertParams {
            timestamp: Timestamp::from(0),
            dropped_region: OplogRegion {
                start: OplogIndex::from_u64(start),
                end: OplogIndex::from_u64(end),
            },
            restored_revision: ComponentRevision::new(0).unwrap(),
            requester: PublicCaller {
                original: PublicPrincipal::Anonymous(Empty {}),
                immediate: PublicPrincipal::Anonymous(Empty {}),
                tokens: vec![],
            },
        }));
    }

    /// Adds the cancel request of the original and its delivery, which name the original's ID.
    fn push_cancel(&mut self) {
        self.push(PublicOplogEntry::InvocationCancelRequested(
            InvocationCancelRequestedParams {
                timestamp: Timestamp::from(0),
                invocation_id: InvocationId(ORIGINAL),
                entity_parent_start_index: None,
            },
        ));
        self.push(PublicOplogEntry::InvocationCancelDelivered(
            InvocationCancelDeliveredParams {
                timestamp: Timestamp::from(0),
                invocation_id: InvocationId(ORIGINAL),
            },
        ));
    }

    /// A server whose oplog holds the start of the original as a command of a hosted tool, then
    /// a decoy entity start of another invocation, then the root entity start of the original
    /// with `env_overlay` and the attached `streams`.
    fn with_tool_start(
        input: TypedSchemaValue,
        env_overlay: Option<BTreeMap<String, String>>,
        streams: Streams,
    ) -> Self {
        let mut server = Self::new();
        let start_index = server.push_tool_start(input);
        server.push_entity_start(
            OplogIndex::from_u64(1),
            Some(BTreeMap::from([("DECOY".to_string(), "1".to_string())])),
            Streams {
                stdin: true,
                stdout: true,
                stderr: true,
            },
        );
        server.push_entity_start(start_index, env_overlay, streams);
        server
    }

    /// Adds the start of the original as a command of a hosted tool, and returns its index.
    fn push_tool_start(&mut self, input: TypedSchemaValue) -> OplogIndex {
        let start_index = OplogIndex::from_u64(self.entries.len() as u64 + 1);
        self.push(PublicOplogEntry::AgentInvocationStarted(
            AgentInvocationStartedParams {
                timestamp: Timestamp::from(0),
                invocation_id: InvocationId(ORIGINAL),
                invocation: PublicAgentInvocation::ExternalTool(ExternalToolInvocationParameters {
                    invocation_id: InvocationId(ORIGINAL),
                    tool_name: TOOL.to_string(),
                    command_path: vec![COMMAND.to_string()],
                    input,
                    trace_id: TraceId::generate(),
                    trace_states: vec![],
                    invocation_context: vec![],
                    caller: PublicCaller {
                        original: PublicPrincipal::Anonymous(Empty {}),
                        immediate: PublicPrincipal::Anonymous(Empty {}),
                        tokens: vec![],
                    },
                }),
                wallet_pin: PublicInvocationWalletPin {
                    wallet_token: WalletVersionToken {
                        wallet_id_hash: [0; 32],
                        generation: 1,
                    },
                    scope_card_id: None,
                },
                ancestors: vec![],
            },
        ));
        start_index
    }

    /// Adds a root `golem::entity::invoke` start whose enclosing scope starts at
    /// `parent_start_index`.
    fn push_entity_start(
        &mut self,
        parent_start_index: OplogIndex,
        env_overlay: Option<BTreeMap<String, String>>,
        streams: Streams,
    ) {
        let index = OplogIndex::from_u64(self.entries.len() as u64 + 1);
        self.entries.push(PublicOplogEntryWithIndex {
            oplog_index: index,
            attribution: PublicOplogEntryAttribution::Entity(PublicEntityInvocationContext {
                invocation: PublicEntityInvocation {
                    entity: PublicAgentEntity {
                        kind: PublicAgentEntityKind::Tool,
                        name: TOOL.to_string(),
                    },
                    start_index: index,
                    call_mode: PublicEntityCallMode::Synchronous,
                    operation: Some(PublicEntityInvocationOperation::Tool(
                        PublicToolInvocationOperation {
                            command_path: vec![COMMAND.to_string()],
                            has_stdin: streams.stdin,
                            has_stdout: streams.stdout,
                            declares_stdout: true,
                            has_stderr: streams.stderr,
                            declares_stderr: true,
                        },
                    )),
                    env_overlay,
                },
                ancestors: vec![],
            }),
            entry: PublicOplogEntry::Start(StartParams {
                timestamp: Timestamp::from(0),
                parent_start_index: Some(parent_start_index),
                function_name: "golem::entity::invoke".to_string(),
                invocation_id: None,
                observational_owner: None,
                request: None,
                durable_function_type: PublicDurableFunctionType::WriteRemote(Empty {}),
                span_started: None,
                denial: None,
            }),
        });
    }

    /// Adds `count` entries that are not a start.
    fn fill(&mut self, count: u64) {
        for _ in 0..count {
            self.push(PublicOplogEntry::Suspend(SuspendParams {
                timestamp: Timestamp::from(0),
            }));
        }
    }

    fn push(&mut self, entry: PublicOplogEntry) {
        self.entries.push(PublicOplogEntryWithIndex {
            oplog_index: OplogIndex::from_u64(self.entries.len() as u64 + 1),
            attribution: PublicOplogEntryAttribution::Agent(Empty {}),
            entry,
        });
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

    async fn retry(&self) -> anyhow::Result<RetriedInvocation> {
        InvocationRetry {
            invocations: self,
            oplog_reads: self,
            agents: self,
            agent_types: self,
            environment_id: ENVIRONMENT,
            page_size: self.page_size,
            max_entry_bytes: MAX_ENTRY_BYTES,
        }
        .retry(
            &OwnedInvocationId::new(AGENT, InvocationId(ORIGINAL)),
            &IdempotencyKey::fresh(),
        )
        .await
    }

    /// Retries the original and returns its refusal, which sent no invocation.
    async fn refusal(&self) -> RetryError {
        let error = self.retry().await.expect_err("the retry is refused");
        assert!(
            self.invokes.lock().unwrap().is_empty(),
            "the refused retry sends no invocation"
        );
        assert!(
            self.tool_invokes.lock().unwrap().is_empty() || self.tool_provisions_files,
            "the refused retry sends no tool invocation"
        );
        error
            .downcast_ref::<RetryError>()
            .unwrap_or_else(|| panic!("a typed refusal: {error:?}"))
            .clone()
    }
}

#[async_trait]
impl RetryAgentTypes for Server {
    async fn implementer(&self, agent_type: &AgentTypeName) -> anyhow::Result<ComponentId> {
        assert_eq!(agent_type.0, AGENT_TYPE);
        Ok(COMPONENT)
    }

    async fn agent_revision(
        &self,
        agent_id: &AgentId,
        fingerprint: Uuid,
    ) -> anyhow::Result<ComponentRevision> {
        assert_eq!((agent_id, fingerprint), (&AGENT, FINGERPRINT));
        Ok(RUNNING_REVISION)
    }

    async fn component_revision(
        &self,
        component_id: &ComponentId,
        revision: ComponentRevision,
    ) -> anyhow::Result<Vec<AgentTypeSchema>> {
        assert_eq!((component_id, revision), (&COMPONENT, RUNNING_REVISION));
        Ok(self.running.clone())
    }
}

/// The agent type `AGENT_TYPE` in `mode`, whose method `METHOD` returns a stream or an `s64`.
fn agent_type(mode: AgentMode, stream_result: bool) -> AgentTypeSchema {
    let output = if stream_result {
        SchemaType::stream(Some(SchemaType::string()))
    } else {
        SchemaType::s64()
    };
    AgentTypeSchema {
        kind: AgentTypeKind::Regular,
        type_name: AgentTypeName(AGENT_TYPE.to_string()),
        description: String::new(),
        source_language: String::new(),
        schema: SchemaGraph::empty(),
        constructor: AgentConstructorSchema {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
        },
        methods: vec![AgentMethodSchema {
            name: METHOD.to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
            output_schema: OutputSchema::Single(Box::new(output)),
            http_endpoint: vec![],
            read_only: None,
        }],
        dependencies: vec![],
        mode,
        serial: true,
        http_mount: None,
        snapshotting: Snapshotting::Disabled(Empty {}),
        config: vec![],
        a2a: None,
    }
}

fn anonymous() -> PublicCaller {
    PublicCaller {
        original: PublicPrincipal::Anonymous(Empty {}),
        immediate: PublicPrincipal::Anonymous(Empty {}),
        tokens: vec![],
    }
}

fn not_found<E>(wrap: fn(ErrorBody) -> E) -> golem_client::Error<E> {
    golem_client::Error::Item(wrap(ErrorBody {
        code: "NOT_FOUND".to_string(),
        error: "not found".to_string(),
        cause: None,
    }))
}

#[async_trait]
impl InvocationClient for Server {
    async fn list_invocations(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&str>,
        _: Option<&[InvocationState]>,
        _: Option<&InvocationKind>,
        _: Option<&jiff::Timestamp>,
        _: Option<&jiff::Timestamp>,
        _: Option<u32>,
        _: Option<&str>,
    ) -> Result<InvocationPage, golem_client::Error<InvocationListInvocationsError>> {
        unimplemented!()
    }

    async fn lookup_invocations(
        &self,
        _: &Uuid,
        _: Option<&Uuid>,
        _: Option<&str>,
        _: Option<&str>,
        _: Option<&str>,
        _: &str,
    ) -> Result<InvocationLookupResult, golem_client::Error<InvocationLookupInvocationsError>> {
        Err(not_found(InvocationLookupInvocationsError::Error404))
    }

    async fn get_invocation(
        &self,
        environment_id: &Uuid,
        invocation_id: &str,
        _: Option<&OplogInclude>,
    ) -> Result<Invocation, golem_client::Error<InvocationGetInvocationError>> {
        assert_eq!(*environment_id, ENVIRONMENT);
        self.state_reads.fetch_add(1, Ordering::SeqCst);
        Ok(Invocation {
            summary: InvocationSummary {
                invocation_id: invocation_id.to_string(),
                agent_id: AGENT.0,
                environment_id: ENVIRONMENT,
                state: self.state.clone(),
                kind: Some(InvocationKind::Method),
                operation: Some(METHOD.to_string()),
                accepted_at: None,
                changed_at: jiff::Timestamp::UNIX_EPOCH,
                cancel_requested: self.cancel_requested,
            },
            result: None,
            caller: None,
        })
    }

    async fn cancel_invocation(
        &self,
        _: &Uuid,
        _: &str,
    ) -> Result<InvocationSummary, golem_client::Error<InvocationCancelInvocationError>> {
        unimplemented!()
    }
}

#[async_trait]
impl AgentClient for Server {
    async fn get_agents_metadata(
        &self,
        _: &Uuid,
        _: &str,
        _: Option<&str>,
        _: Option<&[String]>,
        _: Option<&str>,
        _: Option<u64>,
        _: Option<bool>,
    ) -> Result<WorkersMetadataResponse, golem_client::Error<AgentError>> {
        unimplemented!()
    }

    async fn create_agent(
        &self,
        _: &Uuid,
        _: &str,
        _: Option<&str>,
        _: &CreateAgentRequest,
    ) -> Result<AgentReference, golem_client::Error<AgentError>> {
        unimplemented!()
    }

    async fn upsert_agent(
        &self,
        _: &Uuid,
        _: &str,
        _: &AgentKeyRequest,
    ) -> Result<AgentReference, golem_client::Error<AgentError>> {
        unimplemented!()
    }

    async fn lookup_agent(
        &self,
        _: &Uuid,
        _: &str,
        _: &AgentKeyRequest,
    ) -> Result<AgentReference, golem_client::Error<AgentError>> {
        unimplemented!()
    }

    async fn find_agents_metadata(
        &self,
        _: &Uuid,
        _: &str,
        _: Option<&str>,
        _: &WorkersMetadataRequest,
    ) -> Result<WorkersMetadataResponse, golem_client::Error<AgentError>> {
        unimplemented!()
    }

    async fn invoke_agent(
        &self,
        environment_id: &Uuid,
        agent_type_name: &str,
        _: Option<&str>,
        value: &AgentInvocationRequest,
    ) -> Result<AgentInvocationResult, golem_client::Error<AgentError>> {
        assert_eq!(*environment_id, ENVIRONMENT);
        assert_eq!(agent_type_name, AGENT_TYPE);
        self.invokes.lock().unwrap().push(value.clone());
        Ok(AgentInvocationResult {
            agent_id: AGENT.0,
            idempotency_key: Uuid::from_u128(0x20),
            result: None,
            component_revision: None,
            background_failure: None,
        })
    }

    async fn invoke_tool(
        &self,
        environment_id: &Uuid,
        _: Option<&str>,
        value: &NativeToolInvocationRequest,
    ) -> Result<NativeToolInvocationResponse, golem_client::Error<AgentError>> {
        assert_eq!(*environment_id, ENVIRONMENT);
        self.tool_invokes.lock().unwrap().push(value.clone());
        if self.tool_provisions_files && value.refuse_provisioned_files == Some(true) {
            return Err(golem_client::Error::Item(AgentError::Error409(ErrorBody {
                code: error_code::TOOL_PROVISIONS_FILES.to_string(),
                error: "tool provisions files".to_string(),
                cause: None,
            })));
        }
        Ok(NativeToolInvocationResponse {
            invocation_id: format!("{AGENT}.{}", Uuid::from_u128(0x21)),
            agent_id: Some(AGENT.0),
            idempotency_key: Uuid::from_u128(0x21),
            result: None,
            status: None,
            component_revision: None,
            agent_fingerprint: Some(FINGERPRINT),
            oplog_index: None,
        })
    }

    /// Describes the tool at `DESCRIBED_REVISION`.
    async fn describe_tool(
        &self,
        environment_id: &Uuid,
        value: &NativeToolDescribeRequest,
    ) -> Result<NativeToolDefinition, golem_client::Error<AgentError>> {
        assert_eq!(*environment_id, ENVIRONMENT);
        self.tool_describes.lock().unwrap().push(value.clone());
        let mut failures = self.describe_failures.lock().unwrap();
        if *failures > 0 {
            *failures -= 1;
            return Err(golem_client::Error::Item(AgentError::Error503(ErrorBody {
                code: "SERVICE_UNAVAILABLE".to_string(),
                error: "description unavailable".to_string(),
                cause: None,
            })));
        }
        drop(failures);
        Ok(NativeToolDefinition {
            definition: golem_common::schema::tool::Tool {
                version: "1.0.0".into(),
                requires_filesystem: false,
                http_mount: None,
                schema: golem_common::schema::SchemaGraph::empty(),
                commands: self.described_commands.clone(),
            },
            component_revision: Some(0),
            deployment_revision: DESCRIBED_REVISION,
        })
    }
}

#[async_trait]
impl WorkerClient for Server {
    /// A search page scans `SEARCH_WINDOW` indexes and gives every start entry among them, as a
    /// search whose terms match any text of an entry does.
    async fn get_oplog(
        &self,
        environment_id: &Uuid,
        agent_id: &Uuid,
        from: Option<u64>,
        count: u64,
        cursor: Option<&OplogCursor>,
        query: Option<&str>,
        _: Option<&OplogInclude>,
        expected_fingerprint: Option<&Uuid>,
        _: Option<u64>,
        _: Option<u64>,
        _: Option<u64>,
    ) -> Result<GetOplogResponse, golem_client::Error<WorkerError>> {
        assert_eq!((*environment_id, *agent_id), (ENVIRONMENT, AGENT.0));
        assert_eq!(expected_fingerprint, Some(&FINGERPRINT));
        if query.is_none() {
            let start = match (from, cursor) {
                (Some(from), None) => {
                    self.index_reads.fetch_add(1, Ordering::SeqCst);
                    from
                }
                (None, Some(cursor)) => cursor.next_oplog_index,
                (None, None) => self.retained_start,
                _ => {
                    panic!("a plain read starts at an index, at a cursor or at the retained start")
                }
            };
            if start < self.retained_start {
                return Err(not_found(WorkerError::Error404));
            }
            let mut last_index = self.entries.len() as u64;
            if self.searches.load(Ordering::SeqCst) == 0 {
                last_index -= self.later;
            }
            if self.state_reads.load(Ordering::SeqCst) == 0 {
                last_index -= self.after_state_read;
            }
            let end = start + count;
            let entries: Vec<_> = self
                .entries
                .iter()
                .filter(|entry| (start..end).contains(&entry.oplog_index.as_u64()))
                .map(|entry| self.page_entry(entry))
                .collect();
            return Ok(GetOplogResponse {
                entries,
                next: (end <= last_index).then(|| OplogCursor {
                    next_oplog_index: end,
                    current_component_revision: 0,
                    query_hash: String::new(),
                }),
                first_index_in_chunk: start,
                last_index,
                scan: None,
            });
        }
        assert!(query.is_some(), "the retry searches the oplog");
        let reads = self.searches.fetch_add(1, Ordering::SeqCst);
        assert!(reads < MAX_READS, "the search does not end");
        let later = if reads == 0 { self.later } else { 0 };
        let last_index = self.entries.len() as u64 - later + reads * self.growth;
        let query = CompiledQuery::parse(query.unwrap()).unwrap();
        let start = cursor.map_or(1, |cursor| cursor.next_oplog_index);
        let end = start + SEARCH_WINDOW;
        let entries = self
            .entries
            .iter()
            .filter(|entry| (start..end).contains(&entry.oplog_index.as_u64()))
            // The search can match a start entry by any text, so the fake returns every start.
            .filter(|entry| {
                matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_))
                    || entry.entry.matches(&query)
            })
            .map(|entry| self.page_entry(entry))
            .collect();
        Ok(GetOplogResponse {
            entries,
            next: (end <= last_index).then(|| OplogCursor {
                next_oplog_index: end,
                current_component_revision: 0,
                query_hash: String::new(),
            }),
            first_index_in_chunk: start,
            last_index,
            scan: None,
        })
    }

    async fn get_oplog_entry(
        &self,
        environment_id: &Uuid,
        agent_id: &Uuid,
        oplog_index: u64,
        _: Option<u64>,
        _: Option<&OplogInclude>,
        _: Option<&Uuid>,
        _: Option<&str>,
        _: Option<u64>,
        _: Option<u64>,
    ) -> Result<PublicOplogEntryRead, golem_client::Error<WorkerError>> {
        assert_eq!((*environment_id, *agent_id), (ENVIRONMENT, AGENT.0));
        self.entry_reads.lock().unwrap().push(oplog_index);
        let entry = self
            .entries
            .get((oplog_index - 1) as usize)
            .cloned()
            .ok_or_else(|| not_found(WorkerError::Error404))?;
        Ok(PublicOplogEntryRead {
            revision_scan: OplogRevisionScan {
                next_oplog_index: entry.oplog_index,
                component_revision: ComponentRevision::INITIAL,
            },
            scan: OplogScan {
                limit: OplogScanAllowance {
                    entries: 0,
                    millis: 0,
                },
                charged_entries: 0,
                charged_millis: 0,
                exhausted: false,
            },
            entry: Some(entry),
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

/// The control: the start is on a later search page, after the start of another invocation
/// that the search also returns, and the retry sends the original's parameters to the
/// incarnation whose oplog it read.
#[test]
async fn a_retry_sends_the_recorded_parameters_to_the_incarnation_it_read() {
    let parameters = record(vec![SchemaValue::S64(5)]);
    let mut server = Server::new();
    server.push_start(DECOY, "decoy", native(record(vec![SchemaValue::S64(7)])));
    server.fill(2 * SEARCH_WINDOW);
    server.push_start(ORIGINAL, METHOD, native(parameters.clone()));

    server.retry().await.unwrap();

    let invokes = server.invokes.lock().unwrap();
    let [invoke] = invokes.as_slice() else {
        panic!("the retry sends one invocation: {invokes:?}");
    };
    assert_eq!(
        invoke.method, METHOD,
        "the retry sends the original's request"
    );
    assert_eq!(
        invoke.method_parameters,
        ExternalSchemaValue::try_from(parameters).unwrap()
    );
    assert_eq!(
        invoke.expected_fingerprint,
        Some(FINGERPRINT),
        "a new incarnation of the agent does not get the old request"
    );
    assert!(
        server.searches.load(Ordering::SeqCst) > 1,
        "the start is on a later page"
    );
}

#[test]
async fn a_request_with_a_secret_needs_host_values() {
    let server = Server::with_start(
        0,
        native(record(vec![placeholder(HostManagedKind::Secret)])),
    );
    assert!(matches!(
        server.refusal().await,
        RetryError::NeedsHostValues { .. }
    ));
}

#[test]
async fn a_request_with_native_stream_inputs_needs_stream_input() {
    let streamed = PublicMethodInput::Native {
        value: record(vec![SchemaValue::U32(0)]),
        stream_paths: vec![vec![StreamValuePathStep::RecordField(0)]],
        streams: vec![None],
    }
    .into_typed_schema_value()
    .unwrap();
    let server = Server::with_start(0, streamed);
    assert!(matches!(
        server.refusal().await,
        RetryError::NeedsStreamInput { .. }
    ));
}

#[test]
async fn a_request_with_public_json_stream_inputs_needs_stream_input() {
    let server = Server::with_start(
        0,
        public_json(
            r#"{"kind":"record","value":{"fields":[{"kind":"stream","value":{"provisionalRef":"00000000-0000-4000-8000-000000000011"}}]}}"#,
        ),
    );
    assert!(matches!(
        server.refusal().await,
        RetryError::NeedsStreamInput { .. }
    ));
}

/// Public JSON with a stream reference does not decode, so the retry finds its card in the JSON.
#[test]
async fn cards_come_before_stream_inputs() {
    let native_input = PublicMethodInput::Native {
        value: record(vec![
            SchemaValue::U32(0),
            placeholder(HostManagedKind::PermissionCard),
        ]),
        stream_paths: vec![vec![StreamValuePathStep::RecordField(0)]],
        streams: vec![None],
    }
    .into_typed_schema_value()
    .unwrap();
    let json_input = public_json(&format!(
        r#"{{"kind":"record","value":{{"fields":[{{"kind":"stream","value":{{"provisionalRef":"00000000-0000-4000-8000-000000000011"}}}},{{"kind":"string","value":"{}"}}]}}}}"#,
        HostManagedKind::PermissionCard.redacted_placeholder()
    ));
    for (form, streamed) in [("native", native_input), ("public JSON", json_input)] {
        let server = Server::with_start(0, streamed);
        let refusal = server.refusal().await;
        assert!(
            matches!(refusal, RetryError::NeedsCards { .. }),
            "{form}: {refusal:?}"
        );
    }
}

#[test]
async fn a_start_larger_than_the_limit_is_not_read() {
    let mut server = Server::with_start(0, native(record(vec![])));
    let start = server.entries.len() as u64;
    server.omitted.insert(start, MAX_ENTRY_BYTES + 1);

    assert!(matches!(
        server.refusal().await,
        RetryError::RequestUnavailable { .. }
    ));
    assert!(
        !server.entry_reads.lock().unwrap().contains(&start),
        "the retry does not fetch the body of an entry larger than the limit"
    );
}

#[test]
async fn a_finished_original_without_a_start_is_not_started() {
    let mut server = Server::new();
    server.push_start(DECOY, METHOD, native(record(vec![SchemaValue::S64(7)])));
    assert!(matches!(
        server.refusal().await,
        RetryError::NotStarted { .. }
    ));
}

#[test]
async fn an_undecodable_request_is_unavailable() {
    let server = Server::with_start(
        0,
        SchemaValue::Bool(true).into_typed_schema_value().unwrap(),
    );
    assert!(matches!(
        server.refusal().await,
        RetryError::RequestUnavailable { .. }
    ));
}

/// The original finished before the retry started, so its start is not after the last entry that
/// the first page saw; the search stops there even when the log keeps growing.
#[test]
async fn the_search_for_the_start_ends_at_the_first_end_of_the_oplog() {
    let mut server = Server::new();
    server.fill(3 * SEARCH_WINDOW);
    server.growth = 2 * SEARCH_WINDOW;
    let first_end = server.entries.len() as u64;

    assert!(matches!(
        server.refusal().await,
        RetryError::NotStarted { .. }
    ));
    assert_eq!(
        server.searches.load(Ordering::SeqCst),
        first_end.div_ceil(SEARCH_WINDOW),
        "the search reads the pages up to the first end of the oplog only"
    );
}

/// The retry also fetches and applies a `Revert` entry that the search page omits.
#[test]
async fn a_start_that_a_revert_dropped_is_not_retried() {
    for omit_revert in [false, true] {
        let mut server = Server::new();
        server.push_start(ORIGINAL, METHOD, native(record(vec![SchemaValue::S64(5)])));
        server.push_start(ORIGINAL, METHOD, native(record(vec![SchemaValue::S64(6)])));
        server.omitted.insert(3, MAX_ENTRY_BYTES + 1);
        server.push_revert(2, 3);
        if omit_revert {
            server.omitted.insert(4, MAX_ENTRY_BYTES);
        }
        assert!(
            matches!(server.refusal().await, RetryError::NotStarted { .. }),
            "omitted revert: {omit_revert}"
        );
    }
}

/// The oplog no longer retains its first entries after the `Create` entry, but it retains the
/// start of the original. The retry reads the end of the oplog from the retained start, so it
/// sends the request.
#[test]
async fn a_retry_of_an_oplog_with_an_expired_prefix_reads_from_the_retained_start() {
    let mut server = Server::with_start(2, native(record(vec![SchemaValue::S64(5)])));
    server.retained_start = 4;

    server.retry().await.unwrap();

    assert_eq!(server.invokes.lock().unwrap().len(), 1);
}

/// The retry reads attempt A of the original as failed. Then a revert drops A, and the key of A
/// starts attempt B with the same invocation ID and other arguments, before the search. B also
/// failed, so its summary equals the one of A. The search finds the start of B, which would send
/// the request of B on the state of A. The retry sends nothing, for a method and for a hosted
/// tool.
#[test]
async fn an_attempt_that_starts_after_the_state_was_read_is_not_retried() {
    for hosted_tool in [false, true] {
        let mut server = Server::new();
        if hosted_tool {
            let a = server.push_tool_start(native(SchemaValue::Bool(false)));
            server.push_entity_start(a, None, Streams::default());
            server.push_revert(a.as_u64(), a.as_u64() + 1);
            let b = server.push_tool_start(native(SchemaValue::Bool(true)));
            server.push_entity_start(b, None, Streams::default());
            server.after_state_read = 3;
        } else {
            server.push_start(ORIGINAL, METHOD, native(record(vec![SchemaValue::S64(5)])));
            server.push_revert(2, 2);
            server.push_start(ORIGINAL, METHOD, native(record(vec![SchemaValue::S64(6)])));
            server.after_state_read = 2;
        }

        let error = server.refusal().await;

        assert!(
            matches!(error, RetryError::RequestUnavailable { .. }),
            "hosted tool: {hosted_tool}: {error:?}"
        );
    }
}

#[test]
async fn a_kept_start_larger_than_the_limit_is_not_replaced_by_a_dropped_start() {
    let mut server = Server::new();
    server.push_start(ORIGINAL, METHOD, native(record(vec![SchemaValue::S64(5)])));
    server.push_revert(2, 2);
    server.push_start(ORIGINAL, METHOD, native(record(vec![SchemaValue::S64(7)])));
    server.omitted.insert(4, MAX_ENTRY_BYTES + 1);
    assert!(matches!(
        server.refusal().await,
        RetryError::RequestUnavailable { .. }
    ));
}

/// A revert and a new run with the original's key after the first search read do not change the
/// request that the retry sends, also when the last search page holds them, whole or omitted.
#[test]
async fn the_retry_ignores_entries_after_the_end_of_its_search() {
    for omit_later in [false, true] {
        let parameters = record(vec![SchemaValue::S64(5)]);
        let mut server = Server::new();
        server.push_start(ORIGINAL, METHOD, native(parameters.clone()));
        server.fill(SEARCH_WINDOW - 1);
        server.push_revert(2, 2 + SEARCH_WINDOW - 1);
        server.push_start(ORIGINAL, METHOD, native(record(vec![SchemaValue::S64(7)])));
        server.later = 2;
        let later = [server.entries.len() as u64 - 1, server.entries.len() as u64];
        if omit_later {
            for index in later {
                server.omitted.insert(index, MAX_ENTRY_BYTES);
            }
        }

        server.retry().await.unwrap();

        let invokes = server.invokes.lock().unwrap();
        let [invoke] = invokes.as_slice() else {
            panic!("the retry sends one invocation: {invokes:?}");
        };
        assert_eq!(
            invoke.method_parameters,
            ExternalSchemaValue::try_from(parameters).unwrap(),
            "the retry sends the start that its search end keeps (omitted: {omit_later})"
        );
        let entry_reads = server.entry_reads.lock().unwrap();
        assert!(
            later.iter().all(|index| !entry_reads.contains(index)),
            "the retry fetches no entry after the end of its search: {entry_reads:?}"
        );
    }
}

/// A cancel request does not end a running invocation: it keeps running until its code ends it.
#[test]
async fn a_running_invocation_with_a_cancel_request_is_not_finished() {
    let mut server = Server::with_start(0, native(record(vec![SchemaValue::S64(5)])));
    server.push_cancel();
    server.state = InvocationState::Running;
    server.cancel_requested = true;
    assert!(matches!(
        server.refusal().await,
        RetryError::NotFinished {
            state: InvocationState::Running,
            ..
        }
    ));
}

/// An invocation that its code ended after a cancel request is retried with its recorded request.
/// The cancel entries after its start also name the original's ID.
#[test]
async fn an_invocation_cancelled_after_its_start_is_retried() {
    let parameters = record(vec![SchemaValue::S64(5)]);
    let mut server = Server::with_start(0, native(parameters.clone()));
    server.push_cancel();
    server.state = InvocationState::Cancelled;

    server.retry().await.unwrap();

    let invokes = server.invokes.lock().unwrap();
    let [invoke] = invokes.as_slice() else {
        panic!("the retry sends one invocation: {invokes:?}");
    };
    assert_eq!(
        invoke.method_parameters,
        ExternalSchemaValue::try_from(parameters).unwrap()
    );
}

/// An invocation that was withdrawn before it started has no start, so it has no request to
/// send again.
#[test]
async fn an_invocation_withdrawn_before_its_start_is_not_started() {
    let mut server = Server::new();
    server.push(PublicOplogEntry::CancelPendingInvocation(
        CancelPendingInvocationParams {
            timestamp: Timestamp::from(0),
            invocation_id: InvocationId(ORIGINAL),
            requester: None,
            removal_reason: None,
        },
    ));
    server.state = InvocationState::Cancelled;
    assert!(matches!(
        server.refusal().await,
        RetryError::NotStarted { .. }
    ));
}

#[test]
async fn a_hosted_tool_retry_runs_on_the_original_incarnation_and_deployment_and_refuses_files() {
    let server = Server::with_tool_start(native(SchemaValue::Bool(true)), None, Streams::default());

    let retried = server.retry().await.unwrap();

    let sent = server.tool_invokes.lock().unwrap().clone();
    let [request] = sent.as_slice() else {
        panic!("the retry sends one tool invocation: {sent:?}");
    };
    assert_eq!(request.agent_id, Some(AGENT.0));
    assert_eq!(request.tool_name, TOOL);
    assert_eq!(request.command_path, vec![COMMAND.to_string()]);
    assert_eq!(
        request.expected_fingerprint,
        Some(FINGERPRINT),
        "the retry names the incarnation that ran the original"
    );
    assert!(
        request.refuse_provisioned_files == Some(true),
        "the retry asks the server to refuse a tool with files"
    );
    let describes = server.tool_describes.lock().unwrap().clone();
    let [described] = describes.as_slice() else {
        panic!("the retry describes the tool once: {describes:?}");
    };
    assert_eq!(
        (described.agent_id, described.tool_name.as_str()),
        (Some(AGENT.0), TOOL),
        "the retry describes the tool as the agent sees it"
    );
    assert_eq!(
        request.expected_deployment_revision,
        Some(DESCRIBED_REVISION),
        "the retry names the deployment that it described"
    );
    assert!(server.invokes.lock().unwrap().is_empty());
    assert_eq!(
        retried.original_invocation_id,
        format!("{AGENT}.{ORIGINAL}")
    );
}

/// The description is the check that the retry runs on the deployment that it described, so a
/// retry whose description fails starts nothing. The next retry on the same server runs.
#[test]
async fn a_hosted_tool_retry_whose_description_fails_starts_nothing() {
    let server = Server::with_tool_start(native(SchemaValue::Bool(true)), None, Streams::default());
    *server.describe_failures.lock().unwrap() = 1;

    let error = server.retry().await.expect_err("the description failed");

    assert!(
        matches!(
            error.downcast_ref::<crate::error::service::ServiceError>().map(|error| &error.kind),
            Some(crate::error::service::ServiceErrorKind::ErrorResponse(response))
                if response.status_code == 503
        ),
        "the retry returns the failure of the description: {error:?}"
    );
    assert!(server.tool_invokes.lock().unwrap().is_empty());
    server.retry().await.unwrap();
    let tool_invokes = server.tool_invokes.lock().unwrap().clone();
    let [request] = tool_invokes.as_slice() else {
        panic!("the next retry starts the tool once: {tool_invokes:?}");
    };
    assert_eq!(
        request.expected_deployment_revision,
        Some(DESCRIBED_REVISION)
    );
}

/// The original ran the command `no-stream`. A later deployment removed it and made `no-stream` an
/// alias of `publish`, so the server would resolve the recorded path to `publish`. The retry
/// starts nothing.
#[test]
async fn a_recorded_command_that_became_an_alias_of_another_is_not_retried() {
    use golem_common::schema::tool::{
        CommandBody, CommandIndex, CommandNode, CommandTree, Doc, Globals, Positionals,
    };
    let node = |name: &str, aliases: Vec<String>, subcommands, body| CommandNode {
        name: name.to_string(),
        aliases,
        doc: Doc::default(),
        http: None,
        globals: Globals::default(),
        subcommands,
        body,
    };
    let body = CommandBody {
        positionals: Positionals::default(),
        options: vec![],
        flags: vec![],
        constraints: vec![],
        stdin: None,
        stdout: None,
        stderr: None,
        result: None,
        errors: vec![],
        annotations: None,
        prompt_hint: None,
    };
    let mut server =
        Server::with_tool_start(native(SchemaValue::Bool(true)), None, Streams::default());
    server.described_commands = CommandTree {
        nodes: vec![
            node(TOOL, vec![], vec![CommandIndex(1)], None),
            node("publish", vec![COMMAND.to_string()], vec![], Some(body)),
        ],
    };

    let error = server.refusal().await;

    assert!(
        matches!(&error, RetryError::RequestUnavailable { reason, .. } if reason.contains("publish")),
        "the retry names the command that the path now selects: {error:?}"
    );
    assert!(server.tool_invokes.lock().unwrap().is_empty());
}

/// A revert dropped attempt A of the original, and the same key started attempt B with the same
/// invocation ID, another input and another env overlay. The retry reads the request and the root
/// tool start of B: with stdin attached to B it is refused and sends nothing, and without stdin it
/// sends the input and the overlay of B. A and B are on separate search pages.
#[test]
async fn a_hosted_tool_retry_after_a_revert_reads_the_attempt_that_survived() {
    let overlay = |term: &str| Some(BTreeMap::from([("TERM".to_string(), term.to_string())]));
    for b_reads_stdin in [true, false] {
        let mut server = Server::new();
        let a = server.push_tool_start(native(SchemaValue::Bool(false)));
        server.push_entity_start(a, overlay("old"), Streams::default());
        server.push_revert(a.as_u64(), a.as_u64() + 1);
        let b = server.push_tool_start(native(SchemaValue::Bool(true)));
        server.push_entity_start(
            b,
            overlay("new"),
            Streams {
                stdin: b_reads_stdin,
                ..Streams::default()
            },
        );

        if b_reads_stdin {
            assert!(
                matches!(server.refusal().await, RetryError::NeedsStreamInput { .. }),
                "the stdin of the attempt that survived refuses the retry"
            );
            continue;
        }
        server.retry().await.unwrap();
        let sent = server.tool_invokes.lock().unwrap().clone();
        let [request] = sent.as_slice() else {
            panic!("the retry sends one tool invocation: {sent:?}");
        };
        assert_eq!(
            (request.input.clone(), request.env_overlay.clone()),
            (
                Some(ExternalTypedSchemaValue::try_from(native(SchemaValue::Bool(true))).unwrap()),
                Some(HashMap::from([("TERM".to_string(), "new".to_string())])),
            ),
            "the retry sends the input and the overlay of the attempt that survived"
        );
    }
}

#[test]
async fn a_hosted_tool_retry_that_the_server_refuses_for_files_reads_tool_files() {
    let mut server =
        Server::with_tool_start(native(SchemaValue::Bool(true)), None, Streams::default());
    server.tool_provisions_files = true;

    assert_eq!(
        server.refusal().await,
        RetryError::ReadsToolFiles {
            tool_name: TOOL.to_string()
        }
    );
}

#[test]
async fn a_hosted_tool_request_with_a_secret_needs_host_values() {
    let server = Server::with_tool_start(
        native(record(vec![placeholder(HostManagedKind::Secret)])),
        None,
        Streams::default(),
    );

    assert!(matches!(
        server.refusal().await,
        RetryError::NeedsHostValues { .. }
    ));
}

#[test]
async fn a_hosted_tool_retry_sends_the_env_overlay_of_the_original() {
    let overlay = BTreeMap::from([("COLUMNS".to_string(), "99".to_string())]);
    let server = Server::with_tool_start(
        native(SchemaValue::Bool(true)),
        Some(overlay.clone()),
        Streams::default(),
    );

    server.retry().await.unwrap();

    let sent = server.tool_invokes.lock().unwrap().clone();
    let [request] = sent.as_slice() else {
        panic!("the retry sends one tool invocation: {sent:?}");
    };
    assert_eq!(
        request.env_overlay,
        Some(
            overlay
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>()
        ),
        "the retry sends the overlay of the original's root entity start, not another one's"
    );
}

#[test]
async fn a_hosted_tool_retry_of_a_stdin_fed_original_needs_stream_input() {
    let server = Server::with_tool_start(
        native(SchemaValue::Bool(true)),
        None,
        Streams {
            stdin: true,
            ..Default::default()
        },
    );

    assert!(matches!(
        server.refusal().await,
        RetryError::NeedsStreamInput { .. }
    ));
}

#[test]
async fn a_hosted_tool_retry_of_an_original_with_attached_output_needs_stream_output() {
    for streams in [
        Streams {
            stdout: true,
            ..Default::default()
        },
        Streams {
            stderr: true,
            ..Default::default()
        },
    ] {
        let server = Server::with_tool_start(native(SchemaValue::Bool(true)), None, streams);

        assert!(matches!(
            server.refusal().await,
            RetryError::NeedsStreamOutput { .. }
        ));
    }
}

/// A read from an index scans the oplog before it, so only the first page of the search for the
/// root entity start of the original starts at an index; the next pages follow the cursor.
#[test]
async fn the_search_for_the_root_tool_start_follows_the_cursor() {
    let mut server =
        Server::with_tool_start(native(SchemaValue::Bool(true)), None, Streams::default());
    server.page_size = 1;

    server.retry().await.unwrap();

    assert_eq!(server.tool_invokes.lock().unwrap().len(), 1);
    assert_eq!(
        server.index_reads.load(Ordering::SeqCst),
        1,
        "only the first read starts at an index"
    );
}

/// The retry does not fetch an entity start larger than the limit. When it is a decoy, the retry
/// finds the start of the original after it; when it can be the original's, the retry is refused.
#[test]
async fn a_root_tool_start_larger_than_the_limit_is_not_read() {
    // `with_tool_start` puts the decoy entity start at index 3 and the original's at index 4.
    for (oversized, refused) in [(3, false), (4, true)] {
        let mut server =
            Server::with_tool_start(native(SchemaValue::Bool(true)), None, Streams::default());
        server.omitted.insert(oversized, MAX_ENTRY_BYTES + 1);

        if refused {
            assert!(matches!(
                server.refusal().await,
                RetryError::RequestUnavailable { .. }
            ));
        } else {
            server.retry().await.unwrap();
        }
        assert!(
            !server.entry_reads.lock().unwrap().contains(&oversized),
            "the retry does not fetch the body of an entity start larger than the limit"
        );
    }
}

/// The scalar invoke cannot receive a stream, so the retry refuses a method whose result contains
/// one before it sends anything, also when the request has no stream inputs. The agent runs the
/// component revision of its incarnation, so the agent type of that revision decides.
#[test]
async fn a_durable_retry_checks_the_result_of_the_revision_that_the_agent_runs() {
    for running in [true, false] {
        let mut server = Server::with_start(0, native(record(vec![SchemaValue::S64(5)])));
        server.running = vec![agent_type(AgentMode::Durable, running)];
        if running {
            assert!(matches!(
                server.refusal().await,
                RetryError::NeedsStreamResult { .. }
            ));
        } else {
            server.retry().await.unwrap();
            assert_eq!(server.invokes.lock().unwrap().len(), 1);
        }
    }
}

/// A revision that does not declare the agent type is not the one the agent runs.
#[test]
async fn a_revision_without_the_agent_type_is_unavailable() {
    let mut server = Server::with_start(0, native(record(vec![SchemaValue::S64(5)])));
    server.running = vec![];
    assert!(matches!(
        server.refusal().await,
        RetryError::RequestUnavailable { .. }
    ));
}

/// An ephemeral agent runs one invocation only, and GOL-1085 removes ephemeral agents, so the
/// retry refuses the invocation of a method of an ephemeral agent before it sends anything.
#[test]
async fn a_method_of_an_ephemeral_agent_is_not_retried() {
    let mut server = Server::with_start(0, native(record(vec![SchemaValue::S64(5)])));
    server.set_ephemeral();

    assert!(matches!(
        server.refusal().await,
        RetryError::EphemeralUnsupported { .. }
    ));
}

/// The retry refuses an invocation of a tool that an ephemeral agent hosts before it describes or
/// starts the tool.
#[test]
async fn a_tool_hosted_by_an_ephemeral_agent_is_not_retried() {
    let mut server =
        Server::with_tool_start(native(SchemaValue::Bool(true)), None, Streams::default());
    server.set_ephemeral();

    assert!(matches!(
        server.refusal().await,
        RetryError::EphemeralUnsupported { .. }
    ));
    assert!(server.tool_describes.lock().unwrap().is_empty());
    assert!(server.tool_invokes.lock().unwrap().is_empty());
}

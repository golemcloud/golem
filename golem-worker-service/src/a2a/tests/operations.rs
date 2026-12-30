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

//! The A2A operations on a real worker service over the recording worker client, with an
//! authorizer that records each request and answers as the test chooses.

use crate::a2a::denial::A2aFailure;
use crate::a2a::operations::{
    A2aAuthority, A2aExport, A2aOperations, OUTPUT_ARTIFACT_ID, RESULT_ARTIFACT_ID,
    STREAM_PAGE_BYTES, STREAM_PAGE_ITEMS,
};
use crate::mcp::{InvocationHarness, NativeSessions, ScriptedInvocation, ScriptedSession};
use crate::service::worker::test_audit::test_audit;
use async_trait::async_trait;
use futures::FutureExt;
use golem_a2a::a2a::{
    A2AError, CancelTaskRequest, GetTaskRequest, ListTasksRequest, Message, Part, Role,
    SendMessageConfiguration, SendMessageRequest, SendMessageResponse, Task, TaskState,
};
use golem_api_grpc::proto::golem::worker::{InvocationRejectionReason, agent_target};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    InvocationLifecycleState as State, ReadStreamSlotSuccess, StreamSlotItem,
    StreamSlotReadAdmission, stream_slot_item,
};
use golem_common::base_model::agent::A2aDetails;
use golem_common::model::agent::{
    AgentMetadataDto, AgentMode, AgentOrigin, AgentTypeName, Snapshotting,
};
use golem_common::model::authority::{
    AuthorizationRequest, CatalogOperation, Decision, Denial, Grantors, InvocationOwner,
    InvocationTarget, Resource, Scope, Target,
};
use golem_common::model::caller::{Caller, Claims, Pair, Principal, UserPrincipal};
use golem_common::model::component::ComponentId;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{
    AgentFingerprint, AgentId, AgentInvocationOutput, AgentInvocationResult, IdempotencyKey,
    IdempotencyScope, InvocationId, OwnedInvocationId, Timestamp,
};
use golem_common::schema::agent::{
    AgentConstructorSchema, AgentMethodSchema, AgentTypeKind, AgentTypeSchema, InputSchema,
    NamedField, OutputSchema,
};
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::multimodal::{
    StandardPart, TaskUpdate, standard_multimodal_schema_type, standard_multimodal_value,
    task_update_schema_type,
};
use golem_common::schema::schema_type::{ResultSpec, SchemaType, VariantCaseType};
use golem_common::schema::schema_value::{ResultValuePayload, SchemaValue, VariantValuePayload};
use golem_schema::Empty;
use golem_schema::proto::golem::schema::{
    SchemaGraph as ProtoSchemaGraph, SchemaValue as ProtoSchemaValue,
};
use golem_service_base::model::auth::{AuthCtx, Authorizer};
use prost::Message as _;
use serde_json::json;
use std::sync::{Arc, Mutex};
use test_r::test;
use uuid::Uuid;

pub(super) const HANDLER: &str = "handle";

/// The authorizer of the tests: it records every decision request, denies them all with
/// `deny` when it is set, denies only the operation of `deny_only` when it is set, and hides the
/// tasks of `hidden` from listings.
#[derive(Default)]
pub(super) struct TestAuthorizer {
    pub(super) requests: Mutex<Vec<AuthorizationRequest>>,
    pub(super) deny: Mutex<Option<Denial>>,
    pub(super) deny_only: Mutex<Option<(CatalogOperation, Denial)>>,
    pub(super) hidden: Mutex<Vec<String>>,
}

#[async_trait]
impl Authorizer for TestAuthorizer {
    async fn decide(&self, request: &AuthorizationRequest) -> Decision {
        self.requests.lock().unwrap().push(request.clone());
        if let Some((operation, denial)) = self.deny_only.lock().unwrap().clone()
            && request.operation.name() == operation
        {
            return Decision::Deny(denial);
        }
        match self.deny.lock().unwrap().clone() {
            Some(denial) => Decision::Deny(denial),
            None => Decision::Allow(Grantors::default()),
        }
    }

    async fn filter(&self, _request: &AuthorizationRequest, targets: Vec<Target>) -> Vec<Target> {
        let hidden = self.hidden.lock().unwrap();
        targets
            .into_iter()
            .filter(|target| match target {
                Target::Invocation(InvocationTarget {
                    invocation_id,
                    owner: InvocationOwner::Agent(agent),
                }) => !hidden
                    .contains(&OwnedInvocationId::new(agent.agent_id, *invocation_id).to_string()),
                other => panic!("a listing filters invocation targets, not {other:?}"),
            })
            .collect()
    }

    async fn scope(&self, _request: &AuthorizationRequest) -> Scope {
        Scope::default()
    }
}

pub(super) struct Fixture {
    pub(super) harness: InvocationHarness,
    pub(super) authorizer: Arc<TestAuthorizer>,
    pub(super) operations: A2aOperations,
    pub(super) export: A2aExport,
}

fn case(name: &str, payload: Option<SchemaType>) -> VariantCaseType {
    VariantCaseType {
        name: name.into(),
        payload,
        metadata: Default::default(),
    }
}

/// `result<multimodal, variant { busy(string), rejected(multimodal) }>`.
fn guarded() -> SchemaType {
    SchemaType::result(ResultSpec {
        ok: Some(Box::new(standard_multimodal_schema_type())),
        err: Some(Box::new(SchemaType::variant(vec![
            case("busy", Some(SchemaType::string())),
            case("rejected", Some(standard_multimodal_schema_type())),
        ]))),
    })
}

pub(super) fn updates() -> SchemaType {
    SchemaType::stream(Some(task_update_schema_type()))
}

fn chunks() -> SchemaType {
    SchemaType::stream(Some(standard_multimodal_schema_type()))
}

/// A harness whose agent type `Support` has the A2A handler `handle` with `output`, and a
/// constructor that takes one `topic` when `constructor_parameter` is set.
pub(super) async fn fixture(output: SchemaType, constructor_parameter: bool) -> Fixture {
    let agent_type = AgentTypeSchema {
        type_name: AgentTypeName("Support".into()),
        kind: AgentTypeKind::Regular,
        description: String::new(),
        source_language: String::new(),
        schema: SchemaGraph::empty(),
        constructor: AgentConstructorSchema {
            name: Some("new".into()),
            description: String::new(),
            prompt_hint: None,
            input_schema: if constructor_parameter {
                InputSchema::parameters([NamedField::user_supplied("topic", SchemaType::string())])
            } else {
                InputSchema::Parameters(vec![])
            },
        },
        methods: vec![AgentMethodSchema {
            name: HANDLER.into(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters([NamedField::user_supplied(
                "message",
                standard_multimodal_schema_type(),
            )]),
            output_schema: OutputSchema::Single(Box::new(output)),
            http_endpoint: vec![],
            read_only: None,
        }],
        dependencies: vec![],
        mode: AgentMode::Durable,
        serial: true,
        http_mount: None,
        snapshotting: Snapshotting::Disabled(Empty {}),
        config: vec![],
        a2a: Some(A2aDetails {
            handler: HANDLER.into(),
            accepts: vec![],
            produces: vec![],
            skills: vec![],
        }),
    };
    let harness = InvocationHarness::with_agent_type(
        AgentInvocationOutput {
            result: AgentInvocationResult::AgentInitialization,
            consumed_fuel: None,
            invocation_status: None,
            component_revision: None,
            agent_id: None,
            idempotency_key: None,
            oplog_index: None,
            agent_fingerprint: None,
            background_failure: None,
        },
        agent_type,
        ComponentId(Uuid::new_v4()),
        EnvironmentId(Uuid::new_v4()),
    );
    harness.native_sessions.lock().unwrap().mode = NativeSessions::Scripted;
    let authorizer = Arc::new(TestAuthorizer::default());
    let operations = A2aOperations::new(
        harness.worker_service.clone(),
        Arc::new(A2aAuthority::new(authorizer.clone(), test_audit())),
    );
    let export = A2aExport::resolve(
        &harness.worker_service,
        harness.environment_id,
        &AgentTypeName("Support".into()),
    )
    .await
    .unwrap();
    Fixture {
        harness,
        authorizer,
        operations,
        export,
    }
}

impl Fixture {
    /// An existing agent of the type.
    pub(super) fn agent(&self, low: u64) -> AgentId {
        let agent_id = AgentId::from_parts(self.harness.type_id.into(), u128::from(low));
        self.harness.add_agent(agent_id, AgentOrigin::Created, None);
        agent_id
    }

    /// Makes `invocation` known, as the newest invocation of the agent.
    pub(super) fn known(&self, invocation: ScriptedInvocation) {
        self.harness
            .invocations
            .lock()
            .unwrap()
            .invocations
            .insert(0, invocation);
    }

    /// The next invocation session accepts `invocation`, and finishes at once with `finish`.
    pub(super) fn starts(&self, invocation: ScriptedInvocation, finish: bool) {
        self.session(
            invocation,
            if finish {
                ScriptedSession::Finishes
            } else {
                ScriptedSession::Runs
            },
        );
    }

    /// The next invocation session answers its start for `invocation` as `session` scripts.
    pub(super) fn session(&self, invocation: ScriptedInvocation, session: ScriptedSession) {
        self.harness
            .invocations
            .lock()
            .unwrap()
            .starts
            .push_back((invocation, session));
    }

    pub(super) fn reads(&self, pages: impl IntoIterator<Item = Option<ReadStreamSlotSuccess>>) {
        self.harness
            .durable_stream_reads
            .lock()
            .unwrap()
            .extend(pages);
    }

    pub(super) fn deny(&self, denial: Denial) {
        *self.authorizer.deny.lock().unwrap() = Some(denial);
    }

    pub(super) fn decided(&self) -> Vec<CatalogOperation> {
        self.authorizer
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.operation.name())
            .collect()
    }

    pub(super) fn cancels(&self) -> usize {
        self.harness.invocations.lock().unwrap().cancels.len()
    }

    pub(super) fn sessions(&self) -> Vec<golem_api_grpc::proto::golem::worker::InvocationStart> {
        self.harness.native_sessions.lock().unwrap().starts.clone()
    }

    pub(super) async fn send(
        &self,
        caller: &Caller,
        message: Message,
        return_immediately: bool,
        history_length: Option<i32>,
    ) -> Result<Task, A2aFailure> {
        let response = self
            .operations
            .send_message(
                &self.export,
                caller,
                SendMessageRequest {
                    message,
                    configuration: Some(SendMessageConfiguration {
                        accepted_output_modes: None,
                        task_push_notification_config: None,
                        history_length,
                        return_immediately: Some(return_immediately),
                    }),
                    metadata: None,
                    tenant: None,
                },
            )
            .await?;
        match response {
            SendMessageResponse::Task(task) => Ok(task),
            SendMessageResponse::Message(message) => panic!("a message answer: {message:?}"),
        }
    }

    pub(super) async fn get(
        &self,
        task: &OwnedInvocationId,
        history_length: Option<i32>,
    ) -> Result<Task, A2aFailure> {
        self.operations
            .get_task(
                &self.export,
                &Caller::anonymous(),
                GetTaskRequest {
                    id: task.to_string(),
                    history_length,
                    tenant: None,
                },
            )
            .await
    }

    pub(super) async fn cancel(&self, task: &OwnedInvocationId) -> Result<Task, A2aFailure> {
        self.operations
            .cancel_task(
                &self.export,
                &Caller::anonymous(),
                CancelTaskRequest {
                    id: task.to_string(),
                    metadata: None,
                    tenant: None,
                },
            )
            .await
    }

    pub(super) async fn list(
        &self,
        request: ListTasksRequest,
    ) -> Result<golem_a2a::a2a::ListTasksResponse, A2aFailure> {
        self.operations
            .list_tasks(&self.export, &Caller::anonymous(), request)
            .await
    }
}

pub(super) fn signed_in() -> Caller {
    Caller::entry(Principal::User(UserPrincipal {
        pair: Pair::new("https://login.acme.example/", "ana"),
        claims: Claims::from_json(r#"{"sub":"ana"}"#.to_string()).unwrap(),
        authenticated_at: "2026-12-11T10:00:00.000Z".parse::<Timestamp>().unwrap(),
    }))
}

pub(super) fn invocation(low: u128, state: State, changed_at: i64) -> ScriptedInvocation {
    ScriptedInvocation {
        id: InvocationId(Uuid::from_u128(low)),
        operation: HANDLER.into(),
        state,
        cancel_requested: false,
        changed_at,
        result: None,
    }
}

pub(super) fn with_result(
    mut invocation: ScriptedInvocation,
    result: SchemaValue,
) -> ScriptedInvocation {
    invocation.result = Some(result);
    invocation
}

pub(super) fn task(agent_id: AgentId, low: u128) -> OwnedInvocationId {
    OwnedInvocationId::new(agent_id, InvocationId(Uuid::from_u128(low)))
}

fn text(text: &str) -> StandardPart {
    StandardPart::text(text)
}

pub(super) fn message(id: &str, context: Option<AgentId>, parts: Vec<Part>) -> Message {
    Message {
        message_id: id.into(),
        context_id: context.map(|agent_id| agent_id.to_string()),
        task_id: None,
        role: Role::User,
        parts,
        metadata: None,
        extensions: None,
        reference_task_ids: None,
    }
}

pub(super) fn texts(parts: &[Part]) -> Vec<String> {
    parts
        .iter()
        .map(|part| part.as_text().expect("a text part").to_string())
        .collect()
}

pub(super) fn artifacts(task: &Task) -> Vec<(String, Vec<String>)> {
    task.artifacts
        .iter()
        .flatten()
        .map(|artifact| (artifact.artifact_id.clone(), texts(&artifact.parts)))
        .collect()
}

pub(super) fn history(task: &Task) -> Vec<Vec<String>> {
    task.history
        .iter()
        .flatten()
        .map(|message| {
            assert_eq!(
                message.role,
                Role::Agent,
                "history holds agent messages only"
            );
            texts(&message.parts)
        })
        .collect()
}

/// One read of a task stream of `element` items, ending at offset `end`.
pub(super) fn page(
    element: SchemaType,
    values: Vec<SchemaValue>,
    end: u8,
    up_to_date: bool,
) -> Option<ReadStreamSlotSuccess> {
    Some(ReadStreamSlotSuccess {
        items: values
            .into_iter()
            .map(|value| StreamSlotItem {
                offset: vec![end],
                content: Some(stream_slot_item::Content::Value(
                    ProtoSchemaValue::try_from(value).unwrap().encode_to_vec(),
                )),
            })
            .collect(),
        next_offset: vec![end],
        element_schema: Some(ProtoSchemaGraph::from(SchemaGraph::anonymous(element))),
        up_to_date,
        ..Default::default()
    })
}

pub(super) fn progress(parts: &[&str]) -> SchemaValue {
    TaskUpdate::progress(parts.iter().map(|part| text(part))).to_schema_value()
}

fn artifact_update(id: &str, parts: &[&str], append: bool) -> SchemaValue {
    TaskUpdate::Artifact {
        id: id.into(),
        parts: parts.iter().map(|part| text(part)).collect(),
        append,
        last: false,
    }
    .to_schema_value()
}

pub(super) fn multimodal(parts: &[&str]) -> SchemaValue {
    standard_multimodal_value(&parts.iter().map(|part| text(part)).collect::<Vec<_>>())
}

fn protocol(failure: A2aFailure) -> A2AError {
    match failure {
        A2aFailure::Protocol(error) => error,
        other => panic!("not a protocol failure: {other:?}"),
    }
}

#[test]
async fn a_first_message_creates_its_context_by_message_id_and_invokes_the_handler_with_its_parts()
{
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let caller = signed_in();
    let scope = IdempotencyScope::of(&caller).unwrap();
    let context = AgentId::idempotent_create(
        fixture.harness.environment_id,
        fixture.harness.type_id,
        &scope,
        &IdempotencyKey::new("m-1".to_string()),
    );
    fixture
        .harness
        .add_agent(context, AgentOrigin::Created, None);
    fixture
        .harness
        .creates
        .responses
        .lock()
        .unwrap()
        .push_back(async { Ok(AgentFingerprint::new()) }.boxed());
    fixture.starts(
        with_result(
            invocation(1, State::Completed, 100),
            multimodal(&["hi back"]),
        ),
        true,
    );

    let task = fixture
        .send(
            &caller,
            message(
                "m-1",
                None,
                vec![Part::text("hello"), Part::data(json!({"order": 7}))],
            ),
            false,
            None,
        )
        .await
        .unwrap();

    let creates = fixture.harness.creates.calls.lock().unwrap();
    assert_eq!(creates.len(), 1, "one create");
    assert_eq!(
        creates[0].target.agent_id, context,
        "the create derives its agent from the caller's scope and the messageId"
    );
    let sessions = fixture.sessions();
    assert_eq!(sessions.len(), 1, "one handler invocation");
    let start = &sessions[0];
    assert_eq!(start.method_name.as_deref(), Some(HANDLER));
    assert_eq!(
        start.auth_ctx,
        Some(AuthCtx::System.into()),
        "the invocation carries the system authority, as every routed invocation does"
    );
    assert_eq!(
        start
            .target
            .as_ref()
            .and_then(|target| target.target.clone()),
        Some(agent_target::Target::Id(context.into())),
        "the handler runs on the created context"
    );
    assert_eq!(
        start.idempotency_key.as_ref().map(|key| key.value.as_str()),
        Some("m-1"),
        "the invocation is keyed by the messageId"
    );
    assert_eq!(
        start.input,
        Some(
            ProtoSchemaValue::try_from(SchemaValue::Record {
                fields: vec![standard_multimodal_value(&[
                    text("hello"),
                    StandardPart::Data {
                        data: json!({"order": 7}).to_string(),
                        annotations: Default::default(),
                    },
                ])],
            })
            .unwrap()
        ),
        "the message's parts are the handler's one standard multimodal, in order"
    );
    assert_eq!(task.id, task_of(context, 1));
    assert_eq!(task.context_id, context.to_string());
    assert_eq!(task.status.state, TaskState::Completed);
    assert_eq!(
        artifacts(&task),
        vec![(RESULT_ARTIFACT_ID.to_string(), vec!["hi back".to_string()])]
    );
}

pub(super) fn task_of(agent_id: AgentId, low: u128) -> String {
    task(agent_id, low).to_string()
}

#[test]
async fn a_first_message_to_a_type_with_constructor_parameters_creates_nothing() {
    let fixture = fixture(standard_multimodal_schema_type(), true).await;

    let failure = fixture
        .send(
            &signed_in(),
            message("m-1", None, vec![Part::text("hello")]),
            false,
            None,
        )
        .await
        .unwrap_err();

    assert_eq!(protocol(failure).code, A2AError::invalid_params("").code);
    assert!(
        fixture.harness.creates.calls.lock().unwrap().is_empty(),
        "no create"
    );
    assert!(fixture.sessions().is_empty(), "no invocation");
}

#[test]
async fn a_message_to_an_existing_context_never_creates_and_an_unknown_one_creates_nothing() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    fixture.starts(
        with_result(invocation(1, State::Completed, 100), multimodal(&["ok"])),
        true,
    );

    let task = fixture
        .send(
            &Caller::anonymous(),
            message("m-1", Some(context), vec![Part::text("hi")]),
            false,
            None,
        )
        .await
        .unwrap();
    let unknown = AgentId::from_parts(fixture.harness.type_id.into(), 2);
    let missing = fixture
        .send(
            &Caller::anonymous(),
            message("m-2", Some(unknown), vec![Part::text("hi")]),
            false,
            None,
        )
        .await
        .unwrap_err();
    let mut malformed = message("m-3", None, vec![Part::text("hi")]);
    malformed.context_id = Some("not-an-agent".into());
    let malformed = fixture
        .send(&Caller::anonymous(), malformed, false, None)
        .await
        .unwrap_err();

    assert_eq!(task.context_id, context.to_string());
    assert!(
        fixture.harness.creates.calls.lock().unwrap().is_empty(),
        "no create"
    );
    assert_eq!(
        fixture.sessions().len(),
        1,
        "only the existing context ran the handler"
    );
    let missing = protocol(missing);
    assert_eq!(
        (missing.code, missing.message.as_str()),
        (A2AError::invalid_params("").code, "unknown contextId")
    );
    let malformed = protocol(malformed);
    assert_eq!(
        (malformed.code, malformed.message),
        (missing.code, missing.message),
        "a malformed contextId answers as an unknown one"
    );
}

#[test]
async fn a_task_id_must_belong_to_the_context_and_alone_resolves_its_context() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let own = fixture.agent(1);
    let other = fixture.agent(2);
    fixture.known(invocation(1, State::Running, 100));
    let mut mismatched = message("m-1", Some(other), vec![Part::text("answer")]);
    mismatched.task_id = Some(task_of(own, 1));
    let mut alone = message("m-2", None, vec![Part::text("answer")]);
    alone.task_id = Some(task_of(own, 1));

    let mismatched = protocol(
        fixture
            .send(&Caller::anonymous(), mismatched, false, None)
            .await
            .unwrap_err(),
    );
    let alone = protocol(
        fixture
            .send(&Caller::anonymous(), alone, false, None)
            .await
            .unwrap_err(),
    );

    assert_eq!(
        mismatched.code,
        A2AError::task_not_found("").code,
        "a task of another context is unknown in this one"
    );
    assert_eq!(
        alone.code,
        A2AError::unsupported_operation("").code,
        "a taskId alone finds its task, and answering input is not supported"
    );
    assert_eq!(
        fixture.harness.invocations.lock().unwrap().gets,
        vec![InvocationId(Uuid::from_u128(1))],
        "only the matching request read the task"
    );
    assert!(fixture.sessions().is_empty(), "no invocation");
}

#[test]
async fn a_blocking_message_answers_the_ended_task_and_return_immediately_the_running_one() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    fixture.starts(
        with_result(invocation(1, State::Completed, 100), multimodal(&["done"])),
        true,
    );
    fixture.starts(invocation(2, State::Running, 200), false);

    let blocking = fixture
        .send(
            &Caller::anonymous(),
            message("m-1", Some(context), vec![Part::text("a")]),
            false,
            None,
        )
        .await
        .unwrap();
    // The second session never finishes, so only an answer at acceptance returns.
    let immediate = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        fixture.send(
            &Caller::anonymous(),
            message("m-2", Some(context), vec![Part::text("b")]),
            true,
            None,
        ),
    )
    .await
    .expect("returnImmediately answers at acceptance")
    .unwrap();

    assert_eq!(blocking.status.state, TaskState::Completed);
    assert_eq!(immediate.status.state, TaskState::Working);
    assert_eq!(immediate.id, task_of(context, 2));
    assert_eq!(fixture.cancels(), 0, "returning at once cancels nothing");
    let mut tail = fixture
        .harness
        .native_sessions
        .lock()
        .unwrap()
        .tails
        .pop_front()
        .expect("the request stream of the running task's session");
    assert!(
        matches!(
            futures::StreamExt::next(&mut tail).now_or_never(),
            Some(None)
        ),
        "returning at once ends the request stream, so the executor detaches the session"
    );
}

#[test]
async fn get_task_reads_every_committed_update_page_by_page_without_waiting() {
    let fixture = fixture(updates(), false).await;
    let context = fixture.agent(1);
    fixture.known(invocation(1, State::Running, 100));
    fixture.reads([
        page(
            task_update_schema_type(),
            vec![
                progress(&["thinking"]),
                artifact_update("doc", &["a"], false),
            ],
            1,
            false,
        ),
        page(
            task_update_schema_type(),
            vec![
                artifact_update("doc", &["b"], true),
                artifact_update("log", &["x"], false),
            ],
            2,
            false,
        ),
        page(
            task_update_schema_type(),
            vec![progress(&["writing"])],
            3,
            true,
        ),
    ]);

    let task = fixture.get(&task(context, 1), None).await.unwrap();

    assert_eq!(task.status.state, TaskState::Working);
    assert_eq!(
        artifacts(&task),
        vec![
            ("doc".to_string(), vec!["a".to_string(), "b".to_string()]),
            ("log".to_string(), vec!["x".to_string()]),
        ],
        "an appending update extends its artifact, across pages"
    );
    assert_eq!(
        history(&task),
        vec![vec!["thinking".to_string()], vec!["writing".to_string()]]
    );
    let requests = fixture.harness.durable_stream_read_requests.lock().unwrap();
    assert_eq!(
        requests.len(),
        3,
        "the read follows the stream to its current head"
    );
    for (request, from) in requests.iter().zip([vec![], vec![1], vec![2]]) {
        assert_eq!(
            request.admission,
            StreamSlotReadAdmission::Invocation as i32
        );
        assert_eq!(
            request.invocation_key,
            Some(InvocationId(Uuid::from_u128(1)).into())
        );
        assert_eq!(request.session, "", "the read names no session");
        assert_eq!(request.slot, "$result");
        assert_eq!(request.expected_method, HANDLER);
        assert_eq!(
            request.wait_millis, 0,
            "the read never waits for the live tail"
        );
        assert_eq!(request.max_items, STREAM_PAGE_ITEMS);
        assert_eq!(request.max_bytes, STREAM_PAGE_BYTES);
        assert_eq!(
            request.from_offset, from,
            "each page reads after the previous one"
        );
    }
}

#[test]
async fn a_finished_multimodal_stream_task_is_one_artifact_of_every_chunk() {
    let fixture = fixture(chunks(), false).await;
    let context = fixture.agent(1);
    // A stream output's result holds the stream, so the worker service reads no result.
    fixture.known(invocation(1, State::Completed, 100));
    fixture.reads([
        page(
            standard_multimodal_schema_type(),
            vec![multimodal(&["a"]), multimodal(&["b", "c"])],
            1,
            false,
        )
        .map(closed),
        page(
            standard_multimodal_schema_type(),
            vec![multimodal(&["d"])],
            2,
            true,
        )
        .map(closed),
    ]);

    let task = fixture.get(&task(context, 1), None).await.unwrap();

    assert_eq!(task.status.state, TaskState::Completed);
    assert_eq!(
        artifacts(&task),
        vec![(
            OUTPUT_ARTIFACT_ID.to_string(),
            vec!["a".into(), "b".into(), "c".into(), "d".into()]
        )],
        "the chunks append to one artifact, in order, also past a page of a closed stream"
    );
}

fn closed(mut read: ReadStreamSlotSuccess) -> ReadStreamSlotSuccess {
    read.closed = true;
    read
}

#[test]
async fn a_queued_stream_task_is_submitted_without_artifacts() {
    let fixture = fixture(chunks(), false).await;
    let context = fixture.agent(1);
    fixture.known(invocation(1, State::Pending, 100));
    // A queued invocation has not opened its stream, so its read has no element schema.
    fixture.reads([Some(ReadStreamSlotSuccess {
        queued: true,
        up_to_date: true,
        ..Default::default()
    })]);

    let task = fixture.get(&task(context, 1), None).await.unwrap();

    assert_eq!(task.status.state, TaskState::Submitted);
    assert!(artifacts(&task).is_empty(), "no artifact");
}

#[test]
async fn every_task_start_is_a_new_attempt_that_the_executor_admits() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    for low in 1..=3 {
        fixture.starts(
            with_result(invocation(low, State::Completed, 100), multimodal(&["ok"])),
            true,
        );
    }

    for (caller, id) in [
        (signed_in(), "m-1"),
        (signed_in(), "m-2"),
        (Caller::anonymous(), "m-3"),
    ] {
        fixture
            .send(
                &caller,
                message(id, Some(context), vec![Part::text("hi")]),
                false,
                None,
            )
            .await
            .expect("the executor admits the start");
    }

    let attempts = fixture
        .sessions()
        .iter()
        .map(|start| uuid::Uuid::from(start.attempt_id.expect("an attempt")))
        .collect::<Vec<_>>();
    assert!(
        attempts
            .iter()
            .all(|attempt| attempt.get_version() == Some(uuid::Version::Random)),
        "the executor admits a streaming attempt only as a UUIDv4: {attempts:?}"
    );
    assert_ne!(attempts[0], attempts[1]);
    assert_ne!(attempts[1], attempts[2]);
}

/// The tasks that the agent knows.
fn known_tasks(fixture: &Fixture) -> usize {
    fixture
        .harness
        .invocations
        .lock()
        .unwrap()
        .invocations
        .len()
}

#[test]
async fn a_repeated_attempt_whose_session_detaches_answers_the_first_task_that_finished() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    let caller = signed_in();
    let first = || with_result(invocation(1, State::Completed, 200), multimodal(&["done"]));
    fixture.starts(first(), true);
    fixture.session(first(), ScriptedSession::Detaches);

    let sent = fixture
        .send(
            &caller,
            message("m-1", Some(context), vec![Part::text("hi")]),
            false,
            None,
        )
        .await
        .unwrap();
    let retried = fixture
        .send(
            &caller,
            message("m-1", Some(context), vec![Part::text("hi")]),
            false,
            None,
        )
        .await
        .expect("the executor revokes only the retry's attachment");

    assert_eq!(retried.id, sent.id, "the retry answers the first task");
    assert_eq!(retried.status.state, TaskState::Completed);
    assert_eq!(artifacts(&retried), artifacts(&sent));
    assert_eq!(known_tasks(&fixture), 1, "the retry starts nothing");
}

#[test]
async fn a_blocking_send_whose_session_breaks_after_acceptance_answers_the_finished_task() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    fixture.session(
        with_result(invocation(1, State::Completed, 200), multimodal(&["done"])),
        ScriptedSession::Breaks,
    );

    let task = fixture
        .send(
            &signed_in(),
            message("m-1", Some(context), vec![Part::text("hi")]),
            false,
            None,
        )
        .await
        .expect("a lost session after acceptance keeps the task");

    assert_eq!(task.id, task_of(context, 1));
    assert_eq!(
        task.status.state,
        TaskState::Completed,
        "a blocking send waits for the task, which runs on without the session"
    );
    assert_eq!(artifacts(&task).len(), 1);
}

#[test]
async fn a_blocking_send_whose_session_finishes_with_a_failure_answers_the_terminal_task() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    fixture.session(
        with_result(invocation(1, State::Completed, 200), multimodal(&["done"])),
        ScriptedSession::FinishesWithFailure,
    );

    let task = fixture
        .send(
            &signed_in(),
            message("m-1", Some(context), vec![Part::text("hi")]),
            false,
            None,
        )
        .await
        .expect("a failed session after acceptance keeps the task");

    assert_eq!(task.id, task_of(context, 1));
    assert_eq!(
        task.status.state,
        TaskState::Completed,
        "the end of the session is not the end of the task, so a blocking send waits for it"
    );
    assert_eq!(artifacts(&task).len(), 1);
}

/// The task that `message_id` keys for `caller` on `context`, as the executor derives it, in
/// `state` with the result `["done"]`, or with no result when it failed.
fn keyed(
    fixture: &Fixture,
    caller: &Caller,
    context: AgentId,
    message_id: &str,
    state: State,
) -> ScriptedInvocation {
    let fingerprint = fixture.harness.metadata.lock().unwrap()[&context].fingerprint;
    let id = OwnedInvocationId::external(
        context,
        fingerprint,
        HANDLER,
        IdempotencyScope::of(caller),
        Some(&IdempotencyKey::new(message_id.to_string())),
    )
    .id();
    let scripted = match state {
        State::Failed => invocation(0, state, 100),
        _ => with_result(invocation(0, state, 100), multimodal(&["done"])),
    };
    ScriptedInvocation { id, ..scripted }
}

/// Makes `invocation` finish in `finished` after `reads` more status reads, so that only a read
/// after them sees it finished.
fn settles(fixture: &Fixture, invocation: &ScriptedInvocation, finished: State, reads: usize) {
    fixture.harness.invocations.lock().unwrap().settling.push((
        ScriptedInvocation {
            state: finished,
            ..invocation.clone()
        },
        reads,
    ));
}

#[test]
async fn a_retry_answers_the_known_task_of_its_messageid_without_starting_anything() {
    for (state, return_immediately, settled, expected) in [
        (State::Completed, false, None, TaskState::Completed),
        (State::Failed, false, None, TaskState::Failed),
        (State::Running, true, None, TaskState::Working),
        (
            State::Running,
            false,
            Some(State::Completed),
            TaskState::Completed,
        ),
    ] {
        let fixture = fixture(standard_multimodal_schema_type(), false).await;
        let context = fixture.agent(1);
        let caller = signed_in();
        let known = keyed(&fixture, &caller, context, "m-1", state);
        fixture.known(known.clone());
        // The lookup before dispatch and the first read of the wait still see it running.
        if let Some(finished) = settled {
            settles(&fixture, &known, finished, 2);
        }

        let task = fixture
            .send(
                &caller,
                message("m-1", Some(context), vec![Part::text("hi")]),
                return_immediately,
                None,
            )
            .await
            .unwrap();

        let case = format!("{state:?}, returnImmediately {return_immediately}");
        assert_eq!(
            task.id,
            OwnedInvocationId::new(context, known.id).to_string(),
            "{case}: the retry answers the task that its messageId keys under the caller's scope"
        );
        assert_eq!(task.status.state, expected, "{case}");
        assert!(
            fixture.sessions().is_empty(),
            "{case}: the retry starts nothing"
        );
        assert!(
            fixture.decided().contains(&CatalogOperation::ReadTask),
            "{case}: an existing task is answered only as GetTask answers it"
        );
    }
}

#[test]
async fn a_first_send_that_loses_the_race_for_its_messageid_answers_the_winning_task() {
    for return_immediately in [false, true] {
        let fixture = fixture(standard_multimodal_schema_type(), false).await;
        let context = fixture.agent(1);
        let caller = signed_in();
        let winner = keyed(&fixture, &caller, context, "m-1", State::Running);
        // The first read of the wait still sees it running.
        settles(&fixture, &winner, State::Completed, 1);
        fixture.session(
            winner.clone(),
            ScriptedSession::Rejects(InvocationRejectionReason::AttemptConflict),
        );

        let task = fixture
            .send(
                &caller,
                message("m-1", Some(context), vec![Part::text("hi")]),
                return_immediately,
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            task.id,
            OwnedInvocationId::new(context, winner.id).to_string()
        );
        assert_eq!(
            task.status.state,
            if return_immediately {
                TaskState::Working
            } else {
                TaskState::Completed
            },
            "returnImmediately {return_immediately}: a blocking send waits for the winning task"
        );
        assert_eq!(fixture.sessions().len(), 1);
        assert_eq!(known_tasks(&fixture), 1, "the losing send starts nothing");
        assert!(fixture.decided().contains(&CatalogOperation::ReadTask));
    }
}

#[test]
async fn a_blocking_retry_of_a_running_first_send_answers_the_task_once_it_finished() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    let caller = signed_in();
    let first = keyed(&fixture, &caller, context, "m-1", State::Completed);
    fixture.starts(first.clone(), false);

    let sent = fixture
        .send(
            &caller,
            message("m-1", Some(context), vec![Part::text("hi")]),
            true,
            None,
        )
        .await
        .unwrap();
    // The lookup before dispatch and the first read of the wait still see it running.
    settles(&fixture, &first, State::Completed, 2);
    let retried = fixture
        .send(
            &caller,
            message("m-1", Some(context), vec![Part::text("hi")]),
            false,
            None,
        )
        .await
        .unwrap();

    assert_eq!(sent.status.state, TaskState::Working);
    assert_eq!(retried.id, sent.id, "the retry answers the first task");
    assert_eq!(
        retried.status.state,
        TaskState::Completed,
        "a blocking retry waits until the task is terminal"
    );
    assert_eq!(artifacts(&retried).len(), 1);
    assert_eq!(fixture.sessions().len(), 1, "one execution");
}

#[test]
async fn a_denied_read_of_the_known_task_answers_as_a_hidden_context_and_starts_nothing() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    let caller = signed_in();
    fixture.known(keyed(&fixture, &caller, context, "m-1", State::Completed));
    *fixture.authorizer.deny_only.lock().unwrap() = Some((
        CatalogOperation::ReadTask,
        Denial::Forbidden {
            missing_grant: None,
        },
    ));

    let failure = protocol(
        fixture
            .send(
                &caller,
                message("m-1", Some(context), vec![Part::text("hi")]),
                false,
                None,
            )
            .await
            .unwrap_err(),
    );

    assert_eq!(
        (failure.code, failure.message.as_str()),
        (
            A2AError::invalid_params("").code,
            crate::a2a::denial::UNKNOWN_CONTEXT_MESSAGE
        )
    );
    assert!(fixture.sessions().is_empty());
}

#[test]
async fn a_refused_attempt_whose_messageid_keys_no_task_is_an_internal_error() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    let caller = signed_in();
    fixture.session(
        keyed(&fixture, &caller, context, "m-1", State::Completed),
        ScriptedSession::Rejects(InvocationRejectionReason::AttemptConflict),
    );

    let failure = fixture
        .send(
            &caller,
            message("m-2", Some(context), vec![Part::text("hi")]),
            false,
            None,
        )
        .await
        .unwrap_err();

    assert_eq!(
        protocol(failure).code,
        A2AError::internal("").code,
        "the request named no task, and the executor admitted m-2 for no other task"
    );
}

#[test]
async fn a_conflict_of_the_messageid_is_invalid_params() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    fixture.session(
        invocation(1, State::Running, 100),
        ScriptedSession::Rejects(InvocationRejectionReason::IdempotencyConflict),
    );

    let failure = protocol(
        fixture
            .send(
                &signed_in(),
                message("m-1", Some(context), vec![Part::text("changed")]),
                false,
                None,
            )
            .await
            .unwrap_err(),
    );

    assert_eq!(
        (failure.code, failure.message.as_str()),
        (
            A2AError::invalid_params("").code,
            "the messageId was already used by another request"
        )
    );
}

#[test]
async fn an_anonymous_first_message_runs_on_the_agent_that_it_decided_and_created() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    // The create makes the agent at the ID that it was given, which nobody knows before.
    let existing = fixture.agent(99);
    let template = fixture.harness.metadata.lock().unwrap()[&existing].clone();
    let creates = fixture.harness.creates.clone();
    let metadata = fixture.harness.metadata.clone();
    fixture.harness.creates.responses.lock().unwrap().push_back(
        async move {
            let agent_id = creates
                .calls
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .target
                .agent_id;
            metadata.lock().unwrap().insert(
                agent_id,
                AgentMetadataDto {
                    agent_id,
                    ..template
                },
            );
            Ok(AgentFingerprint::new())
        }
        .boxed(),
    );
    fixture.starts(
        with_result(invocation(1, State::Completed, 100), multimodal(&["ok"])),
        true,
    );

    let task = fixture
        .send(
            &Caller::anonymous(),
            message("m-1", None, vec![Part::text("hi")]),
            false,
            None,
        )
        .await;

    let decided = fixture
        .authorizer
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.operation.name() == CatalogOperation::CreateAgent)
        .map(|request| request.operation.parts()[0].target.clone())
        .collect::<Vec<_>>();
    let created = fixture.harness.creates.calls.lock().unwrap()[0]
        .target
        .agent_id;
    assert!(
        matches!(&decided[..], [Target::Agent(agent)] if agent.agent_id == created),
        "the one create decision names the created agent {created}: {decided:?}"
    );
    let task = task.unwrap();
    assert_eq!(task.context_id, created.to_string());
}

#[test]
async fn history_length_keeps_only_the_newest_messages() {
    let fixture = fixture(updates(), false).await;
    let context = fixture.agent(1);
    fixture.known(invocation(1, State::Running, 100));
    let updates = || {
        page(
            task_update_schema_type(),
            vec![progress(&["one"]), progress(&["two"]), progress(&["three"])],
            1,
            true,
        )
    };
    fixture.reads([updates(), updates(), updates()]);

    let none = fixture.get(&task(context, 1), Some(0)).await.unwrap();
    let two = fixture.get(&task(context, 1), Some(2)).await.unwrap();
    let all = fixture.get(&task(context, 1), None).await.unwrap();

    assert_eq!(
        history(&none),
        Vec::<Vec<String>>::new(),
        "0 returns no history"
    );
    assert_eq!(
        history(&two),
        vec![vec!["two".to_string()], vec!["three".to_string()]],
        "a length keeps the newest messages"
    );
    assert_eq!(
        history(&all).len(),
        3,
        "no length returns the whole history"
    );
}

#[test]
async fn a_completed_task_without_its_stream_is_an_internal_error_and_a_removed_task_is_unknown() {
    let fixture = fixture(updates(), false).await;
    let context = fixture.agent(1);
    fixture.known(invocation(1, State::Completed, 100));
    fixture.reads([None]);

    let missing_stream = protocol(fixture.get(&task(context, 1), None).await.unwrap_err());
    let removed = protocol(fixture.get(&task(context, 2), None).await.unwrap_err());

    assert_eq!(
        missing_stream.code,
        A2AError::internal("").code,
        "a task is never returned with its artifacts left out"
    );
    assert_eq!(removed.code, A2AError::task_not_found("").code);
    assert_eq!(
        removed.message,
        A2AError::task_not_found(&task_of(context, 2)).message
    );
}

#[test]
async fn declared_outcomes_of_a_guarded_handler_map_to_their_task_states() {
    let fixture = fixture(guarded(), false).await;
    let context = fixture.agent(1);
    let err = |case, payload| {
        SchemaValue::Result(ResultValuePayload::Err {
            value: Some(Box::new(SchemaValue::Variant(VariantValuePayload {
                case,
                payload: Some(Box::new(payload)),
            }))),
        })
    };
    fixture.known(with_result(
        invocation(1, State::Completed, 100),
        err(1, multimodal(&["not allowed"])),
    ));
    fixture.known(with_result(
        invocation(2, State::Completed, 200),
        err(0, SchemaValue::String("later".into())),
    ));

    let rejected = fixture.get(&task(context, 1), None).await.unwrap();
    let failed = fixture.get(&task(context, 2), None).await.unwrap();

    assert_eq!(rejected.status.state, TaskState::Rejected);
    assert_eq!(
        texts(&rejected.status.message.as_ref().unwrap().parts),
        vec!["not allowed".to_string()]
    );
    assert_eq!(failed.status.state, TaskState::Failed);
    assert!(artifacts(&rejected).is_empty() && artifacts(&failed).is_empty());
}

#[test]
async fn list_tasks_needs_a_context() {
    let fixture = fixture(updates(), false).await;

    let failure = protocol(
        fixture
            .list(ListTasksRequest {
                context_id: None,
                ..list(AgentId::from_parts(fixture.harness.type_id.into(), 1))
            })
            .await
            .unwrap_err(),
    );

    assert_eq!(failure.code, A2AError::unsupported_operation("").code);
    assert!(fixture.harness.invocations.lock().unwrap().lists.is_empty());
}

pub(super) fn list(context: AgentId) -> ListTasksRequest {
    ListTasksRequest {
        context_id: Some(context.to_string()),
        status: None,
        page_size: None,
        page_token: None,
        history_length: None,
        status_timestamp_after: None,
        include_artifacts: None,
        tenant: None,
    }
}

#[test]
async fn list_tasks_refills_a_page_that_the_filter_shortened_and_counts_only_visible_tasks() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    // Newest status change first: 5, 4, 3, 2, 1.
    for low in 1..=5 {
        fixture.known(invocation(low, State::Running, 100 * low as i64));
    }
    fixture
        .authorizer
        .hidden
        .lock()
        .unwrap()
        .push(task_of(context, 4));

    let first = fixture
        .list(ListTasksRequest {
            page_size: Some(2),
            ..list(context)
        })
        .await
        .unwrap();
    let second = fixture
        .list(ListTasksRequest {
            page_size: Some(2),
            page_token: Some(first.next_page_token.clone()),
            ..list(context)
        })
        .await
        .unwrap();

    let ids = |page: &golem_a2a::a2a::ListTasksResponse| {
        page.tasks
            .iter()
            .map(|task| task.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(&first),
        vec![task_of(context, 5), task_of(context, 3)],
        "the hidden task is left out and the page is refilled, newest first"
    );
    assert!(!first.next_page_token.is_empty());
    assert!(
        fixture
            .harness
            .invocations
            .lock()
            .unwrap()
            .lists
            .iter()
            .any(
                |list| list.cursor.as_ref().map(|cursor| cursor.value.as_str())
                    == Some(first.next_page_token.as_str())
            ),
        "the page token is the executor's cursor, unchanged"
    );
    assert_eq!(ids(&second), vec![task_of(context, 2), task_of(context, 1)]);
    assert_eq!(second.next_page_token, "", "the last page has no token");
    assert_eq!(
        (first.total_size, second.total_size),
        (4, 4),
        "the total counts visible tasks only"
    );
    assert_eq!(
        fixture.harness.invocations.lock().unwrap().gets.len(),
        4,
        "only the listed tasks are read; counting by invocation state reads none"
    );
    let lists = fixture.harness.invocations.lock().unwrap().lists.clone();
    assert!(
        lists
            .iter()
            .all(|list| list.operation.as_deref() == Some(HANDLER)),
        "only the handler's invocations are tasks"
    );
    assert_eq!(
        lists[..2]
            .iter()
            .map(|list| list.page_size)
            .collect::<Vec<_>>(),
        vec![2, 1],
        "a refill asks only for the tasks still missing, so the cursor stays on an entry"
    );
    assert_eq!(
        lists
            .iter()
            .filter(|list| list.cursor.is_none() && list.page_size > 2)
            .map(|list| list.page_size)
            .collect::<Vec<_>>(),
        vec![1000, 1000],
        "each count reads the largest executor pages: {lists:?}"
    );
}

#[test]
async fn a_page_token_that_names_no_executor_cursor_is_invalid_params() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    fixture.known(invocation(1, State::Running, 100));

    let malformed = protocol(
        fixture
            .list(ListTasksRequest {
                page_token: Some("not a token!".into()),
                ..list(context)
            })
            .await
            .unwrap_err(),
    );
    let forged = protocol(
        fixture
            .list(ListTasksRequest {
                page_token: Some("Zm9yZ2Vk".into()),
                ..list(context)
            })
            .await
            .unwrap_err(),
    );

    for failure in [malformed, forged] {
        assert_eq!(
            (failure.code, failure.message.as_str()),
            (A2AError::invalid_params("").code, "invalid pageToken")
        );
    }
}

#[test]
async fn list_tasks_filters_by_task_state_and_status_time() {
    let fixture = fixture(guarded(), false).await;
    let context = fixture.agent(1);
    let ok = SchemaValue::Result(ResultValuePayload::Ok {
        value: Some(Box::new(multimodal(&["fine"]))),
    });
    let rejected = SchemaValue::Result(ResultValuePayload::Err {
        value: Some(Box::new(SchemaValue::Variant(VariantValuePayload {
            case: 1,
            payload: Some(Box::new(multimodal(&["no"]))),
        }))),
    });
    fixture.known(with_result(invocation(1, State::Completed, 10), ok));
    fixture.known(with_result(invocation(2, State::Completed, 20), rejected));
    fixture.known(invocation(3, State::Running, 30));

    let only_rejected = fixture
        .list(ListTasksRequest {
            status: Some(TaskState::Rejected),
            ..list(context)
        })
        .await
        .unwrap();
    let recent = fixture
        .list(ListTasksRequest {
            status_timestamp_after: chrono::DateTime::from_timestamp(25, 0),
            ..list(context)
        })
        .await
        .unwrap();

    assert_eq!(
        only_rejected
            .tasks
            .iter()
            .map(|task| task.id.clone())
            .collect::<Vec<_>>(),
        vec![task_of(context, 2)],
        "a completed invocation is REJECTED only by its declared rejected case"
    );
    assert_eq!(only_rejected.total_size, 1);
    assert_eq!(
        recent
            .tasks
            .iter()
            .map(|task| task.id.clone())
            .collect::<Vec<_>>(),
        vec![task_of(context, 3)]
    );
    assert!(
        only_rejected.tasks[0].artifacts.is_none(),
        "artifacts are listed only on request"
    );
}

#[test]
async fn a_status_time_before_the_epoch_lists_everything_and_a_far_one_keeps_its_time() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    fixture.known(invocation(1, State::Running, 10));
    let far = "3000-01-01T00:00:00.5Z"
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap();

    let mut listed = Vec::new();
    for after in [
        "0001-01-01T00:00:00Z".parse().unwrap(),
        "1969-12-31T23:59:59Z".parse().unwrap(),
        far,
    ] {
        let page = fixture
            .list(ListTasksRequest {
                status_timestamp_after: Some(after),
                ..list(context)
            })
            .await
            .unwrap();
        listed.push(page.tasks.len());
    }

    let since = fixture
        .harness
        .invocations
        .lock()
        .unwrap()
        .lists
        .iter()
        .map(|list| list.since.map(|since| (since.seconds, since.nanos)))
        .collect::<Vec<_>>();
    assert_eq!(listed, vec![1, 1, 0]);
    assert_eq!(
        since.first(),
        Some(&Some((0, 0))),
        "a time before the epoch is the epoch"
    );
    assert!(
        since
            .iter()
            .all(|since| *since == Some((0, 0)) || *since == Some((far.timestamp(), 500_000_000))),
        "both times before the epoch list from the epoch: {since:?}"
    );
    assert_eq!(
        since.last(),
        Some(&Some((far.timestamp(), 500_000_000))),
        "a time past the nanosecond range keeps its seconds and nanoseconds"
    );
}

#[test]
async fn cancel_task_withdraws_a_pending_task_and_requests_a_running_one_once() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    fixture.known(invocation(1, State::Pending, 100));
    fixture.known(invocation(2, State::Running, 200));
    fixture.known(with_result(
        invocation(3, State::Completed, 300),
        multimodal(&["done"]),
    ));

    let pending = fixture.cancel(&task(context, 1)).await.unwrap();
    let running = fixture.cancel(&task(context, 2)).await.unwrap();
    let repeated = fixture.cancel(&task(context, 2)).await.unwrap();
    let terminal = protocol(fixture.cancel(&task(context, 3)).await.unwrap_err());

    assert_eq!(pending.status.state, TaskState::Canceled);
    assert_eq!(
        running.status.state,
        TaskState::Working,
        "a running task stays WORKING until its code returns"
    );
    assert_eq!(repeated.status.state, TaskState::Working);
    assert_eq!(terminal.code, A2AError::task_not_cancelable("").code);
    assert_eq!(
        fixture.harness.invocations.lock().unwrap().cancels,
        vec![
            InvocationId(Uuid::from_u128(1)),
            InvocationId(Uuid::from_u128(2))
        ],
        "a repeated cancel and a cancel of a finished task ask nothing"
    );
}

#[test]
async fn every_operation_decides_first_and_a_denial_reaches_no_worker_effect() {
    let fixture = fixture(updates(), false).await;
    let context = fixture.agent(1);
    fixture.known(invocation(1, State::Running, 100));
    let unknown_context = AgentId::from_parts(fixture.harness.type_id.into(), 9);

    fixture.deny(Denial::Forbidden {
        missing_grant: None,
    });
    let create = fixture
        .send(
            &signed_in(),
            message("m-1", None, vec![Part::text("a")]),
            false,
            None,
        )
        .await
        .unwrap_err();
    let invoke = protocol(
        fixture
            .send(
                &Caller::anonymous(),
                message("m-2", Some(context), vec![Part::text("a")]),
                false,
                None,
            )
            .await
            .unwrap_err(),
    );
    let read = protocol(fixture.get(&task(context, 7), None).await.unwrap_err());
    let cancel = protocol(fixture.cancel(&task(context, 7)).await.unwrap_err());
    let listing = protocol(fixture.list(list(context)).await.unwrap_err());

    assert!(
        matches!(create, A2aFailure::Forbidden),
        "only a type-level create answers 403: {create:?}"
    );
    assert_eq!(
        fixture.decided(),
        vec![
            CatalogOperation::CreateAgent,
            CatalogOperation::InvokeAgent,
            CatalogOperation::ReadTask,
            CatalogOperation::CancelTask,
            CatalogOperation::ListInvocations,
        ]
    );
    let requests = fixture.authorizer.requests.lock().unwrap().clone();
    assert_eq!(
        requests[1].operation.parts()[0].resource,
        Resource::Method(HANDLER.into()),
        "the invoke decision names the handler"
    );
    assert!(fixture.harness.creates.calls.lock().unwrap().is_empty());
    assert!(
        fixture.harness.metadata_reads.lock().unwrap().is_empty(),
        "no agent is read before its decision"
    );
    assert!(fixture.sessions().is_empty());
    assert!(
        fixture
            .harness
            .durable_stream_read_requests
            .lock()
            .unwrap()
            .is_empty()
    );
    {
        let table = fixture.harness.invocations.lock().unwrap();
        assert!(table.gets.is_empty() && table.cancels.is_empty() && table.lists.is_empty());
    }

    *fixture.authorizer.deny.lock().unwrap() = None;
    let real_unknown_context = protocol(
        fixture
            .send(
                &Caller::anonymous(),
                message("m-3", Some(unknown_context), vec![Part::text("a")]),
                false,
                None,
            )
            .await
            .unwrap_err(),
    );
    let real_unknown_task = protocol(fixture.get(&task(context, 7), None).await.unwrap_err());
    assert_eq!(
        (invoke.code, invoke.message.clone()),
        (
            real_unknown_context.code,
            real_unknown_context.message.clone()
        ),
        "a denied context answers as an unknown one"
    );
    assert_eq!(
        (listing.code, listing.message),
        (invoke.code, invoke.message)
    );
    assert_eq!(
        (read.code, read.message.clone()),
        (real_unknown_task.code, real_unknown_task.message.clone()),
        "a denied task answers as a missing one"
    );
    assert_eq!(
        (cancel.code, cancel.message),
        (real_unknown_task.code, real_unknown_task.message)
    );
}

#[test]
async fn the_push_notification_config_methods_are_not_supported() {
    let failure = protocol(A2aOperations::push_notification_config());

    assert_eq!(
        failure.code,
        A2AError::push_notification_not_supported().code
    );
}

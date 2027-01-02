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
use crate::service::worker::test_audit::{TestAuditSink, audit_into};
use golem_common::model::authority::CatalogOperation;
use golem_service_base::model::auth::AuthorizationError;
use golem_service_base::model::auth::audit::AuditOutcome;
use test_r::test;

/// An existing agent of the harness, and a caller whose cards allow reading its oplog
/// from index 5 to 7.
fn oplog_reader(harness: &RestHarness) -> (OwnedAgentId, AuthCtx) {
    harness
        .worker_client
        .set_metadata_component_revision(ComponentRevision::INITIAL);
    let agent_id = harness.keyed_agent_id();
    let auth_ctx = auth_ctx_with_permissions(vec![oplog_target(
        &agent_id,
        OplogResourcePattern::range(Some(5), Some(7)),
    )]);
    (harness.owned(&agent_id), auth_ctx)
}

async fn read_oplog(
    harness: &RestHarness,
    owned: &OwnedAgentId,
    auth_ctx: AuthCtx,
) -> WorkerResult<GetOplogResponse> {
    read_oplog_of_incarnation(harness, owned, auth_ctx, None).await
}

/// Reads the oplog of the incarnation that `expected` names.
async fn read_oplog_of_incarnation(
    harness: &RestHarness,
    owned: &OwnedAgentId,
    auth_ctx: AuthCtx,
    expected: Option<AgentFingerprint>,
) -> WorkerResult<GetOplogResponse> {
    harness
        .worker_service
        .get_oplog(
            owned,
            Some(OplogIndex::from_u64(5)),
            None,
            3,
            expected,
            None,
            ClaimVisibility::Hidden,
            auth_ctx,
            Surface::Rest,
        )
        .await
}

fn read_the_oplog(harness: &RestHarness) -> bool {
    harness
        .worker_client
        .effects
        .lock()
        .unwrap()
        .contains(&"get-oplog")
}

fn is_audit_unavailable(error: &WorkerServiceError) -> bool {
    matches!(
        error,
        WorkerServiceError::AuthError(AuthServiceError::Unauthorized(
            AuthorizationError::AuditUnavailable(_)
        ))
    )
}

#[test]
async fn an_allowed_oplog_read_writes_its_record_with_its_surface() {
    let sink = TestAuditSink::keeping();
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(sink.clone());
    let (owned, auth_ctx) = oplog_reader(&harness);

    read_oplog(&harness, &owned, auth_ctx).await.unwrap();

    let records = sink.records();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].operation,
        CatalogOperation::ReadAgentOplog.name()
    );
    assert_eq!(records[0].surface, "rest");
    assert_eq!(records[0].outcome, AuditOutcome::Allowed);
    assert!(read_the_oplog(&harness));
}

#[test]
async fn an_allowed_agent_log_read_reads_the_output_without_an_audit_record() {
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(TestAuditSink::failing());
    let (owned, _) = oplog_reader(&harness);
    let viewer = auth_ctx_with_permissions(vec![agent_target(
        &owned.agent_id,
        AgentVerb::View,
        AgentResourcePattern::Empty,
    )]);

    harness
        .worker_service
        .get_agent_log(&owned, None, 10, None, viewer, Surface::Rest)
        .await
        .unwrap();

    assert!(
        harness
            .worker_client
            .effects
            .lock()
            .unwrap()
            .contains(&"agent-log")
    );
}

#[test]
async fn a_file_read_and_listing_check_the_escaped_path_and_send_the_raw_path() {
    let sink = TestAuditSink::keeping();
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(sink.clone());
    harness
        .worker_client
        .set_metadata_component_revision(ComponentRevision::INITIAL);
    let agent_id = harness.keyed_agent_id();
    let owned = harness.owned(&agent_id);
    // A backslash separates paths on Windows, where a read refuses a name that holds one.
    let paths = [
        ("/logs/a\\*b.log", "/logs/a*b.log"),
        ("/logs/\\*", "/logs/*"),
        ("/logs/two\\nlines.log", "/logs/two\nlines.log"),
        ("/logs/control\\x7f", "/logs/control\u{7f}"),
    ]
    .into_iter()
    .chain(cfg!(not(windows)).then_some(("/logs/back\\\\slash", "/logs/back\\slash")))
    .collect::<Vec<_>>();
    // Each grant names one escaped path, so a wildcard never covers the read.
    let auth_ctx = auth_ctx_with_permissions(
        paths
            .iter()
            .flat_map(|(escaped, _)| {
                [
                    FilesystemVerb::Stat,
                    FilesystemVerb::List,
                    FilesystemVerb::Read,
                ]
                .map(|verb| filesystem_target(&agent_id, verb, escaped))
            })
            .collect(),
    );

    for &(escaped, _) in &paths {
        let path = CanonicalFilePath::from_abs_str(escaped).unwrap();
        harness
            .worker_service
            .get_file_system_node(
                &owned,
                path.clone(),
                FileReadMode::NewestSnapshot,
                None,
                auth_ctx.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
        let _contents = harness
            .worker_service
            .get_file_contents(
                &owned,
                path,
                FileReadMode::NewestSnapshot,
                None,
                auth_ctx.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
    }

    assert_eq!(
        *harness.worker_client.file_paths.lock().unwrap(),
        paths
            .iter()
            .flat_map(|(_, raw)| [raw.to_string(), raw.to_string()])
            .collect::<Vec<_>>()
    );
    let audited = sink
        .records()
        .iter()
        .flat_map(|record| record.parts.clone())
        .map(|part| match part.resource {
            golem_service_base::model::auth::audit::AuditResource::Path { path } => path,
            resource => panic!("{resource:?}"),
        })
        .collect::<HashSet<_>>();
    assert_eq!(
        audited,
        paths
            .iter()
            .map(|(escaped, _)| escaped.to_string())
            .collect::<HashSet<_>>()
    );
}

#[test]
async fn a_missing_listing_names_the_escaped_path() {
    let harness = RestHarness::new(AgentMode::Durable);
    harness
        .worker_client
        .set_metadata_component_revision(ComponentRevision::INITIAL);
    *harness.worker_client.file_listing_missing.lock().unwrap() = true;
    let agent_id = harness.keyed_agent_id();
    let owned = harness.owned(&agent_id);
    let auth_ctx = auth_ctx_with_permissions(
        [FilesystemVerb::Stat, FilesystemVerb::List]
            .map(|verb| filesystem_target(&agent_id, verb, "/**"))
            .to_vec(),
    );

    let result = harness
        .worker_service
        .get_file_system_node(
            &owned,
            CanonicalFilePath::from_abs_str("/logs/a\\nb").unwrap(),
            FileReadMode::NewestSnapshot,
            None,
            auth_ctx,
            Surface::Rest,
        )
        .await
        .unwrap_err();

    assert!(
        matches!(
            &result,
            WorkerServiceError::FileNotFound(path) if path.as_abs_str() == "/logs/a\\nb"
        ),
        "{result:?}"
    );
    assert_eq!(
        *harness.worker_client.file_paths.lock().unwrap(),
        vec!["/logs/a\nb".to_string()]
    );
}

#[test]
async fn a_file_read_and_listing_of_a_path_that_no_name_escapes_to_are_invalid_targets() {
    let sink = TestAuditSink::keeping();
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(sink.clone());
    harness
        .worker_client
        .set_metadata_component_revision(ComponentRevision::INITIAL);
    let agent_id = harness.keyed_agent_id();
    let owned = harness.owned(&agent_id);
    let auth_ctx = auth_ctx_with_permissions(
        [
            FilesystemVerb::Stat,
            FilesystemVerb::List,
            FilesystemVerb::Read,
        ]
        .map(|verb| filesystem_target(&agent_id, verb, "/**"))
        .to_vec(),
    );
    let invalid = |result: WorkerServiceError| {
        matches!(
            result,
            WorkerServiceError::FileRead(
                golem_common::model::filesystem::FileReadError::InvalidTarget
            )
        )
    };

    // A bare asterisk, an escape that escape_file_path does not give, a name that is not
    // UTF-8, and a raw path that a read refuses: one with a NUL, and on Windows one with a
    // backslash.
    for escaped in [
        "/logs/a*b.log",
        "/logs/*",
        "/logs/\\x41",
        "/logs/bad\\xff.log",
        "/logs/bad\\x00.log",
    ]
    .into_iter()
    .chain(cfg!(windows).then_some("/logs/back\\\\slash"))
    {
        let path = CanonicalFilePath::from_abs_str(escaped).unwrap();
        let listed = harness
            .worker_service
            .get_file_system_node(
                &owned,
                path.clone(),
                FileReadMode::NewestSnapshot,
                None,
                auth_ctx.clone(),
                Surface::Rest,
            )
            .await
            .unwrap_err();
        let read = harness
            .worker_service
            .get_file_contents(
                &owned,
                path,
                FileReadMode::NewestSnapshot,
                None,
                auth_ctx.clone(),
                Surface::Rest,
            )
            .await
            .err()
            .unwrap();
        assert!(invalid(listed), "{escaped}");
        assert!(invalid(read), "{escaped}");
    }
    assert!(harness.worker_client.file_paths.lock().unwrap().is_empty());
    assert!(sink.records().is_empty());
}

#[test]
async fn an_oplog_read_whose_record_cannot_be_written_is_unavailable_and_reads_nothing() {
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(TestAuditSink::failing());
    let (owned, auth_ctx) = oplog_reader(&harness);

    let error = read_oplog(&harness, &owned, auth_ctx).await.unwrap_err();

    assert!(is_audit_unavailable(&error), "{error:?}");
    assert!(!read_the_oplog(&harness));
}

#[test]
async fn a_denied_oplog_read_stays_denied_when_its_record_cannot_be_written() {
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(TestAuditSink::failing());
    let (owned, _) = oplog_reader(&harness);

    let error = read_oplog(&harness, &owned, auth_ctx_with_permissions(Vec::new()))
        .await
        .unwrap_err();

    assert!(
        matches!(error, WorkerServiceError::AgentAccessDenied { .. }),
        "{error:?}"
    );
    assert!(!read_the_oplog(&harness));
}

#[test]
async fn a_simulated_crash_whose_record_cannot_be_written_is_unavailable_and_does_not_crash() {
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(TestAuditSink::failing());
    harness
        .worker_client
        .set_metadata_component_revision(ComponentRevision::INITIAL);
    let agent_id = harness.keyed_agent_id();
    let auth_ctx = auth_ctx_with_permissions(vec![agent_target(
        &agent_id,
        AgentVerb::SimulateCrash,
        AgentResourcePattern::Empty,
    )]);

    let error = harness
        .worker_service
        .simulate_crash(
            &harness.owned(&agent_id),
            None,
            auth_ctx,
            Surface::Rest,
            RequestOrigin::EntryPoint,
        )
        .await
        .unwrap_err();

    assert!(is_audit_unavailable(&error), "{error:?}");
    assert!(
        !harness
            .worker_client
            .effects
            .lock()
            .unwrap()
            .contains(&"simulate-crash")
    );
}

#[test]
async fn a_simulated_crash_writes_one_record_of_its_own_operation() {
    let sink = TestAuditSink::keeping();
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(sink.clone());
    harness
        .worker_client
        .set_metadata_component_revision(ComponentRevision::INITIAL);
    let agent_id = harness.keyed_agent_id();
    let auth_ctx = auth_ctx_with_permissions(vec![agent_target(
        &agent_id,
        AgentVerb::SimulateCrash,
        AgentResourcePattern::Empty,
    )]);

    harness
        .worker_service
        .simulate_crash(
            &harness.owned(&agent_id),
            None,
            auth_ctx,
            Surface::Rest,
            RequestOrigin::EntryPoint,
        )
        .await
        .unwrap();

    let records = sink.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].operation, CatalogOperation::SimulateCrash.name());
    assert_eq!(records[0].parts[0].verb, "simulate-crash");
    assert_eq!(records[0].outcome, AuditOutcome::Allowed);
}

/// May view every host agent.
fn agent_viewer() -> AuthCtx {
    auth_ctx_with_permissions(vec![PermissionTarget::Agent(ClassPermissionTarget {
        owner: AgentOwnerPattern::AnyAgents,
        verb: Some(AgentVerb::View),
        resource: AgentResourcePattern::Any,
    })])
}

fn tool_viewer() -> AuthCtx {
    auth_ctx_with_permissions(vec![PermissionTarget::Tool(ClassPermissionTarget {
        owner: golem_common::model::card::owner::ToolOwnerPattern::AnyTools,
        verb: Some(golem_common::model::card::ToolVerb::View),
        resource: golem_common::model::card::ToolResourcePattern::AnyInvocation,
    })])
}

async fn describe_weather(
    harness: &RestHarness,
    agent_id: Option<AgentId>,
    component_id: Option<ComponentId>,
    auth: AuthCtx,
) -> WorkerResult<NativeToolDefinition> {
    describe_tool(harness, "weather", agent_id, component_id, auth).await
}

async fn describe_tool(
    harness: &RestHarness,
    tool_name: &str,
    agent_id: Option<AgentId>,
    _component_id: Option<ComponentId>,
    auth: AuthCtx,
) -> WorkerResult<NativeToolDefinition> {
    harness
        .worker_service
        .describe_tool_rest(
            harness.environment_id,
            NativeToolDescribeRequest {
                agent_id,
                tool_name: tool_name.into(),
            },
            auth,
            Surface::Rest,
        )
        .await
}

#[test]
async fn a_description_of_a_component_tool_writes_one_record_of_view_tool() {
    let sink = TestAuditSink::keeping();
    let (mut harness, _) = tool_description_harness().await;
    harness.worker_service.audit = audit_into(sink.clone());
    let component_id = Some(harness.component_id);

    describe_weather(&harness, None, component_id, tool_viewer())
        .await
        .unwrap();
    let denied = describe_weather(
        &harness,
        None,
        component_id,
        auth_ctx_with_permissions(Vec::new()),
    )
    .await
    .unwrap_err();

    // The denial keeps today's error.
    assert!(
        matches!(
            denied,
            WorkerServiceError::AuthError(AuthServiceError::Unauthorized(
                AuthorizationError::PermissionNotAllowed(_)
            ))
        ),
        "{denied:?}"
    );
    let records = sink.records();
    assert_eq!(records.len(), 2, "{records:?}");
    for record in &records {
        assert_eq!(record.operation, CatalogOperation::ViewTool.name());
        assert_eq!(record.parts.len(), 1);
        assert_eq!(record.parts[0].target.kind, "tool");
        assert_eq!(record.parts[0].target.id, "weather");
        assert_eq!(record.target_environment_id(), Some(harness.environment_id));
    }
    assert_eq!(records[0].outcome, AuditOutcome::Allowed);
    assert!(records[1].outcome != AuditOutcome::Allowed);
}

#[test]
async fn a_description_of_a_component_tool_whose_record_cannot_be_written_describes_nothing() {
    let (mut harness, components) = tool_description_harness().await;
    harness.worker_service.audit = audit_into(TestAuditSink::failing());

    let error = describe_weather(&harness, None, Some(harness.component_id), tool_viewer())
        .await
        .unwrap_err();

    assert!(is_audit_unavailable(&error), "{error:?}");
    assert!(components.tool_queries.lock().unwrap().is_empty());
}

#[test]
async fn a_description_of_a_hosted_tool_writes_one_record_of_view_hosted_tool() {
    let sink = TestAuditSink::keeping();
    let (mut harness, _) = tool_description_harness().await;
    harness.worker_service.audit = audit_into(sink.clone());
    harness
        .worker_client
        .set_metadata_component_revision(ComponentRevision::INITIAL);
    let agent_id = harness.keyed_agent_id();

    describe_weather(&harness, Some(agent_id), None, agent_viewer())
        .await
        .unwrap();

    let records = sink.records();
    assert_eq!(records.len(), 1, "{records:?}");
    let record = &records[0];
    assert_eq!(record.operation, CatalogOperation::ViewHostedTool.name());
    assert_eq!(record.outcome, AuditOutcome::Allowed);
    let targets = record
        .parts
        .iter()
        .map(|part| (part.target.kind.as_str(), part.target.id.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        targets,
        [
            ("agent", agent_id.as_uuid().to_string()),
            ("tool", "weather".to_string())
        ]
    );
}

#[test]
async fn a_description_of_a_malformed_tool_name_is_refused_before_any_check() {
    let sink = TestAuditSink::keeping();
    let (mut harness, components) = tool_description_harness().await;
    harness.worker_service.audit = audit_into(sink.clone());
    harness
        .worker_client
        .set_metadata_component_revision(ComponentRevision::INITIAL);
    let agent_id = harness.keyed_agent_id();

    for (agent_id, component_id) in [(None, Some(harness.component_id)), (Some(agent_id), None)] {
        for auth in [agent_viewer(), auth_ctx_with_permissions(Vec::new())] {
            let error = describe_tool(&harness, "Not_Kebab", agent_id, component_id, auth)
                .await
                .unwrap_err();
            assert!(
                matches!(error, WorkerServiceError::TypeChecker(_)),
                "{agent_id:?} {component_id:?}: {error:?}"
            );
        }
    }

    let records = sink.records();
    assert!(records.is_empty(), "{records:?}");
    assert!(components.tool_queries.lock().unwrap().is_empty());
}

fn is_type_not_found(error: &WorkerServiceError) -> bool {
    matches!(
        error,
        WorkerServiceError::RegistryServiceError(RegistryServiceError::NotFound(_))
    )
}

#[test]
async fn a_refused_type_lookup_is_not_found_and_writes_one_denial() {
    let sink = TestAuditSink::keeping();
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(sink.clone());

    let error = harness
        .worker_service
        .deployed_agent_type(
            harness.environment_id,
            &harness.agent_type_name,
            &auth_ctx_with_permissions(Vec::new()),
            Surface::Rest,
        )
        .await
        .unwrap_err();

    assert!(is_type_not_found(&error), "{error:?}");
    let records = sink.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].operation, CatalogOperation::ListAgents.name());
    assert_eq!(
        records[0].outcome,
        AuditOutcome::Forbidden {
            missing_grant: None
        }
    );
    assert_eq!(records[0].surface, "rest");
    assert_eq!(
        records[0].target_environment_id(),
        Some(harness.environment_id)
    );
}

#[test]
async fn a_refused_type_lookup_is_not_found_also_when_the_sink_fails() {
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(TestAuditSink::failing());

    let error = harness
        .worker_service
        .deployed_agent_type(
            harness.environment_id,
            &harness.agent_type_name,
            &auth_ctx_with_permissions(Vec::new()),
            Surface::Rest,
        )
        .await
        .unwrap_err();

    assert!(is_type_not_found(&error), "{error:?}");
}

/// May view every environment, so a missing agent reaches its decision.
fn environment_viewer() -> PermissionTarget {
    use golem_common::model::card::owner::EnvironmentOwnerPattern;
    use golem_common::model::card::{EnvironmentResourcePattern, EnvironmentVerb};
    PermissionTarget::Environment(ClassPermissionTarget {
        owner: EnvironmentOwnerPattern::AnyEnvironments,
        verb: Some(EnvironmentVerb::View),
        resource: EnvironmentResourcePattern::Any,
    })
}

#[test]
async fn an_authorized_read_of_a_missing_agent_is_not_found_and_writes_no_record() {
    for sink in [TestAuditSink::keeping(), TestAuditSink::failing()] {
        let mut harness = RestHarness::new(AgentMode::Durable);
        harness.worker_service.audit = audit_into(sink.clone());
        // No metadata: the keyed agent does not exist.
        let agent_id = harness.keyed_agent_id();
        let auth_ctx = auth_ctx_with_permissions(vec![
            environment_viewer(),
            oplog_target(&agent_id, OplogResourcePattern::range(Some(5), Some(7))),
        ]);

        let error = read_oplog(&harness, &harness.owned(&agent_id), auth_ctx)
            .await
            .unwrap_err();

        assert!(
            matches!(error, WorkerServiceError::AgentNotFound(_)),
            "{error:?}"
        );
        assert!(sink.records().is_empty());
    }

    // The agent exists, but the request names another incarnation: not found and no
    // record, as for a missing agent, also when the record could not be written.
    for sink in [TestAuditSink::keeping(), TestAuditSink::failing()] {
        let mut harness = RestHarness::new(AgentMode::Durable);
        harness.worker_service.audit = audit_into(sink.clone());
        let (owned, auth_ctx) = oplog_reader(&harness);

        let error =
            read_oplog_of_incarnation(&harness, &owned, auth_ctx, Some(AgentFingerprint::new()))
                .await
                .unwrap_err();

        assert!(
            matches!(error, WorkerServiceError::AgentNotFound(_)),
            "{error:?}"
        );
        assert!(sink.records().is_empty());
        assert!(!read_the_oplog(&harness));
    }
}

#[test]
async fn an_unauthorized_read_of_another_incarnation_writes_one_denial() {
    let sink = TestAuditSink::keeping();
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(sink.clone());
    let (owned, _) = oplog_reader(&harness);

    let error = read_oplog_of_incarnation(
        &harness,
        &owned,
        auth_ctx_with_permissions(Vec::new()),
        Some(AgentFingerprint::new()),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(error, WorkerServiceError::AgentAccessDenied { .. }),
        "{error:?}"
    );
    let records = sink.records();
    assert_eq!(records.len(), 1);
    assert!(records[0].outcome != AuditOutcome::Allowed);
    assert!(!read_the_oplog(&harness));
}

#[test]
async fn an_unauthorized_read_of_a_missing_agent_writes_one_denial() {
    let sink = TestAuditSink::keeping();
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(sink.clone());
    let agent_id = harness.keyed_agent_id();

    let error = read_oplog(
        &harness,
        &harness.owned(&agent_id),
        auth_ctx_with_permissions(vec![environment_viewer()]),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(error, WorkerServiceError::AgentAccessDenied { .. }),
        "{error:?}"
    );
    let records = sink.records();
    assert_eq!(records.len(), 1);
    assert!(records[0].outcome != AuditOutcome::Allowed);
}

#[test]
async fn a_listing_of_agents_writes_one_record_with_its_surface() {
    let sink = TestAuditSink::keeping();
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(sink.clone());

    harness
        .worker_service
        .find_metadata(
            harness.environment_id,
            &harness.agent_type_name,
            None,
            None,
            ScanCursor::default(),
            10,
            false,
            None,
            scoped_invocation_auth(),
            Surface::Rest,
        )
        .await
        .unwrap();

    let records = sink.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].operation, CatalogOperation::ListAgents.name());
    assert_eq!(records[0].surface, "rest");
    assert_eq!(records[0].outcome, AuditOutcome::Allowed);
}

#[test]
async fn a_listing_whose_record_cannot_be_written_fails_as_audit_unavailable() {
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(TestAuditSink::failing());

    let error = harness
        .worker_service
        .find_metadata(
            harness.environment_id,
            &harness.agent_type_name,
            None,
            None,
            ScanCursor::default(),
            10,
            false,
            None,
            scoped_invocation_auth(),
            Surface::Rest,
        )
        .await
        .unwrap_err();

    assert!(is_audit_unavailable(&error), "{error:?}");
}

#[test]
async fn a_lookup_of_an_agent_type_before_an_invocation_writes_no_listing_record() {
    let sink = TestAuditSink::keeping();
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(sink.clone());

    let _ = harness
        .worker_service
        .deployed_agent_type(
            harness.environment_id,
            &harness.agent_type_name,
            &scoped_invocation_auth(),
            Surface::Rest,
        )
        .await
        .unwrap();

    assert!(sink.records().is_empty());
}

/// The agent that calls the worker service through the executor, as a request names it.
fn calling_agent() -> Caller {
    use golem_common::model::caller::{AgentPrincipal, Principal};
    Caller::entry(Principal::Agent(AgentPrincipal {
        issuer: "golem".to_string(),
        agent_id: Uuid::from_u128(0xa1),
        address: AgentId::from_parts(0, 10),
        fingerprint: AgentFingerprint(Uuid::from_u128(0xf2)),
        agent_type: AgentTypeName("Caller".to_string()),
        environment_id: EnvironmentId(Uuid::from_u128(1)),
    }))
}

#[test]
async fn a_fork_or_an_update_for_a_named_calling_agent_is_recorded_for_that_agent() {
    use golem_service_base::model::auth::audit::AuditPrincipal;

    let caller = calling_agent();
    let agent = AuditPrincipal::from(&caller.immediate);
    for (operation, verb) in [
        (CatalogOperation::ForkAgent, AgentVerb::Fork),
        (
            CatalogOperation::UpdateAgentRevision,
            AgentVerb::UpdateRevision,
        ),
    ] {
        let sink = TestAuditSink::keeping();
        let mut harness = RestHarness::new(AgentMode::Durable);
        harness.worker_service.audit = audit_into(sink.clone());
        harness
            .worker_client
            .set_metadata_component_revision(ComponentRevision::INITIAL);
        let agent_id = harness.keyed_agent_id();
        let owned = harness.owned(&agent_id);
        let auth_ctx = auth_ctx_with_permissions(vec![agent_target(
            &agent_id,
            verb,
            AgentResourcePattern::Empty,
        )]);

        // The record is written when the call is decided, before the executor is asked,
        // so the answer of the executor double does not matter here.
        if operation == CatalogOperation::ForkAgent {
            let _ = harness
                .worker_service
                .fork_worker(
                    &owned,
                    None,
                    OplogIndex::from_u64(1),
                    Some(caller.clone()),
                    None,
                    auth_ctx,
                    Surface::Internal,
                )
                .await;
        } else {
            let _ = harness
                .worker_service
                .update(
                    &owned,
                    AgentUpdateMode::Automatic,
                    ComponentRevision::INITIAL,
                    false,
                    Default::default(),
                    None,
                    Some(caller.clone()),
                    auth_ctx,
                    Surface::Internal,
                )
                .await;
        }

        let records = sink.records();
        let record = records
            .iter()
            .find(|record| record.operation == operation.name())
            .unwrap_or_else(|| panic!("no {operation} record in {records:?}"));
        assert_eq!(record.outcome, AuditOutcome::Allowed, "{operation}");
        assert_eq!(record.surface, "internal", "{operation}");
        assert_eq!(record.caller.original, agent, "{operation}");
        assert_eq!(record.caller.immediate, agent, "{operation}");
        assert_eq!(record.principal, agent, "{operation}");
    }
}

#[test]
async fn an_impersonated_read_is_recorded_for_the_admin_on_the_target_accounts_authority() {
    use golem_common::model::caller::{AccountAuthentication, AccountPrincipal, Principal};
    use golem_common::model::plan::PlanId;
    use golem_service_base::model::auth::audit::AuditPrincipal;

    let sink = TestAuditSink::keeping();
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(sink.clone());
    let (owned, _) = oplog_reader(&harness);
    let admin = AccountId(Uuid::from_u128(0xad));
    let target = AccountId(Uuid::from_u128(0x7a));
    // The admin acts on the target account, whose cards allow the read.
    let auth_ctx = AuthCtx::admin_impersonation(
        admin,
        target,
        AccountEmail::new("target@golem"),
        BTreeSet::new(),
        PlanId(Uuid::from_u128(0x91)),
        EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: vec![GrantSurface {
                positive: vec![oplog_target(
                    &owned.agent_id,
                    OplogResourcePattern::range(Some(5), Some(7)),
                )],
                negative: Vec::new(),
            }],
            upper: Vec::new(),
        },
    );

    read_oplog(&harness, &owned, auth_ctx).await.unwrap();

    let account = |account_id| {
        AuditPrincipal::from(&Principal::Account(AccountPrincipal {
            issuer: harness.worker_service.golem_issuer.to_string(),
            account_id,
            authentication: AccountAuthentication::ApiToken,
        }))
    };
    let records = sink.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].outcome, AuditOutcome::Allowed);
    assert_eq!(records[0].caller.original, account(admin));
    assert_eq!(records[0].caller.immediate, account(admin));
    assert_eq!(records[0].principal, account(target));
}

/// The other registration of the harness's agent type: an older component that
/// implements it, which the caller may not see.
fn older_type_id() -> TypeId {
    TypeId::try_from(43u32).unwrap()
}

/// A harness whose agent type also has `older_type_id`'s registration, and a caller that
/// may see the harness's own component and invoke its keyed agent.
async fn harness_with_a_hidden_older_registration(
    sink: Arc<TestAuditSink>,
) -> (RestHarness, AuthCtx) {
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(sink);
    harness
        .worker_client
        .set_metadata_component_revision(ComponentRevision::INITIAL);
    let current = harness
        .worker_service
        .component_service
        .get_revision(harness.component_id, harness.component_revision)
        .await
        .unwrap();
    let mut older = current.clone();
    older.id = ComponentId(Uuid::from_u128(0x01d));
    older.component_name = ComponentName("older-weather-component".to_string());
    harness.worker_service.component_service = Arc::new(StaticComponentService {
        components: vec![current.clone(), older.clone()],
        tool_state: None,
        tool_queries: Mutex::new(vec![]),
        revision_gate: Mutex::new(None),
    });
    let registered = |component: &Component, type_id| RegisteredAgentType {
        type_id,
        agent_type: current.metadata.agent_types()[0].clone(),
        implemented_by: RegisteredAgentTypeImplementer {
            component_id: component.id,
            component_revision: component.revision,
            component_name: component.component_name.0.clone(),
            account_id: component.account_id,
            account_email: component.account_email.clone(),
        },
    };
    harness.worker_service.agent_types = agent_type_resolver(Arc::new(TestRegistryService {
        removed: false,
        older: vec![registered(&older, older_type_id())],
        provisional_tool_state: None,
        resolved: ResolvedAgentType {
            registered_agent_type: registered(&current, harness.type_id),
            environment_id: harness.environment_id,
            deployment_revision: DeploymentRevision::INITIAL,
            current_deployment_revision: Some(CurrentDeploymentRevision::INITIAL),
        },
    }));
    let auth = auth_ctx_with_permissions(vec![
        super::super::agent_type_check(&current, &harness.agent_type_name),
        agent_target(
            &harness.keyed_agent_id(),
            AgentVerb::Invoke,
            AgentResourcePattern::Any,
        ),
    ]);
    (harness, auth)
}

#[test]
async fn a_listing_of_a_type_with_two_registrations_writes_one_record() {
    let sink = TestAuditSink::keeping();
    let (harness, sees_current) = harness_with_a_hidden_older_registration(sink.clone()).await;
    let older = harness
        .worker_service
        .component_service
        .get_revision(
            ComponentId(Uuid::from_u128(0x01d)),
            harness.component_revision,
        )
        .await
        .unwrap();
    let current = harness
        .worker_service
        .component_service
        .get_revision(harness.component_id, harness.component_revision)
        .await
        .unwrap();
    // One card for each registration, so that the record names the cards that allow it.
    let (card_of_current, card_of_older) = (CardId::new(), CardId::new());
    let with_cards = |cards: Vec<(CardId, PermissionTarget)>| {
        let (source_card_ids, lower) = cards
            .into_iter()
            .map(|(card_id, check)| {
                (
                    card_id,
                    GrantSurface {
                        positive: vec![check],
                        negative: Vec::new(),
                    },
                )
            })
            .unzip();
        AuthCtx::agent_with_effective_surface(
            AccountId::new(),
            AccountEmail::new("caller@golem"),
            EffectiveSurface {
                source_card_ids,
                lower,
                upper: Vec::new(),
            },
        )
    };
    let current_check = super::super::agent_type_check(&current, &harness.agent_type_name);
    let older_check = super::super::agent_type_check(&older, &harness.agent_type_name);
    let sees_older = with_cards(vec![(card_of_older, older_check.clone())]);
    let sees_both = with_cards(vec![
        (card_of_current, current_check),
        (card_of_older, older_check),
    ]);
    let sees_none = auth_ctx_with_permissions(Vec::new());

    for (caller, auth, allowed, grantors) in [
        (
            "a caller that sees the current registration",
            sees_current,
            true,
            vec![],
        ),
        (
            "a caller that sees the older registration",
            sees_older,
            true,
            vec![card_of_older],
        ),
        (
            "a caller that sees both registrations",
            sees_both,
            true,
            vec![card_of_current, card_of_older],
        ),
        (
            "a caller that sees no registration",
            sees_none,
            false,
            vec![],
        ),
    ] {
        let before = sink.records().len();
        let listed = harness
            .worker_service
            .find_metadata(
                harness.environment_id,
                &harness.agent_type_name,
                None,
                None,
                ScanCursor::default(),
                10,
                false,
                None,
                auth,
                Surface::Rest,
            )
            .await;

        assert_eq!(listed.is_ok(), allowed, "{caller}: {listed:?}");
        let records = sink.records().split_off(before);
        assert_eq!(records.len(), 1, "{caller}: {records:?}");
        assert_eq!(records[0].operation, CatalogOperation::ListAgents.name());
        assert_eq!(
            records[0].outcome == AuditOutcome::Allowed,
            allowed,
            "{caller}: {records:?}"
        );
        // The record names every card that allows a registration that the listing
        // scans.
        let named = records[0]
            .grantors
            .iter()
            .map(|grantor| grantor.card_id)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            named,
            grantors.into_iter().collect::<BTreeSet<_>>(),
            "{caller}"
        );
    }
}

#[test]
async fn an_invoke_by_agent_id_writes_no_denial_for_another_registration_of_its_type() {
    let sink = TestAuditSink::keeping();
    let (harness, auth) = harness_with_a_hidden_older_registration(sink.clone()).await;
    let mut request = harness.invoke_request();
    request.agent_id = Some(harness.keyed_agent_id());
    request.parameters = None;

    harness.invoke_rest(request, None, auth).await.unwrap();

    let records = sink.records();
    assert!(
        records
            .iter()
            .all(|record| record.operation != CatalogOperation::ListAgents.name()),
        "{records:?}"
    );
}

#[test]
async fn an_invoke_by_agent_id_of_a_hidden_registration_is_not_found_and_writes_one_denial() {
    let sink = TestAuditSink::keeping();
    let (harness, auth) = harness_with_a_hidden_older_registration(sink.clone()).await;
    // An agent of the older registration's type, which the caller may not see.
    let agent_id = AgentId::keyed(
        harness.environment_id,
        older_type_id(),
        &harness.agent_key(),
    );
    let mut request = harness.invoke_request();
    request.agent_id = Some(agent_id);
    request.parameters = None;

    let error = harness.invoke_rest(request, None, auth).await.unwrap_err();

    assert!(
        matches!(error, WorkerServiceError::AgentNotFound(id) if id == agent_id),
        "{error:?}"
    );
    let records = sink.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].operation, CatalogOperation::ListAgents.name());
    assert_ne!(records[0].outcome, AuditOutcome::Allowed);
}

/// The code and text of the REST answer of `error` when it is not found, else `None`.
fn not_found_answer(error: WorkerServiceError) -> Option<(String, String)> {
    match crate::api::common::ApiEndpointError::from(error) {
        crate::api::common::ApiEndpointError::NotFound(body) => Some((body.0.code, body.0.error)),
        _ => None,
    }
}

/// Bob may act on every agent and tool and view every environment, but he did not start
/// Alice's standalone invocation: his get and cancel answer as for an unknown invocation, and
/// each writes one denial on the invocation that the tool owns. Alice's own get and cancel are
/// allowed and write no record. No card lets Alice read the request entry of her invocation, so
/// her get with shown claims answers as for an unknown invocation and writes one denial.
#[test]
async fn a_standalone_tool_read_records_only_its_denial() {
    use golem_service_base::model::auth::audit::AuditPrincipal;

    let sink = TestAuditSink::keeping();
    let mut harness = RestHarness::new(AgentMode::Durable);
    let (alice, _, id) = standalone_invocation_of_alice(&harness).await;
    harness.worker_service.audit = audit_into(sink.clone());
    let bob = scoped_invocation_auth();
    let environment_id = harness.environment_id;
    let unknown = not_found_answer(WorkerServiceError::InvocationNotFound(id.to_string()));
    assert!(unknown.is_some());
    let get = |auth: AuthCtx, claims: ClaimVisibility| {
        harness
            .worker_service
            .get_invocation(environment_id, &id, claims, auth, Surface::Rest)
    };

    let read = get(bob.clone(), ClaimVisibility::Hidden).await.unwrap_err();
    assert_eq!(not_found_answer(read), unknown, "bob, get");
    let cancel = harness
        .worker_service
        .cancel_invocation_by_id(environment_id, &id, bob.clone(), Surface::Rest)
        .await
        .unwrap_err();
    assert_eq!(not_found_answer(cancel), unknown, "bob, cancel");
    get(alice.clone(), ClaimVisibility::Hidden).await.unwrap();
    harness
        .worker_service
        .cancel_invocation_by_id(environment_id, &id, alice.clone(), Surface::Rest)
        .await
        .unwrap();
    let alice_caller = harness.worker_service.rest_caller(&alice);
    *harness.worker_client.invocation_caller.lock().unwrap() = Some(alice_caller.clone());
    let claims = get(alice.clone(), ClaimVisibility::Shown)
        .await
        .unwrap_err();
    assert_eq!(not_found_answer(claims), unknown, "alice, get with claims");

    let records = sink.records();
    assert_eq!(
        records
            .iter()
            .map(|record| record.operation.as_str())
            .collect::<Vec<_>>(),
        [
            CatalogOperation::ReadInvocation.name(),
            CatalogOperation::CancelInvocation.name(),
            CatalogOperation::ReadToolInvocationOplog.name()
        ],
        "{records:?}"
    );
    let bob_principal = AuditPrincipal::from(&harness.worker_service.rest_caller(&bob).original);
    let alice_principal = AuditPrincipal::from(&alice_caller.original);
    for (record, caller) in records
        .iter()
        .zip([&bob_principal, &bob_principal, &alice_principal])
    {
        assert_ne!(record.outcome, AuditOutcome::Allowed);
        assert_eq!(&record.caller.original, caller);
        assert_eq!(record.parts.len(), 1);
        let target = &record.parts[0].target;
        assert_eq!(
            (target.kind.as_str(), target.id.clone()),
            ("invocation", id.id().to_string())
        );
        let owner = target.owner.as_deref().unwrap();
        assert_eq!(
            (owner.kind.as_str(), owner.id.as_str()),
            ("tool", "weather")
        );
        assert_eq!(record.target_environment_id(), Some(environment_id));
    }

    // A denial whose record is lost still answers as an unknown invocation, and an allowed
    // read needs no record.
    harness.worker_service.audit = audit_into(TestAuditSink::failing());
    let get = |auth: AuthCtx| {
        harness.worker_service.get_invocation(
            environment_id,
            &id,
            ClaimVisibility::Hidden,
            auth,
            Surface::Rest,
        )
    };
    let read = get(bob).await.unwrap_err();
    assert_eq!(not_found_answer(read), unknown, "bob, get, failing sink");
    get(alice).await.unwrap();
}

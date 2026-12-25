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

use super::builtin_tools_and_generated_clients::NativePrimaryDisposalGate;
use super::standalone_fixture::BaselineOwnerComponentService;
use super::support::{ENTITY_INVOKE_FN, ToolCallerFixture, native_streaming_definition};
use super::*;
use golem_api_grpc::proto::golem::registry::v1::{
    CursorExpiredEvent, RegistryInvalidationEvent as ProtoRegistryInvalidationEvent,
    registry_invalidation_event,
};
use golem_common::model::card::{StoredCard, parse_polymorphic_permission};
use golem_common::model::component::AgentTypeInitialPermissions;
use golem_common::model::durable_stream::StreamConsumerObservation;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::OplogPayload;
use golem_common::model::oplog::payload::types::SerializableHttpMethod;
use golem_common::model::oplog::{
    AgentError, DurableStreamEventSummary, DurableStreamOutcome, HostRequestP3HttpClientSend,
    OplogErrorKind,
};
use golem_common::model::type_id::TypeId;
use golem_common::model::{NamedRetryPolicy, Predicate, PredicateValue, RetryPolicy};
use golem_common::schema::IntoSchema;
use golem_test_framework::dsl::invocation_session::resume_attach;
use golem_test_framework::local_http::{LocalHttpServer, RawHttpServer, read_request_headers};
use golem_test_framework::oplog::{Count, OplogRules, OplogView};
use golem_worker_executor::services::card::CardRevokeResult;
use golem_worker_executor::services::oplog::OplogReadError;
use golem_worker_executor::services::resource_limits::{AtomicResourceEntry, ResourceLimits};
use golem_worker_executor_test_utils::EmulatedRegistryService;
use golem_worker_executor_test_utils::SharedResourceLimits;
use golem_worker_executor_test_utils::StoredOplogView;
use golem_worker_executor_test_utils::Teardown;
use golem_worker_executor_test_utils::assert_worker_error;
use golem_worker_executor_test_utils::scheduler_storage_decorator::SchedulerStorageDecorator;
use serde_json::{Value, json};
use test_r::{test, timeout};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const REFUSED_INPUT: &str = "missing oplog entries in range [901079..=901080]";
const REFUSED_STATUS: &str = "missing oplog entries in range [901077..=901078]";
const IMPORT_PARENT_LIFETIME_SECS: i64 = 40;

#[derive(IntoSchema)]
struct ScratchInput {
    value: String,
}

#[derive(IntoSchema)]
struct HeadInput {
    uri: String,
}

#[derive(IntoSchema)]
struct ExchangeInput {
    uri: String,
    body: String,
}

#[derive(IntoSchema)]
struct EmptyInput {}

struct NativeReplayEvidence {
    call: StandaloneToolCall,
    result: InvocationSessionResult,
    completed: InvocationSummary,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImportedAuthority {
    Intrinsic,
    IntrinsicWithRegistryCard,
    Issued,
    UnrelatedDestination,
    RevokeParent,
    ExpireParent,
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_imported_mcp_live_wallet_keeps_intrinsic_and_rechecks_registry_cards(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    standalone_imported_mcp_reconstruction(
        last_unique_id,
        deps,
        provider,
        caller,
        false,
        ImportedAuthority::IntrinsicWithRegistryCard,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_imported_mcp_issued_card_replays_offline_with_its_identity_and_parents(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    standalone_imported_mcp_reconstruction(
        last_unique_id,
        deps,
        provider,
        caller,
        false,
        ImportedAuthority::Issued,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_imported_mcp_issued_card_denies_an_unrelated_destination(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    standalone_imported_mcp_reconstruction(
        last_unique_id,
        deps,
        provider,
        caller,
        false,
        ImportedAuthority::UnrelatedDestination,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_imported_mcp_parent_revocation_denies_the_active_retry_and_a_fresh_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    standalone_imported_mcp_reconstruction(
        last_unique_id,
        deps,
        provider,
        caller,
        true,
        ImportedAuthority::RevokeParent,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_imported_mcp_parent_expiry_denies_the_active_retry_and_a_fresh_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    standalone_imported_mcp_reconstruction(
        last_unique_id,
        deps,
        provider,
        caller,
        true,
        ImportedAuthority::ExpireParent,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_imported_mcp_replays_committed_result_without_discovery_or_primary_load(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    standalone_imported_mcp_reconstruction(
        last_unique_id,
        deps,
        provider,
        caller,
        false,
        ImportedAuthority::Intrinsic,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_imported_mcp_repairs_an_ambiguous_call_with_the_same_durable_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    standalone_imported_mcp_reconstruction(
        last_unique_id,
        deps,
        provider,
        caller,
        true,
        ImportedAuthority::Intrinsic,
    )
    .await
}

async fn standalone_imported_mcp_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    incomplete_call: bool,
    authority: ImportedAuthority,
) -> anyhow::Result<()> {
    let requests = Arc::new(std::sync::Mutex::new(Vec::<(Value, String)>::new()));
    let effects = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
    let first_effect = Arc::new(tokio::sync::Notify::new());
    let release_first = Arc::new(tokio::sync::Notify::new());
    let handler = post({
        let requests = requests.clone();
        let effects = effects.clone();
        let first_effect = first_effect.clone();
        let release_first = release_first.clone();
        move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
            let requests = requests.clone();
            let effects = effects.clone();
            let first_effect = first_effect.clone();
            let release_first = release_first.clone();
            async move {
                assert_eq!(body["method"], "tools/call");
                assert_eq!(body["params"]["name"], "upstream-probe");
                assert_eq!(
                    body["params"]["arguments"],
                    json!({"value": "standalone-17"})
                );
                let key = headers["idempotency-key"].to_str().unwrap().to_string();
                assert!(!key.is_empty());
                effects.lock().unwrap().insert(key.clone());
                let first = {
                    let mut requests = requests.lock().unwrap();
                    requests.push((body.clone(), key));
                    requests.len() == 1
                };
                if first && incomplete_call {
                    first_effect.notify_one();
                    release_first.notified().await;
                }
                if matches!(
                    authority,
                    ImportedAuthority::RevokeParent | ImportedAuthority::ExpireParent
                ) {
                    return (http::StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({})));
                }
                (
                    http::StatusCode::OK,
                    axum::Json(json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": {
                            "content": [],
                            "structuredContent": {"evidence": "leaf(standalone-17)"}
                        }
                    })),
                )
            }
        }
    });
    let server = LocalHttpServer::serve(Router::new().route("/mcp", handler)).await?;
    let StandaloneSetup {
        mut fixture,
        executor,
    } = StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let registry = EmulatedRegistryService::start().await?;
    drop(executor);
    fixture.overrides = if authority == ImportedAuthority::IntrinsicWithRegistryCard {
        fixture.overrides.with_registry_invalidations(&registry)
    } else {
        fixture.overrides.with_registry(&registry)
    };
    let executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    // A second listening destination makes an accidental intrinsic grant observable as I/O.
    let unrelated_effects = Arc::new(AtomicUsize::new(0));
    let unrelated = LocalHttpServer::serve(Router::new().route(
        "/mcp",
        post({
            let effects = unrelated_effects.clone();
            move || {
                effects.fetch_add(1, Ordering::SeqCst);
                async { http::StatusCode::INTERNAL_SERVER_ERROR }
            }
        }),
    ))
    .await?;
    let permissions = AgentTypeInitialPermissions::from_patterns(
        vec![
            parse_polymorphic_permission(&format!(
                "network() @ * : connect : 127.0.0.1:{}",
                server.port()
            ))
            .map_err(anyhow::Error::msg)?,
        ],
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    let mut parent = permissions.to_polymorphic_card();
    parent.system_card = false;
    if authority == ImportedAuthority::ExpireParent {
        let now = jiff::Timestamp::from_second(jiff::Timestamp::now().as_second())?;
        parent.expires_at =
            Some(now + jiff::SignedDuration::from_secs(IMPORT_PARENT_LIFETIME_SECS));
    }
    let mut issued = permissions.to_polymorphic_card();
    issued.system_card = false;
    issued.parent_ids = vec![parent.card_id];
    issued.expires_at = parent.expires_at;
    let explicit = matches!(
        authority,
        ImportedAuthority::Issued
            | ImportedAuthority::UnrelatedDestination
            | ImportedAuthority::RevokeParent
            | ImportedAuthority::ExpireParent
    );
    if explicit || authority == ImportedAuthority::IntrinsicWithRegistryCard {
        registry.add_card(StoredCard::Polymorphic(parent.clone()));
        registry.add_card(StoredCard::Polymorphic(issued.clone()));
    }
    if matches!(
        authority,
        ImportedAuthority::RevokeParent | ImportedAuthority::ExpireParent
    ) {
        fixture
            .environment
            .set_retry_policies(vec![NamedRetryPolicy {
                name: "mcp-transient".into(),
                priority: 100,
                predicate: Predicate::PropEq {
                    property: "error-type".into(),
                    value: PredicateValue::Text("transient".into()),
                },
                policy: RetryPolicy::CountBox {
                    max_retries: 1,
                    inner: Box::new(RetryPolicy::Immediate),
                },
            }]);
    }
    let tool = ToolName::try_from("remote-probe").unwrap();
    let type_id = TypeId::try_from(17_u32).unwrap();
    let mut deployment = fixture.tools.deployment.clone();
    deployment.deployment_revision = 2_u64.try_into().unwrap();
    deployment.registered_tools.clear();
    deployment.tool_bindings.clear();
    deployment.tool_declaration_middleware_chains.clear();
    deployment.mcp_imports = vec![McpImport {
        url: if authority == ImportedAuthority::UnrelatedDestination {
            unrelated.url("/mcp")
        } else {
            server.url("/mcp")
        },
        auth: None,
        security_scheme: None,
        prefix: None,
        include: None,
        exclude: None,
        version: None,
        initial_card: explicit.then_some(permissions),
        issued_initial_card: explicit.then_some(issued.clone()),
    }];
    let source = McpImportSource {
        environment_id: fixture.context.default_environment_id,
        deployment_revision: deployment.deployment_revision,
        import_index: 0,
        upstream_tool_name: String::new(),
    };
    let projected = ProjectedTool::new(
        &json!({
            "name": "upstream-probe",
            "inputSchema": {
                "type": "object",
                "properties": {"value": {"type": "string"}},
                "required": ["value"],
                "additionalProperties": false
            },
            "outputSchema": {
                "type": "object",
                "properties": {"evidence": {"type": "string"}},
                "required": ["evidence"],
                "additionalProperties": false
            }
        }),
        tool.as_str(),
        Limits::default(),
    )
    .map_err(anyhow::Error::msg)?;
    fixture.environment.set_mcp_observation(
        source.clone(),
        Ok(McpImportObservation {
            source: source.clone(),
            protocol_version: golem_mcp_import::transport::PROTOCOL_VERSION.to_string(),
            tools: vec![projected],
            diagnostics: Vec::new(),
        }),
    );
    let mut credential_source = source;
    credential_source.upstream_tool_name = "upstream-probe".into();
    fixture.environment.set_mcp_credential(
        credential_source.clone(),
        golem_service_base::clients::registry::McpRuntimeCredential {
            credential: None,
            oauth_grant_generation: None,
        },
    );
    fixture
        .environment
        .set_tool_type_id(fixture.context.default_environment_id, tool, type_id);
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        Some(deployment),
    );
    let mut call = executor
        .standalone_tool(
            &fixture.tools.component,
            type_id,
            "remote-probe",
            "",
            &IdempotencyKey::fresh(),
            ToolValueInput {
                value: "standalone-17".into(),
            }
            .into_typed_schema_value()?,
        )
        .await?;
    call.request
        .external_tool
        .as_mut()
        .unwrap()
        .command_path
        .clear();
    let mut success = (!incomplete_call
        && !matches!(
            authority,
            ImportedAuthority::UnrelatedDestination | ImportedAuthority::IntrinsicWithRegistryCard
        ))
    .then(|| executor.gate_next_agent_invocation_success(&call.owned.agent_id));
    let session = call.attach(&executor).await?;
    if authority == ImportedAuthority::UnrelatedDestination {
        assert_imported_mcp_denied(session.result().await?)?;
        let pin = standalone_middleware::accepted_activation(&executor, &call.owned).await?;
        assert_eq!(pin.mcp_import.unwrap().issued_initial_card, Some(issued));
        assert_eq!(requests.lock().unwrap().len(), 0);
        assert_eq!(effects.lock().unwrap().len(), 0);
        assert_eq!(unrelated_effects.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.owner_loads(), 0);
        let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
        assert_eq!(history.starts_of("golem::tool::mcp::call").len(), 1);
        OplogShape::of(&history).assert_settled();
        return Ok(());
    }
    let mut session = Some(session);
    let completed_result = if authority == ImportedAuthority::IntrinsicWithRegistryCard {
        Some(session.take().unwrap().result().await?)
    } else {
        None
    };
    if let Some(success) = success.as_mut() {
        within(
            SETTLE_TIMEOUT,
            "the imported result to reach the commit gate",
            success.entered(),
        )
        .await?;
    } else if completed_result.is_none() {
        within(
            SETTLE_TIMEOUT,
            "the upstream MCP effect to commit",
            first_effect.notified(),
        )
        .await?;
    }
    let stored = executor.stored_oplog(&call.owned.agent_id).await;
    let OplogEntry::Create { parameters, .. } = &stored[0] else {
        anyhow::bail!("missing canonical Create");
    };
    assert_eq!(parameters.owner_kind, OwnerKind::StandaloneTool);
    let standalone = parameters.standalone_tool.as_ref().unwrap();
    assert!(standalone.command_path.is_empty());
    assert_eq!(standalone.invocation_id, call.invocation_id);
    assert!(matches!(
        standalone.activation.registered_tool.source,
        ToolSource::Host { .. }
    ));
    let import = standalone.activation.mcp_import.as_ref().unwrap();
    assert_eq!(import.source, credential_source);
    assert!(!import.projected_tool.is_empty());
    assert_eq!(
        import.issued_initial_card,
        explicit.then_some(issued.clone())
    );
    if authority == ImportedAuthority::ExpireParent {
        let pinned = import.issued_initial_card.as_ref().unwrap();
        assert_eq!(pinned.parent_ids, vec![parent.card_id]);
        assert_eq!(pinned.expires_at, parent.expires_at);
        assert!(
            pinned
                .expires_at
                .is_some_and(|expiry| expiry > jiff::Timestamp::now())
        );
    }
    assert_eq!(
        executor.tracked_card_ids().await.contains(&issued.card_id),
        explicit
    );
    let pin = standalone_middleware::accepted_activation(&executor, &call.owned).await?;
    assert_eq!(pin, standalone.activation);
    let oplog = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    let starts = oplog.starts_of("golem::tool::mcp::call");
    let start = starts.first().expect("the MCP call must be durable");
    assert_eq!(
        !oplog.call(start.oplog_index).ends.is_empty(),
        !incomplete_call,
        "the peer effect precedes the MCP End only in the ambiguous window"
    );
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_))),
        usize::from(completed_result.is_some())
    );
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(fixture.owner_loads(), 0);
    // Admission and the executor's Create each resolve the observation once.
    assert_eq!(fixture.environment.mcp_observation_requests().len(), 2);
    assert_eq!(fixture.environment.mcp_credential_requests().len(), 1);

    if authority == ImportedAuthority::IntrinsicWithRegistryCard {
        let active = executor
            .active_agent(&call.owned)
            .await
            .ok_or_else(|| anyhow::anyhow!("the preterminal standalone owner is not active"))?;
        let intrinsic = within(
            SETTLE_TIMEOUT,
            "the intrinsic standalone wallet read",
            active.primary().get_wallet_cards(),
        )
        .await??;
        assert_eq!(intrinsic.len(), 1);
        executor
            .queue_card_install(
                &call.owned.agent_id,
                StoredCard::Polymorphic(issued.clone()),
            )
            .await?;
        let mixed = within(
            SETTLE_TIMEOUT,
            "the mixed standalone wallet read",
            active.primary().get_wallet_cards(),
        )
        .await??;
        assert_eq!(mixed.len(), 2);
        assert!(intrinsic.iter().all(|card| mixed.contains(card)));
        assert!(mixed.iter().any(|card| card.card_id() == issued.card_id));

        // Revoke through an independent client so the owner's live cache stays populated.
        // Only the production cursor-expiry handler flushes that cache and queues revocations.
        let revoker = TestExecutorOverrides::default().with_registry(&registry);
        let revoker = revoker.create_card_service.as_ref().unwrap()();
        assert!(matches!(
            revoker.revoke_card(issued.card_id).await?,
            CardRevokeResult::Revoked(_)
        ));
        assert!(registry.is_revoked(issued.card_id));
        let cached = within(
            SETTLE_TIMEOUT,
            "the cached mixed standalone wallet read",
            active.primary().get_wallet_cards(),
        )
        .await??;
        assert_eq!(cached, mixed);
        within(
            SETTLE_TIMEOUT,
            "the real registry invalidation subscription",
            async {
                while registry.invalidation_subscriber_count() == 0 {
                    tokio::task::yield_now().await;
                }
            },
        )
        .await?;
        let checks_before_expiry = registry.check_requests().len();
        registry.emit_invalidation(ProtoRegistryInvalidationEvent {
            event_id: 1,
            payload: Some(registry_invalidation_event::Payload::CursorExpired(
                CursorExpiredEvent {},
            )),
        })?;
        let refreshed = within(SETTLE_TIMEOUT, "cursor-expiry authority recovery", async {
            loop {
                let wallet = active.primary().get_wallet_cards().await?;
                if wallet == intrinsic
                    && !executor.tracked_card_ids().await.contains(&issued.card_id)
                {
                    break Ok::<_, anyhow::Error>(wallet);
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;
        assert_eq!(refreshed, intrinsic);
        assert!(
            !refreshed
                .iter()
                .any(|card| card.card_id() == issued.card_id)
        );
        let checks = registry.check_requests();
        assert!(
            checks[checks_before_expiry..]
                .iter()
                .any(|ids| ids.contains(&issued.card_id))
        );
        assert!(
            checks
                .iter()
                .flatten()
                .all(|id| *id != intrinsic[0].card_id())
        );
        let history = executor.stored_oplog(&call.owned.agent_id).await;
        assert!(history.iter().any(|entry| matches!(entry,
            OplogEntry::CardRevokedCascade { revoked_card_ids, .. }
                if revoked_card_ids.contains(&issued.card_id))));
    }

    if matches!(
        authority,
        ImportedAuthority::RevokeParent | ImportedAuthority::ExpireParent
    ) {
        if authority == ImportedAuthority::RevokeParent {
            // Deliver the registry's cascade through the existing worker ingress.
            let cards = fixture.overrides.create_card_service.as_ref().unwrap()();
            let CardRevokeResult::Revoked(revoked) = cards.revoke_card(parent.card_id).await?
            else {
                anyhow::bail!("the registered parent must be revocable");
            };
            assert!(revoked.contains(&issued.card_id));
            assert!(registry.is_revoked(issued.card_id));
            for card_id in revoked {
                executor
                    .queue_card_revocation(&call.owned.agent_id, card_id)
                    .await?;
            }
        } else {
            let expiry = parent.expires_at.unwrap();
            while jiff::Timestamp::now() < expiry {
                tokio::time::sleep(
                    (expiry - jiff::Timestamp::now())
                        .try_into()
                        .unwrap_or_default(),
                )
                .await;
            }
            assert!(!registry.is_revoked(parent.card_id));
            assert!(!registry.is_revoked(issued.card_id));
        }
        release_first.notify_one();
        let result = session.take().unwrap().result().await?;
        assert_imported_mcp_denied(result.clone())?;
        assert_eq!(
            requests.lock().unwrap().len(),
            1,
            "the active retry must lose network authority before dispatch"
        );
        assert_eq!(fixture.environment.mcp_credential_requests().len(), 2);
        assert_eq!(effects.lock().unwrap().len(), 1);
        let history = executor.stored_oplog(&call.owned.agent_id).await;
        if authority == ImportedAuthority::RevokeParent {
            assert!(history.iter().any(|entry| matches!(entry,
                OplogEntry::CardRevokedCascade { revoked_card_ids, .. }
                    if revoked_card_ids.contains(&issued.card_id))));
        } else {
            assert!(history.iter().any(|entry| matches!(entry,
                OplogEntry::CardExpired { card_id, .. } if *card_id == issued.card_id)));
            assert!(
                !history
                    .iter()
                    .any(|entry| matches!(entry, OplogEntry::CardRevokedCascade { .. }))
            );
        }
        assert!(!executor.tracked_card_ids().await.contains(&issued.card_id));

        // Keep the deployment's issued card unchanged. A new owner must not turn the retained
        // projection into an intrinsic card, even with a fresh card-service cache.
        let executor = executor.restart(Teardown::Drop).await?;
        let mut fresh = executor
            .standalone_tool(
                &fixture.tools.component,
                type_id,
                "remote-probe",
                "",
                &IdempotencyKey::fresh(),
                ToolValueInput {
                    value: "standalone-17".into(),
                }
                .into_typed_schema_value()?,
            )
            .await?;
        fresh
            .request
            .external_tool
            .as_mut()
            .unwrap()
            .command_path
            .clear();
        let fresh_result = fresh.result(&executor).await?;
        assert_imported_mcp_denied(fresh_result.clone())?;
        assert_ne!(fresh.owned, call.owned);
        let pin = standalone_middleware::accepted_activation(&executor, &fresh.owned).await?;
        assert_eq!(pin.mcp_import.unwrap().issued_initial_card, Some(issued));
        let history = executor
            .get_oplog(&fresh.owned, OplogIndex::INITIAL)
            .await?;
        OplogShape::of(&history).assert_settled();
        assert_eq!(requests.lock().unwrap().len(), 1);
        assert_eq!(effects.lock().unwrap().len(), 1);
        drop(server);
        fixture.environment.clear_mcp_credentials();
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(call.result(&executor).await?, result);
        assert_eq!(fresh.result(&executor).await?, fresh_result);
        assert_eq!(requests.lock().unwrap().len(), 1);
        assert_eq!(fixture.owner_loads(), 0);
        let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
        assert_eq!(history.starts_of("golem::tool::mcp::call").len(), 1);
        OplogShape::of(&history).assert_settled();
        return Ok(());
    }

    let mut server = Some(server);
    fixture.environment.clear_mcp_observations();
    if !incomplete_call {
        fixture.environment.clear_mcp_credentials();
        drop(server.take());
    }
    if authority == ImportedAuthority::Issued {
        let cards = fixture.overrides.create_card_service.as_ref().unwrap()();
        assert!(matches!(
            cards.revoke_card(parent.card_id).await?,
            CardRevokeResult::Revoked(_)
        ));
        assert!(registry.is_revoked(issued.card_id));
    }
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        None,
    );
    let result = if let Some(result) = completed_result {
        result
    } else {
        let stopped = executor
            .signal_simulated_crash(&call.owned.agent_id)
            .await?;
        if let Some(success) = success.as_mut() {
            success.abort_as_restart();
        }
        stopped.await?;
        release_first.notify_one();
        session.take().unwrap().result().await?
    };
    let Some(invocation_session_result::Result::ToolResult(value)) = result.result.clone() else {
        anyhow::bail!("expected a tool result: {result:?}");
    };
    let value: PublicExternalToolResult = value.try_into().map_err(anyhow::Error::msg)?;
    let PublicExternalToolResult::Success(value) = value else {
        anyhow::bail!("imported MCP tool failed: {value:?}");
    };
    assert_eq!(
        value.result.unwrap().value(),
        &SchemaValue::Record {
            fields: vec![
                SchemaValue::Record {
                    fields: vec![SchemaValue::String("leaf(standalone-17)".into())],
                },
                SchemaValue::Variant(VariantValuePayload {
                    case: 0,
                    payload: None,
                }),
            ],
        }
    );
    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(call.result(&executor).await?, result);
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), if incomplete_call { 2 } else { 1 });
        assert!(requests.iter().all(|(_, key)| key == &requests[0].1));
    }
    assert_eq!(effects.lock().unwrap().len(), 1);
    assert_eq!(fixture.owner_loads(), 0);
    assert_eq!(fixture.environment.mcp_observation_requests().len(), 2);
    assert_eq!(
        fixture.environment.mcp_credential_requests().len(),
        if incomplete_call { 2 } else { 1 }
    );
    let entries = executor.stored_oplog(&call.owned.agent_id).await;
    assert_eq!(entries.invocation_counts().pending, 1);
    assert_eq!(entries.invocation_counts().started, 1);
    let oplog = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_))),
        1
    );
    assert!(oplog.snapshot_indexes().is_empty());
    assert_eq!(unrelated_effects.load(Ordering::SeqCst), 0);
    OplogShape::of(&oplog).assert_settled();
    Ok(())
}

fn assert_imported_mcp_denied(result: InvocationSessionResult) -> anyhow::Result<()> {
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("missing imported MCP denial");
    };
    let result = PublicExternalToolResult::try_from(result).map_err(anyhow::Error::msg)?;
    assert!(
        matches!(
            result,
            PublicExternalToolResult::Failure(SerializableToolRpcError::Denied(_))
        ),
        "expected a typed network denial: {result:?}"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_native_stdin_infrastructure_failure_survives_late_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment = Arc::new(TestEnvironmentStateService::for_context(&context));
    let loads = Arc::new(AtomicUsize::new(0));
    let observed = loads.clone();
    let mut streaming = native_streaming_tool_metadata();
    streaming.commands.nodes[0].name = "native-streaming".into();
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment.clone()),
        native_tool_metadata: Some(streaming.clone()),
        configure: Some(Arc::new(|config| {
            config.oplog.max_operations_before_commit = u64::MAX;
            config.oplog.max_payload_size = 1024 * 1024;
            config.retry.max_attempts = 1;
        })),
        wrap_component_service: Some(Arc::new(move |inner| {
            Arc::new(BaselineOwnerComponentService {
                inner,
                owner_loads: observed.clone(),
                http_port: 0,
                extra_env: Default::default(),
                plugins: Default::default(),
            })
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let tools = BaselineToolDeployment::store(&executor, deps, &context, provider, caller).await?;
    let mut deployment = native_deployment_state(
        context.account_id,
        "ToolStreamingCaller",
        streaming,
        native_test_tool_metadata(),
    );
    standalone_fixture::configure_standalone_declarations(&mut deployment);
    let type_id =
        deployment.registered_tools[&ToolName::try_from("native-streaming").unwrap()].type_id;
    environment.set_tool_deployment(
        context.default_environment_id,
        tools.component.id,
        tools.component.revision,
        Some(deployment),
    );
    let mut call = executor
        .standalone_tool(
            &tools.component,
            type_id,
            "native-streaming",
            "run",
            &IdempotencyKey::fresh(),
            ToolModeInput {
                mode: "echo".into(),
            }
            .into_typed_schema_value()?,
        )
        .await?;
    let request = call.request.external_tool.as_mut().unwrap();
    request.stdin = true;
    request.stdout = true;
    let mut responses = executor.open_session(call.request).await?;
    let accepted = responses.message().await?.expect("acceptance");
    let Some(invocation_response::Response::Accepted(accepted)) = accepted.response else {
        anyhow::bail!("native session was not accepted: {accepted:?}");
    };
    let input = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdin as i32))
        .expect("stdin mapping");
    let started = responses.message().await?.expect("native body checkpoint");
    assert!(matches!(started.response,
        Some(invocation_response::Response::OutputItem(ref item)) if item.packed_u8 == b"native:"));

    let host_input = |entry: &OplogEntry| {
        let OplogEntry::StreamSession { record, .. } = entry else {
            return false;
        };
        let record = match record {
            OplogPayload::Inline(record) => Some(record.as_ref().clone()),
            OplogPayload::SerializedInline { bytes, .. } => {
                golem_common::serialization::deserialize::<StreamSessionRecord>(bytes).ok()
            }
            OplogPayload::External { .. } => None,
        };
        matches!(record, Some(StreamSessionRecord::ConsumerItemValue(record))
            if record.observation == StreamConsumerObservation::Host
                && record.consumer_read_ordinal == 0
                && record.packed_u8 && record.value == [37])
    };
    let (disposal, release) = NativePrimaryDisposalGate::new(call.owned.clone());
    executor.set_worker_deletion_hook(disposal.clone());
    let mut commit = executor
        .gate_before_next_oplog_commit(&call.owned.agent_id, host_input)
        .await;
    responses
        .send_request(InvocationRequest {
            request: Some(invocation_request::Request::InputItem(InputStreamItem {
                transport_stream_id: input.transport_stream_id,
                sequence: 0,
                payload: Some(input_stream_item::Payload::PackedU8(vec![37])),
                durable_stream_id: input.handle.as_ref().unwrap().stream_id,
                epoch: accepted.epoch,
            })),
        })
        .await?;
    within(
        SETTLE_TIMEOUT,
        "the native stdin journal to reach its commit gate",
        commit.entered(),
    )
    .await?;
    assert!(host_input(&commit.entry()));
    let report_outage = commit.release_with_unreadable_commits(OplogReadError::Gap {
        start: OplogIndex::from_u64(901079),
        end: OplogIndex::from_u64(901080),
    });
    within(
        SETTLE_TIMEOUT,
        "the stdin refusal to enter primary disposal",
        disposal.entered(),
    )
    .await?;
    assert!(
        report_outage.injections() >= 2,
        "the report outage must outlast the producer's successful storage receipt"
    );
    drop(report_outage);
    let recovery_error = |entry: &OplogEntry| {
        matches!(entry,
        OplogEntry::Error { kind: OplogErrorKind::Recovery, error: AgentError::InternalError(details), .. }
            if details.contains(REFUSED_INPUT))
    };
    let entries = executor.stored_oplog(&call.owned.agent_id).await;
    assert!(entries.iter().any(host_input));
    assert!(!entries.iter().any(recovery_error));
    assert_eq!(loads.load(Ordering::SeqCst), 0);
    assert_eq!(executor.native_test_effect_count(), 1);
    let late = executor
        .signal_simulated_crash(&call.owned.agent_id)
        .await?;
    release.send(()).unwrap();
    within(SETTLE_TIMEOUT, "the stdin late restart to retire", late).await??;
    executor
        .wait_for_status(&call.owned, AgentStatus::Failed, SETTLE_TIMEOUT)
        .await?;
    let entries = executor.stored_oplog(&call.owned.agent_id).await;
    assert!(
        entries.iter().any(recovery_error),
        "original stdin failure must survive late Restart: {entries:?}"
    );
    assert_eq!(entries.invocation_counts().started, 1);
    assert_eq!(entries.invocation_counts().finished, 0);
    assert_eq!(executor.native_test_effect_count(), 1);
    assert_eq!(loads.load(Ordering::SeqCst), 0);
    within(SETTLE_TIMEOUT, "the poisoned stdin attachment to report its infrastructure failure", async {
        loop {
            match responses.message().await {
                Err(error) => {
                    let error = error.downcast::<tonic::Status>()?;
                    assert_eq!(error.code(), tonic::Code::Internal);
                    let details: golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError =
                        prost::Message::decode(error.details())?;
                    assert!(matches!(details.error, Some(
                        golem_api_grpc::proto::golem::worker::v1::worker_execution_error::Error::RuntimeError(ref failure)
                    ) if failure.details.contains(REFUSED_INPUT)
                        || failure.details.contains("durable stream recovery required")),
                        "attachment must abort with a typed infrastructure failure: {error:?}, {details:?}");
                    assert!(error.message().contains(REFUSED_INPUT)
                        || error.message().contains("durable stream recovery required"));
                    break;
                }
                Ok(Some(response)) => match response.response {
                    Some(invocation_response::Response::InputAck(ack)) => {
                        assert_eq!(ack.transport_stream_id, input.transport_stream_id);
                        assert_eq!(ack.durable_stream_id, input.handle.as_ref().unwrap().stream_id);
                        assert_eq!(ack.epoch, accepted.epoch);
                        assert_eq!(ack.highest_contiguous_sequence, 0);
                        assert_eq!(ack.logical_item_count, 1);
                    }
                    Some(invocation_response::Response::StreamEnd(_)) => {}
                    other => anyhow::bail!("unexpected success or result: {other:?}"),
                },
                Ok(None) => anyhow::bail!("poisoned input attachment silently closed"),
            }
        }
        anyhow::Ok(())
    }).await??;
    let control_component = executor
        .component_dep(&context.default_environment_id, caller)
        .name("ordinary-caller-after-input-refusal")
        .store()
        .await?;
    executor
        .start_agent(
            &control_component.id,
            agent_key!("ToolStreamingCaller", "after-input-refusal"),
        )
        .await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_native_interrupt_and_deadline_settle_without_a_primary_store(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_termination(last_unique_id, deps, provider, caller, false, false).await
}

#[test]
#[timeout("3m")]
async fn standalone_native_deadline_settles_without_a_primary_store(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_termination(last_unique_id, deps, provider, caller, true, false).await
}

#[test]
#[timeout("3m")]
async fn standalone_native_deadline_status_failure_survives_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_termination(last_unique_id, deps, provider, caller, true, true).await
}

async fn native_termination(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    deadline: bool,
    refuse_status: bool,
) -> anyhow::Result<()> {
    let failed_session = |entry: &OplogEntry| {
        matches!(
            entry,
            OplogEntry::StreamSession {
                summary: Some(DurableStreamEventSummary::SessionFinished {
                    outcome: DurableStreamOutcome::Error,
                }),
                ..
            }
        )
    };
    let context = TestContext::new(last_unique_id);
    let environment = Arc::new(TestEnvironmentStateService::for_context(&context));
    let loads = Arc::new(AtomicUsize::new(0));
    let observed = loads.clone();
    let mut streaming = native_streaming_tool_metadata();
    streaming.commands.nodes[0].name = "native-streaming".to_string();
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment.clone()),
        native_tool_metadata: Some(streaming.clone()),
        configure: Some(Arc::new(move |config| {
            config.limits.max_invocation_duration = deadline.then_some(Duration::from_secs(5));
            config.retry.max_attempts = 1;
            config.oplog.max_operations_before_commit = u64::MAX;
        })),
        wrap_component_service: Some(Arc::new(move |inner| {
            Arc::new(BaselineOwnerComponentService {
                inner,
                owner_loads: observed.clone(),
                http_port: 0,
                extra_env: Default::default(),
                plugins: Default::default(),
            })
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let tools = BaselineToolDeployment::store(&executor, deps, &context, provider, caller).await?;
    let mut deployment = native_deployment_state(
        context.account_id,
        "ToolStreamingCaller",
        streaming,
        native_test_tool_metadata(),
    );
    standalone_fixture::configure_standalone_declarations(&mut deployment);
    let tool = ToolName::try_from("native-streaming").unwrap();
    let type_id = deployment.registered_tools[&tool].type_id;
    environment.set_tool_deployment(
        context.default_environment_id,
        tools.component.id,
        tools.component.revision,
        Some(deployment),
    );
    let mut call = executor
        .standalone_tool(
            &tools.component,
            type_id,
            "native-streaming",
            "run",
            &IdempotencyKey::fresh(),
            ToolModeInput {
                mode: "wait-cancel".into(),
            }
            .into_typed_schema_value()?,
        )
        .await?;
    call.request.external_tool.as_mut().unwrap().stdout = true;
    let mut responses = executor.open_session(call.request.clone()).await?;
    let accepted = responses.message().await?.expect("acceptance");
    assert!(matches!(
        accepted.response,
        Some(invocation_response::Response::Accepted(_))
    ));
    let started = responses.message().await?.expect("native body checkpoint");
    assert!(
        matches!(started.response, Some(invocation_response::Response::OutputItem(ref item)) if item.packed_u8 == b"native:started")
    );
    assert_eq!(executor.native_test_effect_count(), 1);
    if refuse_status {
        let mut commit = executor
            .gate_before_next_oplog_commit(&call.owned.agent_id, failed_session)
            .await;
        let (disposal, release) = NativePrimaryDisposalGate::new(call.owned.clone());
        executor.set_worker_deletion_hook(disposal.clone());
        within(
            SETTLE_TIMEOUT,
            "the failed native primary to enter disposal",
            disposal.entered(),
        )
        .await?;
        assert!(
            !executor
                .stored_oplog(&call.owned.agent_id)
                .await
                .iter()
                .any(failed_session),
            "stream failure settlement must follow bounded primary disposal"
        );
        release.send(()).unwrap();
        within(
            SETTLE_TIMEOUT,
            "the failed native session to reach its commit gate",
            commit.entered(),
        )
        .await?;
        assert!(failed_session(&commit.entry()));
        let entries = executor.stored_oplog(&call.owned.agent_id).await;
        assert!(entries.iter().any(|entry| matches!(
            entry,
            OplogEntry::Error {
                kind: OplogErrorKind::Invocation,
                ..
            }
        )));
        assert!(!entries.iter().any(failed_session));
        commit.release_with_unreadable_commit(OplogReadError::Gap {
            start: OplogIndex::from_u64(901077),
            end: OplogIndex::from_u64(901078),
        });
    }
    if !deadline {
        within(
            SETTLE_TIMEOUT,
            "the native invocation to stop on interrupt",
            executor.interrupt(&call.owned),
        )
        .await??;
    }
    let mut terminals = 0;
    let mut finished = 0;
    let mut aborted = false;
    loop {
        let response = match within(
            SETTLE_TIMEOUT,
            "the native termination frame",
            responses.message(),
        )
        .await?
        {
            Ok(Some(response)) => response,
            Ok(None) => break,
            Err(error) if refuse_status => {
                let error = error.downcast::<tonic::Status>()?;
                let details: golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError =
                    prost::Message::decode(error.details())?;
                assert_eq!(error.code(), tonic::Code::Internal);
                let Some(
                        golem_api_grpc::proto::golem::worker::v1::worker_execution_error::Error::RuntimeError(failure)
                    ) = details.error else {
                        panic!("refused session must carry a typed runtime failure: {details:?}");
                    };
                assert!(
                    failure.details.contains(REFUSED_STATUS)
                        || failure.details == "durable stream recovery required",
                    "unexpected refusal failure: {failure:?}"
                );
                assert!(error.message().contains(&failure.details), "{error:?}");
                aborted = true;
                break;
            }
            Err(error) => return Err(error),
        };
        match response.response {
            Some(invocation_response::Response::StreamEnd(end)) => {
                let terminal = StreamTerminal::try_from(end.outcome.expect("terminal"))
                    .map_err(anyhow::Error::msg)?;
                assert!(!matches!(terminal, StreamTerminal::Finished));
                terminals += 1;
            }
            Some(invocation_response::Response::Finished(completion)) => {
                assert_eq!(terminals, 1, "the output terminal must precede completion");
                assert_eq!(finished, 0);
                let Some(invocation_session_completion::Outcome::Failure(failure)) =
                    completion.outcome
                else {
                    anyhow::bail!("failed native invocation published success");
                };
                if deadline {
                    assert!(
                        failure
                            .message
                            .contains("configured maximum invocation duration"),
                        "completion must retain the original deadline: {failure:?}"
                    );
                }
                finished += 1;
            }
            Some(invocation_response::Response::Result(result)) => {
                anyhow::bail!("failed native invocation published a result: {result:?}");
            }
            other => anyhow::bail!("unexpected terminal response: {other:?}"),
        }
    }
    if aborted {
        assert!(refuse_status);
        assert_eq!(finished, 0);
    } else {
        assert_eq!(terminals, 1);
        assert_eq!(finished, 1);
    }
    let expected = if deadline {
        AgentStatus::Failed
    } else {
        AgentStatus::Interrupted
    };
    executor
        .wait_for_status(&call.owned, expected, SETTLE_TIMEOUT)
        .await?;
    if refuse_status {
        let entries = executor.stored_oplog(&call.owned.agent_id).await;
        assert_eq!(
            entries.iter().filter(|entry| failed_session(entry)).count(),
            1
        );
        let control_component = executor
            .component_dep(&context.default_environment_id, caller)
            .name("ordinary-caller-after-status-refusal")
            .store()
            .await?;
        let control = executor
            .start_agent(
                &control_component.id,
                agent_key!("ToolStreamingCaller", "after-status-refusal"),
            )
            .await?;
        assert_ne!(control, call.owned);
    }
    let entries = executor.stored_oplog(&call.owned.agent_id).await;
    assert_eq!(entries.invocation_counts().started, 1);
    assert_eq!(entries.invocation_counts().finished, 0);
    if deadline {
        assert!(entries.iter().any(|entry| matches!(
            entry,
            OplogEntry::Error {
                error: golem_common::model::oplog::AgentError::InternalError(_),
                ..
            }
        )));
    } else {
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(entry, OplogEntry::Interrupted { .. }))
                .count(),
            1
        );
    }
    assert_eq!(loads.load(Ordering::SeqCst), 0);
    let summary = executor
        .get_invocation(
            &call.owned.agent_id,
            call.owned.environment_id,
            call.invocation_id,
        )
        .await?
        .expect("the standalone invocation is readable")
        .expect("the accepted invocation has a summary");
    assert_eq!(
        summary.state,
        if deadline {
            InvocationLifecycleState::Failed
        } else {
            InvocationLifecycleState::Interrupted
        } as i32
    );
    assert_eq!(executor.native_test_effect_count(), 1);
    drop(responses);
    let executor = executor.restart(Teardown::Drop).await?;
    let restored = executor
        .get_invocation(
            &call.owned.agent_id,
            call.owned.environment_id,
            call.invocation_id,
        )
        .await?
        .expect("the retained standalone invocation is readable")
        .expect("the accepted invocation survives restart");
    assert_eq!(restored, summary);
    assert_eq!(executor.native_test_effect_count(), 0);
    assert_eq!(loads.load(Ordering::SeqCst), 0);
    if refuse_status {
        let Some(invocation_response::Response::Accepted(accepted)) = accepted.response else {
            unreachable!();
        };
        let mut resume = resume_attach(&call.request, &accepted);
        resume.expected_callee_fingerprint = accepted.callee_fingerprint;
        let mut recovered = executor.resume_session(resume).await?;
        let mut recovered_terminals = 0;
        let mut recovered_finished = 0;
        while let Some(response) = within(
            SETTLE_TIMEOUT,
            "the recovered native termination frame",
            recovered.message(),
        )
        .await??
        {
            match response.response {
                Some(invocation_response::Response::Accepted(_))
                | Some(invocation_response::Response::OutputItem(_)) => {}
                Some(invocation_response::Response::StreamEnd(end)) => {
                    let terminal = StreamTerminal::try_from(end.outcome.expect("terminal"))
                        .map_err(anyhow::Error::msg)?;
                    assert!(!matches!(terminal, StreamTerminal::Finished));
                    recovered_terminals += 1;
                }
                Some(invocation_response::Response::Finished(completion)) => {
                    assert!(matches!(
                        completion.outcome,
                        Some(invocation_session_completion::Outcome::Failure(_))
                    ));
                    recovered_finished += 1;
                }
                other => anyhow::bail!("unexpected recovered failure response: {other:?}"),
            }
        }
        assert_eq!(recovered_terminals, 1);
        assert_eq!(recovered_finished, 1);
        assert_eq!(executor.native_test_effect_count(), 0);
        assert_eq!(loads.load(Ordering::SeqCst), 0);
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_native_scratch_is_isolated_and_rebuilt_for_concurrent_owners(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup {
        mut fixture,
        executor,
    } = StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let mut deployment = native_deployment_state(
        fixture.context.account_id,
        "ToolStreamingCaller",
        native_streaming_tool_metadata(),
        native_test_tool_metadata(),
    );
    standalone_fixture::configure_standalone_declarations(&mut deployment);
    let tool = ToolName::try_from("native-durable-helper").unwrap();
    let type_id = deployment.registered_tools[&tool].type_id;
    deployment
        .registered_tools
        .get_mut(&tool)
        .unwrap()
        .registration
        .configuration
        .binding
        .filesystem_access = ToolFilesystemAccess::Allowed;
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        Some(deployment),
    );
    drop(executor);
    let probe = Arc::new(golem_worker_executor_test_utils::NativeScratchProbe::new(2));
    fixture.overrides.native_scratch_probe = Some(probe.clone());
    let executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    let inputs = [
        "owner-A-short".repeat(6000),
        "owner-B-distinct-long".repeat(7100),
    ];
    let values = [inputs[0].as_str(), inputs[1].as_str()];
    let mut calls = Vec::new();
    let mut gates = Vec::new();
    let mut sessions = Vec::new();
    for value in values {
        let call = executor
            .standalone_tool(
                &fixture.tools.component,
                type_id,
                "native-durable-helper",
                "scratch",
                &IdempotencyKey::fresh(),
                ScratchInput {
                    value: value.into(),
                }
                .into_typed_schema_value()?,
            )
            .await?;
        gates.push(executor.gate_next_agent_invocation_success(&call.owned.agent_id));
        sessions.push(call.attach(&executor).await?);
        calls.push(call);
    }
    assert_ne!(calls[0].owned.agent_id, calls[1].owned.agent_id);
    within(
        SETTLE_TIMEOUT,
        "both native scratch results to reach their commit gates",
        async {
            for gate in &mut gates {
                gate.entered().await;
            }
        },
    )
    .await?;
    let live_reads = probe.reads();
    assert_eq!(live_reads.len(), 2);
    assert_eq!(executor.native_test_helper_effect_count(), 2);
    for (call, value) in calls.iter().zip(values) {
        assert!(
            live_reads
                .iter()
                .any(|(live, read, _)| *live && read == value)
        );
        let contents = within(
            SETTLE_TIMEOUT,
            "inspect the native tool's live owner filesystem",
            executor.get_file_contents(&call.owned, "/native-owner-scratch.txt"),
        )
        .await??;
        assert_eq!(contents.as_ref(), value.as_bytes());
        let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
        let file_checks = history.starts_of("filesystem::permissions::check");
        let stored = executor.stored_oplog(&call.owned.agent_id).await;
        assert_eq!(file_checks.len(), 2, "open and read each check authority");
        assert_eq!(
            history
                .starts_of("filesystem::types::descriptor::write-via-stream")
                .len(),
            1
        );
        for check in file_checks {
            assert!(
                stored.iter().any(|entry| matches!(
                    entry,
                    OplogEntry::FilesystemOrderingPoint { anchor, point: 0, .. }
                        if *anchor == check.oplog_index
                )),
                "each native file operation must take its place in the owner's recorded filesystem order"
            );
        }
        assert_eq!(
            history.count_of(|entry| matches!(
                entry,
                PublicOplogEntry::AgentInvocationFinished(_) | PublicOplogEntry::Snapshot(_)
            )),
            0
        );
        let starts = history.starts_of("golem::entity::invoke");
        let start = starts.first().expect("native scratch entity Start");
        let terminal = history
            .call(start.oplog_index)
            .end_response::<PublicToolOperationTerminal>()?;
        assert_eq!(
            terminal.body_execution,
            SerializableEntityBodyExecution::Executed
        );
        assert!(terminal.result.is_ok());
    }
    let mut stopped = Vec::new();
    for call in &calls {
        stopped.push(
            executor
                .signal_simulated_crash(&call.owned.agent_id)
                .await?,
        );
    }
    for gate in &mut gates {
        gate.abort_as_restart();
    }
    for receipt in stopped {
        receipt.await?;
    }
    within(
        SETTLE_TIMEOUT,
        "both scratch owners to reconstruct their files",
        async {
            while probe.reads().len() < 4 {
                tokio::task::yield_now().await;
            }
        },
    )
    .await?;
    let reads = probe.reads();
    assert_eq!(reads.len(), 4);
    for (_, value, nonce) in live_reads {
        assert!(reads.contains(&(false, value, nonce)));
    }
    assert_eq!(
        executor.native_test_helper_effect_count(),
        2,
        "recovery rebuilds the files but does not repeat the recorded native effect"
    );
    for ((session, value), call) in sessions.into_iter().zip(values).zip(&calls) {
        let result = session.result().await?;
        let handle = crate::invocation_reads::handle_request(
            &executor,
            &call.owned,
            &Caller::entry(callers::tool_principal(
                call.owned.environment_id,
                tool.as_str(),
            )),
            call.invocation_id,
            golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation::Await,
            &golem_service_base::model::auth::AuthCtx::System,
        )
        .await?;
        let golem_api_grpc::proto::golem::workerexecutor::v1::invocation_handle_response::Result::Success(handle) = handle else {
            anyhow::bail!("native scratch handle failed: {handle:?}");
        };
        let Some(golem_api_grpc::proto::golem::workerexecutor::v1::invocation_handle_success::Result::Output(output)) = handle.result else {
            anyhow::bail!("native scratch handle returned no output");
        };
        assert_eq!(output.result, result.result);
        assert_eq!(output.component_revision, None);
        let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
            anyhow::bail!("expected native scratch result");
        };
        let result: PublicExternalToolResult = result.try_into().map_err(anyhow::Error::msg)?;
        let PublicExternalToolResult::Success(result) = result else {
            anyhow::bail!("native scratch failed: {result:?}");
        };
        assert_eq!(
            result.result.unwrap().value(),
            &SchemaValue::String(value.into())
        );
    }
    assert_eq!(fixture.owner_loads(), 0);
    for (call, value) in calls.iter().zip(values) {
        let contents = within(
            SETTLE_TIMEOUT,
            "inspect the native tool's reconstructed owner filesystem",
            executor.get_file_contents(&call.owned, "/native-owner-scratch.txt"),
        )
        .await??;
        assert_eq!(contents.as_ref(), value.as_bytes());
        let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
        assert_eq!(
            history.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_))),
            1
        );
        assert!(history.snapshot_indexes().is_empty());
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_native_http_crash_windows_keep_one_effect_and_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_http_crash(last_unique_id, deps, provider, caller, "before-start").await
}

#[test]
#[timeout("3m")]
async fn standalone_native_http_crash_after_effect_keeps_one_effect_and_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_http_crash(last_unique_id, deps, provider, caller, "after-effect").await
}

#[test]
#[timeout("3m")]
async fn standalone_native_http_crash_after_end_keeps_one_effect_and_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_http_crash(last_unique_id, deps, provider, caller, "after-end").await
}

#[test]
#[timeout("3m")]
async fn standalone_native_http_crash_after_finished_keeps_one_effect_and_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_http_crash(last_unique_id, deps, provider, caller, "after-finished").await
}

async fn native_http_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    window: &'static str,
) -> anyhow::Result<()> {
    let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let effects = Arc::new(std::sync::Mutex::new(BTreeSet::<String>::new()));
    let effect_committed = Arc::new(tokio::sync::Notify::new());
    let release_first = CancellationToken::new();
    let handler = axum::routing::head({
        let requests = requests.clone();
        let effects = effects.clone();
        let committed = effect_committed.clone();
        let release = release_first.clone();
        move |headers: axum::http::HeaderMap| {
            let requests = requests.clone();
            let effects = effects.clone();
            let committed = committed.clone();
            let release = release.clone();
            async move {
                let key = headers["idempotency-key"].to_str().unwrap().to_string();
                assert!(!key.is_empty());
                effects.lock().unwrap().insert(key.clone());
                let first = {
                    let mut requests = requests.lock().unwrap();
                    requests.push(key);
                    requests.len() == 1
                };
                if first && window == "after-effect" {
                    committed.notify_one();
                    release.cancelled().await;
                }
                (
                    axum::http::StatusCode::MULTI_STATUS,
                    [
                        ("x-native-head", "asymmetric-207"),
                        ("content-length", "123"),
                    ],
                )
            }
        }
    });
    let server = LocalHttpServer::serve(Router::new().route("/native-effect", handler)).await?;
    let StandaloneSetup {
        mut fixture,
        executor,
    } = StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let mut deployment = native_deployment_state(
        fixture.context.account_id,
        "ToolStreamingCaller",
        native_streaming_tool_metadata(),
        native_test_tool_metadata(),
    );
    standalone_fixture::configure_standalone_declarations(&mut deployment);
    let type_id =
        deployment.registered_tools[&ToolName::try_from("native-durable-helper").unwrap()].type_id;
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        Some(deployment),
    );
    drop(executor);
    fixture.overrides.configure = Some(Arc::new(|config| {
        config.oplog.max_operations_before_commit = u64::MAX;
    }));
    let executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    let call = executor
        .standalone_tool(
            &fixture.tools.component,
            type_id,
            "native-durable-helper",
            "head",
            &IdempotencyKey::fresh(),
            HeadInput {
                uri: server.url("/native-effect"),
            }
            .into_typed_schema_value()?,
        )
        .await?;
    let mut before_start = if window == "before-start" {
        Some(
            executor
                .gate_before_next_oplog_commit(&call.owned.agent_id, |entry| {
                    matches!(
                        entry,
                        OplogEntry::Start {
                            function_name: HostFunctionName::P3HttpClientSend,
                            ..
                        }
                    )
                })
                .await,
        )
    } else {
        None
    };
    let mut after_end = (window == "after-end")
        .then(|| executor.gate_next_agent_invocation_success(&call.owned.agent_id));
    let mut session = Some(call.attach(&executor).await?);
    let mut finished_result = None;
    if let Some(gate) = before_start.as_mut() {
        within(
            SETTLE_TIMEOUT,
            "the native HTTP Start to reach its commit gate",
            gate.entered(),
        )
        .await?;
        assert!(
            !executor
                .stored_oplog(&call.owned.agent_id)
                .await
                .iter()
                .any(|entry| matches!(
                    entry,
                    OplogEntry::Start {
                        function_name: HostFunctionName::P3HttpClientSend,
                        ..
                    }
                ))
        );
        assert!(requests.lock().unwrap().is_empty());
        assert!(effects.lock().unwrap().is_empty());
        take_agent_oplog_over_at_epoch(deps, &fixture.context, &call.owned, 1).await?;
        before_start.take().unwrap().release();
    } else {
        if let Some(gate) = after_end.as_mut() {
            within(
                SETTLE_TIMEOUT,
                "the HTTP End to commit before the owner finishes",
                gate.entered(),
            )
            .await?;
        } else if window == "after-effect" {
            within(
                SETTLE_TIMEOUT,
                "the peer HTTP effect to commit before its response",
                effect_committed.notified(),
            )
            .await?;
        } else {
            finished_result = Some(session.take().unwrap().result().await?);
        }
        let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
        let sends = history.starts_of("http::client::send");
        let send = sends.first().expect("native HTTP Start is committed");
        assert_eq!(
            !history.call(send.oplog_index).ends.is_empty(),
            window != "after-effect"
        );
        assert_eq!(
            history.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
                > 0,
            window == "after-finished"
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
        assert_eq!(effects.lock().unwrap().len(), 1);
    }
    {
        let shutdown = executor.shutdown_and_wait_for_invocation_loops();
        tokio::pin!(shutdown);
        let result = match futures::poll!(shutdown.as_mut()) {
            std::task::Poll::Ready(result) => Some(result),
            std::task::Poll::Pending => None,
        };
        if let Some(gate) = after_end.as_mut() {
            gate.abort_as_restart();
        }
        if let Some(result) = result {
            result?;
        } else {
            shutdown.await?;
        }
    }
    let stored = executor.stored_oplog(&call.owned.agent_id).await;
    if window == "before-start" {
        assert!(!stored.iter().any(|entry| matches!(
            entry,
            OplogEntry::Start {
                function_name: HostFunctionName::P3HttpClientSend,
                ..
            }
        )));
        assert!(requests.lock().unwrap().is_empty());
        assert!(effects.lock().unwrap().is_empty());
    } else if window == "after-end" {
        let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
        let sends = history.starts_of("http::client::send");
        let send = sends.first().expect("native HTTP Start survives shutdown");
        assert!(!history.call(send.oplog_index).ends.is_empty());
        assert_eq!(
            history.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_))),
            0
        );
    }
    drop(session);
    drop(executor);
    release_first.cancel();
    let executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    if window == "before-start" {
        let assigned = executor
            .client
            .clone()
            .assign_shards(AssignShardsRequest {
                shard_epochs: vec![ShardEpochEntry {
                    shard_id: Some(ProtoShardId { value: 0 }),
                    epoch: 1,
                }],
                number_of_shards: 1,
                revision: 1,
                incarnation_id: "5eed0000-0000-4000-8000-000000000002".into(),
                executor_count: 1,
            })
            .await?
            .into_inner();
        assert!(matches!(
            assigned.result,
            Some(assign_shards_response::Result::Success(_))
        ));
    }
    let result = call.result(&executor).await?;
    if let Some(original) = finished_result {
        assert_eq!(result, original);
    }
    let Some(invocation_session_result::Result::ToolResult(value)) = result.result.clone() else {
        anyhow::bail!("expected native HEAD tool result: {result:?}");
    };
    let value: PublicExternalToolResult = value.try_into().map_err(anyhow::Error::msg)?;
    let PublicExternalToolResult::Success(value) = value else {
        anyhow::bail!("HEAD failed: {value:?}");
    };
    assert_eq!(value.result.unwrap().value(), &SchemaValue::U16(207));
    assert_eq!(
        requests.lock().unwrap().len(),
        if window == "after-effect" { 2 } else { 1 }
    );
    assert_eq!(effects.lock().unwrap().len(), 1);
    assert!(
        requests
            .lock()
            .unwrap()
            .windows(2)
            .all(|pair| pair[0] == pair[1])
    );
    assert_eq!(fixture.owner_loads(), 0);
    let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    let sends = history
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) if start.function_name == "http::client::send" => {
                Some((entry.oplog_index, start))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(sends.len(), 1);
    let request =
        HostRequestP3HttpClientSend::from_value(sends[0].1.request.as_ref().unwrap().value())?;
    assert_eq!(request.request.method, SerializableHttpMethod::Head);
    assert_eq!(
        history.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_))),
        1
    );
    OplogShape::of(&history).assert_settled();
    Ok(())
}

async fn native_helper_setup(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
) -> anyhow::Result<StandaloneSetup> {
    let StandaloneSetup {
        mut fixture,
        executor,
    } = StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let mut deployment = native_deployment_state(
        fixture.context.account_id,
        "ToolStreamingCaller",
        native_streaming_tool_metadata(),
        native_test_tool_metadata(),
    );
    standalone_fixture::configure_standalone_declarations(&mut deployment);
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        Some(deployment),
    );
    drop(executor);
    fixture.overrides.configure = Some(Arc::new(|config| {
        config.oplog.max_operations_before_commit = 1;
    }));
    let executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    Ok(StandaloneSetup { fixture, executor })
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn native_custom_incomplete_outer_reuses_its_key_and_reexecutes_nested_calls(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_custom_recovery(last_unique_id, deps, provider, caller, false, false).await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn native_custom_completed_outer_skips_nested_effects_without_shifting_the_next_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_custom_recovery(last_unique_id, deps, provider, caller, true, false).await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn native_custom_http_keeps_the_next_incomplete_roots_key_stable(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_custom_recovery(last_unique_id, deps, provider, caller, false, true).await
}

async fn native_custom_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    completed: bool,
    http_child: bool,
) -> anyhow::Result<()> {
    let (attempts, mut received) = tokio::sync::mpsc::unbounded_channel();
    let effects = Arc::new(std::sync::Mutex::new(BTreeSet::new()));
    let http_sends = Arc::new(AtomicUsize::new(0));
    let release = CancellationToken::new();
    let server = RawHttpServer::serve(attempts.clone(), {
        let effects = effects.clone();
        let http_sends = http_sends.clone();
        let release = release.clone();
        move |mut stream| {
            let attempts = attempts.clone();
            let effects = effects.clone();
            let http_sends = http_sends.clone();
            let release = release.clone();
            async move {
                let request = String::from_utf8(read_request_headers(&mut stream).await?)?;
                if request.starts_with("HEAD /receipt/inside ") {
                    http_sends.fetch_add(1, Ordering::SeqCst);
                    stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").await?;
                    return Ok(());
                }
                let header = |name: &str| -> anyhow::Result<String> {
                    request.lines().filter_map(|line| line.split_once(':'))
                        .find(|(key, _)| key.eq_ignore_ascii_case(name))
                        .map(|(_, value)| value.trim().to_string())
                        .ok_or_else(|| anyhow::anyhow!("missing header {name}"))
                };
                let attempt = (header("idempotency-key")?, header("x-native-nonce")?);
                effects.lock().unwrap().insert(attempt.0.clone());
                attempts.send(Ok(attempt))?;
                if !completed { release.cancelled().await; }
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nreceipt-29").await?;
                Ok(())
            }
        }
    }).await?;
    let StandaloneSetup { fixture, executor } =
        native_helper_setup(last_unique_id, deps, provider, caller).await?;
    let call = executor
        .standalone_tool(
            &fixture.tools.component,
            TypeId::try_from(2_u32).unwrap(),
            "native-durable-helper",
            if http_child {
                "http-then-receipt"
            } else {
                "custom-receipt"
            },
            &IdempotencyKey::fresh(),
            HeadInput {
                uri: format!("http://127.0.0.1:{}/receipt", server.port()),
            }
            .into_typed_schema_value()?,
        )
        .await?;
    let mut success =
        completed.then(|| executor.gate_next_agent_invocation_success(&call.owned.agent_id));
    let session = call.attach(&executor).await?;
    let first = within(
        SETTLE_TIMEOUT,
        "the custom side effect before its durable result",
        received.recv(),
    )
    .await?
    .unwrap()?;
    if let Some(gate) = &mut success {
        within(
            SETTLE_TIMEOUT,
            "the custom result before invocation completion",
            gate.entered(),
        )
        .await?;
        assert_eq!(executor.native_test_helper_effect_count(), 2);
        let stopped = executor
            .signal_simulated_crash(&call.owned.agent_id)
            .await?;
        gate.abort_as_restart();
        stopped.await?;
    } else {
        assert_eq!(executor.native_test_helper_effect_count(), 1);
    }
    let previous_effects = if completed {
        0
    } else {
        executor.native_test_helper_effect_count()
    };
    let executor = if completed {
        executor
    } else {
        executor.restart(Teardown::Drop).await?
    };
    release.cancel();
    let result = within(
        SETTLE_TIMEOUT,
        "the native custom action after reconstruction",
        call.result(&executor),
    )
    .await??;
    drop(session);
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("missing custom result");
    };
    let PublicExternalToolResult::Success(result) =
        PublicExternalToolResult::try_from(result).map_err(anyhow::Error::msg)?
    else {
        anyhow::bail!("failed custom result");
    };
    let text = String::from_value(result.result.unwrap().value())?;
    let fields: Vec<_> = text.split('|').collect();
    assert_eq!(fields[0], first.0);
    assert_eq!(
        effects.lock().unwrap().len(),
        1,
        "repair must retain the external idempotency key"
    );
    assert_eq!(
        previous_effects + executor.native_test_helper_effect_count(),
        if completed { 2 } else { 3 },
        "completed custom bodies are skipped; incomplete custom bodies run again in full"
    );
    if completed {
        assert_eq!(fields[1], first.1);
        assert!(
            received.try_recv().is_err(),
            "completed outer replay must not contact the peer"
        );
    } else {
        let repaired = received.try_recv().unwrap()?;
        assert_eq!(
            repaired.0, first.0,
            "whole-body repair must retain the outer key"
        );
        assert_eq!(fields[1], repaired.1);
    }
    let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    assert_eq!(history.starts_of("test:native::custom-receipt").len(), 1);
    assert_eq!(
        history.starts_of("test:native::nonce-effect").len(),
        if completed { 2 } else { 3 }
    );
    assert_eq!(http_sends.load(Ordering::SeqCst), usize::from(http_child));
    assert_eq!(
        history.starts_of("http::client::send").len(),
        usize::from(http_child)
    );
    OplogShape::of(&history).assert_settled();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn native_filesystem_enforces_descriptor_rights_before_and_after_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_filesystem_rights(last_unique_id, deps, provider, caller, true).await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn native_filesystem_refuses_an_owner_without_filesystem_access(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_filesystem_rights(last_unique_id, deps, provider, caller, false).await
}

async fn native_filesystem_rights(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    allowed: bool,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        native_helper_setup(last_unique_id, deps, provider, caller).await?;
    if allowed {
        let mut deployment = native_deployment_state(
            fixture.context.account_id,
            "ToolStreamingCaller",
            native_streaming_tool_metadata(),
            native_test_tool_metadata(),
        );
        standalone_fixture::configure_standalone_declarations(&mut deployment);
        super::support::set_tool_filesystem_access(
            &mut deployment,
            "native-durable-helper",
            ToolFilesystemAccess::Allowed,
        );
        fixture.environment.set_tool_deployment(
            fixture.context.default_environment_id,
            fixture.tools.component.id,
            fixture.tools.component.revision,
            Some(deployment),
        );
    }
    let call = executor
        .standalone_tool(
            &fixture.tools.component,
            TypeId::try_from(2_u32).unwrap(),
            "native-durable-helper",
            "filesystem-rights",
            &IdempotencyKey::fresh(),
            EmptyInput {}.into_typed_schema_value()?,
        )
        .await?;
    let mut success = executor.gate_next_agent_invocation_success(&call.owned.agent_id);
    let session = call.attach(&executor).await?;
    within(
        SETTLE_TIMEOUT,
        "the native descriptor rights checks",
        success.entered(),
    )
    .await?;
    let stopped = executor
        .signal_simulated_crash(&call.owned.agent_id)
        .await?;
    success.abort_as_restart();
    stopped.await?;
    let result = session.result().await?;
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("missing filesystem result");
    };
    let PublicExternalToolResult::Success(result) =
        PublicExternalToolResult::try_from(result).map_err(anyhow::Error::msg)?
    else {
        anyhow::bail!("failed filesystem result");
    };
    assert_eq!(
        result.result.unwrap().value(),
        &SchemaValue::String(
            if allowed {
                "descriptor-rights-enforced;descriptor-rights-enforced"
            } else {
                "read-only;descriptor-rights-enforced"
            }
            .into()
        )
    );
    assert_eq!(fixture.owner_loads(), 0);
    let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    let start = history.starts_of(ENTITY_INVOKE_FN)[0].oplog_index;
    let removals = history.iter().filter(|entry| {
        matches!(
            &entry.entry,
            PublicOplogEntry::FilesystemOrderingPoint(point) if point.anchor == start
        )
    });
    assert_eq!(
        removals.count(),
        1,
        "the private directories are removed once"
    );
    OplogShape::of(&history).assert_settled();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn native_filesystem_shares_order_with_overlapping_guest_invocations_and_reconstructs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let release = CancellationToken::new();
    let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = RawHttpServer::serve(requests.clone(), {
        let release = release.clone();
        move |mut stream| {
            let requests = requests.clone();
            let release = release.clone();
            async move {
                let head = String::from_utf8(read_request_headers(&mut stream).await?)?;
                requests.send(Ok(head))?;
                release.cancelled().await;
                // The connection from the destroyed executor is allowed to be gone.
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                Ok(())
            }
        }
    })
    .await?;
    let uri = format!("http://127.0.0.1:{}/handover", server.port());
    let fixture = ToolCallerFixture::start(
        deps,
        last_unique_id,
        caller,
        TestExecutorOverrides {
            native_tool_metadata: Some(native_streaming_definition()),
            ..Default::default()
        },
    )
    .await?;
    let mut deployment = native_deployment_state(
        fixture.context.account_id,
        "ConcurrentStreamingCaller",
        native_streaming_tool_metadata(),
        native_test_tool_metadata(),
    );
    deployment
        .registered_tools
        .get_mut(&ToolName::try_from("native-streaming").unwrap())
        .unwrap()
        .registration
        .configuration
        .binding
        .filesystem_access = ToolFilesystemAccess::Allowed;
    fixture.deploy(deployment);
    let agent = agent_key!("ConcurrentStreamingCaller", "native-file-overlap");
    let owner = fixture
        .executor
        .start_agent(&fixture.caller.id, agent.clone())
        .await?;
    let key = IdempotencyKey::fresh();
    fixture
        .executor
        .invoke_agent_with_key(
            &fixture.caller,
            &agent,
            &key,
            "native_filesystem_roundtrip",
            data_value!(uri.clone()),
        )
        .await?;
    within(
        SETTLE_TIMEOUT,
        "the native stream before owner loss",
        received.recv(),
    )
    .await?
    .unwrap()?;
    assert_eq!(fixture.executor.native_test_effect_count(), 1);
    let executor = fixture.executor.restart(Teardown::Drop).await?;
    let before: String = executor
        .invoke_and_await_agent(&fixture.caller, &agent, "edit_native_file", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(before, "native-prefix/");
    release.cancel();
    let final_bytes: String = executor
        .invoke_and_await_agent_with_key(
            &fixture.caller,
            &agent,
            &key,
            "native_filesystem_roundtrip",
            data_value!(uri),
        )
        .await?
        .into_typed()?;
    assert_eq!(final_bytes, "native-prefix/guest-29/native-tail-731");
    let effects = executor.native_test_effect_count();
    assert_eq!(
        effects, 0,
        "reconstruction must not repeat the live-only effect"
    );
    let executor = executor.restart(Teardown::Drop).await?;
    let reconstructed: String = executor
        .invoke_and_await_agent(&fixture.caller, &agent, "read_native_file", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(reconstructed, final_bytes);
    assert_eq!(executor.native_test_effect_count(), effects);
    let history = executor.get_oplog(&owner, OplogIndex::INITIAL).await?;
    // Invocations overlap here, so their Started and Finished entries need not alternate.
    OplogRules::of(&history)
        .calls_pair_up()
        .invocation_starts(Count::exactly(4))
        .finished(Count::exactly(4))
        .failed(Count::exactly(0))
        .each_invocation_finished(Count::exactly(1))
        .finished_then_settled()
        .settled(Count::exactly(4))
        .check();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_native_http_cancel_keeps_context_usable_and_replays_a_bodyless_http10_response(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let arrived = CancellationToken::new();
    let finished = Arc::new(AtomicUsize::new(0));
    let sends = Arc::new(AtomicUsize::new(0));
    let (errors, mut failures) = tokio::sync::mpsc::unbounded_channel::<anyhow::Result<()>>();
    let server = RawHttpServer::serve(errors, {
        let arrived = arrived.clone();
        let finished = finished.clone();
        let sends = sends.clone();
        move |mut stream| {
            let arrived = arrived.clone();
            let finished = finished.clone();
            let sends = sends.clone();
            async move {
                let request = read_request_headers(&mut stream).await?;
                let request = String::from_utf8(request)?;
                if request.starts_with("GET /cancel ") {
                    sends.fetch_add(1, Ordering::SeqCst);
                    arrived.cancel();
                    let mut discarded = Vec::new();
                    stream.read_to_end(&mut discarded).await?;
                } else if request.starts_with("GET /cancel-control ") {
                    arrived.cancelled().await;
                    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
                } else {
                    anyhow::ensure!(request.starts_with("HEAD /after "), "unexpected request: {request}");
                    finished.fetch_add(1, Ordering::SeqCst);
                    stream.write_all(b"HTTP/1.0 304 Native Cache Hit\r\nContent-Length: 999\r\nConnection: close\r\n\r\n").await?;
                }
                Ok(())
            }
        }
    }).await?;
    let StandaloneSetup { fixture, executor } =
        native_helper_setup(last_unique_id, deps, provider, caller).await?;
    let call = executor
        .standalone_tool(
            &fixture.tools.component,
            TypeId::try_from(2_u32).unwrap(),
            "native-durable-helper",
            "cancel-http",
            &IdempotencyKey::fresh(),
            HeadInput {
                uri: format!("http://127.0.0.1:{}", server.port()),
            }
            .into_typed_schema_value()?,
        )
        .await?;
    let mut success = executor.gate_next_agent_invocation_success(&call.owned.agent_id);
    let session = call.attach(&executor).await?;
    within(
        SETTLE_TIMEOUT,
        "the native handler after cancelling its HTTP future",
        success.entered(),
    )
    .await?;
    let stopped = executor
        .signal_simulated_crash(&call.owned.agent_id)
        .await?;
    success.abort_as_restart();
    stopped.await?;
    let result = session.result().await?;
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("missing native HTTP cancellation result");
    };
    let PublicExternalToolResult::Success(result) =
        PublicExternalToolResult::try_from(result).map_err(anyhow::Error::msg)?
    else {
        anyhow::bail!("native HTTP cancellation failed");
    };
    assert_eq!(u16::from_value(result.result.unwrap().value())?, 304);
    assert_eq!(sends.load(Ordering::SeqCst), 1);
    assert_eq!(
        finished.load(Ordering::SeqCst),
        1,
        "the completed HEAD must not reach the transport on replay"
    );
    assert!(failures.try_recv().is_err());
    let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    let sends = history.starts_of("http::client::send");
    assert_eq!(sends.len(), 2);
    assert_eq!(history.call(sends[0].oplog_index).cancellations.len(), 1);
    OplogShape::of(&history).assert_settled();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_native_http_delayed_status_retry_keeps_selected_policy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = LocalHttpServer::serve(Router::new().route(
        "/retry",
        post({
            let requests = requests.clone();
            move |headers: http::HeaderMap, body: Bytes| {
                let requests = requests.clone();
                async move {
                    let attempt = {
                        let mut requests = requests.lock().unwrap();
                        requests.push((headers["idempotency-key"].clone(), body));
                        requests.len()
                    };
                    let status = if attempt == 1 {
                        http::StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        http::StatusCode::OK
                    };
                    (status, format!("attempt-{attempt}"))
                }
            }
        }),
    ))
    .await?;
    let StandaloneSetup { fixture, executor } =
        native_helper_setup(last_unique_id, deps, provider, caller).await?;
    fixture.environment.set_retry_policies(vec![
        NamedRetryPolicy {
            name: "get-only".into(),
            priority: 30,
            predicate: Predicate::True,
            policy: RetryPolicy::FilteredOn {
                predicate: Predicate::PropEq {
                    property: "verb".into(),
                    value: PredicateValue::Text("GET".into()),
                },
                inner: Box::new(RetryPolicy::Immediate),
            },
        },
        NamedRetryPolicy {
            name: "native-status".into(),
            priority: 20,
            predicate: Predicate::PropEq {
                property: "status-code".into(),
                value: PredicateValue::Integer(503),
            },
            policy: RetryPolicy::CountBox {
                max_retries: 1,
                // The native call cannot wait durably; exceed the default 20 s inline limit.
                inner: Box::new(RetryPolicy::Periodic(Duration::from_secs(21))),
            },
        },
    ]);

    let call = executor
        .standalone_tool(
            &fixture.tools.component,
            TypeId::try_from(2_u32).unwrap(),
            "native-durable-helper",
            "exchange",
            &IdempotencyKey::fresh(),
            ExchangeInput {
                uri: server.url("/retry"),
                body: "delayed-status-body".into(),
            }
            .into_typed_schema_value()?,
        )
        .await?;
    let result = call.result(&executor).await?;
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("missing delayed status retry result");
    };
    let PublicExternalToolResult::Success(result) =
        PublicExternalToolResult::try_from(result).map_err(anyhow::Error::msg)?
    else {
        anyhow::bail!("failed delayed status retry result");
    };
    assert_eq!(
        result.result.unwrap().value(),
        &SchemaValue::String("200|attempt-2|none".into()),
        "the trap must retain the status policy instead of selecting the GET-only policy"
    );
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].0, requests[1].0);
        assert!(
            requests
                .iter()
                .all(|request| request.1 == "delayed-status-body")
        );
    }
    let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    assert_eq!(history.starts_of("http::client::send").len(), 1);
    assert_eq!(
        history.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))),
        1
    );
    OplogShape::of(&history).assert_settled();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_native_http_status_retry_reuses_nonempty_request_body_and_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_http_status_retry(last_unique_id, deps, provider, caller, false).await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_native_http_exhausted_status_retry_returns_latest_body(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_http_status_retry(last_unique_id, deps, provider, caller, true).await
}

async fn native_http_status_retry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    exhaust: bool,
) -> anyhow::Result<()> {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = LocalHttpServer::serve(Router::new().route(
        "/retry",
        post({
            let requests = requests.clone();
            move |headers: http::HeaderMap, body: Bytes| {
                let requests = requests.clone();
                async move {
                    let attempt = {
                        let mut requests = requests.lock().unwrap();
                        requests.push((headers["idempotency-key"].clone(), body));
                        requests.len()
                    };
                    let status = if exhaust || attempt < 3 {
                        http::StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        http::StatusCode::OK
                    };
                    (status, format!("attempt-{attempt}"))
                }
            }
        }),
    ))
    .await?;
    let StandaloneSetup { fixture, executor } =
        native_helper_setup(last_unique_id, deps, provider, caller).await?;
    fixture
        .environment
        .set_retry_policies(vec![NamedRetryPolicy {
            name: "native-status".into(),
            priority: 100,
            predicate: Predicate::PropEq {
                property: "status-code".into(),
                value: PredicateValue::Integer(503),
            },
            policy: RetryPolicy::CountBox {
                max_retries: 2,
                inner: Box::new(RetryPolicy::Immediate),
            },
        }]);
    let call = executor
        .standalone_tool(
            &fixture.tools.component,
            TypeId::try_from(2_u32).unwrap(),
            "native-durable-helper",
            "exchange",
            &IdempotencyKey::fresh(),
            ExchangeInput {
                uri: server.url("/retry"),
                body: "retry-body/17/not-empty".into(),
            }
            .into_typed_schema_value()?,
        )
        .await?;
    let result = call.result(&executor).await?;
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("missing retry result");
    };
    let PublicExternalToolResult::Success(result) =
        PublicExternalToolResult::try_from(result).map_err(anyhow::Error::msg)?
    else {
        anyhow::bail!("failed retry result");
    };
    assert_eq!(
        result.result.unwrap().value(),
        &SchemaValue::String(format!(
            "{}|attempt-3|none",
            if exhaust { 503 } else { 200 }
        ))
    );
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|request| request.0 == requests[0].0 && request.1 == "retry-body/17/not-empty"));
    }
    let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    assert_eq!(history.starts_of("http::client::send").len(), 1);
    OplogShape::of(&history).assert_settled();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_native_http_transport_retry_and_exhaustion_preserve_the_request(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (errors, mut failures) = tokio::sync::mpsc::unbounded_channel::<anyhow::Result<()>>();
    let server = RawHttpServer::serve(errors, {
        let attempts = attempts.clone();
        move |mut stream| {
            let attempts = attempts.clone();
            async move {
                let mut request = read_request_headers(&mut stream).await?;
                let body_start = request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                    .ok_or_else(|| anyhow::anyhow!("missing HTTP request head"))? + 4;
                let head = String::from_utf8(request[..body_start].to_vec())?;
                let header = |name: &str| -> anyhow::Result<&str> {
                    head.lines().filter_map(|line| line.split_once(':'))
                        .find(|(key, _)| key.eq_ignore_ascii_case(name))
                        .map(|(_, value)| value.trim())
                        .ok_or_else(|| anyhow::anyhow!("missing header {name}"))
                };
                let length: usize = header("content-length")?.parse()?;
                let remaining = body_start + length - request.len();
                let mut tail = vec![0; remaining];
                stream.read_exact(&mut tail).await?;
                request.extend_from_slice(&tail);
                let exhausted = head.starts_with("POST /exhaust ");
                let attempt = {
                    let mut attempts = attempts.lock().unwrap();
                    attempts.push((exhausted, header("idempotency-key")?.to_string(), request[body_start..].to_vec()));
                    attempts.iter().filter(|request| request.0 == exhausted).count()
                };
                if !exhausted && attempt == 3 {
                    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nrecovered-29").await?;
                }
                // Closing before response headers exercises the real transport error path.
                Ok(())
            }
        }
    }).await?;
    let StandaloneSetup { fixture, executor } =
        native_helper_setup(last_unique_id, deps, provider, caller).await?;
    fixture
        .environment
        .set_retry_policies(vec![NamedRetryPolicy {
            name: "native-transport".into(),
            priority: 100,
            predicate: Predicate::PropEq {
                property: "error-type".into(),
                value: PredicateValue::Text("transient".into()),
            },
            policy: RetryPolicy::CountBox {
                max_retries: 2,
                inner: Box::new(RetryPolicy::Immediate),
            },
        }]);
    for exhausted in [false, true] {
        let call = executor
            .standalone_tool(
                &fixture.tools.component,
                TypeId::try_from(2_u32).unwrap(),
                "native-durable-helper",
                "exchange",
                &IdempotencyKey::fresh(),
                ExchangeInput {
                    uri: format!(
                        "http://127.0.0.1:{}/{}",
                        server.port(),
                        if exhausted { "exhaust" } else { "recover" }
                    ),
                    body: "transport-body/731/not-empty".into(),
                }
                .into_typed_schema_value()?,
            )
            .await?;
        let result = call.result(&executor).await?;
        let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
            anyhow::bail!("missing native transport result");
        };
        let PublicExternalToolResult::Success(result) =
            PublicExternalToolResult::try_from(result).map_err(anyhow::Error::msg)?
        else {
            anyhow::bail!("native transport result trapped instead of returning an HTTP outcome");
        };
        let text = String::from_value(result.result.unwrap().value())?;
        if exhausted {
            assert_eq!(text, "error:ErrorCode::HttpProtocolError");
        } else {
            assert_eq!(text, "200|recovered-29|none");
        }
        let requests = attempts.lock().unwrap();
        let requests: Vec<_> = requests
            .iter()
            .filter(|request| request.0 == exhausted)
            .collect();
        assert_eq!(requests.len(), 3);
        assert!(
            requests.iter().all(|request| request.1 == requests[0].1
                && request.2 == b"transport-body/731/not-empty")
        );
    }
    assert!(failures.try_recv().is_err());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_native_http_body_and_trailers_replay_without_transport(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_http_body_recovery(last_unique_id, deps, provider, caller, false).await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_native_http_partial_body_recovers_with_recorded_request_and_trailers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_http_body_recovery(last_unique_id, deps, provider, caller, true).await
}

async fn native_http_body_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    partial: bool,
) -> anyhow::Result<()> {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let release = CancellationToken::new();
    let handler = post({
        let requests = requests.clone();
        let release = release.clone();
        move |headers: http::HeaderMap, body: Bytes| {
            let requests = requests.clone();
            let release = release.clone();
            async move {
                let first = {
                    let mut requests = requests.lock().unwrap();
                    requests.push((
                        headers["idempotency-key"].clone(),
                        headers.get("range").cloned(),
                        body,
                    ));
                    requests.len() == 1
                };
                let frames = futures::stream::once(async {
                    Ok::<_, std::convert::Infallible>(http_body::Frame::data(Bytes::from_static(
                        b"response-prefix-17/",
                    )))
                })
                .chain(futures::stream::once(async move {
                    if partial && first {
                        release.cancelled().await;
                    }
                    Ok(http_body::Frame::data(Bytes::from_static(
                        b"distinct-suffix-291",
                    )))
                }))
                .chain(futures::stream::once(async {
                    let trailers = http::HeaderMap::from_iter([
                        (
                            http::HeaderName::from_static("x-native-trailer"),
                            http::HeaderValue::from_static("tail-731"),
                        ),
                        (
                            http::header::CONNECTION,
                            http::HeaderValue::from_static("forbidden"),
                        ),
                    ]);
                    Ok(http_body::Frame::trailers(trailers))
                }));
                http::Response::builder()
                    .status(207)
                    .header("trailer", "x-native-trailer, connection")
                    .body(Body::new(http_body_util::StreamBody::new(frames)))
                    .unwrap()
            }
        }
    });
    let server = LocalHttpServer::serve(Router::new().route("/exchange", handler)).await?;
    let StandaloneSetup { fixture, executor } =
        native_helper_setup(last_unique_id, deps, provider, caller).await?;
    let type_id = golem_common::model::type_id::TypeId::try_from(2_u32).unwrap();
    let request_body = "request/17/unequal-payload".repeat(4000);
    let call = executor
        .standalone_tool(
            &fixture.tools.component,
            type_id,
            "native-durable-helper",
            "exchange",
            &IdempotencyKey::fresh(),
            ExchangeInput {
                uri: server.url("/exchange"),
                body: request_body.clone(),
            }
            .into_typed_schema_value()?,
        )
        .await?;
    let mut success =
        (!partial).then(|| executor.gate_next_agent_invocation_success(&call.owned.agent_id));
    let session = call.attach(&executor).await?;
    if let Some(gate) = &mut success {
        within(
            SETTLE_TIMEOUT,
            "the native response body and trailers before invocation completion",
            gate.entered(),
        )
        .await?;
        let stopped = executor
            .signal_simulated_crash(&call.owned.agent_id)
            .await?;
        gate.abort_as_restart();
        stopped.await?;
    } else {
        executor
            .wait_for_oplog(
                &call.owned,
                SETTLE_TIMEOUT,
                "the first delivered native HTTP body chunk",
                |history| {
                    history
                        .starts_of("http::types::response::consume-body-chunk")
                        .iter()
                        .any(|entry| {
                            let call = history.call(entry.oplog_index);
                            !call.ends.is_empty() && !call.deliveries.is_empty()
                        })
                },
            )
            .await?;
    }
    let executor = if partial {
        executor.restart(Teardown::Drop).await?
    } else {
        executor
    };
    release.cancel();
    let result = within(
        SETTLE_TIMEOUT,
        "the native HTTP body after reconstruction",
        call.result(&executor),
    )
    .await??;
    drop(session);
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("missing native HTTP result");
    };
    let PublicExternalToolResult::Success(result) =
        PublicExternalToolResult::try_from(result).map_err(anyhow::Error::msg)?
    else {
        anyhow::bail!("native HTTP exchange failed");
    };
    assert_eq!(
        result.result.unwrap().value(),
        &SchemaValue::String("207|response-prefix-17/distinct-suffix-291|tail-731".into())
    );
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), if partial { 2 } else { 1 });
        assert!(
            requests
                .iter()
                .all(|request| request.0 == requests[0].0 && request.2 == request_body)
        );
        if partial {
            assert_eq!(requests[1].1.as_ref().unwrap(), "bytes=19-");
        }
    }
    assert_eq!(fixture.owner_loads(), 0);
    let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    assert_eq!(history.starts_of("http::client::send").len(), 1);
    OplogShape::of(&history).assert_settled();
    Ok(())
}

/// An agent memory limit below every Wasm module's initial linear memory.
fn agent_memory_limit_below_any_module() -> Option<Arc<dyn ResourceLimits>> {
    Some(Arc::new(SharedResourceLimits(Arc::new(
        AtomicResourceEntry::new_with_all_limits(
            u64::MAX,
            1,
            usize::MAX,
            u64::MAX,
            u64::MAX,
            u64::MAX,
            u64::MAX,
            u64::MAX,
            AtomicResourceEntry::UNLIMITED_CONCURRENT_AGENTS,
            AtomicResourceEntry::UNLIMITED_OPLOG_WRITES_PER_SECOND,
        ),
    ))))
}

/// A host primary carries its binding component only for authority and loads no module, so a
/// binding whose initial linear memory exceeds the agent memory limit refuses only a Wasm
/// primary of the same component.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn binding_memory_over_the_agent_limit_refuses_only_the_wasm_primary(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup {
        mut fixture,
        executor,
    } = native_helper_setup(last_unique_id, deps, provider, caller).await?;
    drop(executor);
    fixture.overrides.resource_limits = agent_memory_limit_below_any_module();
    let executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    let call = executor
        .standalone_tool(
            &fixture.tools.component,
            TypeId::try_from(2_u32).unwrap(),
            "native-durable-helper",
            "touch",
            &IdempotencyKey::fresh(),
            EmptyInput {}.into_typed_schema_value()?,
        )
        .await?;
    let result = within(
        SETTLE_TIMEOUT,
        "the host tool under the agent memory limit",
        call.result(&executor),
    )
    .await??;
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("missing native tool result");
    };
    let result: PublicExternalToolResult = result.try_into().map_err(anyhow::Error::msg)?;
    anyhow::ensure!(
        matches!(result, PublicExternalToolResult::Success(_)),
        "host tool failed under the agent memory limit: {result:?}"
    );
    drop(executor);

    let StandaloneSetup {
        mut fixture,
        executor,
    } = StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    drop(executor);
    fixture.overrides.resource_limits = agent_memory_limit_below_any_module();
    let executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    let call = fixture
        .call(&executor, "wasm-over-the-memory-limit", "value")
        .await?;
    let refused = within(
        SETTLE_TIMEOUT,
        "the Wasm tool under the agent memory limit",
        call.result(&executor),
    )
    .await?;
    let refused = format!("{refused:?}");
    anyhow::ensure!(
        refused.contains("Linear memories require"),
        "the Wasm primary must be refused by the agent memory limit: {refused}"
    );
    Ok(())
}

#[derive(IntoSchema)]
#[schema(rename_all = "kebab-case")]
struct BoundedExchangeInput {
    uri: String,
    max_body_bytes: u64,
}

/// A response body over the native caller's limit ends the read with `HttpResponseBodySize`. The
/// limit is the handler's argument, so recovery reads the recorded chunks up to the same point and
/// gives the same answer without a second request.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_native_http_body_over_the_limit_fails_the_same_way_after_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const CHUNK: usize = 4096;
    const LIMIT: u64 = 6000;
    let requests = Arc::new(AtomicUsize::new(0));
    let handler = get({
        let requests = requests.clone();
        move || {
            let requests = requests.clone();
            async move {
                requests.fetch_add(1, Ordering::SeqCst);
                let frames = futures::stream::iter((0..4u8).map(|chunk| {
                    Ok::<_, std::convert::Infallible>(http_body::Frame::data(Bytes::from(
                        vec![b'a' + chunk; CHUNK],
                    )))
                }));
                http::Response::builder()
                    .status(200)
                    .body(Body::new(http_body_util::StreamBody::new(frames)))
                    .unwrap()
            }
        }
    });
    let server = LocalHttpServer::serve(Router::new().route("/large", handler)).await?;
    let StandaloneSetup { fixture, executor } =
        native_helper_setup(last_unique_id, deps, provider, caller).await?;
    let type_id = golem_common::model::type_id::TypeId::try_from(2_u32).unwrap();
    let call = executor
        .standalone_tool(
            &fixture.tools.component,
            type_id,
            "native-durable-helper",
            "bounded-exchange",
            &IdempotencyKey::fresh(),
            BoundedExchangeInput {
                uri: server.url("/large"),
                max_body_bytes: LIMIT,
            }
            .into_typed_schema_value()?,
        )
        .await?;
    let mut success = executor.gate_next_agent_invocation_success(&call.owned.agent_id);
    let session = call.attach(&executor).await?;
    within(
        SETTLE_TIMEOUT,
        "the oversized native response before invocation completion",
        success.entered(),
    )
    .await?;
    let stopped = executor
        .signal_simulated_crash(&call.owned.agent_id)
        .await?;
    success.abort_as_restart();
    stopped.await?;
    let result = within(
        SETTLE_TIMEOUT,
        "the oversized native response after reconstruction",
        call.result(&executor),
    )
    .await??;
    drop(session);
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("missing native HTTP result");
    };
    let result = PublicExternalToolResult::try_from(result).map_err(anyhow::Error::msg)?;
    let PublicExternalToolResult::Success(result) = result else {
        anyhow::bail!("native bounded exchange failed: {result:?}");
    };
    assert_eq!(
        result.result.unwrap().value(),
        &SchemaValue::String(format!(
            "error:ErrorCode::HttpResponseBodySize(Some({LIMIT}))"
        ))
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.owner_loads(), 0);
    let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    assert_eq!(history.starts_of("http::client::send").len(), 1);
    OplogShape::of(&history).assert_settled();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_native_tool_replays_without_loading_a_primary_component(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup {
        mut fixture,
        executor,
    } = StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let mut deployment = native_deployment_state(
        fixture.context.account_id,
        "ToolStreamingCaller",
        native_streaming_tool_metadata(),
        native_test_tool_metadata(),
    );
    standalone_fixture::configure_standalone_declarations(&mut deployment);
    let tool = ToolName::try_from("native-durable-helper").unwrap();
    let type_id = deployment.registered_tools[&tool].type_id;
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        Some(deployment),
    );
    drop(executor);
    fixture.overrides.configure = Some(Arc::new(|config| {
        config.oplog.default_snapshotting =
            golem_worker_executor::services::golem_config::SnapshotPolicy::EveryNInvocation {
                count: 1,
            };
    }));
    let executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    let call = executor
        .standalone_tool(
            &fixture.tools.component,
            type_id,
            "native-durable-helper",
            "touch",
            &IdempotencyKey::fresh(),
            EmptyInput {}.into_typed_schema_value()?,
        )
        .await?;
    let mut success = executor.gate_next_agent_invocation_success(&call.owned.agent_id);
    let session = call.attach(&executor).await?;
    within(
        SETTLE_TIMEOUT,
        "the native helper result to reach its commit gate",
        success.entered(),
    )
    .await?;
    assert_eq!(executor.native_test_helper_effect_count(), 1);
    assert_eq!(fixture.owner_loads(), 0);
    let original = executor.stored_oplog(&call.owned.agent_id).await;
    let custom_calls = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    assert_eq!(custom_calls.starts_of("test:native::next-nonce").len(), 1);
    assert!(
        !original
            .iter()
            .any(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. }))
    );
    let stopped = executor
        .signal_simulated_crash(&call.owned.agent_id)
        .await?;
    success.abort_as_restart();
    stopped.await?;
    let result = session.result().await?;
    assert_eq!(
        executor.native_test_helper_effect_count(),
        1,
        "reconstruction of the unfinished invocation must not repeat the native effect"
    );
    assert_eq!(fixture.owner_loads(), 0);
    let completed = executor
        .get_invocation(
            &call.owned.agent_id,
            call.owned.environment_id,
            call.invocation_id,
        )
        .await?
        .expect("completed native invocation lookup")
        .expect("completed native invocation exists");
    within(
        SETTLE_TIMEOUT,
        "the native helper to publish its retained terminal",
        async {
            while !executor.stop_worker_if_idle(&call.owned).await.unwrap() {
                tokio::task::yield_now().await;
            }
        },
    )
    .await?;
    executor.retire_unloaded_worker(&call.owned).await?;
    assert!(!executor.worker_is_cached(&call.owned).await);
    let before_read = executor.stored_oplog(&call.owned.agent_id).await;
    let evicted = executor
        .get_invocation(
            &call.owned.agent_id,
            call.owned.environment_id,
            call.invocation_id,
        )
        .await?
        .expect("evicted native invocation lookup")
        .expect("evicted native invocation exists");
    assert_eq!(evicted, completed);
    assert!(!executor.worker_is_loaded(&call.owned).await);
    assert_eq!(
        before_read,
        executor.stored_oplog(&call.owned.agent_id).await
    );
    for error in [
        executor
            .fork_worker(&call.owned, REJECTED_OPERATION_CUT)
            .await
            .unwrap_err(),
        executor
            .auto_update_worker(&call.owned, fixture.tools.component.revision, false)
            .await
            .unwrap_err(),
        executor
            .manual_update_worker(&call.owned, fixture.tools.component.revision, false)
            .await
            .unwrap_err(),
        executor
            .snapshot_assisted_update_worker(&call.owned, fixture.tools.component.revision, false)
            .await
            .unwrap_err(),
        executor
            .revert(
                &call.owned,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: REJECTED_OPERATION_CUT,
                }),
            )
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(
                error.downcast_ref::<WorkerExecutorError>(),
                Some(WorkerExecutorError::NotAnAgent { .. })
            ),
            "administrative operations must reject the standalone owner: {error:#}"
        );
    }
    assert_eq!(
        before_read,
        executor.stored_oplog(&call.owned.agent_id).await
    );
    assert_eq!(executor.native_test_helper_effect_count(), 1);
    assert_eq!(fixture.owner_loads(), 0);
    let executor = executor.restart(Teardown::Drop).await?;
    verify_native_replay_and_cancellation(
        executor,
        fixture,
        type_id,
        NativeReplayEvidence {
            call,
            result,
            completed,
        },
        deps,
    )
    .await
}

async fn verify_native_replay_and_cancellation(
    executor: TestWorkerExecutor,
    fixture: StandaloneFixture,
    type_id: TypeId,
    evidence: NativeReplayEvidence,
    deps: &WorkerExecutorTestDependencies,
) -> anyhow::Result<()> {
    let NativeReplayEvidence {
        call,
        result,
        completed,
    } = evidence;
    let cold = executor
        .get_invocation(
            &call.owned.agent_id,
            call.owned.environment_id,
            call.invocation_id,
        )
        .await?
        .expect("cold native invocation lookup")
        .expect("cold native invocation exists");
    assert_eq!(cold, completed);
    assert!(!executor.worker_is_loaded(&call.owned).await);
    assert_eq!(call.attach(&executor).await?.result().await?, result);
    assert_eq!(
        executor.native_test_helper_effect_count(),
        0,
        "replay must not repeat the native effect"
    );
    assert_eq!(
        fixture.owner_loads(),
        0,
        "Host reconstruction must not fetch a compiled primary component"
    );
    let replayed = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    assert_eq!(
        replayed.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_))),
        1
    );
    assert_eq!(
        replayed.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_))),
        1
    );
    assert!(replayed.snapshot_indexes().is_empty());
    // A host primary loads no module and has no linear memory, so admission charges neither.
    assert_eq!(
        replayed.count_of(|entry| matches!(
            entry,
            PublicOplogEntry::Create(create)
                if create.component_size == 0 && create.initial_total_linear_memory_size == 0
        )),
        1
    );
    OplogShape::of(&replayed).assert_settled();

    let mut pending = executor
        .standalone_tool(
            &fixture.tools.component,
            type_id,
            "native-durable-helper",
            "touch",
            &IdempotencyKey::fresh(),
            EmptyInput {}.into_typed_schema_value()?,
        )
        .await?;
    pending.request.mode = ProtoInvocationMode::Schedule as i32;
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1);
    pending.request.schedule_at = Some(prost_types::Timestamp {
        seconds: due.as_second(),
        nanos: due.subsec_nanosecond(),
    });
    executor
        .invoke_agent_session(pending.request.clone())
        .await?;
    // Only the starter of a standalone invocation may cancel it.
    assert!(
        executor
            .as_requester(golem_worker_executor_test_utils::callers::account(
                fixture.context.account_id,
            ))
            .cancel_invocation(&pending.owned, &pending.invocation_id)
            .await?
    );
    let cancelled = executor
        .get_invocation(
            &pending.owned.agent_id,
            pending.owned.environment_id,
            pending.invocation_id,
        )
        .await?
        .expect("cancelled native invocation lookup")
        .expect("cancelled native invocation exists");
    assert_eq!(cancelled.state, InvocationLifecycleState::Cancelled as i32);
    assert!(
        !executor
            .stored_oplog(&pending.owned.agent_id)
            .await
            .iter()
            .any(|entry| matches!(entry, OplogEntry::AgentInvocationStarted { .. }))
    );
    assert_eq!(executor.native_test_helper_effect_count(), 0);
    assert_eq!(fixture.owner_loads(), 0);
    let executor = executor.restart(Teardown::Drop).await?;
    let restored_cancelled = executor
        .get_invocation(
            &pending.owned.agent_id,
            pending.owned.environment_id,
            pending.invocation_id,
        )
        .await?
        .expect("cold cancelled native invocation lookup")
        .expect("cold cancelled native invocation exists");
    assert_eq!(restored_cancelled, cancelled);
    fixture.release_wakes.cancel();
    let mut retry = pending.request;
    retry.mode = ProtoInvocationMode::Await as i32;
    retry.schedule_at = None;
    let error = executor.invoke_agent_session(retry).await.unwrap_err();
    assert_worker_error!(error, WorkerExecutorError::InvocationCancelled);
    let cancelled_history = executor
        .get_oplog(&pending.owned, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        cancelled_history
            .count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_))),
        0
    );
    OplogRules::of(&cancelled_history).calls_pair_up().check();
    assert_eq!(executor.native_test_helper_effect_count(), 0);
    assert_eq!(fixture.owner_loads(), 0);
    verify_native_retention_after_restart(executor, fixture, call, result, deps).await
}

async fn verify_native_retention_after_restart(
    executor: TestWorkerExecutor,
    fixture: StandaloneFixture,
    call: StandaloneToolCall,
    result: InvocationSessionResult,
    deps: &WorkerExecutorTestDependencies,
) -> anyhow::Result<()> {
    let original_fingerprint = executor.get_worker_metadata(&call.owned).await?.fingerprint;
    let storage = fixture.storage.lock().unwrap().clone().unwrap();
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    storage
        .cancel(&ScheduleId::for_finished_invocation(&call.owned))
        .await?;
    assert!(
        storage
            .get_action(&ScheduleId::for_finished_invocation(&call.owned))
            .await?
            .is_none()
    );

    let mut expired = fixture.overrides.clone();
    expired.configure = Some(Arc::new(|config| {
        config.standalone_tool_invocation_retention = Duration::ZERO;
        config.oplog.default_snapshotting =
            golem_worker_executor::services::golem_config::SnapshotPolicy::EveryNInvocation {
                count: 1,
            };
    }));
    let executor = start_with_overrides(deps, &fixture.context, expired).await?;
    let _ = executor
        .get_invocation(
            &call.owned.agent_id,
            call.owned.environment_id,
            call.invocation_id,
        )
        .await;
    wait_for_retention_deletion(&executor, &call.owned).await?;
    assert!(executor.stored_oplog(&call.owned.agent_id).await.is_empty());
    assert!(!executor.worker_is_loaded(&call.owned).await);
    assert_eq!(executor.native_test_helper_effect_count(), 0);
    assert_eq!(fixture.owner_loads(), 0);
    drop(executor);

    let release_deletion = CancellationToken::new();
    let mut replacement_overrides = fixture.overrides.clone();
    replacement_overrides.wrap_scheduler_storage = Some(Arc::new({
        let release = release_deletion.clone();
        let storage = fixture.storage.clone();
        move |inner| {
            *storage.lock().unwrap() = Some(inner.clone());
            Arc::new(PausedScheduler {
                release: release.clone(),
                invocation_wake: Default::default(),
                acknowledged: Default::default(),
            })
            .wrap_scheduler_storage()(inner)
        }
    }));
    let executor = start_with_overrides(deps, &fixture.context, replacement_overrides).await?;
    let replacement_result = call.result(&executor).await?;
    assert_eq!(replacement_result.result, result.result);
    assert_eq!(replacement_result.agent_id, result.agent_id);
    assert_eq!(replacement_result.idempotency_key, result.idempotency_key);
    let replacement = executor.get_worker_metadata(&call.owned).await?;
    assert_ne!(replacement.fingerprint, original_fingerprint);
    let storage = fixture.storage.lock().unwrap().clone().unwrap();
    let schedule_id = ScheduleId::for_finished_invocation(&call.owned);
    let current_action = serialize(&ScheduledAction::DeleteFinishedInvocation {
        owned_agent_id: call.owned.clone(),
        fingerprint: replacement.fingerprint,
    })
    .map_err(anyhow::Error::msg)?;
    within(
        SETTLE_TIMEOUT,
        "the replacement owner to schedule its retention and become idle",
        async {
            while storage.get_action(&schedule_id).await.unwrap().as_ref() != Some(&current_action)
            {
                tokio::task::yield_now().await;
            }
            while !executor.stop_worker_if_idle(&call.owned).await.unwrap() {
                tokio::task::yield_now().await;
            }
        },
    )
    .await?;
    storage.cancel(&schedule_id).await?;
    let stale_action = serialize(&ScheduledAction::DeleteFinishedInvocation {
        owned_agent_id: call.owned.clone(),
        fingerprint: original_fingerprint,
    })
    .map_err(anyhow::Error::msg)?;
    storage
        .insert(
            schedule_id,
            jiff::Timestamp::now(),
            ShardId::new(0),
            &stale_action,
        )
        .await?;
    assert_eq!(storage.get_action(&schedule_id).await?, Some(stale_action));
    release_deletion.cancel();
    within(
        SETTLE_TIMEOUT,
        "the stale deletion timer to be consumed",
        async {
            while storage.get_action(&schedule_id).await.unwrap().is_some() {
                tokio::task::yield_now().await;
            }
        },
    )
    .await?;
    assert_eq!(
        executor.get_worker_metadata(&call.owned).await?.fingerprint,
        replacement.fingerprint
    );
    assert_eq!(executor.native_test_helper_effect_count(), 1);
    assert_eq!(fixture.owner_loads(), 0);
    Ok(())
}

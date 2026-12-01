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

//! Native external tool admission and secrets, accepted tool output across cancellation and
//! executor loss, and the tool calls of a method after its return.

use super::*;
use test_r::{test, timeout};

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn native_external_tool_scalar_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let NativeOrderHttpServer {
        port: native_order_port,
        server: _native_order_server,
        effects: native_order_requests,
    } = start_native_order_http_server(None).await;
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let provider_path = deps
        .component_directory
        .join(format!("{}.wasm", provider.wasm_name));
    let metadata = extract_component_metadata(&provider_path, false, true).await?;
    let mut deployment =
        rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
            .bound_to("ToolStreamingCaller")
            .build();
    for bindings in deployment.tool_bindings.values_mut() {
        bindings
            .get_mut(&ToolName::try_from("streaming").unwrap())
            .unwrap()
            .filesystem_access = ToolFilesystemAccess::Allowed;
    }
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment.clone()),
    );

    let agent_id = agent_key!("ToolStreamingCaller", "native-external-tool");
    let env = HashMap::from([(
        "NATIVE_ORDER_HTTP_PORT".to_string(),
        native_order_port.to_string(),
    )]);
    let worker_id = executor
        .start_agent_with(&caller_component.id, agent_id.clone(), env, Vec::new())
        .await?;
    executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "record_native_order",
            data_value!("A"),
        )
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let caller = callers::account(context.account_id);
    let key = IdempotencyKey::fresh();
    let input = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(vec![
            golem_common::schema::NamedFieldType {
                name: "value".to_string(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
        ])),
        SchemaValue::Record {
            fields: vec![SchemaValue::String("native-order".to_string())],
        },
    );

    let missing_id = crate::agent::keyed_agent_id(
        caller_component.environment_id,
        &agent_key!("ToolStreamingCaller", "missing-native-owner"),
    );
    executor
        .invoke_external_tool(
            &missing_id.agent_id,
            golem_common::model::AgentFingerprint(uuid::Uuid::new_v4()),
            IdempotencyKey::fresh(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
        .await
        .expect_err("native admission must not create a missing owner");
    assert!(
        executor.get_worker_metadata(&missing_id).await.is_err(),
        "failed native admission created a durable owner"
    );

    let wrong_fingerprint = golem_common::model::AgentFingerprint(uuid::Uuid::new_v4());
    let error = executor
        .invoke_external_tool(
            &worker_id.agent_id,
            wrong_fingerprint,
            IdempotencyKey::fresh(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
        .await
        .expect_err("wrong owner fingerprint must be rejected");
    assert!(error.to_string().contains("fingerprint does not match"));

    let output = executor
        .invoke_external_tool(
            &worker_id.agent_id,
            fingerprint,
            key.clone(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
        .await?;
    let AgentInvocationResult::ExternalTool { result: Ok(result) } = output.result else {
        anyhow::bail!("expected successful scalar external tool result, got {output:?}");
    };
    let Some(SchemaValue::String(scalar)) = result.result.map(|value| value.into_parts().1) else {
        anyhow::bail!("expected string scalar tool result");
    };
    assert_eq!(scalar, "no-stream:native-order");
    assert_eq!(native_order_requests.load(Ordering::SeqCst), 1);

    executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "record_native_order",
            data_value!("B"),
        )
        .await?;
    let order: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/native-tool-order.log"),
        )
        .await?
        .into_typed()?;
    assert_eq!(order, "ATB");

    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        None,
    );
    let cached = executor
        .invoke_external_tool(
            &worker_id.agent_id,
            fingerprint,
            key.clone(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
        .await?;
    let AgentInvocationResult::ExternalTool { result: Ok(result) } = cached.result else {
        anyhow::bail!("expected cached scalar external tool result, got {cached:?}");
    };
    let Some(SchemaValue::String(scalar)) = result.result.map(|value| value.into_parts().1) else {
        anyhow::bail!("expected cached string scalar tool result");
    };
    assert_eq!(scalar, "no-stream:native-order");
    assert_eq!(
        native_order_requests.load(Ordering::SeqCst),
        1,
        "completed replay must not repeat the external HTTP effect"
    );

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;

    // This is intentionally the first ingress after restart: native admission must cold-load an
    // existing owner, and the completed tool effect must replay rather than execute a second time.
    let restarted = executor
        .invoke_external_tool(
            &worker_id.agent_id,
            fingerprint,
            key,
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller,
            None,
        )
        .await?;
    let AgentInvocationResult::ExternalTool { result: Ok(result) } = restarted.result else {
        anyhow::bail!("expected restarted scalar external tool result, got {restarted:?}");
    };
    let Some(SchemaValue::String(scalar)) = result.result.map(|value| value.into_parts().1) else {
        anyhow::bail!("expected restarted string scalar tool result");
    };
    assert_eq!(scalar, "no-stream:native-order");
    assert_eq!(
        native_order_requests.load(Ordering::SeqCst),
        1,
        "completed replay after executor restart must not repeat the external HTTP effect"
    );

    let reconstructed_order: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/native-tool-order.log"),
        )
        .await?
        .into_typed()?;
    assert_eq!(reconstructed_order, "ATB");
    assert_eq!(
        reconstructed_order.matches('T').count(),
        1,
        "completed replay must not duplicate the tool side effect"
    );
    assert_eq!(
        native_order_requests.load(Ordering::SeqCst),
        1,
        "owner reconstruction with the deployment removed must replay the recorded HTTP result instead of running the effect live"
    );

    // Warm the read-only cache: once populated, a cache hit adds no invocation entries.
    let cache_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let before = executor.oplog_max_index(&worker_id).await?;
        let _: String = executor
            .invoke_and_await_agent(
                &caller_component,
                &agent_id,
                "read_owner_file",
                data_value!("/native-tool-order.log"),
            )
            .await?
            .into_typed()?;
        if executor.oplog_max_index(&worker_id).await? == before {
            break;
        }
        anyhow::ensure!(
            std::time::Instant::now() < cache_deadline,
            "read_owner_file did not become cacheable"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let error_input = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(vec![
            golem_common::schema::NamedFieldType {
                name: "value".to_string(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
        ])),
        SchemaValue::Record {
            fields: vec![SchemaValue::String("native-error".to_string())],
        },
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let failed_mutation = executor
        .invoke_external_tool(
            &worker_id.agent_id,
            fingerprint,
            IdempotencyKey::fresh(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            error_input,
            InvocationContextStack::fresh(),
            callers::account(context.account_id),
            None,
        )
        .await?;
    assert!(matches!(
        failed_mutation.result,
        AgentInvocationResult::ExternalTool { result: Err(_) }
    ));

    let before_read = executor.oplog_max_index(&worker_id).await?;
    let final_order: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/native-tool-order.log"),
        )
        .await?
        .into_typed()?;
    assert_eq!(final_order, "ATBE");
    assert!(
        executor.oplog_max_index(&worker_id).await? > before_read,
        "a mutating tool error must invalidate the read-only cache"
    );

    let fresh = executor
        .invoke_external_tool(
            &worker_id.agent_id,
            fingerprint,
            IdempotencyKey::fresh(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input,
            InvocationContextStack::fresh(),
            callers::account(context.account_id),
            None,
        )
        .await?;
    assert!(matches!(
        fresh.result,
        AgentInvocationResult::ExternalTool { result: Ok(_) }
    ));
    assert_eq!(native_order_requests.load(Ordering::SeqCst), 2);

    Ok(())
}

#[test]
#[timeout("2m")]
async fn native_tool_secret_permissions_and_completed_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::agent_secret::{
        AgentSecretId, AgentSecretRevision, CanonicalAgentSecretPath,
    };
    use golem_common::model::oplog::payload::types::SerializableToolError;
    use golem_common::schema::{NamedFieldType, SecretValuePayload};
    use golem_service_base::model::agent_secret::AgentSecret;

    for denied in [false, true] {
        let context = TestContext::new(last_unique_id);
        let environment_state = Arc::new(TestEnvironmentStateService::default());
        let secret_id = AgentSecretId::new();
        let path = vec!["nativeSecret".to_string()];
        environment_state.set_agent_secret(AgentSecret {
            owner: golem_common::model::agent_secret::AgentSecretOwner::Environment,
            destinations: vec![],
            id: secret_id,
            environment_id: context.default_environment_id,
            path: CanonicalAgentSecretPath(path.clone()),
            revision: AgentSecretRevision::INITIAL,
            secret_type: SchemaGraph::anonymous(SchemaType::string()),
            secret_value: Some(SchemaValue::String("not-revealed".to_string())),
        });
        let overrides = TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        };
        let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
        let provider_component = executor
            .component_dep(&context.default_environment_id, provider)
            .store()
            .await?;
        let caller_component = executor
            .component_dep(&context.default_environment_id, caller)
            .update_agent_provision_config("ToolStreamingCaller", |config| {
                if denied {
                    config.initial_permissions.lower_bound.negative.push(
                        golem_common::model::card::parse_polymorphic_permission(
                            "secret(?env) @ * : hold : nativeSecret",
                        )
                        .unwrap(),
                    );
                }
            })
            .store()
            .await?;
        let metadata = extract_component_metadata(
            &deps
                .component_directory
                .join(format!("{}.wasm", provider.wasm_name)),
            false,
            true,
        )
        .await?;
        environment_state.set_tool_deployment(
            context.default_environment_id,
            caller_component.id,
            caller_component.revision,
            Some(
                rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                    .bound_to("ToolStreamingCaller")
                    .build(),
            ),
        );
        let agent = agent_key!("ToolStreamingCaller", "native-secret");
        let worker_id = executor
            .start_agent(&caller_component.id, agent.clone())
            .await?;
        let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
        // This is trusted executor ingress: the reference names a provisioned, versioned secret,
        // rather than accepting a capability supplied as public JSON.
        let secret = SchemaValue::Secret(SecretValuePayload {
            secret_id: secret_id.0,
            config_key: Some(path),
            version: 0,
            resolved_at: jiff::Timestamp::now(),
            category: None,
        });
        for fail in [false, true] {
            let input = TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::record(vec![
                    NamedFieldType {
                        name: "value".to_string(),
                        body: SchemaType::secret(Default::default()),
                        metadata: Default::default(),
                    },
                    NamedFieldType {
                        name: "fail".to_string(),
                        body: SchemaType::bool(),
                        metadata: Default::default(),
                    },
                ])),
                SchemaValue::Record {
                    fields: vec![secret.clone(), SchemaValue::Bool(fail)],
                },
            );
            let output = executor
                .invoke_external_tool(
                    &worker_id.agent_id,
                    fingerprint,
                    IdempotencyKey::fresh(),
                    ToolName::try_from("streaming").unwrap(),
                    vec!["echo-secret".to_string()],
                    input,
                    InvocationContextStack::fresh(),
                    callers::account(context.account_id),
                    None,
                )
                .await;
            if denied {
                assert!(matches!(output, Err(golem_service_base::error::worker_executor::WorkerExecutorError::PermissionDenied { .. })));
                break;
            }
            match output?.result {
                AgentInvocationResult::ExternalTool { result: Ok(result) } if !fail => {
                    assert_eq!(result.result.unwrap().value(), &secret);
                }
                AgentInvocationResult::ExternalTool {
                    result: Err(SerializableToolRpcError::RemoteToolError(error)),
                } if fail => assert!(matches!(
                    error.as_ref(),
                    SerializableToolError::CustomError(_)
                )),
                other => anyhow::bail!(
                    "unexpected secret tool result: {:?}",
                    other.redacted_debug()
                ),
            }
        }
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        if denied {
            assert!(!oplog.iter().any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Start(params)
                    if params.function_name == "golem::entity::invoke"
                        || params.function_name == "golem::tool::internal::response-secret-hold-admission"
            )));
            continue;
        }
        assert_eq!(oplog.iter().filter(|entry| matches!(
        &entry.entry,
        PublicOplogEntry::Start(params)
            if params.function_name == "golem::tool::internal::response-secret-hold-admission"
    )).count(), 2);

        environment_state.set_tool_deployment(
            context.default_environment_id,
            caller_component.id,
            caller_component.revision,
            None,
        );
        drop(executor);
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let after: String = executor
            .invoke_and_await_agent(
                &caller_component,
                &agent,
                "record_native_order",
                data_value!("R"),
            )
            .await?
            .into_typed()?;
        assert_eq!(after, "R");
        let replayed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert_eq!(replayed.iter().filter(|entry| matches!(
        &entry.entry,
        PublicOplogEntry::Start(params)
            if params.function_name == "golem::tool::internal::response-secret-hold-admission"
    )).count(), 2);
        assert_eq!(environment_state.agent_secret_revision_calls(), 0);
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn accepted_unread_tool_output_survives_cancellation_and_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            configure: Some(Arc::new(|config| {
                config.retry.max_attempts = 0;
            })),
            ..Default::default()
        },
    )
    .await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", provider.wasm_name)),
        false,
        true,
    )
    .await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(
            rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                .bound_to("ToolStreamingCaller")
                .build(),
        ),
    );
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    for (acknowledged, crash, markerless_crash, storage_failure) in [
        (true, false, false, false),
        (true, true, false, false),
        (false, false, false, false),
        (false, true, false, false),
        (false, true, true, false),
        (false, false, false, true),
    ] {
        let agent = agent_key!(
            "ToolStreamingCaller",
            format!("accepted-unread-{acknowledged}-{crash}-{markerless_crash}-{storage_failure}")
        );
        let worker = executor
            .start_agent_with(
                &caller_component.id,
                agent.clone(),
                checkpoints.agent_env("CALLER"),
                Vec::new(),
            )
            .await?;
        let loads = executor.instance_load_count(&worker.agent_id);
        let write_start_gate = markerless_crash.then(|| {
            executor.gate_next_replay_access_admission(
                &worker.agent_id,
                "tool-output-writer::write",
                ReplayAdmissionStage::BeforeLiveStart,
            )
        });
        let mut acceptance = (!acknowledged && !storage_failure).then(|| {
            executor.gate_next_replay_access_admission(
                &worker.agent_id,
                "tool-output-writer::write",
                ReplayAdmissionStage::AfterToolOutputAccepted,
            )
        });
        let mut failure_gate = storage_failure.then(|| {
            executor.gate_next_oplog_function_end(
                &worker.agent_id,
                golem_common::model::oplog::host_functions::HostFunctionName::GolemToolOutputWrite,
                true,
            )
        });
        let invocation = executor.invoke_and_await_agent(
            &caller_component,
            &agent,
            "recover_accepted_unread_output",
            data_value!(storage_failure),
        );
        tokio::pin!(invocation);
        let synchronize = async {
            let before = checkpoints.reach("unread-before-cancel").await?;
            wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &before).await?;
            if let Some(mut write_start_gate) = write_start_gate {
                // The checkpoint commit must not incidentally persist the output write.
                tokio::time::timeout(Duration::from_secs(30), write_start_gate.entered()).await?;
                write_start_gate.release();
            }
            if let Some((entered, _)) = failure_gate.as_mut() {
                tokio::time::timeout(Duration::from_secs(30), entered).await??;
                executor
                    .complete_promise(
                        &executor.context.default_environment_id,
                        &executor.promise_id(&worker, before.oplog_index).await?,
                        Vec::new(),
                    )
                    .await?;
                tokio::time::timeout(Duration::from_secs(30), async {
                    loop {
                        executor.commit_oplog(&worker.agent_id).await?;
                        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                        if entries.iter().any(|entry| matches!(&entry.entry,
                            PublicOplogEntry::Log(log) if log.message.contains("pending-output-write-dropped")
                        )) {
                            break Ok::<(), anyhow::Error>(());
                        }
                        tokio::task::yield_now().await;
                    }
                }).await??;
                return Ok(None);
            }
            let accepted = if let Some(acceptance) = acceptance.as_mut() {
                tokio::time::timeout(Duration::from_secs(30), acceptance.entered()).await?;
                None
            } else {
                Some(
                    tokio::time::timeout(Duration::from_secs(30), async {
                        loop {
                            executor.commit_oplog(&worker.agent_id).await?;
                            let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                            if let Some(index) = entries.iter().find_map(|entry| {
                                matches!(&entry.entry, PublicOplogEntry::Log(log)
                            if log.message.contains("accepted-unread-marker"))
                                .then_some(entry.oplog_index)
                            }) {
                                return Ok::<_, anyhow::Error>(index);
                            }
                            tokio::task::yield_now().await;
                        }
                    })
                    .await??,
                )
            };
            if markerless_crash {
                // Acceptance appends the local write but does not commit it to storage.
                executor.commit_oplog(&worker.agent_id).await?;
                let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                let write = entries
                    .iter()
                    .find_map(|entry| match &entry.entry {
                        PublicOplogEntry::Start(start)
                            if start.function_name
                                == "golem::tool::streams::tool-output-writer::write" =>
                        {
                            Some(entry.oplog_index)
                        }
                        _ => None,
                    })
                    .expect("accepted write before markerless crash");
                assert!(entries.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == write)
                }));
                assert!(
                    !entries.iter().any(|entry| match &entry.entry {
                        PublicOplogEntry::CompletionDelivered(marker) =>
                            marker.start_index == write,
                        PublicOplogEntry::CompletionDiscarded(marker) =>
                            marker.start_index == write,
                        _ => false,
                    }),
                    "the first crash must retain an End with no acknowledgment marker"
                );
                executor.simulated_crash(&worker).await?;
            }
            executor
                .complete_promise(
                    &executor.context.default_environment_id,
                    &executor.promise_id(&worker, before.oplog_index).await?,
                    Vec::new(),
                )
                .await?;
            let after = checkpoints.reach("unread-after-cancel").await?;
            wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &after).await?;
            let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let entity_start = entries
                .iter()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start)
                        if start.function_name == "golem::entity::invoke" =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                })
                .expect("tool entity Start");
            let cancelled = entries.iter().find_map(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Cancelled(cancel) if cancel.start_index == entity_start)
                    .then_some(entry.oplog_index)
            }).expect("tool cancellation before unread-output gate");
            assert!(
                accepted.is_none_or(|accepted| accepted < cancelled)
                    && cancelled < after.oplog_index
            );
            if !acknowledged && !markerless_crash {
                assert!(
                    !entries.iter().any(|entry| {
                        matches!(&entry.entry, PublicOplogEntry::Log(log)
                        if log.message.contains("accepted-unread-marker"))
                    }),
                    "the provider must not observe the accepted write acknowledgment"
                );
            }
            let write_start = entries
                .iter()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start)
                        if start.function_name
                            == "golem::tool::streams::tool-output-writer::write" =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                })
                .expect("accepted output has a metadata-only write Start");
            let write_end = entries.iter().find_map(|entry| {
                matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == write_start)
                    .then_some(entry.oplog_index)
            }).expect("accepted output has a successful write End");
            assert!(write_start < write_end && write_end < cancelled);
            assert!(!entries.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Cancelled(cancel) if cancel.start_index == write_start)
            }), "cancelling the acknowledgment must not cancel the accepted write");
            let delivered = entries.iter().filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::CompletionDelivered(marker) if marker.start_index == write_start)
            }).count();
            let discarded = entries.iter().filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::CompletionDiscarded(marker) if marker.start_index == write_start)
            }).count();
            if markerless_crash {
                // After the replay tail, delivery can race the caller's new cancellation.
                assert!(delivered + discarded <= 1);
            } else {
                assert_eq!(
                    (delivered, discarded),
                    if acknowledged { (1, 0) } else { (0, 1) },
                    "the write must retain its exact acknowledgment disposition"
                );
            }
            eprintln!(
                "accepted-unread acknowledged={acknowledged} crash={crash} markerless_crash={markerless_crash}: accepted log {accepted:?}, entity Start {entity_start}, cancellation {cancelled}, unread promise {}",
                after.oplog_index
            );
            if crash {
                let mut regeneration = executor.gate_next_replay_access_admission(
                    &worker.agent_id,
                    "tool-output-writer::write",
                    ReplayAdmissionStage::BeforeScope,
                );
                executor.simulated_crash(&worker).await?;
                tokio::time::timeout(Duration::from_secs(30), regeneration.entered()).await?;
                // The completed entity cancellation must retain output obligations even
                // before the producer claims its historical write.
                if acknowledged {
                    tokio::time::timeout(
                        Duration::from_secs(30),
                        executor.simulated_crash(&worker),
                    )
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!("crash during regeneration did not finish: {error}")
                    })??;
                }
                regeneration.release();
            }
            Ok::<_, anyhow::Error>(Some(executor.promise_id(&worker, after.oplog_index).await?))
        };
        let after = tokio::select! {
            result = invocation.as_mut() => panic!("invocation settled before unread checkpoint: {result:?}"),
            checkpoint = synchronize => checkpoint?,
        };
        // Releasing either gate can settle the invocation before the release returns.
        // Only race invocation completion against reaching the checkpoint, not releasing it.
        if let Some(after) = after {
            executor
                .complete_promise(&executor.context.default_environment_id, &after, Vec::new())
                .await?;
        }
        if let Some((_, release)) = failure_gate {
            release
                .send(())
                .expect("output End receipt remains owned after guest cancellation");
        }
        let result = tokio::time::timeout(Duration::from_secs(30), invocation.as_mut()).await?;
        if storage_failure {
            let error = result.expect_err("failed output persistence must fail the owner");
            assert!(
                format!("{error:?}").contains("injected End append failure"),
                "{error:?}"
            );
            let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let write = entries
                .iter()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start)
                        if start.function_name
                            == "golem::tool::streams::tool-output-writer::write" =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                })
                .expect("failed output write Start");
            assert!(
                !entries.iter().any(|entry| match &entry.entry {
                    PublicOplogEntry::End(end) => end.start_index == write,
                    PublicOplogEntry::Cancelled(cancel) => cancel.start_index == write,
                    PublicOplogEntry::CompletionDelivered(marker) => marker.start_index == write,
                    PublicOplogEntry::CompletionDiscarded(marker) => marker.start_index == write,
                    PublicOplogEntry::Log(log) => log.message.contains("accepted-unread-marker"),
                    _ => false,
                }),
                "failed acceptance must neither acknowledge output nor fabricate a terminal"
            );
            executor.delete_worker(&worker).await?;
            continue;
        }
        let output = result?.into_typed::<Vec<u8>>()?;
        assert_eq!(output, b"marker:");
        let reloaded = executor.instance_load_count(&worker.agent_id);
        if crash {
            assert!(reloaded > loads, "crash must reload the owner instance");
        }
        if markerless_crash {
            assert!(
                reloaded >= loads + 2,
                "both crashes must reconstruct the owner instance"
            );
        }
        eprintln!(
            "accepted-unread acknowledged={acknowledged} crash={crash} markerless_crash={markerless_crash}: bytes {output:?}, instance loads {loads} -> {reloaded}"
        );
        let settled = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_eq!(
            settled
                .iter()
                .filter(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.function_name == "golem::tool::streams::tool-output-writer::write")
                })
                .count(),
            1,
            "reconstruction must not append a second write"
        );
        if !acknowledged && !markerless_crash {
            assert!(
                !settled.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::Log(log)
                    if log.message.contains("accepted-unread-marker"))
                }),
                "reconstruction must not deliver a discarded acknowledgment"
            );
        }
        let starts = settled
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start)
                    if start.function_name == "golem::entity::invoke" =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            starts.len(),
            1,
            "reconstruction must not dispatch another tool invocation"
        );
        assert_eq!(settled.iter().filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Cancelled(cancel) if cancel.start_index == starts[0])
        }).count(), 1, "the tool invocation must have exactly one cancellation terminal");
        let controls = settled
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::ToolAttachmentControl(control) => {
                    Some((entry.oplog_index, control))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            !controls.is_empty(),
            "attachment cancellation must have durable provenance"
        );
        for (position, (index, control)) in controls.iter().enumerate() {
            assert!(
                controls[..position]
                    .iter()
                    .all(|(_, previous)| previous.attachment != control.attachment),
                "reconstruction must not select attachment cancellation twice"
            );
            assert!(
                settled.iter().any(|entry| {
                    entry.oplog_index > *index
                        && matches!(&entry.entry,
                    PublicOplogEntry::Cancelled(cancel) if cancel.start_index == starts[0])
                }),
                "attachment closure must precede entity cancellation"
            );
        }
        assert!(
            !settled.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == starts[0])
            }),
            "a cancelled tool invocation must not also finish successfully"
        );
        executor.delete_worker(&worker).await?;
    }
    drop(checkpoints);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn accepted_uncommitted_tool_output_is_regenerated_after_executor_loss(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = || TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        configure: Some(Arc::new(|config| {
            config.retry.max_attempts = 0;
            config.oplog.max_operations_before_commit = u64::MAX;
            config.suspend.wait_suspend_grace = Duration::from_secs(600);
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", provider.wasm_name)),
        false,
        true,
    )
    .await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(
            rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                .bound_to("ToolStreamingCaller")
                .build(),
        ),
    );
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent = agent_key!("ToolStreamingCaller", "accepted-uncommitted");
    let worker = executor
        .start_agent_with(
            &caller_component.id,
            agent.clone(),
            checkpoints.agent_env("CALLER"),
            Vec::new(),
        )
        .await?;
    let mut write_start = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        "tool-output-writer::write",
        ReplayAdmissionStage::BeforeLiveStart,
    );
    let mut accepted = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        "tool-output-writer::write",
        ReplayAdmissionStage::AfterToolOutputAccepted,
    );
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &caller_component,
            &agent,
            &key,
            "recover_accepted_unread_output",
            data_value!(false),
        )
        .await?;
    let before = checkpoints.reach("unread-before-cancel").await?;
    wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &before).await?;
    let before_promise = executor.promise_id(&worker, before.oplog_index).await?;
    tokio::time::timeout(Duration::from_secs(30), write_start.entered()).await?;
    let committed = executor.stored_oplog(&worker.agent_id).await;
    write_start.release();
    tokio::time::timeout(Duration::from_secs(30), accepted.entered()).await?;
    assert_eq!(
        executor.stored_oplog(&worker.agent_id).await,
        committed,
        "acceptance must leave the output write buffered, not persisted"
    );
    assert!(!committed.iter().any(|entry| matches!(entry,
        golem_common::model::oplog::OplogEntry::Start { function_name, .. }
            if *function_name == golem_common::model::oplog::host_functions::HostFunctionName::GolemToolOutputWrite
    )), "the checkpoint helper must not commit the output write");

    // Restart interrupts can commit the buffered suffix; executor loss must discard it instead.
    drop(executor);
    context.wait_for_shut_down_executors().await?;
    assert_eq!(
        golem_worker_executor_test_utils::agent_oplog_length(deps, &context, &worker).await?,
        committed.len() as u64,
        "teardown must not persist the buffered output write"
    );

    let executor = start_with_overrides(deps, &context, overrides()).await?;
    executor.resume(&worker, true).await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if executor.worker_is_loaded(&worker).await {
                executor.commit_oplog(&worker.agent_id).await?;
                let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                if entries.iter().any(|entry| {
                    matches!(&entry.entry,
                        PublicOplogEntry::Log(log) if log.message.contains("accepted-unread-marker")
                    )
                }) {
                    return Ok::<(), anyhow::Error>(());
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &before_promise,
            Vec::new(),
        )
        .await?;
    let after = checkpoints.reach("unread-after-cancel").await?;
    wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &after).await?;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor.promise_id(&worker, after.oplog_index).await?,
            Vec::new(),
        )
        .await?;
    let output = executor
        .invoke_and_await_agent_with_key(
            &caller_component,
            &agent,
            &key,
            "recover_accepted_unread_output",
            data_value!(false),
        )
        .await?
        .into_typed::<Vec<u8>>()?;
    assert_eq!(output, b"marker:");
    assert!(
        checkpoints.try_next().is_none(),
        "reconstruction must not repeat checkpoint HTTP effects"
    );
    let settled = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let writes = settled
        .iter()
        .filter_map(|entry| {
            matches!(&entry.entry,
                PublicOplogEntry::Start(start)
                    if start.function_name == "golem::tool::streams::tool-output-writer::write"
            )
            .then_some(entry.oplog_index)
        })
        .collect::<Vec<_>>();
    assert_eq!(writes.len(), 1, "only the regenerated write must survive");
    let write = writes[0];
    assert_eq!(
        settled
            .iter()
            .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::End(end) if end.start_index == write
            ))
            .count(),
        1,
        "the regenerated write must finish once"
    );
    assert_eq!(
        settled
            .iter()
            .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::CompletionDelivered(marker) if marker.start_index == write
            ))
            .count(),
        1,
        "the regenerated write acknowledgment must be delivered once"
    );
    assert!(
        !settled.iter().any(|entry| match &entry.entry {
            PublicOplogEntry::Cancelled(cancel) => cancel.start_index == write,
            PublicOplogEntry::CompletionDiscarded(marker) => marker.start_index == write,
            _ => false,
        }),
        "cancellation must not replace the acknowledged write"
    );
    assert_eq!(
        settled
            .iter()
            .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::Log(log) if log.message.contains("accepted-unread-marker")
            ))
            .count(),
        1,
        "the provider must observe the write acknowledgment once"
    );
    executor.delete_worker(&worker).await?;
    drop(checkpoints);
    Ok(())
}

/// The tool calls that background work makes after its method returned run in the method's tool
/// parent, which stays open until the background work drained: the caller gets the result first,
/// then an incapable and a capable tool call complete, both live and after an executor restart
/// that replays the recorded result. Each call starts and ends between the method's
/// `AgentInvocationFinished` and its single `AgentInvocationSettled`. A second executor restart
/// after the settlement replays those calls without making them again.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn tool_calls_after_the_return_settle_between_the_result_and_settled(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = || TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let mut executor = start_with_agent_sockets(deps, &context, overrides()).await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let provider_path = deps
        .component_directory
        .join(format!("{}.wasm", provider.wasm_name));
    let metadata = extract_component_metadata(&provider_path, false, true).await?;
    let mut deployment =
        rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
            .bound_to("ToolStreamingCaller")
            .build();
    for bindings in deployment.tool_bindings.values_mut() {
        for binding in bindings.values_mut() {
            binding.filesystem_access = ToolFilesystemAccess::Allowed;
        }
    }
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let mut promise_checkpoints = PromiseCheckpointServer::start().await?;

    for restart in [false, true] {
        let value = if restart { "replayed" } else { "live" };
        let agent_id = agent_key!(
            "ToolStreamingCaller",
            format!("tool-calls-after-return-{value}")
        );
        let worker_id = executor
            .start_agent_with(
                &caller_component.id,
                agent_id.clone(),
                promise_checkpoints.agent_env("CALLER"),
                Vec::new(),
            )
            .await?;
        let result: String = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            executor.invoke_and_await_agent(
                &caller_component,
                &agent_id,
                "tool_calls_after_return",
                data_value!(value),
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("the result waited for the background tool calls"))??
        .into_typed()?;
        assert_eq!(result, format!("returned({value})"));
        let checkpoint = promise_checkpoints.reach("tool-calls-after-return").await?;

        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let invocation = after_return_invocation(&oplog);
        let finished = after_return_finished(&oplog, &invocation)
            .expect("the result is recorded before the background tool calls");
        assert!(
            after_return_settled(&oplog, &invocation).is_empty(),
            "the method is not settled while its background work waits"
        );
        assert!(
            after_return_tool_starts(&oplog).is_empty(),
            "no tool call starts before the background work continues"
        );

        if restart {
            drop(executor);
            executor = start_with_agent_sockets(deps, &context, overrides()).await?;
        }
        executor
            .complete_promise(
                &worker_id.environment_id,
                &executor
                    .promise_id(&worker_id, checkpoint.oplog_index)
                    .await?,
                Vec::new(),
            )
            .await?;

        let oplog = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            loop {
                let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                if !after_return_settled(&oplog, &invocation).is_empty() {
                    return Ok::<_, anyhow::Error>(oplog);
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("the background tool calls did not settle ({value})"))??;
        let settled = after_return_settled(&oplog, &invocation);
        assert_eq!(
            settled.len(),
            1,
            "the method settles exactly once ({value})"
        );
        let settled = settled[0];
        assert!(settled > finished);
        let tool_starts = after_return_tool_starts(&oplog);
        assert_eq!(
            tool_starts.len(),
            2,
            "the incapable and the capable tool call each start once ({value})"
        );
        for start in tool_starts {
            assert!(
                finished < start && start < settled,
                "the tool call at {start} starts between the result at {finished} and the \
                 settlement at {settled} ({value})"
            );
            let ends = oplog
                .iter()
                .filter(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start)
                })
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>();
            assert!(
                ends.len() == 1 && finished < ends[0] && ends[0] < settled,
                "the tool call at {start} ends once between the result and the settlement: \
                 {ends:?} ({value})"
            );
        }
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
                .count(),
            0,
            "no tool call fails ({value})"
        );
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(
                    &entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(started)
                        if matches!(
                            &started.invocation,
                            PublicAgentInvocation::AgentMethodInvocation(method)
                                if method.method_name.replace('-', "_") == "tool_calls_after_return"
                        )
                ))
                .count(),
            1,
            "the method runs once ({value})"
        );
        assert_eq!(
            executor
                .get_file_contents(&worker_id, "/after-return-capable.bin")
                .await?,
            value.as_bytes()
        );
        assert_eq!(
            executor
                .get_file_contents(&worker_id, "/after-return-incapable.txt")
                .await?,
            format!("no-stream:{value}").as_bytes()
        );

        if restart {
            // A restart after the settlement replays the tool calls that lie between the result
            // and the settlement without making them again.
            let starts = |oplog: &[PublicOplogEntryWithIndex]| {
                oplog
                    .iter()
                    .filter(|entry| matches!(entry.entry, PublicOplogEntry::Start(_)))
                    .map(|entry| entry.oplog_index)
                    .collect::<Vec<_>>()
            };
            drop(executor);
            executor = start_with_agent_sockets(deps, &context, overrides()).await?;
            let probe: String = executor
                .invoke_and_await_agent(&caller_component, &agent_id, "replay_probe", data_value!())
                .await?
                .into_typed()?;
            assert_eq!(probe, "replayed");
            let replayed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            assert_eq!(
                starts(&replayed),
                starts(&oplog),
                "the replay after the settlement makes no durable call again"
            );
            assert_eq!(
                after_return_settled(&replayed, &invocation),
                vec![settled],
                "the replayed method keeps its single settlement"
            );
            assert_eq!(
                executor
                    .get_file_contents(&worker_id, "/after-return-capable.bin")
                    .await?,
                value.as_bytes()
            );
            assert_eq!(
                executor
                    .get_file_contents(&worker_id, "/after-return-incapable.txt")
                    .await?,
                format!("no-stream:{value}").as_bytes()
            );
        }
    }

    drop(promise_checkpoints);
    Ok(())
}

/// The invocation ID of the started `tool_calls_after_return` invocation.
fn after_return_invocation(
    oplog: &[PublicOplogEntryWithIndex],
) -> golem_common::model::InvocationId {
    oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name.replace('-', "_") == "tool_calls_after_return" =>
                {
                    Some(method.invocation_id)
                }
                _ => None,
            },
            _ => None,
        })
        .expect("tool_calls_after_return started")
}

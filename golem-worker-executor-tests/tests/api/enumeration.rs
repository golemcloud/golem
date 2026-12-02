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
use pretty_assertions::assert_eq;
use test_r::{test, timeout};

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn get_workers_from_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id1 = agent_key!("GolemHostApi", "worker-3");
    let worker_id1 = executor
        .start_agent(&component.id, agent_id1.clone())
        .await?;

    let agent_id2 = agent_key!("GolemHostApi", "worker-4");
    let worker_id2 = executor
        .start_agent(&component.id, agent_id2.clone())
        .await?;

    async fn get_check(
        component: &ComponentDto,
        caller_agent_id: &golem_common::model::agent::ParsedAgentKey,
        name_filter: Option<String>,
        expected_count: usize,
        executor: &TestWorkerExecutor,
    ) -> anyhow::Result<()> {
        let agent_type_value = SchemaValue::String("GolemHostApi".to_string());

        let filter_value = SchemaValue::Option {
            inner: name_filter.map(|name| {
                Box::new(SchemaValue::Record {
                    fields: vec![SchemaValue::List {
                        elements: vec![SchemaValue::Record {
                            fields: vec![SchemaValue::List {
                                elements: vec![SchemaValue::Variant(VariantValuePayload {
                                    case: 0,
                                    payload: Some(Box::new(SchemaValue::Record {
                                        fields: vec![
                                            // `string-filter-comparator` is a WIT
                                            // `enum`; `equal` is case 0.
                                            SchemaValue::Enum { case: 0 },
                                            SchemaValue::String(name),
                                        ],
                                    })),
                                })],
                            }],
                        }],
                    }],
                })
            }),
        };

        let params = crate::raw_params(vec![
            agent_type_value,
            filter_value,
            SchemaValue::Bool(true),
        ]);

        let result = executor
            .invoke_and_await_agent(component, caller_agent_id, "get_workers", params)
            .await?;

        let result_value = result
            .into_return_value()
            .ok_or_else(|| anyhow!("expected return value"))?;

        match result_value {
            SchemaValue::List { elements: list } => {
                assert_eq!(list.len(), expected_count);
            }
            _ => {
                panic!("unexpected");
            }
        }
        Ok(())
    }
    get_check(&component, &agent_id1, None, 2, &executor).await?;
    get_check(
        &component,
        &agent_id2,
        Some("GolemHostApi(\"worker-3\")".to_string()),
        1,
        &executor,
    )
    .await?;

    executor.check_oplog_is_queryable(&worker_id1).await?;
    executor.check_oplog_is_queryable(&worker_id2).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn malformed_worker_enumeration_cursor_returns_domain_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::Cursor;
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        GetWorkersMetadataRequest, get_workers_metadata_response,
    };

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let response = executor
        .client
        .clone()
        .get_workers_metadata(GetWorkersMetadataRequest {
            type_id: 1,
            environment_id: Some(context.default_environment_id.into()),
            filter: None,
            cursor: Some(Cursor {
                value: "not-a-valid-cursor".to_string(),
            }),
            count: 1,
            precise: false,
            page_scan: None,
            auth_ctx: Some(executor.auth_ctx().into()),
        })
        .await?
        .into_inner();

    match response.result {
        Some(get_workers_metadata_response::Result::Failure(error)) => {
            let error: WorkerExecutorError = error.try_into().map_err(anyhow::Error::msg)?;
            assert!(matches!(error, WorkerExecutorError::InvalidRequest { .. }));
        }
        other => panic!("expected InvalidRequest domain failure, got {other:?}"),
    }

    Ok(())
}

#[derive(Clone)]
struct CountingWorkerEnumerationService {
    inner: Arc<dyn WorkerEnumerationService>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl WorkerEnumerationService for CountingWorkerEnumerationService {
    async fn get(
        &self,
        environment_id: &EnvironmentId,
        type_id: golem_common::model::type_id::TypeId,
        filter: Option<AgentFilter>,
        cursor: ScanCursor,
        count: u64,
        precise: bool,
        page_scan: Option<golem_common::model::PageScanRequest>,
    ) -> Result<
        golem_worker_executor::services::worker_enumeration::AgentListing,
        WorkerExecutorError,
    > {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner
            .get(
                environment_id,
                type_id,
                filter,
                cursor,
                count,
                precise,
                page_scan,
            )
            .await
    }
}

async fn wait_for_enumeration_before_promise(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    after: OplogIndex,
) -> anyhow::Result<()> {
    loop {
        let oplog = executor.get_oplog(worker_id, after).await?;
        let invocation_start = oplog.iter().find_map(|entry| {
            matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_))
                .then_some(entry.oplog_index)
        });
        if let Some(invocation_start) = invocation_start {
            if oplog.iter().any(|entry| {
                entry.oplog_index > invocation_start
                    && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
            }) {
                return Err(anyhow!(
                    "enumeration invocation finished before reaching the promise wait"
                ));
            }
            let enumeration_start = oplog.iter().find_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start)
                    if entry.oplog_index > invocation_start
                        && start.function_name == "golem::api::get-agents::get-next" =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            });
            if let Some(enumeration_start) = enumeration_start {
                let enumeration_end = oplog.iter().find_map(|entry| match &entry.entry {
                    PublicOplogEntry::End(end) if end.start_index == enumeration_start => {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                });
                if let Some(enumeration_end) = enumeration_end {
                    let promise_start = oplog.iter().find_map(|entry| match &entry.entry {
                        PublicOplogEntry::Start(start)
                            if entry.oplog_index > enumeration_end
                                && start.function_name == "golem::api::get_promise_result" =>
                        {
                            Some(entry.oplog_index)
                        }
                        _ => None,
                    });
                    if let Some(promise_start) = promise_start {
                        let settled = oplog.iter().any(|entry| match &entry.entry {
                            PublicOplogEntry::End(end) => end.start_index == promise_start,
                            PublicOplogEntry::Cancelled(cancelled) => {
                                cancelled.start_index == promise_start
                            }
                            _ => false,
                        });
                        if !settled {
                            return Ok(());
                        }
                    }
                }
            }
        }
        tokio::task::yield_now().await;
    }
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn get_workers_opaque_cursor_replays_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let enumeration_calls = Arc::new(AtomicUsize::new(0));
    let wrap_calls = enumeration_calls.clone();
    let overrides = TestExecutorOverrides {
        wrap_worker_enumeration_service: Some(Arc::new(move |inner| {
            Arc::new(CountingWorkerEnumerationService {
                inner,
                calls: wrap_calls.clone(),
            })
        })),
        ..TestExecutorOverrides::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "opaque-cursor-replay");
    let caller_id = executor.start_agent(&component.id, caller.clone()).await?;

    let mut expected_ids = HashSet::from([caller_id.agent_id.to_string()]);
    for index in 0..50 {
        let target = agent_key!("GolemHostApi", format!("opaque-cursor-target-{index}"));
        let target_id = executor.start_agent(&component.id, target).await?;
        expected_ids.insert(target_id.agent_id.to_string());
    }

    let promise_id_value = executor
        .invoke_and_await_agent(&component, &caller, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected promise id"))?;
    let agent_type_value = SchemaValue::String("GolemHostApi".to_string());
    let params = crate::raw_params(vec![agent_type_value, promise_id_value.clone()]);
    let resumed_params = params.clone();
    let invocation_key = IdempotencyKey::fresh();
    let before_invocation = executor
        .get_oplog(&caller_id, OplogIndex::INITIAL)
        .await?
        .last()
        .map_or(OplogIndex::INITIAL, |entry| entry.oplog_index.next());
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let caller_clone = caller.clone();
    let key_clone = invocation_key.clone();
    let mut pending_invocation =
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            executor_clone
                .invoke_and_await_agent_with_key(
                    &component_clone,
                    &caller_clone,
                    &key_clone,
                    "get_agents_across_promise",
                    params,
                )
                .await
        }));
    tokio::select! {
        biased;
        result = &mut pending_invocation => {
            return Err(anyhow!("enumeration returned before the promise was completed: {:?}", result??));
        }
        checkpoint = wait_for_enumeration_before_promise(&executor, &caller_id, before_invocation) => {
            checkpoint?;
        }
    }
    assert_eq!(enumeration_calls.load(Ordering::SeqCst), 1);
    pending_invocation.abort();
    assert!(
        pending_invocation
            .await
            .expect_err("pending invocation should be cancelled")
            .is_cancelled()
    );

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &promise_id_from_value(&promise_id_value),
            Vec::new(),
        )
        .await?;
    let pages = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &invocation_key,
            "get_agents_across_promise",
            resumed_params,
        )
        .await?
        .into_typed::<Result<Vec<Vec<String>>, String>>()?
        .map_err(anyhow::Error::msg)?;

    assert_eq!(pages.len(), 2);
    assert_eq!(pages[0].len(), 50);
    assert_eq!(pages[1].len(), 1);
    let first_page: HashSet<_> = pages[0].iter().cloned().collect();
    let second_page: HashSet<_> = pages[1].iter().cloned().collect();
    assert!(first_page.is_disjoint(&second_page));
    assert_eq!(
        first_page
            .union(&second_page)
            .cloned()
            .collect::<HashSet<_>>(),
        expected_ids
    );
    assert_eq!(enumeration_calls.load(Ordering::SeqCst), 2);
    executor.check_oplog_is_queryable(&caller_id).await?;

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn get_metadata_from_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id1 = agent_key!("GolemHostApi", "worker-1");
    let worker_id1 = executor
        .start_agent(&component.id, agent_id1.clone())
        .await?;

    let agent_id2 = agent_key!("GolemHostApi", "worker-2");
    let worker_id2 = executor
        .start_agent(&component.id, agent_id2.clone())
        .await?;

    fn get_agent_id_schema_value(agent_id: &OwnedAgentId) -> SchemaValue {
        SchemaValue::Record {
            fields: vec![SchemaValue::Uuid(agent_id.agent_id.as_uuid())],
        }
    }

    async fn get_check(
        component: &ComponentDto,
        caller_agent_id: &golem_common::model::agent::ParsedAgentKey,
        caller_worker_id: &OwnedAgentId,
        other_worker_id: &OwnedAgentId,
        executor: &TestWorkerExecutor,
    ) -> anyhow::Result<()> {
        let agent_id_val1 = get_agent_id_schema_value(caller_worker_id);

        let result = executor
            .invoke_and_await_agent(component, caller_agent_id, "get_self_uri", data_value!())
            .await?;

        let result_value = result
            .into_return_value()
            .ok_or_else(|| anyhow!("expected return value"))?;

        match result_value {
            SchemaValue::Record { fields: values } if !values.is_empty() => {
                let id_val = values.first().unwrap();
                assert_eq!(agent_id_val1, *id_val);
            }
            _ => {
                panic!("unexpected");
            }
        }

        let agent_id_schema_val2 = get_agent_id_schema_value(other_worker_id);

        let params = crate::raw_params(vec![agent_id_schema_val2.clone()]);

        let result = executor
            .invoke_and_await_agent(component, caller_agent_id, "get_worker_metadata", params)
            .await?;

        let result_value = result
            .into_return_value()
            .ok_or_else(|| anyhow!("expected return value"))?;

        match result_value {
            SchemaValue::Option { inner: value } if value.is_some() => {
                let result = *value.unwrap();
                match result {
                    SchemaValue::Record { fields: values } if !values.is_empty() => {
                        let id_val = values.first().unwrap();
                        assert_eq!(agent_id_schema_val2, *id_val);
                    }
                    _ => {
                        panic!("unexpected");
                    }
                }
            }
            _ => {
                panic!("unexpected");
            }
        }
        Ok(())
    }

    get_check(&component, &agent_id1, &worker_id1, &worker_id2, &executor).await?;
    get_check(&component, &agent_id2, &worker_id2, &worker_id1, &executor).await?;

    executor.check_oplog_is_queryable(&worker_id1).await?;
    executor.check_oplog_is_queryable(&worker_id2).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn get_workers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    async fn get_check(
        component: &ComponentDto,
        filter: Option<AgentFilter>,
        expected_count: usize,
        executor: &TestWorkerExecutor,
    ) -> anyhow::Result<Vec<AgentMetadataDto>> {
        let (cursor, values) = executor
            .get_workers_metadata(
                &component.environment_id,
                &golem_common::model::agent::AgentTypeName("Counter".to_string()),
                filter,
                ScanCursor::default(),
                20,
                true,
            )
            .await?;

        assert_eq!(values.len(), expected_count);
        assert!(cursor.is_none());

        Ok(values)
    }

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let workers_count = 10;
    let mut worker_ids = vec![];

    for i in 0..workers_count {
        let agent_id = agent_key!("Counter", format!("test-worker-{i}"));
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;

        worker_ids.push((worker_id, agent_id));
    }

    for (_, agent_id) in worker_ids.clone() {
        executor
            .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
            .await?;

        get_check(
            &component,
            Some(AgentFilter::new_key(
                StringFilterComparator::Equal,
                agent_id.to_string(),
            )),
            1,
            &executor,
        )
        .await?;
    }

    get_check(
        &component,
        Some(AgentFilter::new_key(
            StringFilterComparator::Like,
            "test-worker".to_string(),
        )),
        workers_count,
        &executor,
    )
    .await?;

    get_check(
        &component,
        Some(
            AgentFilter::new_key(StringFilterComparator::Like, "test-worker".to_string())
                .and(
                    AgentFilter::new_status(FilterComparator::Equal, AgentStatus::Idle).or(
                        AgentFilter::new_status(FilterComparator::Equal, AgentStatus::Running),
                    ),
                )
                .and(AgentFilter::new_revision(
                    FilterComparator::Equal,
                    ComponentRevision::INITIAL,
                )),
        ),
        workers_count,
        &executor,
    )
    .await?;

    get_check(
        &component,
        Some(AgentFilter::new_key(StringFilterComparator::Like, "test-worker".to_string()).not()),
        0,
        &executor,
    )
    .await?;

    get_check(&component, None, workers_count, &executor).await?;

    let (cursor1, values1) = executor
        .get_workers_metadata(
            &component.environment_id,
            &golem_common::model::agent::AgentTypeName("Counter".to_string()),
            None,
            ScanCursor::default(),
            (workers_count / 2) as u64,
            true,
        )
        .await?;

    assert!(cursor1.is_some());
    assert!(values1.len() >= workers_count / 2);

    let (cursor2, values2) = executor
        .get_workers_metadata(
            &component.environment_id,
            &golem_common::model::agent::AgentTypeName("Counter".to_string()),
            None,
            cursor1.unwrap(),
            (workers_count - values1.len()) as u64,
            true,
        )
        .await?;

    assert_eq!(values2.len(), workers_count - values1.len());

    if let Some(cursor2) = cursor2 {
        let (_, values3) = executor
            .get_workers_metadata(
                &component.environment_id,
                &golem_common::model::agent::AgentTypeName("Counter".to_string()),
                None,
                cursor2,
                workers_count as u64,
                true,
            )
            .await?;
        assert_eq!(values3.len(), 0);
    }

    for (worker_id, _) in worker_ids {
        executor.delete_worker(&worker_id).await?;
    }

    get_check(&component, None, 0, &executor).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn get_worker_metadata(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("Clock", "get-worker-metadata-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(
                    &component_clone,
                    &agent_id_clone,
                    "sleep",
                    data_value!(2u64),
                )
                .await
        }
        .in_current_span(),
    );

    let metadata1 = executor
        .wait_for_statuses(
            &worker_id,
            &[AgentStatus::Running, AgentStatus::Suspended],
            Duration::from_secs(5),
        )
        .await?;

    fiber.await??;

    let metadata2 = executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert!(
        metadata1.status == AgentStatus::Suspended || // it is sleeping - whether it is suspended or not is the server's decision
        metadata1.status == AgentStatus::Running
    );
    assert_eq!(metadata2.status, AgentStatus::Idle);
    assert_eq!(metadata1.component_revision, ComponentRevision::INITIAL);
    assert_eq!(metadata1.agent_id, worker_id.agent_id);
    assert_eq!(metadata1.created_by, context.account_id);

    let component_file_size = std::fs::metadata(
        executor
            .deps
            .component_directory
            .join("golem_it_host_api_tests_release.wasm"),
    )?
    .len();
    assert_eq!(metadata2.component_size, component_file_size);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let initial_memory = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Create(create) => Some(create.initial_total_linear_memory_size),
            _ => None,
        })
        .expect("the worker must have a Create entry");
    let memory_growth: u64 = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::GrowMemory(growth) => Some(growth.delta),
            _ => None,
        })
        .sum();
    assert!(initial_memory > 0);
    assert_eq!(
        metadata2.total_linear_memory_size,
        initial_memory + memory_growth
    );
    Ok(())
}

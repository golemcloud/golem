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

use crate::Tracing;
use golem_api_grpc::proto::golem::worker::OplogCursor;
use golem_api_grpc::proto::golem::worker::v1::{
    StaleCursor, StaleCursorPastEnd, WorkerExecutionError, stale_cursor, worker_execution_error,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    GetAgentLogRequest, GetOplogEntryRequest, GetOplogRequest, SearchOplogRequest,
    SearchOplogSuccessResponse, get_agent_log_response, get_oplog_entry_response,
    get_oplog_response, search_oplog_response,
};
use golem_common::base_model::worker_filter::StringFilterComparator;
use golem_common::model::agent::{AgentTypeName, ParsedAgentKey};
use golem_common::model::caller::ClaimVisibility;
use golem_common::model::card::parse_polymorphic_permission;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{
    LogLevel, OplogCursor as CommonOplogCursor, OplogEntry, OplogIndex, PublicAgentInvocation,
    PublicOplogEntry, PublicOplogPageEntry,
};
use golem_common::model::{
    AgentFilter, AgentFingerprint, InvocationId, OwnedAgentId, PromiseId, ScanCursor,
};
use golem_common::schema::{FromSchema, SchemaValue, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{GATE_TIMEOUT, TestDsl, poll_until, within};
use golem_worker_executor::model::public_oplog::LOG_PAGE_CURSOR_QUERY;
use golem_worker_executor::services::golem_config::ScanBudget;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, start_with_overrides,
};
use std::collections::BTreeSet;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// Matches only the entries of the last invocation of `oplog_with_a_rare_match_at_the_end`.
const RARE_QUERY: &str = "generate_idempotency";
/// The method of that last invocation.
const KEY_METHOD: &str = "generate_idempotency_keys";
/// The page size of every oplog read and search of these tests.
const PAGE: u64 = 100;
/// A time budget that no scan of these tests reaches.
const NO_TIME_LIMIT: Duration = Duration::from_secs(3600);
/// The most batches a guest search of these tests runs.
const MAX_BATCHES: u64 = 10_000;

/// A budget of `entries` entries per scan and no time limit.
fn entry_budget(entries: u64) -> ScanBudget {
    ScanBudget {
        entries: NonZeroU64::new(entries).unwrap(),
        time: NO_TIME_LIMIT,
    }
}

/// The agent that `oplog_with_a_rare_match_at_the_end` starts.
struct RareMatchOplog {
    component: ComponentDto,
    worker_id: OwnedAgentId,
    last_index: u64,
}

/// The indexes of the `Start` entries from `from` on whose function matches `RARE_QUERY`.
async fn rare_match_indices(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    from: u64,
) -> anyhow::Result<Vec<u64>> {
    Ok(executor
        .get_oplog(worker_id, OplogIndex::from_u64(from))
        .await?
        .into_iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name.contains(RARE_QUERY)))
        .map(|entry| entry.oplog_index.as_u64())
        .collect())
}

fn scan_budget_overrides(budget: ScanBudget) -> TestExecutorOverrides {
    TestExecutorOverrides {
        configure: Some(Arc::new(move |config| {
            config.limits.scan_budget = budget;
        })),
        ..Default::default()
    }
}

async fn start_with_scan_budget(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    budget: ScanBudget,
) -> anyhow::Result<TestWorkerExecutor> {
    start_with_overrides(deps, context, scan_budget_overrides(budget)).await
}

/// Starts an agent with `calls` clock calls in its oplog, each a `Start` and an `End`, followed
/// by one invocation whose entries match `RARE_QUERY`.
async fn oplog_with_a_rare_match_at_the_end(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
    name: &str,
    calls: u64,
) -> anyhow::Result<RareMatchOplog> {
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("GolemHostApi", name.to_string());
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let promise_id = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .expect("create_promise must return an id");
    // The promise is complete before the agent waits for it, so the agent does not suspend.
    executor
        .complete_promise(
            &worker_id.environment_id,
            &PromiseId::from_value(&promise_id).expect("create_promise must return a promise id"),
            vec![1],
        )
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "local_calls_then_await_promise",
            crate::raw_params(vec![SchemaValue::U64(calls), promise_id]),
        )
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, KEY_METHOD, data_value!())
        .await?;
    let last_index = executor.get_oplog_last_index(&worker_id).await?;
    assert!(
        last_index >= 2 * calls,
        "every clock call appends a Start and an End, got {last_index} entries for {calls} calls"
    );
    Ok(RareMatchOplog {
        component,
        worker_id,
        last_index,
    })
}

/// One page of a search for `RARE_QUERY`.
async fn search_page(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    cursor: Option<OplogCursor>,
) -> anyhow::Result<SearchOplogSuccessResponse> {
    let fingerprint = executor.get_worker_metadata(worker_id).await?.fingerprint;
    match search_oplog(executor, worker_id, fingerprint, cursor, RARE_QUERY, PAGE).await? {
        search_oplog_response::Result::Success(page) => Ok(page),
        other => Err(anyhow::anyhow!("the oplog search failed: {other:?}")),
    }
}

fn page_indices(page: &SearchOplogSuccessResponse) -> Vec<u64> {
    page.entries
        .iter()
        .map(
            |entry| match PublicOplogPageEntry::try_from(entry.clone()).unwrap() {
                PublicOplogPageEntry::Included(entry) => entry.oplog_index.as_u64(),
                PublicOplogPageEntry::Omitted(omitted) => omitted.oplog_index.as_u64(),
            },
        )
        .collect()
}

#[test]
#[timeout("15m")]
async fn oplog_search_stops_at_the_entry_budget_and_continues_with_its_cursor(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const BUDGET: u64 = 100_000;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_scan_budget(deps, &context, entry_budget(BUDGET)).await?;
    let RareMatchOplog {
        worker_id,
        last_index,
        ..
    } = oplog_with_a_rare_match_at_the_end(
        &executor,
        &context,
        host_api_tests,
        "scan-budget-entries",
        125_000,
    )
    .await?;
    assert!(
        last_index >= 250_000,
        "the oplog must be longer than two budgets, got {last_index} entries"
    );

    // Each call reads exactly the budget and stops before the match, with an empty page and a
    // cursor to the first entry it did not read.
    let mut cursor = None;
    for call in 1..=2 {
        let page = search_page(&executor, &worker_id, cursor).await?;
        assert_eq!(page_indices(&page), Vec::<u64>::new());
        let next = page
            .next
            .expect("a search that the budget stops returns a cursor");
        assert_eq!(next.next_oplog_index, 1 + call * BUDGET);
        cursor = Some(next);
    }

    // The third call continues where the second stopped, reads the rest and finds the match.
    let page = search_page(&executor, &worker_id, cursor).await?;
    assert_eq!(page.next, None);
    let found = page_indices(&page);
    let expected = rare_match_indices(&executor, &worker_id, 2 * BUDGET + 1).await?;
    assert_eq!(
        expected.len(),
        2,
        "the rest of the oplog holds two key generation calls: {expected:?}"
    );
    assert!(
        expected.iter().all(|index| found.contains(index)),
        "the search found {found:?}, which lacks the key generation calls {expected:?}"
    );
    Ok(())
}

#[test]
#[timeout("10m")]
async fn oplog_search_stops_at_the_time_budget_and_continues_with_its_cursor(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_scan_budget(
        deps,
        &context,
        ScanBudget {
            entries: NonZeroU64::MAX,
            time: Duration::from_millis(1),
        },
    )
    .await?;
    let RareMatchOplog {
        worker_id,
        last_index,
        ..
    } = oplog_with_a_rare_match_at_the_end(
        &executor,
        &context,
        host_api_tests,
        "scan-budget-time",
        10_000,
    )
    .await?;

    // The entry budget is unlimited, so only the time stops the first call, long before the end.
    let first = search_page(&executor, &worker_id, None).await?;
    assert_eq!(page_indices(&first), Vec::<u64>::new());
    let next = first
        .next
        .expect("a search that the time budget stops returns a cursor");
    assert!(
        next.next_oplog_index < last_index / 2,
        "the first call read up to {} of {last_index} entries",
        next.next_oplog_index
    );

    // Every call reads at least one chunk, so following the cursors reaches the match.
    let mut cursor = Some(next);
    let mut found = Vec::new();
    let mut calls = 1;
    while let Some(current) = cursor {
        let page = search_page(&executor, &worker_id, Some(current.clone())).await?;
        if let Some(next) = &page.next {
            assert!(
                next.next_oplog_index > current.next_oplog_index,
                "a call read no chunk: {current:?} -> {next:?}"
            );
        }
        found.extend(page_indices(&page));
        cursor = page.next;
        calls += 1;
    }
    assert!(
        calls > 2,
        "the time budget stopped only the first call of {calls}"
    );
    assert!(
        found.len() >= 2 && found.iter().all(|index| *index > last_index - 100),
        "the search found {found:?} in an oplog that ends at {last_index}"
    );
    Ok(())
}

/// Each batch of a guest search appends entries to the oplog of the guest. A search of its own
/// oplog that read up to the current end on every batch would never reach it with a budget of one
/// entry, because the oplog grows faster than the search reads it.
#[test]
#[timeout("10m")]
async fn a_guest_search_of_its_own_oplog_ends_with_a_budget_of_one_entry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const NAME: &str = "scan-budget-own-search";
    let budget = entry_budget(1);
    let context = TestContext::new(last_unique_id);
    let executor = start_with_scan_budget(deps, &context, budget).await?;
    let RareMatchOplog {
        component,
        worker_id,
        last_index,
    } = oplog_with_a_rare_match_at_the_end(&executor, &context, host_api_tests, NAME, 100).await?;
    assert!(
        last_index > 128,
        "the oplog must hold more entries than it buffers before it commits, so the search sees \
         its own batches; got {last_index}"
    );

    let search_to_end = async |executor: &TestWorkerExecutor| -> anyhow::Result<u64> {
        let batches = executor
            .invoke_and_await_agent(
                &component,
                &agent_key!("GolemHostApi", NAME.to_string()),
                "search_own_oplog_to_end",
                data_value!("message:__missing__", MAX_BATCHES),
            )
            .await?
            .into_typed::<Result<u64, String>>()?
            .map_err(anyhow::Error::msg)?;
        Ok(batches)
    };

    // A budget of one entry reads one entry per batch, so the search ends after about one batch
    // for each entry that the oplog had when the search started.
    let batches = search_to_end(&executor).await?;
    assert!(
        batches >= last_index,
        "the search ended after {batches} batches in an oplog of {last_index} entries"
    );

    // After a restart, the agent replays the first search from its oplog, then searches again.
    let executor = executor.restart(Teardown::Shutdown).await?;
    let replayed_last_index = executor.get_oplog_last_index(&worker_id).await?;
    let batches = search_to_end(&executor).await?;
    assert!(
        batches >= replayed_last_index,
        "the search after the restart ended after {batches} batches in an oplog of {replayed_last_index} entries"
    );
    Ok(())
}

/// A guest search that the executor reconstructs from the oplog keeps the end that its first batch
/// fixed, so it continues live without reading the entries that were added after that batch.
#[test]
#[timeout("10m")]
async fn a_reconstructed_guest_search_keeps_the_end_of_its_first_batch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_scan_budget(deps, &context, entry_budget(1)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent = agent_key!("GolemHostApi", "scan-budget-kept-search");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;

    // The first batch reads one entry and fixes the end of the search.
    executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "open_kept_oplog_search",
            data_value!(RARE_QUERY),
        )
        .await?
        .into_typed::<Result<(), String>>()?
        .map_err(anyhow::Error::msg)?;
    let end_of_first_batch = executor.get_oplog_last_index(&worker_id).await?;

    // After a restart, the agent replays the first batch and adds entries that match the query.
    let executor = executor
        .restart_with(
            Teardown::Shutdown,
            scan_budget_overrides(ScanBudget::default()),
        )
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent, KEY_METHOD, data_value!())
        .await?;
    let added = rare_match_indices(&executor, &worker_id, end_of_first_batch + 1).await?;
    assert!(
        !added.is_empty(),
        "the agent added no matching entry after {end_of_first_batch}"
    );

    // The reconstructed search continues live and ends at the end of its first batch.
    let found = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "continue_kept_oplog_search",
            data_value!(MAX_BATCHES),
        )
        .await?
        .into_typed::<Result<Vec<u64>, String>>()?
        .map_err(anyhow::Error::msg)?;
    assert!(
        found.iter().all(|index| *index <= end_of_first_batch),
        "the search found {found:?} after the end {end_of_first_batch} of its first batch, where the agent added {added:?}"
    );
    Ok(())
}

#[test]
#[timeout("5m")]
async fn agent_list_with_an_unbounded_count_stops_at_the_scan_budget(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const BUDGET: u64 = 5;
    const AGENTS: u64 = 12;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_scan_budget(deps, &context, entry_budget(BUDGET)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let mut expected = BTreeSet::new();
    for i in 0..AGENTS {
        let name = if i == 3 || i == 9 {
            format!("scan-budget-match-{i}")
        } else {
            format!("scan-budget-other-{i}")
        };
        let worker_id = executor
            .start_agent(&component.id, agent_key!("GolemHostApi", name.clone()))
            .await?;
        if name.contains("match") {
            expected.insert(worker_id.agent_id);
        }
    }
    let filter = AgentFilter::new_key(StringFilterComparator::Like, "scan-budget-match".into());
    let agent_type = AgentTypeName("GolemHostApi".to_string());

    let (first_cursor, first_agents) = executor
        .get_workers_metadata(
            &component.environment_id,
            &agent_type,
            Some(filter.clone()),
            ScanCursor::default(),
            i64::MAX as u64,
            false,
        )
        .await?;
    let mut cursor = first_cursor.expect("a listing that the scan budget stops returns a cursor");
    let mut found = first_agents
        .into_iter()
        .map(|agent| agent.agent_id)
        .collect::<BTreeSet<_>>();
    let mut calls = 1;
    loop {
        let (next, agents) = executor
            .get_workers_metadata(
                &component.environment_id,
                &agent_type,
                Some(filter.clone()),
                cursor,
                i64::MAX as u64,
                false,
            )
            .await?;
        calls += 1;
        found.extend(agents.into_iter().map(|agent| agent.agent_id));
        match next {
            Some(next) => cursor = next,
            None => break,
        }
    }
    assert_eq!(found, expected, "the listing finds every matching agent");
    assert!(
        calls >= AGENTS.div_ceil(BUDGET),
        "{calls} calls listed {AGENTS} agents with a budget of {BUDGET}"
    );
    Ok(())
}

/// A page of the oplog of the incarnation of `worker_id` that `fingerprint` names.
async fn get_oplog(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
    cursor: Option<OplogCursor>,
    count: u64,
) -> anyhow::Result<get_oplog_response::Result> {
    executor
        .client
        .clone()
        .get_oplog(GetOplogRequest {
            agent_id: Some(worker_id.agent_id.into()),
            environment_id: Some(worker_id.environment_id.into()),
            from_oplog_index: Some(1),
            cursor,
            count,
            auth_ctx: Some(executor.auth_ctx().into()),
            claims: ClaimVisibility::Hidden.to_protobuf(),
            to_oplog_index: None,
            scan_allowance: None,
            expected_fingerprint: Some(fingerprint.0.into()),
        })
        .await?
        .into_inner()
        .result
        .ok_or_else(|| anyhow::anyhow!("the oplog read has no result"))
}

/// A page of a search of the oplog of the incarnation of `worker_id` that `fingerprint` names.
async fn search_oplog(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
    cursor: Option<OplogCursor>,
    query: &str,
    count: u64,
) -> anyhow::Result<search_oplog_response::Result> {
    executor
        .client
        .clone()
        .search_oplog(SearchOplogRequest {
            agent_id: Some(worker_id.agent_id.into()),
            environment_id: Some(worker_id.environment_id.into()),
            cursor,
            count,
            query: query.to_string(),
            auth_ctx: Some(executor.auth_ctx().into()),
            claims: ClaimVisibility::Hidden.to_protobuf(),
            expected_fingerprint: Some(fingerprint.0.into()),
        })
        .await?
        .into_inner()
        .result
        .ok_or_else(|| anyhow::anyhow!("the oplog search has no result"))
}

/// A page of the recorded output of the incarnation of `worker_id` that `fingerprint` names.
async fn get_agent_log(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
    cursor: Option<OplogCursor>,
) -> anyhow::Result<get_agent_log_response::Result> {
    executor
        .client
        .clone()
        .get_agent_log(GetAgentLogRequest {
            agent_id: Some(worker_id.agent_id.into()),
            environment_id: Some(worker_id.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            cursor,
            count: PAGE,
            expected_fingerprint: Some(fingerprint.0.into()),
        })
        .await?
        .into_inner()
        .result
        .ok_or_else(|| anyhow::anyhow!("the agent log read has no result"))
}

/// The reason of a stale cursor failure for `worker_id` and the cursor index `next`.
fn stale_reason(
    failure: &WorkerExecutionError,
    worker_id: &OwnedAgentId,
    next: u64,
) -> Option<stale_cursor::Reason> {
    match &failure.error {
        Some(worker_execution_error::Error::StaleCursor(StaleCursor {
            agent_id: Some(agent_id),
            next_oplog_index,
            reason,
        })) if *agent_id == worker_id.agent_id.into() && *next_oplog_index == next => *reason,
        _ => None,
    }
}

#[test]
#[timeout("4m")]
async fn a_cursor_past_the_end_of_the_oplog_is_refused_as_stale(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        host_api_tests,
        Default::default(),
    )
    .await?;
    let worker_id = executor
        .start_agent(&component.id, agent_key!("GolemHostApi", "stale-cursor"))
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let last_index = executor.get_oplog_last_index(&worker_id).await?;
    let cursor_at = |next_oplog_index, query| OplogCursor {
        next_oplog_index,
        current_component_revision: 0,
        query_hash: CommonOplogCursor::query_hash(fingerprint, query),
    };
    // Far past the end, so a late entry of the new agent cannot make the cursor valid.
    let past_end = last_index + 1000;
    let is_past_end = |failure: &WorkerExecutionError| {
        matches!(
            stale_reason(failure, &worker_id, past_end),
            Some(stale_cursor::Reason::PastEnd(StaleCursorPastEnd { last_oplog_index }))
                if (last_index..past_end).contains(&last_oplog_index)
        )
    };

    // A cursor at the last entry is valid and reads from there.
    let at_last = get_oplog(
        &executor,
        &worker_id,
        fingerprint,
        Some(cursor_at(last_index, None)),
        PAGE,
    )
    .await?;
    let get_oplog_response::Result::Success(page) = at_last else {
        panic!("a cursor at the last entry must be accepted, got {at_last:?}");
    };
    assert!(
        !page.entries.is_empty(),
        "a cursor at the last entry reads that entry"
    );

    // A cursor past it did not come from a page of this oplog, for get and for search.
    let got = get_oplog(
        &executor,
        &worker_id,
        fingerprint,
        Some(cursor_at(past_end, None)),
        PAGE,
    )
    .await?;
    assert!(
        matches!(&got, get_oplog_response::Result::Failure(failure) if is_past_end(failure)),
        "expected a stale cursor past the end, got {got:?}"
    );
    let searched = search_oplog(
        &executor,
        &worker_id,
        fingerprint,
        Some(cursor_at(past_end, Some(RARE_QUERY))),
        RARE_QUERY,
        PAGE,
    )
    .await?;
    assert!(
        matches!(&searched, search_oplog_response::Result::Failure(failure) if is_past_end(failure)),
        "expected a stale cursor past the end, got {searched:?}"
    );
    Ok(())
}

/// No search has the query of the recorded-output cursors, so no search hands out a cursor that a
/// recorded-output read accepts.
#[test]
#[timeout("4m")]
async fn no_search_has_the_query_of_the_recorded_output_cursors(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        host_api_tests,
        Default::default(),
    )
    .await?;
    let worker_id = executor
        .start_agent(
            &component.id,
            agent_key!("GolemHostApi", "log-cursor-query"),
        )
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;

    let searched = search_oplog(
        &executor,
        &worker_id,
        fingerprint,
        None,
        LOG_PAGE_CURSOR_QUERY,
        1,
    )
    .await?;
    assert!(
        matches!(&searched, search_oplog_response::Result::Failure(_)),
        "a search with the query of the recorded-output cursors must be refused, got {searched:?}"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn a_cursor_of_another_query_is_refused_as_stale(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        host_api_tests,
        Default::default(),
    )
    .await?;
    let agent_id = agent_key!("GolemHostApi", "query-cursor");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    executor
        .invoke_and_await_agent(&component, &agent_id, KEY_METHOD, data_value!())
        .await?;

    // The query matches more than one entry, so a page of one match hands out a cursor.
    let search_cursor =
        match search_oplog(&executor, &worker_id, fingerprint, None, RARE_QUERY, 1).await? {
            search_oplog_response::Result::Success(page) => page
                .next
                .expect("a page of the first of several matches has a cursor"),
            other => panic!("the first search page failed: {other:?}"),
        };
    let get_cursor = match get_oplog(&executor, &worker_id, fingerprint, None, 1).await? {
        get_oplog_response::Result::Success(page) => {
            page.next.expect("a page of the first entry has a cursor")
        }
        other => panic!("the first oplog page failed: {other:?}"),
    };

    // The same query continues the search.
    let same = search_oplog(
        &executor,
        &worker_id,
        fingerprint,
        Some(search_cursor.clone()),
        RARE_QUERY,
        PAGE,
    )
    .await?;
    let search_oplog_response::Result::Success(page) = &same else {
        panic!("the same query must continue its cursor, got {same:?}");
    };
    assert!(
        !page.entries.is_empty(),
        "the continued search finds the next match"
    );

    // Another query, a read without a query, and a search of a cursor without a query refuse it.
    let is_query_mismatch = |failure: &WorkerExecutionError, cursor: &OplogCursor| {
        matches!(
            stale_reason(failure, &worker_id, cursor.next_oplog_index),
            Some(stale_cursor::Reason::QueryMismatch(_))
        )
    };
    let other_query = search_oplog(
        &executor,
        &worker_id,
        fingerprint,
        Some(search_cursor.clone()),
        KEY_METHOD,
        PAGE,
    )
    .await?;
    assert!(
        matches!(&other_query, search_oplog_response::Result::Failure(failure) if is_query_mismatch(failure, &search_cursor)),
        "a search of another query must refuse the cursor, got {other_query:?}"
    );
    let get = get_oplog(
        &executor,
        &worker_id,
        fingerprint,
        Some(search_cursor.clone()),
        PAGE,
    )
    .await?;
    assert!(
        matches!(&get, get_oplog_response::Result::Failure(failure) if is_query_mismatch(failure, &search_cursor)),
        "a read without a query must refuse the cursor of a search, got {get:?}"
    );
    let search_of_get = search_oplog(
        &executor,
        &worker_id,
        fingerprint,
        Some(get_cursor.clone()),
        RARE_QUERY,
        PAGE,
    )
    .await?;
    assert!(
        matches!(&search_of_get, search_oplog_response::Result::Failure(failure) if is_query_mismatch(failure, &get_cursor)),
        "a search must refuse the cursor of a read without a query, got {search_of_get:?}"
    );

    // A cursor names the incarnation of the agent, so the executor checks it after it resolves the
    // agent. For an agent that was never created, the read fails as not found, with a cursor of
    // the same query and with a cursor of another query.
    let missing_id = crate::agent::keyed_agent_id(
        worker_id.environment_id,
        &agent_key!("GolemHostApi", "never-created"),
    );
    let missing_same_query = search_oplog(
        &executor,
        &missing_id,
        AgentFingerprint::new(),
        Some(search_cursor.clone()),
        RARE_QUERY,
        PAGE,
    )
    .await?;
    assert!(
        matches!(&missing_same_query, search_oplog_response::Result::Failure(failure)
            if is_agent_not_found(failure)),
        "a search of a missing agent must fail as not found, got {missing_same_query:?}"
    );
    let missing_other_query = search_oplog(
        &executor,
        &missing_id,
        AgentFingerprint::new(),
        Some(search_cursor.clone()),
        KEY_METHOD,
        PAGE,
    )
    .await?;
    assert!(
        matches!(&missing_other_query, search_oplog_response::Result::Failure(failure)
            if is_agent_not_found(failure)),
        "a search of a missing agent with the cursor of another query must fail as not found, got {missing_other_query:?}"
    );
    let missing_get = get_oplog(
        &executor,
        &missing_id,
        AgentFingerprint::new(),
        Some(search_cursor.clone()),
        PAGE,
    )
    .await?;
    assert!(
        matches!(&missing_get, get_oplog_response::Result::Failure(failure)
            if is_agent_not_found(failure)),
        "a read of a missing agent with the cursor of a search must fail as not found, got {missing_get:?}"
    );

    // Each read refuses the cursor of its own query of another incarnation of the agent: the
    // agent was deleted and created again under the same ID after the cursor was handed out.
    let old = AgentFingerprint::new();
    let of_old = |cursor: &OplogCursor, query| OplogCursor {
        query_hash: CommonOplogCursor::query_hash(old, query),
        ..cursor.clone()
    };
    let old_get_cursor = of_old(&get_cursor, None);
    let get_of_old = get_oplog(
        &executor,
        &worker_id,
        fingerprint,
        Some(old_get_cursor.clone()),
        PAGE,
    )
    .await?;
    assert!(
        matches!(&get_of_old, get_oplog_response::Result::Failure(failure) if is_query_mismatch(failure, &old_get_cursor)),
        "a read must refuse the cursor of another incarnation, got {get_of_old:?}"
    );
    let old_search_cursor = of_old(&search_cursor, Some(RARE_QUERY));
    let search_of_old = search_oplog(
        &executor,
        &worker_id,
        fingerprint,
        Some(old_search_cursor.clone()),
        RARE_QUERY,
        PAGE,
    )
    .await?;
    assert!(
        matches!(&search_of_old, search_oplog_response::Result::Failure(failure) if is_query_mismatch(failure, &old_search_cursor)),
        "a search must refuse the cursor of another incarnation, got {search_of_old:?}"
    );

    // A recorded-output read and the reads above refuse the cursors of each other.
    let log_cursor = OplogCursor {
        next_oplog_index: 1,
        current_component_revision: 0,
        query_hash: CommonOplogCursor::query_hash(fingerprint, Some(LOG_PAGE_CURSOR_QUERY)),
    };
    let log = get_agent_log(&executor, &worker_id, fingerprint, Some(log_cursor.clone())).await?;
    assert!(
        matches!(&log, get_agent_log_response::Result::Success(_)),
        "a recorded-output read must continue its own cursor, got {log:?}"
    );
    let old_log_cursor = of_old(&log_cursor, Some(LOG_PAGE_CURSOR_QUERY));
    let log_of_old = get_agent_log(
        &executor,
        &worker_id,
        fingerprint,
        Some(old_log_cursor.clone()),
    )
    .await?;
    assert!(
        matches!(&log_of_old, get_agent_log_response::Result::Failure(failure) if is_query_mismatch(failure, &old_log_cursor)),
        "a recorded-output read must refuse the cursor of another incarnation, got {log_of_old:?}"
    );
    for cursor in [&search_cursor, &get_cursor] {
        let log = get_agent_log(&executor, &worker_id, fingerprint, Some(cursor.clone())).await?;
        assert!(
            matches!(&log, get_agent_log_response::Result::Failure(failure) if is_query_mismatch(failure, cursor)),
            "a recorded-output read must refuse the cursor {cursor:?}, got {log:?}"
        );
    }
    let get_of_log = get_oplog(
        &executor,
        &worker_id,
        fingerprint,
        Some(log_cursor.clone()),
        PAGE,
    )
    .await?;
    assert!(
        matches!(&get_of_log, get_oplog_response::Result::Failure(failure) if is_query_mismatch(failure, &log_cursor)),
        "a read must refuse the cursor of a recorded-output read, got {get_of_log:?}"
    );
    let search_of_log = search_oplog(
        &executor,
        &worker_id,
        fingerprint,
        Some(log_cursor.clone()),
        RARE_QUERY,
        PAGE,
    )
    .await?;
    assert!(
        matches!(&search_of_log, search_oplog_response::Result::Failure(failure) if is_query_mismatch(failure, &log_cursor)),
        "a search must refuse the cursor of a recorded-output read, got {search_of_log:?}"
    );
    Ok(())
}

/// Whether a failed oplog read reports that the agent is not found.
fn is_agent_not_found(failure: &WorkerExecutionError) -> bool {
    matches!(
        failure.error,
        Some(worker_execution_error::Error::AgentNotFound(_))
    )
}

/// A range read of the first entry of the incarnation of `worker_id` that `fingerprint` names.
async fn get_oplog_range(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
) -> anyhow::Result<get_oplog_response::Result> {
    executor
        .client
        .clone()
        .get_oplog(GetOplogRequest {
            agent_id: Some(worker_id.agent_id.into()),
            environment_id: Some(worker_id.environment_id.into()),
            from_oplog_index: Some(1),
            cursor: None,
            count: PAGE,
            auth_ctx: Some(executor.auth_ctx().into()),
            claims: ClaimVisibility::Hidden.to_protobuf(),
            to_oplog_index: Some(1),
            scan_allowance: None,
            expected_fingerprint: Some(fingerprint.0.into()),
        })
        .await?
        .into_inner()
        .result
        .ok_or_else(|| anyhow::anyhow!("the oplog range read has no result"))
}

/// The first frame after the `scan` frame of a read of the first oplog entry of the incarnation
/// of `worker_id` that `fingerprint` names: a chunk of the entry, or the failure of the read.
async fn get_oplog_entry(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
) -> anyhow::Result<get_oplog_entry_response::Result> {
    let mut frames = executor
        .client
        .clone()
        .get_oplog_entry(GetOplogEntryRequest {
            agent_id: Some(worker_id.agent_id.into()),
            environment_id: Some(worker_id.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            oplog_index: 1,
            component_revision: None,
            claims: ClaimVisibility::Hidden.to_protobuf(),
            expected_fingerprint: Some(fingerprint.0.into()),
            revision_scan: None,
            scan_allowance: None,
        })
        .await?
        .into_inner();
    while let Some(frame) = frames.message().await? {
        match frame.result {
            Some(get_oplog_entry_response::Result::Scan(_)) => continue,
            result => {
                return result
                    .ok_or_else(|| anyhow::anyhow!("the oplog entry read has an empty frame"));
            }
        }
    }
    Err(anyhow::anyhow!("the oplog entry read has no result"))
}

/// An oplog read names the incarnation that its caller authorized. When the agent was deleted
/// and created again under the same ID, the read of the earlier incarnation is not found, and
/// does not read the entries of the new one.
#[test]
#[timeout("4m")]
async fn an_oplog_read_of_another_incarnation_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        host_api_tests,
        Default::default(),
    )
    .await?;
    let worker_id = executor
        .start_agent(
            &component.id,
            agent_key!("GolemHostApi", "oplog-incarnation"),
        )
        .await?;
    let current = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    // The incarnation that a caller authorized before the agent was deleted and created again.
    let replaced = AgentFingerprint::new();

    let page = get_oplog(&executor, &worker_id, current, None, PAGE).await?;
    assert!(
        matches!(&page, get_oplog_response::Result::Success(_)),
        "a page read of the current incarnation must succeed, got {page:?}"
    );
    let page = get_oplog(&executor, &worker_id, replaced, None, PAGE).await?;
    assert!(
        matches!(&page, get_oplog_response::Result::Failure(failure) if is_agent_not_found(failure)),
        "a page read of another incarnation must fail as not found, got {page:?}"
    );

    let range = get_oplog_range(&executor, &worker_id, current).await?;
    assert!(
        matches!(&range, get_oplog_response::Result::Success(_)),
        "a range read of the current incarnation must succeed, got {range:?}"
    );
    let range = get_oplog_range(&executor, &worker_id, replaced).await?;
    assert!(
        matches!(&range, get_oplog_response::Result::Failure(failure) if is_agent_not_found(failure)),
        "a range read of another incarnation must fail as not found, got {range:?}"
    );

    let entry = get_oplog_entry(&executor, &worker_id, current).await?;
    assert!(
        matches!(&entry, get_oplog_entry_response::Result::Chunk(_)),
        "an entry read of the current incarnation must succeed, got {entry:?}"
    );
    let entry = get_oplog_entry(&executor, &worker_id, replaced).await?;
    assert!(
        matches!(&entry, get_oplog_entry_response::Result::Failure(failure) if is_agent_not_found(failure)),
        "an entry read of another incarnation must fail as not found, got {entry:?}"
    );

    let search = search_oplog(&executor, &worker_id, current, None, RARE_QUERY, PAGE).await?;
    assert!(
        matches!(&search, search_oplog_response::Result::Success(_)),
        "a search of the current incarnation must succeed, got {search:?}"
    );
    let search = search_oplog(&executor, &worker_id, replaced, None, RARE_QUERY, PAGE).await?;
    assert!(
        matches!(&search, search_oplog_response::Result::Failure(failure) if is_agent_not_found(failure)),
        "a search of another incarnation must fail as not found, got {search:?}"
    );

    let log = get_agent_log(&executor, &worker_id, current, None).await?;
    assert!(
        matches!(&log, get_agent_log_response::Result::Success(_)),
        "a recorded-output read of the current incarnation must succeed, got {log:?}"
    );
    let log = get_agent_log(&executor, &worker_id, replaced, None).await?;
    assert!(
        matches!(&log, get_agent_log_response::Result::Failure(failure) if is_agent_not_found(failure)),
        "a recorded-output read of another incarnation must fail as not found, got {log:?}"
    );
    Ok(())
}

/// An oplog read of an agent that does not exist fails as not found, as a read of another
/// incarnation does: the agent may have been deleted after the caller checked it, and not yet
/// created again.
#[test]
#[timeout("4m")]
async fn an_oplog_read_of_a_missing_agent_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest { executor, .. } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        host_api_tests,
        Default::default(),
    )
    .await?;
    let missing_id = crate::agent::keyed_agent_id(
        executor.context.default_environment_id,
        &agent_key!("GolemHostApi", "never-created"),
    );
    let fingerprint = AgentFingerprint::new();

    let page = get_oplog(&executor, &missing_id, fingerprint, None, PAGE).await?;
    assert!(
        matches!(&page, get_oplog_response::Result::Failure(failure) if is_agent_not_found(failure)),
        "a page read of a missing agent must fail as not found, got {page:?}"
    );
    let range = get_oplog_range(&executor, &missing_id, fingerprint).await?;
    assert!(
        matches!(&range, get_oplog_response::Result::Failure(failure) if is_agent_not_found(failure)),
        "a range read of a missing agent must fail as not found, got {range:?}"
    );
    let entry = get_oplog_entry(&executor, &missing_id, fingerprint).await?;
    assert!(
        matches!(&entry, get_oplog_entry_response::Result::Failure(failure) if is_agent_not_found(failure)),
        "an entry read of a missing agent must fail as not found, got {entry:?}"
    );
    let search = search_oplog(&executor, &missing_id, fingerprint, None, RARE_QUERY, PAGE).await?;
    assert!(
        matches!(&search, search_oplog_response::Result::Failure(failure) if is_agent_not_found(failure)),
        "a search of a missing agent must fail as not found, got {search:?}"
    );
    let log = get_agent_log(&executor, &missing_id, fingerprint, None).await?;
    assert!(
        matches!(&log, get_agent_log_response::Result::Failure(failure) if is_agent_not_found(failure)),
        "a recorded-output read of a missing agent must fail as not found, got {log:?}"
    );
    Ok(())
}

/// The public oplog reads of the executor.
#[derive(Debug, Clone, Copy)]
enum OplogRead {
    Page,
    Range,
    Entry,
    Search,
    RecordedOutput,
}

impl OplogRead {
    const ALL: [Self; 5] = [
        Self::Page,
        Self::Range,
        Self::Entry,
        Self::Search,
        Self::RecordedOutput,
    ];

    /// Whether the read of the incarnation of `worker_id` that `fingerprint` names fails as not
    /// found. Every read reads the oplog from its first entry.
    async fn is_not_found(
        self,
        executor: &TestWorkerExecutor,
        worker_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> anyhow::Result<bool> {
        Ok(match self {
            Self::Page => matches!(
                get_oplog(executor, worker_id, fingerprint, None, PAGE).await?,
                get_oplog_response::Result::Failure(failure) if is_agent_not_found(&failure)
            ),
            Self::Range => matches!(
                get_oplog_range(executor, worker_id, fingerprint).await?,
                get_oplog_response::Result::Failure(failure) if is_agent_not_found(&failure)
            ),
            Self::Entry => matches!(
                get_oplog_entry(executor, worker_id, fingerprint).await?,
                get_oplog_entry_response::Result::Failure(failure) if is_agent_not_found(&failure)
            ),
            Self::Search => matches!(
                search_oplog(executor, worker_id, fingerprint, None, RARE_QUERY, PAGE).await?,
                search_oplog_response::Result::Failure(failure) if is_agent_not_found(&failure)
            ),
            Self::RecordedOutput => matches!(
                get_agent_log(executor, worker_id, fingerprint, None).await?,
                get_agent_log_response::Result::Failure(failure) if is_agent_not_found(&failure)
            ),
        })
    }
}

/// How the agent changes while a read that resolved it reads its oplog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Overtaking {
    /// The agent is deleted and created again under the same ID, with a longer oplog, so the read
    /// of the entries of the new incarnation does not fail on its own.
    Recreation,
    /// The agent is deleted and not created again, so the read reads a deleted oplog.
    Deletion,
}

impl Overtaking {
    const ALL: [Self; 2] = [Self::Recreation, Self::Deletion];
}

/// An oplog read that resolved the agent before the agent was deleted, and that reads the oplog
/// after it, fails as not found, also when the agent was not created again and the read of the
/// deleted oplog fails: the storage of the oplog does not name the incarnation, so the read checks
/// the incarnation again after it read the entries.
#[test]
#[timeout("4m")]
async fn an_oplog_read_that_a_deletion_overtakes_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        host_api_tests,
        Default::default(),
    )
    .await?;
    let agent = agent_key!("GolemHostApi", "overtaken-oplog-read");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;

    let mut not_found = Vec::new();
    for overtaking in Overtaking::ALL {
        for read in OplogRead::ALL {
            let authorized = executor.get_worker_metadata(&worker_id).await?.fingerprint;
            let end = executor.get_oplog_last_index(&worker_id).await?;
            let (read_entered, release_read) =
                executor.gate_next_oplog_service_read(&worker_id.agent_id, OplogIndex::INITIAL);
            let reading = tokio::spawn({
                let executor = executor.clone();
                let worker_id = worker_id.clone();
                async move { read.is_not_found(&executor, &worker_id, authorized).await }
            });
            within(GATE_TIMEOUT, format!("the {read:?} read"), read_entered).await??;

            executor.delete_worker(&worker_id).await?;
            if overtaking == Overtaking::Recreation {
                executor.start_agent(&component.id, agent.clone()).await?;
                while executor.get_oplog_last_index(&worker_id).await? <= end {
                    executor
                        .invoke_and_await_agent(&component, &agent, KEY_METHOD, data_value!())
                        .await?;
                }
            }
            release_read.send(()).unwrap();
            not_found.push((overtaking, read, reading.await??));
            if overtaking == Overtaking::Deletion {
                executor.start_agent(&component.id, agent.clone()).await?;
            }
        }
    }

    let expected = Overtaking::ALL
        .into_iter()
        .flat_map(|overtaking| OplogRead::ALL.map(|read| (overtaking, read, true)))
        .collect::<Vec<_>>();
    assert_eq!(
        format!("{not_found:?}"),
        format!("{expected:?}"),
        "every read that a deletion overtook must fail as not found"
    );
    Ok(())
}

/// A reader agent whose guest reads read the oplog of a target agent, with the read permission
/// for every oplog, and the incarnation of the target when the test started.
struct GuestReadOfAnotherAgent {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    target: ParsedAgentKey,
    target_id: OwnedAgentId,
    reader: ParsedAgentKey,
    first: AgentFingerprint,
}

impl GuestReadOfAnotherAgent {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        host_api_tests: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let component =
            executor
                .component_dep(&context.default_environment_id, host_api_tests)
                .try_update_agent_provision_config("GolemHostApi", |config| {
                    config.initial_permissions.lower_bound.positive.push(
                        parse_polymorphic_permission("oplog(?env/*/*) @ * : read : *")?,
                    );
                    Ok::<_, golem_common::model::card::CardParseError>(())
                })?
                .store()
                .await?;
        let target = agent_key!("GolemHostApi", "incarnation-read-target");
        let reader = agent_key!("GolemHostApi", "incarnation-reader");
        let target_id = executor.start_agent(&component.id, target.clone()).await?;
        let first = executor.get_worker_metadata(&target_id).await?.fingerprint;
        executor.start_agent(&component.id, reader.clone()).await?;
        Ok(Self {
            executor,
            component,
            target,
            target_id,
            reader,
            first,
        })
    }

    /// Invokes the target until the last index of its oplog is past `end`, and gives that index.
    async fn grow_target_past(&self, end: u64) -> anyhow::Result<u64> {
        loop {
            let last = self.executor.get_oplog_last_index(&self.target_id).await?;
            if last > end {
                return Ok(last);
            }
            self.executor
                .invoke_and_await_agent(&self.component, &self.target, KEY_METHOD, data_value!())
                .await?;
        }
    }

    /// Deletes the target and creates it again under the same ID, and makes the oplog of the new
    /// incarnation longer than `end`, so a read that continued in it would find entries.
    async fn recreate_target_past(&self, end: u64) -> anyhow::Result<()> {
        self.executor.delete_worker(&self.target_id).await?;
        let recreated_id = self
            .executor
            .start_agent(&self.component.id, self.target.clone())
            .await?;
        assert_eq!(recreated_id, self.target_id);
        let recreated = self
            .executor
            .get_worker_metadata(&recreated_id)
            .await?
            .fingerprint;
        assert_ne!(
            recreated, self.first,
            "the target must be a new incarnation"
        );
        self.grow_target_past(end).await?;
        Ok(())
    }

    /// Calls the reader's `method` with `params`, which gives `Result<T, String>`.
    async fn reader_call<T: FromSchema + Send>(
        &self,
        method: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<Result<T, String>> {
        self.executor
            .invoke_and_await_typed::<Result<T, String>>(
                &self.component,
                &self.reader,
                method,
                params,
            )
            .await
    }
}

/// The failure of a guest oplog read whose agent is not found.
const GUEST_AGENT_NOT_FOUND: &str = "OplogReadError::AgentNotFound";

/// A guest read of the oplog of another agent reads one incarnation of that agent. When the agent
/// is deleted and created again under the same ID after the first batch, the next batch fails
/// with `agent-not-found`, and does not read the oplog of the new incarnation. The reader keeps
/// the incarnation of its first batch across a restart, which replays that batch, and keeps it
/// after a failed batch, also when a restart replays the failure.
#[test]
#[timeout("4m")]
async fn a_guest_read_of_another_incarnation_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut test =
        GuestReadOfAnotherAgent::start(deps, last_unique_id, host_api_tests, Default::default())
            .await?;
    let first_end = test.executor.get_oplog_last_index(&test.target_id).await?;
    test.reader_call::<()>(
        "open_kept_oplog_read",
        data_value!(test.target_id.agent_id, 1u64),
    )
    .await?
    .map_err(anyhow::Error::msg)?;

    test.executor = test.executor.restart(Teardown::Shutdown).await?;
    test.recreate_target_past(first_end).await?;

    let continued = test
        .reader_call::<u64>("continue_kept_oplog_read", data_value!(MAX_BATCHES))
        .await?;
    assert_eq!(
        continued,
        Err(GUEST_AGENT_NOT_FOUND.to_string()),
        "the read of {} must not continue in the new incarnation",
        test.first.0
    );

    test.executor = test.executor.restart(Teardown::Shutdown).await?;
    let after_replay = test
        .reader_call::<u64>("continue_kept_oplog_read", data_value!(MAX_BATCHES))
        .await?;
    assert_eq!(
        after_replay,
        Err(GUEST_AGENT_NOT_FOUND.to_string()),
        "a replayed agent-not-found batch must keep the incarnation of the read"
    );
    Ok(())
}

/// A guest read whose first batch is empty also reads one incarnation: the empty batch fixes the
/// incarnation of the agent as a batch with entries does.
#[test]
#[timeout("4m")]
async fn a_guest_read_with_an_empty_first_batch_keeps_its_incarnation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test =
        GuestReadOfAnotherAgent::start(deps, last_unique_id, host_api_tests, Default::default())
            .await?;
    let past_end = test.executor.get_oplog_last_index(&test.target_id).await? + 1;
    test.reader_call::<()>(
        "open_kept_oplog_read",
        data_value!(test.target_id.agent_id, past_end),
    )
    .await?
    .map_err(anyhow::Error::msg)?;

    test.recreate_target_past(past_end).await?;

    let continued = test
        .reader_call::<u64>("continue_kept_oplog_read", data_value!(MAX_BATCHES))
        .await?;
    assert_eq!(
        continued,
        Err(GUEST_AGENT_NOT_FOUND.to_string()),
        "the read must not continue in the new incarnation after an empty first batch"
    );
    Ok(())
}

/// A guest search of the oplog of another agent searches one incarnation of that agent, also
/// when its first batch found nothing: after the agent is deleted and created again under the
/// same ID, the next batch fails with `agent-not-found`.
#[test]
#[timeout("4m")]
async fn a_guest_search_of_another_incarnation_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // With a budget of one entry, the first batch scans only the `Create` entry, which does not
    // match, and the search does not end with it.
    let test = GuestReadOfAnotherAgent::start(
        deps,
        last_unique_id,
        host_api_tests,
        scan_budget_overrides(entry_budget(1)),
    )
    .await?;
    let first_end = test.executor.get_oplog_last_index(&test.target_id).await?;
    test.reader_call::<()>(
        "open_kept_oplog_search_of",
        data_value!(test.target_id.agent_id, RARE_QUERY),
    )
    .await?
    .map_err(anyhow::Error::msg)?;

    test.recreate_target_past(first_end).await?;

    let continued = test
        .reader_call::<Vec<u64>>("continue_kept_oplog_search", data_value!(MAX_BATCHES))
        .await?;
    assert_eq!(
        continued,
        Err(GUEST_AGENT_NOT_FOUND.to_string()),
        "the search must not continue in the new incarnation"
    );
    Ok(())
}

/// The guest reads whose batch a test overtakes.
#[derive(Debug, Clone, Copy)]
enum GuestBatch {
    Read,
    Search,
}

/// The result of one guest batch that resolved the target before `overtaking` changed it, and
/// that reads the oplog after the change.
async fn overtaken_guest_batch(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    host_api_tests: &PrecompiledComponent,
    batch: GuestBatch,
    overtaking: Overtaking,
) -> anyhow::Result<Result<(), String>> {
    // A search with a budget of one entry scans only the `Create` entry in its first batch, and
    // its next batch starts at index 2. A read opened past the end of the oplog reads no entry in
    // its first batch, and its next batch starts there.
    let overrides = match batch {
        GuestBatch::Read => Default::default(),
        GuestBatch::Search => scan_budget_overrides(entry_budget(1)),
    };
    let test =
        GuestReadOfAnotherAgent::start(deps, last_unique_id, host_api_tests, overrides).await?;
    let next = match batch {
        GuestBatch::Read => {
            let next = test.executor.get_oplog_last_index(&test.target_id).await? + 1;
            test.reader_call::<()>(
                "open_kept_oplog_read",
                data_value!(test.target_id.agent_id, next),
            )
            .await?
            .map_err(anyhow::Error::msg)?;
            next
        }
        GuestBatch::Search => {
            test.reader_call::<()>(
                "open_kept_oplog_search_of",
                data_value!(test.target_id.agent_id, RARE_QUERY),
            )
            .await?
            .map_err(anyhow::Error::msg)?;
            2
        }
    };
    let old_end = test.grow_target_past(next).await?;

    // Publishing cached status follows result-index catch-up. Wait for it before arming the
    // gate, so the status flusher cannot take the gate and block the deletion that waits for it.
    poll_until(
        Duration::from_secs(30),
        Duration::from_millis(50),
        "the target's cached status and result index to catch up",
        || async {
            let cached = test
                .executor
                .cached_status_index(&test.target_id.agent_id)
                .await?;
            Ok(if cached.is_some_and(|index| index.as_u64() >= old_end) {
                Ok(())
            } else {
                Err(format!(
                    "cached status at {cached:?}, waiting for {old_end}"
                ))
            })
        },
    )
    .await?;
    let (read_entered, release_read) = test
        .executor
        .gate_next_oplog_service_read(&test.target_id.agent_id, OplogIndex::from_u64(next));
    // The reader gets one batch, so a next batch, which would find the change before it reads,
    // does not decide the result.
    let continued = tokio::spawn({
        let executor = test.executor.clone();
        let component = test.component.clone();
        let reader = test.reader.clone();
        async move {
            match batch {
                GuestBatch::Read => executor
                    .invoke_and_await_typed::<Result<u64, String>>(
                        &component,
                        &reader,
                        "continue_kept_oplog_read",
                        data_value!(1u64),
                    )
                    .await
                    .map(|result| result.map(|_| ())),
                GuestBatch::Search => executor
                    .invoke_and_await_typed::<Result<Vec<u64>, String>>(
                        &component,
                        &reader,
                        "continue_kept_oplog_search",
                        data_value!(1u64),
                    )
                    .await
                    .map(|result| result.map(|_| ())),
            }
        }
    });
    within(GATE_TIMEOUT, format!("the {batch:?} batch"), read_entered).await??;
    match overtaking {
        Overtaking::Recreation => test.recreate_target_past(old_end).await?,
        Overtaking::Deletion => test.executor.delete_worker(&test.target_id).await?,
    }
    release_read.send(()).unwrap();
    continued.await?
}

/// A guest batch that resolved the agent before the agent was deleted and created again, and that
/// reads the oplog after it, fails with `agent-not-found`: the storage of the oplog does not name
/// the incarnation, so the batch checks the incarnation again after it read the entries.
#[test]
#[timeout("4m")]
async fn a_guest_read_batch_that_a_recreation_overtakes_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let result = overtaken_guest_batch(
        deps,
        last_unique_id,
        host_api_tests,
        GuestBatch::Read,
        Overtaking::Recreation,
    )
    .await?;
    assert_eq!(result, Err(GUEST_AGENT_NOT_FOUND.to_string()));
    Ok(())
}

/// A guest batch that a deletion of its agent overtakes fails with `agent-not-found`, also when
/// its read of the deleted oplog fails.
#[test]
#[timeout("4m")]
async fn a_guest_read_batch_that_a_deletion_overtakes_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let result = overtaken_guest_batch(
        deps,
        last_unique_id,
        host_api_tests,
        GuestBatch::Read,
        Overtaking::Deletion,
    )
    .await?;
    assert_eq!(result, Err(GUEST_AGENT_NOT_FOUND.to_string()));
    Ok(())
}

/// A guest search batch that a recreation of its agent overtakes fails with `agent-not-found`.
#[test]
#[timeout("4m")]
async fn a_guest_search_batch_that_a_recreation_overtakes_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let result = overtaken_guest_batch(
        deps,
        last_unique_id,
        host_api_tests,
        GuestBatch::Search,
        Overtaking::Recreation,
    )
    .await?;
    assert_eq!(result, Err(GUEST_AGENT_NOT_FOUND.to_string()));
    Ok(())
}

/// A guest search batch that a deletion of its agent overtakes fails with `agent-not-found`.
#[test]
#[timeout("4m")]
async fn a_guest_search_batch_that_a_deletion_overtakes_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let result = overtaken_guest_batch(
        deps,
        last_unique_id,
        host_api_tests,
        GuestBatch::Search,
        Overtaking::Deletion,
    )
    .await?;
    assert_eq!(result, Err(GUEST_AGENT_NOT_FOUND.to_string()));
    Ok(())
}

/// The error of an enrichment whose agent is not found, as the guest gets it.
const ENRICHMENT_AGENT_NOT_FOUND: &str = "the agent of the oplog read was not found";

/// The index and the invocation ID of the constructor invocation in the oplog of `agent`. The
/// constructor starts right after the creation of the agent, so it has the same index in each
/// incarnation; the number of entries after it can differ.
async fn initialization_start(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
) -> anyhow::Result<(u64, InvocationId)> {
    executor
        .get_oplog(agent, OplogIndex::INITIAL)
        .await?
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                PublicAgentInvocation::AgentInitialization(initialization) => {
                    Some((entry.oplog_index.as_u64(), initialization.invocation_id))
                }
                _ => None,
            },
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("the oplog of {agent} has no constructor invocation"))
}

/// The result of a guest enrichment of a forged log line of the target, whose writer is the
/// constructor invocation of the target, when `overtaking` changes the target after the
/// enrichment resolved and authorized it, and before it reads the writer.
async fn overtaken_enrichment(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    host_api_tests: &PrecompiledComponent,
    overtaking: Overtaking,
) -> anyhow::Result<Result<Option<String>, String>> {
    let test =
        GuestReadOfAnotherAgent::start(deps, last_unique_id, host_api_tests, Default::default())
            .await?;
    let old_end = test.executor.get_oplog_last_index(&test.target_id).await?;
    let (writer_index, writer) = initialization_start(&test.executor, &test.target_id).await?;

    let (read_entered, release_read) = test
        .executor
        .gate_next_oplog_service_read(&test.target_id.agent_id, OplogIndex::from_u64(writer_index));
    let enriched = tokio::spawn({
        let executor = test.executor.clone();
        let component = test.component.clone();
        let reader = test.reader.clone();
        let target = test.target_id.agent_id;
        async move {
            executor
                .invoke_and_await_typed::<Result<Option<String>, String>>(
                    &component,
                    &reader,
                    "enrich_forged_log",
                    data_value!(target, writer_index + 1, writer_index),
                )
                .await
        }
    });
    within(GATE_TIMEOUT, "the read of the writer", read_entered).await??;
    match overtaking {
        Overtaking::Recreation => {
            test.recreate_target_past(old_end).await?;
            let (recreated_index, recreated_writer) =
                initialization_start(&test.executor, &test.target_id).await?;
            assert_eq!(
                recreated_index, writer_index,
                "the new incarnation must have a writer at the index of the original writer"
            );
            assert_ne!(
                recreated_writer, writer,
                "the writer of the new incarnation must be another invocation"
            );
        }
        Overtaking::Deletion => test.executor.delete_worker(&test.target_id).await?,
    }
    release_read.send(()).unwrap();
    enriched.await?
}

/// An enrichment of a guest that resolved the agent before the agent was deleted and created
/// again, and that reads the writer of a line after it, fails with `agent-not-found`: the storage
/// of the oplog does not name the incarnation, so the writer at the index of the original writer
/// is an invocation of the new incarnation, and the line would name it.
#[test]
#[timeout("4m")]
async fn an_enrichment_that_a_recreation_overtakes_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let result =
        overtaken_enrichment(deps, last_unique_id, host_api_tests, Overtaking::Recreation).await?;
    assert_eq!(result, Err(ENRICHMENT_AGENT_NOT_FOUND.to_string()));
    Ok(())
}

/// An enrichment of a guest that a deletion of its agent overtakes fails with `agent-not-found`,
/// not with the error of its read of the deleted oplog.
#[test]
#[timeout("4m")]
async fn an_enrichment_that_a_deletion_overtakes_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let result =
        overtaken_enrichment(deps, last_unique_id, host_api_tests, Overtaking::Deletion).await?;
    assert_eq!(result, Err(ENRICHMENT_AGENT_NOT_FOUND.to_string()));
    Ok(())
}

/// The result of the first guest batch of `batch` that resolved the target before the target was
/// deleted, and that folds the status of the target after the deletion: the fold reads the
/// entries after the cached status of the target for the component revision at the start of the
/// read, and that read of the deleted oplog fails.
async fn first_guest_batch_whose_status_lookup_a_deletion_overtakes(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    host_api_tests: &PrecompiledComponent,
    batch: GuestBatch,
) -> anyhow::Result<Result<(), String>> {
    let test =
        GuestReadOfAnotherAgent::start(deps, last_unique_id, host_api_tests, Default::default())
            .await?;
    let agent_id = test.target_id.agent_id;
    let end = OplogIndex::from_u64(test.executor.get_oplog_last_index(&test.target_id).await?);
    poll_until(
        Duration::from_secs(30),
        Duration::from_millis(50),
        "the cached status of the target to reach the end of its oplog",
        || async {
            let cached = test.executor.cached_status_index(&agent_id).await?;
            Ok(if cached == Some(end) {
                Ok(())
            } else {
                Err(format!("cached status at {cached:?}"))
            })
        },
    )
    .await?;
    // The target does not fold this entry into its status, so the status lookup reads it.
    let unfolded = test
        .executor
        .commit_oplog_entry_bypassing_worker_status(
            &agent_id,
            OplogEntry::Log {
                timestamp: golem_common::model::Timestamp::now_utc(),
                invocation: None,
                parent_start_index: None,
                level: LogLevel::Stderr,
                context: String::new(),
                message: "unfolded".to_string(),
                trace_context: None,
            },
        )
        .await?;
    assert_eq!(unfolded, end.next());

    let (read_entered, release_read) = test
        .executor
        .gate_next_oplog_service_read(&agent_id, unfolded);
    let (method, params) = match batch {
        GuestBatch::Read => ("open_kept_oplog_read", data_value!(agent_id, 1u64)),
        GuestBatch::Search => (
            "open_kept_oplog_search_of",
            data_value!(agent_id, RARE_QUERY),
        ),
    };
    let opened = tokio::spawn({
        let executor = test.executor.clone();
        let component = test.component.clone();
        let reader = test.reader.clone();
        async move {
            executor
                .invoke_and_await_typed::<Result<(), String>>(&component, &reader, method, params)
                .await
        }
    });
    within(
        GATE_TIMEOUT,
        format!("the status lookup of the first {batch:?} batch"),
        read_entered,
    )
    .await??;
    test.executor.delete_worker(&test.target_id).await?;
    release_read.send(()).unwrap();
    opened.await?
}

/// The first batch of a guest read whose status lookup a deletion of its agent overtakes fails
/// with `agent-not-found`.
#[test]
#[timeout("4m")]
async fn a_first_guest_batch_whose_status_lookup_a_deletion_overtakes_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let result = first_guest_batch_whose_status_lookup_a_deletion_overtakes(
        deps,
        last_unique_id,
        host_api_tests,
        GuestBatch::Read,
    )
    .await?;
    assert_eq!(result, Err(GUEST_AGENT_NOT_FOUND.to_string()));
    Ok(())
}

/// The first batch of a guest search whose status lookup a deletion of its agent overtakes fails
/// with `agent-not-found`.
#[test]
#[timeout("4m")]
async fn a_first_guest_search_batch_whose_status_lookup_a_deletion_overtakes_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let result = first_guest_batch_whose_status_lookup_a_deletion_overtakes(
        deps,
        last_unique_id,
        host_api_tests,
        GuestBatch::Search,
    )
    .await?;
    assert_eq!(result, Err(GUEST_AGENT_NOT_FOUND.to_string()));
    Ok(())
}

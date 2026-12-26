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

//! HTTP requests whose body the guest keeps open until it reads the response. The replay of a
//! never-live fork ends inside such an exchange, where nothing can finish the recording of the
//! request body.

use super::settlers::non_update_entries;
use super::{Fixture, assert_successes, marked_update};
use crate::Tracing;
use axum::Router;
use axum::routing::put;
use golem_common::model::oplog::PublicOplogEntryWithIndex;
use golem_common::model::{OplogIndex, OwnedAgentId};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, WorkerExecutorTestDependencies,
};
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("http_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// An agent that finished one request to `server`, and that history. The guest ended its request
/// body only after it read the response.
struct FinishedExchange {
    fixture: Fixture,
    source_id: OwnedAgentId,
    oplog: Vec<PublicOplogEntryWithIndex>,
    requests: Arc<AtomicUsize>,
    _server: LocalHttpServer,
}

impl FinishedExchange {
    async fn record(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        http_tests: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let requests = Arc::new(AtomicUsize::new(0));
        let counted = requests.clone();
        let server = LocalHttpServer::serve(Router::new().route(
            "/early-response",
            put(move || async move {
                counted.fetch_add(1, Ordering::SeqCst);
                "early-body"
            }),
        ))
        .await?;
        let fixture = Fixture::start(last_unique_id, deps, http_tests, Default::default()).await?;
        let agent = agent_key!("HttpClient4");
        let source_id = fixture
            .executor
            .start_agent_with(
                &fixture.component.id,
                agent.clone(),
                server.env(),
                Vec::new(),
            )
            .await?;
        fixture
            .executor
            .invoke_and_await_agent(
                &fixture.component,
                &agent,
                "put_with_p3_body_open_until_response_read",
                data_value!(),
            )
            .await?;
        let oplog = fixture
            .executor
            .get_oplog(&source_id, OplogIndex::INITIAL)
            .await?;
        Ok(Self {
            fixture,
            source_id,
            oplog,
            requests,
            _server: server,
        })
    }

    /// The `Start` of the only call of `function`.
    fn start_of(&self, function: &str) -> OplogIndex {
        let starts = self.oplog.starts_of(function);
        assert_eq!(starts.len(), 1, "{function}: {}", self.oplog.describe());
        starts[0].oplog_index
    }

    /// Updates a never-live fork cut at `cut` to its own revision. The update succeeds, adds no
    /// entry of the HTTP exchange, and sends no request.
    async fn assert_update_replays(&self, cut: OplogIndex) -> anyhow::Result<()> {
        let executor = &self.fixture.executor;
        let (fork, outcomes) = marked_update(
            executor,
            &self.source_id,
            cut,
            self.fixture.component.revision,
        )
        .await?;
        assert_successes(&outcomes, 1);
        let oplog = executor.get_oplog(&fork, OplogIndex::INITIAL).await?;
        assert_eq!(non_update_entries(&oplog, cut), Vec::<String>::new());
        assert_eq!(self.requests.load(Ordering::SeqCst), 1);
        Ok(())
    }
}

const SEND: &str = "http::client::send";
const CONSUME_BODY: &str = "http::types::response::consume-body";

/// The cut keeps the delivered response and drops the read of its body. The guest starts that
/// read at the end of the replay, which must end there instead of failing because the recording
/// of the request body is incomplete.
#[test]
#[timeout("4m")]
async fn a_never_live_fork_cut_before_the_response_body_is_read_updates(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let exchange = FinishedExchange::record(last_unique_id, deps, http_tests).await?;
    let send = exchange.oplog.call(exchange.start_of(SEND));
    let cut = exchange.start_of(CONSUME_BODY).previous();
    assert!(
        send.deliveries.iter().any(|entry| entry.oplog_index <= cut),
        "the fork must replay a delivered response: {}",
        exchange.oplog.describe()
    );
    exchange.assert_update_replays(cut).await
}

/// The cut leaves the request without a response. The guest ends its request body only after the
/// response, so an update that waits for the end of that body would never finish.
#[test]
#[timeout("4m")]
async fn a_never_live_fork_cut_inside_a_request_with_an_open_body_updates(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let exchange = FinishedExchange::record(last_unique_id, deps, http_tests).await?;
    let send = exchange.oplog.call(exchange.start_of(SEND));
    let cut = send.ends[0].oplog_index.previous();
    exchange.assert_update_replays(cut).await
}

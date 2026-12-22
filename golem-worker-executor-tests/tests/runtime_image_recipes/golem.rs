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

//! The recipes of the Golem API resources.

use super::*;
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// An oplog read and an oplog search that each gave a batch, an agent listing that gave a batch,
/// a promise result, an open and a finished span, the invocation context, a retry policy scope,
/// a quota token with a reservation, a token split off it and a token merged into it, and an RPC
/// client come back as replay makes them. The readers are past their first batch, a span is
/// finished, and the split and the merge run after the live lease earned credit that replay does
/// not see, so a recipe that recreates a resource as new, or a token with its live credit, differs.
/// The span records carry the spans of the agent's invocation context, so a recipe that leaves
/// them out differs too.
#[test]
#[timeout("4m")]
async fn golem_api_resources_are_recreated_as_replay_reconstructs_them(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let holder = Holder::start(deps, &context, host_api_tests, "golem").await?;
    let held: Result<(), String> = holder
        .call(
            "hold_golem",
            data_value!("held-tokens".to_string(), "peer".to_string()),
        )
        .await?;
    assert_eq!(held, Ok(()));

    let observed = holder.observe().await?;

    for (recipe, count) in [
        ("golem:api/get-oplog", 1),
        ("golem:api/search-oplog", 1),
        ("golem:api/get-agents", 1),
        ("golem:api/get-promise-result", 1),
        ("golem:api/span", 2),
        ("golem:api/invocation-context", 1),
        ("golem:api/retry-policy-scope", 1),
        ("golem:quota/quota-token", 2),
        ("golem:quota/reservation", 1),
        ("golem:agent/wasm-rpc", 1),
    ] {
        assert_eq!(
            observed.live_of(recipe).len(),
            count,
            "{count} {recipe} recorded"
        );
    }
    let tokens = observed
        .live_of("golem:quota/quota-token")
        .iter()
        .map(|token| token.rep)
        .collect::<Vec<_>>();
    let reservation = &observed.live_of("golem:quota/reservation")[0];
    assert_eq!(
        reservation.depends.len(),
        1,
        "the reservation names one token"
    );
    assert!(
        tokens.contains(&reservation.depends[0]),
        "the reservation names a held token"
    );
    observed.assert_recreated_as_replayed();
    Ok(())
}

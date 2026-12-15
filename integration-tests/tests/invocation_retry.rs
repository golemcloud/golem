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
use golem_cli::error::service::ServiceError;
use golem_cli::invocation_retry::{InvocationRetry, RetriedInvocation, RetryError};
use golem_cli::oplog_export::export::DEFAULT_MAX_ENTRY_BYTES;
use golem_client::api::{InvocationClient, InvocationClientLive};
use golem_client::model::{InvocationOutcome, InvocationState};
use golem_common::model::auth::TokenSecret;
use golem_common::model::component::ComponentDto;
use golem_common::model::environment::Environment;
use golem_common::model::{IdempotencyKey, OwnedAgentId, OwnedInvocationId};
use golem_common::schema::{FromSchema, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::registry::{env_path, share_permissions};
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

const PAGE_SIZE: u64 = 100;
/// The argument of `fail_once`, which its successful run returns.
const FAIL_ONCE_VALUE: i64 = 5;

/// An agent whose `fail_once` invocation failed: the method fails on its first run only, so its
/// retry succeeds.
struct FailedInvocation {
    user: TestUserContext<EnvBasedTestDependencies>,
    env: Environment,
    component: ComponentDto,
    agent: OwnedAgentId,
    /// The idempotency key of the original.
    key: IdempotencyKey,
    original: OwnedInvocationId,
}

async fn failed_invocation(
    deps: &EnvBasedTestDependencies,
    name: &str,
) -> anyhow::Result<FailedInvocation> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_sdk_rust_release")
        .store()
        .await?;
    let key = agent_key!("RustMethodFailure", name);
    let agent = user.start_agent(&component.id, key.clone()).await?;
    let idempotency_key = IdempotencyKey::fresh();
    user.invoke_and_await_agent_with_key(
        &component,
        &key,
        &idempotency_key,
        "fail_once",
        data_value!(FAIL_ONCE_VALUE),
    )
    .await
    .expect_err("the first run of fail_once fails");
    let invocations = invocation_client(deps, &user.token).await;
    let found = invocations
        .lookup_invocations(
            &env.id.0,
            Some(&agent.agent_id.0),
            None,
            None,
            None,
            &idempotency_key.value,
        )
        .await?
        .invocations;
    let [summary] = found.as_slice() else {
        anyhow::bail!("the key names {} invocations", found.len());
    };
    Ok(FailedInvocation {
        original: summary.invocation_id.parse().map_err(anyhow::Error::msg)?,
        user,
        env,
        component,
        agent,
        key: idempotency_key,
    })
}

async fn invocation_client(
    deps: &EnvBasedTestDependencies,
    token: &TokenSecret,
) -> InvocationClientLive {
    deps.worker_service().invocation_http_client(token).await
}

/// Retries `original` with the clients of `token`.
async fn retry(
    deps: &EnvBasedTestDependencies,
    env: &Environment,
    token: &TokenSecret,
    original: &OwnedInvocationId,
    key: &IdempotencyKey,
) -> anyhow::Result<RetriedInvocation> {
    let worker_service = deps.worker_service();
    let invocations = worker_service.invocation_http_client(token).await;
    let oplog_reads = worker_service.worker_http_client(token).await;
    let agents = worker_service.agent_http_client(token).await;
    InvocationRetry {
        invocations: &invocations,
        oplog_reads: &oplog_reads,
        agents: &agents,
        environment_id: env.id.0,
        page_size: PAGE_SIZE,
        max_entry_bytes: DEFAULT_MAX_ENTRY_BYTES,
    }
    .retry(original, key)
    .await
}

fn method_result(retried: &RetriedInvocation) -> anyhow::Result<i64> {
    let Some(InvocationOutcome::Method(method)) = &retried.result else {
        anyhow::bail!("the retry has a method result: {:?}", retried.result);
    };
    let value = TypedSchemaValue::from(method.value.clone());
    i64::from_value(value.value()).map_err(|error| anyhow::anyhow!("{error}"))
}

#[test]
#[timeout("4m")]
async fn a_retry_gets_a_new_id_and_the_original_keeps_its_failure(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let failed = failed_invocation(deps, "retry-new-id").await?;
    let key = IdempotencyKey::fresh();

    let reused = retry(
        deps,
        &failed.env,
        &failed.user.token,
        &failed.original,
        &failed.key,
    )
    .await
    .expect_err("the key of the original would return the original");
    assert!(
        matches!(
            reused.downcast_ref::<RetryError>(),
            Some(RetryError::ReusesOriginalKey { .. })
        ),
        "the retry refuses the key of the original: {reused:?}"
    );

    let retried = retry(
        deps,
        &failed.env,
        &failed.user.token,
        &failed.original,
        &key,
    )
    .await?;

    assert_eq!(retried.original_invocation_id, failed.original.to_string());
    assert_eq!(retried.idempotency_key, key.value);
    assert_ne!(
        retried.invocation_id,
        failed.original.to_string(),
        "the retry is a new invocation"
    );
    assert_eq!(
        method_result(&retried)?,
        FAIL_ONCE_VALUE,
        "the retry sends the recorded parameters"
    );
    let invocations = invocation_client(deps, &failed.user.token).await;
    let original = invocations
        .get_invocation(&failed.env.id.0, &failed.original.to_string(), None)
        .await?;
    assert_eq!(original.summary.state, InvocationState::Failed);
    assert!(
        matches!(&original.result, Some(InvocationOutcome::Failure(failure))
            if failure.error.contains("method gave up once")),
        "the original keeps its failure: {:?}",
        original.result
    );
    let new = invocations
        .get_invocation(&failed.env.id.0, &retried.invocation_id, None)
        .await?;
    assert_eq!(new.summary.state, InvocationState::Completed);
    assert_eq!(new.summary.operation.as_deref(), Some("fail_once"));
    Ok(())
}

#[test]
#[timeout("4m")]
async fn a_retrier_without_invoke_is_denied_and_retries_under_its_own_authority(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let failed = failed_invocation(deps, "retry-authority").await?;
    let retrier = deps.user().await?;
    let prefix = env_path(&failed.user, &failed.env);
    let email = retrier.account_email.as_str();
    share_permissions(
        &failed.user,
        &retrier,
        "retry-without-invoke",
        vec![
            format!("environment({prefix}) @ {email} : view :"),
            format!("component({prefix}/*) @ {email} : view : *"),
            format!("agent({prefix}/*/*) @ {email} : view : *"),
            format!(
                "oplog({prefix}/{}/{}) @ {email} : read : *",
                failed.component.component_name.0, failed.agent.agent_id
            ),
        ],
    )
    .await?;
    let owner_invocations = invocation_client(deps, &failed.user.token).await;
    let invocations_of_agent = async || -> anyhow::Result<usize> {
        Ok(owner_invocations
            .list_invocations(
                &failed.env.id.0,
                &failed.agent.agent_id.0,
                Some("fail_once"),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await?
            .invocations
            .len())
    };

    let denied = retry(
        deps,
        &failed.env,
        &retrier.token,
        &failed.original,
        &IdempotencyKey::fresh(),
    )
    .await
    .expect_err("a retrier without `agent : invoke` is denied");

    let status = denied
        .downcast_ref::<ServiceError>()
        .and_then(|error| match &error.kind {
            golem_cli::error::service::ServiceErrorKind::ErrorResponse(response) => {
                Some(response.status_code)
            }
            _ => None,
        });
    assert!(
        matches!(status, Some(403 | 404)),
        "the invoke is denied: {denied:?}"
    );
    assert_eq!(
        invocations_of_agent().await?,
        1,
        "the denied retry submits nothing"
    );

    share_permissions(
        &failed.user,
        &retrier,
        "retry-with-invoke",
        vec![format!("agent({prefix}/*/*) @ {email} : invoke : *")],
    )
    .await?;
    let retried = retry(
        deps,
        &failed.env,
        &retrier.token,
        &failed.original,
        &IdempotencyKey::fresh(),
    )
    .await?;

    assert_eq!(method_result(&retried)?, FAIL_ONCE_VALUE);
    let original = owner_invocations
        .get_invocation(&failed.env.id.0, &failed.original.to_string(), None)
        .await?;
    let new = owner_invocations
        .get_invocation(&failed.env.id.0, &retried.invocation_id, None)
        .await?;
    assert!(
        original.caller.is_some() && new.caller.is_some() && original.caller != new.caller,
        "the retry runs under the retrier's authority, not the original caller's: {:?} and {:?}",
        original.caller,
        new.caller
    );
    Ok(())
}

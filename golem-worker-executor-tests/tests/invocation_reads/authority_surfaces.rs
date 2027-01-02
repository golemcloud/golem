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
use golem_common::model::account::AccountEmail;
use golem_common::model::application::ApplicationName;
use golem_common::model::card::owner::{AgentOwnerLeafPattern, AgentOwnerPattern};
use golem_common::model::card::recipient::RecipientPattern;
use golem_common::model::card::{
    AgentInvocationIdPattern, ClassPermissionPattern, ClassPermissionTarget, EffectiveSurface,
    PermissionPattern, PermissionTarget,
};
use golem_common::model::component::ComponentName;
use golem_common::model::environment::EnvironmentName;
use pretty_assertions::assert_eq;
use test_r::test;

fn owner(target: &OwnedAgentId, agent_type: Option<AgentTypeName>) -> AgentOwnerPattern {
    AgentOwnerPattern::Agent {
        account: AccountEmail::new("handle-authority@test".to_string()),
        application: ApplicationName("handle-authority".to_string()),
        environment: EnvironmentName("test".to_string()),
        component: ComponentName("agent_rpc_rust".to_string()),
        agent: AgentOwnerLeafPattern::agent(target.agent_id, agent_type),
    }
}

// The executor override has no registry argument. Substitute only the registry's owner
// namespace here; evaluate the actual verb, resource and AuthCtx with production machinery.
// This does not exercise registry metadata lookup, environment validation or its cache.
struct SurfaceManagementAuth;

#[async_trait::async_trait]
impl DirectInvocationAuthService for SurfaceManagementAuth {
    async fn check(
        &self,
        account: AccountId,
        target: &OwnedAgentId,
        _: ComponentId,
        agent_type: Option<AgentTypeName>,
        verb: AgentVerb,
        resource: AgentResourcePattern,
        auth: &AuthCtx,
    ) -> Result<EnvironmentOwnerAccountId, RpcError> {
        auth.authorize_permission(&PermissionTarget::Agent(ClassPermissionTarget {
            owner: owner(target, agent_type),
            verb: Some(verb),
            resource,
        }))
        .map_err(|error| RpcError::Denied {
            details: error.to_string(),
        })?;
        Ok(EnvironmentOwnerAccountId(account))
    }
}

fn surface_auth(
    account: AccountId,
    target: &OwnedAgentId,
    grants: &[(AgentVerb, InvocationId)],
    denials: &[(AgentVerb, InvocationId)],
) -> AuthCtx {
    let pattern = |&(verb, key): &(AgentVerb, InvocationId)| {
        PermissionPattern::Agent(ClassPermissionPattern {
            owner: owner(
                target,
                Some(AgentTypeName("ScheduledInvocationServer".to_string())),
            ),
            verb: Some(verb),
            resource: AgentResourcePattern::InvocationId(AgentInvocationIdPattern::Uuid(key.0)),
            recipient: RecipientPattern::Any,
        })
    };
    AuthCtx::agent_with_effective_surface(
        account,
        AccountEmail::new("handle-caller@test".to_string()),
        EffectiveSurface::from_grants(
            &grants.iter().map(pattern).collect::<Vec<_>>(),
            &denials.iter().map(pattern).collect::<Vec<_>>(),
            &[],
            &[],
            &RecipientPattern::Any,
        )
        .unwrap(),
    )
}

async fn operate(
    executor: &TestWorkerExecutor,
    target: &OwnedAgentId,
    caller: &OwnedAgentId,
    key: InvocationId,
    operation: Operation,
    auth: &AuthCtx,
) -> anyhow::Result<response::Result> {
    let caller = Caller::entry(agent_principal(executor, caller).await?);
    handle_request(executor, target, &caller, key, operation, auth).await
}

/// An executor whose management checks evaluate the caller's surface, with the target, the
/// starter of invocation `key` and the starter `other` of invocation `other_key`. Both
/// invocations are scheduled for later.
struct SurfaceFixture {
    executor: TestWorkerExecutor,
    target: OwnedAgentId,
    starter: OwnedAgentId,
    other: OwnedAgentId,
    key: InvocationId,
    other_key: InvocationId,
}

async fn setup(
    context: &TestContext,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
) -> anyhow::Result<SurfaceFixture> {
    let executor = start_with_overrides(
        deps,
        context,
        TestExecutorOverrides {
            create_direct_invocation_auth: Some(Arc::new(|| Arc::new(SurfaceManagementAuth))),
            ..Default::default()
        },
    )
    .await?;
    let ScheduledAgents {
        target,
        starter,
        other,
        ..
    } = scheduled_agents(
        &executor,
        context,
        fixture,
        "surface-target",
        "surface-starter",
        Some("surface-other"),
    )
    .await?;
    let other = other.expect("the other client is started");
    let key = schedule_from(&executor, &target, &starter, 17).await?;
    let other_key = schedule_from(&executor, &target, &other, 17).await?;
    Ok(SurfaceFixture {
        executor,
        target,
        starter,
        other,
        key,
        other_key,
    })
}

#[test]
#[timeout("4m")]
async fn invocation_handle_management_surfaces_separate_view_cancel_and_invocation_resources(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let SurfaceFixture {
        executor,
        target,
        starter,
        other,
        key,
        other_key,
    } = setup(&context, deps, fixture).await?;
    let view = surface_auth(context.account_id, &target, &[(AgentVerb::View, key)], &[]);
    let cancel = surface_auth(
        context.account_id,
        &target,
        &[(AgentVerb::CancelInvocation, key)],
        &[],
    );
    let both = [(AgentVerb::View, key), (AgentVerb::CancelInvocation, key)];
    let empty = surface_auth(context.account_id, &target, &[], &[]);
    let denied = surface_auth(context.account_id, &target, &both, &both);
    let wrong_resource = surface_auth(
        context.account_id,
        &target,
        &[
            (AgentVerb::View, other_key),
            (AgentVerb::CancelInvocation, other_key),
        ],
        &[],
    );
    for auth in [&empty, &denied, &wrong_resource] {
        for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
            assert_denied(operate(&executor, &target, &other, key, operation, auth).await?);
        }
    }
    // These grants are usable, but only for the other invocation. Its starter is `other`,
    // so using `starter` here cannot pass through persisted-starter authority.
    assert_success(
        operate(
            &executor,
            &target,
            &starter,
            other_key,
            Operation::Status,
            &wrong_resource,
        )
        .await?,
        success::Result::Status(InvocationLifecycleState::Scheduled as i32),
    );
    assert_success(
        operate(
            &executor,
            &target,
            &starter,
            other_key,
            Operation::Cancel,
            &wrong_resource,
        )
        .await?,
        success::Result::Cancelled(true),
    );
    assert_success(
        operate(&executor, &target, &other, key, Operation::Status, &view).await?,
        success::Result::Status(InvocationLifecycleState::Scheduled as i32),
    );
    assert_denied(operate(&executor, &target, &other, key, Operation::Cancel, &view).await?);
    for operation in [Operation::Status, Operation::Await] {
        assert_denied(operate(&executor, &target, &other, key, operation, &cancel).await?);
    }
    let observing = operate(&executor, &target, &other, key, Operation::Await, &view);
    tokio::pin!(observing);
    assert_pending_for(
        &mut observing,
        HANDLE_PENDING_WINDOW,
        "View must authorize Await without requiring CancelInvocation",
    )
    .await;
    assert_success(
        operate(&executor, &target, &other, key, Operation::Cancel, &cancel).await?,
        success::Result::Cancelled(true),
    );
    let terminal = within(
        GATE_TIMEOUT,
        "the await to end after the cancellation",
        observing,
    )
    .await??;
    assert!(matches!(
        handle_success(&terminal),
        Some(success::Result::InvocationFailure(_))
    ));
    assert_eq!(
        operate(&executor, &target, &other, key, Operation::Await, &view).await?,
        terminal
    );
    assert_success(
        operate(&executor, &target, &other, key, Operation::Status, &view).await?,
        success::Result::Status(InvocationLifecycleState::Cancelled as i32),
    );
    assert_denied(operate(&executor, &target, &other, key, Operation::Await, &cancel).await?);
    assert_denied(operate(&executor, &target, &other, key, Operation::Cancel, &view).await?);

    // Absence and a terminal no-op must not disclose information before authorization.
    let missing = InvocationId(uuid::Uuid::new_v4());
    for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
        assert_denied(operate(&executor, &target, &other, key, operation, &empty).await?);
        assert_denied(operate(&executor, &target, &other, missing, operation, &empty).await?);
        let verb = if operation == Operation::Cancel {
            AgentVerb::CancelInvocation
        } else {
            AgentVerb::View
        };
        let allowed_missing = surface_auth(context.account_id, &target, &[(verb, missing)], &[]);
        assert!(matches!(
            handle_success(
                &operate(
                    &executor,
                    &target,
                    &other,
                    missing,
                    operation,
                    &allowed_missing
                )
                .await?
            ),
            Some(success::Result::NotFound(_))
        ));
    }
    Ok(())
}

#[test]
#[timeout("4m")]
async fn invocation_handle_starter_authority_is_invocation_only_with_an_empty_agent_surface(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let SurfaceFixture {
        executor,
        target,
        starter,
        other,
        key,
        other_key,
    } = setup(&context, deps, fixture).await?;
    let empty = surface_auth(context.account_id, &target, &[], &[]);
    for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
        assert_denied(operate(&executor, &target, &other, key, operation, &empty).await?);
        for foreign in [other_key, InvocationId(uuid::Uuid::new_v4())] {
            assert_denied(operate(&executor, &target, &starter, foreign, operation, &empty).await?);
        }
    }
    assert_success(
        operate(&executor, &target, &starter, key, Operation::Status, &empty).await?,
        success::Result::Status(InvocationLifecycleState::Scheduled as i32),
    );
    let observing = operate(&executor, &target, &starter, key, Operation::Await, &empty);
    tokio::pin!(observing);
    assert_pending_for(
        &mut observing,
        HANDLE_PENDING_WINDOW,
        "the persisted starter needs no management surface to await its invocation",
    )
    .await;
    assert_success(
        operate(&executor, &target, &starter, key, Operation::Cancel, &empty).await?,
        success::Result::Cancelled(true),
    );
    let terminal = within(
        GATE_TIMEOUT,
        "the await to end after the cancellation",
        observing,
    )
    .await??;
    assert!(matches!(
        handle_success(&terminal),
        Some(success::Result::InvocationFailure(_))
    ));
    assert_success(
        operate(&executor, &target, &starter, key, Operation::Cancel, &empty).await?,
        success::Result::Cancelled(false),
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn handle_missing_owner_does_not_bypass_authorization(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let SurfaceFixture {
        executor,
        target,
        other,
        key,
        ..
    } = setup(&context, deps, fixture).await?;
    let empty = surface_auth(context.account_id, &target, &[], &[]);
    for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
        assert_denied(operate(&executor, &target, &other, key, operation, &empty).await?);
    }
    executor.delete_worker(&target).await?;
    let mut disclosures = Vec::new();
    for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
        let result = operate(&executor, &target, &other, key, operation, &empty).await?;
        if !is_denied(&result) {
            disclosures.push((operation, result));
        }
    }
    assert!(
        disclosures.is_empty(),
        "an unrelated caller with no grants must not distinguish deletion from denial: {disclosures:?}"
    );
    let manager = surface_auth(
        context.account_id,
        &target,
        &[(AgentVerb::View, key), (AgentVerb::CancelInvocation, key)],
        &[],
    );
    for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
        assert!(matches!(
            handle_success(&operate(&executor, &target, &other, key, operation, &manager).await?),
            Some(success::Result::NotFound(_))
        ));
    }
    assert!(!executor.worker_is_cached(&target).await);
    assert!(executor.get_worker_metadata(&target).await.is_err());
    Ok(())
}

/// A handle request that does not come from an authenticated internal caller is an invalid
/// request, whether or not its owner exists, before anything else is checked.
#[test]
#[timeout("2m")]
async fn a_handle_request_from_a_user_is_an_invalid_request(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let SurfaceFixture {
        executor,
        target,
        starter,
        key,
        ..
    } = setup(&context, deps, fixture).await?;
    let user = executor.auth_ctx();
    assert!(matches!(user, AuthCtx::User(_)));
    let missing = OwnedAgentId::new(
        target.environment_id,
        &AgentId::random(
            target
                .agent_id
                .type_id()
                .expect("the target ID names its type"),
        ),
    );
    for owner in [&target, &missing] {
        for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
            let result = operate(&executor, owner, &starter, key, operation, &user).await?;
            assert!(
                matches!(
                    handle_error(&result),
                    Some(WorkerExecutorError::InvalidRequest { .. })
                ),
                "{operation:?} on {owner:?}: {result:?}"
            );
        }
    }
    Ok(())
}

/// Every user of a tool shares the tool's principal. A handle from one user's tool run is
/// denied an invocation that another user started through the same tool, as a run of another
/// tool is, while the run of the starting user reaches it. Anonymous users cannot be told apart,
/// so an invocation that an anonymous user started through a tool is reached only with
/// management permission, even by an identical caller.
#[test]
#[timeout("4m")]
async fn a_tool_starter_is_the_tool_and_its_original_user(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let SurfaceFixture {
        executor, target, ..
    } = setup(&context, deps, fixture).await?;
    let tool = callers::tool_principal(target.environment_id, "shared-tool");
    let alice = callers::user("https://idp.example", "alice").propagate(tool.clone());
    let bob = callers::user("https://idp.example", "bob").propagate(tool.clone());
    let alice_through_other_tool = callers::user("https://idp.example", "alice")
        .propagate(callers::tool_principal(target.environment_id, "other-tool"));
    let anonymous = callers::anonymous().propagate(tool);
    let key = InvocationId(uuid::Uuid::new_v4());
    let anonymous_key = InvocationId(uuid::Uuid::new_v4());
    let worker = executor.active_agent(&target).await.unwrap().primary();
    for (starter, key) in [(&alice, key), (&anonymous, anonymous_key)] {
        worker
            .schedule_invocation(
                AgentInvocation::AgentMethod {
                    ancestors: Default::default(),
                    idempotency_key: key,
                    method_name: "inc_global_by".to_string(),
                    input: data_value!(4242u64).into_parts().1.try_into().unwrap(),
                    allow_streams: false,
                    invocation_context: InvocationContextStack::fresh(),
                    caller: starter.clone(),
                    parent_invocation: None,
                    scope_card: None,
                    authority: None,
                },
                Timestamp::now() + SCHEDULED_LATER,
            )
            .await?;
    }
    drop(worker);

    let empty = surface_auth(context.account_id, &target, &[], &[]);
    for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
        for caller in [&bob, &alice_through_other_tool] {
            assert_denied(
                handle_request(&executor, &target, caller, key, operation, &empty).await?,
            );
        }
        assert_denied(
            handle_request(
                &executor,
                &target,
                &anonymous,
                anonymous_key,
                operation,
                &empty,
            )
            .await?,
        );
    }
    assert_success(
        handle_request(&executor, &target, &alice, key, Operation::Status, &empty).await?,
        success::Result::Status(InvocationLifecycleState::Scheduled as i32),
    );
    assert_success(
        handle_request(&executor, &target, &alice, key, Operation::Cancel, &empty).await?,
        success::Result::Cancelled(true),
    );
    let viewer = surface_auth(
        context.account_id,
        &target,
        &[(AgentVerb::View, anonymous_key)],
        &[],
    );
    assert_success(
        handle_request(
            &executor,
            &target,
            &anonymous,
            anonymous_key,
            Operation::Status,
            &viewer,
        )
        .await?,
        success::Result::Status(InvocationLifecycleState::Scheduled as i32),
    );
    Ok(())
}

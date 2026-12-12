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

//! An agent's management control of itself, through the public methods of the worker service.

use super::*;
use crate::service::worker::test_audit::{TestAuditSink, audit_into};
use golem_common::model::agent::ResolvedRevert;
use golem_common::model::authority::{
    AgentTarget as DecisionAgentTarget, CatalogOperation, InvocationOwner, InvocationTarget,
    ToolTarget,
};
use golem_common::model::caller::{AccountAuthentication, AccountPrincipal, ToolPrincipal};
use golem_service_base::model::auth::audit::AuditOutcome;
use test_r::test;

/// The controls that D10 forbids on the caller itself, in every shape that the service
/// decides separately.
#[derive(Debug, Clone, Copy)]
enum Control {
    Delete,
    Interrupt,
    SimulateCrash,
    RevertToIndex,
    RevertLastInvocations,
    RevertPrepared,
    /// A count-based revert whose resolution fails, which decides on its own error path.
    RevertUnresolved,
}

const CONTROLS: [Control; 7] = [
    Control::Delete,
    Control::Interrupt,
    Control::SimulateCrash,
    Control::RevertToIndex,
    Control::RevertLastInvocations,
    Control::RevertPrepared,
    Control::RevertUnresolved,
];

impl Control {
    fn operation(self) -> CatalogOperation {
        match self {
            Control::Delete => CatalogOperation::DeleteAgent,
            Control::Interrupt => CatalogOperation::InterruptAgent,
            Control::SimulateCrash => CatalogOperation::SimulateCrash,
            _ => CatalogOperation::RevertAgent,
        }
    }

    /// The executor call that carries out the control.
    fn effect(self) -> &'static str {
        match self {
            Control::Delete => "delete",
            Control::Interrupt | Control::SimulateCrash => "interrupt",
            _ => "revert",
        }
    }
}

/// A harness whose agent exists and whose records go to the returned sink.
fn harness() -> (RestHarness, Arc<TestAuditSink>, AgentId) {
    let sink = TestAuditSink::keeping();
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness.worker_service.audit = audit_into(sink.clone());
    harness
        .worker_client
        .set_metadata_component_revision(harness.component_revision);
    let agent_id = harness.keyed_agent_id();
    (harness, sink, agent_id)
}

/// The harness's agent as the owner of an invocation, in `environment_id` and with `fingerprint`.
fn agent_owner(
    harness: &RestHarness,
    environment_id: EnvironmentId,
    agent_id: AgentId,
    fingerprint: AgentFingerprint,
) -> InvocationOwner {
    InvocationOwner::Agent(DecisionAgentTarget {
        environment_id,
        agent_type: harness.agent_type_name.clone(),
        agent_id,
        fingerprint: Some(fingerprint),
    })
}

/// The agent itself, as the executor attributes its current invocation.
fn itself(harness: &RestHarness, agent_id: AgentId) -> InvocationOwner {
    agent_owner(
        harness,
        harness.environment_id,
        agent_id,
        harness.worker_client.fingerprint,
    )
}

/// A command of the `golem` tool, made for an invocation of `owner`.
fn through_golem_tool(harness: &RestHarness, owner: InvocationOwner) -> RequestOrigin {
    let account = Principal::Account(AccountPrincipal {
        issuer: test_golem_issuer().to_string(),
        account_id: AccountId::new(),
        authentication: AccountAuthentication::ApiToken,
    });
    let golem_tool = Principal::Tool(ToolPrincipal {
        issuer: test_golem_issuer().to_string(),
        environment_id: harness.environment_id,
        tool_name: ToolName::try_from("golem").unwrap(),
    });
    RequestOrigin::Invocation {
        caller: Box::new(Caller::entry(account).propagate(golem_tool)),
        invocation: InvocationTarget {
            invocation_id: golem_common::model::InvocationId(Uuid::new_v4()),
            owner,
        },
    }
}

/// Runs `control` on `agent_id` with a caller whose cards allow every control, so that only
/// the self-target rule can refuse it.
async fn run(
    harness: &RestHarness,
    control: Control,
    agent_id: AgentId,
    expected_fingerprint: Option<AgentFingerprint>,
    origin: RequestOrigin,
) -> WorkerResult<()> {
    let owned = harness.owned(&agent_id);
    let auth = scoped_invocation_auth();
    let service = &harness.worker_service;
    let by_count = || {
        RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
            number_of_invocations: 1,
        })
    };
    match control {
        Control::Delete => {
            service
                .delete(
                    &owned,
                    expected_fingerprint,
                    auth,
                    Surface::Internal,
                    origin,
                )
                .await
        }
        Control::Interrupt | Control::SimulateCrash => {
            service
                .interrupt(
                    &owned,
                    matches!(control, Control::SimulateCrash),
                    expected_fingerprint,
                    auth,
                    Surface::Internal,
                    origin,
                )
                .await
        }
        Control::RevertToIndex => {
            service
                .revert_worker(
                    &owned,
                    RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                        last_oplog_index: OplogIndex::from_u64(42),
                    }),
                    expected_fingerprint,
                    auth,
                    Surface::Internal,
                    origin,
                )
                .await
        }
        Control::RevertLastInvocations | Control::RevertUnresolved => {
            if matches!(control, Control::RevertUnresolved) {
                *harness
                    .worker_client
                    .revert_resolution_error
                    .lock()
                    .unwrap() = Some("Could not find 1 invocation to revert".to_string());
            }
            service
                .revert_worker(
                    &owned,
                    by_count(),
                    expected_fingerprint,
                    auth,
                    Surface::Internal,
                    origin,
                )
                .await
        }
        Control::RevertPrepared => {
            service
                .revert_worker_prepared(
                    &owned,
                    by_count(),
                    Some(ResolvedRevert {
                        last_oplog_index: OplogIndex::from_u64(42),
                    }),
                    expected_fingerprint,
                    None,
                    auth,
                    Surface::Internal,
                    origin,
                )
                .await
        }
    }
}

fn controlled(harness: &RestHarness, control: Control) -> bool {
    harness
        .worker_client
        .effects
        .lock()
        .unwrap()
        .contains(&control.effect())
}

/// The control is refused as a self-target, nothing is controlled, and the refusal has one
/// record that names the control and the agent.
fn assert_refused(
    result: WorkerResult<()>,
    harness: &RestHarness,
    sink: &TestAuditSink,
    control: Control,
    agent_id: AgentId,
) {
    assert!(
        matches!(result, Err(WorkerServiceError::SelfTarget)),
        "{control:?}: {result:?}"
    );
    assert!(!controlled(harness, control), "{control:?}");
    let records = sink.records();
    assert_eq!(records.len(), 1, "{control:?}: {records:?}");
    assert_eq!(records[0].outcome, AuditOutcome::SelfTarget, "{control:?}");
    assert_eq!(
        records[0].operation,
        control.operation().name(),
        "{control:?}"
    );
    assert_eq!(records[0].failed_part, Some(0), "{control:?}");
    assert_eq!(records[0].parts[0].target.kind, "agent", "{control:?}");
    assert_eq!(
        records[0].parts[0].target.id,
        agent_id.as_uuid().to_string(),
        "{control:?}"
    );
    assert_eq!(
        records[0].parts[0].target.environment_id,
        Some(harness.environment_id),
        "{control:?}"
    );
}

#[test]
async fn an_agent_that_controls_itself_through_the_golem_tool_is_refused_before_the_control() {
    for control in CONTROLS {
        let (harness, sink, agent_id) = harness();
        let origin = through_golem_tool(&harness, itself(&harness, agent_id));

        let result = run(&harness, control, agent_id, None, origin).await;

        assert_refused(result, &harness, &sink, control, agent_id);
    }
}

/// The calling incarnation is the current one, so a stale fingerprint in the attribution does
/// not let the agent escape the rule.
#[test]
async fn the_fingerprint_of_the_invocations_owner_does_not_matter() {
    for control in CONTROLS {
        let (harness, sink, agent_id) = harness();
        let stale = agent_owner(
            &harness,
            harness.environment_id,
            agent_id,
            AgentFingerprint::new(),
        );
        let origin = through_golem_tool(&harness, stale);

        let result = run(&harness, control, agent_id, None, origin).await;

        assert_refused(result, &harness, &sink, control, agent_id);
    }
}

/// A request for another incarnation, or for a missing agent, is decided at the first read.
/// The refusal still names the rule there, not an unknown agent.
#[test]
async fn the_first_read_refuses_a_self_target_instead_of_answering_not_found() {
    for control in CONTROLS {
        let (harness, sink, agent_id) = harness();
        let origin = through_golem_tool(&harness, itself(&harness, agent_id));

        let result = run(
            &harness,
            control,
            agent_id,
            Some(AgentFingerprint::new()),
            origin,
        )
        .await;

        assert_refused(result, &harness, &sink, control, agent_id);
    }

    for control in CONTROLS {
        let (harness, sink, agent_id) = harness();
        *harness
            .worker_client
            .metadata_component_revision
            .lock()
            .unwrap() = None;
        let origin = through_golem_tool(&harness, itself(&harness, agent_id));

        let result = run(&harness, control, agent_id, None, origin).await;

        assert_refused(result, &harness, &sink, control, agent_id);
    }
}

/// An interrupt made for an invocation gives the invocation's caller to its effect, also when it
/// asks as `AuthCtx::System`, which names no caller of its own.
#[test]
async fn an_interrupt_for_an_invocation_gives_its_caller_as_the_requester() {
    for control in [Control::Interrupt, Control::SimulateCrash] {
        let (harness, _sink, agent_id) = harness();
        let other = agent_owner(
            &harness,
            harness.environment_id,
            AgentId::random(harness.type_id),
            harness.worker_client.fingerprint,
        );
        let origin = through_golem_tool(&harness, other);
        let RequestOrigin::Invocation { caller, .. } = &origin else {
            unreachable!()
        };
        let caller = (**caller).clone();
        take_control_requesters(&harness);

        let result = harness
            .worker_service
            .interrupt(
                &harness.owned(&agent_id),
                matches!(control, Control::SimulateCrash),
                None,
                AuthCtx::System,
                Surface::Internal,
                origin,
            )
            .await;

        assert!(result.is_ok(), "{control:?}: {result:?}");
        assert_eq!(
            take_control_requesters(&harness),
            vec![("interrupt", caller)],
            "{control:?}"
        );
    }
}

#[test]
async fn a_control_of_another_target_or_from_an_entry_point_runs() {
    let succeeding = CONTROLS
        .into_iter()
        .filter(|control| !matches!(control, Control::RevertUnresolved));
    for control in succeeding {
        type Origin = fn(&RestHarness, AgentId) -> RequestOrigin;
        let origins: [(&str, Origin); 4] = [
            ("another agent", |harness, _| {
                let other = AgentId::random(harness.type_id);
                let owner = agent_owner(
                    harness,
                    harness.environment_id,
                    other,
                    harness.worker_client.fingerprint,
                );
                through_golem_tool(harness, owner)
            }),
            (
                "the same agent ID in another environment",
                |harness, agent_id| {
                    let owner = agent_owner(
                        harness,
                        EnvironmentId::new(),
                        agent_id,
                        harness.worker_client.fingerprint,
                    );
                    through_golem_tool(harness, owner)
                },
            ),
            ("a tool", |harness, _| {
                let owner = InvocationOwner::Tool(ToolTarget {
                    environment_id: harness.environment_id,
                    tool_name: ToolName::try_from("golem").unwrap(),
                });
                through_golem_tool(harness, owner)
            }),
            ("an entry point", |_, _| RequestOrigin::EntryPoint),
        ];
        for (name, origin) in origins {
            let (harness, sink, agent_id) = harness();
            let origin = origin(&harness, agent_id);

            let result = run(&harness, control, agent_id, None, origin).await;

            assert!(result.is_ok(), "{control:?} for {name}: {result:?}");
            assert!(controlled(&harness, control), "{control:?} for {name}");
            let outcomes = sink
                .records()
                .into_iter()
                .map(|record| record.outcome)
                .collect::<Vec<_>>();
            assert_eq!(
                outcomes,
                vec![AuditOutcome::Allowed],
                "{control:?} for {name}"
            );
        }
    }
}

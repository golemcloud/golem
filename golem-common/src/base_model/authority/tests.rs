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
use crate::base_model::account::AccountId;
use crate::base_model::agent::AgentTypeName;
use crate::base_model::application::ApplicationId;
use crate::base_model::caller::test_support::{account_principal, sample_caller};
use crate::base_model::card::CardId;
use crate::base_model::environment::EnvironmentId;
use crate::base_model::security_scheme::SecuritySchemeId;
use crate::base_model::tool::ToolName;
use crate::base_model::{AgentFingerprint, AgentId, InvocationId, OplogIndex, PromiseId};
use goldenfile::Mint;
use std::collections::BTreeSet;
use std::io::Write;
use std::net::IpAddr;
use std::path::Path;
use test_r::test;
use uuid::Uuid;

fn fingerprint() -> AgentFingerprint {
    AgentFingerprint(Uuid::from_u128(0xf1))
}

fn agent() -> AgentTarget {
    AgentTarget {
        environment_id: EnvironmentId(Uuid::from_u128(0xe0)),
        agent_type: AgentTypeName("Relay".to_string()),
        agent_id: AgentId::from_parts(7, 0xa1),
        fingerprint: Some(fingerprint()),
    }
}

fn tool() -> ToolTarget {
    ToolTarget {
        environment_id: EnvironmentId(Uuid::from_u128(0xe0)),
        tool_name: ToolName::try_from("report").unwrap(),
    }
}

fn tool_invocation() -> InvocationTarget {
    InvocationTarget {
        invocation_id: InvocationId(Uuid::from_u128(0x1a)),
        owner: InvocationOwner::Tool(tool()),
    }
}

fn tool_webhook() -> EntityTarget {
    EntityTarget {
        id: EntityIdText("webhook_3xAmPlE".to_string()),
        owner: Owner::Tool(tool()),
    }
}

fn tool_promise() -> PromiseTarget {
    PromiseTarget {
        id: EntityIdText("promise_3xAmPlE".to_string()),
        owner: PromiseOwner::Invocation(tool_invocation()),
    }
}

fn every_presented_input() -> PresentedAuthority {
    PresentedAuthority::none()
        .with_token(PresentedToken::new("golem_ct_first"))
        .with_token(PresentedToken::new("golem_ct_second"))
        .with_courtesy_card(CardId(Uuid::from_u128(0xc0c0)))
        .with_source(IpAddress("2001:db8::1".parse::<IpAddr>().unwrap()))
        .with_session(SessionRef("session-1".to_string()))
}

fn round_trip_json<T>(value: &T) -> T
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    serde_json::from_str(&serde_json::to_string(value).unwrap()).unwrap()
}

fn round_trip_desert<T>(value: &T) -> T
where
    T: desert_rust::BinarySerializer + desert_rust::BinaryDeserializer,
{
    desert_rust::deserialize(&desert_rust::serialize_to_byte_vec(value).unwrap()).unwrap()
}

fn class_and_verb(shape: &PartShape) -> (Class, &'static str) {
    (shape.verb.class(), shape.verb.name())
}

#[test]
fn every_catalog_operation_has_at_least_one_part_and_each_part_a_target() {
    for operation in CatalogOperation::ALL {
        assert!(
            !operation.parts().is_empty(),
            "{operation} has no (class, verb) part"
        );
        for shape in operation.parts() {
            assert!(
                !shape.targets.is_empty(),
                "a part of {operation} has no target kind"
            );
        }
    }
}

#[test]
fn catalog_operation_names_are_unique() {
    let names: BTreeSet<&str> = CatalogOperation::ALL.iter().map(|o| o.name()).collect();
    assert_eq!(names.len(), CatalogOperation::ALL.len());
}

#[test]
fn agent_type_limit_has_its_own_target() {
    let target = Target::AgentType(AgentTypeTarget {
        environment_id: agent().environment_id,
        agent_type: agent().agent_type,
    });
    let operation = Operation::new(
        CatalogOperation::LimitAgentType,
        vec![OperationPart::new(AgentVerb::Limit, Resource::None, target)],
    )
    .unwrap();
    assert_eq!(round_trip_json(&operation), operation);
    assert_eq!(round_trip_desert(&operation), operation);
    assert_eq!(TargetKind::AgentType.designated_kind(), None);
    assert!(
        Operation::new(
            CatalogOperation::LimitAgentType,
            vec![OperationPart::new(
                AgentVerb::Limit,
                Resource::None,
                Target::Agent(agent()),
            )],
        )
        .is_err()
    );
    assert!(Operation::new(CatalogOperation::LimitAgent, operation.parts().to_vec()).is_err());
}

#[test]
fn hosted_exec_checks_agent_exec_on_the_agent_first_and_tool_invoke_on_the_tool() {
    let shapes = CatalogOperation::HostedExec.parts();
    assert_eq!(
        shapes.iter().map(class_and_verb).collect::<Vec<_>>(),
        vec![(Class::Agent, "exec"), (Class::Tool, "invoke")]
    );
    assert_eq!(shapes[0].targets, &[TargetKind::Agent]);
    assert_eq!(shapes[1].targets, &[TargetKind::Tool]);

    let operation = Operation::hosted_exec(agent(), tool(), "bash".to_string()).unwrap();
    assert_eq!(
        operation.parts(),
        &[
            OperationPart::new(AgentVerb::Exec, Resource::None, Target::Agent(agent())),
            OperationPart::new(
                ToolVerb::Invoke,
                Resource::Command("bash".to_string()),
                Target::Tool(tool())
            ),
        ]
    );
}

#[test]
fn a_hosted_exec_with_only_one_of_its_parts_is_refused() {
    let agent_part = OperationPart::new(AgentVerb::Exec, Resource::None, Target::Agent(agent()));
    let tool_part = OperationPart::new(
        ToolVerb::Invoke,
        Resource::Command("bash".to_string()),
        Target::Tool(tool()),
    );

    for parts in [vec![agent_part.clone()], vec![tool_part.clone()]] {
        assert!(matches!(
            Operation::new(CatalogOperation::HostedExec, parts),
            Err(OperationShapeError::PartCount { .. })
        ));
    }
    assert!(matches!(
        Operation::new(CatalogOperation::HostedExec, vec![tool_part, agent_part]),
        Err(OperationShapeError::Verb { index: 0, .. })
    ));
}

#[test]
fn tool_invocation_controls_and_tool_webhook_closing_target_the_invocation_or_the_webhook() {
    let tool_controls = [
        ToolVerb::Interrupt,
        ToolVerb::Resume,
        ToolVerb::CloseWebhook,
    ];
    let mut seen = BTreeSet::new();
    for operation in CatalogOperation::ALL {
        for shape in operation.parts() {
            let Verb::Tool(verb) = shape.verb else {
                continue;
            };
            if !tool_controls.contains(&verb) {
                continue;
            }
            seen.insert(verb.name());
            assert!(
                shape
                    .targets
                    .iter()
                    .all(|t| matches!(t, TargetKind::Invocation | TargetKind::Webhook)),
                "{operation} checks tool : {} on {:?}, not on the invocation or the webhook",
                verb.name(),
                shape.targets
            );
        }
    }
    assert_eq!(
        seen,
        BTreeSet::from(["interrupt", "resume", "close-webhook"]),
        "the catalog must hold every tool control"
    );

    assert!(matches!(
        Operation::single(
            CatalogOperation::InterruptToolInvocation,
            Resource::None,
            Target::Tool(tool())
        ),
        Err(OperationShapeError::Target { .. })
    ));
    assert!(
        Operation::single(
            CatalogOperation::InterruptToolInvocation,
            Resource::None,
            Target::Invocation(tool_invocation())
        )
        .is_ok()
    );
    assert!(
        Operation::single(
            CatalogOperation::CloseToolWebhook,
            Resource::None,
            Target::Webhook(tool_webhook())
        )
        .is_ok()
    );
}

#[test]
fn parts_on_designated_targets_come_before_the_other_parts() {
    let designated =
        |shape: &PartShape| shape.targets.iter().all(|t| t.designated_kind().is_some());
    for operation in CatalogOperation::ALL {
        let parts = operation.parts();
        if let Some(first_other) = parts.iter().position(|shape| !designated(shape)) {
            assert!(
                parts[first_other..].iter().all(|shape| !designated(shape)),
                "{operation} checks a part on a designated target after another part"
            );
        }
    }
}

#[test]
fn requests_round_trip_through_json_and_desert() {
    let hosted_exec = AuthorizationRequest::new(
        sample_caller(),
        Operation::hosted_exec(agent(), tool(), "bash".to_string()).unwrap(),
    )
    .with_invocation(InvocationTarget {
        invocation_id: InvocationId(Uuid::from_u128(0x2b)),
        owner: InvocationOwner::Agent(agent()),
    })
    .with_presented(every_presented_input());

    let close_webhook = AuthorizationRequest::new(
        sample_caller(),
        Operation::single(
            CatalogOperation::CloseToolWebhook,
            Resource::None,
            Target::Webhook(tool_webhook()),
        )
        .unwrap(),
    )
    .on_authority_of(account_principal());

    let retry = AuthorizationRequest::new(
        sample_caller(),
        Operation::new(
            CatalogOperation::RetryToolInvocation,
            vec![
                OperationPart::new(
                    InvocationVerb::Read,
                    Resource::None,
                    Target::Invocation(tool_invocation()),
                ),
                OperationPart::new(
                    ToolVerb::Invoke,
                    Resource::Command("summary".to_string()),
                    Target::Tool(tool()),
                ),
            ],
        )
        .unwrap(),
    );

    let create = AuthorizationRequest::new(
        sample_caller(),
        Operation::single(
            CatalogOperation::CreateAgent,
            Resource::None,
            Target::Agent(AgentTarget {
                fingerprint: None,
                ..agent()
            }),
        )
        .unwrap(),
    );

    let send_to_tool_promise = AuthorizationRequest::new(
        sample_caller(),
        Operation::single(
            CatalogOperation::SendToPromise,
            Resource::None,
            Target::Promise(tool_promise()),
        )
        .unwrap(),
    );

    for request in [
        hosted_exec,
        close_webhook,
        retry,
        create,
        send_to_tool_promise,
    ] {
        assert_eq!(round_trip_json(&request), request);
        assert_eq!(round_trip_desert(&request), request);
    }
}

#[test]
fn an_operation_whose_parts_do_not_match_the_catalog_does_not_decode() {
    let hosted_exec = Operation::hosted_exec(agent(), tool(), "bash".to_string()).unwrap();
    let mut json = serde_json::to_value(&hosted_exec).unwrap();
    json["parts"].as_array_mut().unwrap().pop();

    assert!(serde_json::from_value::<Operation>(json).is_err());
}

/// `agent()` with another agent ID, in the same environment.
fn other_agent() -> AgentTarget {
    AgentTarget {
        agent_id: AgentId::from_parts(7, 0xb2),
        ..agent()
    }
}

/// The tool `admin`, in the environment of `tool()`.
fn other_tool() -> ToolTarget {
    ToolTarget {
        tool_name: ToolName::try_from("admin").unwrap(),
        ..tool()
    }
}

/// `tool()` in another environment than `agent()`.
fn tool_of_another_environment() -> ToolTarget {
    ToolTarget {
        environment_id: EnvironmentId(Uuid::from_u128(0xbad)),
        ..tool()
    }
}

fn agent_invocation() -> InvocationTarget {
    InvocationTarget {
        invocation_id: InvocationId(Uuid::from_u128(0x2b)),
        owner: InvocationOwner::Agent(agent()),
    }
}

fn account_target(id: u128) -> Target {
    Target::Account(AccountTarget {
        account_id: AccountId(Uuid::from_u128(id)),
    })
}

/// Each linked operation, with parts that have what its links ask for, and the same parts with
/// one target changed, so that a link fails.
fn linked_operations() -> Vec<(CatalogOperation, Vec<OperationPart>, Vec<OperationPart>)> {
    let send = |invocation: InvocationTarget| {
        OperationPart::new(
            InvocationVerb::Send,
            Resource::None,
            Target::Invocation(invocation),
        )
    };
    let read = |invocation: InvocationTarget| {
        OperationPart::new(
            InvocationVerb::Read,
            Resource::None,
            Target::Invocation(invocation),
        )
    };
    let exec = |agent: AgentTarget| {
        OperationPart::new(AgentVerb::Exec, Resource::None, Target::Agent(agent))
    };
    let invoke_tool = |tool: ToolTarget| {
        OperationPart::new(
            ToolVerb::Invoke,
            Resource::Command("run".to_string()),
            Target::Tool(tool),
        )
    };
    let invoke_agent = |agent: AgentTarget| {
        OperationPart::new(
            AgentVerb::Invoke,
            Resource::Method("m".to_string()),
            Target::Agent(agent),
        )
    };
    let view_agent = |agent: AgentTarget| {
        OperationPart::new(AgentVerb::View, Resource::None, Target::Agent(agent))
    };
    let view_tool =
        |tool: ToolTarget| OperationPart::new(ToolVerb::View, Resource::None, Target::Tool(tool));
    let set_expiry = |account: Target| {
        OperationPart::new(AccountVerb::SetOverrideExpiry, Resource::None, account)
    };
    let update_usage =
        |account: Target| OperationPart::new(AccountUsageVerb::Update, Resource::None, account);
    vec![
        // Input to an invocation of tool `report`, with the repeated admission on tool `admin`.
        (
            CatalogOperation::SendToolInput,
            vec![send(tool_invocation()), invoke_tool(tool())],
            vec![send(tool_invocation()), invoke_tool(other_tool())],
        ),
        // Input to a hosted invocation of agent A, with `exec` on agent B.
        (
            CatalogOperation::SendHostedExecInput,
            vec![send(agent_invocation()), exec(agent()), invoke_tool(tool())],
            vec![
                send(agent_invocation()),
                exec(other_agent()),
                invoke_tool(tool()),
            ],
        ),
        // The same input, with a tool of another environment.
        (
            CatalogOperation::SendHostedExecInput,
            vec![send(agent_invocation()), exec(agent()), invoke_tool(tool())],
            vec![
                send(agent_invocation()),
                exec(agent()),
                invoke_tool(tool_of_another_environment()),
            ],
        ),
        // A retry of an invocation of agent A, with `invoke` on agent B.
        (
            CatalogOperation::RetryAgentInvocation,
            vec![read(agent_invocation()), invoke_agent(agent())],
            vec![read(agent_invocation()), invoke_agent(other_agent())],
        ),
        // A retry of an invocation of tool `report`, with `invoke` on tool `admin`.
        (
            CatalogOperation::RetryToolInvocation,
            vec![read(tool_invocation()), invoke_tool(tool())],
            vec![read(tool_invocation()), invoke_tool(other_tool())],
        ),
        // Hosted exec with the agent and the tool in different environments.
        (
            CatalogOperation::HostedExec,
            vec![exec(agent()), invoke_tool(tool())],
            vec![exec(agent()), invoke_tool(tool_of_another_environment())],
        ),
        // The description of a tool bound to an agent, with a tool of another environment.
        (
            CatalogOperation::ViewHostedTool,
            vec![view_agent(agent()), view_tool(tool())],
            vec![
                view_agent(agent()),
                view_tool(tool_of_another_environment()),
            ],
        ),
        // An override expiry on one account, with the usage update on another.
        (
            CatalogOperation::SetOverrideExpiry,
            vec![
                set_expiry(account_target(0xa1)),
                update_usage(account_target(0xa1)),
            ],
            vec![
                set_expiry(account_target(0xa1)),
                update_usage(account_target(0xa2)),
            ],
        ),
    ]
}

#[test]
fn the_parts_of_one_operation_name_one_entity() {
    for (operation, matched, mismatched) in linked_operations() {
        let built = Operation::new(operation, matched).unwrap_or_else(|error| {
            panic!("{operation} refused parts that name one entity: {error}")
        });
        assert_eq!(round_trip_json(&built), built);
        assert_eq!(round_trip_desert(&built), built);

        assert!(
            matches!(
                Operation::new(operation, mismatched.clone()),
                Err(OperationShapeError::Link { .. })
            ),
            "{operation} accepted parts that name different entities"
        );

        // The JSON decoder refuses the same parts.
        let mut json = serde_json::to_value(&built).unwrap();
        json["parts"] = serde_json::to_value(&mismatched).unwrap();
        assert!(
            serde_json::from_value::<Operation>(json).is_err(),
            "the JSON decoder accepted {operation} with parts that name different entities"
        );

        // So does the desert decoder.
        let bytes = desert_rust::serialize_to_byte_vec(&OperationRecord {
            name: operation,
            parts: mismatched,
        })
        .unwrap();
        assert!(
            desert_rust::deserialize::<Operation>(&bytes).is_err(),
            "the desert decoder accepted {operation} with parts that name different entities"
        );
    }

    // The hosted-exec constructor checks the same link.
    assert!(matches!(
        Operation::hosted_exec(agent(), tool_of_another_environment(), "run".to_string()),
        Err(OperationShapeError::Link {
            link: PartLink::SameEnvironment(0, 1),
            ..
        })
    ));
}

fn linked_parts(link: PartLink) -> (usize, usize) {
    match link {
        PartLink::OwnedBy(first, second)
        | PartLink::SameEnvironment(first, second)
        | PartLink::SameTarget(first, second) => (first, second),
    }
}

#[test]
fn every_link_compares_two_parts_of_the_kinds_that_it_names() {
    for operation in CatalogOperation::ALL {
        let shapes = operation.parts();
        for link in operation.links() {
            let (first, second) = linked_parts(*link);
            assert!(
                first < shapes.len() && second < shapes.len() && first != second,
                "{operation}: {link:?} names a missing part"
            );
            let (first, second) = (shapes[first], shapes[second]);
            let fits = match link {
                PartLink::OwnedBy(..) => {
                    matches!(first.targets, [TargetKind::Invocation])
                        && match first.owners {
                            [OwnerKind::Agent] => matches!(second.targets, [TargetKind::Agent]),
                            [OwnerKind::Tool] => matches!(second.targets, [TargetKind::Tool]),
                            _ => false,
                        }
                }
                PartLink::SameEnvironment(..) => {
                    matches!(first.targets, [TargetKind::Agent])
                        && matches!(second.targets, [TargetKind::Tool])
                }
                PartLink::SameTarget(..) => first.targets == second.targets,
            };
            assert!(fits, "{operation}: {link:?} compares parts of other kinds");
        }
    }
}

#[test]
fn every_part_of_an_operation_with_several_parts_is_linked_except_for_task_input() {
    for operation in CatalogOperation::ALL {
        let parts = operation.parts().len();
        if parts < 2 || *operation == CatalogOperation::SendTaskInput {
            continue;
        }
        let linked: BTreeSet<usize> = operation
            .links()
            .iter()
            .flat_map(|link| {
                let (first, second) = linked_parts(*link);
                [first, second]
            })
            .collect();
        assert_eq!(
            linked,
            (0..parts).collect::<BTreeSet<_>>(),
            "{operation} has a part that no link reaches"
        );
    }
    // No target holds the task's pending input promise, so the deciding service checks it.
    assert!(CatalogOperation::SendTaskInput.links().is_empty());
}

#[test]
fn a_listing_decides_each_row_as_its_row_operation() {
    let environment = Target::Environment(EnvironmentTarget {
        account_id: AccountId(Uuid::from_u128(0xacc0)),
        application_id: ApplicationId(Uuid::from_u128(0xa0)),
        environment_id: EnvironmentId(Uuid::from_u128(0xe0)),
    });
    let agents = Operation::single(
        CatalogOperation::ListAgents,
        Resource::None,
        environment.clone(),
    )
    .unwrap();
    let invocations = Operation::single(
        CatalogOperation::ListInvocations,
        Resource::None,
        environment,
    )
    .unwrap();

    // An agent listing decides each agent as `view-agent`.
    assert_eq!(
        agents.row(Target::Agent(agent())).unwrap(),
        Operation::single(
            CatalogOperation::ViewAgent,
            Resource::None,
            Target::Agent(agent())
        )
        .unwrap()
    );
    // An invocation listing decides each invocation as `read-invocation`.
    assert_eq!(
        invocations
            .row(Target::Invocation(tool_invocation()))
            .unwrap(),
        Operation::single(
            CatalogOperation::ReadInvocation,
            Resource::None,
            Target::Invocation(tool_invocation())
        )
        .unwrap()
    );

    // A row of another kind is refused.
    assert!(matches!(
        agents.row(Target::Invocation(tool_invocation())),
        Err(OperationShapeError::Target { .. })
    ));
    assert!(matches!(
        invocations.row(Target::Agent(agent())),
        Err(OperationShapeError::Target { .. })
    ));

    // An operation that is not a listing has no rows.
    let view = Operation::single(
        CatalogOperation::ViewAgent,
        Resource::None,
        Target::Agent(agent()),
    )
    .unwrap();
    assert!(matches!(
        view.row(Target::Agent(agent())),
        Err(OperationShapeError::NoRows { .. })
    ));

    // The listing itself still takes only its scope, never a row.
    assert!(
        Operation::single(
            CatalogOperation::ListAgents,
            Resource::None,
            Target::Agent(agent())
        )
        .is_err()
    );
}

#[test]
fn a_row_operation_has_the_verb_of_its_listing_and_its_resource_or_one_of_its_resources() {
    let listings: Vec<CatalogOperation> = CatalogOperation::ALL
        .iter()
        .copied()
        .filter(|operation| operation.row_operation().is_some())
        .collect();
    assert_eq!(
        listings,
        vec![
            CatalogOperation::ListInvocations,
            CatalogOperation::ListAgents,
            CatalogOperation::ListApplications,
            CatalogOperation::ListEnvironments,
            CatalogOperation::ListVisibleEnvironments,
            CatalogOperation::ListComponents,
            CatalogOperation::ListHostRegistrations,
            CatalogOperation::ListHttpApiDeployments,
            CatalogOperation::ListMcpDeployments,
            CatalogOperation::ListPermissionShares,
            CatalogOperation::ListResourceDefinitions,
            CatalogOperation::ListRetryPolicies,
            CatalogOperation::ListSecuritySchemes,
        ]
    );
    for listing in listings {
        let row = listing.row_operation().unwrap();
        match (listing.parts(), row.parts()) {
            ([listing_part], [row_part]) => {
                assert_eq!(row_part.verb, listing_part.verb, "{listing}");
                // A listing of every resource decides each row on the one resource it is.
                let expected = match listing_part.resource {
                    ResourceKind::All => ResourceKind::Name,
                    resource => resource,
                };
                assert_eq!(row_part.resource, expected, "{listing}");
                assert!(row.row_operation().is_none(), "{row} has rows of its own");
            }
            _ => panic!("{listing} and its row operation {row} must have one part each"),
        }
    }
}

#[test]
fn a_listing_of_every_resource_decides_each_row_on_its_own_resource() {
    let environment = Target::Environment(EnvironmentTarget {
        account_id: AccountId(Uuid::from_u128(0xacc0)),
        application_id: ApplicationId(Uuid::from_u128(0xa0)),
        environment_id: EnvironmentId(Uuid::from_u128(0xe0)),
    });
    let hosts = Operation::single(
        CatalogOperation::ListHostRegistrations,
        Resource::All,
        environment.clone(),
    )
    .unwrap();

    // Each row names its own host, and two rows stay apart.
    let host = |name: &str| Resource::Name(name.to_string());
    for name in ["api.example.com", "www.example.com"] {
        assert_eq!(
            hosts
                .row_with_resource(environment.clone(), host(name))
                .unwrap(),
            Operation::single(
                CatalogOperation::ViewHostRegistration,
                host(name),
                environment.clone()
            )
            .unwrap()
        );
    }

    // Copying the listing's `All` into a row is refused: no row is every host.
    assert!(matches!(
        hosts.row(environment.clone()),
        Err(OperationShapeError::Resource {
            expected: ResourceKind::Name,
            actual: ResourceKind::All,
            ..
        })
    ));
    // A row resource of another kind, or a row of another target kind, is refused.
    assert!(matches!(
        hosts.row_with_resource(environment.clone(), Resource::Revision(3)),
        Err(OperationShapeError::Resource { .. })
    ));
    assert!(matches!(
        hosts.row_with_resource(Target::Agent(agent()), host("api.example.com")),
        Err(OperationShapeError::Target { .. })
    ));
    // An operation that is not a listing has no rows, whatever the resource.
    let view = Operation::single(
        CatalogOperation::ViewHostRegistration,
        host("api.example.com"),
        environment.clone(),
    )
    .unwrap();
    assert!(matches!(
        view.row_with_resource(environment, host("api.example.com")),
        Err(OperationShapeError::NoRows { .. })
    ));
}

#[test]
fn component_targets_name_their_environment_and_round_trip() {
    let environment = EnvironmentTarget {
        account_id: AccountId(Uuid::from_u128(0xacc0)),
        application_id: ApplicationId(Uuid::from_u128(0xa0)),
        environment_id: EnvironmentId(Uuid::from_u128(0xe0)),
    };
    let component = Target::Component(ComponentTarget {
        environment,
        component_name: crate::base_model::component::ComponentName("shop".to_string()),
    });
    assert_eq!(round_trip_json(&component), component);
    assert_eq!(round_trip_desert(&component), component);
    assert_eq!(component.owner_kind(), None);
    assert_eq!(component.kind().designated_kind(), None);

    // A revision read names the revision as its resource; the component target holds no
    // revision.
    let revision = Operation::single(
        CatalogOperation::ViewComponentRevision,
        Resource::Revision(7),
        component.clone(),
    )
    .unwrap();
    assert_eq!(round_trip_desert(&revision), revision);
    assert!(
        Operation::single(
            CatalogOperation::ViewComponentRevision,
            Resource::None,
            component.clone()
        )
        .is_err()
    );
}

#[test]
fn grantors_keep_every_ancestor_and_presenting_token_through_json_and_desert() {
    let long_chain: Vec<CardId> = (0..300).map(|n| CardId(Uuid::from_u128(n))).collect();
    let grantors = Grantors {
        cards: vec![
            GrantorCard {
                card_id: CardId(Uuid::from_u128(0xa1)),
                ancestors: vec![],
                presented_by: None,
            },
            GrantorCard {
                card_id: CardId(Uuid::from_u128(0xa2)),
                ancestors: vec![CardId(Uuid::from_u128(0xb1)), CardId(Uuid::from_u128(0xb2))],
                presented_by: Some(CardTokenId(Uuid::from_u128(0x70c1))),
            },
            GrantorCard {
                card_id: CardId(Uuid::from_u128(0xa3)),
                ancestors: long_chain.clone(),
                presented_by: Some(CardTokenId(Uuid::from_u128(0x70c2))),
            },
        ],
    };

    for decoded in [round_trip_json(&grantors), round_trip_desert(&grantors)] {
        assert_eq!(decoded, grantors);
        assert_eq!(decoded.cards[2].ancestors, long_chain);
        assert_eq!(
            decoded.cards[1].presented_by,
            Some(CardTokenId(Uuid::from_u128(0x70c1)))
        );
        assert_eq!(decoded.cards[0].presented_by, None);
    }
}

#[test]
fn decisions_round_trip_through_json_and_desert() {
    let decisions = [
        Decision::Allow(Grantors {
            cards: vec![GrantorCard {
                card_id: CardId(Uuid::from_u128(0xa1)),
                ancestors: vec![CardId(Uuid::from_u128(0xb1))],
                presented_by: Some(CardTokenId(Uuid::from_u128(0x70c1))),
            }],
        }),
        Decision::Deny(Denial::SignInRequired { scheme: None }),
        Decision::Deny(Denial::SignInRequired {
            scheme: Some(SecuritySchemeId(Uuid::from_u128(0x5c))),
        }),
        Decision::Deny(Denial::LooksUnknown {
            kind: DesignatedKind::Agent,
        }),
        Decision::Deny(Denial::Forbidden {
            missing_grant: Some(GrantText("tool(?env/report) @ * : invoke : *".to_string())),
        }),
        Decision::Deny(Denial::Forbidden {
            missing_grant: None,
        }),
        Decision::Deny(Denial::SelfTarget),
    ];

    for decision in decisions {
        assert_eq!(round_trip_json(&decision), decision);
        assert_eq!(round_trip_desert(&decision), decision);
    }
}

#[test]
fn a_request_decides_on_the_immediate_caller_unless_another_authority_is_named() {
    let operation = Operation::single(
        CatalogOperation::ViewAgent,
        Resource::None,
        Target::Agent(agent()),
    )
    .unwrap();

    let request = AuthorizationRequest::new(sample_caller(), operation);
    assert!(request.principal.same_record(&sample_caller().immediate));

    let placement = request.on_authority_of(account_principal());
    assert!(placement.principal.same_record(&account_principal()));
    assert_eq!(placement.caller, sample_caller());
}

#[test]
fn debug_output_never_shows_a_presented_token_value() {
    let text = format!("{:?}", every_presented_input());
    assert!(!text.contains("golem_ct_first"));
    assert!(!text.contains("golem_ct_second"));
}

#[test]
fn socket_destinations_keep_the_address_the_host_flag_and_the_linked_names() {
    let socket = Resource::Destination(Destination::Socket {
        address: IpAddress("2001:db8::5".parse::<IpAddr>().unwrap()),
        port: 443,
        this_host: false,
        hostnames: vec![
            "api.example.com".to_string(),
            "edge.example.com".to_string(),
        ],
    });
    let host_port = Resource::Destination(Destination::HostPort {
        host: "api.example.com".to_string(),
        port: None,
    });

    for resource in [socket, host_port] {
        assert_eq!(resource.kind(), ResourceKind::Destination);
        assert_eq!(round_trip_json(&resource), resource);
        assert_eq!(round_trip_desert(&resource), resource);
    }
}

#[test]
fn entity_targets_must_have_the_owner_kind_that_the_catalog_names() {
    let agent_invocation = InvocationTarget {
        invocation_id: InvocationId(Uuid::from_u128(0x2b)),
        owner: InvocationOwner::Agent(agent()),
    };
    let agent_webhook = EntityTarget {
        id: EntityIdText("webhook_ag3nt".to_string()),
        owner: Owner::Agent(agent()),
    };

    // A tool invocation that runs inside an agent belongs to the agent, so the tool's controls and
    // the tool's oplog reads do not reach it.
    for operation in [
        CatalogOperation::InterruptToolInvocation,
        CatalogOperation::ResumeToolInvocation,
        CatalogOperation::ReadToolInvocationOplog,
    ] {
        assert!(
            matches!(
                Operation::single(
                    operation,
                    Resource::None,
                    Target::Invocation(agent_invocation.clone())
                ),
                Err(OperationShapeError::Owner { .. })
            ),
            "{operation} accepted an invocation that an agent owns"
        );
        assert!(
            Operation::single(
                operation,
                Resource::None,
                Target::Invocation(tool_invocation())
            )
            .is_ok(),
            "{operation} refused an invocation that a tool owns"
        );
    }

    assert!(matches!(
        Operation::single(
            CatalogOperation::CloseToolWebhook,
            Resource::None,
            Target::Webhook(agent_webhook.clone())
        ),
        Err(OperationShapeError::Owner { .. })
    ));
    assert!(matches!(
        Operation::single(
            CatalogOperation::CloseAgentWebhook,
            Resource::None,
            Target::Webhook(tool_webhook())
        ),
        Err(OperationShapeError::Owner { .. })
    ));
    assert!(
        Operation::single(
            CatalogOperation::CloseAgentWebhook,
            Resource::None,
            Target::Webhook(agent_webhook)
        )
        .is_ok()
    );

    // An entry that names no owner kinds accepts any owner.
    for invocation in [agent_invocation, tool_invocation()] {
        assert!(
            Operation::single(
                CatalogOperation::ReadInvocation,
                Resource::None,
                Target::Invocation(invocation)
            )
            .is_ok()
        );
    }
}

#[test]
fn invocation_listing_and_task_read_and_cancel_are_in_the_catalog() {
    let environment = Target::Environment(EnvironmentTarget {
        account_id: AccountId(Uuid::from_u128(0xacc0)),
        application_id: ApplicationId(Uuid::from_u128(0xa0)),
        environment_id: EnvironmentId(Uuid::from_u128(0xe0)),
    });
    for owner in [Target::Agent(agent()), Target::Tool(tool()), environment] {
        let listing =
            Operation::single(CatalogOperation::ListInvocations, Resource::None, owner).unwrap();
        assert_eq!(
            listing.parts()[0].verb,
            Verb::Invocation(InvocationVerb::Read)
        );
    }

    let task = Target::Task(EntityTarget {
        id: EntityIdText("task_7".to_string()),
        owner: Owner::Invocation(tool_invocation()),
    });
    for (operation, verb) in [
        (CatalogOperation::ReadTask, InvocationVerb::Read),
        (CatalogOperation::CancelTask, InvocationVerb::Cancel),
    ] {
        let built = Operation::single(operation, Resource::None, task.clone()).unwrap();
        assert_eq!(built.parts()[0].verb, Verb::Invocation(verb));
    }
}

#[test]
fn task_input_needs_invocation_read_on_the_task_and_promise_send_on_its_input_promise() {
    let task = Target::Task(EntityTarget {
        id: EntityIdText("task_7".to_string()),
        owner: Owner::Agent(agent()),
    });
    let input_promise = Target::Promise(agent_promise());

    assert_eq!(
        CatalogOperation::SendTaskInput
            .parts()
            .iter()
            .map(class_and_verb)
            .collect::<Vec<_>>(),
        vec![(Class::Invocation, "read"), (Class::Promise, "send")]
    );
    let operation = Operation::new(
        CatalogOperation::SendTaskInput,
        vec![
            OperationPart::new(InvocationVerb::Read, Resource::None, task.clone()),
            OperationPart::new(PromiseVerb::Send, Resource::None, input_promise),
        ],
    )
    .unwrap();
    assert_eq!(operation.parts()[0].target, task);

    // No invocation grant alone continues a task: the promise part is always there.
    assert!(matches!(
        Operation::single(
            CatalogOperation::SendTaskInput,
            Resource::None,
            task.clone()
        ),
        Err(OperationShapeError::PartCount { .. })
    ));
    assert!(matches!(
        Operation::new(
            CatalogOperation::SendTaskInput,
            vec![OperationPart::new(
                InvocationVerb::Send,
                Resource::None,
                task
            )],
        ),
        Err(OperationShapeError::PartCount { .. })
    ));
}

/// A promise that an agent created, with today's promise ID in its text form.
fn agent_promise() -> PromiseTarget {
    let promise_id = PromiseId {
        agent_id: agent().agent_id,
        fingerprint: fingerprint(),
        oplog_idx: OplogIndex::from_u64(42),
    };
    PromiseTarget {
        id: EntityIdText(promise_id.to_string()),
        owner: PromiseOwner::Agent(agent()),
    }
}

#[test]
fn a_promise_is_owned_by_the_agent_or_the_tool_invocation_that_created_it() {
    let by_agent = Target::Promise(agent_promise());
    let by_tool_invocation = Target::Promise(tool_promise());

    assert_eq!(by_agent.owner_kind(), Some(OwnerKind::Agent));
    assert_eq!(by_tool_invocation.owner_kind(), Some(OwnerKind::Invocation));

    for promise in [by_agent, by_tool_invocation] {
        let send = Operation::single(
            CatalogOperation::SendToPromise,
            Resource::None,
            promise.clone(),
        )
        .unwrap();
        assert_eq!(send.parts()[0].target, promise);
        assert_eq!(round_trip_json(&promise), promise);
        assert_eq!(round_trip_desert(&promise), promise);
    }
}

fn position_in_catalog(operation: CatalogOperation) -> usize {
    CatalogOperation::ALL
        .iter()
        .position(|each| *each == operation)
        .unwrap()
}

#[test]
fn a_methodless_upsert_asks_for_any_one_method_and_only_upsert_agent_takes_that_form() {
    // The new operation follows the last operation of the first catalog, so the encodings of the
    // others do not move.
    assert_eq!(
        position_in_catalog(CatalogOperation::UpsertAgent),
        position_in_catalog(CatalogOperation::ListCardTokens) + 1
    );
    assert_eq!(
        CatalogOperation::UpsertAgent
            .parts()
            .iter()
            .map(class_and_verb)
            .collect::<Vec<_>>(),
        vec![(Class::Agent, "invoke")]
    );
    let taking_any_one_method: Vec<CatalogOperation> = CatalogOperation::ALL
        .iter()
        .copied()
        .filter(|operation| {
            operation
                .parts()
                .iter()
                .any(|shape| shape.resource == ResourceKind::AnyOneMethod)
        })
        .collect();
    assert_eq!(taking_any_one_method, vec![CatalogOperation::UpsertAgent]);

    // An existing agent, and a keyed agent that does not exist yet.
    let new_agent = AgentTarget {
        fingerprint: None,
        ..agent()
    };
    for target in [agent(), new_agent] {
        let upsert = AuthorizationRequest::new(
            sample_caller(),
            Operation::single(
                CatalogOperation::UpsertAgent,
                Resource::AnyOneMethod,
                Target::Agent(target),
            )
            .unwrap(),
        );
        assert_eq!(round_trip_json(&upsert), upsert);
        assert_eq!(round_trip_desert(&upsert), upsert);
    }

    // invoke-agent stays exact: it refuses the weaker form.
    assert_eq!(
        Operation::single(
            CatalogOperation::InvokeAgent,
            Resource::AnyOneMethod,
            Target::Agent(agent())
        ),
        Err(OperationShapeError::Resource {
            operation: "invoke-agent",
            index: 0,
            expected: ResourceKind::Method,
            actual: ResourceKind::AnyOneMethod,
        })
    );
    // An upsert that calls a method uses invoke-agent, so upsert-agent refuses a method.
    assert!(matches!(
        Operation::single(
            CatalogOperation::UpsertAgent,
            Resource::Method("summary".to_string()),
            Target::Agent(agent())
        ),
        Err(OperationShapeError::Resource { .. })
    ));
}

type Shape = (
    Class,
    &'static str,
    ResourceKind,
    Vec<TargetKind>,
    Vec<OwnerKind>,
);

fn shapes(operation: CatalogOperation) -> Vec<Shape> {
    operation
        .parts()
        .iter()
        .map(|part| {
            (
                part.verb.class(),
                part.verb.name(),
                part.resource,
                part.targets.to_vec(),
                part.owners.to_vec(),
            )
        })
        .collect()
}

#[test]
fn input_to_a_running_tool_invocation_repeats_its_admission() {
    // Appended after upsert-agent, in this order.
    assert_eq!(
        position_in_catalog(CatalogOperation::SendToolInput),
        position_in_catalog(CatalogOperation::UpsertAgent) + 1
    );
    assert_eq!(
        position_in_catalog(CatalogOperation::SendHostedExecInput),
        position_in_catalog(CatalogOperation::UpsertAgent) + 2
    );

    let standalone: Vec<Shape> = vec![
        (
            Class::Invocation,
            "send",
            ResourceKind::None,
            vec![TargetKind::Invocation],
            vec![OwnerKind::Tool],
        ),
        (
            Class::Tool,
            "invoke",
            ResourceKind::Command,
            vec![TargetKind::Tool],
            vec![],
        ),
    ];
    assert_eq!(shapes(CatalogOperation::SendToolInput), standalone);
    let hosted: Vec<Shape> = vec![
        (
            Class::Invocation,
            "send",
            ResourceKind::None,
            vec![TargetKind::Invocation],
            vec![OwnerKind::Agent],
        ),
        (
            Class::Agent,
            "exec",
            ResourceKind::None,
            vec![TargetKind::Agent],
            vec![],
        ),
        (
            Class::Tool,
            "invoke",
            ResourceKind::Command,
            vec![TargetKind::Tool],
            vec![],
        ),
    ];
    assert_eq!(shapes(CatalogOperation::SendHostedExecInput), hosted);

    let agent_invocation = InvocationTarget {
        invocation_id: InvocationId(Uuid::from_u128(0x2b)),
        owner: InvocationOwner::Agent(agent()),
    };
    let standalone_input = |invocation: InvocationTarget, command: Resource| {
        Operation::new(
            CatalogOperation::SendToolInput,
            vec![
                OperationPart::new(
                    InvocationVerb::Send,
                    Resource::None,
                    Target::Invocation(invocation),
                ),
                OperationPart::new(ToolVerb::Invoke, command, Target::Tool(tool())),
            ],
        )
    };
    let hosted_input = |invocation: InvocationTarget| {
        Operation::new(
            CatalogOperation::SendHostedExecInput,
            vec![
                OperationPart::new(
                    InvocationVerb::Send,
                    Resource::None,
                    Target::Invocation(invocation),
                ),
                OperationPart::new(AgentVerb::Exec, Resource::None, Target::Agent(agent())),
                OperationPart::new(
                    ToolVerb::Invoke,
                    Resource::Command("bash".to_string()),
                    Target::Tool(tool()),
                ),
            ],
        )
    };

    // The tool part carries the command that the input goes to.
    let standalone_operation =
        standalone_input(tool_invocation(), Resource::Command("summary".to_string())).unwrap();
    assert_eq!(
        standalone_operation.parts()[1].resource,
        Resource::Command("summary".to_string())
    );
    let hosted_operation = hosted_input(agent_invocation.clone()).unwrap();
    assert_eq!(
        hosted_operation.parts()[2].resource,
        Resource::Command("bash".to_string())
    );
    for operation in [standalone_operation, hosted_operation] {
        let request = AuthorizationRequest::new(sample_caller(), operation);
        assert_eq!(round_trip_json(&request), request);
        assert_eq!(round_trip_desert(&request), request);
    }

    // A standalone input names a tool's invocation, and a hosted input an agent's.
    assert!(matches!(
        standalone_input(
            agent_invocation.clone(),
            Resource::Command("summary".to_string())
        ),
        Err(OperationShapeError::Owner { .. })
    ));
    assert!(matches!(
        hosted_input(tool_invocation()),
        Err(OperationShapeError::Owner { .. })
    ));
    // Tool admission is always repeated for a command, never for every command at once.
    assert!(matches!(
        standalone_input(tool_invocation(), Resource::All),
        Err(OperationShapeError::Resource { .. })
    ));
    // Hosted input never skips `agent : exec`.
    assert!(matches!(
        Operation::new(
            CatalogOperation::SendHostedExecInput,
            vec![
                OperationPart::new(
                    InvocationVerb::Send,
                    Resource::None,
                    Target::Invocation(agent_invocation),
                ),
                OperationPart::new(
                    ToolVerb::Invoke,
                    Resource::Command("bash".to_string()),
                    Target::Tool(tool()),
                ),
            ],
        ),
        Err(OperationShapeError::PartCount { .. })
    ));
}

#[test]
fn reading_another_agents_or_tools_config_or_env_vars_needs_view_on_it() {
    // Appended after send-hosted-exec-input, in this order.
    let inspections = [
        CatalogOperation::InspectAgentConfig,
        CatalogOperation::InspectAgentEnvVars,
        CatalogOperation::InspectToolConfig,
        CatalogOperation::InspectToolEnvVars,
    ];
    for (offset, operation) in inspections.iter().enumerate() {
        assert_eq!(
            position_in_catalog(*operation),
            position_in_catalog(CatalogOperation::SendHostedExecInput) + 1 + offset
        );
    }

    let on_agent: Vec<Shape> = vec![(
        Class::Agent,
        "view",
        ResourceKind::None,
        vec![TargetKind::Agent],
        vec![],
    )];
    let on_tool: Vec<Shape> = vec![(
        Class::Tool,
        "view",
        ResourceKind::None,
        vec![TargetKind::Tool],
        vec![],
    )];
    for (operation, target, other) in [
        (
            CatalogOperation::InspectAgentConfig,
            Target::Agent(agent()),
            Target::Tool(tool()),
        ),
        (
            CatalogOperation::InspectAgentEnvVars,
            Target::Agent(agent()),
            Target::Tool(tool()),
        ),
        (
            CatalogOperation::InspectToolConfig,
            Target::Tool(tool()),
            Target::Agent(agent()),
        ),
        (
            CatalogOperation::InspectToolEnvVars,
            Target::Tool(tool()),
            Target::Agent(agent()),
        ),
    ] {
        let expected = if matches!(target, Target::Agent(_)) {
            &on_agent
        } else {
            &on_tool
        };
        assert_eq!(&shapes(operation), expected);

        let request = AuthorizationRequest::new(
            sample_caller(),
            Operation::single(operation, Resource::None, target).unwrap(),
        );
        assert_eq!(round_trip_json(&request), request);
        assert_eq!(round_trip_desert(&request), request);

        // An agent's inspection never targets a tool, and a tool's never an agent.
        assert!(matches!(
            Operation::single(operation, Resource::None, other),
            Err(OperationShapeError::Target { .. })
        ));
    }
}

#[test]
fn tool_descriptions_and_live_agent_output_are_in_the_catalog() {
    // Appended after inspect-tool-env-vars, in this order.
    let appended = [
        CatalogOperation::ViewTool,
        CatalogOperation::ViewHostedTool,
        CatalogOperation::ReadAgentOutput,
    ];
    for (offset, operation) in appended.iter().enumerate() {
        assert_eq!(
            position_in_catalog(*operation),
            position_in_catalog(CatalogOperation::InspectToolEnvVars) + 1 + offset
        );
    }

    let view_tool: Shape = (
        Class::Tool,
        "view",
        ResourceKind::None,
        vec![TargetKind::Tool],
        vec![],
    );
    let view_agent: Shape = (
        Class::Agent,
        "view",
        ResourceKind::None,
        vec![TargetKind::Agent],
        vec![],
    );
    assert_eq!(shapes(CatalogOperation::ViewTool), vec![view_tool.clone()]);
    assert_eq!(
        shapes(CatalogOperation::ViewHostedTool),
        vec![view_agent, view_tool]
    );
    assert_eq!(
        CatalogOperation::ViewHostedTool.links(),
        &[PartLink::SameEnvironment(0, 1)]
    );
    // The live output connection names the agent, not one of its invocations.
    assert_eq!(
        shapes(CatalogOperation::ReadAgentOutput),
        vec![(
            Class::Invocation,
            "read",
            ResourceKind::None,
            vec![TargetKind::Agent],
            vec![],
        )]
    );
    assert!(matches!(
        Operation::single(
            CatalogOperation::ReadAgentOutput,
            Resource::None,
            Target::Invocation(agent_invocation()),
        ),
        Err(OperationShapeError::Target { .. })
    ));

    for operation in [
        Operation::single(
            CatalogOperation::ViewTool,
            Resource::None,
            Target::Tool(tool()),
        )
        .unwrap(),
        Operation::new(
            CatalogOperation::ViewHostedTool,
            vec![
                OperationPart::new(AgentVerb::View, Resource::None, Target::Agent(agent())),
                OperationPart::new(ToolVerb::View, Resource::None, Target::Tool(tool())),
            ],
        )
        .unwrap(),
        Operation::single(
            CatalogOperation::ReadAgentOutput,
            Resource::None,
            Target::Agent(agent()),
        )
        .unwrap(),
    ] {
        let request = AuthorizationRequest::new(sample_caller(), operation);
        assert_eq!(round_trip_json(&request), request);
        assert_eq!(round_trip_desert(&request), request);
    }
}

#[test]
fn a_forbidden_denial_names_its_grant_under_a_camel_case_key() {
    let json = serde_json::to_value(Denial::Forbidden {
        missing_grant: Some(GrantText("tool(?env/report) @ * : invoke : *".to_string())),
    })
    .unwrap();

    assert_eq!(json["missingGrant"], "tool(?env/report) @ * : invoke : *");
    assert!(json.get("missing_grant").is_none());
}

/// `ApiToken` -> `api-token`, for the debug names of the kind enums.
fn kebab(name: String) -> String {
    let mut out = String::new();
    for (index, c) in name.chars().enumerate() {
        if c.is_uppercase() {
            if index > 0 {
                out.push('-');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// The classes with their verbs, then the catalog with the parts of each operation, each in
/// encoding order.
fn render_catalog() -> String {
    let mut out = String::from("# Classes and their verbs, in encoding order.\n");
    for class in Class::ALL {
        let verbs: Vec<&str> = class.verbs().iter().map(|verb| verb.name()).collect();
        out.push_str(&format!("{class}: {}\n", verbs.join(" ")));
    }
    out.push_str(
        "\n# Operations, in encoding order. A part is `class : verb [resource] @ targets`, \
         with the allowed owner kinds in parentheses. After the parts, `linked by` names what \
         the parts must have in common, and `rows` names the operation that decides each row \
         of a listing.\n",
    );
    for operation in CatalogOperation::ALL {
        let parts: Vec<String> = operation
            .parts()
            .iter()
            .map(|shape| {
                let targets: Vec<String> = shape
                    .targets
                    .iter()
                    .map(|target| kebab(format!("{target:?}")))
                    .collect();
                let owners = if shape.owners.is_empty() {
                    String::new()
                } else {
                    let owners: Vec<String> = shape
                        .owners
                        .iter()
                        .map(|owner| kebab(format!("{owner:?}")))
                        .collect();
                    format!(" ({})", owners.join(" | "))
                };
                format!(
                    "{} [{}] @ {}{owners}",
                    shape.verb,
                    kebab(format!("{:?}", shape.resource)),
                    targets.join(" | ")
                )
            })
            .collect();
        let links: Vec<String> = operation
            .links()
            .iter()
            .map(|link| kebab(format!("{link:?}")))
            .collect();
        let links = if links.is_empty() {
            String::new()
        } else {
            format!(" ; linked by {}", links.join(", "))
        };
        let rows = operation
            .row_operation()
            .map(|row| format!(" ; rows {row}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "{operation}: {}{links}{rows}\n",
            parts.join(" ; ")
        ));
    }
    out
}

/// Any change to the catalog shows as a diff of this file in review. Check the change against the
/// spec, then accept it with `UPDATE_GOLDENFILES=1`. The binary encoding of classes, verbs and
/// operations is their position, so new entries go at the end of their lists:
/// `encoding.order.txt` and its test guard that.
#[test]
fn the_catalog_matches_its_golden_file() {
    let mut mint = Mint::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/goldenfiles"));
    let mut golden = mint
        .new_goldenfile("authority_catalog.txt")
        .expect("failed to create the catalog goldenfile handle");
    golden
        .write_all(render_catalog().as_bytes())
        .expect("failed to write the catalog goldenfile");
}

/// The committed order of the binary encoding. `UPDATE_GOLDENFILES` never rewrites it.
const ENCODING_ORDER: &str = include_str!("encoding.order.txt");

/// The classes, each with its verbs, and the catalog operations, each list in encoding order.
struct EncodingOrder {
    classes: Vec<(String, Vec<String>)>,
    operations: Vec<String>,
}

fn recorded_encoding_order() -> EncodingOrder {
    let mut classes = Vec::new();
    let mut operations = Vec::new();
    let mut section = "";
    for line in ENCODING_ORDER
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        if line.starts_with('[') {
            section = line;
        } else if section == "[classes and their verbs]" {
            let (class, verbs) = line.split_once(':').unwrap();
            classes.push((
                class.to_string(),
                verbs.split_whitespace().map(str::to_string).collect(),
            ));
        } else if section == "[operations]" {
            operations.push(line.to_string());
        } else {
            panic!("encoding.order.txt: a line outside a known section: {line}");
        }
    }
    EncodingOrder {
        classes,
        operations,
    }
}

fn current_encoding_order() -> EncodingOrder {
    EncodingOrder {
        classes: Class::ALL
            .iter()
            .map(|class| {
                (
                    class.name().to_string(),
                    class
                        .verbs()
                        .iter()
                        .map(|verb| verb.name().to_string())
                        .collect(),
                )
            })
            .collect(),
        operations: CatalogOperation::ALL
            .iter()
            .map(|operation| operation.name().to_string())
            .collect(),
    }
}

/// The first recorded entry that the current list does not hold at the same position.
fn first_change(recorded: &[String], current: &[String]) -> Option<String> {
    recorded
        .iter()
        .enumerate()
        .find_map(|(index, name)| match current.get(index) {
            Some(now) if now == name => None,
            Some(now) => Some(format!("position {index} holds `{now}`, not `{name}`")),
            None => Some(format!("`{name}` at position {index} is gone")),
        })
}

fn class_names(classes: &[(String, Vec<String>)]) -> Vec<String> {
    classes.iter().map(|(class, _)| class.clone()).collect()
}

#[test]
fn classes_verbs_and_operations_only_grow_at_the_end_of_their_lists() {
    let recorded = recorded_encoding_order();
    let current = current_encoding_order();

    let mut changes = Vec::new();
    if let Some(change) = first_change(
        &class_names(&recorded.classes),
        &class_names(&current.classes),
    ) {
        changes.push(format!("classes: {change}"));
    }
    for ((class, recorded_verbs), (_, current_verbs)) in
        recorded.classes.iter().zip(&current.classes)
    {
        if let Some(change) = first_change(recorded_verbs, current_verbs) {
            changes.push(format!("verbs of `{class}`: {change}"));
        }
    }
    if let Some(change) = first_change(&recorded.operations, &current.operations) {
        changes.push(format!("operations: {change}"));
    }

    assert!(
        changes.is_empty(),
        "The binary encoding of classes, verbs and operations is their position: add new entries \
         at the end of their list, never in the middle, and never remove or rename one. Then add \
         them at the end of the same list in encoding.order.txt by hand. Changed: {}",
        changes.join("; ")
    );
}

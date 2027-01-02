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

use super::{AgentCall, AgentCallKind};
use crate::base_model::OplogIndex;
use crate::base_model::oplog::{DurableInvocationId, PublicDurableFunctionType};
use crate::model::oplog::host_functions::{
    GolemRpcWasmRpcInvokeAndAwaitResult, GolemRpcWasmRpcSchedule, GolemRpcWasmRpcTrigger,
};
use crate::model::oplog::payload::types::{SerializableDateTime, SerializableRpcError};
use crate::model::oplog::public_oplog_entry::{EndParams, StartParams};
use crate::model::oplog::{
    HostPayloadPair, HostRequest, HostRequestGolemRpcInvoke,
    HostRequestGolemRpcScheduledInvocation, HostResponse, HostResponseGolemRpcInvocationAccepted,
};
use crate::model::{
    AgentFingerprint, AgentId, IdempotencyKey, InvocationRequestKey, OwnedInvocationId, Timestamp,
};
use crate::schema::SchemaValue;
use golem_schema::Empty;
use test_r::test;
use uuid::Uuid;

const METHOD: &str = "charge";

fn callee() -> AgentId {
    AgentId(Uuid::from_u128(0x2222))
}

fn fingerprint() -> AgentFingerprint {
    AgentFingerprint(Uuid::from_u128(0x3333))
}

/// The key that the caller derives from its invocation and the call's `Start` index.
fn call_key() -> IdempotencyKey {
    IdempotencyKey::from_uuid(Uuid::from_u128(0x4444))
}

/// The invocation ID that the callee records when it accepts the call: it finalizes the
/// request key that the call sent with its own agent ID, its own fingerprint and the method.
fn recorded_by_callee() -> OwnedInvocationId {
    InvocationRequestKey::Internal(call_key()).finalize(callee(), fingerprint(), METHOD)
}

fn start(fqfn: &str, request: HostRequest) -> StartParams {
    StartParams {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name: fqfn.to_string(),
        invocation_id: Some(DurableInvocationId::new(OplogIndex::from_u64(7), 0)),
        observational_owner: None,
        request: Some(request.into_typed_schema_value().unwrap()),
        durable_function_type: PublicDurableFunctionType::WriteRemote(Empty {}),
        span_started: None,
        denial: None,
    }
}

fn end(response: HostResponse) -> EndParams {
    EndParams {
        timestamp: Timestamp::now_utc(),
        start_index: OplogIndex::from_u64(8),
        response: Some(response.into_typed_schema_value().unwrap()),
        forced_commit: false,
        span_finished: None,
        span_attributes: None,
    }
}

fn invoke_request() -> HostRequest {
    HostRequest::GolemRpcInvoke(HostRequestGolemRpcInvoke {
        remote_agent_id: callee(),
        request_key: InvocationRequestKey::Internal(call_key()),
        method_name: METHOD.to_string(),
        input: SchemaValue::Tuple { elements: vec![] },
        logical_streaming_origin: None,
        remote_agent_type: None,
        remote_agent_parameters: None,
        scope_card: None,
        ancestors: Default::default(),
    })
}

fn schedule_request() -> HostRequest {
    HostRequest::GolemRpcScheduledInvocation(HostRequestGolemRpcScheduledInvocation {
        remote_agent_id: callee(),
        request_key: InvocationRequestKey::Internal(call_key()),
        method_name: METHOD.to_string(),
        input: SchemaValue::Tuple { elements: vec![] },
        datetime: SerializableDateTime {
            seconds: 1_800_000_000,
            nanoseconds: 0,
        },
        remote_agent_type: None,
        remote_agent_parameters: None,
    })
}

fn accepted(result: Result<OwnedInvocationId, SerializableRpcError>) -> HostResponse {
    HostResponse::GolemRpcInvocationAccepted(HostResponseGolemRpcInvocationAccepted { result })
}

#[test]
fn an_awaited_call_derives_the_id_that_the_callee_records() {
    let call = AgentCall::from_start(&start(
        GolemRpcWasmRpcInvokeAndAwaitResult::FQFN,
        invoke_request(),
    ))
    .unwrap()
    .unwrap();
    assert_eq!(call.kind, AgentCallKind::Await);
    assert_eq!(call.agent_id, callee());
    assert_eq!(call.method_name, METHOD);
    assert_eq!(
        call.awaited_invocation_id(fingerprint()),
        recorded_by_callee()
    );
    // Another incarnation of the callee has another fingerprint, so another ID.
    assert_ne!(
        call.awaited_invocation_id(AgentFingerprint(Uuid::from_u128(0x5555))),
        recorded_by_callee()
    );
}

#[test]
fn a_trigger_and_a_schedule_give_the_id_that_the_callee_records() {
    for (fqfn, kind, request) in [
        (
            GolemRpcWasmRpcTrigger::FQFN,
            AgentCallKind::Trigger,
            invoke_request(),
        ),
        (
            GolemRpcWasmRpcSchedule::FQFN,
            AgentCallKind::Schedule,
            schedule_request(),
        ),
    ] {
        let call = AgentCall::from_start(&start(fqfn, request))
            .unwrap()
            .unwrap();
        assert_eq!(call.kind, kind);
        assert_eq!(call.agent_id, callee());
        assert_eq!(call.method_name, METHOD);
        // The executor records the callee's ID in the call's End.
        let recorded = end(accepted(Ok(recorded_by_callee())));
        assert_eq!(
            call.accepted_invocation_id(&recorded).unwrap(),
            Some(recorded_by_callee()),
            "{fqfn}"
        );
        // The key of a trigger or a schedule gives the same ID as the End records.
        assert_eq!(
            call.awaited_invocation_id(fingerprint()),
            recorded_by_callee(),
            "{fqfn}"
        );
        let failed = end(accepted(Err(SerializableRpcError::Denied {
            details: "denied".to_string(),
        })));
        assert_eq!(
            call.accepted_invocation_id(&failed).unwrap(),
            None,
            "{fqfn}"
        );
    }
}

#[test]
fn other_host_calls_are_not_agent_calls() {
    let mut other = start(GolemRpcWasmRpcInvokeAndAwaitResult::FQFN, invoke_request());
    other.function_name = "golem::rpc::wasm-rpc::upsert".to_string();
    assert_eq!(AgentCall::from_start(&other).unwrap(), None);
}

mod links {
    use super::{callee, end, fingerprint, invoke_request, schedule_request, start};
    use crate::base_model::OplogIndex;
    use crate::base_model::caller::{Pair, PublicAgentPrincipal, PublicCaller, PublicPrincipal};
    use crate::model::agent::AgentTypeName;
    use crate::model::environment::EnvironmentId;
    use crate::model::invocation_context::TraceId;
    use crate::model::oplog::call_link::{
        AgentLink, AgentLinkKind, EndLinks, end_links, invocation_links, is_link_function,
        start_links,
    };
    use crate::model::oplog::host_functions::{
        GolemApiFork, GolemApiForkWorker, GolemRpcInvocationAwait, GolemRpcWasmRpcCreate,
        GolemRpcWasmRpcGetById, GolemRpcWasmRpcInvokeAndAwaitResult,
        GolemRpcWasmRpcPrepareInvocation, GolemRpcWasmRpcSchedule, GolemRpcWasmRpcTrigger,
        GolemRpcWasmRpcUpsert, HOST_FUNCTION_NAMES,
    };
    use crate::model::oplog::payload::types::SerializableRpcError;
    use crate::model::oplog::{
        AgentMethodInvocationParameters, HostPayloadPair, HostRequest,
        HostRequestGolemApiForkAgent, HostRequestGolemRpcCreate, HostRequestGolemRpcCreateAgent,
        HostRequestGolemRpcGetById, HostRequestGolemRpcInvocationHandle,
        HostRequestGolemRpcPrepareInvocation, HostRequestNoInput, HostResponse,
        HostResponseGolemApiFork, HostResponseGolemRpcCreate, HostResponseGolemRpcCreated,
        HostResponseGolemRpcPrepareInvocation, PublicAgentInvocation,
    };
    use crate::model::{
        AgentFingerprint, AgentId, ForkResult, IdempotencyKey, InvocationRequestKey,
    };
    use crate::schema::IntoTypedSchemaValue;
    use test_r::test;
    use uuid::Uuid;

    fn other() -> AgentId {
        AgentId(Uuid::from_u128(0x6666))
    }

    fn environment() -> EnvironmentId {
        EnvironmentId(Uuid::from_u128(0x7777))
    }

    fn link(kind: AgentLinkKind, target: AgentId) -> AgentLink {
        AgentLink {
            kind,
            target,
            fingerprint: None,
            environment_id: None,
        }
    }

    fn denied() -> SerializableRpcError {
        SerializableRpcError::Denied {
            details: "denied".to_string(),
        }
    }

    #[test]
    fn each_link_call_gives_its_kind_and_target() {
        let cases = [
            (
                GolemRpcWasmRpcInvokeAndAwaitResult::FQFN,
                invoke_request(),
                vec![link(AgentLinkKind::RpcInvoke, callee())],
            ),
            (
                GolemRpcWasmRpcTrigger::FQFN,
                invoke_request(),
                vec![link(AgentLinkKind::RpcInvoke, callee())],
            ),
            (
                GolemRpcWasmRpcSchedule::FQFN,
                schedule_request(),
                vec![link(AgentLinkKind::RpcScheduled, callee())],
            ),
            (
                GolemRpcWasmRpcUpsert::FQFN,
                HostRequest::GolemRpcCreate(HostRequestGolemRpcCreate {
                    remote_agent_id: callee(),
                }),
                vec![link(AgentLinkKind::RpcCreate, callee())],
            ),
            (
                GolemRpcWasmRpcGetById::FQFN,
                HostRequest::GolemRpcGetById(HostRequestGolemRpcGetById {
                    remote_agent_id: callee(),
                    agent_type_name: AgentTypeName("Child".to_string()),
                }),
                vec![link(AgentLinkKind::RpcActivate, callee())],
            ),
            (
                GolemRpcWasmRpcPrepareInvocation::FQFN,
                HostRequest::GolemRpcPrepareInvocation(HostRequestGolemRpcPrepareInvocation {
                    invocation_start_index: OplogIndex::from_u64(5),
                    remote_agent_id: callee(),
                    method_name: "run".to_string(),
                    request_key: InvocationRequestKey::Internal(IdempotencyKey::from_uuid(
                        Uuid::from_u128(0x8888),
                    )),
                }),
                vec![link(AgentLinkKind::RpcActivate, callee())],
            ),
            (
                GolemApiForkWorker::FQFN,
                HostRequest::GolemApiForkAgent(HostRequestGolemApiForkAgent {
                    source_agent_id: callee(),
                    target_agent_id: other(),
                    oplog_index_cut_off: OplogIndex::from_u64(3),
                }),
                vec![
                    link(AgentLinkKind::Fork, callee()),
                    link(AgentLinkKind::Fork, other()),
                ],
            ),
        ];
        for (fqfn, request, expected) in cases {
            assert!(is_link_function(fqfn), "{fqfn}");
            assert_eq!(
                start_links(&start(fqfn, request)).unwrap(),
                expected,
                "{fqfn}"
            );
        }
    }

    /// The `golem::rpc` and `golem::api` host functions that link to no other agent. A new host
    /// function under these prefixes fails the test below until someone decides whether it
    /// links. The test does not see a link function under another prefix.
    const NOT_LINK_FUNCTIONS: &[&str] = &[
        "golem::rpc::invocation::status",
        "golem::rpc::invocation::await",
        "golem::rpc::invocation::cancel",
        // `bind-self` binds a client to the calling agent itself. The calls of the client have
        // their own `Start` entries.
        "golem::rpc::wasm-rpc::bind-self",
        "golem::rpc::wasm-rpc::resolve-agent-type",
        "golem::api::create_promise",
        "golem::api::complete_promise",
        "golem::api::generate_idempotency-key",
        "golem::api::update_worker",
        "golem::api::get_self_metadata",
        "golem::api::get_agent_metadata",
        "golem::api::get_promise_result",
        "golem::api::revert_worker",
        "golem::api::resolve_component_id",
        "golem::api::retry::get_retry_policies",
        "golem::api::retry::get_retry_policy_by_name",
        "golem::api::retry::resolve_retry_policy",
        "golem::api::retry::next_retry_delay",
        "golem::api::context::start-span",
        "golem::api::context::span::finish",
        "golem::api::context::span::set-attributes",
        "golem::api::derive-card",
        "golem::api::install-card",
        "golem::api::get-oplog::get-next",
        "golem::api::search-oplog::get-next",
        "golem::api::oplog::enrich-oplog-entries",
        "golem::api::get-agents::get-next",
    ];

    #[test]
    fn every_rpc_and_api_host_function_is_a_link_or_a_listed_non_link() {
        for name in HOST_FUNCTION_NAMES
            .iter()
            .filter(|name| name.starts_with("golem::rpc::") || name.starts_with("golem::api::"))
        {
            assert!(
                is_link_function(name) != NOT_LINK_FUNCTIONS.contains(name),
                "{name} must be a link function or in NOT_LINK_FUNCTIONS, not both"
            );
        }
        for name in NOT_LINK_FUNCTIONS {
            assert!(
                HOST_FUNCTION_NAMES.contains(name),
                "{name} is no host function"
            );
        }
    }

    #[test]
    fn a_denied_agent_call_is_a_rejected_call() {
        for (fqfn, request) in [
            (GolemRpcWasmRpcInvokeAndAwaitResult::FQFN, invoke_request()),
            (GolemRpcWasmRpcTrigger::FQFN, invoke_request()),
            (GolemRpcWasmRpcSchedule::FQFN, schedule_request()),
        ] {
            let mut denied_start = start(fqfn, request);
            denied_start.denial = Some("no grant".to_string());
            assert_eq!(
                start_links(&denied_start).unwrap(),
                vec![link(AgentLinkKind::RpcRejected, callee())],
                "{fqfn}"
            );
        }
    }

    #[test]
    fn calls_that_repeat_or_observe_a_call_give_no_link() {
        let handle = HostRequest::GolemRpcInvocationHandle(HostRequestGolemRpcInvocationHandle {
            invocation_id: super::recorded_by_callee(),
        });
        assert!(!is_link_function(GolemRpcInvocationAwait::FQFN));
        assert_eq!(
            start_links(&start(GolemRpcInvocationAwait::FQFN, handle)).unwrap(),
            vec![]
        );
        // The Start of `create` and of `fork` does not name the target; their End does.
        let create = HostRequest::GolemRpcCreateAgent(HostRequestGolemRpcCreateAgent {
            agent_type_name: AgentTypeName("Child".to_string()),
            keyed: false,
        });
        assert_eq!(
            start_links(&start(GolemRpcWasmRpcCreate::FQFN, create)).unwrap(),
            vec![]
        );
        let fork = HostRequest::NoInput(HostRequestNoInput {});
        assert_eq!(
            start_links(&start(GolemApiFork::FQFN, fork)).unwrap(),
            vec![]
        );
    }

    #[test]
    fn a_link_start_whose_request_does_not_decode_fails() {
        let mut broken = start(GolemRpcWasmRpcInvokeAndAwaitResult::FQFN, invoke_request());
        broken.request = Some(
            "not a request"
                .to_string()
                .into_typed_schema_value()
                .unwrap(),
        );
        assert!(start_links(&broken).is_err());
        broken.request = None;
        assert!(start_links(&broken).is_err());
    }

    #[test]
    fn an_end_records_the_incarnation_of_its_target() {
        let f1 = fingerprint();
        let upsert = |result| {
            HostResponse::GolemRpcCreate(HostResponseGolemRpcCreate {
                result,
                target_environment_id: environment(),
            })
        };
        let created = |result| {
            HostResponse::GolemRpcCreated(HostResponseGolemRpcCreated {
                result,
                agent_type: None,
                target_environment_id: environment(),
            })
        };
        let recorded = |fingerprint, environment_id| EndLinks {
            links: vec![],
            fingerprint,
            environment_id,
        };
        let cases = [
            (
                GolemRpcWasmRpcUpsert::FQFN,
                upsert(Ok(f1)),
                recorded(Some(f1), Some(environment())),
            ),
            // A nil fingerprint is not a recorded fingerprint.
            (
                GolemRpcWasmRpcUpsert::FQFN,
                upsert(Ok(AgentFingerprint(Uuid::nil()))),
                recorded(None, Some(environment())),
            ),
            (
                GolemRpcWasmRpcUpsert::FQFN,
                upsert(Err(denied())),
                recorded(None, Some(environment())),
            ),
            (
                GolemRpcWasmRpcGetById::FQFN,
                created(Ok((callee(), f1))),
                recorded(Some(f1), Some(environment())),
            ),
            (
                GolemRpcWasmRpcGetById::FQFN,
                created(Err(denied())),
                recorded(None, Some(environment())),
            ),
            (
                GolemRpcWasmRpcPrepareInvocation::FQFN,
                HostResponse::GolemRpcPrepareInvocation(HostResponseGolemRpcPrepareInvocation {
                    result: Ok(f1),
                }),
                recorded(Some(f1), None),
            ),
            (
                GolemRpcWasmRpcPrepareInvocation::FQFN,
                HostResponse::GolemRpcPrepareInvocation(HostResponseGolemRpcPrepareInvocation {
                    result: Err(denied()),
                }),
                recorded(None, None),
            ),
        ];
        for (fqfn, response, expected) in cases {
            assert_eq!(end_links(fqfn, &end(response)).unwrap(), expected, "{fqfn}");
        }
    }

    #[test]
    fn the_end_of_create_and_of_fork_names_the_target() {
        let created = end(HostResponse::GolemRpcCreated(HostResponseGolemRpcCreated {
            result: Ok((other(), fingerprint())),
            agent_type: None,
            target_environment_id: environment(),
        }));
        assert_eq!(
            end_links(GolemRpcWasmRpcCreate::FQFN, &created)
                .unwrap()
                .links,
            vec![AgentLink {
                kind: AgentLinkKind::RpcCreate,
                target: other(),
                fingerprint: Some(fingerprint()),
                environment_id: Some(environment()),
            }]
        );
        let refused = end(HostResponse::GolemRpcCreated(HostResponseGolemRpcCreated {
            result: Err(denied()),
            agent_type: None,
            target_environment_id: environment(),
        }));
        assert_eq!(
            end_links(GolemRpcWasmRpcCreate::FQFN, &refused).unwrap(),
            EndLinks::default()
        );

        let fork = |forked_agent_id, result| {
            end(HostResponse::GolemApiFork(HostResponseGolemApiFork {
                forked_agent_id,
                result,
            }))
        };
        assert_eq!(
            end_links(
                GolemApiFork::FQFN,
                &fork(Some(other()), Ok(ForkResult::Original))
            )
            .unwrap()
            .links,
            vec![link(AgentLinkKind::Fork, other())]
        );
        assert_eq!(
            end_links(GolemApiFork::FQFN, &fork(None, Err("denied".to_string())))
                .unwrap()
                .links,
            vec![]
        );
    }

    #[test]
    fn an_end_of_another_function_records_nothing() {
        // An entity invocation's End holds the customer's value, which can have the shape of a
        // link response. Without the link function of its Start it records nothing.
        let looks_like_upsert = end(HostResponse::GolemRpcCreate(HostResponseGolemRpcCreate {
            result: Ok(fingerprint()),
            target_environment_id: environment(),
        }));
        for fqfn in [
            "golem::tool::host::entity-invoke",
            GolemRpcInvocationAwait::FQFN,
            GolemRpcWasmRpcInvokeAndAwaitResult::FQFN,
        ] {
            assert_eq!(
                end_links(fqfn, &looks_like_upsert).unwrap(),
                EndLinks::default(),
                "{fqfn}"
            );
        }
    }

    #[test]
    fn an_invocation_called_by_an_agent_links_to_it() {
        let principal = |immediate| PublicCaller {
            original: PublicPrincipal::Anonymous(golem_schema::Empty {}),
            immediate,
            tokens: vec![],
        };
        let invocation = |caller| {
            PublicAgentInvocation::AgentMethodInvocation(AgentMethodInvocationParameters {
                invocation_id: Uuid::from_u128(0x2).into(),
                method_name: "set".to_string(),
                function_input: "input".to_string().into_typed_schema_value().unwrap(),
                trace_id: TraceId::generate(),
                trace_states: vec![],
                invocation_context: vec![vec![]],
                caller,
                parent_invocation: None,
            })
        };
        let by_agent = invocation(principal(PublicPrincipal::Agent(PublicAgentPrincipal {
            pair: Pair::new("golem", "agent"),
            agent_id: other(),
            agent_type: "Parent".to_string(),
            environment_id: environment(),
        })));
        assert_eq!(
            invocation_links(&by_agent),
            vec![AgentLink {
                kind: AgentLinkKind::Parent,
                target: other(),
                fingerprint: None,
                environment_id: Some(environment()),
            }]
        );
        let anonymous = invocation(principal(PublicPrincipal::Anonymous(
            golem_schema::Empty {},
        )));
        assert_eq!(invocation_links(&anonymous), vec![]);
    }
}

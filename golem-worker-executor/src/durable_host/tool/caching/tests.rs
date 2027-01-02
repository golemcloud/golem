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
use crate::worker::read_only_cache::ResultCacheKey;
use golem_common::model::component::ComponentRevision;
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::entity::{
    EntityActivation, EntityActivationPolicy, ExecutableTarget, FilesystemCapability,
    ToolOutputContract,
};
use golem_common::model::tool::{
    ConfigKeyScope, SecretKeyScope, ToolBindingOwner, ToolFilesystemAccess, ToolProvisionConfig,
    ToolSource,
};
use golem_common::schema::tool::{CommandAnnotations, CommandBody, CommandNode, CommandTree};
use golem_common::schema::{SchemaType, SchemaValue, SecretSpec};
use test_r::test;
use uuid::Uuid;

const HOUR: Duration = Duration::from_secs(3600);
const MINUTE: Duration = Duration::from_secs(60);

fn agent_id() -> AgentId {
    AgentId(Uuid::from_u128(1))
}

fn annotated(read_only: bool, idempotent: bool, ttl: Option<Duration>) -> Tool {
    Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![CommandNode {
                name: "search".to_string(),
                aliases: Vec::new(),
                doc: Default::default(),
                http: None,
                globals: Default::default(),
                subcommands: Vec::new(),
                body: Some(CommandBody {
                    positionals: Default::default(),
                    options: Vec::new(),
                    flags: Vec::new(),
                    constraints: Vec::new(),
                    stdin: None,
                    stdout: None,
                    stderr: None,
                    result: None,
                    errors: Vec::new(),
                    annotations: Some(CommandAnnotations {
                        read_only,
                        destructive: false,
                        idempotent,
                        open_world: false,
                        cache_ttl_nanos: ttl.map(|ttl| ttl.as_nanos() as u64),
                    }),
                    prompt_hint: None,
                    resource_read: None,
                }),
            }],
        },
        schema: SchemaGraph::empty(),
    }
}

fn read_only(ttl: Option<Duration>) -> Tool {
    annotated(true, false, ttl)
}

fn component(number: u128) -> ExecutableTarget {
    ExecutableTarget::new(
        golem_common::model::component::ComponentId(Uuid::from_u128(number)),
        ComponentRevision::INITIAL,
    )
}

fn tool_layer() -> EntityInvocationPlanLayer {
    let target = component(1);
    let binding = crate::test_tools::tool_activation(
        "search".try_into().unwrap(),
        ToolSource::Component {
            component_id: target.component_id,
            component_revision: target.component_revision,
            component_name: "test:tool".try_into().unwrap(),
        },
        ToolBindingOwner::Declaration,
        golem_common::model::account::AccountId(Uuid::from_u128(1)),
    )
    .binding;
    EntityInvocationPlanLayer::Tool {
        activation: EntityActivation::new(
            target,
            DeploymentRevision::INITIAL,
            EntityActivationPolicy::Tool {
                implementation_name: "search".try_into().unwrap(),
                provision: ToolProvisionConfig::default(),
                binding: Box::new(binding),
                mcp_import: None,
            },
            FilesystemCapability::Incapable,
        )
        .unwrap(),
    }
}

fn middleware_layer(skip_on_cache_hit: bool, limit: u32, next: &Tool) -> EntityInvocationPlanLayer {
    EntityInvocationPlanLayer::Middleware {
        activation: EntityActivation::new(
            component(2),
            DeploymentRevision::INITIAL,
            EntityActivationPolicy::ToolMiddleware {
                middleware_name: "audit".try_into().unwrap(),
                provision: ToolProvisionConfig::default(),
                config_keys_readable: ConfigKeyScope::All,
                secret_keys_readable: SecretKeyScope::All,
                secret_keys_revealable: SecretKeyScope::All,
                filesystem_access: ToolFilesystemAccess::Unset,
            },
            FilesystemCapability::Incapable,
        )
        .unwrap(),
        parameters: ModelTypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::u32()),
            SchemaValue::U32(limit),
        ),
        skip_on_cache_hit,
        expected_definition: None,
        presented_definition: None,
        next_effective_definition: next.clone(),
        compatibility: None,
    }
}

fn plan(layers: Vec<EntityInvocationPlanLayer>) -> EntityInvocationPlan {
    EntityInvocationPlan::new(layers).unwrap()
}

/// A call whose fields a test can change one at a time.
struct Call {
    environment_id: EnvironmentId,
    files_of: Option<AgentId>,
    plan: EntityInvocationPlan,
    position: u32,
    definition: Tool,
    descriptor: ToolInvocationDescriptor,
    env_overlay: EnvOverlay,
    authority: RequestAuthority,
    caller: Caller,
}

impl Call {
    fn of(definition: Tool) -> Self {
        Self::through(vec![tool_layer()], definition)
    }

    /// A call to the first of `layers`, which presents `definition`.
    fn through(layers: Vec<EntityInvocationPlanLayer>, definition: Tool) -> Self {
        Self {
            environment_id: EnvironmentId(Uuid::from_u128(1)),
            files_of: Some(agent_id()),
            plan: plan(layers),
            position: 0,
            definition,
            descriptor: ToolInvocationDescriptor {
                attempt_ordinal: 0,
                command_path: Vec::new(),
                args: Vec::new(),
                has_stdin: false,
                has_stdout: false,
                declares_stdout: false,
                has_stderr: false,
                declares_stderr: false,
                output_contract: ToolOutputContract {
                    result: None,
                    errors: Vec::new(),
                },
            },
            env_overlay: EnvOverlay::default(),
            authority: RequestAuthority::system(),
            caller: Caller::anonymous(),
        }
    }

    fn with(mut self, change: impl FnOnce(&mut Self)) -> Self {
        change(&mut self);
        self
    }

    fn reusable(&self) -> Option<ReusableCall> {
        let input = ModelTypedSchemaValue::new(
            self.definition.canonical_input_record_schema(0).unwrap(),
            SchemaValue::Record { fields: Vec::new() },
        );
        reusable_call(
            self.environment_id,
            self.files_of,
            AuthorizedToolCall {
                plan: &self.plan,
                position: self.position,
                definition: &self.definition,
                tool_name: &"search".try_into().unwrap(),
                descriptor: &self.descriptor,
                input: &input,
                env_overlay: &self.env_overlay,
                caller: &self.caller,
            },
            self.authority,
        )
    }

    fn key(&self) -> ResultCacheKey {
        self.reusable().expect("the call is reusable").key
    }
}

#[test]
fn only_a_read_only_command_with_a_ttl_is_reusable() {
    let reusable = |definition| Call::of(definition).reusable().is_some();

    assert!(reusable(read_only(Some(HOUR))));
    assert!(!reusable(read_only(None)));
    assert!(!reusable(annotated(false, true, None)));
    // Validation refuses this definition, but a stored one must not cause reuse either.
    assert!(!reusable(annotated(false, true, Some(HOUR))));
}

#[test]
fn a_call_with_a_byte_stream_or_a_host_managed_result_is_not_reusable() {
    let call = || Call::of(read_only(Some(HOUR)));
    let with_result = |schema| {
        call().with(|call| {
            call.descriptor.output_contract.result = Some(SchemaGraph::anonymous(schema));
        })
    };

    assert!(with_result(SchemaType::string()).reusable().is_some());
    assert!(
        with_result(SchemaType::option(SchemaType::secret(SecretSpec {
            inner: Box::new(SchemaType::string()),
            category: None,
        })))
        .reusable()
        .is_none()
    );
    for streams in [
        call().with(|call| call.descriptor.has_stdin = true),
        call().with(|call| call.descriptor.has_stdout = true),
        call().with(|call| call.descriptor.has_stderr = true),
    ] {
        assert!(streams.reusable().is_none());
    }
}

#[test]
fn a_tool_key_differs_by_each_part_of_the_call() {
    let call = || Call::of(read_only(Some(HOUR)));
    let base = call().key();

    assert_eq!(base, call().key());
    for (part, other) in [
        (
            "environment",
            call().with(|call| call.environment_id = EnvironmentId(Uuid::from_u128(2))),
        ),
        (
            "files of another agent",
            call().with(|call| call.files_of = Some(AgentId(Uuid::from_u128(2)))),
        ),
        ("no agent files", call().with(|call| call.files_of = None)),
        (
            "environment variables",
            call().with(|call| {
                call.env_overlay.insert("TERM".into(), "xterm".into());
            }),
        ),
        (
            "authority",
            call().with(|call| {
                call.authority =
                    golem_common::model::card::EffectiveSurface::default().request_authority()
            }),
        ),
        (
            "caller",
            call().with(|call| call.caller = crate::test_callers::agent_caller(agent_id())),
        ),
    ] {
        assert_ne!(base, other.key(), "{part}");
    }
}

#[test]
fn a_middleware_layer_is_reusable_only_if_it_and_every_layer_inside_it_allow_it() {
    let tool = read_only(Some(HOUR));
    let reusable = |outer, inner| {
        let layers = || {
            vec![
                middleware_layer(outer, 1, &tool),
                middleware_layer(inner, 1, &tool),
                tool_layer(),
            ]
        };
        [0, 1, 2].map(|position| {
            Call::through(layers(), tool.clone())
                .with(|call| call.position = position)
                .reusable()
                .is_some()
        })
    };

    assert_eq!(reusable(true, true), [true, true, true]);
    assert_eq!(reusable(false, true), [false, true, true]);
    assert_eq!(reusable(true, false), [false, false, true]);
}

#[test]
fn the_parameters_of_middleware_are_part_of_the_key() {
    let tool = read_only(Some(HOUR));
    let key = |limit| {
        Call::through(
            vec![middleware_layer(true, limit, &tool), tool_layer()],
            tool.clone(),
        )
        .key()
    };

    assert_eq!(key(1), key(1));
    assert_ne!(key(1), key(2));
    assert_ne!(key(1), Call::of(tool.clone()).key());
}

#[test]
fn an_adapter_decides_with_the_command_that_it_presents() {
    let tool = read_only(Some(HOUR));
    let through_adapter = |presented| {
        Call::through(
            vec![middleware_layer(true, 1, &tool), tool_layer()],
            presented,
        )
        .reusable()
    };

    assert!(through_adapter(annotated(false, false, None)).is_none());
    assert_eq!(
        through_adapter(read_only(Some(MINUTE))).unwrap().ttl,
        Some(MINUTE)
    );
    // The tool decides that its result can be reused, so the adapter needs no TTL of its own.
    assert_eq!(through_adapter(read_only(None)).unwrap().ttl, None);
}

#[test]
fn the_ttl_of_the_wrapped_tool_is_found_through_every_layer() {
    let tool = read_only(Some(HOUR));
    let presented = read_only(None);
    let declares = |layers, definition: Tool| {
        let call = Call::through(layers, definition);
        declares_ttl(wrapped_tool(&AuthorizedToolCall {
            plan: &call.plan,
            position: 0,
            definition: &call.definition,
            tool_name: &"search".try_into().unwrap(),
            descriptor: &call.descriptor,
            input: &ModelTypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::u32()),
                SchemaValue::U32(0),
            ),
            env_overlay: &call.env_overlay,
            caller: &call.caller,
        }))
    };

    assert!(declares(
        vec![
            middleware_layer(true, 1, &presented),
            middleware_layer(true, 1, &tool),
            tool_layer(),
        ],
        presented.clone(),
    ));
    assert!(!declares(
        vec![middleware_layer(true, 1, &presented), tool_layer()],
        tool.clone(),
    ));
    assert!(declares(vec![tool_layer()], tool));
}

#[test]
fn a_middleware_result_needs_a_reusable_result_of_every_next_layer_call() {
    let now = Instant::now();
    let mut calls = NextLayerCalls::default();
    assert!(!calls.all_reusable(), "it answered without the tool");

    calls.started = 2;
    calls.add_reusable(Some(now + HOUR));
    assert!(!calls.all_reusable(), "one call failed or still runs");

    calls.add_reusable(Some(now + MINUTE));
    assert!(calls.all_reusable());
    assert_eq!(calls.expires_at, Some(now + MINUTE));
}

#[test]
fn the_first_expiry_ignores_a_side_that_never_expires() {
    let now = Instant::now();
    assert_eq!(first_expiry(None, None), None);
    assert_eq!(first_expiry(Some(now), None), Some(now));
    assert_eq!(first_expiry(None, Some(now)), Some(now));
    assert_eq!(first_expiry(Some(now + MINUTE), Some(now)), Some(now));
}

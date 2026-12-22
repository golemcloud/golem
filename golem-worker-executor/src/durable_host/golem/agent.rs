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

use crate::durable_host::attribution::with_import_access;
use crate::durable_host::authorization::targets::{
    agent_method_target, agent_owner, config_segments_target,
};
use crate::durable_host::concurrent::{
    AccessClaimOptions, CallReplayOutcome, CompletionDelivery, DeferredCallReplayOutcome,
    DurableCallSession, InvocationIdSource, NotCancellable, ResolvedCall, SharedDurableContext,
    access_invocation_id, authorize_live_permissions_at_serialized_access,
};
use crate::durable_host::durability::HostFailureKind;
use crate::durable_host::execution_state::InvocationExecutionState;
use crate::durable_host::secrets::secret_hold_target_for_path;
use crate::durable_host::{DurableWorkerCtx, InternalRetryResult};
use crate::preview2::golem::agent::host::{
    ConfigValueError, Host, HostWithStore, RpcError, WebhookError,
};
use crate::workerctx::WorkerCtx;
use anyhow::anyhow;

use golem_common::model::agent::{
    AgentConfigSource, AgentTypeName, RegisteredAgentType, ResolvedOwnerContext,
    typed_constructor_parameters,
};
use golem_common::model::agent_config::CanonicalAgentConfigPath;
use golem_common::model::agent_secret::CanonicalAgentSecretPath;
use golem_common::model::card::AgentVerb;
use golem_common::model::oplog::host_functions::{
    GolemAgentCreateWebhook, GolemAgentGetAgentType, GolemAgentGetAgentTypeByAgentId,
    GolemAgentGetAllAgentTypes, GolemAgentGetConfigValue,
};
use golem_common::model::oplog::{
    DurableFunctionType, HostRequestGolemAgentGetAgentType,
    HostRequestGolemAgentGetAgentTypeByAgentId, HostRequestGolemAgentGetConfigValue,
    HostRequestGolemApiPromiseId, HostRequestNoInput, HostResponseGolemAgentAgentType,
    HostResponseGolemAgentAgentTypes, HostResponseGolemAgentGetConfigValue,
    HostResponseGolemAgentWebhookUrl,
};
use golem_common::model::{PromiseId, RetryProperties};
use golem_common::schema::agent::{AgentTypeSchema, RegisteredAgentTypeSchema};
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::graph::TypedSchemaValue;
use golem_common::schema::schema_type::{NamedFieldType, SchemaType};
use golem_common::schema::schema_value::{SchemaValue, SecretValuePayload};
use golem_common::schema::validation::subtyping::is_equivalent_cross_graph;
use golem_common::schema::validation::value::validate_value;
use golem_component_host::agent::{encode_registered_agent_type, wire};
use golem_schema::schema::wit::wire as core_wire;
use golem_schema::schema::wit::{decode_graph, decode_value_with, encode_value, encode_value_with};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use wasmtime::component::{Accessor, HasSelf};

const WEBHOOK_PERMISSION_DENIED: &str = "permission denied";

fn webhook_error(error: String) -> WebhookError {
    if error == WEBHOOK_PERMISSION_DENIED {
        WebhookError::PermissionDenied
    } else {
        WebhookError::InternalError(error)
    }
}

fn encode_registered_agent_type_schema_wire(
    schema: RegisteredAgentTypeSchema,
) -> anyhow::Result<wire::RegisteredAgentType> {
    encode_registered_agent_type(&schema)
        .map_err(|e| anyhow!("Failed to encode agent type to wire form: {e}"))
}

fn encode_registered_agent_type_wire(
    registered: RegisteredAgentType,
) -> anyhow::Result<wire::RegisteredAgentType> {
    encode_registered_agent_type_schema_wire(RegisteredAgentTypeSchema {
        agent_type: registered.agent_type,
        implemented_by: registered.implemented_by,
    })
}

/// Convert a guest-supplied `golem:core/types@2.0.0` `schema-value-tree`
/// (whose root encodes the constructor's parameter list) into the
/// schema-native constructor parameter payload stored in [`ParsedAgentKey`].
///
/// The decoded value is validated directly against the constructor's
/// [`AgentTypeSchema`] before being paired with that same schema graph. This
/// stays on the hot path without lowering through legacy value carriers.
pub(crate) fn schema_value_tree_to_typed_constructor_parameters<Ctx: WorkerCtx>(
    input: core_wire::SchemaValueTree,
    agent_type: &AgentTypeSchema,
    resolver: &mut DurableWorkerCtx<Ctx>,
) -> Result<TypedSchemaValue, String> {
    // The input is a guest-owned value tree, so it is decoded through the
    // resolver-aware path: this consumes any owned `quota-token` handles it
    // carries (lifting them to trusted snapshots) so none leak. Constructor
    // parameters never legally contain a quota token, so such a value is then
    // rejected by schema validation below.
    let schema_value =
        decode_value_with(input, resolver).map_err(|e| format!("invalid input value tree: {e}"))?;
    validate_constructor_input_value(&schema_value, agent_type)?;
    Ok(typed_constructor_parameters(agent_type, schema_value))
}

fn validate_constructor_input_value(
    input: &SchemaValue,
    agent_type: &AgentTypeSchema,
) -> Result<(), String> {
    let SchemaValue::Record { fields } = input else {
        return Err("expected input parameter record".to_string());
    };

    let fields_schema: Vec<_> = agent_type
        .constructor
        .input_schema
        .fields()
        .iter()
        .filter(|field| {
            matches!(
                field.source,
                golem_common::schema::agent::FieldSource::UserSupplied
            )
        })
        .collect();
    if fields.len() != fields_schema.len() {
        return Err(format!(
            "expected {} parameters, got {}",
            fields_schema.len(),
            fields.len()
        ));
    }

    let record_type = SchemaType::record(
        fields_schema
            .iter()
            .map(|field| NamedFieldType {
                name: field.name.clone(),
                body: field.schema.clone(),
                metadata: field.metadata.clone(),
            })
            .collect(),
    );

    validate_value(&agent_type.schema, &record_type, input).map_err(|errors| {
        format!(
            "invalid input parameter value: {}",
            errors
                .into_iter()
                .map(|error| error.to_string())
                .collect::<Vec<_>>()
                .join("; ")
        )
    })
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    async fn config_value_denied(
        &mut self,
        path: &[String],
        check_wallet: bool,
    ) -> anyhow::Result<bool> {
        let is_secret_config = self.is_secret_config(path);
        let mut targets = match self.config_permission_targets(path, is_secret_config, check_wallet)
        {
            Ok(targets) => targets,
            Err(()) => return Ok(true),
        };
        if is_secret_config && check_wallet {
            let Some(owner) = self
                .state
                .environment_state_service
                .get_environment_owner(self.owner_environment_identity().environment_id)
                .await?
            else {
                return Ok(true);
            };
            targets.push(secret_hold_target_for_path(owner, path)?);
        }
        Ok(!targets.is_empty() && self.authorize_live_permissions(&targets).await?.is_err())
    }

    fn config_permission_targets(
        &self,
        path: &[String],
        is_secret_config: bool,
        check_wallet: bool,
    ) -> Result<Vec<golem_common::model::card::PermissionTarget>, ()> {
        let binding_denied = self.entity_invocation_scope().is_some_and(|scope| {
            let policy = scope.activation().policy();
            !policy
                .config_keys_readable()
                .contains(&CanonicalAgentConfigPath::from_path_in_unknown_casing(path))
                || (is_secret_config
                    && !policy
                        .secret_keys_readable()
                        .contains(&CanonicalAgentSecretPath::from_segments(path)))
        });
        if binding_denied {
            return Err(());
        }

        // Snapshot loading executes unpersisted calls without publishing live execution. Normal
        // tail continuation has already published liveness during durable-call resolution.
        if !check_wallet {
            return Ok(Vec::new());
        }

        config_segments_target(agent_owner(self).map_err(|_| ())?, path)
            .map_err(|_| ())
            .map(|target| vec![target])
    }

    fn is_secret_config(&self, path: &[String]) -> bool {
        match self.owner_context() {
            ResolvedOwnerContext::Agent(agent_id) => self
                .owner_component_metadata()
                .and_then(|component| {
                    component
                        .metadata
                        .find_agent_type_by_name(&agent_id.agent_type)
                })
                .is_some_and(|agent_type| {
                    agent_type.config.iter().any(|entry| {
                        entry.path == path && entry.source == AgentConfigSource::Secret
                    })
                }),
            ResolvedOwnerContext::StandaloneTool(_) | ResolvedOwnerContext::OplogProcessor => false,
        }
    }

    /// Resolve a local agent-config value.
    fn resolve_local_config(
        &self,
        key: &[String],
        key_str: &str,
        expected_graph: &SchemaGraph,
        expected_type: &SchemaType,
        declared_graph: &SchemaGraph,
        declared_type: &SchemaType,
    ) -> anyhow::Result<SchemaValue> {
        let config_value = self.state.agent_config.get(key);

        // Future automatic-update transforms belong here, where both
        // the component-declared type and the guest-expected type are
        // available together with the stored local config value.
        if !schema_types_compatible(declared_graph, declared_type, expected_graph, expected_type) {
            return Err(anyhow!(
                "declared and expected type for config key {key_str} are not compatible"
            ));
        }

        match (
            resolve_schema_ref(expected_graph, expected_type),
            config_value,
        ) {
            (SchemaType::Option { .. }, None) => Ok(SchemaValue::Option { inner: None }),
            // The stored local config is already a schema-native typed value.
            (_, Some(stored)) => Ok(stored.value().clone()),
            (_, None) => Err(anyhow!("required config key {key_str} is missing value")),
        }
    }

    /// Resolve a secret-backed agent-config value. Stored [`AgentSecret`]
    /// schemas describe the plaintext payload type while guest config expects
    /// an opaque `secret<T>` handle. Compatibility is checked against the
    /// expected secret's inner type before a durable secret handle is returned.
    fn resolve_secret_config(
        &mut self,
        path: Vec<String>,
        path_str: &str,
        expected_graph: SchemaGraph,
        declared_graph: &SchemaGraph,
        declared_type: &SchemaType,
    ) -> impl Future<Output = anyhow::Result<SchemaValue>> + Send + 'static + use<Ctx> {
        let service = self.state.environment_state_service.clone();
        let environment_id = self.owner_environment_identity().environment_id;
        let path_str = path_str.to_string();
        let declared_graph = declared_graph.clone();
        let declared_type = declared_type.clone();
        async move {
            let canonical_path = CanonicalAgentSecretPath::from_segments(&path);

            // Future automatic-update transforms belong here, where both
            // the component-declared type and the guest-expected type are
            // available together with the resolved secret metadata/value.
            // This deterministic validation must happen before opening the
            // durable function; replay must not be able to skip it and return
            // a previously persisted config value.
            if !schema_types_compatible(
                &declared_graph,
                &declared_type,
                &expected_graph,
                &expected_graph.root,
            ) {
                return Err(anyhow!(
                    "declared and expected type for secret key {path_str} are not compatible"
                ));
            }

            let expected_root = resolve_schema_ref(&expected_graph, &expected_graph.root);
            let (optional, expected_secret_spec) = match expected_root {
                SchemaType::Option { inner, .. } => {
                    match resolve_schema_ref(&expected_graph, inner) {
                        SchemaType::Secret { spec, .. } => (true, spec.clone()),
                        _ => {
                            return Err(anyhow!(
                                "expected type for secret key {path_str} must be secret or option<secret>"
                            ));
                        }
                    }
                }
                SchemaType::Secret { spec, .. } => (false, spec.clone()),
                _ => {
                    return Err(anyhow!(
                        "expected type for secret key {path_str} must be secret or option<secret>"
                    ));
                }
            };

            let persisted = {
                let agent_secrets = service.get_agent_secrets(environment_id).await?;

                let agent_secret = agent_secrets.get(&canonical_path);

                match agent_secret {
                    None if optional => SchemaValue::Option { inner: None },
                    None => {
                        return Err(anyhow!(
                            "No secret for key {path_str} exists in environment"
                        ));
                    }
                    Some(secret) => {
                        let stored_secret_inner =
                            resolve_schema_ref(&secret.secret_type, &secret.secret_type.root);
                        if !schema_types_compatible(
                            &secret.secret_type,
                            stored_secret_inner,
                            &expected_graph,
                            &expected_secret_spec.inner,
                        ) {
                            return Err(anyhow!(
                                "declared and expected type for config key {path_str} are not compatible"
                            ));
                        }

                        if let Some(secret_value) = &secret.secret_value {
                            // The validation errors can embed fragments of the
                            // stored plaintext (e.g. an invalid URL value), so
                            // they are never surfaced; the message stays generic.
                            validate_value(&secret.secret_type, stored_secret_inner, secret_value)
                                .map_err(|_| {
                                    anyhow!("secret key {path_str} has invalid stored value")
                                })?;
                        }

                        if secret.secret_value.is_none() {
                            if optional {
                                return Ok(SchemaValue::Option { inner: None });
                            }
                            return Err(anyhow!("Secret key {path_str} is missing value"));
                        }

                        let secret_value = SchemaValue::Secret(SecretValuePayload {
                            secret_id: secret.id.into(),
                            environment_id: environment_id.0.into(),
                            owner: crate::durable_host::secrets::types::snapshot_owner(
                                &secret.owner,
                            ),
                            config_key: Some(secret.path.0.clone()),
                            resolved_at: jiff::Timestamp::now(),
                            category: expected_secret_spec.category.clone(),
                        });

                        if optional {
                            SchemaValue::Option {
                                inner: Some(Box::new(secret_value)),
                            }
                        } else {
                            secret_value
                        }
                    }
                }
            };

            validate_secret_config_result_shape(&path_str, optional, &persisted)?;

            Ok(persisted)
        }
    }

    fn resolve_config_value(
        &mut self,
        path: Vec<String>,
        expected_graph: SchemaGraph,
    ) -> futures::future::BoxFuture<'static, anyhow::Result<SchemaValue>> {
        let path_str = path.join(".");
        let (declarations, schema) = match self.owner_context() {
            ResolvedOwnerContext::Agent(agent_id) => {
                let agent_type = self
                    .owner_component_metadata()
                    .and_then(|component| {
                        component
                            .metadata
                            .find_agent_type_by_name(&agent_id.agent_type)
                    })
                    .expect("Active agent type of agent was not declared in component metadata");
                (agent_type.config, agent_type.schema)
            }
            ResolvedOwnerContext::StandaloneTool(_) | ResolvedOwnerContext::OplogProcessor => {
                (Vec::new(), SchemaGraph::empty())
            }
        };
        let result = match declarations.iter().find(|entry| entry.path == path) {
            None if matches!(
                resolve_schema_ref(&expected_graph, &expected_graph.root),
                SchemaType::Option { .. }
            ) =>
            {
                Ok(SchemaValue::Option { inner: None })
            }
            None => Err(anyhow!("No config declared for path {path_str}")),
            Some(declaration) if declaration.source == AgentConfigSource::Local => self
                .resolve_local_config(
                    &path,
                    &path_str,
                    &expected_graph,
                    &expected_graph.root,
                    &schema,
                    &declaration.value_type,
                ),
            Some(declaration) if declaration.source == AgentConfigSource::Secret => {
                return Box::pin(self.resolve_secret_config(
                    path,
                    &path_str,
                    expected_graph,
                    &schema,
                    &declaration.value_type,
                ));
            }
            Some(declaration) => Err(anyhow!(
                "Unsupported config source {:?} for path {path_str}",
                declaration.source
            )),
        };
        Box::pin(std::future::ready(result))
    }

    fn resolve_processor_config(
        &mut self,
        path: &[String],
        expected: &SchemaGraph,
    ) -> anyhow::Result<Result<core_wire::SchemaValueTree, ConfigValueError>> {
        let in_entity_invocation = self.entity_invocation_scope().is_some();
        Self::resolve_processor_config_for_invocation(
            self.state.own_invocation_state_mut().as_deref(),
            in_entity_invocation,
            path,
            expected,
        )
    }

    fn resolve_processor_config_for_invocation(
        invocation: Option<&InvocationExecutionState>,
        in_entity_invocation: bool,
        path: &[String],
        expected: &SchemaGraph,
    ) -> anyhow::Result<Result<core_wire::SchemaValueTree, ConfigValueError>> {
        if in_entity_invocation {
            return Ok(Err(ConfigValueError::PermissionDenied));
        }
        let Some(config) = invocation.and_then(InvocationExecutionState::processor_config) else {
            return Ok(Err(ConfigValueError::PermissionDenied));
        };

        // The batch input is already durable. Recording the value again as a host-call
        // result would also expose it through processor oplog projection.
        let key = path.join(".");
        let Some(entry) = config.iter().find(|entry| entry.path == path) else {
            return if matches!(
                resolve_schema_ref(expected, &expected.root),
                SchemaType::Option { .. }
            ) {
                Ok(Ok(encode_value(&SchemaValue::Option { inner: None })?))
            } else {
                Err(anyhow!("required processor config key {key} is missing"))
            };
        };
        if !schema_types_compatible(
            entry.value.graph(),
            entry.value.root_type(),
            expected,
            &expected.root,
        ) {
            return Err(anyhow!(
                "declared and expected type for processor config key {key} are not compatible"
            ));
        }
        Ok(Ok(encode_value(entry.value.value())?))
    }

    /// The component whose deployment answers agent-type lookups: the owner's component, or the
    /// pinned implementation component of a standalone tool. It is resolved before the durable
    /// call opens, so a missing component never drops an unfinished call.
    pub(crate) fn agent_type_lookup_component(
        &self,
    ) -> Result<
        (
            golem_common::model::component::ComponentId,
            golem_common::model::component::ComponentRevision,
        ),
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        self.owner_component_metadata()
            .or_else(|| self.executable_component_metadata())
            .map(|component| (component.id, component.revision))
            .ok_or_else(|| {
                golem_service_base::error::worker_executor::WorkerExecutorError::invalid_request(
                    "operation requires a component owner",
                )
            })
    }
}

fn agent_type_response(
    result: Result<Option<RegisteredAgentType>, String>,
) -> HostResponseGolemAgentAgentType {
    match result {
        Ok(Some(registered)) => HostResponseGolemAgentAgentType {
            type_id: Some(registered.type_id),
            result: Ok(Some(RegisteredAgentTypeSchema {
                agent_type: registered.agent_type,
                implemented_by: registered.implemented_by,
            })),
        },
        Ok(None) => HostResponseGolemAgentAgentType {
            result: Ok(None),
            type_id: None,
        },
        Err(error) => HostResponseGolemAgentAgentType {
            result: Err(error),
            type_id: None,
        },
    }
}

pub(crate) fn registered_agent_type_from_response(
    response: HostResponseGolemAgentAgentType,
) -> anyhow::Result<Option<RegisteredAgentType>> {
    match response.result.map_err(|err| anyhow!(err))? {
        None => Ok(None),
        Some(schema) => {
            let type_id = response.type_id.ok_or_else(|| {
                anyhow!(
                    "recorded agent type {} has no type ID",
                    schema.agent_type.type_name
                )
            })?;
            Ok(Some(RegisteredAgentType {
                type_id,
                agent_type: schema.agent_type,
                implemented_by: schema.implemented_by,
            }))
        }
    }
}

/// Cross-graph structural type equality, resolving any [`SchemaType::Ref`]
/// nodes on each side against its own graph. Used to compare the
/// component-declared config type, the guest-supplied expected type, and the
/// stored secret type, each of which carries its own [`SchemaGraph`].
fn schema_types_compatible(
    graph_a: &SchemaGraph,
    type_a: &SchemaType,
    graph_b: &SchemaGraph,
    type_b: &SchemaType,
) -> bool {
    is_equivalent_cross_graph(graph_a, type_a, graph_b, type_b)
}

/// Follow a chain of [`SchemaType::Ref`] nodes in `graph` to the first
/// non-`Ref` structural type. Cycle-guarded; returns the last seen type if a
/// ref cannot be resolved or a cycle is detected.
fn resolve_schema_ref<'a>(graph: &'a SchemaGraph, mut ty: &'a SchemaType) -> &'a SchemaType {
    let mut seen = std::collections::HashSet::new();
    while let SchemaType::Ref { id, .. } = ty {
        if !seen.insert(id.clone()) {
            break;
        }
        match graph.lookup(id) {
            Some(def) => ty = &def.body,
            None => break,
        }
    }
    ty
}

fn validate_secret_config_result_shape(
    path_str: &str,
    optional: bool,
    value: &SchemaValue,
) -> anyhow::Result<()> {
    match (optional, value) {
        (false, SchemaValue::Secret(_)) => Ok(()),
        (true, SchemaValue::Option { inner: None }) => Ok(()),
        (true, SchemaValue::Option { inner: Some(inner) })
            if matches!(inner.as_ref(), SchemaValue::Secret(_)) =>
        {
            Ok(())
        }
        _ => Err(anyhow!(
            "persisted secret config response for key {path_str} has invalid shape"
        )),
    }
}

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {
    async fn get_config_value(
        &mut self,
        path: Vec<String>,
        expected: core_wire::SchemaGraph,
    ) -> anyhow::Result<Result<core_wire::SchemaValueTree, ConfigValueError>> {
        let path_str = path.join(".");
        let expected_graph = decode_graph(&expected).map_err(|e| {
            anyhow!("Expected config type for path {path_str} is not a valid schema graph: {e}")
        })?;

        if matches!(self.owner_context(), ResolvedOwnerContext::OplogProcessor) {
            return self.resolve_processor_config(&path, &expected_graph);
        }

        self.process_pending_replay_events().await?;
        let begun = DurableCallSession::<GolemAgentGetConfigValue, NotCancellable>::begin(
            self,
            DurableFunctionType::ReadRemote,
        )
        .await?;
        let (handle, denied) = match begun.resolve(self).await? {
            ResolvedCall::Replay(handle) => (handle, None),
            ResolvedCall::Live(begun) => {
                let denied = self
                    .config_value_denied(&path, self.state.is_live())
                    .await?;
                let handle = begun
                    .start_live(
                        self,
                        HostRequestGolemAgentGetConfigValue {
                            path: path.clone(),
                            expected_type: expected_graph.clone(),
                        },
                    )
                    .await?;
                (handle, Some(denied))
            }
        };

        let response = handle
            .run::<_, _, anyhow::Error>(self, async |ctx| {
                let denied = match denied {
                    Some(denied) => denied,
                    None => ctx.config_value_denied(&path, true).await?,
                };
                if denied {
                    return Ok(HostResponseGolemAgentGetConfigValue {
                        result: Err("permission denied".to_string()),
                    });
                }

                let schema_value = ctx
                    .resolve_config_value(path.clone(), expected_graph)
                    .await?;

                Ok(HostResponseGolemAgentGetConfigValue {
                    result: Ok(schema_value),
                })
            })
            .await?;

        let schema_value = match response {
            HostResponseGolemAgentGetConfigValue { result: Ok(value) } => value,
            HostResponseGolemAgentGetConfigValue { result: Err(_) } => {
                return Ok(Err(ConfigValueError::PermissionDenied));
            }
        };

        // Secret-backed config is the only capability-minting source here. Local config uses the
        // pure encoder so a quota token remains a schema/config error.
        let encoded = if self.is_secret_config(&path) {
            encode_value_with(&schema_value, self)
        } else {
            encode_value(&schema_value)
        }
        .map_err(|e| anyhow!("Failed to encode config value to wire form: {e}"))?;
        Ok(Ok(encoded))
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostWithStore<U> for HasSelf<DurableWorkerCtx<Ctx>> {
    async fn lookup_agent_id(
        accessor: &Accessor<U, Self>,
        agent_type_name: String,
        input: core_wire::SchemaValueTree,
    ) -> anyhow::Result<Result<Option<core_wire::AgentId>, RpcError>> {
        crate::durable_host::rpc::lookup_keyed_agent_id_access(accessor, agent_type_name, input)
            .await
    }

    async fn get_agent_type(
        accessor: &Accessor<U, Self>,
        agent_type_name: String,
    ) -> anyhow::Result<Option<wire::RegisteredAgentType>> {
        let name = AgentTypeName(agent_type_name);
        let (service, environment, (component, revision)) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                anyhow::Ok((
                    ctx.agent_types_service().clone(),
                    ctx.owned_agent_id.environment_id,
                    ctx.agent_type_lookup_component()?,
                ))
            })?;
        let (response, delivery) = lookup_agent_type_access::<_, _, GolemAgentGetAgentType, _, _>(
            accessor,
            access_invocation_id(accessor, accessor.getter())?,
            HostRequestGolemAgentGetAgentType {
                agent_type_name: name.clone(),
            },
            move || {
                let service = service.clone();
                let name = name.clone();
                async move {
                    service
                        .get(environment, component, revision, &name)
                        .await
                        .map_err(|error| error.to_string())
                }
            },
            agent_type_response,
        )
        .await?;
        let result = registered_agent_type_from_response(response)?
            .map(encode_registered_agent_type_wire)
            .transpose()?;
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(result)
    }

    async fn get_agent_type_by_agent_id(
        accessor: &Accessor<U, Self>,
        agent_id: core_wire::AgentId,
    ) -> anyhow::Result<Option<wire::RegisteredAgentType>> {
        let agent_id = golem_component_host::agent::decode_agent_id(agent_id);
        let (service, environment) = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            (
                ctx.agent_types_service().clone(),
                ctx.owned_agent_id.environment_id,
            )
        });
        let (response, delivery) =
            lookup_agent_type_access::<_, _, GolemAgentGetAgentTypeByAgentId, _, _>(
                accessor,
                access_invocation_id(accessor, accessor.getter())?,
                HostRequestGolemAgentGetAgentTypeByAgentId { agent_id },
                move || {
                    let service = service.clone();
                    async move {
                        match agent_id.type_id() {
                            Some(type_id) => service
                                .get_by_type_id(environment, type_id)
                                .await
                                .map_err(|error| error.to_string()),
                            None => Ok(None),
                        }
                    }
                },
                agent_type_response,
            )
            .await?;
        let result = registered_agent_type_from_response(response)?
            .map(encode_registered_agent_type_wire)
            .transpose()?;
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(result)
    }

    async fn get_all_agent_types(
        accessor: &Accessor<U, Self>,
    ) -> anyhow::Result<Vec<wire::RegisteredAgentType>> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (service, environment, (component, revision), captured, activity) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                anyhow::Ok((
                    ctx.agent_types_service().clone(),
                    ctx.owned_agent_id.environment_id,
                    ctx.agent_type_lookup_component()?,
                    ctx.attribution.capture(),
                    ctx.tail_work_tracker().activity(),
                ))
            })?;
        let (send, receive) = tokio::sync::oneshot::channel();
        accessor.spawn(async move |accessor| {
            captured
                .run(async move {
                    let _activity = activity;
                    let result = async {
                        let mut handle = DurableCallSession::<
                            GolemAgentGetAllAgentTypes,
                            NotCancellable,
                        >::start_access_with_options(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::ReadRemote,
                            AccessClaimOptions {
                                invocation_id,
                                ..Default::default()
                            },
                            HostRequestNoInput {},
                        )
                        .await?;
                        if !handle.is_live() {
                            match handle
                                .replay_access_deferred(accessor, accessor.getter())
                                .await?
                            {
                                DeferredCallReplayOutcome::Replayed(response, delivery) => {
                                    return Ok((response, delivery));
                                }
                                DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                            }
                        }
                        let result = loop {
                            let result = service
                                .get_all(environment, component, revision)
                                .await
                                .map_err(|error| error.to_string());
                            match handle
                                .try_trigger_retry_or_loop_context(
                                    accessor,
                                    accessor.getter(),
                                    &result,
                                    |_| HostFailureKind::Transient,
                                    RetryProperties::new(),
                                )
                                .await?
                            {
                                InternalRetryResult::Persist => break result,
                                InternalRetryResult::RetryInternally => continue,
                            }
                        };
                        Ok(handle
                            .complete_access_deferred(
                                accessor,
                                accessor.getter(),
                                HostResponseGolemAgentAgentTypes { result },
                            )
                            .await?)
                    }
                    .await;
                    match send.send(result) {
                        Ok(()) | Err(Ok(_)) => Ok(()),
                        Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                    }
                })
                .await
        })?;
        let (response, delivery) = receive.await.map_err(|_| {
            WorkerExecutorError::runtime("agent-type discovery continuation ended without a result")
        })??;
        let result = response
            .result
            .map_err(|error| anyhow!(error))?
            .into_iter()
            .map(encode_registered_agent_type_schema_wire)
            .collect::<anyhow::Result<Vec<_>>>()?;
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(result)
    }

    async fn create_webhook(
        accessor: &Accessor<U, Self>,
        promise_id: core_wire::PromiseId,
    ) -> anyhow::Result<Result<String, WebhookError>> {
        let promise_id: PromiseId = golem_component_host::agent::decode_promise_id(promise_id);
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (environment, service, same_type, agent_type, targets, captured, activity) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                anyhow::Ok((
                    ctx.owner_environment_identity().environment_id,
                    ctx.state.agent_webhooks_service.clone(),
                    promise_id.agent_id.type_id() == ctx.agent_id().type_id(),
                    ctx.state
                        .owner_context
                        .agent()
                        .map(|id| id.agent_type.clone()),
                    agent_method_target(agent_owner(ctx)?, AgentVerb::Invoke, "create-webhook")
                        .map(|target| vec![target])
                        .map_err(|_| WEBHOOK_PERMISSION_DENIED.to_string()),
                    ctx.attribution.capture(),
                    ctx.tail_work_tracker().activity(),
                ))
            })?;
        let (send, receive) = tokio::sync::oneshot::channel();
        accessor.spawn(async move |accessor| {
            captured.run(async move {
                let _activity = activity;
                let result = async {
                    let (mut handle, decision) = DurableCallSession::<GolemAgentCreateWebhook, NotCancellable>::start_authorized_access(
                        accessor, accessor.getter(), DurableFunctionType::ReadRemote,
                        AccessClaimOptions { invocation_id, ..Default::default() },
                        HostRequestGolemApiPromiseId { promise_id: promise_id.clone() }, targets,
                    ).await?;
                    if !handle.is_live() {
                        match handle.replay_access_deferred(accessor, accessor.getter()).await? {
                            DeferredCallReplayOutcome::Replayed(response, delivery) => return Ok((response, delivery)),
                            DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                        }
                    }
                    let result = if decision.is_some_and(|decision| decision.is_err()) {
                        Err(WEBHOOK_PERMISSION_DENIED.to_string())
                    } else if !same_type {
                        Err("Attempted to create a webhook for a promise not created by an agent of the current agent type".to_string())
                    } else if let Some(agent_type) = agent_type {
                        match service.get_agent_webhook_url_for_promise(environment, &agent_type, &promise_id).await {
                            Ok(Some(url)) => Ok(url),
                            Ok(None) => return Err(handle.trap(anyhow!(
                                "Agent is not currently deployed as part of an http api. Only deployed agents can create webhook urls"
                            ))),
                            Err(error) => return Err(handle.trap(error)),
                        }
                    } else {
                        Err("Creating webhook urls is only supported for agentic components".to_string())
                    };
                    Ok(handle.complete_access_deferred(
                        accessor, accessor.getter(), HostResponseGolemAgentWebhookUrl { result },
                    ).await?)
                }.await;
                match send.send(result) {
                    Ok(()) | Err(Ok(_)) => Ok(()),
                    Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                }
            }).await
        })?;
        let (response, delivery) = receive.await.map_err(|_| {
            WorkerExecutorError::runtime("webhook creation continuation ended without a result")
        })??;
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(response.result.map_err(webhook_error))
    }
}

pub(crate) async fn lookup_agent_type_access<U, Ctx, Pair, Lookup, LookupFuture>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    invocation_id: InvocationIdSource,
    request: Pair::Req,
    mut lookup: Lookup,
    respond: fn(Result<Option<RegisteredAgentType>, String>) -> Pair::Resp,
) -> anyhow::Result<(Pair::Resp, CompletionDelivery)>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    Pair: golem_common::model::oplog::payload::HostPayloadPair + Sync,
    Lookup: FnMut() -> LookupFuture + Send + 'static,
    LookupFuture: Future<Output = Result<Option<RegisteredAgentType>, String>> + Send,
{
    let (captured, activity) = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        (
            ctx.attribution.capture(),
            ctx.tail_work_tracker().activity(),
        )
    });
    let (send, receive) = tokio::sync::oneshot::channel();
    accessor.spawn(async move |accessor| {
        captured
            .run(async move {
                let _activity = activity;
                let result = async {
                    let mut handle =
                        DurableCallSession::<Pair, NotCancellable>::start_access_with_options(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::ReadRemote,
                            AccessClaimOptions {
                                invocation_id,
                                ..Default::default()
                            },
                            request,
                        )
                        .await?;
                    if !handle.is_live() {
                        match handle
                            .replay_access_deferred(accessor, accessor.getter())
                            .await?
                        {
                            DeferredCallReplayOutcome::Replayed(response, delivery) => {
                                return Ok((response, delivery));
                            }
                            DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                        }
                    }
                    let result = loop {
                        let result = lookup().await;
                        match handle
                            .try_trigger_retry_or_loop_context(
                                accessor,
                                accessor.getter(),
                                &result,
                                |_| HostFailureKind::Transient,
                                RetryProperties::new(),
                            )
                            .await?
                        {
                            InternalRetryResult::Persist => break result,
                            InternalRetryResult::RetryInternally => continue,
                        }
                    };
                    Ok(handle
                        .complete_access_deferred(accessor, accessor.getter(), respond(result))
                        .await?)
                }
                .await;
                match send.send(result) {
                    Ok(()) | Err(Ok(_)) => Ok(()),
                    Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                }
            })
            .await
    })?;
    receive.await.map_err(|_| {
        WorkerExecutorError::runtime("agent-type lookup continuation ended without a result")
    })?
}

impl<Ctx: WorkerCtx> SharedDurableContext<Ctx> {
    async fn config_value_denied(
        &self,
        path: &[String],
        check_wallet: bool,
    ) -> Result<bool, golem_service_base::error::worker_executor::WorkerExecutorError> {
        let (targets, is_secret_config, environment_id, environments) = self.with_ctx(|ctx| {
            let is_secret_config = ctx.is_secret_config(path);
            (
                ctx.config_permission_targets(path, is_secret_config, check_wallet),
                is_secret_config,
                ctx.owner_environment_identity().environment_id,
                ctx.state.environment_state_service.clone(),
            )
        });
        let mut targets = match targets {
            Ok(targets) => targets,
            Err(()) => return Ok(true),
        };
        if is_secret_config && check_wallet {
            let Some(owner) = environments.get_environment_owner(environment_id).await? else {
                return Ok(true);
            };
            targets.push(secret_hold_target_for_path(owner, path)?);
        }
        Ok(if targets.is_empty() {
            false
        } else {
            authorize_live_permissions_at_serialized_access(
                self,
                |ctx| ctx.durable_ctx_mut(),
                &targets,
            )
            .await?
            .is_err()
        })
    }

    pub(crate) async fn get_config_value(
        &mut self,
        path: Vec<String>,
        expected: core_wire::SchemaGraph,
    ) -> anyhow::Result<Result<core_wire::SchemaValueTree, ConfigValueError>> {
        let expected_graph = decode_graph(&expected).map_err(|error| {
            anyhow!(
                "Expected config type for path {} is not a valid schema graph: {error}",
                path.join(".")
            )
        })?;
        if let Some(result) = self.with_ctx(|ctx| {
            matches!(ctx.owner_context(), ResolvedOwnerContext::OplogProcessor)
                .then(|| ctx.resolve_processor_config(&path, &expected_graph))
        }) {
            return result;
        }
        let store = self.clone();
        let mut denied = None;
        let mut call = DurableCallSession::<GolemAgentGetConfigValue, NotCancellable>::start_context_with_options(
            self, |ctx| ctx.durable_ctx_mut(), DurableFunctionType::ReadRemote, AccessClaimOptions::default(),
            async |start| {
                if start.is_live {
                    denied = Some(store.config_value_denied(&path, store.with_ctx(|ctx| ctx.state.is_live())).await?);
                }
                Ok(HostRequestGolemAgentGetConfigValue { path: path.clone(), expected_type: expected_graph.clone() })
            },
        ).await?;
        let response = 'response: {
            if !call.is_live() {
                match call.replay_context(self).await? {
                    CallReplayOutcome::Replayed(response) => break 'response response,
                    CallReplayOutcome::Incomplete(live) => call = live,
                }
            }
            let result = async {
                let denied = match denied {
                    Some(denied) => denied,
                    None => self.config_value_denied(&path, true).await?,
                };
                if denied {
                    Ok(HostResponseGolemAgentGetConfigValue {
                        result: Err("permission denied".to_string()),
                    })
                } else {
                    let value = self
                        .with_ctx(|ctx| ctx.resolve_config_value(path.clone(), expected_graph))
                        .await?;
                    Ok::<_, anyhow::Error>(HostResponseGolemAgentGetConfigValue {
                        result: Ok(value),
                    })
                }
            }
            .await;
            let response = match result {
                Ok(response) => response,
                Err(error) => return Err(call.trap(error)),
            };
            call.complete(self, response).await?
        };
        let value = match response.result {
            Ok(value) => value,
            Err(_) => return Ok(Err(ConfigValueError::PermissionDenied)),
        };
        let encoded = if self.with_ctx(|ctx| ctx.is_secret_config(&path)) {
            self.with_ctx(|ctx| encode_value_with(&value, ctx))
        } else {
            encode_value(&value)
        }
        .map_err(|error| anyhow!("Failed to encode config value to wire form: {error}"))?;
        Ok(Ok(encoded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workerctx::default::Context;
    use golem_common::model::agent::TypedAgentConfigEntry;
    use golem_common::schema::IntoTypedSchemaValue;
    use golem_schema::schema::wit::decode_value;
    use test_r::test;

    #[test]
    fn processor_config_is_denied_outside_a_batch() {
        let path = vec!["limit".into()];
        let value = 7u32.into_typed_schema_value().unwrap();
        let mut invocation = InvocationExecutionState::default();
        invocation.authorize_by_operator(true);
        invocation.set_processor_config(vec![TypedAgentConfigEntry {
            path: path.clone(),
            value: value.clone(),
        }]);
        invocation.authorize_by_operator(false);
        invocation.authorize_by_operator(true);
        assert!(invocation.processor_config().unwrap().is_empty());
        invocation.authorize_by_operator(false);

        for invocation in [None, Some(&invocation)] {
            let result = DurableWorkerCtx::<Context>::resolve_processor_config_for_invocation(
                invocation,
                false,
                &path,
                value.graph(),
            )
            .unwrap();
            assert!(matches!(result, Err(ConfigValueError::PermissionDenied)));
        }
    }

    #[test]
    fn processor_config_is_denied_inside_a_nested_entity_invocation() {
        let path = vec!["limit".into()];
        let value = 7u32.into_typed_schema_value().unwrap();
        let mut batch = InvocationExecutionState::default();
        batch.authorize_by_operator(true);
        batch.set_processor_config(vec![TypedAgentConfigEntry {
            path: path.clone(),
            value: value.clone(),
        }]);

        let read = |in_entity_invocation| {
            DurableWorkerCtx::<Context>::resolve_processor_config_for_invocation(
                Some(&batch),
                in_entity_invocation,
                &path,
                value.graph(),
            )
            .unwrap()
        };
        let result = read(false).expect("the batch itself may read the value");
        assert_eq!(&decode_value(&result).unwrap(), value.value());
        assert!(matches!(
            read(true),
            Err(ConfigValueError::PermissionDenied)
        ));
    }

    fn secret_snapshot_value() -> SchemaValue {
        SchemaValue::Secret(SecretValuePayload {
            secret_id: uuid::Uuid::nil(),
            environment_id: uuid::Uuid::nil().into(),
            owner: golem_schema::schema::schema_value::SecretOwner::Environment,
            config_key: None,
            resolved_at: jiff::Timestamp::now(),
            category: None,
        })
    }

    #[test]
    fn secret_config_replay_shape_rejects_plaintext_values() {
        validate_secret_config_result_shape("apiKey", false, &secret_snapshot_value()).unwrap();
        validate_secret_config_result_shape(
            "apiKey",
            true,
            &SchemaValue::Option {
                inner: Some(Box::new(secret_snapshot_value())),
            },
        )
        .unwrap();
        validate_secret_config_result_shape("apiKey", true, &SchemaValue::Option { inner: None })
            .unwrap();

        validate_secret_config_result_shape(
            "apiKey",
            false,
            &SchemaValue::String("plaintext".to_string()),
        )
        .expect_err("required secret config replay must not accept plaintext");
        validate_secret_config_result_shape(
            "apiKey",
            true,
            &SchemaValue::Option {
                inner: Some(Box::new(SchemaValue::String("plaintext".to_string()))),
            },
        )
        .expect_err("optional secret config replay must not accept plaintext");
    }
}

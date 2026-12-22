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

pub(crate) mod disguise;
pub(crate) mod recipe;
pub(crate) mod resolver;
pub mod types;
mod verify_mac;

use crate::durable_host::attribution::with_import_access;
use crate::durable_host::authorization::context::OperatorBypass;
use crate::durable_host::authorization::targets::secret_target;
use crate::durable_host::concurrent::initiation::{InitiationAccess, InlineInitiationAccess};
use crate::durable_host::concurrent::{
    AccessClaimOptions, AccessorContext, DeferredCallReplayOutcome, DurableCallSession,
    NotCancellable, access_invocation_id,
};
use crate::durable_host::durability::HostFailureKind;
use crate::durable_host::runtime_image::resources::PushResource;
use crate::durable_host::secrets::types::SecretEntry;
use crate::durable_host::{DurabilityHost, DurableWorkerCtx, InternalRetryResult};
use crate::preview2::golem::secrets::reveal;
use crate::preview2::golem::secrets::types as secret_types;
use crate::preview2::golem::secrets::types::{SecretError, SecretId, SecretMetadata};
use crate::workerctx::WorkerCtx;
use anyhow::anyhow;
use golem_common::model::RetryProperties;
use golem_common::model::agent_secret::{
    AgentSecretReadMode, AgentSecretRevisionSelector, CanonicalAgentSecretPath,
};
use golem_common::model::card::PermissionTarget;
use golem_common::model::card::SecretVerb;
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::oplog::DurableFunctionType;
use golem_common::model::oplog::host_functions::GolemSecretsReveal;
use golem_common::model::oplog::payload::egress_auth::EgressAuthKind;
use golem_common::model::oplog::payload::types::{
    SecretRevealAudit, SecretRevealError, SerializableDateTime,
};
use golem_common::model::oplog::payload::{HostRequestSecretReveal, HostResponseSecretRevealed};
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::schema_type::SchemaType;
use golem_common::schema::schema_value::{SchemaValue, SecretValuePayload};
use golem_common::schema::validation::subtyping::is_equivalent_cross_graph;
use golem_common::schema::validation::value::validate_value;
use golem_schema::schema::wit::wire::{HostSecretWithStore, SchemaValueTree};
use golem_schema::schema::wit::{SecretHandleRep, SecretResolver, decode_graph, encode_value_with};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::agent_secret::AgentSecret;
use wasmtime::component::{Accessor, HasSelf, Resource};

use crate::durable_host::schema_value_stream::CoreTypesHost;

impl From<EgressAuthKind> for secret_types::EgressAuthKind {
    fn from(kind: EgressAuthKind) -> Self {
        match kind {
            EgressAuthKind::Destination => Self::Destination,
            EgressAuthKind::Hold => Self::Hold,
            EgressAuthKind::Network => Self::Network,
            EgressAuthKind::DeletedRevision => Self::DeletedRevision,
            EgressAuthKind::ConsentPending => Self::ConsentPending,
            EgressAuthKind::BodyTooLarge => Self::BodyTooLarge,
            EgressAuthKind::TokenEndpoint => Self::TokenEndpoint,
        }
    }
}

impl From<secret_types::EgressAuthKind> for EgressAuthKind {
    fn from(kind: secret_types::EgressAuthKind) -> Self {
        match kind {
            secret_types::EgressAuthKind::Destination => Self::Destination,
            secret_types::EgressAuthKind::Hold => Self::Hold,
            secret_types::EgressAuthKind::Network => Self::Network,
            secret_types::EgressAuthKind::DeletedRevision => Self::DeletedRevision,
            secret_types::EgressAuthKind::ConsentPending => Self::ConsentPending,
            secret_types::EgressAuthKind::BodyTooLarge => Self::BodyTooLarge,
            secret_types::EgressAuthKind::TokenEndpoint => Self::TokenEndpoint,
        }
    }
}

pub(super) fn secret_entry<'a, Ctx: WorkerCtx>(
    ctx: &'a mut DurableWorkerCtx<Ctx>,
    secret: &Resource<SecretHandleRep>,
) -> anyhow::Result<&'a SecretEntry> {
    ctx.table()
        .get(secret)?
        .downcast_ref::<SecretEntry>()
        .ok_or_else(|| anyhow!("secret resource had unexpected payload type"))
}

fn secret_id_bytes(entry: &SecretEntry) -> SecretId {
    SecretId {
        bytes: entry.secret_id.0.as_bytes().to_vec(),
    }
}

fn secret_metadata(entry: &SecretEntry) -> SecretMetadata {
    SecretMetadata {
        config_key: entry.config_key.clone(),
        version: None,
        resolved_at: crate::wasi_oplog::time::replay_instant(SerializableDateTime::from(
            entry.resolved_at,
        )),
        category: entry.category.clone(),
    }
}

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

fn secret_inner_type(graph: &SchemaGraph) -> &SchemaType {
    resolve_schema_ref(graph, &graph.root)
}

fn validate_expected_type(
    secret: &AgentSecret,
    expected_graph: &SchemaGraph,
) -> Result<(), SecretRevealError> {
    let pinned_inner = secret_inner_type(&secret.secret_type);

    if is_equivalent_cross_graph(
        &secret.secret_type,
        pinned_inner,
        expected_graph,
        &expected_graph.root,
    ) {
        Ok(())
    } else {
        Err(SecretRevealError::Unavailable(
            "expected reveal type is not compatible with the secret's pinned inner type"
                .to_string(),
        ))
    }
}

pub(super) fn validate_secret_value(
    secret: &AgentSecret,
    value: &SchemaValue,
) -> Result<(), SecretRevealError> {
    let pinned_inner = secret_inner_type(&secret.secret_type);

    validate_value(&secret.secret_type, pinned_inner, value)
        .map_err(|_| SecretRevealError::Internal("stored secret value is invalid".to_string()))
}

pub(super) fn canonical_config_key(
    entry: &SecretEntry,
) -> Result<CanonicalAgentSecretPath, SecretRevealError> {
    entry
        .config_key
        .clone()
        .map(CanonicalAgentSecretPath)
        .ok_or_else(|| {
            SecretRevealError::Unavailable(
                "secret handle is not backed by a versioned config key".to_string(),
            )
        })
}

pub(super) fn canonical_secret_resource(
    segments: Option<&[String]>,
) -> Result<String, SecretRevealError> {
    let segments = segments.ok_or_else(|| {
        SecretRevealError::Unavailable(
            "secret handle is not backed by a versioned config key".to_string(),
        )
    })?;
    if segments.is_empty()
        || segments
            .iter()
            .any(|segment| segment.is_empty() || segment.contains('.') || segment.contains('*'))
    {
        return Err(SecretRevealError::Internal(
            "secret handle has an invalid config key".to_string(),
        ));
    }
    Ok(segments.join("."))
}

pub(crate) fn secret_hold_target_for_path(
    owner: EnvironmentOwnerPattern,
    segments: &[String],
) -> Result<PermissionTarget, WorkerExecutorError> {
    let resource = canonical_secret_resource(Some(segments))
        .map_err(|_| WorkerExecutorError::runtime("secret handle has an invalid config key"))?;
    secret_target(owner, SecretVerb::Hold, &resource)
        .map_err(|_| WorkerExecutorError::runtime("secret handle has an invalid config key"))
}

pub(crate) fn secret_entries_for_value(
    value: &SchemaValue,
) -> Result<Vec<SecretEntry>, WorkerExecutorError> {
    fn collect(
        value: &SchemaValue,
        paths: &mut Vec<SecretEntry>,
    ) -> Result<(), WorkerExecutorError> {
        match value {
            SchemaValue::Record { fields }
            | SchemaValue::Tuple { elements: fields }
            | SchemaValue::List { elements: fields }
            | SchemaValue::FixedList { elements: fields } => {
                for value in fields {
                    collect(value, paths)?;
                }
            }
            SchemaValue::Variant(payload) => {
                if let Some(value) = &payload.payload {
                    collect(value, paths)?;
                }
            }
            SchemaValue::Map { entries } => {
                for (key, value) in entries {
                    collect(key, paths)?;
                    collect(value, paths)?;
                }
            }
            SchemaValue::Option { inner: Some(value) } => collect(value, paths)?,
            SchemaValue::Option { inner: None } => {}
            SchemaValue::Result(result) => match result {
                golem_common::schema::schema_value::ResultValuePayload::Ok { value }
                | golem_common::schema::schema_value::ResultValuePayload::Err { value } => {
                    if let Some(value) = value {
                        collect(value, paths)?;
                    }
                }
            },
            SchemaValue::Union(payload) => collect(&payload.body, paths)?,
            SchemaValue::Secret(snapshot) => {
                let entry = SecretEntry::from_snapshot(snapshot)
                    .map_err(|_| WorkerExecutorError::runtime("invalid secret handle snapshot"))?;
                canonical_config_key(&entry).map_err(|_| {
                    WorkerExecutorError::runtime(
                        "secret handle is not backed by a versioned config key",
                    )
                })?;
                paths.push(entry);
            }
            _ => {}
        }
        Ok(())
    }

    let mut paths = Vec::new();
    collect(value, &mut paths)?;
    Ok(paths)
}

pub(crate) async fn secret_hold_targets_for_value(
    environments: &dyn crate::services::environment_state::EnvironmentStateService,
    holder_environment_id: golem_common::model::environment::EnvironmentId,
    value: &SchemaValue,
) -> Result<(Vec<PermissionTarget>, OperatorBypass), WorkerExecutorError> {
    resolver::permission_targets(
        environments,
        holder_environment_id,
        &secret_entries_for_value(value)?,
    )
    .await
}

async fn secret_reveal_denial<Ctx: WorkerCtx>(
    access: &mut impl InitiationAccess<Ctx>,
    entry: &SecretEntry,
) -> Result<Option<SecretRevealError>, WorkerExecutorError> {
    let config_key = match canonical_config_key(entry) {
        Ok(config_key) => config_key,
        Err(error) => return Ok(Some(error)),
    };
    let scope_key = config_key.clone();
    let (scope_denied, service, environment, suppressed) = access
        .window(move |ctx| {
            (
                ctx.entity_invocation_scope().is_some_and(|scope| {
                    !scope
                        .activation()
                        .policy()
                        .secret_keys_revealable()
                        .contains(&scope_key)
                }),
                ctx.state.environment_state_service.clone(),
                ctx.owner_environment_identity().environment_id,
                ctx.state.durability_is_suppressed() && !ctx.state.is_live(),
            )
        })
        .await?;
    if scope_denied {
        return Ok(Some(SecretRevealError::Unavailable(format!(
            "Entity invocation is not allowed to reveal secret config key {config_key}"
        ))));
    }
    Ok(match resolver::permission_target(service.as_ref(), environment, entry, SecretVerb::Reveal)
        .await?
    {
        Ok(_) if suppressed => None,
        Ok((target, bypass)) => {
            crate::durable_host::call_coordinator::authorize_live_permissions_at_serialized_initiation_with(
                access, &[target], bypass,
            )
            .await?
            .err()
            .map(|_| permission_denied())
        }
        Err(error) => Some(error),
    })
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    pub(crate) async fn secret_holds_allowed_for_value(
        &mut self,
        value: &SchemaValue,
    ) -> Result<bool, WorkerExecutorError> {
        if !self.state.is_live() {
            return Ok(true);
        }
        let (targets, bypass) = match secret_hold_targets_for_value(
            self.state.environment_state_service.as_ref(),
            self.owner_environment_identity().environment_id,
            value,
        )
        .await
        {
            Ok(targets) => targets,
            Err(WorkerExecutorError::PermissionDenied { .. }) => return Ok(false),
            Err(error) => return Err(error),
        };
        if targets.is_empty() {
            Ok(true)
        } else {
            Ok(self
                .authorize_live_permissions_with(&targets, bypass)
                .await?
                .is_ok())
        }
    }
}

fn permission_denied() -> SecretRevealError {
    SecretRevealError::Unavailable("secret permission denied".to_string())
}

fn classify_secret_revision_error(error: &WorkerExecutorError) -> HostFailureKind {
    match error {
        WorkerExecutorError::InvalidRequest { .. }
        | WorkerExecutorError::AgentAlreadyExists { .. }
        | WorkerExecutorError::CreateIdempotencyKeyConflict { .. }
        | WorkerExecutorError::AgentNotFound { .. }
        | WorkerExecutorError::AgentNeverLive { .. }
        | WorkerExecutorError::NeverLiveEffectRefused { .. }
        | WorkerExecutorError::PromiseNotFound { .. }
        | WorkerExecutorError::PromiseDropped { .. }
        | WorkerExecutorError::PromiseAlreadyCompleted { .. }
        | WorkerExecutorError::ParamTypeMismatch { .. }
        | WorkerExecutorError::NoValueInMessage
        | WorkerExecutorError::ValueMismatch { .. }
        | WorkerExecutorError::UnexpectedOplogEntry { .. }
        | WorkerExecutorError::InvalidAccount
        | WorkerExecutorError::PreviousInvocationFailed { .. }
        | WorkerExecutorError::PreviousInvocationExited
        | WorkerExecutorError::ComponentNotFound { .. } => HostFailureKind::Permanent,
        _ => HostFailureKind::Transient,
    }
}

fn reveal_error_to_wit(error: SecretRevealError) -> SecretError {
    match error {
        SecretRevealError::Unavailable(message) => SecretError::Unavailable(message),
        SecretRevealError::Internal(message) => SecretError::Internal(message),
    }
}

impl<T: Send + 'static, Ctx: WorkerCtx> HostSecretWithStore<T> for CoreTypesHost<Ctx> {
    async fn drop(
        accessor: &Accessor<T, Self>,
        rep: Resource<SecretHandleRep>,
    ) -> anyhow::Result<()> {
        accessor.with(|mut access| {
            let ctx = access.get();
            DurabilityHost::observe_function_call(ctx, "golem::core::secret", "drop");
            ctx.table().delete(rep)?;
            Ok(())
        })
    }
}

impl<Ctx: WorkerCtx> SecretResolver for DurableWorkerCtx<Ctx> {
    type Error = WorkerExecutorError;

    fn snapshot_secret_handle(
        &mut self,
        handle: Resource<SecretHandleRep>,
    ) -> Result<SecretValuePayload, Self::Error> {
        let entry = self
            .table()
            .delete(handle)
            .map_err(|e| WorkerExecutorError::runtime(format!("invalid secret handle: {e}")))?
            .into_payload::<SecretEntry>()
            .map_err(|_| {
                WorkerExecutorError::runtime("secret resource had unexpected payload type")
            })?;

        Ok(entry.to_snapshot())
    }

    fn secret_handle_from_snapshot(
        &mut self,
        snapshot: &SecretValuePayload,
    ) -> Result<Resource<SecretHandleRep>, Self::Error> {
        let entry = SecretEntry::from_snapshot(snapshot)
            .map_err(|e| WorkerExecutorError::runtime(format!("invalid secret snapshot: {e}")))?;
        self.table()
            .push_resource(SecretHandleRep::new(entry))
            .map_err(|e| {
                WorkerExecutorError::runtime(format!("failed to create secret handle: {e}"))
            })
    }

    fn drop_secret_handle(&mut self, handle: Resource<SecretHandleRep>) {
        let _ = self.table().delete(handle);
    }
}

impl<Ctx: WorkerCtx> secret_types::Host for DurableWorkerCtx<Ctx> {
    async fn id(&mut self, s: Resource<SecretHandleRep>) -> anyhow::Result<SecretId> {
        DurabilityHost::observe_function_call(self, "golem::secrets::types", "id");
        Ok(secret_id_bytes(secret_entry(self, &s)?))
    }

    async fn metadata(&mut self, s: Resource<SecretHandleRep>) -> anyhow::Result<SecretMetadata> {
        DurabilityHost::observe_function_call(self, "golem::secrets::types", "metadata");
        Ok(secret_metadata(secret_entry(self, &s)?))
    }
}

impl<Ctx: WorkerCtx> reveal::Host for DurableWorkerCtx<Ctx> {}

impl<U: Send + 'static, Ctx: WorkerCtx> reveal::HostWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn reveal(
        accessor: &Accessor<U, Self>,
        s: Resource<SecretHandleRep>,
        expected: golem_schema::schema::wit::wire::SchemaGraph,
    ) -> anyhow::Result<Result<SchemaValueTree, SecretError>> {
        let entry = with_import_access(accessor, |mut access| {
            Ok::<_, anyhow::Error>(secret_entry(access.get(), &s)?.clone())
        })?;
        let expected_graph = match decode_graph(&expected) {
            Ok(graph) => graph,
            Err(error) => {
                return Ok(Err(SecretError::Internal(format!(
                    "invalid expected schema graph: {error}"
                ))));
            }
        };
        let request = HostRequestSecretReveal {
            identity: entry.identity(),
            expected_type: expected_graph.clone(),
        };
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (service, environment, calling_agent, captured, activity) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                (
                    ctx.state.environment_state_service.clone(),
                    ctx.owner_environment_identity().environment_id,
                    ctx.owned_agent_id.agent_id,
                    ctx.attribution.capture(),
                    ctx.tail_work_tracker().activity(),
                )
            });
        let (send, receive) = tokio::sync::oneshot::channel();
        accessor.spawn(async move |accessor| {
            let future = async move {
                let _activity = activity;
                let result = async {
                    let (decide, decision) = tokio::sync::oneshot::channel();
                    let initial_entry = entry.clone();
                    let initial_request = request.clone();
                    let mut handle: DurableCallSession<GolemSecretsReveal, NotCancellable> =
                        DurableCallSession::start_access_with_options_and_builder(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::ReadRemote,
                            AccessClaimOptions {
                                invocation_id,
                                ..Default::default()
                            },
                            move |context, mut access| {
                                Box::pin(async move {
                                    let denied = if context.is_live {
                                        secret_reveal_denial(&mut access, &initial_entry).await?
                                    } else {
                                        None
                                    };
                                    let _ = decide.send(denied);
                                    Ok(initial_request)
                                })
                            },
                        )
                        .await?;
                    let mut denied = decision.await.map_err(|_| {
                        handle.trap(WorkerExecutorError::runtime(
                            "secret reveal lost its authorization decision",
                        ))
                    })?;
                    if !handle.is_live() {
                        let recorded = handle
                            .recorded_request_access(accessor, accessor.getter())
                            .await?;
                        if recorded != request {
                            return Err(handle.trap(WorkerExecutorError::unexpected_oplog_entry(
                                handle.start_index(),
                                "matching secret identity and expected type",
                                "different secret reveal request",
                            )));
                        }
                    }

                    let mut live_secret = None;
                    let (response, delivery) = 'reveal: {
                        if !handle.is_live() {
                            match handle
                                .replay_access_deferred(accessor, accessor.getter())
                                .await?
                            {
                                DeferredCallReplayOutcome::Replayed(response, delivery) => {
                                    break 'reveal (response, delivery);
                                }
                                DeferredCallReplayOutcome::Incomplete(live) => {
                                    handle = live;
                                    denied = secret_reveal_denial(
                                        &mut InlineInitiationAccess::new(&mut AccessorContext::new(
                                            accessor,
                                            accessor.getter(),
                                        )),
                                        &entry,
                                    )
                                    .await
                                    .map_err(|error| handle.trap(error))?;
                                }
                            }
                        }

                        if let Some(error) = denied {
                            break 'reveal handle
                                .complete_access_deferred(
                                    accessor,
                                    accessor.getter(),
                                    HostResponseSecretRevealed {
                                        secret_id: entry.secret_id.0,
                                        resolved_at: entry.resolved_at.into(),
                                        result: Err(error),
                                        audit: SecretRevealAudit {
                                            calling_agent,
                                            config_key: None,
                                            timestamp: jiff::Timestamp::now().into(),
                                        },
                                    },
                                )
                                .await?;
                        }

                        let config_key = match canonical_config_key(&entry) {
                            Ok(path) => path,
                            Err(error) => {
                                break 'reveal handle
                                    .complete_access_deferred(
                                        accessor,
                                        accessor.getter(),
                                        HostResponseSecretRevealed {
                                            secret_id: entry.secret_id.0,
                                            resolved_at: entry.resolved_at.into(),
                                            result: Err(error),
                                            audit: SecretRevealAudit {
                                                calling_agent,
                                                config_key: entry.config_key.clone(),
                                                timestamp: jiff::Timestamp::now().into(),
                                            },
                                        },
                                    )
                                    .await?;
                            }
                        };

                        let secret = loop {
                            let result = service
                                .get_agent_secret_revision(
                                    entry.environment_id,
                                    entry.owner.clone(),
                                    entry.secret_id,
                                    config_key.clone(),
                                    AgentSecretRevisionSelector::Current,
                                    AgentSecretReadMode::Live,
                                )
                                .await;
                            match handle
                                .try_trigger_retry_or_loop_context(
                                    accessor,
                                    accessor.getter(),
                                    &result,
                                    classify_secret_revision_error,
                                    RetryProperties::new(),
                                )
                                .await?
                            {
                                InternalRetryResult::Persist => break result,
                                InternalRetryResult::RetryInternally => continue,
                            }
                        };

                        let result = match secret {
                            Ok(Some(secret)) => {
                                let revision = secret.revision;
                                let mut result = validate_expected_type(&secret, &expected_graph)
                                    .and_then(|()| {
                                        let value = secret.secret_value.as_ref().ok_or_else(|| {
                                            SecretRevealError::Unavailable(
                                                "secret value is missing".to_string(),
                                            )
                                        })?;
                                        validate_secret_value(&secret, value)
                                    });
                                if result.is_ok() && let Some(value) = &secret.secret_value {
                                    let is_live = with_import_access(accessor, |mut access| {
                                        access.get().state.is_live()
                                    });
                                    if is_live {
                                        let allowed = match secret_hold_targets_for_value(
                                            service.as_ref(), environment, value,
                                        ).await {
                                            Ok((targets, _)) if targets.is_empty() => true,
                                            Ok((targets, bypass)) => {
                                                crate::durable_host::call_coordinator::authorize_live_permissions_at_serialized_access_with(
                                                    accessor, accessor.getter(), &targets, bypass,
                                                )
                                                .await
                                                .map_err(|error| handle.trap(error))?
                                                .is_ok()
                                            }
                                            Err(WorkerExecutorError::PermissionDenied { .. }) => false,
                                            Err(error) => return Err(handle.trap(error)),
                                        };
                                        if !allowed {
                                            result = Err(permission_denied());
                                        }
                                    }
                                }
                                if result.is_ok() {
                                    live_secret = Some(secret);
                                }
                                result.map(|()| revision)
                            }
                            Ok(None) => Err(SecretRevealError::Unavailable(
                                "secret is unavailable".to_string(),
                            )),
                            Err(error) => Err(SecretRevealError::Internal(error.to_string())),
                        };

                        handle
                            .complete_access_deferred(
                                accessor,
                                accessor.getter(),
                                HostResponseSecretRevealed {
                                    secret_id: entry.secret_id.0,
                                    resolved_at: entry.resolved_at.into(),
                                    result,
                                    audit: SecretRevealAudit {
                                        calling_agent,
                                        config_key: entry.config_key.clone(),
                                        timestamp: jiff::Timestamp::now().into(),
                                    },
                                },
                            )
                            .await?
                    };

                    let value = async {
                        if response.secret_id != entry.secret_id.0 {
                            return Ok(Err(SecretError::Internal(
                                "persisted secret reveal response does not match the requested secret".to_string(),
                            )));
                        }

                        let revision = match response.result {
                            Ok(revision) => revision,
                            Err(error) => return Ok(Err(reveal_error_to_wit(error))),
                        };

                        let secret = match live_secret {
                            Some(secret) => secret,
                            None => match service
                                .get_agent_secret_revision(
                                    entry.environment_id,
                                    entry.owner.clone(),
                                    entry.secret_id,
                                    match canonical_config_key(&entry) {
                                        Ok(path) => path,
                                        Err(error) => return Ok(Err(reveal_error_to_wit(error))),
                                    },
                                    AgentSecretRevisionSelector::Fixed(revision),
                                    AgentSecretReadMode::Historical,
                                )
                                .await
                            {
                                Ok(Some(secret)) => secret,
                                Ok(None) => {
                                    return Err(anyhow!(
                                        "pinned secret revision {} is no longer available after a successful reveal was persisted",
                                        revision.get()
                                    ));
                                }
                                Err(error) => {
                                    return Err(anyhow!(
                                        "failed to re-materialize pinned secret revision after a successful reveal was persisted: {error}"
                                    ));
                                }
                            },
                        };

                        validate_expected_type(&secret, &expected_graph).map_err(|error| {
                            anyhow!("pinned secret revision no longer matches persisted reveal success: {error:?}")
                        })?;

                        let secret_value = secret.secret_value.as_ref().ok_or_else(|| {
                            anyhow!("pinned secret revision has no value after a successful reveal was persisted")
                        })?;

                        validate_secret_value(&secret, secret_value).map_err(|error| {
                            anyhow!("pinned secret value no longer matches persisted reveal success: {error:?}")
                        })?;

                        Ok(Ok(secret_value.clone()))
                    }.await?;
                    Ok((value, delivery))
                }.await;
                match send.send(result) {
                    Ok(()) | Err(Ok(_)) => Ok(()),
                    Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                }
            };
            captured.run(future).await
        })?;
        let (value, delivery) = receive.await.map_err(|_| {
            WorkerExecutorError::runtime("secret reveal continuation ended without a result")
        })??;
        delivery
            .deliver_at_accessor_terminal_with_result(
                accessor,
                || match value {
                    Err(error) => Ok(Err(error)),
                    Ok(value) => with_import_access(accessor, |mut access| {
                        encode_value_with(&value, access.get())
                            .map(Ok)
                            .map_err(|error| {
                                anyhow!("Failed to encode revealed secret value: {error}")
                            })
                    }),
                },
                Box::new(|_| {}),
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::agent_secret::AgentSecretOwner;
    use golem_common::model::agent_secret::AgentSecretRevision;
    use golem_common::schema::graph::SchemaGraph;
    use golem_common::schema::schema_type::SchemaType;
    use golem_service_base::model::agent_secret::AgentSecret;
    use test_r::test;

    fn secret_with_inner(inner: SchemaType, value: SchemaValue) -> AgentSecret {
        AgentSecret {
            id: golem_common::model::agent_secret::AgentSecretId(uuid::Uuid::nil()),
            owner: golem_common::model::agent_secret::AgentSecretOwner::Environment,
            destinations: vec![],
            environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
            path: golem_common::model::agent_secret::CanonicalAgentSecretPath(vec![
                "apiKey".to_string(),
            ]),
            revision: AgentSecretRevision::INITIAL,
            secret_type: SchemaGraph::anonymous(inner),
            secret_value: Some(value),
        }
    }

    fn secret_value(path: &[&str]) -> SchemaValue {
        SchemaValue::Secret(SecretValuePayload {
            secret_id: uuid::Uuid::nil(),
            environment_id: uuid::Uuid::nil().into(),
            owner: golem_schema::schema::schema_value::SecretOwner::Environment,
            config_key: Some(path.iter().map(|segment| (*segment).to_string()).collect()),
            resolved_at: jiff::Timestamp::now(),
            category: None,
        })
    }

    #[test]
    fn reveal_validation_accepts_matching_inner_type() {
        let secret = secret_with_inner(SchemaType::string(), SchemaValue::String("s3".to_string()));
        let expected = SchemaGraph::anonymous(SchemaType::string());

        validate_expected_type(&secret, &expected).unwrap();
        validate_secret_value(&secret, secret.secret_value.as_ref().unwrap()).unwrap();
    }

    #[test]
    fn reveal_validation_rejects_mismatched_inner_type() {
        let secret = secret_with_inner(SchemaType::string(), SchemaValue::String("s3".to_string()));
        let expected = SchemaGraph::anonymous(SchemaType::u64());

        assert!(matches!(
            validate_expected_type(&secret, &expected),
            Err(SecretRevealError::Unavailable(_))
        ));
    }

    #[test]
    fn secret_id_is_stable_across_resolution_times() {
        let secret_id = golem_common::model::agent_secret::AgentSecretId(uuid::Uuid::nil());
        let first = SecretEntry {
            secret_id,
            environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
            owner: AgentSecretOwner::Environment,
            config_key: Some(vec!["apiKey".to_string()]),
            resolved_at: jiff::Timestamp::now(),
            category: None,
        };
        let second = SecretEntry {
            secret_id,
            environment_id: first.environment_id,
            owner: AgentSecretOwner::Environment,
            config_key: Some(vec!["apiKey".to_string()]),
            resolved_at: jiff::Timestamp::now(),
            category: None,
        };

        assert_eq!(
            secret_id_bytes(&first).bytes,
            secret_id_bytes(&second).bytes
        );
        assert_eq!(secret_id_bytes(&first).bytes, secret_id.0.as_bytes());
    }

    #[test]
    fn canonical_secret_resource_is_exact_and_dot_separated() {
        let entry = SecretEntry {
            secret_id: golem_common::model::agent_secret::AgentSecretId(uuid::Uuid::nil()),
            environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
            owner: AgentSecretOwner::Environment,
            config_key: Some(vec!["service".to_string(), "api-key".to_string()]),
            resolved_at: jiff::Timestamp::now(),
            category: None,
        };

        assert_eq!(
            canonical_secret_resource(entry.config_key.as_deref()).unwrap(),
            "service.api-key"
        );
    }

    #[test]
    fn canonical_secret_resource_rejects_pattern_segments() {
        let entry = SecretEntry {
            secret_id: golem_common::model::agent_secret::AgentSecretId(uuid::Uuid::nil()),
            environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
            owner: AgentSecretOwner::Environment,
            config_key: Some(vec!["service".to_string(), "*".to_string()]),
            resolved_at: jiff::Timestamp::now(),
            category: None,
        };

        assert!(canonical_secret_resource(entry.config_key.as_deref()).is_err());
    }

    #[test]
    fn secret_hold_admission_finds_every_nested_secret_handle() {
        let value = SchemaValue::Record {
            fields: vec![
                SchemaValue::Option {
                    inner: Some(Box::new(secret_value(&["first"]))),
                },
                SchemaValue::Map {
                    entries: vec![(
                        SchemaValue::String("key".to_string()),
                        SchemaValue::Variant(
                            golem_common::schema::schema_value::VariantValuePayload {
                                case: 0,
                                payload: Some(Box::new(secret_value(&["second", "nested"]))),
                            },
                        ),
                    )],
                },
                SchemaValue::Result(golem_common::schema::schema_value::ResultValuePayload::Ok {
                    value: Some(Box::new(SchemaValue::Union(
                        golem_common::schema::schema_value::UnionValuePayload {
                            tag: "secret".to_string(),
                            body: Box::new(secret_value(&["third"])),
                        },
                    ))),
                }),
            ],
        };

        let paths = secret_entries_for_value(&value)
            .unwrap()
            .into_iter()
            .map(|entry| entry.config_key.unwrap().join("."))
            .collect::<Vec<_>>();

        assert_eq!(paths, ["first", "second.nested", "third"]);
    }

    #[test]
    fn secret_hold_admission_rejects_handles_without_a_config_key() {
        let value = SchemaValue::Secret(SecretValuePayload {
            secret_id: uuid::Uuid::nil(),
            environment_id: uuid::Uuid::nil().into(),
            owner: golem_schema::schema::schema_value::SecretOwner::Environment,
            config_key: None,
            resolved_at: jiff::Timestamp::now(),
            category: None,
        });

        assert!(secret_entries_for_value(&value).is_err());
    }
}

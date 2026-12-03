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

use super::canonical_secret_resource;
use super::types::{SecretEntry, owner_from_snapshot};
use crate::durable_host::authorization::context::OperatorBypass;
use crate::durable_host::authorization::targets::secret_target;
use crate::durable_host::concurrent::authorize_live_permissions_at_serialized_access_with;
use crate::durable_host::{DurableWorkerCtx, OwnerRuntime};
use crate::services::environment_state::EnvironmentStateService;
use crate::workerctx::WorkerCtx;
use golem_common::base_model::oplog::secret::SecretStandInIdentity;
use golem_common::model::agent::ResolvedOwnerContext;
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretReadMode, AgentSecretRevision,
    AgentSecretRevisionSelector, CanonicalAgentSecretPath, SecretDestinationScheme,
};
use golem_common::model::card::network_target::NormalizedHttpTarget;
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::{PermissionTarget, SecretVerb};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::payload::types::{SecretEgressError, SecretRevealError};
use golem_common::schema::schema_value::SecretValuePayload;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthorizationError;
use std::collections::HashMap;
use wasmtime::component::{Accessor, HasSelf};

pub(super) const STAND_IN_PREFIX: &str = "golem_secret_";

pub(crate) fn is_secret_stand_in(value: &str) -> bool {
    value.strip_prefix(STAND_IN_PREFIX).is_some_and(|suffix| {
        suffix.len() == 64
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

/// A location belongs to the caller's request format, not to the secret store.
#[derive(Debug, Clone)]
pub enum SecretEgressOperation<L> {
    Disguise,
    HostClient {
        destination: Box<NormalizedHttpTarget>,
        location: L,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSecretRevision<L> {
    pub environment_id: EnvironmentId,
    pub owner: AgentSecretOwner,
    pub secret_id: AgentSecretId,
    pub path: CanonicalAgentSecretPath,
    pub revision: AgentSecretRevision,
    pub location: L,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretEgressResolution<L> {
    Disguise,
    HostClient(ResolvedSecretRevision<L>),
}

pub enum SecretEgressSource<'a> {
    Handle(&'a SecretValuePayload),
    StandIn(&'a str),
}

/// Resolves a held handle or holder-bound token for a new live operation. The caller records its own result and
/// calls this only when performing a new decision, never for a completed replay.
/// No Store borrow survives an await, and no secret value leaves this boundary.
pub async fn resolve_secret<U: Send + 'static, Ctx: WorkerCtx, L: Send>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    source: SecretEgressSource<'_>,
    operation: SecretEgressOperation<L>,
) -> Result<Result<SecretEgressResolution<L>, SecretEgressError>, WorkerExecutorError> {
    let context = accessor.with(|mut access| {
        let ctx = access.get();
        if !egress_invocation_allowed(
            ctx.owner_context(),
            !matches!(ctx.runtime(), OwnerRuntime::Agent)
                || ctx.entity_invocation_scope().is_some(),
        ) {
            return Err(SecretEgressError::UnsupportedInvocation);
        }
        let (identity, path) = match source {
            SecretEgressSource::Handle(handle) => {
                let entry = SecretEntry::from_snapshot(handle)
                    .map_err(|_| SecretEgressError::InvalidHandle)?;
                (entry.identity(), entry.config_key)
            }
            SecretEgressSource::StandIn(token) => {
                let mapping = ctx
                    .state
                    .secret_stand_ins
                    .lookup(
                        ctx.owner_component_metadata().environment_id,
                        *ctx.agent_id(),
                        token,
                    )
                    .ok_or(SecretEgressError::StandInUnavailable)?;
                (mapping.identity.clone(), Some(mapping.path.clone()))
            }
        };
        Ok((
            ctx.state.environment_state_service.clone(),
            ctx.owner_component_metadata().environment_id,
            ctx.state.durability_is_suppressed() && !ctx.state.is_live(),
            identity,
            path,
        ))
    });
    let (environments, holder_environment_id, snapshot_authorization, identity, path) =
        match context {
            Ok(context) => context,
            Err(error) => return Ok(Err(error)),
        };
    resolve_operation(
        environments.as_ref(),
        holder_environment_id,
        &identity,
        path.as_deref(),
        operation,
        async |targets, bypass| {
            if snapshot_authorization {
                // Match snapshot-load authorization without bypassing the revision's destinations.
                return Ok(Ok(()));
            }
            Ok(authorize_live_permissions_at_serialized_access_with(
                accessor,
                accessor.getter(),
                &targets,
                bypass,
            )
            .await?
            .map(|_| ())
            .map_err(authorization_refusal))
        },
    )
    .await
}

fn egress_invocation_allowed(owner: &ResolvedOwnerContext, entity_scope: bool) -> bool {
    !entity_scope && !matches!(owner, ResolvedOwnerContext::ComponentBaseline)
}

fn authorization_refusal(error: AuthorizationError) -> SecretEgressError {
    match error {
        AuthorizationError::PermissionNotAllowed(target)
        | AuthorizationError::PermissionEvaluationFailed { target, .. }
            if matches!(*target, PermissionTarget::Network(_)) =>
        {
            SecretEgressError::NetworkDenied
        }
        _ => SecretEgressError::HoldDenied,
    }
}

async fn resolve_operation<L>(
    environments: &dyn EnvironmentStateService,
    holder_environment_id: EnvironmentId,
    identity: &SecretStandInIdentity,
    config_key: Option<&[String]>,
    operation: SecretEgressOperation<L>,
    authorize: impl AsyncFnOnce(
        Vec<PermissionTarget>,
        OperatorBypass,
    ) -> Result<Result<(), SecretEgressError>, WorkerExecutorError>,
) -> Result<Result<SecretEgressResolution<L>, SecretEgressError>, WorkerExecutorError> {
    let owner = match owner_from_snapshot(&identity.owner) {
        Ok(owner) => owner,
        Err(_) => return Ok(Err(SecretEgressError::InvalidHandle)),
    };
    if !matches!(owner, AgentSecretOwner::Environment) {
        return Ok(Err(SecretEgressError::UnsupportedOwner));
    }
    if config_key.is_none() {
        return Ok(Err(SecretEgressError::InvalidHandle));
    }
    let (hold, bypass) = match permission_target_for_identity(
        environments,
        holder_environment_id,
        identity,
        config_key,
        SecretVerb::Hold,
        &mut HashMap::new(),
    )
    .await?
    {
        Ok(target) => target,
        Err(SecretRevealError::Internal(_)) => {
            return Ok(Err(SecretEgressError::InvalidHandle));
        }
        Err(_) => return Ok(Err(SecretEgressError::Unavailable)),
    };
    let mut targets = vec![hold];
    if let SecretEgressOperation::HostClient { destination, .. } = &operation {
        targets.push(destination.permission.clone());
    }
    if let Err(error) = authorize(targets, bypass).await? {
        return Ok(Err(error));
    }
    let SecretEgressOperation::HostClient {
        destination,
        location,
    } = operation
    else {
        return Ok(Ok(SecretEgressResolution::Disguise));
    };
    let Some(mut secret) = environments
        .get_agent_secret_revision(
            identity.environment_id,
            owner,
            AgentSecretId(identity.secret_id),
            CanonicalAgentSecretPath(
                config_key
                    .expect("authorized canonical secret path")
                    .to_vec(),
            ),
            AgentSecretRevisionSelector::Current,
            AgentSecretReadMode::Live,
        )
        .await?
    else {
        return Ok(Err(SecretEgressError::Unavailable));
    };
    let has_value = secret.secret_value.take().is_some();
    let scheme = match destination.scheme.parse::<SecretDestinationScheme>() {
        Ok(scheme) => scheme,
        Err(_) => return Ok(Err(SecretEgressError::DestinationRejected)),
    };
    if !secret
        .destinations
        .iter()
        .any(|allowed| allowed.matches(scheme, &destination.host, Some(destination.port)))
    {
        return Ok(Err(SecretEgressError::DestinationRejected));
    }
    if !has_value {
        return Ok(Err(SecretEgressError::Unavailable));
    }
    Ok(Ok(SecretEgressResolution::HostClient(
        ResolvedSecretRevision {
            environment_id: secret.environment_id,
            owner: secret.owner,
            secret_id: secret.id,
            path: secret.path,
            revision: secret.revision,
            location,
        },
    )))
}

/// Builds a target from the secret's environment, never from the holder's environment.
/// The caller must authorize it before fetching a revision or its value. This metadata read
/// and authorization are not transactional with a concurrent environment/application rename.
pub(crate) async fn permission_target(
    environments: &dyn EnvironmentStateService,
    holder_environment_id: EnvironmentId,
    entry: &SecretEntry,
    verb: SecretVerb,
) -> Result<Result<(PermissionTarget, OperatorBypass), SecretRevealError>, WorkerExecutorError> {
    permission_target_for_identity(
        environments,
        holder_environment_id,
        &entry.identity(),
        entry.config_key.as_deref(),
        verb,
        &mut HashMap::new(),
    )
    .await
}

/// Ownership is fresh for each admission, shared only by handles in that admission.
pub(crate) async fn permission_targets(
    environments: &dyn EnvironmentStateService,
    holder_environment_id: EnvironmentId,
    entries: &[SecretEntry],
) -> Result<(Vec<PermissionTarget>, OperatorBypass), WorkerExecutorError> {
    let mut owners = HashMap::new();
    let mut targets = Vec::with_capacity(entries.len());
    let mut bypass = OperatorBypass::Allowed;
    for entry in entries {
        let (target, requirement) = permission_target_for_identity(
            environments,
            holder_environment_id,
            &entry.identity(),
            entry.config_key.as_deref(),
            SecretVerb::Hold,
            &mut owners,
        )
        .await?
        .map_err(|_| {
            WorkerExecutorError::permission_denied("secret hold permission unavailable")
        })?;
        targets.push(target);
        if requirement == OperatorBypass::CardRequired {
            bypass = requirement;
        }
    }
    Ok((targets, bypass))
}

async fn permission_target_for_identity(
    environments: &dyn EnvironmentStateService,
    holder_environment_id: EnvironmentId,
    identity: &SecretStandInIdentity,
    config_key: Option<&[String]>,
    verb: SecretVerb,
    owners: &mut HashMap<EnvironmentId, EnvironmentOwnerPattern>,
) -> Result<Result<(PermissionTarget, OperatorBypass), SecretRevealError>, WorkerExecutorError> {
    // Principal-secret is not registered yet. Refuse it before an operator or a broad
    // environment-secret grant can bypass this owner-specific class selection.
    match identity.owner {
        golem_common::schema::schema_value::SecretOwner::Environment => {}
        _ => {
            return Ok(Err(SecretRevealError::Unavailable(
                "principal-secret authorization is unavailable".into(),
            )));
        }
    }
    let resource = match canonical_secret_resource(config_key) {
        Ok(resource) => resource,
        Err(error) => return Ok(Err(error)),
    };
    let owner = match owners.get(&identity.environment_id) {
        Some(owner) => owner.clone(),
        None => {
            let Some(owner) = environments
                .get_environment_owner(identity.environment_id)
                .await?
            else {
                return Ok(Err(SecretRevealError::Unavailable(
                    "secret environment is unavailable".into(),
                )));
            };
            owners.insert(identity.environment_id, owner.clone());
            owner
        }
    };
    let bypass = if identity.environment_id == holder_environment_id {
        OperatorBypass::Allowed
    } else {
        OperatorBypass::CardRequired
    };
    Ok(secret_target(owner, verb, &resource)
        .map(|target| (target, bypass))
        .map_err(|_| {
            SecretRevealError::Unavailable("secret permission target is unavailable".into())
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::agent::AgentTypeName;
    use golem_common::model::agent_secret::{
        AgentSecretId, AgentSecretReadMode, AgentSecretRevision, AgentSecretRevisionSelector,
        CanonicalAgentSecretPath,
    };
    use golem_common::model::card::owner::EnvironmentOwnerPattern;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::retry_policy::NamedRetryPolicy;
    use golem_common::schema::graph::SchemaGraph;
    use golem_common::schema::schema_type::SchemaType;
    use golem_common::schema::schema_value::SchemaValue;
    use golem_service_base::error::worker_executor::WorkerExecutorError;
    use golem_service_base::model::AgentDeploymentDetails;
    use golem_service_base::model::agent_secret::AgentSecret;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use test_r::test;

    #[test]
    fn secret_stand_in_shape_survives_http_locations() {
        let token = format!("golem_secret_{}", "0123456789abcdef".repeat(4));
        assert!(is_secret_stand_in(&token));
        let url: url::Url = format!("https://example.com/{token}?key={token}")
            .parse()
            .unwrap();
        assert_eq!(url.path(), format!("/{token}"));
        assert_eq!(url.query_pairs().next().unwrap().1, token);
        let header: http::HeaderValue = token.parse().unwrap();
        assert_eq!(header.to_str().unwrap(), token);
        for invalid in [
            token.to_uppercase(),
            token[..token.len() - 1].to_owned(),
            format!("{token}0"),
            format!("golem_secret_{}A", "0".repeat(63)),
            format!("golem_secret_{}g", "0".repeat(63)),
            format!(" {token}"),
            format!("{token}\n"),
        ] {
            assert!(!is_secret_stand_in(&invalid));
        }
    }

    #[derive(Default)]
    struct Environments {
        owner: Mutex<Option<EnvironmentOwnerPattern>>,
        lookups: Mutex<Vec<EnvironmentId>>,
        revision: Mutex<Option<AgentSecret>>,
        revision_requests: Mutex<Vec<(AgentSecretRevisionSelector, AgentSecretReadMode)>>,
        owner_error: AtomicBool,
        revision_error: AtomicBool,
    }

    #[async_trait::async_trait]
    impl EnvironmentStateService for Environments {
        async fn get_environment_owner(
            &self,
            id: EnvironmentId,
        ) -> Result<Option<EnvironmentOwnerPattern>, WorkerExecutorError> {
            self.lookups.lock().unwrap().push(id);
            if self.owner_error.load(Ordering::Relaxed) {
                return Err(WorkerExecutorError::runtime("owner service unavailable"));
            }
            Ok(self.owner.lock().unwrap().clone())
        }
        async fn get_agent_deployment(
            &self,
            _: EnvironmentId,
            _: &AgentTypeName,
        ) -> Result<Option<AgentDeploymentDetails>, WorkerExecutorError> {
            unreachable!()
        }
        async fn get_agent_secrets(
            &self,
            _: EnvironmentId,
        ) -> Result<HashMap<CanonicalAgentSecretPath, AgentSecret>, WorkerExecutorError> {
            unreachable!()
        }
        async fn get_agent_secret_revision(
            &self,
            environment: EnvironmentId,
            owner: AgentSecretOwner,
            id: AgentSecretId,
            path: CanonicalAgentSecretPath,
            selector: AgentSecretRevisionSelector,
            mode: AgentSecretReadMode,
        ) -> Result<Option<AgentSecret>, WorkerExecutorError> {
            self.revision_requests
                .lock()
                .unwrap()
                .push((selector, mode));
            if self.revision_error.load(Ordering::Relaxed) {
                return Err(WorkerExecutorError::runtime("revision service unavailable"));
            }
            let revision = self.revision.lock().unwrap().clone();
            if let Some(secret) = &revision {
                assert_eq!(environment, secret.environment_id);
                assert_eq!(owner, secret.owner);
                assert_eq!(id, secret.id);
                assert_eq!(path, secret.path);
            }
            Ok(revision)
        }
        async fn get_retry_policies(
            &self,
            _: EnvironmentId,
        ) -> Result<Vec<NamedRetryPolicy>, WorkerExecutorError> {
            unreachable!()
        }
    }

    #[test]
    async fn secret_target_uses_current_foreign_owner_and_refuses_unsupported_principals() {
        let owner = |name: &str| EnvironmentOwnerPattern::Environment {
            account: "owner@example.com".into(),
            application: "app".try_into().unwrap(),
            environment: name.try_into().unwrap(),
        };
        let environments = Environments {
            owner: Mutex::new(Some(owner("foreign"))),
            lookups: Mutex::new(vec![]),
            ..Default::default()
        };
        let mut entry = SecretEntry {
            secret_id: AgentSecretId::new(),
            environment_id: EnvironmentId::new(),
            owner: AgentSecretOwner::Environment,
            config_key: Some(vec!["key".into()]),
            resolved_at: jiff::Timestamp::UNIX_EPOCH,
            category: None,
        };
        let (PermissionTarget::Secret(target), bypass) = permission_target(
            &environments,
            EnvironmentId::new(),
            &entry,
            SecretVerb::Hold,
        )
        .await
        .unwrap()
        .unwrap() else {
            panic!("secret class required")
        };
        assert_eq!(bypass, OperatorBypass::CardRequired);
        assert_eq!(target.owner, owner("foreign"));
        assert_ne!(target.owner, owner("receiver"));
        let receiver_grant: golem_common::model::card::PermissionPattern =
            "secret(owner@example.com/app/receiver) @ * : hold : *"
                .parse()
                .unwrap();
        let foreign_grant: golem_common::model::card::PermissionPattern =
            "secret(owner@example.com/app/foreign) @ * : hold : key"
                .parse()
                .unwrap();
        let target = PermissionTarget::Secret(target);
        assert!(!receiver_grant.subsumes_target(&target));
        assert!(foreign_grant.subsumes_target(&target));
        *environments.owner.lock().unwrap() = Some(owner("renamed"));
        let (PermissionTarget::Secret(target), bypass) = permission_target(
            &environments,
            entry.environment_id,
            &entry,
            SecretVerb::Reveal,
        )
        .await
        .unwrap()
        .unwrap() else {
            panic!("secret class required")
        };
        assert_eq!(bypass, OperatorBypass::Allowed);
        assert_eq!(target.owner, owner("renamed"));
        *environments.owner.lock().unwrap() = None;
        assert!(
            permission_target(
                &environments,
                entry.environment_id,
                &entry,
                SecretVerb::Hold
            )
            .await
            .unwrap()
            .is_err()
        );
        assert_eq!(
            *environments.lookups.lock().unwrap(),
            vec![entry.environment_id; 3]
        );
        for principal in [
            AgentSecretOwner::Agent {
                agent_id: golem_common::model::AgentId::from_parts(1, 1),
                fingerprint: golem_common::model::AgentFingerprint(uuid::Uuid::new_v4()),
            },
            AgentSecretOwner::Tool {
                tool_name: "audit".try_into().unwrap(),
            },
        ] {
            entry.owner = principal;
            assert!(
                permission_target(
                    &environments,
                    entry.environment_id,
                    &entry,
                    SecretVerb::Hold
                )
                .await
                .unwrap()
                .is_err()
            );
        }
        assert_eq!(
            environments.lookups.lock().unwrap().len(),
            3,
            "unsupported class is denied before any lookup or operator bypass"
        );
        assert!(environments.revision_requests.lock().unwrap().is_empty());
    }

    fn egress_fixture() -> (Environments, SecretEntry) {
        let entry = SecretEntry {
            secret_id: AgentSecretId::new(),
            environment_id: EnvironmentId::new(),
            owner: AgentSecretOwner::Environment,
            config_key: Some(vec!["key".into()]),
            resolved_at: jiff::Timestamp::UNIX_EPOCH,
            category: None,
        };
        let environments = Environments {
            owner: Mutex::new(Some(EnvironmentOwnerPattern::Environment {
                account: "owner@example.com".into(),
                application: "app".try_into().unwrap(),
                environment: "foreign".try_into().unwrap(),
            })),
            revision: Mutex::new(Some(AgentSecret {
                id: entry.secret_id,
                environment_id: entry.environment_id,
                owner: entry.owner.clone(),
                path: CanonicalAgentSecretPath(vec!["key".into()]),
                revision: AgentSecretRevision::new(7).unwrap(),
                destinations: vec!["https://*.example.com".parse().unwrap()],
                secret_type: SchemaGraph::anonymous(SchemaType::string()),
                secret_value: Some(SchemaValue::String("private-value-not-returned".into())),
            })),
            ..Default::default()
        };
        (environments, entry)
    }

    #[test]
    async fn hold_admission_shares_current_ownership_only_within_one_value() {
        let (environments, entry) = egress_fixture();
        let mut other = entry.clone();
        other.secret_id = AgentSecretId::new();
        other.config_key = Some(vec!["other".into()]);
        let mut foreign = other.clone();
        foreign.environment_id = EnvironmentId::new();
        foreign.config_key = Some(vec!["foreign".into()]);
        let value = SchemaValue::List {
            elements: [&entry, &entry, &other, &foreign]
                .into_iter()
                .map(|entry| SchemaValue::Secret(entry.to_snapshot()))
                .collect(),
        };
        let admit = || {
            super::super::secret_hold_targets_for_value(&environments, entry.environment_id, &value)
        };
        let (targets, bypass) = admit().await.unwrap();
        assert_eq!(targets.len(), 4);
        assert_eq!(targets[0], targets[1]);
        assert_ne!(targets[0], targets[2]);
        assert_ne!(targets[2], targets[3]);
        assert_eq!(bypass, OperatorBypass::CardRequired);
        assert_eq!(
            *environments.lookups.lock().unwrap(),
            vec![entry.environment_id, foreign.environment_id]
        );
        *environments.owner.lock().unwrap() = Some(EnvironmentOwnerPattern::Environment {
            account: "owner@example.com".into(),
            application: "app".try_into().unwrap(),
            environment: "renamed".try_into().unwrap(),
        });
        let (renamed, _) = admit().await.unwrap();
        assert_ne!(renamed[0], targets[0]);
        assert_eq!(environments.lookups.lock().unwrap().len(), 4);

        environments.owner_error.store(true, Ordering::Relaxed);
        assert!(matches!(
            admit().await,
            Err(WorkerExecutorError::Runtime { .. })
        ));
        environments.owner_error.store(false, Ordering::Relaxed);
        *environments.owner.lock().unwrap() = None;
        assert!(matches!(
            admit().await,
            Err(WorkerExecutorError::PermissionDenied { .. })
        ));
        let mut principal = entry.clone();
        principal.owner = AgentSecretOwner::Tool {
            tool_name: "audit".try_into().unwrap(),
        };
        let before = environments.lookups.lock().unwrap().len();
        assert!(
            super::super::secret_hold_targets_for_value(
                &environments,
                entry.environment_id,
                &SchemaValue::Secret(principal.to_snapshot()),
            )
            .await
            .is_err()
        );
        assert_eq!(environments.lookups.lock().unwrap().len(), before);
        assert!(environments.revision_requests.lock().unwrap().is_empty());
    }

    fn surface(grants: &[&str]) -> golem_common::model::card::EffectiveSurface {
        use golem_common::model::card::EffectiveSurface;
        use golem_common::model::card::recipient::RecipientPattern;
        EffectiveSurface::from_grants(
            &grants
                .iter()
                .map(|grant| grant.parse().unwrap())
                .collect::<Vec<_>>(),
            &[],
            &[],
            &[],
            &RecipientPattern::parse("owner@example.com/app/prod/component/Caller").unwrap(),
        )
        .unwrap()
    }

    const HOLD: &str = "secret(owner@example.com/app/foreign) @ * : hold : key";
    const REVEAL: &str = "secret(owner@example.com/app/foreign) @ * : reveal : key";
    const NETWORK: &str = "network() @ * : connect : api.example.com:443";

    #[test]
    async fn disguise_requires_hold_but_neither_network_nor_material() {
        for (grants, expected) in [
            (vec![HOLD], Ok(SecretEgressResolution::Disguise)),
            (vec![REVEAL], Err(SecretEgressError::HoldDenied)),
            (vec![], Err(SecretEgressError::HoldDenied)),
        ] {
            let (environments, entry) = egress_fixture();
            let surface = surface(&grants);
            let result = resolve_operation(
                &environments,
                EnvironmentId::new(),
                &entry.identity(),
                entry.config_key.as_deref(),
                SecretEgressOperation::<()>::Disguise,
                async |targets, _| {
                    Ok(
                        crate::durable_host::authorize_effective_surface(&surface, &targets)
                            .map_err(authorization_refusal),
                    )
                },
            )
            .await
            .unwrap();
            assert_eq!(result, expected, "grants: {grants:?}");
            assert!(environments.revision_requests.lock().unwrap().is_empty());
        }
    }

    #[test]
    async fn host_client_authorizes_before_fetch_and_returns_current_revision_without_value() {
        use golem_common::model::card::network_target::http_target;
        for (grants, denial) in [
            (vec![NETWORK], Some(SecretEgressError::HoldDenied)),
            (vec![HOLD], Some(SecretEgressError::NetworkDenied)),
            (vec![REVEAL, NETWORK], Some(SecretEgressError::HoldDenied)),
            (vec![HOLD, NETWORK], None),
        ] {
            let (environments, entry) = egress_fixture();
            let surface = surface(&grants);
            let result = resolve_operation(
                &environments,
                EnvironmentId::new(),
                &entry.identity(),
                entry.config_key.as_deref(),
                SecretEgressOperation::HostClient {
                    destination: http_target("HTTPS://API.EXAMPLE.COM.:443/path?q=1")
                        .unwrap()
                        .into(),
                    location: "authorization",
                },
                async |targets, bypass| {
                    assert_eq!(bypass, OperatorBypass::CardRequired);
                    Ok(
                        crate::durable_host::authorize_effective_surface(&surface, &targets)
                            .map_err(authorization_refusal),
                    )
                },
            )
            .await
            .unwrap();
            if let Some(denial) = denial {
                assert_eq!(result, Err(denial), "grants: {grants:?}");
                assert!(environments.revision_requests.lock().unwrap().is_empty());
            } else {
                assert_eq!(
                    result,
                    Ok(SecretEgressResolution::HostClient(ResolvedSecretRevision {
                        environment_id: entry.environment_id,
                        owner: AgentSecretOwner::Environment,
                        secret_id: entry.secret_id,
                        path: CanonicalAgentSecretPath(vec!["key".into()]),
                        revision: AgentSecretRevision::new(7).unwrap(),
                        location: "authorization",
                    }))
                );
                assert!(!format!("{result:?}").contains("private-value-not-returned"));
                assert_eq!(
                    *environments.revision_requests.lock().unwrap(),
                    vec![(
                        AgentSecretRevisionSelector::Current,
                        AgentSecretReadMode::Live,
                    )]
                );
            }
        }
    }

    #[test]
    async fn permission_bypass_never_bypasses_revision_destinations() {
        use golem_common::model::card::network_target::{http_target, websocket_target};
        for (uri, allowed) in [
            ("https://api.example.com", true),
            ("https://api.example.com:8443", false),
            ("http://api.example.com", false),
            ("https://deep.api.example.com", false),
            ("https://example.net", false),
            ("wss://api.example.com", false),
        ] {
            let (environments, entry) = egress_fixture();
            let result = resolve_operation(
                &environments,
                entry.environment_id,
                &entry.identity(),
                entry.config_key.as_deref(),
                SecretEgressOperation::HostClient {
                    destination: http_target(uri)
                        .or_else(|_| websocket_target(uri))
                        .unwrap()
                        .into(),
                    location: (),
                },
                async |_, bypass| {
                    assert_eq!(bypass, OperatorBypass::Allowed);
                    Ok(Ok(()))
                },
            )
            .await
            .unwrap();
            if allowed {
                assert!(matches!(result, Ok(SecretEgressResolution::HostClient(_))));
            } else {
                assert_eq!(result, Err(SecretEgressError::DestinationRejected), "{uri}");
            }
        }
    }

    #[test]
    async fn egress_preserves_infrastructure_failures_and_refuses_missing_material() {
        use golem_common::model::card::network_target::http_target;
        for failure in [
            "owner",
            "authorization",
            "revision",
            "missing",
            "empty destinations",
            "no value",
            "missing owner",
            "missing key",
            "empty key",
            "empty segment",
            "dotted segment",
            "wildcard segment",
        ] {
            let (environments, mut entry) = egress_fixture();
            environments
                .owner_error
                .store(failure == "owner", Ordering::Relaxed);
            environments
                .revision_error
                .store(failure == "revision", Ordering::Relaxed);
            match failure {
                "missing" => *environments.revision.lock().unwrap() = None,
                "missing owner" => *environments.owner.lock().unwrap() = None,
                "missing key" => entry.config_key = None,
                "empty key" => entry.config_key = Some(vec![]),
                "empty segment" => entry.config_key = Some(vec![String::new()]),
                "dotted segment" => entry.config_key = Some(vec!["a.b".into()]),
                "wildcard segment" => entry.config_key = Some(vec!["*".into()]),
                "empty destinations" => environments
                    .revision
                    .lock()
                    .unwrap()
                    .as_mut()
                    .unwrap()
                    .destinations
                    .clear(),
                "no value" => {
                    environments
                        .revision
                        .lock()
                        .unwrap()
                        .as_mut()
                        .unwrap()
                        .secret_value = None
                }
                _ => {}
            }
            let result = resolve_operation(
                &environments,
                entry.environment_id,
                &entry.identity(),
                entry.config_key.as_deref(),
                SecretEgressOperation::HostClient {
                    destination: http_target("https://api.example.com").unwrap().into(),
                    location: (),
                },
                async |_, _| {
                    if failure == "authorization" {
                        Err(WorkerExecutorError::runtime(
                            "authority service unavailable",
                        ))
                    } else {
                        Ok(Ok(()))
                    }
                },
            )
            .await;
            match failure {
                "owner" | "authorization" | "revision" => assert!(result.is_err(), "{failure}"),
                "empty destinations" => {
                    assert_eq!(result.unwrap(), Err(SecretEgressError::DestinationRejected))
                }
                "missing key" | "empty key" | "empty segment" | "dotted segment"
                | "wildcard segment" => {
                    assert_eq!(result.unwrap(), Err(SecretEgressError::InvalidHandle))
                }
                _ => assert_eq!(result.unwrap(), Err(SecretEgressError::Unavailable)),
            }
            if matches!(
                failure,
                "owner"
                    | "authorization"
                    | "missing owner"
                    | "missing key"
                    | "empty key"
                    | "empty segment"
                    | "dotted segment"
                    | "wildcard segment"
            ) {
                assert!(environments.revision_requests.lock().unwrap().is_empty());
            }
        }
    }

    #[test]
    async fn unsupported_secret_owner_is_refused_before_bypass_or_lookup() {
        let (environments, mut entry) = egress_fixture();
        entry.owner = AgentSecretOwner::Tool {
            tool_name: "audit".try_into().unwrap(),
        };
        assert_eq!(
            resolve_operation(
                &environments,
                entry.environment_id,
                &entry.identity(),
                entry.config_key.as_deref(),
                SecretEgressOperation::<()>::Disguise,
                async |_, _| panic!("unsupported owner must not reach permission bypass"),
            )
            .await
            .unwrap(),
            Err(SecretEgressError::UnsupportedOwner)
        );
        assert!(environments.lookups.lock().unwrap().is_empty());
        assert!(environments.revision_requests.lock().unwrap().is_empty());
    }

    #[test]
    fn egress_refuses_entity_and_external_tool_contexts_before_agent_fallback() {
        use golem_common::schema::TypedSchemaValue;
        let agent =
            ResolvedOwnerContext::Agent(Box::new(golem_common::model::agent::ParsedAgentKey::new(
                AgentTypeName("Caller".into()),
                TypedSchemaValue::new(
                    SchemaGraph::anonymous(SchemaType::string()),
                    SchemaValue::String("constructor".into()),
                ),
            )));
        assert!(egress_invocation_allowed(&agent, false));
        assert!(!egress_invocation_allowed(&agent, true));
        assert!(!egress_invocation_allowed(
            &ResolvedOwnerContext::ComponentBaseline,
            false
        ));
        assert!(!egress_invocation_allowed(
            &ResolvedOwnerContext::ComponentBaseline,
            true
        ));
        assert!(egress_invocation_allowed(
            &ResolvedOwnerContext::OplogProcessor,
            false
        ));
        assert!(!egress_invocation_allowed(
            &ResolvedOwnerContext::OplogProcessor,
            true
        ));
    }
}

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

use super::resolver::{
    STAND_IN_PREFIX, SecretEgressOperation, SecretEgressSource, is_secret_stand_in, resolve_secret,
};
use super::secret_entry;
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::concurrent::{Cancellable, DurableCallSession};
use crate::preview2::golem::secrets::disguise::{Host, HostWithStore};
use crate::preview2::golem::secrets::types::{EgressAuthError, SecretError};
use crate::services::HasWorker;
use crate::workerctx::WorkerCtx;
use golem_common::base_model::oplog::secret::{
    SecretStandInIdentity, SecretStandInMapping, SecretStandInRef,
};
use golem_common::model::AgentId;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::host_functions::GolemSecretsDisguise;
use golem_common::model::oplog::payload::types::SecretEgressError;
use golem_common::model::oplog::payload::{HostRequestSecretDisguise, HostResponseSecretDisguised};
use golem_common::model::oplog::{DurableFunctionType, OplogEntry};
use golem_schema::schema::wit::SecretHandleRep;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use rand::TryRngCore;
use std::collections::HashMap;
use tokio::sync::watch;
use wasmtime::component::{Accessor, HasSelf, Resource};

type IdentityKey = (EnvironmentId, AgentId, SecretStandInIdentity);
type CommitOutcome = Option<Result<SecretStandInMapping, WorkerExecutorError>>;

/// Store-local state. Only committed mappings participate in token lookup.
#[derive(Default)]
pub(crate) struct StandIns {
    committed: HashMap<(EnvironmentId, AgentId, String), SecretStandInMapping>,
    identities: HashMap<IdentityKey, String>,
    pending: HashMap<IdentityKey, watch::Receiver<CommitOutcome>>,
}

struct Reservation {
    outcome: watch::Receiver<CommitOutcome>,
    creator: Option<(SecretStandInMapping, watch::Sender<CommitOutcome>)>,
}

impl StandIns {
    pub(crate) fn from_committed(mappings: Vec<SecretStandInMapping>) -> Self {
        let mut result = Self::default();
        for mapping in mappings {
            result.publish(mapping);
        }
        result
    }

    pub(crate) fn lookup(
        &self,
        holder_environment_id: EnvironmentId,
        holder: AgentId,
        stand_in: &str,
    ) -> Option<&SecretStandInMapping> {
        if !is_secret_stand_in(stand_in) {
            return None;
        }
        self.committed
            .get(&(holder_environment_id, holder, stand_in.to_owned()))
    }

    fn recorded_token(&self, reference: &SecretStandInRef) -> Result<String, WorkerExecutorError> {
        self.identities
            .get(&(
                reference.holder_environment_id,
                reference.holder,
                reference.identity.clone(),
            ))
            .cloned()
            .ok_or_else(|| {
                WorkerExecutorError::runtime("completed disguise has no committed mapping")
            })
    }

    fn publish(&mut self, mapping: SecretStandInMapping) {
        let key = (
            mapping.holder_environment_id,
            mapping.holder,
            mapping.identity.clone(),
        );
        self.pending.remove(&key);
        self.identities.insert(key, mapping.stand_in.clone());
        self.committed.insert(
            (
                mapping.holder_environment_id,
                mapping.holder,
                mapping.stand_in.clone(),
            ),
            mapping,
        );
    }

    fn reserve(
        &mut self,
        holder_environment_id: EnvironmentId,
        holder: AgentId,
        identity: SecretStandInIdentity,
        path: Vec<String>,
        can_mint: bool,
    ) -> Result<Option<Reservation>, WorkerExecutorError> {
        let key = (holder_environment_id, holder, identity);
        if let Some(token) = self.identities.get(&key) {
            let mapping = self
                .lookup(holder_environment_id, holder, token)
                .expect("committed identity")
                .clone();
            let (_, outcome) = watch::channel(Some(Ok(mapping)));
            return Ok(Some(Reservation {
                outcome,
                creator: None,
            }));
        }
        if !can_mint {
            return Ok(None);
        }
        if let Some(outcome) = self.pending.get(&key) {
            return Ok(Some(Reservation {
                outcome: outcome.clone(),
                creator: None,
            }));
        }
        let mut bytes = [0u8; 32];
        rand::rngs::OsRng
            .try_fill_bytes(&mut bytes)
            .map_err(|_| WorkerExecutorError::runtime("secret stand-in randomness unavailable"))?;
        let mapping = SecretStandInMapping {
            holder_environment_id,
            holder,
            identity: key.2.clone(),
            path,
            stand_in: format!("{STAND_IN_PREFIX}{}", hex::encode(bytes)),
        };
        let (sender, outcome) = watch::channel(None);
        self.pending.insert(key, outcome.clone());
        Ok(Some(Reservation {
            outcome,
            creator: Some((mapping, sender)),
        }))
    }
}

impl Reservation {
    async fn committed(mut self) -> Result<SecretStandInMapping, WorkerExecutorError> {
        loop {
            if let Some(result) = self.outcome.borrow_and_update().clone() {
                return result;
            }
            self.outcome
                .changed()
                .await
                .map_err(|_| WorkerExecutorError::runtime("secret stand-in commit task ended"))?;
        }
    }
}

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {}

impl<U: Send + 'static, Ctx: WorkerCtx> HostWithStore<U> for HasSelf<DurableWorkerCtx<Ctx>> {
    async fn disguise(
        accessor: &Accessor<U, Self>,
        secret: Resource<SecretHandleRep>,
    ) -> anyhow::Result<Result<String, SecretError>> {
        let snapshot = accessor.with(|mut access| {
            Ok::<_, anyhow::Error>(secret_entry(access.get(), &secret)?.to_snapshot())
        })?;
        let response = DurableCallSession::<GolemSecretsDisguise, Cancellable>::invoke_access(
            accessor,
            accessor.getter(),
            HostRequestSecretDisguise {
                identity: SecretStandInIdentity {
                    environment_id: snapshot.environment_id.uuid.into(),
                    owner: snapshot.owner.clone(),
                    secret_id: snapshot.secret_id,
                },
                config_key: snapshot.config_key.clone(),
            },
            DurableFunctionType::ReadRemote,
            async || {
                let result = match resolve_secret(
                    accessor,
                    SecretEgressSource::Handle(&snapshot),
                    SecretEgressOperation::<()>::Disguise,
                )
                .await?
                {
                    Err(error) => Err(error),
                    Ok(_) => {
                        let reservation = accessor.with(|mut access| {
                            let ctx = access.get();
                            let can_mint = !ctx.state.durability_is_suppressed()
                                && ctx
                                    .check_read_only_allows("golem::secrets::disguise")
                                    .is_ok();
                            let holder_environment_id =
                                ctx.owner_environment_identity().environment_id;
                            let holder = *ctx.agent_id();
                            ctx.state.secret_stand_ins.reserve(
                                holder_environment_id,
                                holder,
                                SecretStandInIdentity {
                                    environment_id: snapshot.environment_id.uuid.into(),
                                    owner: snapshot.owner.clone(),
                                    secret_id: snapshot.secret_id,
                                },
                                snapshot
                                    .config_key
                                    .clone()
                                    .expect("authorized canonical secret path"),
                                can_mint,
                            )
                        })?;
                        if let Some(mut reservation) = reservation {
                            if let Some((mapping, sender)) = reservation.creator.take() {
                                let (worker, activity) = accessor.with(|mut access| {
                                    let ctx = access.get();
                                    (
                                        ctx.public_state.worker(),
                                        ctx.tail_work_tracker().activity(),
                                    )
                                });
                                // The Store owns the commit, independently of the calling guest task.
                                accessor.spawn(async move |store| {
                                    let _activity = activity;
                                    let result = worker
                                        .add_and_commit_oplog(OplogEntry::secret_stand_in_created(
                                            Box::new(mapping.clone()),
                                        ))
                                        .await;
                                    let outcome = match result {
                                        Ok(_) => {
                                            store.with(|mut access| {
                                                access
                                                    .get()
                                                    .state
                                                    .secret_stand_ins
                                                    .publish(mapping.clone())
                                            });
                                            Ok(mapping)
                                        }
                                        Err(error) => Err(WorkerExecutorError::from(error)),
                                    };
                                    sender.send_replace(Some(outcome));
                                    Ok(())
                                })?;
                            }
                            Ok(reservation.committed().await?)
                        } else {
                            Err(SecretEgressError::StandInUnavailable)
                        }
                    }
                };
                Ok::<_, anyhow::Error>(HostResponseSecretDisguised {
                    result: result.map(|mapping| SecretStandInRef::from(&mapping)),
                })
            },
        )
        .await?;
        match response.result {
            Ok(reference) => Ok(Ok(accessor.with(|mut access| {
                access
                    .get()
                    .state
                    .secret_stand_ins
                    .recorded_token(&reference)
            })?)),
            Err(error) => Ok(Err(SecretError::EgressAuth(error.into()))),
        }
    }
}

impl From<SecretEgressError> for EgressAuthError {
    fn from(error: SecretEgressError) -> Self {
        match error {
            SecretEgressError::UnsupportedInvocation => Self::UnsupportedInvocation,
            SecretEgressError::UnsupportedOwner => Self::UnsupportedOwner,
            SecretEgressError::InvalidHandle => Self::InvalidHandle,
            SecretEgressError::HoldDenied => Self::HoldDenied,
            SecretEgressError::NetworkDenied => Self::NetworkDenied,
            SecretEgressError::Unavailable => Self::Unavailable,
            SecretEgressError::DestinationRejected => Self::DestinationRejected,
            SecretEgressError::StandInUnavailable => Self::StandInUnavailable,
            SecretEgressError::Canonical(kind) => Self::Canonical(kind.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::schema::schema_value::SecretOwner;
    use test_r::test;
    use uuid::Uuid;

    fn identity(id: u128) -> SecretStandInIdentity {
        SecretStandInIdentity {
            environment_id: EnvironmentId(Uuid::from_u128(41)),
            owner: SecretOwner::Environment,
            secret_id: Uuid::from_u128(id),
        }
    }

    #[test]
    async fn stand_ins_publish_only_the_shared_commit_outcome() {
        let env = EnvironmentId(Uuid::from_u128(43));
        let holder = AgentId::from_parts(7, 17);
        for refused in [false, true] {
            let mut table = StandIns::default();
            let mut creator = table
                .reserve(env, holder, identity(1), vec!["key".into()], true)
                .unwrap()
                .unwrap();
            let (mapping, sender) = creator.creator.take().unwrap();
            let follower = table
                .reserve(env, holder, identity(1), vec!["key".into()], true)
                .unwrap()
                .unwrap();
            assert!(follower.creator.is_none());
            assert!(table.lookup(env, holder, &mapping.stand_in).is_none());
            // Losing the initiating waiter does not lose the independently owned commit.
            drop(creator);
            let mut waiting = Box::pin(follower.committed());
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(10), &mut waiting)
                    .await
                    .is_err()
            );
            if refused {
                let error = WorkerExecutorError::runtime("commit refused");
                sender.send_replace(Some(Err(error.clone())));
                assert_eq!(waiting.await, Err(error.clone()));
                assert!(table.lookup(env, holder, &mapping.stand_in).is_none());
                let retry = table
                    .reserve(env, holder, identity(1), vec!["key".into()], true)
                    .unwrap()
                    .unwrap();
                assert!(retry.creator.is_none());
                assert_eq!(retry.committed().await, Err(error));
            } else {
                table.publish(mapping.clone());
                sender.send_replace(Some(Ok(mapping.clone())));
                assert_eq!(waiting.await.unwrap(), mapping);
                assert_eq!(table.lookup(env, holder, &mapping.stand_in), Some(&mapping));
            }
        }
    }

    #[test]
    async fn stand_ins_restore_without_rebinding_the_holder_and_refuse_unrecorded_mints() {
        let env = EnvironmentId(Uuid::from_u128(43));
        let source = AgentId::from_parts(7, 17);
        let fork = AgentId::from_parts(7, 18);
        let mut table = StandIns::default();
        assert!(
            table
                .reserve(env, source, identity(1), vec!["key".into()], false)
                .unwrap()
                .is_none()
        );
        let mut creator = table
            .reserve(env, source, identity(1), vec!["key".into()], true)
            .unwrap()
            .unwrap();
        let (mapping, _) = creator.creator.take().unwrap();
        let reference = SecretStandInRef::from(&mapping);
        assert!(table.recorded_token(&reference).is_err());
        let mut restored = StandIns::from_committed(vec![mapping.clone()]);
        assert_eq!(
            restored.recorded_token(&reference).unwrap(),
            mapping.stand_in
        );
        let mut foreign_reference = reference.clone();
        foreign_reference.holder = fork;
        assert!(restored.recorded_token(&foreign_reference).is_err());
        assert_eq!(
            restored.lookup(env, source, &mapping.stand_in),
            Some(&mapping)
        );
        assert!(restored.lookup(env, fork, &mapping.stand_in).is_none());
        assert!(
            restored
                .lookup(
                    EnvironmentId(Uuid::from_u128(47)),
                    source,
                    &mapping.stand_in
                )
                .is_none()
        );
        let reused = restored
            .reserve(env, source, identity(1), vec!["key".into()], false)
            .unwrap()
            .unwrap();
        assert!(reused.creator.is_none());
        assert_eq!(reused.committed().await.unwrap(), mapping);
        assert!(
            restored
                .reserve(env, fork, identity(1), vec!["key".into()], false)
                .unwrap()
                .is_none()
        );
        let mut fork_mint = restored
            .reserve(env, fork, identity(1), vec!["key".into()], true)
            .unwrap()
            .unwrap();
        let (fork_mapping, _) = fork_mint.creator.take().unwrap();
        assert_ne!(mapping.stand_in, fork_mapping.stand_in);
        assert_eq!(fork_mapping.holder, fork);
        assert_eq!(fork_mapping.identity, mapping.identity);
        assert!(!format!("{mapping:?}").contains(&mapping.stand_in));
        let mut other = table
            .reserve(env, source, identity(2), vec!["other".into()], true)
            .unwrap()
            .unwrap();
        let (other_mapping, _) = other.creator.take().unwrap();
        assert_ne!(mapping.stand_in, other_mapping.stand_in);
        for token in [
            &mapping.stand_in,
            &fork_mapping.stand_in,
            &other_mapping.stand_in,
        ] {
            let suffix = token.strip_prefix("golem_secret_").unwrap();
            assert_eq!(suffix.len(), 64);
            assert!(
                suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            );
        }
    }
}

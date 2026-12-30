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

use super::running_workers::stale_reason;
use super::*;

pub struct IndexCatchUpRead(());

#[async_trait]
impl WorkerService for DefaultWorkerService {
    fn cancellation_recovery_index(&self) -> Arc<recovery_index::RecoveryIndex> {
        self.cancellation_recovery_index.clone()
    }

    async fn lookup_durable_stream_producer_metadata(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: AgentFingerprint,
        keys: Vec<ProducerMetadataKey>,
    ) -> Result<(OplogIndex, Vec<Option<ProducerMetadataRow>>), SessionError> {
        self.stream_session_index
            .lookup_producer_metadata(owned_agent_id, agent_mode, fingerprint, keys)
            .await
    }

    async fn lookup_durable_stream_recovery_metadata(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: AgentFingerprint,
    ) -> Result<DurableStreamRecoveryMetadata, SessionError> {
        self.stream_session_index
            .lookup_recovery_metadata(owned_agent_id, agent_mode, fingerprint)
            .await
    }

    async fn lookup_durable_stream_resume_offset(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: AgentFingerprint,
        key: &StreamSessionKey,
        attempt: golem_common::model::durable_stream::AttemptId,
    ) -> Result<Option<OplogIndex>, SessionError> {
        self.stream_session_index
            .lookup_resume_offset(owned_agent_id, agent_mode, fingerprint, key, attempt)
            .await
    }

    async fn lookup_durable_stream_control_metadata(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: AgentFingerprint,
        key: &StreamSessionKey,
    ) -> Result<SessionControlMetadata, SessionError> {
        self.stream_session_index
            .lookup_control_metadata(owned_agent_id, agent_mode, fingerprint, key)
            .await
    }

    async fn durable_stream_session_payloads(
        &self,
        owner: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        positions: &[OplogIndex],
    ) -> Result<Vec<OplogPayload<StreamSessionRecord>>, SessionError> {
        self.stream_session_index
            .session_payloads(owner, mode, fingerprint, positions)
            .await
    }

    async fn durable_stream_consumer_positions(
        &self,
        owner: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        key: &StreamSessionKey,
        reader: golem_common::model::durable_stream::LocalStreamReaderId,
        page: u64,
    ) -> Result<Vec<crate::services::stream_session_index::ConsumerPosition>, SessionError> {
        self.stream_session_index
            .consumer_positions(owner, mode, fingerprint, key, reader, page)
            .await
    }

    async fn read_durable_stream_consumer_page(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: AgentFingerprint,
        key: &StreamSessionKey,
        reader: golem_common::model::durable_stream::LocalStreamReaderId,
        page: u64,
    ) -> Result<Vec<OplogIndex>, SessionError> {
        self.stream_session_index
            .read_consumer_page(owned_agent_id, agent_mode, fingerprint, key, reader, page)
            .await
    }

    #[tracing::instrument(name = "worker_metadata.get", level = "debug", skip_all)]
    async fn get(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<Option<GetWorkerMetadataResult>, WorkerExecutorError> {
        let lifecycle_gate = self.lifecycle_gate(&owned_agent_id.agent_id);
        let _lifecycle_guard = lifecycle_gate.gate.read().await;
        record_worker_call("get");

        let Some(identity) = self.resolve_agent_identity(owned_agent_id).await? else {
            return Ok(None);
        };
        let agent_mode = identity.agent_mode;
        let resolved_fingerprint = identity.fingerprint;
        let initial_oplog_entry = Some((OplogIndex::INITIAL, identity.create_entry));

        debug!("Found initial oplog entry for worker: {initial_oplog_entry:?}");

        match initial_oplog_entry {
            None => Ok(None),
            Some((
                _,
                OplogEntry::Create {
                    timestamp,
                    parameters,
                },
            )) => {
                let golem_common::model::oplog::CreateParameters {
                    agent_id,
                    component_id,
                    agent_type_name,
                    canonical_key,
                    constructor_parameters,
                    owner_kind,
                    agent_mode: persisted_agent_mode,
                    component_revision,
                    env,
                    environment_id,
                    created_by,
                    parent,
                    component_size,
                    initial_total_linear_memory_size,
                    initial_active_plugins,
                    local_agent_config,
                    instance_id,
                    create_request,
                    never_live,
                    standalone_tool,
                } = *parameters;
                debug_assert_eq!(persisted_agent_mode, agent_mode);
                debug_assert_eq!(AgentFingerprint(instance_id), resolved_fingerprint);
                let agent_mode = persisted_agent_mode;
                let consumer =
                    if owner_kind == golem_common::model::agent::OwnerKind::StandaloneTool {
                        let accepted = standalone_tool.as_ref().ok_or_else(|| {
                            WorkerExecutorError::invalid_request(
                                "standalone owner has no accepted activation",
                            )
                        })?;
                        accepted
                            .validate_owner(agent_id, environment_id, component_id)
                            .map_err(WorkerExecutorError::invalid_request)?;
                        if created_by != accepted.consumer.account_id {
                            return Err(WorkerExecutorError::invalid_request(
                                "standalone owner account does not match its consumer",
                            ));
                        }
                        Some(&accepted.consumer)
                    } else {
                        None
                    };
                let component_metadata = if consumer.is_some() {
                    None
                } else {
                    let id = component_id.ok_or_else(|| {
                        WorkerExecutorError::invalid_request(
                            "component owner has no executable component",
                        )
                    })?;
                    match self
                        .component_service
                        .get_metadata(id, Some(component_revision))
                        .await
                    {
                        Ok(component) => Some(component),
                        Err(WorkerExecutorError::ComponentNotFound { .. }) => return Ok(None),
                        Err(error) => return Err(error),
                    }
                };
                let created_by_email = match consumer {
                    Some(consumer) => consumer.account_email.clone(),
                    None => component_metadata
                        .as_ref()
                        .ok_or_else(|| {
                            WorkerExecutorError::invalid_request("missing component metadata")
                        })?
                        .account_email
                        .clone(),
                };
                let config = local_agent_config
                    .into_iter()
                    .map(|lac| {
                        lac.enrich_with_type(
                            &component_metadata
                                .as_ref()
                                .ok_or_else(|| {
                                    "standalone owners cannot have agent config".to_string()
                                })?
                                .metadata,
                            owner_kind,
                            agent_type_name.as_ref(),
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap_or_else(|err| {
                        panic!("failed enriching local agent config for {owned_agent_id}: {err}")
                    });

                let initial_worker_metadata = AgentMetadata {
                    agent_id,
                    component_id,
                    agent_type_name,
                    canonical_key,
                    constructor_parameters,
                    owner_kind,
                    env,
                    config,
                    environment_id,
                    created_by,
                    created_by_email,
                    created_at: timestamp,
                    parent,
                    last_known_status: AgentStatusRecord {
                        agent_id: Some(agent_id),
                        component_revision,
                        component_revision_for_replay: component_revision,
                        component_size,
                        total_linear_memory_size: initial_total_linear_memory_size,
                        active_plugins: initial_active_plugins,
                        invocation_results: self.config.invocation_results.membership(),
                        finished_targets: self.config.invocation_results.finished_targets(),
                        export_fork_admissions: golem_common::model::ExportForkAdmissions {
                            owner_fingerprint: Some(AgentFingerprint(instance_id)),
                            ..Default::default()
                        },
                        agent_mode,
                        never_live,
                        ..AgentStatusRecord::default()
                    },
                    fingerprint: AgentFingerprint(instance_id),
                    agent_mode,
                    create_request,
                    standalone_tool,
                };

                let fingerprint = AgentFingerprint(instance_id);
                let mut status_is_cached = true;
                let last_known_status = match self
                    .read_cached_status(owned_agent_id, fingerprint, agent_mode)
                    .await?
                {
                    Some(status) => Some(status),
                    // No cached status (cache miss, missing for ephemeral workers, or stale
                    // format) -> recompute from oplog, preferring to fold forward from the clean
                    // checkpoint (if any) over a full re-read.
                    None => {
                        let last_known_status = calculate_last_known_status_with_checkpoint_reader(
                            self,
                            owned_agent_id,
                            agent_mode,
                            None,
                            || async {
                                // The checkpoint is only a fold baseline: a read failure here
                                // costs a full recompute, not correctness, and the function has
                                // no way to report it. The live cached status above is the read
                                // that propagates.
                                self.read_status_checkpoint(owned_agent_id, fingerprint, agent_mode)
                                    .await
                                    .unwrap_or_else(|err| {
                                        error!(
                                            "Failed to read the status checkpoint for {owned_agent_id}: {err}"
                                        );
                                        None
                                    })
                            },
                        )
                        .await;

                        let last_known_status = match last_known_status {
                            Ok(Some(status)) => status,
                            Ok(None) => return Ok(None),
                            Err(error) => {
                                tracing::error!(
                                    agent_id = %owned_agent_id,
                                    %error,
                                    "Failed to recompute cold worker status"
                                );
                                // The Create entry still proves the worker exists. Leave status
                                // unresolved so typed reconstruction callers report the failure,
                                // rather than treating a corrupt status payload as a missing worker.
                                return Ok(Some(GetWorkerMetadataResult {
                                    initial_worker_metadata,
                                    last_known_status: None,
                                    status_is_cached: false,
                                }));
                            }
                        };

                        // The persisted result index and the webhook and promise index are caches
                        // of the same oplog, so they go with the status they were caught up to and
                        // are rebuilt from the oplog. Ephemeral agents have no persisted index. A cold read writes no status:
                        // an archived agent keeps none, and a worker that loads writes it with
                        // its first flush.
                        if agent_mode != AgentMode::Ephemeral {
                            self.clear_invocation_result_index(owned_agent_id, fingerprint)
                                .await?;
                            self.clear_webhook_and_promise_index(owned_agent_id, fingerprint)
                                .await?;
                        }
                        status_is_cached = false;
                        Some(last_known_status)
                    }
                };

                Ok(Some(GetWorkerMetadataResult {
                    initial_worker_metadata,
                    last_known_status,
                    status_is_cached,
                }))
            }
            Some(_) => panic!("Encountered malformed oplog without create oplog entry"),
        }
    }

    async fn get_running_workers_in_shards(
        &self,
        on_stale: OnStale<'_>,
    ) -> Result<Vec<GetWorkerMetadataResult>, WorkerExecutorError> {
        let shard_assignment = self.shard_service.try_get_current_assignment();
        let mut result = Vec::new();
        if let Some(shard_assignment) = shard_assignment {
            for shard_id in shard_assignment.shard_ids() {
                let key = Self::running_in_shard_key(&shard_id);
                let mut shard = self.enum_workers_at_key(&key, on_stale).await?;
                result.append(&mut shard);
            }
        }
        Ok(result)
    }

    async fn remove(
        &self,
        lifecycle: &mut OplogLifecycleGuard,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: AgentFingerprint,
        expected_epoch: Option<ShardEpoch>,
        after_oplog_delete: &(dyn Fn(AgentFingerprint) + Send + Sync),
    ) -> Result<(), WorkerExecutorError> {
        lifecycle.assert_agent(&owned_agent_id.agent_id);
        let lifecycle_gate = self.lifecycle_gate(&owned_agent_id.agent_id);
        let _lifecycle_guard = lifecycle_gate.gate.write().await;
        record_worker_call("remove");
        let current_identity = self
            .read_agent_identity_for_deletion(owned_agent_id, agent_mode)
            .await?;
        let delete_current_oplog = match current_identity.as_ref() {
            Some(identity)
                if identity.fingerprint == fingerprint && identity.agent_mode != agent_mode =>
            {
                return Err(WorkerExecutorError::runtime(format!(
                    "agent {owned_agent_id} fingerprint matches the deleting incarnation but its mode does not"
                )));
            }
            Some(identity) => {
                identity.fingerprint == fingerprint && identity.agent_mode == agent_mode
            }
            // A previous deletion attempt may already have removed the Create entry while deeper
            // archive storage still needs cleanup. The lifecycle fence excludes a concurrent new
            // incarnation, so absence means this deletion must continue rather than declare the
            // partial cleanup complete.
            None => true,
        };

        // The oplog goes after everything it can rebuild, so a crash before the oplog delete leaves
        // the agent behind: the next attempt (or load) re-derives whatever of the state below is
        // missing and finishes from there. The oplog delete retires the `Create` entry first, so a
        // crash inside it leaves no agent: the worker service's delete then answers `NotFound`,
        // and the rest of the oplog and the promises stay as debris. A create of the
        // same agent removes the oplog debris; the promises stay orphaned under the deleted
        // fingerprint. The promises and the recovery-index entry come after the oplog: the
        // promises cannot be rebuilt from the oplog, and a recovery-index entry a crash leaves
        // behind names no oplog, so the next recovery scan drops it.
        //
        // The epoch is confirmed before anything is removed, so a delete turned away by the fence
        // removes nothing. A new owner claiming the shard between this check and the oplog delete
        // is still refused by that delete, which keeps the oplog: the state removed in between is
        // what the new owner rebuilds from it.
        if delete_current_oplog && let Some(epoch) = expected_epoch {
            self.oplog_service
                .assert_owning_epoch(owned_agent_id, agent_mode, epoch)
                .await?;
        }

        self.remove_cached_status(owned_agent_id, fingerprint)
            .await?;

        // Only this incarnation's oplog: a recreated agent's is not the deleting one's to remove.
        if delete_current_oplog {
            self.oplog_service
                .delete(
                    lifecycle,
                    owned_agent_id,
                    agent_mode,
                    fingerprint,
                    expected_epoch,
                )
                .await?;
        }
        after_oplog_delete(fingerprint);

        // Promises live only in key-value storage and nothing rebuilds them, so they go after the
        // oplog: a delete refused by the fence keeps the agent with its promises. A failure before
        // this point leaves rows only under the deleted fingerprint, which no promise ID of
        // another incarnation reaches. An in-process retry removes them; after a crash they stay
        // orphaned. Ordinary promise completion checks and writes under the lifecycle gate this
        // holds (`run_excluding_removal`), so no completion on this executor adds a row after it.
        self.remove_all_fields(
            owned_agent_id,
            crate::services::promise::promise_namespace_of(owned_agent_id, fingerprint),
            "promises",
        )
        .await?;

        let shard_assignment = self
            .shard_service
            .current_assignment()
            .expect("sharding assigment is not ready");
        let shard_id =
            ShardId::from_agent_id(&owned_agent_id.agent_id, shard_assignment.number_of_shards);

        self.remove_running_worker_member(
            &Self::running_in_shard_key(&shard_id),
            &RunningWorker {
                owned_agent_id: owned_agent_id.clone(),
                fingerprint,
            },
        )
        .await
    }

    async fn run_excluding_removal<'a>(
        &self,
        agent_id: &AgentId,
        operation: BoxFuture<'a, Result<bool, WorkerExecutorError>>,
    ) -> Result<bool, WorkerExecutorError> {
        let lifecycle_gate = self.lifecycle_gate(agent_id);
        let _lifecycle_guard = lifecycle_gate.gate.read().await;
        operation.await
    }

    async fn remove_cached_status(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<(), WorkerExecutorError> {
        record_worker_call("remove_cached_status");
        // The result index and the webhook and promise index are part of the status cache.
        // Besides deletion, the cached status is removed when the oplog is fully archived, so
        // that an archived agent keeps nothing in primary storage; the indexes go with it and are
        // rebuilt from the oplog on next access.
        self.clear_invocation_result_index(owned_agent_id, fingerprint)
            .await?;
        self.clear_webhook_and_promise_index(owned_agent_id, fingerprint)
            .await?;
        self.remove_split_status(
            owned_agent_id,
            Self::status_namespace(owned_agent_id, fingerprint),
        )
        .await?;
        self.remove_split_status(
            owned_agent_id,
            Self::checkpoint_namespace(owned_agent_id, fingerprint),
        )
        .await?;
        self.stream_session_index
            .clear(owned_agent_id, fingerprint)
            .await
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))
    }

    async fn lookup_durable_stream_session(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: AgentFingerprint,
        status: &AgentStatusRecord,
        key: &InvocationId,
    ) -> Result<Option<DurableStreamSessionStatus>, SessionError> {
        if let Some(value) = status.durable_stream_sessions.get(key) {
            return Ok(Some(value.clone()));
        }
        if !status.durable_stream_sessions.has_history() {
            return Ok(None);
        }
        self.stream_session_index
            .lookup_persisted_offsets(
                owned_agent_id,
                agent_mode,
                fingerprint,
                status.oplog_idx,
                key,
            )
            .await
    }

    async fn catch_up_invocation_result_index(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: AgentFingerprint,
        status: &AgentStatusRecord,
    ) -> Result<(), WorkerExecutorError> {
        if agent_mode == AgentMode::Ephemeral {
            return Ok(());
        }

        let lock = self.invocation_result_index_lock(owned_agent_id);
        let _guard = lock.inner.lock().await;
        async {
            let namespace =
                Self::invocation_result_index_namespace(owned_agent_id, fingerprint);
            let status_generation = status.invocation_results.revert_generation();
            // The index covers the retained oplog: the entries before its start are gone.
            let retention = self
                .oplog_service
                .retention(owned_agent_id, agent_mode)
                .await?;
            'reload: loop {
                let observed_metadata = self
                    .key_value_storage
                    .with_entity("worker", "read_invocation_result_index", "metadata")
                    .get_raw(
                        namespace.clone(),
                        INVOCATION_RESULT_INDEX_METADATA_FIELD,
                    )
                    .await.map_err(WorkerExecutorError::runtime)?
                    .map(|value| value.to_vec());
                let persisted = observed_metadata
                    .as_deref()
                    .map(decode::<InvocationResultIndexMetadata>)
                    .transpose();
                let (mut metadata, mut expected_metadata) = match &persisted {
                    Ok(Some(metadata)) if metadata.revert_generation > status_generation => {
                        return Ok(());
                    }
                    Ok(Some(metadata)) if metadata.revert_generation == status_generation => {
                        if metadata.covered_through >= status.oplog_idx {
                            return Ok(());
                        }
                        (metadata.clone(), observed_metadata)
                    }
                    Ok(Some(_)) | Ok(None) | Err(_) => {
                        // Only a reset needs all mapping field names. Re-evaluate the generation
                        // from this atomic snapshot because another publisher may have advanced it
                        // after the metadata-only read above.
                        let snapshot = self
                            .key_value_storage
                            .with_entity("worker", "snapshot_invocation_result_index", "metadata")
                            .get_all_raw(namespace.clone())
                            .await.map_err(WorkerExecutorError::runtime)?;
                        let snapshot_metadata = snapshot
                            .iter()
                            .find(|(field, _)| field == INVOCATION_RESULT_INDEX_METADATA_FIELD)
                            .map(|(_, value)| value.to_vec());
                        let snapshot_decoded = snapshot_metadata
                            .as_deref()
                            .map(decode::<InvocationResultIndexMetadata>)
                            .transpose();
                        match snapshot_decoded {
                            Ok(Some(metadata))
                                if metadata.revert_generation > status_generation =>
                            {
                                return Ok(());
                            }
                            Ok(Some(metadata))
                                if metadata.revert_generation == status_generation =>
                            {
                                if metadata.covered_through >= status.oplog_idx {
                                    return Ok(());
                                }
                                (metadata, snapshot_metadata)
                            }
                            Ok(Some(_)) | Ok(None) | Err(_) => {
                                let metadata = InvocationResultIndexMetadata {
                                    covered_through: OplogIndex::NONE,
                                    revert_generation: status_generation,
                                    requests: InvocationRequests::default(),
                                };
                                let encoded = serialize(&metadata).map_err(WorkerExecutorError::runtime)?;
                                let deletions: Vec<&str> = snapshot
                                    .iter()
                                    .map(|(field, _)| field.as_str())
                                    .filter(|field| {
                                        *field != INVOCATION_RESULT_INDEX_METADATA_FIELD
                                    })
                                    .collect();
                                let installed = self
                                    .key_value_storage
                                    .with_entity(
                                        "worker",
                                        "reset_invocation_result_index",
                                        "metadata",
                                    )
                                    .compare_and_mutate_many_raw(
                                        namespace.clone(),
                                        INVOCATION_RESULT_INDEX_METADATA_FIELD,
                                        snapshot_metadata.as_deref(),
                                        &[(
                                            INVOCATION_RESULT_INDEX_METADATA_FIELD,
                                            encoded.as_slice(),
                                        )],
                                        &deletions,
                                        DERIVED_CACHE_EXPIRY,
                                    )
                                    .await
                                    .inspect_err(|_err| {
                                        record_derived_cache_publication_failed(
                                            "invocation_result_index",
                                        );
                                    }).map_err(WorkerExecutorError::runtime)?;
                                if !installed {
                                    continue 'reload;
                                }
                                (metadata, Some(encoded))
                            }
                        }
                    }
                };

                // The catch-up ends when no retained entry is after the covered index, also when
                // the last index is below the retained start: then nothing is left to index.
                while let Some(chunk) = retention.chunk(
                    metadata.covered_through.next(),
                    status.oplog_idx,
                    self.config
                        .invocation_results
                        .physical_index_catch_up_chunk_size,
                ) {
                    let start = chunk.start;
                    let entries = self
                        .oplog_service
                        .read_exact(&IndexCatchUpRead(()).into(), owned_agent_id, agent_mode, start, chunk.count)
                        .await?;
                    if entries.is_empty() {
                        return Err(WorkerExecutorError::runtime(format!(
                            "failed to advance invocation result index for {owned_agent_id}: oplog range starting at {start} was empty"
                        )));
                    }

                    let mut mappings = HashMap::new();
                    let mut advanced = metadata.clone();
                    advanced.requests.stderr.limit = self.config.limits.event_history_size as u64;
                    fold_invocation_result_entries(
                        &mut advanced.requests,
                        &status.deleted_regions,
                        &entries,
                        |key, position| {
                            if !(position.end == InvocationEnd::Withdrawn
                                && mappings.contains_key(key))
                            {
                                mappings.insert(*key, position);
                            }
                        },
                    );
                    advanced.covered_through = *entries.keys().max().unwrap();

                    // A withdrawal never replaces a result that an earlier chunk indexed.
                    let withdrawals: Vec<InvocationId> = mappings
                        .iter()
                        .filter(|(_, position)| position.end == InvocationEnd::Withdrawn)
                        .map(|(key, _)| *key)
                        .collect();
                    for key in withdrawals {
                        let indexed = self
                            .key_value_storage
                            .with_entity(
                                "worker",
                                "read_invocation_result_index",
                                "invocation_result",
                            )
                            .get_raw(namespace.clone(), &invocation_result_index_field(&key))
                            .await
                            .map_err(WorkerExecutorError::runtime)?;
                        let indexed = match indexed
                            .map(|value| decode::<PersistedInvocationResult>(&value))
                            .transpose()
                        {
                            Ok(None) => None,
                            Ok(Some(indexed)) => Some(indexed),
                            Err(_) => {
                                // A field that does not decode makes the whole index suspect.
                                self.invalidate_invocation_result_index(
                                    &namespace,
                                    expected_metadata.as_deref(),
                                )
                                .await?;
                                continue 'reload;
                            }
                        };
                        if indexed.is_some_and(|indexed| {
                            indexed.revert_generation == advanced.revert_generation
                                && !status
                                    .deleted_regions
                                    .is_in_deleted_region(indexed.position.terminal)
                        }) {
                            mappings.remove(&key);
                        }
                    }

                    let mut fields = Vec::with_capacity(mappings.len() + 1);
                    for (key, position) in mappings {
                        fields.push((
                            invocation_result_index_field(&key),
                            serialize(&PersistedInvocationResult {
                                revert_generation: advanced.revert_generation,
                                position,
                            }).map_err(WorkerExecutorError::runtime)?,
                        ));
                    }
                    fields.push((
                        INVOCATION_RESULT_INDEX_METADATA_FIELD.to_string(),
                        serialize(&advanced).map_err(WorkerExecutorError::runtime)?,
                    ));
                    let pairs: Vec<(&str, &[u8])> = fields
                        .iter()
                        .map(|(field, value)| (field.as_str(), value.as_slice()))
                        .collect();
                    let updated = self
                        .key_value_storage
                        .with_entity(
                            "worker",
                            "advance_invocation_result_index",
                            "invocation_result",
                        )
                        .compare_and_mutate_many_raw(
                            namespace.clone(),
                            INVOCATION_RESULT_INDEX_METADATA_FIELD,
                            expected_metadata.as_deref(),
                            &pairs,
                            &[],
                            DERIVED_CACHE_EXPIRY,
                        )
                        .await
                        .inspect_err(|_err| {
                            record_derived_cache_publication_failed("invocation_result_index");
                        }).map_err(WorkerExecutorError::runtime)?;
                    if !updated {
                        continue 'reload;
                    }
                    expected_metadata = fields.last().map(|(_, value)| value.clone());
                    metadata = advanced;
                    crate::metrics::workers::record_invocation_result_index_catch_up(entries.len());
                }

                return Ok(());
            }
        }
        .await
    }

    async fn list_invocation_result_index(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        status: &AgentStatusRecord,
    ) -> Result<Option<Vec<(InvocationId, InvocationResultPosition)>>, String> {
        let namespace = Self::invocation_result_index_namespace(owned_agent_id, fingerprint);
        let fields = self
            .key_value_storage
            .with_entity(
                "worker",
                "list_invocation_result_index",
                "invocation_result",
            )
            .get_all_raw(namespace.clone())
            .await?;
        let Some(raw_metadata) = fields
            .iter()
            .find(|(field, _)| field == INVOCATION_RESULT_INDEX_METADATA_FIELD)
            .map(|(_, value)| value.to_vec())
        else {
            return Ok(None);
        };
        let Ok(metadata) = decode::<InvocationResultIndexMetadata>(&raw_metadata) else {
            return Ok(None);
        };
        if metadata.revert_generation != status.invocation_results.revert_generation()
            || !invocation_result_index_is_complete(&metadata, status)
        {
            return Ok(None);
        }

        let mut results = Vec::with_capacity(fields.len().saturating_sub(1));
        for (field, value) in &fields {
            let Some(key) = field.strip_prefix(INVOCATION_RESULT_INDEX_FIELD_PREFIX) else {
                continue;
            };
            let key = key
                .parse::<InvocationId>()
                .map_err(|error| error.to_string());
            let value = decode::<PersistedInvocationResult>(value);
            let (Ok(key), Ok(value)) = (key, value) else {
                // A field that does not decode makes the whole index suspect: the next catch-up
                // rebuilds it from the oplog.
                self.invalidate_invocation_result_index(&namespace, Some(&raw_metadata))
                    .await
                    .map_err(|error| error.to_string())?;
                return Ok(None);
            };
            if value.revert_generation == metadata.revert_generation
                && !status
                    .deleted_regions
                    .is_in_deleted_region(value.position.terminal)
            {
                results.push((key, value.position));
            }
        }
        Ok(Some(results))
    }

    async fn lookup_invocation_result_index(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        status: &AgentStatusRecord,
        idempotency_key: &InvocationId,
    ) -> Result<InvocationResultIndexLookup, String> {
        let values = self
            .key_value_storage
            .with_entity(
                "worker",
                "lookup_invocation_result_index",
                "invocation_result",
            )
            .get_many_raw(
                Self::invocation_result_index_namespace(owned_agent_id, fingerprint),
                vec![
                    INVOCATION_RESULT_INDEX_METADATA_FIELD.to_string(),
                    invocation_result_index_field(idempotency_key),
                ]
                .into(),
            )
            .await?;
        let Some(metadata) = values.first().and_then(Option::as_ref) else {
            return Ok(InvocationResultIndexLookup::Incomplete);
        };
        let Ok(metadata) = decode::<InvocationResultIndexMetadata>(metadata) else {
            // Metadata that does not decode is a miss of the derived index: the next catch-up
            // rebuilds it from the oplog.
            let namespace = Self::invocation_result_index_namespace(owned_agent_id, fingerprint);
            self.invalidate_invocation_result_index(&namespace, values[0].as_deref())
                .await
                .map_err(|error| error.to_string())?;
            return Ok(InvocationResultIndexLookup::Incomplete);
        };
        if metadata.revert_generation != status.invocation_results.revert_generation() {
            return Ok(InvocationResultIndexLookup::Incomplete);
        }

        if !invocation_result_index_is_complete(&metadata, status) {
            return Ok(InvocationResultIndexLookup::Incomplete);
        }

        let Some(value) = values.get(1).and_then(Option::as_ref) else {
            return Ok(InvocationResultIndexLookup::DefinitiveMiss);
        };
        let Ok(value) = decode::<PersistedInvocationResult>(value) else {
            // A field that does not decode makes the whole index suspect: the next catch-up
            // rebuilds it from the oplog.
            let namespace = Self::invocation_result_index_namespace(owned_agent_id, fingerprint);
            self.invalidate_invocation_result_index(&namespace, values[0].as_deref())
                .await
                .map_err(|error| error.to_string())?;
            return Ok(InvocationResultIndexLookup::Incomplete);
        };
        if value.revert_generation != metadata.revert_generation
            || status
                .deleted_regions
                .is_in_deleted_region(value.position.terminal)
        {
            return Ok(InvocationResultIndexLookup::DefinitiveMiss);
        }

        Ok(InvocationResultIndexLookup::Found(value.position))
    }

    async fn catch_up_webhook_and_promise_index(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: AgentFingerprint,
        status: &AgentStatusRecord,
    ) -> Result<(), WorkerExecutorError> {
        // An ephemeral agent keeps every finished webhook and promise in its status.
        if agent_mode == AgentMode::Ephemeral {
            return Ok(());
        }

        let lock = self.invocation_result_index_lock(owned_agent_id);
        let _guard = lock.inner.lock().await;
        let namespace = Self::webhook_and_promise_index_namespace(owned_agent_id, fingerprint);
        let status_generation = status.invocation_results.revert_generation();
        let retention = self
            .oplog_service
            .retention(owned_agent_id, agent_mode)
            .await?;
        'reload: loop {
            let values = self
                .key_value_storage
                .with_entity("worker", "read_webhook_and_promise_index", "metadata")
                .get_many_raw(
                    namespace.clone(),
                    vec![
                        WEBHOOK_AND_PROMISE_INDEX_METADATA_FIELD.to_string(),
                        WEBHOOK_AND_PROMISE_INDEX_OPEN_FIELD.to_string(),
                    ]
                    .into(),
                )
                .await
                .map_err(WorkerExecutorError::runtime)?;
            let observed = values[0].as_deref().map(<[u8]>::to_vec);
            let persisted = observed
                .as_deref()
                .map(decode::<WebhookAndPromiseIndexMetadata>)
                .transpose();
            let persisted_open = values[1]
                .as_deref()
                .map(decode::<OpenWebhooksAndPromises>)
                .transpose();
            let (mut metadata, mut expected, mut open) = match (persisted, persisted_open) {
                (Ok(Some(metadata)), _) if metadata.revert_generation > status_generation => {
                    return Ok(());
                }
                (Ok(Some(metadata)), Ok(open))
                    if metadata.revert_generation == status_generation =>
                {
                    (metadata, observed, open.unwrap_or_default())
                }
                // A missing index, an index of an older revert generation, or a field that
                // does not decode: start again from the beginning of the oplog. Every write
                // of the index sets its metadata, so the compare-and-set below fails when the
                // index changed after the read.
                _ => {
                    let metadata = WebhookAndPromiseIndexMetadata {
                        covered_through: OplogIndex::NONE,
                        revert_generation: status_generation,
                    };
                    let encoded = serialize(&metadata).map_err(WorkerExecutorError::runtime)?;
                    let fields = self
                        .key_value_storage
                        .with("worker", "reset_webhook_and_promise_index")
                        .keys(namespace.clone())
                        .await
                        .map_err(WorkerExecutorError::runtime)?;
                    let deletions: Vec<&str> = fields
                        .iter()
                        .map(String::as_str)
                        .filter(|field| *field != WEBHOOK_AND_PROMISE_INDEX_METADATA_FIELD)
                        .collect();
                    let installed = self
                        .key_value_storage
                        .with_entity("worker", "reset_webhook_and_promise_index", "metadata")
                        .compare_and_mutate_many_raw(
                            namespace.clone(),
                            WEBHOOK_AND_PROMISE_INDEX_METADATA_FIELD,
                            observed.as_deref(),
                            &[(WEBHOOK_AND_PROMISE_INDEX_METADATA_FIELD, encoded.as_slice())],
                            &deletions,
                            DERIVED_CACHE_EXPIRY,
                        )
                        .await
                        .inspect_err(|_| {
                            record_derived_cache_publication_failed("webhook_and_promise_index");
                        })
                        .map_err(WorkerExecutorError::runtime)?;
                    if !installed {
                        continue 'reload;
                    }
                    (metadata, Some(encoded), OpenWebhooksAndPromises::default())
                }
            };

            // The fold needs every entry after the covered index except the `Create` entry,
            // which it ignores. When the oplog no longer keeps one of them, the catch-up fails as
            // expired: a fold from the retained start would miss the creation of a target that
            // finishes in the retained oplog, and the index would answer the target as unknown.
            let needed = metadata
                .covered_through
                .next()
                .max(OplogIndex::INITIAL.next());
            if needed <= status.oplog_idx {
                retention.check_agent_from(&owned_agent_id.agent_id, needed)?;
            }
            while let Some(chunk) = retention.chunk(
                metadata.covered_through.next(),
                status.oplog_idx,
                self.config
                    .invocation_results
                    .physical_index_catch_up_chunk_size,
            ) {
                let start = chunk.start;
                let entries = self
                    .oplog_service
                    .read_exact(
                        &IndexCatchUpRead(()).into(),
                        owned_agent_id,
                        agent_mode,
                        start,
                        chunk.count,
                    )
                    .await?;
                let Some(last) = entries.keys().max().copied() else {
                    return Err(WorkerExecutorError::runtime(format!(
                        "failed to advance the webhook and promise index for {owned_agent_id}: oplog range starting at {start} was empty"
                    )));
                };
                // A failed compare-and-set reloads the index, so the fold moves the open state
                // and the coverage without a copy.
                let folded = fold_finished_webhooks_and_promises(
                    &mut open,
                    &status.deleted_regions,
                    &entries,
                );
                metadata.covered_through = last;

                let mut fields = Vec::with_capacity(
                    folded.finished.len() + folded.closed_after_finish.len() + 2,
                );
                for record in &folded.finished {
                    fields.push((
                        finished_target_field(record.number),
                        serialize(record).map_err(WorkerExecutorError::runtime)?,
                    ));
                }
                for number in folded.closed_after_finish {
                    fields.push((
                        closed_webhook_field(number),
                        serialize(&()).map_err(WorkerExecutorError::runtime)?,
                    ));
                }
                if folded.open_changed {
                    fields.push((
                        WEBHOOK_AND_PROMISE_INDEX_OPEN_FIELD.to_string(),
                        serialize(&open).map_err(WorkerExecutorError::runtime)?,
                    ));
                }
                let encoded = serialize(&metadata).map_err(WorkerExecutorError::runtime)?;
                fields.push((
                    WEBHOOK_AND_PROMISE_INDEX_METADATA_FIELD.to_string(),
                    encoded,
                ));
                let pairs: Vec<(&str, &[u8])> = fields
                    .iter()
                    .map(|(field, value)| (field.as_str(), value.as_slice()))
                    .collect();
                let updated = self
                    .key_value_storage
                    .with_entity(
                        "worker",
                        "advance_webhook_and_promise_index",
                        "finished_target",
                    )
                    .compare_and_mutate_many_raw(
                        namespace.clone(),
                        WEBHOOK_AND_PROMISE_INDEX_METADATA_FIELD,
                        expected.as_deref(),
                        &pairs,
                        &[],
                        DERIVED_CACHE_EXPIRY,
                    )
                    .await
                    .inspect_err(|_| {
                        record_derived_cache_publication_failed("webhook_and_promise_index");
                    })
                    .map_err(WorkerExecutorError::runtime)?;
                if !updated {
                    continue 'reload;
                }
                expected = fields.pop().map(|(_, value)| value);
            }

            return Ok(());
        }
    }

    async fn lookup_webhook_and_promise_index(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        status: &AgentStatusRecord,
        number: u64,
    ) -> Result<FinishedTargetLookup, String> {
        let namespace = Self::webhook_and_promise_index_namespace(owned_agent_id, fingerprint);
        let values = self
            .key_value_storage
            .with_entity(
                "worker",
                "lookup_webhook_and_promise_index",
                "finished_target",
            )
            .get_many_raw(
                namespace.clone(),
                vec![
                    WEBHOOK_AND_PROMISE_INDEX_METADATA_FIELD.to_string(),
                    finished_target_field(number),
                    closed_webhook_field(number),
                ]
                .into(),
            )
            .await?;
        // Metadata that is missing or does not decode is a miss of the derived index: the next
        // catch-up rebuilds it from the oplog.
        let Some(Ok(metadata)) = values[0]
            .as_deref()
            .map(decode::<WebhookAndPromiseIndexMetadata>)
        else {
            return Ok(FinishedTargetLookup::Incomplete);
        };
        if metadata.revert_generation != status.invocation_results.revert_generation()
            || metadata.covered_through < status.oplog_idx
        {
            return Ok(FinishedTargetLookup::Incomplete);
        }

        let Some(value) = values[1].as_deref() else {
            return Ok(FinishedTargetLookup::DefinitiveMiss);
        };
        let Ok(mut record) = decode::<FinishedTargetRecord>(value) else {
            // A field that does not decode makes the whole index suspect: the next catch-up
            // rebuilds it from the oplog.
            self.invalidate_webhook_and_promise_index(&namespace, values[0].as_deref())
                .await?;
            return Ok(FinishedTargetLookup::Incomplete);
        };
        // Only a `Revert` entry adds a deleted region, and it also changes the revert generation,
        // so the index of this generation was folded with the deleted regions of `status`. Its
        // records are final, also one finished at a deleted entry, such as a used webhook whose
        // last delivery lost its start to a revert.
        if values[2].is_some()
            && let FinishedTarget::Webhook(webhook) = &mut record.target
        {
            webhook.state = WebhookState::Closed;
        }
        Ok(FinishedTargetLookup::Found(record))
    }

    async fn resolve_agent_identity(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<Option<ResolvedAgentIdentity>, WorkerExecutorError> {
        record_worker_call("resolve_agent_identity");
        // Durable agents are probed first; the oplog is the only record of the mode.
        match self
            .read_agent_identity_in_mode(owned_agent_id, AgentMode::Durable)
            .await?
        {
            Some(identity) => Ok(Some(identity)),
            None => {
                record_agent_identity_resolution("alternate_mode_fallback");
                self.read_agent_identity_in_mode(owned_agent_id, AgentMode::Ephemeral)
                    .await
            }
        }
    }

    async fn write_cached_status(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        previous_status: Option<&AgentStatusRecord>,
        status_value: AgentStatusRecord,
    ) -> Result<AgentStatusRecord, WorkerExecutorError> {
        record_worker_call("write_status");

        debug!("Writing cached agent status for {owned_agent_id} to {status_value:?}");

        if status_value.has_durable_stream_history {
            self.stream_session_index
                .catch_up(
                    owned_agent_id,
                    status_value.agent_mode,
                    fingerprint,
                    status_value.oplog_idx,
                )
                .await
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
        }

        self.catch_up_invocation_result_index(
            owned_agent_id,
            status_value.agent_mode,
            fingerprint,
            &status_value,
        )
        .await?;
        self.write_split_status(
            owned_agent_id,
            Self::status_namespace(owned_agent_id, fingerprint),
            previous_status,
            status_value,
        )
        .await
        .map_err(WorkerExecutorError::runtime)
    }

    async fn read_cached_status(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        agent_mode: AgentMode,
    ) -> Result<Option<AgentStatusRecord>, WorkerExecutorError> {
        let status = self
            .read_split_status(
                owned_agent_id,
                Self::status_namespace(owned_agent_id, fingerprint),
            )
            .await?;
        // `agent_mode` is transient (not part of `core`); restore the authoritative value.
        Ok(status.map(|mut status| {
            status.agent_mode = agent_mode;
            status
        }))
    }

    async fn read_status_checkpoint(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        agent_mode: AgentMode,
    ) -> Result<Option<AgentStatusRecord>, WorkerExecutorError> {
        record_worker_call("read_status_checkpoint");

        let status = self
            .read_split_status(
                owned_agent_id,
                Self::checkpoint_namespace(owned_agent_id, fingerprint),
            )
            .await?;
        // `agent_mode` is transient (not part of `core`); restore the authoritative value.
        Ok(status.map(|mut status| {
            status.agent_mode = agent_mode;
            status
        }))
    }

    async fn write_status_checkpoint(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        previous_checkpoint: Option<&AgentStatusRecord>,
        checkpoint: AgentStatusRecord,
    ) -> Result<AgentStatusRecord, WorkerExecutorError> {
        record_worker_call("write_status_checkpoint");

        debug!(
            "Writing clean status checkpoint for {owned_agent_id} at oplog index {}",
            checkpoint.oplog_idx
        );

        if checkpoint.has_durable_stream_history {
            self.stream_session_index
                .catch_up(
                    owned_agent_id,
                    checkpoint.agent_mode,
                    fingerprint,
                    checkpoint.oplog_idx,
                )
                .await
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
        }
        self.write_split_status(
            owned_agent_id,
            Self::checkpoint_namespace(owned_agent_id, fingerprint),
            previous_checkpoint,
            checkpoint,
        )
        .await
        .map_err(WorkerExecutorError::runtime)
    }

    async fn set_assignment_tracking(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        status_value: &AgentStatusRecord,
    ) -> Result<(), String> {
        record_worker_call("set_assignment_tracking");

        // Ephemeral workers are never tracked for recovery (mirrors `write_cached_status`).
        if status_value.agent_mode == AgentMode::Ephemeral {
            return Ok(());
        }

        if Self::should_track_for_assignment_recovery(status_value) {
            self.add_running_worker(owned_agent_id, fingerprint, "add")
                .await
        } else {
            self.remove_running_worker(owned_agent_id, fingerprint)
                .await
        }
    }

    async fn track_for_assignment_recovery(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<(), String> {
        record_worker_call("track_for_assignment_recovery");
        self.add_running_worker(owned_agent_id, fingerprint, "add_before_commit")
            .await
    }

    async fn remove_if_stale(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        on_stale: OnStale<'_>,
    ) -> Result<bool, WorkerExecutorError> {
        let identity = self.resolve_agent_identity(owned_agent_id).await?;
        let Some(reason) = stale_reason(identity.as_ref(), fingerprint) else {
            return Ok(false);
        };
        let shard_assignment = self
            .shard_service
            .current_assignment()
            .expect("sharding assignment is not ready");
        let shard_id =
            ShardId::from_agent_id(&owned_agent_id.agent_id, shard_assignment.number_of_shards);
        self.drop_stale_member(
            &Self::running_in_shard_key(&shard_id),
            &RunningWorker {
                owned_agent_id: owned_agent_id.clone(),
                fingerprint,
            },
            reason,
            on_stale,
        )
        .await?;
        Ok(true)
    }
}

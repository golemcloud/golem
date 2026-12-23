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
use crate::durable_host::authorization::context::OperatorBypass;
use crate::durable_host::authorization::targets::http_target;
use crate::durable_host::concurrent::initiation::InitiationAccess;
use crate::durable_host::concurrent::{
    AccessClaimOptions, CallReplayOutcome, Cancellable, DeferredCallReplayOutcome,
    DurableCallSession, NotCancellable, access_invocation_id,
    authorize_live_permissions_at_serialized_access_with,
};
use crate::durable_host::golem::v1x::retained_access;
use crate::durable_host::runtime_image::resources::PushResource;
use crate::durable_host::secrets::types::SecretEntry;
use crate::durable_host::secrets::{
    canonical_config_key, resolver, secret_entry, validate_secret_value,
};
use crate::durable_host::{DurabilityHost, DurableWorkerCtx};
use crate::preview2::golem::agent::durable_streams as wit;
use crate::services::active_agents::MemoryGrant;
use crate::services::external_durable_stream::{
    append_memory_reservation, preflight_append, read_memory_reservation, validate_read,
};
use crate::services::{HasActiveAgents, HasExternalDurableStreamService, HasWorker};
use crate::workerctx::WorkerCtx;
use golem_common::model::agent_secret::{
    AgentSecretReadMode, AgentSecretRevision, AgentSecretRevisionSelector,
};
use golem_common::model::card::SecretVerb;
use golem_common::model::oplog::host_functions::{
    GolemAgentDurableStreamReaderOpen, GolemAgentDurableStreamReaderRead,
    GolemAgentDurableStreamWriterAppend, GolemAgentDurableStreamWriterOpen,
};
use golem_common::model::oplog::payload::external_durable_stream::*;
use golem_common::model::oplog::payload::{
    HostPayloadPair, HostRequestDurableStreamAppend, HostRequestDurableStreamRead,
    HostRequestDurableStreamReaderOpen, HostRequestDurableStreamWriterOpen,
    HostResponseDurableStreamAppend, HostResponseDurableStreamRead,
    HostResponseDurableStreamResource,
};
use golem_common::model::oplog::{DurableFunctionType, OplogIndex};
use golem_common::schema::{SchemaValue, SecretValuePayload};
use golem_schema::schema::wit::SecretHandleRep;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wasmtime::component::{Accessor, HasSelf, Resource};

pub(crate) mod recipe;

#[cfg(test)]
mod tests;

#[derive(Clone)]
struct StreamAuth {
    secret: SecretValuePayload,
    selection: Arc<Mutex<Option<Result<AgentSecretRevision, DurableStreamError>>>>,
    /// A snapshot load made the entry, so its resource identity holds no authentication, and the
    /// first live call selects the revision.
    deferred: bool,
}

impl StreamAuth {
    fn selected(&self) -> Option<DurableStreamAuth> {
        self.selection
            .lock()
            .unwrap()
            .clone()
            .map(|revision| DurableStreamAuth {
                secret: self.secret.clone(),
                revision,
            })
    }

    fn deferred(secret: SecretValuePayload) -> Self {
        Self {
            secret,
            selection: Arc::new(Mutex::new(None)),
            deferred: true,
        }
    }

    async fn select<Ctx: WorkerCtx>(
        &self,
        access: &mut impl InitiationAccess<Ctx>,
        url: &str,
    ) -> Result<DurableStreamAuth, WorkerExecutorError> {
        if let Some(selected) = self.selected() {
            return Ok(selected);
        }
        let mut selected = select_stream_auth(access, url, Some(self.secret.clone()))
            .await?
            .expect("authenticated resource selects authentication");
        if selected.revision.is_ok() {
            selected.revision = self
                .selection
                .lock()
                .unwrap()
                .get_or_insert(selected.revision)
                .clone();
        }
        Ok(selected)
    }
}

impl From<DurableStreamAuth> for StreamAuth {
    fn from(auth: DurableStreamAuth) -> Self {
        Self {
            secret: auth.secret,
            selection: Arc::new(Mutex::new(Some(auth.revision))),
            deferred: false,
        }
    }
}

#[derive(Clone)]
pub struct DurableStreamReaderEntry {
    resource_id: String,
    options: DurableStreamReaderOptions,
    auth: Option<StreamAuth>,
}

impl DurableStreamReaderEntry {
    fn read_request(&self, request: &HostRequestDurableStreamRead) -> DurableStreamReadRequest {
        DurableStreamReadRequest {
            url: self.options.url.clone(),
            checkpoint: request.checkpoint.clone(),
            mode: self.options.mode,
            transport: request.transport,
            content_type: request.content_type.clone(),
            timeout_ms: self.options.timeout_ms,
        }
    }
}

#[derive(Clone)]
pub struct DurableStreamWriterEntry {
    resource_id: String,
    options: DurableStreamWriterOptions,
    auth: Option<StreamAuth>,
}

impl DurableStreamWriterEntry {
    fn append_request(
        &self,
        request: &HostRequestDurableStreamAppend,
    ) -> DurableStreamAppendRequest {
        DurableStreamAppendRequest {
            url: self.options.url.clone(),
            content_type: self.options.content_type.clone(),
            payload: request.payload.clone(),
            producer: DurableStreamProducer {
                id: self.options.producer_id.clone(),
                epoch: self.options.producer_epoch,
                sequence: request.sequence,
            },
            close: request.close,
            timeout_ms: self.options.timeout_ms,
        }
    }
}

fn validate_resource_id(
    start_index: OplogIndex,
    expected: &str,
    recorded: &str,
) -> anyhow::Result<()> {
    if expected != recorded {
        return Err(WorkerExecutorError::unexpected_oplog_entry(
            start_index,
            "matching durable stream resource identity",
            "different durable stream descriptor or pinned authentication",
        )
        .into());
    }
    Ok(())
}

fn same_auth_identity(
    expected: Option<&SecretValuePayload>,
    recorded: Option<&SecretValuePayload>,
) -> bool {
    match (expected, recorded) {
        (None, None) => true,
        (Some(expected), Some(recorded)) => {
            expected.secret_id == recorded.secret_id
                && expected.environment_id == recorded.environment_id
                && expected.owner == recorded.owner
                && expected.config_key == recorded.config_key
                && expected.category == recorded.category
        }
        _ => false,
    }
}

async fn select_stream_auth<Ctx: WorkerCtx>(
    access: &mut impl InitiationAccess<Ctx>,
    url: &str,
    auth: Option<SecretValuePayload>,
) -> Result<Option<DurableStreamAuth>, WorkerExecutorError> {
    let Some(secret) = auth else { return Ok(None) };
    let entry = SecretEntry::from_snapshot(&secret)
        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
    let selection = async {
            let key = match canonical_config_key(&entry) {
                Ok(key) => key,
                Err(_) => return Ok(Err(denied())),
            };
            let scope_key = key.clone();
            let (scope_denied, service, holder_environment_id) = access.window(move |ctx| {
                (
                    ctx.entity_invocation_scope().is_some_and(|scope| {
                        !scope.activation().policy().secret_keys_revealable().contains(&scope_key)
                    }),
                    ctx.state.environment_state_service.clone(),
                    ctx.owner_environment_identity().environment_id,
                )
            }).await?;
            if scope_denied {
                return Ok(Err(denied()));
            }
            let network = match http_target(url) {
                Ok(target) => target.permission,
                Err(_) => return Ok(Err(denied())),
            };
            let (reveal, bypass) = match resolver::permission_target(
                service.as_ref(),
                holder_environment_id,
                &entry,
                SecretVerb::Reveal,
            )
            .await?
            {
                Ok(target) => target,
                Err(_) => return Ok(Err(denied())),
            };
            if crate::durable_host::call_coordinator::authorize_live_permissions_at_serialized_initiation_with(
                access, &[network, reveal], bypass,
            )
                .await?
                .is_err()
            {
                return Ok(Err(denied()));
            }
            // The internal read may include plaintext. Authorization must precede it;
            // only the selected revision crosses this boundary.
            let selected = service
                .get_agent_secret_revision(
                    entry.environment_id,
                    entry.owner,
                    entry.secret_id,
                    key,
                    AgentSecretRevisionSelector::Current,
                    AgentSecretReadMode::Live,
                )
                .await?;
            Ok::<_, WorkerExecutorError>(selected.map(|secret| secret.revision).ok_or_else(|| {
                DurableStreamError::new(
                    DurableStreamErrorKind::Unavailable,
                    "Authentication secret unavailable",
                )
            }))
        }
        .await?;
    Ok(Some(DurableStreamAuth {
        secret,
        revision: selection,
    }))
}

impl<Ctx: WorkerCtx> wit::Host for DurableWorkerCtx<Ctx> {}

impl<Ctx: WorkerCtx> wit::HostDurableStreamReader for DurableWorkerCtx<Ctx> {
    async fn drop(&mut self, resource: Resource<DurableStreamReaderEntry>) -> anyhow::Result<()> {
        self.table().delete(resource)?;
        Ok(())
    }
}

impl<Ctx: WorkerCtx> wit::HostDurableStreamWriter for DurableWorkerCtx<Ctx> {
    async fn drop(&mut self, resource: Resource<DurableStreamWriterEntry>) -> anyhow::Result<()> {
        self.table().delete(resource)?;
        Ok(())
    }
}

/// The request that opening `Entry` records.
type OpenRequest<Entry> = <<Entry as StreamDescriptor>::Pair as HostPayloadPair>::Req;

/// The descriptor that opening a reader or a writer records and creates.
trait StreamDescriptor:
    Sized + Send + 'static + crate::durable_host::runtime_image::resources::HostResource
{
    type Options: PartialEq + Clone + Send + Sync + 'static;
    type Pair: HostPayloadPair<Resp = HostResponseDurableStreamResource> + Sync;
    /// What a replayed `open` reports when its inputs differ from the recorded ones.
    const INPUTS: (&'static str, &'static str);

    fn url(options: &Self::Options) -> &str;
    fn request(options: Self::Options, auth: Option<DurableStreamAuth>) -> OpenRequest<Self>;
    fn inputs(request: &OpenRequest<Self>) -> (&Self::Options, Option<&DurableStreamAuth>);
    fn from_request(request: OpenRequest<Self>) -> anyhow::Result<Self>;
    /// The descriptor of a recovery snapshot load, which records nothing and selects its
    /// authentication at its first use.
    fn deferred(options: Self::Options, auth: Option<SecretValuePayload>) -> anyhow::Result<Self>;
    fn resource_id(&self) -> &str;
}

impl StreamDescriptor for DurableStreamReaderEntry {
    type Options = DurableStreamReaderOptions;
    type Pair = GolemAgentDurableStreamReaderOpen;
    const INPUTS: (&'static str, &'static str) = (
        "matching stream reader inputs",
        "different stream reader inputs",
    );

    fn url(options: &Self::Options) -> &str {
        &options.url
    }

    fn request(options: Self::Options, auth: Option<DurableStreamAuth>) -> OpenRequest<Self> {
        HostRequestDurableStreamReaderOpen { options, auth }
    }

    fn inputs(request: &OpenRequest<Self>) -> (&Self::Options, Option<&DurableStreamAuth>) {
        (&request.options, request.auth.as_ref())
    }

    fn from_request(request: OpenRequest<Self>) -> anyhow::Result<Self> {
        Ok(Self {
            resource_id: request
                .options
                .resource_id(request.auth.as_ref())
                .map_err(anyhow::Error::msg)?,
            options: request.options,
            auth: request.auth.map(Into::into),
        })
    }

    fn deferred(options: Self::Options, auth: Option<SecretValuePayload>) -> anyhow::Result<Self> {
        Ok(Self {
            resource_id: options.resource_id(None).map_err(anyhow::Error::msg)?,
            options,
            auth: auth.map(StreamAuth::deferred),
        })
    }

    fn resource_id(&self) -> &str {
        &self.resource_id
    }
}

impl StreamDescriptor for DurableStreamWriterEntry {
    type Options = DurableStreamWriterOptions;
    type Pair = GolemAgentDurableStreamWriterOpen;
    const INPUTS: (&'static str, &'static str) = (
        "matching stream writer inputs",
        "different stream writer inputs",
    );

    fn url(options: &Self::Options) -> &str {
        &options.url
    }

    fn request(options: Self::Options, auth: Option<DurableStreamAuth>) -> OpenRequest<Self> {
        HostRequestDurableStreamWriterOpen { options, auth }
    }

    fn inputs(request: &OpenRequest<Self>) -> (&Self::Options, Option<&DurableStreamAuth>) {
        (&request.options, request.auth.as_ref())
    }

    fn from_request(request: OpenRequest<Self>) -> anyhow::Result<Self> {
        Ok(Self {
            resource_id: request
                .options
                .resource_id(request.auth.as_ref())
                .map_err(anyhow::Error::msg)?,
            options: request.options,
            auth: request.auth.map(Into::into),
        })
    }

    fn deferred(options: Self::Options, auth: Option<SecretValuePayload>) -> anyhow::Result<Self> {
        Ok(Self {
            resource_id: options.resource_id(None).map_err(anyhow::Error::msg)?,
            options,
            auth: auth.map(StreamAuth::deferred),
        })
    }

    fn resource_id(&self) -> &str {
        &self.resource_id
    }
}

/// Opens a reader or a writer. The selection of the authentication revision, the `Start` and
/// the `End` run in a Store task with the import's attribution, so sibling guest tasks progress
/// while the environment service answers, and a guest that drops the import leaves the task
/// running to its terminal. The resource is created when the result is delivered.
async fn open_stream<U: Send + 'static, Ctx: WorkerCtx, Entry: StreamDescriptor>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    options: Entry::Options,
    auth: Option<Resource<SecretHandleRep>>,
) -> anyhow::Result<Resource<Entry>>
where
    OpenRequest<Entry>: Clone,
{
    let (auth, recovery_load) = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        let auth = auth
            .as_ref()
            .map(|auth| secret_entry(ctx, auth).map(SecretEntry::to_snapshot))
            .transpose()?;
        Ok::<_, anyhow::Error>((auth, ctx.state.is_recovery_snapshot_load()))
    })?;
    if recovery_load {
        let entry = Entry::deferred(options, auth)?;
        return with_import_access(accessor, |mut access| {
            Ok(access.get().table().push_resource(entry)?)
        });
    }
    let invocation_id = access_invocation_id(accessor, accessor.getter())?;
    let (entry, delivery) = retained_access(accessor, "durable stream open", move |accessor| {
        Box::pin(async move {
            let built = Arc::new(Mutex::new(None));
            let built_for_start = built.clone();
            let start_options = options.clone();
            let start_auth = auth.clone();
            let mut handle =
                DurableCallSession::<Entry::Pair, NotCancellable>::start_access_with_options_and_builder(
                    accessor,
                    accessor.getter(),
                    DurableFunctionType::ReadLocal,
                    AccessClaimOptions {
                        invocation_id,
                        ..Default::default()
                    },
                    move |start, mut access| {
                        Box::pin(async move {
                            // Replay discards the built request, so it selects nothing.
                            let auth = if start.is_live {
                                select_stream_auth(&mut access, Entry::url(&start_options), start_auth)
                                    .await?
                            } else {
                                None
                            };
                            let request = Entry::request(start_options, auth);
                            if start.is_live {
                                // A descriptor that has no identity fails before its `Start`.
                                Entry::from_request(request.clone())
                                    .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
                            }
                            *built_for_start.lock().unwrap() = Some(request.clone());
                            Ok(request)
                        })
                    },
                )
                .await?;
            let request = if handle.is_live() {
                built
                    .lock()
                    .unwrap()
                    .take()
                    .expect("a live open builds its request")
            } else {
                let recorded = handle
                    .recorded_request_access(accessor, accessor.getter())
                    .await
                    .map_err(|error| handle.trap(error))?;
                let (recorded_options, recorded_auth) = Entry::inputs(&recorded);
                if *recorded_options != options
                    || !same_auth_identity(auth.as_ref(), recorded_auth.map(|auth| &auth.secret))
                {
                    return Err(handle.trap(WorkerExecutorError::unexpected_oplog_entry(
                        handle.start_index(),
                        Entry::INPUTS.0,
                        Entry::INPUTS.1,
                    )));
                }
                recorded
            };
            let entry = Entry::from_request(request).map_err(|error| handle.trap(error))?;
            if !handle.is_live() {
                let start_index = handle.start_index();
                match handle
                    .replay_access_deferred(accessor, accessor.getter())
                    .await?
                {
                    DeferredCallReplayOutcome::Replayed(response, delivery) => {
                        validate_resource_id(start_index, entry.resource_id(), &response.resource_id)?;
                        return Ok((entry, delivery));
                    }
                    DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                }
            }
            let (_, delivery) = handle
                .complete_access_deferred(
                    accessor,
                    accessor.getter(),
                    HostResponseDurableStreamResource {
                        resource_id: entry.resource_id().to_string(),
                    },
                )
                .await?;
            Ok((entry, delivery))
        })
    })
    .await?;
    delivery
        .deliver_at_accessor_terminal_with_result(
            accessor,
            || {
                with_import_access(accessor, |mut access| {
                    Ok(access.get().table().push_resource(entry)?)
                })
            },
            Box::new(|_| {}),
        )
        .await
}

impl<U: Send + 'static, Ctx: WorkerCtx> wit::HostDurableStreamReaderWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn open(
        accessor: &Accessor<U, Self>,
        options: wit::DurableStreamReaderOptions,
        auth: Option<Resource<SecretHandleRep>>,
    ) -> anyhow::Result<Resource<DurableStreamReaderEntry>> {
        open_stream(accessor, options.into(), auth).await
    }

    async fn read(
        accessor: &Accessor<U, Self>,
        resource: Resource<DurableStreamReaderEntry>,
        request: wit::DurableStreamReadRequest,
    ) -> anyhow::Result<Result<wit::DurableStreamBatch, wit::DurableStreamError>> {
        let (reader, limit, recovery_load) = accessor.with(|mut access| {
            let ctx = access.get();
            Ok::<_, anyhow::Error>((
                ctx.table().get(&resource)?.clone(),
                ctx.state.config.durable_stream.external_batch_max_size,
                ctx.state.is_recovery_snapshot_load(),
            ))
        })?;
        if recovery_load {
            return Ok(Err(DurableStreamError::new(
                DurableStreamErrorKind::InvalidRequest,
                "Durable stream operations are unavailable during recovery snapshot load",
            )
            .into()));
        }
        let recorded = HostRequestDurableStreamRead {
            resource_id: reader.resource_id.clone(),
            options: reader.options.clone(),
            auth: reader.auth.as_ref().and_then(StreamAuth::selected),
            substitutions: Vec::new(),
            checkpoint: DurableStreamCheckpoint {
                offset: request.checkpoint.offset,
                cursor: request.checkpoint.cursor,
            },
            transport: match request.transport {
                wit::DurableStreamTransport::CatchUp => DurableStreamTransport::CatchUp,
                wit::DurableStreamTransport::LongPoll => DurableStreamTransport::LongPoll,
                wit::DurableStreamTransport::Sse => DurableStreamTransport::Sse,
            },
            content_type: request.content_type,
        };
        let built = Arc::new(Mutex::new(recorded));
        let built_for_start = built.clone();
        let auth = reader.auth.clone();
        let mut call = DurableCallSession::<GolemAgentDurableStreamReaderRead, Cancellable>::start_access_with(
            accessor,
            accessor.getter(),
            DurableFunctionType::ReadRemote,
            move |start, mut access| Box::pin(async move {
                let mut request = built_for_start.lock().unwrap().clone();
                if start.is_live && let Some(auth) = auth {
                    request.auth = Some(auth.select(&mut access, &request.options.url).await?);
                }
                request.resource_id = request.options.resource_id(request.auth.as_ref())
                    .map_err(WorkerExecutorError::runtime)?;
                *built_for_start.lock().unwrap() = request.clone();
                Ok(request)
            }),
        ).await?;
        let mut recorded = built.lock().unwrap().clone();
        if !call.is_live() {
            let historical = call
                .recorded_request_access(accessor, accessor.getter())
                .await
                .map_err(|error| call.trap(error))?;
            let mut expected = recorded.clone();
            expected.auth = historical.auth.clone();
            expected.resource_id = historical.resource_id.clone();
            expected.substitutions.clone_from(&historical.substitutions);
            if expected != historical
                || !same_auth_identity(
                    reader.auth.as_ref().map(|auth| &auth.secret),
                    historical.auth.as_ref().map(|auth| &auth.secret),
                )
            {
                return Err(call.trap(WorkerExecutorError::unexpected_oplog_entry(
                    call.start_index(),
                    "matching stream read inputs",
                    "different stream read inputs",
                )));
            }
            validate_resource_id(
                call.start_index(),
                &historical
                    .options
                    .resource_id(historical.auth.as_ref())
                    .map_err(anyhow::Error::msg)?,
                &historical.resource_id,
            )
            .map_err(|error| call.trap(error))?;
            recorded = historical;
            match call.replay_access(accessor, accessor.getter()).await? {
                CallReplayOutcome::Replayed(response) => {
                    return Ok(response.result.map(Into::into).map_err(Into::into));
                }
                CallReplayOutcome::Incomplete(live) => call = live,
            }
        }
        let request = reader.read_request(&recorded);
        let service = accessor.with(|mut access| {
            access
                .get()
                .public_state
                .worker()
                .external_durable_streams()
        });
        let (result, _memory) = match live_attempt(
            accessor,
            validate_read(&request, limit),
            recorded.auth,
            request.timeout_ms,
            read_memory_reservation(request.transport, limit),
            async |token| service.read_batch(&request, token, limit).await,
        )
        .await
        {
            Ok(result) => result,
            Err(error) => return Err(call.trap(error)),
        };
        let response = call
            .complete_access(
                accessor,
                accessor.getter(),
                HostResponseDurableStreamRead { result },
            )
            .await?;
        Ok(response.result.map(Into::into).map_err(Into::into))
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> wit::HostDurableStreamWriterWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn open(
        accessor: &Accessor<U, Self>,
        options: wit::DurableStreamWriterOptions,
        auth: Option<Resource<SecretHandleRep>>,
    ) -> anyhow::Result<Resource<DurableStreamWriterEntry>> {
        open_stream(accessor, options.into(), auth).await
    }

    async fn append(
        accessor: &Accessor<U, Self>,
        resource: Resource<DurableStreamWriterEntry>,
        request: wit::DurableStreamAppendRequest,
    ) -> anyhow::Result<Result<wit::DurableStreamAppendReceipt, wit::DurableStreamError>> {
        let (writer, limit, recovery_load) = accessor.with(|mut access| {
            let ctx = access.get();
            Ok::<_, anyhow::Error>((
                ctx.table().get(&resource)?.clone(),
                ctx.state.config.durable_stream.external_batch_max_size,
                ctx.state.is_recovery_snapshot_load(),
            ))
        })?;
        if recovery_load {
            return Ok(Err(DurableStreamError::new(
                DurableStreamErrorKind::InvalidRequest,
                "Durable stream operations are unavailable during recovery snapshot load",
            )
            .into()));
        }
        let recorded = HostRequestDurableStreamAppend {
            resource_id: writer.resource_id.clone(),
            options: writer.options.clone(),
            auth: writer.auth.as_ref().and_then(StreamAuth::selected),
            substitutions: Vec::new(),
            payload: match request.payload {
                wit::DurableStreamAppendPayload::Json(values) => {
                    DurableStreamAppendPayload::Json(values)
                }
                wit::DurableStreamAppendPayload::Bytes(bytes) => {
                    DurableStreamAppendPayload::Bytes(bytes)
                }
            },
            sequence: request.sequence,
            close: request.close,
        };
        let built = Arc::new(Mutex::new(recorded));
        let built_for_start = built.clone();
        let auth = writer.auth.clone();
        let mut call = DurableCallSession::<GolemAgentDurableStreamWriterAppend, Cancellable>::start_access_with(
            accessor,
            accessor.getter(),
            DurableFunctionType::WriteRemote,
            move |start, mut access| Box::pin(async move {
                let mut request = built_for_start.lock().unwrap().clone();
                if start.is_live && let Some(auth) = auth {
                    request.auth = Some(auth.select(&mut access, &request.options.url).await?);
                }
                request.resource_id = request.options.resource_id(request.auth.as_ref())
                    .map_err(WorkerExecutorError::runtime)?;
                *built_for_start.lock().unwrap() = request.clone();
                Ok(request)
            }),
        ).await?;
        let mut recorded = built.lock().unwrap().clone();
        if !call.is_live() {
            let historical = call
                .recorded_request_access(accessor, accessor.getter())
                .await
                .map_err(|error| call.trap(error))?;
            let mut expected = recorded.clone();
            expected.auth = historical.auth.clone();
            expected.resource_id = historical.resource_id.clone();
            expected.substitutions.clone_from(&historical.substitutions);
            if expected != historical
                || !same_auth_identity(
                    writer.auth.as_ref().map(|auth| &auth.secret),
                    historical.auth.as_ref().map(|auth| &auth.secret),
                )
            {
                return Err(call.trap(WorkerExecutorError::unexpected_oplog_entry(
                    call.start_index(),
                    "matching stream append inputs",
                    "different stream append inputs",
                )));
            }
            validate_resource_id(
                call.start_index(),
                &historical
                    .options
                    .resource_id(historical.auth.as_ref())
                    .map_err(anyhow::Error::msg)?,
                &historical.resource_id,
            )
            .map_err(|error| call.trap(error))?;
            recorded = historical;
            match call.replay_access(accessor, accessor.getter()).await? {
                CallReplayOutcome::Replayed(response) => {
                    return Ok(response.result.map(Into::into).map_err(Into::into));
                }
                CallReplayOutcome::Incomplete(live) => call = live,
            }
        }
        let request = writer.append_request(&recorded);
        let service = accessor.with(|mut access| {
            access
                .get()
                .public_state
                .worker()
                .external_durable_streams()
        });
        let (result, _memory) = match live_attempt(
            accessor,
            preflight_append(&request, limit),
            recorded.auth,
            request.timeout_ms,
            append_memory_reservation(limit),
            async |token| service.append_batch(&request, token, limit).await,
        )
        .await
        {
            Ok(result) => result,
            Err(error) => return Err(call.trap(error)),
        };
        let response = call
            .complete_access(
                accessor,
                accessor.getter(),
                HostResponseDurableStreamAppend { result },
            )
            .await?;
        Ok(response.result.map(Into::into).map_err(Into::into))
    }
}

async fn live_attempt<U: Send + 'static, Ctx: WorkerCtx, T>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    url: Result<reqwest::Url, DurableStreamError>,
    auth: Option<DurableStreamAuth>,
    timeout_ms: u64,
    reservation: Option<u64>,
    operation: impl AsyncFnOnce(Option<&str>) -> Result<T, DurableStreamError>,
) -> anyhow::Result<(Result<T, DurableStreamError>, Option<MemoryGrant>)> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let (active_agents, interrupt) = accessor.with(|mut access| {
        let ctx = access.get();
        (
            ctx.public_state.worker().active_agents(),
            ctx.create_interrupt_signal(),
        )
    });
    tokio::pin!(interrupt);
    let url = match url {
        Ok(url) => url,
        Err(error) => return Ok((Err(error), None)),
    };
    let entry = auth
        .as_ref()
        .map(|auth| SecretEntry::from_snapshot(&auth.secret))
        .transpose()?;
    let permissions = accessor.with(|mut access| {
        let ctx = access.get();
        let targets = vec![http_target(url.as_str()).map_err(|_| denied())?.permission];
        if let Some(entry) = &entry {
            let key = canonical_config_key(entry).map_err(|_| denied())?;
            if ctx.entity_invocation_scope().is_some_and(|scope| {
                !scope
                    .activation()
                    .policy()
                    .secret_keys_revealable()
                    .contains(&key)
            }) {
                return Err(denied());
            }
        }
        Ok((
            targets,
            ctx.state.environment_state_service.clone(),
            ctx.owner_environment_identity().environment_id,
        ))
    });
    let (mut permissions, service, holder_environment_id) = match permissions {
        Ok(permissions) => permissions,
        Err(error) => return Ok((Err(error), None)),
    };
    let admission = async {
        let mut bypass = OperatorBypass::Allowed;
        if let Some(entry) = &entry {
            match resolver::permission_target(
                service.as_ref(),
                holder_environment_id,
                entry,
                SecretVerb::Reveal,
            )
            .await?
            {
                Ok((target, requirement)) => {
                    permissions.push(target);
                    bypass = requirement;
                }
                Err(_) => return Ok(Err(denied())),
            }
        }
        let permit = match authorize_live_permissions_at_serialized_access_with(
            accessor,
            accessor.getter(),
            &permissions,
            bypass,
        )
        .await?
        {
            Ok(permit) => permit,
            Err(_) => return Ok(Err(denied())),
        };
        // The codec owns the allocation estimate; the host holds admission through durable handoff.
        let reservation = reservation
            .ok_or_else(|| anyhow::anyhow!("External durable stream batch limit is too large"))?;
        let memory = active_agents.try_acquire(reservation).await;
        if tokio::time::Instant::now() >= deadline {
            return Ok(Err(DurableStreamError::new(
                DurableStreamErrorKind::Timeout,
                "Durable stream attempt timed out",
            )));
        }
        let memory = match memory {
            Some(memory) => memory,
            None => {
                return Ok(Err(DurableStreamError::new(
                    DurableStreamErrorKind::Unavailable,
                    "Insufficient memory for durable stream batch",
                )));
            }
        };
        accessor.with(|mut access| {
            let ctx = access.get();
            ctx.state.check_and_increment_http_call_count()?;
            ctx.record_monthly_http_call()
        })?;
        Ok::<_, anyhow::Error>(Ok((permit, memory)))
    };
    let (_permit, memory) = tokio::select! {
        result = tokio::time::timeout_at(deadline, admission) => match result {
            Ok(result) => match result? {
                Ok(admitted) => admitted,
                Err(error) => return Ok((Err(error), None)),
            },
            Err(_) => return Ok((Err(DurableStreamError::new(
                DurableStreamErrorKind::Timeout,
                "Durable stream attempt timed out",
            )), None)),
        },
        kind = &mut interrupt => return Err(kind.into()),
    };
    let action = async {
        if tokio::time::Instant::now() >= deadline {
            return Err(DurableStreamError::new(
                DurableStreamErrorKind::Timeout,
                "Durable stream attempt timed out",
            ));
        }
        let token = if let Some(auth) = auth {
            let revision = auth.revision?;
            let entry = entry.expect("authenticated stream has a secret identity");
            let key = canonical_config_key(&entry).map_err(|_| denied())?;
            let secret = service
                .get_agent_secret_revision(
                    entry.environment_id,
                    entry.owner.clone(),
                    entry.secret_id,
                    key,
                    AgentSecretRevisionSelector::Fixed(revision),
                    AgentSecretReadMode::Historical,
                )
                .await
                .map_err(|_| {
                    DurableStreamError::new(
                        DurableStreamErrorKind::Unavailable,
                        "Secret service unavailable",
                    )
                })?
                .ok_or_else(|| {
                    DurableStreamError::new(
                        DurableStreamErrorKind::InvalidRequest,
                        "Pinned authentication secret unavailable",
                    )
                })?;
            let value = secret.secret_value.as_ref().ok_or_else(|| {
                DurableStreamError::new(
                    DurableStreamErrorKind::InvalidRequest,
                    "Authentication secret has no value",
                )
            })?;
            validate_secret_value(&secret, value).map_err(|_| {
                DurableStreamError::new(
                    DurableStreamErrorKind::InvalidRequest,
                    "Authentication secret is invalid",
                )
            })?;
            match value {
                SchemaValue::String(token) => Some(token.clone()),
                _ => {
                    return Err(DurableStreamError::new(
                        DurableStreamErrorKind::InvalidRequest,
                        "Authentication requires a string secret",
                    ));
                }
            }
        } else {
            None
        };
        operation(token.as_deref()).await
    };
    let result = tokio::select! {
        result = tokio::time::timeout_at(deadline, action) => {
            result.unwrap_or_else(|_| Err(DurableStreamError::new(DurableStreamErrorKind::Timeout, "Durable stream attempt timed out")))
        }
        kind = &mut interrupt => return Err(kind.into()),
    };
    Ok((result, Some(memory)))
}

fn denied() -> DurableStreamError {
    DurableStreamError::new(
        DurableStreamErrorKind::PermissionDenied,
        "Durable stream access denied",
    )
}

impl From<wit::DurableStreamReaderOptions> for DurableStreamReaderOptions {
    fn from(value: wit::DurableStreamReaderOptions) -> Self {
        Self {
            url: value.url,
            mode: match value.mode {
                wit::DurableStreamMode::Json => DurableStreamMode::Json,
                wit::DurableStreamMode::Bytes => DurableStreamMode::Bytes,
            },
            timeout_ms: value.timeout_ms,
        }
    }
}

impl From<wit::DurableStreamWriterOptions> for DurableStreamWriterOptions {
    fn from(value: wit::DurableStreamWriterOptions) -> Self {
        Self {
            url: value.url,
            content_type: value.content_type,
            producer_id: value.producer_id,
            producer_epoch: value.producer_epoch,
            timeout_ms: value.timeout_ms,
        }
    }
}

impl From<DurableStreamBatch> for wit::DurableStreamBatch {
    fn from(value: DurableStreamBatch) -> Self {
        Self {
            payload: value.payload,
            content_type: value.content_type,
            next: wit::DurableStreamCheckpoint {
                offset: value.next.offset,
                cursor: value.next.cursor,
            },
            up_to_date: value.up_to_date,
            closed: value.closed,
        }
    }
}

impl From<DurableStreamAppendReceipt> for wit::DurableStreamAppendReceipt {
    fn from(value: DurableStreamAppendReceipt) -> Self {
        Self {
            next_offset: value.next_offset,
            epoch: value.epoch,
            sequence: value.sequence,
            closed: value.closed,
        }
    }
}

impl From<DurableStreamError> for wit::DurableStreamError {
    fn from(value: DurableStreamError) -> Self {
        Self {
            kind: match value.kind {
                DurableStreamErrorKind::InvalidRequest => {
                    wit::DurableStreamErrorKind::InvalidRequest
                }
                DurableStreamErrorKind::PermissionDenied => {
                    wit::DurableStreamErrorKind::PermissionDenied
                }
                DurableStreamErrorKind::NotFound => wit::DurableStreamErrorKind::NotFound,
                DurableStreamErrorKind::Gone => wit::DurableStreamErrorKind::Gone,
                DurableStreamErrorKind::Closed => wit::DurableStreamErrorKind::Closed,
                DurableStreamErrorKind::SequenceConflict => {
                    wit::DurableStreamErrorKind::SequenceConflict
                }
                DurableStreamErrorKind::Fenced => wit::DurableStreamErrorKind::Fenced,
                DurableStreamErrorKind::ProducerDiverged => {
                    wit::DurableStreamErrorKind::ProducerDiverged
                }
                DurableStreamErrorKind::ProtocolError => wit::DurableStreamErrorKind::ProtocolError,
                DurableStreamErrorKind::PayloadTooLarge => {
                    wit::DurableStreamErrorKind::PayloadTooLarge
                }
                DurableStreamErrorKind::Timeout => wit::DurableStreamErrorKind::Timeout,
                DurableStreamErrorKind::Transport => wit::DurableStreamErrorKind::Transport,
                DurableStreamErrorKind::RateLimited => wit::DurableStreamErrorKind::RateLimited,
                DurableStreamErrorKind::Unavailable => wit::DurableStreamErrorKind::Unavailable,
            },
            message: value.message,
            retry_after_ms: value.retry_after_ms,
            producer_epoch: value.producer_epoch,
            expected_sequence: value.expected_sequence,
        }
    }
}

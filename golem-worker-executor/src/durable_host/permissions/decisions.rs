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

use super::{
    BinaryDeserializer, BinarySerializer, DurableCallSession, DurableFunctionType,
    DurableWorkerCtx, HostPayloadPair, HostRequestPermissionCardDecision,
    HostResponsePermissionCardDecision, NotCancellable, PermissionCardDeriveError,
    SerializablePermissionError, Uuid, WorkerCtx, WorkerExecutorError, anyhow, permissions_types,
    serialize,
};
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::concurrent::{
    AccessClaimOptions, CompletionDelivery, DeferredCallReplayOutcome, InvocationIdSource,
};
use futures::future::BoxFuture;
use golem_common::model::InvocationId;
use golem_common::model::oplog::OplogIndex;
use wasmtime::component::{Accessor, HasSelf};

pub(super) fn permission_error_to_anyhow(
    error: permissions_types::PermissionError,
) -> anyhow::Error {
    anyhow!("permission-card error: {error:?}")
}

pub(super) fn worker_error_to_permission_error(
    error: WorkerExecutorError,
) -> permissions_types::PermissionError {
    permissions_types::PermissionError::NotPermitted(format!(
        "permission-card store lookup failed: {error}"
    ))
}

pub(super) fn permission_error_to_serializable(
    error: permissions_types::PermissionError,
) -> SerializablePermissionError {
    use permissions_types::PermissionError as E;
    match error {
        E::NotPermitted(message) => SerializablePermissionError::NotPermitted(message),
        E::LowerBoundTooBroad(message) => SerializablePermissionError::LowerBoundTooBroad(message),
        E::UpperBoundTooBroad(message) => SerializablePermissionError::UpperBoundTooBroad(message),
        E::WalletMultiSourceRequired(message) => {
            SerializablePermissionError::WalletMultiSourceRequired(message)
        }
        E::CardRevoked(message) => SerializablePermissionError::CardRevoked(message),
        E::CardExpired(message) => SerializablePermissionError::CardExpired(message),
        E::InstallRecipientMismatch(message) => {
            SerializablePermissionError::InstallRecipientMismatch(message)
        }
        E::UnknownResourceClass(message) => {
            SerializablePermissionError::UnknownResourceClass(message)
        }
        E::InvalidPattern(message) => SerializablePermissionError::InvalidPattern(message),
        E::InvalidVerb(message) => SerializablePermissionError::InvalidVerb(message),
        E::InvalidOwner(message) => SerializablePermissionError::InvalidOwner(message),
        E::InvalidRecipient(message) => SerializablePermissionError::InvalidRecipient(message),
    }
}

pub(super) fn permission_error_from_serializable(
    error: SerializablePermissionError,
) -> permissions_types::PermissionError {
    use permissions_types::PermissionError as E;
    match error {
        SerializablePermissionError::NotPermitted(message) => E::NotPermitted(message),
        SerializablePermissionError::LowerBoundTooBroad(message) => E::LowerBoundTooBroad(message),
        SerializablePermissionError::UpperBoundTooBroad(message) => E::UpperBoundTooBroad(message),
        SerializablePermissionError::WalletMultiSourceRequired(message) => {
            E::WalletMultiSourceRequired(message)
        }
        SerializablePermissionError::CardRevoked(message) => E::CardRevoked(message),
        SerializablePermissionError::CardExpired(message) => E::CardExpired(message),
        SerializablePermissionError::InstallRecipientMismatch(message) => {
            E::InstallRecipientMismatch(message)
        }
        SerializablePermissionError::UnknownResourceClass(message) => {
            E::UnknownResourceClass(message)
        }
        SerializablePermissionError::InvalidPattern(message) => E::InvalidPattern(message),
        SerializablePermissionError::InvalidVerb(message) => E::InvalidVerb(message),
        SerializablePermissionError::InvalidOwner(message) => E::InvalidOwner(message),
        SerializablePermissionError::InvalidRecipient(message) => E::InvalidRecipient(message),
    }
}

/// Makes the authorization decision of a card operation in a `ReadLocal` durable call that
/// records it, allowed or denied, together with the data the operation continues with.
///
/// Card events are hints. Replay publishes every card event up to the next recorded entry when it
/// commits a recorded entry, and the next authority boundary applies them, so a decision that
/// records nothing can observe on replay a card event that live execution applied only to a later
/// operation. Replay returns the recorded decision instead of deciding again; the repair of an
/// incomplete decision decides at its own `Start`.
///
/// The request names the invocation that the deciding host call is attributed to. The host sets
/// the attribution, the same way live and on replay; the fallback to the loop's invocation is not
/// recorded, because the loop's key after a snapshot is random. Replay and repair fail when the
/// recorded decision belongs to a different invocation than the one now asking for it.
pub(super) async fn record_card_decision<Ctx, Pair, T, Decide>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    card_ids: Vec<Uuid>,
    decide: Decide,
) -> anyhow::Result<Result<T, permissions_types::PermissionError>>
where
    Ctx: WorkerCtx,
    Pair: HostPayloadPair<
            Req = HostRequestPermissionCardDecision,
            Resp = HostResponsePermissionCardDecision,
        >,
    T: BinarySerializer + BinaryDeserializer,
    Decide: AsyncFnOnce(
        &mut DurableWorkerCtx<Ctx>,
    ) -> anyhow::Result<Result<T, permissions_types::PermissionError>>,
{
    let invocation_id = ctx
        .attribution
        .resolve()
        .and_then(|key| key.invocation_id());
    let mut call = DurableCallSession::<Pair, NotCancellable>::start(
        ctx,
        HostRequestPermissionCardDecision {
            invocation_id,
            card_ids,
        },
        DurableFunctionType::ReadLocal,
    )
    .await?;
    if !call.is_live() {
        let recorded = match call.recorded_request(ctx).await {
            Ok(recorded) => recorded,
            Err(error) => return Err(call.trap(error)),
        };
        if recorded.invocation_id != invocation_id {
            return Err(call.trap(decision_invocation_mismatch(
                call.start_index(),
                invocation_id,
                recorded.invocation_id,
            )));
        }
    }
    let start_index = call.start_index();
    let response = call
        .run(ctx, async move |ctx| decision_response(decide(ctx).await?))
        .await?;
    decided_from_response(&ctx.state.owned_agent_id.agent_id, start_index, response)
}

/// [`record_card_decision`] for a guest import that runs in a Store task. `invocation_id` is the
/// invocation that the import is attributed to, read when the import was called, and
/// `call_invocation_id` the identity of the import's durable calls. The decision call's guest
/// completion is returned for the caller to deliver, or to settle when the operation goes on.
pub(super) async fn record_card_decision_access<U, Ctx, Pair, T, Decide>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    call_invocation_id: InvocationIdSource,
    invocation_id: Option<InvocationId>,
    card_ids: Vec<Uuid>,
    decide: Decide,
) -> anyhow::Result<(
    Result<T, permissions_types::PermissionError>,
    CompletionDelivery,
)>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    Pair: HostPayloadPair<
            Req = HostRequestPermissionCardDecision,
            Resp = HostResponsePermissionCardDecision,
        >,
    T: BinarySerializer + BinaryDeserializer + Send,
    Decide: for<'a> FnOnce(
            &'a Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
        ) -> BoxFuture<
            'a,
            anyhow::Result<Result<T, permissions_types::PermissionError>>,
        > + Send,
{
    let mut handle = DurableCallSession::<Pair, NotCancellable>::start_access_with_options(
        accessor,
        accessor.getter(),
        DurableFunctionType::ReadLocal,
        AccessClaimOptions {
            invocation_id: call_invocation_id,
            ..Default::default()
        },
        HostRequestPermissionCardDecision {
            invocation_id,
            card_ids,
        },
    )
    .await?;
    let start_index = handle.start_index();
    let (response, delivery) = 'result: {
        if !handle.is_live() {
            let recorded = handle
                .recorded_request_access(accessor, accessor.getter())
                .await
                .map_err(|error| handle.trap(error))?;
            if recorded.invocation_id != invocation_id {
                return Err(handle.trap(decision_invocation_mismatch(
                    start_index,
                    invocation_id,
                    recorded.invocation_id,
                )));
            }
            match handle
                .replay_access_deferred(accessor, accessor.getter())
                .await?
            {
                DeferredCallReplayOutcome::Replayed(response, delivery) => {
                    break 'result (response, delivery);
                }
                DeferredCallReplayOutcome::Incomplete(live) => handle = live,
            }
        }
        let response = match decide(accessor).await.and_then(decision_response) {
            Ok(response) => response,
            Err(error) => return Err(handle.trap(error)),
        };
        handle
            .complete_access_deferred(accessor, accessor.getter(), response)
            .await?
    };
    let agent_id = with_import_access(accessor, |mut access| {
        access.get().state.owned_agent_id.agent_id
    });
    match decided_from_response(&agent_id, start_index, response) {
        Ok(decided) => Ok((decided, delivery)),
        Err(error) => {
            delivery.suppress();
            Err(error)
        }
    }
}

fn decision_invocation_mismatch(
    start_index: OplogIndex,
    invocation_id: Option<InvocationId>,
    recorded_invocation_id: Option<InvocationId>,
) -> WorkerExecutorError {
    WorkerExecutorError::unexpected_oplog_entry(
        start_index,
        format!("permission-card decision for invocation {invocation_id:?}"),
        format!("permission-card decision for invocation {recorded_invocation_id:?}"),
    )
}

fn decision_response<T: BinarySerializer>(
    decided: Result<T, permissions_types::PermissionError>,
) -> anyhow::Result<HostResponsePermissionCardDecision> {
    let result = match decided {
        Ok(decided) => Ok(serialize(&decided)
            .map_err(|error| anyhow!("failed to serialize a permission-card decision: {error}"))?),
        Err(error) => Err(permission_error_to_serializable(error)),
    };
    Ok(HostResponsePermissionCardDecision { result })
}

fn decided_from_response<T: BinaryDeserializer>(
    agent_id: &golem_common::model::AgentId,
    start_index: OplogIndex,
    response: HostResponsePermissionCardDecision,
) -> anyhow::Result<Result<T, permissions_types::PermissionError>> {
    match response.result {
        Ok(decided) => Ok(Ok(decode_recorded_decision(
            agent_id,
            start_index,
            &decided,
        )?)),
        Err(error) => Ok(Err(permission_error_from_serializable(error))),
    }
}

/// Decodes the decision that the durable call whose `Start` is at `start_index` recorded in the
/// oplog of `agent_id`. A decision that does not decode is corrupt history: the error is
/// `OplogFailed` for that agent and names the `Start` and the decoder reason.
fn decode_recorded_decision<T: BinaryDeserializer>(
    agent_id: &golem_common::model::AgentId,
    start_index: golem_common::model::oplog::OplogIndex,
    decided: &[u8],
) -> anyhow::Result<T> {
    use crate::services::oplog::{OplogReadError, OplogReadSource, UnreadableOplog};

    golem_common::serialization::decode(decided).map_err(|error| {
        anyhow::Error::from(WorkerExecutorError::from(UnreadableOplog::new(
            agent_id,
            OplogReadError::corruption(
                OplogReadSource::Other("permission-card decision"),
                format!(
                    "failed to decode the recorded decision of the durable call at oplog index {start_index}: {error}"
                ),
            ),
        )))
    })
}

pub(super) fn permission_error_to_derive_error(
    error: permissions_types::PermissionError,
) -> PermissionCardDeriveError {
    match error {
        permissions_types::PermissionError::CardRevoked(message) => {
            PermissionCardDeriveError::CardRevoked(message)
        }
        permissions_types::PermissionError::CardExpired(message) => {
            PermissionCardDeriveError::CardExpired(message)
        }
        permissions_types::PermissionError::NotPermitted(message) => {
            PermissionCardDeriveError::NotPermitted(message)
        }
        error => PermissionCardDeriveError::NotPermitted(format!("{error:?}")),
    }
}

pub(super) fn derive_error_to_permission_error(
    error: PermissionCardDeriveError,
) -> permissions_types::PermissionError {
    match error {
        PermissionCardDeriveError::CardRevoked(message) => {
            permissions_types::PermissionError::CardRevoked(message)
        }
        PermissionCardDeriveError::CardExpired(message) => {
            permissions_types::PermissionError::CardExpired(message)
        }
        PermissionCardDeriveError::NotPermitted(message) => {
            permissions_types::PermissionError::NotPermitted(message)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::oplog::OplogIndex;
    use golem_service_base::error::worker_executor::{OplogFailure, WorkerExecutorError};
    use test_r::test;

    #[test]
    fn an_undecodable_recorded_decision_is_unreadable_at_its_call() {
        let agent_id = crate::test_agent_id("permission-decision-unreadable");

        let error =
            decode_recorded_decision::<String>(&agent_id, OplogIndex::from_u64(6), &[255, 7, 7])
                .expect_err("an undecodable decision must fail");

        let Some(WorkerExecutorError::OplogFailed {
            agent_id: failed,
            failure: OplogFailure::Failed { details },
        }) = error.downcast_ref::<WorkerExecutorError>()
        else {
            panic!("expected an unreadable oplog, got {error:?}");
        };
        assert_eq!(*failed, agent_id);
        assert!(details.contains("oplog index 6"), "{details}");
        assert!(
            details.contains("unknown serialization version: 255"),
            "{details}"
        );
    }
}

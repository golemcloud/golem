// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

//! Secret stand-ins of a P3 send: resolved in the live initiation of a new send, re-decided
//! before a resend of a recorded one, and substituted only on the copy of the request that goes
//! to the wire.

use super::super::serialization::deserialize_error_code;
use super::*;
use crate::durable_host::concurrent::AccessStartContext;
use crate::durable_host::concurrent::initiation::InitiationAccess;
use crate::durable_host::http::egress::{
    ResolvedRequest, StandInOccurrence, SubstitutionValues, recheck_recorded_request,
    resolve_new_request, scan_request_head,
};
use golem_common::model::card::network_target::NormalizedHttpTarget;
use golem_common::model::oplog::payload::egress_auth::{EgressAuthContext, EgressAuthKind};
use golem_common::model::oplog::payload::types::SerializableHttpErrorCode;

type Outcome = Result<ResolvedRequest, SerializableHttpErrorCode>;

/// The stand-ins of one send and the result of resolving them in its live initiation.
#[derive(Clone)]
pub struct SendEgress {
    occurrences: Vec<StandInOccurrence>,
    destination: Option<NormalizedHttpTarget>,
    outcome: Arc<Mutex<Option<Outcome>>>,
}

impl SendEgress {
    pub(in crate::durable_host::p3::http) fn new(head: &SerializableP3HttpClientSend) -> Self {
        let occurrences = scan_request_head(head);
        let destination = if occurrences.is_empty() {
            None
        } else {
            http_target(&outgoing_http_request_uri(head)).ok()
        };
        Self {
            occurrences,
            destination,
            outcome: Arc::new(Mutex::new(None)),
        }
    }

    pub(in crate::durable_host::p3::http) fn has_stand_ins(&self) -> bool {
        !self.occurrences.is_empty()
    }

    /// Runs in the request builder of the send's `Start`, which runs for a new live claim after
    /// its network permission was decided, and on replay only for its positional side effects.
    /// Resolves the stand-ins of a new, permitted send and records them in `request`. Returns
    /// whether the send is refused, so the caller charges no HTTP call for it.
    pub(in crate::durable_host::p3::http) async fn resolve_in_initiation<Ctx: WorkerCtx>(
        self,
        start: &AccessStartContext,
        access: &mut (impl InitiationAccess<Ctx> + ?Sized),
        request: &mut SerializableP3HttpClientSend,
    ) -> Result<bool, WorkerExecutorError> {
        if !start.is_live || start.is_denied || self.occurrences.is_empty() {
            return Ok(false);
        }
        let destination = self
            .destination
            .expect("a permitted send has a valid network target");
        let outcome = resolve_new_request(access, self.occurrences, destination).await?;
        let refused = outcome.is_err();
        if let Ok(resolved) = &outcome {
            request.substitutions = resolved.substitutions.clone();
        }
        *self.outcome.lock().unwrap() = Some(outcome);
        Ok(refused)
    }

    /// A native tool runs inside a tool invocation, where secret use fails closed until
    /// invocation-attributed authority exists.
    pub(in crate::durable_host::p3::http) fn refuse_in_tool_initiation(
        &self,
        start: &AccessStartContext,
    ) -> bool {
        if !start.is_live || start.is_denied || self.occurrences.is_empty() {
            return false;
        }
        *self.outcome.lock().unwrap() =
            Some(Err(EgressAuthKind::Hold.http_error(EgressAuthContext::None)));
        true
    }

    /// The live outcome, present only when this run resolved the send's stand-ins.
    pub(in crate::durable_host::p3::http) fn take_outcome(&self) -> Option<Outcome> {
        self.outcome.lock().unwrap().take()
    }

    /// The error a send with stand-ins records when its network permission is denied: the
    /// egress-auth `network` refusal instead of a plain `HttpRequestDenied`.
    pub(in crate::durable_host::p3::http) fn network_refusal(
        &self,
    ) -> Option<SerializableHttpErrorCode> {
        let destination = self.destination.as_ref()?;
        Some(EgressAuthKind::Network.http_error(EgressAuthContext::Origin(destination)))
    }
}

/// The secret values a physical send substitutes, or the recorded request whose substitutions
/// must be re-decided before it is sent again.
pub enum PhysicalSecrets {
    None,
    Resolved(SubstitutionValues),
    Recorded(Box<SerializableP3HttpClientSend>),
}

impl PhysicalSecrets {
    pub(in crate::durable_host::p3::http) async fn values<Ctx: WorkerCtx, U: Send + 'static>(
        self,
        store: &impl HttpResendAccess<Ctx, U>,
    ) -> Result<Result<Option<Arc<SubstitutionValues>>, ErrorCode>, WorkerExecutorError> {
        match self {
            Self::None => Ok(Ok(None)),
            Self::Resolved(values) => Ok(Ok(Some(Arc::new(values)))),
            Self::Recorded(head) => recheck_recorded_values::<Ctx, U>(store, &head)
                .await
                .map(|values| values.map(|values| Some(Arc::new(values)))),
        }
    }
}

/// Re-decides the recorded substitutions of `head` before a resend actually sends it.
pub(in crate::durable_host::p3::http) async fn recheck_recorded_values<
    Ctx: WorkerCtx,
    U: Send + 'static,
>(
    store: &impl HttpResendAccess<Ctx, U>,
    head: &SerializableP3HttpClientSend,
) -> Result<Result<SubstitutionValues, ErrorCode>, WorkerExecutorError> {
    let destination =
        http_target(&outgoing_http_request_uri(head)).map_err(|error| error.to_string());
    Ok(
        recheck_recorded_request(store, durable_worker_ctx::<Ctx, U>, head, destination)
            .await?
            .map_err(deserialize_error_code),
    )
}

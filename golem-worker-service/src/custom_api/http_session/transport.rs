// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use async_trait::async_trait;
use golem_api_grpc::proto::golem::worker::{InvocationStart, ResumeAttach};
use golem_common::model::{IdempotencyKey, InvocationId, OwnedAgentId};
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::surface::Surface;

use crate::service::worker::{
    InvocationRequestStream, InvocationResponseStream, RequestOrigin, WorkerService,
    WorkerServiceError,
};
#[async_trait]
pub(super) trait SessionTransport: Send + Sync {
    async fn start(
        &self,
        start: InvocationStart,
        tail: InvocationRequestStream,
    ) -> Result<InvocationResponseStream, WorkerServiceError>;
    async fn resume(
        &self,
        resume: ResumeAttach,
        tail: InvocationRequestStream,
    ) -> Result<InvocationResponseStream, WorkerServiceError>;
    async fn cleanup(&self, agent: OwnedAgentId, key: InvocationId) -> CleanupOutcome;
}

pub(super) enum CleanupOutcome {
    FinishedUnconfirmed,
    RpcFailure,
}

#[async_trait]
#[golem_async_trait::region_simple]
impl SessionTransport for WorkerService {
    async fn start(
        &self,
        start: InvocationStart,
        tail: InvocationRequestStream,
    ) -> Result<InvocationResponseStream, WorkerServiceError> {
        self.invoke_agent_session(start, tail, true, AuthCtx::System, Surface::HttpRoute)
            .await
    }

    async fn resume(
        &self,
        resume: ResumeAttach,
        tail: InvocationRequestStream,
    ) -> Result<InvocationResponseStream, WorkerServiceError> {
        self.resume_agent_session(resume, tail, AuthCtx::System, Surface::HttpRoute)
            .await
    }

    async fn cleanup(&self, agent: OwnedAgentId, key: InvocationId) -> CleanupOutcome {
        let key = IdempotencyKey::new(key.to_string());
        let cancel = self.cancel_invocation(
            &agent,
            &key,
            None,
            None,
            AuthCtx::System,
            Surface::HttpRoute,
        );
        let interrupt = self.interrupt(
            &agent,
            false,
            None,
            AuthCtx::System,
            Surface::HttpRoute,
            RequestOrigin::EntryPoint,
        );
        let (cancel, interrupt) = tokio::join!(cancel, interrupt);
        if cancel.is_ok() && interrupt.is_ok() {
            CleanupOutcome::FinishedUnconfirmed
        } else {
            CleanupOutcome::RpcFailure
        }
    }
}

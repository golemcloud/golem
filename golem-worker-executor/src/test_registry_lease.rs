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

//! A registry lease that a test grants. It runs the production subscription loop against a
//! scripted registry, so the lease state opens only as it does in production.

use futures::StreamExt;
use golem_common::model::agent::RegistryInvalidationEvent;
use golem_service_base::clients::registry::{
    RegistryInvalidationEventSubscriberConfig, RegistryInvalidationHandler, RegistryServiceError,
};
use golem_service_base::clients::registry_subscription::{
    RegistrySubscriptionRequests, RegistrySubscriptionResponses, run_registry_subscription,
};
use golem_service_base::model::registry_lease::{
    RegistryFreshness, RegistrySubscriptionRequest, RegistrySubscriptionResponse,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;

const WAIT: Duration = Duration::from_secs(5);

struct NoCaches;

#[async_trait::async_trait]
impl RegistryInvalidationHandler for NoCaches {
    async fn on_event(&self, _event: RegistryInvalidationEvent) -> anyhow::Result<()> {
        Ok(())
    }

    async fn on_reload(&self, _through_event_id: u64) -> anyhow::Result<()> {
        Ok(())
    }
}

type Frames = mpsc::UnboundedSender<Result<RegistrySubscriptionResponse, RegistryServiceError>>;

pub(crate) struct ScriptedLease {
    pub(crate) freshness: Arc<RegistryFreshness>,
    frames: Frames,
    renewals: mpsc::UnboundedReceiver<u64>,
    _subscription: AbortOnDropHandle<()>,
}

impl ScriptedLease {
    /// A subscription that has applied a reload and holds no lease.
    pub(crate) fn start() -> Self {
        let freshness = Arc::new(RegistryFreshness::new());
        let (frames, responses) = mpsc::unbounded_channel();
        let (renewal_sender, renewals) = mpsc::unbounded_channel();
        let responses = Mutex::new(Some(responses));
        let subscription = tokio::spawn({
            let freshness = freshness.clone();
            async move {
                run_registry_subscription(
                    "test",
                    &RegistryInvalidationEventSubscriberConfig::default(),
                    None,
                    freshness,
                    Arc::new(NoCaches),
                    move |mut requests: RegistrySubscriptionRequests| {
                        let renewal_sender = renewal_sender.clone();
                        tokio::spawn(async move {
                            while let Some(request) = requests.next().await {
                                if let RegistrySubscriptionRequest::Renew { renewal_id, .. } =
                                    request
                                {
                                    let _ = renewal_sender.send(renewal_id);
                                }
                            }
                        });
                        let responses = responses.lock().unwrap().take();
                        async move {
                            let responses = responses.ok_or_else(|| {
                                RegistryServiceError::internal_client_error(
                                    "the scripted registry serves one connection",
                                )
                            })?;
                            Ok(
                                Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(
                                    responses,
                                )) as RegistrySubscriptionResponses,
                            )
                        }
                    },
                )
                .await
            }
        });
        frames
            .send(Ok(RegistrySubscriptionResponse::ReloadRequired {
                committed_event_id: 0,
            }))
            .unwrap();
        Self {
            freshness,
            frames,
            renewals,
            _subscription: AbortOnDropHandle::new(subscription),
        }
    }

    /// Grants a lease of `ttl` for a renewal that the subscription sends after this call.
    pub(crate) async fn grant(&mut self, ttl: Duration) {
        tokio::time::timeout(WAIT, async {
            while !self.freshness.is_current() {
                while self.renewals.try_recv().is_ok() {}
                self.frames
                    .send(Ok(RegistrySubscriptionResponse::Heartbeat {
                        committed_event_id: 0,
                        pending_fence_event_id: 0,
                    }))
                    .unwrap();
                let renewal_id = self.renewals.recv().await.unwrap();
                self.frames
                    .send(Ok(RegistrySubscriptionResponse::LeaseGranted {
                        renewal_id,
                        through_event_id: 0,
                        ttl,
                    }))
                    .unwrap();
                let _ = tokio::time::timeout(
                    Duration::from_millis(100),
                    self.freshness.wait_until_current(),
                )
                .await;
            }
        })
        .await
        .expect("the subscription did not accept the lease");
    }
}

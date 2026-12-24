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

use crate::config::RegistryLeaseConfig;
use crate::repo::registry_change::{
    ChangeEventId, RegistryChangeEvent, RegistryChangeRepo, RegistryChangeWatermark,
    RequiresNotificationSignal,
};
use golem_api_grpc::proto::golem::registry::v1::{
    AccountChangedEvent, AccountTokenRevokedEvent, AccountTokensInvalidatedEvent,
    AgentSecretChangedEvent, ApplicationDeletedEvent, CardDeclarationsChangedEvent,
    CardLimitChangedEvent, CardRevokedEvent, CardTokenRevokedEvent, CardTombstonedEvent,
    DeploymentChangedEvent, DomainRegistrationChangedEvent, EnvironmentDeletedEvent,
    EnvironmentPermissionsChangedEvent, RegistryChangeHeartbeat, RegistryInvalidationEvent,
    RegistryLeaseGranted, RegistryReloadRequired, RegistrySubscriptionRequest,
    RegistrySubscriptionResponse, ResourceDefinitionChangedEvent, RetryPolicyChangedEvent,
    SecuritySchemeChangedEvent, WalletCardInstalledEvent, WalletCardUninstalledEvent,
    registry_invalidation_event::Payload, registry_subscription_request,
    registry_subscription_response,
};
use golem_common::model::account::AccountId;
use golem_common::model::application::ApplicationId;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::quota::ResourceDefinitionId;
use std::sync::Arc;
use tokio::sync::{Mutex, broadcast, mpsc, watch};

/// The most events one journal read returns. A reader that receives a full page reads again
/// after the last event of the page.
const EVENTS_PER_PAGE: u32 = 1000;

/// Manages registry change event broadcasting. Delivery is at-least-once;
/// subscribers must deduplicate by event_id.
pub trait RegistryChangeNotifier: Send + Sync {
    /// Signal that new events may be available.
    fn signal_new_events_available(&self);

    /// Get a new broadcast receiver for subscribing to live events.
    fn subscribe(&self) -> broadcast::Receiver<RegistryChangeEvent>;

    /// Get a receiver that changes whenever the notifier may have missed events that the journal
    /// no longer holds. Subscribers that keep state derived from events must reset it. The
    /// default receiver never changes: its sender is already closed.
    fn subscribe_resyncs(&self) -> watch::Receiver<u64> {
        watch::channel(0).1
    }

    /// Start any background tasks needed by this implementation (e.g., PgListener
    /// or local signal processing worker).
    fn start_background_tasks(
        &self,
        _join_set: &mut tokio::task::JoinSet<Result<(), anyhow::Error>>,
    ) {
        // Default no-op
    }
}

impl<T> RegistryChangeNotifier for Arc<T>
where
    T: RegistryChangeNotifier + ?Sized,
{
    fn signal_new_events_available(&self) {
        (**self).signal_new_events_available();
    }

    fn subscribe(&self) -> broadcast::Receiver<RegistryChangeEvent> {
        (**self).subscribe()
    }

    fn subscribe_resyncs(&self) -> watch::Receiver<u64> {
        (**self).subscribe_resyncs()
    }

    fn start_background_tasks(
        &self,
        join_set: &mut tokio::task::JoinSet<Result<(), anyhow::Error>>,
    ) {
        (**self).start_background_tasks(join_set);
    }
}

pub trait RequiresNotificationSignalExt<T> {
    fn signal_new_events_available(self, notifier: &dyn RegistryChangeNotifier) -> T;
}

impl<T> RequiresNotificationSignalExt<T> for RequiresNotificationSignal<T> {
    fn signal_new_events_available(self, notifier: &dyn RegistryChangeNotifier) -> T {
        notifier.signal_new_events_available();
        self.into_inner_after_signal()
    }
}

/// Completes a committed write that changes authority. An addition only signals the notifier.
/// A removal signals it and then waits one lease period plus the clock-rate margin. A
/// subscriber renews only after it applied every committed event, so when the wait ends, every
/// subscriber has either applied the removal or lost its lease. The wait does not depend on any
/// subscriber. A removal that found the authority already removed waits too: it observed a
/// committed removal, and its wait covers that removal.
#[derive(Clone)]
pub struct RegistryChangeFence {
    notifier: Arc<dyn RegistryChangeNotifier>,
    removal_wait: std::time::Duration,
}

impl RegistryChangeFence {
    pub fn new(notifier: Arc<dyn RegistryChangeNotifier>, lease: &RegistryLeaseConfig) -> Self {
        Self {
            notifier,
            removal_wait: lease.removal_wait(),
        }
    }

    pub fn complete_addition<T>(&self, committed: RequiresNotificationSignal<T>) -> T {
        committed.signal_new_events_available(self.notifier.as_ref())
    }

    pub async fn complete_removal<T>(&self, committed: RequiresNotificationSignal<T>) -> T {
        let value = committed.signal_new_events_available(self.notifier.as_ref());
        tokio::time::sleep(self.removal_wait).await;
        value
    }
}

/// Local in-process notifier for single-node SQLite deployments (e.g.: golem server run)
/// Signal calls enqueue local processing and a background worker fetches and broadcasts
/// concrete registry change events.
pub struct SqliteRegistryChangeNotifier {
    sender: broadcast::Sender<RegistryChangeEvent>,
    repo: Arc<dyn RegistryChangeRepo>,
    signal_tx: mpsc::Sender<()>,
    signal_rx: Arc<Mutex<Option<mpsc::Receiver<()>>>>,
}

impl SqliteRegistryChangeNotifier {
    pub fn new(capacity: usize, repo: Arc<dyn RegistryChangeRepo>) -> Self {
        let (sender, _) = broadcast::channel(capacity);
        let (signal_tx, signal_rx) = mpsc::channel(1);
        Self {
            sender,
            repo,
            signal_tx,
            signal_rx: Arc::new(Mutex::new(Some(signal_rx))),
        }
    }
}

impl RegistryChangeNotifier for SqliteRegistryChangeNotifier {
    fn signal_new_events_available(&self) {
        if let Err(err) = self.signal_tx.try_send(()) {
            match err {
                mpsc::error::TrySendError::Full(_) => {
                    // A signal is already queued and the worker drains/replays from the outbox,
                    // so dropping this duplicate signal is safe.
                }
                mpsc::error::TrySendError::Closed(_) => {
                    tracing::warn!("Local notifier worker is not running");
                }
            }
        }
    }

    fn subscribe(&self) -> broadcast::Receiver<RegistryChangeEvent> {
        self.sender.subscribe()
    }

    fn start_background_tasks(
        &self,
        join_set: &mut tokio::task::JoinSet<Result<(), anyhow::Error>>,
    ) {
        let repo = self.repo.clone();
        let sender = self.sender.clone();
        let signal_rx = self.signal_rx.clone();

        join_set.spawn(async move {
            let Some(mut signal_rx) = signal_rx.lock().await.take() else {
                return Ok(());
            };

            let mut last_processed_event_id = ChangeEventId(0);

            while signal_rx.recv().await.is_some() {
                while signal_rx.try_recv().is_ok() {}

                loop {
                    match repo
                        .get_events_since(last_processed_event_id, EVENTS_PER_PAGE)
                        .await
                    {
                        Ok(events) => {
                            let full_page = events.len() == EVENTS_PER_PAGE as usize;
                            for event in events {
                                last_processed_event_id = event.event_id();
                                let _ = sender.send(event);
                            }
                            if !full_page {
                                break;
                            }
                        }
                        Err(e) => {
                            tracing::warn!("Failed to fetch events after signal: {e}");
                            break;
                        }
                    }
                }
            }

            Ok(())
        });
    }
}

/// Postgres-backed notifier that uses LISTEN/NOTIFY for cross-node propagation.
/// Background listener tasks fetch outbox events and broadcast them internally.
/// External signal calls are ignored for Postgres.
///
/// Notifications sent while the listener connection is down are lost, so the listener replays
/// the outbox from its cursor after every reconnect. When the outbox no longer holds every
/// event after the cursor, the notifier signals a resync before it broadcasts the replayed
/// events.
pub struct PostgresRegistryChangeNotifier {
    sender: broadcast::Sender<RegistryChangeEvent>,
    resyncs: Arc<watch::Sender<u64>>,
    repo: Arc<dyn RegistryChangeRepo>,
    connect_url: String,
}

impl PostgresRegistryChangeNotifier {
    pub fn new(
        capacity: usize,
        repo: Arc<dyn RegistryChangeRepo>,
        pg_config: &golem_service_support::config::DbPostgresConfig,
    ) -> Self {
        let (sender, _) = broadcast::channel(capacity);
        let connect_url = format!(
            "postgres://{}:{}@{}:{}/{}",
            pg_config.username,
            pg_config.password,
            pg_config.host,
            pg_config.port,
            pg_config.database
        );
        Self {
            sender,
            resyncs: Arc::new(watch::channel(0).0),
            repo,
            connect_url,
        }
    }
}

/// Broadcasts the outbox events after `last_processed_event_id` and advances it. Signals a
/// resync first when the outbox has no event directly after the cursor although newer events
/// exist. When the first read is empty but the latest event id is past the cursor, it reads the
/// events again, so events that committed between the two reads are broadcast; the cursor moves
/// to the latest id without broadcasting only when the outbox no longer holds any event after
/// the cursor.
///
/// Event writers take the next event id from the journal state row in their transaction, so
/// events commit in event id order and a rollback leaves no gap. A gap therefore means that
/// retention cleanup removed events the cursor had not seen. A loss that this check does not
/// detect is bounded by the cache's maximum age.
///
/// After a lost connection (`reconnected`), an outbox with no event after the cursor cannot
/// show that nothing was missed: retention cleanup may have removed the events of the outage,
/// and with them every newer event id. The notifier then signals a resync too.
async fn catch_up(
    repo: &dyn RegistryChangeRepo,
    sender: &broadcast::Sender<RegistryChangeEvent>,
    resyncs: &watch::Sender<u64>,
    last_processed_event_id: &mut ChangeEventId,
    reconnected: bool,
) -> golem_service_base::repo::RepoResult<()> {
    let mut events = repo
        .get_events_since(*last_processed_event_id, EVENTS_PER_PAGE)
        .await?;
    let first_available = match events.first() {
        Some(event) => Some(event.event_id()),
        None => match repo
            .get_latest_event_id()
            .await?
            .filter(|latest| *latest > *last_processed_event_id)
        {
            None => None,
            Some(latest) => {
                // Events may have committed after the first read. Fetch again after reading the
                // latest id: an event at or below it is then either returned or gone.
                events = repo
                    .get_events_since(*last_processed_event_id, EVENTS_PER_PAGE)
                    .await?;
                Some(events.first().map_or(latest, |event| event.event_id()))
            }
        },
    };
    if let Some(first_available) = first_available
        && first_available.0 > last_processed_event_id.0 + 1
    {
        tracing::info!(
            last_processed_event_id = last_processed_event_id.0,
            first_available_event_id = first_available.0,
            "Registry change journal has a gap after the cursor, signalling resync"
        );
        resyncs.send_modify(|generation| *generation += 1);
        if events.is_empty() {
            *last_processed_event_id = first_available;
        }
    } else if reconnected && events.is_empty() {
        tracing::info!(
            last_processed_event_id = last_processed_event_id.0,
            "Registry change journal has no event after the cursor after a reconnect, signalling resync"
        );
        resyncs.send_modify(|generation| *generation += 1);
    }
    loop {
        let full_page = events.len() == EVENTS_PER_PAGE as usize;
        for event in events {
            *last_processed_event_id = event.event_id();
            let _ = sender.send(event);
        }
        if !full_page {
            return Ok(());
        }
        events = repo
            .get_events_since(*last_processed_event_id, EVENTS_PER_PAGE)
            .await?;
    }
}

impl RegistryChangeNotifier for PostgresRegistryChangeNotifier {
    fn signal_new_events_available(&self) {
        // Postgres path relies on LISTEN/NOTIFY and background replay.
    }

    fn subscribe(&self) -> broadcast::Receiver<RegistryChangeEvent> {
        self.sender.subscribe()
    }

    fn subscribe_resyncs(&self) -> watch::Receiver<u64> {
        self.resyncs.subscribe()
    }

    fn start_background_tasks(
        &self,
        join_set: &mut tokio::task::JoinSet<Result<(), anyhow::Error>>,
    ) {
        let connect_url = self.connect_url.clone();
        let repo = self.repo.clone();
        let sender = self.sender.clone();
        let resyncs = self.resyncs.clone();

        join_set.spawn(async move {
            let mut last_processed_event_id = ChangeEventId(0);
            let mut connected_before = false;
            let mut backoff = std::time::Duration::from_millis(100);
            let max_backoff = std::time::Duration::from_secs(30);

            loop {
                match sqlx::postgres::PgListener::connect(&connect_url).await {
                    Ok(mut listener) => {
                        if let Err(e) = listener.listen("registry_change").await {
                            tracing::warn!("Failed to LISTEN on registry_change: {e}");
                            tokio::time::sleep(backoff).await;
                            backoff = (backoff * 2).min(max_backoff);
                            continue;
                        }

                        tracing::info!(
                            "PgListener connected, listening on registry_change channel"
                        );
                        backoff = std::time::Duration::from_millis(100);

                        // Catch up on any events that were written while we were disconnected
                        // or before this listener was started.
                        if let Err(e) = catch_up(
                            repo.as_ref(),
                            &sender,
                            &resyncs,
                            &mut last_processed_event_id,
                            connected_before,
                        )
                        .await
                        {
                            tracing::warn!(
                                "Failed to catch up on events after connect: {e}, reconnecting"
                            );
                            tokio::time::sleep(backoff).await;
                            backoff = (backoff * 2).min(max_backoff);
                            continue;
                        }
                        connected_before = true;

                        loop {
                            // `try_recv` returns `Ok(None)` once it has replaced a lost
                            // connection and listens again. Notifications sent in between are
                            // lost, so the outbox is replayed at once instead of at the next
                            // notification, which may never come.
                            match listener.try_recv().await {
                                Ok(Some(_notification)) => {
                                    if let Err(e) = catch_up(
                                        repo.as_ref(),
                                        &sender,
                                        &resyncs,
                                        &mut last_processed_event_id,
                                        false,
                                    )
                                    .await
                                    {
                                        tracing::warn!("Failed to fetch events after NOTIFY: {e}");
                                    }
                                }
                                Ok(None) => {
                                    tracing::info!(
                                        "PgListener reconnected on registry_change, replaying events"
                                    );
                                    if let Err(e) = catch_up(
                                        repo.as_ref(),
                                        &sender,
                                        &resyncs,
                                        &mut last_processed_event_id,
                                        true,
                                    )
                                    .await
                                    {
                                        tracing::warn!(
                                            "Failed to replay events after reconnect: {e}, reconnecting"
                                        );
                                        break;
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        "PgListener error on registry_change: {e}, reconnecting"
                                    );
                                    break;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("Failed to connect PgListener: {e}");
                    }
                }

                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(max_backoff);
            }
        });
    }
}

/// Maps a journal event to its subscription event. Every event is forwarded, so subscribers see
/// a sequence without gaps; a subscriber applies an event it does not cache as a no-op.
fn to_registry_invalidation_event(
    event: &RegistryChangeEvent,
) -> Result<RegistryInvalidationEvent, String> {
    let (event_id, payload) = match event {
        RegistryChangeEvent::DeploymentChanged {
            event_id,
            environment_id,
            deployment_revision_id,
            current_deployment_revision_id,
        } => (
            *event_id,
            Payload::DeploymentChanged(DeploymentChangedEvent {
                environment_id: Some(EnvironmentId(*environment_id).into()),
                deployment_revision: *deployment_revision_id as u64,
                current_deployment_revision: *current_deployment_revision_id as u64,
            }),
        ),
        RegistryChangeEvent::DomainRegistrationChanged {
            event_id,
            environment_id,
            domains,
        } => (
            *event_id,
            Payload::DomainRegistrationChanged(DomainRegistrationChangedEvent {
                environment_id: Some(EnvironmentId(*environment_id).into()),
                domains: domains.clone(),
            }),
        ),
        RegistryChangeEvent::AccountTokensInvalidated {
            event_id,
            account_id,
        } => (
            *event_id,
            Payload::AccountTokensInvalidated(AccountTokensInvalidatedEvent {
                account_id: Some(AccountId(*account_id).into()),
            }),
        ),
        RegistryChangeEvent::EnvironmentPermissionsChanged {
            event_id,
            environment_id,
            grantee_account_id,
        } => (
            *event_id,
            Payload::PermissionsChanged(EnvironmentPermissionsChangedEvent {
                environment_id: Some(EnvironmentId(*environment_id).into()),
                grantee_account_id: Some(AccountId(*grantee_account_id).into()),
            }),
        ),
        RegistryChangeEvent::SecuritySchemeChanged {
            event_id,
            environment_id,
        } => (
            *event_id,
            Payload::SecuritySchemeChanged(SecuritySchemeChangedEvent {
                environment_id: Some(EnvironmentId(*environment_id).into()),
            }),
        ),
        RegistryChangeEvent::RetryPolicyChanged {
            event_id,
            environment_id,
        } => (
            *event_id,
            Payload::RetryPolicyChanged(RetryPolicyChangedEvent {
                environment_id: Some(EnvironmentId(*environment_id).into()),
            }),
        ),
        RegistryChangeEvent::ResourceDefinitionChanged {
            event_id,
            environment_id,
            resource_definition_id,
            resource_name,
        } => (
            *event_id,
            Payload::ResourceDefinitionChanged(ResourceDefinitionChangedEvent {
                environment_id: Some(EnvironmentId(*environment_id).into()),
                resource_definition_id: Some(ResourceDefinitionId(*resource_definition_id).into()),
                resource_name: resource_name.clone(),
            }),
        ),
        RegistryChangeEvent::AgentSecretChanged {
            event_id,
            environment_id,
        } => (
            *event_id,
            Payload::AgentSecretChanged(AgentSecretChangedEvent {
                environment_id: Some(EnvironmentId(*environment_id).into()),
            }),
        ),
        RegistryChangeEvent::ApplicationDeleted {
            event_id,
            application_id,
            account_id,
            app_name,
            environment_ids,
        } => (
            *event_id,
            Payload::ApplicationDeleted(ApplicationDeletedEvent {
                application_id: Some(ApplicationId(*application_id).into()),
                account_id: Some(AccountId(*account_id).into()),
                app_name: app_name.clone(),
                environment_ids: environment_ids
                    .iter()
                    .map(|id| EnvironmentId(*id).into())
                    .collect(),
            }),
        ),
        RegistryChangeEvent::EnvironmentDeleted {
            event_id,
            environment_id,
            app_name,
            env_name,
        } => (
            *event_id,
            Payload::EnvironmentDeleted(EnvironmentDeletedEvent {
                environment_id: Some(EnvironmentId(*environment_id).into()),
                app_name: app_name.clone(),
                env_name: env_name.clone(),
            }),
        ),
        RegistryChangeEvent::CardRevoked { event_id, card_ids } => (
            *event_id,
            Payload::CardRevoked(CardRevokedEvent {
                card_ids: card_ids.iter().copied().map(Into::into).collect(),
            }),
        ),
        RegistryChangeEvent::AccountChanged {
            event_id,
            account_id,
        } => (
            *event_id,
            Payload::AccountChanged(AccountChangedEvent {
                account_id: Some(AccountId(*account_id).into()),
            }),
        ),
        RegistryChangeEvent::WalletCardInstalled {
            event_id,
            holder,
            card_id,
        } => (
            *event_id,
            Payload::WalletCardInstalled(WalletCardInstalledEvent {
                holder: Some(holder.clone().into()),
                card_id: card_id.to_string(),
            }),
        ),
        RegistryChangeEvent::WalletCardUninstalled {
            event_id,
            holder,
            card_id,
        } => (
            *event_id,
            Payload::WalletCardUninstalled(WalletCardUninstalledEvent {
                holder: Some(holder.clone().into()),
                card_id: card_id.to_string(),
            }),
        ),
        RegistryChangeEvent::CardTombstoned { event_id, card_id } => (
            *event_id,
            Payload::CardTombstoned(CardTombstonedEvent {
                card_id: card_id.to_string(),
            }),
        ),
        RegistryChangeEvent::CardTokenRevoked { event_id, token_id } => (
            *event_id,
            Payload::CardTokenRevoked(CardTokenRevokedEvent {
                token_id: Some(token_id.0.into()),
            }),
        ),
        RegistryChangeEvent::AccountTokenRevoked {
            event_id,
            account_id,
            token_id,
        } => (
            *event_id,
            Payload::AccountTokenRevoked(AccountTokenRevokedEvent {
                account_id: Some((*account_id).into()),
                token_id: Some(token_id.0.into()),
            }),
        ),
        RegistryChangeEvent::CardLimitChanged { event_id, target } => (
            *event_id,
            Payload::CardLimitChanged(CardLimitChangedEvent {
                limit_target: golem_common::serialization::serialize(target)?,
            }),
        ),
        RegistryChangeEvent::CardDeclarationsChanged { event_id } => (
            *event_id,
            Payload::CardDeclarationsChanged(CardDeclarationsChangedEvent {}),
        ),
    };
    Ok(RegistryInvalidationEvent {
        event_id: event_id.0 as u64,
        payload: Some(payload),
    })
}

/// Serves one registry subscription.
///
/// The first client frame opens the subscription. Without a cursor, or with a cursor beyond the
/// committed number, the server answers with `ReloadRequired`; with any other cursor, it replays
/// the events after it. A cursor beyond the committed number means that the journal moved back,
/// for example after a database restore. Afterwards it forwards live events
/// in number order, and every `heartbeat_interval` it reads the journal numbers, sends any event
/// it has not sent yet and then a heartbeat. The heartbeat makes delivery independent of the
/// notifier: a lost notification delays an event by at most one interval.
///
/// A renewal reads the committed number again. The server grants a lease only when the client
/// applied every committed event, so a removal that committed after the last heartbeat blocks
/// the grant. Otherwise it sends the missing events and a heartbeat, and the client renews again.
/// When the journal no longer holds an event after the cursor, the server sends `ReloadRequired`.
/// The server reads the journal in pages, and the channel to the client holds a limited number
/// of frames, so a client that falls behind makes the server wait.
///
/// When a renewal or a heartbeat finds the committed number below the last sent event, the
/// journal moved back under an open stream. The server then sends `ReloadRequired` and ends the
/// stream with `ABORTED`. A client that could not apply the reload before the stream ended opens
/// again without a cursor, so it reloads whatever the numbers are. Event numbers alone cannot
/// show a restore after which the journal committed past the sent events again, so every
/// subscribing service must restart after a restore of the registry database.
pub fn serve_registry_subscription<R>(
    repo: Arc<dyn RegistryChangeRepo>,
    notifier: &dyn RegistryChangeNotifier,
    lease: &RegistryLeaseConfig,
    requests: R,
) -> tokio_stream::wrappers::ReceiverStream<Result<RegistrySubscriptionResponse, tonic::Status>>
where
    R: futures::Stream<Item = Result<RegistrySubscriptionRequest, tonic::Status>>
        + Send
        + Unpin
        + 'static,
{
    let (tx, rx) = mpsc::channel(256);
    let events = notifier.subscribe();
    let subscription = Subscription {
        repo,
        tx: tx.clone(),
        ttl: lease.lease_duration,
        sent: ChangeEventId(0),
    };
    let heartbeat_interval = lease.heartbeat_interval;
    tokio::spawn(async move {
        if let Err(Stop::Failed(status)) =
            subscription.run(requests, events, heartbeat_interval).await
        {
            let _ = tx.send(Err(status)).await;
        }
    });
    tokio_stream::wrappers::ReceiverStream::new(rx)
}

/// Stores this registry's lease policy in the journal when it holds none, and fails when the
/// journal holds another one. Removal writers wait for the lease plus the margin, so every
/// replica must grant exactly the stored lease. Changing the stored policy needs a separate
/// operational procedure.
pub async fn claim_lease_policy(
    repo: &dyn RegistryChangeRepo,
    lease: &RegistryLeaseConfig,
) -> anyhow::Result<()> {
    let configured = (
        i64::try_from(lease.lease_duration.as_millis())?,
        i64::try_from(lease.clock_rate_margin.as_millis())?,
    );
    let stored = repo.claim_lease_policy(configured.0, configured.1).await?;
    anyhow::ensure!(
        stored == configured,
        "registry_change_lease conflicts with the lease policy stored in the registry change \
         journal: the journal holds lease_duration {} ms and clock_rate_margin {} ms, the \
         configuration has {} ms and {} ms",
        stored.0,
        stored.1,
        configured.0,
        configured.1
    );
    Ok(())
}

/// Serves one subscription inside the registry process, for the registry's own caches. It runs
/// [`serve_registry_subscription`], so a local cache holds authority under the same lease as a
/// remote subscriber.
pub fn serve_local_registry_subscription(
    repo: Arc<dyn RegistryChangeRepo>,
    notifier: &dyn RegistryChangeNotifier,
    lease: &RegistryLeaseConfig,
    requests: golem_service_base::clients::registry_subscription::RegistrySubscriptionRequests,
) -> golem_service_base::clients::registry_subscription::RegistrySubscriptionResponses {
    use futures::StreamExt;
    use golem_service_base::clients::registry::{
        RegistryServiceError, proto_registry_subscription_response_to_model,
        registry_subscription_request_to_proto,
    };

    let requests = requests.map(|request| Ok(registry_subscription_request_to_proto(request)));
    Box::pin(
        serve_registry_subscription(repo, notifier, lease, requests).map(|frame| match frame {
            Ok(frame) => proto_registry_subscription_response_to_model(frame),
            Err(status) => Err(RegistryServiceError::from(status)),
        }),
    )
}

enum Stop {
    Disconnected,
    Failed(tonic::Status),
}

impl From<golem_service_base::repo::RepoError> for Stop {
    fn from(error: golem_service_base::repo::RepoError) -> Self {
        Stop::Failed(tonic::Status::unavailable(format!(
            "failed to read the registry change journal: {error}"
        )))
    }
}

struct Subscription {
    repo: Arc<dyn RegistryChangeRepo>,
    tx: mpsc::Sender<Result<RegistrySubscriptionResponse, tonic::Status>>,
    ttl: std::time::Duration,
    /// The number of the last event this subscription sent or covered with a reload.
    sent: ChangeEventId,
}

impl Subscription {
    async fn run<R>(
        mut self,
        mut requests: R,
        mut events: broadcast::Receiver<RegistryChangeEvent>,
        heartbeat_interval: std::time::Duration,
    ) -> Result<(), Stop>
    where
        R: futures::Stream<Item = Result<RegistrySubscriptionRequest, tonic::Status>> + Unpin,
    {
        use futures::StreamExt;

        match requests.next().await {
            Some(Ok(RegistrySubscriptionRequest {
                frame: Some(registry_subscription_request::Frame::Open(open)),
            })) => self.open(open.last_applied_event_id).await?,
            Some(Ok(_)) => return Err(invalid("the first frame must open the subscription")),
            Some(Err(_)) | None => return Err(Stop::Disconnected),
        }

        let mut heartbeat = tokio::time::interval(heartbeat_interval);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await;
        loop {
            tokio::select! {
                request = requests.next() => match request {
                    Some(Ok(RegistrySubscriptionRequest {
                        frame: Some(registry_subscription_request::Frame::Renew(renew)),
                    })) => self.renew(renew.renewal_id, renew.applied_event_id).await?,
                    Some(Ok(_)) => return Err(invalid("only renewals may follow the open frame")),
                    Some(Err(_)) | None => return Err(Stop::Disconnected),
                },
                event = events.recv() => match event {
                    Ok(event) if event.event_id().0 == self.sent.0 + 1 => {
                        self.forward(&event).await?
                    }
                    Ok(event) if event.event_id() <= self.sent => {}
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => self.catch_up().await?,
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err(Stop::Failed(tonic::Status::unavailable(
                            "the registry change notifier stopped",
                        )));
                    }
                },
                _ = heartbeat.tick() => self.catch_up().await?,
            }
        }
    }

    async fn open(&mut self, last_applied_event_id: Option<u64>) -> Result<(), Stop> {
        let watermark = self.repo.get_watermark().await?;
        match last_applied_event_id {
            Some(applied) if applied <= watermark.committed.0 as u64 => {
                self.sent = ChangeEventId(applied as i64);
                self.catch_up().await
            }
            _ => {
                self.sent = watermark.committed;
                self.send(registry_subscription_response::Frame::ReloadRequired(
                    RegistryReloadRequired {
                        committed_event_id: watermark.committed.0 as u64,
                    },
                ))
                .await?;
                self.heartbeat(watermark).await
            }
        }
    }

    async fn renew(&mut self, renewal_id: u64, applied_event_id: u64) -> Result<(), Stop> {
        if applied_event_id > self.sent.0 as u64 {
            return Err(invalid("the renewal reports an event that was not sent"));
        }
        let watermark = self.watermark().await?;
        if applied_event_id >= watermark.committed.0 as u64 {
            self.send(registry_subscription_response::Frame::LeaseGranted(
                RegistryLeaseGranted {
                    renewal_id,
                    through_event_id: applied_event_id,
                    ttl: Some(self.ttl.try_into().map_err(|_| {
                        Stop::Failed(tonic::Status::internal(
                            "the lease duration is out of range",
                        ))
                    })?),
                },
            ))
            .await
        } else {
            self.catch_up().await
        }
    }

    /// Reads the journal numbers. When the journal moved back behind the sent events, it requires
    /// a reload and ends the stream.
    async fn watermark(&self) -> Result<RegistryChangeWatermark, Stop> {
        let watermark = self.repo.get_watermark().await?;
        if watermark.committed < self.sent {
            tracing::warn!(
                sent_event_id = self.sent.0,
                committed_event_id = watermark.committed.0,
                "Registry change journal moved back behind the sent events, ending the subscription"
            );
            self.send(registry_subscription_response::Frame::ReloadRequired(
                RegistryReloadRequired {
                    committed_event_id: watermark.committed.0 as u64,
                },
            ))
            .await?;
            return Err(Stop::Failed(tonic::Status::aborted(
                "the registry change journal moved back behind the sent events",
            )));
        }
        Ok(watermark)
    }

    /// Sends every committed event after `sent` page by page, or `ReloadRequired` when the
    /// journal lost one, and then a heartbeat. The numbers are read before the events, so the
    /// events cover them.
    async fn catch_up(&mut self) -> Result<(), Stop> {
        let watermark = self.watermark().await?;
        while self.sent < watermark.committed {
            let events = self
                .repo
                .get_events_since(self.sent, EVENTS_PER_PAGE)
                .await?;
            let contiguous = !events.is_empty()
                && events
                    .iter()
                    .zip(self.sent.0 + 1..)
                    .all(|(event, expected)| event.event_id().0 == expected);
            if !contiguous {
                let last = events.last().map_or(self.sent, |event| event.event_id());
                let through = last.max(watermark.committed);
                tracing::info!(
                    sent_event_id = self.sent.0,
                    through_event_id = through.0,
                    "Registry change journal no longer holds every event after the cursor, requiring a reload"
                );
                self.sent = through;
                self.send(registry_subscription_response::Frame::ReloadRequired(
                    RegistryReloadRequired {
                        committed_event_id: through.0 as u64,
                    },
                ))
                .await?;
                break;
            }
            for event in &events {
                self.forward(event).await?;
            }
        }
        self.heartbeat(watermark).await
    }

    async fn heartbeat(&self, watermark: RegistryChangeWatermark) -> Result<(), Stop> {
        self.send(registry_subscription_response::Frame::Heartbeat(
            RegistryChangeHeartbeat {
                committed_event_id: watermark.committed.0 as u64,
                pending_fence_event_id: watermark.pending_fence.0 as u64,
            },
        ))
        .await
    }

    async fn forward(&mut self, event: &RegistryChangeEvent) -> Result<(), Stop> {
        let frame = to_registry_invalidation_event(event).map_err(|error| {
            Stop::Failed(tonic::Status::internal(format!(
                "failed to encode registry event {}: {error}",
                event.event_id().0
            )))
        })?;
        self.sent = event.event_id();
        self.send(registry_subscription_response::Frame::Event(frame))
            .await
    }

    async fn send(&self, frame: registry_subscription_response::Frame) -> Result<(), Stop> {
        self.tx
            .send(Ok(RegistrySubscriptionResponse { frame: Some(frame) }))
            .await
            .map_err(|_| Stop::Disconnected)
    }
}

fn invalid(message: &str) -> Stop {
    Stop::Failed(tonic::Status::invalid_argument(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;
    use uuid::Uuid;

    fn make_deployment_change_event(id: i64) -> RegistryChangeEvent {
        RegistryChangeEvent::DeploymentChanged {
            event_id: ChangeEventId(id),
            environment_id: Uuid::new_v4(),
            deployment_revision_id: id * 10,
            current_deployment_revision_id: id,
        }
    }

    #[test]
    async fn test_broadcast_single_subscriber() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        let notifier = SqliteRegistryChangeNotifier::new(16, repo.clone());
        let mut join_set = tokio::task::JoinSet::new();
        notifier.start_background_tasks(&mut join_set);
        let mut rx = notifier.subscribe();

        let env_id = Uuid::new_v4();
        repo.push(RegistryChangeEvent::DeploymentChanged {
            event_id: ChangeEventId(1),
            environment_id: env_id,
            deployment_revision_id: 42,
            current_deployment_revision_id: 1,
        });
        notifier.signal_new_events_available();

        let event = rx.recv().await.unwrap();
        assert_eq!(event.event_id(), ChangeEventId(1));
        assert!(matches!(
            event,
            RegistryChangeEvent::DeploymentChanged {
                environment_id,
                deployment_revision_id: 42,
                ..
            } if environment_id == env_id
        ));
        join_set.abort_all();
    }

    #[test]
    async fn test_broadcast_multiple_subscribers() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        let notifier = SqliteRegistryChangeNotifier::new(16, repo.clone());
        let mut join_set = tokio::task::JoinSet::new();
        notifier.start_background_tasks(&mut join_set);
        let mut rx1 = notifier.subscribe();
        let mut rx2 = notifier.subscribe();

        let env_id = Uuid::new_v4();
        repo.push(RegistryChangeEvent::DeploymentChanged {
            event_id: ChangeEventId(5),
            environment_id: env_id,
            deployment_revision_id: 99,
            current_deployment_revision_id: 5,
        });
        notifier.signal_new_events_available();

        let e1 = rx1.recv().await.unwrap();
        let e2 = rx2.recv().await.unwrap();

        assert_eq!(e1.event_id(), ChangeEventId(5));
        assert_eq!(e2.event_id(), ChangeEventId(5));
        assert!(matches!(
            e1,
            RegistryChangeEvent::DeploymentChanged {
                environment_id,
                deployment_revision_id: 99,
                ..
            } if environment_id == env_id
        ));
        assert!(matches!(
            e2,
            RegistryChangeEvent::DeploymentChanged {
                environment_id,
                deployment_revision_id: 99,
                ..
            } if environment_id == env_id
        ));
        join_set.abort_all();
    }

    #[test]
    fn test_signal_no_receivers() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        let notifier = SqliteRegistryChangeNotifier::new(16, repo);
        // Should not panic even with no subscribers
        notifier.signal_new_events_available();
    }

    #[test]
    fn test_subscribe_after_signal() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        let notifier = SqliteRegistryChangeNotifier::new(16, repo);

        notifier.signal_new_events_available();

        // Subscribe after the event was sent
        let mut rx = notifier.subscribe();

        // The new subscriber should not see the old event
        assert!(
            matches!(rx.try_recv(), Err(broadcast::error::TryRecvError::Empty)),
            "expected empty channel, but got a message"
        );
    }

    #[test]
    async fn test_catch_up_broadcasts_events_committed_between_reads() {
        let repo = MockRegistryChangeRepo::new();
        for id in 1..=10 {
            repo.push(make_deployment_change_event(id));
        }
        // Events 11 and 12 commit after the first fetch and before the latest id read.
        *repo.commit_before_latest_event_id.lock().unwrap() = vec![
            make_deployment_change_event(11),
            make_deployment_change_event(12),
        ];
        let (sender, mut rx) = broadcast::channel(16);
        let resyncs = watch::channel(0u64).0;
        let mut cursor = ChangeEventId(10);

        catch_up(&repo, &sender, &resyncs, &mut cursor, false)
            .await
            .unwrap();

        let mut delivered = Vec::new();
        while let Ok(event) = rx.try_recv() {
            delivered.push(event.event_id().0);
        }
        assert_eq!(delivered, vec![11, 12]);
        assert_eq!(cursor, ChangeEventId(12));
        assert_eq!(*resyncs.borrow(), 0);
    }

    #[test]
    async fn test_catch_up_skips_to_latest_only_when_events_are_gone() {
        let repo = MockRegistryChangeRepo::new();
        // Retention removed everything after the cursor; 12 is the latest id the journal reports.
        repo.set_latest_event_id_override(ChangeEventId(12));
        let (sender, mut rx) = broadcast::channel(16);
        let resyncs = watch::channel(0u64).0;
        let mut cursor = ChangeEventId(10);

        catch_up(&repo, &sender, &resyncs, &mut cursor, false)
            .await
            .unwrap();

        assert!(rx.try_recv().is_err());
        assert_eq!(cursor, ChangeEventId(12));
        assert_eq!(*resyncs.borrow(), 1);
    }

    // ── Mock repo ──

    struct MockRegistryChangeRepo {
        events: std::sync::Mutex<Vec<RegistryChangeEvent>>,
        latest_event_id_override: std::sync::Mutex<Option<ChangeEventId>>,
        commit_before_latest_event_id: std::sync::Mutex<Vec<RegistryChangeEvent>>,
        block_next_get_events_since: std::sync::Mutex<Option<Arc<BlockingGetEventsSince>>>,
        get_events_since_call_count: std::sync::atomic::AtomicUsize,
        get_events_since_called: tokio::sync::Notify,
        pending_fence: std::sync::Mutex<ChangeEventId>,
    }

    struct BlockingGetEventsSince {
        entered: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
    }

    impl BlockingGetEventsSince {
        fn new() -> Self {
            Self {
                entered: tokio::sync::Semaphore::new(0),
                release: tokio::sync::Semaphore::new(0),
            }
        }

        async fn wait_until_entered(&self) {
            self.entered
                .acquire()
                .await
                .expect("blocking semaphore closed")
                .forget();
        }

        fn unblock(&self) {
            self.release.add_permits(1);
        }
    }

    impl MockRegistryChangeRepo {
        fn new() -> Self {
            Self {
                events: std::sync::Mutex::new(Vec::new()),
                latest_event_id_override: std::sync::Mutex::new(None),
                commit_before_latest_event_id: std::sync::Mutex::new(Vec::new()),
                block_next_get_events_since: std::sync::Mutex::new(None),
                get_events_since_call_count: std::sync::atomic::AtomicUsize::new(0),
                get_events_since_called: tokio::sync::Notify::new(),
                pending_fence: std::sync::Mutex::new(ChangeEventId(0)),
            }
        }

        fn push(&self, event: RegistryChangeEvent) {
            self.events.lock().unwrap().push(event);
        }

        fn set_latest_event_id_override(&self, id: ChangeEventId) {
            *self.latest_event_id_override.lock().unwrap() = Some(id);
        }

        fn block_next_get_events_since(&self) -> Arc<BlockingGetEventsSince> {
            let blocker = Arc::new(BlockingGetEventsSince::new());
            *self.block_next_get_events_since.lock().unwrap() = Some(blocker.clone());
            blocker
        }

        async fn wait_for_get_events_since_calls(&self, target: usize) {
            loop {
                let notified = self.get_events_since_called.notified();
                if self
                    .get_events_since_call_count
                    .load(std::sync::atomic::Ordering::SeqCst)
                    >= target
                {
                    return;
                }
                notified.await;
            }
        }
    }

    #[async_trait::async_trait]
    #[golem_async_trait::region_simple]
    impl RegistryChangeRepo for MockRegistryChangeRepo {
        async fn get_events_since(
            &self,
            last_seen_event_id: ChangeEventId,
            limit: u32,
        ) -> golem_service_base::repo::RepoResult<Vec<RegistryChangeEvent>> {
            self.get_events_since_call_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.get_events_since_called.notify_waiters();

            let blocker = self.block_next_get_events_since.lock().unwrap().take();
            if let Some(blocker) = blocker {
                blocker.entered.add_permits(1);
                blocker
                    .release
                    .acquire()
                    .await
                    .expect("blocking semaphore closed")
                    .forget();
            }

            let events = self.events.lock().unwrap();
            Ok(events
                .iter()
                .filter(|e| e.event_id() > last_seen_event_id)
                .take(limit as usize)
                .cloned()
                .collect())
        }

        async fn get_latest_event_id(
            &self,
        ) -> golem_service_base::repo::RepoResult<Option<ChangeEventId>> {
            let committed =
                std::mem::take(&mut *self.commit_before_latest_event_id.lock().unwrap());
            self.events.lock().unwrap().extend(committed);
            if let Some(id) = *self.latest_event_id_override.lock().unwrap() {
                return Ok(Some(id));
            }
            let events = self.events.lock().unwrap();
            Ok(events.last().map(|e| e.event_id()))
        }

        async fn get_watermark(
            &self,
        ) -> golem_service_base::repo::RepoResult<
            crate::repo::registry_change::RegistryChangeWatermark,
        > {
            let committed = match *self.latest_event_id_override.lock().unwrap() {
                Some(id) => id,
                None => self
                    .events
                    .lock()
                    .unwrap()
                    .last()
                    .map_or(ChangeEventId(0), |event| event.event_id()),
            };
            Ok(crate::repo::registry_change::RegistryChangeWatermark {
                committed,
                pending_fence: *self.pending_fence.lock().unwrap(),
            })
        }

        async fn claim_lease_policy(
            &self,
            lease_duration_ms: i64,
            clock_rate_margin_ms: i64,
        ) -> golem_service_base::repo::RepoResult<(i64, i64)> {
            Ok((lease_duration_ms, clock_rate_margin_ms))
        }

        async fn cleanup_old_events(
            &self,
            _retention_seconds: i64,
        ) -> golem_service_base::repo::RepoResult<u64> {
            Ok(0)
        }
    }

    // ── Subscription server ──

    use golem_api_grpc::proto::golem::registry::v1::{
        RegistryLeaseRenew, RegistrySubscriptionOpen,
    };
    use registry_subscription_response::Frame;
    use tokio_stream::StreamExt;

    const SLOW_HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(3600);

    /// A notifier whose broadcasts the test sends itself.
    struct ManualNotifier(broadcast::Sender<RegistryChangeEvent>);

    impl RegistryChangeNotifier for ManualNotifier {
        fn signal_new_events_available(&self) {}

        fn subscribe(&self) -> broadcast::Receiver<RegistryChangeEvent> {
            self.0.subscribe()
        }
    }

    #[derive(Default)]
    struct CountingNotifier(std::sync::atomic::AtomicUsize);

    impl CountingNotifier {
        fn signals(&self) -> usize {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl RegistryChangeNotifier for CountingNotifier {
        fn signal_new_events_available(&self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        fn subscribe(&self) -> broadcast::Receiver<RegistryChangeEvent> {
            broadcast::channel(1).1
        }
    }

    #[test]
    fn a_removal_signals_at_once_and_returns_after_the_lease_and_the_margin() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(async {
                let notifier = Arc::new(CountingNotifier::default());
                let fence = RegistryChangeFence::new(
                    notifier.clone(),
                    &RegistryLeaseConfig {
                        lease_duration: std::time::Duration::from_secs(5),
                        clock_rate_margin: std::time::Duration::from_millis(100),
                        ..RegistryLeaseConfig::default()
                    },
                );
                let removal = tokio::spawn({
                    let fence = fence.clone();
                    async move {
                        fence
                            .complete_removal(RequiresNotificationSignal::new(true))
                            .await
                    }
                });

                tokio::time::sleep(std::time::Duration::from_millis(5099)).await;
                assert_eq!(notifier.signals(), 1);
                assert!(!removal.is_finished());
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                assert!(removal.await.unwrap());

                assert_eq!(
                    fence.complete_addition(RequiresNotificationSignal::new(7)),
                    7
                );
                assert_eq!(notifier.signals(), 2);
            });
    }

    struct Server {
        requests: mpsc::UnboundedSender<RegistrySubscriptionRequest>,
        frames: tokio_stream::wrappers::ReceiverStream<
            Result<RegistrySubscriptionResponse, tonic::Status>,
        >,
        live: broadcast::Sender<RegistryChangeEvent>,
    }

    impl Server {
        fn start(
            repo: Arc<MockRegistryChangeRepo>,
            heartbeat_interval: std::time::Duration,
            last_applied_event_id: Option<u64>,
        ) -> Self {
            let live = broadcast::channel(16).0;
            let notifier = ManualNotifier(live.clone());
            let (requests, receiver) = mpsc::unbounded_channel();
            let lease = RegistryLeaseConfig {
                heartbeat_interval,
                ..RegistryLeaseConfig::default()
            };
            let frames = serve_registry_subscription(
                repo,
                &notifier,
                &lease,
                tokio_stream::wrappers::UnboundedReceiverStream::new(receiver).map(Ok),
            );
            requests
                .send(RegistrySubscriptionRequest {
                    frame: Some(registry_subscription_request::Frame::Open(
                        RegistrySubscriptionOpen {
                            last_applied_event_id,
                        },
                    )),
                })
                .unwrap();
            Self {
                requests,
                frames,
                live,
            }
        }

        fn renew(&self, renewal_id: u64, applied_event_id: u64) {
            self.requests
                .send(RegistrySubscriptionRequest {
                    frame: Some(registry_subscription_request::Frame::Renew(
                        RegistryLeaseRenew {
                            renewal_id,
                            applied_event_id,
                        },
                    )),
                })
                .unwrap();
        }

        async fn next(&mut self) -> Result<Frame, tonic::Status> {
            tokio::time::timeout(std::time::Duration::from_secs(2), self.frames.next())
                .await
                .expect("timeout")
                .expect("stream ended")
                .map(|response| response.frame.expect("frame"))
        }

        async fn frames(&mut self, count: usize) -> Vec<String> {
            let mut frames = Vec::new();
            for _ in 0..count {
                frames.push(describe(self.next().await.unwrap()));
            }
            frames
        }

        async fn nothing(&mut self) {
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), self.frames.next())
                    .await
                    .is_err()
            );
        }
    }

    fn describe(frame: Frame) -> String {
        match frame {
            Frame::Event(event) => match event.payload {
                Some(Payload::AccountChanged(_)) => format!("account {}", event.event_id),
                _ => format!("event {}", event.event_id),
            },
            Frame::Heartbeat(heartbeat) => format!(
                "heartbeat {} fence {}",
                heartbeat.committed_event_id, heartbeat.pending_fence_event_id
            ),
            Frame::LeaseGranted(granted) => format!(
                "grant {} through {} for {:?}",
                granted.renewal_id,
                granted.through_event_id,
                std::time::Duration::try_from(granted.ttl.unwrap()).unwrap()
            ),
            Frame::ReloadRequired(reload) => format!("reload {}", reload.committed_event_id),
        }
    }

    fn make_account_changed_event(id: i64) -> RegistryChangeEvent {
        RegistryChangeEvent::AccountChanged {
            event_id: ChangeEventId(id),
            account_id: Uuid::new_v4(),
        }
    }

    #[test]
    async fn serve_replays_every_event_after_the_cursor_including_account_changes() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        repo.push(make_deployment_change_event(1));
        repo.push(make_account_changed_event(2));
        repo.push(make_deployment_change_event(3));
        *repo.pending_fence.lock().unwrap() = ChangeEventId(2);

        let mut server = Server::start(repo, SLOW_HEARTBEAT, Some(1));

        assert_eq!(
            server.frames(3).await,
            vec!["account 2", "event 3", "heartbeat 3 fence 2"]
        );
    }

    #[test]
    async fn serve_without_a_cursor_requires_a_reload() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        repo.push(make_deployment_change_event(1));
        repo.push(make_deployment_change_event(2));

        let mut server = Server::start(repo, SLOW_HEARTBEAT, None);

        assert_eq!(
            server.frames(2).await,
            vec!["reload 2", "heartbeat 2 fence 0"]
        );
        server.nothing().await;
    }

    #[test]
    async fn serve_requires_a_reload_for_a_cursor_beyond_the_journal() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        repo.push(make_deployment_change_event(1));
        repo.push(make_deployment_change_event(2));
        let mut server = Server::start(repo.clone(), SLOW_HEARTBEAT, Some(5));

        assert_eq!(
            server.frames(2).await,
            vec!["reload 2", "heartbeat 2 fence 0"]
        );
        server.renew(1, 2);
        assert_eq!(server.frames(1).await, vec!["grant 1 through 2 for 5s"]);

        repo.push(make_deployment_change_event(3));
        server.live.send(make_deployment_change_event(3)).unwrap();
        assert_eq!(server.frames(1).await, vec!["event 3"]);
    }

    #[test]
    async fn serve_requires_a_reload_when_retention_removed_every_event() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        repo.set_latest_event_id_override(ChangeEventId(100));
        *repo.pending_fence.lock().unwrap() = ChangeEventId(90);

        let mut server = Server::start(repo, SLOW_HEARTBEAT, Some(5));

        assert_eq!(
            server.frames(2).await,
            vec!["reload 100", "heartbeat 100 fence 90"]
        );
    }

    #[test]
    async fn serve_requires_a_reload_for_an_interior_gap() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        repo.push(make_deployment_change_event(1));
        repo.push(make_deployment_change_event(2));
        repo.push(make_deployment_change_event(4));

        let mut server = Server::start(repo, SLOW_HEARTBEAT, Some(1));

        assert_eq!(
            server.frames(2).await,
            vec!["reload 4", "heartbeat 4 fence 0"]
        );
    }

    #[test]
    async fn registry_lease_server_rechecks_committed_head() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        repo.push(make_deployment_change_event(1));
        let mut server = Server::start(repo.clone(), SLOW_HEARTBEAT, Some(1));
        assert_eq!(server.frames(1).await, vec!["heartbeat 1 fence 0"]);

        repo.push(make_account_changed_event(2));
        *repo.pending_fence.lock().unwrap() = ChangeEventId(2);
        server.renew(7, 1);

        assert_eq!(
            server.frames(2).await,
            vec!["account 2", "heartbeat 2 fence 2"]
        );
        server.renew(8, 2);
        assert_eq!(server.frames(1).await, vec!["grant 8 through 2 for 5s"]);
    }

    #[test]
    async fn registry_lease_server_reconciles_without_notification() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        repo.push(make_deployment_change_event(1));
        let mut server = Server::start(repo.clone(), std::time::Duration::from_millis(50), Some(1));
        assert_eq!(server.frames(1).await, vec!["heartbeat 1 fence 0"]);

        repo.push(make_account_changed_event(2));
        *repo.pending_fence.lock().unwrap() = ChangeEventId(2);

        assert_eq!(
            server.frames(2).await,
            vec!["account 2", "heartbeat 2 fence 2"]
        );
    }

    #[test]
    async fn serve_forwards_each_live_event_once_in_order() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        for id in 1..=41 {
            repo.push(make_deployment_change_event(id));
        }
        let mut server = Server::start(repo.clone(), SLOW_HEARTBEAT, Some(41));
        assert_eq!(server.frames(1).await, vec!["heartbeat 41 fence 0"]);

        repo.push(make_deployment_change_event(42));
        repo.push(make_deployment_change_event(43));
        for id in [43, 42, 43] {
            server.live.send(make_deployment_change_event(id)).unwrap();
        }

        assert_eq!(
            server.frames(3).await,
            vec!["event 42", "event 43", "heartbeat 43 fence 0"]
        );
        server.nothing().await;
    }

    #[test]
    async fn serve_refuses_a_renewal_beyond_the_sent_events() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        repo.push(make_deployment_change_event(1));
        let mut server = Server::start(repo, SLOW_HEARTBEAT, Some(1));
        server.frames(1).await;

        server.renew(1, 9);

        assert_eq!(
            server.next().await.unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
    }

    #[test]
    async fn serve_replays_a_backlog_longer_than_one_page() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        let last = 2 * i64::from(EVENTS_PER_PAGE) + 500;
        for id in 1..=last {
            repo.push(make_deployment_change_event(id));
        }
        let mut server = Server::start(repo, SLOW_HEARTBEAT, Some(0));

        let expected = (1..=last)
            .map(|id| format!("event {id}"))
            .chain([format!("heartbeat {last} fence 0")])
            .collect::<Vec<_>>();
        assert_eq!(server.frames(expected.len()).await, expected);
        server.nothing().await;
    }

    #[test]
    async fn serve_requires_a_reload_for_a_gap_in_a_later_page() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        let page = i64::from(EVENTS_PER_PAGE);
        let lost = page + 5;
        let last = page + 10;
        for id in (1..=last).filter(|id| *id != lost) {
            repo.push(make_deployment_change_event(id));
        }
        let mut server = Server::start(repo, SLOW_HEARTBEAT, Some(0));

        let expected = (1..=page)
            .map(|id| format!("event {id}"))
            .chain([
                format!("reload {last}"),
                format!("heartbeat {last} fence 0"),
            ])
            .collect::<Vec<_>>();
        assert_eq!(server.frames(expected.len()).await, expected);
    }

    #[test]
    async fn serve_requires_a_reload_when_a_renewal_finds_the_journal_moved_back() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        for id in 1..=3 {
            repo.push(make_deployment_change_event(id));
        }
        let mut server = Server::start(repo.clone(), SLOW_HEARTBEAT, Some(3));
        assert_eq!(server.frames(1).await, vec!["heartbeat 3 fence 0"]);

        repo.set_latest_event_id_override(ChangeEventId(1));
        server.renew(1, 3);

        assert_eq!(server.frames(1).await, vec!["reload 1"]);
        assert_eq!(
            server.next().await.unwrap_err().code(),
            tonic::Code::Aborted
        );
    }

    #[test]
    async fn serve_requires_a_reload_when_a_heartbeat_finds_the_journal_moved_back() {
        let repo = Arc::new(MockRegistryChangeRepo::new());
        for id in 1..=3 {
            repo.push(make_deployment_change_event(id));
        }
        let mut server = Server::start(repo.clone(), std::time::Duration::from_millis(50), Some(3));
        assert_eq!(server.frames(1).await, vec!["heartbeat 3 fence 0"]);

        repo.set_latest_event_id_override(ChangeEventId(1));

        let reload = loop {
            let frame = describe(server.next().await.unwrap());
            if frame != "heartbeat 3 fence 0" {
                break frame;
            }
        };
        assert_eq!(reload, "reload 1");
        assert_eq!(
            server.next().await.unwrap_err().code(),
            tonic::Code::Aborted
        );
    }

    #[test]
    async fn test_lagged_receiver() {
        // Block the first repo fetch so the worker is definitely waiting in the
        // notifier path before we enqueue the burst of events.
        let repo = Arc::new(MockRegistryChangeRepo::new());
        let first_fetch_blocker = repo.block_next_get_events_since();
        let notifier = SqliteRegistryChangeNotifier::new(2, repo.clone());
        let mut join_set = tokio::task::JoinSet::new();
        notifier.start_background_tasks(&mut join_set);
        let mut rx = notifier.subscribe();

        notifier.signal_new_events_available();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            first_fetch_blocker.wait_until_entered(),
        )
        .await
        .expect("worker never entered get_events_since");

        // Queue 3 live events while the worker is blocked. Once released, the worker
        // fetches and broadcasts the whole burst, overflowing the capacity-2 channel.
        for i in 1..=3 {
            repo.push(make_deployment_change_event(i));
            notifier.signal_new_events_available();
        }

        first_fetch_blocker.unblock();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            repo.wait_for_get_events_since_calls(2),
        )
        .await
        .expect("worker did not finish the burst replay");

        assert!(matches!(
            rx.recv().await,
            Err(broadcast::error::RecvError::Lagged(1))
        ));

        let first_surviving_event = rx.recv().await.unwrap();
        let second_surviving_event = rx.recv().await.unwrap();

        assert_eq!(first_surviving_event.event_id(), ChangeEventId(2));
        assert_eq!(second_surviving_event.event_id(), ChangeEventId(3));
        join_set.abort_all();
    }
}

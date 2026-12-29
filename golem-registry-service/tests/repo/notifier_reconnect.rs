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

//! The PostgreSQL notifier and the account tree cache across a lost listener connection, and the
//! removal fence across notifiers.
//!
//! The listener reaches PostgreSQL through a local proxy that the test can cut. Cutting closes
//! the proxied connections cleanly, so the listener sees end of stream and reconnects on its
//! own. The proxy holds the reconnect until the test has committed a change, so the change's
//! notification is lost and no later write notifies again.
//!
//! The journal expiry test empties the journal, so it uses its own schema: other tests share
//! the database but not its tables. Notifications are database-wide, so the listener still
//! receives theirs. The replica fence test uses its own schema too.

use crate::repo::postgres::{PostgresDb, make_pool};
use crate::repo::{Deps, TestDb};
use futures::FutureExt;
use golem_common::base_model::caller::Pair;
use golem_common::base_model::card::v2;
use golem_common::model::account_path::{AccountPath, AccountSegment};
use golem_common::model::agent::RegistryInvalidationEvent;
use golem_common::model::golem_issuer::GolemIssuer;
use golem_registry_service::config::RegistryLeaseConfig;
use golem_registry_service::repo::account_tree::{AccountTreeRepo, DbAccountTreeRepo};
use golem_registry_service::repo::card_store::{CardStoreRepo, DbCardStoreRepo};
use golem_registry_service::repo::model::account_tree::{
    AccountLifecycleState, AccountNodeChange, AccountNodeRecord, AccountTreeRepoError,
    effective_state,
};
use golem_registry_service::repo::model::new_repo_uuid;
use golem_registry_service::repo::registry_change::{
    ChangeEventId, DbRegistryChangeRepo, NewRegistryChangeEvent, RegistryChangeEvent,
    RegistryChangeRepo,
};
use golem_registry_service::services::account_tree_cache::AccountTreeCache;
use golem_registry_service::services::card_store::CardStoreService;
use golem_registry_service::services::registry_change_notifier::{
    PostgresRegistryChangeNotifier, RegistryChangeFence, RegistryChangeNotifier,
    SqliteRegistryChangeNotifier, serve_local_registry_subscription,
};
use golem_service_base::clients::registry::{
    RegistryInvalidationEventSubscriberConfig, RegistryInvalidationHandler,
};
use golem_service_base::clients::registry_subscription::run_registry_subscription;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::{Pool, PoolApi};
use golem_service_base::model::registry_lease::RegistryFreshness;
use golem_service_support::config::DbPostgresConfig;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, broadcast, watch};
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

pub(crate) struct CuttableProxy {
    pub(crate) port: u16,
    hold: watch::Sender<bool>,
    cut: watch::Sender<u64>,
    open: Arc<AtomicUsize>,
    _accept: tokio::task::JoinHandle<()>,
}

impl CuttableProxy {
    pub(crate) async fn start(upstream_port: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (hold, hold_rx) = watch::channel(false);
        let (cut, cut_rx) = watch::channel(0u64);
        let open = Arc::new(AtomicUsize::new(0));
        let accept = tokio::spawn({
            let open = open.clone();
            async move {
                loop {
                    let Ok((mut client, _)) = listener.accept().await else {
                        return;
                    };
                    let mut hold_rx = hold_rx.clone();
                    let mut cut_rx = cut_rx.clone();
                    let open = open.clone();
                    tokio::spawn(async move {
                        // A held connection is accepted but not forwarded until release.
                        let _ = hold_rx.wait_for(|held| !*held).await;
                        let Ok(mut upstream) =
                            TcpStream::connect(("127.0.0.1", upstream_port)).await
                        else {
                            return;
                        };
                        cut_rx.borrow_and_update();
                        open.fetch_add(1, Ordering::SeqCst);
                        tokio::select! {
                            _ = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {}
                            _ = cut_rx.changed() => {}
                        }
                        open.fetch_sub(1, Ordering::SeqCst);
                        // A clean close: the client reads end of stream.
                        let _ = client.shutdown().await;
                    });
                }
            }
        });
        Self {
            port,
            hold,
            cut,
            open,
            _accept: accept,
        }
    }

    fn open_connections(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    /// Closes every forwarded connection and holds new ones until [`Self::release`].
    pub(crate) async fn cut_and_hold(&self) {
        self.hold.send_replace(true);
        self.cut.send_modify(|generation| *generation += 1);
        wait_until(Duration::from_secs(10), || self.open_connections() == 0).await;
    }

    pub(crate) fn release(&self) {
        self.hold.send_replace(false);
    }
}

pub(crate) async fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if condition() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    condition()
}

struct Fixture {
    proxy: CuttableProxy,
    tree: Arc<dyn AccountTreeRepo>,
    journal: Arc<dyn RegistryChangeRepo>,
    cache: Arc<AccountTreeCache>,
    acme: AccountNodeRecord,
    leaf: AccountNodeRecord,
    events: broadcast::Receiver<RegistryChangeEvent>,
    _tasks: tokio::task::JoinSet<Result<(), anyhow::Error>>,
    _invalidation: tokio::task::JoinHandle<()>,
}

fn segment(value: &str) -> AccountSegment {
    AccountSegment::from_str(value).unwrap()
}

async fn root(tree: &Arc<dyn AccountTreeRepo>) -> AccountNodeRecord {
    if let Some(root) = tree.resolve_path(&AccountPath::root()).await.unwrap().pop() {
        return root;
    }
    match tree.create_root(Uuid::new_v4(), None, Uuid::new_v4()).await {
        Ok(root) => root,
        Err(AccountTreeRepoError::RootExists) => tree
            .resolve_path(&AccountPath::root())
            .await
            .unwrap()
            .pop()
            .unwrap(),
        Err(err) => panic!("failed to create root: {err}"),
    }
}

async fn suspend(tree: &Arc<dyn AccountTreeRepo>, node: &AccountNodeRecord) {
    // The returned signal is for the SQLite notifier; PostgreSQL notifies by itself.
    let _ = tree
        .update(
            node.account_id,
            node.current_revision as u64,
            AccountNodeChange {
                segment: None,
                display_name: node.display_name.clone(),
                own_state: AccountLifecycleState::Suspended,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
}

async fn leaf_state(cache: &AccountTreeCache, leaf: Uuid) -> AccountLifecycleState {
    effective_state(&cache.ancestry(leaf).await.unwrap().unwrap())
}

/// Subscribes the cache to the registry through the local subscription server, as the registry
/// does with its own caches.
fn spawn_cache_invalidation(
    cache: Arc<AccountTreeCache>,
    journal: Arc<dyn RegistryChangeRepo>,
    notifier: Arc<PostgresRegistryChangeNotifier>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        cache
            .run_invalidation(
                &RegistryInvalidationEventSubscriberConfig::default(),
                None,
                move |requests| {
                    futures::future::ready(Ok(serve_local_registry_subscription(
                        journal.clone(),
                        notifier.as_ref(),
                        &RegistryLeaseConfig::default(),
                        requests,
                    )))
                },
            )
            .await
    })
}

/// A warm cache behind a notifier whose listener goes through the proxy, with the listener
/// shown to be live.
async fn fixture(config: &DbPostgresConfig, pool: &PostgresPool) -> Fixture {
    let proxy = CuttableProxy::start(config.port).await;
    let mut proxied = config.clone();
    proxied.port = proxy.port;

    let journal: Arc<dyn RegistryChangeRepo> = Arc::new(DbRegistryChangeRepo::new(pool.clone()));
    let notifier = Arc::new(PostgresRegistryChangeNotifier::new(
        4096,
        journal.clone(),
        &proxied,
    ));
    let mut tasks = tokio::task::JoinSet::new();
    notifier.start_background_tasks(&mut tasks);

    let tree: Arc<dyn AccountTreeRepo> = Arc::new(DbAccountTreeRepo::logged(pool.clone()));
    let cache = Arc::new(AccountTreeCache::new(
        tree.clone(),
        64,
        crate::repo::account_tree::LONG_MAX_AGE,
    ));
    let events = notifier.subscribe();
    let invalidation = spawn_cache_invalidation(cache.clone(), journal.clone(), notifier);
    assert!(
        wait_until(Duration::from_secs(10), || cache.freshness().is_current()).await,
        "the cache did not get a lease"
    );

    let root = root(&tree).await;
    let top = segment(&format!("n{}", new_repo_uuid().simple()));
    let acme = tree
        .create_child(Uuid::new_v4(), root.account_id, top, None, Uuid::new_v4())
        .await
        .unwrap();
    let leaf = tree
        .create_child(
            Uuid::new_v4(),
            acme.account_id,
            segment("leaf"),
            None,
            Uuid::new_v4(),
        )
        .await
        .unwrap();
    assert!(wait_until(Duration::from_secs(10), || proxy.open_connections() >= 1).await);

    // A probe change on another node shows that notifications reach the cache.
    let probe = tree
        .create_child(
            Uuid::new_v4(),
            acme.account_id,
            segment("probe"),
            None,
            Uuid::new_v4(),
        )
        .await
        .unwrap();
    cache.ancestry(probe.account_id).await.unwrap().unwrap();
    suspend(&tree, &probe).await;
    let probe_seen = {
        let start = Instant::now();
        loop {
            if leaf_state(&cache, probe.account_id).await == AccountLifecycleState::Suspended {
                break true;
            }
            if start.elapsed() > Duration::from_secs(10) {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    assert!(
        probe_seen,
        "the live notification path did not reach the cache"
    );

    assert!(leaf_state(&cache, leaf.account_id).await == AccountLifecycleState::Active);
    Fixture {
        proxy,
        tree,
        journal,
        cache,
        acme,
        leaf,
        events,
        _tasks: tasks,
        _invalidation: invalidation,
    }
}

async fn becomes_suspended(cache: &AccountTreeCache, leaf: Uuid, timeout: Duration) -> bool {
    let start = Instant::now();
    loop {
        if leaf_state(cache, leaf).await == AccountLifecycleState::Suspended {
            return true;
        }
        if start.elapsed() > timeout {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A change committed while the listener is disconnected reaches the warm cache after the
/// listener reconnects, without any later write.
pub async fn test_notifier_replays_after_listener_reconnect(db: &PostgresDb) {
    let mut fixture = fixture(&db.config, &db.pool).await;
    fixture.proxy.cut_and_hold().await;
    suspend(&fixture.tree, &fixture.acme).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    fixture.proxy.release();

    assert!(
        becomes_suspended(
            &fixture.cache,
            fixture.leaf.account_id,
            Duration::from_secs(10)
        )
        .await,
        "the cache kept the state from before the disconnect"
    );
    // Subscribers other than the cache, such as invalidation streams, receive the lost event.
    let acme = fixture.acme.account_id;
    let delivered = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match fixture.events.recv().await {
                Ok(RegistryChangeEvent::AccountChanged { account_id, .. })
                    if account_id == acme =>
                {
                    break;
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("notifier closed"),
            }
        }
    })
    .await;
    assert!(
        delivered.is_ok(),
        "the notifier did not broadcast the lost event"
    );
}

/// When the change committed during the disconnect is no longer in the journal but a later
/// event is, the notifier cannot replay it and the cache resets instead.
pub async fn test_notifier_resets_cache_after_journal_gap(db: &PostgresDb) {
    let fixture = fixture(&db.config, &db.pool).await;
    fixture.proxy.cut_and_hold().await;
    suspend(&fixture.tree, &fixture.acme).await;
    let lost = fixture
        .journal
        .get_latest_event_id()
        .await
        .unwrap()
        .unwrap();
    record_unrelated_event(db).await;
    db.pool
        .with_rw("notifier_reconnect_test", "purge_event")
        .execute(sqlx::query("DELETE FROM registry_change_events WHERE event_id = $1").bind(lost.0))
        .await
        .unwrap();
    assert!(
        fixture
            .journal
            .get_events_since(ChangeEventId(lost.0 - 1), u32::MAX)
            .await
            .unwrap()
            .iter()
            .all(|event| event.event_id() != lost)
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    fixture.proxy.release();

    assert!(
        becomes_suspended(
            &fixture.cache,
            fixture.leaf.account_id,
            Duration::from_secs(10)
        )
        .await,
        "the cache kept the state from before the disconnect"
    );
}

/// When retention cleanup removed every journal row, including the change committed during the
/// disconnect, the journal can neither replay the change nor show that one was lost. The cache
/// must not keep its state from before the disconnect.
pub async fn test_notifier_resets_cache_after_journal_expiry(db: &PostgresDb) {
    let mut config = db.config.clone();
    config.schema = Some(format!("notifier_{}", Uuid::new_v4().simple()));
    let pool = make_pool(&config).await;
    let fixture = fixture(&config, &pool).await;
    let leaf_path = AccountPath::from_str(&format!("/{}/leaf", fixture.acme.segment)).unwrap();
    assert!(
        effective_state(&fixture.cache.resolve(&leaf_path).await.unwrap().unwrap())
            == AccountLifecycleState::Active
    );

    fixture.proxy.cut_and_hold().await;
    suspend(&fixture.tree, &fixture.acme).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let removed = fixture.journal.cleanup_old_events(0).await.unwrap();
    assert!(removed > 0);
    assert!(
        fixture
            .journal
            .get_latest_event_id()
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        fixture
            .journal
            .get_events_since(ChangeEventId(0), u32::MAX)
            .await
            .unwrap()
            .is_empty()
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    fixture.proxy.release();

    assert!(
        becomes_suspended(
            &fixture.cache,
            fixture.leaf.account_id,
            Duration::from_secs(10)
        )
        .await,
        "the cache kept the state from before the disconnect"
    );
    let by_path = fixture.cache.resolve(&leaf_path).await.unwrap().unwrap();
    assert!(by_path.last().unwrap().account_id == fixture.leaf.account_id);
    assert!(effective_state(&by_path) == AccountLifecycleState::Suspended);
}

/// A subscriber's caches. It records each event that it starts to apply and each event that it
/// applied. While `stalled` is set, it finishes a card installation or tombstone only after a
/// notification of `release`, as a subscriber whose cache update hangs.
#[derive(Default)]
pub(crate) struct RecordingCaches {
    pub(crate) stalled: AtomicBool,
    pub(crate) release: Notify,
    started: Mutex<Vec<RegistryInvalidationEvent>>,
    applied: Mutex<Vec<RegistryInvalidationEvent>>,
}

#[async_trait::async_trait]
impl RegistryInvalidationHandler for RecordingCaches {
    async fn on_event(&self, event: RegistryInvalidationEvent) -> anyhow::Result<()> {
        self.started.lock().unwrap().push(event.clone());
        if self.stalled.load(Ordering::SeqCst) && named_card(&event).is_some() {
            self.release.notified().await;
        }
        self.applied.lock().unwrap().push(event);
        Ok(())
    }

    async fn on_reload(&self, _through_event_id: u64) -> anyhow::Result<()> {
        Ok(())
    }
}

fn named_card(event: &RegistryInvalidationEvent) -> Option<&v2::CardId> {
    match event {
        RegistryInvalidationEvent::WalletCardInstalled { card_id, .. }
        | RegistryInvalidationEvent::CardTombstoned { card_id, .. } => Some(card_id),
        _ => None,
    }
}

fn names_card(event: &RegistryInvalidationEvent, card: &v2::CardId) -> bool {
    named_card(event) == Some(card)
}

impl RecordingCaches {
    pub(crate) fn started_tombstone_of(&self, card: &v2::CardId) -> bool {
        self.started.lock().unwrap().iter().any(|event| {
            matches!(event, RegistryInvalidationEvent::CardTombstoned { .. })
                && names_card(event, card)
        })
    }

    pub(crate) fn started_install_of(&self, card: &v2::CardId) -> bool {
        self.started.lock().unwrap().iter().any(|event| {
            matches!(event, RegistryInvalidationEvent::WalletCardInstalled { .. })
                && names_card(event, card)
        })
    }

    pub(crate) fn applied_install_of(&self, card: &v2::CardId) -> bool {
        self.applied.lock().unwrap().iter().any(|event| {
            matches!(event, RegistryInvalidationEvent::WalletCardInstalled { .. })
                && names_card(event, card)
        })
    }
}

/// A stored card that grants one read.
pub(crate) fn stored_read_card() -> v2::Card {
    v2::Card {
        id: v2::CardId::Stored(Uuid::new_v4()),
        ancestors: Vec::new(),
        grants: vec!["kv(?env) @ * : read : *".parse().unwrap()],
        except: Vec::new(),
        conditions: Vec::new(),
        bounds: Vec::new(),
        token_permission: false,
        confinement: None,
        revoked_at: None,
    }
}

/// One registry replica: its own notifier with its own listener, on the shared database.
fn replica(
    config: &DbPostgresConfig,
    journal: &Arc<dyn RegistryChangeRepo>,
    tasks: &mut tokio::task::JoinSet<anyhow::Result<()>>,
) -> Arc<dyn RegistryChangeNotifier> {
    let notifier = Arc::new(PostgresRegistryChangeNotifier::new(
        4096,
        journal.clone(),
        config,
    ));
    notifier.start_background_tasks(tasks);
    notifier
}

fn spawn_subscriber(
    journal: Arc<dyn RegistryChangeRepo>,
    notifier: Arc<dyn RegistryChangeNotifier>,
    lease: RegistryLeaseConfig,
    caches: Arc<RecordingCaches>,
) -> (Arc<RegistryFreshness>, AbortOnDropHandle<()>) {
    let freshness = Arc::new(RegistryFreshness::new());
    let task = tokio::spawn({
        let freshness = freshness.clone();
        async move {
            run_registry_subscription(
                "removal-fence-test",
                &RegistryInvalidationEventSubscriberConfig::default(),
                None,
                freshness,
                caches,
                move |requests| {
                    futures::future::ready(Ok(serve_local_registry_subscription(
                        journal.clone(),
                        notifier.as_ref(),
                        &lease,
                        requests,
                    )))
                },
            )
            .await
        }
    });
    (freshness, AbortOnDropHandle::new(task))
}

/// One subscriber reads through `writer`, the notifier of the revoking registry, and one through
/// `other`. The revoke returns after the lease period and the margin, without an acknowledgment
/// from any subscriber. When it returns, the subscriber that applied the tombstone holds its
/// lease, and the subscriber that received the tombstone but never finished it holds none.
async fn a_revoke_fences_a_stopped_subscriber(
    journal: Arc<dyn RegistryChangeRepo>,
    cards: Arc<dyn CardStoreRepo>,
    writer: Arc<dyn RegistryChangeNotifier>,
    other: Arc<dyn RegistryChangeNotifier>,
) {
    let lease = RegistryLeaseConfig {
        heartbeat_interval: Duration::from_millis(100),
        lease_duration: Duration::from_millis(1500),
        clock_rate_margin: Duration::from_millis(100),
    };
    let wait = lease.removal_wait();
    let applying = Arc::new(RecordingCaches::default());
    let stopping = Arc::new(RecordingCaches::default());
    let (applying_lease, _applying) = spawn_subscriber(
        journal.clone(),
        writer.clone(),
        lease.clone(),
        applying.clone(),
    );
    let (stopping_lease, _stopping) =
        spawn_subscriber(journal, other, lease.clone(), stopping.clone());
    assert!(
        wait_until(Duration::from_secs(10), || applying_lease.is_current()
            && stopping_lease.is_current())
        .await,
        "both subscribers must get a lease"
    );

    let store = CardStoreService::new(
        cards,
        GolemIssuer::generate(),
        RegistryChangeFence::new(writer, &lease),
    );
    let card = stored_read_card();
    store.store(card.clone()).await.unwrap();
    store
        .install(
            &Pair::new("https://login.acme.example", Uuid::new_v4().to_string()),
            &card.id,
        )
        .await
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || applying
            .applied_install_of(&card.id)
            && stopping.applied_install_of(&card.id))
        .await,
        "both subscribers must apply the installation"
    );

    stopping.stalled.store(true, Ordering::SeqCst);
    let started = Instant::now();
    assert!(store.revoke(&card.id).await.unwrap());
    let elapsed = started.elapsed();
    let leases_at_return = (applying_lease.is_current(), stopping_lease.is_current());

    assert!(elapsed >= wait, "the revoke returned after {elapsed:?}");
    assert!(
        elapsed < wait + Duration::from_secs(5),
        "the revoke waited for the stopped subscriber: {elapsed:?}"
    );
    assert!(applying.started_tombstone_of(&card.id));
    assert!(
        leases_at_return.0,
        "the subscriber that applied the tombstone must keep its lease"
    );
    assert!(
        wait_until(Duration::from_secs(10), || stopping
            .started_tombstone_of(&card.id))
        .await,
        "the other notifier must deliver the tombstone"
    );
    assert!(
        !leases_at_return.1,
        "the subscriber that did not apply the tombstone must not hold a lease"
    );
}

/// Two registry replicas share one PostgreSQL database, and each has its own listener. A revoke
/// on the first replica fences the subscriber of the second replica.
pub async fn test_registry_change_lease_removal_fences_the_subscribers_of_every_replica(
    db: &PostgresDb,
) {
    let mut config = db.config.clone();
    config.schema = Some(format!("fence_{}", Uuid::new_v4().simple()));
    let pool = make_pool(&config).await;
    let journal: Arc<dyn RegistryChangeRepo> = Arc::new(DbRegistryChangeRepo::new(pool.clone()));
    let mut tasks = tokio::task::JoinSet::new();
    let first = replica(&config, &journal, &mut tasks);
    let second = replica(&config, &journal, &mut tasks);
    a_revoke_fences_a_stopped_subscriber(
        journal,
        Arc::new(DbCardStoreRepo::logged(pool)),
        first,
        second,
    )
    .await;
}

/// A single SQLite node, as `golem server` runs it, has one in-process notifier. Its revoke
/// fences a subscriber that stopped applying events.
pub async fn test_registry_change_lease_removal_fences_a_stopped_subscriber_on_one_node(
    deps: &Deps,
) {
    let TestDb::Sqlite(pool) = &deps.test_db else {
        panic!("the single node runs on SQLite");
    };
    let journal: Arc<dyn RegistryChangeRepo> = Arc::new(DbRegistryChangeRepo::new(pool.clone()));
    let notifier = Arc::new(SqliteRegistryChangeNotifier::new(4096, journal.clone()));
    let mut tasks = tokio::task::JoinSet::new();
    notifier.start_background_tasks(&mut tasks);
    a_revoke_fences_a_stopped_subscriber(
        journal,
        Arc::new(DbCardStoreRepo::logged(pool.clone())),
        notifier.clone(),
        notifier,
    )
    .await;
}

async fn record_unrelated_event(db: &PostgresDb) {
    db.pool
        .with_tx_err("notifier_reconnect_test", "record_event", |tx| {
            async move {
                DbRegistryChangeRepo::<PostgresPool>::create_change_event_in_tx(
                    tx,
                    &NewRegistryChangeEvent::account_tokens_invalidated(Uuid::new_v4()),
                )
                .await
            }
            .boxed()
        })
        .await
        .unwrap();
}

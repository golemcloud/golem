use super::*;
use anyhow::Context as _;
use anyhow::ensure;
use golem_common::model::agent::{AgentMode, InvocationFreshnessDisposition};
use golem_common::model::oplog::{AgentError, OplogEntry};
use golem_test_framework::dsl::{GATE_TIMEOUT, spin_until, within};
use golem_worker_executor::services::golem_config::GolemConfig;
use golem_worker_executor::services::oplog::TEST_READ;
use golem_worker_executor::services::resource_limits::ResourceUsageFlusher;
use golem_worker_executor::services::{HasOplog, HasOplogService, UsesAllDeps};
use golem_worker_executor::worker::{CreateIntent, NewOwner, Worker};
use golem_worker_executor::workerctx::default::Context as WorkerContext;
use golem_worker_executor_test_utils::start_with_resource_limits_and_overrides;
use std::collections::BTreeMap;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::sync::watch;
use tokio_util::sync::DropGuard;

pub(super) trait ResourceEntryObservations {
    fn monthly_capacity_is_exhausted_for_test(
        &self,
        mode: golem_common::model::agent::AgentMode,
    ) -> bool;
    fn prepaid_fuel_is_exhausted(
        &self,
        mode: golem_common::model::agent::AgentMode,
        generation: Option<u64>,
    ) -> bool;
}

impl ResourceEntryObservations
    for golem_worker_executor::services::resource_limits::AtomicResourceEntry
{
    fn monthly_capacity_is_exhausted_for_test(
        &self,
        mode: golem_common::model::agent::AgentMode,
    ) -> bool {
        self.with_monthly_capacity(mode, None, |capacity| capacity.exhaustion.is_some())
    }

    fn prepaid_fuel_is_exhausted(
        &self,
        mode: golem_common::model::agent::AgentMode,
        generation: Option<u64>,
    ) -> bool {
        self.with_monthly_capacity(mode, generation, |capacity| capacity.exhaustion == Some(golem_worker_executor::services::resource_limits::MonthlyResourceExhaustion::Compute))
    }
}

#[derive(Debug)]
pub(super) struct ObservedUsageFlusher {
    pub(super) owner: std::sync::Weak<Worker<WorkerContext>>,
    pub(super) send: tokio::sync::mpsc::UnboundedSender<u64>,
}

impl ResourceUsageFlusher for ObservedUsageFlusher {
    fn flush_usage(&self) {
        if let Some(owner) = self.owner.upgrade() {
            let revision = owner
                .owner_runtime_resources()
                .with_monthly_capacity(owner.agent_mode(), |capacity| capacity.policy_revision);
            let _ = self.send.send(revision);
        }
    }
}

// Observe the ordinary execution-status receipt while the test holds real provider or oplog
// work. There is no separate publication transaction or private receipt in Worker.
pub(super) async fn published_interrupt_receipt<
    Ctx: golem_worker_executor::workerctx::WorkerCtx,
>(
    worker: &golem_worker_executor::worker::Worker<Ctx>,
) -> anyhow::Result<tokio::sync::broadcast::Receiver<()>> {
    let kind = within(
        GATE_TIMEOUT,
        "the published interrupt",
        worker.await_interrupt_for_test(),
    )
    .await?;
    let resources = worker.owner_runtime_resources();
    let status = resources.execution_status();
    let status = status.read().unwrap();
    match &*status {
        golem_worker_executor::model::ExecutionStatus::Interrupting {
            interrupt_kind,
            await_interruption,
            ..
        } if *interrupt_kind == kind => Ok(await_interruption.subscribe()),
        status => {
            anyhow::bail!("interruption receipt is not pending while test work is held: {status:?}")
        }
    }
}

/// The ID of the agent that the test DSL's invocation of `method` on `name` under `key` reaches:
/// the keyed agent of `name` when `durable`, otherwise the instance of that ephemeral invocation.
pub(super) fn invocation_agent_id(
    executor: &TestWorkerExecutor,
    environment_id: golem_common::model::environment::EnvironmentId,
    name: &golem_common::model::agent::ParsedAgentKey,
    durable: bool,
    key: &IdempotencyKey,
    method: &str,
) -> AgentId {
    if durable {
        crate::agent::keyed_agent_id(environment_id, name).agent_id
    } else {
        crate::agent::ephemeral_agent_id(executor, environment_id, name, key, method).agent_id
    }
}

/// Explicitly prepares the agent targeted by the test DSL's invocation of `method` under `key`:
/// the keyed agent of `name` when durable, otherwise the instance without a key whose ID derives
/// from the invocation's owner key. This setup does not submit method arguments.
pub(super) fn invocation_create_intent(
    executor: &TestWorkerExecutor,
    component_id: golem_common::model::component::ComponentId,
    name: &golem_common::model::agent::ParsedAgentKey,
    durable: bool,
    key: &IdempotencyKey,
    method: &str,
) -> CreateIntent {
    if durable {
        CreateIntent::Create {
            ancestors: Default::default(),
            parent_invocation: None,
            owner: NewOwner::keyed(component_id, name.clone()),
            idempotency_key: None,
            exclusive: false,
        }
    } else {
        CreateIntent::Create {
            ancestors: Default::default(),
            parent_invocation: None,
            owner: NewOwner::unkeyed(component_id, name.clone()),
            exclusive: false,
            idempotency_key: Some(
                golem_common::model::InvocationRequestKey::external(
                    executor.idempotency_scope(),
                    Some(key),
                )
                .owner_key(method),
            ),
        }
    }
}

pub(super) const FUEL_BUDGET: u64 = 1_000_000_000;

pub(super) fn managed_filesystem_config(
    metering: ResourceUsageMeteringConfig,
) -> anyhow::Result<Option<golem_worker_executor::services::golem_config::FilesystemStorageMode>> {
    if !metering.filesystem {
        return Ok(None);
    }
    platform::managed_filesystem_config()
}

#[cfg(target_os = "linux")]
mod platform {
    use golem_worker_executor::services::golem_config::FilesystemStorageMode;

    pub(super) fn managed_filesystem_config() -> anyhow::Result<Option<FilesystemStorageMode>> {
        let root = std::env::var_os("GOLEM_MANAGED_XFS_TEST_ROOT")
            .map(std::path::PathBuf::from)
            .ok_or_else(|| {
                anyhow::anyhow!("GOLEM_MANAGED_XFS_TEST_ROOT must name the mounted XFS test root")
            })?;
        let socket = golem_xfs_quotad::start_in_process(&root)?;
        Ok(Some(FilesystemStorageMode::ManagedXfs {
            root: root.into_boxed_path(),
            xfs_quotad_socket: socket.into_boxed_path(),
        }))
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    pub(super) fn managed_filesystem_config()
    -> anyhow::Result<Option<golem_worker_executor::services::golem_config::FilesystemStorageMode>>
    {
        anyhow::bail!("ManagedXfs storage metering requires Linux")
    }
}

fn managed_runtime_path(owned: &OwnedAgentId) -> anyhow::Result<std::path::PathBuf> {
    let root = std::env::var_os("GOLEM_MANAGED_XFS_TEST_ROOT")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("GOLEM_MANAGED_XFS_TEST_ROOT is not set"))?;
    Ok(root
        .join(owned.environment_id.to_string())
        .join(format!("{:08x}", owned.agent_id.type_tag()))
        .join(golem_service_base::storage::blob::agent_path_segment(
            &owned.agent_id,
        )))
}

// Write through the installed project quota, without a guest checkpoint that could trigger
// quota enforcement itself. The ordinary allocation sampler must stop the pending native wait.
pub(super) async fn allocate_storage(owned: &OwnedAgentId) -> anyhow::Result<()> {
    let path = managed_runtime_path(owned)?.join("metered-allocation");
    let mut file = tokio::fs::File::create(path).await?;
    file.write_all(&vec![0x5a; 1024 * 1024]).await?;
    file.sync_all().await?;
    Ok(())
}

// Positive whole units at this healthy revision prove allocation billing while native work
// remains pending, not usage at the later exhausted revision: immediate close can add zero there.
pub(super) async fn allocate_storage_with_billing_refresh(
    owned: &OwnedAgentId,
    limits: &Arc<ResourceLimitsGrpc>,
    registry: &MutableResourceLimitsRegistry,
    policy: &MonthlyResourcePolicy,
    durable: bool,
) -> anyhow::Result<()> {
    allocate_storage(owned).await?;
    registry.set_policy(policy.clone());
    let revision = registry.current_limits().monthly_policy_revision;
    spin_until(
        STORAGE_SETTLEMENT_TIMEOUT,
        "positive managed XFS usage under the refreshed live policy",
        || async {
            limits.run_batch_for_test().await;
            let billed = registry.applied_updates().iter().any(|update| {
                update.monthly_policy_revision == revision
                    && update.period == policy.period
                    && if durable {
                        update.durable_storage_byte_seconds_delta > 0
                    } else {
                        update.ephemeral_storage_byte_seconds_delta > 0
                    }
            });
            Ok(if billed {
                Ok(())
            } else {
                Err("no positive usage yet".to_string())
            })
        },
    )
    .await
}

// Revision changes queue whole and fractional settlements separately. Deliver those old
// batches before taking the baseline for subsequent no-post-close-accrual assertions.
pub(super) async fn flush_stopped_usage(
    limits: &Arc<ResourceLimitsGrpc>,
    registry: &MutableResourceLimitsRegistry,
    resource: Resource,
) -> anyhow::Result<()> {
    if resource != Resource::Storage {
        limits.run_batch_for_test().await;
        return Ok(());
    }
    let revision = registry.current_limits().monthly_policy_revision;
    let delivered = registry.applied_updates().len();
    spin_until(
        STORAGE_SETTLEMENT_TIMEOUT,
        "delivery of stopped window settlements through the current policy revision",
        || async {
            limits.run_batch_for_test().await;
            let settled = registry.applied_updates()[delivered..]
                .iter()
                .any(|update| update.monthly_policy_revision == revision);
            Ok(if settled {
                Ok(())
            } else {
                Err("no settlement at the current revision yet".to_string())
            })
        },
    )
    .await
}

pub(super) fn assert_storage_deleted(owned: &OwnedAgentId) -> anyhow::Result<()> {
    let metadata = std::fs::symlink_metadata(managed_runtime_path(owned)?);
    ensure!(
        matches!(&metadata, Err(error) if error.kind() == std::io::ErrorKind::NotFound),
        "storage generation was not deleted: {metadata:?}"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Resource {
    Memory,
    Compute,
    Storage,
}

impl Resource {
    pub(super) fn metering(self) -> ResourceUsageMeteringConfig {
        ResourceUsageMeteringConfig {
            compute: self == Self::Compute,
            memory: self == Self::Memory,
            filesystem: self == Self::Storage,
        }
    }

    pub(super) fn policy(self) -> MonthlyResourcePolicy {
        MonthlyResourcePolicy {
            period: AccountUsagePeriod::current(),
            mode: MonthlyUsageMode::HardLimit,
            available_fuel: if self == Self::Compute {
                FUEL_BUDGET
            } else {
                0
            },
            available_memory_gb_seconds: if self == Self::Memory { u64::MAX } else { 0 },
            available_memory_byte_nanoseconds_remainder: 0,
            available_durable_storage_byte_seconds: u64::MAX,
            available_durable_storage_byte_nanoseconds_remainder: 0,
            available_ephemeral_storage_byte_seconds: u64::MAX,
            available_ephemeral_storage_byte_nanoseconds_remainder: 0,
        }
    }

    pub(super) fn reason(self, durable: bool) -> &'static str {
        match self {
            Self::Memory => "monthly memory exhausted",
            Self::Compute => "monthly compute exhausted",
            Self::Storage if durable => "monthly durable storage exhausted",
            Self::Storage => "monthly ephemeral storage exhausted",
        }
    }
}

pub(super) fn check_accounting(
    updates: &[ResourceUsageUpdate],
    resource: Resource,
    durable: bool,
    revision: u64,
    period: AccountUsagePeriod,
) -> anyhow::Result<()> {
    match resource {
        Resource::Memory => ensure!(updates.iter().any(|u| u.monthly_policy_revision == revision
            && u.period == period
            && (u.memory_gb_seconds_delta > 0 || u.memory_byte_nanoseconds_remainder > 0))),
        Resource::Compute => {
            let fuel: i128 = updates.iter().map(|u| i128::from(u.fuel_delta)).sum();
            ensure!(
                fuel > 0 && fuel < i128::from(FUEL_BUDGET),
                "unused prepaid fuel must be refunded: {fuel}"
            );
        }
        Resource::Storage => ensure!(
            updates.iter().any(|u| u.monthly_policy_revision == revision
                && u.period == period
                && if durable {
                    u.durable_storage_byte_seconds_delta > 0
                } else {
                    u.ephemeral_storage_byte_seconds_delta > 0
                }),
            "missing storage usage for policy {revision} in {period}: {updates:?}"
        ),
    }
    for update in updates {
        if resource != Resource::Compute {
            ensure!(update.fuel_delta == 0);
        }
        if resource != Resource::Memory {
            ensure!(
                update.memory_gb_seconds_delta == 0
                    && update.memory_byte_nanoseconds_remainder == 0
            );
        }
        if resource != Resource::Storage || !durable {
            ensure!(
                update.durable_storage_byte_seconds_delta == 0
                    && update.durable_storage_byte_nanoseconds_remainder == 0
            );
        }
        if resource != Resource::Storage || durable {
            ensure!(
                update.ephemeral_storage_byte_seconds_delta == 0
                    && update.ephemeral_storage_byte_nanoseconds_remainder == 0
            );
        }
    }
    Ok(())
}

pub(super) fn available_quota_policy() -> MonthlyResourcePolicy {
    MonthlyResourcePolicy {
        period: AccountUsagePeriod::current(),
        mode: MonthlyUsageMode::HardLimit,
        available_fuel: u64::MAX,
        available_memory_gb_seconds: u64::MAX,
        available_memory_byte_nanoseconds_remainder: 0,
        available_durable_storage_byte_seconds: u64::MAX,
        available_durable_storage_byte_nanoseconds_remainder: 0,
        available_ephemeral_storage_byte_seconds: u64::MAX,
        available_ephemeral_storage_byte_nanoseconds_remainder: 0,
    }
}

/// The batch interval that makes `ResourceLimitsGrpc` controlled: batches run only when a test
/// calls `run_batch_for_test` or `release_registry_reply`.
pub(super) const UNBOUNDED_BATCH_INTERVAL: Duration = Duration::from_secs(3600);
/// How long a check that something must not happen watches: no reconnect, no read.
pub(super) const QUIET_WINDOW: Duration = Duration::from_millis(100);
/// The pause before the last usage batch, so the closed window's last settlement is queued.
pub(super) const ACCRUAL_SETTLE: Duration = Duration::from_millis(150);
/// How long a test runs usage batches until the managed XFS settlements arrive.
pub(super) const STORAGE_SETTLEMENT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a test waits for a pool slot or a holder's release.
pub(super) const POOL_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a test waits for a host call to open, when it needs a connection first.
pub(super) const OPEN_CALL_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a storage stop takes: the monthly monitor checks storage every 30 seconds.
pub(super) const STORAGE_SIGNAL_TIMEOUT: Duration = Duration::from_secs(45);
/// The storage stop bound of the files that wait on the monitor's own cadence.
pub(super) const STORAGE_MONITOR_TIMEOUT: Duration = Duration::from_secs(40);
/// How long a test waits for the first managed XFS usage flush.
#[cfg(target_os = "linux")]
pub(super) const STORAGE_FLUSH_TIMEOUT: Duration = Duration::from_secs(35);

type Configure = Arc<dyn Fn(&mut GolemConfig) + Send + Sync>;

/// How a quota test starts its executor and its periodic resource limits.
pub(super) struct QuotaSetup {
    resource: Resource,
    metering: ResourceUsageMeteringConfig,
    managed_filesystem: bool,
    lend_fuel: bool,
    policy: MonthlyResourcePolicy,
    batch_interval: Duration,
    configure: Option<Configure>,
    overrides: Option<TestExecutorOverrides>,
}

impl QuotaSetup {
    /// Meters `resource`, uses the managed filesystem when the resource meters it, and lends
    /// the Store `FUEL_BUDGET`.
    pub(super) fn managed(resource: Resource) -> Self {
        Self {
            managed_filesystem: true,
            lend_fuel: true,
            ..Self::metering_only(resource)
        }
    }

    /// Meters `resource` and sets nothing else in the executor configuration.
    pub(super) fn metering_only(resource: Resource) -> Self {
        Self::metering(resource, resource.metering())
    }

    /// As `metering_only`, with an explicit metering configuration.
    pub(super) fn metering(resource: Resource, metering: ResourceUsageMeteringConfig) -> Self {
        Self {
            resource,
            metering,
            managed_filesystem: false,
            lend_fuel: false,
            policy: resource.policy(),
            batch_interval: UNBOUNDED_BATCH_INTERVAL,
            configure: None,
            overrides: None,
        }
    }

    /// Uses the managed filesystem when the metering meters the filesystem, without lending
    /// the Store fuel.
    #[cfg(target_os = "linux")]
    pub(super) fn managed_filesystem(mut self) -> Self {
        self.managed_filesystem = true;
        self
    }

    pub(super) fn policy(mut self, policy: MonthlyResourcePolicy) -> Self {
        self.policy = policy;
        self
    }

    pub(super) fn batch_interval(mut self, interval: Duration) -> Self {
        self.batch_interval = interval;
        self
    }

    /// Sets the executor configuration values beyond the metering.
    pub(super) fn configure(
        mut self,
        configure: impl Fn(&mut GolemConfig) + Send + Sync + 'static,
    ) -> Self {
        self.configure = Some(Arc::new(configure));
        self
    }

    /// Starts with `start_with_resource_limits_and_overrides` and these overrides. The metering
    /// and `configure` go into `overrides.configure`.
    pub(super) fn overrides(mut self, overrides: TestExecutorOverrides) -> Self {
        self.overrides = Some(overrides);
        self
    }

    pub(super) async fn start(
        self,
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
    ) -> anyhow::Result<QuotaHarness> {
        let registry = Arc::new(MutableResourceLimitsRegistry::new(self.policy.clone()));
        let shutdown = CancellationToken::new();
        let shutdown_guard = shutdown.clone().drop_guard();
        let limits = ResourceLimitsGrpc::new(
            registry.clone(),
            self.batch_interval,
            Duration::ZERO,
            self.metering,
            shutdown.clone(),
        );
        let context = TestContext::new(last_unique_id);
        let filesystem = if self.managed_filesystem {
            managed_filesystem_config(self.metering)?
        } else {
            None
        };
        let metering = self.metering;
        let lend_fuel = self.lend_fuel;
        let extra = self.configure;
        let configure: Configure = Arc::new(move |config| {
            if let Some(extra) = &extra {
                extra(config);
            }
            config.resource_usage_metering = metering;
            if let Some(filesystem) = &filesystem {
                config.filesystem_storage.mode = filesystem.clone();
            }
            if lend_fuel {
                config.limits.fuel_to_borrow = FUEL_BUDGET;
            }
        });
        let executor = match self.overrides {
            Some(overrides) => {
                start_with_resource_limits_and_overrides(
                    deps,
                    &context,
                    limits.clone(),
                    TestExecutorOverrides {
                        configure: Some(configure),
                        ..overrides
                    },
                )
                .await?
            }
            None => {
                start_with_resource_limits_and_configure(deps, &context, limits.clone(), configure)
                    .await?
            }
        };
        Ok(QuotaHarness {
            context,
            registry,
            limits,
            executor,
            policy: self.policy,
            resource: self.resource,
            shutdown,
            _shutdown: shutdown_guard,
        })
    }
}

/// The executor of a quota test with its registry and periodic resource limits. The executor
/// drops before the shutdown guard cancels the limits service.
pub(super) struct QuotaHarness {
    pub(super) context: TestContext,
    pub(super) registry: Arc<MutableResourceLimitsRegistry>,
    pub(super) limits: Arc<ResourceLimitsGrpc>,
    pub(super) executor: TestWorkerExecutor,
    /// The policy the registry started with.
    pub(super) policy: MonthlyResourcePolicy,
    pub(super) resource: Resource,
    shutdown: CancellationToken,
    _shutdown: DropGuard,
}

impl QuotaHarness {
    pub(super) async fn store(
        &self,
        component: &PrecompiledComponent,
    ) -> anyhow::Result<ComponentDto> {
        self.executor
            .component_dep(&self.context.default_environment_id, component)
            .store()
            .await
    }

    /// Starts `key` and waits for its constructor invocation; returns its loaded worker.
    pub(super) async fn seed_agent(
        &self,
        component: &ComponentDto,
        key: ParsedAgentKey,
    ) -> anyhow::Result<Arc<Worker<WorkerContext>>> {
        let seed_id = self.executor.start_agent(&component.id, key).await?;
        let seed = self
            .executor
            .production_active_agent(&seed_id)
            .await
            .context("the seed agent is active")?
            .primary();
        wait_for_invocation_pair(&self.executor, &seed_id.agent_id, OplogIndex::INITIAL).await?;
        Ok(seed)
    }

    /// `seed_agent`, then stops the seed when idle. With compute metering, one batch refunds
    /// the seed Store's fuel before a target borrows the account budget.
    pub(super) async fn idle_seed(
        &self,
        component: &ComponentDto,
        key: ParsedAgentKey,
    ) -> anyhow::Result<Arc<Worker<WorkerContext>>> {
        let seed = self.seed_agent(component, key).await?;
        stop_when_idle(&seed, "seed idle teardown").await?;
        if self.resource == Resource::Compute {
            self.limits.run_batch_for_test().await;
        }
        Ok(seed)
    }

    /// The suspended worker that the test DSL's invocation of `method` on `name` under `key`
    /// reaches, created through `seed`'s services.
    pub(super) async fn suspended_target(
        &self,
        seed: &Worker<WorkerContext>,
        component: &ComponentDto,
        name: &ParsedAgentKey,
        durable: bool,
        key: &IdempotencyKey,
        method: &str,
    ) -> anyhow::Result<QuotaTarget> {
        let id = invocation_agent_id(
            &self.executor,
            component.environment_id,
            name,
            durable,
            key,
            method,
        );
        let owned = OwnedAgentId::new(self.context.default_environment_id, &id);
        let intent =
            invocation_create_intent(&self.executor, component.id, name, durable, key, method);
        let mode = if durable {
            AgentMode::Durable
        } else {
            AgentMode::Ephemeral
        };
        self.suspended_target_with(seed, owned, mode, intent).await
    }

    /// As `suspended_target`, with an explicit create intent.
    pub(super) async fn suspended_target_with(
        &self,
        seed: &Worker<WorkerContext>,
        owned: OwnedAgentId,
        mode: AgentMode,
        intent: CreateIntent,
    ) -> anyhow::Result<QuotaTarget> {
        let worker = Worker::get_or_create_suspended_with_freshness(
            seed.all(),
            &owned,
            None,
            vec![],
            None,
            None,
            &InvocationContextStack::fresh(),
            callers::anonymous(),
            InvocationFreshnessDisposition::MayExist,
            intent,
        )
        .await?;
        Ok(QuotaTarget {
            id: owned.agent_id,
            owned,
            mode,
            worker,
        })
    }

    /// Observes the target's usage flushes and, except for memory, the account's capacity
    /// updates. Register it before the invocation starts.
    pub(super) async fn observe_usage(&self, target: &QuotaTarget) -> anyhow::Result<UsageFlushes> {
        let (send, flushes) = unbounded_channel();
        let source = (self.resource != Resource::Memory).then(|| {
            let source: Arc<dyn ResourceUsageFlusher> = Arc::new(ObservedUsageFlusher {
                owner: Arc::downgrade(&target.worker),
                send,
            });
            target
                .worker
                .owner_runtime_resources()
                .register_resource_usage_flusher(Arc::downgrade(&source));
            source
        });
        let capacity_updates = if self.resource != Resource::Memory {
            let mut updates = self
                .limits
                .subscribe_capacity_updates_for_test(self.context.account_id)
                .await?;
            updates.borrow_and_update();
            Some(updates)
        } else {
            None
        };
        Ok(UsageFlushes {
            flushes,
            capacity_updates,
            _source: source,
        })
    }

    /// The start policy with the quota of the harness's resource used up: memory or fuel at
    /// zero. Storage has no policy change here.
    pub(super) fn exhausted_policy(&self, from: &MonthlyResourcePolicy) -> MonthlyResourcePolicy {
        let mut exhausted = from.clone();
        if self.resource == Resource::Memory {
            exhausted.available_memory_gb_seconds = 0;
        } else {
            exhausted.available_fuel = 0;
        }
        exhausted
    }

    /// Sets `exhausted_policy` of the start policy and waits until the limits service applied
    /// it; returns the refresh task, which the test awaits after the stop.
    pub(super) async fn exhaust(&self) -> anyhow::Result<JoinHandle<()>> {
        self.set_policy(self.exhausted_policy(&self.policy)).await
    }

    /// Sets `policy` and waits until the limits service applied it.
    pub(super) async fn set_policy(
        &self,
        policy: MonthlyResourcePolicy,
    ) -> anyhow::Result<JoinHandle<()>> {
        self.registry.set_policy(policy);
        applied_refresh(&self.limits, &self.registry, self.context.account_id).await
    }

    /// Sets `grant`, waits for the refresh to finish, and resumes `owned`.
    pub(super) async fn grant_and_resume(
        &self,
        grant: MonthlyResourcePolicy,
        owned: &OwnedAgentId,
    ) -> anyhow::Result<()> {
        self.set_policy(grant).await?.await?;
        self.executor.resume(owned, false).await
    }

    /// Stops the periodic resource limits now, while the executor still runs. Without this call
    /// they stop when the harness drops, after the executor.
    pub(super) fn shutdown(&self) {
        self.shutdown.cancel();
    }

    /// How long a quota stop of this resource takes to signal: storage waits for the
    /// monitor's cadence.
    pub(super) fn signal_timeout(&self) -> Duration {
        if self.resource == Resource::Storage {
            STORAGE_SIGNAL_TIMEOUT
        } else {
            GATE_TIMEOUT
        }
    }
}

/// Spins until `worker` stops when idle, for at most `GATE_TIMEOUT`.
pub(super) async fn stop_when_idle(
    worker: &Worker<WorkerContext>,
    what: &str,
) -> anyhow::Result<()> {
    spin_until(GATE_TIMEOUT, what, move || async move {
        Ok(if worker.stop_if_idle().await {
            Ok(())
        } else {
            Err("not idle yet".to_string())
        })
    })
    .await
}

/// Spins until `worker` is no longer loaded, for at most `GATE_TIMEOUT`.
pub(super) async fn wait_unloaded(
    worker: &Worker<WorkerContext>,
    what: &str,
) -> anyhow::Result<()> {
    spin_until(GATE_TIMEOUT, what, move || async move {
        Ok(if worker.is_loaded().await {
            Err("still loaded".to_string())
        } else {
            Ok(())
        })
    })
    .await
}

/// Joins the accepted stops of `worker` and its retained cleanup, each within `GATE_TIMEOUT`.
pub(super) async fn settle_stops<Ctx: golem_worker_executor::workerctx::WorkerCtx>(
    worker: &Worker<Ctx>,
) -> anyhow::Result<()> {
    within(
        GATE_TIMEOUT,
        "accepted stops",
        worker.join_accepted_stops_for_test(),
    )
    .await??;
    within(
        GATE_TIMEOUT,
        "retained cleanup",
        worker.retained_cleanup_for_test(),
    )
    .await??;
    Ok(())
}

/// The worker a quota test stops, with its IDs.
pub(super) struct QuotaTarget {
    pub(super) worker: Arc<Worker<WorkerContext>>,
    pub(super) owned: OwnedAgentId,
    pub(super) id: AgentId,
    pub(super) mode: AgentMode,
}

impl QuotaTarget {
    pub(super) fn durable(&self) -> bool {
        self.mode == AgentMode::Durable
    }

    pub(super) async fn wait_unloaded(&self, what: &str) -> anyhow::Result<()> {
        wait_unloaded(&self.worker, what).await
    }

    pub(super) async fn settle_stops(&self) -> anyhow::Result<()> {
        settle_stops(&self.worker).await
    }

    /// The committed oplog in storage, read through the oplog service.
    pub(super) async fn stored_oplog(&self) -> anyhow::Result<BTreeMap<OplogIndex, OplogEntry>> {
        let oplog = self.worker.all().oplog_service();
        let last = oplog.get_last_index(&self.owned, self.mode).await?;
        Ok(oplog
            .read_exact(
                TEST_READ,
                &self.owned,
                self.mode,
                OplogIndex::INITIAL,
                last.as_u64(),
            )
            .await?)
    }

    /// The worker's oplog up to its current index, buffered entries included.
    pub(super) async fn raw_history(&self) -> anyhow::Result<RawHistory> {
        raw_history(&self.worker).await
    }

    /// The first part of `abandon`: interrupts the target and joins its stops, each bounded by
    /// `GATE_TIMEOUT` with its result ignored.
    pub(super) async fn stop_after_failure(&self, executor: &TestWorkerExecutor) {
        let _ = tokio::time::timeout(GATE_TIMEOUT, executor.interrupt(&self.owned)).await;
        let _ =
            tokio::time::timeout(GATE_TIMEOUT, self.worker.join_accepted_stops_for_test()).await;
        let _ = tokio::time::timeout(GATE_TIMEOUT, self.worker.retained_cleanup_for_test()).await;
    }

    /// The cleanup after a failed phase: interrupts the target, joins its stops and waits for
    /// the invocation. Each wait is bounded by `GATE_TIMEOUT` and its result is ignored; the
    /// bound is a fixture limit, never evidence that the interruption succeeded.
    pub(super) async fn abandon<T>(
        &self,
        executor: &TestWorkerExecutor,
        invocation: &mut JoinHandle<T>,
    ) {
        self.stop_after_failure(executor).await;
        if !invocation.is_finished() {
            let _ = tokio::time::timeout(GATE_TIMEOUT, invocation).await;
        }
    }
}

/// Aborts `invocation` when it is still running after the cleanup, and waits for it at most
/// `GATE_TIMEOUT`.
pub(super) async fn abort_unfinished<T>(invocation: &mut JoinHandle<T>) {
    if !invocation.is_finished() {
        invocation.abort();
        let _ = tokio::time::timeout(GATE_TIMEOUT, invocation).await;
    }
}

/// Reads `worker`'s oplog up to its current index.
pub(super) async fn raw_history<Ctx: golem_worker_executor::workerctx::WorkerCtx>(
    worker: &Worker<Ctx>,
) -> anyhow::Result<RawHistory> {
    let oplog = worker.oplog();
    let entries = oplog
        .read_exact(
            TEST_READ,
            OplogIndex::INITIAL,
            oplog.current_oplog_index().await.as_u64(),
        )
        .await?;
    Ok(RawHistory { entries })
}

/// A worker's raw oplog entries.
pub(super) struct RawHistory {
    pub(super) entries: BTreeMap<OplogIndex, OplogEntry>,
}

impl RawHistory {
    /// The errors of the `Error` entries, in oplog order.
    pub(super) fn errors(&self) -> Vec<&AgentError> {
        self.entries
            .values()
            .filter_map(|entry| match entry {
                OplogEntry::Error { error, .. } => Some(error),
                _ => None,
            })
            .collect()
    }

    pub(super) fn suspends(&self) -> usize {
        self.count(|entry| matches!(entry, OplogEntry::Suspend { .. }))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn interrupts(&self) -> usize {
        self.count(|entry| matches!(entry, OplogEntry::Interrupted { .. }))
    }

    pub(super) fn count(&self, predicate: impl Fn(&OplogEntry) -> bool) -> usize {
        self.entries
            .values()
            .filter(|entry| predicate(entry))
            .count()
    }
}

/// The usage flushes of a target and the account's capacity updates.
pub(super) struct UsageFlushes {
    flushes: UnboundedReceiver<u64>,
    /// `None` for memory, and after `expect_no_capacity_update`.
    pub(super) capacity_updates: Option<watch::Receiver<u64>>,
    _source: Option<Arc<dyn ResourceUsageFlusher>>,
}

impl UsageFlushes {
    /// Waits for the next flush at policy `revision`; flushes at other revisions are skipped.
    pub(super) async fn next(&mut self, revision: u64) -> anyhow::Result<()> {
        loop {
            let flushed = self
                .flushes
                .recv()
                .await
                .context("owner usage flusher closed")?;
            if flushed == revision {
                return Ok(());
            }
        }
    }

    /// Fails when a capacity update arrived since the subscription, then stops watching.
    pub(super) fn expect_no_capacity_update(&mut self) -> anyhow::Result<()> {
        let updates = self
            .capacity_updates
            .take()
            .context("capacity updates are observed")?;
        ensure!(!updates.has_changed()?);
        Ok(())
    }
}

/// Fails when an update after the closed window's settlement charges any resource.
pub(super) fn ensure_closed_window_stops_accruing(
    updates: &[ResourceUsageUpdate],
) -> anyhow::Result<()> {
    for update in updates {
        ensure!(
            update.fuel_delta == 0
                && update.memory_gb_seconds_delta == 0
                && update.memory_byte_nanoseconds_remainder == 0
                && update.durable_storage_byte_seconds_delta == 0
                && update.durable_storage_byte_nanoseconds_remainder == 0
                && update.ephemeral_storage_byte_seconds_delta == 0
                && update.ephemeral_storage_byte_nanoseconds_remainder == 0,
            "closed window must stop accruing: {update:?}"
        );
    }
    Ok(())
}

/// Fails unless `errors` is the one error an ephemeral quota stop of `resource` records:
/// `EphemeralFuelExhausted` for compute, `EphemeralCannotSuspend` with the resource's reason
/// otherwise.
pub(super) fn ensure_ephemeral_stop_error(
    resource: Resource,
    errors: &[&AgentError],
) -> anyhow::Result<()> {
    match resource {
        Resource::Compute => ensure!(
            matches!(errors, [AgentError::EphemeralFuelExhausted(_)]),
            "{errors:?}"
        ),
        _ => ensure!(
            matches!(errors, [AgentError::EphemeralCannotSuspend(reason)]
                if reason.reason == resource.reason(false)),
            "{errors:?}"
        ),
    }
    Ok(())
}

/// Fails unless `now` starts with every entry of `before`.
pub(super) fn ensure_stored_prefix(
    now: &BTreeMap<OplogIndex, OplogEntry>,
    before: &BTreeMap<OplogIndex, OplogEntry>,
    what: &str,
) -> anyhow::Result<()> {
    let (last, _) = before
        .last_key_value()
        .context("the stored prefix is empty")?;
    ensure!(now.range(..=*last).eq(before.iter()), "{what}");
    Ok(())
}

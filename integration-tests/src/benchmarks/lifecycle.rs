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

use crate::agents::derive_keyed_agent_id;
use crate::benchmarks::{cleanup_account, cleanup_user_state, delete_workers, lookup_keyed_agent};
use anyhow::{Context as _, ensure};
use async_trait::async_trait;
use golem_client::api::{AgentClient, RegistryServiceClient};
use golem_client::model::{AgentInvocationMode, AgentInvocationRequest, AgentInvocationResult};
use golem_common::model::agent::{AgentMode, OwnedAgentId, ParsedAgentKey};
use golem_common::model::component::{AgentTypeProvisionConfigUpdate, ComponentDto};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::{OplogEntry, OplogIndex};
use golem_common::model::{AgentFingerprint, AgentId, AgentStatus, IdempotencyKey};
use golem_common::schema::{
    ExternalSchemaValue, FromSchema, ResultValuePayload, SchemaValue, TypedSchemaValue,
};
use golem_common::{agent_key, data_value};
use golem_service_base::service::compiled_component::{
    CompiledComponentService, DefaultCompiledComponentService,
};
use golem_service_support::config::DbConfig;
use golem_test_framework::benchmark::languages::Sdk;
use golem_test_framework::benchmark::storage_metrics::{RecoveryCounts, StorageMetricsClient};
use golem_test_framework::benchmark::{
    Benchmark, BenchmarkError, BenchmarkRecorder, BenchmarkResultValue, BenchmarkSuiteItem,
    ResultKey, RunConfig,
};
use golem_test_framework::config::benchmark::TestMode;
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{BenchmarkTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, component_update};
use golem_worker_executor::services::golem_config::IndexedStoragePostgresConfig;
use golem_worker_executor::storage::indexed::{
    IndexedStorage, IndexedStorageNamespace, postgres::PostgresIndexedStorage,
};
use std::marker::PhantomData;
use std::time::{Duration, Instant};
use tokio::sync::OnceCell;
use tracing::Level;

const PHASE: Duration = Duration::from_secs(120);
const ADMISSION_LIMIT: &str = "GOLEM_ADVANCED__WORKER_EXECUTOR__MEMORY__SYSTEM_MEMORY_OVERRIDE";
const SNAPSHOT_KIND: &str = "GOLEM_ADVANCED__WORKER_EXECUTOR__OPLOG__DEFAULT_SNAPSHOT_KIND";

/// GOL-2350 benchmark branch: whether the executor's default snapshot kind is a runtime image.
fn image_mode() -> bool {
    std::env::var(SNAPSHOT_KIND).as_deref() == Ok("RuntimeImage")
}

fn counter_delta(
    after: &std::collections::BTreeMap<String, u64>,
    before: &std::collections::BTreeMap<String, u64>,
    prefix: &str,
) -> std::collections::BTreeMap<String, u64> {
    after
        .iter()
        .filter(|(name, _)| name.starts_with(prefix))
        .map(|(name, value)| {
            let label = name
                .strip_prefix(prefix)
                .unwrap_or(name)
                .trim_matches(|c| c == '{' || c == '}')
                .to_string();
            (
                label,
                value.saturating_sub(before.get(name).copied().unwrap_or_default()),
            )
        })
        .collect()
}
const MODULE_RESERVATION: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoverySource {
    Replay,
    App,
    Filesystem,
}

#[derive(Clone, Copy)]
pub enum LifecycleKind {
    Restart(RecoverySource, usize, usize),
    Unload(RecoverySource),
    WarmStart,
    CachedDeploy,
}

impl LifecycleKind {
    fn recovery_source(self) -> Option<RecoverySource> {
        match self {
            Self::Restart(source, ..) | Self::Unload(source) => Some(source),
            Self::WarmStart | Self::CachedDeploy => None,
        }
    }
}

pub trait LifecycleCase: Send + Sync + 'static {
    const NAME: &'static str;
    const SDK: Sdk;
    const KIND: LifecycleKind;
}

pub struct Lifecycle<C>(LifecycleRun, PhantomData<C>);

struct LifecycleRun {
    config: RunConfig,
    sdk: Sdk,
    kind: LifecycleKind,
}

pub struct LifecycleContext {
    deps: BenchmarkTestDependencies,
    metrics: StorageMetricsClient,
    executor_env: Vec<(String, String)>,
    oplog: Option<PostgresIndexedStorage>,
    unload_limit: OnceCell<u64>,
}

pub struct LifecycleIteration {
    user: TestUserContext<BenchmarkTestDependencies>,
    component: ComponentDto,
    environment: EnvironmentId,
}

impl LifecycleContext {
    async fn restart(&self, admission_limit: Option<u64>) -> anyhow::Result<()> {
        let cluster = self.deps.worker_executor_cluster();
        cluster
            .kill_all_and_wait(tokio::time::Instant::now() + PHASE)
            .await?;
        ensure!(cluster.all_reaped(), "old executor did not exit");
        let mut env = self.executor_env.clone();
        if let Some(limit) = admission_limit {
            env.push((ADMISSION_LIMIT.into(), limit.to_string()));
        }
        cluster.restart_all_with_extra_env_vars(env).await;
        tokio::time::timeout(PHASE, async {
            loop {
                let table = self.deps.shard_manager().get_routing_table().await?;
                let pods = table.all();
                if pods.len() == 1
                    && pods
                        .iter()
                        .any(|pod| pod.port == cluster.to_vec()[0].grpc_port())
                {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await?
    }
}

fn error(stage: &str, error: impl std::fmt::Display) -> BenchmarkError {
    BenchmarkError::new(stage, error)
}

fn request(
    key: &ParsedAgentKey,
    existing: Option<(&OwnedAgentId, AgentFingerprint)>,
    method: &str,
    params: TypedSchemaValue,
) -> anyhow::Result<AgentInvocationRequest> {
    let external = |value| ExternalSchemaValue::try_from(value).map_err(anyhow::Error::msg);
    Ok(AgentInvocationRequest {
        agent_id: existing.map(|(agent, _)| agent.agent_id.0),
        parameters: if existing.is_none() {
            Some(external(key.parameters.value().clone())?)
        } else {
            None
        },
        method: method.into(),
        method_parameters: external(params.into_parts().1)?,
        mode: AgentInvocationMode::Await,
        schedule_at: None,
        expected_fingerprint: existing.map(|(_, fingerprint)| fingerprint.0),
    })
}

fn output(result: AgentInvocationResult) -> anyhow::Result<SchemaValue> {
    ensure!(
        result.background_failure.is_none(),
        "invocation background work failed"
    );
    Ok(result
        .result
        .context("missing invocation result")?
        .into_inner()
        .into_parts()
        .1)
}

fn decode<T: FromSchema>(value: &SchemaValue) -> anyhow::Result<T> {
    T::from_value(value).map_err(|err| anyhow::anyhow!("{err}"))
}

fn check_seed(seed: SchemaValue) -> anyhow::Result<()> {
    ensure!(
        matches!(
            &seed,
            SchemaValue::Result(ResultValuePayload::Ok { value: None })
        ) || matches!(&seed, SchemaValue::Result(ResultValuePayload::Ok { value: Some(value) })
                if matches!(value.as_ref(), SchemaValue::Record { fields } if fields.is_empty())),
        "seeding failed: {seed:?}"
    );
    Ok(())
}

impl LifecycleIteration {
    async fn call(
        &self,
        key: &ParsedAgentKey,
        method: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<AgentInvocationResult> {
        let client = self
            .user
            .deps
            .worker_service()
            .agent_http_client(&self.user.token)
            .await;
        Ok(tokio::time::timeout(
            PHASE,
            client.invoke_agent(
                &self.environment.0,
                &key.agent_type.0,
                Some(&IdempotencyKey::fresh().value),
                &request(key, None, method, params)?,
            ),
        )
        .await??)
    }
}

#[derive(Debug)]
enum ReplaySpan {
    Full,
    Snapshot {
        cut: u64,
        bootstrap_initial: u64,
        bootstrap_snapshot: u64,
    },
}

impl ReplaySpan {
    fn from_history(
        history: &[(u64, OplogEntry)],
        source: RecoverySource,
        expected_invocations: u32,
        constructor: golem_common::model::InvocationId,
    ) -> anyhow::Result<Option<Self>> {
        ensure!(
            history
                .first()
                .is_some_and(|(index, _)| *index == OplogIndex::INITIAL.as_u64()),
            "history no longer starts at INITIAL"
        );
        let mut settled = 0;
        let mut checkpoints = 0;
        let mut snapshot = None;
        for (index, entry) in history {
            match entry {
                OplogEntry::AgentInvocationSettled { invocation_id, .. }
                    if *invocation_id != constructor =>
                {
                    settled += 1
                }
                OplogEntry::Snapshot {
                    filesystem_snapshot,
                    bootstrap,
                    ..
                } => {
                    checkpoints += 1;
                    ensure!(
                        source != RecoverySource::Replay && settled + 1 == checkpoints * 10,
                        "unexpected snapshot at {settled} settled workload invocations"
                    );
                    snapshot = Some((*index, filesystem_snapshot, bootstrap));
                }
                _ => {}
            }
        }
        if settled < expected_invocations {
            return Ok(None);
        }
        ensure!(
            settled == expected_invocations,
            "unexpected settled workload invocation count: {settled}"
        );
        if source == RecoverySource::Replay {
            ensure!(
                snapshot.is_none(),
                "full replay unexpectedly has a snapshot"
            );
            return Ok(Some(Self::Full));
        }
        let (cut, filesystem_snapshot, bootstrap) =
            snapshot.context("no committed application snapshot")?;
        ensure!(
            checkpoints == (expected_invocations + 1) / 10 && settled + 1 - checkpoints * 10 == 6,
            "expected a snapshot every ten invocations including construction, and a six-invocation suffix"
        );
        if source == RecoverySource::Filesystem {
            let name = filesystem_snapshot
                .as_ref()
                .context("snapshot has no filesystem capture")?;
            if !history.iter().any(|(index, entry)| *index > cut && matches!(entry, OplogEntry::SnapshotConfirmed { filesystem_snapshot, .. } if filesystem_snapshot == name)) {
                return Ok(None);
            }
        } else {
            ensure!(
                filesystem_snapshot.is_none(),
                "application snapshot includes a filesystem capture"
            );
        }
        let (bootstrap_initial, bootstrap_snapshot) = match bootstrap {
            None => (1, 0),
            Some(range) if range.start <= OplogIndex::INITIAL.next() => (range.end.as_u64(), 0),
            Some(range) => (0, range.end.as_u64() + 1 - range.start.as_u64()),
        };
        Ok(Some(Self::Snapshot {
            cut,
            bootstrap_initial,
            bootstrap_snapshot,
        }))
    }

    fn check(&self, counts: &RecoveryCounts, before: u64, after: u64) -> anyhow::Result<()> {
        match *self {
            Self::Full => ensure!(
                counts.snapshot_entries == 0 && (before..=after).contains(&counts.initial_entries),
                "expected full replay in {before}..={after}, got {counts:?}"
            ),
            Self::Snapshot {
                cut,
                bootstrap_initial,
                bootstrap_snapshot,
            } => {
                ensure!(
                    counts.initial_entries == bootstrap_initial,
                    "unexpected initial scan, expected bootstrap {bootstrap_initial}, got {counts:?}"
                );
                let min = before - cut + bootstrap_snapshot;
                let max = after - cut + bootstrap_snapshot;
                ensure!(
                    min > bootstrap_snapshot && (min..=max).contains(&counts.snapshot_entries),
                    "expected snapshot plus suffix in {min}..={max}, got {counts:?}"
                );
            }
        }
        Ok(())
    }
}

fn expected_checksum(size: u32, turn: u32) -> u32 {
    let mut state = 0x6d2b_79f5u32;
    let mut hash = 0x811c_9dc5u32;
    for _ in 0..size {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        hash = (hash ^ (state & 255)).wrapping_mul(0x0100_0193);
    }
    for byte in turn.to_le_bytes() {
        hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
    }
    hash
}

#[async_trait]
impl<C: LifecycleCase> Benchmark for Lifecycle<C> {
    type BenchmarkContext = LifecycleContext;
    type IterationContext = LifecycleIteration;

    fn name() -> &'static str {
        C::NAME
    }
    fn description() -> &'static str {
        use LifecycleKind::{CachedDeploy, Restart, Unload, WarmStart};
        use RecoverySource::{App, Filesystem, Replay};

        match C::KIND {
            Restart(Replay, ..) => {
                "Measures the first call to an existing agent after an executor restart when no snapshot is available. \
                 The benchmark warms the compiled component with a sibling agent before timing the call, then verifies \
                 that the executor replayed the full operation log and recovered the expected state."
            }
            Restart(App, ..) => {
                "Measures the first call to an existing agent after an executor restart when an application snapshot is available. \
                 The benchmark warms the compiled component before timing the call, then verifies that recovery starts at \
                 the snapshot, replays only the remaining log entries, and recovers the expected state."
            }
            Restart(Filesystem, ..) => {
                "Measures the first call to an existing agent after an executor restart when application and filesystem snapshots are available. \
                 The benchmark warms the compiled component before timing the call, then verifies that recovery replays only \
                 the log entries after the snapshot, restores the filesystem from reflink-enabled XFS, and recovers the expected state."
            }
            Unload(Replay) => {
                "Measures the first call to an existing agent after memory pressure evicts it, without restarting the executor for recovery. \
                 A sibling agent forces the eviction and warms the compiled component before timing starts. The benchmark \
                 verifies that the executor replayed the full operation log and recovered the expected state."
            }
            Unload(App) => {
                "Measures the first call to an existing agent after memory pressure evicts it, using an application snapshot. \
                 A sibling agent forces the eviction and warms the compiled component before timing starts. The benchmark \
                 verifies that recovery replays only the log entries after the snapshot and recovers the expected state."
            }
            Unload(Filesystem) => {
                "Measures the first call to an existing agent after memory pressure evicts it, using application and filesystem snapshots. \
                 A sibling agent forces the eviction and warms the compiled component before timing starts. The benchmark verifies \
                 that recovery replays only the log entries after the snapshot, restores the filesystem from reflink-enabled XFS, \
                 and recovers the expected state."
            }
            WarmStart => {
                "Measures the first call to a brand-new agent when its compiled component is already warm. A sibling agent \
                 warms the same component revision on the executor. The timed call constructs the new agent and runs its \
                 first method; the benchmark verifies fresh state and no compilation during the call."
            }
            CachedDeploy => {
                "Measures the time from uploading a new component revision through the API to the first successful agent \
                 response from that revision. The timed interval includes the environment deploy and the first invocation. \
                 The compiled component is cached before timing starts, and the benchmark checks the response revision and \
                 a marker visible to the agent. This does not run the deploy CLI."
            }
        }
    }

    fn validate_item(item: &BenchmarkSuiteItem) -> BenchmarkResultValue {
        if let LifecycleKind::Restart(_, length, size) = C::KIND
            && (item.length != [length] || item.size != [size])
        {
            return Err(error(
                "setup-context",
                format_args!(
                    "{} requires the oplog length and state size in its series name",
                    C::NAME
                ),
            ));
        }
        Ok(())
    }

    async fn create_benchmark_context(
        mode: &TestMode,
        verbosity: Level,
        cluster_size: usize,
        disable_compilation_cache: bool,
        otlp: bool,
    ) -> BenchmarkResultValue<LifecycleContext> {
        LifecycleRun::create_context(
            C::SDK,
            C::KIND,
            mode,
            verbosity,
            cluster_size,
            disable_compilation_cache,
            otlp,
        )
        .await
    }

    async fn cleanup(context: LifecycleContext) -> BenchmarkResultValue {
        context.deps.kill_all().await;
        Ok(())
    }

    async fn create(_mode: &TestMode, config: RunConfig) -> BenchmarkResultValue<Self> {
        if matches!(C::KIND, LifecycleKind::Unload(_))
            && (config.length, config.size) != (1_000, 1_024)
        {
            return Err(error("create", "unload requires the recovery center point"));
        }
        Ok(Self(
            LifecycleRun {
                config,
                sdk: C::SDK,
                kind: C::KIND,
            },
            PhantomData,
        ))
    }

    async fn setup_iteration(
        &self,
        context: &LifecycleContext,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue<LifecycleIteration> {
        self.0.setup_iteration(context, recorder).await
    }

    async fn warmup(&self, _: &LifecycleContext, _: &LifecycleIteration) -> BenchmarkResultValue {
        Ok(())
    }

    async fn run(
        &self,
        context: &LifecycleContext,
        iteration: &LifecycleIteration,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        self.0
            .measure(context, iteration, &recorder)
            .await
            .map_err(|err| error("agent-lifecycle", format_args!("{err:#}")))
    }

    async fn cleanup_iteration(
        &self,
        _: &LifecycleContext,
        iteration: LifecycleIteration,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        self.0.cleanup_iteration(iteration, recorder).await
    }
}

impl LifecycleRun {
    async fn create_context(
        sdk: Sdk,
        kind: LifecycleKind,
        mode: &TestMode,
        verbosity: Level,
        cluster_size: usize,
        disable_compilation_cache: bool,
        otlp: bool,
    ) -> BenchmarkResultValue<LifecycleContext> {
        if !matches!(mode, TestMode::Spawned { .. })
            || cluster_size != 1
            || disable_compilation_cache
        {
            return Err(error(
                "setup-context",
                "agent lifecycle benchmarks require spawned mode, one executor and compilation caching",
            ));
        }
        // GOL-2350 benchmark branch: local measurement opt-in.
        if std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true")
            && std::env::var("GOLEM_BENCHMARK_LOCAL_LIFECYCLE").as_deref() != Ok("1")
        {
            return Err(error(
                "setup-context",
                "lifecycle measurements require GitHub Actions",
            ));
        }
        let mut executor_env = Vec::new();
        // GOL-2350 benchmark branch: the server default snapshot kind of the executor.
        if let Ok(kind) = std::env::var(SNAPSHOT_KIND) {
            executor_env.push((SNAPSHOT_KIND.to_string(), kind));
        }
        let source = kind.recovery_source();
        let unload = matches!(kind, LifecycleKind::Unload(_));
        if source.is_some() {
            // Read the committed primary history without fetching snapshot payload blobs.
            executor_env.push((
                "GOLEM_ADVANCED__WORKER_EXECUTOR__OPLOG__ENTRY_COUNT_LIMIT".into(),
                "20000".into(),
            ));
        }
        if unload {
            let TestMode::Spawned {
                component_directory,
                ..
            } = mode
            else {
                unreachable!()
            };
            let fixture = sdk.recovery_fixture().0;
            let wasm_bytes = tokio::fs::metadata(
                std::path::Path::new(component_directory).join(format!("{fixture}.wasm")),
            )
            .await
            .map_err(|err| error("setup-unload-profile", err))?
            .len();
            if wasm_bytes == 0 {
                return Err(error("setup-unload-profile", "empty recovery component"));
            }
            // Make the shared, logical module charge dominate RSS so the production gate
            // admits one agent but not two based on their actual linear-memory reservations.
            let coefficient = MODULE_RESERVATION as f64 / wasm_bytes as f64;
            executor_env.extend([
                (
                    "GOLEM_ADVANCED__WORKER_EXECUTOR__MEMORY__ENABLE_MEASURED_ADMISSION".into(),
                    "true".into(),
                ),
                (
                    "GOLEM_ADVANCED__WORKER_EXECUTOR__MEMORY__WORKER_MEMORY_RATIO".into(),
                    "1.0".into(),
                ),
                (
                    "GOLEM_ADVANCED__WORKER_EXECUTOR__MEMORY__COMPONENT_SIZE_COEFFICIENT".into(),
                    coefficient.to_string(),
                ),
            ]);
        }
        if source == Some(RecoverySource::Filesystem) {
            let root = std::env::var("GOLEM_BENCHMARK_REFLINK_XFS_ROOT").map_err(|_| {
                error(
                    "setup-context",
                    "filesystem recovery requires a verified reflink XFS mount",
                )
            })?;
            let key = format!(
                "{:032x}{:032x}{:032x}{:032x}",
                rand::random::<u128>(),
                rand::random::<u128>(),
                rand::random::<u128>(),
                rand::random::<u128>()
            );
            executor_env.extend([
                (
                    "GOLEM_ADVANCED__WORKER_EXECUTOR__FILESYSTEM_STORAGE__MODE__TYPE".into(),
                    "ReflinkXfs".into(),
                ),
                (
                    "GOLEM_ADVANCED__WORKER_EXECUTOR__FILESYSTEM_STORAGE__MODE__CONFIG__ROOT"
                        .into(),
                    root,
                ),
                ("GOLEM__FILESYSTEM_SNAPSHOTS__ENABLED".into(), "true".into()),
                ("GOLEM__FILESYSTEM_SNAPSHOTS__REPOSITORY_KEY".into(), key),
            ]);
        }
        let metrics = StorageMetricsClient::new(Duration::from_secs(10))
            .map_err(|err| error("setup-metrics", err))?;
        let deps = BenchmarkTestDependencies::new(mode, verbosity, cluster_size, false, otlp).await;
        let oplog = if source.is_some() {
            let DbConfig::Postgres(config) = deps
                .rdb()
                .info()
                .config("golem_worker_executor_indexed", false)
            else {
                unreachable!("spawned benchmarks use Postgres indexed storage");
            };
            match PostgresIndexedStorage::configured(&IndexedStoragePostgresConfig::new(config))
                .await
            {
                Ok(storage) => Some(storage),
                Err(err) => {
                    deps.kill_all().await;
                    return Err(error("setup-oplog-reader", err));
                }
            }
        } else {
            None
        };
        let context = LifecycleContext {
            deps,
            metrics,
            executor_env,
            oplog,
            unload_limit: OnceCell::new(),
        };
        if !unload
            && !context.executor_env.is_empty()
            && let Err(err) = context.restart(None).await
        {
            context.deps.kill_all().await;
            return Err(error("setup-executor", err));
        }
        Ok(context)
    }

    async fn setup_iteration(
        &self,
        context: &LifecycleContext,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue<LifecycleIteration> {
        let user = context
            .deps
            .user()
            .await
            .map_err(|err| error("setup-user", err))?;
        let environment = match user.app_and_env().await {
            Ok((_, environment)) => environment.id,
            Err(err) => {
                cleanup_account(&user, &recorder).await;
                return Err(error("setup-environment", err));
            }
        };
        let (fixture, name) = self.sdk.recovery_fixture();
        let component = match user
            .component(&environment, fixture)
            .name(name)
            .store()
            .await
        {
            Ok(component) => component,
            Err(err) => {
                cleanup_user_state(&user, &environment, &recorder).await;
                return Err(error("setup-component", err));
            }
        };
        Ok(LifecycleIteration {
            user,
            component,
            environment,
        })
    }

    async fn cleanup_iteration(
        &self,
        iteration: LifecycleIteration,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        let mut agents = Vec::new();
        let instances = ["target", "sibling", "calibrate-target", "calibrate-sibling"];
        let unload = matches!(self.kind, LifecycleKind::Unload(_));
        for &instance in &instances[..if unload { 4 } else { 2 }] {
            if let Ok(agent) =
                lookup_keyed_agent(&iteration.user, &iteration.component, &self.key(instance)).await
            {
                agents.push(agent);
            }
        }
        delete_workers(&iteration.user, &agents, &recorder).await;
        cleanup_user_state(&iteration.user, &iteration.environment, &recorder).await;
        Ok(())
    }

    fn key(&self, instance: &str) -> ParsedAgentKey {
        let prefix = match self.sdk {
            Sdk::Rust => "Rust",
            Sdk::TypeScript => "Ts",
            Sdk::Effect => "Effect",
            Sdk::Scala => "Scala",
            Sdk::MoonBit => "MoonBit",
            Sdk::Go => "Go",
        };
        let kind = match self.kind.recovery_source() {
            // GOL-2350 benchmark branch: image mode uses the agent type that declares
            // `runtime-image`; the other declares `application`.
            Some(RecoverySource::App) if image_mode() => "ImageSnapshot",
            Some(RecoverySource::App) => "Snapshot",
            Some(RecoverySource::Filesystem) => "FilesystemSnapshot",
            _ => "Replay",
        };
        agent_key!(format!("{prefix}{kind}Agent"), instance)
    }

    async fn calibrate_unload(
        &self,
        context: &LifecycleContext,
        iteration: &LifecycleIteration,
    ) -> anyhow::Result<u64> {
        // Re-enter from a clean calibration executor if a preceding attempt failed partway.
        context.restart(Some(2 * MODULE_RESERVATION)).await?;
        let cluster = context.deps.worker_executor_cluster();
        let target = self.key("calibrate-target");
        let result = iteration
            .call(&target, "seed", data_value!(1024u32))
            .await?;
        let id = OwnedAgentId::new(iteration.environment, &AgentId(result.agent_id));
        check_seed(output(result)?)?;
        let (resident, one, evictions) =
            context.metrics.recovery_residency(cluster.as_ref()).await?;
        ensure!(
            resident == 1 && one >= MODULE_RESERVATION / 2,
            "calibration target did not hold the shared module reservation"
        );
        let sibling = self.key("calibrate-sibling");
        let result = iteration.call(&sibling, "probe", data_value!()).await?;
        let sibling_id = OwnedAgentId::new(iteration.environment, &AgentId(result.agent_id));
        ensure!(
            decode::<u32>(&output(result)?)? == 0,
            "calibration sibling was not fresh"
        );
        let (resident, two, after) = context.metrics.recovery_residency(cluster.as_ref()).await?;
        ensure!(
            resident == 2 && two > one && after == evictions,
            "could not calibrate two consecutive admissions without eviction"
        );
        let limit = one + (two - one) / 2;
        iteration.user.delete_worker(&id).await?;
        iteration.user.delete_worker(&sibling_id).await?;
        context.restart(Some(limit)).await?;
        tracing::info!(
            sdk = self.sdk.suffix(),
            source = ?self.kind.recovery_source(),
            one,
            two,
            limit,
            "Pinned unload admission ceiling"
        );
        Ok(limit)
    }

    async fn measure(
        &self,
        context: &LifecycleContext,
        iteration: &LifecycleIteration,
        recorder: &BenchmarkRecorder,
    ) -> anyhow::Result<()> {
        if matches!(self.kind, LifecycleKind::CachedDeploy) {
            return self.measure_deploy(context, iteration, recorder).await;
        }
        let unload = matches!(self.kind, LifecycleKind::Unload(_));
        if unload {
            context
                .unload_limit
                .get_or_try_init(|| self.calibrate_unload(context, iteration))
                .await?;
        }
        let target = self.key("target");
        let sibling = self.key("sibling");
        let cluster = context.deps.worker_executor_cluster();
        let revision = iteration.component.revision;
        let source = self.kind.recovery_source();
        let filesystem = source == Some(RecoverySource::Filesystem);
        let mut capture_report = None;
        let recovery = if let Some(source) = source {
            let size = self.config.size as u32;
            let seed = iteration.call(&target, "seed", data_value!(size)).await?;
            let id = OwnedAgentId::new(iteration.environment, &AgentId(seed.agent_id));
            check_seed(output(seed)?)?;
            let mut turn = 0u32;
            loop {
                turn += 1;
                let actual: u32 = decode(&output(
                    iteration.call(&target, "advance", data_value!()).await?,
                )?)?;
                ensure!(turn == actual, "guest did not advance to turn {turn}");
                if iteration.user.get_oplog_last_index(&id).await? as usize >= self.config.length
                    && (source == RecoverySource::Replay || turn % 10 == 4)
                {
                    break;
                }
            }
            let checksum = expected_checksum(size, turn);
            let (fingerprint, extent, span, snapshots) = tokio::time::timeout(PHASE, async {
                let store = context
                    .oplog
                    .as_ref()
                    .context("missing primary oplog reader")?;
                let key = id.storage_key();
                let namespace = IndexedStorageNamespace::OpLog {
                    owned_agent_id: id.clone(),
                    agent_mode: AgentMode::Durable,
                };
                let goal = self.config.length as u64;
                loop {
                    let metadata = iteration.user.get_worker_metadata(&id).await?;
                    let extent = metadata.last_oplog_index.as_u64();
                    ensure!(
                        extent <= goal + 90,
                        "committed oplog exceeded length band: {extent}"
                    );
                    if metadata.status == AgentStatus::Idle
                        && metadata.pending_invocation_count == 0
                    {
                        let rows = store
                            .read(
                                "recovery",
                                "inspect",
                                "oplog",
                                namespace.clone(),
                                &key,
                                OplogIndex::INITIAL.as_u64(),
                                goal + 91,
                            )
                            .await?;
                        let tail = rows.last().context("empty recovery history")?.0;
                        if tail == extent && tail >= goal {
                            ensure!(
                                rows.iter()
                                    .zip(OplogIndex::INITIAL.as_u64()..)
                                    .all(|((index, _), expected)| *index == expected),
                                "committed oplog history is not contiguous from INITIAL"
                            );
                            let history = rows
                                .into_iter()
                                .map(|(index, bytes)| {
                                    Ok((index, golem_common::serialization::decode(&bytes)?))
                                })
                                .collect::<anyhow::Result<Vec<_>>>()?;
                            let snapshots = history
                                .iter()
                                .filter_map(|(_, entry)| match entry {
                                    OplogEntry::Snapshot { state, .. } => Some(match state {
                                        golem_common::model::oplog::SnapshotState::Application {
                                            ..
                                        } => serde_json::json!({"kind": "application"}),
                                        golem_common::model::oplog::SnapshotState::RuntimeImage {
                                            size,
                                            base,
                                            ..
                                        } => serde_json::json!({
                                            "kind": "image",
                                            "size": size,
                                            "base": format!("{base:?}"),
                                        }),
                                    }),
                                    _ => None,
                                })
                                .collect::<Vec<_>>();
                            if let Some(span) = ReplaySpan::from_history(
                                &history,
                                source,
                                turn + 1,
                                golem_common::model::InvocationId::constructor(
                                    metadata.fingerprint,
                                ),
                            )? {
                                return Ok::<_, anyhow::Error>((
                                    metadata.fingerprint,
                                    extent,
                                    span,
                                    snapshots,
                                ));
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .context("waiting for settled and confirmed recovery history")??;
            // GOL-2350 benchmark branch: every snapshot is of the configured kind.
            let expected_kind = match source {
                RecoverySource::Replay => None,
                _ if image_mode() => Some("image"),
                _ => Some("application"),
            };
            ensure!(
                snapshots
                    .iter()
                    .all(|snapshot| Some(snapshot["kind"].as_str().unwrap_or_default())
                        == expected_kind),
                "snapshots are not all of kind {expected_kind:?}: {snapshots:?}"
            );
            let (_, captures) = context
                .metrics
                .runtime_image_counters(cluster.as_ref())
                .await?;
            capture_report = Some((snapshots, captures));
            if !unload {
                context.restart(None).await?;
            }
            Some((id, fingerprint, extent, span, turn, checksum))
        } else {
            None
        };

        let evictions = if unload {
            let (resident, used, evictions) =
                context.metrics.recovery_residency(cluster.as_ref()).await?;
            ensure!(
                resident == 1 && used > 0,
                "target is not the sole resident before eviction"
            );
            Some(evictions)
        } else {
            None
        };
        let warmed = iteration.call(&sibling, "probe", data_value!()).await?;
        ensure!(
            warmed.component_revision == Some(revision.into()),
            "sibling warmed another revision"
        );
        if let Some(evictions) = evictions {
            let (resident, used, after) =
                context.metrics.recovery_residency(cluster.as_ref()).await?;
            ensure!(
                resident == 1 && used > 0 && after == evictions + 1,
                "sibling did not replace the only LoadedIdle resident"
            );
            let sibling_id = OwnedAgentId::new(iteration.environment, &AgentId(warmed.agent_id));
            iteration.user.delete_worker(&sibling_id).await?;
            tokio::time::timeout(PHASE, async {
                loop {
                    let (resident, used, after) =
                        context.metrics.recovery_residency(cluster.as_ref()).await?;
                    ensure!(after == evictions + 1, "additional eviction before demand");
                    if (resident, used) == (0, 0) {
                        return Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await??;
        } else {
            let (resident, _, _) = context.metrics.recovery_residency(cluster.as_ref()).await?;
            ensure!(
                resident == 1,
                "the warm sibling is not the only resident before demand"
            );
        }
        let client = iteration
            .user
            .deps
            .worker_service()
            .agent_http_client(&iteration.user.token)
            .await;
        if let Some((id, fingerprint, extent, _, _, _)) = &recovery {
            let metadata = iteration.user.get_worker_metadata(id).await?;
            ensure!(
                metadata.fingerprint == *fingerprint
                    && metadata.component_revision == revision
                    && metadata.last_oplog_index.as_u64() == *extent
                    && metadata.status == AgentStatus::Idle
                    && metadata.pending_invocation_count == 0,
                "target changed before demand"
            );
        } else {
            let id =
                derive_keyed_agent_id(&iteration.user, &iteration.component.id, &target).await?;
            ensure!(
                iteration.user.get_worker_metadata_opt(&id).await?.is_none(),
                "warm-start target already exists"
            );
        }
        let before = context
            .metrics
            .recovery_snapshot(cluster.as_ref(), filesystem)
            .await?;
        let (image_generation, images_before) = context
            .metrics
            .runtime_image_counters(cluster.as_ref())
            .await?;
        let request = request(
            &target,
            recovery
                .as_ref()
                .map(|(id, fingerprint, ..)| (id, *fingerprint)),
            "probe",
            data_value!(),
        )?;
        let key = IdempotencyKey::fresh();
        let started = Instant::now();
        let result = tokio::time::timeout(
            PHASE,
            client.invoke_agent(
                &iteration.environment.0,
                &target.agent_type.0,
                Some(&key.value),
                &request,
            ),
        )
        .await??;
        let elapsed = started.elapsed();
        let counts = context
            .metrics
            .recovery_snapshot(cluster.as_ref(), filesystem)
            .await?
            .delta(&before)?;
        let (generation_after, images_after) = context
            .metrics
            .runtime_image_counters(cluster.as_ref())
            .await?;
        ensure!(
            generation_after == image_generation,
            "executor changed during the recovery window"
        );
        let restores = counter_delta(
            &images_after,
            &images_before,
            "golem_runtime_image_restore_total",
        );
        let restored = restores
            .get(r#"outcome="restored""#)
            .copied()
            .unwrap_or_default();
        let other_restores = restores.values().sum::<u64>() - restored;
        let expect_image = image_mode() && source.is_some_and(|s| s != RecoverySource::Replay);
        let (snapshots, captures) = capture_report.unwrap_or_default();
        let empty = Default::default();
        eprintln!(
            "GOL2350_RECOVERY {}",
            serde_json::json!({
                "sdk": self.sdk.suffix(),
                "source": format!("{source:?}"),
                "size": self.config.size,
                "image_mode": image_mode(),
                "first_response_ms": elapsed.as_secs_f64() * 1000.0,
                "restores": restores,
                "captures": counter_delta(&captures, &empty, "golem_runtime_image_capture_total"),
                "written_bytes": counter_delta(
                    &captures,
                    &empty,
                    "golem_runtime_image_written_bytes_total"
                ),
                "snapshots": snapshots.len(),
                "last_snapshot": snapshots.last(),
            })
        );
        ensure!(
            restored == u64::from(expect_image) && other_restores == 0,
            "expected {} runtime image restores, saw {restores:?}",
            u64::from(expect_image)
        );
        ensure!(
            counts.compilations == 0
                && counts.filesystem_failed == 0
                && counts.filesystem_restored == u64::from(filesystem),
            "unexpected compile or filesystem restore evidence: {counts:?}"
        );
        ensure!(
            result.component_revision == Some(revision.into()),
            "first response used another revision"
        );
        if let Some((id, fingerprint, extent, span, turn, checksum)) = recovery {
            ensure!(
                result.agent_id == id.agent_id.0 && decode::<u32>(&output(result)?)? == turn,
                "first response did not come from the recovered target"
            );
            let metadata = iteration.user.get_worker_metadata(&id).await?;
            ensure!(
                metadata.fingerprint == fingerprint,
                "target incarnation changed"
            );
            span.check(&counts, extent, metadata.last_oplog_index.as_u64())?;
            let result = iteration.call(&target, "checksum", data_value!()).await?;
            ensure!(
                decode::<Result<u32, String>>(&output(result)?)?.map_err(anyhow::Error::msg)?
                    == checksum,
                "incorrect state after restart"
            );
        } else {
            ensure!(
                decode::<u32>(&output(result)?)? == 0,
                "warm start did not construct fresh state"
            );
        }
        recorder.duration(&ResultKey::primary("first-response"), elapsed);
        Ok(())
    }

    async fn measure_deploy(
        &self,
        context: &LifecycleContext,
        iteration: &LifecycleIteration,
        recorder: &BenchmarkRecorder,
    ) -> anyhow::Result<()> {
        let target = self.key("target");
        let sibling = self.key("sibling");
        let method = if matches!(self.sdk, Sdk::TypeScript | Sdk::Effect | Sdk::Scala) {
            "deploymentMarker"
        } else {
            "deployment_marker"
        };
        let old = iteration.call(&sibling, method, data_value!()).await?;
        let prior = iteration.component.revision;
        ensure!(
            old.component_revision == Some(prior.get())
                && decode::<String>(&output(old)?)?.is_empty(),
            "prior deployment did not serve the empty marker"
        );
        let registry = iteration.user.registry_service_client().await;
        let client = iteration
            .user
            .deps
            .worker_service()
            .agent_http_client(&iteration.user.token)
            .await;
        let fixture = self.sdk.recovery_fixture().0;
        let wasm = tokio::fs::read(
            context
                .deps
                .component_directory()
                .join(format!("{fixture}.wasm")),
        )
        .await?;
        // Give the new upload a distinct hash without changing its component interface.
        let mut wasm = wasm;
        wasm.extend_from_slice(b"\0\x0a\x09deploy-v1");
        let hash = golem_common::model::diff::Hash::from(blake3::hash(&wasm));
        ensure!(
            hash != iteration.component.wasm_hash,
            "deploy update must have a distinct Wasm hash"
        );
        let engine = wasmtime::Engine::new(
            &golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache(),
        )?;
        let cache = DefaultCompiledComponentService::new(context.deps.blob_storage());
        if !cache.exists(hash, &engine).await? {
            let wasm = wasm.clone();
            let artifact = tokio::task::spawn_blocking(move || {
                wasmtime::component::Component::from_binary(&engine, &wasm)
            })
            .await??;
            cache
                .put(hash, iteration.component.id, prior, &artifact)
                .await?;
        }
        let marker = "updated";
        let mut update = component_update(prior);
        update.agent_type_provision_config_updates = Some(
            [(
                target.agent_type.clone(),
                AgentTypeProvisionConfigUpdate {
                    env: Some([("BENCHMARK_DEPLOYMENT_MARKER".into(), marker.into())].into()),
                    ..Default::default()
                },
            )]
            .into(),
        );
        let cluster = context.deps.worker_executor_cluster();
        let baseline = context
            .metrics
            .recovery_snapshot(cluster.as_ref(), false)
            .await?;
        let probe = request(&target, None, method, data_value!())?;
        let key = IdempotencyKey::fresh();
        let started = Instant::now();
        let updated = registry
            .update_component(
                &iteration.component.id.0,
                &update,
                Some(wasm),
                None::<Vec<u8>>,
            )
            .await?;
        iteration
            .user
            .deploy_environment(iteration.environment)
            .await?;
        let result = client
            .invoke_agent(
                &iteration.environment.0,
                &target.agent_type.0,
                Some(&key.value),
                &probe,
            )
            .await?;
        let elapsed = started.elapsed();
        ensure!(
            updated.revision > prior
                && updated.wasm_hash == hash
                && result.component_revision == Some(updated.revision.get()),
            "first response did not serve the uploaded revision"
        );
        let id = OwnedAgentId::new(iteration.environment, &AgentId(result.agent_id));
        ensure!(
            decode::<String>(&output(result)?)? == marker,
            "guest did not observe the deployed marker"
        );
        ensure!(
            iteration
                .user
                .get_worker_metadata(&id)
                .await?
                .component_revision
                == updated.revision,
            "agent metadata did not resolve the uploaded revision"
        );
        let counts = context
            .metrics
            .recovery_snapshot(cluster.as_ref(), false)
            .await?
            .delta(&baseline)?;
        ensure!(
            counts.compilations == 0,
            "cached deployment compiled on the executor"
        );
        recorder.duration(&ResultKey::primary("upload-to-first-response"), elapsed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use golem_test_framework::benchmark::{BenchmarkApi, BenchmarkSuite, MeasurementEnvironment};
    use golem_test_framework::config::BenchmarkCliParameters;
    use std::collections::BTreeSet;
    use test_r::test;

    #[test]
    async fn restart_rejects_another_valid_point_under_the_wrong_name() {
        let cli =
            BenchmarkCliParameters::parse_from(["benchmarks", "benchmark", "unused", "spawned"]);
        let mode = cli.benchmark_config.mode();
        struct Replay100;
        impl LifecycleCase for Replay100 {
            const NAME: &'static str = "recovery-restart-replay-oplog100-state1024-rust";
            const SDK: Sdk = Sdk::Rust;
            const KIND: LifecycleKind = LifecycleKind::Restart(RecoverySource::Replay, 100, 1024);
        }
        let mut item: BenchmarkSuiteItem = serde_yaml::from_str(
            "{name: recovery-restart-replay-oplog100-state1024-rust, version: 1, iterations: 1, clusterSize: [1], size: [1024], length: [100]}",
        ).unwrap();
        assert!(Lifecycle::<Replay100>::validate_item(&item).is_ok());
        item.length = vec![10_000];
        let environment = MeasurementEnvironment::for_mode(mode).unwrap();
        let result = Lifecycle::<Replay100>::run_benchmark_internal(
            mode,
            Level::ERROR,
            &item,
            environment,
            false,
        )
        .await;
        let run = &result.results[0];
        assert!(run.duration_results.is_empty());
        assert!(
            run.failures
                .values()
                .flat_map(|failure| &failure.samples)
                .any(|sample| sample
                    .contains("requires the oplog length and state size in its series name"))
        );
    }

    #[test]
    fn recovery_suite_covers_each_sdk_and_matches_series_identity() {
        let suite: BenchmarkSuite =
            serde_yaml::from_str(include_str!("../../benchmark_suites/recovery.yaml")).unwrap();
        suite.validate_entry_names().unwrap();
        assert_eq!(suite.benchmarks.len(), 120);
        assert_eq!(
            suite.fixture_names(),
            Sdk::ALL
                .into_iter()
                .map(|sdk| sdk.recovery_fixture().0)
                .collect::<BTreeSet<_>>()
        );
        for sdk in Sdk::ALL {
            let items = suite
                .benchmarks
                .iter()
                .filter(|item| Sdk::for_entry(&item.name) == Some(sdk))
                .collect::<Vec<_>>();
            assert_eq!(items.len(), 20);
            for source in ["app", "replay", "filesystem"] {
                let unload = format!(
                    "recovery-unload-{source}-oplog1000-state1024-{}",
                    sdk.suffix()
                );
                assert!(items.iter().any(|item| item.name == unload
                    && item.size == [1024]
                    && item.length == [1000]));
                for (length, size) in [
                    (100, 1024),
                    (1000, 1024),
                    (10000, 1024),
                    (1000, 1_048_576),
                    (1000, 16_777_216),
                ] {
                    let name = format!(
                        "recovery-restart-{source}-oplog{length}-state{size}-{}",
                        sdk.suffix()
                    );
                    assert!(items.iter().any(|item| item.name == name
                        && item.size == [size]
                        && item.length == [length]));
                }
            }
            assert!(
                items
                    .iter()
                    .all(|item| item.version == 1 && item.cluster_size == [1])
            );
        }
    }

    #[test]
    async fn result_uses_benchmark_name_not_the_suite_selector() {
        struct UnloadAppGo;
        impl LifecycleCase for UnloadAppGo {
            const NAME: &'static str = "recovery-unload-app-oplog1000-state1024-go";
            const SDK: Sdk = Sdk::Go;
            const KIND: LifecycleKind = LifecycleKind::Unload(RecoverySource::App);
        }
        let cli =
            BenchmarkCliParameters::parse_from(["benchmarks", "benchmark", "unused", "spawned"]);
        let mode = cli.benchmark_config.mode();
        let mut item: BenchmarkSuiteItem = serde_yaml::from_str(
            "{name: other-selector, version: 1, iterations: 3, clusterSize: [1], size: [1024], length: [1000]}",
        ).unwrap();
        // Exercise result construction without starting services or recording samples.
        item.cluster_size.clear();
        let environment = MeasurementEnvironment::for_mode(mode).unwrap();
        let result = Lifecycle::<UnloadAppGo>::run_benchmark_internal(
            mode,
            Level::ERROR,
            &item,
            environment,
            false,
        )
        .await;
        assert_eq!(result.name, UnloadAppGo::NAME);
        assert_eq!(result.entry_version, 1);
        assert!(result.runs.is_empty());
    }

    #[test]
    fn checkpoint_cadence_rejects_short_suffix_from_wrong_policy() {
        use golem_common::model::oplog::OplogPayload;
        use golem_common::model::{InvocationId, Timestamp};

        let constructor = InvocationId(uuid::Uuid::new_v4());
        let history = |cadence| {
            let mut entries = vec![OplogEntry::AgentInvocationSettled {
                timestamp: Timestamp::now_utc(),
                invocation_id: constructor,
                consumed_fuel: 0,
            }];
            for n in 1..=25 {
                entries.push(OplogEntry::AgentInvocationSettled {
                    timestamp: Timestamp::now_utc(),
                    invocation_id: InvocationId(uuid::Uuid::from_u128(n as u128)),
                    consumed_fuel: 0,
                });
                if (n + 1) % cadence == 0 {
                    entries.push(OplogEntry::Snapshot {
                        timestamp: Timestamp::now_utc(),
                        state: golem_common::model::oplog::SnapshotState::Application {
                            data: OplogPayload::Inline(Box::new(vec![42])),
                            mime_type: "application/octet-stream".into(),
                        },
                        active_cards: vec![],
                        wallet_generation: 0,
                        filesystem_snapshot: None,
                        bootstrap: None,
                    });
                }
            }
            (1..).zip(entries).collect::<Vec<_>>()
        };
        let valid = history(10);
        assert!(matches!(
            ReplaySpan::from_history(&valid, RecoverySource::App, 25, constructor),
            Ok(Some(ReplaySpan::Snapshot { cut: 22, .. }))
        ));
        assert!(
            ReplaySpan::from_history(&history(5), RecoverySource::App, 25, constructor).is_err()
        );
        assert!(
            ReplaySpan::from_history(&valid[1..], RecoverySource::App, 25, constructor).is_err()
        );
    }

    #[test]
    fn replay_scan_evidence_rejects_bootstrap_only_and_full_fallback() {
        let span = ReplaySpan::Snapshot {
            cut: 87,
            bootstrap_initial: 1,
            bootstrap_snapshot: 0,
        };
        let mut observed = RecoveryCounts {
            initial_entries: 1,
            snapshot_entries: 14,
            compilations: 0,
            filesystem_restored: 0,
            filesystem_failed: 0,
        };
        assert!(span.check(&observed, 100, 104).is_ok());
        observed.snapshot_entries = 0;
        assert!(span.check(&observed, 100, 104).is_err());
        observed.initial_entries = 102;
        assert!(span.check(&observed, 100, 104).is_err());
        assert!(ReplaySpan::Full.check(&observed, 100, 104).is_ok());
    }
}

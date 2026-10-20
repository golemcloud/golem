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

use figment::Figment;
use figment::providers::{Format, Toml};
use golem_common::config::{
    ConfigExample, ConfigLoader, DbPostgresConfig, DbSqliteConfig, HasConfigExamples, RedisConfig,
    byte_size,
};
use golem_common::model::base64::Base64;
use golem_common::model::{
    DEFAULT_INVOCATION_RESULT_BLOOM_BITS, DEFAULT_INVOCATION_RESULT_BLOOM_HASHES,
    DEFAULT_RECENT_INVOCATION_RESULTS_CAPACITY, InvocationResultMembership, RetryConfig,
};
use golem_common::tracing::TracingConfig;
use golem_common::{SafeDisplay, grpc_uri};
use golem_service_base::clients::registry::GrpcRegistryServiceConfig;
use golem_service_base::clients::shard_manager::{GrpcShardManagerConfig, canonical_advertised_ip};
use golem_service_base::config::BlobStorageConfig;
use golem_service_base::grpc::client::GrpcClientConfig;
use golem_service_base::grpc::server::GrpcServerTlsConfig;
use golem_service_base::service::compiled_component::CompiledComponentServiceConfig;
use http::Uri;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::warn;

/// The shared global Golem executor configuration
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GolemConfig {
    pub tracing: TracingConfig,
    pub tracing_file_name_with_port: bool,
    pub key_value_storage: KeyValueStorageConfig,
    /// Retry policy applied to every key-value storage operation whose failure is classified as
    /// transient, whichever backend serves it. Without it a brief backend outage - a connection
    /// pool acquisition timeout, a dropped connection - surfaces to hot paths such as promise and
    /// agent status updates as a hard failure.
    #[serde(default = "default_key_value_storage_retry")]
    pub key_value_storage_retry: RetryConfig,
    /// Retry policy applied when scheduling or cancelling hits a briefly exhausted connection
    /// pool (a pool acquisition timeout). Those two panic once it is exhausted, because their
    /// entry points return no error for a caller to act on; the tick's own storage calls
    /// propagate their errors instead.
    #[serde(default = "default_scheduler_storage_retry")]
    pub scheduler_storage_retry: RetryConfig,
    /// Retry policy applied to SQL-backed indexed storage (oplog) operations when the connection
    /// pool is briefly exhausted (a pool acquisition timeout). Transient failures are retried so
    /// oplog commits do not crash the executor under load.
    #[serde(default = "default_indexed_storage_retry")]
    pub indexed_storage_retry: RetryConfig,
    pub scheduler_storage: SchedulerStorageConfig,
    pub indexed_storage: IndexedStorageConfig,
    pub blob_storage: BlobStorageConfig,
    pub limits: Limits,
    #[serde(default)]
    pub durable_stream: DurableStreamConfig,
    pub retry: RetryConfig,
    #[serde(with = "humantime_serde")]
    pub max_in_function_retry_delay: Duration,
    pub compiled_component_service: CompiledComponentServiceConfig,
    pub shard_manager: GrpcShardManagerConfig,
    pub oplog: OplogConfig,
    pub suspend: SuspendConfig,
    pub active_agents: ActiveAgentsConfig,
    #[serde(default)]
    pub agent_status_flush: AgentStatusFlushConfig,
    #[serde(default)]
    pub agent_status_checkpoint: AgentStatusCheckpointConfig,
    #[serde(default)]
    pub invocation_results: InvocationResultsConfig,
    pub scheduler: SchedulerConfig,
    pub public_worker_api: WorkerServiceGrpcConfig,
    pub memory: MemoryConfig,
    pub filesystem_storage: FilesystemStorageConfig,
    #[serde(default)]
    pub filesystem_snapshots: FilesystemSnapshotsConfig,
    #[serde(default)]
    pub resource_usage_metering: ResourceUsageMeteringConfig,
    pub rdbms: RdbmsConfig,
    pub resource_limits: ResourceLimitsConfig,
    pub component_cache: ComponentCacheConfig,
    pub agent_types_service: AgentTypesServiceConfig,
    pub environment_state_service: EnvironmentStateServiceConfig,
    pub direct_invocation_auth_cache: DirectInvocationAuthCacheConfig,
    #[serde(default)]
    pub read_only_cache: ReadOnlyCacheConfig,
    pub agent_webhooks_service: AgentWebhooksServiceConfig,
    pub registry_service: GrpcRegistryServiceConfig,
    pub quota_service: QuotaServiceConfig,
    pub engine: EngineConfig,
    pub grpc: GrpcApiConfig,
    pub http_client: HttpClientConfig,
    pub mcp_transport: golem_mcp_import::transport::Limits,
    pub max_websocket_connections: usize,
    pub agent_sockets: AgentSocketsConfig,
    /// The address every listener of this service binds to. `0.0.0.0` accepts IPv4 only; `::`
    /// accepts both IPv6 and IPv4.
    pub bind_address: IpAddr,
    pub http_port: u16,
    /// How often runtime/allocator metrics are sampled and refreshed into the
    /// gauges exposed on `/metrics`. Prometheus scrapes the rendered values
    /// independently; this is the in-process resolution.
    #[serde(with = "humantime_serde")]
    pub runtime_metrics_sampling_interval: Duration,
}

fn default_scheduler_storage_retry() -> RetryConfig {
    RetryConfig::max_attempts_3()
}

fn default_indexed_storage_retry() -> RetryConfig {
    RetryConfig::max_attempts_3()
}

pub fn default_key_value_storage_retry() -> RetryConfig {
    // Sized to outlast an AWS-side switchover rather than a momentary blip, because those are the
    // outages this policy exists to hide. Aurora promotes a reader to writer in high single-digit
    // to mid-tens of seconds, worst case around a minute; ElastiCache Multi-AZ promotes a replica
    // in around thirty. Roughly 93 seconds of backoff across these attempts covers both with
    // margin, and the delay is capped so the tail stays responsive once the new writer answers.
    //
    // The other half of this budget is `DbPostgresConfig::acquire_timeout`: an attempt against an
    // endpoint that blackholes packets, rather than one that refuses fast, costs that timeout
    // before the backoff below even starts.
    RetryConfig {
        max_attempts: 15,
        min_delay: Duration::from_millis(200),
        max_delay: Duration::from_secs(10),
        multiplier: 2.0,
        max_jitter_factor: Some(0.15),
    }
}

impl SafeDisplay for GolemConfig {
    fn to_safe_string(&self) -> String {
        use std::fmt::Write;

        let mut result = String::new();

        let _ = writeln!(&mut result, "tracing:");
        let _ = writeln!(&mut result, "{}", self.tracing.to_safe_string_indented());
        let _ = writeln!(
            &mut result,
            "tracing file name with port: {}",
            self.tracing_file_name_with_port
        );
        let _ = writeln!(&mut result, "key-value storage:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.key_value_storage.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "key-value storage retry:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.key_value_storage_retry.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "scheduler storage retry:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.scheduler_storage_retry.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "indexed storage retry:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.indexed_storage_retry.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "scheduler storage:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.scheduler_storage.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "indexed storage:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.indexed_storage.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "blob storage:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.blob_storage.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "limits:");
        let _ = writeln!(&mut result, "{}", self.limits.to_safe_string_indented());
        let _ = writeln!(&mut result, "durable stream:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.durable_stream.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "retry:");
        let _ = writeln!(&mut result, "{}", self.retry.to_safe_string_indented());
        let _ = writeln!(
            &mut result,
            "max in-function retry delay: {}s",
            self.max_in_function_retry_delay.as_secs()
        );
        let _ = writeln!(&mut result, "compiled component service:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.compiled_component_service.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "shard manager:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.shard_manager.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "oplog:");
        let _ = writeln!(&mut result, "{}", self.oplog.to_safe_string_indented());
        let _ = writeln!(&mut result, "suspend:");
        let _ = writeln!(&mut result, "{}", self.suspend.to_safe_string_indented());
        let _ = writeln!(&mut result, "active_agents:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.active_agents.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "agent_status_flush:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.agent_status_flush.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "agent_status_checkpoint:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.agent_status_checkpoint.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "invocation_results:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.invocation_results.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "scheduler:");
        let _ = writeln!(&mut result, "{}", self.scheduler.to_safe_string_indented());
        let _ = writeln!(&mut result, "public worker api:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.public_worker_api.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "memory:");
        let _ = writeln!(&mut result, "{}", self.memory.to_safe_string_indented());
        let _ = writeln!(&mut result, "filesystem storage:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.filesystem_storage.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "filesystem snapshots:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.filesystem_snapshots.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "resource usage metering:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.resource_usage_metering.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "rdbms:");
        let _ = writeln!(&mut result, "{}", self.rdbms.to_safe_string_indented());
        let _ = writeln!(&mut result, "resource limits:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.resource_limits.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "registry service:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.registry_service.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "quota service:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.quota_service.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "component cache:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.component_cache.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "project service:");
        let _ = writeln!(&mut result, "agent types service:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.agent_types_service.to_safe_string_indented()
        );

        let _ = writeln!(&mut result, "environment state service:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.environment_state_service.to_safe_string_indented()
        );

        let _ = writeln!(&mut result, "direct invocation auth cache:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.direct_invocation_auth_cache.to_safe_string_indented()
        );

        let _ = writeln!(&mut result, "read only cache:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.read_only_cache.to_safe_string_indented()
        );

        let _ = writeln!(&mut result, "agent webhooks service:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.agent_webhooks_service.to_safe_string_indented()
        );

        let _ = writeln!(&mut result, "engine:");
        let _ = writeln!(&mut result, "{}", self.engine.to_safe_string_indented());

        let _ = writeln!(&mut result, "grpc:");
        let _ = writeln!(&mut result, "{}", self.grpc.to_safe_string_indented());

        let _ = writeln!(&mut result, "http client:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.http_client.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "MCP transport: {:?}", self.mcp_transport);

        let _ = writeln!(
            &mut result,
            "max websocket connections: {}",
            self.max_websocket_connections
        );
        let _ = writeln!(&mut result, "agent sockets:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.agent_sockets.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "bind address: {}", self.bind_address);
        let _ = writeln!(&mut result, "HTTP port: {}", self.http_port);

        result
    }
}

impl Default for GolemConfig {
    fn default() -> Self {
        Self {
            tracing: TracingConfig::local_dev("worker-executor"),
            tracing_file_name_with_port: true,
            key_value_storage: KeyValueStorageConfig::default(),
            key_value_storage_retry: default_key_value_storage_retry(),
            scheduler_storage_retry: default_scheduler_storage_retry(),
            indexed_storage_retry: default_indexed_storage_retry(),
            scheduler_storage: SchedulerStorageConfig::default(),
            indexed_storage: IndexedStorageConfig::default(),
            blob_storage: BlobStorageConfig::default(),
            limits: Limits::default(),
            durable_stream: DurableStreamConfig::default(),
            retry: RetryConfig::max_attempts_3(),
            max_in_function_retry_delay: Duration::from_secs(20),
            compiled_component_service: CompiledComponentServiceConfig::default(),
            shard_manager: GrpcShardManagerConfig::default(),
            oplog: OplogConfig::default(),
            suspend: SuspendConfig::default(),
            scheduler: SchedulerConfig::default(),
            active_agents: ActiveAgentsConfig::default(),
            agent_status_flush: AgentStatusFlushConfig::default(),
            agent_status_checkpoint: AgentStatusCheckpointConfig::default(),
            invocation_results: InvocationResultsConfig::default(),
            public_worker_api: WorkerServiceGrpcConfig::default(),
            memory: MemoryConfig::default(),
            filesystem_storage: FilesystemStorageConfig::default(),
            filesystem_snapshots: FilesystemSnapshotsConfig::default(),
            resource_usage_metering: ResourceUsageMeteringConfig::default(),
            rdbms: RdbmsConfig::default(),
            resource_limits: ResourceLimitsConfig::default(),
            component_cache: ComponentCacheConfig::default(),
            agent_types_service: AgentTypesServiceConfig::default(),
            environment_state_service: EnvironmentStateServiceConfig::default(),
            direct_invocation_auth_cache: DirectInvocationAuthCacheConfig::default(),
            read_only_cache: ReadOnlyCacheConfig::default(),
            agent_webhooks_service: AgentWebhooksServiceConfig::default(),
            registry_service: {
                let default = GrpcRegistryServiceConfig::default();
                GrpcRegistryServiceConfig {
                    client_config: GrpcClientConfig {
                        request_timeout: Some(Duration::from_secs(30)),
                        ..default.client_config
                    },
                    ..default
                }
            },
            quota_service: QuotaServiceConfig::default(),
            engine: EngineConfig::default(),
            grpc: GrpcApiConfig::default(),
            http_client: HttpClientConfig::default(),
            mcp_transport: golem_mcp_import::transport::Limits::default(),
            max_websocket_connections: 100,
            agent_sockets: AgentSocketsConfig::default(),
            bind_address: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            http_port: 8082,
            runtime_metrics_sampling_interval: Duration::from_secs(5),
        }
    }
}

impl GolemConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        self.blob_storage.validate()?;
        self.mcp_transport.validate().map_err(anyhow::Error::msg)?;
        self.durable_stream.validate()?;
        self.invocation_results.validate()?;
        anyhow::ensure!(
            (1..=tokio::sync::Semaphore::MAX_PERMITS)
                .contains(&self.limits.max_concurrent_oplog_entry_reads),
            "limits.max_concurrent_oplog_entry_reads must be between 1 and {}",
            tokio::sync::Semaphore::MAX_PERMITS
        );
        if let Some(advertised_ip) = self.grpc.advertised_ip {
            let advertised_ip = canonical_advertised_ip(advertised_ip)
                .map_err(|error| anyhow::anyhow!("grpc.advertised_ip: {error}"))?;
            let bind_address = self.bind_address.to_canonical();
            anyhow::ensure!(
                !(advertised_ip.is_ipv6() && bind_address.is_ipv4()),
                "grpc.advertised_ip {advertised_ip} is an IPv6 address, but bind_address {bind_address} accepts IPv4 only; set bind_address to \"::\""
            );
            anyhow::ensure!(
                !(advertised_ip.is_ipv4()
                    && bind_address.is_ipv6()
                    && !bind_address.is_unspecified()),
                "grpc.advertised_ip {advertised_ip} is an IPv4 address, but bind_address {bind_address} accepts IPv6 only"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Limits {
    pub max_active_agents: usize,
    pub invocation_result_broadcast_capacity: usize,
    pub live_stream_event_broadcast_capacity: NonZeroUsize,
    pub max_concurrent_streams: u32,
    pub event_broadcast_capacity: usize,
    pub event_history_size: usize,
    pub fuel_to_borrow: u64,
    pub ephemeral_fuel_overdraft_multiplier: u64,
    #[serde(with = "humantime_serde")]
    pub epoch_interval: Duration,
    pub epoch_ticks: u64,
    pub max_oplog_query_pages_size: usize,
    pub max_oplog_search_scan_size: usize,
    /// Maximum encoded size of one oplog query page. A page always holds at least one entry.
    pub max_oplog_query_page_bytes: usize,
    /// Oplog query pages omit entries whose encoded size is larger than this. The oplog entry
    /// read returns them in full.
    pub max_inline_oplog_entry_size: usize,
    /// Maximum number of oplog entry reads that hold a full entry in memory at the same time.
    /// Further reads wait for a running read to end.
    pub max_concurrent_oplog_entry_reads: usize,
    pub max_invocation_context_stack_depth: usize,
    /// Maximum accepted payload bytes in each completion-buffered tool attachment direction.
    pub max_tool_attachment_bytes: usize,
    /// Optional wall-clock upper bound for a single guest invocation. When exceeded, the
    /// invocation fails like a trap (no invocation-finished marker is written) and normal
    /// retry handling applies. `None` (the default) leaves invocations unbounded.
    #[serde(with = "humantime_serde", default)]
    pub max_invocation_duration: Option<Duration>,
    /// Maximum time to drain active tail work after a guest export returns.
    #[serde(with = "humantime_serde")]
    pub tail_work_settle_timeout: Duration,
}

impl SafeDisplay for Limits {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();

        let _ = writeln!(&mut result, "max active agents: {}", self.max_active_agents);
        let _ = writeln!(
            &mut result,
            "invocation result broadcast capacity: {}",
            self.invocation_result_broadcast_capacity
        );
        let _ = writeln!(
            &mut result,
            "live stream event broadcast capacity: {}",
            self.live_stream_event_broadcast_capacity
        );
        let _ = writeln!(
            &mut result,
            "max concurrent streams: {}",
            self.max_concurrent_streams
        );
        let _ = writeln!(
            &mut result,
            "event broadcast capacity: {}",
            self.event_broadcast_capacity
        );
        let _ = writeln!(
            &mut result,
            "event history size: {}",
            self.event_history_size
        );
        let _ = writeln!(&mut result, "fuel to borrow: {}", self.fuel_to_borrow);
        let _ = writeln!(
            &mut result,
            "ephemeral fuel overdraft multiplier: {}",
            self.ephemeral_fuel_overdraft_multiplier
        );
        let _ = writeln!(
            &mut result,
            "epoch interval: {}",
            self.epoch_interval.as_secs()
        );
        let _ = writeln!(&mut result, "epoch ticks: {}", self.epoch_ticks);
        let _ = writeln!(
            &mut result,
            "max oplog query pages: {}",
            self.max_oplog_query_pages_size
        );
        let _ = writeln!(
            &mut result,
            "max oplog search scan size: {}",
            self.max_oplog_search_scan_size
        );
        let _ = writeln!(
            &mut result,
            "max oplog query page bytes: {}",
            self.max_oplog_query_page_bytes
        );
        let _ = writeln!(
            &mut result,
            "max inline oplog entry size: {}",
            self.max_inline_oplog_entry_size
        );
        let _ = writeln!(
            &mut result,
            "max concurrent oplog entry reads: {}",
            self.max_concurrent_oplog_entry_reads
        );
        let _ = writeln!(
            &mut result,
            "max invocation context stack depth: {}",
            self.max_invocation_context_stack_depth
        );
        let _ = writeln!(
            &mut result,
            "max tool attachment bytes: {}",
            self.max_tool_attachment_bytes
        );
        let _ = writeln!(
            &mut result,
            "max invocation duration: {:?}",
            self.max_invocation_duration
        );
        let _ = writeln!(
            &mut result,
            "tail work settle timeout: {:?}",
            self.tail_work_settle_timeout
        );

        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DurableStreamConfig {
    /// Maximum encoded payload size of one external Durable Streams read or append.
    #[serde(with = "byte_size::required")]
    pub external_batch_max_size: usize,
    #[serde(with = "humantime_serde")]
    pub lease_ttl: Duration,
    /// Delay before retrying unfinished stream recovery, never a healthy-attachment poll.
    #[serde(with = "humantime_serde")]
    pub reconciliation_interval: Duration,
    pub reconciliation_batch_size: usize,
    #[serde(with = "humantime_serde")]
    pub abandoned_prepare_after: Duration,
}

impl DurableStreamConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.external_batch_max_size > 0,
            "external durable stream batch limit must be non-zero"
        );
        anyhow::ensure!(
            self.lease_ttl
                == Duration::from_millis(
                    golem_common::base_model::durable_stream::STREAM_ATTACHMENT_LEASE_TTL_MILLIS,
                ),
            "durable stream lease TTL is fixed at 60 seconds in protocol v1"
        );
        anyhow::ensure!(
            self.abandoned_prepare_after
                == Duration::from_millis(
                    golem_common::base_model::durable_stream::STREAM_ATTACHMENT_ABANDONED_PREPARE_MILLIS,
                ),
            "durable stream abandoned-prepare threshold is fixed at 5 minutes in protocol v1"
        );
        anyhow::ensure!(
            !self.reconciliation_interval.is_zero() && self.reconciliation_batch_size > 0,
            "durable stream reconciliation settings must be non-zero"
        );
        Ok(())
    }
}

impl Default for DurableStreamConfig {
    fn default() -> Self {
        Self {
            external_batch_max_size: 8 * 1024 * 1024,
            lease_ttl: Duration::from_millis(
                golem_common::base_model::durable_stream::STREAM_ATTACHMENT_LEASE_TTL_MILLIS,
            ),
            reconciliation_interval: Duration::from_millis(
                golem_common::base_model::durable_stream::STREAM_ATTACHMENT_RECONCILIATION_INTERVAL_MILLIS,
            ),
            reconciliation_batch_size:
                golem_common::base_model::durable_stream::STREAM_ATTACHMENT_RECONCILIATION_BATCH_SIZE,
            abandoned_prepare_after: Duration::from_millis(
                golem_common::base_model::durable_stream::STREAM_ATTACHMENT_ABANDONED_PREPARE_MILLIS,
            ),
        }
    }
}

impl SafeDisplay for DurableStreamConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(
            &mut result,
            "external batch maximum size: {}",
            humansize::ISizeFormatter::new(self.external_batch_max_size, humansize::BINARY)
        );
        let _ = writeln!(&mut result, "lease TTL: {:?}", self.lease_ttl);
        let _ = writeln!(
            &mut result,
            "recovery retry interval: {:?}",
            self.reconciliation_interval
        );
        let _ = writeln!(
            &mut result,
            "reconciliation batch size: {}",
            self.reconciliation_batch_size
        );
        let _ = writeln!(
            &mut result,
            "abandoned prepare after: {:?}",
            self.abandoned_prepare_after
        );
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GrpcApiConfig {
    pub port: u16,
    /// The IP address the shard manager and the worker services use to reach this executor. When
    /// not set, the shard manager uses the source IP of the executor's requests, which is wrong
    /// where the network translates source addresses.
    #[serde(default)]
    pub advertised_ip: Option<IpAddr>,
    pub tls: GrpcServerTlsConfig,
    #[serde(default = "default_grpc_max_message_size")]
    pub max_message_size: usize,
}

fn default_grpc_max_message_size() -> usize {
    32 * 1024 * 1024
}

impl SafeDisplay for GrpcApiConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();

        let _ = writeln!(&mut result, "port: {}", self.port);
        if let Some(advertised_ip) = &self.advertised_ip {
            let _ = writeln!(&mut result, "advertised IP: {advertised_ip}");
        }
        let _ = writeln!(&mut result, "max_message_size: {}", self.max_message_size);

        let _ = writeln!(&mut result, "tls:");
        let _ = writeln!(&mut result, "{}", self.tls.to_safe_string_indented());

        result
    }
}

impl Default for GrpcApiConfig {
    fn default() -> Self {
        Self {
            port: 9093,
            advertised_ip: None,
            tls: GrpcServerTlsConfig::disabled(),
            max_message_size: default_grpc_max_message_size(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerServiceGrpcConfig {
    pub host: String,
    pub port: u16,
    #[serde(flatten)]
    pub client_config: GrpcClientConfig,
}

impl WorkerServiceGrpcConfig {
    pub fn uri(&self) -> Uri {
        grpc_uri(&self.host, self.port, self.client_config.tls_enabled())
    }
}

impl SafeDisplay for WorkerServiceGrpcConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "host: {}", self.host);
        let _ = writeln!(&mut result, "port: {}", self.port);
        let _ = writeln!(&mut result, "{}", self.client_config.to_safe_string());
        result
    }
}

impl Default for WorkerServiceGrpcConfig {
    fn default() -> Self {
        Self {
            host: "localhost".to_string(),
            port: 9007,
            client_config: GrpcClientConfig {
                retries_on_unavailable: RetryConfig::max_attempts_5(),
                connect_timeout: Duration::from_secs(10),
                ..Default::default()
            },
        }
    }
}

impl GolemConfig {
    pub fn from_file(path: &str) -> Self {
        Figment::new()
            .merge(Toml::file(path))
            .extract()
            .expect("Failed to parse config")
    }

    pub fn http_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind_address, self.http_port)
    }

    pub fn grpc_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind_address, self.grpc.port)
    }

    pub fn add_port_to_tracing_file_name_if_enabled(&mut self) {
        if self.tracing_file_name_with_port
            && let Some(file_name) = &self.tracing.file_name
        {
            let elems: Vec<&str> = file_name.split('.').collect();
            self.tracing.file_name = {
                if elems.len() == 2 {
                    Some(format!("{}.{}.{}", elems[0], self.grpc.port, elems[1]))
                } else {
                    Some(format!("{}.{}", file_name, self.grpc.port))
                }
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SuspendConfig {
    #[serde(with = "humantime_serde")]
    pub suspend_after: Duration,
    #[serde(with = "humantime_serde")]
    pub ephemeral_max_sleep: Duration,
    #[serde(with = "humantime_serde")]
    pub wait_suspend_grace: Duration,
    #[serde(with = "humantime_serde")]
    pub wait_suspend_check_interval: Duration,
    #[serde(with = "humantime_serde")]
    pub rpc_suspend_after: Duration,
    #[serde(with = "humantime_serde")]
    pub rpc_resume_after: Duration,
}

impl SafeDisplay for SuspendConfig {
    fn to_safe_string(&self) -> String {
        format!(
            "suspend after: {:?}, ephemeral max sleep: {:?}, wait suspend grace: {:?}, wait suspend check interval: {:?}, RPC suspend after: {:?}, RPC resume after: {:?}",
            self.suspend_after,
            self.ephemeral_max_sleep,
            self.wait_suspend_grace,
            self.wait_suspend_check_interval,
            self.rpc_suspend_after,
            self.rpc_resume_after
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActiveAgentsConfig {
    pub drop_when_full: f64,
    #[serde(with = "humantime_serde")]
    pub ttl: Duration,
}

impl SafeDisplay for ActiveAgentsConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "drop when full: {}", self.drop_when_full);
        let _ = writeln!(&mut result, "ttl: {:?}", self.ttl);
        result
    }
}

/// Access of agent code to `wasi:sockets` (TCP, UDP and IP name lookup, P2 and P3).
///
/// When `enabled` is `false`, every socket connect and bind fails with `access-denied` and every
/// name lookup fails with `permanent-resolver-failure`. The host-side clients that agents use
/// through `wasi:http`, `golem:websocket`, `golem:rdbms`, durable streams and MCP do not depend
/// on this setting.
///
/// When `enabled` is `true`, agent code can connect to any address that the executor can reach,
/// including loopback and private addresses of the deployment. The `network` permission of the
/// agent's cards matches host strings only and does not restrict address ranges.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AgentSocketsConfig {
    pub enabled: bool,
}

impl SafeDisplay for AgentSocketsConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "enabled: {}", self.enabled);
        result
    }
}

/// Controls how the cached `AgentStatusRecord` blob is written back to the KV store.
///
/// When `enabled`, the blob is no longer written on every oplog commit; instead the worker is
/// marked dirty and a single background sweeper coalesces the writes, flushing each dirty worker
/// at most once per `interval`. The `RunningWorkers` recovery index is always updated
/// synchronously (it is the authoritative resume index after a crash/reshard) regardless of this
/// setting. When `enabled` is `false`, the blob is written synchronously on every status change
/// (the historical behaviour), still going through the same flush code path.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentStatusFlushConfig {
    /// Whether background-batched blob flushing is enabled.
    pub enabled: bool,
    /// How often the background sweeper runs (and therefore the maximum staleness of a dirty
    /// worker's cached blob). Ignored when `enabled` is `false`.
    #[serde(with = "humantime_serde")]
    pub interval: Duration,
    /// Maximum number of workers flushed concurrently in a single sweeper tick.
    pub max_concurrency: usize,
}

impl SafeDisplay for AgentStatusFlushConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "enabled: {}", self.enabled);
        let _ = writeln!(&mut result, "interval: {:?}", self.interval);
        let _ = writeln!(&mut result, "max concurrency: {}", self.max_concurrency);
        result
    }
}

impl Default for AgentStatusFlushConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval: Duration::from_secs(1),
            max_concurrency: 128,
        }
    }
}

/// Controls the bounded in-memory and physical invocation-result lookup structures.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InvocationResultsConfig {
    /// Maximum number of recent invocation results retained exactly in agent status.
    pub recent_capacity: usize,
    /// Number of bits in the persistent invocation-result Bloom filter.
    pub bloom_bits: usize,
    /// Number of hash probes used by the persistent invocation-result Bloom filter.
    pub bloom_hashes: u8,
    /// Maximum number of oplog entries processed by one physical-index catch-up step.
    pub physical_index_catch_up_chunk_size: u64,
    /// Maximum number of invocation results hydrated from the oplog and retained in memory.
    pub hydrated_cache_capacity: usize,
}

impl InvocationResultsConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.bloom_bits > 0,
            "invocation result Bloom filter must not be empty"
        );
        anyhow::ensure!(
            self.bloom_hashes > 0,
            "invocation result Bloom filter must use at least one hash"
        );
        anyhow::ensure!(
            self.physical_index_catch_up_chunk_size > 0,
            "invocation result physical-index catch-up chunk size must be at least one"
        );
        Ok(())
    }

    pub fn membership(&self) -> InvocationResultMembership {
        InvocationResultMembership::new(self.recent_capacity, self.bloom_bits, self.bloom_hashes)
    }
}

impl SafeDisplay for InvocationResultsConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "recent capacity: {}", self.recent_capacity);
        let _ = writeln!(&mut result, "bloom bits: {}", self.bloom_bits);
        let _ = writeln!(&mut result, "bloom hashes: {}", self.bloom_hashes);
        let _ = writeln!(
            &mut result,
            "physical index catch-up chunk size: {}",
            self.physical_index_catch_up_chunk_size
        );
        let _ = writeln!(
            &mut result,
            "hydrated cache capacity: {}",
            self.hydrated_cache_capacity
        );
        result
    }
}

impl Default for InvocationResultsConfig {
    fn default() -> Self {
        Self {
            recent_capacity: DEFAULT_RECENT_INVOCATION_RESULTS_CAPACITY,
            bloom_bits: DEFAULT_INVOCATION_RESULT_BLOOM_BITS,
            bloom_hashes: DEFAULT_INVOCATION_RESULT_BLOOM_HASHES,
            physical_index_catch_up_chunk_size: 1024,
            hydrated_cache_capacity: 1024,
        }
    }
}

/// Controls the *clean* cached `AgentStatusRecord` checkpoint.
///
/// The checkpoint is a separate copy of the status written only at structurally clean boundaries
/// (snapshot save, throttled idle) where no jumpable oplog region is open, and is never advanced by
/// the background flusher. It lets a status recompute fold forward from a baseline that predates any
/// later jump region instead of re-reading the whole oplog from index 1 (the previous behaviour on
/// every jump-induced detach). When `enabled` is `false`, no checkpoint is written and recompute
/// falls back to a full from-scratch fold.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentStatusCheckpointConfig {
    /// Whether clean status checkpoints are written.
    pub enabled: bool,
    /// Minimum number of oplog entries that must have been appended since the last checkpoint before
    /// a throttled (idle-boundary) checkpoint is written. Snapshot-aligned checkpoints bypass this
    /// throttle. A worker that has never been checkpointed is always eligible.
    pub min_oplog_delta: u64,
}

impl SafeDisplay for AgentStatusCheckpointConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "enabled: {}", self.enabled);
        let _ = writeln!(&mut result, "min oplog delta: {}", self.min_oplog_delta);
        result
    }
}

impl Default for AgentStatusCheckpointConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_oplog_delta: 1000,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SchedulerConfig {
    #[serde(with = "humantime_serde")]
    pub refresh_interval: Duration,
    pub claim_batch_size: u32,
    #[serde(with = "humantime_serde")]
    pub lease_ttl: Duration,
    pub max_batches_per_tick: u32,
    pub max_concurrent_action_processing: u32,
}

impl SafeDisplay for SchedulerConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "refresh interval: {:?}", self.refresh_interval);
        let _ = writeln!(&mut result, "claim batch size: {}", self.claim_batch_size);
        let _ = writeln!(&mut result, "lease ttl: {:?}", self.lease_ttl);
        let _ = writeln!(
            &mut result,
            "max batches per tick: {}",
            self.max_batches_per_tick
        );
        let _ = writeln!(
            &mut result,
            "max concurrent action processing: {}",
            self.max_concurrent_action_processing
        );
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OplogConfig {
    pub max_operations_before_commit: u64,
    pub max_operations_before_commit_ephemeral: u64,
    pub max_payload_size: usize,
    pub indexed_storage_layers: usize,
    pub blob_storage_layers: usize,
    pub entry_count_limit: u64,
    #[serde(with = "humantime_serde")]
    pub archive_interval: Duration,
    pub default_snapshotting: SnapshotPolicy,
    pub oplog_processor_snapshotting: SnapshotPolicy,
    /// Maximum number of oplog commits before the ForwardingOplog flushes
    /// buffered entries to oplog processor plugins.
    pub plugin_max_commit_count: usize,
    /// Maximum elapsed time before the ForwardingOplog flushes buffered
    /// entries to oplog processor plugins.
    #[serde(with = "humantime_serde")]
    pub plugin_max_elapsed_time: Duration,
    /// When true, wraps the oplog service with a per-account rate-limiting layer that
    /// throttles `add` calls according to each account's plan limit
    /// (`oplog_writes_per_second`). Defaults to false (disabled).
    #[serde(default)]
    pub oplog_rate_limit_enabled: bool,
    /// Controls the background sweep that archives the oplogs of agents which have gone quiet.
    pub sweep: OplogSweepConfig,
}

impl SafeDisplay for OplogConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(
            &mut result,
            "max operations before commit: {}",
            self.max_operations_before_commit
        );
        let _ = writeln!(
            &mut result,
            "max operations before commit for ephemerals: {}",
            self.max_operations_before_commit_ephemeral
        );
        let _ = writeln!(&mut result, "max payload size: {}", self.max_payload_size);
        let _ = writeln!(
            &mut result,
            "indexed storage layers: {}",
            self.indexed_storage_layers
        );
        let _ = writeln!(
            &mut result,
            "blob storage layers: {}",
            self.blob_storage_layers
        );
        let _ = writeln!(&mut result, "entry count limit: {}", self.entry_count_limit);
        let _ = writeln!(&mut result, "archive interval: {:?}", self.archive_interval);
        let _ = writeln!(&mut result, "default snapshotting:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.default_snapshotting.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "oplog processor snapshotting:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.oplog_processor_snapshotting.to_safe_string_indented()
        );
        let _ = writeln!(
            &mut result,
            "plugin max commit count: {}",
            self.plugin_max_commit_count
        );
        let _ = writeln!(
            &mut result,
            "plugin max elapsed time: {:?}",
            self.plugin_max_elapsed_time
        );
        let _ = writeln!(
            &mut result,
            "oplog rate limit enabled: {}",
            self.oplog_rate_limit_enabled
        );
        let _ = writeln!(&mut result, "sweep:");
        let _ = writeln!(&mut result, "{}", self.sweep.to_safe_string());
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "config")]
pub enum KeyValueStorageConfig {
    Redis(RedisConfig),
    Postgres(KeyValueStoragePostgresConfig),
    NamespaceRouted(KeyValueStorageNamespaceRoutedConfig),
    Sqlite(DbSqliteConfig),
    MultiSqlite(KeyValueStorageMultiSqliteConfig),
    InMemory(KeyValueStorageInMemoryConfig),
}

impl SafeDisplay for KeyValueStorageConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        match self {
            KeyValueStorageConfig::Redis(inner) => {
                let _ = writeln!(&mut result, "redis:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            KeyValueStorageConfig::Postgres(inner) => {
                let _ = writeln!(&mut result, "postgres:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            KeyValueStorageConfig::NamespaceRouted(inner) => {
                let _ = writeln!(&mut result, "namespace-routed:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            KeyValueStorageConfig::Sqlite(inner) => {
                let _ = writeln!(&mut result, "sqlite:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            KeyValueStorageConfig::MultiSqlite(inner) => {
                let _ = writeln!(&mut result, "multi-sqlite:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            KeyValueStorageConfig::InMemory(inner) => {
                let _ = writeln!(&mut result, "in-memory:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
        }
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeyValueStoragePostgresConfig {
    #[serde(flatten)]
    pub postgres: DbPostgresConfig,
}

impl SafeDisplay for KeyValueStoragePostgresConfig {
    fn to_safe_string(&self) -> String {
        self.postgres.to_safe_string()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeyValueStorageNamespaceRoutedConfig {
    pub cache: KeyValueStorageInnerConfig,
    pub persistent: KeyValueStorageInnerConfig,
}

impl SafeDisplay for KeyValueStorageNamespaceRoutedConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "cache:");
        let _ = writeln!(&mut result, "{}", self.cache.to_safe_string_indented());
        let _ = writeln!(&mut result, "persistent:");
        let _ = writeln!(&mut result, "{}", self.persistent.to_safe_string_indented());
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "config")]
pub enum KeyValueStorageInnerConfig {
    Redis(RedisConfig),
    Postgres(KeyValueStoragePostgresConfig),
    Sqlite(DbSqliteConfig),
    MultiSqlite(KeyValueStorageMultiSqliteConfig),
    InMemory(KeyValueStorageInMemoryConfig),
}

impl SafeDisplay for KeyValueStorageInnerConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        match self {
            KeyValueStorageInnerConfig::Redis(inner) => {
                let _ = writeln!(&mut result, "redis:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            KeyValueStorageInnerConfig::Postgres(inner) => {
                let _ = writeln!(&mut result, "postgres:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            KeyValueStorageInnerConfig::Sqlite(inner) => {
                let _ = writeln!(&mut result, "sqlite:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            KeyValueStorageInnerConfig::MultiSqlite(inner) => {
                let _ = writeln!(&mut result, "multi-sqlite:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            KeyValueStorageInnerConfig::InMemory(inner) => {
                let _ = writeln!(&mut result, "in-memory:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
        }
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeyValueStorageMultiSqliteConfig {
    pub root_dir: PathBuf,
    pub max_connections: u32,
    pub foreign_keys: bool,
}

impl SafeDisplay for KeyValueStorageMultiSqliteConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "root dir: {}", self.root_dir.display());
        let _ = writeln!(&mut result, "max connections: {}", self.max_connections);
        let _ = writeln!(&mut result, "foreign keys: {}", self.foreign_keys);
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeyValueStorageInMemoryConfig {}

impl SafeDisplay for KeyValueStorageInMemoryConfig {
    fn to_safe_string(&self) -> String {
        "".to_string()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "config")]
pub enum SchedulerStorageConfig {
    Postgres(SchedulerStoragePostgresConfig),
    Sqlite(DbSqliteConfig),
    InMemory(SchedulerStorageInMemoryConfig),
}

impl SafeDisplay for SchedulerStorageConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        match self {
            SchedulerStorageConfig::Postgres(inner) => {
                let _ = writeln!(&mut result, "postgres:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            SchedulerStorageConfig::Sqlite(inner) => {
                let _ = writeln!(&mut result, "sqlite:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            SchedulerStorageConfig::InMemory(inner) => {
                let _ = writeln!(&mut result, "in-memory:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
        }
        result
    }
}

impl Default for SchedulerStorageConfig {
    fn default() -> Self {
        Self::Sqlite(DbSqliteConfig {
            database: "../data/worker-executor-scheduler-storage.db".to_string(),
            max_connections: 10,
            foreign_keys: false,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SchedulerStoragePostgresConfig {
    #[serde(flatten)]
    pub postgres: DbPostgresConfig,
}

impl SafeDisplay for SchedulerStoragePostgresConfig {
    fn to_safe_string(&self) -> String {
        self.postgres.to_safe_string()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct SchedulerStorageInMemoryConfig {}

impl SafeDisplay for SchedulerStorageInMemoryConfig {
    fn to_safe_string(&self) -> String {
        "".to_string()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "config")]
pub enum IndexedStorageConfig {
    KVStoreRedis(IndexedStorageKVStoreRedisConfig),
    Redis(RedisConfig),
    Postgres(IndexedStoragePostgresConfig),
    KVStoreSqlite(IndexedStorageKVStoreSqliteConfig),
    KVStoreMultiSqlite(IndexedStorageKVStoreMultiSqliteConfig),
    Sqlite(DbSqliteConfig),
    MultiSqlite(IndexedStorageMultiSqliteConfig),
    InMemory(IndexedStorageInMemoryConfig),
}

impl SafeDisplay for IndexedStorageConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        match self {
            IndexedStorageConfig::KVStoreRedis(inner) => {
                let _ = writeln!(&mut result, "redis kv-store:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            IndexedStorageConfig::Redis(inner) => {
                let _ = writeln!(&mut result, "redis:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            IndexedStorageConfig::Postgres(inner) => {
                let _ = writeln!(&mut result, "postgres:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            IndexedStorageConfig::KVStoreSqlite(inner) => {
                let _ = writeln!(&mut result, "sqlite kv-store:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            IndexedStorageConfig::KVStoreMultiSqlite(inner) => {
                let _ = writeln!(&mut result, "multi-sqlite kv-store:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            IndexedStorageConfig::Sqlite(inner) => {
                let _ = writeln!(&mut result, "sqlite:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            IndexedStorageConfig::MultiSqlite(inner) => {
                let _ = writeln!(&mut result, "multi-sqlite:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
            IndexedStorageConfig::InMemory(inner) => {
                let _ = writeln!(&mut result, "in-memory:");
                let _ = writeln!(&mut result, "{}", inner.to_safe_string_indented());
            }
        }
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IndexedStorageKVStoreRedisConfig {}

impl SafeDisplay for IndexedStorageKVStoreRedisConfig {
    fn to_safe_string(&self) -> String {
        "".to_string()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IndexedStorageKVStoreSqliteConfig {}

impl SafeDisplay for IndexedStorageKVStoreSqliteConfig {
    fn to_safe_string(&self) -> String {
        "".to_string()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IndexedStorageKVStoreMultiSqliteConfig {}

impl SafeDisplay for IndexedStorageKVStoreMultiSqliteConfig {
    fn to_safe_string(&self) -> String {
        "".to_string()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IndexedStorageMultiSqliteConfig {
    pub root_dir: PathBuf,
    pub max_connections: u32,
    pub foreign_keys: bool,
}

impl SafeDisplay for IndexedStorageMultiSqliteConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "root dir: {}", self.root_dir.display());
        let _ = writeln!(&mut result, "max connections: {}", self.max_connections);
        let _ = writeln!(&mut result, "foreign keys: {}", self.foreign_keys);
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IndexedStorageInMemoryConfig {}

impl SafeDisplay for IndexedStorageInMemoryConfig {
    fn to_safe_string(&self) -> String {
        "".to_string()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IndexedStoragePostgresConfig {
    #[serde(flatten)]
    pub postgres: DbPostgresConfig,
    #[serde(default = "default_indexed_storage_postgres_drop_prefix_delete_batch_size")]
    pub drop_prefix_delete_batch_size: u64,
    #[serde(default)]
    pub max_concurrent_ops: Option<u32>,
}

impl SafeDisplay for IndexedStoragePostgresConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "{}", self.postgres.to_safe_string_indented());
        let _ = writeln!(
            &mut result,
            "drop prefix delete batch size: {}",
            self.drop_prefix_delete_batch_size
        );
        let _ = writeln!(
            &mut result,
            "max concurrent ops: {:?}",
            self.max_concurrent_ops
        );
        result
    }
}

impl IndexedStoragePostgresConfig {
    pub fn new(postgres: DbPostgresConfig) -> Self {
        Self {
            postgres,
            drop_prefix_delete_batch_size:
                default_indexed_storage_postgres_drop_prefix_delete_batch_size(),
            max_concurrent_ops: None,
        }
    }
}

fn default_indexed_storage_postgres_drop_prefix_delete_batch_size() -> u64 {
    1024
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemoryConfig {
    pub system_memory_override: Option<u64>,
    pub worker_memory_ratio: f64,
    /// Multiplier applied to a component's `component_size` when reserving its
    /// compiled-module memory with the admission gate, charged once per resident
    /// component (shared across all its workers) rather than per worker.
    pub component_size_coefficient: f64,
    /// Whether the measured-headroom admission gate is active. Requires the
    /// executor to own its memory environment (its own cgroup/process), as in a
    /// production pod. Disable in shared environments — such as the in-process
    /// test harness — where the probe cannot isolate this executor's footprint
    /// from co-resident processes.
    pub enable_measured_admission: bool,
    #[serde(with = "humantime_serde")]
    pub acquire_retry_delay: Duration,
    pub oom_retry_config: RetryConfig,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ResourceUsageMeteringConfig {
    /// Measures Wasmtime fuel and exports it as compute usage. When disabled, cumulative fuel is
    /// explicitly unlimited and invocation results report zero consumed fuel.
    pub compute: bool,
    /// Measures allocated linear-memory byte-time. Memory limits and admission remain enabled.
    pub memory: bool,
    /// Measures authoritative filesystem allocated-byte-time. Filesystem quotas and pressure
    /// recovery remain enabled.
    pub filesystem: bool,
}

impl ResourceUsageMeteringConfig {
    pub const fn all_enabled() -> Self {
        Self {
            compute: true,
            memory: true,
            filesystem: true,
        }
    }

    pub const fn any_byte_time_enabled(self) -> bool {
        self.memory || self.filesystem
    }
}

impl GolemConfig {
    pub(crate) fn effective_resource_usage_metering(&self) -> ResourceUsageMeteringConfig {
        ResourceUsageMeteringConfig {
            filesystem: self.resource_usage_metering.filesystem
                && matches!(
                    self.filesystem_storage.mode,
                    FilesystemStorageMode::ManagedXfs { .. }
                ),
            ..self.resource_usage_metering
        }
    }
}

impl SafeDisplay for ResourceUsageMeteringConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "compute: {}", self.compute);
        let _ = writeln!(&mut result, "memory: {}", self.memory);
        let _ = writeln!(&mut result, "filesystem: {}", self.filesystem);
        result
    }
}

impl MemoryConfig {
    /// The admission policy for the measured-headroom gate. Reuses
    /// `worker_memory_ratio` as the usable fraction of the measured limit (the
    /// host keeps the remainder).
    pub(crate) fn admission_policy(
        &self,
    ) -> crate::services::active_agents::admission::AdmissionPolicy {
        crate::services::active_agents::admission::AdmissionPolicy {
            usable_ratio: self.worker_memory_ratio,
        }
    }
}

impl SafeDisplay for MemoryConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        if let Some(ovrd) = &self.system_memory_override {
            let _ = writeln!(&mut result, "system memory override: {ovrd}");
        }
        let _ = writeln!(
            &mut result,
            "worker memory ratio: {}",
            self.worker_memory_ratio
        );
        let _ = writeln!(
            &mut result,
            "component size coefficient: {}",
            self.component_size_coefficient
        );
        let _ = writeln!(
            &mut result,
            "measured admission enabled: {}",
            self.enable_measured_admission
        );
        let _ = writeln!(
            &mut result,
            "acquire retry delay: {:?}",
            self.acquire_retry_delay
        );
        let _ = writeln!(&mut result, "oom retry config:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.oom_retry_config.to_safe_string_indented()
        );

        result
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct RdbmsConfig {
    pub pool: RdbmsPoolConfig,
    pub query: RdbmsQueryConfig,
}

impl SafeDisplay for RdbmsConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "pool:");
        let _ = writeln!(&mut result, "{}", self.pool.to_safe_string_indented());
        let _ = writeln!(&mut result, "query:");
        let _ = writeln!(&mut result, "{}", self.query.to_safe_string_indented());
        result
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct RdbmsQueryConfig {
    pub query_batch: usize,
}

impl SafeDisplay for RdbmsQueryConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "batch size: {}", self.query_batch);
        result
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct RdbmsPoolConfig {
    pub max_connections: u32,
    #[serde(with = "humantime_serde")]
    pub eviction_ttl: Duration,
    #[serde(with = "humantime_serde")]
    pub eviction_period: Duration,
    #[serde(with = "humantime_serde")]
    pub acquire_timeout: Duration,
}

impl SafeDisplay for RdbmsPoolConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "max connections: {}", self.max_connections);
        let _ = writeln!(&mut result, "eviction ttl: {:?}", self.eviction_ttl);
        let _ = writeln!(&mut result, "eviction period: {:?}", self.eviction_period);
        let _ = writeln!(&mut result, "acquire timeout: {:?}", self.acquire_timeout);
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "config")]
pub enum ResourceLimitsConfig {
    Grpc(ResourceLimitsGrpcConfig),
    Disabled(ResourceLimitsDisabledConfig),
}

impl SafeDisplay for ResourceLimitsConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        match self {
            ResourceLimitsConfig::Grpc(grpc) => {
                let _ = writeln!(&mut result, "grpc:");
                let _ = writeln!(&mut result, "{}", grpc.to_safe_string_indented());
            }
            ResourceLimitsConfig::Disabled(_) => {
                let _ = writeln!(&mut result, "disabled");
            }
        }
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResourceLimitsGrpcConfig {
    #[serde(with = "humantime_serde")]
    pub batch_update_interval: Duration,
    /// How long a cached account entry may go without a server refresh before
    /// it is considered stale.
    #[serde(with = "humantime_serde")]
    pub limit_refresh_interval: Duration,
}

impl SafeDisplay for ResourceLimitsGrpcConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(
            &mut result,
            "batch update interval: {:?}",
            self.batch_update_interval
        );
        let _ = writeln!(
            &mut result,
            "limit refresh interval: {:?}",
            self.limit_refresh_interval
        );
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResourceLimitsDisabledConfig {}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ComponentCacheConfig {
    pub max_capacity: usize,
    pub max_metadata_capacity: usize,
    pub max_resolved_component_capacity: usize,
    /// Maximum number of local component compile fallback attempts allowed to
    /// run concurrently on this executor. This bounds the transient working set
    /// used after both the in-process cache and compiled artifact store miss.
    /// `0` means unlimited.
    pub max_concurrent_compilations: usize,
    #[serde(with = "humantime_serde")]
    pub time_to_idle: Duration,
}

impl SafeDisplay for ComponentCacheConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "max capacity: {}", self.max_capacity);
        let _ = writeln!(
            &mut result,
            "max metadata capacity: {}",
            self.max_metadata_capacity
        );
        let _ = writeln!(
            &mut result,
            "max resolved component capacity: {}",
            self.max_resolved_component_capacity
        );
        let _ = writeln!(
            &mut result,
            "max concurrent compilations: {}",
            self.max_concurrent_compilations
        );
        let _ = writeln!(&mut result, "time to idle: {:?}", self.time_to_idle);
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "config")]
pub enum AgentTypesServiceConfig {
    Grpc(AgentTypesServiceGrpcConfig),
    Local(AgentTypesServiceLocalConfig),
}

impl SafeDisplay for AgentTypesServiceConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        match self {
            AgentTypesServiceConfig::Grpc(grpc) => {
                let _ = writeln!(&mut result, "grpc:");
                let _ = writeln!(&mut result, "{}", grpc.to_safe_string_indented());
            }
            AgentTypesServiceConfig::Local(_) => {
                let _ = writeln!(&mut result, "local");
            }
        }
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentTypesServiceGrpcConfig {
    #[serde(with = "humantime_serde")]
    pub cache_time_to_idle: Duration,
}

impl SafeDisplay for AgentTypesServiceGrpcConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(
            &mut result,
            "cache time to idle: {:?}",
            self.cache_time_to_idle
        );
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentTypesServiceLocalConfig {}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnvironmentStateServiceConfig {
    pub cache_capacity: usize,
    pub cache_ttl: Duration,
    #[serde(with = "humantime_serde")]
    pub cache_eviction_interval: Duration,
}

impl Default for EnvironmentStateServiceConfig {
    fn default() -> Self {
        Self {
            cache_capacity: 1000,
            cache_ttl: Duration::from_mins(5),
            cache_eviction_interval: Duration::from_mins(1),
        }
    }
}

impl SafeDisplay for EnvironmentStateServiceConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "cache_capacity: {}", self.cache_capacity);
        let _ = writeln!(&mut result, "cache_ttl: {:?}", self.cache_ttl);
        let _ = writeln!(
            &mut result,
            "cache_eviction_interval: {:?}",
            self.cache_eviction_interval
        );
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DirectInvocationAuthCacheConfig {
    pub cache_capacity: usize,
    #[serde(with = "humantime_serde")]
    pub cache_ttl: Duration,
    #[serde(with = "humantime_serde")]
    pub cache_eviction_interval: Duration,
}

impl Default for DirectInvocationAuthCacheConfig {
    fn default() -> Self {
        Self {
            cache_capacity: 1024,
            cache_ttl: Duration::from_mins(5),
            cache_eviction_interval: Duration::from_mins(1),
        }
    }
}

impl SafeDisplay for DirectInvocationAuthCacheConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "cache_capacity: {}", self.cache_capacity);
        let _ = writeln!(&mut result, "cache_ttl: {:?}", self.cache_ttl);
        let _ = writeln!(
            &mut result,
            "cache_eviction_interval: {:?}",
            self.cache_eviction_interval
        );
        result
    }
}

/// Per-worker read-only method result cache configuration.
///
/// `max_entry_age` is the background eviction TTL, independent of the
/// per-method `CachePolicy::Ttl` semantic expiry.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadOnlyCacheConfig {
    pub cache_capacity: usize,
    #[serde(with = "humantime_serde")]
    pub max_entry_age: Duration,
    #[serde(with = "humantime_serde")]
    pub cache_eviction_interval: Duration,
}

impl Default for ReadOnlyCacheConfig {
    fn default() -> Self {
        Self {
            cache_capacity: 256,
            max_entry_age: Duration::from_secs(2 * 60 * 60),
            cache_eviction_interval: Duration::from_secs(60),
        }
    }
}

impl SafeDisplay for ReadOnlyCacheConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "cache_capacity: {}", self.cache_capacity);
        let _ = writeln!(&mut result, "max_entry_age: {:?}", self.max_entry_age);
        let _ = writeln!(
            &mut result,
            "cache_eviction_interval: {:?}",
            self.cache_eviction_interval
        );
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentWebhooksServiceConfig {
    pub use_https_for_webhook_url: bool,
    pub hmac_key: Base64,
}

impl Default for AgentWebhooksServiceConfig {
    fn default() -> Self {
        Self {
            use_https_for_webhook_url: true,
            hmac_key: Base64(vec![
                0x2b, 0x7e, 0x02, 0xa3, 0x8a, 0x51, 0x30, 0x39, 0x7b, 0x74, 0x1d, 0xdc, 0x60, 0x1f,
                0xb5, 0xfc, 0xdd, 0x09, 0xde, 0xd3, 0x33, 0x25, 0x62, 0x38, 0x17, 0x23, 0xcd, 0x3a,
                0xc9, 0x86, 0x1e, 0x41,
            ]),
        }
    }
}

impl SafeDisplay for AgentWebhooksServiceConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(
            &mut result,
            "use_https_for_webhook_url: {:?}",
            self.use_https_for_webhook_url
        );
        let _ = writeln!(&mut result, "hmac_key: *******");
        result
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", content = "config")]
#[derive(Default)]
pub enum SnapshotPolicy {
    #[default]
    Disabled,
    Periodic {
        #[serde(with = "humantime_serde")]
        period: Duration,
    },
    EveryNInvocation {
        count: u16,
    },
}

impl SnapshotPolicy {
    /// Normalizes the policy by disabling zero-valued configurations.
    pub fn normalize(self) -> Self {
        match &self {
            SnapshotPolicy::Disabled => self,
            SnapshotPolicy::Periodic { period } => {
                if period.is_zero() {
                    warn!("Snapshot periodic duration is zero, disabling");
                    SnapshotPolicy::Disabled
                } else {
                    self
                }
            }
            SnapshotPolicy::EveryNInvocation { count } => {
                if *count == 0 {
                    warn!("Snapshot every-n-invocation count is zero, disabling");
                    SnapshotPolicy::Disabled
                } else {
                    self
                }
            }
        }
    }
}

impl<'de> serde::Deserialize<'de> for SnapshotPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(tag = "type", content = "config")]
        enum Raw {
            Disabled,
            Periodic {
                #[serde(with = "humantime_serde")]
                period: Duration,
            },
            EveryNInvocation {
                count: u16,
            },
        }

        let raw = Raw::deserialize(deserializer)?;
        let policy = match raw {
            Raw::Disabled => SnapshotPolicy::Disabled,
            Raw::Periodic { period } => SnapshotPolicy::Periodic { period },
            Raw::EveryNInvocation { count } => SnapshotPolicy::EveryNInvocation { count },
        };
        Ok(policy.normalize())
    }
}

impl SafeDisplay for SnapshotPolicy {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        match self {
            SnapshotPolicy::Disabled => {
                let _ = writeln!(&mut result, "disabled");
            }
            SnapshotPolicy::Periodic { period } => {
                let _ = writeln!(&mut result, "periodic:");
                let _ = writeln!(&mut result, "  period: {period:?}");
            }
            SnapshotPolicy::EveryNInvocation { count } => {
                let _ = writeln!(&mut result, "every n invocation:");
                let _ = writeln!(&mut result, "  count: {count}");
            }
        }
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct EngineConfig {
    pub enable_fs_cache: bool,
}

impl SafeDisplay for EngineConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "enable fs cache: {}", self.enable_fs_cache);
        result
    }
}

impl HasConfigExamples<GolemConfig> for GolemConfig {
    fn examples() -> Vec<ConfigExample<GolemConfig>> {
        vec![
            (
                "with redis indexed_storage and s3 blob storage",
                Self {
                    key_value_storage: KeyValueStorageConfig::InMemory(
                        KeyValueStorageInMemoryConfig {},
                    ),
                    indexed_storage: IndexedStorageConfig::Redis(RedisConfig::default()),
                    blob_storage: BlobStorageConfig::default_s3(),
                    ..Self::default()
                },
            ),
            (
                "with dual-stack listeners and an advertised executor address",
                Self {
                    bind_address: IpAddr::V6(Ipv6Addr::UNSPECIFIED),
                    grpc: GrpcApiConfig {
                        advertised_ip: Some(IpAddr::V6(Ipv6Addr::new(0xfdaa, 0, 0, 0, 0, 0, 0, 2))),
                        ..GrpcApiConfig::default()
                    },
                    ..Self::default()
                },
            ),
            (
                "with in-memory key value storage, indexed storage and blob storage",
                Self {
                    key_value_storage: KeyValueStorageConfig::InMemory(
                        KeyValueStorageInMemoryConfig {},
                    ),
                    indexed_storage: IndexedStorageConfig::InMemory(
                        IndexedStorageInMemoryConfig {},
                    ),
                    blob_storage: BlobStorageConfig::default_in_memory(),
                    ..Self::default()
                },
            ),
        ]
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_active_agents: 1024,
            invocation_result_broadcast_capacity: 100000,
            live_stream_event_broadcast_capacity: NonZeroUsize::new(32).unwrap(),
            max_concurrent_streams: 1024,
            event_broadcast_capacity: 1024,
            event_history_size: 128,
            fuel_to_borrow: 10000,
            ephemeral_fuel_overdraft_multiplier: 100,
            epoch_interval: Duration::from_millis(10),
            epoch_ticks: 1,
            max_oplog_query_pages_size: 100,
            max_oplog_search_scan_size: 10_000,
            max_oplog_query_page_bytes: 8 * 1024 * 1024,
            max_inline_oplog_entry_size: 1024 * 1024,
            max_concurrent_oplog_entry_reads: 4,
            max_invocation_context_stack_depth: 1024,
            max_tool_attachment_bytes: 16 * 1024 * 1024,
            max_invocation_duration: None,
            tail_work_settle_timeout: Duration::from_secs(30),
        }
    }
}

impl Default for OplogConfig {
    fn default() -> Self {
        Self {
            max_operations_before_commit: 128,
            max_operations_before_commit_ephemeral: 1024,
            max_payload_size: 64 * 1024,
            indexed_storage_layers: 2,
            blob_storage_layers: 1,
            entry_count_limit: 1024,
            archive_interval: Duration::from_secs(60 * 60 * 24), // 24 hours
            default_snapshotting: SnapshotPolicy::default(),
            oplog_processor_snapshotting: SnapshotPolicy::EveryNInvocation { count: 10 },
            plugin_max_commit_count: 3,
            plugin_max_elapsed_time: Duration::from_secs(5),
            oplog_rate_limit_enabled: false,
            sweep: OplogSweepConfig::default(),
        }
    }
}

/// Controls the background sweep that archives the oplogs of ephemeral agents which have gone
/// quiet. It finds them by paginating the oplog layers, so an ephemeral invocation registers no
/// `ScheduledAction::ArchiveOplog`. Durable agents are not swept; see
/// [`oplog_sweep`](crate::services::oplog_sweep).
///
/// A tick that hits a per-tick bound keeps its scan cursor and resumes there on the next tick, so
/// work is deferred, never dropped.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OplogSweepConfig {
    /// Whether the sweep runs. Also read by `StatusState::schedule_oplog_archive_if_needed`: while
    /// it is false, ephemeral agents register `ScheduledAction::ArchiveOplog` instead, so an oplog
    /// stranded by a crashed pod always has something to move it.
    pub enabled: bool,
    /// Wait between ticks. An agent is archived once its last oplog index is unchanged across two
    /// scan passes, and a pass takes one interval only while the namespace fits in one tick's
    /// budget.
    #[serde(with = "humantime_serde")]
    pub interval: Duration,
    /// Keys read per scan call.
    pub page_size: u64,
    /// Agents archived concurrently. Shares the indexed-storage connection budget with
    /// invocations, and bounds memory: an archive step reads an agent's whole layer into one `Vec`.
    pub max_concurrency: usize,
    /// Agents one tick may archive, split across routes. A page is decided as a unit, so a tick can
    /// exceed this by up to `page_size`.
    pub max_archives_per_tick: usize,
    /// Keys one tick may scan, split across routes. A close bound rather than an exact one, since
    /// Redis and the multi-file SQLite backend can return more keys than asked for.
    pub max_scanned_per_tick: usize,
    /// Wall-clock bound on one tick. The count budgets bound work; this bounds how long a tick
    /// holds the indexed-storage concurrency it shares with invocations, which matters when the
    /// store is slow. A tick stops at its next boundary, never inside an agent's archive, so it
    /// can overrun by the agents already started, at most `max_concurrency` of them.
    #[serde(with = "humantime_serde")]
    pub max_tick_duration: Duration,
    /// Most intervals to wait after a tick that hit `max_tick_duration`. The wait doubles after
    /// each such tick and resets once a tick finishes in time, so the sweep backs off a slow store.
    pub max_backoff_intervals: u32,
    /// Most agents whose previous index is remembered. An agent past the bound goes untracked for
    /// that pass and is archived a pass later, so set this above the largest backlog of stranded
    /// oplogs one pod should work through.
    pub max_tracked_agents: usize,
}

impl SafeDisplay for OplogSweepConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "enabled: {}", self.enabled);
        let _ = writeln!(&mut result, "interval: {:?}", self.interval);
        let _ = writeln!(&mut result, "page size: {}", self.page_size);
        let _ = writeln!(&mut result, "max concurrency: {}", self.max_concurrency);
        let _ = writeln!(
            &mut result,
            "max archives per tick: {}",
            self.max_archives_per_tick
        );
        let _ = writeln!(
            &mut result,
            "max scanned per tick: {}",
            self.max_scanned_per_tick
        );
        let _ = writeln!(
            &mut result,
            "max tick duration: {:?}",
            self.max_tick_duration
        );
        let _ = writeln!(
            &mut result,
            "max backoff intervals: {}",
            self.max_backoff_intervals
        );
        let _ = writeln!(
            &mut result,
            "max tracked agents: {}",
            self.max_tracked_agents
        );
        result
    }
}

impl Default for OplogSweepConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval: Duration::from_secs(60),
            page_size: 128,
            max_concurrency: 4,
            max_archives_per_tick: 256,
            max_scanned_per_tick: 4096,
            max_tick_duration: Duration::from_secs(30),
            max_backoff_intervals: 8,
            max_tracked_agents: 100_000,
        }
    }
}

impl Default for SuspendConfig {
    fn default() -> Self {
        Self {
            suspend_after: Duration::from_secs(10),
            ephemeral_max_sleep: Duration::from_secs(60),
            wait_suspend_grace: Duration::from_secs(1),
            wait_suspend_check_interval: Duration::from_secs(10),
            rpc_suspend_after: Duration::from_secs(30),
            rpc_resume_after: Duration::from_secs(5),
        }
    }
}

impl Default for ActiveAgentsConfig {
    fn default() -> Self {
        Self {
            drop_when_full: 0.25,
            ttl: Duration::from_secs(60 * 60 * 8),
        }
    }
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            refresh_interval: Duration::from_secs(2),
            claim_batch_size: 100,
            lease_ttl: Duration::from_secs(30),
            max_batches_per_tick: 10,
            max_concurrent_action_processing: 64,
        }
    }
}

impl Default for KeyValueStorageConfig {
    fn default() -> Self {
        Self::default_namespace_routed()
    }
}

impl KeyValueStorageConfig {
    pub fn default_redis() -> Self {
        Self::Redis(RedisConfig::default())
    }

    pub fn default_namespace_routed() -> Self {
        Self::NamespaceRouted(KeyValueStorageNamespaceRoutedConfig {
            cache: KeyValueStorageInnerConfig::Redis(RedisConfig::default()),
            persistent: KeyValueStorageInnerConfig::Sqlite(DbSqliteConfig {
                database: "../data/worker-executor-key-value-storage.db".to_string(),
                max_connections: 10,
                foreign_keys: false,
            }),
        })
    }
}

impl Default for IndexedStorageConfig {
    fn default() -> Self {
        Self::Sqlite(DbSqliteConfig {
            database: "../data/worker-executor-indexed-storage.db".to_string(),
            max_connections: 10,
            foreign_keys: false,
        })
    }
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            system_memory_override: None,
            worker_memory_ratio: 0.8,
            component_size_coefficient: 2.0,
            enable_measured_admission: true,
            acquire_retry_delay: Duration::from_millis(500),
            oom_retry_config: RetryConfig {
                max_attempts: u32::MAX,
                min_delay: Duration::from_millis(100),
                max_delay: Duration::from_secs(5),
                multiplier: 2.0,
                max_jitter_factor: None, // TODO: should we add jitter here?
            },
        }
    }
}

/// Configuration for agent filesystems, their storage and their cleanup.
///
/// An unknown key, such as a key of an earlier storage configuration, makes the configuration fail
/// to load.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilesystemStorageConfig {
    /// Retry policy for deleting and verifying runtime filesystem directories.
    /// `max_attempts` includes the initial deletion attempt.
    pub cleanup_retry: RetryConfig,
    /// Where the agent filesystems live, and how the executor accounts for them.
    pub mode: FilesystemStorageMode,
    /// Private policy for deriving an agent's filesystem-object hard limit
    /// proportionally from its allocated-byte limit, with fixed bounds.
    pub filesystem_object_limit_policy: FilesystemObjectLimitPolicyConfig,
    /// Physical capacity watermarks for managed filesystem pressure recovery.
    #[serde(default)]
    pub pressure: FilesystemPressureConfig,
}

/// The storage of the agent filesystems. Exactly one mode applies.
///
/// With a root, an agent filesystem is the directory
/// `<root>/<environment_id>/<component_id>/<agent segment>/`. The agent segment is the agent name
/// with each character that is not an ASCII letter, a digit, `-` or `_` replaced by `_`, cut to 32
/// characters, then `-` and the BLAKE3 hash of the agent id. An empty agent name gives `agent`.
/// The executor also makes the host directories `.scratch` and `.initial-files` directly under the
/// root.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "config", deny_unknown_fields)]
pub enum FilesystemStorageMode {
    /// Development storage in a new temporary directory for each agent filesystem.
    Temporary,
    /// Development storage under `root`, on any filesystem.
    Directory { root: Box<Path> },
    /// XFS with project quotas, at the root of a dedicated XFS filesystem. Each agent filesystem
    /// is a project, which enforces its disk limits and measures its usage. Copies are reflinks.
    ///
    /// The quota calls go to `xfs-quotad`, which listens on `xfs_quotad_socket`: a separate
    /// process that holds `CAP_SYS_ADMIN`, so that the executor needs no capability.
    ManagedXfs {
        root: Box<Path>,
        xfs_quotad_socket: Box<Path>,
    },
    /// XFS with reflink and without project quotas, at the root of a dedicated XFS filesystem.
    /// Copies are reflinks. The executor enforces no per-agent disk limit and measures no
    /// per-agent usage.
    ReflinkXfs { root: Box<Path> },
    /// APFS storage for local development and tests on macOS. Copies are clones. The executor
    /// enforces no per-agent disk limit and measures no per-agent usage.
    Apfs { root: Box<Path> },
}

/// The `type` tag of a [`FilesystemStorageMode`], without its settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FilesystemStorageModeKind {
    Temporary,
    Directory,
    ManagedXfs,
    ReflinkXfs,
    Apfs,
}

impl FilesystemStorageMode {
    pub fn kind(&self) -> FilesystemStorageModeKind {
        match self {
            Self::Temporary => FilesystemStorageModeKind::Temporary,
            Self::Directory { .. } => FilesystemStorageModeKind::Directory,
            Self::ManagedXfs { .. } => FilesystemStorageModeKind::ManagedXfs,
            Self::ReflinkXfs { .. } => FilesystemStorageModeKind::ReflinkXfs,
            Self::Apfs { .. } => FilesystemStorageModeKind::Apfs,
        }
    }
}

impl SafeDisplay for FilesystemStorageMode {
    fn to_safe_string(&self) -> String {
        match self {
            Self::Temporary => "temporary directories".to_string(),
            Self::Directory { root } => format!("directory at {}", root.display()),
            Self::ManagedXfs {
                root,
                xfs_quotad_socket: socket,
            } => format!(
                "managed XFS at {}, with xfs-quotad at {}",
                root.display(),
                socket.display()
            ),
            Self::ReflinkXfs { root } => format!("reflink XFS at {}", root.display()),
            Self::Apfs { root } => format!("APFS for local development at {}", root.display()),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct FilesystemPressureConfig {
    /// Available bytes at or below which physical pressure is active.
    minimum_available_bytes: u64,
    /// Available bytes required after reclamation before retrying a mutation.
    target_available_bytes: u64,
    /// Available filesystem objects at or below which object pressure is active.
    minimum_available_filesystem_objects: u64,
    /// Available filesystem objects required after reclamation before retrying a mutation.
    target_available_filesystem_objects: u64,
    /// Number of fresh observations allowed after each completed deletion.
    reclamation_observation_attempts: NonZeroU32,
    /// Delay between post-deletion observations while reclamation settles.
    #[serde(with = "humantime_serde")]
    reclamation_observation_delay: Duration,
}

#[derive(Deserialize)]
struct RawFilesystemPressureConfig {
    minimum_available_bytes: u64,
    target_available_bytes: u64,
    minimum_available_filesystem_objects: u64,
    target_available_filesystem_objects: u64,
    reclamation_observation_attempts: u32,
    #[serde(with = "humantime_serde")]
    reclamation_observation_delay: Duration,
}

impl FilesystemPressureConfig {
    pub fn new(
        minimum_available_bytes: u64,
        target_available_bytes: u64,
        minimum_available_filesystem_objects: u64,
        target_available_filesystem_objects: u64,
        reclamation_observation_attempts: u32,
        reclamation_observation_delay: Duration,
    ) -> Result<Self, String> {
        if minimum_available_bytes >= target_available_bytes {
            return Err(
                "minimum_available_bytes must be less than target_available_bytes".to_string(),
            );
        }
        if minimum_available_filesystem_objects >= target_available_filesystem_objects {
            return Err("minimum_available_filesystem_objects must be less than target_available_filesystem_objects".to_string());
        }
        let reclamation_observation_attempts = NonZeroU32::new(reclamation_observation_attempts)
            .ok_or_else(|| {
                "reclamation_observation_attempts must be greater than zero".to_string()
            })?;

        Ok(Self {
            minimum_available_bytes,
            target_available_bytes,
            minimum_available_filesystem_objects,
            target_available_filesystem_objects,
            reclamation_observation_attempts,
            reclamation_observation_delay,
        })
    }

    pub const fn minimum_available_bytes(&self) -> u64 {
        self.minimum_available_bytes
    }

    pub const fn target_available_bytes(&self) -> u64 {
        self.target_available_bytes
    }

    pub const fn minimum_available_filesystem_objects(&self) -> u64 {
        self.minimum_available_filesystem_objects
    }

    pub const fn target_available_filesystem_objects(&self) -> u64 {
        self.target_available_filesystem_objects
    }

    pub const fn reclamation_observation_attempts(&self) -> u32 {
        self.reclamation_observation_attempts.get()
    }

    pub const fn reclamation_observation_delay(&self) -> Duration {
        self.reclamation_observation_delay
    }
}

impl<'de> Deserialize<'de> for FilesystemPressureConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawFilesystemPressureConfig::deserialize(deserializer)?;
        Self::new(
            raw.minimum_available_bytes,
            raw.target_available_bytes,
            raw.minimum_available_filesystem_objects,
            raw.target_available_filesystem_objects,
            raw.reclamation_observation_attempts,
            raw.reclamation_observation_delay,
        )
        .map_err(D::Error::custom)
    }
}

impl Default for FilesystemPressureConfig {
    fn default() -> Self {
        Self::new(
            64 * 1024 * 1024,
            128 * 1024 * 1024,
            8_192,
            16_384,
            4,
            Duration::from_millis(25),
        )
        .expect("default filesystem pressure configuration must be valid")
    }
}

impl SafeDisplay for FilesystemPressureConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(
            &mut result,
            "minimum available bytes: {}",
            self.minimum_available_bytes
        );
        let _ = writeln!(
            &mut result,
            "target available bytes: {}",
            self.target_available_bytes
        );
        let _ = writeln!(
            &mut result,
            "minimum available filesystem objects: {}",
            self.minimum_available_filesystem_objects
        );
        let _ = writeln!(
            &mut result,
            "target available filesystem objects: {}",
            self.target_available_filesystem_objects
        );
        let _ = writeln!(
            &mut result,
            "reclamation observation attempts: {}",
            self.reclamation_observation_attempts
        );
        let _ = writeln!(
            &mut result,
            "reclamation observation delay: {:?}",
            self.reclamation_observation_delay
        );
        result
    }
}

/// The default of [`FilesystemSnapshotStoreConfig::storage_call_deadline`]. The slowest measured
/// call on S3 took 1.7 s, and the value stays at least 10 times the slowest measured call.
pub const DEFAULT_FILESYSTEM_SNAPSHOT_STORAGE_CALL_DEADLINE: Duration = Duration::from_secs(60);

/// The default of [`FilesystemSnapshotStoreConfig::restore_reader_threads`].
const DEFAULT_FILESYSTEM_SNAPSHOT_RESTORE_READER_THREADS: usize = 6;

/// The default of [`FilesystemSnapshotStoreConfig::save_threads`].
const DEFAULT_FILESYSTEM_SNAPSHOT_SAVE_THREADS: usize = 2;

/// Tells whether the executor keeps filesystem snapshots, and gives the settings of the store.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "config")]
pub enum FilesystemSnapshotsConfig {
    Disabled(FilesystemSnapshotsDisabledConfig),
    Enabled(Box<FilesystemSnapshotStoreConfig>),
}

/// The `type` tag of a [`FilesystemSnapshotsConfig`], without its settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FilesystemSnapshotsKind {
    Disabled,
    Enabled,
}

impl FilesystemSnapshotsConfig {
    pub fn kind(&self) -> FilesystemSnapshotsKind {
        match self {
            Self::Disabled(_) => FilesystemSnapshotsKind::Disabled,
            Self::Enabled(_) => FilesystemSnapshotsKind::Enabled,
        }
    }
}

impl Default for FilesystemSnapshotsConfig {
    fn default() -> Self {
        Self::Disabled(FilesystemSnapshotsDisabledConfig {})
    }
}

impl SafeDisplay for FilesystemSnapshotsConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        match self {
            Self::Disabled(_) => {
                let _ = writeln!(&mut result, "disabled");
            }
            Self::Enabled(store) => {
                let _ = writeln!(&mut result, "enabled:");
                let _ = writeln!(&mut result, "{}", store.to_safe_string_indented());
            }
        }
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FilesystemSnapshotsDisabledConfig {}

/// The settings of the store of filesystem snapshots.
#[derive(Clone, Debug, Serialize)]
pub struct FilesystemSnapshotStoreConfig {
    /// The key that encrypts each repository, as 128 hex characters. The key is a secret.
    repository_key: FilesystemSnapshotRepositoryKey,
    /// The longest time that one blob storage call of the store waits for an answer.
    #[serde(with = "humantime_serde")]
    storage_call_deadline: Duration,
    /// The number of threads that read packs in a restore.
    restore_reader_threads: NonZeroUsize,
    /// The number of threads of each parallel stage of a save.
    save_threads: NonZeroUsize,
    /// The runs of one store call after a run whose storage call failed.
    storage_retry: RetryConfig,
    /// The settings of the uploads, the restores and the retention of the snapshots.
    #[serde(flatten)]
    uploads: FilesystemSnapshotUploadConfig,
}

/// The settings of the uploads, the restores and the retention of filesystem snapshots.
#[derive(Clone, Debug, Serialize)]
pub struct FilesystemSnapshotUploadConfig {
    /// The number of runs of store operations that save, delete, copy or list for retention at the
    /// same time on one executor. It is also the number of clean-ups that run at the same time.
    max_concurrent_uploads: NonZeroUsize,
    /// The number of restores that run at the same time on one executor.
    max_concurrent_restores: NonZeroUsize,
    /// How long a start of an agent waits for an upload of the same agent on this executor. The
    /// wait and the check of the store after it take at most this time together. A loaded agent
    /// that restarts in place for an automatic update waits as long for the upload of its newest
    /// record. The waits of a manual update for a running upload of the agent and for a slot of
    /// the uploads also end this long after the update started.
    #[serde(with = "humantime_serde")]
    confirmation_wait: Duration,
    /// How long a start checks the store for the snapshot of its newest record when it did not
    /// wait for an upload. A fork from a snapshot checks the store for that snapshot for at most
    /// this time too.
    #[serde(with = "humantime_serde")]
    store_check_limit: Duration,
    /// How long a capture waits for open file calls before it gives up.
    #[serde(with = "humantime_serde")]
    capture_wait: Duration,
    /// The number of periodic snapshots that retention keeps for each agent, the newest first.
    /// A revert restores exactly only from a periodic snapshot that the store still holds, so this
    /// number sets how far back a revert can go without a full replay. Names that the agent still
    /// uses (the records that a start can select, the successful and pending updates and the
    /// authoritative snapshot-assisted baseline), and names at most 2 minutes older than the new
    /// snapshot, or newer, are kept as well and do not count toward this number.
    retained_periodic_snapshots: NonZeroUsize,
    /// The number of manual-update snapshots that retention keeps for each agent among those that
    /// no successful or pending update of the agent uses. The snapshot of each successful or
    /// pending update stays.
    retained_update_snapshots: NonZeroUsize,
    /// The largest number of snapshot names of one agent that wait in the clean-up queue for
    /// deletion. Only the names of a revert wait there; retention deletes directly, and a delete
    /// of all snapshots carries no names. When the bound is reached, the names of a new request
    /// that do not fit are refused and counted as a leaked clean-up: these are the oldest names of
    /// the reverted region, and count retention or the delete of the agent removes them later.
    max_pending_deletes_per_agent: NonZeroUsize,
}

/// The default of [`FilesystemSnapshotUploadConfig::max_concurrent_uploads`].
const DEFAULT_FILESYSTEM_SNAPSHOT_MAX_CONCURRENT_UPLOADS: usize = 4;
/// The default of [`FilesystemSnapshotUploadConfig::max_concurrent_restores`], the value for the
/// node type c8gd.4xlarge.
const DEFAULT_FILESYSTEM_SNAPSHOT_MAX_CONCURRENT_RESTORES: usize = 8;
/// The default of [`FilesystemSnapshotUploadConfig::confirmation_wait`].
const DEFAULT_FILESYSTEM_SNAPSHOT_CONFIRMATION_WAIT: Duration = Duration::from_secs(60);
/// The default of [`FilesystemSnapshotUploadConfig::store_check_limit`].
const DEFAULT_FILESYSTEM_SNAPSHOT_STORE_CHECK_LIMIT: Duration = Duration::from_secs(5);
/// The default of [`FilesystemSnapshotUploadConfig::capture_wait`]. An executor without filesystem
/// snapshots waits as long in the check of a tree of initial files.
pub(crate) const DEFAULT_FILESYSTEM_SNAPSHOT_CAPTURE_WAIT: Duration = Duration::from_secs(5);
/// The largest jitter factor of the runs of a store call: a jitter at most doubles a wait.
const MAX_FILESYSTEM_SNAPSHOT_JITTER_FACTOR: f64 = 1.0;
/// The default of [`FilesystemSnapshotUploadConfig::retained_periodic_snapshots`]: about 20 min
/// of exact reverts at one upload every 10 s.
const DEFAULT_RETAINED_PERIODIC_SNAPSHOTS: usize = 128;
/// The default of [`FilesystemSnapshotUploadConfig::retained_update_snapshots`].
const DEFAULT_RETAINED_UPDATE_SNAPSHOTS: usize = 2;
/// The default of [`FilesystemSnapshotUploadConfig::max_pending_deletes_per_agent`].
const DEFAULT_MAX_PENDING_DELETES_PER_AGENT: usize = 1024;

/// The default of [`FilesystemSnapshotStoreConfig::storage_retry`]: 5 runs of one store call, with
/// waits of 2 s, 8 s, 32 s and 120 s between them.
const DEFAULT_FILESYSTEM_SNAPSHOT_STORAGE_RETRY: RetryConfig = RetryConfig {
    max_attempts: 5,
    min_delay: Duration::from_secs(2),
    max_delay: Duration::from_secs(120),
    multiplier: 4.0,
    max_jitter_factor: None,
};

pub(crate) fn default_filesystem_snapshot_storage_retry() -> RetryConfig {
    DEFAULT_FILESYSTEM_SNAPSHOT_STORAGE_RETRY
}

/// The values of a [`FilesystemSnapshotUploadConfig`] before [`FilesystemSnapshotUploadConfig::new`]
/// checks them. The default holds the default of each setting.
#[derive(Clone, Debug)]
pub struct FilesystemSnapshotUploadValues {
    pub max_concurrent_uploads: usize,
    pub max_concurrent_restores: usize,
    pub confirmation_wait: Duration,
    pub store_check_limit: Duration,
    pub capture_wait: Duration,
    pub retained_periodic_snapshots: usize,
    pub retained_update_snapshots: usize,
    pub max_pending_deletes_per_agent: usize,
}

impl Default for FilesystemSnapshotUploadValues {
    fn default() -> Self {
        Self {
            max_concurrent_uploads: DEFAULT_FILESYSTEM_SNAPSHOT_MAX_CONCURRENT_UPLOADS,
            max_concurrent_restores: DEFAULT_FILESYSTEM_SNAPSHOT_MAX_CONCURRENT_RESTORES,
            confirmation_wait: DEFAULT_FILESYSTEM_SNAPSHOT_CONFIRMATION_WAIT,
            store_check_limit: DEFAULT_FILESYSTEM_SNAPSHOT_STORE_CHECK_LIMIT,
            capture_wait: DEFAULT_FILESYSTEM_SNAPSHOT_CAPTURE_WAIT,
            retained_periodic_snapshots: DEFAULT_RETAINED_PERIODIC_SNAPSHOTS,
            retained_update_snapshots: DEFAULT_RETAINED_UPDATE_SNAPSHOTS,
            max_pending_deletes_per_agent: DEFAULT_MAX_PENDING_DELETES_PER_AGENT,
        }
    }
}

impl FilesystemSnapshotUploadConfig {
    /// Checks `values`: each count and each wait must be greater than zero.
    pub fn new(values: FilesystemSnapshotUploadValues) -> Result<Self, String> {
        let FilesystemSnapshotUploadValues {
            max_concurrent_uploads,
            max_concurrent_restores,
            confirmation_wait,
            store_check_limit,
            capture_wait,
            retained_periodic_snapshots,
            retained_update_snapshots,
            max_pending_deletes_per_agent,
        } = values;
        let count = |value: usize, name: &str| {
            NonZeroUsize::new(value).ok_or_else(|| format!("{name} must be greater than zero"))
        };
        let wait = |value: Duration, name: &str| {
            if value.is_zero() {
                Err(format!("{name} must be greater than zero"))
            } else {
                Ok(value)
            }
        };
        Ok(Self {
            max_concurrent_uploads: count(max_concurrent_uploads, "max_concurrent_uploads")?,
            max_concurrent_restores: count(max_concurrent_restores, "max_concurrent_restores")?,
            confirmation_wait: wait(confirmation_wait, "confirmation_wait")?,
            store_check_limit: wait(store_check_limit, "store_check_limit")?,
            capture_wait: wait(capture_wait, "capture_wait")?,
            retained_periodic_snapshots: count(
                retained_periodic_snapshots,
                "retained_periodic_snapshots",
            )?,
            retained_update_snapshots: count(
                retained_update_snapshots,
                "retained_update_snapshots",
            )?,
            max_pending_deletes_per_agent: count(
                max_pending_deletes_per_agent,
                "max_pending_deletes_per_agent",
            )?,
        })
    }

    pub const fn max_concurrent_uploads(&self) -> NonZeroUsize {
        self.max_concurrent_uploads
    }

    pub const fn max_concurrent_restores(&self) -> NonZeroUsize {
        self.max_concurrent_restores
    }

    pub const fn confirmation_wait(&self) -> Duration {
        self.confirmation_wait
    }

    pub const fn store_check_limit(&self) -> Duration {
        self.store_check_limit
    }

    pub const fn capture_wait(&self) -> Duration {
        self.capture_wait
    }

    pub const fn retained_periodic_snapshots(&self) -> NonZeroUsize {
        self.retained_periodic_snapshots
    }

    pub const fn retained_update_snapshots(&self) -> NonZeroUsize {
        self.retained_update_snapshots
    }

    pub const fn max_pending_deletes_per_agent(&self) -> NonZeroUsize {
        self.max_pending_deletes_per_agent
    }
}

impl Default for FilesystemSnapshotUploadConfig {
    fn default() -> Self {
        Self::new(FilesystemSnapshotUploadValues::default())
            .expect("the default filesystem snapshot upload settings are valid")
    }
}

impl SafeDisplay for FilesystemSnapshotUploadConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(
            &mut result,
            "max concurrent uploads: {}",
            self.max_concurrent_uploads
        );
        let _ = writeln!(
            &mut result,
            "max concurrent restores: {}",
            self.max_concurrent_restores
        );
        let _ = writeln!(
            &mut result,
            "confirmation wait: {:?}",
            self.confirmation_wait
        );
        let _ = writeln!(
            &mut result,
            "store check limit: {:?}",
            self.store_check_limit
        );
        let _ = writeln!(&mut result, "capture wait: {:?}", self.capture_wait);
        let _ = writeln!(
            &mut result,
            "retained periodic snapshots: {}",
            self.retained_periodic_snapshots
        );
        let _ = writeln!(
            &mut result,
            "retained update snapshots: {}",
            self.retained_update_snapshots
        );
        let _ = writeln!(
            &mut result,
            "max pending deletes per agent: {}",
            self.max_pending_deletes_per_agent
        );
        result
    }
}

#[derive(Deserialize)]
struct RawFilesystemSnapshotStoreConfig {
    repository_key: String,
    #[serde(
        with = "humantime_serde",
        default = "default_filesystem_snapshot_storage_call_deadline"
    )]
    storage_call_deadline: Duration,
    #[serde(default = "default_filesystem_snapshot_restore_reader_threads")]
    restore_reader_threads: usize,
    #[serde(default = "default_filesystem_snapshot_save_threads")]
    save_threads: usize,
    #[serde(default = "default_filesystem_snapshot_storage_retry")]
    storage_retry: RetryConfig,
    #[serde(default = "default_filesystem_snapshot_max_concurrent_uploads")]
    max_concurrent_uploads: usize,
    #[serde(default = "default_filesystem_snapshot_max_concurrent_restores")]
    max_concurrent_restores: usize,
    #[serde(
        with = "humantime_serde",
        default = "default_filesystem_snapshot_confirmation_wait"
    )]
    confirmation_wait: Duration,
    #[serde(
        with = "humantime_serde",
        default = "default_filesystem_snapshot_store_check_limit"
    )]
    store_check_limit: Duration,
    #[serde(
        with = "humantime_serde",
        default = "default_filesystem_snapshot_capture_wait"
    )]
    capture_wait: Duration,
    #[serde(default = "default_retained_periodic_snapshots")]
    retained_periodic_snapshots: usize,
    #[serde(default = "default_retained_update_snapshots")]
    retained_update_snapshots: usize,
    #[serde(default = "default_max_pending_deletes_per_agent")]
    max_pending_deletes_per_agent: usize,
}

fn default_filesystem_snapshot_max_concurrent_uploads() -> usize {
    DEFAULT_FILESYSTEM_SNAPSHOT_MAX_CONCURRENT_UPLOADS
}

fn default_filesystem_snapshot_max_concurrent_restores() -> usize {
    DEFAULT_FILESYSTEM_SNAPSHOT_MAX_CONCURRENT_RESTORES
}

fn default_filesystem_snapshot_confirmation_wait() -> Duration {
    DEFAULT_FILESYSTEM_SNAPSHOT_CONFIRMATION_WAIT
}

fn default_filesystem_snapshot_store_check_limit() -> Duration {
    DEFAULT_FILESYSTEM_SNAPSHOT_STORE_CHECK_LIMIT
}

fn default_filesystem_snapshot_capture_wait() -> Duration {
    DEFAULT_FILESYSTEM_SNAPSHOT_CAPTURE_WAIT
}

fn default_retained_periodic_snapshots() -> usize {
    DEFAULT_RETAINED_PERIODIC_SNAPSHOTS
}

fn default_retained_update_snapshots() -> usize {
    DEFAULT_RETAINED_UPDATE_SNAPSHOTS
}

fn default_max_pending_deletes_per_agent() -> usize {
    DEFAULT_MAX_PENDING_DELETES_PER_AGENT
}

fn default_filesystem_snapshot_storage_call_deadline() -> Duration {
    DEFAULT_FILESYSTEM_SNAPSHOT_STORAGE_CALL_DEADLINE
}

fn default_filesystem_snapshot_restore_reader_threads() -> usize {
    DEFAULT_FILESYSTEM_SNAPSHOT_RESTORE_READER_THREADS
}

fn default_filesystem_snapshot_save_threads() -> usize {
    DEFAULT_FILESYSTEM_SNAPSHOT_SAVE_THREADS
}

impl FilesystemSnapshotStoreConfig {
    /// Checks the values: the deadline must be in the range that the store accepts, and each count
    /// must be greater than zero. The runs after a failed call are the default ones, and
    /// [`Self::with_storage_retry`] changes them.
    pub fn new(
        repository_key: &str,
        storage_call_deadline: Duration,
        restore_reader_threads: usize,
        save_threads: usize,
    ) -> Result<Self, String> {
        let repository_key = FilesystemSnapshotRepositoryKey::parse(repository_key)?;
        let deadlines = crate::filesystem_snapshot::storage_call_deadlines();
        if !deadlines.contains(&storage_call_deadline) {
            return Err(format!(
                "storage_call_deadline must be from {:?} to {:?}",
                deadlines.start(),
                deadlines.end()
            ));
        }
        let restore_reader_threads = NonZeroUsize::new(restore_reader_threads)
            .ok_or_else(|| "restore_reader_threads must be greater than zero".to_string())?;
        let save_threads = NonZeroUsize::new(save_threads)
            .ok_or_else(|| "save_threads must be greater than zero".to_string())?;
        Ok(Self {
            repository_key,
            storage_call_deadline,
            restore_reader_threads,
            save_threads,
            storage_retry: DEFAULT_FILESYSTEM_SNAPSHOT_STORAGE_RETRY,
            uploads: FilesystemSnapshotUploadConfig::default(),
        })
    }

    /// Gives this configuration with the runs after a failed call `storage_retry`, which must make
    /// a run with a growing wait.
    pub fn with_storage_retry(self, storage_retry: RetryConfig) -> Result<Self, String> {
        if storage_retry.max_attempts == 0 {
            return Err("storage_retry.max_attempts must be greater than zero".to_string());
        }
        if storage_retry.min_delay > storage_retry.max_delay {
            return Err("storage_retry.min_delay must not be greater than max_delay".to_string());
        }
        if !storage_retry.multiplier.is_finite() || storage_retry.multiplier < 1.0 {
            return Err("storage_retry.multiplier must be at least 1".to_string());
        }
        if storage_retry
            .max_jitter_factor
            .is_some_and(|factor| !(0.0..=MAX_FILESYSTEM_SNAPSHOT_JITTER_FACTOR).contains(&factor))
        {
            return Err(format!(
                "storage_retry.max_jitter_factor must be between 0 and \
                 {MAX_FILESYSTEM_SNAPSHOT_JITTER_FACTOR}"
            ));
        }
        Ok(Self {
            storage_retry,
            ..self
        })
    }

    /// The runs of one store call after a run whose storage call failed.
    pub fn storage_retry(&self) -> &RetryConfig {
        &self.storage_retry
    }

    /// Gives this configuration with the upload settings `uploads`.
    pub fn with_uploads(self, uploads: FilesystemSnapshotUploadConfig) -> Self {
        Self { uploads, ..self }
    }

    pub fn uploads(&self) -> &FilesystemSnapshotUploadConfig {
        &self.uploads
    }

    pub fn repository_key(&self) -> &FilesystemSnapshotRepositoryKey {
        &self.repository_key
    }

    pub const fn storage_call_deadline(&self) -> Duration {
        self.storage_call_deadline
    }

    pub const fn restore_reader_threads(&self) -> NonZeroUsize {
        self.restore_reader_threads
    }

    pub const fn save_threads(&self) -> NonZeroUsize {
        self.save_threads
    }
}

impl<'de> Deserialize<'de> for FilesystemSnapshotStoreConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawFilesystemSnapshotStoreConfig::deserialize(deserializer)?;
        let uploads = FilesystemSnapshotUploadConfig::new(FilesystemSnapshotUploadValues {
            max_concurrent_uploads: raw.max_concurrent_uploads,
            max_concurrent_restores: raw.max_concurrent_restores,
            confirmation_wait: raw.confirmation_wait,
            store_check_limit: raw.store_check_limit,
            capture_wait: raw.capture_wait,
            retained_periodic_snapshots: raw.retained_periodic_snapshots,
            retained_update_snapshots: raw.retained_update_snapshots,
            max_pending_deletes_per_agent: raw.max_pending_deletes_per_agent,
        })
        .map_err(D::Error::custom)?;
        Self::new(
            &raw.repository_key,
            raw.storage_call_deadline,
            raw.restore_reader_threads,
            raw.save_threads,
        )
        .and_then(|config| config.with_storage_retry(raw.storage_retry))
        .map(|config| config.with_uploads(uploads))
        .map_err(D::Error::custom)
    }
}

impl SafeDisplay for FilesystemSnapshotStoreConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "repository key: ****");
        let _ = writeln!(
            &mut result,
            "storage call deadline: {:?}",
            self.storage_call_deadline
        );
        let _ = writeln!(
            &mut result,
            "restore reader threads: {}",
            self.restore_reader_threads
        );
        let _ = writeln!(&mut result, "save threads: {}", self.save_threads);
        let _ = writeln!(&mut result, "storage retry:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.storage_retry.to_safe_string_indented()
        );
        let _ = write!(&mut result, "{}", self.uploads.to_safe_string());
        result
    }
}

/// The key that encrypts the repositories of filesystem snapshots. It has 64 bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct FilesystemSnapshotRepositoryKey([u8; 64]);

impl FilesystemSnapshotRepositoryKey {
    /// Gives the key from its 128 hex characters.
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.is_empty() {
            return Err("repository_key must not be empty".to_string());
        }
        hex::decode(text)
            .ok()
            .and_then(|bytes| <[u8; 64]>::try_from(bytes).ok())
            .map(Self)
            .ok_or_else(|| "repository_key must be 128 hex characters".to_string())
    }

    pub const fn bytes(&self) -> &[u8; 64] {
        &self.0
    }
}

impl std::fmt::Debug for FilesystemSnapshotRepositoryKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("FilesystemSnapshotRepositoryKey(****)")
    }
}

impl Serialize for FilesystemSnapshotRepositoryKey {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&hex::encode(self.0))
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct FilesystemObjectLimitPolicyConfig {
    /// Number of filesystem objects granted per GiB of allocated storage.
    objects_per_gib: NonZeroU64,
    /// Object quota floor for small storage allocations.
    minimum_objects: NonZeroU64,
    /// Object quota ceiling for large storage allocations.
    maximum_objects: NonZeroU64,
}

#[derive(Deserialize)]
struct RawFilesystemObjectLimitPolicyConfig {
    objects_per_gib: u64,
    minimum_objects: u64,
    maximum_objects: u64,
}

impl FilesystemObjectLimitPolicyConfig {
    pub fn new(
        objects_per_gib: u64,
        minimum_objects: u64,
        maximum_objects: u64,
    ) -> Result<Self, String> {
        let objects_per_gib = NonZeroU64::new(objects_per_gib)
            .ok_or_else(|| "objects_per_gib must be greater than zero".to_string())?;
        let minimum_objects = NonZeroU64::new(minimum_objects)
            .ok_or_else(|| "minimum_objects must be greater than zero".to_string())?;
        let maximum_objects = NonZeroU64::new(maximum_objects)
            .ok_or_else(|| "maximum_objects must be greater than zero".to_string())?;
        if minimum_objects > maximum_objects {
            return Err("minimum_objects must not exceed maximum_objects".to_string());
        }

        Ok(Self {
            objects_per_gib,
            minimum_objects,
            maximum_objects,
        })
    }

    pub const fn objects_per_gib(&self) -> u64 {
        self.objects_per_gib.get()
    }

    pub const fn minimum_objects(&self) -> u64 {
        self.minimum_objects.get()
    }

    pub const fn maximum_objects(&self) -> u64 {
        self.maximum_objects.get()
    }
}

impl<'de> Deserialize<'de> for FilesystemObjectLimitPolicyConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawFilesystemObjectLimitPolicyConfig::deserialize(deserializer)?;
        Self::new(
            raw.objects_per_gib,
            raw.minimum_objects,
            raw.maximum_objects,
        )
        .map_err(D::Error::custom)
    }
}

impl Default for FilesystemObjectLimitPolicyConfig {
    fn default() -> Self {
        Self::new(32_768, 8192, 131_072)
            .expect("default filesystem object limit policy must be valid")
    }
}

impl SafeDisplay for FilesystemObjectLimitPolicyConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "objects per GiB: {}", self.objects_per_gib);
        let _ = writeln!(&mut result, "minimum objects: {}", self.minimum_objects);
        let _ = writeln!(&mut result, "maximum objects: {}", self.maximum_objects);
        result
    }
}

impl SafeDisplay for FilesystemStorageConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "cleanup retry:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.cleanup_retry.to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "mode: {}", self.mode.to_safe_string());
        let _ = writeln!(&mut result, "filesystem object limit policy:");
        let _ = writeln!(
            &mut result,
            "{}",
            self.filesystem_object_limit_policy
                .to_safe_string_indented()
        );
        let _ = writeln!(&mut result, "pressure:");
        let _ = writeln!(&mut result, "{}", self.pressure.to_safe_string_indented());
        result
    }
}

impl Default for FilesystemStorageConfig {
    fn default() -> Self {
        Self {
            cleanup_retry: RetryConfig {
                max_attempts: 4,
                min_delay: Duration::from_millis(25),
                max_delay: Duration::from_millis(250),
                multiplier: 4.0,
                max_jitter_factor: None,
            },
            mode: FilesystemStorageMode::Temporary,
            filesystem_object_limit_policy: FilesystemObjectLimitPolicyConfig::default(),
            pressure: FilesystemPressureConfig::default(),
        }
    }
}

impl Default for RdbmsQueryConfig {
    fn default() -> Self {
        Self { query_batch: 50 }
    }
}

impl Default for RdbmsPoolConfig {
    fn default() -> Self {
        Self {
            max_connections: 20,
            eviction_ttl: Duration::from_secs(10 * 60),
            eviction_period: Duration::from_secs(2 * 60),
            acquire_timeout: Duration::from_secs(3),
        }
    }
}

impl Default for ResourceLimitsConfig {
    fn default() -> Self {
        Self::Grpc(ResourceLimitsGrpcConfig {
            batch_update_interval: Duration::from_secs(60),
            limit_refresh_interval: Duration::from_secs(300),
        })
    }
}

impl Default for ComponentCacheConfig {
    fn default() -> Self {
        Self {
            max_capacity: 32,
            max_metadata_capacity: 16384,
            max_resolved_component_capacity: 1024,
            max_concurrent_compilations: 16,
            time_to_idle: Duration::from_secs(12 * 60 * 60),
        }
    }
}

impl Default for AgentTypesServiceConfig {
    fn default() -> Self {
        Self::Grpc(AgentTypesServiceGrpcConfig::default())
    }
}

impl Default for AgentTypesServiceGrpcConfig {
    fn default() -> Self {
        Self {
            cache_time_to_idle: Duration::from_secs(60),
        }
    }
}

/// Configuration for the HTTP connection pool used by outgoing wasi:http requests.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "config")]
pub enum HttpClientConfig {
    Enabled(HttpClientEnabledConfig),
    Disabled(HttpClientDisabledConfig),
}

impl Default for HttpClientConfig {
    fn default() -> Self {
        HttpClientConfig::Enabled(HttpClientEnabledConfig::default())
    }
}

impl SafeDisplay for HttpClientConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        match self {
            HttpClientConfig::Enabled(enabled) => {
                let _ = writeln!(&mut result, "enabled:");
                let _ = writeln!(&mut result, "{}", enabled.to_safe_string_indented());
            }
            HttpClientConfig::Disabled(_) => {
                let _ = writeln!(&mut result, "disabled");
            }
        }
        result
    }
}

/// Configuration for the shared HTTP connection pool.
///
/// A shared connection pool is created at executor startup and reused across
/// all workers, reducing TCP+TLS connection overhead.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HttpClientEnabledConfig {
    /// Maximum number of idle connections per host.
    pub max_idle_per_host: usize,
    /// How long idle connections remain in the pool before being closed.
    #[serde(with = "humantime_serde")]
    pub idle_timeout: Duration,
    /// Timeout for establishing new TCP connections via the pool.
    #[serde(with = "humantime_serde")]
    pub connect_timeout: Duration,
    /// Maximum number of concurrent in-flight connections per host.
    pub max_connections_per_host: usize,
    /// Maximum total number of concurrent in-flight connections across all hosts.
    pub max_total_connections: usize,
    /// Maximum number of distinct host entries tracked in the per-host semaphore map.
    pub max_host_entries: usize,
}

impl Default for HttpClientEnabledConfig {
    fn default() -> Self {
        Self {
            max_idle_per_host: 8,
            idle_timeout: Duration::from_secs(90),
            connect_timeout: Duration::from_secs(30),
            max_connections_per_host: 20,
            max_total_connections: 200,
            max_host_entries: 1024,
        }
    }
}

impl SafeDisplay for HttpClientEnabledConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "max idle per host: {}", self.max_idle_per_host);
        let _ = writeln!(
            &mut result,
            "idle timeout: {}s",
            self.idle_timeout.as_secs()
        );
        let _ = writeln!(
            &mut result,
            "connect timeout: {}s",
            self.connect_timeout.as_secs()
        );
        let _ = writeln!(
            &mut result,
            "max connections per host: {}",
            self.max_connections_per_host
        );
        let _ = writeln!(
            &mut result,
            "max total connections: {}",
            self.max_total_connections
        );
        let _ = writeln!(&mut result, "max host entries: {}", self.max_host_entries);
        result
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HttpClientDisabledConfig {}

/// Configuration for the executor-side quota enforcement service.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuotaServiceConfig {
    /// How often to renew quota leases with the shard manager.
    #[serde(with = "humantime_serde")]
    pub renewal_interval: Duration,
    /// When leases should be renewed before they expire.
    /// Leases will be renewed if now >= lease_expires_at - renewal_threshold
    #[serde(with = "humantime_serde")]
    pub renewal_threshold: Duration,
    /// Maximum wait time for inline throttling before returning
    /// `InsufficientAllocation` to the caller (which may then suspend).
    /// Reservations whose estimated wait exceeds this threshold are not
    /// held in the waiter queue.
    #[serde(with = "humantime_serde")]
    pub inline_wait_threshold: Duration,
}

impl SafeDisplay for QuotaServiceConfig {
    fn to_safe_string(&self) -> String {
        use std::fmt::Write;
        let mut result = String::new();
        let _ = writeln!(&mut result, "renewal interval: {:?}", self.renewal_interval);
        let _ = writeln!(
            &mut result,
            "renewal threshold: {:?}",
            self.renewal_threshold
        );
        let _ = writeln!(
            &mut result,
            "inline wait threshold: {:?}",
            self.inline_wait_threshold
        );
        result
    }
}

impl Default for QuotaServiceConfig {
    fn default() -> Self {
        Self {
            renewal_interval: Duration::from_secs(10),
            renewal_threshold: Duration::from_secs(20),
            inline_wait_threshold: Duration::from_mins(1),
        }
    }
}

pub fn make_config_loader() -> ConfigLoader<GolemConfig> {
    ConfigLoader::new_with_examples(Path::new("config/worker-executor.toml"))
}

#[cfg(test)]
mod tests {
    use super::{
        DurableStreamConfig, FilesystemSnapshotStoreConfig, FilesystemSnapshotsConfig,
        FilesystemSnapshotsKind, FilesystemStorageMode, GolemConfig, InvocationResultsConfig,
        Limits, RetryConfig, default_filesystem_snapshot_storage_retry,
    };
    use golem_common::SafeDisplay;
    use serde_json::{Value, json};
    use std::path::Path;
    use std::time::Duration;
    use test_r::test;

    #[test]
    fn the_storage_mode_shows_its_name_and_its_root() {
        let root = || Box::from(std::path::Path::new("/var/lib/golem/agents"));
        assert_eq!(
            [
                super::FilesystemStorageMode::Temporary,
                super::FilesystemStorageMode::Directory { root: root() },
                super::FilesystemStorageMode::ManagedXfs {
                    root: root(),
                    xfs_quotad_socket: Box::from(std::path::Path::new(
                        "/run/golem-quota/xfs-quotad.sock"
                    )),
                },
                super::FilesystemStorageMode::ReflinkXfs { root: root() },
                super::FilesystemStorageMode::Apfs { root: root() },
            ]
            .map(|storage| storage.to_safe_string()),
            [
                "temporary directories",
                "directory at /var/lib/golem/agents",
                "managed XFS at /var/lib/golem/agents, with xfs-quotad at \
                 /run/golem-quota/xfs-quotad.sock",
                "reflink XFS at /var/lib/golem/agents",
                "APFS for local development at /var/lib/golem/agents",
            ]
        );
    }

    #[test]
    fn default_listeners_bind_ipv4_and_registration_uses_the_source_ip() {
        let config = GolemConfig::default();

        assert_eq!(config.http_addr().to_string(), "0.0.0.0:8082");
        assert_eq!(config.grpc_addr().to_string(), "0.0.0.0:9093");
        assert_eq!(config.grpc.advertised_ip, None);
    }

    #[test]
    fn bind_address_and_advertised_ip_are_read_from_toml() {
        use figment::Figment;
        use figment::providers::{Format, Serialized, Toml};

        let config: GolemConfig = Figment::new()
            .merge(Serialized::defaults(GolemConfig::default()))
            .merge(Toml::string(
                r#"
                bind_address = "::"

                [grpc]
                advertised_ip = "fdaa:0:1:a7b::2"
                "#,
            ))
            .extract()
            .unwrap();

        assert_eq!(config.grpc_addr().to_string(), "[::]:9093");
        assert_eq!(
            config.grpc.advertised_ip,
            Some("fdaa:0:1:a7b::2".parse().unwrap())
        );
        config.validate().unwrap();
    }

    #[test]
    fn config_rejects_an_advertised_ip_that_cannot_be_dialed() {
        for advertised_ip in [
            "0.0.0.0",
            "::",
            "::ffff:0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "ff02::1",
            "fe80::1",
        ] {
            let mut config = GolemConfig {
                bind_address: "::".parse().unwrap(),
                ..Default::default()
            };
            config.grpc.advertised_ip = Some(advertised_ip.parse().unwrap());

            assert!(
                config.validate().is_err(),
                "{advertised_ip} must be rejected"
            );
        }
    }

    #[test]
    fn config_rejects_an_ipv6_advertised_ip_on_an_ipv4_listener() {
        let mut config = GolemConfig::default();
        config.grpc.advertised_ip = Some("fdaa:0:1:a7b::2".parse().unwrap());
        assert!(config.validate().is_err());

        config.bind_address = "::".parse().unwrap();
        config.validate().unwrap();

        let mut config = GolemConfig::default();
        config.grpc.advertised_ip = Some("::ffff:10.0.0.5".parse().unwrap());
        config.validate().unwrap();

        let mut config = GolemConfig {
            bind_address: "::ffff:0.0.0.0".parse().unwrap(),
            ..Default::default()
        };
        config.grpc.advertised_ip = Some("fdaa:0:1:a7b::2".parse().unwrap());
        assert!(config.validate().is_err());
    }

    #[test]
    fn config_rejects_an_ipv4_advertised_ip_on_a_specific_ipv6_listener() {
        let mut config = GolemConfig {
            bind_address: "fdaa:0:1:a7b::2".parse().unwrap(),
            ..Default::default()
        };
        config.grpc.advertised_ip = Some("10.0.0.5".parse().unwrap());
        assert!(config.validate().is_err());

        config.bind_address = "::".parse().unwrap();
        config.validate().unwrap();
    }

    #[test]
    fn config_accepts_separate_s3_snapshot_buckets() {
        let config = GolemConfig {
            blob_storage: golem_service_base::config::BlobStorageConfig::default_s3(),
            ..Default::default()
        };

        config.validate().unwrap();
    }

    #[test]
    fn default_and_example_configs_are_valid() {
        use golem_common::config::HasConfigExamples;

        GolemConfig::default().validate().unwrap();
        for (name, config) in GolemConfig::examples() {
            config
                .validate()
                .unwrap_or_else(|error| panic!("{name}: {error}"));
        }
    }

    #[test]
    fn config_accepts_one_s3_bucket_for_every_namespace_with_namespace_prefixes() {
        let bucket = "golem".to_string();
        let config = GolemConfig {
            blob_storage: golem_service_base::config::BlobStorageConfig::S3(
                golem_service_base::config::S3BlobStorageConfig {
                    namespace_prefixes: true,
                    compilation_cache_bucket: bucket.clone(),
                    custom_data_bucket: bucket.clone(),
                    oplog_payload_bucket: bucket.clone(),
                    compressed_oplog_buckets: vec![bucket.clone()],
                    initial_agent_files_bucket: bucket.clone(),
                    components_bucket: bucket.clone(),
                    filesystem_snapshots_bucket: bucket,
                    ..Default::default()
                },
            ),
            ..Default::default()
        };

        config.validate().unwrap();
    }

    #[test]
    fn config_rejects_shared_s3_snapshot_bucket() {
        let config = GolemConfig {
            blob_storage: golem_service_base::config::BlobStorageConfig::S3(
                golem_service_base::config::S3BlobStorageConfig {
                    custom_data_bucket: "shared-bucket".to_string(),
                    filesystem_snapshots_bucket: "shared-bucket".to_string(),
                    ..Default::default()
                },
            ),
            ..Default::default()
        };
        assert!(matches!(
            config.filesystem_snapshots,
            FilesystemSnapshotsConfig::Disabled(_)
        ));

        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("filesystem_snapshots_bucket"), "{error}");
        assert!(error.contains("custom_data_bucket"), "{error}");
    }

    #[test]
    fn mcp_transport_config_roundtrips_and_validates() {
        let mut config = GolemConfig::default();
        config.mcp_transport.request_bytes = 1234;
        config.mcp_transport.concurrency = 3;
        let serialized = serde_json::to_value(&config).unwrap();
        let decoded: GolemConfig = serde_json::from_value(serialized).unwrap();
        assert_eq!(decoded.mcp_transport.request_bytes, 1234);
        assert_eq!(decoded.mcp_transport.concurrency, 3);
        assert!(decoded.validate().is_ok());

        config.mcp_transport.concurrency = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn durable_stream_config_uses_byte_size() {
        let config = DurableStreamConfig::default();
        let mut serialized = serde_json::to_value(&config).unwrap();
        assert_eq!(serialized["external_batch_max_size"], "8388608 B");
        assert!(serialized.get("external_batch_max_bytes").is_none());
        serialized["external_batch_max_size"] = Value::from("1536 KiB");
        let decoded: DurableStreamConfig = serde_json::from_value(serialized.clone()).unwrap();
        assert_eq!(decoded.external_batch_max_size, 1_572_864);
        assert!(decoded.validate().is_ok());
        assert!(
            decoded
                .to_safe_string()
                .contains("external batch maximum size: 1.50 MiB")
        );
        for invalid in ["0 B", "1.5 MiB"] {
            serialized["external_batch_max_size"] = Value::from(invalid);
            assert!(serde_json::from_value::<DurableStreamConfig>(serialized.clone()).is_err());
        }
    }

    #[test]
    fn durable_stream_config_requires_nonzero_recovery_retry_without_a_lease_deadline() {
        let mut config = DurableStreamConfig::default();
        assert!(config.validate().is_ok());
        config.reconciliation_interval = Duration::from_secs(3600);
        assert!(config.validate().is_ok());
        config.reconciliation_interval = Duration::ZERO;
        assert!(config.validate().is_err());
    }

    #[test]
    fn invocation_results_config_rejects_invalid_lookup_structures() {
        let mut config = InvocationResultsConfig::default();
        assert!(config.validate().is_ok());

        config.bloom_bits = 0;
        assert!(config.validate().is_err());

        config.bloom_bits = 1;
        config.bloom_hashes = 0;
        assert!(config.validate().is_err());

        config.bloom_hashes = 1;
        config.physical_index_catch_up_chunk_size = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn mcp_oauth_deadline_leaves_time_for_registry_response() {
        let timeout = GolemConfig::default()
            .registry_service
            .client_config
            .request_timeout
            .unwrap();
        assert!(
            golem_mcp_import::oauth::Limits::default().timeout + Duration::from_secs(5) < timeout
        );
    }

    #[test]
    fn invocation_results_config_constructs_configured_membership() {
        let config = InvocationResultsConfig {
            recent_capacity: 2,
            bloom_bits: 128,
            bloom_hashes: 3,
            ..InvocationResultsConfig::default()
        };
        let mut membership = config.membership();
        for index in 1..=6 {
            membership.insert(
                golem_common::model::IdempotencyKey::fresh(),
                golem_common::model::oplog::OplogIndex::from_u64(index),
            );
        }

        assert_eq!(membership.len(), 2);
        assert!(!membership.is_exact_complete());
    }

    #[test]
    fn live_stream_event_broadcast_capacity_defaults_to_32() {
        let limits = Limits::default();

        assert_eq!(limits.live_stream_event_broadcast_capacity.get(), 32);
        let decoded: Limits =
            serde_json::from_value(serde_json::to_value(&limits).unwrap()).unwrap();
        assert_eq!(decoded.live_stream_event_broadcast_capacity.get(), 32);
        assert!(
            limits
                .to_safe_string()
                .contains("live stream event broadcast capacity: 32")
        );
    }

    #[test]
    fn live_stream_event_broadcast_capacity_rejects_zero() {
        let mut serialized = serde_json::to_value(Limits::default()).unwrap();
        let Value::Object(fields) = &mut serialized else {
            panic!("limits must serialize as an object");
        };
        fields.insert(
            "live_stream_event_broadcast_capacity".to_string(),
            Value::from(0),
        );

        assert!(serde_json::from_value::<Limits>(serialized).is_err());
    }

    const KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f\
                       202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f";

    fn enabled(config: Value) -> Result<FilesystemSnapshotStoreConfig, String> {
        serde_json::from_value::<FilesystemSnapshotsConfig>(json!({
            "type": "Enabled",
            "config": config,
        }))
        .map_err(|error| error.to_string())
        .and_then(|parsed| match parsed {
            FilesystemSnapshotsConfig::Enabled(store) => Ok(*store),
            FilesystemSnapshotsConfig::Disabled(_) => Err("disabled".to_string()),
        })
    }

    fn refusal(config: Value) -> String {
        enabled(config).unwrap_err()
    }

    #[test]
    fn filesystem_snapshots_are_disabled_by_default() {
        let config = GolemConfig::default().filesystem_snapshots;

        assert!(
            matches!(config, FilesystemSnapshotsConfig::Disabled(_)),
            "{config:?}"
        );
    }

    #[test]
    fn filesystem_snapshots_serialization_uses_enabled_and_disabled() {
        [
            (FilesystemSnapshotsKind::Enabled, "Enabled"),
            (FilesystemSnapshotsKind::Disabled, "Disabled"),
        ]
        .into_iter()
        .for_each(|(kind, name)| {
            let encoded = serde_json::to_value(kind).unwrap();
            assert_eq!(encoded, json!(name));
            assert_eq!(
                serde_json::from_value::<FilesystemSnapshotsKind>(encoded).unwrap(),
                kind,
            );
        });
        let config: FilesystemSnapshotsConfig = serde_json::from_value(json!({
            "type": "Enabled",
            "config": { "repository_key": KEY },
        }))
        .unwrap();
        let encoded = serde_json::to_value(config).unwrap();
        assert_eq!(encoded["type"], "Enabled");
        assert!(matches!(
            serde_json::from_value::<FilesystemSnapshotsConfig>(encoded).unwrap(),
            FilesystemSnapshotsConfig::Enabled(_),
        ));
    }

    #[test]
    fn filesystem_kinds_serialize_as_the_type_tags_of_their_owners() {
        let root: Box<Path> = Path::new("agents").into();
        [
            FilesystemStorageMode::Temporary,
            FilesystemStorageMode::Directory { root: root.clone() },
            FilesystemStorageMode::ManagedXfs {
                root: root.clone(),
                xfs_quotad_socket: root.clone(),
            },
            FilesystemStorageMode::ReflinkXfs { root: root.clone() },
            FilesystemStorageMode::Apfs { root },
        ]
        .into_iter()
        .for_each(|mode| {
            assert_eq!(
                serde_json::to_value(&mode).unwrap()["type"],
                serde_json::to_value(mode.kind()).unwrap(),
                "{mode:?}"
            );
        });
        [
            FilesystemSnapshotsConfig::default(),
            FilesystemSnapshotsConfig::Enabled(Box::new(
                enabled(json!({ "repository_key": KEY })).unwrap(),
            )),
        ]
        .into_iter()
        .for_each(|config| {
            assert_eq!(
                serde_json::to_value(&config).unwrap()["type"],
                serde_json::to_value(config.kind()).unwrap(),
                "{:?}",
                config.kind()
            );
        });
    }

    #[test]
    fn filesystem_snapshots_enabled_config_reads_the_key_the_deadline_and_the_thread_counts() {
        let store = enabled(json!({
            "repository_key": KEY,
            "storage_call_deadline": "45s",
            "restore_reader_threads": 7,
            "save_threads": 3,
        }))
        .unwrap();

        assert_eq!(
            (
                store.repository_key().bytes().to_vec(),
                store.storage_call_deadline(),
                store.restore_reader_threads().get(),
                store.save_threads().get(),
            ),
            ((0..64).collect::<Vec<u8>>(), Duration::from_secs(45), 7, 3)
        );
    }

    #[test]
    fn filesystem_snapshots_enabled_config_gives_the_defaults_of_the_fields_it_does_not_set() {
        let store = enabled(json!({ "repository_key": KEY })).unwrap();

        assert_eq!(
            (
                store.storage_call_deadline(),
                store.restore_reader_threads().get(),
                store.save_threads().get(),
            ),
            (Duration::from_secs(60), 6, 2)
        );
    }

    #[test]
    fn filesystem_snapshots_enabled_config_reads_the_upload_settings() {
        let store = enabled(json!({
            "repository_key": KEY,
            "max_concurrent_uploads": 3,
            "max_concurrent_restores": 5,
            "confirmation_wait": "10s",
            "store_check_limit": "3s",
            "capture_wait": "2s",
            "retained_periodic_snapshots": 4,
            "retained_update_snapshots": 6,
            "max_pending_deletes_per_agent": 9,
            "storage_retry": {
                "max_attempts": 7,
                "min_delay": "1s",
                "max_delay": "30s",
                "multiplier": 2.0,
            },
        }))
        .unwrap();
        let uploads = store.uploads();

        assert_eq!(
            (
                uploads.max_concurrent_uploads().get(),
                uploads.max_concurrent_restores().get(),
                uploads.confirmation_wait(),
                uploads.store_check_limit(),
                uploads.capture_wait(),
                uploads.retained_periodic_snapshots().get(),
                uploads.retained_update_snapshots().get(),
                uploads.max_pending_deletes_per_agent().get(),
                store.storage_retry().clone(),
            ),
            (
                3,
                5,
                Duration::from_secs(10),
                Duration::from_secs(3),
                Duration::from_secs(2),
                4,
                6,
                9,
                RetryConfig {
                    max_attempts: 7,
                    min_delay: Duration::from_secs(1),
                    max_delay: Duration::from_secs(30),
                    multiplier: 2.0,
                    max_jitter_factor: None,
                },
            )
        );
    }

    #[test]
    fn filesystem_snapshots_enabled_config_gives_the_upload_defaults() {
        let store = enabled(json!({ "repository_key": KEY })).unwrap();
        let uploads = store.uploads();

        assert_eq!(
            (
                uploads.max_concurrent_uploads().get(),
                uploads.max_concurrent_restores().get(),
                uploads.confirmation_wait(),
                uploads.store_check_limit(),
                uploads.capture_wait(),
                uploads.retained_periodic_snapshots().get(),
                uploads.retained_update_snapshots().get(),
                uploads.max_pending_deletes_per_agent().get(),
                store.storage_retry().clone(),
            ),
            (
                4,
                8,
                Duration::from_secs(60),
                Duration::from_secs(5),
                Duration::from_secs(5),
                128,
                2,
                1024,
                RetryConfig {
                    max_attempts: 5,
                    min_delay: Duration::from_secs(2),
                    max_delay: Duration::from_secs(120),
                    multiplier: 4.0,
                    max_jitter_factor: None,
                },
            )
        );
    }

    #[test]
    fn filesystem_snapshots_store_settings_accept_a_retry_at_the_edges_and_refuse_one_past_them() {
        let with_retry = |min_delay: u64, max_delay: u64, multiplier: f64| {
            FilesystemSnapshotStoreConfig::new(KEY, Duration::from_secs(60), 1, 1)
                .and_then(|config| {
                    config.with_storage_retry(RetryConfig {
                        min_delay: Duration::from_secs(min_delay),
                        max_delay: Duration::from_secs(max_delay),
                        multiplier,
                        ..default_filesystem_snapshot_storage_retry()
                    })
                })
                .err()
        };

        assert_eq!(
            [
                with_retry(2, 2, 4.0),
                with_retry(3, 2, 4.0),
                with_retry(2, 120, 1.0),
                with_retry(2, 120, 0.999),
            ],
            [
                None,
                Some("storage_retry.min_delay must not be greater than max_delay".to_string()),
                None,
                Some("storage_retry.multiplier must be at least 1".to_string()),
            ]
        );
    }

    #[test]
    fn filesystem_snapshots_store_settings_refuse_a_jitter_factor_that_is_not_a_number() {
        let with_jitter = |factor: f64| {
            FilesystemSnapshotStoreConfig::new(KEY, Duration::from_secs(60), 1, 1)
                .and_then(|config| {
                    config.with_storage_retry(RetryConfig {
                        max_jitter_factor: Some(factor),
                        ..default_filesystem_snapshot_storage_retry()
                    })
                })
                .err()
        };
        let refused = "storage_retry.max_jitter_factor must be between 0 and 1".to_string();

        assert_eq!(
            [
                with_jitter(f64::NAN),
                with_jitter(f64::INFINITY),
                with_jitter(0.0),
                with_jitter(1.0),
            ],
            [Some(refused.clone()), Some(refused), None, None]
        );
    }

    #[test]
    fn filesystem_snapshots_enabled_config_refuses_zero_counts_zero_waits_and_a_bad_retry() {
        let retry = |max_attempts: u32, min_delay: &str, max_delay: &str, multiplier: f64| {
            json!({
                "repository_key": KEY,
                "storage_retry": {
                    "max_attempts": max_attempts,
                    "min_delay": min_delay,
                    "max_delay": max_delay,
                    "multiplier": multiplier,
                },
            })
        };
        let jitter = |factor: f64| {
            json!({
                "repository_key": KEY,
                "storage_retry": {
                    "max_attempts": 3,
                    "min_delay": "1s",
                    "max_delay": "2s",
                    "multiplier": 2.0,
                    "max_jitter_factor": factor,
                },
            })
        };
        let cases = [
            (
                json!({ "repository_key": KEY, "max_concurrent_uploads": 0 }),
                "max_concurrent_uploads must be greater than zero",
            ),
            (
                json!({ "repository_key": KEY, "max_concurrent_restores": 0 }),
                "max_concurrent_restores must be greater than zero",
            ),
            (
                json!({ "repository_key": KEY, "confirmation_wait": "0s" }),
                "confirmation_wait must be greater than zero",
            ),
            (
                json!({ "repository_key": KEY, "store_check_limit": "0s" }),
                "store_check_limit must be greater than zero",
            ),
            (
                json!({ "repository_key": KEY, "capture_wait": "0s" }),
                "capture_wait must be greater than zero",
            ),
            (
                json!({ "repository_key": KEY, "retained_periodic_snapshots": 0 }),
                "retained_periodic_snapshots must be greater than zero",
            ),
            (
                json!({ "repository_key": KEY, "retained_update_snapshots": 0 }),
                "retained_update_snapshots must be greater than zero",
            ),
            (
                json!({ "repository_key": KEY, "max_pending_deletes_per_agent": 0 }),
                "max_pending_deletes_per_agent must be greater than zero",
            ),
            (
                retry(0, "1s", "2s", 2.0),
                "storage_retry.max_attempts must be greater than zero",
            ),
            (
                retry(3, "3s", "2s", 2.0),
                "storage_retry.min_delay must not be greater than max_delay",
            ),
            (
                retry(3, "1s", "2s", 0.5),
                "storage_retry.multiplier must be at least 1",
            ),
            (
                jitter(-0.5),
                "storage_retry.max_jitter_factor must be between 0 and 1",
            ),
            (
                jitter(1e20),
                "storage_retry.max_jitter_factor must be between 0 and 1",
            ),
        ];

        let unexpected = cases
            .into_iter()
            .map(|(config, reason)| (refusal(config), reason))
            .filter(|(error, reason)| !error.contains(reason))
            .collect::<Vec<_>>();

        assert_eq!(unexpected, Vec::<(String, &str)>::new());
    }

    #[test]
    fn filesystem_snapshots_enabled_config_accepts_a_deadline_from_one_second_to_an_eighth_of_the_grace()
     {
        let deadline = |text: &str| {
            enabled(json!({ "repository_key": KEY, "storage_call_deadline": text }))
                .map(|store| store.storage_call_deadline())
                .map_err(|error| error.contains("storage_call_deadline must be from 1s to 112.5s"))
        };

        assert_eq!(
            [
                deadline("0s"),
                deadline("999ms"),
                deadline("1s"),
                deadline("60s"),
                deadline("112500ms"),
                deadline("112501ms"),
            ],
            [
                Err(true),
                Err(true),
                Ok(Duration::from_secs(1)),
                Ok(Duration::from_secs(60)),
                Ok(Duration::from_millis(112_500)),
                Err(true),
            ]
        );
    }

    #[test]
    fn filesystem_snapshots_enabled_config_refuses_zero_restore_reader_threads() {
        assert!(
            refusal(json!({ "repository_key": KEY, "restore_reader_threads": 0 }))
                .contains("restore_reader_threads must be greater than zero")
        );
    }

    #[test]
    fn filesystem_snapshots_enabled_config_refuses_zero_save_threads() {
        assert!(
            refusal(json!({ "repository_key": KEY, "save_threads": 0 }))
                .contains("save_threads must be greater than zero")
        );
    }

    #[test]
    fn filesystem_snapshots_enabled_config_refuses_an_empty_short_or_non_hex_key() {
        let non_hex = format!("{}g", &KEY[..127]);
        let cases = [
            (json!({ "repository_key": "" }), "must not be empty"),
            (
                json!({ "repository_key": &KEY[..126] }),
                "must be 128 hex characters",
            ),
            (
                json!({ "repository_key": format!("{KEY}00") }),
                "must be 128 hex characters",
            ),
            (
                json!({ "repository_key": non_hex }),
                "must be 128 hex characters",
            ),
            (json!({}), "missing field `repository_key`"),
        ];

        let unexpected = cases
            .into_iter()
            .map(|(config, reason)| (refusal(config), reason))
            .filter(|(error, reason)| !error.contains(reason))
            .collect::<Vec<_>>();

        assert_eq!(unexpected, Vec::<(String, &str)>::new());
    }

    #[test]
    fn filesystem_snapshots_enabled_config_hides_the_key() {
        let store = enabled(json!({ "repository_key": KEY })).unwrap();
        let shown = FilesystemSnapshotsConfig::Enabled(Box::new(store.clone())).to_safe_string();
        let debugged = format!("{store:?}");

        assert_eq!(
            (
                shown.contains("0001020304"),
                debugged.contains("0001020304"),
                shown.contains("repository key: ****"),
            ),
            (false, false, true)
        );
    }
}

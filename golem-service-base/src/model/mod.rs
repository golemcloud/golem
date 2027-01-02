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

pub mod agent_secret;
pub mod auth;
pub mod component;
pub mod environment;
pub mod mcp_import;
pub mod plugin_registration;
pub mod quota_lease;
pub mod retry_policy;
pub mod tool_command;

use bytes::Bytes;
use derive_more::Display;
use desert_rust::BinaryCodec;
use futures::Stream;
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentFileSystemNode, AgentFileSystemNodeKind, AgentUpdateMode};
use golem_common::model::agent::{AgentTypeName, DeployedRegisteredAgentType};
use golem_common::model::component::{
    AgentFilePermissions, ComponentRevision, PluginInstallationAction,
};
use golem_common::model::filesystem::{FileReadError, FileReadHead, FileReadSource};
use golem_common::model::oplog::{AgentLogPageEntry, OplogCursor, OplogScan, PublicOplogPageEntry};
use golem_common::model::{
    AgentFilter, AgentFingerprint, AgentId, OplogIndex, PageScanRequest, ScanCursor,
};
use poem_openapi::Object;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::pin::Pin;
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize, Object)]
#[serde(rename_all = "camelCase")]
#[oai(rename_all = "camelCase")]
pub struct CompleteParameters {
    pub oplog_idx: u64,
    /// Fingerprint of the agent incarnation that created the promise.
    pub fingerprint: AgentFingerprint,
    pub data: Vec<u8>,
}

impl From<CompleteParameters> for golem_api_grpc::proto::golem::worker::CompleteParameters {
    fn from(value: CompleteParameters) -> Self {
        Self {
            oplog_idx: value.oplog_idx,
            fingerprint: Some(value.fingerprint.0.into()),
            data: value.data,
        }
    }
}

// TODO: move these response types to common and configure the client generator to use them.
// TODO: replace empty responses with NoContentResponse

#[derive(Debug, Clone, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize, Object)]
pub struct DeleteWorkerResponse {}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize, Object)]
pub struct SimulateCrashResponse {}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize, Object)]
pub struct ResumeResponse {}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize, Object)]
#[serde(rename_all = "camelCase")]
#[oai(rename_all = "camelCase")]
pub struct UpdateWorkerResponse {
    pub update_attempt_index: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize, Object)]
pub struct ActivatePluginResponse {}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize, Object)]
pub struct DeactivatePluginResponse {}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize, Object)]
pub struct RevertWorkerResponse {}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize, Object)]
#[serde(rename_all = "camelCase")]
#[oai(rename_all = "camelCase")]
pub struct ForkWorkerResponse {
    pub agent_id: AgentId,
}

/// A page of an agent's recorded output: its lines and the cursor of the next page.
#[derive(Debug, Clone, Serialize, Deserialize, Object)]
#[serde(rename_all = "camelCase")]
#[oai(rename_all = "camelCase")]
pub struct AgentLogPage {
    pub entries: Vec<AgentLogPageEntry>,
    pub next: Option<OplogCursor>,
    /// The last oplog index when the page was read.
    pub last_index: u64,
}

impl From<GetOplogResponse> for AgentLogPage {
    /// The output of a page of `Log` oplog entries, without their attribution and trace context.
    fn from(page: GetOplogResponse) -> Self {
        Self {
            entries: page
                .entries
                .into_iter()
                .filter_map(AgentLogPageEntry::from_oplog_page_entry)
                .collect(),
            next: page.next,
            last_index: page.last_index,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Object)]
#[serde(rename_all = "camelCase")]
#[oai(rename_all = "camelCase")]
pub struct GetOplogResponse {
    pub entries: Vec<PublicOplogPageEntry>,
    pub next: Option<OplogCursor>,
    pub first_index_in_chunk: u64,
    pub last_index: u64,
    // The scan accounting of a range read, which names `to`; absent for other reads.
    pub scan: Option<OplogScan>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Object)]
#[serde(rename_all = "camelCase")]
#[oai(rename_all = "camelCase")]
pub struct GetFilesResponse {
    pub source: AgentFilesSource,
    pub nodes: Vec<AgentFileSystemNode>,
}

/// Where a listing found the files of an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Object)]
#[serde(rename_all = "camelCase")]
#[oai(rename_all = "camelCase")]
pub struct AgentFilesSource {
    pub kind: AgentFilesSourceKind,
    /// The oplog index of the filesystem snapshot record, when the kind is `snapshot`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[oai(skip_serializing_if_is_none)]
    pub oplog_index: Option<OplogIndex>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, poem_openapi::Enum)]
#[serde(rename_all = "kebab-case")]
#[oai(rename_all = "kebab-case")]
pub enum AgentFilesSourceKind {
    /// The live files of the agent.
    Live,
    /// The files of a filesystem snapshot.
    Snapshot,
}

impl From<FileReadSource> for AgentFilesSource {
    fn from(value: FileReadSource) -> Self {
        match value {
            FileReadSource::Live => Self {
                kind: AgentFilesSourceKind::Live,
                oplog_index: None,
            },
            FileReadSource::Snapshot { index } => Self {
                kind: AgentFilesSourceKind::Snapshot,
                oplog_index: Some(index),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Object)]
#[serde(rename_all = "camelCase")]
#[oai(rename_all = "camelCase")]
pub struct UpdateWorkerRequest {
    pub mode: AgentUpdateMode,
    pub target_revision: ComponentRevision,
    #[serde(default)]
    #[oai(default)]
    pub disable_wakeup: bool,
    /// How long a manual update waits for the agent to become idle, in nanoseconds. Meanwhile the
    /// agent starts no invocation. An update that waits longer fails with `update-drain-timeout`.
    /// The default is 60 seconds. With `disableWakeup`, the time of an agent that does not run
    /// starts when the agent runs next. Only for manual updates.
    #[serde(default)]
    pub drain_timeout_nanos: Option<u64>,
    /// Request the cancellation of every running invocation and its background work, so that the
    /// agent becomes idle sooner. With `disableWakeup`, an agent that does not run gets the
    /// requests when it runs next. A request that fails does not fail the update. Needs the
    /// permission to cancel every invocation of the agent. Only for manual updates.
    #[serde(default)]
    #[oai(default)]
    pub cancel_in_flight: bool,
}

/// How a manual update waits for the agent to become idle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UpdateDrainOptions {
    /// The executor's default applies when it is absent.
    pub timeout_nanos: Option<u64>,
    /// Request the cancellation of every running invocation and its background work.
    pub cancel_in_flight: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Object)]
#[serde(rename_all = "camelCase")]
#[oai(rename_all = "camelCase")]
pub struct ForkWorkerRequest {
    pub oplog_index_cutoff: OplogIndex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Object)]
#[oai(rename_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub struct WorkersMetadataRequest {
    pub filter: Option<AgentFilter>,
    pub cursor: Option<ScanCursor>,
    pub count: Option<u64>,
    pub precise: Option<bool>,
    // Makes the call a call of a listing page: the call takes no fast path, is not retried, and
    // scans at most the smaller of these keys and this time and of the executor's page share and
    // scan time. The response then has `pageScan`.
    pub page_scan: Option<PageScanRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonthlyResourcePolicy {
    pub period: golem_common::model::account_usage::AccountUsagePeriod,
    pub mode: golem_common::model::account_usage::MonthlyUsageMode,
    pub available_fuel: u64,
    pub available_memory_gb_seconds: u64,
    pub available_memory_byte_nanoseconds_remainder: u64,
    pub available_durable_storage_byte_seconds: u64,
    pub available_durable_storage_byte_nanoseconds_remainder: u64,
    pub available_ephemeral_storage_byte_seconds: u64,
    pub available_ephemeral_storage_byte_nanoseconds_remainder: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceLimits {
    pub monthly_usage_mode_revision: u64,
    pub monthly_policy_revision: u64,
    pub monthly_policy: MonthlyResourcePolicy,
    pub monthly_policy_status: MonthlyResourcePolicyStatus,
    pub max_memory_per_worker: u64,
    pub max_table_elements_per_worker: u64,
    pub max_disk_space_per_worker: u64,
    pub per_invocation_http_call_limit: u64,
    pub per_invocation_rpc_call_limit: u64,
    pub available_http_calls: u64,
    pub available_rpc_calls: u64,
    pub available_blob_storage_bytes: u64,
    pub max_concurrent_agents_per_executor: u64,
    pub oplog_writes_per_second: u64,
    pub usage_update_applied: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Unavailable policy payloads do not refresh enforcement; delivery acknowledgement is independent.
pub enum MonthlyResourcePolicyStatus {
    Available,
    Unavailable,
}

impl From<ResourceLimits> for golem_api_grpc::proto::golem::common::ResourceLimits {
    fn from(value: ResourceLimits) -> Self {
        let monthly_policy = value.monthly_policy;
        Self {
            monthly_usage_mode_revision: value.monthly_usage_mode_revision,
            monthly_policy_revision: value.monthly_policy_revision,
            monthly_policy_status: match value.monthly_policy_status {
                MonthlyResourcePolicyStatus::Available => {
                    golem_api_grpc::proto::golem::common::MonthlyResourcePolicyStatus::Available
                        .into()
                }
                MonthlyResourcePolicyStatus::Unavailable => {
                    golem_api_grpc::proto::golem::common::MonthlyResourcePolicyStatus::Unavailable
                        .into()
                }
            },
            monthly_policy: Some(
                golem_api_grpc::proto::golem::common::MonthlyResourcePolicy {
                    period: Some(golem_api_grpc::proto::golem::common::AccountUsagePeriod {
                        year: monthly_policy.period.year,
                        month: monthly_policy.period.month,
                    }),
                    mode: match monthly_policy.mode {
                        golem_common::model::account_usage::MonthlyUsageMode::HardLimit => {
                            golem_api_grpc::proto::golem::common::MonthlyUsageMode::HardLimit.into()
                        }
                        golem_common::model::account_usage::MonthlyUsageMode::AllowOverage => {
                            golem_api_grpc::proto::golem::common::MonthlyUsageMode::AllowOverage
                                .into()
                        }
                    },
                    available_fuel: monthly_policy.available_fuel,
                    available_memory_gb_seconds: monthly_policy.available_memory_gb_seconds,
                    available_memory_byte_nanoseconds_remainder: monthly_policy
                        .available_memory_byte_nanoseconds_remainder,
                    available_durable_storage_byte_seconds: monthly_policy
                        .available_durable_storage_byte_seconds,
                    available_durable_storage_byte_nanoseconds_remainder: monthly_policy
                        .available_durable_storage_byte_nanoseconds_remainder,
                    available_ephemeral_storage_byte_seconds: monthly_policy
                        .available_ephemeral_storage_byte_seconds,
                    available_ephemeral_storage_byte_nanoseconds_remainder: monthly_policy
                        .available_ephemeral_storage_byte_nanoseconds_remainder,
                },
            ),
            max_memory_per_worker: value.max_memory_per_worker,
            max_table_elements_per_worker: value.max_table_elements_per_worker,
            max_disk_space_per_worker: value.max_disk_space_per_worker,
            per_invocation_http_call_limit: value.per_invocation_http_call_limit,
            per_invocation_rpc_call_limit: value.per_invocation_rpc_call_limit,
            available_http_calls: value.available_http_calls,
            available_rpc_calls: value.available_rpc_calls,
            available_blob_storage_bytes: value.available_blob_storage_bytes,
            max_concurrent_agents_per_executor: value.max_concurrent_agents_per_executor,
            oplog_writes_per_second: value.oplog_writes_per_second,
            usage_update_applied: value.usage_update_applied,
        }
    }
}

impl TryFrom<golem_api_grpc::proto::golem::common::ResourceLimits> for ResourceLimits {
    type Error = String;

    fn try_from(
        value: golem_api_grpc::proto::golem::common::ResourceLimits,
    ) -> Result<Self, Self::Error> {
        let monthly_policy = value.monthly_policy.ok_or("missing monthly_policy field")?;
        let monthly_policy_status =
            match golem_api_grpc::proto::golem::common::MonthlyResourcePolicyStatus::try_from(
                value.monthly_policy_status,
            )
            .map_err(|_| {
                format!(
                    "invalid monthly policy status: {}",
                    value.monthly_policy_status
                )
            })? {
                golem_api_grpc::proto::golem::common::MonthlyResourcePolicyStatus::Available => {
                    MonthlyResourcePolicyStatus::Available
                }
                golem_api_grpc::proto::golem::common::MonthlyResourcePolicyStatus::Unavailable => {
                    MonthlyResourcePolicyStatus::Unavailable
                }
            };
        let period = monthly_policy.period.ok_or("missing period field")?;
        if !(1..=12).contains(&period.month) {
            return Err(format!(
                "invalid account usage period month: {}",
                period.month
            ));
        }
        let mode = match golem_api_grpc::proto::golem::common::MonthlyUsageMode::try_from(
            monthly_policy.mode,
        )
        .map_err(|_| format!("invalid monthly usage mode: {}", monthly_policy.mode))?
        {
            golem_api_grpc::proto::golem::common::MonthlyUsageMode::HardLimit => {
                golem_common::model::account_usage::MonthlyUsageMode::HardLimit
            }
            golem_api_grpc::proto::golem::common::MonthlyUsageMode::AllowOverage => {
                golem_common::model::account_usage::MonthlyUsageMode::AllowOverage
            }
        };
        if monthly_policy.available_memory_byte_nanoseconds_remainder
            >= golem_common::model::account_usage::BYTE_NANOSECONDS_PER_GB_SECOND as u64
        {
            return Err(format!(
                "invalid available memory byte-nanoseconds remainder: {}",
                monthly_policy.available_memory_byte_nanoseconds_remainder
            ));
        }
        for (dimension, remainder) in [
            (
                "durable storage",
                monthly_policy.available_durable_storage_byte_nanoseconds_remainder,
            ),
            (
                "ephemeral storage",
                monthly_policy.available_ephemeral_storage_byte_nanoseconds_remainder,
            ),
        ] {
            if remainder >= 1_000_000_000 {
                return Err(format!(
                    "invalid available {dimension} byte-nanoseconds remainder: {remainder}"
                ));
            }
        }

        Ok(Self {
            monthly_usage_mode_revision: value.monthly_usage_mode_revision,
            monthly_policy_revision: value.monthly_policy_revision,
            monthly_policy_status,
            monthly_policy: MonthlyResourcePolicy {
                period: golem_common::model::account_usage::AccountUsagePeriod {
                    year: period.year,
                    month: period.month,
                },
                mode,
                available_fuel: monthly_policy.available_fuel,
                available_memory_gb_seconds: monthly_policy.available_memory_gb_seconds,
                available_memory_byte_nanoseconds_remainder: monthly_policy
                    .available_memory_byte_nanoseconds_remainder,
                available_durable_storage_byte_seconds: monthly_policy
                    .available_durable_storage_byte_seconds,
                available_durable_storage_byte_nanoseconds_remainder: monthly_policy
                    .available_durable_storage_byte_nanoseconds_remainder,
                available_ephemeral_storage_byte_seconds: monthly_policy
                    .available_ephemeral_storage_byte_seconds,
                available_ephemeral_storage_byte_nanoseconds_remainder: monthly_policy
                    .available_ephemeral_storage_byte_nanoseconds_remainder,
            },
            max_memory_per_worker: value.max_memory_per_worker,
            max_table_elements_per_worker: value.max_table_elements_per_worker,
            max_disk_space_per_worker: value.max_disk_space_per_worker,
            per_invocation_http_call_limit: value.per_invocation_http_call_limit,
            per_invocation_rpc_call_limit: value.per_invocation_rpc_call_limit,
            available_http_calls: value.available_http_calls,
            available_rpc_calls: value.available_rpc_calls,
            available_blob_storage_bytes: value.available_blob_storage_bytes,
            max_concurrent_agents_per_executor: value.max_concurrent_agents_per_executor,
            oplog_writes_per_second: value.oplog_writes_per_second,
            usage_update_applied: value.usage_update_applied,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountResourceLimits(pub HashMap<AccountId, ResourceLimits>);

impl TryFrom<golem_api_grpc::proto::golem::common::AccountResourceLimits>
    for AccountResourceLimits
{
    type Error = String;

    fn try_from(
        value: golem_api_grpc::proto::golem::common::AccountResourceLimits,
    ) -> Result<Self, Self::Error> {
        let entries: HashMap<AccountId, ResourceLimits> = value
            .entries
            .into_iter()
            .map(|e| {
                let account_id: AccountId =
                    e.account_id.ok_or("missing account_id field")?.try_into()?;
                let resource_limits: ResourceLimits = e
                    .resource_limits
                    .ok_or("missing resource_limits field")?
                    .try_into()?;
                Ok::<_, Self::Error>((account_id, resource_limits))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self(entries))
    }
}

impl From<AccountResourceLimits> for golem_api_grpc::proto::golem::common::AccountResourceLimits {
    fn from(value: AccountResourceLimits) -> Self {
        Self {
            entries: value
                .0
                .into_iter()
                .map(|(account_id, resource_limits)| {
                    golem_api_grpc::proto::golem::common::AccountResourceLimitsEntry {
                        account_id: Some(account_id.into()),
                        resource_limits: Some(resource_limits.into()),
                    }
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Object)]
pub struct BatchPluginInstallationUpdates {
    pub actions: Vec<PluginInstallationAction>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum GetFileSystemNodeResult {
    Ok(Vec<ComponentFileSystemNode>),
    File(ComponentFileSystemNode),
    NotFound,
}

/// Metadata and bounded bytes from one serialized filesystem generation. Consumers must poll
/// the body to EOF or drop it; errors after the head terminate the read without retrying it.
pub struct FileReadResponse {
    pub head: FileReadHead,
    /// Where the read found the file.
    pub source: FileReadSource,
    pub body: Pin<Box<dyn Stream<Item = Result<Bytes, FileReadError>> + Send + 'static>>,
}

impl std::fmt::Debug for FileReadResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileReadResponse")
            .field("head", &self.head)
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ComponentFileSystemNodeDetails {
    File {
        permissions: AgentFilePermissions,
        size: u64,
    },
    Directory,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ComponentFileSystemNode {
    pub name: String,
    pub last_modified: SystemTime,
    pub details: ComponentFileSystemNodeDetails,
}

impl From<ComponentFileSystemNode> for AgentFileSystemNode {
    fn from(value: ComponentFileSystemNode) -> Self {
        let last_modified = value
            .last_modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        match value.details {
            ComponentFileSystemNodeDetails::Directory => Self {
                name: value.name,
                last_modified,
                kind: AgentFileSystemNodeKind::Directory,
                permissions: None,
                size: None,
            },
            ComponentFileSystemNodeDetails::File { permissions, size } => Self {
                name: value.name,
                last_modified,
                kind: AgentFileSystemNodeKind::File,
                permissions: Some(permissions),
                size: Some(size),
            },
        }
    }
}

impl From<ComponentFileSystemNode> for golem_api_grpc::proto::golem::worker::FileSystemNode {
    fn from(value: ComponentFileSystemNode) -> Self {
        let last_modified = value
            .last_modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        match value.details {
            ComponentFileSystemNodeDetails::File { permissions, size } =>
                golem_api_grpc::proto::golem::worker::FileSystemNode {
                    value: Some(golem_api_grpc::proto::golem::worker::file_system_node::Value::File(
                        golem_api_grpc::proto::golem::worker::FileFileSystemNode {
                            name: value.name,
                            last_modified,
                            size,
                            permissions:
                            golem_api_grpc::proto::golem::component::AgentFilePermissions::from(permissions).into(),
                        }
                    ))
                },
            ComponentFileSystemNodeDetails::Directory =>
                golem_api_grpc::proto::golem::worker::FileSystemNode {
                    value: Some(golem_api_grpc::proto::golem::worker::file_system_node::Value::Directory(
                        golem_api_grpc::proto::golem::worker::DirectoryFileSystemNode {
                            name: value.name,
                            last_modified,
                        }
                    ))
                }
        }
    }
}

impl TryFrom<golem_api_grpc::proto::golem::worker::FileSystemNode> for ComponentFileSystemNode {
    type Error = anyhow::Error;

    fn try_from(
        value: golem_api_grpc::proto::golem::worker::FileSystemNode,
    ) -> Result<Self, Self::Error> {
        match value.value {
            Some(golem_api_grpc::proto::golem::worker::file_system_node::Value::Directory(
                golem_api_grpc::proto::golem::worker::DirectoryFileSystemNode {
                    name,
                    last_modified,
                },
            )) => Ok(ComponentFileSystemNode {
                name,
                last_modified: SystemTime::UNIX_EPOCH + Duration::from_secs(last_modified),
                details: ComponentFileSystemNodeDetails::Directory,
            }),
            Some(golem_api_grpc::proto::golem::worker::file_system_node::Value::File(
                golem_api_grpc::proto::golem::worker::FileFileSystemNode {
                    name,
                    last_modified,
                    size,
                    permissions,
                },
            )) => Ok(ComponentFileSystemNode {
                name,
                last_modified: SystemTime::UNIX_EPOCH + Duration::from_secs(last_modified),
                details: ComponentFileSystemNodeDetails::File {
                    permissions:
                        golem_api_grpc::proto::golem::component::AgentFilePermissions::try_from(
                            permissions,
                        )?
                        .into(),
                    size,
                },
            }),
            None => Err(anyhow::anyhow!("Missing value")),
        }
    }
}

/// Index type that can be safely converted to usize and conveniently sent over the wire due to fixed size.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Display, BinaryCodec)]
#[desert(transparent)]
pub struct SafeIndex(u32);

const _: () = {
    assert!(
        usize::BITS >= u32::BITS,
        "SafeIndex is backed to a u32 but needs to be able to be converted to a usize losslessly"
    );
};

impl SafeIndex {
    pub fn new(value: u32) -> Self {
        Self(value)
    }

    pub fn get(self) -> u32 {
        self.0
    }
}

impl From<u32> for SafeIndex {
    fn from(value: u32) -> Self {
        Self(value)
    }
}

impl From<SafeIndex> for u32 {
    fn from(value: SafeIndex) -> Self {
        value.0
    }
}

impl From<SafeIndex> for usize {
    fn from(value: SafeIndex) -> Self {
        // Safe due to assertion above
        value.get() as usize
    }
}

impl TryFrom<usize> for SafeIndex {
    type Error = String;

    fn try_from(value: usize) -> Result<Self, Self::Error> {
        Ok(SafeIndex::new(value.try_into().map_err(|_| {
            format!("PathSegmentIndex overflow: {value}")
        })?))
    }
}

impl<T> std::ops::Index<SafeIndex> for [T] {
    type Output = T;

    fn index(&self, index: SafeIndex) -> &Self::Output {
        &self[usize::from(index)]
    }
}
impl std::ops::AddAssign<u32> for SafeIndex {
    fn add_assign(&mut self, rhs: u32) {
        self.0 += rhs;
    }
}

#[derive(Debug, Clone, BinaryCodec)]
#[desert(evolution())]
pub struct AgentDeploymentDetails {
    pub agent_type_name: AgentTypeName,
    /// Webhook callback url of the agent missing the protocol in the front and `/{promise_id}` at the end.
    pub webhook_prefix_authority_and_path: Option<String>,
}

impl From<DeployedRegisteredAgentType> for AgentDeploymentDetails {
    fn from(value: DeployedRegisteredAgentType) -> Self {
        Self {
            agent_type_name: value.agent_type.type_name,
            webhook_prefix_authority_and_path: value.webhook_prefix_authority_and_path,
        }
    }
}

impl From<AgentDeploymentDetails>
    for golem_api_grpc::proto::golem::registry::AgentDeploymentDetails
{
    fn from(value: AgentDeploymentDetails) -> Self {
        Self {
            agent_type_name: value.agent_type_name.0,
            webhook_prefix_authority_and_path: value.webhook_prefix_authority_and_path,
        }
    }
}

impl From<golem_api_grpc::proto::golem::registry::AgentDeploymentDetails>
    for AgentDeploymentDetails
{
    fn from(value: golem_api_grpc::proto::golem::registry::AgentDeploymentDetails) -> Self {
        Self {
            agent_type_name: AgentTypeName(value.agent_type_name),
            webhook_prefix_authority_and_path: value.webhook_prefix_authority_and_path,
        }
    }
}

#[cfg(test)]
mod tests {
    use golem_api_grpc::proto::golem::common::{
        AccountResourceLimits as ProtoAccountResourceLimits, AccountUsagePeriod,
        MonthlyResourcePolicy, MonthlyUsageMode, ResourceLimits,
    };
    use golem_common::model::account::AccountId;
    use std::collections::HashMap;
    use test_r::test;

    #[test]
    fn monthly_policy_availability_and_committed_acknowledgement_survive_wire_roundtrip() {
        use golem_api_grpc::proto::golem::common::MonthlyResourcePolicyStatus as ProtoStatus;
        use prost::Message;
        for status in [ProtoStatus::Available, ProtoStatus::Unavailable] {
            let wire = ResourceLimits {
                monthly_policy: Some(monthly_resource_policy()),
                monthly_policy_status: status.into(),
                usage_update_applied: true,
                monthly_usage_mode_revision: 7,
                monthly_policy_revision: 9,
                ..Default::default()
            };
            let bytes = wire.encode_to_vec();
            let decoded = ResourceLimits::decode(bytes.as_slice()).unwrap();
            let model = super::ResourceLimits::try_from(decoded).unwrap();
            assert!(model.usage_update_applied);
            assert_eq!(model.monthly_policy_revision, 9);
            assert_eq!(
                model.monthly_policy.mode,
                golem_common::model::account_usage::MonthlyUsageMode::AllowOverage
            );
            assert_eq!(model.monthly_policy.available_memory_gb_seconds, 2);
            assert_eq!(
                model.monthly_policy_status,
                match status {
                    ProtoStatus::Available => super::MonthlyResourcePolicyStatus::Available,
                    ProtoStatus::Unavailable => super::MonthlyResourcePolicyStatus::Unavailable,
                }
            );
            let emitted: ResourceLimits = model.clone().into();
            assert_eq!(super::ResourceLimits::try_from(emitted).unwrap(), model);
        }
        let unknown = ResourceLimits {
            monthly_policy: Some(monthly_resource_policy()),
            monthly_policy_status: 99,
            ..Default::default()
        };
        assert!(
            super::ResourceLimits::try_from(unknown)
                .unwrap_err()
                .contains("invalid monthly policy status")
        );
    }

    fn monthly_resource_policy() -> MonthlyResourcePolicy {
        MonthlyResourcePolicy {
            period: Some(AccountUsagePeriod {
                year: 2026,
                month: 9,
            }),
            mode: MonthlyUsageMode::AllowOverage.into(),
            available_fuel: 1,
            available_memory_gb_seconds: 2,
            available_memory_byte_nanoseconds_remainder: 3,
            available_durable_storage_byte_seconds: 4,
            available_durable_storage_byte_nanoseconds_remainder: 5,
            available_ephemeral_storage_byte_seconds: 6,
            available_ephemeral_storage_byte_nanoseconds_remainder: 7,
        }
    }

    #[test]
    fn resource_limits_proto_concurrency_and_rate_limits_are_preserved() {
        for (max_concurrent_agents_per_executor, oplog_writes_per_second) in
            [(7, 500), (0, 500), (7, 0)]
        {
            let proto = ResourceLimits {
                monthly_policy: Some(monthly_resource_policy()),
                max_memory_per_worker: 2,
                max_table_elements_per_worker: 3,
                max_disk_space_per_worker: 4,
                per_invocation_http_call_limit: 0,
                per_invocation_rpc_call_limit: 0,
                available_http_calls: 0,
                available_rpc_calls: 0,
                available_blob_storage_bytes: 9,
                max_concurrent_agents_per_executor,
                oplog_writes_per_second,
                monthly_policy_status:
                    golem_api_grpc::proto::golem::common::MonthlyResourcePolicyStatus::Available
                        .into(),
                usage_update_applied: true,
                monthly_usage_mode_revision: 6,
                monthly_policy_revision: 7,
            };

            let converted: super::ResourceLimits = proto.try_into().unwrap();

            assert_eq!(
                converted.max_concurrent_agents_per_executor,
                max_concurrent_agents_per_executor
            );
            assert_eq!(converted.oplog_writes_per_second, oplog_writes_per_second);
            assert_eq!(converted.available_blob_storage_bytes, 9);
            assert_eq!(converted.monthly_usage_mode_revision, 6);
            assert_eq!(converted.monthly_policy_revision, 7);
            assert_eq!(converted.monthly_policy.period.year, 2026);
            assert_eq!(converted.monthly_policy.period.month, 9);
            assert_eq!(
                converted.monthly_policy.mode,
                golem_common::model::account_usage::MonthlyUsageMode::AllowOverage
            );
            assert_eq!(converted.monthly_policy.available_fuel, 1);
            assert_eq!(converted.monthly_policy.available_memory_gb_seconds, 2);
            assert_eq!(
                converted
                    .monthly_policy
                    .available_memory_byte_nanoseconds_remainder,
                3
            );
            assert_eq!(
                converted
                    .monthly_policy
                    .available_durable_storage_byte_seconds,
                4
            );
            assert_eq!(
                converted
                    .monthly_policy
                    .available_ephemeral_storage_byte_nanoseconds_remainder,
                7
            );
        }
    }

    #[test]
    fn resource_limits_monthly_resource_policy_converts_to_proto() {
        let limits = super::ResourceLimits {
            available_blob_storage_bytes: u64::MAX,
            monthly_usage_mode_revision: 6,
            monthly_policy_revision: 7,
            monthly_policy: super::MonthlyResourcePolicy {
                period: golem_common::model::account_usage::AccountUsagePeriod {
                    year: 2026,
                    month: 9,
                },
                mode: golem_common::model::account_usage::MonthlyUsageMode::AllowOverage,
                available_fuel: 123,
                available_memory_gb_seconds: 456,
                available_memory_byte_nanoseconds_remainder: 789,
                available_durable_storage_byte_seconds: 1_234,
                available_durable_storage_byte_nanoseconds_remainder: 567,
                available_ephemeral_storage_byte_seconds: 8_901,
                available_ephemeral_storage_byte_nanoseconds_remainder: 234,
            },
            max_memory_per_worker: 0,
            max_table_elements_per_worker: 0,
            max_disk_space_per_worker: 0,
            per_invocation_http_call_limit: 0,
            per_invocation_rpc_call_limit: 0,
            available_http_calls: 0,
            available_rpc_calls: 0,
            max_concurrent_agents_per_executor: 7,
            oplog_writes_per_second: 8,
            monthly_policy_status: crate::model::MonthlyResourcePolicyStatus::Available,
            usage_update_applied: true,
        };

        let proto: ResourceLimits = limits.clone().into();
        assert_eq!(proto.monthly_policy_revision, 7);
        let monthly_policy = proto.monthly_policy.unwrap();
        assert_eq!(monthly_policy.period.unwrap().month, 9);
        assert_eq!(
            MonthlyUsageMode::try_from(monthly_policy.mode).unwrap(),
            MonthlyUsageMode::AllowOverage
        );
        assert_eq!(monthly_policy.available_fuel, 123);
        assert_eq!(monthly_policy.available_memory_gb_seconds, 456);
        assert_eq!(
            monthly_policy.available_memory_byte_nanoseconds_remainder,
            789
        );
        assert_eq!(monthly_policy.available_durable_storage_byte_seconds, 1_234);
        assert_eq!(
            monthly_policy.available_ephemeral_storage_byte_nanoseconds_remainder,
            234
        );

        let account_limits =
            super::AccountResourceLimits(HashMap::from([(AccountId::SYSTEM, limits)]));
        let proto: ProtoAccountResourceLimits = account_limits.into();
        assert_eq!(proto.entries.len(), 1);
        let entry = &proto.entries[0];
        assert!(entry.account_id.is_some());
        assert_eq!(
            entry
                .resource_limits
                .as_ref()
                .and_then(|limits| limits.monthly_policy.as_ref())
                .map(|policy| policy.available_memory_gb_seconds),
            Some(456)
        );
    }

    #[test]
    fn resource_limits_proto_requires_valid_monthly_resource_policy() {
        let missing_policy = ResourceLimits::default();
        assert!(super::ResourceLimits::try_from(missing_policy).is_err());

        let invalid_month = ResourceLimits {
            monthly_policy: Some(MonthlyResourcePolicy {
                period: Some(AccountUsagePeriod {
                    year: 2026,
                    month: 13,
                }),
                mode: MonthlyUsageMode::HardLimit.into(),
                available_fuel: 0,
                available_memory_gb_seconds: 0,
                available_memory_byte_nanoseconds_remainder: 0,
                available_durable_storage_byte_seconds: 0,
                available_durable_storage_byte_nanoseconds_remainder: 0,
                available_ephemeral_storage_byte_seconds: 0,
                available_ephemeral_storage_byte_nanoseconds_remainder: 0,
            }),
            ..Default::default()
        };
        assert!(super::ResourceLimits::try_from(invalid_month).is_err());

        let unknown_mode = ResourceLimits {
            monthly_policy: Some(MonthlyResourcePolicy {
                period: Some(AccountUsagePeriod {
                    year: 2026,
                    month: 9,
                }),
                mode: 99,
                available_fuel: 0,
                available_memory_gb_seconds: 0,
                available_memory_byte_nanoseconds_remainder: 0,
                available_durable_storage_byte_seconds: 0,
                available_durable_storage_byte_nanoseconds_remainder: 0,
                available_ephemeral_storage_byte_seconds: 0,
                available_ephemeral_storage_byte_nanoseconds_remainder: 0,
            }),
            ..Default::default()
        };
        assert!(super::ResourceLimits::try_from(unknown_mode).is_err());

        let invalid_memory_remainder = ResourceLimits {
            monthly_policy: Some(MonthlyResourcePolicy {
                period: Some(AccountUsagePeriod {
                    year: 2026,
                    month: 9,
                }),
                mode: MonthlyUsageMode::HardLimit.into(),
                available_fuel: 0,
                available_memory_gb_seconds: 0,
                available_memory_byte_nanoseconds_remainder:
                    golem_common::model::account_usage::BYTE_NANOSECONDS_PER_GB_SECOND as u64,
                available_durable_storage_byte_seconds: 0,
                available_durable_storage_byte_nanoseconds_remainder: 0,
                available_ephemeral_storage_byte_seconds: 0,
                available_ephemeral_storage_byte_nanoseconds_remainder: 0,
            }),
            ..Default::default()
        };
        assert!(super::ResourceLimits::try_from(invalid_memory_remainder).is_err());

        let invalid_storage_remainder = ResourceLimits {
            monthly_policy: Some(MonthlyResourcePolicy {
                period: Some(AccountUsagePeriod {
                    year: 2026,
                    month: 9,
                }),
                mode: MonthlyUsageMode::HardLimit.into(),
                available_fuel: 0,
                available_memory_gb_seconds: 0,
                available_memory_byte_nanoseconds_remainder: 0,
                available_durable_storage_byte_seconds: 0,
                available_durable_storage_byte_nanoseconds_remainder: 1_000_000_000,
                available_ephemeral_storage_byte_seconds: 0,
                available_ephemeral_storage_byte_nanoseconds_remainder: 0,
            }),
            ..Default::default()
        };
        assert!(super::ResourceLimits::try_from(invalid_storage_remainder).is_err());
    }
}

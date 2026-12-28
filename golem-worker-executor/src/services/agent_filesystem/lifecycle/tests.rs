use super::*;
use crate::filesystem::errors::OperationContext;
use crate::filesystem::host_directories::HostDirectory;
use crate::filesystem::sandbox::{
    ScriptedSandboxFilesystemControl, ScriptedSandboxFilesystemProvisioning, ScriptedSandboxPath,
    ScriptedSandboxPathBase, ScriptedSandboxPathCall,
};
use crate::filesystem::volume::FilesystemAllocation;
use crate::filesystem_pressure::FilesystemWriteRecoveryAuthority;

use crate::services::active_agents::{ConcurrentAgentsScheduler, MemoryGrant};
use crate::services::agent_filesystem::ExecutorDirectories;
use crate::services::golem_config::{
    FilesystemStorageConfig, FilesystemStorageMode, GolemConfig, ResourceUsageMeteringConfig,
};
use crate::services::linear_memory::LinearMemoryTracker;
use crate::services::resource_limits::AtomicResourceEntry;
use crate::services::resource_usage_metering::close_window;
use futures::FutureExt;
use golem_common::model::OwnedAgentId;
use golem_common::model::account::AccountId;
use golem_common::model::agent::AgentMode;
use golem_common::model::component::{AgentFilePath, AgentFilePermissions};
use golem_common::model::environment::EnvironmentId;
use golem_common::widen_infallible;
use golem_service_base::replayable_stream::ReplayableStream as _;
use golem_service_base::service::initial_agent_files::InitialAgentFilesService;
use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
use proptest::prelude::*;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use test_r::{test, timeout};
use tokio::sync::Notify;
use uuid::Uuid;

struct ScriptedWriteRecovery {
    outcomes: Mutex<VecDeque<FilesystemWriteRecoveryOutcome>>,
    calls: AtomicUsize,
}

impl ScriptedWriteRecovery {
    fn new(outcomes: impl IntoIterator<Item = FilesystemWriteRecoveryOutcome>) -> Arc<Self> {
        Arc::new(Self {
            outcomes: Mutex::new(outcomes.into_iter().collect()),
            calls: AtomicUsize::new(0),
        })
    }

    fn handle(self: &Arc<Self>) -> FilesystemWriteRecovery {
        FilesystemWriteRecovery::scripted(self.clone())
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::Acquire)
    }
}

#[async_trait::async_trait]
#[golem_async_trait::region_simple]
impl FilesystemWriteRecoveryAuthority for ScriptedWriteRecovery {
    async fn recover_write(&self, _deadline: Instant) -> FilesystemWriteRecoveryOutcome {
        self.calls.fetch_add(1, Ordering::AcqRel);
        self.outcomes.lock().unwrap().pop_front().unwrap()
    }
}

struct BlockingWriteRecovery {
    started: Notify,
    release: Notify,
    calls: AtomicUsize,
}

impl BlockingWriteRecovery {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            started: Notify::new(),
            release: Notify::new(),
            calls: AtomicUsize::new(0),
        })
    }

    fn handle(self: &Arc<Self>) -> FilesystemWriteRecovery {
        FilesystemWriteRecovery::scripted(self.clone())
    }

    async fn wait_started(&self) {
        self.started.notified().await;
    }

    fn release(&self) {
        self.release.notify_one();
    }
}

#[async_trait::async_trait]
#[golem_async_trait::region_simple]
impl FilesystemWriteRecoveryAuthority for BlockingWriteRecovery {
    async fn recover_write(&self, _deadline: Instant) -> FilesystemWriteRecoveryOutcome {
        self.calls.fetch_add(1, Ordering::AcqRel);
        self.started.notify_one();
        self.release.notified().await;
        FilesystemWriteRecoveryOutcome::Recovered
    }
}

fn agent_id() -> OwnedAgentId {
    OwnedAgentId::new(EnvironmentId::new(), &crate::test_agent_id("lifecycle"))
}

pub(super) async fn native_resident(parent: &Path) -> (ResidentFilesystem, PathBuf) {
    let id = agent_id();
    let root = parent
        .join(id.environment_id.to_string())
        .join(format!("{:08x}", id.agent_id.type_tag()))
        .join(agent_path_segment(&id.agent_id))
        .join("agent");
    let created = create_fresh(
        sandbox_provisioning(&FilesystemStorageConfig {
            mode: FilesystemStorageMode::Directory {
                root: parent.into(),
            },
            ..FilesystemStorageConfig::default()
        })
        .unwrap(),
        scratch_directory().await,
        id,
        ResolvedStorageLimits::Unlimited,
    )
    .await
    .unwrap();
    let (account, _) = account();
    let reconstructing = bind_configured_resource_usage_metering(
        created,
        account,
        ResourceUsageMeteringConfig {
            compute: false,
            memory: false,
            filesystem: false,
        },
    )
    .unwrap();
    let reconstructing = materialize_baseline(
        reconstructing,
        no_initial_files().await,
        None::<std::convert::Infallible>,
    )
    .await
    .unwrap();
    let reconstructing = finish_replay(reconstructing).await.unwrap();
    (finish_reconstruction(reconstructing).await.unwrap(), root)
}

fn limits(bytes: u64, objects: u64) -> FilesystemLimits {
    FilesystemLimits {
        allocated_bytes: bytes,
        filesystem_objects: objects,
    }
}

fn allocation(bytes: u64, objects: u64) -> FilesystemAllocation {
    FilesystemAllocation {
        allocated_bytes: bytes,
        filesystem_objects: objects,
    }
}

pub(super) fn unsupported_allocation() -> FilesystemStorageError {
    FilesystemStorageError::allocation_unsupported(None)
}

pub(super) fn sandbox_error(
    operation: &'static str,
    kind: std::io::ErrorKind,
) -> FilesystemStorageError {
    FilesystemStorageError::io(operation, None, std::io::Error::new(kind, operation))
}

fn sandbox_provisioning(
    settings: &FilesystemStorageConfig,
) -> Result<SandboxFilesystemProvisioning, FilesystemStorageError> {
    SandboxFilesystemProvisioning::new(&settings.mode, settings.cleanup_retry.clone())
}

/// Makes the host directories on unmanaged storage with a temporary root.
async fn host_directories() -> ExecutorDirectories {
    crate::services::agent_filesystem::provision_executor_directories(
        &FilesystemStorageMode::Temporary,
        golem_common::model::RetryConfig::default(),
    )
    .await
    .unwrap()
    .1
}

/// Makes the cache directory of a file loader on unmanaged storage with a temporary root.
async fn initial_files_directory() -> HostDirectory {
    host_directories().await.initial_files
}

/// Makes a scratch directory on unmanaged storage with a temporary root.
pub(crate) async fn scratch_directory() -> Arc<HostDirectory> {
    Arc::new(host_directories().await.scratch)
}

/// Prepares no initial files, with a file loader on in-memory storage.
pub(crate) async fn no_initial_files() -> PreparedInitialFiles {
    let service = Arc::new(InitialAgentFilesService::new(Arc::new(
        InMemoryBlobStorage::new(),
    )));
    let loader = Arc::new(FileLoader::new(service, initial_files_directory().await));
    prepare_initial_files(loader, EnvironmentId::new(), &[])
        .await
        .unwrap()
}

async fn prepared_initial_file() -> (PreparedInitialFiles, Arc<FileLoader>) {
    let id = agent_id();
    let service = Arc::new(InitialAgentFilesService::new(Arc::new(
        InMemoryBlobStorage::new(),
    )));
    let content = b"prepared initial file".to_vec();
    let content_hash = service
        .put_if_not_exists(
            id.environment_id,
            content
                .clone()
                .map_error(widen_infallible::<anyhow::Error>)
                .map_item(|item| item.map_err(widen_infallible::<anyhow::Error>)),
        )
        .await
        .unwrap();
    let loader = Arc::new(FileLoader::new(service, initial_files_directory().await));
    let prepared = prepare_initial_files(
        Arc::clone(&loader),
        id.environment_id,
        &[InitialAgentFile {
            content_hash,
            path: AgentFilePath::from_abs_str("/prepared").unwrap(),
            permissions: AgentFilePermissions::ReadOnly,
            size: content.len() as u64,
        }],
    )
    .await
    .unwrap();
    (prepared, loader)
}

pub(super) fn sandbox_attributes(kind: SandboxObjectKind) -> SandboxAttributes {
    SandboxAttributes {
        kind,
        link_count: 1,
        size: 0,
        accessed: None,
        modified: None,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    }
}

fn missing(operation: &'static str) -> FilesystemStorageError {
    sandbox_error(operation, std::io::ErrorKind::NotFound)
}

fn account() -> (ResourceUsageAccount, Arc<AtomicResourceEntry>) {
    configured_account(true)
}

fn configured_account(memory_metering: bool) -> (ResourceUsageAccount, Arc<AtomicResourceEntry>) {
    let entry = Arc::new(AtomicResourceEntry::new(0, 0, 0, 0, 1));
    let memory = LinearMemoryTracker::new_with_metering(
        0,
        0,
        AgentMode::Durable,
        false,
        false,
        entry.clone(),
        Arc::new(Mutex::new(MemoryGrant::inert(0))),
        memory_metering,
    );
    (
        ResourceUsageAccount::new(AgentMode::Durable, memory, entry.clone()),
        entry,
    )
}

async fn permit(entry: &Arc<AtomicResourceEntry>) -> ConcurrentAgentPermit {
    let scheduler = Arc::new(ConcurrentAgentsScheduler::new());
    let account_id = AccountId(Uuid::new_v4());
    scheduler.register_account(account_id, entry.clone()).await;
    scheduler.acquire(account_id, agent_id().agent_id).await
}

async fn reconstructing(
    limits: ResolvedStorageLimits,
) -> (
    TestAgentFilesystem<Reconstructing>,
    ScriptedSandboxFilesystemControl,
    Arc<AtomicResourceEntry>,
) {
    reconstructing_with_recovery(limits, None).await
}

async fn reconstructing_with_recovery(
    limits: ResolvedStorageLimits,
    pressure_recovery: Option<FilesystemWriteRecovery>,
) -> (
    TestAgentFilesystem<Reconstructing>,
    ScriptedSandboxFilesystemControl,
    Arc<AtomicResourceEntry>,
) {
    let (filesystem, control, entry) =
        bound_reconstructing_with_recovery(limits, pressure_recovery).await;
    let filesystem = materialize_baseline(
        filesystem,
        no_initial_files().await,
        None::<std::convert::Infallible>,
    )
    .await
    .unwrap();
    let filesystem = finish_replay(filesystem).await.unwrap();
    (filesystem, control, entry)
}

async fn bound_reconstructing_with_recovery(
    limits: ResolvedStorageLimits,
    pressure_recovery: Option<FilesystemWriteRecovery>,
) -> (
    TestAgentFilesystem<Reconstructing>,
    ScriptedSandboxFilesystemControl,
    Arc<AtomicResourceEntry>,
) {
    bound_reconstructing_with_accounting(limits, pressure_recovery, AgentAccounting::Development)
        .await
}

async fn bound_reconstructing_with_accounting(
    limits: ResolvedStorageLimits,
    pressure_recovery: Option<FilesystemWriteRecovery>,
    accounting: AgentAccounting,
) -> (
    TestAgentFilesystem<Reconstructing>,
    ScriptedSandboxFilesystemControl,
    Arc<AtomicResourceEntry>,
) {
    let (provisioning, control) = ScriptedSandboxFilesystemProvisioning::new();
    let created = create_fresh_with_recovery::<ScriptedSandboxFilesystem>(
        provisioning.with_accounting(accounting),
        scratch_directory().await,
        agent_id(),
        limits,
        pressure_recovery,
    )
    .await
    .unwrap();
    let (account, entry) = account();
    let filesystem = bind_configured_resource_usage_metering(
        created,
        account,
        ResourceUsageMeteringConfig {
            compute: false,
            memory: true,
            filesystem: false,
        },
    )
    .unwrap();
    (filesystem, control, entry)
}

async fn unmetered_reconstructing_with_recovery(
    limits: ResolvedStorageLimits,
    pressure_recovery: Option<FilesystemWriteRecovery>,
) -> (
    TestAgentFilesystem<Reconstructing>,
    ScriptedSandboxFilesystemControl,
    Arc<AtomicResourceEntry>,
) {
    let (provisioning, control) = ScriptedSandboxFilesystemProvisioning::new();
    let created = create_fresh_with_recovery::<ScriptedSandboxFilesystem>(
        provisioning,
        scratch_directory().await,
        agent_id(),
        limits,
        pressure_recovery,
    )
    .await
    .unwrap();
    let (account, entry) = configured_account(false);
    let mut config = GolemConfig::default();
    config.resource_usage_metering.filesystem = true;
    config.filesystem_storage.mode = FilesystemStorageMode::Temporary;
    let metering = config.effective_resource_usage_metering();
    assert!(!metering.filesystem);
    let filesystem = bind_configured_resource_usage_metering(created, account, metering).unwrap();
    (filesystem, control, entry)
}

#[test]
async fn created_product_supports_observed_verified_cleanup() {
    let (provisioning, control) = ScriptedSandboxFilesystemProvisioning::new();
    let created = create_fresh_with_recovery::<ScriptedSandboxFilesystem>(
        provisioning,
        scratch_directory().await,
        agent_id(),
        ResolvedStorageLimits::Unlimited,
        None,
    )
    .await
    .unwrap();
    control.push_delete_and_verify(Ok(()));

    delete_created(created).await.unwrap();

    assert!(has_call(&control, "delete_and_verify("));
}

pub(super) async fn resident(
    usage: Result<FilesystemAllocation, FilesystemStorageError>,
) -> (
    TestAgentFilesystem<Resident>,
    ScriptedSandboxFilesystemControl,
    Arc<AtomicResourceEntry>,
) {
    let (filesystem, control, entry) = reconstructing(ResolvedStorageLimits::Unlimited).await;
    control.push_observe_allocation(usage);
    let filesystem = finish_reconstruction(filesystem).await.unwrap();
    (filesystem, control, entry)
}

async fn metered_resident() -> (
    TestAgentFilesystem<Resident>,
    ScriptedSandboxFilesystemControl,
    ResourceUsageMeteringWindow,
) {
    let (filesystem, control, entry) = reconstructing(ResolvedStorageLimits::Unlimited).await;
    control.push_observe_allocation(Err(unsupported_allocation()));
    let filesystem = finish_reconstruction(filesystem).await.unwrap();
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    (filesystem, control, window)
}

pub(crate) async fn resident_for_unload_test() -> (
    ResidentFilesystem<ScriptedSandboxFilesystem>,
    ScriptedSandboxFilesystemControl,
) {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    (filesystem, control)
}

pub(crate) async fn reconstructing_with_open_file_for_unload_test() -> (
    ReconstructingFilesystem<ScriptedSandboxFilesystem>,
    ScriptedSandboxFilesystemControl,
    FilesystemGenerationHandle<ScriptedSandboxFilesystem>,
    File,
) {
    let (filesystem, control, _) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Unlimited, None).await;
    let filesystem = materialize_baseline(
        filesystem,
        no_initial_files().await,
        None::<std::convert::Infallible>,
    )
    .await
    .unwrap();
    let generation = reconstruction_generation_handle(&filesystem).unwrap();
    let file = open_file(&generation, &control, 10_002).await;
    (filesystem, control, generation, file)
}

pub(crate) async fn metered_resident_with_open_node_for_unload_test() -> (
    ResidentFilesystem<ScriptedSandboxFilesystem>,
    ScriptedSandboxFilesystemControl,
    ResourceUsageMeteringWindow,
    FilesystemGenerationHandle<ScriptedSandboxFilesystem>,
    OpenNode,
) {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 10_001).await);
    (filesystem, control, window, generation_handle, node)
}

pub(crate) async fn billing_metered_resident_with_open_node_for_unload_test(
    clock: Option<Arc<crate::services::resource_usage_metering::TestClock>>,
) -> (
    ResidentFilesystem<ScriptedSandboxFilesystem>,
    ScriptedSandboxFilesystemControl,
    ResourceUsageMeteringWindow,
    FilesystemGenerationHandle<ScriptedSandboxFilesystem>,
    OpenNode,
) {
    let (provisioning, control) = ScriptedSandboxFilesystemProvisioning::new();
    let created = create_fresh_with_recovery::<ScriptedSandboxFilesystem>(
        provisioning,
        scratch_directory().await,
        agent_id(),
        ResolvedStorageLimits::Unlimited,
        None,
    )
    .await
    .unwrap();
    let (account, entry) = account();
    let reconstructing = match clock {
        Some(clock) => transitions::bind_configured_resource_usage_metering_with(
            created,
            ResourceUsageMeteringConfig::all_enabled(),
            |config| {
                crate::services::resource_usage_metering::create_unbound_meter_with_clock(
                    config, account, clock,
                )
            },
        ),
        None => bind_resource_usage_metering(created, account),
    }
    .unwrap();
    let reconstructing = materialize_baseline(
        reconstructing,
        no_initial_files().await,
        None::<std::convert::Infallible>,
    )
    .await
    .unwrap();
    let reconstructing = finish_replay(reconstructing).await.unwrap();
    control.push_observe_allocation(Err(unsupported_allocation()));
    let filesystem = finish_reconstruction(reconstructing).await.unwrap();
    control.push_observe_allocation(Ok(FilesystemAllocation {
        allocated_bytes: 50,
        filesystem_objects: 1,
    }));
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while control
            .calls()
            .iter()
            .filter(|call| call.starts_with("observe_allocation("))
            .count()
            < 2
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 10_002).await);
    (filesystem, control, window, generation_handle, node)
}

async fn authoritative_metered_resident(
    limits: ResolvedStorageLimits,
    baseline: FilesystemAllocation,
) -> (
    TestAgentFilesystem<Resident>,
    ScriptedSandboxFilesystemControl,
    ResourceUsageMeteringWindow,
) {
    authoritative_metered_resident_with_recovery(limits, baseline, None).await
}

async fn authoritative_metered_resident_with_recovery(
    limits: ResolvedStorageLimits,
    baseline: FilesystemAllocation,
    pressure_recovery: Option<FilesystemWriteRecovery>,
) -> (
    TestAgentFilesystem<Resident>,
    ScriptedSandboxFilesystemControl,
    ResourceUsageMeteringWindow,
) {
    let (filesystem, control, entry) =
        reconstructing_with_recovery(limits, pressure_recovery).await;
    control.push_observe_allocation(Ok(baseline));
    let filesystem = finish_reconstruction(filesystem).await.unwrap();
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    (filesystem, control, window)
}

async fn open_file(
    generation_handle: &FilesystemGenerationHandle<ScriptedSandboxFilesystem>,
    control: &ScriptedSandboxFilesystemControl,
    id: u64,
) -> File {
    open_file_with_access(generation_handle, control, id, AccessMode::ReadWrite).await
}

async fn open_file_with_access(
    generation_handle: &FilesystemGenerationHandle<ScriptedSandboxFilesystem>,
    control: &ScriptedSandboxFilesystemControl,
    id: u64,
    mode: AccessMode,
) -> File {
    control.push_open(Ok(SandboxHandle::scripted_file(id)));
    open_programmed_file(generation_handle, mode, "file").await
}

async fn open_programmed_file(
    generation_handle: &FilesystemGenerationHandle<ScriptedSandboxFilesystem>,
    mode: AccessMode,
    path: &str,
) -> File {
    let opened = open(
        generation_handle,
        PathTarget::at_root(generation_handle, path).unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: mode,
            follow: Follow::Yes,
        },
    )
    .unwrap()
    .await
    .unwrap();
    match opened.node {
        OpenNode::File(file) => file,
        OpenNode::Directory(_) => panic!("scripted open returned a directory"),
    }
}

async fn open_directory(
    generation_handle: &FilesystemGenerationHandle<ScriptedSandboxFilesystem>,
    control: &ScriptedSandboxFilesystemControl,
    id: u64,
) -> Directory {
    open_directory_with_access(generation_handle, control, id, AccessMode::ReadWrite).await
}

async fn open_directory_with_access(
    generation_handle: &FilesystemGenerationHandle<ScriptedSandboxFilesystem>,
    control: &ScriptedSandboxFilesystemControl,
    id: u64,
    mode: AccessMode,
) -> Directory {
    open_directory_at(generation_handle, control, id, mode, "directory").await
}

async fn open_directory_at(
    generation_handle: &FilesystemGenerationHandle<ScriptedSandboxFilesystem>,
    control: &ScriptedSandboxFilesystemControl,
    id: u64,
    mode: AccessMode,
    path: &str,
) -> Directory {
    open_directory_target(
        generation_handle,
        control,
        id,
        mode,
        PathTarget::at_root(generation_handle, path).unwrap(),
    )
    .await
}

async fn open_directory_with_identity(
    generation_handle: &FilesystemGenerationHandle<ScriptedSandboxFilesystem>,
    control: &ScriptedSandboxFilesystemControl,
    handle: u64,
    identity: u64,
    path: &str,
) -> Directory {
    control.push_open(Ok(SandboxHandle::scripted_directory_with_identity(
        handle, identity,
    )));
    let opened = open(
        generation_handle,
        PathTarget::at_root(generation_handle, path).unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::Directory,
            access: AccessMode::ReadWrite,
            follow: Follow::Yes,
        },
    )
    .unwrap()
    .await
    .unwrap();
    match opened.node {
        OpenNode::Directory(directory) => directory,
        OpenNode::File(_) => panic!("scripted open returned a file"),
    }
}

async fn open_directory_target(
    generation_handle: &FilesystemGenerationHandle<ScriptedSandboxFilesystem>,
    control: &ScriptedSandboxFilesystemControl,
    id: u64,
    mode: AccessMode,
    target: PathTarget,
) -> Directory {
    control.push_open(Ok(SandboxHandle::scripted_directory(id)));
    let opened = open(
        generation_handle,
        target,
        OpenOptions::Existing {
            expected: ObjectKind::Directory,
            access: mode,
            follow: Follow::Yes,
        },
    )
    .unwrap()
    .await
    .unwrap();
    match opened.node {
        OpenNode::Directory(directory) => directory,
        OpenNode::File(_) => panic!("scripted open returned a file"),
    }
}

fn has_call(control: &ScriptedSandboxFilesystemControl, operation: &str) -> bool {
    control
        .calls()
        .iter()
        .any(|call| call.starts_with(operation))
}

fn call_count(control: &ScriptedSandboxFilesystemControl, operation: &str) -> usize {
    control
        .calls()
        .iter()
        .filter(|call| call.starts_with(operation))
        .count()
}

fn assert_hard_link_source_probe(calls: &[String]) {
    let link = calls
        .iter()
        .position(|call| call.starts_with("hard_link("))
        .unwrap();
    let probe = calls
        .iter()
        .rposition(|call| call.starts_with("get_path_attributes("))
        .unwrap();
    assert!(probe > link);
    let source = calls[link]
        .strip_prefix("hard_link(source=")
        .unwrap()
        .split_once(", destination=")
        .unwrap()
        .0;
    assert_eq!(
        calls[probe],
        format!("get_path_attributes(target={source}, follow=No)")
    );
}

async fn assert_insert_coordination(
    generation_handle: &FilesystemGenerationHandle<ScriptedSandboxFilesystem>,
    control: &ScriptedSandboxFilesystemControl,
    first: PathTarget,
    second: PathTarget,
    should_serialize: bool,
) {
    control.push_get_attributes(Err(missing("first coordinated insert before")));
    control.push_get_attributes(Err(missing("second coordinated insert before")));
    control.push_create_directory(Ok(()));
    control.push_create_directory(Ok(()));
    let gate = control.block("create_directory");
    let first = tokio::spawn(
        edit_namespace(
            generation_handle,
            NamespaceEdit::Insert {
                destination: first,
                object: NewObject::Directory,
            },
        )
        .unwrap(),
    );
    gate.wait_started().await;
    let second = tokio::spawn(
        edit_namespace(
            generation_handle,
            NamespaceEdit::Insert {
                destination: second,
                object: NewObject::Directory,
            },
        )
        .unwrap(),
    );

    if should_serialize {
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !second.is_finished(),
            "conflicting namespace edits overlapped"
        );
        gate.release();
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
    } else {
        tokio::time::timeout(Duration::from_secs(1), second)
            .await
            .expect("independent namespace edit was serialized")
            .unwrap()
            .unwrap();
        assert!(!first.is_finished());
        gate.release();
        first.await.unwrap().unwrap();
    }
}

async fn move_namespace_entry(
    generation_handle: &FilesystemGenerationHandle<ScriptedSandboxFilesystem>,
    control: &ScriptedSandboxFilesystemControl,
    source: PathTarget,
    destination: PathTarget,
    source_kind: SandboxObjectKind,
) {
    control.push_get_attributes(Ok(sandbox_attributes(source_kind)));
    control.push_rename(Ok(()));
    edit_namespace(
        generation_handle,
        NamespaceEdit::Move {
            source,
            destination,
        },
    )
    .unwrap()
    .await
    .unwrap();
}

#[test]
async fn stages_share_one_generation_and_only_resident_generation_handle_is_published() {
    let (filesystem, control, _) = reconstructing(ResolvedStorageLimits::Unlimited).await;
    let generation = filesystem.generation.as_ref().unwrap().clone();
    let generation_id = Arc::as_ptr(&generation);
    drop(generation);
    control.push_observe_allocation(Err(unsupported_allocation()));

    let filesystem = finish_reconstruction(filesystem).await.unwrap();
    let generation_handle = resident_generation_handle(&filesystem);
    assert_eq!(
        Arc::as_ptr(&generation_handle.generation.upgrade().unwrap()),
        generation_id
    );
    let filesystem = seal(filesystem);
    assert_eq!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "rejected").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            }
        )
        .unwrap_err(),
        AccessError::Revoked
    );

    control.push_delete_and_verify(Ok(()));
    delete(filesystem).await.unwrap();
    assert!(generation_handle.generation.upgrade().is_none());
}

#[test]
async fn reconstruction_requires_initial_materialization_and_replay_drain() {
    let (filesystem, control, _) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Unlimited, None).await;
    let failure = finish_reconstruction(filesystem).await.unwrap_err();
    assert!(matches!(failure.source, Error::RuntimeInvalidated));
    assert!(!has_call(&control, "observe_allocation("));
    control.push_delete_and_verify(Ok(()));
    delete(failure.filesystem).await.unwrap();

    let (filesystem, control, _) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Unlimited, None).await;
    let filesystem = materialize_baseline(
        filesystem,
        no_initial_files().await,
        None::<std::convert::Infallible>,
    )
    .await
    .unwrap();
    assert!(matches!(
        reconstruction_generation_handle(&filesystem),
        Ok(FilesystemGenerationHandle {
            phase: GenerationHandlePhase::Reconstruction,
            ..
        })
    ));
    let failure = finish_reconstruction(filesystem).await.unwrap_err();
    assert!(matches!(failure.source, Error::RuntimeInvalidated));
    assert!(!has_call(&control, "observe_allocation("));
    control.push_delete_and_verify(Ok(()));
    delete(failure.filesystem).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn an_invocation_follows_only_its_own_resident_generation_and_keeps_its_drain() {
    let (filesystem, control, _) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Unlimited, None).await;
    let filesystem = materialize_baseline(
        filesystem,
        no_initial_files().await,
        None::<std::convert::Infallible>,
    )
    .await
    .unwrap();
    let replay = reconstruction_generation_handle(&filesystem).unwrap();
    let (body, invocation) = replay.for_invocation();
    let target = PathTarget::at_root(&body, "file").unwrap();
    let filesystem = finish_replay(filesystem).await.unwrap();
    let (parked, pending) = spawn_handover_open(body.clone(), target);
    parked.await.unwrap();
    assert!(
        !body.has_calls(),
        "waiting for residence must not hold a drain lease"
    );
    assert!(!has_call(&control, "open("));
    control.push_observe_allocation(Err(unsupported_allocation()));
    control.push_open(Ok(SandboxHandle::scripted_file(17029)));
    let filesystem = finish_reconstruction(filesystem).await.unwrap();
    let opened = pending.await.unwrap().unwrap();
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("open("))
            .count(),
        1
    );

    assert!(matches!(
        PathTarget::at_root(&body, "file"),
        Err(AccessError::Revoked)
    ));
    let (other, other_control, _) = resident(Err(unsupported_allocation())).await;
    let wrong = body.with_published_phase(&resident_generation_handle(&other));
    assert!(matches!(
        PathTarget::at_root(&wrong, "file"),
        Err(AccessError::Revoked)
    ));

    let published = body.with_published_phase(&resident_generation_handle(&filesystem));
    control.push_close(Ok(()));
    close(opened.node).await.unwrap();
    invocation.close_and_drain().await;
    assert!(matches!(
        open(
            &published,
            PathTarget::at_root(&published, "closed").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            }
        ),
        Err(AccessError::Revoked)
    ));
    let owner = resident_generation_handle(&filesystem);
    let filesystem = seal(filesystem);
    assert!(matches!(
        open(
            &owner,
            PathTarget::at_root(&owner, "retired").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            }
        ),
        Err(AccessError::Revoked)
    ));
    control.push_delete_and_verify(Ok(()));
    delete(filesystem).await.unwrap();
    other_control.push_delete_and_verify(Ok(()));
    delete(seal(other)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn a_filesystem_handover_wait_ends_when_its_invocation_closes() {
    assert_handover_wait_is_revoked(false).await;
}

#[test]
#[timeout("10s")]
async fn a_filesystem_handover_wait_ends_when_its_generation_is_sealed() {
    assert_handover_wait_is_revoked(true).await;
}

async fn assert_handover_wait_is_revoked(seal_generation: bool) {
    let (filesystem, control, _) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Unlimited, None).await;
    let filesystem = materialize_baseline(
        filesystem,
        no_initial_files().await,
        None::<std::convert::Infallible>,
    )
    .await
    .unwrap();
    let (body, invocation) = reconstruction_generation_handle(&filesystem)
        .unwrap()
        .for_invocation();
    let target = PathTarget::at_root(&body, "file").unwrap();
    let filesystem = finish_replay(filesystem).await.unwrap();
    let (parked, mut pending) = spawn_handover_open(body.clone(), target);
    parked.await.unwrap();
    assert!(!body.has_calls());

    if !seal_generation {
        invocation.close_and_drain().await;
        assert!(matches!(
            (&mut pending).await.unwrap(),
            Err(Error::Access(AccessError::Revoked))
        ));
    }
    let (generation, stage) = filesystem.into_parts();
    let filesystem = sealed_filesystem(generation, stage.meter);
    if seal_generation {
        assert!(matches!(
            pending.await.unwrap(),
            Err(Error::Access(AccessError::Revoked))
        ));
    }
    assert!(
        !has_call(&control, "open("),
        "revoked work must never reach the backend"
    );
    control.push_delete_and_verify(Ok(()));
    delete(filesystem).await.unwrap();
}

fn spawn_handover_open(
    handle: FilesystemGenerationHandle<ScriptedSandboxFilesystem>,
    target: PathTarget,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::task::JoinHandle<Result<Opened, Error>>,
) {
    let (parked, receiver) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let pending = handle.call_when_ready(|handle| {
            open(
                handle,
                target.clone(),
                OpenOptions::Existing {
                    expected: ObjectKind::File,
                    access: AccessMode::ReadWrite,
                    follow: Follow::Yes,
                },
            )
        });
        tokio::pin!(pending);
        let mut parked = Some(parked);
        std::future::poll_fn(|cx| {
            let result = pending.as_mut().poll(cx);
            if result.is_pending()
                && let Some(parked) = parked.take()
            {
                let _ = parked.send(());
            }
            result
        })
        .await
    });
    (receiver, task)
}

#[test]
async fn initial_file_materialization_without_storage_metering_needs_no_billing_window() {
    let id = agent_id();
    let service = Arc::new(InitialAgentFilesService::new(Arc::new(
        InMemoryBlobStorage::new(),
    )));
    let content = b"metered initial file".to_vec();
    let content_hash = service
        .put_if_not_exists(
            id.environment_id,
            content
                .clone()
                .map_error(widen_infallible::<anyhow::Error>)
                .map_item(|item| item.map_err(widen_infallible::<anyhow::Error>)),
        )
        .await
        .unwrap();
    let loader = Arc::new(FileLoader::new(service, initial_files_directory().await));
    let prepared = prepare_initial_files(
        Arc::clone(&loader),
        id.environment_id,
        &[InitialAgentFile {
            content_hash,
            path: AgentFilePath::from_abs_str("/metered").unwrap(),
            permissions: AgentFilePermissions::ReadOnly,
            size: content.len() as u64,
        }],
    )
    .await
    .unwrap();
    let (filesystem, control, _) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Unlimited, None).await;
    control.push_seed(Ok(()));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));

    let filesystem = materialize_baseline(filesystem, prepared, None::<std::convert::Infallible>)
        .await
        .unwrap();
    assert!(has_call(&control, "seed("));
    control.push_delete_and_verify(Ok(()));
    delete(abort_reconstruction(filesystem)).await.unwrap();
    drop(loader);
}

/// Gives the answer of the check of the stat fast path for a stat of the root-relative `path`
/// that does not follow a final symlink: `None` when no read-only declaration has the path.
async fn stat_reads_golems_file<Adapter: SandboxFilesystemAdapter>(
    generation_handle: &FilesystemGenerationHandle<Adapter>,
    path: &str,
) -> Option<bool> {
    let target = PathTarget::at_root(generation_handle, path).unwrap();
    match is_immutable_initial_file(
        generation_handle,
        Path::new(path),
        Target::Path(&target, Follow::No),
    )
    .unwrap()
    {
        Some(check) => Some(check.await.unwrap()),
        None => None,
    }
}

/// A read-only initial file has the semantics of 1.5.x: the agent can delete it and write its
/// own file at its path. The check of the stat fast path gives `true` for the file that the
/// install put at the path, `false` for the path after the delete, and `false` for the file of
/// the agent, so a stat of that file takes the durable path and reports its timestamps.
#[test]
#[timeout("5s")]
async fn a_file_that_the_agent_writes_at_the_path_of_a_deleted_read_only_initial_file_is_not_golems_file()
 {
    let id = agent_id();
    let service = Arc::new(InitialAgentFilesService::new(Arc::new(
        InMemoryBlobStorage::new(),
    )));
    let content = b"initial file".to_vec();
    let content_hash = service
        .put_if_not_exists(
            id.environment_id,
            content
                .clone()
                .map_error(widen_infallible::<anyhow::Error>)
                .map_item(|item| item.map_err(widen_infallible::<anyhow::Error>)),
        )
        .await
        .unwrap();
    let loader = Arc::new(FileLoader::new(service, initial_files_directory().await));
    let files = [InitialAgentFile {
        content_hash,
        path: AgentFilePath::from_abs_str("/read-only").unwrap(),
        permissions: AgentFilePermissions::ReadOnly,
        size: content.len() as u64,
    }];
    let prepared = prepare_initial_files(Arc::clone(&loader), id.environment_id, &files)
        .await
        .unwrap();
    let (filesystem, control, entry) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Unlimited, None).await;
    let installed = SandboxAttributes {
        size: content.len() as u64,
        read_only: true,
        object: SandboxObjectId::scripted(1),
        ..sandbox_attributes(SandboxObjectKind::File)
    };
    control.push_seed(Ok(()));
    control.push_get_attributes(Ok(installed.clone()));
    let filesystem = materialize_baseline(filesystem, prepared, None::<std::convert::Infallible>)
        .await
        .unwrap();
    let filesystem = finish_replay(filesystem).await.unwrap();
    control.push_observe_allocation(Err(unsupported_allocation()));
    let filesystem = finish_reconstruction(filesystem).await.unwrap();
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    let generation_handle = resident_generation_handle(&filesystem);
    let at_path = || PathTarget::at_root(&generation_handle, "read-only").unwrap();

    control.push_get_attributes(Ok(installed.clone()));
    let before_delete = stat_reads_golems_file(&generation_handle, "read-only").await;

    control.push_get_attributes(Ok(installed));
    control.push_unlink_file(Ok(()));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Remove {
            target: at_path(),
            expected: ObjectKind::File,
        },
    )
    .unwrap()
    .await
    .unwrap();
    control.push_get_attributes(Err(missing("stat of the deleted initial file")));
    let after_delete = stat_reads_golems_file(&generation_handle, "read-only").await;

    control.push_open(Ok(SandboxHandle::scripted_file(2)));
    let opened = open(
        &generation_handle,
        at_path(),
        OpenOptions::File {
            access: AccessMode::ReadWrite,
            disposition: FileDisposition::CreateExclusive,
            follow: Follow::No,
        },
    )
    .unwrap()
    .await
    .unwrap();
    let OpenNode::File(file) = &opened.node else {
        panic!("scripted open returned a directory")
    };
    control.push_write(Ok(SandboxWriteAttempt::completed(5)));
    write(
        &generation_handle,
        file,
        WritePlacement::At(0),
        Bytes::from_static(b"agent"),
    )
    .unwrap()
    .await
    .unwrap();
    let written_at = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let agents_file = SandboxAttributes {
        size: 5,
        accessed: Some(written_at),
        modified: Some(written_at),
        read_only: false,
        object: SandboxObjectId::scripted(2),
        ..sandbox_attributes(SandboxObjectKind::File)
    };
    control.push_get_attributes(Ok(agents_file.clone()));
    let agents_file_check = stat_reads_golems_file(&generation_handle, "read-only").await;
    control.push_get_attributes(Ok(agents_file));
    let stat = attributes(&generation_handle, Target::Path(&at_path(), Follow::No))
        .unwrap()
        .await
        .unwrap();

    assert_eq!(
        (
            before_delete,
            after_delete,
            agents_file_check,
            stat.accessed,
            stat.modified
        ),
        (
            Some(true),
            Some(false),
            Some(false),
            Some(written_at),
            Some(written_at)
        )
    );
    // The check of the file of the agent decides from its attributes and reads nothing more.
    assert_eq!(call_count(&control, "get_path_attributes("), 6);

    control.push_close(Ok(()));
    close(opened.node).await.unwrap();
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
    drop(loader);
}

#[test]
async fn initial_files_are_seeded_as_one_file_entry_each_that_creates_a_new_path() {
    let id = agent_id();
    let service = Arc::new(InitialAgentFilesService::new(Arc::new(
        InMemoryBlobStorage::new(),
    )));
    let content = b"initial file".to_vec();
    let content_hash = service
        .put_if_not_exists(
            id.environment_id,
            content
                .clone()
                .map_error(widen_infallible::<anyhow::Error>)
                .map_item(|item| item.map_err(widen_infallible::<anyhow::Error>)),
        )
        .await
        .unwrap();
    let loader = Arc::new(FileLoader::new(service, initial_files_directory().await));
    let files = [
        ("/read-only", AgentFilePermissions::ReadOnly),
        ("/read-write", AgentFilePermissions::ReadWrite),
    ]
    .map(|(path, permissions)| InitialAgentFile {
        content_hash,
        path: AgentFilePath::from_abs_str(path).unwrap(),
        permissions,
        size: content.len() as u64,
    });
    let prepared = prepare_initial_files(Arc::clone(&loader), id.environment_id, &files)
        .await
        .unwrap();
    let source = prepared.files[0].source.path().as_path().to_path_buf();
    let (filesystem, control, _) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Unlimited, None).await;
    control.push_seed(Ok(()));
    control.push_seed(Ok(()));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));

    let filesystem = materialize_baseline(filesystem, prepared, None::<std::convert::Infallible>)
        .await
        .unwrap();

    let seeds = control
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("seed("))
        .collect::<Vec<_>>();
    assert_eq!(
        seeds,
        [("read-only", "ReadOnly"), ("read-write", "ReadWrite")].map(|(target, access)| {
            format!(
                "seed(entries=[{{source={}, target=SandboxPath {{ base: Root, path: \"{target}\" }}, access={access}, placement=CreateNew}}])",
                source.display()
            )
        })
    );
    control.push_delete_and_verify(Ok(()));
    delete(abort_reconstruction(filesystem)).await.unwrap();
    drop(loader);
}

#[test]
#[timeout("5s")]
async fn external_seed_source_retains_its_cache_lease_through_seeding() {
    let (prepared, loader) = prepared_initial_file().await;
    let source_path = prepared.files[0].source.path().as_path().to_path_buf();
    let (filesystem, control, _) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Unlimited, None).await;
    control.push_seed(Ok(()));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    let gate = control.block("seed");

    let materializing = tokio::spawn(materialize_baseline(
        filesystem,
        prepared,
        None::<std::convert::Infallible>,
    ));
    gate.wait_started().await;
    assert!(source_path.exists());
    let seed_call = control
        .calls()
        .into_iter()
        .find(|call| call.starts_with("seed("))
        .unwrap();
    assert!(seed_call.contains(&format!("source={}", source_path.display())));

    gate.release();
    let filesystem = materializing.await.unwrap().unwrap();
    assert!(!source_path.exists());
    control.push_delete_and_verify(Ok(()));
    delete(abort_reconstruction(filesystem)).await.unwrap();
    drop(loader);
}

#[test]
async fn initial_file_seed_retries_a_failure_with_no_effect_twice_then_returns_it() {
    let seed_calls = |control: &ScriptedSandboxFilesystemControl| {
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("seed("))
            .count()
    };
    let no_effect = || sandbox_error("seed initial file", std::io::ErrorKind::Interrupted);

    let (prepared, loader) = prepared_initial_file().await;
    let (filesystem, control, _) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Unlimited, None).await;
    control.push_seed(Err(no_effect()));
    control.push_seed(Err(no_effect()));
    control.push_seed(Ok(()));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    let materialized =
        materialize_baseline(filesystem, prepared, None::<std::convert::Infallible>).await;
    assert_eq!(
        seed_calls(&control),
        3,
        "two failures with no effect are retried"
    );
    let filesystem = materialized.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(abort_reconstruction(filesystem)).await.unwrap();
    drop(loader);

    let (prepared, loader) = prepared_initial_file().await;
    let (filesystem, control, _) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Unlimited, None).await;
    control.push_seed(Err(no_effect()));
    control.push_seed(Err(no_effect()));
    control.push_seed(Err(no_effect()));
    let failure = materialize_baseline(filesystem, prepared, None::<std::convert::Infallible>)
        .await
        .unwrap_err();
    assert_eq!(seed_calls(&control), 3, "the budget allows two retries");
    assert!(
        matches!(failure.source, Error::Sandbox(_)),
        "{}",
        failure.source
    );
    control.push_delete_and_verify(Ok(()));
    delete(failure.filesystem).await.unwrap();
    drop(loader);
}

#[test]
async fn reconstruction_seed_storage_full_at_limit_is_agent_quota() {
    let storage_limits = limits(4096, 8);
    let (filesystem, control, entry) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Finite(storage_limits), None)
            .await;
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    control.push_seed(Err(sandbox_error(
        "seed initial file",
        std::io::ErrorKind::StorageFull,
    )));
    control.push_observe_allocation(Ok(allocation(storage_limits.allocated_bytes, 1)));

    let (prepared, loader) = prepared_initial_file().await;
    let failure = materialize_baseline(filesystem, prepared, None::<std::convert::Infallible>)
        .await
        .unwrap_err();

    assert!(matches!(failure.source, Error::AgentQuota(_)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(failure.filesystem).await.unwrap();
    drop(loader);
}

#[test]
async fn per_agent_quota_remains_active_when_unmanaged_config_disables_monthly_storage() {
    let storage_limits = limits(4096, 8);
    let (filesystem, control, entry) =
        unmetered_reconstructing_with_recovery(ResolvedStorageLimits::Finite(storage_limits), None)
            .await;
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    control.push_seed(Err(sandbox_error(
        "seed initial file",
        std::io::ErrorKind::StorageFull,
    )));
    control.push_observe_allocation(Ok(allocation(storage_limits.allocated_bytes, 1)));
    let (prepared, loader) = prepared_initial_file().await;

    let failure = materialize_baseline(filesystem, prepared, None::<std::convert::Infallible>)
        .await
        .unwrap_err();

    assert!(matches!(failure.source, Error::AgentQuota(_)));
    assert_eq!(call_count(&control, "observe_allocation("), 1);
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(call_count(&control, "observe_allocation("), 1);
    assert_eq!(entry.durable_byte_seconds_delta(), 0);
    control.push_delete_and_verify(Ok(()));
    delete(failure.filesystem).await.unwrap();
    drop(loader);
}

#[test]
async fn managed_pressure_behavior_remains_active_with_storage_metering_disabled() {
    let storage_limits = limits(4096, 8);
    let recovery = ScriptedWriteRecovery::new([FilesystemWriteRecoveryOutcome::Denied]);
    let (filesystem, control, entry) = unmetered_reconstructing_with_recovery(
        ResolvedStorageLimits::Finite(storage_limits),
        Some(recovery.handle()),
    )
    .await;
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    control.push_seed(Err(sandbox_error(
        "seed initial file",
        std::io::ErrorKind::StorageFull,
    )));
    control.push_observe_allocation(Ok(allocation(512, 1)));
    let (prepared, loader) = prepared_initial_file().await;

    let failure = materialize_baseline(filesystem, prepared, None::<std::convert::Infallible>)
        .await
        .unwrap_err();

    assert!(matches!(failure.source, Error::PhysicalCapacity(_)));
    assert_eq!(recovery.calls(), 1);
    assert_eq!(call_count(&control, "observe_allocation("), 1);
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(call_count(&control, "observe_allocation("), 1);
    assert_eq!(entry.durable_byte_seconds_delta(), 0);
    control.push_delete_and_verify(Ok(()));
    delete(failure.filesystem).await.unwrap();
    drop(loader);
}

#[test]
async fn reconstruction_seed_storage_full_below_limit_is_physical_capacity() {
    let storage_limits = limits(4096, 8);
    let recovery = ScriptedWriteRecovery::new([FilesystemWriteRecoveryOutcome::Denied]);
    let (filesystem, control, entry) = bound_reconstructing_with_recovery(
        ResolvedStorageLimits::Finite(storage_limits),
        Some(recovery.handle()),
    )
    .await;
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    control.push_seed(Err(sandbox_error(
        "seed initial file",
        std::io::ErrorKind::StorageFull,
    )));
    control.push_observe_allocation(Ok(allocation(512, 1)));

    let (prepared, loader) = prepared_initial_file().await;
    let failure = materialize_baseline(filesystem, prepared, None::<std::convert::Infallible>)
        .await
        .unwrap_err();

    assert!(matches!(failure.source, Error::PhysicalCapacity(_)));
    assert_eq!(recovery.calls(), 1);
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(failure.filesystem).await.unwrap();
    drop(loader);
}

#[test]
async fn reconstruction_seed_retries_after_physical_capacity_recovery() {
    let recovery = ScriptedWriteRecovery::new([FilesystemWriteRecoveryOutcome::Recovered]);
    let (filesystem, control, entry) = bound_reconstructing_with_recovery(
        ResolvedStorageLimits::Finite(limits(4096, 8)),
        Some(recovery.handle()),
    )
    .await;
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    control.push_seed(Err(sandbox_error(
        "seed initial file",
        std::io::ErrorKind::StorageFull,
    )));
    control.push_observe_allocation(Ok(allocation(512, 1)));
    control.push_seed(Ok(()));
    control.push_observe_allocation(Ok(allocation(1024, 1)));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    let (prepared, loader) = prepared_initial_file().await;

    let filesystem = materialize_baseline(filesystem, prepared, None::<std::convert::Infallible>)
        .await
        .unwrap();

    assert_eq!(recovery.calls(), 1);
    assert_eq!(call_count(&control, "seed("), 2);
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(abort_reconstruction(filesystem)).await.unwrap();
    drop(loader);
}

#[test]
async fn increased_limit_permits_fresh_reconstruction_after_quota_failure() {
    let low_limits = limits(4096, 8);
    let (filesystem, control, entry) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Finite(low_limits), None).await;
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    control.push_seed(Err(sandbox_error(
        "seed initial file",
        std::io::ErrorKind::StorageFull,
    )));
    control.push_observe_allocation(Ok(allocation(low_limits.allocated_bytes, 1)));
    let (prepared, loader) = prepared_initial_file().await;
    let failure = materialize_baseline(filesystem, prepared, None::<std::convert::Infallible>)
        .await
        .unwrap_err();
    assert!(matches!(failure.source, Error::AgentQuota(_)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(failure.filesystem).await.unwrap();
    drop(loader);

    let (filesystem, control, entry) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Finite(limits(8192, 8)), None)
            .await;
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    control.push_seed(Ok(()));
    control.push_observe_allocation(Ok(allocation(4096, 1)));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    let (prepared, loader) = prepared_initial_file().await;

    let filesystem = materialize_baseline(filesystem, prepared, None::<std::convert::Infallible>)
        .await
        .unwrap();

    assert_eq!(call_count(&control, "seed("), 1);
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(abort_reconstruction(filesystem)).await.unwrap();
    drop(loader);
}

#[test]
async fn reconstruction_mutations_without_storage_metering_need_no_billing_window() {
    let (filesystem, control, _) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Unlimited, None).await;
    let filesystem = materialize_baseline(
        filesystem,
        no_initial_files().await,
        None::<std::convert::Infallible>,
    )
    .await
    .unwrap();
    let reconstruction_generation_handle = reconstruction_generation_handle(&filesystem).unwrap();
    let target =
        PathTarget::at_root(&reconstruction_generation_handle, "replayed-directory").unwrap();

    control.push_get_attributes(Err(missing("replay insert before")));
    control.push_create_directory(Ok(()));

    edit_namespace(
        &reconstruction_generation_handle,
        NamespaceEdit::Insert {
            destination: target,
            object: NewObject::Directory,
        },
    )
    .unwrap()
    .await
    .unwrap();
    assert!(has_call(&control, "create_directory("));

    let filesystem = finish_replay(filesystem).await.unwrap();
    assert!(matches!(
        PathTarget::at_root(&reconstruction_generation_handle, "revoked-after-drain"),
        Err(AccessError::Revoked)
    ));
    control.push_observe_allocation(Err(unsupported_allocation()));
    let filesystem = finish_reconstruction(filesystem).await.unwrap();
    let resident_generation_handle = resident_generation_handle(&filesystem);
    assert!(matches!(
        resident_generation_handle.phase,
        GenerationHandlePhase::Resident
    ));
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn reconstruction_opened_unlinked_node_close_does_not_observe_allocation() {
    let (filesystem, control, entry) =
        bound_reconstructing_with_recovery(ResolvedStorageLimits::Unlimited, None).await;
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    let filesystem = materialize_baseline(
        filesystem,
        no_initial_files().await,
        None::<std::convert::Infallible>,
    )
    .await
    .unwrap();
    let reconstruction_generation_handle = reconstruction_generation_handle(&filesystem).unwrap();
    let target = PathTarget::at_root(&reconstruction_generation_handle, "open-unlinked").unwrap();
    control.push_open(Ok(SandboxHandle::scripted_file(90)));
    let node = open(
        &reconstruction_generation_handle,
        target.clone(),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::ReadWrite,
            follow: Follow::Yes,
        },
    )
    .unwrap()
    .await
    .unwrap()
    .node;

    let observations_before_unlink = call_count(&control, "observe_allocation(");
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_unlink_file(Ok(()));
    edit_namespace(
        &reconstruction_generation_handle,
        NamespaceEdit::Remove {
            target,
            expected: ObjectKind::File,
        },
    )
    .unwrap()
    .await
    .unwrap();
    assert_eq!(
        call_count(&control, "observe_allocation("),
        observations_before_unlink
    );

    let filesystem = finish_replay(filesystem).await.unwrap();
    assert!(matches!(
        PathTarget::at_root(&reconstruction_generation_handle, "revoked-after-drain"),
        Err(AccessError::Revoked)
    ));
    control.push_observe_allocation(Ok(allocation(90, 1)));
    let filesystem = finish_reconstruction(filesystem).await.unwrap();
    let resident_generation_handle = resident_generation_handle(&filesystem);
    let OpenNode::File(file) = &node else {
        panic!("scripted open returned a directory")
    };
    control.push_read(Ok(Bytes::from_static(b"still-open")));
    assert_eq!(
        read_file(
            &resident_generation_handle,
            file,
            ReadRange {
                offset: 0,
                length: 10,
            },
        )
        .unwrap()
        .await
        .unwrap(),
        Bytes::from_static(b"still-open")
    );

    let observations_before_close = call_count(&control, "observe_allocation(");
    control.push_close(Ok(()));
    let close_gate = control.block("close");
    let node_close = tokio::spawn(close(node));
    close_gate.wait_started().await;
    let closing = tokio::spawn(close_window(
        window,
        Instant::now() + Duration::from_secs(1),
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(closing.is_finished());
    assert_eq!(
        call_count(&control, "observe_allocation("),
        observations_before_close
    );

    closing.await.unwrap().unwrap();
    close_gate.release();
    node_close.await.unwrap().unwrap();
    assert_eq!(
        call_count(&control, "observe_allocation("),
        observations_before_close
    );
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn path_capabilities_cannot_cross_generations() {
    let (first, first_control, _) = resident(Err(unsupported_allocation())).await;
    let (second, second_control, _) = resident(Err(unsupported_allocation())).await;
    let first_generation_handle = resident_generation_handle(&first);
    let second_generation_handle = resident_generation_handle(&second);
    let first_target = PathTarget::at_root(&first_generation_handle, "owned-by-first").unwrap();

    assert!(matches!(
        open(
            &second_generation_handle,
            first_target,
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            }
        ),
        Err(AccessError::WrongGeneration)
    ));
    first_control.push_delete_and_verify(Ok(()));
    second_control.push_delete_and_verify(Ok(()));
    delete(seal(first)).await.unwrap();
    delete(seal(second)).await.unwrap();
}

#[test]
async fn abort_reconstruction_returns_a_sealed_deletable_product() {
    let (filesystem, control, _) = reconstructing(ResolvedStorageLimits::Unlimited).await;
    let filesystem = abort_reconstruction(filesystem);
    control.push_delete_and_verify(Ok(()));
    delete(filesystem).await.unwrap();
}

#[test]
async fn failed_reconstruction_returns_the_sealed_failure_product() {
    let (filesystem, control, _) = reconstructing(ResolvedStorageLimits::Unlimited).await;
    control.push_observe_allocation(Err(sandbox_error(
        "observe allocation",
        std::io::ErrorKind::Other,
    )));

    let failure = finish_reconstruction(filesystem).await.unwrap_err();
    assert!(matches!(failure.source, Error::Sandbox(_)));
    control.push_delete_and_verify(Ok(()));
    delete(failure.filesystem).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn dropping_reconstruction_observer_never_publishes_resident_and_deletes() {
    let (filesystem, control, _) = reconstructing(ResolvedStorageLimits::Unlimited).await;
    let generation = filesystem.generation.as_ref().unwrap().clone();
    let weak = Arc::downgrade(&generation);
    control.push_observe_allocation(Err(unsupported_allocation()));
    control.push_delete_and_verify(Ok(()));
    let gate = control.block("observe_allocation");
    let deletion = control.block("delete_and_verify");

    let transition = finish_reconstruction(filesystem);
    assert!(matches!(
        generation.registry.lease_call(CallEffect::Read),
        Err(AccessError::Transitioning)
    ));
    drop(transition);
    drop(generation);
    gate.wait_started().await;
    gate.release();

    deletion.wait_started().await;
    assert!(weak.upgrade().is_some());
    deletion.release();
    // Starting deletion does not mean its owning task has released the generation yet.
    tokio::time::timeout(Duration::from_secs(1), async {
        while weak.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("completed cleanup must release the reconstruction generation");
}

#[test]
async fn dropping_an_unstarted_call_cancels_it_without_sandbox_work() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_open(Ok(SandboxHandle::scripted_file(1)));
    let call = open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "never-started").unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::Read,
            follow: Follow::Yes,
        },
    )
    .unwrap();

    drop(call);
    assert!(!has_call(&control, "open("));
    let filesystem = seal(filesystem);
    control.push_delete_and_verify(Ok(()));
    delete(filesystem).await.unwrap();
}

#[test]
fn a_transition_token_only_reopens_its_own_registry() {
    let first = Arc::new(GenerationRegistry::new());
    let second = Arc::new(GenerationRegistry::new());
    let first_transition = first.begin_transition().unwrap();
    let second_transition = second.begin_transition().unwrap();

    first_transition.finish();
    drop(first.lease_call(CallEffect::Read).unwrap());
    assert!(matches!(
        second.lease_call(CallEffect::Read),
        Err(AccessError::Transitioning)
    ));
    second.seal();
    second_transition.finish();
    assert!(matches!(
        second.lease_call(CallEffect::Read),
        Err(AccessError::Revoked)
    ));
}

#[test]
fn dropping_a_transition_token_does_not_reopen_admission() {
    let registry = Arc::new(GenerationRegistry::new());
    let transition = registry.begin_transition().unwrap();
    drop(transition);

    assert!(matches!(
        registry.lease_call(CallEffect::Read),
        Err(AccessError::Transitioning)
    ));
    assert!(matches!(
        registry.begin_transition(),
        Err(AccessError::Transitioning)
    ));
    registry.seal();
    assert!(matches!(
        registry.lease_call(CallEffect::Read),
        Err(AccessError::Revoked)
    ));
}

#[test]
#[timeout("5s")]
async fn replay_drain_revokes_new_calls_and_waits_for_admitted_calls() {
    let registry = Arc::new(GenerationRegistry::new());
    registry.enable_replay_access();
    let lease = registry.lease_call(CallEffect::Read).unwrap();
    assert!(registry.replay_access_allowed());
    let transition = registry.begin_replay_drain().unwrap();
    assert!(!registry.replay_access_allowed());
    assert!(matches!(
        registry.lease_call(CallEffect::Changes),
        Err(AccessError::Transitioning)
    ));
    assert_eq!(registry.counters().1.changes, 0);

    let drain = registry.wait_for_calls();
    tokio::pin!(drain);
    assert!(drain.as_mut().now_or_never().is_none());
    drop(lease);
    drain.await;
    transition.finish();
    assert!(!registry.replay_access_allowed());
    drop(registry.lease_call(CallEffect::Read).unwrap());
}

#[test]
#[timeout("5s")]
async fn invalidated_admission_retains_call_and_node_leases_until_cleanup_finishes() {
    let registry = Arc::new(GenerationRegistry::new());
    registry.enable_replay_access();
    let lease = registry.lease_call(CallEffect::Read).unwrap();
    let (node, return_to_caller) = registry.register_node();
    assert!(return_to_caller);
    let transition = registry.begin_transition().unwrap();
    let invalidated = registry.wait_for_invalidation();
    tokio::pin!(invalidated);
    assert!(invalidated.as_mut().now_or_never().is_none());
    registry.invalidate();
    invalidated.await;
    registry.seal();
    transition.finish();
    registry.enable_replay_access();
    assert!(registry.is_invalidated());
    assert!(!registry.replay_access_allowed());
    assert!(matches!(
        registry.lease_call(CallEffect::Changes),
        Err(AccessError::Revoked)
    ));
    assert_eq!(registry.counters().1.changes, 0);

    let drain = registry.wait_for_drain();
    tokio::pin!(drain);
    assert!(drain.as_mut().now_or_never().is_none());
    drop(lease);
    assert!(drain.as_mut().now_or_never().is_none());
    let close = registry.lease_internal_call();
    drop(node);
    assert!(drain.as_mut().now_or_never().is_none());
    let (late_node, return_to_caller) = registry.register_node();
    assert!(!return_to_caller);
    drop(late_node);
    drop(close);
    drain.await;
    assert!(registry.is_invalidated());
}

#[test]
async fn first_call_poll_runs_the_exact_operation_in_the_caller_task() {
    let registry = Arc::new(GenerationRegistry::new());
    let lease = registry.lease_call(CallEffect::Read).unwrap();
    let caller_thread = std::thread::current().id();
    let operation_thread = Arc::new(Mutex::new(None));
    let observed_thread = Arc::clone(&operation_thread);
    let call = FilesystemCall::new(lease, async move {
        *observed_thread.lock().unwrap() = Some(std::thread::current().id());
        Ok(17)
    });

    assert_eq!(call.await.unwrap(), 17);
    assert_eq!(*operation_thread.lock().unwrap(), Some(caller_thread));
    assert_eq!(registry.state.lock().unwrap().calls, 0);
}

#[test]
#[timeout("5s")]
async fn dropping_a_started_call_transfers_the_same_operation_once() {
    let registry = Arc::new(GenerationRegistry::new());
    let lease = registry.lease_call(CallEffect::Read).unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let completions = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let call = FilesystemCall::new(lease, {
        let starts = Arc::clone(&starts);
        let completions = Arc::clone(&completions);
        let started = Arc::clone(&started);
        let resume = Arc::clone(&resume);
        async move {
            starts.fetch_add(1, Ordering::AcqRel);
            started.notify_one();
            resume.notified().await;
            completions.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    });

    let observer = tokio::spawn(call);
    started.notified().await;
    observer.abort();
    let _ = observer.await;
    assert_eq!(registry.state.lock().unwrap().calls, 1);

    resume.notify_one();
    tokio::time::timeout(Duration::from_secs(1), async {
        while completions.load(Ordering::Acquire) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    registry.wait_for_calls().await;

    assert_eq!(starts.load(Ordering::Acquire), 1);
    assert_eq!(completions.load(Ordering::Acquire), 1);
    assert_eq!(registry.state.lock().unwrap().calls, 0);
}

#[test]
#[timeout("5s")]
async fn invocation_drain_joins_abandoned_writes_and_closes_without_sealing_siblings() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    let generation = resident_generation_handle(&filesystem);
    let (body, invocation) = generation.for_invocation();
    let (sibling_body, sibling) = generation.for_invocation();
    let file = open_file(&body, &control, 702).await;
    control.push_write(Ok(SandboxWriteAttempt::completed(4)));
    let write_gate = control.block("write");
    let observer = tokio::spawn(
        write(
            &body,
            &file,
            WritePlacement::At(3),
            Bytes::from_static(b"data"),
        )
        .unwrap(),
    );
    write_gate.wait_started().await;
    observer.abort();
    let _ = observer.await;

    control.push_close(Ok(()));
    let close_gate = control.block("close");
    drop(file);
    close_gate.wait_started().await;
    let drain = invocation.close_and_drain();
    tokio::pin!(drain);
    assert!(drain.as_mut().now_or_never().is_none());

    assert!(matches!(
        open(
            &body,
            PathTarget::at_root(&body, "refused").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            },
        ),
        Err(AccessError::Revoked)
    ));
    write_gate.release();
    write_gate.wait_completed().await;
    assert!(drain.as_mut().now_or_never().is_none());
    close_gate.release();
    close_gate.wait_completed().await;
    drain.await;

    let file = open_file(&sibling_body, &control, 703).await;
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    sibling.close_and_drain().await;
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn invocation_drain_joins_abandoned_open_and_its_unobserved_close() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    let generation = resident_generation_handle(&filesystem);
    let (body, invocation) = generation.for_invocation();
    control.push_open(Ok(SandboxHandle::scripted_file(704)));
    let open_gate = control.block("open");
    let observer = tokio::spawn(
        open(
            &body,
            PathTarget::at_root(&body, "abandoned").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            },
        )
        .unwrap(),
    );
    open_gate.wait_started().await;
    observer.abort();
    let _ = observer.await;

    control.push_close(Ok(()));
    let close_gate = control.block("close");
    let drain = invocation.close_and_drain();
    tokio::pin!(drain);
    assert!(drain.as_mut().now_or_never().is_none());
    open_gate.release();
    close_gate.wait_started().await;
    assert!(drain.as_mut().now_or_never().is_none());
    close_gate.release();
    drain.await;

    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn dropping_a_started_close_transfers_it_once_and_unblocks_deletion() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 701).await;
    control.push_close(Ok(()));
    control.push_delete_and_verify(Ok(()));
    let close_gate = control.block("close");

    let observer = tokio::spawn(close(OpenNode::File(file)));
    close_gate.wait_started().await;
    observer.abort();
    let _ = observer.await;
    let deletion = tokio::spawn(delete(seal(filesystem)));
    tokio::task::yield_now().await;
    assert!(!deletion.is_finished());

    close_gate.release();
    close_gate.wait_completed().await;
    deletion.await.unwrap().unwrap();
    assert_eq!(call_count(&control, "close("), 1);
}

#[test]
async fn delete_waits_for_started_query_and_close_after_observers_drop() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 7).await;
    control.push_read(Ok(Bytes::from_static(b"read")));
    control.push_close(Ok(()));
    control.push_delete_and_verify(Ok(()));
    let read_gate = control.block("read");
    let close_gate = control.block("close");

    let query = tokio::spawn(
        read_file(
            &generation_handle,
            &file,
            ReadRange {
                offset: 0,
                length: 4,
            },
        )
        .unwrap(),
    );
    read_gate.wait_started().await;
    query.abort();
    let _ = query.await;
    drop(close(OpenNode::File(file)));
    close_gate.wait_started().await;

    let deletion = tokio::spawn(delete(seal(filesystem)));
    tokio::task::yield_now().await;
    assert!(!deletion.is_finished());
    assert!(!has_call(&control, "delete_and_verify("));

    read_gate.release();
    tokio::task::yield_now().await;
    assert!(!deletion.is_finished());
    close_gate.release();
    deletion.await.unwrap().unwrap();
}

#[test]
async fn open_finishing_after_seal_registers_then_closes_before_deletion() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_open(Ok(SandboxHandle::scripted_file(9)));
    control.push_close(Ok(()));
    control.push_delete_and_verify(Ok(()));
    let open_gate = control.block("open");
    let close_gate = control.block("close");
    let opening = tokio::spawn(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "late").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            },
        )
        .unwrap(),
    );
    open_gate.wait_started().await;

    let deletion = tokio::spawn(delete(seal(filesystem)));
    open_gate.release();
    close_gate.wait_started().await;
    assert!(!deletion.is_finished());
    assert!(!has_call(&control, "delete_and_verify("));

    close_gate.release();
    assert!(matches!(
        opening.await.unwrap(),
        Err(Error::Access(AccessError::Revoked))
    ));
    deletion.await.unwrap().unwrap();
}

#[test]
async fn an_existing_node_can_transition_to_close_after_seal() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 11).await;
    let filesystem = seal(filesystem);
    control.push_close(Ok(()));
    control.push_delete_and_verify(Ok(()));

    close(OpenNode::File(file)).await.unwrap();
    delete(filesystem).await.unwrap();
    assert!(has_call(&control, "close("));
    assert!(has_call(&control, "delete_and_verify("));
}

#[test]
async fn delete_waits_for_an_open_node_before_its_close_transition() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 20).await;
    control.push_close(Ok(()));
    control.push_delete_and_verify(Ok(()));

    let deletion = tokio::spawn(delete(seal(filesystem)));
    tokio::task::yield_now().await;
    assert!(!deletion.is_finished());
    assert!(!has_call(&control, "delete_and_verify("));
    close(OpenNode::File(file)).await.unwrap();
    deletion.await.unwrap().unwrap();
}

#[test]
async fn delete_barrier_covers_directory_attribute_and_symlink_queries() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 21).await;
    control.push_open(Ok(SandboxHandle::scripted_directory(22)));
    let directory = match open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "directory").unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::Directory,
            access: AccessMode::Read,
            follow: Follow::Yes,
        },
    )
    .unwrap()
    .await
    .unwrap()
    .node
    {
        OpenNode::Directory(directory) => directory,
        OpenNode::File(_) => panic!("scripted open returned a file"),
    };
    control.push_read_directory(Ok(Vec::new()));
    control.push_get_attributes(Ok(SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 1,
        size: 4,
        accessed: None,
        modified: None,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    }));
    control.push_read_link(Ok(SandboxSymlinkTarget(PathBuf::from("target"))));
    let directory_gate = control.block("read_directory");
    let attributes_gate = control.block("get_handle_attributes");
    let symlink_gate = control.block("read_link");
    let listing = tokio::spawn(list_directory(&generation_handle, &directory).unwrap());
    let attributes = tokio::spawn(
        super::attributes(
            &generation_handle,
            Target::Open(&OpenNode::File(File {
                ownership: NodeOwnership {
                    sandbox: Some(file.ownership.sandbox().clone()),
                    generation_id: file.ownership.generation_id,
                    access: file.ownership.access,
                    node_lease: None,
                    invocation: None,
                    close: None,
                },
            })),
        )
        .unwrap(),
    );
    let symlink = tokio::spawn(
        symlink_target(&generation_handle, PathTarget::at(&directory, "link")).unwrap(),
    );
    directory_gate.wait_started().await;
    attributes_gate.wait_started().await;
    symlink_gate.wait_started().await;
    control.push_close(Ok(()));
    control.push_close(Ok(()));
    control.push_delete_and_verify(Ok(()));

    let deletion = tokio::spawn(delete(seal(filesystem)));
    tokio::task::yield_now().await;
    assert!(!deletion.is_finished());
    assert!(!has_call(&control, "delete_and_verify("));
    directory_gate.release();
    attributes_gate.release();
    symlink_gate.release();
    listing.await.unwrap().unwrap();
    attributes.await.unwrap().unwrap();
    symlink.await.unwrap().unwrap();
    drop(close(OpenNode::File(file)));
    drop(close(OpenNode::Directory(directory)));
    deletion.await.unwrap().unwrap();
}

#[test]
#[timeout("5s")]
async fn terminal_file_read_failure_invalidates_generation_handle() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 30).await;
    control.push_read(Err(sandbox_error(
        "read",
        std::io::ErrorKind::ReadOnlyFilesystem,
    )));

    assert!(matches!(
        read_file(
            &generation_handle,
            &file,
            ReadRange {
                offset: 0,
                length: 1,
            },
        )
        .unwrap()
        .await,
        Err(Error::RuntimeInvalidated)
    ));
    assert!(matches!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "after-terminal-read").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            },
        ),
        Err(AccessError::Revoked)
    ));

    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

/// An external listing runs beside invocations, so an entry can be removed between the read of
/// the directory and the read of its attributes: the listing leaves the entry out instead of
/// failing.
#[test]
#[timeout("5s")]
async fn a_listing_leaves_out_an_entry_removed_while_it_lists() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Directory)));
    control.push_open(Ok(SandboxHandle::scripted_directory(22)));
    control.push_read_directory(Ok(vec![
        crate::filesystem::sandbox::SandboxDirectoryEntry {
            name: "removed".into(),
            kind: SandboxObjectKind::File,
        },
        crate::filesystem::sandbox::SandboxDirectoryEntry {
            name: "kept".into(),
            kind: SandboxObjectKind::File,
        },
    ]));
    control.push_get_attributes(Err(sandbox_error(
        "get attributes",
        std::io::ErrorKind::NotFound,
    )));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_close(Ok(()));

    let listed = crate::durable_host::get_file_system_node(
        &generation_handle,
        &golem_common::model::component::CanonicalFilePath::from_abs_str("/").unwrap(),
    )
    .await
    .unwrap();

    let golem_service_base::model::GetFileSystemNodeResult::Ok(nodes) = listed else {
        panic!("the listing of a directory lists its entries: {listed:?}");
    };
    assert_eq!(
        nodes
            .iter()
            .map(|node| node.name.as_str())
            .collect::<Vec<_>>(),
        vec!["kept"]
    );
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn terminal_attribute_query_failure_invalidates_generation_handle() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let target = PathTarget::at_root(&generation_handle, "attributes").unwrap();
    control.push_get_attributes(Err(sandbox_error(
        "get attributes",
        std::io::ErrorKind::InvalidData,
    )));

    assert!(matches!(
        attributes(&generation_handle, Target::Path(&target, Follow::No))
            .unwrap()
            .await,
        Err(Error::RuntimeInvalidated)
    ));
    assert!(matches!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "after-terminal-attributes").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            },
        ),
        Err(AccessError::Revoked)
    ));

    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn guest_attribute_query_failure_remains_sandbox_and_keeps_generation_handle_valid() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let target = PathTarget::at_root(&generation_handle, "missing").unwrap();
    control.push_get_attributes(Err(sandbox_error(
        "get attributes",
        std::io::ErrorKind::NotFound,
    )));

    assert!(matches!(
        attributes(&generation_handle, Target::Path(&target, Follow::No))
            .unwrap()
            .await,
        Err(Error::Sandbox(_))
    ));
    let admitted = open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "after-guest-query-failure").unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::Read,
            follow: Follow::Yes,
        },
    )
    .expect("guest query failure invalidated filesystem generation handle");
    drop(admitted);

    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn limit_transition_revokes_admission_until_it_finishes() {
    let (filesystem, control, _) = resident(Ok(allocation(10, 1))).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let finite = limits(100, 10);
    control.push_install_limits(Ok(InstalledLimits {
        limits: finite,
        allocation: allocation(10, 1),
    }));
    let gate = control.block("install_limits");
    let transition = set_limits(filesystem, ResolvedStorageLimits::Finite(finite));
    assert!(matches!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "during-transition").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            }
        ),
        Err(AccessError::Transitioning)
    ));
    let transition = tokio::spawn(transition);
    gate.wait_started().await;
    gate.release();
    let filesystem = match transition.await.unwrap().unwrap() {
        LimitTransition::Resident(filesystem) => filesystem,
        LimitTransition::MustUnload(_) => panic!("transition unexpectedly required unload"),
    };
    let resumed = open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "after-transition").unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::Read,
            follow: Follow::Yes,
        },
    )
    .expect("limit transition did not resume admission");
    drop(resumed);
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn dropping_limit_observer_never_reopens_admission_and_deletes() {
    let (filesystem, control, _) = resident(Ok(allocation(10, 1))).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let finite = limits(100, 10);
    control.push_install_limits(Ok(InstalledLimits {
        limits: finite,
        allocation: allocation(10, 1),
    }));
    control.push_delete_and_verify(Ok(()));
    let gate = control.block("install_limits");
    let deletion = control.block("delete_and_verify");

    let transition = set_limits(filesystem, ResolvedStorageLimits::Finite(finite));
    assert!(matches!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "during-limit-change").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            }
        ),
        Err(AccessError::Transitioning)
    ));
    drop(transition);
    gate.wait_started().await;
    gate.release();

    deletion.wait_started().await;
    assert!(generation_handle.generation.upgrade().is_some());
    deletion.release();
    tokio::time::timeout(Duration::from_secs(1), async {
        while generation_handle.generation.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("completed cleanup must release the limit-update generation");
}

#[test]
#[timeout("5s")]
async fn open_admitted_before_limit_change_returns_its_node_while_transitioning() {
    let (filesystem, control, _) = resident(Ok(allocation(10, 1))).await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_open(Ok(SandboxHandle::scripted_file(24)));
    let open_gate = control.block("open");
    let opening = tokio::spawn(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "admitted-before-transition").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::ReadWrite,
                follow: Follow::Yes,
            },
        )
        .unwrap(),
    );
    open_gate.wait_started().await;

    let finite = limits(100, 10);
    control.push_install_limits(Ok(InstalledLimits {
        limits: finite,
        allocation: allocation(10, 1),
    }));
    let transition = set_limits(filesystem, ResolvedStorageLimits::Finite(finite));
    assert!(matches!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "transition-probe").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            },
        ),
        Err(AccessError::Transitioning)
    ));
    open_gate.release();

    let file = match opening.await.unwrap().unwrap().node {
        OpenNode::File(file) => file,
        OpenNode::Directory(_) => panic!("scripted open returned a directory"),
    };
    let filesystem = match transition.await.unwrap() {
        LimitTransition::Resident(filesystem) => filesystem,
        LimitTransition::MustUnload(_) => panic!("transition unexpectedly required unload"),
    };
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn limit_failure_seals_and_returns_ownership() {
    let (filesystem, control, _) = resident(Ok(allocation(10, 1))).await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_install_limits(Err(sandbox_error(
        "install limits",
        std::io::ErrorKind::Other,
    )));
    let failure = set_limits(filesystem, ResolvedStorageLimits::Finite(limits(100, 10)))
        .await
        .unwrap_err();

    assert!(matches!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "after-failure").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            }
        ),
        Err(AccessError::Revoked)
    ));
    control.push_delete_and_verify(Ok(()));
    delete(failure.filesystem).await.unwrap();
}

#[test]
async fn limit_transition_rejects_a_non_exact_sandbox_installation() {
    let (filesystem, control, _) = resident(Ok(allocation(10, 1))).await;
    let requested = limits(100, 10);
    control.push_install_limits(Ok(InstalledLimits {
        limits: limits(99, 10),
        allocation: allocation(10, 1),
    }));

    let failure = set_limits(filesystem, ResolvedStorageLimits::Finite(requested))
        .await
        .unwrap_err();
    assert!(matches!(failure.source, Error::RuntimeInvalidated));
    control.push_delete_and_verify(Ok(()));
    delete(failure.filesystem).await.unwrap();
}

#[test]
async fn directory_insert_preserves_decisive_already_exists_error() {
    let (filesystem, control, entry) = reconstructing(ResolvedStorageLimits::Unlimited).await;
    control.push_observe_allocation(Err(unsupported_allocation()));
    let filesystem = finish_reconstruction(filesystem).await.unwrap();
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_open(Ok(SandboxHandle::scripted_directory(23)));
    let directory = match open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "parent").unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::Directory,
            access: AccessMode::ReadWrite,
            follow: Follow::Yes,
        },
    )
    .unwrap()
    .await
    .unwrap()
    .node
    {
        OpenNode::Directory(directory) => directory,
        OpenNode::File(_) => panic!("scripted open returned a file"),
    };
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Directory)));
    control.push_create_directory(Err(sandbox_error(
        "create directory",
        std::io::ErrorKind::AlreadyExists,
    )));

    assert!(matches!(
        edit_namespace(
        &generation_handle,
        NamespaceEdit::Insert {
            destination: PathTarget::at(&directory, "existing"),
            object: NewObject::Directory,
        },
    )
    .unwrap()
    .await,
        Err(Error::Sandbox(error))
            if error.io_kind() == Some(std::io::ErrorKind::AlreadyExists)
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("create_directory("))
            .count(),
        1
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn symlink_insert_preserves_decisive_already_exists_error() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory(&generation_handle, &control, 33).await;
    let desired = SandboxSymlinkTarget(PathBuf::from("target"));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Symlink)));
    control.push_read_link(Ok(desired.clone()));
    control.push_create_symlink(Err(sandbox_error(
        "create symlink",
        std::io::ErrorKind::AlreadyExists,
    )));

    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Insert {
                destination: PathTarget::at(&directory, "link"),
                object: NewObject::Symlink(SymlinkTarget(desired.0)),
            },
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(error))
            if error.io_kind() == Some(std::io::ErrorKind::AlreadyExists)
    ));
    let calls = control.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("create_symlink("))
            .count(),
        1
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn missing_remove_executes_sandbox_and_preserves_not_found() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory(&generation_handle, &control, 34).await;
    control.push_get_attributes(Err(missing("missing before remove")));
    control.push_unlink_file(Err(missing("unlink missing target")));

    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Remove {
                target: PathTarget::at(&directory, "missing"),
                expected: ObjectKind::File,
            },
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(error)) if error.io_kind() == Some(std::io::ErrorKind::NotFound)
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("unlink_file("))
            .count(),
        1
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn ambiguous_insert_from_absent_to_desired_state_is_accepted() {
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(40, 1)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory(&generation_handle, &control, 35).await;

    control.push_get_attributes(Err(missing("directory before ambiguous insert")));
    control.push_create_directory(Err(sandbox_error(
        "ambiguous directory insert",
        std::io::ErrorKind::Other,
    )));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Directory)));
    control.push_observe_allocation(Ok(allocation(41, 2)));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Insert {
            destination: PathTarget::at(&directory, "directory"),
            object: NewObject::Directory,
        },
    )
    .unwrap()
    .await
    .unwrap();

    let desired = SandboxSymlinkTarget(PathBuf::from("target"));
    control.push_get_attributes(Err(missing("symlink before ambiguous insert")));
    control.push_create_symlink(Err(sandbox_error(
        "ambiguous symlink insert",
        std::io::ErrorKind::Other,
    )));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Symlink)));
    control.push_read_link(Ok(desired.clone()));
    control.push_observe_allocation(Ok(allocation(42, 3)));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Insert {
            destination: PathTarget::at(&directory, "symlink"),
            object: NewObject::Symlink(SymlinkTarget(desired.0)),
        },
    )
    .unwrap()
    .await
    .unwrap();

    let calls = control.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("create_directory("))
            .count(),
        1
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("create_symlink("))
            .count(),
        1
    );

    control.push_observe_allocation(Ok(allocation(42, 3)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn decisive_namespace_guest_errors_skip_observation_and_pressure_recovery() {
    let recovery = ScriptedWriteRecovery::new([FilesystemWriteRecoveryOutcome::Recovered]);
    let (filesystem, control, window) = authoritative_metered_resident_with_recovery(
        ResolvedStorageLimits::Unlimited,
        allocation(50, 4),
        Some(recovery.handle()),
    )
    .await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory(&generation_handle, &control, 36).await;
    let observations_before = control
        .calls()
        .iter()
        .filter(|call| call.starts_with("observe_allocation("))
        .count();

    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Directory)));
    control.push_create_directory(Err(sandbox_error(
        "create existing directory",
        std::io::ErrorKind::AlreadyExists,
    )));
    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Insert {
                destination: PathTarget::at(&directory, "existing-directory"),
                object: NewObject::Directory,
            },
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(error))
            if error.io_kind() == Some(std::io::ErrorKind::AlreadyExists)
    ));

    let desired = SandboxSymlinkTarget(PathBuf::from("target"));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Symlink)));
    control.push_read_link(Ok(desired.clone()));
    control.push_create_symlink(Err(sandbox_error(
        "create existing symlink",
        std::io::ErrorKind::AlreadyExists,
    )));
    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Insert {
                destination: PathTarget::at(&directory, "existing-symlink"),
                object: NewObject::Symlink(SymlinkTarget(desired.0)),
            },
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(error))
            if error.io_kind() == Some(std::io::ErrorKind::AlreadyExists)
    ));

    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_hard_link(Err(sandbox_error(
        "hard link existing destination",
        std::io::ErrorKind::AlreadyExists,
    )));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Link {
                source: PathTarget::at(&directory, "source"),
                destination: PathTarget::at(&directory, "existing-hard-link"),
            },
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(error))
            if error.io_kind() == Some(std::io::ErrorKind::AlreadyExists)
    ));

    control.push_get_attributes(Err(missing("target before missing remove")));
    control.push_unlink_file(Err(missing("unlink missing target")));
    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Remove {
                target: PathTarget::at(&directory, "missing"),
                expected: ObjectKind::File,
            },
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(error)) if error.io_kind() == Some(std::io::ErrorKind::NotFound)
    ));

    assert_eq!(recovery.calls(), 0);
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("observe_allocation("))
            .count(),
        observations_before
    );

    control.push_observe_allocation(Ok(allocation(50, 4)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn initially_absent_remove_is_no_effect_not_desired_completion() {
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(60, 4)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory(&generation_handle, &control, 37).await;
    let observations_before = control
        .calls()
        .iter()
        .filter(|call| call.starts_with("observe_allocation("))
        .count();
    control.push_get_attributes(Err(missing("target before remove")));
    control.push_unlink_file(Err(sandbox_error(
        "ambiguous unlink",
        std::io::ErrorKind::Other,
    )));
    control.push_get_attributes(Err(missing("target after ambiguous unlink")));
    control.push_unlink_file(Err(missing("retry sees missing target")));

    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Remove {
                target: PathTarget::at(&directory, "missing"),
                expected: ObjectKind::File,
            },
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(error)) if error.io_kind() == Some(std::io::ErrorKind::NotFound)
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("unlink_file("))
            .count(),
        2
    );
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("observe_allocation("))
            .count(),
        observations_before
    );

    control.push_observe_allocation(Ok(allocation(60, 4)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn hard_link_preexisting_destination_is_no_effect_without_identity_inference() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory(&generation_handle, &control, 38).await;
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_hard_link(Err(sandbox_error(
        "ambiguous hard link",
        std::io::ErrorKind::Other,
    )));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_hard_link(Err(sandbox_error(
        "hard link existing destination",
        std::io::ErrorKind::AlreadyExists,
    )));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));

    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Link {
                source: PathTarget::at(&directory, "source"),
                destination: PathTarget::at(&directory, "existing"),
            },
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(error))
            if error.io_kind() == Some(std::io::ErrorKind::AlreadyExists)
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("hard_link("))
            .count(),
        2
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn ambiguous_symlink_insert_requires_the_exact_target() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory(&generation_handle, &control, 39).await;
    control.push_get_attributes(Err(missing("symlink before ambiguous insert")));
    control.push_create_symlink(Err(sandbox_error(
        "ambiguous symlink insert",
        std::io::ErrorKind::Other,
    )));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Symlink)));
    control.push_read_link(Ok(SandboxSymlinkTarget(PathBuf::from("other-target"))));

    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Insert {
                destination: PathTarget::at(&directory, "symlink"),
                object: NewObject::Symlink(SymlinkTarget(PathBuf::from("target"))),
            },
        )
        .unwrap()
        .await,
        Err(Error::RuntimeInvalidated)
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("create_symlink("))
            .count(),
        1
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn unknown_hard_link_effect_invalidates_without_retry() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_get_attributes(Err(missing("hard-link destination before")));
    control.push_hard_link(Err(sandbox_error("hard link", std::io::ErrorKind::Other)));
    control.push_get_attributes(Ok(SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 2,
        size: 0,
        accessed: None,
        modified: None,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    }));

    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Link {
                source: PathTarget::at_root(&generation_handle, "source").unwrap(),
                destination: PathTarget::at_root(&generation_handle, "destination").unwrap(),
            },
        )
        .unwrap()
        .await,
        Err(Error::RuntimeInvalidated)
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("hard_link("))
            .count(),
        1
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn a_cleanup_permission_failure_of_a_writable_open_invalidates_a_read_only_target() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_open(Err(FilesystemStorageError::cleanup_io(
        "open cleanup",
        Some(Path::new("alias")),
        std::io::Error::new(std::io::ErrorKind::PermissionDenied, "cleanup denied"),
    )));
    control.push_get_attributes(Ok(SandboxAttributes {
        read_only: true,
        ..sandbox_attributes(SandboxObjectKind::File)
    }));

    let opened = open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "alias").unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::Write,
            follow: Follow::Yes,
        },
    )
    .unwrap()
    .await;

    assert_eq!(call_count(&control, "open("), 1);
    assert!(
        matches!(opened, Err(Error::RuntimeInvalidated)),
        "{:?}",
        opened.as_ref().err()
    );
    assert!(filesystem_activity(&filesystem).has_terminal_failure());
    assert!(matches!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "later").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            },
        ),
        Err(AccessError::Revoked)
    ));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn a_directory_hard_link_over_an_existing_destination_gives_not_permitted() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_hard_link(Err(sandbox_error(
        "hard link",
        std::io::ErrorKind::AlreadyExists,
    )));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Directory)));

    let linked = edit_namespace(
        &generation_handle,
        NamespaceEdit::Link {
            source: PathTarget::at_root(&generation_handle, "directory").unwrap(),
            destination: PathTarget::at_root(&generation_handle, "existing").unwrap(),
        },
    )
    .unwrap()
    .await;

    assert!(
        matches!(linked, Err(Error::Access(AccessError::NotPermitted))),
        "{linked:?}"
    );
    assert!(!filesystem_activity(&filesystem).has_terminal_failure());
    assert_eq!(call_count(&control, "hard_link("), 1);
    assert_hard_link_source_probe(&control.calls().into_boxed_slice());
    control.push_get_attributes(Err(missing("directory before the insert")));
    control.push_create_directory(Ok(()));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Insert {
            destination: PathTarget::at_root(&generation_handle, "after-refused-link").unwrap(),
            object: NewObject::Directory,
        },
    )
    .unwrap()
    .await
    .unwrap();
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn hard_link_collision_preserves_non_directory_and_nonterminal_proof_results() {
    use futures::StreamExt as _;

    let proofs: Box<[_]> = Box::new([
        (Some(900), Ok(sandbox_attributes(SandboxObjectKind::File))),
        (
            Some(900),
            Ok(sandbox_attributes(SandboxObjectKind::Symlink)),
        ),
        (None, Err(missing("source proof"))),
        (
            None,
            Err(FilesystemStorageError::from(
                OperationContext::verification("source proof", Some(Path::new("source"))),
            )),
        ),
        (
            None,
            Err(sandbox_error(
                "source proof",
                std::io::ErrorKind::Interrupted,
            )),
        ),
    ]);
    futures::stream::iter(proofs)
        .for_each(|(hint, proof)| async move {
            let (filesystem, control, window) = metered_resident().await;
            let generation_handle = resident_generation_handle(&filesystem);
            control.push_path_resolution(1, "source", hint);
            control.push_path_resolution(1, "existing", None);
            control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
            control.push_hard_link(Err(sandbox_error(
                "hard link",
                std::io::ErrorKind::AlreadyExists,
            )));
            control.push_get_attributes(proof);
            let linked = edit_namespace(
                &generation_handle,
                NamespaceEdit::Link {
                    source: PathTarget::at_root(&generation_handle, "source").unwrap(),
                    destination: PathTarget::at_root(&generation_handle, "existing").unwrap(),
                },
            )
            .unwrap()
            .await;
            let expected = Some(std::io::ErrorKind::AlreadyExists);
            assert!(
                matches!(linked, Err(Error::Sandbox(ref error)) if error.io_kind() == expected),
                "{linked:?}"
            );
            assert!(!filesystem_activity(&filesystem).has_terminal_failure());
            assert_eq!(call_count(&control, "hard_link("), 1);
            assert_eq!(call_count(&control, "get_path_attributes("), 2);
            assert_hard_link_source_probe(&control.calls().into_boxed_slice());
            control.push_get_attributes(Err(missing("directory before the insert")));
            control.push_create_directory(Ok(()));
            edit_namespace(
                &generation_handle,
                NamespaceEdit::Insert {
                    destination: PathTarget::at_root(&generation_handle, "after-refused-link")
                        .unwrap(),
                    object: NewObject::Directory,
                },
            )
            .unwrap()
            .await
            .unwrap();
            close_window(window, Instant::now() + Duration::from_secs(1))
                .await
                .unwrap();
            control.push_delete_and_verify(Ok(()));
            delete(seal(filesystem)).await.unwrap();
        })
        .await;
}

#[test]
async fn a_terminal_source_probe_after_hard_link_collision_invalidates_the_generation() {
    use futures::StreamExt as _;

    let errors = std::iter::once(sandbox_error(
        "source proof",
        std::io::ErrorKind::PermissionDenied,
    ))
    .chain(source_probe_error::raw_error());
    futures::stream::iter(errors)
        .for_each(|probe_error| async move {
            let (filesystem, control, window) = metered_resident().await;
            let generation_handle = resident_generation_handle(&filesystem);
            control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
            control.push_hard_link(Err(sandbox_error(
                "hard link",
                std::io::ErrorKind::AlreadyExists,
            )));
            control.push_get_attributes(Err(probe_error));
            let linked = edit_namespace(
                &generation_handle,
                NamespaceEdit::Link {
                    source: PathTarget::at_root(&generation_handle, "source").unwrap(),
                    destination: PathTarget::at_root(&generation_handle, "existing").unwrap(),
                },
            )
            .unwrap()
            .await;
            assert!(
                matches!(linked, Err(Error::RuntimeInvalidated)),
                "{linked:?}"
            );
            assert!(filesystem_activity(&filesystem).has_terminal_failure());
            assert_eq!(call_count(&control, "hard_link("), 1);
            assert_hard_link_source_probe(&control.calls().into_boxed_slice());
            assert!(matches!(
                edit_namespace(
                    &generation_handle,
                    NamespaceEdit::Insert {
                        destination: PathTarget::at_root(&generation_handle, "after-refused-link")
                            .unwrap(),
                        object: NewObject::Directory,
                    }
                ),
                Err(AccessError::Revoked)
            ));
            close_window(window, Instant::now() + Duration::from_secs(1))
                .await
                .unwrap();
            control.push_delete_and_verify(Ok(()));
            delete(seal(filesystem)).await.unwrap();
        })
        .await;
}

#[test]
async fn hard_link_policy_proof_does_not_replace_escape_or_cleanup_errors() {
    use futures::StreamExt as _;

    let errors: Box<[_]> = Box::new([
        FilesystemStorageError::io(
            "hard link",
            Some(Path::new("source")),
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "a path led outside of the filesystem",
            ),
        ),
        FilesystemStorageError::cleanup_io(
            "hard link",
            Some(Path::new("source")),
            std::io::Error::new(std::io::ErrorKind::AlreadyExists, "cleanup"),
        ),
    ]);
    futures::stream::iter(errors)
        .for_each(|link_error| async move {
            let (filesystem, control, window) = metered_resident().await;
            let generation_handle = resident_generation_handle(&filesystem);
            let expected_kind = link_error.io_kind();
            let expected_escape = link_error.is_sandbox_escape();
            let expected_cleanup = link_error.cleanup_failed();
            control.push_path_resolution(1, "source", Some(900));
            control.push_path_resolution(1, "existing", None);
            control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
            control.push_hard_link(Err(link_error));
            let linked = edit_namespace(
                &generation_handle,
                NamespaceEdit::Link {
                    source: PathTarget::at_root(&generation_handle, "source").unwrap(),
                    destination: PathTarget::at_root(&generation_handle, "existing").unwrap(),
                },
            )
            .unwrap()
            .await;
            assert!(
                matches!(linked, Err(Error::Sandbox(ref error))
            if error.io_kind() == expected_kind
            && error.is_sandbox_escape() == expected_escape
            && error.cleanup_failed() == expected_cleanup),
                "{linked:?}"
            );
            assert!(!filesystem_activity(&filesystem).has_terminal_failure());
            assert_eq!(call_count(&control, "hard_link("), 1);
            assert_eq!(call_count(&control, "get_path_attributes("), 1);
            close_window(window, Instant::now() + Duration::from_secs(1))
                .await
                .unwrap();
            control.push_delete_and_verify(Ok(()));
            delete(seal(filesystem)).await.unwrap();
        })
        .await;
}

#[test]
#[timeout("10s")]
async fn directory_hard_link_classification_holds_coordination_through_the_source_probe() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_hard_link(Err(sandbox_error(
        "hard link",
        std::io::ErrorKind::AlreadyExists,
    )));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Directory)));
    let link_gate = control.block("hard_link");
    let linking = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Link {
                source: PathTarget::at_root(&generation_handle, "source").unwrap(),
                destination: PathTarget::at_root(&generation_handle, "existing").unwrap(),
            },
        )
        .unwrap(),
    );
    link_gate.wait_started().await;
    let probe_gate = control.block("get_path_attributes");
    link_gate.release();
    probe_gate.wait_started().await;
    control.push_get_attributes(Err(missing("destination before rename")));
    control.push_rename(Ok(()));
    let mut replacing = Box::pin(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Move {
                source: PathTarget::at_root(&generation_handle, "source").unwrap(),
                destination: PathTarget::at_root(&generation_handle, "moved-source").unwrap(),
            },
        )
        .unwrap(),
    );
    assert!(futures::poll!(replacing.as_mut()).is_pending());
    assert_eq!(call_count(&control, "rename("), 0);
    probe_gate.release();
    let linked = linking.await.unwrap();
    assert!(
        matches!(linked, Err(Error::Access(AccessError::NotPermitted))),
        "{linked:?}"
    );
    replacing.await.unwrap();
    assert_eq!(call_count(&control, "rename("), 1);
    assert!(!filesystem_activity(&filesystem).has_terminal_failure());
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn a_cleanup_permission_failure_of_a_directory_hard_link_invalidates_the_generation() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_get_attributes(Err(missing("destination before the link")));
    control.push_hard_link(Err(FilesystemStorageError::cleanup_io(
        "hard link cleanup",
        Some(Path::new("directory")),
        std::io::Error::new(std::io::ErrorKind::PermissionDenied, "cleanup denied"),
    )));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Directory)));

    let linked = edit_namespace(
        &generation_handle,
        NamespaceEdit::Link {
            source: PathTarget::at_root(&generation_handle, "directory").unwrap(),
            destination: PathTarget::at_root(&generation_handle, "alias").unwrap(),
        },
    )
    .unwrap()
    .await;

    assert_eq!(call_count(&control, "hard_link("), 1);
    assert!(
        matches!(linked, Err(Error::RuntimeInvalidated)),
        "{linked:?}"
    );
    assert!(filesystem_activity(&filesystem).has_terminal_failure());
    assert!(matches!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "later").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            },
        ),
        Err(AccessError::Revoked)
    ));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn a_hard_link_permission_refusal_is_guest_policy_only_for_a_known_directory() {
    // Linking a directory is a guest-policy refusal. A file, symlink, or failed source probe
    // cannot establish that policy and leaves the native permission error terminal.
    for source in ["file", "directory", "symlink", "missing", "refused-probe"] {
        let (filesystem, control, window) = metered_resident().await;
        let generation_handle = resident_generation_handle(&filesystem);
        let at = |path: &str| PathTarget::at_root(&generation_handle, path).unwrap();
        let later_target = at("after-refused-link");
        control.push_get_attributes(Err(missing("destination before the link")));
        control.push_hard_link(Err(sandbox_error(
            "hard link",
            std::io::ErrorKind::PermissionDenied,
        )));
        control.push_get_attributes(match source {
            "directory" => Ok(sandbox_attributes(SandboxObjectKind::Directory)),
            "file" => Ok(sandbox_attributes(SandboxObjectKind::File)),
            "symlink" => Ok(sandbox_attributes(SandboxObjectKind::Symlink)),
            "missing" => Err(missing("source policy probe")),
            "refused-probe" => Err(sandbox_error(
                "source policy probe",
                std::io::ErrorKind::PermissionDenied,
            )),
            _ => unreachable!(),
        });
        let reads_before = call_count(&control, "get_path_attributes(");

        let linked = edit_namespace(
            &generation_handle,
            NamespaceEdit::Link {
                source: at(source),
                destination: at("alias"),
            },
        )
        .unwrap()
        .await;

        assert_eq!(call_count(&control, "hard_link("), 1, "{source}");
        assert_eq!(
            call_count(&control, "get_path_attributes("),
            reads_before + 2,
            "{source}"
        );
        let source_probe = control
            .calls()
            .into_iter()
            .rev()
            .find(|call| call.starts_with("get_path_attributes("))
            .unwrap();
        assert!(source_probe.contains(&format!("path: \"{source}\"")));
        assert!(source_probe.contains("follow=No"));
        if source == "directory" {
            assert!(
                matches!(linked, Err(Error::Access(AccessError::NotPermitted))),
                "{source}: {linked:?}"
            );
            assert!(!filesystem_activity(&filesystem).has_terminal_failure());
            control.push_get_attributes(Err(missing("directory before the insert")));
            control.push_create_directory(Ok(()));
            edit_namespace(
                &generation_handle,
                NamespaceEdit::Insert {
                    destination: later_target,
                    object: NewObject::Directory,
                },
            )
            .unwrap()
            .await
            .unwrap();
        } else {
            assert!(
                matches!(linked, Err(Error::RuntimeInvalidated)),
                "{source}: {linked:?}"
            );
            assert!(filesystem_activity(&filesystem).has_terminal_failure());
            assert!(matches!(
                edit_namespace(
                    &generation_handle,
                    NamespaceEdit::Insert {
                        destination: later_target,
                        object: NewObject::Directory,
                    },
                ),
                Err(AccessError::Revoked)
            ));
        }

        close_window(window, Instant::now() + Duration::from_secs(1))
            .await
            .unwrap();
        control.push_delete_and_verify(Ok(()));
        delete(seal(filesystem)).await.unwrap();
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod native_namespace_errors {
    use super::*;
    use test_r::test;

    #[test]
    async fn terminal_raw_namespace_error_invalidates_despite_no_effect_postcondition() {
        let (filesystem, control, window) = metered_resident().await;
        let generation_handle = resident_generation_handle(&filesystem);
        let directory = open_directory(&generation_handle, &control, 40).await;
        control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
        control.push_hard_link(Err(FilesystemStorageError::io(
            "terminal hard link",
            None,
            std::io::Error::from_raw_os_error(libc::EIO),
        )));
        control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));

        assert!(matches!(
            edit_namespace(
                &generation_handle,
                NamespaceEdit::Link {
                    source: PathTarget::at(&directory, "source"),
                    destination: PathTarget::at(&directory, "existing"),
                },
            )
            .unwrap()
            .await,
            Err(Error::RuntimeInvalidated)
        ));
        assert_eq!(
            control
                .calls()
                .iter()
                .filter(|call| call.starts_with("hard_link("))
                .count(),
            1
        );
        assert!(matches!(
            edit_namespace(
                &generation_handle,
                NamespaceEdit::Remove {
                    target: PathTarget::at(&directory, "after-terminal"),
                    expected: ObjectKind::File,
                },
            ),
            Err(AccessError::Revoked)
        ));

        close_window(window, Instant::now() + Duration::from_secs(1))
            .await
            .unwrap();
        control.push_close(Ok(()));
        close(OpenNode::Directory(directory)).await.unwrap();
        control.push_delete_and_verify(Ok(()));
        delete(seal(filesystem)).await.unwrap();
    }
}

#[test]
async fn rename_guest_failure_and_time_postcondition_keep_generation_handle_valid() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_get_attributes(Err(sandbox_error(
        "rename source",
        std::io::ErrorKind::NotFound,
    )));
    control.push_rename(Err(sandbox_error("rename", std::io::ErrorKind::NotFound)));

    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Move {
                source: PathTarget::at_root(&generation_handle, "missing").unwrap(),
                destination: PathTarget::at_root(&generation_handle, "destination").unwrap(),
            },
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(_))
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("rename("))
            .count(),
        1
    );

    let node = OpenNode::File(open_file(&generation_handle, &control, 34).await);
    let accessed = std::time::UNIX_EPOCH + Duration::from_secs(10);
    let modified = std::time::UNIX_EPOCH + Duration::from_secs(20);
    control.push_get_attributes(Ok(SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 1,
        size: 0,
        accessed: None,
        modified: None,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    }));
    control.push_set_times(Err(sandbox_error("set times", std::io::ErrorKind::Other)));
    control.push_get_attributes(Ok(SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 1,
        size: 0,
        accessed: Some(accessed),
        modified: Some(modified),
        read_only: false,
        object: SandboxObjectId::scripted(0),
    }));
    set_attributes(
        &generation_handle,
        Target::Open(&node),
        AttributeChanges::Times(TimeChanges {
            accessed: TimeChange::Set(accessed),
            modified: TimeChange::Set(modified),
        }),
    )
    .unwrap()
    .await
    .unwrap();
    let admitted = open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "after-time-postcondition").unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::Read,
            follow: Follow::Yes,
        },
    )
    .expect("proven namespace or time result invalidated filesystem generation handle");
    drop(admitted);

    control.push_close(Ok(()));
    close(node).await.unwrap();
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn a_creating_open_whose_postcondition_read_fails_terminally_invalidates_the_generation() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    // The error of the open proves that it changed nothing, but the read of the postcondition
    // finds broken storage, so the lifecycle cannot trust the filesystem any more.
    control.push_open(Err(sandbox_error("open", std::io::ErrorKind::NotFound)));
    control.push_get_attributes(Err(sandbox_error(
        "open postcondition",
        std::io::ErrorKind::ReadOnlyFilesystem,
    )));

    assert!(matches!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "created").unwrap(),
            OpenOptions::File {
                access: AccessMode::ReadWrite,
                disposition: FileDisposition::CreateIfMissing,
                follow: Follow::Yes,
            },
        )
        .unwrap()
        .await,
        Err(Error::RuntimeInvalidated)
    ));
    assert_eq!(call_count(&control, "open("), 1);
    assert!(filesystem_activity(&filesystem).has_terminal_failure());

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn unknown_mutating_open_effect_invalidates_without_retry() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_open(Err(sandbox_error("open", std::io::ErrorKind::Other)));
    control.push_get_attributes(Err(sandbox_error(
        "open postcondition",
        std::io::ErrorKind::NotFound,
    )));

    assert!(matches!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "uncertain-create").unwrap(),
            OpenOptions::File {
                access: AccessMode::ReadWrite,
                disposition: FileDisposition::CreateIfMissing,
                follow: Follow::Yes,
            },
        )
        .unwrap()
        .await,
        Err(Error::RuntimeInvalidated)
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("open("))
            .count(),
        1
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn a_refused_creating_open_whose_policy_probe_is_refused_invalidates_the_generation() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_open(Err(sandbox_error(
        "open",
        std::io::ErrorKind::PermissionDenied,
    )));
    // Neither the policy probe nor the postcondition can establish a read-only file refusal.
    control.push_get_attributes(Err(sandbox_error(
        "open policy probe",
        std::io::ErrorKind::PermissionDenied,
    )));
    control.push_get_attributes(Err(sandbox_error(
        "open postcondition",
        std::io::ErrorKind::PermissionDenied,
    )));
    let later_target = PathTarget::at_root(&generation_handle, "after-refused-create").unwrap();

    let opened = open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "refused-create").unwrap(),
        OpenOptions::File {
            access: AccessMode::ReadWrite,
            disposition: FileDisposition::CreateIfMissing,
            follow: Follow::Yes,
        },
    )
    .unwrap()
    .await;

    assert!(
        matches!(opened, Err(Error::RuntimeInvalidated)),
        "{:?}",
        opened.as_ref().err()
    );
    assert_eq!(call_count(&control, "open("), 1);
    assert_eq!(call_count(&control, "get_path_attributes("), 2);
    assert!(filesystem_activity(&filesystem).has_terminal_failure());
    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Insert {
                destination: later_target,
                object: NewObject::Directory,
            },
        ),
        Err(AccessError::Revoked)
    ));

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn unknown_attribute_effect_invalidates_without_retry() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 25).await);
    control.push_get_attributes(Ok(SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 1,
        size: 0,
        accessed: None,
        modified: None,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    }));
    control.push_set_size(Err(sandbox_error("set size", std::io::ErrorKind::Other)));
    control.push_get_attributes(Err(sandbox_error(
        "size postcondition",
        std::io::ErrorKind::NotFound,
    )));

    assert!(matches!(
        set_attributes(
            &generation_handle,
            Target::Open(&node),
            AttributeChanges::File {
                size: 64,
                times: TimeChanges {
                    accessed: TimeChange::Keep,
                    modified: TimeChange::Keep,
                },
            },
        )
        .unwrap()
        .await,
        Err(Error::RuntimeInvalidated)
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("set_size("))
            .count(),
        1
    );

    control.push_close(Ok(()));
    close(node).await.unwrap();
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn a_native_permission_refusal_of_a_size_change_invalidates_the_generation() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 26).await);
    control.push_get_attributes(Ok(SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 1,
        size: 0,
        accessed: None,
        modified: None,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    }));
    // The native permission error is terminal even though it proves that no size changed.
    control.push_set_size(Err(sandbox_error(
        "set size",
        std::io::ErrorKind::PermissionDenied,
    )));

    let later_target =
        PathTarget::at_root(&generation_handle, "after-refused-size-change").unwrap();
    let reads_before = call_count(&control, "get_handle_attributes(");
    let refused = set_attributes(
        &generation_handle,
        Target::Open(&node),
        AttributeChanges::File {
            size: 64,
            times: TimeChanges {
                accessed: TimeChange::Keep,
                modified: TimeChange::Keep,
            },
        },
    )
    .unwrap()
    .await;

    assert!(
        matches!(refused, Err(Error::RuntimeInvalidated)),
        "{refused:?}"
    );
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("set_size("))
            .count(),
        1,
        "a proven refusal must not retry"
    );
    assert_eq!(
        call_count(&control, "get_handle_attributes("),
        reads_before + 1
    );
    assert!(filesystem_activity(&filesystem).has_terminal_failure());
    assert!(matches!(
        open(
            &generation_handle,
            later_target,
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            },
        ),
        Err(AccessError::Revoked)
    ));

    control.push_close(Ok(()));
    close(node).await.unwrap();
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn a_native_permission_refusal_of_a_time_change_invalidates_the_generation() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 27).await);
    let accessed = std::time::UNIX_EPOCH + Duration::from_secs(10);
    let modified = std::time::UNIX_EPOCH + Duration::from_secs(20);
    control.push_get_attributes(Ok(SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 1,
        size: 0,
        accessed: None,
        modified: None,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    }));
    // The native permission error is terminal even though it proves that no times changed.
    control.push_set_times(Err(sandbox_error(
        "set times",
        std::io::ErrorKind::PermissionDenied,
    )));

    let later_target =
        PathTarget::at_root(&generation_handle, "after-refused-time-change").unwrap();
    let reads_before = call_count(&control, "get_handle_attributes(");
    let refused = set_attributes(
        &generation_handle,
        Target::Open(&node),
        AttributeChanges::Times(TimeChanges {
            accessed: TimeChange::Set(accessed),
            modified: TimeChange::Set(modified),
        }),
    )
    .unwrap()
    .await;

    assert!(
        matches!(refused, Err(Error::RuntimeInvalidated)),
        "{refused:?}"
    );
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("set_handle_times("))
            .count(),
        1,
        "a proven refusal must not retry"
    );
    assert_eq!(
        call_count(&control, "get_handle_attributes("),
        reads_before + 1
    );
    assert!(filesystem_activity(&filesystem).has_terminal_failure());
    assert!(matches!(
        open(
            &generation_handle,
            later_target,
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            },
        ),
        Err(AccessError::Revoked)
    ));

    control.push_close(Ok(()));
    close(node).await.unwrap();
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn unknown_namespace_effect_invalidates_without_retry() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_get_attributes(Ok(SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 1,
        size: 0,
        accessed: None,
        modified: None,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    }));
    control.push_get_attributes(Err(sandbox_error(
        "rename source after",
        std::io::ErrorKind::NotFound,
    )));
    control.push_get_attributes(Err(sandbox_error(
        "rename destination after",
        std::io::ErrorKind::NotFound,
    )));
    control.push_rename(Err(sandbox_error("rename", std::io::ErrorKind::Other)));

    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Move {
                source: PathTarget::at_root(&generation_handle, "source").unwrap(),
                destination: PathTarget::at_root(&generation_handle, "destination").unwrap(),
            },
        )
        .unwrap()
        .await,
        Err(Error::RuntimeInvalidated)
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("rename("))
            .count(),
        1
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn hard_link_keeps_exact_resolved_source_and_destination_roles() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let source_parent = open_directory_at(
        &generation_handle,
        &control,
        801,
        AccessMode::ReadWrite,
        "source-parent",
    )
    .await;
    let destination_parent = open_directory_at(
        &generation_handle,
        &control,
        802,
        AccessMode::ReadWrite,
        "destination-parent",
    )
    .await;
    control.push_get_attributes(Err(missing("hard-link destination before")));
    control.push_hard_link(Ok(()));

    edit_namespace(
        &generation_handle,
        NamespaceEdit::Link {
            source: PathTarget::at(&source_parent, "source"),
            destination: PathTarget::at(&destination_parent, "destination"),
        },
    )
    .unwrap()
    .await
    .unwrap();

    assert_eq!(
        control.sandbox_path_calls(),
        vec![ScriptedSandboxPathCall::HardLink {
            source: ScriptedSandboxPath {
                base: ScriptedSandboxPathBase::Directory(801),
                path: PathBuf::from("source"),
            },
            destination: ScriptedSandboxPath {
                base: ScriptedSandboxPathBase::Directory(802),
                path: PathBuf::from("destination"),
            },
        }]
    );
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(source_parent)).await.unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(destination_parent))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn rename_keeps_exact_resolved_source_and_destination_roles() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let source_parent = open_directory_at(
        &generation_handle,
        &control,
        811,
        AccessMode::ReadWrite,
        "source-parent",
    )
    .await;
    let destination_parent = open_directory_at(
        &generation_handle,
        &control,
        812,
        AccessMode::ReadWrite,
        "destination-parent",
    )
    .await;
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_rename(Ok(()));

    edit_namespace(
        &generation_handle,
        NamespaceEdit::Move {
            source: PathTarget::at(&source_parent, "source"),
            destination: PathTarget::at(&destination_parent, "destination"),
        },
    )
    .unwrap()
    .await
    .unwrap();

    assert_eq!(
        control.sandbox_path_calls(),
        vec![ScriptedSandboxPathCall::Rename {
            source: ScriptedSandboxPath {
                base: ScriptedSandboxPathBase::Directory(811),
                path: PathBuf::from("source"),
            },
            destination: ScriptedSandboxPath {
                base: ScriptedSandboxPathBase::Directory(812),
                path: PathBuf::from("destination"),
            },
        }]
    );
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(source_parent)).await.unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(destination_parent))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn every_namespace_operation_executes_without_billing_observation() {
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(10, 1)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory_at(
        &generation_handle,
        &control,
        80,
        AccessMode::ReadWrite,
        "root",
    )
    .await;
    let observations_before = call_count(&control, "observe_allocation(");

    control.push_get_attributes(Err(missing("directory before insert")));
    control.push_create_directory(Ok(()));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Insert {
            destination: PathTarget::at(&directory, "directory"),
            object: NewObject::Directory,
        },
    )
    .unwrap()
    .await
    .unwrap();

    control.push_get_attributes(Err(missing("symlink before insert")));
    control.push_create_symlink(Ok(()));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Insert {
            destination: PathTarget::at(&directory, "symlink"),
            object: NewObject::Symlink(SymlinkTarget(PathBuf::from("target"))),
        },
    )
    .unwrap()
    .await
    .unwrap();

    control.push_get_attributes(Err(missing("hard-link destination before")));
    control.push_hard_link(Ok(()));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Link {
            source: PathTarget::at(&directory, "source"),
            destination: PathTarget::at(&directory, "hard-link"),
        },
    )
    .unwrap()
    .await
    .unwrap();

    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_rename(Ok(()));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Move {
            source: PathTarget::at(&directory, "before"),
            destination: PathTarget::at(&directory, "after"),
        },
    )
    .unwrap()
    .await
    .unwrap();

    for (path, expected, sandbox_kind) in [
        (
            "old-directory",
            ObjectKind::Directory,
            SandboxObjectKind::Directory,
        ),
        ("old-file", ObjectKind::File, SandboxObjectKind::File),
        (
            "old-symlink",
            ObjectKind::Symlink,
            SandboxObjectKind::Symlink,
        ),
    ] {
        control.push_get_attributes(Ok(sandbox_attributes(sandbox_kind)));
        match expected {
            ObjectKind::Directory => control.push_remove_directory(Ok(())),
            ObjectKind::File | ObjectKind::Symlink => control.push_unlink_file(Ok(())),
        }
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Remove {
                target: PathTarget::at(&directory, path),
                expected,
            },
        )
        .unwrap()
        .await
        .unwrap();
    }

    assert_eq!(
        call_count(&control, "observe_allocation("),
        observations_before
    );
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn namespace_authorization_and_expected_kind_reject_before_sandbox_mutation() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let read_only = open_directory_at(
        &generation_handle,
        &control,
        81,
        AccessMode::Read,
        "read-only",
    )
    .await;
    let writable = open_directory_at(
        &generation_handle,
        &control,
        82,
        AccessMode::ReadWrite,
        "writable",
    )
    .await;

    assert_eq!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Insert {
                destination: PathTarget::at(&read_only, "child"),
                object: NewObject::Directory,
            },
        )
        .unwrap_err(),
        AccessError::ReadOnly
    );
    assert_eq!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Link {
                source: PathTarget::at(&read_only, "source"),
                destination: PathTarget::at(&writable, "destination"),
            },
        )
        .unwrap_err(),
        AccessError::ReadOnly
    );
    assert!(!has_call(&control, "create_directory("));
    assert!(!has_call(&control, "hard_link("));

    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Directory)));
    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Remove {
                target: PathTarget::at(&writable, "wrong-kind"),
                expected: ObjectKind::File,
            },
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(_))
    ));
    assert!(!has_call(&control, "unlink_file("));

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    control.push_close(Ok(()));
    close(OpenNode::Directory(read_only)).await.unwrap();
    close(OpenNode::Directory(writable)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn a_time_change_authorizes_from_a_resolution_made_under_its_namespace_coordination() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let target = PathTarget::at_root(&generation_handle, "f").unwrap();
    let times = TimeChanges {
        accessed: TimeChange::Keep,
        modified: TimeChange::Set(std::time::UNIX_EPOCH + Duration::from_secs(40)),
    };
    control.push_read_only_resolution(1, "f", false, false);
    let resolution = control.block("resolve_path_target");
    let changing = tokio::spawn(
        set_attributes(
            &generation_handle,
            Target::Path(&target, Follow::No),
            AttributeChanges::Times(times),
        )
        .unwrap(),
    );
    resolution.wait_started().await;
    // A rename puts a read-only file at f while the change waits for its first resolution.
    move_namespace_entry(
        &generation_handle,
        &control,
        PathTarget::at_root(&generation_handle, "read-only").unwrap(),
        PathTarget::at_root(&generation_handle, "f").unwrap(),
        SandboxObjectKind::File,
    )
    .await;
    // The resolution under the coordination finds the read-only file. A change that runs from
    // the first resolution would succeed with these outcomes.
    control.push_read_only_resolution(1, "f", true, true);
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_set_times(Ok(()));
    resolution.release();

    let changed = changing.await.unwrap();

    assert!(
        matches!(changed, Err(Error::Access(AccessError::NotPermitted))),
        "{changed:?}"
    );
    assert!(!has_call(&control, "set_path_times("));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn a_time_change_through_a_symlink_changes_the_object_that_its_permission_check_read() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let alias = PathTarget::at_root(&generation_handle, "alias").unwrap();
    let times = TimeChanges {
        accessed: TimeChange::Keep,
        modified: TimeChange::Set(std::time::UNIX_EPOCH + Duration::from_secs(40)),
    };
    // Both resolutions of alias find a symlink to a writable file, and the read of the kind of
    // that file finds a regular file. The open, released after the rename below, follows alias
    // to the read-only file.
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_open(Ok(SandboxHandle::scripted_read_only_file(710)));
    let opening = control.block("open");
    let changing = tokio::spawn(
        set_attributes(
            &generation_handle,
            Target::Path(&alias, Follow::Yes),
            AttributeChanges::Times(times),
        )
        .unwrap(),
    );
    opening.wait_started().await;
    // A rename puts a read-only file at the target of the symlink while the change opens it. The
    // coordination on the entry alias does not stop the rename: it edits other entries.
    move_namespace_entry(
        &generation_handle,
        &control,
        PathTarget::at_root(&generation_handle, "read-only").unwrap(),
        PathTarget::at_root(&generation_handle, "target").unwrap(),
        SandboxObjectKind::File,
    )
    .await;
    opening.release();

    let changed = changing.await.unwrap();

    assert!(
        matches!(changed, Err(Error::Access(AccessError::NotPermitted))),
        "{changed:?}"
    );
    assert!(!has_call(&control, "set_handle_times("));
    assert!(!has_call(&control, "set_path_times("));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn a_followed_time_change_opens_with_the_right_that_the_change_needs() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let alias = PathTarget::at_root(&generation_handle, "alias").unwrap();
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_open(Ok(SandboxHandle::scripted_read_only_file(711)));

    let changed = set_attributes(
        &generation_handle,
        Target::Path(&alias, Follow::Yes),
        AttributeChanges::Times(TimeChanges {
            accessed: TimeChange::Keep,
            modified: TimeChange::Set(std::time::UNIX_EPOCH + Duration::from_secs(40)),
        }),
    )
    .unwrap()
    .await;

    assert!(
        matches!(changed, Err(Error::Access(AccessError::NotPermitted))),
        "{changed:?}"
    );
    // The change runs on the descriptor that this open pins, so the open must already carry the
    // right that the change needs. A plain read open maps to GENERIC_READ on Windows, which
    // SetFileTime refuses, and no later step can widen a handle that is already open.
    let opened = control
        .calls()
        .iter()
        .filter(|call| call.starts_with("open("))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert!(
        opened[0].contains("ReadAndSetTimes"),
        "a followed time change must open for a time change: {}",
        opened[0]
    );
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn a_time_change_through_a_symlink_starts_again_when_the_open_finds_another_kind() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let alias = PathTarget::at_root(&generation_handle, "alias").unwrap();
    let times = TimeChanges {
        accessed: TimeChange::Keep,
        modified: TimeChange::Set(std::time::UNIX_EPOCH + Duration::from_secs(40)),
    };
    // The first open refuses the kind that the read gave, because the object behind alias changed
    // between the read and the open. The change starts again and finds a regular file.
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_open(Err(sandbox_error("open", std::io::ErrorKind::InvalidInput)));
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_open(Ok(SandboxHandle::scripted_file(730)));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_set_times(Ok(()));

    set_attributes(
        &generation_handle,
        Target::Path(&alias, Follow::Yes),
        AttributeChanges::Times(times),
    )
    .unwrap()
    .await
    .unwrap();

    assert_eq!(call_count(&control, "open("), 2);
    assert!(has_call(&control, "set_handle_times("));
    assert!(!filesystem_activity(&filesystem).has_terminal_failure());

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn a_time_change_through_a_symlink_stops_after_two_restarts() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let alias = PathTarget::at_root(&generation_handle, "alias").unwrap();
    let times = TimeChanges {
        accessed: TimeChange::Keep,
        modified: TimeChange::Set(std::time::UNIX_EPOCH + Duration::from_secs(40)),
    };
    // Every open refuses the kind of the read. The change starts again twice, and then the caller
    // gets the error of the open.
    (0..3).for_each(|_| {
        control.push_read_only_resolution(1, "alias", false, false);
        control.push_read_only_resolution(1, "alias", false, false);
        control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
        control.push_open(Err(sandbox_error("open", std::io::ErrorKind::InvalidInput)));
    });

    let changed = set_attributes(
        &generation_handle,
        Target::Path(&alias, Follow::Yes),
        AttributeChanges::Times(times),
    )
    .unwrap()
    .await;

    assert!(
        matches!(&changed, Err(Error::Sandbox(error))
            if error.io_kind() == Some(std::io::ErrorKind::InvalidInput)),
        "{changed:?}"
    );
    assert_eq!(call_count(&control, "open("), 3);
    assert!(!has_call(&control, "set_handle_times("));
    assert!(!filesystem_activity(&filesystem).has_terminal_failure());

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn a_time_change_through_a_symlink_returns_an_open_error_that_is_not_a_kind_mismatch() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let alias = PathTarget::at_root(&generation_handle, "alias").unwrap();
    let times = TimeChanges {
        accessed: TimeChange::Keep,
        modified: TimeChange::Set(std::time::UNIX_EPOCH + Duration::from_secs(40)),
    };
    // Only a kind mismatch starts the change again. Another error of the open goes to the caller.
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_open(Err(sandbox_error("open", std::io::ErrorKind::NotFound)));

    let changed = set_attributes(
        &generation_handle,
        Target::Path(&alias, Follow::Yes),
        AttributeChanges::Times(times),
    )
    .unwrap()
    .await;

    assert!(
        matches!(&changed, Err(Error::Sandbox(error))
            if error.io_kind() == Some(std::io::ErrorKind::NotFound)),
        "{changed:?}"
    );
    assert_eq!(call_count(&control, "open("), 1);
    assert!(!filesystem_activity(&filesystem).has_terminal_failure());

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn a_writable_open_authorizes_from_a_resolution_made_under_its_namespace_coordination() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_read_only_resolution(1, "f", false, false);
    let resolution = control.block("resolve_path_target");
    let opening = tokio::spawn(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "f").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Write,
                follow: Follow::No,
            },
        )
        .unwrap(),
    );
    resolution.wait_started().await;
    // A rename puts a read-only file at f while the open waits for its first resolution.
    move_namespace_entry(
        &generation_handle,
        &control,
        PathTarget::at_root(&generation_handle, "read-only").unwrap(),
        PathTarget::at_root(&generation_handle, "f").unwrap(),
        SandboxObjectKind::File,
    )
    .await;
    // The resolution under the coordination finds the read-only file. An open that runs from
    // the first resolution would succeed with this outcome.
    control.push_read_only_resolution(1, "f", true, true);
    control.push_open(Ok(SandboxHandle::scripted_file(700)));
    resolution.release();

    let opened = opening.await.unwrap();

    assert!(matches!(
        opened,
        Err(Error::Access(AccessError::NotPermitted))
    ));
    assert!(!has_call(&control, "open("));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn a_writable_open_through_a_symlink_refuses_the_read_only_file_that_it_opened() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    // Both resolutions of alias find a symlink to a writable file.
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_open(Ok(SandboxHandle::scripted_read_only_file(720)));
    control.push_close(Ok(()));
    let opening_gate = control.block("open");
    let opening = tokio::spawn(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "alias").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Write,
                follow: Follow::Yes,
            },
        )
        .unwrap(),
    );
    opening_gate.wait_started().await;
    // A rename puts a read-only file at the target of the symlink while the open runs. The
    // coordination on the entry alias does not stop the rename: it edits other entries. The open
    // follows alias to that file, and the scripted open reports it as read-only.
    move_namespace_entry(
        &generation_handle,
        &control,
        PathTarget::at_root(&generation_handle, "read-only").unwrap(),
        PathTarget::at_root(&generation_handle, "target").unwrap(),
        SandboxObjectKind::File,
    )
    .await;
    opening_gate.release();

    let opened = opening.await.unwrap();

    assert!(
        matches!(opened, Err(Error::Access(AccessError::NotPermitted))),
        "{:?}",
        opened.as_ref().err()
    );
    assert_eq!(call_count(&control, "close("), 1);
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn a_writable_open_through_a_symlink_that_the_sandbox_refuses_with_a_permission_error_gives_not_permitted_and_keeps_the_generation()
 {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    // Both resolutions of alias find a symlink to a writable file.
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_read_only_resolution(1, "alias", false, false);
    control.push_open(Err(sandbox_error(
        "open",
        std::io::ErrorKind::PermissionDenied,
    )));
    let opening_gate = control.block("open");
    let opening = tokio::spawn(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "alias").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Write,
                follow: Follow::Yes,
            },
        )
        .unwrap(),
    );
    opening_gate.wait_started().await;
    // A rename puts a read-only file at the target of the symlink while the open runs. The open
    // follows alias to that file. An executor that is not root gets EACCES from the kernel.
    move_namespace_entry(
        &generation_handle,
        &control,
        PathTarget::at_root(&generation_handle, "read-only").unwrap(),
        PathTarget::at_root(&generation_handle, "target").unwrap(),
        SandboxObjectKind::File,
    )
    .await;
    // The policy recheck follows alias and confirms that the replacement is a read-only file.
    control.push_get_attributes(Ok(SandboxAttributes {
        read_only: true,
        ..sandbox_attributes(SandboxObjectKind::File)
    }));
    opening_gate.release();

    let opened = opening.await.unwrap();

    assert!(
        matches!(opened, Err(Error::Access(AccessError::NotPermitted))),
        "{:?}",
        opened.as_ref().err()
    );
    let policy_probe = control
        .calls()
        .into_iter()
        .rev()
        .find(|call| call.starts_with("get_path_attributes("))
        .unwrap();
    assert!(policy_probe.contains("path: \"alias\""));
    assert!(policy_probe.contains("follow=Yes"));
    assert!(!has_call(&control, "close("));
    assert!(!filesystem_activity(&filesystem).has_terminal_failure());
    control.push_get_attributes(Err(missing("directory before the insert")));
    control.push_create_directory(Ok(()));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Insert {
            destination: PathTarget::at_root(&generation_handle, "after-refused-open").unwrap(),
            object: NewObject::Directory,
        },
    )
    .unwrap()
    .await
    .unwrap();
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn read_only_permission_bits_refuse_content_and_time_changes_and_allow_namespace_edits() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let parent = open_directory_at(
        &generation_handle,
        &control,
        120,
        AccessMode::ReadWrite,
        "parent",
    )
    .await;
    let not_permitted = |result: &Result<Opened, Error>| {
        matches!(result, Err(Error::Access(AccessError::NotPermitted)))
    };

    // Each open or time change of the target resolves it twice: once before its namespace
    // coordination, and once under it.
    control.push_read_only_resolution(700, "read-only", true, true);
    control.push_read_only_resolution(700, "read-only", true, true);
    let root_write = open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "parent/read-only").unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::Write,
            follow: Follow::No,
        },
    )
    .unwrap()
    .await;
    assert!(not_permitted(&root_write));

    control.push_read_only_resolution(700, "read-only", true, true);
    control.push_read_only_resolution(700, "read-only", true, true);
    let parent_truncate = open(
        &generation_handle,
        PathTarget::at(&parent, "read-only"),
        OpenOptions::File {
            access: AccessMode::Write,
            disposition: FileDisposition::TruncateExisting,
            follow: Follow::Yes,
        },
    )
    .unwrap()
    .await;
    assert!(not_permitted(&parent_truncate));

    control.push_read_only_resolution(700, "alias", false, true);
    control.push_read_only_resolution(700, "alias", false, true);
    let alias_write = open(
        &generation_handle,
        PathTarget::at(&parent, "alias"),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::Write,
            follow: Follow::Yes,
        },
    )
    .unwrap()
    .await;
    assert!(not_permitted(&alias_write));

    control.push_read_only_resolution(700, "read-only", true, true);
    control.push_read_only_resolution(700, "read-only", true, true);
    let path_times = set_attributes(
        &generation_handle,
        Target::Path(&PathTarget::at(&parent, "read-only"), Follow::Yes),
        AttributeChanges::Times(TimeChanges {
            accessed: TimeChange::Now,
            modified: TimeChange::Keep,
        }),
    )
    .unwrap()
    .await;
    assert!(matches!(
        path_times,
        Err(Error::Access(AccessError::NotPermitted))
    ));
    assert_eq!(call_count(&control, "open("), 1);
    assert!(!has_call(&control, "set_times("));

    control.push_read_only_resolution(700, "read-only", true, true);
    control.push_read_only_resolution(700, "hard-link", false, false);
    control.push_get_attributes(Err(missing("inspect hard link destination")));
    control.push_hard_link(Ok(()));
    control.push_observe_allocation(Ok(allocation(0, 0)));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Link {
            source: PathTarget::at(&parent, "read-only"),
            destination: PathTarget::at(&parent, "hard-link"),
        },
    )
    .unwrap()
    .await
    .unwrap();

    control.push_read_only_resolution(700, "read-only", true, true);
    control.push_read_only_resolution(700, "renamed", false, false);
    control.push_read_only_resolution(700, "read-only", true, true);
    control.push_read_only_resolution(700, "renamed", false, false);
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_rename(Ok(()));
    control.push_observe_allocation(Ok(allocation(0, 0)));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Move {
            source: PathTarget::at(&parent, "read-only"),
            destination: PathTarget::at(&parent, "renamed"),
        },
    )
    .unwrap()
    .await
    .unwrap();

    control.push_read_only_resolution(700, "renamed", true, true);
    control.push_read_only_resolution(700, "renamed", true, true);
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_unlink_file(Ok(()));
    control.push_observe_allocation(Ok(allocation(0, 0)));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Remove {
            target: PathTarget::at(&parent, "renamed"),
            expected: ObjectKind::File,
        },
    )
    .unwrap()
    .await
    .unwrap();

    assert_eq!(call_count(&control, "hard_link("), 1);
    assert_eq!(call_count(&control, "rename("), 1);
    assert_eq!(call_count(&control, "unlink_file("), 1);
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(parent)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn wrong_generation_namespace_paths_reject_without_sandbox_work_or_invalidation() {
    let (first, first_control, first_window) = metered_resident().await;
    let (second, second_control, second_window) = metered_resident().await;
    let first_generation_handle = resident_generation_handle(&first);
    let second_generation_handle = resident_generation_handle(&second);
    let foreign = PathTarget::at_root(&second_generation_handle, "foreign").unwrap();

    assert_eq!(
        edit_namespace(
            &first_generation_handle,
            NamespaceEdit::Link {
                source: PathTarget::at_root(&first_generation_handle, "source").unwrap(),
                destination: foreign,
            },
        )
        .unwrap_err(),
        AccessError::WrongGeneration
    );
    assert!(!has_call(&first_control, "hard_link("));
    assert!(!has_call(&second_control, "hard_link("));
    let admitted = open(
        &first_generation_handle,
        PathTarget::at_root(&first_generation_handle, "still-valid").unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::Read,
            follow: Follow::Yes,
        },
    )
    .expect("cross-generation link invalidated the source generation");
    drop(admitted);

    close_window(first_window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    close_window(second_window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    first_control.push_delete_and_verify(Ok(()));
    second_control.push_delete_and_verify(Ok(()));
    delete(seal(first)).await.unwrap();
    delete(seal(second)).await.unwrap();
}

#[test]
async fn namespace_resolution_errors_precede_mutation_and_preserve_terminal_classification() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_path_resolution_error(missing("resolve missing parent"));
    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Insert {
                destination: PathTarget::at_root(&generation_handle, "missing/child").unwrap(),
                object: NewObject::Directory,
            },
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(_))
    ));
    assert!(!has_call(&control, "create_directory("));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();

    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_path_resolution_error(sandbox_error(
        "resolve corrupt parent",
        std::io::ErrorKind::InvalidData,
    ));
    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Remove {
                target: PathTarget::at_root(&generation_handle, "target").unwrap(),
                expected: ObjectKind::File,
            },
        )
        .unwrap()
        .await,
        Err(Error::RuntimeInvalidated)
    ));
    assert!(!has_call(&control, "unlink_file("));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn namespace_coordination_uses_semantic_name_sets_and_keeps_unrelated_names_concurrent() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory_at(
        &generation_handle,
        &control,
        83,
        AccessMode::ReadWrite,
        "root",
    )
    .await;

    control.push_get_attributes(Err(missing("exact insert before")));
    control.push_create_directory(Ok(()));
    let exact_gate = control.block("create_directory");
    let exact_first = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Insert {
                destination: PathTarget::at(&directory, "same"),
                object: NewObject::Directory,
            },
        )
        .unwrap(),
    );
    exact_gate.wait_started().await;
    let attributes_before = control
        .calls()
        .iter()
        .filter(|call| call.starts_with("get_path_attributes("))
        .count();
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Directory)));
    control.push_remove_directory(Ok(()));
    let exact_second = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Remove {
                target: PathTarget::at(&directory, "./same"),
                expected: ObjectKind::Directory,
            },
        )
        .unwrap(),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("get_path_attributes("))
            .count(),
        attributes_before
    );
    exact_gate.release();
    exact_first.await.unwrap().unwrap();
    exact_second.await.unwrap().unwrap();

    control.push_get_attributes(Err(missing("two-path link destination before")));
    control.push_hard_link(Ok(()));
    let two_path_gate = control.block("hard_link");
    let two_path_first = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Link {
                source: PathTarget::at(&directory, "left"),
                destination: PathTarget::at(&directory, "shared"),
            },
        )
        .unwrap(),
    );
    two_path_gate.wait_started().await;
    let before_move_observation = control
        .calls()
        .iter()
        .filter(|call| call.starts_with("get_path_attributes("))
        .count();
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_rename(Ok(()));
    let two_path_second = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Move {
                source: PathTarget::at(&directory, "right"),
                destination: PathTarget::at(&directory, "folder/../shared"),
            },
        )
        .unwrap(),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("get_path_attributes("))
            .count(),
        before_move_observation
    );
    two_path_gate.release();
    two_path_first.await.unwrap().unwrap();
    two_path_second.await.unwrap().unwrap();

    control.push_get_attributes(Err(missing("unrelated-a before")));
    control.push_get_attributes(Err(missing("unrelated-b before")));
    control.push_create_directory(Ok(()));
    control.push_create_directory(Ok(()));
    let unrelated_gate = control.block("create_directory");
    let unrelated_first = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Insert {
                destination: PathTarget::at(&directory, "unrelated-a"),
                object: NewObject::Directory,
            },
        )
        .unwrap(),
    );
    unrelated_gate.wait_started().await;
    let unrelated_second = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Insert {
                destination: PathTarget::at(&directory, "unrelated-b"),
                object: NewObject::Directory,
            },
        )
        .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(1), unrelated_second)
        .await
        .expect("unrelated namespace edit was serialized")
        .unwrap()
        .unwrap();
    assert!(!unrelated_first.is_finished());
    unrelated_gate.release();
    unrelated_first.await.unwrap().unwrap();

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn ambiguous_remove_retry_excludes_a_conflicting_file_recreation() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory_at(
        &generation_handle,
        &control,
        100,
        AccessMode::ReadWrite,
        "root",
    )
    .await;

    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_unlink_file(Err(sandbox_error(
        "ambiguous unlink",
        std::io::ErrorKind::Other,
    )));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_unlink_file(Ok(()));
    let first_unlink = control.block("unlink_file");
    let removing = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Remove {
                target: PathTarget::at(&directory, "same"),
                expected: ObjectKind::File,
            },
        )
        .unwrap(),
    );
    first_unlink.wait_started().await;

    let postcondition = control.block("get_path_attributes");
    let retry = control.block("unlink_file");
    first_unlink.release();
    postcondition.wait_started().await;
    let opens_before = control
        .calls()
        .iter()
        .filter(|call| call.starts_with("open("))
        .count();
    control.push_open(Ok(SandboxHandle::scripted_file(101)));
    let recreating = tokio::spawn(
        open(
            &generation_handle,
            PathTarget::at(&directory, "same"),
            OpenOptions::File {
                access: AccessMode::ReadWrite,
                disposition: FileDisposition::CreateOrTruncate,
                follow: Follow::Yes,
            },
        )
        .unwrap(),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("open("))
            .count(),
        opens_before
    );

    postcondition.release();
    retry.wait_started().await;
    assert!(!recreating.is_finished());
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("open("))
            .count(),
        opens_before
    );
    retry.release();
    removing.await.unwrap().unwrap();
    let recreated = recreating.await.unwrap().unwrap();

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(recreated.node).await.unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn rename_evidence_excludes_a_conflicting_file_recreation() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory_at(
        &generation_handle,
        &control,
        102,
        AccessMode::ReadWrite,
        "root",
    )
    .await;

    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Symlink)));
    control.push_rename(Err(sandbox_error(
        "ambiguous rename",
        std::io::ErrorKind::Other,
    )));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Symlink)));
    control.push_get_attributes(Err(missing("rename destination remains absent")));
    control.push_rename(Ok(()));
    let first_rename = control.block("rename");
    let moving = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Move {
                source: PathTarget::at(&directory, "source"),
                destination: PathTarget::at(&directory, "destination"),
            },
        )
        .unwrap(),
    );
    first_rename.wait_started().await;

    let postcondition = control.block("get_path_attributes");
    let retry = control.block("rename");
    first_rename.release();
    postcondition.wait_started().await;
    let opens_before = control
        .calls()
        .iter()
        .filter(|call| call.starts_with("open("))
        .count();
    control.push_open(Ok(SandboxHandle::scripted_file(103)));
    let recreating = tokio::spawn(
        open(
            &generation_handle,
            PathTarget::at(&directory, "destination"),
            OpenOptions::File {
                access: AccessMode::ReadWrite,
                disposition: FileDisposition::CreateIfMissing,
                follow: Follow::Yes,
            },
        )
        .unwrap(),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("open("))
            .count(),
        opens_before
    );

    postcondition.release();
    retry.wait_started().await;
    assert!(!recreating.is_finished());
    retry.release();
    moving.await.unwrap().unwrap();
    let recreated = recreating.await.unwrap().unwrap();

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(recreated.node).await.unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn file_creation_open_blocks_only_conflicting_namespace_edits() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory_at(
        &generation_handle,
        &control,
        104,
        AccessMode::ReadWrite,
        "root",
    )
    .await;

    control.push_open(Ok(SandboxHandle::scripted_file(105)));
    let open_gate = control.block("open");
    let opening = tokio::spawn(
        open(
            &generation_handle,
            PathTarget::at(&directory, "same"),
            OpenOptions::File {
                access: AccessMode::ReadWrite,
                disposition: FileDisposition::CreateExclusive,
                follow: Follow::No,
            },
        )
        .unwrap(),
    );
    open_gate.wait_started().await;

    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_unlink_file(Ok(()));
    tokio::time::timeout(
        Duration::from_secs(1),
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Remove {
                target: PathTarget::at(&directory, "other"),
                expected: ObjectKind::File,
            },
        )
        .unwrap(),
    )
    .await
    .expect("unrelated namespace edit was serialized")
    .unwrap();
    assert!(!opening.is_finished());

    let observations_before = control
        .calls()
        .iter()
        .filter(|call| call.starts_with("get_path_attributes("))
        .count();
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_unlink_file(Ok(()));
    let conflicting = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Remove {
                target: PathTarget::at(&directory, "same"),
                expected: ObjectKind::File,
            },
        )
        .unwrap(),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("get_path_attributes("))
            .count(),
        observations_before
    );

    open_gate.release();
    let opened = opening.await.unwrap().unwrap();
    conflicting.await.unwrap().unwrap();

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(opened.node).await.unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn existing_file_open_does_not_block_a_namespace_edit() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory_at(
        &generation_handle,
        &control,
        113,
        AccessMode::ReadWrite,
        "root",
    )
    .await;

    control.push_open(Ok(SandboxHandle::scripted_file(114)));
    let open_gate = control.block("open");
    let opening = tokio::spawn(
        open(
            &generation_handle,
            PathTarget::at(&directory, "same"),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            },
        )
        .unwrap(),
    );
    open_gate.wait_started().await;

    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_unlink_file(Ok(()));
    tokio::time::timeout(
        Duration::from_secs(1),
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Remove {
                target: PathTarget::at(&directory, "same"),
                expected: ObjectKind::File,
            },
        )
        .unwrap(),
    )
    .await
    .expect("existing file open serialized a namespace edit")
    .unwrap();
    assert!(!opening.is_finished());

    open_gate.release();
    let opened = opening.await.unwrap().unwrap();
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(opened.node).await.unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
fn every_file_disposition_is_a_namespace_edit_while_existing_files_are_not() {
    for disposition in [
        FileDisposition::CreateIfMissing,
        FileDisposition::CreateExclusive,
        FileDisposition::TruncateExisting,
        FileDisposition::CreateOrTruncate,
    ] {
        assert_eq!(
            open_namespace_coordination(OpenOptions::File {
                access: AccessMode::ReadWrite,
                disposition,
                follow: Follow::Yes,
            }),
            Some(NamespaceCoordinationKind::Edit)
        );
    }
    assert_eq!(
        open_namespace_coordination(OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::Read,
            follow: Follow::Yes,
        }),
        None
    );
}

#[test]
#[timeout("10s")]
async fn direct_and_alias_descriptors_use_the_same_directory_identity() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let direct =
        open_directory_with_identity(&generation_handle, &control, 90, 700, "direct").await;
    let alias = open_directory_with_identity(&generation_handle, &control, 91, 700, "alias").await;

    assert_insert_coordination(
        &generation_handle,
        &control,
        PathTarget::at(&direct, "same"),
        PathTarget::at(&alias, "same"),
        true,
    )
    .await;

    let reused =
        open_directory_with_identity(&generation_handle, &control, 92, 701, "direct").await;
    assert_insert_coordination(
        &generation_handle,
        &control,
        PathTarget::at(&direct, "independent"),
        PathTarget::at(&reused, "independent"),
        false,
    )
    .await;

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    for directory in [direct, alias, reused] {
        control.push_close(Ok(()));
        close(OpenNode::Directory(directory)).await.unwrap();
    }
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn target_move_and_remove_conflict_with_descendant_edits_through_aliases() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let direct =
        open_directory_with_identity(&generation_handle, &control, 93, 710, "direct").await;
    let alias = open_directory_with_identity(&generation_handle, &control, 94, 710, "alias").await;

    control.push_path_resolution(1, "source", None);
    control.push_path_resolution(1, "destination", None);
    control.push_path_resolution(1, "source", Some(710));
    control.push_path_resolution(1, "destination", None);
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Directory)));
    control.push_rename(Ok(()));
    let rename_gate = control.block("rename");
    let moving = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Move {
                source: PathTarget::at_root(&generation_handle, "source").unwrap(),
                destination: PathTarget::at_root(&generation_handle, "destination").unwrap(),
            },
        )
        .unwrap(),
    );
    rename_gate.wait_started().await;

    control.push_get_attributes(Err(missing("aliased child remains absent")));
    control.push_create_directory(Ok(()));
    let descendant = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Insert {
                destination: PathTarget::at(&alias, "child"),
                object: NewObject::Directory,
            },
        )
        .unwrap(),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!descendant.is_finished());
    rename_gate.release();
    moving.await.unwrap().unwrap();
    descendant.await.unwrap().unwrap();

    control.push_path_resolution(1, "target", None);
    control.push_path_resolution(1, "target", Some(710));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Directory)));
    control.push_remove_directory(Ok(()));
    let remove_gate = control.block("remove_directory");
    let removing = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Remove {
                target: PathTarget::at_root(&generation_handle, "target").unwrap(),
                expected: ObjectKind::Directory,
            },
        )
        .unwrap(),
    );
    remove_gate.wait_started().await;

    control.push_get_attributes(Err(missing("direct child remains absent")));
    control.push_create_directory(Ok(()));
    let descendant = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Insert {
                destination: PathTarget::at(&direct, "other-child"),
                object: NewObject::Directory,
            },
        )
        .unwrap(),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!descendant.is_finished());
    remove_gate.release();
    removing.await.unwrap().unwrap();
    descendant.await.unwrap().unwrap();

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    for directory in [direct, alias] {
        control.push_close(Ok(()));
        close(OpenNode::Directory(directory)).await.unwrap();
    }
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn directory_key_extension_prevents_write_skew_without_deadlock() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let generation = generation_handle.generation.upgrade().unwrap();
    control.push_path_resolution(1, "entry", Some(900));
    control.push_path_resolution(900, "child", None);
    let entry = resolve_path_target(&generation, SandboxPath::at_root("entry"))
        .await
        .unwrap();
    let child = resolve_path_target(&generation, SandboxPath::at_root("child"))
        .await
        .unwrap();
    let mut entry_lease = generation
        .namespace
        .coordinate(
            NamespaceCoordinationKind::Edit,
            vec![entry.name_comparison_key()],
        )
        .await;
    let mut child_lease = generation
        .namespace
        .coordinate(
            NamespaceCoordinationKind::Edit,
            vec![child.name_comparison_key()],
        )
        .await;

    assert!(entry_lease.extend(vec![entry.target_directory_id().unwrap()]));
    assert!(!child_lease.extend(Vec::new()));
    drop(child_lease);
    drop(entry_lease);

    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn sandbox_equivalent_names_share_one_coordination_key() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory_at(
        &generation_handle,
        &control,
        95,
        AccessMode::ReadWrite,
        "root",
    )
    .await;
    control.push_path_resolution(800, "sandbox-equivalent", None);
    control.push_path_resolution(800, "sandbox-equivalent", None);
    assert_insert_coordination(
        &generation_handle,
        &control,
        PathTarget::at(&directory, "CaseName"),
        PathTarget::at(&directory, "casename"),
        true,
    )
    .await;

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn conservative_sandbox_names_serialize_only_within_their_parent() {
    let coordinator = Arc::new(NamespaceCoordinator::new());
    let held = coordinator
        .coordinate(
            NamespaceCoordinationKind::Edit,
            vec![SandboxNameComparisonKey::scripted_conservative(1, "first")],
        )
        .await;

    assert!(
        tokio::time::timeout(
            Duration::from_millis(20),
            coordinator.coordinate(
                NamespaceCoordinationKind::Edit,
                vec![SandboxNameComparisonKey::scripted_conservative(1, "second",)],
            ),
        )
        .await
        .is_err()
    );
    let other_parent = tokio::time::timeout(
        Duration::from_millis(20),
        coordinator.coordinate(
            NamespaceCoordinationKind::Edit,
            vec![SandboxNameComparisonKey::scripted_conservative(2, "second")],
        ),
    )
    .await
    .expect("different parent identities must remain independent");

    drop(other_parent);
    drop(held);
    tokio::time::timeout(
        Duration::from_millis(20),
        coordinator.coordinate(
            NamespaceCoordinationKind::Edit,
            vec![SandboxNameComparisonKey::scripted_conservative(1, "second")],
        ),
    )
    .await
    .expect("sibling must proceed after the conflicting lease is dropped");
}

#[test]
#[timeout("10s")]
async fn apfs_conservative_coordination_covers_both_edit_observation_orders() {
    let coordinator = Arc::new(NamespaceCoordinator::new());
    let composed = SandboxNameComparisonKey::scripted_conservative(1, "caf\u{00e9}.txt");
    let decomposed = SandboxNameComparisonKey::scripted_conservative(1, "cafe\u{0301}.txt");
    let first_observe = coordinator
        .coordinate(NamespaceCoordinationKind::Observe, vec![composed.clone()])
        .await;
    let mut alias_observe = std::pin::pin!(
        coordinator.coordinate(NamespaceCoordinationKind::Observe, vec![decomposed.clone()]),
    );
    let second_observe = match futures::poll!(alias_observe.as_mut()) {
        std::task::Poll::Ready(lease) => lease,
        std::task::Poll::Pending => panic!("equivalent observations must remain concurrent"),
    };
    let mut blocked_edit =
        Box::pin(coordinator.coordinate(NamespaceCoordinationKind::Edit, vec![decomposed]));
    assert!(futures::poll!(blocked_edit.as_mut()).is_pending());
    drop(first_observe);
    assert!(futures::poll!(blocked_edit.as_mut()).is_pending());
    drop(second_observe);
    let held_edit = blocked_edit.await;

    let mut blocked_observe =
        Box::pin(coordinator.coordinate(NamespaceCoordinationKind::Observe, vec![composed]));
    assert!(futures::poll!(blocked_observe.as_mut()).is_pending());
    let mut other_parent_edit = std::pin::pin!(coordinator.coordinate(
        NamespaceCoordinationKind::Edit,
        vec![SandboxNameComparisonKey::scripted_conservative(
            2,
            "cafe\u{0301}.txt",
        )],
    ));
    let other_parent = match futures::poll!(other_parent_edit.as_mut()) {
        std::task::Poll::Ready(lease) => lease,
        std::task::Poll::Pending => panic!("different parent identities must remain independent"),
    };
    drop(held_edit);
    let resumed_observe = blocked_observe.await;
    drop(resumed_observe);
    drop(other_parent);
}

#[test]
#[timeout("10s")]
async fn symlink_alias_descriptors_preserve_object_identity_across_entry_move() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let moved = open_directory_at(
        &generation_handle,
        &control,
        106,
        AccessMode::ReadWrite,
        "source-alias",
    )
    .await;
    let moved_descendant = open_directory_target(
        &generation_handle,
        &control,
        107,
        AccessMode::ReadWrite,
        PathTarget::at(&moved, "nested"),
    )
    .await;
    let displaced = open_directory_at(
        &generation_handle,
        &control,
        108,
        AccessMode::ReadWrite,
        "destination-alias",
    )
    .await;
    let displaced_descendant = open_directory_target(
        &generation_handle,
        &control,
        109,
        AccessMode::ReadWrite,
        PathTarget::at(&displaced, "nested"),
    )
    .await;

    move_namespace_entry(
        &generation_handle,
        &control,
        PathTarget::at_root(&generation_handle, "source-alias").unwrap(),
        PathTarget::at_root(&generation_handle, "destination-alias").unwrap(),
        SandboxObjectKind::Symlink,
    )
    .await;

    let current = open_directory_at(
        &generation_handle,
        &control,
        106,
        AccessMode::ReadWrite,
        "destination-alias",
    )
    .await;
    let current_descendant = open_directory_target(
        &generation_handle,
        &control,
        107,
        AccessMode::ReadWrite,
        PathTarget::at(&current, "nested"),
    )
    .await;
    assert_insert_coordination(
        &generation_handle,
        &control,
        PathTarget::at(&moved, "same"),
        PathTarget::at(&current, "same"),
        true,
    )
    .await;
    assert_insert_coordination(
        &generation_handle,
        &control,
        PathTarget::at(&moved_descendant, "same"),
        PathTarget::at(&current_descendant, "same"),
        true,
    )
    .await;
    assert_insert_coordination(
        &generation_handle,
        &control,
        PathTarget::at(&displaced, "independent"),
        PathTarget::at(&current, "independent"),
        false,
    )
    .await;
    assert_insert_coordination(
        &generation_handle,
        &control,
        PathTarget::at(&displaced_descendant, "independent"),
        PathTarget::at(&current_descendant, "independent"),
        false,
    )
    .await;

    let reused_source = open_directory_at(
        &generation_handle,
        &control,
        112,
        AccessMode::ReadWrite,
        "source-alias",
    )
    .await;
    assert_insert_coordination(
        &generation_handle,
        &control,
        PathTarget::at(&moved, "reused"),
        PathTarget::at(&reused_source, "reused"),
        false,
    )
    .await;

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    for directory in [
        moved,
        moved_descendant,
        displaced,
        displaced_descendant,
        current,
        current_descendant,
        reused_source,
    ] {
        control.push_close(Ok(()));
        close(OpenNode::Directory(directory)).await.unwrap();
    }
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("10s")]
async fn directory_open_registers_before_a_conflicting_move_can_publish() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_open(Ok(SandboxHandle::scripted_directory(98)));
    let open_gate = control.block("open");
    let opening = tokio::spawn(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "old").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::Directory,
                access: AccessMode::ReadWrite,
                follow: Follow::Yes,
            },
        )
        .unwrap(),
    );
    open_gate.wait_started().await;

    let observations_before = control
        .calls()
        .iter()
        .filter(|call| call.starts_with("get_path_attributes("))
        .count();
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Directory)));
    control.push_rename(Ok(()));
    let moving = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Move {
                source: PathTarget::at_root(&generation_handle, "old").unwrap(),
                destination: PathTarget::at_root(&generation_handle, "new").unwrap(),
            },
        )
        .unwrap(),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("get_path_attributes("))
            .count(),
        observations_before
    );

    open_gate.release();
    let opened = opening.await.unwrap().unwrap();
    moving.await.unwrap().unwrap();
    let raced = match opened.node {
        OpenNode::Directory(directory) => directory,
        OpenNode::File(_) => panic!("scripted open returned a file"),
    };
    let current = open_directory_at(
        &generation_handle,
        &control,
        98,
        AccessMode::ReadWrite,
        "new",
    )
    .await;
    assert_insert_coordination(
        &generation_handle,
        &control,
        PathTarget::at(&raced, "same"),
        PathTarget::at(&current, "same"),
        true,
    )
    .await;

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    for directory in [raced, current] {
        control.push_close(Ok(()));
        close(OpenNode::Directory(directory)).await.unwrap();
    }
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn namespace_postconditions_retry_only_no_effect_and_accept_desired_state() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory_at(
        &generation_handle,
        &control,
        84,
        AccessMode::ReadWrite,
        "root",
    )
    .await;

    control.push_create_directory(Err(sandbox_error(
        "create directory",
        std::io::ErrorKind::WouldBlock,
    )));
    control.push_get_attributes(Err(missing("directory remains absent")));
    control.push_create_directory(Ok(()));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Insert {
            destination: PathTarget::at(&directory, "retry-directory"),
            object: NewObject::Directory,
        },
    )
    .unwrap()
    .await
    .unwrap();

    control.push_hard_link(Err(sandbox_error("hard link", std::io::ErrorKind::Other)));
    control.push_get_attributes(Err(missing("hard-link destination remains absent")));
    control.push_get_attributes(Err(missing("hard-link destination remains absent")));
    control.push_hard_link(Ok(()));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Link {
            source: PathTarget::at(&directory, "source"),
            destination: PathTarget::at(&directory, "retry-link"),
        },
    )
    .unwrap()
    .await
    .unwrap();

    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_rename(Err(sandbox_error("rename", std::io::ErrorKind::Other)));
    control.push_get_attributes(Err(missing("rename source absent")));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Move {
            source: PathTarget::at(&directory, "move-source"),
            destination: PathTarget::at(&directory, "move-destination"),
        },
    )
    .unwrap()
    .await
    .unwrap();

    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_unlink_file(Err(sandbox_error("unlink", std::io::ErrorKind::Other)));
    control.push_get_attributes(Err(missing("removed path absent")));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Remove {
            target: PathTarget::at(&directory, "removed"),
            expected: ObjectKind::File,
        },
    )
    .unwrap()
    .await
    .unwrap();

    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("create_directory("))
            .count(),
        2
    );
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("hard_link("))
            .count(),
        2
    );
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("rename("))
            .count(),
        1
    );
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("unlink_file("))
            .count(),
        1
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn remove_unknown_kind_change_invalidates_without_retry() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory_at(
        &generation_handle,
        &control,
        85,
        AccessMode::ReadWrite,
        "root",
    )
    .await;
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_unlink_file(Err(sandbox_error("unlink", std::io::ErrorKind::Other)));
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::Symlink)));

    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Remove {
                target: PathTarget::at(&directory, "changed"),
                expected: ObjectKind::File,
            },
        )
        .unwrap()
        .await,
        Err(Error::RuntimeInvalidated)
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("unlink_file("))
            .count(),
        1
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn namespace_quota_precedes_pressure_and_proven_no_effect_can_recover_capacity() {
    let quota_recovery = ScriptedWriteRecovery::new([FilesystemWriteRecoveryOutcome::Recovered]);
    let (filesystem, control, window) = authoritative_metered_resident_with_recovery(
        ResolvedStorageLimits::Finite(limits(100, 10)),
        allocation(100, 1),
        Some(quota_recovery.handle()),
    )
    .await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory_at(
        &generation_handle,
        &control,
        86,
        AccessMode::ReadWrite,
        "root",
    )
    .await;
    control.push_create_directory(Err(sandbox_error(
        "create directory",
        std::io::ErrorKind::StorageFull,
    )));
    control.push_get_attributes(Err(missing("directory remains absent")));
    control.push_observe_allocation(Ok(allocation(100, 1)));
    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Insert {
                destination: PathTarget::at(&directory, "quota"),
                object: NewObject::Directory,
            },
        )
        .unwrap()
        .await,
        Err(Error::AgentQuota(_))
    ));
    assert_eq!(quota_recovery.calls(), 0);
    control.push_observe_allocation(Ok(allocation(100, 1)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();

    let recovery = ScriptedWriteRecovery::new([FilesystemWriteRecoveryOutcome::Recovered]);
    let (filesystem, control, window) = authoritative_metered_resident_with_recovery(
        ResolvedStorageLimits::Finite(limits(100, 10)),
        allocation(80, 1),
        Some(recovery.handle()),
    )
    .await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory_at(
        &generation_handle,
        &control,
        87,
        AccessMode::ReadWrite,
        "root",
    )
    .await;
    control.push_create_directory(Err(sandbox_error(
        "create directory",
        std::io::ErrorKind::StorageFull,
    )));
    control.push_get_attributes(Err(missing("directory remains absent")));
    control.push_observe_allocation(Ok(allocation(80, 1)));
    control.push_create_directory(Ok(()));
    control.push_observe_allocation(Ok(allocation(81, 2)));
    edit_namespace(
        &generation_handle,
        NamespaceEdit::Insert {
            destination: PathTarget::at(&directory, "pressure"),
            object: NewObject::Directory,
        },
    )
    .unwrap()
    .await
    .unwrap();
    assert_eq!(recovery.calls(), 1);
    control.push_observe_allocation(Ok(allocation(81, 2)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn sandbox_cross_device_link_is_proven_no_effect_without_recovery_or_observation() {
    let recovery = ScriptedWriteRecovery::new([FilesystemWriteRecoveryOutcome::Recovered]);
    let (filesystem, control, window) = authoritative_metered_resident_with_recovery(
        ResolvedStorageLimits::Finite(limits(100, 10)),
        allocation(80, 1),
        Some(recovery.handle()),
    )
    .await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_hard_link(Err(sandbox_error(
        "hard link",
        std::io::ErrorKind::CrossesDevices,
    )));
    control.push_get_attributes(Err(missing("destination remains absent")));
    let observations_before = control
        .calls()
        .iter()
        .filter(|call| call.starts_with("observe_allocation("))
        .count();

    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Link {
                source: PathTarget::at_root(&generation_handle, "source").unwrap(),
                destination: PathTarget::at_root(&generation_handle, "destination").unwrap(),
            },
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(_))
    ));
    assert_eq!(recovery.calls(), 0);
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("observe_allocation("))
            .count(),
        observations_before
    );

    control.push_observe_allocation(Ok(allocation(80, 1)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn successful_namespace_edit_does_not_consume_a_queued_observation_failure() {
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(90, 1)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory_at(
        &generation_handle,
        &control,
        88,
        AccessMode::ReadWrite,
        "root",
    )
    .await;
    control.push_get_attributes(Err(missing("created path before")));
    control.push_create_directory(Ok(()));
    let observations_before = call_count(&control, "observe_allocation(");
    control.push_observe_allocation(Err(sandbox_error(
        "observe namespace allocation",
        std::io::ErrorKind::Other,
    )));

    edit_namespace(
        &generation_handle,
        NamespaceEdit::Insert {
            destination: PathTarget::at(&directory, "created"),
            object: NewObject::Directory,
        },
    )
    .unwrap()
    .await
    .unwrap();
    assert_eq!(
        call_count(&control, "observe_allocation("),
        observations_before
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn dropped_namespace_observer_keeps_sandbox_work_without_billing_close_coupling() {
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(91, 1)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let directory = open_directory_at(
        &generation_handle,
        &control,
        89,
        AccessMode::ReadWrite,
        "root",
    )
    .await;
    control.push_get_attributes(Err(missing("created path before")));
    control.push_create_directory(Ok(()));
    let observations_before = call_count(&control, "observe_allocation(");
    let gate = control.block("create_directory");
    let observer = tokio::spawn(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Insert {
                destination: PathTarget::at(&directory, "created"),
                object: NewObject::Directory,
            },
        )
        .unwrap(),
    );
    gate.wait_started().await;
    observer.abort();

    let window_close = tokio::spawn(close_window(
        window,
        Instant::now() + Duration::from_secs(1),
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(window_close.is_finished());
    assert_eq!(
        call_count(&control, "observe_allocation("),
        observations_before
    );

    window_close.await.unwrap().unwrap();
    gate.release();
    gate.wait_completed().await;
    assert_eq!(
        call_count(&control, "observe_allocation("),
        observations_before
    );
    control.push_close(Ok(()));
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn unknown_flush_effect_invalidates_without_retry() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 26).await);
    control.push_flush(Err(sandbox_error("flush", std::io::ErrorKind::Other)));

    assert!(matches!(
        flush(&generation_handle, &node, FlushLevel::DataAndMetadata)
            .unwrap()
            .await,
        Err(Error::RuntimeInvalidated)
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("flush("))
            .count(),
        1
    );

    control.push_close(Ok(()));
    close(node).await.unwrap();
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn unknown_close_effect_invalidates_and_still_drains_deletion() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 27).await);
    control.push_close(Err(sandbox_error("close", std::io::ErrorKind::Other)));

    assert!(matches!(close(node).await, Err(Error::RuntimeInvalidated)));
    assert!(matches!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "after-close-failure").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            },
        ),
        Err(AccessError::Revoked)
    ));

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn idle_in_limit_update_retains_resident_without_resource_window() {
    let (filesystem, control, _) = resident(Ok(allocation(10, 1))).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let finite = limits(100, 10);
    control.push_install_limits(Ok(InstalledLimits {
        limits: finite,
        allocation: allocation(10, 1),
    }));
    let filesystem = match set_limits(filesystem, ResolvedStorageLimits::Finite(finite))
        .await
        .unwrap()
    {
        LimitTransition::Resident(filesystem) => filesystem,
        LimitTransition::MustUnload(_) => panic!("limits unexpectedly required unload"),
    };
    let admitted = open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "after-idle-limit-update").unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::Read,
            follow: Follow::Yes,
        },
    )
    .expect("in-limit idle update replaced or revoked the resident generation");
    drop(admitted);
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn idle_downgrade_over_usage_requires_unload_without_resource_window() {
    let (filesystem, control, _) = resident(Ok(allocation(10, 1))).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let lower = limits(5, 1);
    control.push_install_limits(Ok(InstalledLimits {
        limits: lower,
        allocation: allocation(10, 1),
    }));
    let filesystem = match set_limits(filesystem, ResolvedStorageLimits::Finite(lower))
        .await
        .unwrap()
    {
        LimitTransition::MustUnload(filesystem) => filesystem,
        LimitTransition::Resident(_) => panic!("over-limit allocation remained resident"),
    };
    assert!(matches!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "after-over-limit-idle-update").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            },
        ),
        Err(AccessError::Revoked)
    ));
    control.push_delete_and_verify(Ok(()));
    delete(filesystem).await.unwrap();
}

#[test]
async fn finite_limits_fail_on_unmanaged_production_storage_and_cleanup() {
    let parent = tempfile::tempdir().unwrap();
    let profile = FilesystemStorageConfig {
        mode: FilesystemStorageMode::Directory {
            root: parent.path().into(),
        },
        ..FilesystemStorageConfig::default()
    };
    let id = agent_id();
    let root = parent
        .path()
        .join(id.environment_id.to_string())
        .join(format!("{:08x}", id.agent_id.type_tag()))
        .join(agent_path_segment(&id.agent_id));

    let provisioning = sandbox_provisioning(&profile).unwrap();
    assert!(
        create_fresh(
            provisioning,
            scratch_directory().await,
            id,
            ResolvedStorageLimits::Finite(limits(1024, 16))
        )
        .await
        .is_err()
    );
    assert!(!root.exists());
}

#[test]
async fn shared_provisioning_creates_distinct_typed_filesystems_with_independent_deletion() {
    let parent = tempfile::tempdir().unwrap();
    let profile = FilesystemStorageConfig {
        mode: FilesystemStorageMode::Directory {
            root: parent.path().into(),
        },
        ..FilesystemStorageConfig::default()
    };
    let provisioning = sandbox_provisioning(&profile).unwrap();
    let first_id = agent_id();
    let second_id = agent_id();
    let first_root = parent
        .path()
        .join(first_id.environment_id.to_string())
        .join(format!("{:08x}", first_id.agent_id.type_tag()))
        .join(agent_path_segment(&first_id.agent_id));
    let second_root = parent
        .path()
        .join(second_id.environment_id.to_string())
        .join(format!("{:08x}", second_id.agent_id.type_tag()))
        .join(agent_path_segment(&second_id.agent_id));

    let first = create_fresh(
        provisioning.clone(),
        scratch_directory().await,
        first_id,
        ResolvedStorageLimits::Unlimited,
    )
    .await
    .unwrap();
    let second = create_fresh(
        provisioning,
        scratch_directory().await,
        second_id,
        ResolvedStorageLimits::Unlimited,
    )
    .await
    .unwrap();

    assert!(first_root.is_dir());
    assert!(second_root.is_dir());
    delete_created(first).await.unwrap();
    assert!(!first_root.exists());
    assert!(second_root.is_dir());
    delete_created(second).await.unwrap();
    assert!(!second_root.exists());
}

#[test]
async fn unmanaged_reconstruction_materializes_initial_files_with_declared_permissions() {
    let parent = tempfile::tempdir().unwrap();
    let profile = FilesystemStorageConfig {
        mode: FilesystemStorageMode::Directory {
            root: parent.path().into(),
        },
        ..FilesystemStorageConfig::default()
    };
    let id = agent_id();
    let root = parent
        .path()
        .join(id.environment_id.to_string())
        .join(format!("{:08x}", id.agent_id.type_tag()))
        .join(agent_path_segment(&id.agent_id))
        .join("agent");
    let service = Arc::new(InitialAgentFilesService::new(Arc::new(
        InMemoryBlobStorage::new(),
    )));
    let read_only = b"immutable initial file".to_vec();
    let read_write = b"mutable initial file".to_vec();
    let read_only_hash = service
        .put_if_not_exists(
            id.environment_id,
            read_only
                .clone()
                .map_error(widen_infallible::<anyhow::Error>)
                .map_item(|item| item.map_err(widen_infallible::<anyhow::Error>)),
        )
        .await
        .unwrap();
    let read_write_hash = service
        .put_if_not_exists(
            id.environment_id,
            read_write
                .clone()
                .map_error(widen_infallible::<anyhow::Error>)
                .map_item(|item| item.map_err(widen_infallible::<anyhow::Error>)),
        )
        .await
        .unwrap();
    let loader = Arc::new(FileLoader::new(service, initial_files_directory().await));
    let files = vec![
        InitialAgentFile {
            content_hash: read_only_hash,
            path: AgentFilePath::from_abs_str("/read-only").unwrap(),
            permissions: AgentFilePermissions::ReadOnly,
            size: read_only.len() as u64,
        },
        InitialAgentFile {
            content_hash: read_write_hash,
            path: AgentFilePath::from_abs_str("/read-write").unwrap(),
            permissions: AgentFilePermissions::ReadWrite,
            size: read_write.len() as u64,
        },
    ];
    let prepared = prepare_initial_files(Arc::clone(&loader), id.environment_id, &files)
        .await
        .unwrap();
    let provisioning = sandbox_provisioning(&profile).unwrap();
    let created = create_fresh(
        provisioning,
        scratch_directory().await,
        id.clone(),
        ResolvedStorageLimits::Unlimited,
    )
    .await
    .unwrap();
    let (account, entry) = account();
    let reconstructing = bind_configured_resource_usage_metering(
        created,
        account,
        ResourceUsageMeteringConfig {
            compute: false,
            memory: true,
            filesystem: false,
        },
    )
    .unwrap();
    let window = open_resource_usage_window(&reconstructing, permit(&entry).await)
        .await
        .unwrap();

    let reconstructing =
        materialize_baseline(reconstructing, prepared, None::<std::convert::Infallible>)
            .await
            .unwrap();
    assert_eq!(std::fs::read(root.join("read-only")).unwrap(), read_only);
    assert_eq!(std::fs::read(root.join("read-write")).unwrap(), read_write);
    native_permissions::assert_initial_modes(&root);

    let reconstructing = finish_replay(reconstructing).await.unwrap();
    let resident = finish_reconstruction(reconstructing).await.unwrap();
    let generation_handle = resident_generation_handle(&resident);
    let entity_file = InitialAgentFile {
        content_hash: read_only_hash,
        path: AgentFilePath::from_abs_str("/entity-provisioned").unwrap(),
        permissions: AgentFilePermissions::ReadOnly,
        size: read_only.len() as u64,
    };
    provision_initial_files(
        &generation_handle,
        Arc::clone(&loader),
        id.environment_id,
        vec![entity_file.clone()],
    )
    .unwrap()
    .await
    .unwrap();
    assert_eq!(
        std::fs::read(root.join("entity-provisioned")).unwrap(),
        read_only
    );
    provision_initial_files(
        &generation_handle,
        Arc::clone(&loader),
        id.environment_id,
        vec![entity_file.clone()],
    )
    .unwrap()
    .await
    .unwrap();
    let conflict = provision_initial_files(
        &generation_handle,
        Arc::clone(&loader),
        id.environment_id,
        vec![InitialAgentFile {
            content_hash: read_write_hash,
            path: entity_file.path.clone(),
            permissions: AgentFilePermissions::ReadOnly,
            size: read_write.len() as u64,
        }],
    )
    .unwrap()
    .await
    .unwrap_err();
    assert!(
        conflict
            .to_string()
            .contains("conflicting owner filesystem provision declarations")
    );
    let replacement = InitialAgentFile {
        content_hash: read_only_hash,
        path: AgentFilePath::from_abs_str("/replacement-read-only").unwrap(),
        permissions: AgentFilePermissions::ReadOnly,
        size: read_only.len() as u64,
    };
    update_initial_files(
        &generation_handle,
        Arc::clone(&loader),
        id.environment_id,
        vec![files[1].clone(), replacement.clone()],
    )
    .unwrap()
    .await
    .unwrap();
    assert!(!root.join("read-only").exists());
    assert_eq!(
        std::fs::read(root.join("replacement-read-only")).unwrap(),
        read_only
    );
    assert_eq!(
        std::fs::read(root.join("entity-provisioned")).unwrap(),
        read_only
    );
    assert!(
        std::fs::metadata(root.join("replacement-read-only"))
            .unwrap()
            .permissions()
            .readonly()
    );
    assert!(
        !std::fs::metadata(root.join("read-write"))
            .unwrap()
            .permissions()
            .readonly()
    );
    assert_eq!(
        (
            stat_reads_golems_file(&generation_handle, "replacement-read-only").await,
            stat_reads_golems_file(&generation_handle, "read-write").await,
            stat_reads_golems_file(&generation_handle, "entity-provisioned").await,
        ),
        (Some(true), None, Some(true))
    );
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    drop(loader);
    delete(seal(resident)).await.unwrap();
    assert!(!root.exists());
}

#[test]
#[timeout("30s")]
async fn a_truncating_open_empties_a_writable_file_and_keeps_the_bytes_of_a_read_only_one() {
    let parent = tempfile::tempdir().unwrap();
    let profile = FilesystemStorageConfig {
        mode: FilesystemStorageMode::Directory {
            root: parent.path().into(),
        },
        ..FilesystemStorageConfig::default()
    };
    let id = agent_id();
    let root = parent
        .path()
        .join(id.environment_id.to_string())
        .join(format!("{:08x}", id.agent_id.type_tag()))
        .join(agent_path_segment(&id.agent_id))
        .join("agent");
    let service = Arc::new(InitialAgentFilesService::new(Arc::new(
        InMemoryBlobStorage::new(),
    )));
    let read_only = b"immutable initial file".to_vec();
    let read_write = b"mutable initial file".to_vec();
    let read_only_hash = service
        .put_if_not_exists(
            id.environment_id,
            read_only
                .clone()
                .map_error(widen_infallible::<anyhow::Error>)
                .map_item(|item| item.map_err(widen_infallible::<anyhow::Error>)),
        )
        .await
        .unwrap();
    let read_write_hash = service
        .put_if_not_exists(
            id.environment_id,
            read_write
                .clone()
                .map_error(widen_infallible::<anyhow::Error>)
                .map_item(|item| item.map_err(widen_infallible::<anyhow::Error>)),
        )
        .await
        .unwrap();
    let loader = Arc::new(FileLoader::new(service, initial_files_directory().await));
    let files = vec![
        InitialAgentFile {
            content_hash: read_only_hash,
            path: AgentFilePath::from_abs_str("/read-only").unwrap(),
            permissions: AgentFilePermissions::ReadOnly,
            size: read_only.len() as u64,
        },
        InitialAgentFile {
            content_hash: read_write_hash,
            path: AgentFilePath::from_abs_str("/read-write").unwrap(),
            permissions: AgentFilePermissions::ReadWrite,
            size: read_write.len() as u64,
        },
    ];
    let prepared = prepare_initial_files(Arc::clone(&loader), id.environment_id, &files)
        .await
        .unwrap();
    let provisioning = sandbox_provisioning(&profile).unwrap();
    let created = create_fresh(
        provisioning,
        scratch_directory().await,
        id.clone(),
        ResolvedStorageLimits::Unlimited,
    )
    .await
    .unwrap();
    let (account, entry) = account();
    let reconstructing = bind_configured_resource_usage_metering(
        created,
        account,
        ResourceUsageMeteringConfig {
            compute: false,
            memory: true,
            filesystem: false,
        },
    )
    .unwrap();
    let window = open_resource_usage_window(&reconstructing, permit(&entry).await)
        .await
        .unwrap();
    let reconstructing =
        materialize_baseline(reconstructing, prepared, None::<std::convert::Infallible>)
            .await
            .unwrap();
    let reconstructing = finish_replay(reconstructing).await.unwrap();
    let resident = finish_reconstruction(reconstructing).await.unwrap();
    let generation_handle = resident_generation_handle(&resident);

    // A guest can ask to truncate without asking to write, because WASI takes the truncation from
    // the open flags and the access from the descriptor flags. Such an open still empties the file.
    let emptied = open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "read-write").unwrap(),
        OpenOptions::File {
            access: AccessMode::Read,
            disposition: FileDisposition::TruncateExisting,
            follow: Follow::Yes,
        },
    )
    .unwrap()
    .await
    .unwrap();
    close(emptied.node).await.unwrap();
    assert!(std::fs::read(root.join("read-write")).unwrap().is_empty());

    // The same open of a read-only initial file is refused, and the file keeps its bytes. A file
    // that the lifecycle installed read-only carries no write permission, so the kernel refuses the
    // open of a test runner that is not root, and the permission error of an agent's call becomes
    // not-permitted.
    let refused = open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "read-only").unwrap(),
        OpenOptions::File {
            access: AccessMode::Write,
            disposition: FileDisposition::CreateOrTruncate,
            follow: Follow::Yes,
        },
    )
    .unwrap()
    .await;
    assert!(
        matches!(refused, Err(Error::Access(AccessError::NotPermitted))),
        "{:?}",
        refused.as_ref().err()
    );
    assert_eq!(std::fs::read(root.join("read-only")).unwrap(), read_only);

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    drop(loader);
    delete(seal(resident)).await.unwrap();
    assert!(!root.exists());
}

#[cfg(target_os = "linux")]
mod managed_xfs {
    use super::*;
    use test_r::{test, timeout};

    #[test]
    #[ignore = "requires the privileged managed XFS test runner"]
    #[timeout("60s")]
    async fn managed_xfs_lifecycle_installs_limits_and_deletes_verified() {
        let root = std::env::var_os("GOLEM_MANAGED_XFS_TEST_ROOT")
            .map(PathBuf::from)
            .expect("GOLEM_MANAGED_XFS_TEST_ROOT must name the mounted XFS test root");
        let profile = FilesystemStorageConfig {
            mode: FilesystemStorageMode::ManagedXfs {
                xfs_quotad_socket: crate::filesystem::volume::platform::in_process_xfs_quotad(
                    &root,
                ),
                root: root.into(),
            },
            ..FilesystemStorageConfig::default()
        };
        let initial_limits = limits(128 * 1024 * 1024, 8192);
        let provisioning = sandbox_provisioning(&profile).unwrap();
        let created = create_fresh(
            provisioning,
            scratch_directory().await,
            agent_id(),
            ResolvedStorageLimits::Finite(initial_limits),
        )
        .await
        .unwrap();
        let (account, _) = account();
        let reconstructing = bind_resource_usage_metering(created, account).unwrap();
        let reconstructing = materialize_baseline(
            reconstructing,
            no_initial_files().await,
            None::<std::convert::Infallible>,
        )
        .await
        .unwrap();
        let reconstructing = finish_replay(reconstructing).await.unwrap();
        let resident = finish_reconstruction(reconstructing).await.unwrap();
        let lowered_limits = limits(64 * 1024 * 1024, 4096);
        let resident = match set_limits(resident, ResolvedStorageLimits::Finite(lowered_limits))
            .await
            .unwrap()
        {
            LimitTransition::Resident(resident) => resident,
            LimitTransition::MustUnload(filesystem) => {
                delete(filesystem).await.unwrap();
                panic!("fresh managed filesystem exceeded its lowered limits")
            }
        };
        delete(seal(resident)).await.unwrap();
    }

    #[test]
    #[ignore = "requires the privileged managed XFS test runner"]
    #[timeout("60s")]
    async fn managed_xfs_allocated_bytes_flow_through_resource_billing() {
        let root = std::env::var_os("GOLEM_MANAGED_XFS_TEST_ROOT")
            .map(PathBuf::from)
            .expect("GOLEM_MANAGED_XFS_TEST_ROOT must name the mounted XFS test root");
        let profile = FilesystemStorageConfig {
            mode: FilesystemStorageMode::ManagedXfs {
                xfs_quotad_socket: crate::filesystem::volume::platform::in_process_xfs_quotad(
                    &root,
                ),
                root: root.into(),
            },
            ..FilesystemStorageConfig::default()
        };
        let provisioning = sandbox_provisioning(&profile).unwrap();
        let created = create_fresh(
            provisioning,
            scratch_directory().await,
            agent_id(),
            ResolvedStorageLimits::Finite(limits(16 * 1024 * 1024, 1024)),
        )
        .await
        .unwrap();
        let (account, entry) = account();
        let reconstructing = bind_resource_usage_metering(created, account).unwrap();
        let reconstructing = materialize_baseline(
            reconstructing,
            no_initial_files().await,
            None::<std::convert::Infallible>,
        )
        .await
        .unwrap();
        let reconstructing = finish_replay(reconstructing).await.unwrap();
        let resident = finish_reconstruction(reconstructing).await.unwrap();
        let window = open_resource_usage_window(&resident, permit(&entry).await)
            .await
            .unwrap();
        let generation_handle = resident_generation_handle(&resident);
        let opened = open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "billing-allocation").unwrap(),
            OpenOptions::File {
                access: AccessMode::ReadWrite,
                disposition: FileDisposition::CreateOrTruncate,
                follow: Follow::Yes,
            },
        )
        .unwrap()
        .await
        .unwrap();
        let OpenNode::File(file) = opened.node else {
            panic!("managed XFS file open returned a directory")
        };
        let payload = Bytes::from(vec![0xa5; 128 * 1024]);
        assert_eq!(
            write(&generation_handle, &file, WritePlacement::At(0), payload)
                .unwrap()
                .await
                .unwrap(),
            WriteResult {
                written: 128 * 1024
            }
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
        close_window(window, Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();

        assert!(
            entry.durable_byte_seconds_delta() > 0,
            "authoritative managed-XFS allocation produced no durable storage charge"
        );
        close(OpenNode::File(file)).await.unwrap();
        delete(seal(resident)).await.unwrap();
    }
}

#[test]
async fn unlimited_unmanaged_usage_opens_a_memory_only_window() {
    let (filesystem, control, entry) = reconstructing(ResolvedStorageLimits::Unlimited).await;
    control.push_observe_allocation(Err(unsupported_allocation()));
    let filesystem = finish_reconstruction(filesystem).await.unwrap();
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    let filesystem = seal(filesystem);
    control.push_delete_and_verify(Ok(()));
    delete(filesystem).await.unwrap();
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("observe_allocation("))
            .count(),
        1
    );
}

#[test]
#[timeout("5s")]
async fn allocation_timeout_retains_the_read_and_permit_until_close_and_stops_sampling() {
    use crate::services::resource_usage_metering::{
        MeteringCloseError, MeteringFault, close_window_retaining_permit,
        wait_for_enforcement_failure,
    };
    use std::sync::atomic::AtomicBool;

    let (provisioning, control) = ScriptedSandboxFilesystemProvisioning::new();
    let created = create_fresh_with_recovery::<ScriptedSandboxFilesystem>(
        provisioning,
        scratch_directory().await,
        agent_id(),
        ResolvedStorageLimits::Unlimited,
        None,
    )
    .await
    .unwrap();
    let (account, entry) = account();
    let reconstructing = bind_resource_usage_metering(created, account).unwrap();
    let reconstructing = materialize_baseline(
        reconstructing,
        no_initial_files().await,
        None::<std::convert::Infallible>,
    )
    .await
    .unwrap();
    let reconstructing = finish_replay(reconstructing).await.unwrap();
    control.push_observe_allocation(Ok(allocation(100, 1)));
    let filesystem = finish_reconstruction(reconstructing).await.unwrap();
    control.push_observe_allocation(Ok(allocation(100, 1)));
    control.push_observe_allocation(Ok(allocation(100, 1)));
    let observation = control.block("observe_allocation");
    let mut window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    let held = Arc::new(AtomicBool::new(false));
    window.track_permit_for_test(held.clone());
    let mut health = window.subscribe_enforcement_failure();
    observation.wait_started().await;

    assert_eq!(
        wait_for_enforcement_failure(&mut health).await,
        MeteringFault::FilesystemObservationTimeout
    );
    assert!(held.load(Ordering::Acquire));
    let observations = call_count(&control, "observe_allocation(");
    let mut closing =
        close_window_retaining_permit(window, Instant::now() + Duration::from_secs(1));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), closing.as_mut())
            .await
            .is_err(),
        "closing must retain the pending allocation read"
    );
    assert!(held.load(Ordering::Acquire));
    assert_eq!(call_count(&control, "observe_allocation("), observations);
    observation.release();
    observation.wait_completed().await;
    let (result, permit) = closing.await;
    assert!(matches!(result, Err(MeteringCloseError::Faulted(_))));
    assert!(held.load(Ordering::Acquire));
    drop(permit);
    assert!(!held.load(Ordering::Acquire));

    let observations = call_count(&control, "observe_allocation(");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(call_count(&control, "observe_allocation("), observations);
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn timed_out_billing_observer_does_not_block_sandbox_deletion() {
    let (provisioning, control) = ScriptedSandboxFilesystemProvisioning::new();
    let created = create_fresh_with_recovery::<ScriptedSandboxFilesystem>(
        provisioning,
        scratch_directory().await,
        agent_id(),
        ResolvedStorageLimits::Unlimited,
        None,
    )
    .await
    .unwrap();
    let (account, entry) = account();
    let reconstructing = bind_resource_usage_metering(created, account).unwrap();
    let reconstructing = materialize_baseline(
        reconstructing,
        no_initial_files().await,
        None::<std::convert::Infallible>,
    )
    .await
    .unwrap();
    let reconstructing = finish_replay(reconstructing).await.unwrap();
    control.push_observe_allocation(Err(unsupported_allocation()));
    let filesystem = finish_reconstruction(reconstructing).await.unwrap();
    control.push_observe_allocation(Ok(FilesystemAllocation {
        allocated_bytes: 50,
        filesystem_objects: 1,
    }));
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while control
            .calls()
            .iter()
            .filter(|call| call.starts_with("observe_allocation("))
            .count()
            < 2
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    control.push_observe_allocation(Ok(FilesystemAllocation {
        allocated_bytes: 100,
        filesystem_objects: 1,
    }));
    let observation = control.block("observe_allocation");
    let filesystem = seal(filesystem);
    close_window(window, Instant::now() + Duration::from_millis(20))
        .await
        .unwrap();
    observation.wait_started().await;

    control.push_delete_and_verify(Ok(()));
    let deletion = control.block("delete_and_verify");
    let delete = tokio::spawn(delete(filesystem));
    deletion.wait_started().await;
    deletion.release();
    delete.await.unwrap().unwrap();
    observation.release();
}

#[test]
async fn partial_write_retries_only_the_unwritten_suffix() {
    let (filesystem, control, entry) = reconstructing(ResolvedStorageLimits::Unlimited).await;
    control.push_observe_allocation(Err(unsupported_allocation()));
    let filesystem = finish_reconstruction(filesystem).await.unwrap();
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 13).await;
    control.push_write(Ok(SandboxWriteAttempt::completed(2)));
    control.push_write(Ok(SandboxWriteAttempt::completed(3)));

    assert_eq!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(11),
            Bytes::from_static(b"hello")
        )
        .unwrap()
        .await
        .unwrap(),
        WriteResult { written: 5 }
    );
    let writes: Vec<_> = control
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("write("))
        .collect();
    assert!(writes[0].contains("At(11)") && writes[0].contains("bytes=b\"hello\""));
    assert!(writes[1].contains("At(13)") && writes[1].contains("bytes=b\"llo\""));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("observe_allocation("))
            .count(),
        1
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn failed_attempt_preserves_its_prefix_and_retries_only_its_suffix() {
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(10, 1)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 33).await;
    control.push_write(Ok(SandboxWriteAttempt::failed(
        2,
        sandbox_error("write", std::io::ErrorKind::WouldBlock),
    )));
    control.push_write(Ok(SandboxWriteAttempt::completed(3)));
    let observations_before = call_count(&control, "observe_allocation(");

    assert_eq!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(7),
            Bytes::from_static(b"hello"),
        )
        .unwrap()
        .await
        .unwrap(),
        WriteResult { written: 5 }
    );
    let writes: Vec<_> = control
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("write("))
        .collect();
    assert!(writes[0].contains("At(7)") && writes[0].contains("bytes=b\"hello\""));
    assert!(writes[1].contains("At(9)") && writes[1].contains("bytes=b\"llo\""));
    assert_eq!(
        call_count(&control, "observe_allocation("),
        observations_before
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn zero_progress_transient_failure_retries_without_observing_usage() {
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(20, 2)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 34).await;
    let observations_before = control
        .calls()
        .iter()
        .filter(|call| call.starts_with("observe_allocation("))
        .count();
    for _ in 0..3 {
        control.push_write(Ok(SandboxWriteAttempt::failed(
            0,
            sandbox_error("write", std::io::ErrorKind::WouldBlock),
        )));
    }

    assert!(matches!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"blocked"),
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(_))
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("observe_allocation("))
            .count(),
        observations_before
    );
    assert!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "still-admitted").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            },
        )
        .is_ok()
    );

    control.push_observe_allocation(Ok(allocation(20, 2)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn terminal_zero_progress_failure_invalidates_without_observing_usage() {
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(30, 3)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 35).await;
    let observations_before = control
        .calls()
        .iter()
        .filter(|call| call.starts_with("observe_allocation("))
        .count();
    control.push_write(Ok(SandboxWriteAttempt::failed(
        0,
        sandbox_error("write", std::io::ErrorKind::ReadOnlyFilesystem),
    )));

    assert!(matches!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"terminal"),
        )
        .unwrap()
        .await,
        Err(Error::RuntimeInvalidated)
    ));
    // The first failure invalidates the generation. The lifecycle does not retry the write.
    assert_eq!(call_count(&control, "write("), 1);
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("observe_allocation("))
            .count(),
        observations_before
    );
    assert!(matches!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"rejected"),
        ),
        Err(AccessError::Revoked)
    ));

    control.push_observe_allocation(Ok(allocation(30, 3)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn dropped_terminal_write_observer_notifies_the_resident_generation() {
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(30, 3)).await;
    let activity = filesystem_activity(&filesystem);
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 351).await;
    control.push_write(Ok(SandboxWriteAttempt::failed(
        0,
        sandbox_error(
            "detached terminal write",
            std::io::ErrorKind::ReadOnlyFilesystem,
        ),
    )));
    let write_gate = control.block("write");
    let observer = tokio::spawn(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"terminal"),
        )
        .unwrap(),
    );
    write_gate.wait_started().await;
    observer.abort();

    write_gate.release();
    activity.wait_for_terminal_failure().await;
    assert!(activity.has_terminal_failure());
    // The first failure invalidates the generation. The lifecycle does not retry the write.
    assert_eq!(call_count(&control, "write("), 1);

    control.push_observe_allocation(Ok(allocation(30, 3)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn stale_terminal_notification_does_not_mark_a_replacement_generation() {
    let (old, old_control, _) = resident(Err(unsupported_allocation())).await;
    let old_activity = filesystem_activity(&old);
    let (replacement, replacement_control, _) = resident(Err(unsupported_allocation())).await;
    let replacement_activity = filesystem_activity(&replacement);

    old.generation.as_ref().unwrap().invalidate();
    old_activity.wait_for_terminal_failure().await;
    assert!(old_activity.has_terminal_failure());
    assert!(!replacement_activity.has_terminal_failure());
    assert!(
        tokio::time::timeout(
            Duration::from_millis(20),
            replacement_activity.wait_for_terminal_failure(),
        )
        .await
        .is_err()
    );

    old_control.push_delete_and_verify(Ok(()));
    delete(seal(old)).await.unwrap();
    replacement_control.push_delete_and_verify(Ok(()));
    delete(seal(replacement)).await.unwrap();
}

#[test]
async fn unknown_effect_after_an_observed_prefix_invalidates_without_replaying_it() {
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(40, 4)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 36).await;
    control.push_write(Ok(SandboxWriteAttempt::completed(2)));
    control.push_observe_allocation(Ok(allocation(42, 4)));
    control.push_write(Err(sandbox_error("write task", std::io::ErrorKind::Other)));

    assert!(matches!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(5),
            Bytes::from_static(b"hello"),
        )
        .unwrap()
        .await,
        Err(Error::RuntimeInvalidated)
    ));
    let writes: Vec<_> = control
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("write("))
        .collect();
    assert_eq!(writes.len(), 2);
    assert!(writes[0].contains("At(5)") && writes[0].contains("bytes=b\"hello\""));
    assert!(writes[1].contains("At(7)") && writes[1].contains("bytes=b\"llo\""));

    control.push_observe_allocation(Ok(allocation(42, 4)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn successful_write_progress_does_not_consume_a_queued_observation_failure() {
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(50, 5)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 37).await;
    control.push_write(Ok(SandboxWriteAttempt::completed(2)));
    control.push_write(Ok(SandboxWriteAttempt::completed(2)));
    let observations_before = call_count(&control, "observe_allocation(");
    control.push_observe_allocation(Err(sandbox_error(
        "observe allocation",
        std::io::ErrorKind::Other,
    )));

    assert_eq!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"data"),
        )
        .unwrap()
        .await
        .unwrap(),
        WriteResult { written: 4 }
    );
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("write("))
            .count(),
        2
    );
    assert_eq!(
        call_count(&control, "observe_allocation("),
        observations_before
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn dropped_write_observer_keeps_call_lease_without_billing_close_coupling() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 38).await;
    control.push_write(Ok(SandboxWriteAttempt::completed(4)));
    let write_gate = control.block("write");
    let observer = tokio::spawn(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"data"),
        )
        .unwrap(),
    );
    write_gate.wait_started().await;
    observer.abort();

    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    let window_close = tokio::spawn(close_window(
        window,
        Instant::now() + Duration::from_secs(1),
    ));
    let deletion = tokio::spawn(delete(seal(filesystem)));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(window_close.is_finished());
    assert!(!deletion.is_finished());
    assert!(!has_call(&control, "delete_and_verify("));

    window_close.await.unwrap().unwrap();
    write_gate.release();
    write_gate.wait_completed().await;
    deletion.await.unwrap().unwrap();
}

#[test]
#[timeout("5s")]
async fn call_lease_blocks_deletion_before_sandbox_work_starts() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 44).await;
    let SandboxHandle::File(sandbox_file) = file.ownership.sandbox() else {
        unreachable!("file wrapper must contain a sandbox file")
    };
    let append_guard = sandbox_file.coordinate_append().await;
    control.push_write(Ok(SandboxWriteAttempt::completed(1)));
    let observer = tokio::spawn(
        write(
            &generation_handle,
            &file,
            WritePlacement::Append,
            Bytes::from_static(b"x"),
        )
        .unwrap(),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!has_call(&control, "write("));
    observer.abort();

    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    let deletion = tokio::spawn(delete(seal(filesystem)));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!deletion.is_finished());
    assert!(!has_call(&control, "delete_and_verify("));

    drop(append_guard);
    deletion.await.unwrap().unwrap();
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
}

#[test]
#[timeout("5s")]
async fn unstarted_write_without_storage_metering_does_not_block_billing_close() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 42).await;
    let unstarted = write(
        &generation_handle,
        &file,
        WritePlacement::At(0),
        Bytes::from_static(b"not-started"),
    )
    .unwrap();
    let window_close = tokio::spawn(close_window(
        window,
        Instant::now() + Duration::from_secs(1),
    ));
    tokio::time::timeout(Duration::from_secs(1), window_close)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!has_call(&control, "write("));

    drop(unstarted);
    assert!(!has_call(&control, "write("));
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn append_guard_covers_prefix_classification_suffix_retry_and_completion() {
    let recovery = BlockingWriteRecovery::new();
    let (filesystem, control, window) = authoritative_metered_resident_with_recovery(
        ResolvedStorageLimits::Finite(limits(100, 10)),
        allocation(80, 1),
        Some(recovery.handle()),
    )
    .await;
    let generation_handle = resident_generation_handle(&filesystem);
    let (opened_file, opened_alias) = SandboxHandle::scripted_file_aliases(45, 46, 47);
    control.push_open(Ok(opened_file));
    control.push_open(Ok(opened_alias));
    let file = open_programmed_file(&generation_handle, AccessMode::ReadWrite, "file").await;
    let alias = open_programmed_file(&generation_handle, AccessMode::ReadWrite, "hard-link").await;
    let SandboxHandle::File(sandbox_file) = file.ownership.sandbox() else {
        unreachable!("file wrapper must contain a sandbox file")
    };
    let sandbox_file = sandbox_file.clone();

    control.push_write(Ok(SandboxWriteAttempt::completed(2)));
    control.push_write(Ok(SandboxWriteAttempt::failed(
        0,
        sandbox_error("write", std::io::ErrorKind::StorageFull),
    )));
    control.push_observe_allocation(Ok(allocation(80, 1)));
    control.push_write(Ok(SandboxWriteAttempt::completed(2)));
    control.push_write(Ok(SandboxWriteAttempt::completed(2)));

    let first_append = tokio::spawn(
        write(
            &generation_handle,
            &file,
            WritePlacement::Append,
            Bytes::from_static(b"abcd"),
        )
        .unwrap(),
    );
    recovery.wait_started().await;
    let first_effect = sandbox_file.append_coordination_counts();
    assert_eq!(first_effect.lookups, 1);
    assert_eq!(first_effect.allocations, 1);
    assert_eq!(first_effect.lock_acquisitions, 1);
    let first_calls = control
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("write("))
        .collect::<Vec<_>>();
    assert_eq!(first_calls.len(), 2);
    assert!(first_calls[0].contains("file=file(45)"));
    assert!(first_calls[0].contains("bytes=b\"abcd\""));
    assert!(first_calls[1].contains("file=file(45)"));
    assert!(first_calls[1].contains("bytes=b\"cd\""));

    let alias_append = tokio::spawn(
        write(
            &generation_handle,
            &alias,
            WritePlacement::Append,
            Bytes::from_static(b"XY"),
        )
        .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        while sandbox_file.append_coordination_counts().lookups < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let alias_waiting = sandbox_file.append_coordination_counts();
    assert_eq!(alias_waiting.lookups, 2);
    assert_eq!(alias_waiting.allocations, 1);
    assert_eq!(alias_waiting.lock_acquisitions, 1);
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("write("))
            .count(),
        2
    );
    assert!(!alias_append.is_finished());

    recovery.release();
    assert_eq!(
        first_append.await.unwrap().unwrap(),
        WriteResult { written: 4 }
    );
    assert_eq!(
        alias_append.await.unwrap().unwrap(),
        WriteResult { written: 2 }
    );
    let writes = control
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("write("))
        .collect::<Vec<_>>();
    assert_eq!(writes.len(), 4);
    assert!(writes[2].contains("file=file(45)"));
    assert!(writes[2].contains("bytes=b\"cd\""));
    assert!(writes[3].contains("file=file(46)"));
    assert!(writes[3].contains("bytes=b\"XY\""));
    assert_eq!(control.programmed_append_contents(47), b"abcdXY");
    assert_eq!(recovery.calls.load(Ordering::Acquire), 1);
    let completed = sandbox_file.append_coordination_counts();
    assert_eq!(completed.lookups, 2);
    assert_eq!(completed.allocations, 1);
    assert_eq!(completed.lock_acquisitions, 2);

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    close(OpenNode::File(alias)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn append_coordination_does_not_block_positioned_writes() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 39).await;
    let SandboxHandle::File(sandbox_file) = file.ownership.sandbox() else {
        unreachable!("file wrapper must contain a sandbox file")
    };
    let sandbox_file = sandbox_file.clone();
    let opened = sandbox_file.append_coordination_counts();
    assert_eq!(opened.lookups, 0);
    assert_eq!(opened.allocations, 0);
    assert_eq!(opened.lock_acquisitions, 0);
    control.push_write(Ok(SandboxWriteAttempt::completed(1)));
    control.push_write(Ok(SandboxWriteAttempt::completed(1)));
    control.push_write(Ok(SandboxWriteAttempt::completed(1)));
    let first_append_gate = control.block("write");

    let first_append = tokio::spawn(
        write(
            &generation_handle,
            &file,
            WritePlacement::Append,
            Bytes::from_static(b"a"),
        )
        .unwrap(),
    );
    first_append_gate.wait_started().await;
    let first_started = sandbox_file.append_coordination_counts();
    assert_eq!(first_started.lookups, 1);
    assert_eq!(first_started.allocations, 1);
    assert_eq!(first_started.lock_acquisitions, 1);
    let second_append = tokio::spawn(
        write(
            &generation_handle,
            &file,
            WritePlacement::Append,
            Bytes::from_static(b"b"),
        )
        .unwrap(),
    );
    let positioned = tokio::spawn(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(11),
            Bytes::from_static(b"c"),
        )
        .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        while control
            .calls()
            .iter()
            .filter(|call| call.starts_with("write("))
            .count()
            < 2
            || sandbox_file.append_coordination_counts().lookups < 2
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let in_flight: Vec<_> = control
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("write("))
        .collect();
    assert_eq!(in_flight.len(), 2);
    assert!(in_flight.iter().any(|call| call.contains("Append")));
    assert!(in_flight.iter().any(|call| call.contains("At(11)")));
    let coordinated = sandbox_file.append_coordination_counts();
    assert_eq!(coordinated.lookups, 2);
    assert_eq!(coordinated.allocations, 1);
    assert_eq!(coordinated.lock_acquisitions, 1);

    first_append_gate.release();
    first_append.await.unwrap().unwrap();
    second_append.await.unwrap().unwrap();
    positioned.await.unwrap().unwrap();
    let writes: Vec<_> = control
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("write("))
        .collect();
    assert_eq!(writes.len(), 3);
    assert!(writes[2].contains("Append"));
    let completed = sandbox_file.append_coordination_counts();
    assert_eq!(completed.lookups, 2);
    assert_eq!(completed.allocations, 1);
    assert_eq!(completed.lock_acquisitions, 2);
    assert_eq!(completed.live, 0);

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn append_coordination_is_independent_for_unrelated_files() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let first_file = open_file(&generation_handle, &control, 40).await;
    let second_file = open_file(&generation_handle, &control, 41).await;
    control.push_write(Ok(SandboxWriteAttempt::completed(1)));
    control.push_write(Ok(SandboxWriteAttempt::completed(1)));
    let first_gate = control.block("write");

    let first = tokio::spawn(
        write(
            &generation_handle,
            &first_file,
            WritePlacement::Append,
            Bytes::from_static(b"a"),
        )
        .unwrap(),
    );
    first_gate.wait_started().await;
    let second = tokio::spawn(
        write(
            &generation_handle,
            &second_file,
            WritePlacement::Append,
            Bytes::from_static(b"b"),
        )
        .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        while control
            .calls()
            .iter()
            .filter(|call| call.starts_with("write("))
            .count()
            < 2
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    first_gate.release();
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    control.push_close(Ok(()));
    close(OpenNode::File(first_file)).await.unwrap();
    close(OpenNode::File(second_file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn zero_progress_write_attempt_uses_a_bounded_no_effect_retry() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 28).await;
    control.push_write(Ok(SandboxWriteAttempt::completed(0)));
    control.push_write(Ok(SandboxWriteAttempt::completed(4)));

    assert_eq!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(3),
            Bytes::from_static(b"data"),
        )
        .unwrap()
        .await
        .unwrap(),
        WriteResult { written: 4 }
    );
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("write("))
            .count(),
        2
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn successful_short_writes_advance_until_the_full_buffer_is_written() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 31).await;
    control.push_write(Ok(SandboxWriteAttempt::completed(2)));
    control.push_write(Ok(SandboxWriteAttempt::completed(2)));
    control.push_write(Ok(SandboxWriteAttempt::completed(2)));
    control.push_write(Ok(SandboxWriteAttempt::completed(2)));

    assert_eq!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(10),
            Bytes::from_static(b"abcdefgh"),
        )
        .unwrap()
        .await
        .unwrap(),
        WriteResult { written: 8 }
    );
    let writes: Vec<_> = control
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("write("))
        .collect();
    assert_eq!(writes.len(), 4);
    assert!(writes[0].contains("At(10)") && writes[0].contains("bytes=b\"abcdefgh\""));
    assert!(writes[1].contains("At(12)") && writes[1].contains("bytes=b\"cdefgh\""));
    assert!(writes[2].contains("At(14)") && writes[2].contains("bytes=b\"efgh\""));
    assert!(writes[3].contains("At(16)") && writes[3].contains("bytes=b\"gh\""));
    let admitted = open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "after-known-prefix").unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::Read,
            follow: Follow::Yes,
        },
    )
    .expect("known write prefix invalidated filesystem generation handle");
    drop(admitted);

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn no_effect_failure_after_prefix_returns_the_prefix_when_budget_is_exhausted() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 32).await;
    control.push_write(Ok(SandboxWriteAttempt::completed(2)));
    control.push_write(Ok(SandboxWriteAttempt::completed(2)));
    for _ in 0..3 {
        control.push_write(Ok(SandboxWriteAttempt::failed(
            0,
            sandbox_error("write", std::io::ErrorKind::WouldBlock),
        )));
    }

    assert_eq!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(20),
            Bytes::from_static(b"abcdefgh"),
        )
        .unwrap()
        .await
        .unwrap(),
        WriteResult { written: 4 }
    );
    let writes: Vec<_> = control
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("write("))
        .collect();
    assert_eq!(writes.len(), 5);
    assert!(writes[0].contains("At(20)") && writes[0].contains("bytes=b\"abcdefgh\""));
    assert!(writes[1].contains("At(22)") && writes[1].contains("bytes=b\"cdefgh\""));
    assert!(writes[2].contains("At(24)") && writes[2].contains("bytes=b\"efgh\""));
    assert!(writes[3].contains("At(24)") && writes[3].contains("bytes=b\"efgh\""));
    assert!(writes[4].contains("At(24)") && writes[4].contains("bytes=b\"efgh\""));
    let admitted = open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "after-prefix-failure").unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::Read,
            follow: Follow::Yes,
        },
    )
    .expect("proven no-effect suffix failure invalidated filesystem generation handle");
    drop(admitted);

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn unknown_write_effect_invalidates_instead_of_retrying() {
    let (filesystem, control, entry) = reconstructing(ResolvedStorageLimits::Unlimited).await;
    control.push_observe_allocation(Err(unsupported_allocation()));
    let filesystem = finish_reconstruction(filesystem).await.unwrap();
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 17).await;
    control.push_write(Err(sandbox_error("write", std::io::ErrorKind::Other)));

    assert!(matches!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"uncertain")
        )
        .unwrap()
        .await,
        Err(Error::RuntimeInvalidated)
    ));
    assert!(matches!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "after-invalidation").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            }
        ),
        Err(AccessError::Revoked)
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("write("))
            .count(),
        1
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn a_permission_error_of_the_usage_read_after_storage_exhaustion_invalidates_the_generation()
{
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(30, 3)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 19).await;
    control.push_write(Ok(SandboxWriteAttempt::failed(
        0,
        sandbox_error("write", std::io::ErrorKind::StorageFull),
    )));
    // The lifecycle reads the usage of the storage for itself. A permission error there is a
    // failure of the host, not the error of the agent's write.
    control.push_observe_allocation(Err(sandbox_error(
        "observe allocation",
        std::io::ErrorKind::PermissionDenied,
    )));

    assert!(matches!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"full"),
        )
        .unwrap()
        .await,
        Err(Error::RuntimeInvalidated)
    ));
    assert_eq!(call_count(&control, "write("), 1);
    assert!(filesystem_activity(&filesystem).has_terminal_failure());

    control.push_observe_allocation(Ok(allocation(30, 3)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn unmanaged_storage_exhaustion_returns_without_retry_or_invalidation() {
    let (filesystem, control, entry) = reconstructing(ResolvedStorageLimits::Unlimited).await;
    control.push_observe_allocation(Err(unsupported_allocation()));
    let filesystem = finish_reconstruction(filesystem).await.unwrap();
    control.push_observe_allocation(Err(unsupported_allocation()));
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 18).await;
    control.push_write(Ok(SandboxWriteAttempt::failed(
        0,
        sandbox_error("write", std::io::ErrorKind::StorageFull),
    )));
    control.push_observe_allocation(Err(unsupported_allocation()));

    assert!(matches!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"full")
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(_))
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("write("))
            .count(),
        1
    );
    let admitted = open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "still-valid").unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::Read,
            follow: Follow::Yes,
        },
    )
    .expect("unmanaged storage exhaustion invalidated the generation");
    drop(admitted);

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn storage_exhaustion_uses_quota_facts_without_guessing_physical_pressure() {
    let finite = limits(100, 10);
    let (filesystem, control, entry) = reconstructing(ResolvedStorageLimits::Finite(finite)).await;
    control.push_observe_allocation(Ok(allocation(10, 1)));
    let filesystem = finish_reconstruction(filesystem).await.unwrap();
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 29).await;

    control.push_write(Ok(SandboxWriteAttempt::failed(
        0,
        sandbox_error("write", std::io::ErrorKind::StorageFull),
    )));
    control.push_observe_allocation(Ok(allocation(100, 1)));
    assert!(matches!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"quota"),
        )
        .unwrap()
        .await,
        Err(Error::AgentQuota(_))
    ));

    control.push_write(Ok(SandboxWriteAttempt::failed(
        0,
        sandbox_error("write", std::io::ErrorKind::StorageFull),
    )));
    control.push_observe_allocation(Ok(allocation(50, 1)));
    assert!(matches!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"pressure"),
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(_))
    ));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("write("))
            .count(),
        2
    );
    let admitted = open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "still-valid").unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::Read,
            follow: Follow::Yes,
        },
    )
    .expect("classified storage exhaustion invalidated the generation");
    drop(admitted);

    control.push_observe_allocation(Ok(allocation(50, 1)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn quota_failure_after_progress_returns_the_prefix_without_pressure_retry() {
    let finite = limits(100, 10);
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Finite(finite), allocation(90, 1))
            .await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 43).await;
    control.push_write(Ok(SandboxWriteAttempt::failed(
        2,
        sandbox_error("write", std::io::ErrorKind::StorageFull),
    )));
    control.push_observe_allocation(Ok(allocation(100, 1)));

    assert_eq!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(4),
            Bytes::from_static(b"quota"),
        )
        .unwrap()
        .await
        .unwrap(),
        WriteResult { written: 2 }
    );
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("write("))
            .count(),
        1
    );

    control.push_write(Ok(SandboxWriteAttempt::failed(
        0,
        sandbox_error("write", std::io::ErrorKind::QuotaExceeded),
    )));
    control.push_observe_allocation(Ok(allocation(100, 1)));
    assert!(matches!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(6),
            Bytes::from_static(b"ota"),
        )
        .unwrap()
        .await,
        Err(Error::AgentQuota(_))
    ));
    assert!(
        open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "quota-keeps-generation-valid").unwrap(),
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::Yes,
            },
        )
        .is_ok()
    );

    control.push_observe_allocation(Ok(allocation(100, 1)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn quota_exhaustion_never_requests_physical_recovery() {
    let recovery = ScriptedWriteRecovery::new([FilesystemWriteRecoveryOutcome::Recovered]);
    let (filesystem, control, window) = authoritative_metered_resident_with_recovery(
        ResolvedStorageLimits::Finite(limits(100, 10)),
        allocation(90, 1),
        Some(recovery.handle()),
    )
    .await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 45).await;
    control.push_write(Ok(SandboxWriteAttempt::failed(
        0,
        sandbox_error("write", std::io::ErrorKind::StorageFull),
    )));
    control.push_observe_allocation(Ok(allocation(100, 1)));

    assert!(matches!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"quota"),
        )
        .unwrap()
        .await,
        Err(Error::AgentQuota(_))
    ));
    assert_eq!(recovery.calls(), 0);

    control.push_observe_allocation(Ok(allocation(100, 1)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn proven_physical_pressure_recovers_once_and_retries_only_the_suffix() {
    let recovery = ScriptedWriteRecovery::new([FilesystemWriteRecoveryOutcome::Recovered]);
    let (filesystem, control, window) = authoritative_metered_resident_with_recovery(
        ResolvedStorageLimits::Finite(limits(100, 10)),
        allocation(90, 1),
        Some(recovery.handle()),
    )
    .await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 46).await;
    control.push_write(Ok(SandboxWriteAttempt::failed(
        2,
        sandbox_error("write", std::io::ErrorKind::StorageFull),
    )));
    control.push_observe_allocation(Ok(allocation(92, 1)));
    control.push_write(Ok(SandboxWriteAttempt::completed(3)));
    control.push_observe_allocation(Ok(allocation(95, 1)));

    assert_eq!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(7),
            Bytes::from_static(b"hello"),
        )
        .unwrap()
        .await
        .unwrap(),
        WriteResult { written: 5 }
    );
    assert_eq!(recovery.calls(), 1);
    let writes: Vec<_> = control
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("write("))
        .collect();
    assert_eq!(writes.len(), 2);
    assert!(writes[0].contains("At(7)") && writes[0].contains("bytes=b\"hello\""));
    assert!(writes[1].contains("At(9)") && writes[1].contains("bytes=b\"llo\""));

    control.push_observe_allocation(Ok(allocation(95, 1)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn unavailable_pressure_authority_does_not_guess_or_retry() {
    let recovery = ScriptedWriteRecovery::new([FilesystemWriteRecoveryOutcome::Unavailable]);
    let (filesystem, control, window) = authoritative_metered_resident_with_recovery(
        ResolvedStorageLimits::Finite(limits(100, 10)),
        allocation(80, 1),
        Some(recovery.handle()),
    )
    .await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 47).await;
    control.push_write(Ok(SandboxWriteAttempt::failed(
        0,
        sandbox_error("write", std::io::ErrorKind::StorageFull),
    )));
    control.push_observe_allocation(Ok(allocation(80, 1)));

    assert!(matches!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"full"),
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(_))
    ));
    assert_eq!(recovery.calls(), 1);
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("write("))
            .count(),
        1
    );

    control.push_observe_allocation(Ok(allocation(80, 1)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn denied_physical_recovery_returns_prefix_or_capacity_failure() {
    let recovery = ScriptedWriteRecovery::new([
        FilesystemWriteRecoveryOutcome::Denied,
        FilesystemWriteRecoveryOutcome::Denied,
    ]);
    let (filesystem, control, window) = authoritative_metered_resident_with_recovery(
        ResolvedStorageLimits::Finite(limits(100, 10)),
        allocation(80, 1),
        Some(recovery.handle()),
    )
    .await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 48).await;
    control.push_write(Ok(SandboxWriteAttempt::failed(
        2,
        sandbox_error("write", std::io::ErrorKind::StorageFull),
    )));
    control.push_observe_allocation(Ok(allocation(82, 1)));

    assert_eq!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"prefix"),
        )
        .unwrap()
        .await
        .unwrap(),
        WriteResult { written: 2 }
    );

    control.push_write(Ok(SandboxWriteAttempt::failed(
        0,
        sandbox_error("write", std::io::ErrorKind::StorageFull),
    )));
    control.push_observe_allocation(Ok(allocation(82, 1)));
    assert!(matches!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(2),
            Bytes::from_static(b"efix"),
        )
        .unwrap()
        .await,
        Err(Error::PhysicalCapacity(_))
    ));
    assert_eq!(recovery.calls(), 2);

    control.push_observe_allocation(Ok(allocation(82, 1)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn dropped_write_observer_keeps_recovery_without_billing_close_coupling() {
    let recovery = BlockingWriteRecovery::new();
    let (filesystem, control, window) = authoritative_metered_resident_with_recovery(
        ResolvedStorageLimits::Finite(limits(100, 10)),
        allocation(80, 1),
        Some(recovery.handle()),
    )
    .await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 49).await;
    control.push_write(Ok(SandboxWriteAttempt::failed(
        0,
        sandbox_error("write", std::io::ErrorKind::StorageFull),
    )));
    control.push_observe_allocation(Ok(allocation(80, 1)));
    control.push_write(Ok(SandboxWriteAttempt::completed(4)));
    let observer = tokio::spawn(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"data"),
        )
        .unwrap(),
    );
    recovery.wait_started().await;
    observer.abort();

    control.push_delete_and_verify(Ok(()));
    let window_close = tokio::spawn(close_window(
        window,
        Instant::now() + Duration::from_secs(1),
    ));
    let deletion = tokio::spawn(delete(seal(filesystem)));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(window_close.is_finished());
    assert!(!deletion.is_finished());
    assert!(!has_call(&control, "delete_and_verify("));

    window_close.await.unwrap().unwrap();
    recovery.release();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    deletion.await.unwrap().unwrap();
    assert_eq!(recovery.calls.load(Ordering::Acquire), 1);
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("write("))
            .count(),
        2
    );
}

#[test]
#[timeout("5s")]
async fn dropping_delete_observer_keeps_verified_deletion_module_owned() {
    let metrics = crate::metrics::resource_release::tests::TestMetrics::new();
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    filesystem.set_release_metrics_for_test(metrics.scope());
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 19).await;
    control.push_close(Ok(()));
    control.push_delete_and_verify(Ok(()));
    let close_gate = control.block("close");
    let deletion_gate = control.block("delete_and_verify");
    drop(close(OpenNode::File(file)));
    close_gate.wait_started().await;

    drop(delete(seal(filesystem)));
    assert!(!has_call(&control, "delete_and_verify("));
    metrics.advance(2500);
    assert_eq!(
        metrics.pending("filesystem_delete", "filesystem_deleted"),
        1.0
    );
    close_gate.release();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !has_call(&control, "delete_and_verify(") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    deletion_gate.wait_started().await;
    deletion_gate.release();
    deletion_gate.wait_completed().await;
    // Adapter completion precedes the owner's verified-deletion receipt; wait for that receipt.
    loop {
        if metrics.pending("filesystem_delete", "filesystem_deleted") == 0.0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        metrics.value(
            "golem_agent_filesystem_lifecycle_seconds",
            &[("outcome", "success")]
        ),
        1.0
    );
}

#[test]
async fn delete_observer_waits_for_sandbox_verification() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    control.push_delete_and_verify(Ok(()));
    let verification_gate = control.block("delete_and_verify");
    let deletion = tokio::spawn(delete(seal(filesystem)));
    verification_gate.wait_started().await;

    assert!(!deletion.is_finished());
    verification_gate.release();
    deletion.await.unwrap().unwrap();
}

#[test]
#[timeout("5s")]
async fn failed_deletion_retains_cleanup_ownership_until_verified_retry() {
    let metrics = crate::metrics::resource_release::tests::TestMetrics::new();
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    filesystem.set_release_metrics_for_test(metrics.scope());
    let generation = filesystem.generation.as_ref().unwrap().clone();
    control.push_delete_and_verify(Err(sandbox_error(
        "first deletion",
        std::io::ErrorKind::Other,
    )));
    let first = delete(seal(filesystem)).await.unwrap_err();
    assert!(first.source.to_string().contains("first deletion"));
    assert!(generation.sandbox.read().await.is_some());

    control.push_delete_and_verify(Err(sandbox_error(
        "persistent deletion",
        std::io::ErrorKind::Other,
    )));
    let second = first.retry().await.unwrap_err();
    assert!(second.source.to_string().contains("persistent deletion"));
    assert!(generation.sandbox.read().await.is_some());

    control.push_delete_and_verify(Ok(()));
    let gate = control.block("delete_and_verify");
    let retry = tokio::spawn(second.retry());
    gate.wait_started().await;
    retry.abort();
    assert!(retry.await.unwrap_err().is_cancelled());
    gate.release();
    gate.wait_completed().await;

    // A stale failure still refers to the old cleanup owner, not a newly provisioned path.
    first.retry().await.unwrap();
    assert!(generation.sandbox.read().await.is_none());
    assert!(first.source.to_string().contains("first deletion"));
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("delete_and_verify("))
            .count(),
        3
    );
    assert_eq!(
        metrics.pending("filesystem_delete", "filesystem_deleted"),
        0.0
    );
    assert_eq!(
        metrics.value(
            "golem_agent_filesystem_lifecycle_seconds",
            &[("outcome", "success_after_failure")]
        ),
        1.0
    );
    assert_eq!(
        metrics.value(
            "golem_agent_resource_cleanup_failures_total",
            &[
                ("stage", "filesystem_deleted"),
                ("reason", "filesystem_delete")
            ]
        ),
        1.0
    );
}

#[cfg(unix)]
mod unix_cleanup {
    use super::*;
    use test_r::{test, timeout};

    #[test]
    #[timeout("10s")]
    async fn native_failed_cleanup_retry_cannot_delete_recreated_filesystem() {
        let metrics = crate::metrics::resource_release::tests::TestMetrics::new();
        let parent = tempfile::tempdir().unwrap();
        let provisioning = SandboxFilesystemProvisioning::new(
            &FilesystemStorageMode::Directory {
                root: parent.path().into(),
            },
            golem_common::model::RetryConfig {
                max_attempts: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let agent = agent_id();
        let filesystem = create_fresh(
            provisioning.clone(),
            scratch_directory().await,
            agent.clone(),
            ResolvedStorageLimits::Unlimited,
        )
        .await
        .unwrap();
        filesystem.set_release_metrics_for_test(metrics.scope());
        let root = filesystem
            .generation
            .as_ref()
            .unwrap()
            .sandbox
            .read()
            .await
            .as_ref()
            .unwrap()
            .root_for_test()
            .parent()
            .unwrap()
            .to_path_buf();
        let component = root.parent().unwrap();
        let moved = component.with_extension("moved");
        std::fs::rename(component, &moved).unwrap();
        std::fs::write(component, b"block directory traversal").unwrap();

        let failure = delete_created(filesystem).await.unwrap_err();
        assert_eq!(
            failure.source.io_kind(),
            Some(std::io::ErrorKind::NotADirectory)
        );
        assert_eq!(
            failure.retry().await.unwrap_err().source.io_kind(),
            Some(std::io::ErrorKind::NotADirectory)
        );

        std::fs::remove_file(component).unwrap();
        std::fs::rename(&moved, component).unwrap();
        failure.retry().await.unwrap();
        assert!(!root.exists());

        let replacement = create_fresh(
            provisioning,
            scratch_directory().await,
            agent,
            ResolvedStorageLimits::Unlimited,
        )
        .await
        .unwrap();
        std::fs::write(root.join("replacement"), b"new generation").unwrap();
        failure.retry().await.unwrap();
        drop(failure);
        assert_eq!(
            std::fs::read(root.join("replacement")).unwrap(),
            b"new generation"
        );
        delete_created(replacement).await.unwrap();
        assert_eq!(
            metrics.pending("filesystem_delete", "filesystem_deleted"),
            0.0
        );
        assert_eq!(
            metrics.value(
                "golem_agent_filesystem_lifecycle_seconds",
                &[("outcome", "success_after_failure")]
            ),
            1.0
        );
        assert_eq!(
            metrics.value(
                "golem_agent_resource_cleanup_failures_total",
                &[
                    ("stage", "filesystem_deleted"),
                    ("reason", "filesystem_delete")
                ]
            ),
            1.0
        );
    }
}

#[test]
async fn directory_capabilities_bound_child_opens_and_deny_ungranted_io() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    for (id, mode) in [
        AccessMode::None,
        AccessMode::Read,
        AccessMode::Write,
        AccessMode::ReadWrite,
    ]
    .into_iter()
    .enumerate()
    {
        let directory =
            open_directory_with_access(&generation_handle, &control, 900 + id as u64, mode).await;
        let file = open_file_with_access(&generation_handle, &control, 910 + id as u64, mode).await;
        let calls_before = control.calls().len();
        if !mode.can_read() {
            assert_eq!(
                list_directory(&generation_handle, &directory).unwrap_err(),
                AccessError::NotPermitted
            );
            assert_eq!(
                read_file(
                    &generation_handle,
                    &file,
                    ReadRange {
                        offset: 0,
                        length: 1
                    }
                )
                .unwrap_err(),
                AccessError::NotPermitted
            );
        } else {
            drop(list_directory(&generation_handle, &directory).unwrap());
            drop(
                read_file(
                    &generation_handle,
                    &file,
                    ReadRange {
                        offset: 0,
                        length: 1,
                    },
                )
                .unwrap(),
            );
        }
        if !mode.can_write() {
            assert_eq!(
                write(
                    &generation_handle,
                    &file,
                    WritePlacement::At(0),
                    Bytes::from_static(b"x")
                )
                .unwrap_err(),
                AccessError::NotPermitted
            );
        }
        for path in ["child", "."] {
            for options in [
                OpenOptions::Existing {
                    expected: ObjectKind::File,
                    access: AccessMode::Write,
                    follow: Follow::Yes,
                },
                OpenOptions::Existing {
                    expected: ObjectKind::Directory,
                    access: AccessMode::Write,
                    follow: Follow::Yes,
                },
                OpenOptions::File {
                    access: AccessMode::None,
                    disposition: FileDisposition::CreateIfMissing,
                    follow: Follow::Yes,
                },
                OpenOptions::File {
                    access: AccessMode::Read,
                    disposition: FileDisposition::TruncateExisting,
                    follow: Follow::Yes,
                },
            ] {
                let result = open(
                    &generation_handle,
                    PathTarget::at(&directory, path),
                    options,
                );
                if mode.can_write() {
                    drop(result.unwrap());
                } else {
                    assert_eq!(result.unwrap_err(), AccessError::ReadOnly);
                }
            }
        }
        let edit = edit_namespace(
            &generation_handle,
            NamespaceEdit::Insert {
                destination: PathTarget::at(&directory, "child"),
                object: NewObject::Directory,
            },
        );
        if mode.can_write() {
            drop(edit.unwrap());
        } else {
            assert_eq!(edit.unwrap_err(), AccessError::ReadOnly);
        }
        assert_eq!(
            control.calls().len(),
            calls_before,
            "capability checks must precede storage IO"
        );
        control.push_close(Ok(()));
        close(OpenNode::File(file)).await.unwrap();
        control.push_close(Ok(()));
        close(OpenNode::Directory(directory)).await.unwrap();
    }
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn read_only_attribute_targets_are_rejected_before_sandbox_work() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file_with_access(&generation_handle, &control, 60, AccessMode::Read).await;
    let node = OpenNode::File(file);
    let directory =
        open_directory_with_access(&generation_handle, &control, 61, AccessMode::Read).await;

    assert_eq!(
        set_attributes(
            &generation_handle,
            Target::Open(&node),
            AttributeChanges::File {
                size: 12,
                times: TimeChanges {
                    accessed: TimeChange::Keep,
                    modified: TimeChange::Keep,
                },
            },
        )
        .unwrap_err(),
        AccessError::NotPermitted
    );
    assert!(!has_call(&control, "set_size("));
    assert!(!has_call(&control, "set_times("));
    let path = PathTarget::at(&directory, "child");
    assert_eq!(
        set_attributes(
            &generation_handle,
            Target::Path(&path, Follow::Yes),
            AttributeChanges::Times(TimeChanges {
                accessed: TimeChange::Now,
                modified: TimeChange::Keep,
            }),
        )
        .unwrap_err(),
        AccessError::ReadOnly
    );
    assert!(!has_call(&control, "set_times("));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    control.push_close(Ok(()));
    close(node).await.unwrap();
    close(OpenNode::Directory(directory)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn successful_set_size_does_not_observe_allocation() {
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(10, 1)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 61).await);
    control.push_get_attributes(Ok(SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 1,
        size: 4,
        accessed: None,
        modified: None,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    }));
    control.push_set_size(Ok(()));
    let observations_before = call_count(&control, "observe_allocation(");

    set_attributes(
        &generation_handle,
        Target::Open(&node),
        AttributeChanges::File {
            size: 12,
            times: TimeChanges {
                accessed: TimeChange::Keep,
                modified: TimeChange::Keep,
            },
        },
    )
    .unwrap()
    .await
    .unwrap();

    assert_eq!(
        call_count(&control, "observe_allocation("),
        observations_before
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(node).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn resize_postconditions_accept_desired_retry_no_effect_and_invalidate_unknown() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 62).await);
    let attributes = |size| SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 1,
        size,
        accessed: None,
        modified: None,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    };
    control.push_get_attributes(Ok(attributes(4)));
    control.push_set_size(Err(sandbox_error("set size", std::io::ErrorKind::Other)));
    control.push_get_attributes(Ok(attributes(12)));
    set_attributes(
        &generation_handle,
        Target::Open(&node),
        AttributeChanges::File {
            size: 12,
            times: TimeChanges {
                accessed: TimeChange::Keep,
                modified: TimeChange::Keep,
            },
        },
    )
    .unwrap()
    .await
    .unwrap();

    control.push_get_attributes(Ok(attributes(12)));
    control.push_set_size(Err(sandbox_error(
        "set size",
        std::io::ErrorKind::WouldBlock,
    )));
    control.push_get_attributes(Ok(attributes(12)));
    control.push_set_size(Ok(()));
    set_attributes(
        &generation_handle,
        Target::Open(&node),
        AttributeChanges::File {
            size: 20,
            times: TimeChanges {
                accessed: TimeChange::Keep,
                modified: TimeChange::Keep,
            },
        },
    )
    .unwrap()
    .await
    .unwrap();
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("set_size("))
            .count(),
        3
    );

    control.push_get_attributes(Ok(attributes(20)));
    control.push_set_size(Err(sandbox_error("set size", std::io::ErrorKind::Other)));
    control.push_get_attributes(Ok(attributes(21)));
    assert!(matches!(
        set_attributes(
            &generation_handle,
            Target::Open(&node),
            AttributeChanges::File {
                size: 30,
                times: TimeChanges {
                    accessed: TimeChange::Keep,
                    modified: TimeChange::Keep,
                },
            },
        )
        .unwrap()
        .await,
        Err(Error::RuntimeInvalidated)
    ));

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(node).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn replay_time_restoration_accepts_a_read_only_descriptor() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(
        open_file_with_access(&generation_handle, &control, 66, AccessMode::Read).await,
    );
    let timestamp = std::time::UNIX_EPOCH + Duration::from_secs(40);
    control.push_get_attributes(Ok(SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 1,
        size: 0,
        accessed: None,
        modified: None,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    }));
    control.push_set_times(Ok(()));

    restore_times(
        &generation_handle,
        Target::Open(&node),
        TimeChanges {
            accessed: TimeChange::Set(timestamp),
            modified: TimeChange::Keep,
        },
    )
    .unwrap()
    .await
    .unwrap();

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(node).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn timestamp_postconditions_preserve_keep_and_retry_only_proven_no_effect() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 63).await);
    let old_accessed = std::time::UNIX_EPOCH + Duration::from_secs(10);
    let old_modified = std::time::UNIX_EPOCH + Duration::from_secs(20);
    let requested = std::time::UNIX_EPOCH + Duration::from_secs(30);
    let attributes = |accessed, modified| SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 1,
        size: 0,
        accessed,
        modified,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    };
    control.push_get_attributes(Ok(attributes(Some(old_accessed), Some(old_modified))));
    // A would-block error proves that the times did not change, so the retry follows it without
    // a postcondition read. Only an error of unknown effect, as in the second half, reads one.
    control.push_set_times(Err(sandbox_error(
        "set times",
        std::io::ErrorKind::WouldBlock,
    )));
    control.push_set_times(Ok(()));
    set_attributes(
        &generation_handle,
        Target::Open(&node),
        AttributeChanges::Times(TimeChanges {
            accessed: TimeChange::Keep,
            modified: TimeChange::Set(requested),
        }),
    )
    .unwrap()
    .await
    .unwrap();
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("set_handle_times("))
            .count(),
        2
    );

    control.push_get_attributes(Ok(attributes(Some(old_accessed), Some(requested))));
    control.push_set_times(Err(sandbox_error("set times", std::io::ErrorKind::Other)));
    control.push_get_attributes(Ok(attributes(Some(requested), Some(requested))));
    assert!(matches!(
        set_attributes(
            &generation_handle,
            Target::Open(&node),
            AttributeChanges::Times(TimeChanges {
                accessed: TimeChange::Keep,
                modified: TimeChange::Set(old_modified),
            }),
        )
        .unwrap()
        .await,
        Err(Error::RuntimeInvalidated)
    ));

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(node).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn successful_set_times_never_observes_allocation() {
    let timestamp = std::time::UNIX_EPOCH + Duration::from_secs(40);
    let attributes = SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 1,
        size: 0,
        accessed: None,
        modified: None,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    };
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(40, 1)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 64).await);
    let observations_before = call_count(&control, "observe_allocation(");
    control.push_get_attributes(Ok(attributes.clone()));
    control.push_set_times(Ok(()));
    set_attributes(
        &generation_handle,
        Target::Open(&node),
        AttributeChanges::Times(TimeChanges {
            accessed: TimeChange::Set(timestamp),
            modified: TimeChange::Keep,
        }),
    )
    .unwrap()
    .await
    .unwrap();
    assert_eq!(
        call_count(&control, "observe_allocation("),
        observations_before
    );
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(node).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();

    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 65).await);
    let before = control
        .calls()
        .iter()
        .filter(|call| call.starts_with("observe_allocation("))
        .count();
    control.push_get_attributes(Ok(attributes));
    control.push_set_times(Ok(()));
    set_attributes(
        &generation_handle,
        Target::Open(&node),
        AttributeChanges::Times(TimeChanges {
            accessed: TimeChange::Set(timestamp),
            modified: TimeChange::Keep,
        }),
    )
    .unwrap()
    .await
    .unwrap();
    assert_eq!(
        control
            .calls()
            .iter()
            .filter(|call| call.starts_with("observe_allocation("))
            .count(),
        before
    );
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(node).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn successful_resize_ignores_unrelated_observer_failure() {
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(50, 1)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 66).await);
    control.push_get_attributes(Ok(SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 1,
        size: 4,
        accessed: None,
        modified: None,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    }));
    control.push_set_size(Ok(()));
    let observations_before = call_count(&control, "observe_allocation(");
    set_attributes(
        &generation_handle,
        Target::Open(&node),
        AttributeChanges::File {
            size: 8,
            times: TimeChanges {
                accessed: TimeChange::Keep,
                modified: TimeChange::Keep,
            },
        },
    )
    .unwrap()
    .await
    .unwrap();
    assert_eq!(
        call_count(&control, "observe_allocation("),
        observations_before
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(node).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn resize_quota_precedes_pressure_and_growth_can_use_proven_recovery() {
    let quota_recovery = ScriptedWriteRecovery::new([FilesystemWriteRecoveryOutcome::Recovered]);
    let (filesystem, control, window) = authoritative_metered_resident_with_recovery(
        ResolvedStorageLimits::Finite(limits(100, 10)),
        allocation(90, 1),
        Some(quota_recovery.handle()),
    )
    .await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 67).await);
    let attributes = |size| SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 1,
        size,
        accessed: None,
        modified: None,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    };
    control.push_get_attributes(Ok(attributes(10)));
    control.push_set_size(Err(sandbox_error(
        "set size",
        std::io::ErrorKind::StorageFull,
    )));
    control.push_get_attributes(Ok(attributes(10)));
    control.push_observe_allocation(Ok(allocation(100, 1)));
    assert!(matches!(
        set_attributes(
            &generation_handle,
            Target::Open(&node),
            AttributeChanges::File {
                size: 20,
                times: TimeChanges {
                    accessed: TimeChange::Keep,
                    modified: TimeChange::Keep,
                },
            },
        )
        .unwrap()
        .await,
        Err(Error::AgentQuota(_))
    ));
    assert_eq!(quota_recovery.calls(), 0);
    control.push_observe_allocation(Ok(allocation(100, 1)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(node).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();

    let recovery = ScriptedWriteRecovery::new([FilesystemWriteRecoveryOutcome::Recovered]);
    let (filesystem, control, window) = authoritative_metered_resident_with_recovery(
        ResolvedStorageLimits::Finite(limits(100, 10)),
        allocation(80, 1),
        Some(recovery.handle()),
    )
    .await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 68).await);
    control.push_get_attributes(Ok(attributes(10)));
    control.push_set_size(Err(sandbox_error(
        "set size",
        std::io::ErrorKind::StorageFull,
    )));
    control.push_get_attributes(Ok(attributes(10)));
    control.push_observe_allocation(Ok(allocation(80, 1)));
    control.push_set_size(Ok(()));
    control.push_observe_allocation(Ok(allocation(90, 1)));
    set_attributes(
        &generation_handle,
        Target::Open(&node),
        AttributeChanges::File {
            size: 20,
            times: TimeChanges {
                accessed: TimeChange::Keep,
                modified: TimeChange::Keep,
            },
        },
    )
    .unwrap()
    .await
    .unwrap();
    assert_eq!(recovery.calls(), 1);
    control.push_observe_allocation(Ok(allocation(90, 1)));
    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(node).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn read_only_file_and_directory_flush_skips_billing_observation() {
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(70, 2)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = OpenNode::File(
        open_file_with_access(&generation_handle, &control, 69, AccessMode::Read).await,
    );
    let directory = OpenNode::Directory(
        open_directory_with_access(&generation_handle, &control, 70, AccessMode::Read).await,
    );
    let observations_before = call_count(&control, "observe_allocation(");
    control.push_flush(Ok(()));
    flush(&generation_handle, &file, FlushLevel::Data)
        .unwrap()
        .await
        .unwrap();
    control.push_flush(Ok(()));
    flush(&generation_handle, &directory, FlushLevel::DataAndMetadata)
        .unwrap()
        .await
        .unwrap();
    let flushes: Vec<_> = control
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("flush("))
        .collect();
    assert!(flushes[0].contains("level=Data)"));
    assert!(flushes[1].contains("level=DataAndMetadata)"));
    assert_eq!(
        call_count(&control, "observe_allocation("),
        observations_before
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    control.push_close(Ok(()));
    close(file).await.unwrap();
    close(directory).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn successful_flush_is_independent_from_storage_observer_failure() {
    let (filesystem, control, window) =
        authoritative_metered_resident(ResolvedStorageLimits::Unlimited, allocation(73, 2)).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 73).await);
    control.push_flush(Ok(()));
    let observations_before = call_count(&control, "observe_allocation(");
    flush(&generation_handle, &node, FlushLevel::Data)
        .unwrap()
        .await
        .unwrap();
    assert_eq!(
        call_count(&control, "observe_allocation("),
        observations_before
    );

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(node).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
#[timeout("5s")]
async fn dropped_attribute_and_flush_observers_need_no_billing_close_coupling() {
    let (filesystem, control, window) = metered_resident().await;
    let generation_handle = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation_handle, &control, 71).await);
    control.push_get_attributes(Ok(SandboxAttributes {
        kind: SandboxObjectKind::File,
        link_count: 1,
        size: 1,
        accessed: None,
        modified: None,
        read_only: false,
        object: SandboxObjectId::scripted(0),
    }));
    control.push_set_size(Ok(()));
    let resize_gate = control.block("set_size");
    let observer = tokio::spawn(
        set_attributes(
            &generation_handle,
            Target::Open(&node),
            AttributeChanges::File {
                size: 2,
                times: TimeChanges {
                    accessed: TimeChange::Keep,
                    modified: TimeChange::Keep,
                },
            },
        )
        .unwrap(),
    );
    resize_gate.wait_started().await;
    observer.abort();
    let window_close = tokio::spawn(close_window(
        window,
        Instant::now() + Duration::from_secs(1),
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(window_close.is_finished());
    window_close.await.unwrap().unwrap();
    resize_gate.release();
    resize_gate.wait_completed().await;

    let (filesystem2, control2, window2) = metered_resident().await;
    let generation_handle2 = resident_generation_handle(&filesystem2);
    let node2 = OpenNode::File(
        open_file_with_access(&generation_handle2, &control2, 72, AccessMode::Read).await,
    );
    control2.push_flush(Ok(()));
    let flush_gate = control2.block("flush");
    let observer =
        tokio::spawn(flush(&generation_handle2, &node2, FlushLevel::DataAndMetadata).unwrap());
    flush_gate.wait_started().await;
    observer.abort();
    let close2 = tokio::spawn(close_window(
        window2,
        Instant::now() + Duration::from_secs(1),
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(close2.is_finished());
    close2.await.unwrap().unwrap();
    flush_gate.release();
    flush_gate.wait_completed().await;

    control.push_close(Ok(()));
    close(node).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
    control2.push_close(Ok(()));
    close(node2).await.unwrap();
    control2.push_delete_and_verify(Ok(()));
    delete(seal(filesystem2)).await.unwrap();
}

#[test]
fn a_host_storage_permission_failure_invalidates_the_generation() {
    for kind in [
        std::io::ErrorKind::PermissionDenied,
        std::io::ErrorKind::ReadOnlyFilesystem,
    ] {
        let error = sandbox_error("open host storage", kind);
        assert!(error.is_terminal_failure());
        let cause = classify_failure(&error, FailureFacts::default());
        assert_eq!(cause, FailureCause::TerminalInfrastructure);
        assert_eq!(
            decide_effect(cause, EffectEvidence::NoEffect, RetryBudget::new(2)),
            EffectDecision::Invalidate
        );
    }
}

#[test]
fn a_capability_escape_refusal_is_a_guest_error_without_effect() {
    let root = tempfile::tempdir().unwrap();
    let directory =
        cap_std::fs::Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
    let refusal = directory.open("../outside").unwrap_err();
    assert_eq!(refusal.kind(), std::io::ErrorKind::PermissionDenied);
    let error = FilesystemStorageError::io("open sandbox path", Some(root.path()), refusal);
    assert!(!error.is_terminal_failure());
    let cause = classify_failure(&error, FailureFacts::default());
    assert_eq!(cause, FailureCause::Guest);
    assert!(error_proves_no_effect(&error));
    assert_eq!(
        decide_effect(cause, EffectEvidence::NoEffect, RetryBudget::new(2)),
        EffectDecision::ReturnFailure(FailureCause::Guest)
    );
    assert!(matches!(classified_error(cause, error), Error::Sandbox(_)));
}

#[test]
fn cause_effect_decision_keeps_quota_pressure_and_postconditions_distinct() {
    let storage_full = sandbox_error("write", std::io::ErrorKind::StorageFull);
    assert_eq!(
        classify_failure(
            &storage_full,
            FailureFacts {
                quota_exhausted: true,
                physical_capacity_exhausted: true,
            }
        ),
        FailureCause::AgentQuota
    );
    assert_eq!(
        classify_failure(
            &storage_full,
            FailureFacts {
                quota_exhausted: false,
                physical_capacity_exhausted: true,
            }
        ),
        FailureCause::PhysicalCapacity
    );
    assert_eq!(
        decide_effect(
            FailureCause::TransientBackend,
            EffectEvidence::DesiredPostconditionSatisfied,
            RetryBudget::new(0)
        ),
        EffectDecision::Succeed
    );
    assert_eq!(
        decide_effect(
            FailureCause::TransientBackend,
            EffectEvidence::CompletedPrefix(NonZeroU64::new(2).unwrap()),
            RetryBudget::new(1)
        ),
        EffectDecision::RetryUnwrittenSuffix
    );
    assert_eq!(
        decide_effect(
            FailureCause::AgentQuota,
            EffectEvidence::NoEffect,
            RetryBudget::new(2),
        ),
        EffectDecision::ReturnFailure(FailureCause::AgentQuota)
    );
    assert_eq!(
        decide_effect(
            FailureCause::PhysicalCapacity,
            EffectEvidence::NoEffect,
            RetryBudget::new(1),
        ),
        EffectDecision::ReclaimCapacityThenRetry
    );
    assert_eq!(
        decide_effect(
            FailureCause::TerminalInfrastructure,
            EffectEvidence::CompletedPrefix(NonZeroU64::new(2).unwrap()),
            RetryBudget::new(2),
        ),
        EffectDecision::Invalidate
    );
}

#[test]
fn native_permission_errors_and_broken_storage_are_terminal() {
    assert!(invalidates_generation(&sandbox_error(
        "refused",
        std::io::ErrorKind::PermissionDenied
    )));
    assert_eq!(
        decide_effect(
            FailureCause::TerminalInfrastructure,
            EffectEvidence::NoEffect,
            RetryBudget::new(2),
        ),
        EffectDecision::Invalidate
    );
    assert!(matches!(
        classified_error(FailureCause::Guest, missing("guest error")),
        Error::Sandbox(_)
    ));
    assert!(invalidates_generation(&sandbox_error(
        "remount",
        std::io::ErrorKind::ReadOnlyFilesystem
    )));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod source_probe_error {
    use super::*;

    pub(super) fn raw_error() -> Option<FilesystemStorageError> {
        Some(FilesystemStorageError::io(
            "source proof",
            Some(Path::new("source")),
            std::io::Error::from_raw_os_error(libc::EIO),
        ))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod source_probe_error {
    use super::FilesystemStorageError;

    pub(super) fn raw_error() -> Option<FilesystemStorageError> {
        None
    }
}

#[cfg(unix)]
mod native_permissions {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use test_r::test;

    pub(super) fn assert_initial_modes(root: &Path) {
        assert_eq!(
            std::fs::metadata(root.join("read-only"))
                .unwrap()
                .permissions()
                .mode()
                & 0o222,
            0
        );
        assert_ne!(
            std::fs::metadata(root.join("read-write"))
                .unwrap()
                .permissions()
                .mode()
                & 0o200,
            0
        );
    }

    #[test]
    fn native_permission_errno_invalidates_the_generation_and_proves_no_effect() {
        [libc::EACCES, libc::EPERM].into_iter().for_each(|errno| {
            let refused = || {
                FilesystemStorageError::io(
                    "refused",
                    None,
                    std::io::Error::from_raw_os_error(errno),
                )
            };
            assert!(refused().is_terminal_failure(), "errno {errno}");
            assert!(invalidates_generation(&refused()), "errno {errno}");
            assert_eq!(refused().io_error().unwrap().raw_os_error(), Some(errno));
            assert_eq!(
                classify_failure(&refused(), FailureFacts::default()),
                FailureCause::TerminalInfrastructure,
                "errno {errno}"
            );
            assert!(error_proves_no_effect(&refused()), "errno {errno}");
            assert!(
                matches!(
                    classified_error(FailureCause::TerminalInfrastructure, refused()),
                    Error::RuntimeInvalidated
                ),
                "errno {errno}"
            );
        });
    }
}

#[cfg(not(unix))]
mod native_permissions {
    pub(super) fn assert_initial_modes(_root: &std::path::Path) {}
}

#[cfg(target_os = "linux")]
mod broken_storage {
    use super::*;
    use test_r::test;

    #[test]
    fn broken_storage_errno_invalidates_the_generation() {
        [libc::EIO, libc::ESTALE, libc::ENODEV]
            .into_iter()
            .for_each(|errno| {
                assert!(
                    invalidates_generation(&FilesystemStorageError::io(
                        "broken",
                        None,
                        std::io::Error::from_raw_os_error(errno)
                    )),
                    "errno {errno}"
                );
            });
    }
}

#[test]
fn namespace_pre_postcondition_evidence_requires_the_expected_transition() {
    let absent_insert = InsertPostcondition {
        path: NamespacePathState::Absent,
        desired: false,
    };
    let desired_insert = InsertPostcondition {
        path: NamespacePathState::Present(sandbox_attributes(SandboxObjectKind::Directory)),
        desired: true,
    };
    assert_eq!(
        insert_postcondition_evidence(&absent_insert, &desired_insert),
        EffectEvidence::DesiredPostconditionSatisfied
    );
    assert_eq!(
        insert_postcondition_evidence(&desired_insert, &desired_insert),
        EffectEvidence::NoEffect
    );

    let absent = NamespacePathState::Absent;
    let present = NamespacePathState::Present(sandbox_attributes(SandboxObjectKind::File));
    assert_eq!(
        hard_link_postcondition_evidence(&absent, &present),
        EffectEvidence::Unknown {
            known_completed_prefix: 0
        }
    );
    assert_eq!(
        hard_link_postcondition_evidence(&present, &present),
        EffectEvidence::NoEffect
    );
    assert_eq!(
        remove_postcondition_evidence(&absent, &absent, ObjectKind::File),
        EffectEvidence::NoEffect
    );
    assert_eq!(
        remove_postcondition_evidence(&present, &absent, ObjectKind::File),
        EffectEvidence::DesiredPostconditionSatisfied
    );
}

proptest! {
    #[test]
    fn limit_transition_requires_unload_exactly_when_allocation_exceeds_a_limit(
        byte_limit in 0_u64..u64::MAX,
        object_limit in 0_u64..u64::MAX,
        byte_relation in 0_u8..3,
        object_relation in 0_u8..3,
    ) {
        let level = |limit: u64, relation| match relation {
            0 => limit.saturating_sub(1),
            1 => limit,
            2 => limit + 1,
            _ => unreachable!(),
        };
        let allocated_bytes = level(byte_limit, byte_relation);
        let filesystem_objects = level(object_limit, object_relation);
        let expected = if allocated_bytes > byte_limit || filesystem_objects > object_limit {
            LimitDecision::MustUnload
        } else {
            LimitDecision::Resident
        };
        prop_assert_eq!(
            decide_limit_transition(
                allocation(allocated_bytes, filesystem_objects),
                limits(byte_limit, object_limit),
            ),
            expected
        );
    }

    #[test]
    fn move_postcondition_decision_uses_only_decisive_namespace_facts(
        source_existed in any::<bool>(),
        source_exists_after in any::<bool>(),
        destination_exists_after in any::<bool>(),
    ) {
        let state = |present| if present {
            NamespacePathState::Present(sandbox_attributes(SandboxObjectKind::File))
        } else {
            NamespacePathState::Absent
        };
        let expected = if source_existed && !source_exists_after && destination_exists_after {
            EffectEvidence::DesiredPostconditionSatisfied
        } else if !source_existed || source_exists_after {
            EffectEvidence::NoEffect
        } else {
            EffectEvidence::Unknown { known_completed_prefix: 0 }
        };

        prop_assert_eq!(
            move_postcondition_evidence(
                &state(source_existed),
                &state(source_exists_after),
                &state(destination_exists_after),
            ),
            expected
        );
    }

    #[test]
    fn resize_postcondition_decision_is_exact(
        before in any::<u64>(),
        requested in any::<u64>(),
        observed in any::<u64>(),
    ) {
        let expected = if observed == requested {
            EffectEvidence::DesiredPostconditionSatisfied
        } else if observed == before {
            EffectEvidence::NoEffect
        } else {
            EffectEvidence::Unknown { known_completed_prefix: 0 }
        };
        prop_assert_eq!(
            resize_postcondition_evidence(before, observed, requested),
            expected
        );
    }

    #[test]
    fn explicit_timestamp_postcondition_requires_set_values_and_preserved_keep(
        before_accessed in any::<u32>(),
        before_modified in any::<u32>(),
        requested_modified in any::<u32>(),
        observed_accessed in any::<u32>(),
        observed_modified in any::<u32>(),
    ) {
        let time = |seconds| Some(std::time::UNIX_EPOCH + Duration::from_secs(u64::from(seconds)));
        let before = SandboxAttributes {
            kind: SandboxObjectKind::File,
            link_count: 1,
            size: 0,
            accessed: time(before_accessed),
            modified: time(before_modified),
            read_only: false,
            object: SandboxObjectId::scripted(0),
        };
        let observed = SandboxAttributes {
            accessed: time(observed_accessed),
            modified: time(observed_modified),
            ..before.clone()
        };
        let requested = TimeChanges {
            accessed: TimeChange::Keep,
            modified: TimeChange::Set(time(requested_modified).unwrap()),
        };
        let expected = if observed_accessed == before_accessed
            && observed_modified == requested_modified
        {
            EffectEvidence::DesiredPostconditionSatisfied
        } else if observed_accessed == before_accessed
            && observed_modified == before_modified
        {
            EffectEvidence::NoEffect
        } else {
            EffectEvidence::Unknown { known_completed_prefix: 0 }
        };
        prop_assert_eq!(
            timestamp_postcondition_evidence(
                &before,
                &observed,
                requested,
                (
                    std::time::UNIX_EPOCH,
                    std::time::UNIX_EPOCH + Duration::from_secs(u64::from(u32::MAX)),
                ),
            ),
            expected
        );
    }

    #[test]
    fn unknown_effect_always_invalidates(prefix in any::<u64>(), retries in any::<u8>()) {
        prop_assert_eq!(
            decide_effect(
                FailureCause::Guest,
                EffectEvidence::Unknown { known_completed_prefix: prefix },
                RetryBudget::new(retries),
            ),
            EffectDecision::Invalidate
        );
    }

    #[test]
    fn write_prefix_partition_and_position_are_exact(
        bytes in prop::collection::vec(any::<u8>(), 0..256),
        initial in 0_u64..u64::MAX / 2,
        completed_seed in any::<usize>(),
    ) {
        let completed = completed_seed % (bytes.len() + 1);
        let bytes = Bytes::from(bytes);
        let (placement, suffix) = unwritten_write_suffix(
            WritePlacement::At(initial),
            &bytes,
            completed as u64,
        )
        .unwrap();

        prop_assert_eq!(suffix.as_ref(), &bytes[completed..]);
        prop_assert_eq!(
            placement,
            SandboxWritePlacement::At(initial + completed as u64)
        );
        prop_assert_eq!(completed + suffix.len(), bytes.len());
    }

    #[test]
    fn advancing_completed_prefix_never_reintroduces_written_bytes(
        bytes in prop::collection::vec(any::<u8>(), 1..256),
        first_seed in any::<usize>(),
        second_seed in any::<usize>(),
    ) {
        let first = first_seed % (bytes.len() + 1);
        let second = first + second_seed % (bytes.len() - first + 1);
        let bytes = Bytes::from(bytes);
        let (_, first_suffix) = unwritten_write_suffix(WritePlacement::Append, &bytes, first as u64).unwrap();
        let (_, second_suffix) = unwritten_write_suffix(WritePlacement::Append, &bytes, second as u64).unwrap();

        prop_assert_eq!(first_suffix.as_ref(), &bytes[first..]);
        prop_assert_eq!(second_suffix.as_ref(), &bytes[second..]);
        prop_assert!(second_suffix.len() <= first_suffix.len());
    }
}

#[test]
#[timeout("5s")]
async fn interrupted_guest_observation_retains_started_call_and_drain() {
    let (filesystem, control, _) = resident(Err(unsupported_allocation())).await;
    let generation = resident_generation_handle(&filesystem);
    let node = OpenNode::File(open_file(&generation, &control, 620).await);
    control.push_flush(Ok(()));
    control.push_close(Ok(()));
    control.push_delete_and_verify(Ok(()));
    let gate = control.block("flush");
    let call = flush(&generation, &node, FlushLevel::DataAndMetadata).unwrap();
    let (stop, receive) = tokio::sync::oneshot::channel();
    let observer = tokio::spawn(crate::wasi_filesystem::observe_filesystem_operation(
        async { receive.await.unwrap() },
        call,
    ));
    gate.wait_started().await;
    let kind =
        golem_common::model::InterruptKind::Suspend(golem_common::model::Timestamp::now_utc());
    stop.send(kind).unwrap();
    assert_eq!(observer.await.unwrap().unwrap_err(), kind);
    drop(node);
    let mut deletion = tokio::spawn(delete(seal(filesystem)));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut deletion)
            .await
            .is_err()
    );
    assert!(!has_call(&control, "delete_and_verify("));
    gate.release();
    gate.wait_completed().await;
    deletion.await.unwrap().unwrap();
    assert_eq!(call_count(&control, "flush("), 1);
    assert_eq!(call_count(&control, "close("), 1);
    assert_eq!(call_count(&control, "delete_and_verify("), 1);
}

// The module reads the permission bits, the inode identity and the hard-link counts of a
// captured tree, and its model of a tree carries them, so all of it is Unix-only.
#[cfg(unix)]
mod capture_and_baseline;

#[test]
fn a_change_of_a_read_only_file_is_refused_and_a_change_of_another_object_is_not() {
    assert!(matches!(
        refuse_read_only_change(true),
        Err(Error::Access(AccessError::NotPermitted))
    ));
    assert!(refuse_read_only_change(false).is_ok());
}

/// Gives a resident filesystem on storage with `accounting` that reports no usage, with
/// `pressure_recovery`, and the window of its resource usage.
async fn resident_with_accounting(
    accounting: AgentAccounting,
    pressure_recovery: Option<FilesystemWriteRecovery>,
) -> (
    TestAgentFilesystem<Resident>,
    ScriptedSandboxFilesystemControl,
    ResourceUsageMeteringWindow,
) {
    let (filesystem, control, entry) = bound_reconstructing_with_accounting(
        ResolvedStorageLimits::Unlimited,
        pressure_recovery,
        accounting,
    )
    .await;
    let filesystem = materialize_baseline(
        filesystem,
        no_initial_files().await,
        None::<std::convert::Infallible>,
    )
    .await
    .unwrap();
    let filesystem = finish_replay(filesystem).await.unwrap();
    control.push_observe_allocation(Err(unsupported_allocation()));
    let filesystem = finish_reconstruction(filesystem).await.unwrap();
    control.push_observe_allocation(Err(unsupported_allocation()));
    let window = open_resource_usage_window(&filesystem, permit(&entry).await)
        .await
        .unwrap();
    (filesystem, control, window)
}

#[test]
async fn a_full_volume_without_quotas_runs_pressure_recovery_and_retries_the_write() {
    let recovery = ScriptedWriteRecovery::new([FilesystemWriteRecoveryOutcome::Recovered]);
    let (filesystem, control, window) =
        resident_with_accounting(AgentAccounting::Unaccounted, Some(recovery.handle())).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 48).await;
    control.push_write(Ok(SandboxWriteAttempt::failed(
        0,
        sandbox_error("write", std::io::ErrorKind::StorageFull),
    )));
    control.push_observe_allocation(Err(unsupported_allocation()));
    control.push_write(Ok(SandboxWriteAttempt::completed(4)));

    assert_eq!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"full"),
        )
        .unwrap()
        .await
        .unwrap(),
        WriteResult { written: 4 }
    );
    assert_eq!(recovery.calls(), 1);
    assert_eq!(call_count(&control, "write("), 2);

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn a_full_volume_without_quotas_and_without_pressure_keeps_the_write_failure() {
    let recovery = ScriptedWriteRecovery::new([FilesystemWriteRecoveryOutcome::NotUnderPressure]);
    let (filesystem, control, window) =
        resident_with_accounting(AgentAccounting::Unaccounted, Some(recovery.handle())).await;
    let generation_handle = resident_generation_handle(&filesystem);
    let file = open_file(&generation_handle, &control, 49).await;
    control.push_write(Ok(SandboxWriteAttempt::failed(
        0,
        sandbox_error("write", std::io::ErrorKind::StorageFull),
    )));
    control.push_observe_allocation(Err(unsupported_allocation()));

    assert!(matches!(
        write(
            &generation_handle,
            &file,
            WritePlacement::At(0),
            Bytes::from_static(b"full"),
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(_))
    ));
    assert_eq!(recovery.calls(), 1);
    assert_eq!(call_count(&control, "write("), 1);

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_close(Ok(()));
    close(OpenNode::File(file)).await.unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

#[test]
async fn a_full_development_volume_with_an_unknown_effect_keeps_an_unclassified_failure() {
    let recovery = ScriptedWriteRecovery::new([FilesystemWriteRecoveryOutcome::Recovered]);
    let (filesystem, control, window) =
        resident_with_accounting(AgentAccounting::Development, Some(recovery.handle())).await;
    let generation_handle = resident_generation_handle(&filesystem);
    control.push_get_attributes(Ok(sandbox_attributes(SandboxObjectKind::File)));
    control.push_get_attributes(Err(sandbox_error(
        "rename source after",
        std::io::ErrorKind::Other,
    )));
    control.push_get_attributes(Err(sandbox_error(
        "rename destination after",
        std::io::ErrorKind::NotFound,
    )));
    control.push_rename(Err(sandbox_error(
        "rename",
        std::io::ErrorKind::StorageFull,
    )));
    control.push_observe_allocation(Err(unsupported_allocation()));

    assert!(matches!(
        edit_namespace(
            &generation_handle,
            NamespaceEdit::Move {
                source: PathTarget::at_root(&generation_handle, "source").unwrap(),
                destination: PathTarget::at_root(&generation_handle, "destination").unwrap(),
            },
        )
        .unwrap()
        .await,
        Err(Error::Sandbox(_))
    ));
    assert_eq!(recovery.calls(), 0);
    assert_eq!(call_count(&control, "rename("), 1);
    let admitted = open(
        &generation_handle,
        PathTarget::at_root(&generation_handle, "still-valid").unwrap(),
        OpenOptions::Existing {
            expected: ObjectKind::File,
            access: AccessMode::Read,
            follow: Follow::Yes,
        },
    )
    .expect("a full development volume invalidated the generation");
    drop(admitted);

    close_window(window, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    control.push_delete_and_verify(Ok(()));
    delete(seal(filesystem)).await.unwrap();
}

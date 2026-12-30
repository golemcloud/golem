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

use super::replay_state::{OrderingPointReplay, ReplayDeliveryBarrier};
use super::*;
use crate::worker::suspension::GuestBlockWaiter;
use golem_common::base_model::path::escape_file_path;

/// Lists the node at `path` in the filesystem generation of `generation_handle`: the node itself for
/// a file, its entries for a directory. Symlinks are followed.
pub async fn get_file_system_node<Adapter: crate::filesystem::sandbox::SandboxFilesystemAdapter>(
    generation_handle: &FilesystemGenerationHandle<Adapter>,
    path: &CanonicalFilePath,
) -> Result<GetFileSystemNodeResult, WorkerExecutorError> {
    use crate::services::agent_filesystem as agent_fs;

    let relative = PathBuf::from(path.to_rel_string());
    let target = agent_fs::PathTarget::at_root(generation_handle, relative.clone())
        .map_err(|error| filesystem_read_error(path, error))?;
    let attributes = match agent_fs::attributes(
        generation_handle,
        agent_fs::Target::Path(&target, agent_fs::Follow::Yes),
    )
    .map_err(|error| filesystem_read_error(path, error))?
    .await
    {
        Ok(attributes) => attributes,
        Err(error) if filesystem_error_is_not_found(&error) => {
            return Ok(GetFileSystemNodeResult::NotFound);
        }
        Err(error) => return Err(filesystem_read_error(path, error)),
    };

    if attributes.kind == agent_fs::ObjectKind::File {
        return Ok(GetFileSystemNodeResult::File(component_file_node(
            relative, attributes,
        )?));
    }
    if attributes.kind != agent_fs::ObjectKind::Directory {
        return Ok(GetFileSystemNodeResult::NotFound);
    }

    let opened = agent_fs::open(
        generation_handle,
        target,
        agent_fs::OpenOptions::Existing {
            expected: agent_fs::ObjectKind::Directory,
            access: agent_fs::AccessMode::Read,
            follow: agent_fs::Follow::Yes,
        },
    )
    .map_err(|error| filesystem_read_error(path, error))?
    .await;
    // The listing runs beside invocations, which may remove the directory meanwhile.
    let opened = match opened {
        Ok(opened) => opened,
        Err(error) if filesystem_error_is_not_found(&error) => {
            return Ok(GetFileSystemNodeResult::NotFound);
        }
        Err(error) => return Err(filesystem_read_error(path, error)),
    };
    let agent_fs::OpenNode::Directory(directory) = opened.node else {
        return Err(filesystem_read_error(
            path,
            "the directory open returned a node that is not a directory",
        ));
    };
    let entries = agent_fs::list_directory(generation_handle, &directory)
        .map_err(|error| filesystem_read_error(path, error))?
        .await
        .map_err(|error| filesystem_read_error(path, error))?;
    let mut result = Vec::with_capacity(entries.len());
    for entry in entries {
        let entry_relative = relative.join(&entry.name);
        let entry_target = agent_fs::PathTarget::at_root(generation_handle, entry_relative.clone())
            .map_err(|error| filesystem_read_error(path, error))?;
        let attributes = match agent_fs::attributes(
            generation_handle,
            agent_fs::Target::Path(&entry_target, agent_fs::Follow::Yes),
        )
        .map_err(|error| filesystem_read_error(path, error))?
        .await
        {
            Ok(attributes) => attributes,
            // An invocation removed the entry after the directory was read.
            Err(error) if filesystem_error_is_not_found(&error) => continue,
            Err(error) => return Err(filesystem_read_error(path, error)),
        };
        result.push(component_file_node(entry_relative, attributes)?);
    }
    Ok(GetFileSystemNodeResult::Ok(result))
}

fn filesystem_error_is_not_found(error: &crate::services::agent_filesystem::Error) -> bool {
    matches!(
        error,
        crate::services::agent_filesystem::Error::Sandbox(source)
            if source.io_error().is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    )
}

fn filesystem_read_error(path: &CanonicalFilePath, error: impl Display) -> WorkerExecutorError {
    WorkerExecutorError::FileSystemError {
        path: path.to_string(),
        reason: error.to_string(),
    }
}

pub(in crate::durable_host) fn component_file_node(
    relative: PathBuf,
    attributes: crate::services::agent_filesystem::Attributes,
) -> Result<ComponentFileSystemNode, WorkerExecutorError> {
    use crate::services::agent_filesystem as agent_fs;

    let name = relative
        .file_name()
        .map(|name| escape_file_path(name.as_encoded_bytes()))
        .unwrap_or_else(|| "/".to_string());
    let last_modified = attributes.modified.unwrap_or(SystemTime::UNIX_EPOCH);
    let details = match attributes.kind {
        agent_fs::ObjectKind::File => ComponentFileSystemNodeDetails::File {
            size: attributes.size,
            permissions: if attributes.read_only {
                golem_common::model::component::AgentFilePermissions::ReadOnly
            } else {
                golem_common::model::component::AgentFilePermissions::ReadWrite
            },
        },
        agent_fs::ObjectKind::Directory | agent_fs::ObjectKind::Symlink => {
            ComponentFileSystemNodeDetails::Directory
        }
    };
    Ok(ComponentFileSystemNode {
        name,
        last_modified,
        details,
    })
}

/// Whether the durable call that a filesystem effect belongs to was recorded. Only the effect of
/// a recorded call can have a recorded ordering point, and the effect of a call that durability
/// does not record (in snapshotting mode) takes no ordering point.
#[derive(Clone, Copy)]
pub enum EffectHistory {
    Live,
    Recorded,
    Unpersisted,
}

/// When an ordered filesystem effect may start.
#[derive(Clone, Copy)]
pub enum EffectRelease {
    /// The effect of an accessor call is an async event of the guest: it waits for a guest block
    /// that `GuestBlockWaiter`, the import that runs it, may use.
    AtGuestBlock(GuestBlockWaiter),
    /// The effect of a host call that holds the Store until it returns, such as every Preview 2
    /// call: no guest block can happen while it runs, so the effect waits only for its place in
    /// the order.
    InStoreHoldingCall,
}

/// The order of the filesystem effects of an agent. Every Store of the agent shares its
/// filesystem, so an effect that reads or changes it takes a place in one order: live, the
/// effect appends a `FilesystemOrderingPoint` hint when it starts and holds the order of the
/// filesystem generation until it ends; replay runs it at that hint. The effects of overlapping
/// invocations and of their tool bodies then replay in the order in which they ran.
#[derive(Clone)]
pub struct FilesystemOrder {
    runtime: Option<Arc<crate::worker::suspension::RuntimeStore>>,
    release: EffectRelease,
    oplog: Arc<dyn Oplog>,
    replay_state: ReplayState,
    generation_handle: FilesystemGenerationHandle,
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// The order for an effect that starts at `release`.
    pub fn filesystem_order(&self, release: EffectRelease) -> FilesystemOrder {
        FilesystemOrder {
            runtime: self.runtime_suspension.clone(),
            release,
            oplog: self.state.oplog.clone(),
            replay_state: self.state.replay_state.clone(),
            generation_handle: self.filesystem_generation_handle(),
        }
    }
}

impl FilesystemOrder {
    /// The order for an effect that the owner of an entity runs outside every Store.
    pub(crate) fn outside_stores(
        oplog: Arc<dyn Oplog>,
        replay_state: ReplayState,
        generation_handle: FilesystemGenerationHandle,
    ) -> Self {
        Self {
            runtime: None,
            release: EffectRelease::InStoreHoldingCall,
            oplog,
            replay_state,
            generation_handle,
        }
    }

    /// Runs `effect` at the ordering point `point` of the filesystem call whose `Start` is
    /// `anchor`.
    ///
    /// The effect of an accessor call is an async event of the guest, so it first waits for the
    /// next guest block that its import may use, live and in replay; the effect of a host call
    /// that holds the Store does not (see [`EffectRelease`]). The wait runs in the host call, which the Store's event loop
    /// polls: only a waiter that the loop polls makes the loop report a new block. Live, the
    /// effect then waits for the effects that started before it and appends its ordering point
    /// when it starts. Replay waits until its recorded ordering point is at the cursor's head
    /// and holds the cursor there until the effect ends. An effect of a recorded call without a
    /// recorded ordering point started after the recorded history, so it runs live once replay
    /// reached the natural tail.
    ///
    /// From its ordering point to its end the effect runs as a task of its own, with no await
    /// in the host call between the point and the task, so a guest that drops the call never
    /// leaves an ordering point without its effect.
    pub async fn run<T: Send + 'static>(
        self,
        anchor: OplogIndex,
        point: u64,
        history: EffectHistory,
        effect: impl Future<Output = T> + Send + 'static,
    ) -> Result<T, WorkerExecutorError> {
        if !matches!(history, EffectHistory::Unpersisted) {
            self.await_guest_block().await;
        }
        let place = self.place(anchor, point, history).await?;
        // The effect task can still fail to start, but its ordering point is then in the history.
        // The removal of the private directories of the tool must not depend on which happens.
        if let Some(view) = self.generation_handle.tool_view() {
            view.record_effect();
        }
        let order = self.generation_handle.effect_order();
        let task = match place {
            PointPlace::Recorded(barrier) => tokio::spawn(async move {
                let Ok(order) = order.await else {
                    barrier.fail_with(filesystem_gone());
                    return Err(filesystem_gone());
                };
                let result = effect.await;
                drop(order);
                barrier.acknowledge();
                Ok(result)
            }),
            unrecorded => {
                let order = order.await.map_err(|_| filesystem_gone())?;
                let append = unrecorded.reached();
                tokio::spawn(async move {
                    append.await?;
                    let result = effect.await;
                    drop(order);
                    Ok(result)
                })
            }
        };
        task.await.map_err(|error| {
            WorkerExecutorError::runtime(format!("a filesystem effect task failed: {error}"))
        })?
    }

    /// Waits for the place where the guest receives a result of a filesystem stream: the
    /// ordering point `point` of the filesystem call whose `Start` is `anchor`, such as a read
    /// chunk or a write acknowledgement after its effect.
    ///
    /// A result reaches the guest as an async event, so live it waits for a guest block, and
    /// [`FilesystemDelivery::delivered`] records the ordering point. Replay waits until the
    /// recorded ordering point is at the cursor's head, holds the cursor there, and then waits
    /// for a guest block; `delivered` releases the cursor. A delivery without a recorded
    /// ordering point took place after the recorded history, so it waits until replay reached
    /// the natural tail and then takes place live.
    pub async fn delivery(
        &self,
        anchor: OplogIndex,
        point: u64,
        history: EffectHistory,
    ) -> Result<FilesystemDelivery, WorkerExecutorError> {
        let place = self.place(anchor, point, history).await?;
        if !matches!(place, PointPlace::Unpersisted) {
            self.await_guest_block().await;
        }
        Ok(FilesystemDelivery(place))
    }

    /// Where the ordering point `point` of the filesystem call whose `Start` is `anchor` takes
    /// place: in replay, this waits until its recorded marker is at the cursor's head, or until
    /// replay reached the natural tail when it has no marker.
    async fn place(
        &self,
        anchor: OplogIndex,
        point: u64,
        history: EffectHistory,
    ) -> Result<PointPlace, WorkerExecutorError> {
        let live = || PointPlace::Live {
            oplog: self.oplog.clone(),
            anchor,
            point,
        };
        Ok(match history {
            EffectHistory::Unpersisted => PointPlace::Unpersisted,
            EffectHistory::Live => live(),
            EffectHistory::Recorded => match self
                .replay_state
                .await_filesystem_ordering_point(anchor, point)
                .await?
            {
                OrderingPointReplay::Recorded(barrier) => PointPlace::Recorded(barrier),
                // A never-live fork replays, and then ends. It appends nothing to its history.
                OrderingPointReplay::Live if self.replay_state.is_never_live() => {
                    PointPlace::Unpersisted
                }
                OrderingPointReplay::Live => live(),
            },
        })
    }

    /// Waits for a guest block that the effect's release may use (see [`EffectRelease`]).
    async fn await_guest_block(&self) {
        if let (Some(runtime), EffectRelease::AtGuestBlock(waiter)) = (&self.runtime, self.release)
        {
            runtime.await_guest_blocked(waiter).await;
        }
    }
}

/// The place where the guest receives a result of a filesystem stream, from
/// [`FilesystemOrder::delivery`].
pub struct FilesystemDelivery(PointPlace);

impl FilesystemDelivery {
    /// The result was handed to the guest: live appends the ordering point, replay releases the
    /// cursor. The returned future reports the append; await it before the next ordering point
    /// of the call.
    pub fn delivered(
        self,
    ) -> impl Future<Output = Result<(), WorkerExecutorError>> + Send + 'static {
        self.0.reached()
    }
}

/// Where an ordering point takes place.
enum PointPlace {
    /// Live: reaching the point appends its `FilesystemOrderingPoint`.
    Live {
        oplog: Arc<dyn Oplog>,
        anchor: OplogIndex,
        point: u64,
    },
    /// At its recorded marker, which the cursor consumed and holds until the point is reached.
    Recorded(ReplayDeliveryBarrier),
    /// In a call that durability does not record, or after the history of a never-live fork:
    /// nothing is appended or consumed.
    Unpersisted,
}

impl PointPlace {
    /// The point is reached: live appends its marker, replay releases the cursor. The returned
    /// future reports the append.
    fn reached(self) -> impl Future<Output = Result<(), WorkerExecutorError>> + Send + 'static {
        let append = match self {
            Self::Live {
                oplog,
                anchor,
                point,
            } => Some(oplog.enqueue_add(OplogEntry::FilesystemOrderingPoint {
                timestamp: Timestamp::now_utc(),
                anchor,
                point,
            })),
            Self::Recorded(barrier) => {
                barrier.acknowledge();
                None
            }
            Self::Unpersisted => None,
        };
        async move {
            if let Some(append) = append {
                append.await?;
            }
            Ok(())
        }
    }
}

/// The generation of the filesystem ended or is invalid. An agent that goes on has to be rebuilt on
/// a new one, which is not a failure of its invocation.
pub(crate) fn filesystem_gone() -> WorkerExecutorError {
    WorkerExecutorError::recovery_required("the filesystem of the agent is gone")
}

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

//! Recipes of the filesystem resources: P2 and P3 descriptors and P2 directory entry streams.
//!
//! A preopen is identified by its guest path and its access: the restore takes the preopen of
//! the fresh context, and a preopen of other access is a miss. Any other descriptor is
//! identified by its guest path and access: replay opens it again at its place in the
//! filesystem order, and the restore opens the same path in the filesystem that the image is
//! paired with. The two open the same object only when the path still names the object the
//! descriptor holds, so a capture checks this and declines otherwise, for example after the file
//! was renamed or unlinked while it was open.
//!
//! A directory entry stream holds the entries that its `read-directory` listed and the guest
//! has not read yet; replay lists them again at the same ordering point.

use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{
    CaptureScope, Copies, Recipe, Recorded, declined, decode, delete,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::services::agent_filesystem::{
    self as agent_filesystem, AccessMode, Follow, ObjectKind, OpenNode, OpenOptions, PathTarget,
};
use crate::wasi_filesystem::{
    AgentDescriptor, delete_agent_descriptor, get_agent_descriptor, push_agent_descriptor,
};
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use futures::future::BoxFuture;
use std::path::PathBuf;
use std::sync::Arc;
use wasmtime::component::{Resource, ResourceType};
use wasmtime_wasi::p2::ReaddirIterator;
use wasmtime_wasi::p2::bindings::filesystem::types::{
    Descriptor, DescriptorType, DirectoryEntry, DirectoryEntryStream,
};

/// What a descriptor is, for its recreation.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub(crate) enum DescriptorRecord {
    /// The preopen of the agent's filesystem root, at the guest path `path`.
    Preopen { path: String, access: u8 },
    /// A descriptor that the guest opened at `path`, relative to the root.
    Opened {
        path: String,
        directory: bool,
        access: u8,
    },
}

fn access_code(access: AccessMode) -> u8 {
    match access {
        AccessMode::None => 0,
        AccessMode::Read => 1,
        AccessMode::ReadAndSetTimes => 2,
        AccessMode::Write => 3,
        AccessMode::ReadWrite => 4,
    }
}

fn access_mode(code: u8) -> Result<AccessMode, String> {
    Ok(match code {
        0 => AccessMode::None,
        1 => AccessMode::Read,
        2 => AccessMode::ReadAndSetTimes,
        3 => AccessMode::Write,
        4 => AccessMode::ReadWrite,
        other => return Err(format!("the record names an unknown access mode {other}")),
    })
}

/// Opens `path` from the root as an existing object of `kind` with `access`.
async fn open_from_root<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    path: &str,
    kind: ObjectKind,
    access: AccessMode,
) -> Result<OpenNode, String> {
    let root = ctx.filesystem_preopen();
    let target = root.with_node(|node| match node {
        OpenNode::Directory(directory) => Ok(PathTarget::at(directory, path)),
        OpenNode::File(_) => Err("the filesystem preopen is not a directory".to_string()),
    })?;
    let options = OpenOptions::Existing {
        expected: kind,
        access,
        follow: Follow::Yes,
    };
    let generation_handle = ctx.filesystem_generation_handle();
    generation_handle
        .call_when_ready(|handle| agent_filesystem::open(handle, target.clone(), options))
        .await
        .map(|opened| opened.node)
        .map_err(|error| format!("{path} does not open: {error}"))
}

/// Records `descriptor`. A descriptor whose path no longer names the object it holds declines.
pub(crate) async fn record_descriptor<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    descriptor: &AgentDescriptor,
) -> Result<DescriptorRecord, Decline> {
    let (kind, access) = descriptor.with_node(|node| (node.kind(), node.access()));
    let path = descriptor
        .path()
        .to_str()
        .ok_or_else(|| Decline("the descriptor's path is not UTF-8".to_string()))?
        .to_string();
    if Arc::ptr_eq(&descriptor.node, &ctx.filesystem_preopen().node) {
        return Ok(DescriptorRecord::Preopen {
            path,
            access: access_code(access),
        });
    }
    let reopened = open_from_root(ctx, &path, kind, access)
        .await
        .map_err(declined)?;
    let generation_handle = ctx.filesystem_generation_handle();
    let same = descriptor
        .with_node(|node| agent_filesystem::is_same_object(&generation_handle, node, &reopened))
        .map_err(declined)?
        .await
        .map_err(declined)?;
    if !same {
        return Err(Decline(format!(
            "{path} names another object than the descriptor opened at it"
        )));
    }
    Ok(DescriptorRecord::Opened {
        path,
        directory: kind == ObjectKind::Directory,
        access: access_code(access),
    })
}

/// Recreates the descriptor of `record` in `ctx`.
pub(crate) async fn recreate_descriptor<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    record: &DescriptorRecord,
) -> Result<AgentDescriptor, String> {
    match record {
        DescriptorRecord::Preopen { path, access } => {
            let preopen = ctx.filesystem_preopen();
            if preopen.path() != std::path::Path::new(path) {
                return Err(format!(
                    "the preopen is at {}, not at {path}",
                    preopen.path().display()
                ));
            }
            let found = preopen.with_node(|node| node.access());
            if found != access_mode(*access)? {
                return Err(format!(
                    "the preopen has the access {found:?}, not the recorded one"
                ));
            }
            Ok(preopen)
        }
        DescriptorRecord::Opened {
            path,
            directory,
            access,
        } => {
            let kind = if *directory {
                ObjectKind::Directory
            } else {
                ObjectKind::File
            };
            let node = open_from_root(ctx, path, kind, access_mode(*access)?).await?;
            Ok(AgentDescriptor::new(node, PathBuf::from(path)))
        }
    }
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(DescriptorRecipe));
    recipes.push(Box::new(DirectoryEntryStreamRecipe));
}

struct DescriptorRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for DescriptorRecipe {
    fn name(&self) -> &'static str {
        "wasi:filesystem/descriptor"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<Descriptor>()
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let descriptor = get_agent_descriptor(ctx, &Resource::<Descriptor>::new_borrow(rep))
                .map_err(declined)?;
            Recorded::new(&record_descriptor(ctx, &descriptor).await?)
        })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        _depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            let descriptor = recreate_descriptor(ctx, &decode(payload)?).await?;
            push_agent_descriptor::<Descriptor>(ctx, descriptor)
                .map(|resource| resource.rep())
                .map_err(|error| error.to_string())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete_agent_descriptor(ctx, Resource::<Descriptor>::new_own(rep))
            .map(drop)
            .map_err(|error| error.to_string())
    }
}

#[derive(BinaryCodec)]
struct DirectoryEntryRecord {
    kind: u8,
    name: String,
}

const DESCRIPTOR_TYPES: [DescriptorType; 8] = [
    DescriptorType::Unknown,
    DescriptorType::BlockDevice,
    DescriptorType::CharacterDevice,
    DescriptorType::Directory,
    DescriptorType::Fifo,
    DescriptorType::SymbolicLink,
    DescriptorType::RegularFile,
    DescriptorType::Socket,
];

/// The entries and the bytes of the entry names that a directory entry stream still holds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DirectoryEntryStreamSize {
    entries: usize,
    names: usize,
}

impl DirectoryEntryStreamSize {
    pub(crate) fn of(entries: &[DirectoryEntry]) -> Self {
        Self {
            entries: entries.len(),
            names: entries.iter().map(|entry| entry.name.len()).sum(),
        }
    }

    /// Counts that the stream gave `entry` away.
    pub(crate) fn take(&mut self, entry: &DirectoryEntry) {
        self.entries = self.entries.saturating_sub(1);
        self.names = self.names.saturating_sub(entry.name.len());
    }
}

struct DirectoryEntryStreamRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for DirectoryEntryStreamRecipe {
    fn name(&self) -> &'static str {
        "wasi:filesystem@0.2/directory-entry-stream"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<DirectoryEntryStream>()
    }

    fn record_bound(
        &self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        rep: u32,
        _scope: &CaptureScope,
    ) -> Result<u64, Decline> {
        let size = ctx.directory_entry_streams().get(&rep).ok_or_else(|| {
            Decline("the executor does not know what the directory entry stream holds".to_string())
        })?;
        (Copies::bytes(size.names)
            + Copies::slots::<DirectoryEntryRecord>(size.entries)
            // The list of the entries that the record takes and gives back.
            + Copies::slots::<<ReaddirIterator as IntoIterator>::Item>(size.entries))
        .bound()
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let stream = ctx
                .table()
                .get_mut(&Resource::<ReaddirIterator>::new_borrow(rep))
                .map_err(declined)?;
            // The entries can be read only by taking them; the stream gets them back unread.
            let entries = std::mem::replace(stream, ReaddirIterator::new(std::iter::empty()))
                .into_iter()
                .collect::<Vec<_>>();
            let records = entries
                .iter()
                .map(|entry| match entry {
                    Ok(entry) => Ok(DirectoryEntryRecord {
                        kind: DESCRIPTOR_TYPES
                            .iter()
                            .position(|kind| *kind == entry.type_)
                            .expect("every descriptor type is listed")
                            as u8,
                        name: entry.name.clone(),
                    }),
                    Err(_) => Err(Decline(
                        "the directory entry stream holds a failed entry".to_string(),
                    )),
                })
                .collect::<Result<Vec<_>, _>>();
            *stream = ReaddirIterator::new(entries.into_iter());
            Recorded::new(&records?)
        })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        _depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            let entries = decode::<Vec<DirectoryEntryRecord>>(payload)?
                .into_iter()
                .map(|entry| {
                    Ok(DirectoryEntry {
                        type_: *DESCRIPTOR_TYPES
                            .get(entry.kind as usize)
                            .ok_or_else(|| format!("unknown descriptor type {}", entry.kind))?,
                        name: entry.name,
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            let size = DirectoryEntryStreamSize::of(&entries);
            let rep = ctx
                .table()
                .push_resource(ReaddirIterator::new(entries.into_iter().map(Ok)))
                .map_err(|error| error.to_string())?
                .rep();
            ctx.directory_entry_streams().insert(rep, size);
            Ok(rep)
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, ReaddirIterator>(ctx, rep)?;
        ctx.directory_entry_streams().remove(&rep);
        Ok(())
    }
}

crate::durable_host::runtime_image::resources::host_resources! {
    AgentDescriptor as Descriptor,
    DirectoryEntryStream,
}

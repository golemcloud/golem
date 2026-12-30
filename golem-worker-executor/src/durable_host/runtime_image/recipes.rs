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

//! Recipes that recreate the host resources an idle agent holds, after an image restore.
//!
//! An image carries the guest's handle tables, but a handle of a host-defined resource names an
//! entry of the executor's `ResourceTable`, which a fresh instance does not have. At capture, the
//! recipe of each held resource's type writes a record: what the resource is, and what its
//! reconstruction needs. At restore, the recipe recreates the resource from the record, in the
//! state a full replay of the oplog up to the image would leave it in, so a restore adds no
//! behaviour that replay does not have. A held resource whose type has no recipe declines the
//! capture.
//!
//! A resource that refers to another, such as a pollable of a stream or a stream of a socket,
//! names it in the dependencies of its record by its representation at capture, and never in the
//! payload. The resources it refers to are recreated first, and the recipe gets their new
//! representations.

use super::codec::Decline;
use super::codec::{HostResourceRecord, ImageMiss};
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::runtime_image::resources::PushResource;
use crate::services::oplog::UnreadableOplog;
use crate::workerctx::WorkerCtx;
use desert_rust::{BinaryDeserializer, BinarySerializer};
use futures::future::BoxFuture;
use std::collections::{HashMap, HashSet};
use wasmtime::component::ResourceType;
use wasmtime::snapshot::HandleInfo;

/// Why a recipe did not recreate a resource.
#[derive(Debug)]
pub enum RecreateError {
    /// The record cannot be recreated, and a later restore gives the same answer.
    Miss(ImageMiss),
    /// The oplog did not give an entry that the record names, and a later restore can pass.
    Unavailable(String),
}

impl From<ImageMiss> for RecreateError {
    fn from(miss: ImageMiss) -> Self {
        Self::Miss(miss)
    }
}

impl From<String> for RecreateError {
    fn from(reason: String) -> Self {
        Self::Miss(ImageMiss::Shape(reason))
    }
}

impl From<UnreadableOplog> for RecreateError {
    fn from(error: UnreadableOplog) -> Self {
        let reason = format!("a recorded entry cannot be read: {error}");
        if error.is_transient() {
            Self::Unavailable(reason)
        } else {
            Self::Miss(ImageMiss::Shape(reason))
        }
    }
}

/// The recreation of a recipe that reads nothing from the oplog, so each of its failures is a
/// miss.
pub(crate) fn recreated<'a>(
    recreation: impl Future<Output = Result<u32, String>> + Send + 'a,
) -> BoxFuture<'a, Result<u32, RecreateError>> {
    Box::pin(async move { Ok(recreation.await?) })
}

/// What a recipe records of one resource.
pub struct Recorded {
    /// What the resource's reconstruction needs. It holds no representation: a representation
    /// at capture names nothing after a restore.
    pub payload: Vec<u8>,
    /// The representations of the resources this one refers to.
    pub depends: Vec<u32>,
}

impl Recorded {
    pub fn new<T: BinarySerializer>(value: &T) -> Result<Self, Decline> {
        Ok(Self {
            payload: encode(value)?,
            depends: Vec::new(),
        })
    }

    pub fn depending_on<T: BinarySerializer>(
        value: &T,
        depends: Vec<u32>,
    ) -> Result<Self, Decline> {
        Ok(Self {
            payload: encode(value)?,
            depends,
        })
    }
}

/// How one host resource type is recorded and recreated.
pub trait Recipe<Ctx: WorkerCtx>: Send + Sync {
    /// The name that records of this recipe carry.
    fn name(&self) -> &'static str;

    /// The resource type this recipe recreates.
    fn resource_type(&self) -> ResourceType;

    /// Records the resource at `rep` of the resource table. Recording leaves the resource as
    /// it was.
    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>>;

    /// The executor memory that [`Recipe::record_among`] takes for the resource at `rep` within
    /// the capture `scope`, before it records it: its copy of the resource's data and the
    /// record's payload. It reads the resource in place and allocates nothing that grows with it.
    fn record_bound(
        &self,
        _ctx: &mut DurableWorkerCtx<Ctx>,
        _rep: u32,
        _scope: &CaptureScope,
    ) -> Result<u64, Decline> {
        Copies::default().bound()
    }

    /// The executor memory that [`Recipe::record_bound`] takes while it reads a resource, which
    /// the capture reserves before it bounds the records.
    fn bound_scratch(&self) -> u64 {
        0
    }

    /// Records the resource at `rep` as [`Recipe::record`] does, within the capture `scope`. A
    /// type whose resources share table entries with each other, such as a value that names child
    /// values, uses the scope to depend on a shared entry that a handle holds, instead of
    /// recording a copy of it, and to claim each entry that it records inside its own record.
    fn record_among<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
        _scope: &'a mut CaptureScope,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        self.record(ctx, rep)
    }

    /// The types of the resources that a record with `payload` depends on, in the order of
    /// [`Recorded::depends`]. A restore checks them before [`Recipe::recreate`] attaches anything
    /// to them.
    fn dependencies(&self, _payload: &[u8]) -> Result<Vec<ResourceType>, String> {
        Ok(Vec::new())
    }

    /// Recreates a resource from `payload`, pushes it to the resource table and returns its
    /// representation. `depends` holds the new representations of the resources the record
    /// depends on, in the order of [`Recorded::depends`] and of the types that
    /// [`Recipe::dependencies`] gives; they are recreated before this one.
    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, RecreateError>>;

    /// Deletes the resource at `rep` and the executor state that belongs to it: one that
    /// [`Recipe::recreate`] made after a later recreation failed, or one that the core initializer
    /// opened and the restored handle tables no longer hold. The resources that refer to it are
    /// deleted before it. A failed deletion leaves the resource and its state as they were.
    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String>;

    /// Checks, before any recreation, that [`Recipe::discard`] can delete the resource at `rep`,
    /// which the core initializer holds, without touching an entry that a recreation may take. A
    /// failure is a miss of the restore.
    fn check_displaced(&self, _ctx: &mut DurableWorkerCtx<Ctx>, _rep: u32) -> Result<(), String> {
        Ok(())
    }
}

/// The host resources that the handles of one capture hold, and the entries that the records of
/// the capture already hold inside them.
pub struct CaptureScope {
    held: HashSet<u32>,
    claimed: HashSet<u32>,
}

impl CaptureScope {
    pub fn new(held: impl IntoIterator<Item = u32>) -> Self {
        Self {
            held: held.into_iter().collect(),
            claimed: HashSet::new(),
        }
    }

    /// Whether a handle of the capture holds the entry at `rep`.
    pub fn holds(&self, rep: u32) -> bool {
        self.held.contains(&rep)
    }

    /// Claims the entry at `rep` for the record that holds it inside itself. A second claim of
    /// the same entry fails, because a restore cannot give one entry to two records.
    pub fn claim(&mut self, rep: u32) -> bool {
        self.claimed.insert(rep)
    }
}

/// Every recipe the executor has.
pub fn recipes<Ctx: WorkerCtx>() -> Vec<Box<dyn Recipe<Ctx>>> {
    let mut recipes = Vec::new();
    crate::durable_host::runtime_image::resources::register(&mut recipes);
    recipes
}

/// The executor memory for the fixed fields and references of one record, and for the record of
/// a resource whose recipe copies no other data.
pub const RECORD_ALLOWANCE: u64 = 4 << 10;

/// The most bytes of nested values, by their encoded size, that the record of one resource may
/// copy. The executor cannot count what a decoded tree of values holds exactly, so it reserves
/// [`TREE_NODE_BYTES`] for each of these bytes; a record that would copy more declines the
/// capture, and the agent recovers by replay as it does without images.
pub const RECORD_CAP: usize = 64 << 10;

/// The executor memory that one encoded byte of a nested value takes at most when the value is
/// copied. Each node of a tree takes at least one encoded byte, its tag or its length, and at most
/// this much memory: its slot and the allocation that holds it.
pub const TREE_NODE_BYTES: usize = 128;

/// What the record of one resource copies of its data beyond [`RECORD_ALLOWANCE`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Copies {
    /// Text and byte data, which a copy holds exactly.
    bytes: usize,
    /// The slots of lists, which a copy holds and which encode to less.
    slots: usize,
    /// Nested values, by their encoded size.
    tree: usize,
}

impl Copies {
    /// Text or byte data of `len` bytes.
    pub fn bytes(len: usize) -> Self {
        Self {
            bytes: len,
            ..Self::default()
        }
    }

    /// The slots of a list of `len` entries of `E`.
    pub fn slots<E>(len: usize) -> Self {
        Self {
            slots: len * size_of::<E>(),
            ..Self::default()
        }
    }

    /// A nested value, measured by its encoded size without encoding it.
    pub fn tree<T: BinarySerializer>(value: &T) -> Result<Self, Decline> {
        let tree = desert_rust::serialized_size(value)
            .map_err(|error| Decline(format!("the record cannot be measured: {error}")))?;
        Ok(Self {
            tree,
            ..Self::default()
        })
    }

    /// A nested value without an encoding, measured by the length of its `Debug` text, which it
    /// writes without allocating. The text holds every string and byte of the value, and at least
    /// one character for each node of it.
    pub fn debug<T: std::fmt::Debug>(value: &T) -> Self {
        struct Count(usize);
        impl std::fmt::Write for Count {
            fn write_str(&mut self, text: &str) -> std::fmt::Result {
                self.0 += text.len();
                Ok(())
            }
        }
        let mut count = Count(0);
        let _ = std::fmt::write(&mut count, format_args!("{value:?}"));
        Self {
            tree: count.0,
            ..Self::default()
        }
    }

    /// The executor memory that recording the resource takes: the copy that the record holds,
    /// and its payload, whose buffer may grow to twice the encoded size. Declines when the
    /// nested values are larger than [`RECORD_CAP`].
    pub fn bound(self) -> Result<u64, Decline> {
        if self.tree > RECORD_CAP {
            return Err(Decline(format!(
                "the record copies {} encoded bytes of nested values, more than the {RECORD_CAP} \
                 that one record may copy",
                self.tree
            )));
        }
        let copy = self.bytes + self.slots + self.tree * TREE_NODE_BYTES;
        let payload = 2 * (self.bytes + self.slots + self.tree);
        Ok(RECORD_ALLOWANCE + (copy + payload) as u64)
    }
}

impl std::ops::Add for Copies {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            bytes: self.bytes + other.bytes,
            slots: self.slots + other.slots,
            tree: self.tree + other.tree,
        }
    }
}

/// The executor memory that bounding and recording one handle takes besides its record: its bound
/// in the list that [`record_bounds`] gives, and its entries in the held and the claimed sets of
/// the capture scope, whose tables may have two slots of a key and its control byte for each
/// entry. A capture reserves this for each handle before it bounds the records.
pub const HANDLE_SCRATCH_BYTES: usize = size_of::<u64>() + 2 * 2 * (size_of::<u32>() + 1);

/// The executor memory that [`record_bounds`] and [`record`] take for `handles` besides the
/// records: [`HANDLE_SCRATCH_BYTES`] for each handle, and the largest [`Recipe::bound_scratch`]
/// of their recipes, because the records are bounded one at a time.
pub fn bound_scratch<Ctx: WorkerCtx>(
    recipes: &[Box<dyn Recipe<Ctx>>],
    handles: &[HandleInfo],
) -> u64 {
    let workspace = handles
        .iter()
        .filter_map(|info| {
            recipes
                .iter()
                .find(|recipe| recipe.resource_type() == info.ty)
        })
        .map(|recipe| recipe.bound_scratch())
        .max()
        .unwrap_or(0);
    (handles.len() * HANDLE_SCRATCH_BYTES) as u64 + workspace
}

/// The executor memory that [`record`] takes for the record of each handle of `handles`, before
/// it records them, in the order of `handles`. A handle without a recipe declines in
/// [`record`], so it takes nothing here.
pub fn record_bounds<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    recipes: &[Box<dyn Recipe<Ctx>>],
    handles: &[HandleInfo],
) -> Result<Vec<u64>, Decline> {
    let scope = CaptureScope::new(handles.iter().map(|info| info.rep));
    handles
        .iter()
        .map(|info| {
            let recipe = recipes
                .iter()
                .find(|recipe| recipe.resource_type() == info.ty);
            Ok(size_of::<HostResourceRecord>() as u64
                + match recipe {
                    Some(recipe) => {
                        recipe
                            .record_bound(ctx, info.rep, &scope)
                            .map_err(|decline| {
                                Decline(format!(
                                    "handle {} of instance {} cannot be recorded by {}: {decline}",
                                    info.index,
                                    info.instance,
                                    recipe.name()
                                ))
                            })?
                    }
                    None => 0,
                })
        })
        .collect()
}

/// Records each host resource in `handles`, in the order of `handles`. `bounds` are the
/// [`record_bounds`] of `handles`, which each record keeps for its restore.
pub async fn record<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    recipes: &[Box<dyn Recipe<Ctx>>],
    handles: &[HandleInfo],
    bounds: &[u64],
) -> Result<Vec<HostResourceRecord>, Decline> {
    let mut scope = CaptureScope::new(handles.iter().map(|info| info.rep));
    let mut records = Vec::with_capacity(handles.len());
    for (info, &reserved) in handles.iter().zip(bounds) {
        let recipe = recipes
            .iter()
            .find(|recipe| recipe.resource_type() == info.ty)
            .ok_or_else(|| {
                Decline(format!(
                    "handle {} of instance {} holds a host resource without a recipe",
                    info.index, info.instance
                ))
            })?;
        let recorded = recipe
            .record_among(ctx, info.rep, &mut scope)
            .await
            .map_err(|decline| {
                Decline(format!(
                    "handle {} of instance {} cannot be recorded by {}: {decline}",
                    info.index,
                    info.instance,
                    recipe.name()
                ))
            })?;
        records.push(HostResourceRecord {
            instance: info.instance,
            handle: info.index,
            rep: info.rep,
            recipe: recipe.name().to_string(),
            payload: recorded.payload,
            depends: recorded.depends,
            reserved,
        });
    }
    Ok(records)
}

/// Recreates the resources of `records`, each after the resources it depends on and otherwise in
/// the order of `records`, and returns the representation of each by (sub)instance and guest
/// handle index. `handles` are the host handles that the image's handle tables hold. Each record
/// must name one of them, with its representation and the type of its recipe, and each of them
/// must have one record. A record whose recipe is unknown, that depends on a resource no record
/// recreates or on one of another type than its recipe expects, is a miss found before anything
/// is recreated. When a recreation fails, the resources recreated before it are deleted, the last
/// first, and the failure stays unavailable when the oplog did not give an entry.
pub async fn recreate<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    recipes: &[Box<dyn Recipe<Ctx>>],
    records: &[HostResourceRecord],
    handles: &[HandleInfo],
) -> Result<HashMap<(u32, u32), u32>, RecreateError> {
    let chosen = records
        .iter()
        .map(|record| {
            recipes
                .iter()
                .find(|recipe| recipe.name() == record.recipe)
                .ok_or_else(|| {
                    ImageMiss::Shape(format!(
                        "the image names an unknown recipe {}",
                        record.recipe
                    ))
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let types = chosen
        .iter()
        .zip(records)
        .map(|(recipe, record)| {
            let dependencies = recipe.dependencies(&record.payload).map_err(|error| {
                ImageMiss::Shape(format!(
                    "handle {} of instance {} has a malformed record: {error}",
                    record.handle, record.instance
                ))
            })?;
            Ok(RecordTypes {
                resource: recipe.resource_type(),
                dependencies,
            })
        })
        .collect::<Result<Vec<_>, ImageMiss>>()?;
    check_identities(records, &types, handles)?;
    let order = dependency_order(records)?;
    let mut reps = HashMap::new();
    let mut by_handle = HashMap::new();
    let mut made = Vec::new();
    for index in order {
        let (record, recipe) = (&records[index], chosen[index]);
        let depends = record
            .depends
            .iter()
            .map(|rep| reps[rep])
            .collect::<Vec<_>>();
        match recipe.recreate(ctx, &record.payload, &depends).await {
            Ok(rep) => {
                reps.insert(record.rep, rep);
                by_handle.insert((record.instance, record.handle), rep);
                made.push((recipe, rep));
            }
            Err(error) => {
                let mut leaked = Vec::new();
                for (recipe, rep) in made.into_iter().rev() {
                    if let Err(error) = recipe.discard(ctx, rep) {
                        leaked.push(format!("{} {rep}: {error}", recipe.name()));
                    }
                }
                let leaked = if leaked.is_empty() {
                    String::new()
                } else {
                    format!("; the rollback could not delete {}", leaked.join(", "))
                };
                let reason = |error: &dyn std::fmt::Display| {
                    format!(
                        "handle {} of instance {} cannot be recreated by {}: {error}{leaked}",
                        record.handle, record.instance, record.recipe
                    )
                };
                return Err(match error {
                    RecreateError::Miss(miss) => {
                        RecreateError::Miss(ImageMiss::Shape(reason(&miss)))
                    }
                    RecreateError::Unavailable(error) => RecreateError::Unavailable(reason(&error)),
                });
            }
        }
    }
    Ok(by_handle)
}

/// Deletes the host resources at `handles`, which the core initializer opened and the restored
/// handle tables no longer hold, each after the resources that refer to it. The resource table
/// refuses to delete a parent before its children, so each pass deletes what it can, the last
/// handle first, until nothing is left. A pass that deletes nothing fails with the errors of its
/// deletions, and the resources it could not delete stay with their state.
pub fn discard_displaced<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    recipes: &[Box<dyn Recipe<Ctx>>],
    handles: Vec<HandleInfo>,
) -> Result<(), String> {
    let mut pending = handles;
    while !pending.is_empty() {
        let before = pending.len();
        let mut kept = Vec::new();
        let mut errors = Vec::new();
        for info in pending.into_iter().rev() {
            let recipe = recipes
                .iter()
                .find(|recipe| recipe.resource_type() == info.ty)
                .ok_or_else(|| {
                    format!(
                        "handle {} of instance {} holds a host resource without a recipe",
                        info.index, info.instance
                    )
                })?;
            if let Err(error) = recipe.discard(ctx, info.rep) {
                errors.push(format!(
                    "handle {} of instance {} ({}): {error}",
                    info.index,
                    info.instance,
                    recipe.name()
                ));
                kept.push(info);
            }
        }
        if kept.len() == before {
            return Err(format!(
                "the displaced host resources cannot be deleted: {}",
                errors.join("; ")
            ));
        }
        kept.reverse();
        pending = kept;
    }
    Ok(())
}

/// The resource type of a record's recipe, and the types of the resources that it depends on.
struct RecordTypes {
    resource: ResourceType,
    dependencies: Vec<ResourceType>,
}

/// Checks that `records` and the host `handles` of the image match one to one, by (sub)instance
/// and handle index, with the same representation and type, and that each record depends on as
/// many resources as its recipe expects, each of the expected type.
fn check_identities(
    records: &[HostResourceRecord],
    types: &[RecordTypes],
    handles: &[HandleInfo],
) -> Result<(), ImageMiss> {
    let miss = |message: String| Err(ImageMiss::Shape(message));
    let mut by_slot = HashMap::new();
    for info in handles {
        if by_slot.insert((info.instance, info.index), info).is_some() {
            return miss(format!(
                "the image holds handle {} of instance {} twice",
                info.index, info.instance
            ));
        }
    }
    let mut type_of_rep = HashMap::new();
    let mut recorded = HashSet::new();
    for (record, types) in records.iter().zip(types) {
        let slot = (record.instance, record.handle);
        let Some(info) = by_slot.get(&slot) else {
            return miss(format!(
                "a record names handle {} of instance {}, which holds no host resource in the image",
                record.handle, record.instance
            ));
        };
        if !recorded.insert(slot) {
            return miss(format!(
                "two records name handle {} of instance {}",
                record.handle, record.instance
            ));
        }
        if info.rep != record.rep {
            return miss(format!(
                "handle {} of instance {} holds the resource {} in the image and {} in its record",
                record.handle, record.instance, info.rep, record.rep
            ));
        }
        if info.ty != types.resource {
            return miss(format!(
                "handle {} of instance {} holds another resource type than {} recreates",
                record.handle, record.instance, record.recipe
            ));
        }
        type_of_rep.insert(record.rep, types.resource);
    }
    if recorded.len() != by_slot.len() {
        return miss(format!(
            "the image holds {} host handles and records {} of them",
            by_slot.len(),
            recorded.len()
        ));
    }
    for (record, types) in records.iter().zip(types) {
        if record.depends.len() != types.dependencies.len() {
            return miss(format!(
                "handle {} of instance {} depends on {} resources, and {} expects {}",
                record.handle,
                record.instance,
                record.depends.len(),
                record.recipe,
                types.dependencies.len()
            ));
        }
        for (rep, expected) in record.depends.iter().zip(&types.dependencies) {
            if type_of_rep
                .get(rep)
                .is_some_and(|actual| actual != expected)
            {
                return miss(format!(
                    "handle {} of instance {} depends on the resource {rep}, which is of another \
                     type than {} expects",
                    record.handle, record.instance, record.recipe
                ));
            }
        }
    }
    Ok(())
}

/// The indices of `records` in an order where every record comes after the records of the
/// resources it depends on, and otherwise in the order of `records`.
fn dependency_order(records: &[HostResourceRecord]) -> Result<Vec<usize>, ImageMiss> {
    let held: HashSet<u32> = records.iter().map(|record| record.rep).collect();
    if held.len() != records.len() {
        return Err(ImageMiss::Shape(
            "two handles of the image hold the same host resource".to_string(),
        ));
    }
    if let Some((record, missing)) = records.iter().find_map(|record| {
        record
            .depends
            .iter()
            .find(|rep| !held.contains(rep))
            .map(|rep| (record, *rep))
    }) {
        return Err(ImageMiss::Shape(format!(
            "handle {} of instance {} refers to the resource {missing}, which no handle holds",
            record.handle, record.instance
        )));
    }
    let mut made = HashSet::new();
    let mut order = Vec::with_capacity(records.len());
    while order.len() < records.len() {
        let before = order.len();
        for (index, record) in records.iter().enumerate() {
            if !made.contains(&record.rep) && record.depends.iter().all(|rep| made.contains(rep)) {
                made.insert(record.rep);
                order.push(index);
            }
        }
        if order.len() == before {
            return Err(ImageMiss::Shape(
                "the host resources of the image refer to each other in a cycle".to_string(),
            ));
        }
    }
    Ok(order)
}

/// The recipe of a resource type whose resources hold no state: a recreated resource is the one
/// a new call of the function that gave it to the guest returns.
pub(crate) struct Stateless<Ctx: WorkerCtx, T: 'static> {
    pub name: &'static str,
    pub make: fn(&mut DurableWorkerCtx<Ctx>) -> wasmtime::Result<wasmtime::component::Resource<T>>,
}

impl<Ctx: WorkerCtx, T: Send + 'static> Recipe<Ctx> for Stateless<Ctx, T> {
    fn name(&self) -> &'static str {
        self.name
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<T>()
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            ctx.table()
                .get(&wasmtime::component::Resource::<T>::new_borrow(rep))
                .map_err(declined)?;
            Ok(Recorded {
                payload: Vec::new(),
                depends: Vec::new(),
            })
        })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        _payload: &'a [u8],
        _depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, RecreateError>> {
        recreated(async move {
            (self.make)(ctx)
                .map(|resource| resource.rep())
                .map_err(|error| error.to_string())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, T>(ctx, rep).map(drop)
    }
}

/// The recipe of a resource type that replay rebuilds only inside the invocation that made it. A
/// held resource of the type declines the capture with `reason`, so no image is taken while one
/// exists.
pub(crate) struct Declining<T: 'static> {
    pub name: &'static str,
    pub reason: &'static str,
    pub _type: std::marker::PhantomData<fn() -> T>,
}

impl<Ctx: WorkerCtx, T: Send + 'static> Recipe<Ctx> for Declining<T> {
    fn name(&self) -> &'static str {
        self.name
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<T>()
    }

    fn record<'a>(
        &'a self,
        _ctx: &'a mut DurableWorkerCtx<Ctx>,
        _rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move { Err(Decline(self.reason.to_string())) })
    }

    fn recreate<'a>(
        &'a self,
        _ctx: &'a mut DurableWorkerCtx<Ctx>,
        _payload: &'a [u8],
        _depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, RecreateError>> {
        recreated(async move { Err(self.reason.to_string()) })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, T>(ctx, rep).map(drop)
    }
}

/// Deletes the resource of type `T` at `rep` from the resource table and returns it. A resource
/// that other resources refer to as their parent stays.
pub(crate) fn delete<Ctx: WorkerCtx, T: 'static>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    rep: u32,
) -> Result<T, String> {
    ctx.table()
        .delete(wasmtime::component::Resource::<T>::new_own(rep))
        .map_err(|error| error.to_string())
}

/// The recipe of a resource type whose resources hold only data and refer to no other resource:
/// the record is the data that replay rebuilds the resource from.
pub(crate) struct Plain<Ctx: WorkerCtx, T: 'static, R> {
    pub name: &'static str,
    /// What the record copies of the resource's data, such as a value body, a name or a span
    /// chain of the agent's invocation context.
    pub copies: fn(&DurableWorkerCtx<Ctx>, &T) -> Result<Copies, Decline>,
    pub record: fn(&DurableWorkerCtx<Ctx>, &T) -> Result<R, Decline>,
    pub recreate: fn(&mut DurableWorkerCtx<Ctx>, R) -> Result<T, String>,
}

impl<Ctx, T, R> Recipe<Ctx> for Plain<Ctx, T, R>
where
    Ctx: WorkerCtx,
    T: crate::durable_host::runtime_image::resources::HostResource,
    R: BinarySerializer + BinaryDeserializer + Send + Sync + 'static,
{
    fn name(&self) -> &'static str {
        self.name
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<T>()
    }

    fn record_bound(
        &self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        rep: u32,
        _scope: &CaptureScope,
    ) -> Result<u64, Decline> {
        let ctx = &*ctx;
        let table = ctx.table.lock().map_err(declined)?;
        let resource = table
            .get(&wasmtime::component::Resource::<T>::new_borrow(rep))
            .map_err(declined)?;
        (self.copies)(ctx, resource)?.bound()
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let ctx = &*ctx;
            let table = ctx.table.lock().map_err(declined)?;
            let resource = table
                .get(&wasmtime::component::Resource::<T>::new_borrow(rep))
                .map_err(declined)?;
            let record = (self.record)(ctx, resource)?;
            drop(table);
            Recorded::new(&record)
        })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        _depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, RecreateError>> {
        recreated(async move {
            let resource = (self.recreate)(ctx, decode(payload)?)?;
            ctx.table()
                .push_resource(resource)
                .map(|resource| resource.rep())
                .map_err(|error| error.to_string())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, T>(ctx, rep).map(drop)
    }
}

/// The [`Plain::copies`] of a resource whose record copies no data beyond
/// [`RECORD_ALLOWANCE`].
pub(crate) fn fixed<Ctx: WorkerCtx, T>(
    _: &DurableWorkerCtx<Ctx>,
    _: &T,
) -> Result<Copies, Decline> {
    Ok(Copies::default())
}

pub(crate) fn encode<T: BinarySerializer>(value: &T) -> Result<Vec<u8>, Decline> {
    desert_rust::serialize_to_byte_vec(value)
        .map_err(|error| Decline(format!("the record cannot be encoded: {error}")))
}

pub(crate) fn decode<T: BinaryDeserializer>(payload: &[u8]) -> Result<T, String> {
    desert_rust::deserialize(payload)
        .map_err(|error| format!("the record does not decode: {error}"))
}

/// The one resource that a record depends on.
pub(crate) fn parent(depends: &[u32]) -> Result<u32, String> {
    match depends {
        [parent] => Ok(*parent),
        other => Err(format!(
            "the record depends on {} resources, not on one",
            other.len()
        )),
    }
}

pub(crate) fn declined(error: impl std::fmt::Display) -> Decline {
    Decline(error.to_string())
}

#[cfg(test)]
mod tests;

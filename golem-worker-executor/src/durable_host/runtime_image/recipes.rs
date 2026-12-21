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
use crate::workerctx::WorkerCtx;
use desert_rust::{BinaryDeserializer, BinarySerializer};
use futures::future::BoxFuture;
use std::collections::{HashMap, HashSet};
use wasmtime::component::ResourceType;
use wasmtime::snapshot::HandleInfo;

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

    /// Recreates a resource from `payload`, pushes it to the resource table and returns its
    /// representation. `depends` holds the new representations of the resources the record
    /// depends on, in the order of [`Recorded::depends`]; they are recreated before this one.
    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>>;

    /// Deletes the resource at `rep`, which [`Recipe::recreate`] made, after a later recreation
    /// failed. The resources that refer to it are deleted before it.
    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32);
}

/// Every recipe the executor has.
pub fn recipes<Ctx: WorkerCtx>() -> Vec<Box<dyn Recipe<Ctx>>> {
    let mut recipes = Vec::new();
    crate::durable_host::cli::recipe::add(&mut recipes);
    crate::durable_host::io::recipe::add(&mut recipes);
    crate::durable_host::sockets::recipe::add(&mut recipes);
    crate::durable_host::p3::sockets::recipe::add(&mut recipes);
    crate::wasi_filesystem::recipe::add(&mut recipes);
    recipes
}

/// Records each host resource in `handles`, in the order of `handles`.
pub async fn record<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    recipes: &[Box<dyn Recipe<Ctx>>],
    handles: &[HandleInfo],
) -> Result<Vec<HostResourceRecord>, Decline> {
    let mut records = Vec::with_capacity(handles.len());
    for info in handles {
        let recipe = recipes
            .iter()
            .find(|recipe| recipe.resource_type() == info.ty)
            .ok_or_else(|| {
                Decline(format!(
                    "handle {} of instance {} holds a host resource without a recipe",
                    info.index, info.instance
                ))
            })?;
        let recorded = recipe.record(ctx, info.rep).await.map_err(|decline| {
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
        });
    }
    Ok(records)
}

/// Recreates the resources of `records`, each after the resources it depends on and otherwise in
/// the order of `records`, and returns the representation of each by (sub)instance and guest
/// handle index. A record whose recipe is unknown, or that depends on a resource no record
/// recreates, is a miss found before anything is recreated. When a recreation fails, the
/// resources recreated before it are deleted, the last first.
pub async fn recreate<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    recipes: &[Box<dyn Recipe<Ctx>>],
    records: &[HostResourceRecord],
) -> Result<HashMap<(u32, u32), u32>, ImageMiss> {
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
                for (recipe, rep) in made.into_iter().rev() {
                    recipe.discard(ctx, rep);
                }
                return Err(ImageMiss::Shape(format!(
                    "handle {} of instance {} cannot be recreated by {}: {error}",
                    record.handle, record.instance, record.recipe
                )));
            }
        }
    }
    Ok(by_handle)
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
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            (self.make)(ctx)
                .map(|resource| resource.rep())
                .map_err(|error| error.to_string())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) {
        let _ = ctx
            .table()
            .delete(wasmtime::component::Resource::<T>::new_own(rep));
    }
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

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

use super::codec::Decline;
use super::codec::{HostResourceRecord, ImageMiss};
use crate::durable_host::DurableWorkerCtx;
use crate::workerctx::WorkerCtx;
use futures::future::BoxFuture;
use std::collections::HashMap;
use wasmtime::component::ResourceType;
use wasmtime::snapshot::HandleInfo;

/// How one host resource type is recorded and recreated.
pub(crate) trait Recipe<Ctx: WorkerCtx>: Send + Sync {
    /// The name that records of this recipe carry.
    fn name(&self) -> &'static str;

    /// The resource type this recipe recreates.
    fn resource_type(&self) -> ResourceType;

    /// Records the resource at `rep` of the resource table.
    fn record(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<Vec<u8>, Decline>;

    /// Recreates a resource from `payload`, pushes it to the resource table and returns its
    /// representation. `reps` maps the representations of the resources recreated before this
    /// one from their values at capture, for a resource that refers to another.
    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        reps: &'a HashMap<u32, u32>,
    ) -> BoxFuture<'a, Result<u32, String>>;

    /// Deletes the resource at `rep`, which [`Recipe::recreate`] made, after a later recreation
    /// failed.
    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32);
}

/// Every recipe the executor has.
pub(crate) fn recipes<Ctx: WorkerCtx>() -> Vec<Box<dyn Recipe<Ctx>>> {
    Vec::new()
}

/// Records each host resource in `handles`, in the order of `handles`.
pub(crate) fn record<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    recipes: &[Box<dyn Recipe<Ctx>>],
    handles: &[HandleInfo],
) -> Result<Vec<HostResourceRecord>, Decline> {
    handles
        .iter()
        .map(|info| {
            let recipe = recipes
                .iter()
                .find(|recipe| recipe.resource_type() == info.ty)
                .ok_or_else(|| {
                    Decline(format!(
                        "handle {} of instance {} holds a host resource without a recipe",
                        info.index, info.instance
                    ))
                })?;
            Ok(HostResourceRecord {
                instance: info.instance,
                handle: info.index,
                rep: info.rep,
                recipe: recipe.name().to_string(),
                payload: recipe.record(ctx, info.rep)?,
            })
        })
        .collect()
}

/// Recreates the resources of `records`, in their order, and returns the representation of
/// each by (sub)instance and guest handle index. A record whose recipe is unknown is a miss
/// found before anything is recreated. When a recreation fails, the resources recreated before
/// it are deleted.
pub(crate) async fn recreate<Ctx: WorkerCtx>(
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
    let mut reps = HashMap::new();
    let mut by_handle = HashMap::new();
    let mut made = Vec::new();
    for (record, recipe) in records.iter().zip(chosen) {
        match recipe.recreate(ctx, &record.payload, &reps).await {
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

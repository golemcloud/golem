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

//! Recipes of quota tokens and their reservations.
//!
//! Replay rebuilds a token as a pending acquire with the credit that the recorded outcomes of its
//! calls leave, and the first live use takes a fresh lease. Every live call records the credit
//! that it leaves, so a live token's credit is the credit that replay gives. The record is the
//! snapshot form of that pending token and the token's identity, and the restore rebuilds it as
//! a schema value's token is rebuilt. A reservation is the recorded result of its `reserve` call
//! on its token. It names the token by the table slot that the guest held at the call, so a
//! capture declines when that slot no longer holds the token.

use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::quota::types::{QuotaTokenHandle, ReservationEntry};
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{
    Recipe, Recorded, declined, decode, delete, parent,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use futures::future::BoxFuture;
use golem_common::model::OplogIndex;
use golem_common::model::oplog::payload::QuotaTokenId;
use golem_common::model::quota::Reservation;
use golem_schema::schema::schema_value::QuotaTokenValuePayload;
use golem_schema::schema::wit::QuotaTokenHandleRep;
use std::sync::Arc;
use wasmtime::component::{Resource, ResourceTable, ResourceType};

fn token_handle(table: &ResourceTable, rep: u32) -> Option<&QuotaTokenHandle> {
    table
        .get(&Resource::<QuotaTokenHandleRep>::new_borrow(rep))
        .ok()?
        .downcast_ref::<QuotaTokenHandle>()
}

#[derive(BinaryCodec)]
struct QuotaTokenRecord {
    /// The pending token that replay rebuilds, in the form that a schema value carries it.
    snapshot: QuotaTokenValuePayload,
    /// The identity that replay gives the token, so its later recorded credit finds it.
    id: Option<QuotaTokenId>,
}

struct QuotaTokenRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for QuotaTokenRecipe {
    fn name(&self) -> &'static str {
        "golem:quota/quota-token"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<QuotaTokenHandleRep>()
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let handle = token_handle(ctx.table(), rep)
                .ok_or_else(|| Decline("the quota token holds another payload".to_string()))?;
            let entry = handle.lock().unwrap();
            if entry.terminal.try_lock().is_err() {
                return Err(Decline(
                    "an operation on the quota token is in flight".to_string(),
                ));
            }
            Recorded::new(&QuotaTokenRecord {
                snapshot: QuotaTokenValuePayload {
                    environment_id: golem_schema::model::EnvironmentId::new(
                        entry.environment_id().0,
                    ),
                    resource_name: entry.resource_name().clone().0,
                    expected_use: entry.expected_use(),
                    last_credit: entry.last_credit(),
                    last_credit_at: *entry.last_credit_at(),
                    transfer_id: None,
                },
                id: entry.id,
            })
        })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        _depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            let record = decode::<QuotaTokenRecord>(payload)?;
            ctx.restore_quota_token(&record.snapshot, record.id)
                .map(|token| token.rep())
                .map_err(|error| error.to_string())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, QuotaTokenHandleRep>(ctx, rep).map(drop)
    }
}

#[derive(BinaryCodec)]
struct ReservationRecord {
    reservation: Reservation,
    reserve_start: OplogIndex,
    token_id: Option<QuotaTokenId>,
}

struct ReservationRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for ReservationRecipe {
    fn name(&self) -> &'static str {
        "golem:quota/reservation"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<ReservationEntry>()
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let table = ctx.table();
            let entry = table
                .get(&Resource::<ReservationEntry>::new_borrow(rep))
                .map_err(declined)?;
            let held = token_handle(table, entry.token_rep)
                .is_some_and(|token| Arc::ptr_eq(token, &entry.token));
            if !held {
                return Err(Decline(
                    "the guest no longer holds the token of the reservation".to_string(),
                ));
            }
            Recorded::depending_on(
                &ReservationRecord {
                    reservation: entry.reservation.clone(),
                    reserve_start: entry.reserve_start,
                    token_id: entry.token_id,
                },
                vec![entry.token_rep],
            )
        })
    }

    fn dependencies(&self, _payload: &[u8]) -> Result<Vec<ResourceType>, String> {
        Ok(vec![ResourceType::host::<QuotaTokenHandleRep>()])
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            let record = decode::<ReservationRecord>(payload)?;
            let token_rep = parent(depends)?;
            let token = token_handle(ctx.table(), token_rep)
                .cloned()
                .ok_or("the token of the reservation holds another payload")?;
            ctx.table()
                .push_resource(ReservationEntry {
                    reservation: record.reservation,
                    reserve_start: record.reserve_start,
                    token_id: record.token_id,
                    token,
                    token_rep,
                })
                .map(|entry| entry.rep())
                .map_err(|error| error.to_string())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, ReservationEntry>(ctx, rep).map(drop)
    }
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(QuotaTokenRecipe));
    recipes.push(Box::new(ReservationRecipe));
}

crate::durable_host::runtime_image::resources::host_resources! {
    ReservationEntry,
    QuotaTokenHandleRep,
}

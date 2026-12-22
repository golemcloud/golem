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

//! Recipes of the RDBMS connections, transactions and result streams.
//!
//! An `open` only parses the address, so replay rebuilds a connection from its pool key, without
//! a pool and without the database identity of a live statement.
//!
//! An open transaction keeps the live call permit of its protocol, and a runtime image is taken
//! only when no live call is in flight, so an image holds only closed transactions. Replay closes
//! a reconstructed transaction at its recorded terminal, so a closed transaction is its pool key,
//! its ID and its begin index.
//!
//! Replay rebuilds a result stream from its recorded request as a lost stream: it has no cursor,
//! and its reads report the typed `resource-lost` error. The recipe recreates it in the same way.
//! A stream of a transaction names the transaction by its representation and begin index; when
//! the guest still holds the transaction, the record depends on it.

use super::{
    RdbmsConnection, RdbmsDurabilityPairs, RdbmsResultStreamEntry, RdbmsTransactionEntry,
    RdbmsTransactionState, StreamTransaction, TransactionTerminal,
};
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{
    CaptureScope, Copies, Plain, Recipe, Recorded, declined, decode, delete,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::services::rdbms::RdbmsType;
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use futures::future::BoxFuture;
use golem_common::model::oplog::payload::types::SerializableRdbmsRequest;
use golem_common::model::{OplogIndex, RdbmsPoolKey, TransactionId};
use std::marker::PhantomData;
use wasmtime::component::{Resource, ResourceType};

#[derive(BinaryCodec)]
struct TransactionRecord {
    pool_key: RdbmsPoolKey,
    transaction_id: TransactionId,
    begin_index: OplogIndex,
    persisted: bool,
    /// The terminal that the guest selected, which refuses a second commit or rollback.
    terminal: Option<u8>,
}

fn terminal_code(terminal: TransactionTerminal) -> u8 {
    match terminal {
        TransactionTerminal::Commit => 0,
        TransactionTerminal::Rollback => 1,
        TransactionTerminal::Drop => 2,
    }
}

fn terminal_of(code: u8) -> Result<TransactionTerminal, String> {
    Ok(match code {
        0 => TransactionTerminal::Commit,
        1 => TransactionTerminal::Rollback,
        2 => TransactionTerminal::Drop,
        other => return Err(format!("the record names an unknown terminal {other}")),
    })
}

struct TransactionRecipe<T>(PhantomData<fn() -> T>);

impl<Ctx, T> Recipe<Ctx> for TransactionRecipe<T>
where
    Ctx: WorkerCtx,
    T: RdbmsType + 'static,
{
    fn name(&self) -> &'static str {
        T::durability_transaction_interface()
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<RdbmsTransactionEntry<T>>()
    }

    fn record_bound(
        &self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        rep: u32,
        _scope: &CaptureScope,
    ) -> Result<u64, Decline> {
        let table = ctx.table();
        let entry = table
            .get(&Resource::<RdbmsTransactionEntry<T>>::new_borrow(rep))
            .map_err(declined)?;
        let transaction = match &entry.state {
            RdbmsTransactionState::Closed(transaction_id) => Copies::tree(transaction_id)?,
            _ => Copies::default(),
        };
        (Copies::bytes(entry.pool_key.address.as_str().len()) + transaction).bound()
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let entry = ctx
                .table()
                .get(&Resource::<RdbmsTransactionEntry<T>>::new_borrow(rep))
                .map_err(declined)?;
            match &entry.state {
                RdbmsTransactionState::Closed(transaction_id) => {
                    Recorded::new(&TransactionRecord {
                        pool_key: entry.pool_key.clone(),
                        transaction_id: transaction_id.clone(),
                        begin_index: entry.begin_index,
                        persisted: entry.persisted,
                        terminal: entry.terminal.get().copied().map(terminal_code),
                    })
                }
                RdbmsTransactionState::Open(_) | RdbmsTransactionState::Reconstructed(_) => Err(
                    Decline("the transaction is open, so a live call is in flight".to_string()),
                ),
            }
        })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        _depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            let record = decode::<TransactionRecord>(payload)?;
            let entry = RdbmsTransactionEntry::<T>::new(
                record.pool_key,
                RdbmsTransactionState::Closed(record.transaction_id),
                record.begin_index,
                record.persisted,
            );
            if let Some(code) = record.terminal {
                let _ = entry.terminal.set(terminal_of(code)?);
            }
            let resource = ctx
                .table()
                .push_resource(entry)
                .map_err(|error| error.to_string())?;
            ctx.table()
                .get_mut(&resource)
                .map_err(|error| error.to_string())?
                .resource_rep = Some(resource.rep());
            Ok(resource.rep())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, RdbmsTransactionEntry<T>>(ctx, rep).map(drop)
    }
}

#[derive(BinaryCodec)]
struct ResultStreamRecord {
    request: SerializableRdbmsRequest,
    begin_index: OplogIndex,
    transaction: Option<StreamTransactionRecord>,
}

#[derive(BinaryCodec)]
struct StreamTransactionRecord {
    begin_index: OplogIndex,
    /// The guest still holds the transaction, so the record depends on it.
    held: bool,
}

struct ResultStreamRecipe<T>(PhantomData<fn() -> T>);

impl<Ctx, T> Recipe<Ctx> for ResultStreamRecipe<T>
where
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
{
    fn name(&self) -> &'static str {
        T::durability_result_stream_interface()
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<RdbmsResultStreamEntry<T>>()
    }

    fn record_bound(
        &self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        rep: u32,
        _scope: &CaptureScope,
    ) -> Result<u64, Decline> {
        let table = ctx.table();
        let entry = table
            .get(&Resource::<RdbmsResultStreamEntry<T>>::new_borrow(rep))
            .map_err(declined)?;
        // The statement and the parameters, which the record converts to their serializable form.
        Copies::debug(&entry.request).bound()
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let table = ctx.table();
            let entry = table
                .get(&Resource::<RdbmsResultStreamEntry<T>>::new_borrow(rep))
                .map_err(declined)?;
            let transaction = entry.transaction.as_ref().map(|transaction| {
                let held = table
                    .get(&Resource::<RdbmsTransactionEntry<T>>::new_borrow(
                        transaction.rep,
                    ))
                    .is_ok_and(|held| held.begin_index == transaction.begin_index);
                (transaction.rep, transaction.begin_index, held)
            });
            Recorded::depending_on(
                &ResultStreamRecord {
                    request: entry.request.clone().into(),
                    begin_index: entry.begin_index,
                    transaction: transaction.map(|(_, begin_index, held)| {
                        StreamTransactionRecord { begin_index, held }
                    }),
                },
                transaction
                    .filter(|(_, _, held)| *held)
                    .map(|(rep, _, _)| rep)
                    .into_iter()
                    .collect(),
            )
        })
    }

    fn dependencies(&self, payload: &[u8]) -> Result<Vec<ResourceType>, String> {
        Ok(match decode::<ResultStreamRecord>(payload)?.transaction {
            Some(StreamTransactionRecord { held: true, .. }) => {
                vec![ResourceType::host::<RdbmsTransactionEntry<T>>()]
            }
            _ => Vec::new(),
        })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            let record = decode::<ResultStreamRecord>(payload)?;
            // A stream whose transaction the guest dropped names no table entry; reads of a lost
            // stream never reach the transaction.
            let transaction = record.transaction.map(|transaction| StreamTransaction {
                rep: depends.first().copied().unwrap_or(u32::MAX),
                begin_index: transaction.begin_index,
            });
            let entry = RdbmsResultStreamEntry::<T>::new(
                record.request.try_into()?,
                true,
                transaction,
                record.begin_index,
                T::ENGINE,
            );
            ctx.table()
                .push_resource(entry)
                .map(|resource| resource.rep())
                .map_err(|error| error.to_string())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, RdbmsResultStreamEntry<T>>(ctx, rep).map(drop)
    }
}

fn add_engine<Ctx, T>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>)
where
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
{
    recipes.push(Box::new(Plain::<Ctx, RdbmsConnection<T>, RdbmsPoolKey> {
        name: T::durability_connection_interface(),
        copies: |_, connection| Ok(Copies::bytes(connection.pool_key.address.as_str().len())),
        record: |_, connection| Ok(connection.pool_key.clone()),
        recreate: |_, pool_key| Ok(RdbmsConnection::new(pool_key)),
    }));
    recipes.push(Box::new(TransactionRecipe::<T>(PhantomData)));
    recipes.push(Box::new(ResultStreamRecipe::<T>(PhantomData)));
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    add_engine::<Ctx, crate::services::rdbms::postgres::PostgresType>(recipes);
    add_engine::<Ctx, crate::services::rdbms::mysql::MysqlType>(recipes);
    add_engine::<Ctx, crate::services::rdbms::ignite::IgniteType>(recipes);
    super::postgres::recipe::add(recipes);
}

impl<T: RdbmsType + 'static> crate::durable_host::runtime_image::resources::HostResource
    for RdbmsConnection<T>
where
    RdbmsConnection<T>: Send,
{
}
impl<T: RdbmsType + 'static> crate::durable_host::runtime_image::resources::HostResource
    for RdbmsTransactionEntry<T>
where
    RdbmsTransactionEntry<T>: Send,
{
}
impl<T: RdbmsType + 'static> crate::durable_host::runtime_image::resources::HostResource
    for RdbmsResultStreamEntry<T>
where
    RdbmsResultStreamEntry<T>: Send,
{
}

/// The RDBMS resource types of every engine, which [`add`] gives recipes.
#[cfg(test)]
pub(crate) fn host_resource_types() -> Vec<(ResourceType, &'static str)> {
    fn engine<T: RdbmsType + 'static>(types: &mut Vec<(ResourceType, &'static str)>) {
        types.push((
            ResourceType::host::<RdbmsConnection<T>>(),
            "RdbmsConnection",
        ));
        types.push((
            ResourceType::host::<RdbmsTransactionEntry<T>>(),
            "RdbmsTransactionEntry",
        ));
        types.push((
            ResourceType::host::<RdbmsResultStreamEntry<T>>(),
            "RdbmsResultStreamEntry",
        ));
    }
    let mut types = Vec::new();
    engine::<crate::services::rdbms::postgres::PostgresType>(&mut types);
    engine::<crate::services::rdbms::mysql::MysqlType>(&mut types);
    engine::<crate::services::rdbms::ignite::IgniteType>(&mut types);
    types
}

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

//! Recipes of the Postgres lazy values and lazy column types.
//!
//! A lazy value holds its value and the representations of its child lazy values. `new` takes the
//! guest's handles of the children but keeps their table entries, and a later `get` gives the
//! guest owned handles of those same entries. Replay runs the same calls, so it rebuilds one tree
//! whose entries the parent and the guest share: when the guest drops its handle of a child, the
//! parent names a deleted entry.
//!
//! The record keeps that sharing. A child that a handle of the image holds is a dependency of its
//! parent: it is recreated once from its own record, and the parent names that entry. A child
//! that no handle holds is host state of its parent alone, so its record is inside the parent's
//! record. Two values that name the same child that no handle holds decline the capture, because
//! the restore cannot give both of them one entry. A value that names a deleted child declines it
//! too, because a `get` would give the guest that child under its old representation.
//!
//! Lazy column types have the same shape and the same rules.

use super::{
    DbColumnTypeResourceRep, DbColumnTypeWithResourceRep, DbValueResourceRep,
    DbValueWithResourceRep, LazyDbColumnTypeEntry, LazyDbValueEntry,
};
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{Recipe, Recorded, declined, decode};
use crate::services::rdbms::postgres::types as postgres_types;
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use futures::future::BoxFuture;
use golem_common::model::oplog::payload::types::{SerializableDbColumnType, SerializableDbValue};
use std::collections::{HashMap, HashSet};
use wasmtime::component::{Resource, ResourceTable, ResourceTableError, ResourceType};

/// Where the children of a lazy value are, without their representations.
#[derive(BinaryCodec)]
enum ValueChildren {
    None,
    Domain,
    Array(u32),
    Composite(u32),
    Range { start: bool, end: bool },
}

#[derive(BinaryCodec)]
struct LazyValueRecord {
    value: SerializableDbValue,
    children: ValueChildren,
    /// The children, in the order of `children`.
    child_records: Vec<ValueChild>,
}

/// A child of a lazy value.
#[derive(BinaryCodec)]
enum ValueChild {
    /// A handle of the image holds the child, so the record depends on it.
    Held,
    /// No handle holds the child, so the record holds it.
    Inline(LazyValueRecord),
}

/// Where the children of a lazy column type are, without their representations.
#[derive(BinaryCodec)]
enum ColumnTypeChildren {
    None,
    Domain,
    Array,
    Composite(u32),
    Range,
}

#[derive(BinaryCodec)]
struct LazyColumnTypeRecord {
    column_type: SerializableDbColumnType,
    children: ColumnTypeChildren,
    /// The children, in the order of `children`.
    child_records: Vec<ColumnTypeChild>,
}

/// A child of a lazy column type.
#[derive(BinaryCodec)]
enum ColumnTypeChild {
    /// A handle of the image holds the child, so the record depends on it.
    Held,
    /// No handle holds the child, so the record holds it.
    Inline(LazyColumnTypeRecord),
}

fn count(len: usize) -> Result<u32, Decline> {
    u32::try_from(len).map_err(|_| Decline(format!("a lazy value has {len} children")))
}

fn value_children(rep: &DbValueResourceRep) -> Result<(ValueChildren, Vec<u32>), Decline> {
    Ok(match rep {
        DbValueResourceRep::None => (ValueChildren::None, Vec::new()),
        DbValueResourceRep::Domain(child) => (ValueChildren::Domain, vec![*child]),
        DbValueResourceRep::Array(children) => (
            ValueChildren::Array(count(children.len())?),
            children.clone(),
        ),
        DbValueResourceRep::Composite(children) => (
            ValueChildren::Composite(count(children.len())?),
            children.clone(),
        ),
        DbValueResourceRep::Range((start, end)) => (
            ValueChildren::Range {
                start: start.is_some(),
                end: end.is_some(),
            },
            start.iter().chain(end.iter()).copied().collect(),
        ),
    })
}

fn value_children_len(children: &ValueChildren) -> usize {
    match children {
        ValueChildren::None => 0,
        ValueChildren::Domain => 1,
        ValueChildren::Array(len) | ValueChildren::Composite(len) => *len as usize,
        ValueChildren::Range { start, end } => usize::from(*start) + usize::from(*end),
    }
}

fn value_rep(children: ValueChildren, reps: &[u32]) -> Result<DbValueResourceRep, String> {
    if reps.len() != value_children_len(&children) {
        return Err(format!(
            "the lazy value has {} children, not {}",
            reps.len(),
            value_children_len(&children)
        ));
    }
    Ok(match children {
        ValueChildren::None => DbValueResourceRep::None,
        ValueChildren::Domain => DbValueResourceRep::Domain(reps[0]),
        ValueChildren::Array(_) => DbValueResourceRep::Array(reps.to_vec()),
        ValueChildren::Composite(_) => DbValueResourceRep::Composite(reps.to_vec()),
        ValueChildren::Range { start, end } => {
            let mut reps = reps.iter().copied();
            DbValueResourceRep::Range((
                start.then(|| reps.next()).flatten(),
                end.then(|| reps.next()).flatten(),
            ))
        }
    })
}

fn column_type_children(
    rep: &DbColumnTypeResourceRep,
) -> Result<(ColumnTypeChildren, Vec<u32>), Decline> {
    Ok(match rep {
        DbColumnTypeResourceRep::None => (ColumnTypeChildren::None, Vec::new()),
        DbColumnTypeResourceRep::Domain(child) => (ColumnTypeChildren::Domain, vec![*child]),
        DbColumnTypeResourceRep::Array(child) => (ColumnTypeChildren::Array, vec![*child]),
        DbColumnTypeResourceRep::Composite(children) => (
            ColumnTypeChildren::Composite(count(children.len())?),
            children.clone(),
        ),
        DbColumnTypeResourceRep::Range(child) => (ColumnTypeChildren::Range, vec![*child]),
    })
}

fn column_type_children_len(children: &ColumnTypeChildren) -> usize {
    match children {
        ColumnTypeChildren::None => 0,
        ColumnTypeChildren::Domain | ColumnTypeChildren::Array | ColumnTypeChildren::Range => 1,
        ColumnTypeChildren::Composite(len) => *len as usize,
    }
}

fn column_type_rep(
    children: ColumnTypeChildren,
    reps: &[u32],
) -> Result<DbColumnTypeResourceRep, String> {
    if reps.len() != column_type_children_len(&children) {
        return Err(format!(
            "the lazy column type has {} children, not {}",
            reps.len(),
            column_type_children_len(&children)
        ));
    }
    Ok(match children {
        ColumnTypeChildren::None => DbColumnTypeResourceRep::None,
        ColumnTypeChildren::Domain => DbColumnTypeResourceRep::Domain(reps[0]),
        ColumnTypeChildren::Array => DbColumnTypeResourceRep::Array(reps[0]),
        ColumnTypeChildren::Composite(_) => DbColumnTypeResourceRep::Composite(reps.to_vec()),
        ColumnTypeChildren::Range => DbColumnTypeResourceRep::Range(reps[0]),
    })
}

/// The children of the lazy values that the held lazy values reach without passing through
/// another held value, with the number of values that name each.
fn unheld_children<T: 'static>(
    table: &ResourceTable,
    held: &HashSet<u32>,
    children: fn(&T) -> Result<Vec<u32>, Decline>,
) -> Result<HashMap<u32, usize>, Decline> {
    let mut named = HashMap::new();
    let mut pending: Vec<u32> = held.iter().copied().collect();
    let mut seen = HashSet::new();
    while let Some(rep) = pending.pop() {
        let Ok(entry) = table.get(&Resource::<T>::new_borrow(rep)) else {
            continue;
        };
        for child in children(entry)? {
            if held.contains(&child) {
                continue;
            }
            *named.entry(child).or_insert(0) += 1;
            if seen.insert(child) {
                pending.push(child);
            }
        }
    }
    Ok(named)
}

fn check_unshared(named: &HashMap<u32, usize>, child: u32) -> Result<(), Decline> {
    match named.get(&child) {
        Some(count) if *count > 1 => Err(Decline(format!(
            "{count} lazy values name the child {child}, which no handle holds"
        ))),
        _ => Ok(()),
    }
}

fn lazy_value_children(entry: &LazyDbValueEntry) -> Result<Vec<u32>, Decline> {
    Ok(value_children(&entry.value.resource_rep)?.1)
}

fn lazy_column_type_children(entry: &LazyDbColumnTypeEntry) -> Result<Vec<u32>, Decline> {
    Ok(column_type_children(&entry.value.resource_rep)?.1)
}

fn record_value(
    table: &ResourceTable,
    rep: u32,
    held: &HashSet<u32>,
    named: &HashMap<u32, usize>,
    depends: &mut Vec<u32>,
) -> Result<LazyValueRecord, Decline> {
    let value = &table
        .get(&Resource::<LazyDbValueEntry>::new_borrow(rep))
        .map_err(|_| Decline(format!("the lazy value names the dropped child {rep}")))?
        .value;
    let (children, reps) = value_children(&value.resource_rep)?;
    let mut child_records = Vec::with_capacity(reps.len());
    for child in reps {
        if held.contains(&child) {
            table
                .get(&Resource::<LazyDbValueEntry>::new_borrow(child))
                .map_err(|_| Decline(format!("the lazy value names the dropped child {child}")))?;
            depends.push(child);
            child_records.push(ValueChild::Held);
        } else {
            check_unshared(named, child)?;
            child_records.push(ValueChild::Inline(record_value(
                table, child, held, named, depends,
            )?));
        }
    }
    Ok(LazyValueRecord {
        value: value.value.clone().into(),
        children,
        child_records,
    })
}

fn held_value_children(record: &LazyValueRecord) -> usize {
    record
        .child_records
        .iter()
        .map(|child| match child {
            ValueChild::Held => 1,
            ValueChild::Inline(record) => held_value_children(record),
        })
        .sum()
}

fn recreate_value(
    table: &mut ResourceTable,
    record: LazyValueRecord,
    depends: &mut impl Iterator<Item = u32>,
) -> Result<u32, String> {
    let mut reps = Vec::with_capacity(record.child_records.len());
    for child in record.child_records {
        reps.push(match child {
            ValueChild::Held => depends
                .next()
                .ok_or("the lazy value depends on fewer values than it holds")?,
            ValueChild::Inline(record) => recreate_value(table, record, depends)?,
        });
    }
    let value = DbValueWithResourceRep::new(
        postgres_types::DbValue::try_from(record.value)?,
        value_rep(record.children, &reps)?,
    )?;
    table
        .push(LazyDbValueEntry::new(value))
        .map(|resource| resource.rep())
        .map_err(|error| error.to_string())
}

fn record_column_type(
    table: &ResourceTable,
    rep: u32,
    held: &HashSet<u32>,
    named: &HashMap<u32, usize>,
    depends: &mut Vec<u32>,
) -> Result<LazyColumnTypeRecord, Decline> {
    let value = &table
        .get(&Resource::<LazyDbColumnTypeEntry>::new_borrow(rep))
        .map_err(|_| {
            Decline(format!(
                "the lazy column type names the dropped child {rep}"
            ))
        })?
        .value;
    let (children, reps) = column_type_children(&value.resource_rep)?;
    let mut child_records = Vec::with_capacity(reps.len());
    for child in reps {
        if held.contains(&child) {
            table
                .get(&Resource::<LazyDbColumnTypeEntry>::new_borrow(child))
                .map_err(|_| {
                    Decline(format!(
                        "the lazy column type names the dropped child {child}"
                    ))
                })?;
            depends.push(child);
            child_records.push(ColumnTypeChild::Held);
        } else {
            check_unshared(named, child)?;
            child_records.push(ColumnTypeChild::Inline(record_column_type(
                table, child, held, named, depends,
            )?));
        }
    }
    Ok(LazyColumnTypeRecord {
        column_type: value.value.clone().into(),
        children,
        child_records,
    })
}

fn held_column_type_children(record: &LazyColumnTypeRecord) -> usize {
    record
        .child_records
        .iter()
        .map(|child| match child {
            ColumnTypeChild::Held => 1,
            ColumnTypeChild::Inline(record) => held_column_type_children(record),
        })
        .sum()
}

fn recreate_column_type(
    table: &mut ResourceTable,
    record: LazyColumnTypeRecord,
    depends: &mut impl Iterator<Item = u32>,
) -> Result<u32, String> {
    let mut reps = Vec::with_capacity(record.child_records.len());
    for child in record.child_records {
        reps.push(match child {
            ColumnTypeChild::Held => depends
                .next()
                .ok_or("the lazy column type depends on fewer types than it holds")?,
            ColumnTypeChild::Inline(record) => recreate_column_type(table, record, depends)?,
        });
    }
    let value = DbColumnTypeWithResourceRep::new(
        postgres_types::DbColumnType::try_from(record.column_type)?,
        column_type_rep(record.children, &reps)?,
    )?;
    table
        .push(LazyDbColumnTypeEntry::new(value))
        .map(|resource| resource.rep())
        .map_err(|error| error.to_string())
}

/// Deletes the entry at `rep` and the children that it reaches. A value shares a child with the
/// handle that holds it, and the restore deletes a value before the resources it depends on, so
/// an entry that is gone already is deleted; any other failure is an error.
fn discard_tree<T: Send + 'static>(
    table: &mut ResourceTable,
    rep: u32,
    children: fn(&T) -> Result<Vec<u32>, Decline>,
) -> Result<(), String> {
    let entry = match table.delete(Resource::<T>::new_own(rep)) {
        Ok(entry) => entry,
        Err(ResourceTableError::NotPresent) => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    for child in children(&entry).map_err(|decline| decline.0)? {
        discard_tree(table, child, children)?;
    }
    Ok(())
}

struct LazyValueRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for LazyValueRecipe {
    fn name(&self) -> &'static str {
        "golem:rdbms/postgres.lazy-db-value"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<LazyDbValueEntry>()
    }

    /// Records the value as if no other handle held a child of it.
    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let held = HashSet::from([rep]);
            self.record_among(ctx, rep, &held).await
        })
    }

    fn record_among<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
        held: &'a HashSet<u32>,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let table = ctx.table();
            table
                .get(&Resource::<LazyDbValueEntry>::new_borrow(rep))
                .map_err(declined)?;
            let named = unheld_children(table, held, lazy_value_children)?;
            let mut depends = Vec::new();
            let record = record_value(table, rep, held, &named, &mut depends)?;
            Recorded::depending_on(&record, depends)
        })
    }

    fn dependencies(&self, payload: &[u8]) -> Result<Vec<ResourceType>, String> {
        Ok(vec![
            ResourceType::host::<LazyDbValueEntry>();
            held_value_children(&decode(payload)?)
        ])
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            let mut depends = depends.iter().copied();
            let rep = recreate_value(ctx.table(), decode(payload)?, &mut depends)?;
            match depends.next() {
                Some(_) => Err("the lazy value depends on more values than it holds".to_string()),
                None => Ok(rep),
            }
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        discard_tree(ctx.table(), rep, lazy_value_children)
    }
}

struct LazyColumnTypeRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for LazyColumnTypeRecipe {
    fn name(&self) -> &'static str {
        "golem:rdbms/postgres.lazy-db-column-type"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<LazyDbColumnTypeEntry>()
    }

    /// Records the column type as if no other handle held a child of it.
    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let held = HashSet::from([rep]);
            self.record_among(ctx, rep, &held).await
        })
    }

    fn record_among<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
        held: &'a HashSet<u32>,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let table = ctx.table();
            table
                .get(&Resource::<LazyDbColumnTypeEntry>::new_borrow(rep))
                .map_err(declined)?;
            let named = unheld_children(table, held, lazy_column_type_children)?;
            let mut depends = Vec::new();
            let record = record_column_type(table, rep, held, &named, &mut depends)?;
            Recorded::depending_on(&record, depends)
        })
    }

    fn dependencies(&self, payload: &[u8]) -> Result<Vec<ResourceType>, String> {
        Ok(vec![
            ResourceType::host::<LazyDbColumnTypeEntry>();
            held_column_type_children(&decode(payload)?)
        ])
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            let mut depends = depends.iter().copied();
            let rep = recreate_column_type(ctx.table(), decode(payload)?, &mut depends)?;
            match depends.next() {
                Some(_) => {
                    Err("the lazy column type depends on more types than it holds".to_string())
                }
                None => Ok(rep),
            }
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        discard_tree(ctx.table(), rep, lazy_column_type_children)
    }
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(LazyValueRecipe));
    recipes.push(Box::new(LazyColumnTypeRecipe));
}

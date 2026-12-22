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
//! too, because a `get` would give the guest that child under its old representation. A capture
//! claims each child that a record holds inside it once, so a second claim finds the sharing
//! without a scan of the other trees.
//!
//! A restore deletes the trees that the core initializer holds after it recreated the image's
//! trees, and a recreated entry can take the slot of a child that the initializer dropped. So the
//! restore first checks that every child of those trees is present, and a dropped one is a miss.
//!
//! Lazy column types have the same shape and the same rules.

use super::{
    DbColumnTypeResourceRep, DbColumnTypeWithResourceRep, DbValueResourceRep,
    DbValueWithResourceRep, LazyDbColumnTypeEntry, LazyDbValueEntry,
};
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{
    CaptureScope, Copies, RECORD_CAP, Recipe, Recorded, declined, decode,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::services::rdbms::postgres::types as postgres_types;
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use futures::future::BoxFuture;
use golem_common::model::oplog::payload::types::{SerializableDbColumnType, SerializableDbValue};
use std::collections::HashSet;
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

/// Claims the child at `child`, which no handle holds, for the record that holds it inside itself.
fn claim(scope: &mut CaptureScope, child: u32) -> Result<(), Decline> {
    if scope.claim(child) {
        Ok(())
    } else {
        Err(Decline(format!(
            "two lazy values name the child {child}, which no handle holds"
        )))
    }
}

/// Checks that every child that the entry at `rep` reaches is present, so that a discard of the
/// entry deletes only entries of its own tree. A child whose entry is gone names a slot that a
/// recreation may take.
fn check_tree<T: 'static>(
    table: &ResourceTable,
    rep: u32,
    children: fn(&T) -> Result<Vec<u32>, Decline>,
) -> Result<(), String> {
    let mut pending = vec![rep];
    let mut seen = HashSet::new();
    while let Some(rep) = pending.pop() {
        if !seen.insert(rep) {
            continue;
        }
        let entry = table
            .get(&Resource::<T>::new_borrow(rep))
            .map_err(|_| format!("the lazy value names the dropped child {rep}"))?;
        pending.extend(children(entry).map_err(|decline| decline.0)?);
    }
    Ok(())
}

fn lazy_value_children(entry: &LazyDbValueEntry) -> Result<Vec<u32>, Decline> {
    Ok(value_children(&entry.value.resource_rep)?.1)
}

fn lazy_column_type_children(entry: &LazyDbColumnTypeEntry) -> Result<Vec<u32>, Decline> {
    Ok(column_type_children(&entry.value.resource_rep)?.1)
}

/// The children of a lazy entry, borrowed from its representation.
struct ChildReps<'a> {
    list: &'a [u32],
    range: [Option<u32>; 2],
}

impl ChildReps<'_> {
    fn of(list: &[u32]) -> ChildReps<'_> {
        ChildReps {
            list,
            range: [None, None],
        }
    }

    fn len(&self) -> usize {
        self.list.len() + self.range.iter().flatten().count()
    }

    fn get(&self, index: usize) -> Option<u32> {
        match self.list.get(index) {
            Some(rep) => Some(*rep),
            None => self
                .range
                .iter()
                .flatten()
                .nth(index - self.list.len())
                .copied(),
        }
    }
}

fn lazy_value_child_reps(entry: &LazyDbValueEntry) -> ChildReps<'_> {
    match &entry.value.resource_rep {
        DbValueResourceRep::None => ChildReps::of(&[]),
        DbValueResourceRep::Domain(child) => ChildReps::of(std::slice::from_ref(child)),
        DbValueResourceRep::Array(children) | DbValueResourceRep::Composite(children) => {
            ChildReps::of(children)
        }
        DbValueResourceRep::Range((start, end)) => ChildReps {
            list: &[],
            range: [*start, *end],
        },
    }
}

fn lazy_column_type_child_reps(entry: &LazyDbColumnTypeEntry) -> ChildReps<'_> {
    match &entry.value.resource_rep {
        DbColumnTypeResourceRep::None => ChildReps::of(&[]),
        DbColumnTypeResourceRep::Domain(child)
        | DbColumnTypeResourceRep::Array(child)
        | DbColumnTypeResourceRep::Range(child) => ChildReps::of(std::slice::from_ref(child)),
        DbColumnTypeResourceRep::Composite(children) => ChildReps::of(children),
    }
}

/// The executor memory that one [`tree_copies`] walk takes at most besides the tree: its stack and
/// its set of seen entries, for `RECORD_CAP` + 1 entries. A growing list or table may hold its old
/// and its new buffer at once, and up to twice the entries that it holds.
const TREE_WALK_SCRATCH: u64 = ((RECORD_CAP + 1)
    * (3 * size_of::<(ChildReps<'static>, usize)>() + 4 * (size_of::<u32>() + 1)))
    as u64;

/// What recording the tree at `rep` within `scope` copies at most: the value and the child list
/// of each entry that it reaches. A child that a handle of the scope holds counts only its slot,
/// because the record depends on it instead of holding it. A child that is gone declines, as the
/// record does.
///
/// The walk borrows the child lists and declines as soon as the nested values pass
/// `RECORD_CAP`. Each entry that the walk sees counts at least one byte of nested values, so the
/// stack and the set of the entries that the walk saw hold no more than `RECORD_CAP` + 1 entries,
/// which [`TREE_WALK_SCRATCH`] bounds.
fn tree_copies<T: Send + 'static>(
    table: &ResourceTable,
    rep: u32,
    scope: &CaptureScope,
    value: fn(&T) -> Copies,
    children: for<'a> fn(&'a T) -> ChildReps<'a>,
) -> Result<Copies, Decline> {
    let mut copies = Copies::default();
    let mut seen = HashSet::new();
    let mut stack: Vec<(ChildReps<'_>, usize)> = Vec::new();
    let mut next = Some(rep);
    loop {
        if let Some(rep) = next.take()
            && seen.insert(rep)
        {
            let entry = table
                .get(&Resource::<T>::new_borrow(rep))
                .map_err(|_| Decline(format!("the lazy value names the dropped child {rep}")))?;
            let reps = children(entry);
            copies = copies + value(entry) + Copies::slots::<ValueChild>(reps.len());
            copies.bound()?;
            stack.push((reps, 0));
        }
        let Some((reps, index)) = stack.last_mut() else {
            break;
        };
        match reps.get(*index) {
            Some(child) => {
                *index += 1;
                next = (!scope.holds(child)).then_some(child);
            }
            None => {
                stack.pop();
            }
        }
    }
    Ok(copies)
}

fn record_value(
    table: &ResourceTable,
    rep: u32,
    scope: &mut CaptureScope,
    depends: &mut Vec<u32>,
) -> Result<LazyValueRecord, Decline> {
    let value = &table
        .get(&Resource::<LazyDbValueEntry>::new_borrow(rep))
        .map_err(|_| Decline(format!("the lazy value names the dropped child {rep}")))?
        .value;
    let (children, reps) = value_children(&value.resource_rep)?;
    let mut child_records = Vec::with_capacity(reps.len());
    for child in reps {
        if scope.holds(child) {
            table
                .get(&Resource::<LazyDbValueEntry>::new_borrow(child))
                .map_err(|_| Decline(format!("the lazy value names the dropped child {child}")))?;
            depends.push(child);
            child_records.push(ValueChild::Held);
        } else {
            claim(scope, child)?;
            child_records.push(ValueChild::Inline(record_value(
                table, child, scope, depends,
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
        .push_resource(LazyDbValueEntry::new(value))
        .map(|resource| resource.rep())
        .map_err(|error| error.to_string())
}

fn record_column_type(
    table: &ResourceTable,
    rep: u32,
    scope: &mut CaptureScope,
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
        if scope.holds(child) {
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
            claim(scope, child)?;
            child_records.push(ColumnTypeChild::Inline(record_column_type(
                table, child, scope, depends,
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
        .push_resource(LazyDbColumnTypeEntry::new(value))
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

    fn bound_scratch(&self) -> u64 {
        TREE_WALK_SCRATCH
    }

    fn record_bound(
        &self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        rep: u32,
        scope: &CaptureScope,
    ) -> Result<u64, Decline> {
        let table = ctx.table();
        tree_copies(
            table,
            rep,
            scope,
            |entry: &LazyDbValueEntry| Copies::debug(&entry.value.value),
            lazy_value_child_reps,
        )?
        .bound()
    }

    /// Records the value as if no other handle held a child of it.
    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let mut scope = CaptureScope::new([rep]);
            self.record_among(ctx, rep, &mut scope).await
        })
    }

    fn record_among<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
        scope: &'a mut CaptureScope,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let table = ctx.table();
            table
                .get(&Resource::<LazyDbValueEntry>::new_borrow(rep))
                .map_err(declined)?;
            let mut depends = Vec::new();
            let record = record_value(table, rep, scope, &mut depends)?;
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

    fn check_displaced(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        check_tree(ctx.table(), rep, lazy_value_children)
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

    fn bound_scratch(&self) -> u64 {
        TREE_WALK_SCRATCH
    }

    fn record_bound(
        &self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        rep: u32,
        scope: &CaptureScope,
    ) -> Result<u64, Decline> {
        let table = ctx.table();
        tree_copies(
            table,
            rep,
            scope,
            |entry: &LazyDbColumnTypeEntry| Copies::debug(&entry.value.value),
            lazy_column_type_child_reps,
        )?
        .bound()
    }

    /// Records the column type as if no other handle held a child of it.
    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let mut scope = CaptureScope::new([rep]);
            self.record_among(ctx, rep, &mut scope).await
        })
    }

    fn record_among<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
        scope: &'a mut CaptureScope,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let table = ctx.table();
            table
                .get(&Resource::<LazyDbColumnTypeEntry>::new_borrow(rep))
                .map_err(declined)?;
            let mut depends = Vec::new();
            let record = record_column_type(table, rep, scope, &mut depends)?;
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

    fn check_displaced(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        check_tree(ctx.table(), rep, lazy_column_type_children)
    }
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(LazyValueRecipe));
    recipes.push(Box::new(LazyColumnTypeRecipe));
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    fn text_value(table: &mut ResourceTable, text: &str) -> u32 {
        let value = DbValueWithResourceRep::new(
            postgres_types::DbValue::Text(text.to_string()),
            DbValueResourceRep::None,
        )
        .unwrap();
        table
            .push_resource(LazyDbValueEntry::new(value))
            .unwrap()
            .rep()
    }

    fn text_column_type(table: &mut ResourceTable) -> u32 {
        let value = DbColumnTypeWithResourceRep::new(
            postgres_types::DbColumnType::Text,
            DbColumnTypeResourceRep::None,
        )
        .unwrap();
        table
            .push_resource(LazyDbColumnTypeEntry::new(value))
            .unwrap()
            .rep()
    }

    fn text_array(table: &mut ResourceTable, children: Vec<u32>) -> u32 {
        let value = DbValueWithResourceRep::new(
            postgres_types::DbValue::Array(Vec::new()),
            DbValueResourceRep::Array(children),
        )
        .unwrap();
        table
            .push_resource(LazyDbValueEntry::new(value))
            .unwrap()
            .rep()
    }

    fn value_copies(entry: &LazyDbValueEntry) -> Copies {
        Copies::debug(&entry.value.value)
    }

    #[test]
    fn a_tree_counts_a_shared_child_once() {
        let mut table = ResourceTable::new();
        let child = text_value(&mut table, "shared");
        let parent = text_array(&mut table, vec![child, child]);
        let entry = |rep| {
            table
                .get(&Resource::<LazyDbValueEntry>::new_borrow(rep))
                .unwrap()
        };
        let expected = value_copies(entry(parent))
            + Copies::slots::<ValueChild>(2)
            + value_copies(entry(child));
        assert_eq!(
            tree_copies(
                &table,
                parent,
                &CaptureScope::new([parent]),
                value_copies,
                lazy_value_child_reps
            ),
            Ok(expected)
        );
    }

    /// The guest holds a lazy array and the handle of its one 40 KiB element. The array value
    /// holds the element's value too, as a query result does, so the array alone fits the cap
    /// but the array with its element inline does not. With the element held, the record of the
    /// array depends on it and the element has its own record.
    #[test]
    fn a_child_that_a_handle_holds_counts_only_its_slot() {
        let mut table = ResourceTable::new();
        let text = "x".repeat(40 << 10);
        let child = text_value(&mut table, &text);
        let value = DbValueWithResourceRep::new(
            postgres_types::DbValue::Array(vec![postgres_types::DbValue::Text(text)]),
            DbValueResourceRep::Array(vec![child]),
        )
        .unwrap();
        let parent = table
            .push_resource(LazyDbValueEntry::new(value))
            .unwrap()
            .rep();

        let held = tree_copies(
            &table,
            parent,
            &CaptureScope::new([parent, child]),
            value_copies,
            lazy_value_child_reps,
        );
        assert!(
            held.and_then(Copies::bound).is_ok(),
            "the array with a held element fits the cap"
        );
        let inline = tree_copies(
            &table,
            parent,
            &CaptureScope::new([parent]),
            value_copies,
            lazy_value_child_reps,
        );
        assert!(
            inline.is_err(),
            "the array with its element inline copies both 40 KiB texts, more than the cap"
        );
    }

    #[test]
    fn a_tree_that_names_a_missing_child_declines() {
        let mut table = ResourceTable::new();
        let child = text_value(&mut table, "dropped");
        let parent = text_array(&mut table, vec![child]);
        table
            .delete(Resource::<LazyDbValueEntry>::new_own(child))
            .unwrap();
        assert_eq!(
            tree_copies(
                &table,
                parent,
                &CaptureScope::new([parent]),
                value_copies,
                lazy_value_child_reps
            ),
            Err(Decline(format!(
                "the lazy value names the dropped child {child}"
            )))
        );
    }

    #[test]
    fn a_wide_tree_over_the_cap_declines() {
        let mut table = ResourceTable::new();
        let children = (0..RECORD_CAP / 8)
            .map(|index| text_value(&mut table, &format!("{index:08}")))
            .collect();
        let parent = text_array(&mut table, children);
        assert!(
            tree_copies(
                &table,
                parent,
                &CaptureScope::new([parent]),
                value_copies,
                lazy_value_child_reps
            )
            .is_err()
        );
    }

    /// A lazy array of one text child, which the guest dropped after `get`, and a new entry
    /// that takes the child's slot, as a recreation during a restore does.
    #[test]
    fn a_tree_that_names_a_dropped_child_fails_its_check_before_a_slot_is_reused() {
        let mut table = ResourceTable::new();
        let child = text_value(&mut table, "first");
        let parent = table
            .push_resource(LazyDbValueEntry::new(
                DbValueWithResourceRep::new(
                    postgres_types::DbValue::Array(vec![postgres_types::DbValue::Text(
                        "first".to_string(),
                    )]),
                    DbValueResourceRep::Array(vec![child]),
                )
                .unwrap(),
            ))
            .unwrap()
            .rep();
        assert_eq!(check_tree(&table, parent, lazy_value_children), Ok(()));

        table
            .delete(Resource::<LazyDbValueEntry>::new_own(child))
            .unwrap();
        assert_eq!(
            check_tree(&table, parent, lazy_value_children),
            Err(format!("the lazy value names the dropped child {child}"))
        );
        let restored = text_value(&mut table, "restored");
        assert_eq!(
            restored, child,
            "the new entry takes the dropped child's slot"
        );
        assert_eq!(
            check_tree(&table, parent, lazy_value_children),
            Ok(()),
            "after the reuse the slot holds a live entry, so only a check before any recreation \
             finds the dropped child"
        );
    }

    #[test]
    fn a_column_type_tree_that_names_a_dropped_child_fails_its_check() {
        let mut table = ResourceTable::new();
        let child = text_column_type(&mut table);
        let parent = table
            .push_resource(LazyDbColumnTypeEntry::new(
                DbColumnTypeWithResourceRep::new(
                    postgres_types::DbColumnType::Array(Box::new(
                        postgres_types::DbColumnType::Text,
                    )),
                    DbColumnTypeResourceRep::Array(child),
                )
                .unwrap(),
            ))
            .unwrap()
            .rep();
        assert_eq!(
            check_tree(&table, parent, lazy_column_type_children),
            Ok(())
        );

        table
            .delete(Resource::<LazyDbColumnTypeEntry>::new_own(child))
            .unwrap();
        assert_eq!(
            check_tree(&table, parent, lazy_column_type_children),
            Err(format!("the lazy value names the dropped child {child}"))
        );
        let restored = text_column_type(&mut table);
        assert_eq!(
            restored, child,
            "the new entry takes the dropped child's slot"
        );
        assert_eq!(
            check_tree(&table, parent, lazy_column_type_children),
            Ok(()),
            "after the reuse the slot holds a live entry, so only a check before any recreation \
             finds the dropped child"
        );
    }

    /// The discard of a checked tree deletes its own entries and leaves an entry that a
    /// recreation pushed afterwards.
    #[test]
    fn the_discard_of_a_checked_tree_leaves_a_recreated_entry() {
        let mut table = ResourceTable::new();
        let child = text_value(&mut table, "first");
        let parent = table
            .push_resource(LazyDbValueEntry::new(
                DbValueWithResourceRep::new(
                    postgres_types::DbValue::Array(vec![postgres_types::DbValue::Text(
                        "first".to_string(),
                    )]),
                    DbValueResourceRep::Array(vec![child]),
                )
                .unwrap(),
            ))
            .unwrap()
            .rep();
        assert_eq!(check_tree(&table, parent, lazy_value_children), Ok(()));
        let restored = text_value(&mut table, "restored");

        assert_eq!(
            discard_tree(&mut table, parent, lazy_value_children),
            Ok(())
        );
        assert!(
            table
                .get(&Resource::<LazyDbValueEntry>::new_borrow(child))
                .is_err()
        );
        assert!(
            table
                .get(&Resource::<LazyDbValueEntry>::new_borrow(restored))
                .is_ok(),
            "the recreated entry stays"
        );
    }
}

crate::durable_host::runtime_image::resources::host_resources! {
    LazyDbValueEntry,
    LazyDbColumnTypeEntry,
}

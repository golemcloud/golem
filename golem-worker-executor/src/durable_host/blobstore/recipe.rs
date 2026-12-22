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

//! Recipes of the blob storage resources.
//!
//! A container and a value hold only data that replay rebuilds from the
//! recorded calls. An incoming value holds a live authorization permit only in live execution;
//! replay rebuilds it without one, and so does the recipe.

use super::types::{ContainerEntry, IncomingValueEntry, OutgoingValueEntry};
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{Copies, Plain, Recipe};
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use std::sync::{Arc, RwLock};

fn read<T: Clone>(value: &Arc<RwLock<T>>) -> Result<T, Decline> {
    value
        .read()
        .map(|value| value.clone())
        .map_err(|_| Decline("a blob storage lock is poisoned".to_string()))
}

/// The bytes of `body`. A poisoned lock counts nothing, because the record then declines.
fn body_copies(body: &Arc<RwLock<Vec<u8>>>) -> Result<Copies, Decline> {
    Ok(Copies::bytes(
        body.read().map(|body| body.len()).unwrap_or(0),
    ))
}

#[derive(BinaryCodec)]
struct ContainerRecord {
    name: String,
    created_at: u64,
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(Plain::<Ctx, ContainerEntry, ContainerRecord> {
        name: "wasi:blobstore/container",
        copies: |_, entry| Ok(Copies::bytes(entry.name.len())),
        record: |_, entry| {
            Ok(ContainerRecord {
                name: entry.name.clone(),
                created_at: entry.created_at,
            })
        },
        recreate: |_, record| Ok(ContainerEntry::new(record.name, record.created_at)),
    }));
    recipes.push(Box::new(Plain::<Ctx, IncomingValueEntry, Vec<u8>> {
        name: "wasi:blobstore/incoming-value",
        copies: |_, entry| body_copies(&entry.body),
        record: |_, entry| read(&entry.body),
        recreate: |_, body| Ok(IncomingValueEntry::new(body, None)),
    }));
    recipes.push(Box::new(Plain::<Ctx, OutgoingValueEntry, Vec<u8>> {
        name: "wasi:blobstore/outgoing-value",
        copies: |_, entry| body_copies(&entry.body),
        record: |_, entry| read(&entry.body),
        recreate: |_, body| {
            let entry = OutgoingValueEntry::new();
            *entry
                .body
                .write()
                .map_err(|_| "a blob storage lock is poisoned".to_string())? = body;
            Ok(entry)
        },
    }));
}

crate::durable_host::runtime_image::resources::host_resources! {
    ContainerEntry,
    IncomingValueEntry,
    OutgoingValueEntry,
}

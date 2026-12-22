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

//! Recipes of the key-value resources.
//!
//! A bucket, an error and a value hold only data that replay rebuilds from the recorded calls.
//!
//! A cache future holds the durable call that it began until the guest takes its result. A
//! begun live call keeps a live call permit, and a runtime image is taken only when no live call
//! is in flight, so an image holds only futures whose result the guest took. Such a future is
//! its key and, for a set, its value. A vacancy and the value that fills it hold a live
//! authorization permit only in live execution; replay rebuilds them without one, and so does
//! the recipe.

use super::caching::{
    CacheFutureExistsResultEntry, CacheFutureGetOrSetResultEntry, CacheFutureGetResultEntry,
    CacheFutureResultEntry, CacheFutureResultOperation, CacheVacancyClaim, CacheVacancyEntry,
};
use super::error::ErrorEntry;
use super::types::{BucketEntry, CacheFillState, IncomingValueEntry, OutgoingValueEntry};
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{Copies, Plain, Recipe};
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use golem_common::model::environment::EnvironmentId;
use std::sync::{Arc, Mutex, RwLock};

fn in_flight() -> Decline {
    Decline("a key-value cache call is in flight".to_string())
}

/// Declines when the durable call that `session` holds is still in flight.
fn settled<T>(session: &Mutex<Option<T>>) -> Result<(), Decline> {
    match session.lock() {
        Ok(session) if session.is_none() => Ok(()),
        _ => Err(in_flight()),
    }
}

fn no_session<T>() -> Arc<Mutex<Option<T>>> {
    Arc::new(Mutex::new(None))
}

fn body(body: &Arc<RwLock<Vec<u8>>>) -> Result<Vec<u8>, Decline> {
    body.read()
        .map(|body| body.clone())
        .map_err(|_| Decline("a key-value body lock is poisoned".to_string()))
}

/// The bytes of `body`. A poisoned lock counts nothing, because the record then declines.
fn body_copies(body: &Arc<RwLock<Vec<u8>>>) -> Copies {
    Copies::bytes(body.read().map(|body| body.len()).unwrap_or(0))
}

#[derive(BinaryCodec)]
struct CacheKeyRecord {
    environment_id: EnvironmentId,
    key: String,
}

#[derive(BinaryCodec)]
enum CacheResultRecord {
    Set {
        environment_id: EnvironmentId,
        key: String,
        value: Vec<u8>,
    },
    Delete {
        environment_id: EnvironmentId,
        key: String,
    },
}

#[derive(BinaryCodec)]
struct VacancyRecord {
    environment_id: EnvironmentId,
    key: String,
    filled: bool,
}

#[derive(BinaryCodec)]
struct OutgoingValueRecord {
    body: Vec<u8>,
    /// The vacancy key of a value that fills a cache entry.
    fill: Option<CacheKeyRecord>,
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(Plain::<Ctx, BucketEntry, String> {
        name: "wasi:keyvalue/bucket",
        copies: |_, entry| Ok(Copies::bytes(entry.name.len())),
        record: |_, entry| Ok(entry.name.clone()),
        recreate: |_, name| Ok(BucketEntry::new(name)),
    }));
    recipes.push(Box::new(Plain::<Ctx, ErrorEntry, String> {
        name: "wasi:keyvalue/error",
        copies: |_, entry| Ok(Copies::bytes(entry.trace.len())),
        record: |_, entry| Ok(entry.trace.clone()),
        recreate: |_, trace| Ok(ErrorEntry::new(trace)),
    }));
    recipes.push(Box::new(Plain::<Ctx, IncomingValueEntry, Vec<u8>> {
        name: "wasi:keyvalue/incoming-value",
        copies: |_, entry| Ok(body_copies(&entry.body)),
        record: |_, entry| body(&entry.body),
        recreate: |_, body| Ok(IncomingValueEntry::new(body)),
    }));
    recipes.push(Box::new(Plain::<
        Ctx,
        OutgoingValueEntry,
        OutgoingValueRecord,
    > {
        name: "wasi:keyvalue/outgoing-value",
        copies: |_, entry| {
            let key = entry.cache_fill.as_ref().map_or(0, |fill| fill.key.len());
            Ok(body_copies(&entry.body) + Copies::bytes(key))
        },
        record: |_, entry| {
            let fill = match &entry.cache_fill {
                None => None,
                Some(fill) => {
                    settled(&fill.handle)?;
                    Some(CacheKeyRecord {
                        environment_id: fill.environment_id,
                        key: fill.key.clone(),
                    })
                }
            };
            Ok(OutgoingValueRecord {
                body: body(&entry.body)?,
                fill,
            })
        },
        recreate: |_, record| {
            let entry = match record.fill {
                None => OutgoingValueEntry::new(),
                Some(fill) => OutgoingValueEntry::new_cache_fill(CacheFillState {
                    handle: no_session(),
                    environment_id: fill.environment_id,
                    key: fill.key,
                    _permit: None,
                }),
            };
            *entry
                .body
                .write()
                .map_err(|_| "a key-value body lock is poisoned".to_string())? = record.body;
            Ok(entry)
        },
    }));
    recipes.push(Box::new(Plain::<
        Ctx,
        CacheFutureGetResultEntry,
        CacheKeyRecord,
    > {
        name: "wasi:keyvalue/cache.future-get-result",
        copies: |_, entry| Ok(Copies::bytes(entry.key.len())),
        record: |_, entry| {
            settled(&entry.handle)?;
            Ok(CacheKeyRecord {
                environment_id: entry.environment_id,
                key: entry.key.clone(),
            })
        },
        recreate: |_, record| {
            Ok(CacheFutureGetResultEntry {
                handle: no_session(),
                environment_id: record.environment_id,
                key: record.key,
                denied: None,
            })
        },
    }));
    recipes.push(Box::new(Plain::<
        Ctx,
        CacheFutureExistsResultEntry,
        CacheKeyRecord,
    > {
        name: "wasi:keyvalue/cache.future-exists-result",
        copies: |_, entry| Ok(Copies::bytes(entry.key.len())),
        record: |_, entry| {
            settled(&entry.handle)?;
            Ok(CacheKeyRecord {
                environment_id: entry.environment_id,
                key: entry.key.clone(),
            })
        },
        recreate: |_, record| {
            Ok(CacheFutureExistsResultEntry {
                handle: no_session(),
                environment_id: record.environment_id,
                key: record.key,
                denied: None,
            })
        },
    }));
    recipes.push(Box::new(Plain::<
        Ctx,
        CacheFutureGetOrSetResultEntry,
        CacheKeyRecord,
    > {
        name: "wasi:keyvalue/cache.future-get-or-set-result",
        copies: |_, entry| Ok(Copies::bytes(entry.key.len())),
        record: |_, entry| {
            settled(&entry.handle)?;
            Ok(CacheKeyRecord {
                environment_id: entry.environment_id,
                key: entry.key.clone(),
            })
        },
        recreate: |_, record| {
            Ok(CacheFutureGetOrSetResultEntry {
                handle: no_session(),
                environment_id: record.environment_id,
                key: record.key,
                permit: None,
                denied: None,
            })
        },
    }));
    recipes.push(Box::new(Plain::<
        Ctx,
        CacheFutureResultEntry,
        CacheResultRecord,
    > {
        name: "wasi:keyvalue/cache.future-result",
        copies: |_, entry| {
            Ok(match &entry.operation {
                CacheFutureResultOperation::Set { key, value, .. } => {
                    Copies::bytes(key.len() + value.len())
                }
                CacheFutureResultOperation::Delete { key, .. } => Copies::bytes(key.len()),
            })
        },
        record: |_, entry| match &entry.operation {
            CacheFutureResultOperation::Set {
                handle,
                environment_id,
                key,
                value,
                ..
            } => settled(handle).map(|()| CacheResultRecord::Set {
                environment_id: *environment_id,
                key: key.clone(),
                value: value.clone(),
            }),
            CacheFutureResultOperation::Delete {
                handle,
                environment_id,
                key,
                ..
            } => settled(handle).map(|()| CacheResultRecord::Delete {
                environment_id: *environment_id,
                key: key.clone(),
            }),
        },
        recreate: |_, record| {
            Ok(CacheFutureResultEntry {
                operation: match record {
                    CacheResultRecord::Set {
                        environment_id,
                        key,
                        value,
                    } => CacheFutureResultOperation::Set {
                        handle: no_session(),
                        environment_id,
                        key,
                        value,
                        denied: None,
                    },
                    CacheResultRecord::Delete {
                        environment_id,
                        key,
                    } => CacheFutureResultOperation::Delete {
                        handle: no_session(),
                        environment_id,
                        key,
                        denied: None,
                    },
                },
            })
        },
    }));
    recipes.push(Box::new(Plain::<Ctx, CacheVacancyEntry, VacancyRecord> {
        name: "wasi:keyvalue/cache.vacancy",
        copies: |_, entry| Ok(Copies::bytes(entry.key.len())),
        record: |_, entry| {
            Ok(VacancyRecord {
                environment_id: entry.environment_id,
                key: entry.key.clone(),
                filled: !matches!(*entry.claim.lock().unwrap(), CacheVacancyClaim::Available),
            })
        },
        recreate: |_, record| {
            Ok(CacheVacancyEntry {
                environment_id: record.environment_id,
                key: record.key,
                claim: Arc::new(Mutex::new(if record.filled {
                    CacheVacancyClaim::Started
                } else {
                    CacheVacancyClaim::Available
                })),
                permit: None,
            })
        },
    }));
}

crate::durable_host::runtime_image::resources::host_resources! {
    BucketEntry,
    ErrorEntry,
    IncomingValueEntry,
    OutgoingValueEntry,
    CacheFutureGetResultEntry,
    CacheFutureExistsResultEntry,
    CacheFutureGetOrSetResultEntry,
    CacheFutureResultEntry,
    CacheVacancyEntry,
}

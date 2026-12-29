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

//! Recipes of the durable stream readers and writers.
//!
//! A reader or a writer holds its options, its resource identity and its authentication: the
//! secret reference and the revision that `new` selected. Replay builds the entry from the
//! recorded request, which has the selected revision, so the record is that request. A read
//! takes its checkpoint from the guest, so a reader keeps no offset of its own. An entry that a
//! snapshot load made has a resource identity without authentication, and its first live call
//! selects the revision. A replay of a recorded call does not select, so after a replay the entry
//! has no selection, even when the live run had one. The record keeps that provenance without
//! the selection, and the restore makes the entry as the snapshot load did. A restore checks that
//! the recreated entry has the recorded resource identity.

use super::{
    DurableStreamReaderEntry, DurableStreamWriterEntry, HostRequestDurableStreamReaderOpen,
    HostRequestDurableStreamWriterOpen, StreamAuth, StreamDescriptor,
};
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{Plain, Recipe, fixed};
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use golem_common::model::oplog::payload::external_durable_stream::{
    DurableStreamAuth, DurableStreamReaderOptions, DurableStreamWriterOptions,
};
use golem_common::schema::SecretValuePayload;

/// The authentication of a stream entry.
#[derive(BinaryCodec)]
enum AuthRecord {
    None,
    /// `new` selected the revision, or the selection failed.
    Selected(DurableStreamAuth),
    /// A snapshot load made the entry.
    Deferred(SecretValuePayload),
}

#[derive(BinaryCodec)]
struct StreamRecord<O> {
    resource_id: String,
    options: O,
    auth: AuthRecord,
}

fn record_auth(auth: &Option<StreamAuth>) -> Result<AuthRecord, Decline> {
    match auth {
        None => Ok(AuthRecord::None),
        Some(auth) if auth.deferred => Ok(AuthRecord::Deferred(auth.secret.clone())),
        Some(auth) => auth.selected().map(AuthRecord::Selected).ok_or_else(|| {
            Decline("the authentication that `new` selected is missing".to_string())
        }),
    }
}

/// The authentication that the identity of the entry holds, and the authentication of the entry.
fn recreate_auth(auth: AuthRecord) -> (Option<DurableStreamAuth>, Option<StreamAuth>) {
    match auth {
        AuthRecord::None => (None, None),
        AuthRecord::Selected(selected) => (Some(selected.clone()), Some(selected.into())),
        AuthRecord::Deferred(secret) => (None, Some(StreamAuth::deferred(secret))),
    }
}

fn check_identity(recorded: &str, recreated: &str) -> Result<(), String> {
    if recorded == recreated {
        Ok(())
    } else {
        Err(format!(
            "the durable stream is {recreated}, not the recorded {recorded}"
        ))
    }
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(Plain::<
        Ctx,
        DurableStreamReaderEntry,
        StreamRecord<DurableStreamReaderOptions>,
    > {
        name: "golem:agent/durable-streams.durable-stream-reader",
        copies: fixed,
        record: |_, entry| {
            Ok(StreamRecord {
                resource_id: entry.resource_id.clone(),
                options: entry.options.clone(),
                auth: record_auth(&entry.auth)?,
            })
        },
        recreate: |_, record| {
            let (selected, auth) = recreate_auth(record.auth);
            let mut entry =
                DurableStreamReaderEntry::from_request(HostRequestDurableStreamReaderOpen {
                    options: record.options,
                    auth: selected,
                })
                .map_err(|error| error.to_string())?;
            entry.auth = auth;
            check_identity(&record.resource_id, &entry.resource_id)?;
            Ok(entry)
        },
    }));
    recipes.push(Box::new(Plain::<
        Ctx,
        DurableStreamWriterEntry,
        StreamRecord<DurableStreamWriterOptions>,
    > {
        name: "golem:agent/durable-streams.durable-stream-writer",
        copies: fixed,
        record: |_, entry| {
            Ok(StreamRecord {
                resource_id: entry.resource_id.clone(),
                options: entry.options.clone(),
                auth: record_auth(&entry.auth)?,
            })
        },
        recreate: |_, record| {
            let (selected, auth) = recreate_auth(record.auth);
            let mut entry =
                DurableStreamWriterEntry::from_request(HostRequestDurableStreamWriterOpen {
                    options: record.options,
                    auth: selected,
                })
                .map_err(|error| error.to_string())?;
            entry.auth = auth;
            check_identity(&record.resource_id, &entry.resource_id)?;
            Ok(entry)
        },
    }));
}

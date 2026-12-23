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

//! The recipe of secret handles.
//!
//! A secret handle holds only the identity and the resolution metadata of the secret, and each
//! operation on it selects and records its own revision. A handle enters the table only from the
//! snapshot form in a schema value, so the record is that form. Replay decodes a recorded value
//! again, but a config resolution that replay repeats stamps `resolved_at` with the time of the
//! resolution. The restore keeps the `resolved_at` of the capture, which the guest already read.

use super::types::SecretEntry;
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{Copies, Plain, Recipe};
use crate::workerctx::WorkerCtx;
use golem_schema::schema::schema_value::SecretValuePayload;
use golem_schema::schema::wit::SecretHandleRep;

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(
        Plain::<Ctx, SecretHandleRep, SecretValuePayload> {
            name: "golem:core/secret",
            copies: |_, handle| match handle.downcast_ref::<SecretEntry>() {
                Some(entry) => Ok(Copies::tree(&entry.config_key)?
                    + Copies::tree(&entry.category)?
                    + Copies::debug(&entry.owner)),
                None => Ok(Copies::default()),
            },
            record: |_, handle| {
                handle
                    .downcast_ref::<SecretEntry>()
                    .map(SecretEntry::to_snapshot)
                    .ok_or_else(|| Decline("the secret holds another payload".to_string()))
            },
            recreate: |_, snapshot| {
                SecretEntry::from_snapshot(&snapshot)
                    .map(SecretHandleRep::new)
                    .map_err(|error| error.to_string())
            },
        },
    ));
}

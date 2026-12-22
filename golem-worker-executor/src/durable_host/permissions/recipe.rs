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

//! The recipe of permission-card handles.
//!
//! A persistent card is recreated from its snapshot form, as a schema value that carries the card
//! is: the card of the agent's wallet when the wallet holds it, and otherwise the card that the
//! snapshot describes. A scope card is recorded only after the executor retired its handle. The
//! export's return cuts off the authority that the card lends, and the cleanup after the
//! invocation's drain retires the handles of its scope cards, as a revocation of their roots does;
//! replay retires them at the same points. A retired card keeps its grants and lineage and lends
//! no authority. A handle that is not retired yet belongs to an invocation that is still running
//! or draining, so the capture declines.

use super::{PermissionCardEntry, handles::persistent_entry_from_snapshot};
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{Copies, Plain, Recipe};
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use golem_common::model::card::{CardId, ScopeCard};
use golem_schema::schema::schema_value::PermissionCardValuePayload;
use golem_schema::schema::wit::PermissionCardHandleRep;
use std::collections::BTreeSet;

#[derive(BinaryCodec)]
enum PermissionCardRecord {
    Persistent(PermissionCardValuePayload),
    RetiredScope {
        card: ScopeCard,
        lineage: BTreeSet<CardId>,
    },
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(Plain::<
        Ctx,
        PermissionCardHandleRep,
        PermissionCardRecord,
    > {
        name: "golem:permissions/permission-card",
        copies: |_, handle| match handle.downcast_ref::<PermissionCardEntry>() {
            Some(PermissionCardEntry::Persistent { snapshot, .. }) => Copies::tree(snapshot),
            Some(PermissionCardEntry::Scope { card, lineage, .. }) => {
                Ok(Copies::tree(card)? + Copies::tree(lineage)?)
            }
            None => Ok(Copies::default()),
        },
        record: |_, handle| match handle
            .downcast_ref::<PermissionCardEntry>()
            .ok_or_else(|| Decline("the permission card holds another payload".to_string()))?
        {
            PermissionCardEntry::Persistent { snapshot, .. } => {
                Ok(PermissionCardRecord::Persistent(snapshot.clone()))
            }
            PermissionCardEntry::Scope {
                card,
                invocation_key: None,
                lineage,
            } => Ok(PermissionCardRecord::RetiredScope {
                card: card.clone(),
                lineage: lineage.clone(),
            }),
            PermissionCardEntry::Scope {
                invocation_key: Some(_),
                ..
            } => Err(Decline(
                "a scope card belongs to an invocation that has not finished its drain".to_string(),
            )),
        },
        recreate: |ctx, record| {
            let entry = match record {
                PermissionCardRecord::Persistent(snapshot) => {
                    persistent_entry_from_snapshot(ctx, &snapshot)
                        .map_err(|error| error.to_string())?
                }
                PermissionCardRecord::RetiredScope { card, lineage } => {
                    PermissionCardEntry::Scope {
                        card,
                        invocation_key: None,
                        lineage,
                    }
                }
            };
            Ok(PermissionCardHandleRep::new(entry))
        },
    }));
}

crate::durable_host::runtime_image::resources::host_resources! {
    PermissionCardHandleRep,
}

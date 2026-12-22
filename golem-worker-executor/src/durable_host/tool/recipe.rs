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

//! Recipes of the tool resources.
//!
//! A tool RPC is its tool name and the agent that owns it; replay makes it again with
//! `tool_rpc_for_current_owner`, and a restore checks that the owner is the recorded one.
//!
//! The attachment endpoints (the stdin writers, the stdin sources, the stdin closure observers,
//! the output targets and the output writers) share live channels with the tool call that uses
//! them, and replay rebuilds them only by running that call again, so they decline. The
//! underlying tool capability and its invoke result live only in the store of a tool entity,
//! which takes no runtime image, so they decline too.

use super::{
    ToolName, ToolOutputEntry, ToolOutputWriterEntry, ToolRpcEntry, ToolStdinClosedEntry,
    ToolStdinEntry, ToolStdinWriterEntry, UnderlyingInvokeResultEntry, UnderlyingToolEntry,
    tool_rpc_for_current_owner,
};
use crate::durable_host::runtime_image::recipes::{Declining, Plain, Recipe};
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use golem_common::model::OwnedAgentId;
use std::marker::PhantomData;

#[derive(BinaryCodec)]
struct ToolRpcRecord {
    tool_name: String,
    owner_id: OwnedAgentId,
}

const ATTACHMENT: &str = "a tool attachment endpoint shares live channels with its tool call, \
                          which replay rebuilds only by running the call again";
const ENTITY: &str = "the resource exists only in the store of a tool entity, which takes no \
                      runtime image";

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(Plain::<Ctx, ToolRpcEntry, ToolRpcRecord> {
        name: "golem:tool/host.tool-rpc",
        record: |_, entry| {
            Ok(ToolRpcRecord {
                tool_name: entry.tool_name.to_string(),
                owner_id: entry.owner.owner_id.clone(),
            })
        },
        recreate: |ctx, record| {
            let tool_name =
                ToolName::try_from(record.tool_name).map_err(|error| error.to_string())?;
            let entry =
                tool_rpc_for_current_owner(ctx, tool_name).map_err(|error| error.to_string())?;
            if entry.owner.owner_id != record.owner_id {
                return Err(format!(
                    "the tool RPC belongs to {}, not to the recorded {}",
                    entry.owner.owner_id, record.owner_id
                ));
            }
            Ok(entry)
        },
    }));
    recipes.push(Box::new(Declining::<ToolStdinWriterEntry> {
        name: "golem:tool/host.stdin-writer",
        reason: ATTACHMENT,
        _type: PhantomData,
    }));
    recipes.push(Box::new(Declining::<ToolStdinEntry> {
        name: "golem:tool/host.stdin",
        reason: ATTACHMENT,
        _type: PhantomData,
    }));
    recipes.push(Box::new(Declining::<ToolStdinClosedEntry> {
        name: "golem:tool/host.stdin-closed",
        reason: ATTACHMENT,
        _type: PhantomData,
    }));
    recipes.push(Box::new(Declining::<ToolOutputEntry> {
        name: "golem:tool/host.output",
        reason: ATTACHMENT,
        _type: PhantomData,
    }));
    recipes.push(Box::new(Declining::<ToolOutputWriterEntry> {
        name: "golem:tool/streams.output-writer",
        reason: ATTACHMENT,
        _type: PhantomData,
    }));
    recipes.push(Box::new(Declining::<UnderlyingToolEntry> {
        name: "golem:tool/underlying.underlying-tool",
        reason: ENTITY,
        _type: PhantomData,
    }));
    recipes.push(Box::new(Declining::<UnderlyingInvokeResultEntry> {
        name: "golem:tool/underlying.underlying-invoke-result",
        reason: ENTITY,
        _type: PhantomData,
    }));
}

crate::durable_host::runtime_image::resources::host_resources! {
    ToolRpcEntry,
    ToolStdinWriterEntry,
    ToolStdinEntry,
    ToolStdinClosedEntry,
    ToolOutputEntry,
    ToolOutputWriterEntry,
    UnderlyingToolEntry,
    UnderlyingInvokeResultEntry,
}

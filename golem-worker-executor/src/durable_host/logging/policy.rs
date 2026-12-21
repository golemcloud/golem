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

//! Shared log emission policy used by both the P2 (`DurableWorkerCtx::emit_log_event`) and the
//! P3 (`p3::cli`) log paths.
//!
//! The policy decides, for a worker log event (stdout/stderr/log), how it is forwarded to the
//! worker event service, whether it is written to the oplog, and how replay deduplication
//! (`seen_log`) interacts with these decisions. The two preview versions only differ in how they
//! access worker state, not in the policy itself.

use crate::durable_host::PublicDurableWorkerState;
use crate::durable_host::replay_state::ReplayState;
use crate::model::event::InternalWorkerEvent;
use crate::services::HasWorker;
use crate::services::oplog::Oplog;
use crate::workerctx::{LogEventEmitBehaviour, PublicWorkerIo, WorkerCtx};
use golem_common::model::OwnedAgentId;
use golem_common::model::oplog::{LogLevel, LogTraceContext, OplogEntry, OplogIndex};
use std::sync::Arc;

/// Applies the common log emission policy for a single worker log event.
///
/// `is_live` must be sampled from worker state at the time
/// of the call; `oplog` must be the worker's private oplog (used by the
/// [`LogEventEmitBehaviour::Always`] branch, which appends without going through the invocation
/// queue).
pub async fn emit_log_event_with_state<Ctx: WorkerCtx>(
    event: InternalWorkerEvent,
    has_oplog_processor: bool,
    owned_agent_id: &OwnedAgentId,
    public_state: &PublicDurableWorkerState<Ctx>,
    replay_state: &ReplayState,
    oplog: &Arc<dyn Oplog>,
    is_live: bool,
    parent_start_index: Option<OplogIndex>,
    invocation: Option<OplogIndex>,
    trace_context: Option<LogTraceContext>,
) {
    if let Some(mut entry) = event.as_oplog_entry() {
        if let OplogEntry::Log {
            parent_start_index: recorded_parent,
            invocation: recorded_invocation,
            ..
        } = &mut entry
        {
            *recorded_parent = parent_start_index;
            *recorded_invocation = invocation;
        }
        if let OplogEntry::Log {
            trace_context: recorded_context,
            ..
        } = &mut entry
        {
            *recorded_context = trace_context;
        }
        if let OplogEntry::Log {
            level,
            context,
            message,
            ..
        } = &entry
        {
            // Oplog processor plugin logs are emitted into the server log because
            // they cannot be easily watched with CLI tools.
            if has_oplog_processor {
                // Under `target::PLUGIN_LOG` rather than this module: the plugin
                // decides how much of this there is, so an operator needs to be
                // able to name it on its own.
                use golem_service_support::tracing::target::PLUGIN_LOG;
                match level {
                    LogLevel::Stdout | LogLevel::Debug | LogLevel::Trace => {
                        tracing::debug!(
                            target: PLUGIN_LOG,
                            plugin_agent = %owned_agent_id,
                            context,
                            "Plugin: {message}"
                        );
                    }
                    LogLevel::Stderr | LogLevel::Info => {
                        tracing::info!(
                            target: PLUGIN_LOG,
                            plugin_agent = %owned_agent_id,
                            context,
                            "Plugin: {message}"
                        );
                    }
                    LogLevel::Warn => {
                        tracing::warn!(
                            target: PLUGIN_LOG,
                            plugin_agent = %owned_agent_id,
                            context,
                            "Plugin: {message}"
                        );
                    }
                    LogLevel::Error | LogLevel::Critical => {
                        tracing::error!(
                            target: PLUGIN_LOG,
                            plugin_agent = %owned_agent_id,
                            context,
                            "Plugin: {message}"
                        );
                    }
                }
            }

            match Ctx::LOG_EVENT_EMIT_BEHAVIOUR {
                LogEventEmitBehaviour::LiveOnly => {
                    // Stdout and stderr writes are persistent and overwritten by sending the data to
                    // the event service instead of the real output stream
                    if is_live {
                        if !replay_state.seen_log(*level, context, message).await {
                            // haven't seen this log before
                            public_state.event_service().emit_event(event.clone(), true);
                            public_state.worker().add_to_oplog_or_retire(entry).await;
                        } else {
                            // we have persisted emitting this log before, so we mark it as non-live and
                            // remove the entry from the seen log set.
                            // note that we still call emit_event because we need replayed log events
                            // for improved error reporting in case of invocation failures
                            public_state
                                .event_service()
                                .emit_event(event.clone(), false);
                            replay_state.remove_seen_log(*level, context, message).await;
                        }
                    }
                }
                LogEventEmitBehaviour::Always => {
                    public_state.event_service().emit_event(event.clone(), true);

                    if is_live && !replay_state.seen_log(*level, context, message).await {
                        // Same contract as `Worker::add_to_oplog_or_retire`, spelled out
                        // because this writes through the oplog handle passed in rather than the
                        // worker's own: a fence retires the agent, a failed archive write is left
                        // to the next write that can report it, and anything else is fail-stop.
                        if let Err(error) = oplog.add(entry).await {
                            match error.into_refusal() {
                                Ok(refusal) => {
                                    public_state.worker().refused_by(refusal);
                                }
                                Err(error) => panic!("oplog write: {error}"),
                            }
                        }
                    }
                }
            }
        }
    }
}

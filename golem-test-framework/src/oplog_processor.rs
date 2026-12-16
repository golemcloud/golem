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

//! The callback server that the `oplog-processor` test component posts its batches to.

use crate::dsl::{TestDsl, poll_until};
use crate::oplog::OplogView;
use axum::Router;
use axum::routing::post;
use bytes::Bytes;
use golem_common::model::OplogIndex;
use golem_common::model::agent::OwnedAgentId;
use golem_common::model::oplog::PublicOplogEntry;
use std::collections::{BTreeMap, HashSet};
use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tracing::Instrument;

/// How often the waits of [`OplogProcessorCallbacks`] check again.
const CALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// One batch that the `oplog-processor` test component delivered.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct ProcessorBatch {
    pub source_worker_id: String,
    pub account_id: String,
    pub agent_type: Option<String>,
    pub first_entry_index: u64,
    pub entry_count: u64,
    /// The invocations that finished in this batch.
    pub invocations: Vec<ProcessedInvocation>,
    /// The durable host-call entries (Start/End/Cancelled) of this batch, as the processor saw
    /// them after it called `enrich-oplog-entries`.
    #[serde(default)]
    pub durable_entries: Vec<DurableEntryRecord>,
    /// The caller that the processor guest observes for this batch.
    pub caller: CallerRecord,
}

/// An invocation that finished in a batch.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct ProcessedInvocation {
    pub oplog_index: u64,
    /// `unknown` when the batch has the `Finished` entry but not its `Started` entry.
    pub fn_name: String,
    /// The principal that started the chain, when the start was in the same batch.
    #[serde(default)]
    pub original_caller: Option<CallerRoleRecord>,
    /// The principal that made the call, when the start was in the same batch.
    #[serde(default)]
    pub immediate_caller: Option<CallerRoleRecord>,
}

#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
pub struct CallerRecord {
    pub original: PrincipalRecord,
    pub immediate: PrincipalRecord,
}

#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
pub struct PrincipalRecord {
    pub kind: String,
    pub account_id: Option<String>,
    pub agent_id: Option<String>,
}

/// One role of an invocation's caller, as the oplog processor saw it.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
pub struct CallerRoleRecord {
    pub kind: String,
    pub subject: Option<String>,
}

/// A durable host-call entry, as the oplog processor saw it after enrichment.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct DurableEntryRecord {
    pub oplog_index: u64,
    /// `start`, `end` or `cancelled`
    pub kind: String,
    /// The durable function name, for `start` entries.
    pub function_name: Option<String>,
    /// The oplog index of the matching `start` entry, for `end` and `cancelled` entries.
    pub start_index: Option<u64>,
    /// Whether the entry carried a typed-schema-value payload.
    pub has_payload: bool,
}

/// The batches one callback server received, in arrival order.
#[derive(Clone, Debug, Default)]
pub struct ProcessorBatches(Vec<ProcessorBatch>);

impl Deref for ProcessorBatches {
    type Target = [ProcessorBatch];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl IntoIterator for ProcessorBatches {
    type Item = ProcessorBatch;
    type IntoIter = std::vec::IntoIter<ProcessorBatch>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl ProcessorBatches {
    /// The number of finished invocations across all batches.
    pub fn invocation_count(&self) -> usize {
        self.0.iter().map(|batch| batch.invocations.len()).sum()
    }

    /// The function names of the finished invocations, sorted by oplog index.
    pub fn function_names(&self) -> Vec<String> {
        let mut invocations: Vec<_> = self.0.iter().flat_map(|b| b.invocations.iter()).collect();
        invocations.sort_by_key(|invocation| invocation.oplog_index);
        invocations
            .into_iter()
            .map(|invocation| invocation.fn_name.clone())
            .collect()
    }

    /// The oplog indexes of the finished invocations, in arrival order.
    pub fn invocation_indices(&self) -> Vec<u64> {
        self.0
            .iter()
            .flat_map(|batch| batch.invocations.iter().map(|i| i.oplog_index))
            .collect()
    }

    /// The batches of the source agent `agent`.
    pub fn from_source(&self, agent: &str) -> ProcessorBatches {
        ProcessorBatches(
            self.0
                .iter()
                .filter(|batch| batch.source_worker_id == agent)
                .cloned()
                .collect(),
        )
    }

    /// Asserts that no invocation oplog index arrived twice (no duplicate delivery).
    #[track_caller]
    pub fn assert_unique_oplog_indices(&self) {
        let indices = self.invocation_indices();
        let unique: HashSet<u64> = indices.iter().copied().collect();
        assert_eq!(
            indices.len(),
            unique.len(),
            "Duplicate oplog indices found: {indices:?}"
        );
    }
}

/// An in-process server that records the batches the `oplog-processor` test component posts to
/// `POST /callback`. The server runs until the test runtime ends, so a batch that the executor
/// retries after the test is done still reaches it, and no later test of the run gets its port.
pub struct OplogProcessorCallbacks {
    port: u16,
    batches: Arc<Mutex<Vec<ProcessorBatch>>>,
}

impl OplogProcessorCallbacks {
    /// Serves `POST /callback` on 127.0.0.1 and records each batch it receives.
    pub async fn start() -> anyhow::Result<Self> {
        let batches = Arc::new(Mutex::new(Vec::new()));
        let received = batches.clone();
        let router = Router::new().route(
            "/callback",
            post(move |body: Bytes| async move {
                let batch: ProcessorBatch =
                    serde_json::from_slice(&body).expect("oplog processor batch");
                received.lock().unwrap().push(batch);
                "ok"
            }),
        );
        // The URL names 127.0.0.1, the address the server binds: a `localhost` URL can resolve
        // to IPv6 and miss an IPv4-only listener.
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        tokio::spawn(
            async move {
                axum::serve(listener, router)
                    .await
                    .expect("serve oplog processor callbacks");
            }
            .in_current_span(),
        );
        Ok(Self { port, batches })
    }

    /// `http://127.0.0.1:{port}/callback`
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.port)
    }

    /// The installation parameters that point the processor at this server.
    pub fn plugin_parameters(&self) -> BTreeMap<String, String> {
        BTreeMap::from([(
            "callback-url".to_string(),
            serde_json::json!(self.url()).to_string(),
        )])
    }

    /// The batches received so far.
    pub fn batches(&self) -> ProcessorBatches {
        ProcessorBatches(self.batches.lock().unwrap().clone())
    }

    /// Waits until at least `expected` finished invocations arrived across all batches, and
    /// returns the batches.
    pub async fn wait_for_invocations(
        &self,
        expected: usize,
        timeout: Duration,
    ) -> anyhow::Result<ProcessorBatches> {
        poll_until(
            timeout,
            CALLBACK_POLL_INTERVAL,
            format!("{expected} invocations at the oplog processor callback"),
            || async {
                let batches = self.batches();
                let count = batches.invocation_count();
                Ok(if count >= expected {
                    Ok(batches)
                } else {
                    Err(format!(
                        "got {count} of {expected} expected invocations, {} batches: {batches:?}",
                        batches.len()
                    ))
                })
            },
        )
        .await
    }

    /// Waits until both servers received at least `expected` finished invocations, under one
    /// deadline for both.
    pub async fn wait_for_invocations_of_both(
        a: &Self,
        b: &Self,
        expected: usize,
        timeout: Duration,
    ) -> anyhow::Result<(ProcessorBatches, ProcessorBatches)> {
        poll_until(
            timeout,
            CALLBACK_POLL_INTERVAL,
            format!("{expected} invocations at both oplog processor callbacks"),
            || async {
                let batches_a = a.batches();
                let batches_b = b.batches();
                let count_a = batches_a.invocation_count();
                let count_b = batches_b.invocation_count();
                Ok(if count_a >= expected && count_b >= expected {
                    Ok((batches_a, batches_b))
                } else {
                    Err(format!(
                        "plugin A: {count_a} of {expected} invocations across {} batches: {batches_a:?}; \
                         plugin B: {count_b} of {expected} invocations across {} batches: {batches_b:?}",
                        batches_a.len(),
                        batches_b.len()
                    ))
                })
            },
        )
        .await
    }

    /// Waits until the oplog of `agent` has at least `expected` `AgentInvocationFinished`
    /// entries. A failed oplog read counts as not yet. The timeout error lists the callbacks
    /// received so far.
    pub async fn wait_for_oplog_completions(
        &self,
        dsl: &(impl TestDsl + Send + Sync + ?Sized),
        agent: &OwnedAgentId,
        expected: usize,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        poll_until(
            timeout,
            CALLBACK_POLL_INTERVAL,
            format!("{expected} AgentInvocationFinished entries in the oplog of {agent}"),
            || async {
                let oplog = dsl
                    .get_oplog(agent, OplogIndex::INITIAL)
                    .await
                    .unwrap_or_default();
                let completed = oplog.count_of(|entry| {
                    matches!(entry, PublicOplogEntry::AgentInvocationFinished(_))
                });
                Ok(if completed >= expected {
                    Ok(())
                } else {
                    let batches = self.batches();
                    Err(format!(
                        "got {completed} of {expected} expected AgentInvocationFinished entries; \
                         {} callback invocations across {} batches: {batches:?}",
                        batches.invocation_count(),
                        batches.len()
                    ))
                })
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use test_r::test;

    use super::OplogProcessorCallbacks;
    use std::time::Duration;

    const RECORDED_BATCH: &str = r#"{
        "source_worker_id": "agent-1",
        "account_id": "account-1",
        "agent_type": "Repository",
        "first_entry_index": 5,
        "entry_count": 3,
        "invocations": [
            {"oplog_index": 7, "fn_name": "add", "original_caller": {"kind": "account", "subject": "account:1"}, "immediate_caller": null},
            {"oplog_index": 6, "fn_name": "agent-initialization", "original_caller": null, "immediate_caller": null}
        ],
        "durable_entries": [
            {"oplog_index": 5, "kind": "start", "function_name": "http::client::send", "start_index": null, "has_payload": true}
        ],
        "caller": {
            "original": {"kind": "account", "account_id": "account-1", "agent_id": null},
            "immediate": {"kind": "agent", "account_id": null, "agent_id": "agent-1"}
        }
    }"#;

    #[test]
    async fn a_posted_batch_is_recorded_and_read_back() {
        let callbacks = OplogProcessorCallbacks::start().await.unwrap();
        let response = reqwest::Client::new()
            .post(callbacks.url())
            .body(RECORDED_BATCH)
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());

        let batches = callbacks
            .wait_for_invocations(2, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(batches.invocation_count(), 2);
        assert_eq!(
            batches.function_names(),
            ["agent-initialization", "add"],
            "names are sorted by oplog index, not by arrival"
        );
        assert_eq!(batches.invocation_indices(), [7, 6]);
        assert_eq!(batches.from_source("agent-1").len(), 1);
        assert!(batches.from_source("agent-2").is_empty());
        assert_eq!(batches[0].durable_entries[0].kind, "start");
        assert_eq!(batches[0].caller.immediate.kind, "agent");
        batches.assert_unique_oplog_indices();
    }

    #[test]
    async fn waiting_for_more_invocations_than_arrived_times_out() {
        let callbacks = OplogProcessorCallbacks::start().await.unwrap();
        let error = callbacks
            .wait_for_invocations(1, Duration::from_millis(10))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("got 0 of 1"), "{error}");
    }
}

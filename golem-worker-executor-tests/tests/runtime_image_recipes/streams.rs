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

//! The recipes of the authenticated durable streams that a snapshot load opens.

use super::*;
use crate::external_durable_stream::{Server, bearer_secret, rotate};
use golem_common::model::oplog::payload::external_durable_stream::{
    DurableStreamAuth, DurableStreamReaderOptions, DurableStreamWriterOptions,
};
use golem_common::schema::SecretValuePayload;
use golem_test_framework::dsl::SETTLE_TIMEOUT;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("external_durable_streams")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

pub(super) const READER: &str = "golem:agent/durable-streams.durable-stream-reader";
const WRITER: &str = "golem:agent/durable-streams.durable-stream-writer";

/// The record of a durable stream entry, as the stream recipes encode it.
#[derive(desert_rust::BinaryCodec)]
pub(super) enum AuthPayload {
    None,
    Selected(DurableStreamAuth),
    Deferred(SecretValuePayload),
}

#[derive(desert_rust::BinaryCodec)]
pub(super) struct StreamPayload<O> {
    pub(super) resource_id: String,
    pub(super) options: O,
    pub(super) auth: AuthPayload,
}

/// The kind of authentication that each record of `recipe` in `records` holds.
fn auth_kinds(records: &[&HostResourceRecord], recipe: &str) -> Vec<&'static str> {
    records
        .iter()
        .filter(|record| record.recipe == recipe)
        .map(|record| {
            let auth = if recipe == READER {
                desert_rust::deserialize::<StreamPayload<DurableStreamReaderOptions>>(
                    &record.payload,
                )
                .map(|payload| payload.auth)
            } else {
                desert_rust::deserialize::<StreamPayload<DurableStreamWriterOptions>>(
                    &record.payload,
                )
                .map(|payload| payload.auth)
            };
            match auth.expect("the stream record decodes") {
                AuthPayload::None => "none",
                AuthPayload::Selected(_) => "selected",
                AuthPayload::Deferred(_) => "deferred",
            }
        })
        .collect()
}

const SECRET: &str = "golem:core/secret";

/// The `resolved_at` of a secret record.
fn resolved_at(record: &HostResourceRecord) -> jiff::Timestamp {
    desert_rust::deserialize::<SecretValuePayload>(&record.payload)
        .expect("the secret record decodes")
        .resolved_at
}

/// Sets the `resolved_at` of a secret record, and of the deferred authentication of a stream
/// record, to the epoch.
fn without_resolved_at(record: &mut HostResourceRecord) {
    fn stream<O: desert_rust::BinarySerializer + desert_rust::BinaryDeserializer>(
        payload: &[u8],
    ) -> Vec<u8> {
        let mut payload = desert_rust::deserialize::<StreamPayload<O>>(payload)
            .expect("the stream record decodes");
        if let AuthPayload::Deferred(secret) = &mut payload.auth {
            secret.resolved_at = jiff::Timestamp::UNIX_EPOCH;
        }
        desert_rust::serialize_to_byte_vec(&payload).expect("the payload encodes")
    }
    record.payload = match record.recipe.as_str() {
        SECRET => {
            let mut payload = desert_rust::deserialize::<SecretValuePayload>(&record.payload)
                .expect("the secret record decodes");
            payload.resolved_at = jiff::Timestamp::UNIX_EPOCH;
            desert_rust::serialize_to_byte_vec(&payload).expect("the payload encodes")
        }
        READER => stream::<DurableStreamReaderOptions>(&record.payload),
        WRITER => stream::<DurableStreamWriterOptions>(&record.payload),
        _ => return,
    };
}

/// The live records, with the resource identity of the reader replaced by `resource_id`.
pub(super) fn with_reader_identity(
    live: &[HostResourceRecord],
    resource_id: Option<&str>,
) -> Vec<HostResourceRecord> {
    live.iter()
        .map(|record| {
            if record.recipe != READER {
                return record.clone();
            }
            let mut payload =
                desert_rust::deserialize::<StreamPayload<DurableStreamReaderOptions>>(
                    &record.payload,
                )
                .expect("the reader record decodes");
            if let Some(resource_id) = resource_id {
                payload.resource_id = resource_id.to_string();
            }
            HostResourceRecord {
                payload: desert_rust::serialize_to_byte_vec(&payload).expect("the payload encodes"),
                ..record.clone()
            }
        })
        .collect()
}

/// Opens a reader of an `AuthenticatedDurableStreams` agent whose snapshot is taken after each
/// invocation, so the next restart loads the reader, and a kept writer with it, from the snapshot.
/// After the load the agent reads and appends through them, which selects the secret revision
/// live, and with `rotate_after_use` the secret then moves to a new revision. Checks that the entries
/// recreate as the snapshot load that replay repeats makes them: deferred, with the identity they
/// had before the selection. A recipe that kept the live selection would hash the selected
/// authentication into the identity and reject its own record. A reader record with another
/// identity is a miss.
async fn snapshot_loaded_streams_recreate_as_the_load_made_them(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    external_durable_streams: &PrecompiledComponent,
    name: &str,
    rotate_after_use: bool,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let mut secret = bearer_secret(
        context.default_environment_id,
        "image-credential",
        &server.url,
    )?;
    secrets.set_agent_secret(secret.clone());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(secrets.clone()),
        configure: Some(Arc::new(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
        })),
        ..Default::default()
    };
    let mut holder = Holder::start_with(
        deps,
        &context,
        external_durable_streams,
        golem_common::agent_key!("AuthenticatedDurableStreams", name),
        "open_reader_url",
        overrides.clone(),
    )
    .await?;
    let initial = holder
        .executor()
        .wait_for_snapshot_after(&holder.worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;
    holder
        .call::<()>(
            "open_reader",
            data_value!(format!("{}?load_writer=true&keep_writer=true", server.url)),
        )
        .await?;
    holder
        .executor()
        .wait_for_snapshot_after(&holder.worker_id, initial, SETTLE_TIMEOUT)
        .await?;
    holder.restart_with(overrides).await?;
    let read: Result<Vec<String>, String> = holder.call("read_open_reader", data_value!()).await?;
    assert!(read.is_ok(), "the loaded reader reads: {read:?}");
    let appended: Result<Option<String>, String> = holder
        .call("append_kept_writer", data_value!("1".to_string()))
        .await?;
    assert!(appended.is_ok(), "the loaded writer appends: {appended:?}");
    for (requests, what) in [
        (&server.peer.read_authorization, "read"),
        (&server.peer.append_authorization, "append"),
    ] {
        assert_eq!(
            requests.lock().unwrap().last().map(String::as_str),
            Some("Bearer image-credential"),
            "the {what} after the load sends the selected credential"
        );
    }
    if rotate_after_use {
        rotate(&mut secret, "rotated-image-credential")?;
        secrets.set_agent_secret(secret.clone());
    }

    let observed = holder
        .observe_altered(|live| {
            vec![
                with_reader_identity(live, None),
                with_reader_identity(live, Some("another-stream")),
            ]
        })
        .await?;

    let mut observed = observed;
    // The config resolution that the snapshot load repeats stamps the secret with the time of the
    // resolution, so each replay gives another `resolved_at`. The restore keeps the one of the
    // capture, which the guest already read.
    for recreated in &observed.recreated {
        if recreated.record.recipe == SECRET {
            assert_eq!(
                resolved_at(&recreated.recreated),
                resolved_at(&recreated.record),
                "the recreated secret keeps the resolution time of the capture"
            );
        }
    }
    observed.replayed.iter_mut().for_each(without_resolved_at);
    for recreated in &mut observed.recreated {
        without_resolved_at(&mut recreated.recreated);
    }
    let live = observed.live.iter().collect::<Vec<_>>();
    assert_eq!(
        (auth_kinds(&live, READER), auth_kinds(&live, WRITER)),
        (vec!["deferred"], vec!["deferred"]),
        "the live entries keep the deferred provenance after the selection"
    );
    observed.assert_recreated_as_replayed();
    assert!(
        observed.altered[0].is_ok(),
        "the unaltered records recreate: {:?}",
        observed.altered[0]
    );
    let miss = observed.altered[1]
        .as_ref()
        .expect_err("a reader record with another identity is a miss");
    assert!(miss.contains("not the recorded another-stream"), "{miss}");
    Ok(())
}

#[test]
#[timeout("4m")]
async fn snapshot_loaded_streams_recreate_as_the_load_made_them_after_use(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("external_durable_streams")] external_durable_streams: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    snapshot_loaded_streams_recreate_as_the_load_made_them(
        last_unique_id,
        deps,
        external_durable_streams,
        "image-after-use",
        false,
    )
    .await
}

#[test]
#[timeout("4m")]
async fn snapshot_loaded_streams_recreate_as_the_load_made_them_after_rotation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("external_durable_streams")] external_durable_streams: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    snapshot_loaded_streams_recreate_as_the_load_made_them(
        last_unique_id,
        deps,
        external_durable_streams,
        "image-after-rotation",
        true,
    )
    .await
}

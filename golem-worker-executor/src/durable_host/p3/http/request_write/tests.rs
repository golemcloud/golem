// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::*;
use crate::durable_host::attribution::InvocationAttribution;
use crate::durable_host::concurrent::Resolution;
use crate::durable_host::p3::http::test_support::FrameTestOplog;
use crate::durable_host::replay_state::{ReplayStartClaimOutcome, ReplayState, StartClaim};
use crate::durable_host::tail_work::TailWorkTracker;
use crate::services::oplog::Oplog;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::{OplogEntry, OplogIndex, OplogPayload};
use golem_common::model::{AgentId, OwnedAgentId, Timestamp};
use std::sync::{Arc, Mutex};
use test_r::test;
use wasmtime::component::{Component, Linker, StreamConsumer, StreamReader};

struct AcceptBytes(Arc<Mutex<Vec<u8>>>);

impl StreamConsumer<()> for AcceptBytes {
    type Item = u8;

    fn poll_consume(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        mut store: StoreContextMut<'_, ()>,
        mut source: Source<'_, u8>,
        _: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let mut bytes = self.0.lock().unwrap();
        bytes.reserve(source.remaining(&mut store));
        source.read(&mut store, &mut *bytes)?;
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

#[test]
#[test_r::timeout("30s")]
async fn write_observer_records_delivery_but_not_store_teardown() -> anyhow::Result<()> {
    let config = golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache();
    let engine = wasmtime::Engine::new(&config)?;
    let component = Component::new(
        &engine,
        r#"(component
          (type $s (stream u8))
          (import "attach" (func $attach (param "s" $s)))
          (core module $mem (memory (export "m") 1) (data (i32.const 0) "abcd"))
          (core instance $mem (instantiate $mem))
          (core func $attach (canon lower (func $attach)))
          (core func $new (canon stream.new $s))
          (core func $write (canon stream.write $s async (memory (core memory $mem "m"))))
          (core func $join (canon waitable.join))
          (core func $set (canon waitable-set.new))
          (core func $wait (canon waitable-set.wait (memory (core memory $mem "m"))))
          (core module $m
            (import "" "attach" (func $attach (param i32)))
            (import "" "new" (func $new (result i64)))
            (import "" "write" (func $write (param i32 i32 i32) (result i32)))
            (import "" "join" (func $join (param i32 i32)))
            (import "" "set" (func $set (result i32)))
            (import "" "wait" (func $wait (param i32 i32) (result i32)))
            (global $writer (mut i32) (i32.const 0))
            (func (export "run") (param $ptr i32)
              (local $pair i64) (local $set i32)
              (local.set $pair (call $new))
              (global.set $writer (i32.wrap_i64 (i64.shr_u (local.get $pair) (i64.const 32))))
              (call $attach (i32.wrap_i64 (local.get $pair)))
              (if (i32.ne (call $write (global.get $writer) (i32.const 0) (i32.const 4)) (i32.const -1))
                (then unreachable))
              (local.set $set (call $set))
              (call $join (global.get $writer) (local.get $set))
              (drop (call $wait (local.get $set) (local.get $ptr)))))
          (core instance $i (instantiate $m (with "" (instance
            (export "attach" (func $attach)) (export "new" (func $new))
            (export "write" (func $write))
            (export "join" (func $join)) (export "set" (func $set))
            (export "wait" (func $wait))))))
          (func (export "run") async (param "ptr" u32) (canon lift (core func $i "run"))))"#,
    )?;

    for delivered in [true, false] {
        let oplog = FrameTestOplog::new();
        let (demands, mut receive) = mpsc::channel::<WriteDemand>(1);
        let recorded = oplog.clone();
        let recorder = tokio::spawn(async move {
            let demand = receive.recv().await.unwrap();
            assert_eq!(demand.offered, 4);
            demand.plan.send(WritePlan::Live).ok().unwrap();
            let outcome = demand.accepted.await.unwrap();
            assert_eq!(outcome, SerializableP3HttpWriteOutcome::Completed(4));
            let start_index = record_completed_write(&recorded, outcome).await.unwrap();
            let token = CompletionDelivery::test_live_armed(recorded, start_index)
                .await
                .unwrap();
            demand
                .delivery
                .send(WriteDeliveryGuard(Some(token)))
                .ok()
                .unwrap();
            start_index
        });
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut linker = Linker::new(&engine);
        linker.root().func_wrap("attach", {
            let bytes = bytes.clone();
            move |mut store: StoreContextMut<'_, ()>, (mut reader,): (StreamReader<u8>,)| {
                reader.intercept_guest_writes(
                    &mut store,
                    HttpRequestWriteInterceptor {
                        demands: demands.clone(),
                        state: WriteState::Idle,
                        delivery: None,
                        identify: |_, _| {
                            Ok(WriteContext {
                                invocation_id: InvocationIdSource::Reserved(None),
                                captured: InvocationAttribution::default().capture(),
                                tracker: TailWorkTracker::default(),
                            })
                        },
                        write_ready: |_| Ok(()),
                        issued: None,
                    },
                )?;
                reader.pipe(store, AcceptBytes(bytes.clone()))
            }
        })?;
        let mut store = wasmtime::Store::new(&engine, ());
        store.set_fuel(u64::MAX)?;
        store.set_epoch_deadline(u64::MAX);
        let instance = linker.instantiate_async(&mut store, &component).await?;
        let run = instance.get_typed_func::<(u32,), ()>(&mut store, "run")?;
        // Invalid event storage traps after native acceptance but before the guest observes
        // the acknowledgement, leaving the registered observer to be destroyed with the Store.
        let result = run
            .call_async(&mut store, (if delivered { 64 } else { 65536 },))
            .await;
        if delivered {
            result?;
        } else {
            let error = result.unwrap_err();
            assert!(format!("{error:?}").contains("out of bounds"), "{error:?}");
        }
        let start_index = recorder.await?;
        assert_eq!(*bytes.lock().unwrap(), b"abcd");
        // This sink appends in enqueue_add, before the marker receipt is polled.
        assert_eq!(oplog.entry_count(), if delivered { 4 } else { 3 });
        // This tests WriteDeliveryGuard's unobserved drop, which suppresses its token even
        // though test_live_armed's TeardownProbe never reports teardown.
        drop(store);
        let entries = oplog.entries();
        if delivered {
            assert!(matches!(
                entries.as_slice(), [_, _, _, OplogEntry::CompletionDelivered { start_index: index, .. }]
                    if *index == start_index
            ));
        } else {
            assert_eq!(
                entries.len(),
                3,
                "Store teardown must leave the End markerless"
            );
        }
        let resolution = reconstruct_write(&oplog, start_index).await?;
        let Resolution::Completed {
            delivery_marker, ..
        } = resolution
        else {
            panic!("expected a completed write, got {resolution:?}");
        };
        assert_eq!(
            delivery_marker,
            delivered.then_some(OplogIndex::from_u64(4))
        );
    }
    Ok(())
}

#[test]
#[test_r::timeout("30s")]
async fn write_observer_reserved_not_delivered_disposition_reconstructs_as_discarded()
-> anyhow::Result<()> {
    // Wasmtime refuses to drop a busy writer and consumes every legal acknowledgement as
    // Delivered. Exercise the reserved observer disposition directly, not as a guest scenario.
    let oplog = FrameTestOplog::new();
    let start_index =
        record_completed_write(&oplog, SerializableP3HttpWriteOutcome::Completed(4)).await?;
    let token = CompletionDelivery::test_live_armed(oplog.clone(), start_index).await?;
    WriteDeliveryGuard(Some(token)).observe(TerminalConsumption::NotDelivered);
    assert!(matches!(
        oplog.entries().as_slice(),
        [_, _, _, OplogEntry::CompletionDiscarded { start_index: index, .. }]
            if *index == start_index
    ));
    assert!(matches!(
        reconstruct_write(&oplog, start_index).await?,
        Resolution::CompletedButDiscarded { marker_idx, .. }
            if marker_idx == OplogIndex::from_u64(4)
    ));
    Ok(())
}

async fn record_completed_write(
    oplog: &Arc<FrameTestOplog>,
    outcome: SerializableP3HttpWriteOutcome,
) -> anyhow::Result<OplogIndex> {
    oplog
        .add(OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        })
        .await?;
    let start_index = oplog
        .add(OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: None,
            function_name: HostFunctionName::P3HttpRequestContentsWrite,
            invocation_id: None,
            observational_owner: None,
            request: Some(OplogPayload::Inline(Box::new(
                HostRequestP3HttpRequestBodyWrite {
                    sequence: 0,
                    offered: 4,
                    outcome,
                }
                .into(),
            ))),
            durable_function_type: DurableFunctionType::ReadLocal,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        })
        .await?;
    oplog
        .add(OplogEntry::End {
            timestamp: Timestamp::now_utc(),
            start_index,
            response: Some(OplogPayload::Inline(Box::new(
                HostResponseP3HttpRequestBodyWrite {}.into(),
            ))),
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
            tool_contract: None,
        })
        .await?;
    Ok(start_index)
}

async fn reconstruct_write(
    oplog: &Arc<FrameTestOplog>,
    start_index: OplogIndex,
) -> anyhow::Result<Resolution> {
    let replay = ReplayState::new_for_owner(
        None,
        OwnedAgentId {
            environment_id: golem_common::model::environment::EnvironmentId::new(),
            agent_id: AgentId::from_parts(7, 1),
        },
        oplog.clone(),
        Default::default(),
        None,
        crate::durable_host::tool::operation::OwnerToolOperations::new(),
        oplog.current_oplog_index().await,
        None,
        false,
        crate::durable_host::replay_state::ReplayOverlap::SERIAL,
    )
    .await?;
    let ReplayStartClaimOutcome::Claimed { handle, .. } = replay
        .claim_start_or_replay_end(StartClaim::unowned(
            &HostFunctionName::P3HttpRequestContentsWrite,
            &DurableFunctionType::ReadLocal,
        ))
        .await?
    else {
        panic!("the write must reconstruct from its Start");
    };
    assert_eq!(handle.start_idx(), start_index);
    Ok(replay.await_resolution(handle).await?)
}

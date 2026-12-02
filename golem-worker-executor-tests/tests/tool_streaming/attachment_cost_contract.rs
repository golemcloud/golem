// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::support::{CALLER_AGENT_TYPE, RustProviderFixture, StreamEvidence, replay_probe};
use super::*;
use golem_common::model::oplog::attachment::{ToolAttachmentReadObservation, ToolAttachmentSlot};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::Teardown;
use test_r::test;

#[test]
#[timeout("3m")]
async fn component_attachment_payloads_follow_consumption_across_restart_asymmetric_read(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    attachment_payloads_follow_consumption_across_restart(
        last_unique_id,
        deps,
        provider,
        caller,
        "asymmetric",
        17,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn component_attachment_payloads_follow_consumption_across_restart_completion_limit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    attachment_payloads_follow_consumption_across_restart(
        last_unique_id,
        deps,
        provider,
        caller,
        "completion",
        64,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn component_attachment_payloads_follow_consumption_across_restart_large_output(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    attachment_payloads_follow_consumption_across_restart(
        last_unique_id,
        deps,
        provider,
        caller,
        "large",
        4096,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn component_attachment_payloads_follow_consumption_across_restart_unread_retained_output(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    attachment_payloads_follow_consumption_across_restart(
        last_unique_id,
        deps,
        provider,
        caller,
        "unread",
        32,
    )
    .await
}

fn is_writer_write_start(entry: &PublicOplogEntry) -> bool {
    matches!(entry, PublicOplogEntry::Start(start) if start.function_name.ends_with("-writer::write"))
}

/// Runs the case `label` with an attachment byte limit of `capacity`: the payloads of the
/// original attachment reads hold exactly the consumed output bytes, and a restart replays the
/// same reads and writer calls.
async fn attachment_payloads_follow_consumption_across_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    label: &str,
    capacity: usize,
) -> anyhow::Result<()> {
    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(move |config| {
            config.limits.max_tool_attachment_bytes = capacity;
            config.retry.max_attempts = 0;
            config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
        }),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let caller_component = fixture.caller.clone();
    let agent = agent_key!(CALLER_AGENT_TYPE, label);
    let worker = fixture
        .executor
        .start_agent(&caller_component.id, agent.clone())
        .await?;

    let input: Vec<u8> = (0..127).map(|i| (i * 73 + 19) as u8).collect();
    let (method, arguments, expected) = match label {
        "unread" => (
            "retain_tool_output",
            data_value!(false, true, false),
            b"marker:".to_vec(),
        ),
        "completion" => (
            "collect_capable",
            data_value!("stdout-exact:/cost.bin", vec![0x93_u8; 64]),
            vec![b'x'; 64],
        ),
        "large" => (
            "collect",
            data_value!("large", Vec::<u8>::new(), 1_u32),
            (0..512)
                .flat_map(|i| std::iter::repeat_n((i % 251) as u8, 4096))
                .collect(),
        ),
        _ => ("collect", data_value!("echo", input.clone(), 11_u32), input),
    };
    let result = fixture
        .executor
        .invoke_and_await_agent(&caller_component, &agent, method, arguments)
        .await?;
    if label == "unread" {
        assert!(result.into_typed::<Vec<u8>>()?.is_empty());
    } else {
        let result: StreamEvidence = result.into_typed()?;
        assert_eq!(result.output, expected);
        assert_eq!(result.completion, "ok");
    }

    let history = fixture
        .executor
        .get_oplog(&worker, OplogIndex::INITIAL)
        .await?;
    let writer_starts = history.count_of(is_writer_write_start);
    let mut output_payload = Vec::new();
    let mut reads = 0;
    for entry in &history {
        if let PublicOplogEntry::ToolAttachmentRead(read) = &entry.entry {
            reads += 1;
            let observation =
                ToolAttachmentReadObservation::from_value(read.observation.value()).unwrap();
            if let Some(bytes) = &read.payload {
                assert!(observation.reobserves.is_none());
                if matches!(
                    observation.attachment.slot,
                    ToolAttachmentSlot::Stdout | ToolAttachmentSlot::Output
                ) {
                    output_payload.extend_from_slice(bytes);
                }
            }
        }
    }
    assert_eq!(
        output_payload, expected,
        "original output observations own exactly consumed bytes"
    );

    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    let executor = &fixture.executor;
    assert_eq!(executor.instance_load_count(&worker.agent_id), 0);
    replay_probe(executor, &caller_component, &agent).await?;
    assert!(executor.instance_load_count(&worker.agent_id) > 0);
    let replayed = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        replayed.count_of(|entry| matches!(entry, PublicOplogEntry::ToolAttachmentRead(_))),
        reads,
        "replay records no new attachment read"
    );
    assert_eq!(
        replayed.count_of(is_writer_write_start),
        writer_starts,
        "replay records no new writer call"
    );
    if label == "unread" {
        let unread: Vec<u8> = executor
            .invoke_and_await_agent(
                &caller_component,
                &agent,
                "consume_retained_tool_output",
                data_value!(),
            )
            .await?
            .into_typed()?;
        assert_eq!(
            unread,
            [vec![0, 255, 19], b"retained-tail".to_vec()].concat()
        );
    }
    executor.delete_worker(&worker).await?;
    Ok(())
}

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

use super::*;
use comfy_table::{Cell, Table as ComfyTable};
use golem_common::model::InvocationId;
use golem_common::model::caller::{
    Pair, PublicAgentPrincipal, PublicTokenProvenance, PublicUserPrincipal,
};
use golem_common::model::component::ComponentRevision;
use golem_common::model::invocation_context::TraceId;
use golem_common::model::oplog::SaveSnapshotParameters;
use golem_common::model::oplog::payload::types::{SecretRevealAudit, SerializableDateTime};
use golem_common::model::oplog::{
    AgentInitializationParameters, AgentMethodInvocationParameters, HostRequestSecretReveal,
    HostResponseSecretRevealed, LoadSnapshotParameters, ManualUpdateParameters,
    ProcessOplogEntriesParameters, PublicAgentEntity, PublicAgentEntityKind,
    PublicEntityInvocationContext, PublicToolInvocationOperation, RawSnapshotData,
};
use golem_common::schema::{
    IntoTypedSchemaValue, NamedFieldType, PermissionCardSpec, PermissionCardValuePayload,
    QuotaTokenSpec, QuotaTokenValuePayload, SchemaGraph, SchemaType, SchemaValue, SecretSpec,
    SecretValuePayload,
};
use golem_schema::Empty;
use test_r::test;

fn timestamp() -> Timestamp {
    Timestamp::from(0)
}

fn bob(claims: Option<golem_common::model::caller::PublicClaims>) -> PublicPrincipal {
    PublicPrincipal::User(PublicUserPrincipal {
        pair: Pair::new("http://test-idp.com", "bob"),
        authenticated_at: Timestamp::from(0),
        claims,
    })
}

/// A user at the root, an agent as the immediate caller, and two tokens, one without a maker.
fn caller() -> PublicCaller {
    PublicCaller {
        original: bob(None),
        immediate: PublicPrincipal::Agent(PublicAgentPrincipal {
            pair: Pair::new("https://golem.example", "agent:relay"),
            agent_id: golem_common::model::AgentId::from_parts(7, 0xc0),
            agent_type: "Relay".to_string(),
            environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::from_u128(
                0xe0,
            )),
        }),
        tokens: vec![
            PublicTokenProvenance {
                id: uuid::Uuid::from_u128(0x70c1),
                maker: Some(Pair::new("https://golem.example", "account:1")),
            },
            PublicTokenProvenance {
                id: uuid::Uuid::from_u128(0x70c2),
                maker: None,
            },
        ],
    }
}

/// The role and token lines of [`caller`].
const CALLER_LINES: [&str; 5] = [
    "original caller:   user bob (http://test-idp.com)",
    "immediate caller:  agent Relay 00000007-0000-8000-8000-0000000000c0 (env 00000000-0000-0000-0000-0000000000e0)",
    "tokens:",
    r#"- 00000000-0000-0000-0000-0000000070c1 made by ("https://golem.example","account:1")"#,
    "- 00000000-0000-0000-0000-0000000070c2 (no maker)",
];

/// A failed update shows its class, and a divergence shows its index, both steps, the
/// mismatched fields, where the replay started and the known requests; the JSON form keeps
/// the same fields.
#[test]
fn a_failed_update_renders_its_class_and_divergence() {
    use golem_common::model::oplog::{
        PublicDurableFunctionType, ReplayDivergence, ReplayHostCall, ReplayStart, ReplayStep,
        StartIdentityField, UpdateFailureClass,
    };
    let call = |function_name: &str, request: Option<&str>| ReplayHostCall {
        function_name: function_name.to_string(),
        durable_function_type: PublicDurableFunctionType::ReadLocal(Empty {}),
        parent_start_index: None,
        invocation_id: None,
        observational_owner: None,
        carries_request: true,
        request: request
            .map(|request| Box::new(request.to_string().into_typed_schema_value().unwrap())),
    };
    let params = FailedUpdateParams {
        timestamp: timestamp(),
        target_revision: ComponentRevision::new(2).unwrap(),
        details: Some("UPDATE_REPLAY_FAILED: diverged".to_string()),
        snapshot_assisted_details: None,
        update_attempt_index: Some(golem_common::model::OplogIndex::from_u64(9)),
        failure_class: UpdateFailureClass::Divergence,
        divergence: Some(Box::new(ReplayDivergence {
            oplog_index: golem_common::model::OplogIndex::from_u64(7),
            expected: ReplayStep::HostCall(call("random::get_random_bytes", Some("recorded"))),
            actual: ReplayStep::HostCall(call("random::get_random_u64", None)),
            mismatched: vec![StartIdentityField::FunctionName],
            replay_start: Some(ReplayStart::full_replay(vec![
                golem_common::model::OplogIndex::from_u64(3),
                golem_common::model::OplogIndex::from_u64(5),
            ])),
        })),
    };

    colored::control::set_override(false);
    let rendered = render_failed_update_lines(&params, "  ").join("\n");
    assert_contains_all(
        &rendered,
        &[
            "failure class:     divergence",
            "divergence at:     7",
            "expected:        Start { random::get_random_bytes, ReadLocal",
            "actual:          Start { random::get_random_u64, ReadLocal",
            "mismatched:      function-name",
            "replay started:  without a snapshot after the snapshots at oplog indexes 3, 5 were rejected",
            "expected input: \"recorded\"",
        ],
    );
    assert!(!rendered.contains("actual input"), "{rendered}");
    let other = FailedUpdateParams {
        failure_class: UpdateFailureClass::TargetRejected,
        divergence: None,
        ..params.clone()
    };
    let rendered = render_failed_update_lines(&other, "  ").join("\n");
    assert!(
        rendered.contains("failure class:     target-rejected"),
        "{rendered}"
    );
    assert!(!rendered.contains("divergence at"), "{rendered}");

    let json = serde_json::to_value(PublicOplogEntry::FailedUpdate(params)).unwrap();
    assert_eq!(json["failureClass"], "divergence");
    assert_eq!(json["divergence"]["oplogIndex"], 7);
    assert_eq!(
        json["divergence"]["expected"]["functionName"],
        "random::get_random_bytes"
    );
    assert_eq!(json["divergence"]["mismatched"][0], "function-name");
    assert_eq!(json["divergence"]["replayStart"]["type"], "FullReplay");
    assert_eq!(
        json["divergence"]["replayStart"]["rejectedSnapshots"],
        serde_json::json!([3, 5])
    );
}

fn log_view(index: u64, message: &str) -> AgentOplogEntryView {
    AgentOplogEntryView {
        index,
        attribution: PublicOplogEntryAttribution::agent(),
        entry: AgentOplogEntryContent::Full(PublicOplogEntry::Log(
            golem_common::model::oplog::public_oplog_entry::LogParams {
                timestamp: timestamp(),
                level: golem_common::model::oplog::LogLevel::Info,
                context: String::new(),
                message: message.to_string(),
                trace_context: None,
            },
        )),
    }
}

fn every_entry(from: Option<u64>, to: Option<u64>) -> OplogExportSelection {
    OplogExportSelection::EveryEntry(OplogRange::from_indices(from, to).unwrap())
}

#[test]
fn an_oplog_export_refuses_a_repeated_or_earlier_entry_and_a_gap_in_every_entry() {
    use OplogExportSelection::Matches;
    const EVERY: OplogExportSelection = OplogExportSelection::EveryEntry(OplogRange::ALL);
    let from = |start| every_entry(Some(start), None);
    [
        ((EVERY, None, 1), true),
        ((EVERY, None, 7), true),
        ((from(7), None, 7), true),
        ((from(7), None, 8), false),
        ((from(7), None, 6), false),
        ((from(7), Some(7), 8), true),
        ((every_entry(None, Some(9)), None, 4), true),
        ((every_entry(Some(0), None), None, 4), true),
        ((EVERY, Some(3), 4), true),
        ((EVERY, Some(3), 3), false),
        ((EVERY, Some(3), 2), false),
        ((EVERY, Some(3), 5), false),
        ((EVERY, Some(u64::MAX - 1), u64::MAX), true),
        ((Matches, None, 7), true),
        ((Matches, Some(3), 4), true),
        ((Matches, Some(3), 9), true),
        ((Matches, Some(3), 3), false),
        ((Matches, Some(3), 2), false),
    ]
    .into_iter()
    .for_each(|((selection, previous, index), accepted)| {
        assert_eq!(
            check_oplog_export_order(
                selection,
                previous.map(OplogIndex::from_u64),
                OplogIndex::from_u64(index)
            )
            .is_ok(),
            accepted,
            "{selection:?}, entry {index} after {previous:?}"
        )
    });
}

#[test]
fn an_oplog_export_of_every_entry_ends_at_the_end_of_its_range() {
    use OplogExportSelection::Matches;
    const EVERY: OplogExportSelection = OplogExportSelection::EveryEntry(OplogRange::ALL);
    let from = |start| every_entry(Some(start), None);
    [
        ((EVERY, Some(9), 9), true),
        ((EVERY, Some(8), 9), false),
        ((EVERY, Some(10), 9), false),
        ((EVERY, None, 9), false),
        ((EVERY, None, 0), true),
        ((from(5), None, 4), true),
        ((from(5), None, 5), false),
        ((from(5), Some(5), 5), true),
        ((every_entry(Some(5), Some(9)), None, 4), true),
        ((every_entry(Some(5), Some(9)), None, 9), false),
        ((every_entry(None, Some(9)), None, 9), false),
        ((Matches, None, 9), true),
        ((Matches, Some(3), 9), true),
    ]
    .into_iter()
    .for_each(|((selection, last, range_last), accepted)| {
        assert_eq!(
            check_oplog_export_end(
                selection,
                last.map(OplogIndex::from_u64),
                OplogIndex::from_u64(range_last)
            )
            .is_ok(),
            accepted,
            "{selection:?}, last entry {last:?}, range ends at {range_last}"
        )
    });
}

#[test]
fn json_records_write_one_agent_oplog_document_per_line_across_pages() {
    let mut writer = OplogExportWriter::new(
        Vec::new(),
        crate::model::masking::MaskingConfig::hide_secrets(),
        every_entry(Some(1), None),
        Format::Json,
        OplogOutputMode::Records,
    );
    // Two pages; the second, last page starts right after the first one.
    [vec![(1, "a"), (2, "b")], vec![(3, "c")]]
        .into_iter()
        .flatten()
        .try_for_each(|(index, message)| writer.write(log_view(index, message)))
        .unwrap();
    // The writer refuses a page that starts again at an entry that it wrote, or after a gap,
    // and writes nothing.
    assert!(writer.write(log_view(3, "c")).is_err());
    assert!(writer.write(log_view(2, "b")).is_err());
    assert!(writer.write(log_view(5, "e")).is_err());
    let (written, count) = writer.finish(OplogIndex::from_u64(3)).unwrap();
    assert_eq!(count, 3);
    let written = String::from_utf8(written).unwrap();

    assert!(written.ends_with('\n'));
    let documents = written
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        documents
            .iter()
            .map(|document| (
                document["$type"].as_str().unwrap(),
                document["index"].as_u64().unwrap(),
                document["entry"]["message"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        vec![
            ("agent.oplog", 1, "a"),
            ("agent.oplog", 2, "b"),
            ("agent.oplog", 3, "c")
        ]
    );
}

#[test]
fn oplog_export_grouping_is_independent_of_encoding() {
    use serde_json::Value;
    use strum::IntoEnumIterator;

    for format in Format::iter() {
        let write = |mode| {
            let mut writer = OplogExportWriter::new(
                Vec::new(),
                MaskingConfig::hide_secrets(),
                OplogExportSelection::Matches,
                format,
                mode,
            );
            writer.write(log_view(3, "first message")).unwrap();
            writer.write(log_view(8, "second message")).unwrap();
            String::from_utf8(writer.finish(OplogIndex::from_u64(9)).unwrap().0).unwrap()
        };
        let records = write(OplogOutputMode::Records);
        let grouped = write(OplogOutputMode::Grouped);
        if format == Format::Text {
            assert!(records.contains("#00003") && records.contains("#00008"));
            assert_eq!(grouped, format!("Oplog entries (2):\n{records}"));
            continue;
        }
        let decode = |output: &str| -> Vec<Value> {
            match format {
                Format::Json | Format::PrettyJson => serde_json::Deserializer::from_str(output)
                    .into_iter()
                    .collect::<Result<_, _>>()
                    .unwrap(),
                Format::Yaml | Format::PrettyYaml => serde_yaml::Deserializer::from_str(output)
                    .map(|document| Value::deserialize(document).unwrap())
                    .collect(),
                Format::Toon => output
                    .trim_end()
                    .split_terminator("\n@end")
                    .map(|document| {
                        crate::toon::decode::decode(
                            document.trim_start().strip_prefix("@toon\n").unwrap(),
                        )
                        .unwrap()
                    })
                    .collect(),
                Format::Text => unreachable!(),
            }
        };
        let records = decode(&records);
        assert_eq!(records.len(), 2, "{format}");
        assert_eq!(records[0]["index"], 3);
        assert_eq!(records[1]["index"], 8);
        assert_eq!(
            decode(&grouped),
            vec![serde_json::json!({"$type": "agent.oplog-entries", "entries": records})],
            "{format}"
        );
    }
}

fn export_cursor(next: u64) -> OplogCursor {
    OplogCursor {
        next_oplog_index: next,
        current_component_revision: 0,
        query_hash: String::new(),
    }
}

/// A page of an export read: the indices of its entries, the next index of its cursor, and
/// the `last_index` of the response.
fn export_page(entries: &[u64], next: Option<u64>, last_index: u64) -> OplogExportPage<u64> {
    OplogExportPage {
        entries: entries.to_vec(),
        next: next.map(export_cursor),
        last_index: OplogIndex::from_u64(last_index),
    }
}

/// The reads of an export: the range and the cursor of each read.
type ExportReads = std::sync::Mutex<Vec<(OplogRange, Option<u64>)>>;

/// Runs the export of `range` with `selection` over `pages`, which the reads get in order.
/// Gives the indices of the written lines, or the error, and the reads.
async fn export_pages(
    selection: OplogExportSelection,
    range: OplogRange,
    pages: Vec<OplogExportPage<u64>>,
    agent: anyhow::Result<()>,
) -> (anyhow::Result<Vec<u64>>, Vec<(OplogRange, Option<u64>)>) {
    let reads = ExportReads::default();
    let pages = std::sync::Mutex::new(pages.into_iter());
    let writer = OplogExportWriter::new(
        Vec::new(),
        crate::model::masking::MaskingConfig::hide_secrets(),
        selection,
        Format::Json,
        OplogOutputMode::Records,
    );
    let result = write_oplog_export(
        writer,
        range,
        |range, cursor: Option<OplogCursor>| {
            reads
                .lock()
                .unwrap()
                .push((range, cursor.map(|cursor| cursor.next_oplog_index)));
            let page = pages.lock().unwrap().next();
            std::future::ready(page.ok_or_else(|| anyhow::anyhow!("no more pages")))
        },
        |index| std::future::ready(Ok(log_view(index, "entry"))),
        || std::future::ready(agent),
    )
    .await
    .map(|(written, _)| {
        String::from_utf8(written)
            .unwrap()
            .lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["index"]
                    .as_u64()
                    .unwrap()
            })
            .collect()
    });
    (result, reads.into_inner().unwrap())
}

#[test]
async fn an_oplog_export_writes_every_page_and_follows_each_cursor() {
    let all = OplogRange::ALL;
    let closed = |from, to| OplogRange::from_indices(from, Some(to)).unwrap();
    let rows = [
        // A page boundary in the middle of the range, and a last page without a cursor.
        (
            (every_entry(None, None), all),
            vec![
                export_page(&[1, 2], Some(3), 5),
                export_page(&[3, 4], Some(5), 5),
                export_page(&[5], None, 5),
            ],
            (
                vec![1u64, 2, 3, 4, 5],
                vec![
                    (all, None),
                    (closed(None, 5), Some(3u64)),
                    (closed(None, 5), Some(5)),
                ],
            ),
        ),
        // A page that ends exactly at the end of the range.
        (
            (every_entry(Some(2), Some(5)), closed(Some(2), 5)),
            vec![
                export_page(&[2, 3], Some(4), 9),
                export_page(&[4, 5], None, 9),
            ],
            (
                vec![2, 3, 4, 5],
                vec![(closed(Some(2), 5), None), (closed(Some(2), 5), Some(4))],
            ),
        ),
        // A search page with no match and with a cursor, and a match on the last page.
        (
            (OplogExportSelection::Matches, OplogRange::ALL),
            vec![
                export_page(&[2], Some(4), 9),
                export_page(&[], Some(7), 9),
                export_page(&[8], None, 9),
            ],
            (
                vec![2, 8],
                vec![
                    (all, None),
                    (closed(None, 9), Some(4)),
                    (closed(None, 9), Some(7)),
                ],
            ),
        ),
    ];
    futures_util::future::join_all(rows.into_iter().map(
        |((selection, range), pages, (lines, reads))| async move {
            let (written, done) = export_pages(selection, range, pages, Ok(())).await;
            assert_eq!(written.unwrap(), lines, "{selection:?}");
            assert_eq!(done, reads, "{selection:?}");
        },
    ))
    .await;
}

#[test]
async fn an_oplog_export_of_a_search_follows_a_cursor_after_an_empty_page() {
    let from = OplogRange::from_indices(Some(10), None).unwrap();
    let closed = OplogRange::from_indices(Some(10), Some(20)).unwrap();
    let (written, reads) = export_pages(
        OplogExportSelection::Matches,
        from,
        vec![
            export_page(&[], Some(11), 20),
            export_page(&[12], Some(15), 20),
            export_page(&[18], None, 20),
        ],
        Ok(()),
    )
    .await;
    assert_eq!(written.unwrap(), vec![12, 18]);
    assert_eq!(
        reads,
        vec![(from, None), (closed, Some(11)), (closed, Some(15))]
    );
}

#[test]
async fn an_oplog_export_of_a_growing_oplog_ends_at_the_end_of_the_oplog_at_its_first_page() {
    // The oplog ends at index 6 at the first read, and grows by 2 entries on each read. A page
    // holds at most 2 entries, so a read that follows the end of the oplog never ends. The
    // export reads 3 pages, so the second and the third page read the closed range.
    let reads = std::sync::atomic::AtomicU64::new(0);
    let writer = OplogExportWriter::new(
        Vec::new(),
        crate::model::masking::MaskingConfig::hide_secrets(),
        every_entry(None, None),
        Format::Json,
        OplogOutputMode::Records,
    );
    let (written, count) = write_oplog_export(
        writer,
        OplogRange::ALL,
        |range: OplogRange, cursor: Option<OplogCursor>| {
            let read = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let oplog_last = 6 + 2 * read;
            let from = cursor.map_or(1, |cursor| cursor.next_oplog_index);
            let range_last = range
                .last_index_in(OplogIndex::from_u64(oplog_last))
                .as_u64();
            let page_last = (from + 1).min(range_last);
            let page = (read < 20)
                .then(|| {
                    export_page(
                        &(from..=page_last).collect::<Vec<_>>(),
                        (page_last < range_last).then_some(page_last + 1),
                        oplog_last,
                    )
                })
                .ok_or_else(|| anyhow::anyhow!("the export read 20 pages and did not end"));
            std::future::ready(page)
        },
        |index| std::future::ready(Ok(log_view(index, "entry"))),
        || std::future::ready(Ok(())),
    )
    .await
    .unwrap();
    assert_eq!(count, 6);
    assert_eq!(String::from_utf8(written).unwrap().lines().count(), 6);
}

#[test]
async fn an_oplog_export_does_not_shorten_the_end_reported_by_the_first_page() {
    let (written, _) = export_pages(
        every_entry(None, Some(6)),
        OplogRange::from_indices(None, Some(6)).unwrap(),
        vec![
            export_page(&[1, 2], Some(3), 9),
            export_page(&[3, 4], None, 4),
        ],
        Ok(()),
    )
    .await;
    assert!(
        written.is_err(),
        "the export did not reach the pinned end at 6"
    );
}

#[test]
async fn an_oplog_export_fails_when_the_agent_became_another_incarnation() {
    let (written, reads) = export_pages(
        every_entry(None, None),
        OplogRange::ALL,
        vec![export_page(&[1, 2], Some(3), 3), export_page(&[3], None, 3)],
        Err(anyhow::anyhow!("another incarnation")),
    )
    .await;
    assert_eq!(
        written.unwrap_err().to_string(),
        "another incarnation",
        "the export checks the agent after the last page"
    );
    assert_eq!(reads.len(), 2);
}

#[test]
fn the_export_writer_refuses_to_finish_before_the_end_of_the_range() {
    let writer = || {
        OplogExportWriter::new(
            Vec::new(),
            crate::model::masking::MaskingConfig::hide_secrets(),
            every_entry(Some(1), None),
            Format::Json,
            OplogOutputMode::Records,
        )
    };
    // The writer wrote entries 1 and 2, but the range ends at 3.
    let mut short = writer();
    [(1, "a"), (2, "b")]
        .into_iter()
        .try_for_each(|(index, message)| short.write(log_view(index, message)))
        .unwrap();
    assert!(short.finish(OplogIndex::from_u64(3)).is_err());
    // The writer wrote no entry, but the range ends at 3.
    assert!(writer().finish(OplogIndex::from_u64(3)).is_err());
}

fn agent_metadata(agent_key: &str) -> AgentMetadataView {
    AgentMetadataView {
        component_name: ComponentName("shop:cart".to_string()),
        agent_id: golem_common::model::AgentId::from_parts(7, 1),
        agent_type: agent_key.split_once('(').map(|(agent_type, _)| {
            golem_common::model::agent::AgentTypeName(agent_type.to_string())
        }),
        agent_key: Some(agent_key.to_string()),
        origin: golem_common::model::agent::AgentOrigin::Keyed,
        fingerprint: golem_common::model::AgentFingerprint(uuid::Uuid::nil()),
        created_by: golem_common::model::account::AccountId(uuid::Uuid::nil()),
        environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
        env: HashMap::new(),
        default_env: HashMap::new(),
        config: Vec::new(),
        default_config: Vec::new(),
        status: AgentStatus::Running,
        underlying_status: None,
        component_revision: ComponentRevision::new(1).expect("valid revision"),
        retry_count: 0,
        pending_invocation_count: 0,
        updates: Vec::new(),
        created_at: timestamp(),
        last_error: None,
        last_error_kind: None,
        component_size: 0,
        total_linear_memory_size: 0,
        exported_resource_instances: HashMap::new(),
        source_language: SourceLanguage::Rust,
        secret_config_paths: std::collections::BTreeSet::new(),
    }
}

/// Long agent ids are pre-formatted, so they have to break at their own
/// structure inside the cell instead of being wrapped mid-token, without
/// disturbing the table layout.
#[test]
fn table_breaks_long_agent_ids_structurally() {
    let agents = vec![
        agent_metadata(
            r#"ShoppingCart(user: "a-fairly-long-user-identifier", items: ["one", "two"])"#,
        ),
        agent_metadata(r#"Counter("short")"#),
    ];

    let table = AgentsMetadataResponseView::format_table_wide(&agents, 120, false, false);

    // The indent only appears if we broke the id ourselves; the table's own
    // wrapping would split it mid-token and would not indent.
    assert!(
        table.contains(r#"  user: "a-fairly-long-user-identifier","#),
        "long id was not broken at its structure:\n{table}"
    );
    assert_rows_aligned(&table);
}

#[test]
fn recovery_failure_is_visible_in_agent_get_and_list() {
    let mut agent = agent_metadata(r#"Counter("unavailable")"#);
    agent.status = AgentStatus::Failed;
    agent.last_error_kind = Some(OplogErrorKind::Recovery);
    agent.last_error = Some("snapshot payload is unavailable".to_string());

    let table = AgentsMetadataResponseView::format_table_wide(
        std::slice::from_ref(&agent),
        120,
        false,
        false,
    );
    assert!(table.contains("Unavailable"), "{table}");

    let fields = AgentGetView::from_metadata(agent, true).fields();
    assert!(fields.contains(&("Failure category".to_string(), "Recovery".to_string())));
    assert!(fields.iter().any(|(name, value)| {
        name == "Last error" && value.contains("snapshot payload is unavailable")
    }));
}

#[test]
fn sandboxed_agent_shows_its_replayed_state_in_agent_get_and_list() {
    let mut agent = agent_metadata(r#"Counter("sandbox")"#);
    agent.status = AgentStatus::Sandboxed;
    agent.underlying_status = Some(AgentStatus::Running);

    let table = AgentsMetadataResponseView::format_table_wide(
        std::slice::from_ref(&agent),
        120,
        false,
        false,
    );
    assert!(table.contains("Sandboxed"), "{table}");
    assert!(!table.contains("Running"), "{table}");

    let fields = AgentGetView::from_metadata(agent, true).fields();
    assert!(
        fields.iter().any(|(name, value)| name == "Status"
            && strip_ansi_escapes::strip_str(value) == "Sandboxed (replayed state: Running)"),
        "{fields:?}"
    );

    let fields = AgentGetView::from_metadata(agent_metadata(r#"Counter("live")"#), true).fields();
    assert!(
        fields
            .iter()
            .any(|(name, value)| name == "Status"
                && strip_ansi_escapes::strip_str(value) == "Running"),
        "{fields:?}"
    );
}

/// Agent id cells carry their own coloring, which only lines up if
/// comfy-table measures cell content with the ANSI escapes stripped. That
/// needs its `custom_styling` feature, so this fails if the feature is
/// dropped. The escapes are written out here because the `colored` crate
/// emits none while colors are globally off, as they are under tests.
#[test]
fn table_measures_cells_with_ansi_escapes_stripped() {
    let mut table = ComfyTable::new();
    table
        .set_header(vec!["Agent ID"])
        .add_row(vec![Cell::new("\u{1b}[32mColored(\"id\")\u{1b}[0m")]);

    assert_rows_aligned(&table.to_string());
}

fn assert_rows_aligned(table: &str) {
    let widths = table
        .lines()
        .map(|line| strip_ansi_escapes::strip_str(line).chars().count())
        .collect::<Vec<_>>();

    assert!(
        widths.iter().all(|width| *width == widths[0]),
        "misaligned rows, widths {widths:?}:\n{table}"
    );
}

fn typed_string_value(value: &str) -> TypedSchemaValue {
    TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::string()),
        SchemaValue::String(value.to_string()),
    )
}

fn agent_initialization() -> PublicAgentInvocation {
    PublicAgentInvocation::AgentInitialization(AgentInitializationParameters {
        invocation_id: InvocationId(uuid::Uuid::from_u128(1)),
        constructor_parameters: typed_string_value("constructor"),
        trace_id: TraceId::generate(),
        trace_states: vec!["trace-state".to_string()],
        invocation_context: vec![],
        caller: caller(),
    })
}

fn agent_method_invocation() -> PublicAgentInvocation {
    PublicAgentInvocation::AgentMethodInvocation(AgentMethodInvocationParameters {
        invocation_id: InvocationId(uuid::Uuid::from_u128(2)),
        method_name: "generated-method".to_string(),
        function_input: typed_string_value("input"),
        trace_id: TraceId::generate(),
        trace_states: vec!["trace-state".to_string()],
        invocation_context: vec![],
        caller: caller(),
    })
}

fn save_snapshot() -> PublicAgentInvocation {
    PublicAgentInvocation::SaveSnapshot(SaveSnapshotParameters { caller: caller() })
}

fn load_snapshot() -> PublicAgentInvocation {
    PublicAgentInvocation::LoadSnapshot(LoadSnapshotParameters {
        snapshot: PublicSnapshotData::Raw(RawSnapshotData {
            data: vec![1, 2, 3],
            mime_type: "application/octet-stream".to_string(),
        }),
        caller: caller(),
    })
}

fn process_oplog_entries() -> PublicAgentInvocation {
    PublicAgentInvocation::ProcessOplogEntries(ProcessOplogEntriesParameters {
        invocation_id: InvocationId(uuid::Uuid::from_u128(3)),
        caller: caller(),
    })
}

fn manual_update() -> PublicAgentInvocation {
    PublicAgentInvocation::ManualUpdate(ManualUpdateParameters {
        target_revision: ComponentRevision::new(5).unwrap(),
        requester: caller(),
    })
}

fn render_for_test(kind: AgentInvocationRenderKind, invocation: &PublicAgentInvocation) -> String {
    let rendered = render_agent_invocation(kind, "          ", &timestamp(), invocation).join("\n");
    strip_ansi_escapes::strip_str(rendered)
}

fn assert_contains_all(rendered: &str, expected: &[&str]) {
    for expected in expected {
        assert!(
            rendered.contains(expected),
            "expected rendered output to contain {expected:?}, got:\n{rendered}"
        );
    }
}

/// Every invocation with a caller shows both roles and the tokens, and no claims line when the
/// entry holds no claims. A manual update has no caller: it shows the same lines for its
/// requester, under `requested by:`.
fn assert_caller_lines(invocation: &PublicAgentInvocation, rendered: &str) {
    assert_contains_all(rendered, &CALLER_LINES);
    assert_eq!(
        rendered.contains("requested by:"),
        invocation.caller().is_none(),
        "{rendered}"
    );
    assert!(!rendered.contains("claims:"), "{rendered}");
}

fn assert_debug_noise_absent(rendered: &str) {
    for forbidden in [
        "AgentInitializationParameters",
        "AgentMethodInvocationParameters",
        "LoadSnapshotParameters",
        "ProcessOplogEntriesParameters",
        "ManualUpdateParameters",
        "PublicLocalSpanData",
        "trace_states",
        "invocation_context",
    ] {
        assert!(
            !rendered.contains(forbidden),
            "rendered output contains debug-only text {forbidden:?}:\n{rendered}"
        );
    }
}

#[test]
fn oplog_attribution_renders_agent_and_nested_entity_ownership() {
    let agent = render_oplog_attribution_lines(&PublicOplogEntryAttribution::agent()).join("\n");
    assert_eq!(agent, "          owner:             agent");

    let ancestor = PublicEntityInvocation {
        entity: PublicAgentEntity {
            kind: PublicAgentEntityKind::ToolMiddleware,
            name: "authorize".to_string(),
        },
        start_index: golem_common::model::OplogIndex::from_u64(7),
        env_overlay: None,
        call_mode: PublicEntityCallMode::Synchronous,
        operation: None,
    };
    let invocation = PublicEntityInvocation {
        entity: PublicAgentEntity {
            kind: PublicAgentEntityKind::Tool,
            name: "filesystem".to_string(),
        },
        start_index: golem_common::model::OplogIndex::from_u64(11),
        env_overlay: Some(std::collections::BTreeMap::from([
            ("COLUMNS".to_string(), "132".to_string()),
            ("TERM".to_string(), "xterm".to_string()),
        ])),
        call_mode: PublicEntityCallMode::Asynchronous,
        operation: Some(PublicEntityInvocationOperation::Tool(
            PublicToolInvocationOperation {
                command_path: vec!["files".to_string(), "lookup".to_string()],
                has_stdin: true,
                has_stdout: false,
                has_stderr: true,
                declares_stdout: true,
                declares_stderr: true,
            },
        )),
    };

    let rendered = render_oplog_attribution_lines(&PublicOplogEntryAttribution::entity(
        PublicEntityInvocationContext {
            invocation,
            ancestors: vec![ancestor],
        },
    ))
    .join("\n");

    assert_contains_all(
        &rendered,
        &[
            "owner:             entity",
            "entity chain:",
            "tool middleware authorize (start #7, synchronous)",
            "tool filesystem (start #11, asynchronous) [current]",
            "env overlay:       COLUMNS=132 TERM=xterm",
            "tool command:      files lookup",
            "stdin requested:   true",
            "stdout requested:  false",
            "stdout declared:   true",
            "stdout recording:  none (live attachment only)",
            "stderr requested:  true",
            "stderr declared:   true",
            "stderr recording:  none (live attachment only)",
        ],
    );
    assert!(
        rendered.find("authorize").unwrap() < rendered.find("filesystem").unwrap(),
        "ancestor must render before the current invocation:\n{rendered}"
    );
}

#[test]
fn oplog_typed_values_show_safe_secret_metadata() {
    let secret_id = uuid::Uuid::from_u128(1);
    let permission_card_id = uuid::Uuid::from_u128(0xca4d);
    let schema = SchemaType::record(vec![
        NamedFieldType {
            name: "credential".to_string(),
            body: SchemaType::secret(SecretSpec::default()),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "quota".to_string(),
            body: SchemaType::quota_token(QuotaTokenSpec::default()),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "permission".to_string(),
            body: SchemaType::permission_card(PermissionCardSpec { polymorphic: true }),
            metadata: Default::default(),
        },
    ]);
    let value = TypedSchemaValue::new(
        SchemaGraph::anonymous(schema),
        SchemaValue::Record {
            fields: vec![
                SchemaValue::Secret(SecretValuePayload {
                    secret_id,
                    environment_id: uuid::Uuid::nil().into(),
                    owner: golem_schema::schema::schema_value::SecretOwner::Environment,
                    config_key: Some(vec!["database".to_string(), "password".to_string()]),
                    resolved_at: jiff::Timestamp::new(1_700_000_000, 0).unwrap(),
                    category: Some("api-key".to_string()),
                }),
                SchemaValue::QuotaToken(QuotaTokenValuePayload {
                    environment_id: uuid::Uuid::nil().into(),
                    resource_name: "private-quota-resource".to_string(),
                    expected_use: 1,
                    last_credit: 0,
                    last_credit_at: jiff::Timestamp::new(1_700_000_001, 0).unwrap(),
                }),
                SchemaValue::PermissionCard(PermissionCardValuePayload {
                    card_id: permission_card_id,
                    parent_ids: vec![],
                    expires_at: None,
                    polymorphic: true,
                }),
            ],
        },
    );

    let mut invocation = agent_method_invocation();
    let PublicAgentInvocation::AgentMethodInvocation(parameters) = &mut invocation else {
        unreachable!()
    };
    parameters.function_input = value.clone();

    for rendered in [
        typed_schema_value_to_string(&value),
        render_for_test(AgentInvocationRenderKind::Started, &invocation),
    ] {
        assert_contains_all(
            &rendered,
            &[
                "<secret metadata:",
                &secret_id.to_string(),
                "database",
                "password",
                "\"resolvedAt\":\"2023-11-14T22:13:20Z\"",
                "\"category\":\"api-key\"",
                "<redacted: quota-token>",
                "<redacted: permission-card>",
            ],
        );
        assert!(!rendered.contains("\"version\":"));
        assert!(!rendered.contains("<redacted: secret>"));
        assert!(!rendered.contains("secretValue"));
        assert!(!rendered.contains("private-quota-resource"));
        assert!(!rendered.contains(&permission_card_id.to_string()));
    }
}

#[test]
fn oplog_secret_reveal_payloads_show_audit_metadata_without_secret_values() {
    let secret_id = uuid::Uuid::from_u128(3);
    let request = HostRequestSecretReveal {
        identity: golem_common::base_model::oplog::secret::SecretStandInIdentity {
            environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
            owner: golem_schema::schema::schema_value::SecretOwner::Environment,
            secret_id,
        },
        expected_type: SchemaGraph::anonymous(SchemaType::string()),
    }
    .into_typed_schema_value()
    .expect("secret reveal request must be schema-encodable");
    let response = HostResponseSecretRevealed {
        secret_id,
        resolved_at: SerializableDateTime {
            seconds: 1_700_000_004,
            nanoseconds: 0,
        },
        result: Ok(golem_common::model::agent_secret::AgentSecretRevision::new(11).unwrap()),
        audit: SecretRevealAudit {
            calling_agent: golem_common::model::AgentId::from_parts(7, 1),
            config_key: Some(vec!["database".to_string(), "password".to_string()]),
            timestamp: SerializableDateTime {
                seconds: 1_700_000_005,
                nanoseconds: 0,
            },
        },
    }
    .into_typed_schema_value()
    .expect("secret reveal response must be schema-encodable");

    let rendered = [
        typed_schema_value_to_string(&request),
        typed_schema_value_to_string(&response),
    ]
    .join("\n");
    assert_contains_all(
        &rendered,
        &[
            &secret_id.to_string(),
            &golem_common::model::AgentId::from_parts(7, 1).to_string(),
            "database",
            "password",
            "1700000004",
            "1700000005",
            "11",
        ],
    );
    assert!(!rendered.contains("secretValue"));
}

#[test]
fn started_public_agent_invocations_render_without_debug_dump() {
    let cases = [
        (
            agent_initialization(),
            vec![
                "INVOKE initialize",
                "invocation id:     00000000-0000-0000-0000-000000000001",
                "input:",
                "constructor",
            ],
        ),
        (
            agent_method_invocation(),
            vec![
                "INVOKE generated-method",
                "invocation id:     00000000-0000-0000-0000-000000000002",
                "input:",
                "input",
            ],
        ),
        (save_snapshot(), vec!["INVOKE save snapshot"]),
        (
            load_snapshot(),
            vec![
                "INVOKE load snapshot",
                "mime type:         application/octet-stream",
                "data:              (3 bytes)",
            ],
        ),
        (
            process_oplog_entries(),
            vec![
                "INVOKE process oplog entries",
                "invocation id:     00000000-0000-0000-0000-000000000003",
            ],
        ),
        (
            manual_update(),
            vec!["INVOKE manual update", "target revision:   5"],
        ),
    ];

    for (invocation, expected) in cases {
        let rendered = render_for_test(AgentInvocationRenderKind::Started, &invocation);
        assert_contains_all(&rendered, &expected);
        assert_caller_lines(&invocation, &rendered);
        assert_debug_noise_absent(&rendered);
        assert!(
            !rendered.contains("entries:"),
            "process-oplog-entry count must not be rendered without a public count field:\n{rendered}"
        );
    }
}

#[test]
fn pending_public_agent_invocations_render_without_debug_dump() {
    let cases = [
        (
            agent_initialization(),
            vec![
                "ENQUEUED AGENT INITIALIZATION",
                "invocation id:     00000000-0000-0000-0000-000000000001",
                "input:",
                "constructor",
            ],
        ),
        (
            agent_method_invocation(),
            vec![
                "ENQUEUED INVOCATION generated-method",
                "invocation id:     00000000-0000-0000-0000-000000000002",
                "input:",
                "input",
            ],
        ),
        (save_snapshot(), vec!["ENQUEUED SAVE SNAPSHOT"]),
        (
            load_snapshot(),
            vec![
                "ENQUEUED LOAD SNAPSHOT",
                "mime type:         application/octet-stream",
                "data:              (3 bytes)",
            ],
        ),
        (
            process_oplog_entries(),
            vec![
                "ENQUEUED PROCESS OPLOG ENTRIES",
                "invocation id:     00000000-0000-0000-0000-000000000003",
            ],
        ),
        (
            manual_update(),
            vec!["ENQUEUED MANUAL UPDATE", "target revision:   5"],
        ),
    ];

    for (invocation, expected) in cases {
        let rendered = render_for_test(AgentInvocationRenderKind::Pending, &invocation);
        assert_contains_all(&rendered, &expected);
        assert_caller_lines(&invocation, &rendered);
        assert_debug_noise_absent(&rendered);
        assert!(
            !rendered.contains("entries:"),
            "process-oplog-entry count must not be rendered without a public count field:\n{rendered}"
        );
    }
}

#[test]
fn pending_update_renders_its_requester_under_requested_by() {
    let params = PendingUpdateParams {
        timestamp: timestamp(),
        target_revision: ComponentRevision::new(3).unwrap(),
        description: PublicUpdateDescription::Automatic(golem_schema::Empty {}),
        update_attempt_index: golem_common::model::OplogIndex::from_u64(12),
        requester: caller(),
    };
    let rendered =
        strip_ansi_escapes::strip_str(render_pending_update_lines("    ", &params).join("\n"));
    let at = format!("    at:                {}", timestamp());
    assert_eq!(
        rendered,
        [
            at.as_str(),
            "    target revision:   3",
            "    update attempt:    12",
            "    type:              automatic",
            "    requested by:",
            "      original caller:   user bob (http://test-idp.com)",
            "      immediate caller:  agent Relay 00000007-0000-8000-8000-0000000000c0 (env 00000000-0000-0000-0000-0000000000e0)",
            "      tokens:",
            r#"        - 00000000-0000-0000-0000-0000000070c1 made by ("https://golem.example","account:1")"#,
            "        - 00000000-0000-0000-0000-0000000070c2 (no maker)",
        ]
        .join("\n")
    );

    // The claims of a requester show only when the entry holds them.
    let claims = golem_common::model::caller::PublicClaims::from_json(
        r#"{"email":"bob@mail.example"}"#.to_string(),
    )
    .unwrap();
    let mut with_claims = params;
    with_claims.requester.original = bob(Some(claims));
    let rendered =
        strip_ansi_escapes::strip_str(render_pending_update_lines("    ", &with_claims).join("\n"));
    assert!(
        rendered.contains(r#"      claims:            {"email":"bob@mail.example"}"#),
        "{rendered}"
    );
}

#[test]
fn an_effect_renders_its_requester_under_requested_by_and_internal_work_renders_none() {
    let rendered = strip_ansi_escapes::strip_str(
        render_optional_requester_lines("    ", &Some(caller())).join("\n"),
    );
    assert_eq!(
        rendered,
        [
            "    requested by:",
            "      original caller:   user bob (http://test-idp.com)",
            "      immediate caller:  agent Relay 00000007-0000-8000-8000-0000000000c0 (env 00000000-0000-0000-0000-0000000000e0)",
            "      tokens:",
            r#"        - 00000000-0000-0000-0000-0000000070c1 made by ("https://golem.example","account:1")"#,
            "        - 00000000-0000-0000-0000-0000000070c2 (no maker)",
        ]
        .join("\n")
    );
    assert!(render_optional_requester_lines("    ", &None).is_empty());
}

#[test]
fn caller_claims_render_only_when_the_entry_holds_them() {
    let claims = golem_common::model::caller::PublicClaims::from_json(
        r#"{"email":"bob@mail.example","sub":"bob"}"#.to_string(),
    )
    .unwrap();

    // An entry caller: both roles are the same user, so the claims show once.
    let entry_caller = PublicCaller {
        original: bob(Some(claims.clone())),
        immediate: bob(Some(claims.clone())),
        tokens: Vec::new(),
    };
    let rendered =
        strip_ansi_escapes::strip_str(render_caller_lines("    ", &entry_caller).join("\n"));
    assert_eq!(
        rendered,
        [
            "    original caller:   user bob (http://test-idp.com)",
            r#"    claims:            {"email":"bob@mail.example","sub":"bob"}"#,
            "    immediate caller:  user bob (http://test-idp.com)",
            "    claims:            same as original",
            "    tokens:            none",
        ]
        .join("\n")
    );

    // Without claims in the entry, there is no claims line.
    let hidden = PublicCaller {
        original: bob(None),
        immediate: bob(None),
        tokens: Vec::new(),
    };
    let rendered = render_caller_lines("    ", &hidden).join("\n");
    assert!(!rendered.contains("claims:"), "{rendered}");

    // Different roles show their own claims.
    let mut relayed = caller();
    relayed.original = bob(Some(claims));
    let rendered = strip_ansi_escapes::strip_str(render_caller_lines("    ", &relayed).join("\n"));
    assert_eq!(rendered.matches("claims:").count(), 1, "{rendered}");
    assert!(rendered.contains("bob@mail.example"), "{rendered}");
    assert!(!rendered.contains("same as original"), "{rendered}");
}

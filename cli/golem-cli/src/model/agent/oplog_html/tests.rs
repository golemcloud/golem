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
use golem_common::model::Timestamp;
use golem_common::model::oplog::public_oplog_entry::{LogParams, SuspendParams};
use golem_common::model::oplog::{LogLevel, PublicOplogEntry, PublicOplogEntryAttribution};
use test_r::test;

fn document(entries: Vec<AgentOplogEntryView>) -> OplogViewerDocument {
    OplogViewerDocument {
        mode: OplogViewerMode::Static,
        agent_id: "CounterAgent(\"<counter>\")".to_string(),
        component_name: "app:counter".to_string(),
        component_id: "00000000-0000-0000-0000-000000000000".to_string(),
        generated_at: "2026-01-01T00:00:00Z".to_string(),
        cli_version: "test".to_string(),
        from: None,
        query: None,
        page_size: 100,
        entries,
    }
}

fn entry(index: u64, entry: PublicOplogEntry) -> AgentOplogEntryView {
    AgentOplogEntryView {
        index,
        attribution: PublicOplogEntryAttribution::agent(),
        entry: entry.into(),
    }
}

#[test]
fn viewer_embeds_entries_as_json_and_escapes_the_title() {
    let html = render_oplog_viewer_html(&document(vec![
        entry(
            1,
            PublicOplogEntry::Suspend(SuspendParams {
                timestamp: Timestamp::from(0),
            }),
        ),
        entry(
            2,
            PublicOplogEntry::Log(LogParams {
                timestamp: Timestamp::from(0),
                level: LogLevel::Stdout,
                context: String::new(),
                message: "hello".to_string(),
                trace_context: None,
            }),
        ),
    ]))
    .unwrap();

    assert!(
        html.contains("<title>Golem oplog · CounterAgent(&quot;&lt;counter&gt;&quot;)</title>")
    );
    assert!(!html.contains(DATA_PLACEHOLDER));
    assert!(!html.contains(TITLE_PLACEHOLDER));

    let start = html
        .find("<script id=\"oplog-data\" type=\"application/json\">")
        .unwrap();
    let data_start = start + "<script id=\"oplog-data\" type=\"application/json\">".len();
    let data_end = data_start + html[data_start..].find("</script>").unwrap();
    let embedded: serde_json::Value = serde_json::from_str(&html[data_start..data_end]).unwrap();
    assert_eq!(embedded["agentId"], "CounterAgent(\"<counter>\")");
    assert_eq!(embedded["entries"].as_array().unwrap().len(), 2);
    assert_eq!(embedded["entries"][1]["entry"]["type"], "Log");
    assert_eq!(embedded["entries"][1]["index"], 2);
}

/// The data document that a viewer page embeds.
fn embedded_document(html: &str) -> serde_json::Value {
    let open_tag = "<script id=\"oplog-data\" type=\"application/json\">";
    let start = html.find(open_tag).unwrap() + open_tag.len();
    let end = start + html[start..].find("</script>").unwrap();
    serde_json::from_str(&html[start..end]).unwrap()
}

/// The page of `agent oplog --show-claims --html` embeds the claims of a caller as a JSON
/// object, so the viewer shows them as it shows every other object of the entry. An entry
/// that the server gave without claims has none in the page.
#[test]
fn viewer_embeds_the_claims_of_a_caller_as_an_object() {
    use crate::model::agent::oplog::test_support::{
        CLAIMS, CLAIMS_POINTER, entry_of_a_signed_in_user,
    };

    let embedded = |with_claims: bool| {
        let html =
            render_oplog_viewer_html(&document(vec![entry_of_a_signed_in_user(with_claims)]))
                .unwrap();
        embedded_document(&html)
    };
    let claims_pointer = format!("/entries/0{CLAIMS_POINTER}");

    let shown = embedded(true);
    let claims = shown.pointer(&claims_pointer).expect("the claims");
    assert!(claims.is_object(), "{claims}");
    assert_eq!(
        claims,
        &serde_json::from_str::<serde_json::Value>(CLAIMS).unwrap()
    );
    assert!(embedded(false).pointer(&claims_pointer).is_none());
}

#[test]
fn script_terminators_in_payloads_do_not_break_the_page() {
    let html = render_oplog_viewer_html(&document(vec![entry(
        1,
        PublicOplogEntry::Log(LogParams {
            timestamp: Timestamp::from(0),
            level: LogLevel::Stderr,
            context: String::new(),
            message: "</script><!-- <script>alert(1)</script>".to_string(),
            trace_context: None,
        }),
    )]))
    .unwrap();

    let data_start = html.find("<script id=\"oplog-data\"").unwrap();
    let data_end = data_start + html[data_start..].find("</script>").unwrap();
    let data = &html[data_start..data_end];
    assert!(data.contains("<\\/script>"));
    assert!(data.contains("<\\u0021--"));
    assert!(!data.contains("</script>"));
    assert!(!data.contains("<!--"));
}

fn export_header() -> OplogExportHeader {
    OplogExportHeader {
        obfuscate: true,
        keep_scalars: false,
        keep_shape: false,
        keep_error_text: false,
        filtered: false,
        root: crate::oplog_export::model::ReportAgentRef {
            agent_id: golem_common::model::AgentId::from_parts(0x2a, 0xab),
            agent_type: Some(golem_common::model::agent::AgentTypeName(
                "Counter".to_string(),
            )),
        },
        cli_version: "test".to_string(),
        generated_at: "2026-01-01T00:00:00Z".to_string(),
    }
}

fn export_entry(index: u64, name: &str) -> ReportEntry {
    use crate::oplog_export::model::{RecordNode, ReportField, ReportNode, TextNode};
    ReportEntry {
        index,
        timestamp: Timestamp::from(0),
        kind: "Start".to_string(),
        attribution: None,
        body: Some(ReportNode::Record(RecordNode {
            type_name: None,
            role: None,
            fields: vec![ReportField {
                name: Some("functionName".to_string()),
                value: ReportNode::Text(TextNode {
                    value: name.to_string(),
                }),
            }],
        })),
        omitted: None,
    }
}

fn embedded(html: &str) -> serde_json::Value {
    let open = "<script id=\"oplog-data\" type=\"application/json\">";
    let data_start = html.find(open).unwrap() + open.len();
    let data_end = data_start + html[data_start..].find("</script>").unwrap();
    serde_json::from_str(&html[data_start..data_end]).unwrap()
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

fn write_export(path: &Path, entries: &[ReportEntry]) {
    let header = export_header();
    let mut writer = OplogExportHtmlWriter::create(path, &header.root.label()).unwrap();
    writer.header(&header).unwrap();
    for entry in entries {
        writer.entry(entry).unwrap();
    }
    writer
        .finish(&OplogExportCoverage::new(vec!["a note".to_string()]))
        .unwrap();
}

#[test]
fn export_html_writer_embeds_only_report_identity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("report.html");
    let entries = vec![export_entry(1, "one"), export_entry(2, "two")];
    write_export(&path, &entries);
    let html = std::fs::read_to_string(&path).unwrap();
    let header = export_header();
    assert!(html.contains(&format!(
        "<title>Golem oplog · Counter[{}]</title>",
        header.root.agent_id
    )));
    let doc = embedded(&html);
    assert_eq!(doc["mode"], "export");
    assert_eq!(
        doc["header"]["root"]["agentId"],
        header.root.agent_id.to_string()
    );
    assert_eq!(doc["header"], serde_json::to_value(&header).unwrap());
    assert_eq!(doc["entries"], serde_json::to_value(&entries).unwrap());
    assert_eq!(doc["coverage"]["notes"][0], "a note");
    for key in ["agentId", "componentName", "componentId", "query"] {
        assert!(doc.get(key).is_none(), "{key}");
    }
    assert!(!html.contains(DATA_PLACEHOLDER));
    assert!(!html.contains(TITLE_PLACEHOLDER));
    assert_eq!(files_in(path.parent().unwrap()), vec!["report.html"]);
}

#[test]
fn export_html_writer_writes_an_empty_entry_list() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.html");
    write_export(&path, &[]);
    let doc = embedded(&std::fs::read_to_string(&path).unwrap());
    assert_eq!(doc["entries"], serde_json::json!([]));
}

#[test]
fn export_html_writer_escapes_script_terminators() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.html");
    let entries = vec![export_entry(1, "</script><!-- <b>")];
    write_export(&path, &entries);
    let html = std::fs::read_to_string(&path).unwrap();
    let doc = embedded(&html);
    assert_eq!(
        doc["entries"][0]["body"]["fields"][0]["value"]["value"],
        "</script><!-- <b>"
    );
    assert!(!html.contains("</script><!--"));
}

#[test]
fn export_html_writer_replaces_the_file_only_on_finish() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.html");
    std::fs::write(&path, "OLD").unwrap();
    let header = export_header();
    let mut writer = OplogExportHtmlWriter::create(&path, "t").unwrap();
    writer.header(&header).unwrap();
    writer.entry(&export_entry(1, "one")).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "OLD");
    writer.finish(&OplogExportCoverage::new(vec![])).unwrap();
    let doc = embedded(&std::fs::read_to_string(&path).unwrap());
    assert_eq!(doc["entries"][0]["index"], 1);
    assert_eq!(files_in(dir.path()), vec!["report.html"]);
}

#[cfg(unix)]
mod unix {
    use super::*;
    use test_r::test;

    #[test]
    fn export_html_writer_keeps_the_mode_of_a_plain_write() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();

        let plain = dir.path().join("plain.html");
        std::fs::write(&plain, "x").unwrap();
        let new = dir.path().join("new.html");
        write_export(&new, &[]);
        assert_eq!(mode(&new), mode(&plain));

        let existing = dir.path().join("existing.html");
        std::fs::write(&existing, "old").unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o640)).unwrap();
        write_export(&existing, &[]);
        assert_eq!(mode(&existing), 0o640);
    }

    #[test]
    fn an_export_file_gets_the_mode_of_a_plain_write() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.jsonl");
        std::fs::write(&plain, "x").unwrap();

        let new = dir.path().join("nested/new.jsonl");
        export_temporary_file(&new).unwrap().persist(&new).unwrap();
        assert_eq!(mode(&new), mode(&plain));

        let existing = dir.path().join("existing.jsonl");
        std::fs::write(&existing, "old").unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).unwrap();
        export_temporary_file(&existing)
            .unwrap()
            .persist(&existing)
            .unwrap();
        assert_eq!(mode(&existing), 0o644);
    }
}

#[test]
fn dropped_export_html_writer_keeps_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.html");
    std::fs::write(&path, b"OLD\x00BYTES").unwrap();
    {
        let mut writer = OplogExportHtmlWriter::create(&path, "t").unwrap();
        writer.header(&export_header()).unwrap();
        writer.entry(&export_entry(1, "one")).unwrap();
        writer.entry(&export_entry(2, "two")).unwrap();
    }
    assert_eq!(std::fs::read(&path).unwrap(), b"OLD\x00BYTES");
    assert_eq!(files_in(dir.path()), vec!["report.html"]);
}

#[test]
fn live_export_document_holds_no_identity() {
    let header = export_header();
    let html = render_oplog_live_export_viewer_html(&OplogLiveExportViewerDocument {
        mode: OplogViewerMode::LiveExport,
        header: header.clone(),
        from: Some(3),
        query: None,
        page_size: 50,
    })
    .unwrap();
    let doc = embedded(&html);
    assert_eq!(doc["mode"], "liveexport");
    assert_eq!(doc["header"], serde_json::to_value(&header).unwrap());
    assert_eq!(doc["pageSize"], 50);
    for key in ["agentId", "componentName", "componentId", "entries"] {
        assert!(doc.get(key).is_none(), "{key}");
    }
    assert!(html.contains(&format!(
        "<title>Golem oplog · {}</title>",
        header.root.label()
    )));
}

#[test]
fn a_title_that_holds_the_placeholders_stays_title_text() {
    let mut header = export_header();
    header.root.agent_type = Some(golem_common::model::agent::AgentTypeName(format!(
        "A{DATA_PLACEHOLDER}{TITLE_PLACEHOLDER}"
    )));
    let title = format!("<title>Golem oplog · {}</title>", header.root.label());

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.html");
    let mut writer = OplogExportHtmlWriter::create(&path, &header.root.label()).unwrap();
    writer.header(&header).unwrap();
    writer.entry(&export_entry(1, "one")).unwrap();
    writer.finish(&OplogExportCoverage::new(vec![])).unwrap();
    let html = std::fs::read_to_string(&path).unwrap();
    assert!(html.contains(&title), "{html}");
    assert_eq!(
        embedded(&html)["header"],
        serde_json::to_value(&header).unwrap()
    );
    assert_eq!(embedded(&html)["entries"][0]["index"], 1);

    let html = render_oplog_live_export_viewer_html(&OplogLiveExportViewerDocument {
        mode: OplogViewerMode::LiveExport,
        header: header.clone(),
        from: None,
        query: None,
        page_size: 50,
    })
    .unwrap();
    assert!(html.contains(&title), "{html}");
    assert_eq!(
        embedded(&html)["header"],
        serde_json::to_value(&header).unwrap()
    );
}

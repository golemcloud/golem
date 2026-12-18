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

//! The output documents of the obfuscated oplog export and their text form.

use crate::log::logln;
use crate::model::cli_output::StructuredOutput;
use crate::model::text_format::*;
use crate::oplog_export::model::{
    CaseNode, CoverageList, GraphCoverage, KnownRole, ListNode, MapNode, NumberNode,
    OplogExportCoverage, OplogExportHeader, OplogExportReport, Pairing, QuantityNode, RecordNode,
    ReportAgentDocument, ReportEntry, ReportLink, ReportLinkKind, ReportNode, ReportToken,
    ScalarNode, StrNode, TypeDescription,
};
use golem_common::model::AgentId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// The first document of an export.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentOplogExportHeaderView(pub OplogExportHeader);

/// The agent of the entries that follow in a graph export.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentOplogExportAgentView(pub ReportAgentDocument);

/// One link of a graph export, after the entry that records it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentOplogExportLinkView(pub ReportLink);

/// One entry of an export.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentOplogExportEntryView(pub ReportEntry);

/// The last document of an export.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentOplogExportCoverageView(pub OplogExportCoverage);

/// One complete bounded report, which the `agent_oplog_export` MCP tool returns.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentOplogExportReportView(pub OplogExportReport);

impl StructuredOutput for AgentOplogExportReportView {
    const KIND: &'static str = "agent.oplog-export";
}

impl TextOutput for AgentOplogExportReportView {
    fn log(&self) {
        for line in header_lines(&self.0.header.export) {
            logln(line);
        }
        logln(format!(
            "{PAD}range:             {} to {}",
            self.0.header.from, self.0.header.to
        ));
        for entry in &self.0.entries {
            for line in entry_lines(entry) {
                logln(line);
            }
        }
        let root = &self.0.header.export.root;
        let labels = Labels(HashMap::from([(root.agent_id, root.label())]));
        for line in coverage_lines(&self.0.coverage, &labels) {
            logln(line);
        }
    }
}

/// One exported agent of a graph export: its first agent document, its entries in index order
/// and the links that they record, each call once. The walk can give one agent in several
/// parts, such as the caller's entries before and after a call, two callee invocations, or a
/// call back to the root.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OplogGraphAgent {
    pub agent: ReportAgentDocument,
    #[serde(serialize_with = "serialize_entries")]
    pub entries: BTreeMap<u64, ReportEntry>,
    pub links: Vec<ReportLink>,
}

fn serialize_entries<S: serde::Serializer>(
    entries: &BTreeMap<u64, ReportEntry>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(entries.values())
}

/// One call: the entry that records it, the target and the kind of the link.
type CallKey = (usize, u64, AgentId, ReportLinkKind);

/// Collects the agent, entry and link documents of a graph export by agent, for the outputs
/// that need the whole graph: the text output prints the label of a link target and marks the
/// `Start` of a call, which the stream gives before the agent document of the target and
/// before the link.
#[derive(Debug, Default)]
pub struct OplogGraphCollector {
    agents: Vec<OplogGraphAgent>,
    positions: HashMap<AgentId, usize>,
    links: HashMap<CallKey, usize>,
    current: Option<usize>,
}

impl OplogGraphCollector {
    pub fn agent(&mut self, document: &ReportAgentDocument) {
        let agents = &mut self.agents;
        let position = *self
            .positions
            .entry(document.agent.agent_id)
            .or_insert_with(|| {
                agents.push(OplogGraphAgent {
                    agent: document.clone(),
                    entries: BTreeMap::new(),
                    links: vec![],
                });
                agents.len() - 1
            });
        self.current = Some(position);
    }

    pub fn entry(&mut self, entry: &ReportEntry) -> anyhow::Result<()> {
        let position = self.current_position()?;
        // A second visit of an agent can give an entry again.
        self.agents[position]
            .entries
            .entry(entry.index)
            .or_insert_with(|| entry.clone());
        Ok(())
    }

    /// Adds a link. The walk can reach one call twice, such as a call of the root that a call
    /// back to the root reaches at the depth bound, and that the root's own stream follows. The
    /// collector keeps one link for each call, the one that got the furthest: paired, then
    /// exported, then not exported.
    pub fn link(&mut self, link: &ReportLink) -> anyhow::Result<()> {
        let position = self.current_position()?;
        let links = &mut self.agents[position].links;
        let key = (position, link.oplog_index, link.target, link.kind);
        match self.links.get(&key) {
            Some(&existing) => {
                if link_progress(link) > link_progress(&links[existing]) {
                    links[existing] = link.clone();
                }
            }
            None => {
                self.links.insert(key, links.len());
                links.push(link.clone());
            }
        }
        Ok(())
    }

    fn current_position(&self) -> anyhow::Result<usize> {
        self.current
            .ok_or_else(|| anyhow::anyhow!("a graph export gave a document before an agent"))
    }

    /// The agents in the order of their first agent document: the root first.
    pub fn agents(&self) -> &[OplogGraphAgent] {
        &self.agents
    }

    pub fn entry_count(&self) -> usize {
        self.agents.iter().map(|agent| agent.entries.len()).sum()
    }

    /// The text of the agents, their links and entries, then of the coverage.
    pub fn text_lines(&self, coverage: &OplogExportCoverage) -> Vec<String> {
        graph_text_lines(&self.agents, coverage)
    }
}

/// How far the export got with the call of a link.
fn link_progress(link: &ReportLink) -> u8 {
    match (&link.pairing, &link.not_exported) {
        (Some(Pairing::Paired { .. }), _) => 2,
        (_, None) => 1,
        (_, Some(_)) => 0,
    }
}

/// The labels of the agents that have an agent document. An agent ID without a document prints
/// as the bare UUID.
struct Labels(HashMap<AgentId, String>);

impl Labels {
    fn of(agents: &[OplogGraphAgent]) -> Self {
        Self(
            agents
                .iter()
                .map(|agent| (agent.agent.agent.agent_id, agent.agent.agent.label()))
                .collect(),
        )
    }

    fn get(&self, agent_id: &AgentId) -> String {
        self.0
            .get(agent_id)
            .cloned()
            .unwrap_or_else(|| agent_id.to_string())
    }
}

/// The marks of one entry of a graph export.
#[derive(Default)]
struct EntryMarks(HashMap<(AgentId, u64), Vec<String>>);

impl EntryMarks {
    fn of(agents: &[OplogGraphAgent], labels: &Labels) -> Self {
        let mut marks = Self::default();
        for caller in agents {
            let caller_id = caller.agent.agent.agent_id;
            let mut ends: HashMap<u64, Vec<u64>> = HashMap::new();
            for end in caller.entries.values() {
                if let Some(start_index) = end_start_index(end) {
                    ends.entry(start_index).or_default().push(end.index);
                }
            }
            for link in &caller.links {
                let Some(Pairing::Paired { callee_index }) = link.pairing else {
                    continue;
                };
                let called_as = format!("called as {} #{callee_index}", labels.get(&link.target));
                marks.push(caller_id, link.oplog_index, called_as.clone());
                for end in ends.get(&link.oplog_index).into_iter().flatten() {
                    marks.push(caller_id, *end, called_as.clone());
                }
                marks.push(
                    link.target,
                    callee_index,
                    format!("called by {} #{}", labels.get(&caller_id), link.oplog_index),
                );
            }
        }
        marks
    }

    fn push(&mut self, agent_id: AgentId, index: u64, mark: String) {
        let marks = self.0.entry((agent_id, index)).or_default();
        if !marks.contains(&mark) {
            marks.push(mark);
        }
    }

    fn get(&self, agent_id: AgentId, index: u64) -> &[String] {
        self.0
            .get(&(agent_id, index))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
}

/// The `Start` index of an `End` entry whose body the report holds.
fn end_start_index(entry: &ReportEntry) -> Option<u64> {
    if entry.kind != "End" {
        return None;
    }
    let Some(ReportNode::Record(RecordNode { fields, .. })) = &entry.body else {
        return None;
    };
    fields.iter().find_map(|field| match field {
        crate::oplog_export::model::ReportField {
            name: Some(name),
            value: ReportNode::Number(NumberNode { value }),
        } if name == "startIndex" => Some(*value),
        _ => None,
    })
}

fn link_line(link: &ReportLink, labels: &Labels) -> String {
    let ReportLink {
        target,
        oplog_index,
        kind,
        not_exported,
        pairing,
    } = link;
    let target = labels.get(target);
    let mut line = format!("{PAD}link #{oplog_index} {} → {target}", serde_text(kind));
    if let Some(reason) = not_exported {
        line.push_str(&format!(", not exported: {}", serde_text(reason)));
    }
    match pairing {
        Some(Pairing::Paired { callee_index }) => {
            line.push_str(&format!(", paired → {target} #{callee_index}"));
        }
        Some(Pairing::NotPaired { reason }) => {
            line.push_str(&format!(", not paired: {}", serde_text(reason)));
        }
        None => {}
    }
    line
}

fn graph_text_lines(agents: &[OplogGraphAgent], coverage: &OplogExportCoverage) -> Vec<String> {
    let labels = Labels::of(agents);
    let marks = EntryMarks::of(agents, &labels);
    let mut lines = vec![];
    for agent in agents {
        let agent_id = agent.agent.agent.agent_id;
        lines.push(format_message_highlight(&format!(
            "AGENT {} (depth {})",
            labels.get(&agent_id),
            agent.agent.depth
        )));
        for link in &agent.links {
            lines.push(link_line(link, &labels));
        }
        for entry in agent.entries.values() {
            lines.extend(entry_lines(entry));
            for mark in marks.get(agent_id, entry.index) {
                lines.push(format!("{PAD}{mark}"));
            }
        }
    }
    lines.extend(coverage_lines(coverage, &labels));
    lines
}

impl StructuredOutput for AgentOplogExportHeaderView {
    const KIND: &'static str = "agent.oplog-export-header";
}

impl StructuredOutput for AgentOplogExportAgentView {
    const KIND: &'static str = "agent.oplog-export-agent";
}

impl StructuredOutput for AgentOplogExportLinkView {
    const KIND: &'static str = "agent.oplog-export-link";
}

impl StructuredOutput for AgentOplogExportEntryView {
    const KIND: &'static str = "agent.oplog-export-entry";
}

impl StructuredOutput for AgentOplogExportCoverageView {
    const KIND: &'static str = "agent.oplog-export-coverage";
}

const PAD: &str = "          ";

impl TextOutput for AgentOplogExportHeaderView {
    fn log(&self) {
        for line in header_lines(&self.0) {
            logln(line);
        }
    }
}

impl TextOutput for AgentOplogExportAgentView {
    fn log(&self) {
        logln(format_message_highlight(&format!(
            "AGENT {} (depth {})",
            self.0.agent.label(),
            self.0.depth
        )));
    }
}

impl TextOutput for AgentOplogExportLinkView {
    fn log(&self) {
        logln(link_line(&self.0, &Labels(HashMap::new())));
    }
}

impl TextOutput for AgentOplogExportEntryView {
    fn log(&self) {
        for line in entry_lines(&self.0) {
            logln(line);
        }
    }
}

impl TextOutput for AgentOplogExportCoverageView {
    fn log(&self) {
        for line in coverage_lines(&self.0, &Labels(HashMap::new())) {
            logln(line);
        }
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn header_lines(header: &OplogExportHeader) -> Vec<String> {
    let OplogExportHeader {
        obfuscate,
        keep_scalars,
        keep_shape,
        keep_error_text,
        filtered,
        root,
        cli_version,
        generated_at,
    } = header;
    let mut keep = vec![];
    if *keep_scalars {
        keep.push("scalars");
    }
    if *keep_shape {
        keep.push("shape");
    }
    if *keep_error_text {
        keep.push("error text");
    }
    let keep = if keep.is_empty() {
        "none".to_string()
    } else {
        keep.join(", ")
    };
    vec![
        format_message_highlight("OPLOG EXPORT"),
        format!("{PAD}root:              {}", format_main_id(&root.label())),
        format!("{PAD}obfuscated:        {}", yes_no(*obfuscate)),
        format!("{PAD}kept:              {keep}"),
        format!("{PAD}filtered:          {}", yes_no(*filtered)),
        format!("{PAD}cli version:       {cli_version}"),
        format!("{PAD}generated at:      {generated_at}"),
    ]
}

fn entry_lines(entry: &ReportEntry) -> Vec<String> {
    let ReportEntry {
        index,
        timestamp,
        kind,
        attribution,
        body,
        omitted,
    } = entry;
    let mut lines = vec![format!("{}: ", format_main_id(&format!("#{index:0>5}")))];
    match omitted {
        Some(omission) => {
            lines.push(format!(
                "{PAD}{}",
                format_message_highlight("OMITTED ENTRY")
            ));
            lines.push(format!("{PAD}at:                {}", format_id(timestamp)));
            lines.push(format!("{PAD}entry type:        {}", format_id(kind)));
            lines.push(format!("{PAD}size:              {} bytes", omission.size));
            lines.push(format!(
                "{PAD}reason:            {}",
                serde_text(&omission.reason)
            ));
        }
        None => {
            lines.push(format!("{PAD}{}", format_message_highlight(kind)));
            lines.push(format!("{PAD}at:                {}", format_id(timestamp)));
        }
    }
    match attribution {
        None => lines.push(format!("{PAD}owner:             agent")),
        Some(node) => push_node(&mut lines, PAD, Some("owner"), node),
    }
    match body {
        Some(ReportNode::Record(RecordNode {
            type_name: None,
            role: None,
            fields,
        })) => {
            for (i, field) in fields.iter().enumerate() {
                push_node(
                    &mut lines,
                    PAD,
                    Some(&field_label(field.name.as_deref(), i)),
                    &field.value,
                );
            }
        }
        Some(node) => push_node(&mut lines, PAD, Some("body"), node),
        None => {}
    }
    lines
}

fn coverage_lines(coverage: &OplogExportCoverage, labels: &Labels) -> Vec<String> {
    let OplogExportCoverage {
        incomplete,
        hydration_failures,
        start_unknown,
        schema_less_rpc_values,
        host_type_mismatches,
        notes,
        graph,
    } = coverage;
    let mut lines = vec![format_message_highlight("COVERAGE")];
    push_list(&mut lines, "omitted entries", hydration_failures, |item| {
        format!(
            "{} #{:0>5} {} ({} bytes, {})",
            labels.get(&item.agent_id),
            item.index,
            item.kind,
            item.size,
            serde_text(&item.reason)
        )
    });
    push_list(&mut lines, "unknown Start", start_unknown, |item| {
        format!(
            "{} #{:0>5} (Start #{:0>5})",
            labels.get(&item.agent_id),
            item.index,
            item.start_index
        )
    });
    push_list(
        &mut lines,
        "schema-less RPC values",
        schema_less_rpc_values,
        |item| {
            format!(
                "{} #{:0>5} {}",
                labels.get(&item.agent_id),
                item.index,
                item.path
            )
        },
    );
    push_list(
        &mut lines,
        "host payloads with another type",
        host_type_mismatches,
        |item| {
            format!(
                "{} #{:0>5} {}",
                labels.get(&item.agent_id),
                item.index,
                serde_text(&item.direction)
            )
        },
    );
    if let Some(GraphCoverage {
        follow_rpc,
        truncated_agents,
        not_exported,
        links_unknown,
        not_paired,
    }) = graph.as_deref()
    {
        lines.push(format!(
            "{PAD}followed RPC depth: {} of {}",
            follow_rpc.reached, follow_rpc.requested
        ));
        push_list(&mut lines, "truncated agents", truncated_agents, |item| {
            let last = item
                .last_exported_index
                .map_or("no entries".to_string(), |index| format!("to #{index:0>5}"));
            format!(
                "{} {} ({})",
                labels.get(&item.agent_id),
                last,
                serde_text(&item.reason)
            )
        });
        push_list(&mut lines, "links not exported", not_exported, |item| {
            format!(
                "{} #{:0>5} {} {} ({})",
                labels.get(&item.source_agent_id),
                item.oplog_index,
                serde_text(&item.kind),
                labels.get(&item.target),
                serde_text(&item.reason)
            )
        });
        push_list(
            &mut lines,
            "entries with unknown links",
            links_unknown,
            |item| {
                format!(
                    "{} #{:0>5} {}",
                    labels.get(&item.agent_id),
                    item.index,
                    item.kind
                )
            },
        );
        push_list(&mut lines, "calls not paired", not_paired, |item| {
            format!(
                "{} #{:0>5} ({})",
                labels.get(&item.caller_agent_id),
                item.caller_index,
                serde_text(&item.reason)
            )
        });
    }
    for note in notes {
        lines.push(format!("{PAD}note: {note}"));
    }
    if *incomplete {
        lines.push(format!(
            "{PAD}{}",
            format_warn("Some entries are not in the report in full.")
        ));
    }
    lines
}

fn push_list<T>(
    lines: &mut Vec<String>,
    title: &str,
    list: &CoverageList<T>,
    item: impl Fn(&T) -> String,
) {
    lines.push(format!("{PAD}{title}: {} discovered", list.discovered));
    for shown in &list.shown {
        lines.push(format!("{PAD}  {}", item(shown)));
    }
    let hidden = list.discovered.saturating_sub(list.shown.len() as u64);
    if hidden > 0 {
        lines.push(format!("{PAD}  … {hidden} more"));
    }
}

/// The serde name of a unit enum value, such as `tooLarge`.
fn serde_text(value: &impl Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => text,
        _ => String::new(),
    }
}

fn field_label(name: Option<&str>, index: usize) -> String {
    name.map(str::to_string)
        .unwrap_or_else(|| format!("#{index}"))
}

/// Renders a report node as text lines. It prints only what the node holds: a node without a
/// kept value prints its token.
pub fn render_report_node(pad: &str, node: &ReportNode) -> Vec<String> {
    let mut lines = vec![];
    push_node(&mut lines, pad, None, node);
    lines
}

fn push_node(lines: &mut Vec<String>, pad: &str, label: Option<&str>, node: &ReportNode) {
    let prefix = label.map(|l| format!("{l}: ")).unwrap_or_default();
    let inner = format!("{pad}  ");
    let mut head = |text: String| lines.push(format!("{pad}{prefix}{text}"));
    match node {
        ReportNode::Record(RecordNode {
            type_name,
            role,
            fields,
        }) => {
            head(format!("record{}", annotations(type_name, role)));
            for (i, field) in fields.iter().enumerate() {
                push_node(
                    lines,
                    &inner,
                    Some(&field_label(field.name.as_deref(), i)),
                    &field.value,
                );
            }
        }
        ReportNode::Tuple(tuple) => {
            head("tuple".to_string());
            for (i, element) in tuple.elements.iter().enumerate() {
                push_node(lines, &inner, Some(&format!("#{i}")), element);
            }
        }
        ReportNode::Case(CaseNode {
            case_kind,
            type_name,
            role,
            case,
            case_index,
            payload,
            tag_token,
            token,
        }) => {
            let mut text = format!("{}{}", serde_text(case_kind), annotations(type_name, role));
            if let Some(case) = case {
                text.push_str(&format!(" {case}"));
            }
            if let Some(case_index) = case_index {
                text.push_str(&format!(" (case {case_index})"));
            }
            if let Some(tag_token) = tag_token {
                text.push_str(&format!(" tag {tag_token}"));
            }
            if let Some(token) = token {
                text.push_str(&format!(" {token}"));
            }
            head(text);
            if let Some(payload) = payload {
                push_node(lines, &inner, Some("payload"), payload);
            }
        }
        ReportNode::List(ListNode {
            length,
            token,
            elements,
        }) => {
            head(format!("list{}{}", length_text(length), token_text(token)));
            for (i, element) in elements.iter().flatten().enumerate() {
                push_node(lines, &inner, Some(&format!("#{i}")), element);
            }
        }
        ReportNode::Map(MapNode {
            length,
            token,
            entries,
        }) => {
            head(format!("map{}{}", length_text(length), token_text(token)));
            for (i, entry) in entries.iter().flatten().enumerate() {
                push_node(lines, &inner, Some(&format!("key #{i}")), &entry.key);
                push_node(lines, &inner, Some(&format!("value #{i}")), &entry.value);
            }
        }
        ReportNode::Bytes(bytes) => {
            let mut text = format!(
                "bytes{}{}",
                length_text(&bytes.length),
                token_text(&bytes.token)
            );
            if let Some(elements) = &bytes.elements {
                text.push_str(&format!(" {elements:?}"));
            }
            head(text);
        }
        ReportNode::Scalar(ScalarNode {
            scalar_kind,
            value,
            token,
        }) => {
            let shown = match value {
                Some(value) => format!(" {value}"),
                None => token_text(token),
            };
            head(format!("{}{shown}", serde_text(scalar_kind)));
        }
        ReportNode::Quantity(QuantityNode {
            mantissa,
            scale,
            unit,
            unit_token,
            token,
        }) => {
            let mut text = "quantity".to_string();
            if let Some(mantissa) = mantissa {
                text.push_str(&format!(" mantissa {mantissa}"));
            }
            if let Some(scale) = scale {
                text.push_str(&format!(" scale {scale}"));
            }
            if let Some(unit) = unit {
                text.push_str(&format!(" unit {unit}"));
            }
            if let Some(unit_token) = unit_token {
                text.push_str(&format!(" unit {unit_token}"));
            }
            if mantissa.is_none() && scale.is_none() {
                text.push_str(&token_text(token));
            }
            head(text);
        }
        ReportNode::Str(StrNode { token, value }) => match (value, token) {
            (Some(value), _) => head(format!("{value:?}")),
            (None, Some(token)) => head(token.to_string()),
            (None, None) => head("str".to_string()),
        },
        ReportNode::Agent(agent) => head(format!("agent {}", agent.label())),
        ReportNode::Redacted(redacted) => {
            head(format!("redacted ({})", serde_text(&redacted.reason)))
        }
        ReportNode::TypeDescription(description) => {
            head(format!("type {}", type_text(&description.description)))
        }
        ReportNode::Text(text) => head(text.value.clone()),
        ReportNode::Number(number) => head(number.value.to_string()),
        ReportNode::Timestamp(timestamp) => head(timestamp.value.to_string()),
        ReportNode::Flag(flag) => head(flag.value.to_string()),
    }
}

fn annotations(type_name: &Option<String>, role: &Option<KnownRole>) -> String {
    let mut text = String::new();
    if let Some(type_name) = type_name {
        text.push_str(&format!(" {type_name}"));
    }
    if let Some(role) = role {
        text.push_str(&format!(" ({})", serde_text(role)));
    }
    text
}

fn token_text(token: &Option<ReportToken>) -> String {
    match token {
        Some(token) => format!(" {token}"),
        None => String::new(),
    }
}

fn length_text(length: &Option<u64>) -> String {
    match length {
        Some(length) => format!(" (length {length})"),
        None => String::new(),
    }
}

/// A one-line text of a type description, such as `record Point { x: s32, y: s32 }`.
fn type_text(description: &TypeDescription) -> String {
    let TypeDescription {
        kind,
        type_name,
        role,
        members,
        elements,
        names,
        base_unit,
        allowed_suffixes,
        definitions,
    } = description;
    let mut text = serde_text(kind);
    text.push_str(&annotations(type_name, role));
    if !members.is_empty() {
        let members: Vec<String> = members
            .iter()
            .map(|m| match &m.body {
                Some(body) => format!("{}: {}", m.name, type_text(body)),
                None => m.name.clone(),
            })
            .collect();
        text.push_str(&format!(" {{ {} }}", members.join(", ")));
    }
    if !elements.is_empty() {
        let elements: Vec<String> = elements.iter().map(type_text).collect();
        text.push_str(&format!("<{}>", elements.join(", ")));
    }
    if !names.is_empty() {
        text.push_str(&format!(" [{}]", names.join(", ")));
    }
    if let Some(base_unit) = base_unit {
        text.push_str(&format!(" unit {base_unit}"));
    }
    if !allowed_suffixes.is_empty() {
        text.push_str(&format!(" suffixes [{}]", allowed_suffixes.join(", ")));
    }
    if !definitions.is_empty() {
        let definitions: Vec<String> = definitions
            .iter()
            .map(|d| match &d.body {
                Some(body) => format!("{} = {}", d.name, type_text(body)),
                None => d.name.clone(),
            })
            .collect();
        text.push_str(&format!(" where {}", definitions.join("; ")));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oplog_export::model::{
        BytesNode, CaseKind, FlagNode, HostPayloadDirection, HostTypeMismatchRef, MapEntryNode,
        NumberNode, OmittedEntryRef, OmittedReason, RedactedNode, RedactionReason, ReportAgentRef,
        ReportField, ReportOmission, ReportToken, ScalarKind, SchemaLessRpcValueRef,
        StartUnknownRef, TextNode, TimestampNode, TupleNode, TypeDescriptionNode, TypeKind,
    };
    use golem_common::model::Timestamp;
    use test_r::test;

    fn token(domain: &str, n: u8) -> ReportToken {
        ReportToken(format!("{domain}:{}", format!("{n:02x}").repeat(16)))
    }

    fn text(node: &ReportNode) -> String {
        render_report_node("", node).join("\n")
    }

    #[test]
    fn report_node_renderer_prints_only_what_the_node_holds() {
        let list = ReportNode::List(ListNode {
            length: None,
            token: Some(token("list", 1)),
            elements: None,
        });
        assert_eq!(text(&list), format!("list {}", token("list", 1)));
        let list = ReportNode::List(ListNode {
            length: Some(3),
            token: Some(token("list", 1)),
            elements: Some(vec![ReportNode::Number(NumberNode { value: 42 })]),
        });
        assert_eq!(
            text(&list),
            format!("list (length 3) {}\n  #0: 42", token("list", 1))
        );

        let bytes = ReportNode::Bytes(BytesNode {
            length: None,
            elements: None,
            token: Some(token("bytes", 2)),
        });
        assert!(!text(&bytes).contains("length"));
        let map = ReportNode::Map(MapNode {
            length: Some(1),
            token: Some(token("map", 3)),
            entries: Some(vec![MapEntryNode {
                key: ReportNode::Text(TextNode { value: "k".into() }),
                value: ReportNode::Flag(FlagNode { value: true }),
            }]),
        });
        assert_eq!(
            text(&map),
            format!(
                "map (length 1) {}\n  key #0: k\n  value #0: true",
                token("map", 3)
            )
        );

        let hidden_case = ReportNode::Case(CaseNode {
            case_kind: CaseKind::Variant,
            type_name: None,
            role: None,
            case: None,
            case_index: None,
            payload: None,
            tag_token: None,
            token: Some(token("variant", 4)),
        });
        assert_eq!(
            text(&hidden_case),
            format!("variant {}", token("variant", 4))
        );
        let union = ReportNode::Case(CaseNode {
            case_kind: CaseKind::Union,
            type_name: None,
            role: None,
            case: None,
            case_index: None,
            payload: Some(Box::new(ReportNode::Str(StrNode {
                token: Some(token("str", 5)),
                value: None,
            }))),
            tag_token: Some(token("str", 6)),
            token: None,
        });
        assert_eq!(
            text(&union),
            format!(
                "union tag {}\n  payload: {}",
                token("str", 6),
                token("str", 5)
            )
        );
        let kept_case = ReportNode::Case(CaseNode {
            case_kind: CaseKind::Enum,
            type_name: Some("Color".into()),
            role: None,
            case: Some("red".into()),
            case_index: Some(0),
            payload: None,
            tag_token: None,
            token: None,
        });
        assert_eq!(text(&kept_case), "enum Color red (case 0)");

        let scalar = |value| {
            ReportNode::Scalar(ScalarNode {
                scalar_kind: ScalarKind::Int,
                value,
                token: Some(token("int", 7)),
            })
        };
        assert_eq!(text(&scalar(None)), format!("int {}", token("int", 7)));
        assert_eq!(text(&scalar(Some(serde_json::json!(5)))), "int 5");

        let quantity = |mantissa, scale| {
            ReportNode::Quantity(QuantityNode {
                mantissa,
                scale,
                unit: None,
                unit_token: None,
                token: Some(token("quantity", 8)),
            })
        };
        assert_eq!(
            text(&quantity(None, None)),
            format!("quantity {}", token("quantity", 8))
        );
        assert_eq!(
            text(&quantity(Some(15), Some(1))),
            "quantity mantissa 15 scale 1"
        );

        let str_value = ReportNode::Str(StrNode {
            token: None,
            value: Some("boom".into()),
        });
        assert_eq!(text(&str_value), "\"boom\"");
        let agent_id = golem_common::model::AgentId::from_parts(0x2a, 9);
        let agent = ReportNode::Agent(ReportAgentRef {
            agent_id,
            agent_type: Some(golem_common::model::agent::AgentTypeName("Counter".into())),
        });
        assert_eq!(text(&agent), format!("agent Counter[{agent_id}]"));
        let untyped = ReportNode::Agent(ReportAgentRef {
            agent_id,
            agent_type: None,
        });
        assert_eq!(text(&untyped), format!("agent {agent_id}"));
        let redacted = ReportNode::Redacted(RedactedNode {
            reason: RedactionReason::QuotaToken,
        });
        assert_eq!(text(&redacted), "redacted (quotaToken)");
        let description = ReportNode::TypeDescription(TypeDescriptionNode {
            description: TypeDescription {
                kind: TypeKind::Record,
                type_name: Some("Point".into()),
                role: None,
                members: vec![crate::oplog_export::model::NamedTypeDescription {
                    name: "x".into(),
                    body: Some(TypeDescription {
                        kind: TypeKind::S32,
                        type_name: None,
                        role: None,
                        members: vec![],
                        elements: vec![],
                        names: vec![],
                        base_unit: None,
                        allowed_suffixes: vec![],
                        definitions: vec![],
                    }),
                }],
                elements: vec![],
                names: vec![],
                base_unit: None,
                allowed_suffixes: vec![],
                definitions: vec![],
            },
        });
        assert_eq!(text(&description), "type record Point { x: s32 }");
        let record = ReportNode::Record(RecordNode {
            type_name: None,
            role: Some(KnownRole::Multimodal),
            fields: vec![
                ReportField {
                    name: Some("name".into()),
                    value: ReportNode::Text(TextNode {
                        value: "B3-NAME".into(),
                    }),
                },
                ReportField {
                    name: None,
                    value: ReportNode::Tuple(TupleNode {
                        elements: vec![ReportNode::Timestamp(TimestampNode {
                            value: Timestamp::from(0),
                        })],
                    }),
                },
            ],
        });
        let record_text = text(&record);
        assert!(
            record_text.starts_with("record (multimodal)\n  name: B3-NAME\n  #1: tuple\n    #0: ")
        );
    }

    fn entry() -> ReportEntry {
        ReportEntry {
            index: 7,
            timestamp: Timestamp::from(0),
            kind: "Log".into(),
            attribution: None,
            body: None,
            omitted: None,
        }
    }

    #[test]
    fn omitted_entry_renders_kind_size_and_reason() {
        for (reason, reason_text) in [
            (OmittedReason::TooLarge, "tooLarge"),
            (OmittedReason::HydrationFailed, "hydrationFailed"),
        ] {
            let lines = entry_lines(&ReportEntry {
                omitted: Some(ReportOmission { reason, size: 4242 }),
                ..entry()
            })
            .join("\n");
            assert!(lines.contains("OMITTED ENTRY"), "{lines}");
            assert!(lines.contains("Log"), "{lines}");
            assert!(lines.contains("4242 bytes"), "{lines}");
            assert!(lines.contains(reason_text), "{lines}");
        }
    }

    fn coverage_agent() -> golem_common::model::AgentId {
        golem_common::model::AgentId(uuid::Uuid::from_u128(0xa9e17))
    }

    #[test]
    fn coverage_renders_every_list_with_discovered_and_notes() {
        let mut coverage = OplogExportCoverage::new(vec!["NOTE-TEXT".into()]);
        coverage.hydration_failures = CoverageList {
            shown: vec![OmittedEntryRef {
                agent_id: coverage_agent(),
                index: 11,
                kind: "Start".into(),
                size: 99,
                reason: OmittedReason::TooLarge,
            }],
            discovered: 7,
        };
        coverage.start_unknown = CoverageList {
            shown: vec![StartUnknownRef {
                agent_id: coverage_agent(),
                index: 12,
                start_index: 3,
            }],
            discovered: 7,
        };
        coverage.schema_less_rpc_values = CoverageList {
            shown: vec![SchemaLessRpcValueRef {
                agent_id: coverage_agent(),
                index: 13,
                path: "request.input".into(),
            }],
            discovered: 7,
        };
        coverage.host_type_mismatches = CoverageList {
            shown: vec![HostTypeMismatchRef {
                agent_id: coverage_agent(),
                index: 14,
                direction: HostPayloadDirection::Response,
            }],
            discovered: 7,
        };
        coverage.update_incomplete();
        let lines = coverage_lines(&coverage, &Labels(HashMap::new())).join("\n");
        for expected in [
            "omitted entries: 7 discovered",
            "#00011 Start (99 bytes, tooLarge)",
            "unknown Start: 7 discovered",
            "#00012 (Start #00003)",
            "schema-less RPC values: 7 discovered",
            "#00013 request.input",
            "host payloads with another type: 7 discovered",
            "#00014 response",
            "… 6 more",
            "note: NOTE-TEXT",
            "not in the report in full",
        ] {
            assert!(lines.contains(expected), "{expected} in {lines}");
        }
        let complete =
            coverage_lines(&OplogExportCoverage::new(vec![]), &Labels(HashMap::new())).join("\n");
        assert!(!complete.contains("not in the report in full"));
        assert!(complete.contains("omitted entries: 0 discovered"));
    }

    #[test]
    fn header_renders_the_root_reference_only() {
        let agent_id = golem_common::model::AgentId::from_parts(0x2a, 0xab);
        let root = ReportAgentRef {
            agent_id,
            agent_type: Some(golem_common::model::agent::AgentTypeName("Counter".into())),
        };
        let lines = header_lines(&OplogExportHeader {
            obfuscate: true,
            keep_scalars: false,
            keep_shape: true,
            keep_error_text: false,
            filtered: true,
            root: root.clone(),
            cli_version: "1.2.3".into(),
            generated_at: "2026-01-01T00:00:00Z".into(),
        })
        .join("\n");
        assert!(lines.contains(&format!("root:              Counter[{agent_id}]")));
        assert!(lines.contains("kept:              shape"));
        assert!(lines.contains("filtered:          yes"));
    }

    mod graph {
        use super::*;
        use crate::oplog_export::model::{
            COVERAGE_LIST_CAP, FollowRpcCoverage, LinksUnknownRef, NotExportedLink,
            NotExportedReason, NotPairedCall, NotPairedReason, ReportCallRef, ReportLinkKind,
            TruncatedAgent, TruncationReason,
        };
        use golem_common::model::agent::AgentTypeName;
        use test_r::test;

        const ROOT: u128 = 1;
        const RELAY: u128 = 2;
        const CHILD: u128 = 3;
        const MISSING: u128 = 4;
        const THIRD: u128 = 5;
        const VERDICTS: [&str; 4] = [
            "mismatch",
            "same revision",
            "different revision",
            "revision",
        ];

        fn id(n: u128) -> AgentId {
            AgentId::from_parts(0x2a, n)
        }

        fn agent_ref(n: u128) -> ReportAgentRef {
            let agent_type = match n {
                ROOT => Some("Root"),
                RELAY => Some("Relay"),
                THIRD => Some("Third"),
                _ => None,
            };
            ReportAgentRef {
                agent_id: id(n),
                agent_type: agent_type.map(|t| AgentTypeName(t.to_string())),
            }
        }

        fn label(n: u128) -> String {
            agent_ref(n).label()
        }

        fn document(n: u128, depth: u32) -> ReportAgentDocument {
            ReportAgentDocument {
                agent: agent_ref(n),
                depth,
                call: (depth > 0).then_some(ReportCallRef {
                    caller_agent_id: id(ROOT),
                    caller_index: 3,
                }),
            }
        }

        fn kind_entry(index: u64, kind: &str) -> ReportEntry {
            ReportEntry {
                index,
                kind: kind.into(),
                ..entry()
            }
        }

        fn end(index: u64, start_index: u64) -> ReportEntry {
            ReportEntry {
                body: Some(ReportNode::Record(RecordNode {
                    type_name: None,
                    role: None,
                    fields: vec![ReportField {
                        name: Some("startIndex".into()),
                        value: ReportNode::Number(NumberNode { value: start_index }),
                    }],
                })),
                ..kind_entry(index, "End")
            }
        }

        fn link(target: u128, oplog_index: u64, pairing: Option<Pairing>) -> ReportLink {
            ReportLink {
                target: id(target),
                oplog_index,
                kind: ReportLinkKind::RpcInvoke,
                not_exported: None,
                pairing,
            }
        }

        fn not_exported(target: u128, oplog_index: u64, reason: NotExportedReason) -> ReportLink {
            ReportLink {
                not_exported: Some(reason),
                ..link(
                    target,
                    oplog_index,
                    Some(Pairing::NotPaired {
                        reason: NotPairedReason::NotExported,
                    }),
                )
            }
        }

        fn paired(target: u128, oplog_index: u64, callee_index: u64) -> ReportLink {
            link(target, oplog_index, Some(Pairing::Paired { callee_index }))
        }

        fn text(collector: &OplogGraphCollector, coverage: &OplogExportCoverage) -> Vec<String> {
            collector
                .text_lines(coverage)
                .into_iter()
                .flat_map(|line| {
                    line.lines()
                        .map(|line| strip(line).to_string())
                        .collect::<Vec<_>>()
                })
                .collect()
        }

        /// The line without color codes.
        fn strip(line: &str) -> String {
            let mut out = String::new();
            let mut chars = line.chars();
            while let Some(c) = chars.next() {
                if c == '\u{1b}' {
                    for c in chars.by_ref() {
                        if c == 'm' {
                            break;
                        }
                    }
                } else {
                    out.push(c);
                }
            }
            out
        }

        /// The lines of the section of the agent with `label`, up to the next agent heading or
        /// the coverage.
        fn section(lines: &[String], label: &str) -> Vec<String> {
            let heading = format!("AGENT {label} (depth");
            let start = lines
                .iter()
                .position(|line| line.starts_with(&heading))
                .unwrap_or_else(|| panic!("{heading} in {lines:#?}"));
            lines[start + 1..]
                .iter()
                .take_while(|line| !line.starts_with("AGENT ") && *line != "COVERAGE")
                .cloned()
                .collect()
        }

        /// The lines of the entry at `index` in a section.
        fn entry_block(section: &[String], index: u64) -> Vec<String> {
            let head = format!("#{index:0>5}: ");
            let start = section
                .iter()
                .position(|line| *line == head)
                .unwrap_or_else(|| panic!("{head} in {section:#?}"));
            section[start + 1..]
                .iter()
                .take_while(|line| !line.starts_with('#'))
                .cloned()
                .collect()
        }

        fn count(lines: &[String], text: &str) -> usize {
            lines.iter().filter(|line| line.contains(text)).count()
        }

        #[test]
        fn multi_agent_text_renders_each_agent_and_its_links() {
            let mut collector = OplogGraphCollector::default();
            collector.agent(&document(ROOT, 0));
            collector.entry(&kind_entry(3, "Start")).unwrap();
            collector.entry(&end(4, 3)).unwrap();
            collector.link(&paired(RELAY, 3, 2)).unwrap();
            collector.agent(&document(RELAY, 1));
            collector
                .entry(&kind_entry(2, "AgentInvocationStarted"))
                .unwrap();
            collector.entry(&kind_entry(5, "Start")).unwrap();
            collector.entry(&end(6, 5)).unwrap();
            collector.link(&paired(CHILD, 5, 1)).unwrap();
            collector.agent(&document(CHILD, 2));
            collector
                .entry(&kind_entry(1, "AgentInvocationStarted"))
                .unwrap();
            collector.agent(&document(RELAY, 1));
            collector.agent(&document(ROOT, 0));
            collector.entry(&kind_entry(7, "Start")).unwrap();
            collector
                .link(&not_exported(MISSING, 7, NotExportedReason::Depth))
                .unwrap();
            let lines = text(&collector, &OplogExportCoverage::new(vec![]));

            let headings: Vec<&String> = lines
                .iter()
                .filter(|line| line.starts_with("AGENT "))
                .collect();
            assert_eq!(
                headings,
                vec![
                    &format!("AGENT {} (depth 0)", label(ROOT)),
                    &format!("AGENT {} (depth 1)", label(RELAY)),
                    &format!("AGENT {} (depth 2)", id(CHILD)),
                ]
            );
            assert_eq!(label(ROOT), format!("Root[{}]", id(ROOT)));

            let root = section(&lines, &label(ROOT));
            assert!(
                root.contains(&format!(
                    "{PAD}link #3 rpcInvoke → {}, paired → {} #2",
                    label(RELAY),
                    label(RELAY)
                )),
                "{root:#?}"
            );
            assert!(
                root.contains(&format!(
                    "{PAD}link #7 rpcInvoke → {}, not exported: depth, not paired: notExported",
                    id(MISSING)
                )),
                "{root:#?}"
            );
            // The root's entries before and after the call are in its one section.
            entry_block(&root, 3);
            entry_block(&root, 7);
            let relay = section(&lines, &label(RELAY));
            assert!(
                relay.contains(&format!(
                    "{PAD}link #5 rpcInvoke → {}, paired → {} #1",
                    id(CHILD),
                    id(CHILD)
                )),
                "{relay:#?}"
            );
            assert_eq!(count(&lines, "Root["), count(&lines, &label(ROOT)));
        }

        #[test]
        fn pairing_marks_caller_start_end_and_callee_entry() {
            let mut collector = OplogGraphCollector::default();
            collector.agent(&document(ROOT, 0));
            collector.entry(&kind_entry(3, "Start")).unwrap();
            collector.entry(&end(5, 3)).unwrap();
            collector.entry(&kind_entry(7, "Start")).unwrap();
            collector.entry(&end(9, 7)).unwrap();
            collector
                .entry(&ReportEntry {
                    kind: "Cancelled".into(),
                    ..end(10, 3)
                })
                .unwrap();
            collector.link(&paired(RELAY, 3, 2)).unwrap();
            collector
                .link(&link(
                    RELAY,
                    7,
                    Some(Pairing::NotPaired {
                        reason: NotPairedReason::NoMatch,
                    }),
                ))
                .unwrap();
            collector.agent(&document(RELAY, 1));
            collector
                .entry(&kind_entry(2, "AgentInvocationStarted"))
                .unwrap();
            collector.entry(&kind_entry(3, "Start")).unwrap();
            collector.agent(&document(ROOT, 0));
            collector.agent(&document(THIRD, 1));
            collector
                .entry(&kind_entry(2, "AgentInvocationStarted"))
                .unwrap();
            collector.entry(&kind_entry(3, "Start")).unwrap();
            collector.entry(&end(5, 3)).unwrap();
            let lines = text(&collector, &OplogExportCoverage::new(vec![]));

            let called_as = format!("{PAD}called as {} #2", label(RELAY));
            let called_by = format!("{PAD}called by {} #3", label(ROOT));
            let root = section(&lines, &label(ROOT));
            assert_eq!(entry_block(&root, 3).last(), Some(&called_as));
            assert_eq!(entry_block(&root, 5).last(), Some(&called_as));
            assert_eq!(count(&entry_block(&root, 7), "called"), 0);
            assert_eq!(count(&entry_block(&root, 9), "called"), 0);
            assert_eq!(count(&entry_block(&root, 10), "called"), 0);
            let relay = section(&lines, &label(RELAY));
            assert_eq!(entry_block(&relay, 2).last(), Some(&called_by));
            assert_eq!(count(&entry_block(&relay, 3), "called"), 0);
            assert_eq!(count(&section(&lines, &label(THIRD)), "called"), 0);
            assert_eq!(count(&lines, "called as"), 2);
            assert_eq!(count(&lines, "called by"), 1);
            for verdict in VERDICTS {
                assert_eq!(count(&lines, verdict), 0, "{verdict}");
            }
        }

        #[test]
        fn repeated_visits_print_each_entry_and_call_once() {
            let mut collector = OplogGraphCollector::default();
            collector.agent(&document(ROOT, 0));
            collector.entry(&kind_entry(3, "Start")).unwrap();
            collector.entry(&end(4, 3)).unwrap();
            collector.link(&paired(RELAY, 3, 2)).unwrap();
            collector.agent(&document(RELAY, 1));
            collector
                .entry(&kind_entry(2, "AgentInvocationStarted"))
                .unwrap();
            // The relay calls back to the root, which the walk reaches one level deeper, where
            // the root's call at #9 is at the depth bound.
            collector.agent(&document(ROOT, 2));
            collector.entry(&kind_entry(9, "Start")).unwrap();
            collector
                .link(&not_exported(CHILD, 9, NotExportedReason::Depth))
                .unwrap();
            collector.agent(&document(RELAY, 1));
            collector.agent(&document(ROOT, 0));
            collector.entry(&kind_entry(9, "Start")).unwrap();
            collector.link(&paired(CHILD, 9, 6)).unwrap();
            collector
                .link(&not_exported(CHILD, 9, NotExportedReason::Depth))
                .unwrap();
            collector.agent(&document(CHILD, 1));
            collector
                .entry(&kind_entry(6, "AgentInvocationStarted"))
                .unwrap();
            let lines = text(&collector, &OplogExportCoverage::new(vec![]));

            let root = section(&lines, &label(ROOT));
            assert_eq!(count(&root, "#00009: "), 1, "{root:#?}");
            assert_eq!(count(&root, "link #9 "), 1, "{root:#?}");
            assert!(root.contains(&format!(
                "{PAD}link #9 rpcInvoke → {}, paired → {} #6",
                id(CHILD),
                id(CHILD)
            )));
            assert_eq!(count(&lines, "not exported"), 0, "{lines:#?}");
            assert_eq!(count(&lines, "AGENT "), 3);
            assert_eq!(
                collector.agents()[0]
                    .entries
                    .keys()
                    .copied()
                    .collect::<Vec<_>>(),
                vec![3, 4, 9]
            );
        }

        #[test]
        fn link_reasons_render_without_verdict() {
            let not_exported_reasons = [
                (NotExportedReason::Depth, "depth"),
                (NotExportedReason::Unavailable, "unavailable"),
                (NotExportedReason::Limit, "limit"),
                (NotExportedReason::Replaced, "replaced"),
                (NotExportedReason::NotFollowed, "notFollowed"),
                (NotExportedReason::TooLarge, "tooLarge"),
                (NotExportedReason::ReadFailed, "readFailed"),
            ];
            let not_paired_reasons = [
                (NotPairedReason::NotExported, "notExported"),
                (NotPairedReason::Incomplete, "incomplete"),
                (NotPairedReason::NoMatch, "noMatch"),
            ];
            let mut collector = OplogGraphCollector::default();
            collector.agent(&document(ROOT, 0));
            let mut index = 1;
            for (reason, _) in not_exported_reasons {
                collector
                    .link(&not_exported(MISSING, index, reason))
                    .unwrap();
                index += 1;
            }
            for (reason, _) in not_paired_reasons {
                collector
                    .link(&link(RELAY, index, Some(Pairing::NotPaired { reason })))
                    .unwrap();
                index += 1;
            }
            let lines = text(&collector, &OplogExportCoverage::new(vec![]));
            let mut index = 1;
            for (_, reason) in not_exported_reasons {
                assert!(
                    lines
                        .iter()
                        .any(|line| line.contains(&format!("link #{index} "))
                            && line.contains(&format!("not exported: {reason},"))),
                    "{reason} in {lines:#?}"
                );
                index += 1;
            }
            for (_, reason) in not_paired_reasons {
                assert!(
                    lines
                        .iter()
                        .any(|line| line.contains(&format!("link #{index} "))
                            && line.ends_with(&format!("not paired: {reason}"))),
                    "{reason} in {lines:#?}"
                );
                index += 1;
            }
            for verdict in VERDICTS {
                assert_eq!(count(&lines, verdict), 0, "{verdict}");
            }
        }

        #[test]
        fn marks_beyond_the_coverage_cap() {
            let mut collector = OplogGraphCollector::default();
            let mut coverage = OplogExportCoverage::new(vec![]);
            let mut graph = GraphCoverage {
                follow_rpc: FollowRpcCoverage {
                    requested: 1,
                    reached: 1,
                },
                truncated_agents: CoverageList::default(),
                not_exported: CoverageList::default(),
                links_unknown: CoverageList::default(),
                not_paired: CoverageList::default(),
            };
            collector.agent(&document(ROOT, 0));
            let total = 2 * COVERAGE_LIST_CAP as u64 + 5;
            for index in 1..=total {
                let link = if index % 2 == 0 {
                    not_exported(MISSING, index, NotExportedReason::Limit)
                } else {
                    link(
                        RELAY,
                        index,
                        Some(Pairing::NotPaired {
                            reason: NotPairedReason::NoMatch,
                        }),
                    )
                };
                if let Some(reason) = link.not_exported {
                    graph.not_exported.push(NotExportedLink {
                        source_agent_id: id(ROOT),
                        oplog_index: index,
                        target: link.target,
                        kind: link.kind,
                        reason,
                    });
                }
                if let Some(Pairing::NotPaired { reason }) = link.pairing {
                    graph.not_paired.push(NotPairedCall {
                        caller_agent_id: id(ROOT),
                        caller_index: index,
                        reason,
                    });
                }
                collector.link(&link).unwrap();
            }
            assert!(
                graph
                    .not_paired
                    .shown
                    .iter()
                    .all(|c| c.caller_index < total)
            );
            assert!(
                graph
                    .not_exported
                    .shown
                    .iter()
                    .all(|c| c.oplog_index < total - 1)
            );
            coverage.graph = Some(Box::new(graph));
            let lines = text(&collector, &coverage);
            assert!(
                lines.contains(&format!(
                    "{PAD}link #{total} rpcInvoke → {}, not paired: noMatch",
                    id(RELAY)
                )),
                "{lines:#?}"
            );
            assert!(
                lines.contains(&format!(
                    "{PAD}link #{} rpcInvoke → {}, not exported: limit, not paired: notExported",
                    total - 1,
                    id(MISSING)
                )),
                "{lines:#?}"
            );
        }

        #[test]
        fn graph_coverage_renders_discovered_counts() {
            let mut collector = OplogGraphCollector::default();
            collector.agent(&document(ROOT, 0));
            collector.agent(&document(RELAY, 1));
            let mut coverage = OplogExportCoverage::new(vec![]);
            coverage.hydration_failures = CoverageList {
                shown: vec![OmittedEntryRef {
                    agent_id: id(RELAY),
                    index: 11,
                    kind: "Start".into(),
                    size: 99,
                    reason: OmittedReason::TooLarge,
                }],
                discovered: 3,
            };
            coverage.graph = Some(Box::new(GraphCoverage {
                follow_rpc: FollowRpcCoverage {
                    requested: 3,
                    reached: 2,
                },
                truncated_agents: CoverageList {
                    shown: vec![
                        TruncatedAgent {
                            agent_id: id(RELAY),
                            last_exported_index: Some(12),
                            reason: TruncationReason::Changed,
                        },
                        TruncatedAgent {
                            agent_id: id(CHILD),
                            last_exported_index: None,
                            reason: TruncationReason::Unavailable,
                        },
                    ],
                    discovered: 4,
                },
                not_exported: CoverageList {
                    shown: vec![NotExportedLink {
                        source_agent_id: id(ROOT),
                        oplog_index: 13,
                        target: id(MISSING),
                        kind: ReportLinkKind::RpcScheduled,
                        reason: NotExportedReason::Limit,
                    }],
                    discovered: 5,
                },
                links_unknown: CoverageList {
                    shown: vec![LinksUnknownRef {
                        agent_id: id(RELAY),
                        index: 14,
                        kind: "End".into(),
                    }],
                    discovered: 6,
                },
                not_paired: CoverageList {
                    shown: vec![NotPairedCall {
                        caller_agent_id: id(RELAY),
                        caller_index: 15,
                        reason: NotPairedReason::Incomplete,
                    }],
                    discovered: 7,
                },
            }));
            let lines = text(&collector, &coverage).join("\n");
            for expected in [
                "omitted entries: 3 discovered".to_string(),
                format!("  {} #00011 Start (99 bytes, tooLarge)", label(RELAY)),
                "followed RPC depth: 2 of 3".to_string(),
                "truncated agents: 4 discovered".to_string(),
                format!("  {} to #00012 (changed)", label(RELAY)),
                format!("  {} no entries (unavailable)", id(CHILD)),
                "… 2 more".to_string(),
                "links not exported: 5 discovered".to_string(),
                format!(
                    "  {} #00013 rpcScheduled {} (limit)",
                    label(ROOT),
                    id(MISSING)
                ),
                "entries with unknown links: 6 discovered".to_string(),
                format!("  {} #00014 End", label(RELAY)),
                "calls not paired: 7 discovered".to_string(),
                format!("  {} #00015 (incomplete)", label(RELAY)),
                "… 6 more".to_string(),
            ] {
                assert!(lines.contains(&expected), "{expected} in {lines}");
            }
        }
    }
}

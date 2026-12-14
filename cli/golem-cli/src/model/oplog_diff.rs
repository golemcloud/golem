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

use crate::log::logln;
use crate::model::cli_output::StructuredOutput;
use crate::model::text_format::*;
use crate::oplog_diff::{DiffAlignment, DiffEntry, DiffPage, DiffPair};
use serde::Serialize;

/// One page of a diff, as `agent diff` and `invocation diff` print it.
#[derive(Debug, Clone, Serialize)]
pub struct DiffPageView {
    /// How the diff aligns the operands: what `common` and `position` count.
    pub alignment: DiffAlignment,
    pub common: u64,
    pub pairs: Vec<DiffPair>,
    /// The cursor of the next page, when an operand has items after this page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

impl From<DiffPage> for DiffPageView {
    fn from(page: DiffPage) -> Self {
        Self {
            alignment: page.alignment,
            common: page.common,
            pairs: page.pairs,
            cursor: page.cursor.map(|cursor| cursor.to_string()),
        }
    }
}

impl TextOutput for DiffPageView {
    fn log(&self) {
        let unit = match self.alignment {
            DiffAlignment::Entry => "entries",
            DiffAlignment::Call => "items",
        };
        logln(format!(
            "Common part: {} {unit}",
            format_message_highlight(&self.common)
        ));
        if !self.pairs.is_empty() {
            let mut table = new_table_full_condensed(vec![
                Column::new("Position").fixed(),
                Column::new("A"),
                Column::new("B"),
                Column::new("Differs in").fixed(),
            ]);
            for pair in &self.pairs {
                table.add_row(vec![
                    pair.position.to_string(),
                    describe(pair.a.as_ref()),
                    describe(pair.b.as_ref()),
                    differences(pair),
                ]);
            }
            log_table(table);
        }
        if let Some(cursor) = &self.cursor {
            logln("");
            logln(format!(
                "Next page: --align {} --cursor {}",
                self.alignment,
                format_message_highlight(cursor)
            ));
        }
    }
}

/// The oplog indexes, the kind and the host function of an item: the index of a call is the
/// index of its `Start`, followed by the index of the entry that ends it.
fn describe(entry: Option<&DiffEntry>) -> String {
    let Some(entry) = entry else {
        return "-".to_string();
    };
    let index = match entry.end_index {
        Some(end) => format!("{}-{end}", entry.oplog_index),
        None => entry.oplog_index.to_string(),
    };
    match &entry.function {
        Some(function) => format!("{index} {} {function}", entry.kind),
        None => format!("{index} {}", entry.kind),
    }
}

/// What the items of a pair differ in: the compared parts that differ, or the operand that has
/// no item at the position.
fn differences(pair: &DiffPair) -> String {
    match (&pair.a, &pair.b) {
        (Some(a), Some(b)) => {
            let differ = [
                ("kind", a.kind != b.kind),
                ("function", a.function != b.function),
                ("request", a.request != b.request),
                ("result", a.result != b.result),
                ("request body", a.request_body != b.request_body),
                ("call", a.start_offset != b.start_offset),
            ];
            differ
                .iter()
                .filter(|(_, differs)| *differs)
                .map(|(part, _)| *part)
                .collect::<Vec<_>>()
                .join(", ")
        }
        (Some(_), None) => "only a".to_string(),
        (None, Some(_)) => "only b".to_string(),
        (None, None) => String::new(),
    }
}

/// One page of the diff of two agents.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct AgentDiffView(pub DiffPageView);

impl StructuredOutput for AgentDiffView {
    const KIND: &'static str = "agent.diff";
}

impl TextOutput for AgentDiffView {
    fn log(&self) {
        self.0.log()
    }
}

/// One page of the diff of two invocations.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct InvocationDiffView(pub DiffPageView);

impl StructuredOutput for InvocationDiffView {
    const KIND: &'static str = "invocation.diff";
}

impl TextOutput for InvocationDiffView {
    fn log(&self) {
        self.0.log()
    }
}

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
use crate::oplog_diff::{DiffEntry, DiffPage, DiffPair};
use serde::Serialize;

/// One page of a diff, as `agent diff` and `invocation diff` print it.
#[derive(Debug, Clone, Serialize)]
pub struct DiffPageView {
    pub common: u64,
    pub pairs: Vec<DiffPair>,
    /// The cursor of the next page, when an operand has entries after this page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

impl From<DiffPage> for DiffPageView {
    fn from(page: DiffPage) -> Self {
        Self {
            common: page.common,
            pairs: page.pairs,
            cursor: page.cursor.map(|cursor| cursor.to_string()),
        }
    }
}

impl TextOutput for DiffPageView {
    fn log(&self) {
        logln(format!(
            "Common part: {} entries",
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
                "Next page: --cursor {}",
                format_message_highlight(cursor)
            ));
        }
    }
}

/// The oplog index, the kind and the host function of an entry.
fn describe(entry: Option<&DiffEntry>) -> String {
    match entry {
        None => "-".to_string(),
        Some(entry) => match &entry.function {
            Some(function) => format!("{} {} {function}", entry.oplog_index, entry.kind),
            None => format!("{} {}", entry.oplog_index, entry.kind),
        },
    }
}

/// What the entries of a pair differ in: the compared parts that differ, or the operand that has
/// no entry at the position.
fn differences(pair: &DiffPair) -> String {
    match (&pair.a, &pair.b) {
        (Some(a), Some(b)) => {
            let differ = [
                ("kind", a.kind != b.kind),
                ("function", a.function != b.function),
                ("request", a.request != b.request),
                ("result", a.result != b.result),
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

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
use crate::timeline::{TimelineEntry, TimelineEvent, TimelinePage};
use golem_common::model::caller::PublicCaller;
use serde::Serialize;

/// One page of a timeline, as `agent timeline` and `invocation timeline` print it.
#[derive(Debug, Clone, Serialize)]
pub struct TimelinePageView {
    pub entries: Vec<TimelineEntry>,
    /// The cursor of the next page, when the oplog has entries after this page or the page is
    /// incomplete.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// The scan budget of the page ended before the page found the invocation of each of its
    /// entries. The cursor continues from the first entry that the page did not show.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub incomplete: bool,
}

impl From<TimelinePage> for TimelinePageView {
    fn from(page: TimelinePage) -> Self {
        Self {
            entries: page.entries,
            cursor: page.cursor.map(|cursor| cursor.to_string()),
            incomplete: page.incomplete,
        }
    }
}

impl TextOutput for TimelinePageView {
    fn log(&self) {
        let mut table = new_table_full_condensed(vec![
            Column::new("Index").fixed(),
            Column::new("Time").fixed(),
            Column::new("Invocation").fixed(),
            Column::new("Event"),
        ]);
        for entry in &self.entries {
            table.add_row(vec![
                entry.oplog_index.to_string(),
                entry.timestamp.to_string(),
                // The agent is the command's target; its ID is the prefix of the invocation ID.
                entry
                    .invocation_id
                    .as_deref()
                    .and_then(|id| id.rsplit_once('.'))
                    .map(|(_, uuid)| uuid.to_string())
                    .unwrap_or_default(),
                describe(&entry.event),
            ]);
        }
        log_table(table);
        if self.incomplete {
            logln("");
            logln(
                "The scan budget ended before the page found the invocation of each entry; \
                 the next page continues from the first entry that this page did not show.",
            );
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

fn describe(event: &TimelineEvent) -> String {
    match event {
        TimelineEvent::Invocation {
            phase,
            operation,
            caller,
            error,
        } => {
            let mut text = serde_json::to_value(phase)
                .ok()
                .and_then(|phase| phase.as_str().map(str::to_string))
                .unwrap_or_default();
            if let Some(operation) = operation {
                text.push_str(&format!(" {operation}"));
            }
            if let Some(caller) = caller {
                text.push_str(&format!(" by {}", principals(caller)));
            }
            if let Some(error) = error {
                text.push_str(&format!(": {error}"));
            }
            text
        }
        TimelineEvent::Wait { function, denial } => denied(format!("wait {function}"), denial),
        TimelineEvent::Call { function, denial } => denied(format!("call {function}"), denial),
        TimelineEvent::RejectedCall { function, denial } => {
            denied(format!("rejected call {function}"), denial)
        }
        TimelineEvent::Control { action, actor } => {
            format!("control {action} by {}", principals(actor))
        }
        TimelineEvent::Error { error } => format!("error: {error}"),
    }
}

/// `text`, with the reason why the host denied the call when it did.
fn denied(text: String, denial: &Option<String>) -> String {
    match denial {
        Some(denial) => format!("{text}, denied: {denial}"),
        None => text,
    }
}

/// The principal that made the call, and the principal that started the chain when it is
/// another one.
fn principals(caller: &PublicCaller) -> String {
    if caller.immediate == caller.original {
        caller.immediate.to_string()
    } else {
        format!("{} on behalf of {}", caller.immediate, caller.original)
    }
}

/// One page of the timeline of an agent.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct AgentTimelineView(pub TimelinePageView);

impl StructuredOutput for AgentTimelineView {
    const KIND: &'static str = "agent.timeline";
}

impl TextOutput for AgentTimelineView {
    fn log(&self) {
        self.0.log()
    }
}

/// One page of the timeline of an invocation.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct InvocationTimelineView(pub TimelinePageView);

impl StructuredOutput for InvocationTimelineView {
    const KIND: &'static str = "invocation.timeline";
}

impl TextOutput for InvocationTimelineView {
    fn log(&self) {
        self.0.log()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::InvocationPhase;
    use golem_common::model::account::AccountId;
    use golem_common::model::caller::{
        AccountAuthentication, Pair, PublicAccountPrincipal, PublicPrincipal,
    };
    use pretty_assertions::assert_eq;
    use test_r::test;
    use uuid::Uuid;

    fn account(n: u128) -> PublicPrincipal {
        PublicPrincipal::Account(PublicAccountPrincipal {
            pair: Pair::new("https://golem.example", format!("account:{n}")),
            account_id: AccountId(Uuid::from_u128(n)),
            authentication: AccountAuthentication::ApiToken,
        })
    }

    fn caller(original: u128, immediate: u128) -> PublicCaller {
        PublicCaller {
            original: account(original),
            immediate: account(immediate),
            tokens: vec![],
        }
    }

    /// The text names the principal that made the call, and the principal that started the
    /// chain only when it is another one.
    #[test]
    fn the_text_names_the_acting_principal_and_on_whose_behalf_it_acted() {
        let relayed = TimelineEvent::Control {
            action: "simulate-crash".to_string(),
            actor: caller(1, 2),
        };
        let direct = TimelineEvent::Invocation {
            phase: InvocationPhase::Started,
            operation: Some("run".to_string()),
            caller: Some(caller(3, 3)),
            error: None,
        };

        assert_eq!(
            describe(&relayed),
            format!(
                "control simulate-crash by {} on behalf of {}",
                account(2),
                account(1)
            )
        );
        assert_eq!(describe(&direct), format!("started run by {}", account(3)));
    }
}

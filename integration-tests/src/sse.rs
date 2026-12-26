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

//! A client that reads a `text/event-stream` response one event at a time.

use anyhow::Context;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub name: Option<String>,
    pub id: Option<String>,
    /// The `data` lines joined with a line feed; `None` for an event without data.
    pub data: Option<String>,
}

impl SseEvent {
    pub fn json(&self) -> anyhow::Result<serde_json::Value> {
        let data = self.data.as_deref().context("the event has no data")?;
        Ok(serde_json::from_str(data)?)
    }

    /// `None` for a block that only has comments.
    fn parse(block: &str) -> Option<Self> {
        let (mut name, mut id, mut data) = (None, None, Vec::new());
        for line in block.lines() {
            match line.split_once(": ").unwrap_or((line, "")) {
                ("event", value) => name = Some(value.to_string()),
                ("id", value) => id = Some(value.to_string()),
                ("data", value) => data.push(value),
                _ => {}
            }
        }
        (name.is_some() || id.is_some() || !data.is_empty()).then(|| Self {
            name,
            id,
            data: (!data.is_empty()).then(|| data.join("\n")),
        })
    }
}

pub struct SseReader {
    response: reqwest::Response,
    pending: Vec<u8>,
}

impl SseReader {
    pub fn new(response: reqwest::Response) -> Self {
        Self {
            response,
            pending: Vec::new(),
        }
    }

    /// The next event; `None` once the response ended.
    pub async fn next(&mut self) -> anyhow::Result<Option<SseEvent>> {
        loop {
            while let Some(end) = self.pending.windows(2).position(|bytes| bytes == b"\n\n") {
                let block = String::from_utf8(self.pending.drain(..end + 2).collect())?;
                if let Some(event) = SseEvent::parse(&block) {
                    return Ok(Some(event));
                }
            }
            match self.response.chunk().await? {
                Some(chunk) => self.pending.extend_from_slice(&chunk),
                None => {
                    anyhow::ensure!(
                        self.pending.is_empty(),
                        "the response ended inside an event"
                    );
                    return Ok(None);
                }
            }
        }
    }

    /// Every remaining event.
    pub async fn rest(mut self) -> anyhow::Result<Vec<SseEvent>> {
        let mut events = Vec::new();
        while let Some(event) = self.next().await? {
            events.push(event);
        }
        Ok(events)
    }
}

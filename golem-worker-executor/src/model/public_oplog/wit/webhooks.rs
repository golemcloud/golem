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
use golem_common::base_model::webhook::{
    PendingInvocationRemovalReason, WebhookHeader, WebhookKind, WebhookOptions, WebhookRequest,
};

impl From<WebhookKind> for oplog::WebhookKind {
    fn from(value: WebhookKind) -> Self {
        match value {
            WebhookKind::OneShot => Self::OneShot,
            WebhookKind::Multishot => Self::Multishot,
        }
    }
}

impl From<oplog::WebhookKind> for WebhookKind {
    fn from(value: oplog::WebhookKind) -> Self {
        match value {
            oplog::WebhookKind::OneShot => Self::OneShot,
            oplog::WebhookKind::Multishot => Self::Multishot,
        }
    }
}

impl From<WebhookOptions> for oplog::WebhookOptions {
    fn from(value: WebhookOptions) -> Self {
        Self {
            methods: value.methods,
            max_body_bytes: value.max_body_bytes,
            buffered_count: value.buffered_count,
        }
    }
}

impl From<oplog::WebhookOptions> for WebhookOptions {
    fn from(value: oplog::WebhookOptions) -> Self {
        Self {
            methods: value.methods,
            max_body_bytes: value.max_body_bytes,
            buffered_count: value.buffered_count,
        }
    }
}

impl From<PendingInvocationRemovalReason> for oplog::PendingInvocationRemovalReason {
    fn from(value: PendingInvocationRemovalReason) -> Self {
        match value {
            PendingInvocationRemovalReason::Age => Self::Age,
            PendingInvocationRemovalReason::Failed => Self::Failed,
        }
    }
}

impl From<oplog::PendingInvocationRemovalReason> for PendingInvocationRemovalReason {
    fn from(value: oplog::PendingInvocationRemovalReason) -> Self {
        match value {
            oplog::PendingInvocationRemovalReason::Age => Self::Age,
            oplog::PendingInvocationRemovalReason::Failed => Self::Failed,
        }
    }
}

impl From<WebhookRequest> for oplog::WebhookRequest {
    fn from(value: WebhookRequest) -> Self {
        Self {
            method: value.method,
            headers: value
                .headers
                .into_iter()
                .map(|WebhookHeader { name, value }| oplog::WebhookHeader { name, value })
                .collect(),
            body: value.body,
        }
    }
}

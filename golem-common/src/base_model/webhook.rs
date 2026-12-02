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

//! The webhooks and promises of an owner, as its oplog records them. A webhook or a promise is
//! named in its owner's oplog by a number that the owner allocates. Webhooks and promises share
//! one sequence of numbers.

use crate::{declare_enums, declare_structs};

declare_enums! {
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    pub enum WebhookKind {
        /// Accepts one request.
        OneShot,
        /// Accepts requests until it is closed.
        Multishot,
    }

    /// Why Golem removed a webhook delivery that had not buffered its request.
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    pub enum PendingInvocationRemovalReason {
        /// The request was queued for longer than the queued age bound of its webhook.
        Age,
        /// The reruns of the delivery exhausted the owner's retry policy.
        Failed,
    }
}

declare_structs! {
    /// The options a webhook was created with.
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[cfg_attr(feature = "full", desert(evolution()))]
    pub struct WebhookOptions {
        /// The HTTP methods the webhook accepts.
        pub methods: Vec<String>,
        /// The largest body that the webhook's buffer holds.
        pub max_body_bytes: u64,
        /// The number of requests that the webhook's buffer holds.
        pub buffered_count: u64,
    }

    /// A header of a webhook request. A name can repeat; the value keeps the bytes the sender
    /// sent.
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[cfg_attr(feature = "full", desert(evolution()))]
    pub struct WebhookHeader {
        pub name: String,
        pub value: Vec<u8>,
    }

    /// An accepted request to a webhook: the method, the headers in the order the sender sent
    /// them, and the exact body bytes.
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[cfg_attr(feature = "full", desert(evolution()))]
    pub struct WebhookRequest {
        pub method: String,
        pub headers: Vec<WebhookHeader>,
        pub body: Vec<u8>,
    }
}

impl WebhookRequest {
    /// The bytes of the request that count against the queued bytes of its webhook: the method,
    /// every header name and value, and the body.
    pub fn size_bytes(&self) -> u64 {
        let headers: usize = self
            .headers
            .iter()
            .map(|header| header.name.len() + header.value.len())
            .sum();
        (self.method.len() + headers + self.body.len()) as u64
    }
}

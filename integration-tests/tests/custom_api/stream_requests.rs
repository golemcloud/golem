// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::http_test_context::HttpTestContext;
use reqwest::header::{CONTENT_TYPE, HeaderMap};
use reqwest::{RequestBuilder, Response};
use serde_json::Value;

pub(crate) fn header(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .unwrap_or_else(|| panic!("missing {name} header"))
        .to_str()
        .unwrap()
        .to_string()
}

/// A `PUT` that creates the stream `fork` as a fork of `source`.
pub(crate) struct ForkRequest {
    request: RequestBuilder,
}

pub(crate) fn fork_request(agent: &HttpTestContext, fork: &str, source: &str) -> ForkRequest {
    ForkRequest {
        request: agent.put(fork).header("stream-forked-from", source),
    }
}

impl ForkRequest {
    pub(crate) fn offset(self, offset: &str) -> Self {
        self.header("stream-fork-offset", offset)
    }

    pub(crate) fn sub_offset(self, sub_offset: &str) -> Self {
        self.header("stream-fork-sub-offset", sub_offset)
    }

    pub(crate) fn closed(self) -> Self {
        self.header("stream-closed", "true")
    }

    pub(crate) fn content_type(self, content_type: &str) -> Self {
        self.header(CONTENT_TYPE.as_str(), content_type)
    }

    pub(crate) fn json(self, value: &Value) -> Self {
        Self {
            request: self.request.json(value),
        }
    }

    pub(crate) async fn send(self) -> anyhow::Result<Response> {
        Ok(self.request.send().await?)
    }

    fn header(self, name: &str, value: &str) -> Self {
        Self {
            request: self.request.header(name, value),
        }
    }
}

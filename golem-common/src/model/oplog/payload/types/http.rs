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

use std::fmt::{Display, Formatter};

use super::SerializableHttpMethod;
impl TryFrom<&SerializableHttpMethod> for ::http::Method {
    type Error = anyhow::Error;

    fn try_from(value: &SerializableHttpMethod) -> Result<Self, Self::Error> {
        match value {
            SerializableHttpMethod::Get => Ok(::http::Method::GET),
            SerializableHttpMethod::Post => Ok(::http::Method::POST),
            SerializableHttpMethod::Put => Ok(::http::Method::PUT),
            SerializableHttpMethod::Delete => Ok(::http::Method::DELETE),
            SerializableHttpMethod::Head => Ok(::http::Method::HEAD),
            SerializableHttpMethod::Connect => Ok(::http::Method::CONNECT),
            SerializableHttpMethod::Options => Ok(::http::Method::OPTIONS),
            SerializableHttpMethod::Trace => Ok(::http::Method::TRACE),
            SerializableHttpMethod::Patch => Ok(::http::Method::PATCH),
            SerializableHttpMethod::Other(m) => ::http::Method::from_bytes(m.as_bytes())
                .map_err(|e| anyhow::anyhow!("invalid HTTP method '{m}': {e}")),
        }
    }
}

impl Display for SerializableHttpMethod {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            SerializableHttpMethod::Get => write!(f, "GET"),
            SerializableHttpMethod::Post => write!(f, "POST"),
            SerializableHttpMethod::Put => write!(f, "PUT"),
            SerializableHttpMethod::Delete => write!(f, "DELETE"),
            SerializableHttpMethod::Head => write!(f, "HEAD"),
            SerializableHttpMethod::Connect => write!(f, "CONNECT"),
            SerializableHttpMethod::Options => write!(f, "OPTIONS"),
            SerializableHttpMethod::Trace => write!(f, "TRACE"),
            SerializableHttpMethod::Patch => write!(f, "PATCH"),
            SerializableHttpMethod::Other(method) => write!(f, "{method}"),
        }
    }
}

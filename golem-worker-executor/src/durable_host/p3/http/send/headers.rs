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

/// Reconstructs the outgoing URI from the recorded request head.
pub(in crate::durable_host::p3::http) fn outgoing_http_request_uri(
    request: &SerializableP3HttpClientSend,
) -> String {
    request_uri(request, request.authority.as_deref().unwrap_or(""))
}

/// Projects the original URI for telemetry and retry policies without exposing user info.
/// Strip through the last '@' even for an invalid authority; validation belongs to the send.
pub(in crate::durable_host::p3::http) fn outgoing_http_observation_uri(
    request: &SerializableP3HttpClientSend,
) -> String {
    let authority = request.authority.as_deref().unwrap_or("");
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    request_uri(request, authority)
}

fn request_uri(request: &SerializableP3HttpClientSend, authority: &str) -> String {
    let scheme = match request
        .scheme
        .as_ref()
        .unwrap_or(&SerializableP3HttpScheme::Https)
    {
        SerializableP3HttpScheme::Http => "http",
        SerializableP3HttpScheme::Https | SerializableP3HttpScheme::Other(_) => "https",
    };
    format!(
        "{}://{}{}",
        scheme,
        authority,
        request.path_with_query.as_deref().unwrap_or("")
    )
}

/// Span attributes for the `outgoing-http-request` invocation-context span.
pub(in crate::durable_host::p3::http) fn outgoing_http_request_span_attributes(
    request: &SerializableP3HttpClientSend,
) -> Vec<(String, AttributeValue)> {
    let uri = outgoing_http_observation_uri(request);
    vec![
        (
            "name".to_string(),
            AttributeValue::String("outgoing-http-request".to_string()),
        ),
        ("request.uri".to_string(), AttributeValue::String(uri)),
        (
            "request.method".to_string(),
            AttributeValue::String(request.method.to_string()),
        ),
    ]
}

/// Applies the injected headers to the actual request resource (replacing any
/// existing values for the same names) so the network request carries them.
/// The guest constructed the request with immutable headers, so they are
/// briefly remarked mutable during injection.
pub(in crate::durable_host::p3::http) fn apply_headers_to_request_resource(
    view: wasmtime_wasi_http::WasiHttpCtxView<'_>,
    req: &Resource<Request>,
    headers: &[(String, String)],
) -> Result<(), WorkerExecutorError> {
    if headers.is_empty() {
        return Ok(());
    }
    let field_size_limit = view.ctx.field_size_limit;
    let request = view
        .table
        .get_mut(&Resource::<wasmtime_wasi_http::p3::Request>::new_borrow(
            req.rep(),
        ))
        .map_err(|err| {
            WorkerExecutorError::runtime(format!(
                "failed to get outgoing p3 HTTP request from table: {err}"
            ))
        })?;
    apply_managed_http_headers(&mut request.headers, view.hooks, field_size_limit, headers)
        .map_err(WorkerExecutorError::runtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::PredicateValue;
    use test_r::test;

    #[test]
    fn observation_uri_omits_all_user_info_without_changing_the_recorded_head() {
        for (authority, expected) in [
            (
                Some("literal:password@Example.COM:8443"),
                "Example.COM:8443",
            ),
            (Some("u%zz:pw%2@host:81"), "host:81"),
            (Some("user:pw@other@host:82"), "host:82"),
            (Some("user:pw@[2001:db8::1]:8080"), "[2001:db8::1]:8080"),
            (Some("user%40name:p%40w@host:83"), "host:83"),
            (Some("host:84"), "host:84"),
            (None, ""),
        ] {
            let head = SerializableP3HttpClientSend {
                method: SerializableHttpMethod::Get,
                scheme: Some(SerializableP3HttpScheme::Http),
                authority: authority.map(str::to_string),
                path_with_query: Some("/p%2Fkeep@path?q=u@v&n=2".into()),
                headers: Default::default(),
                options: None,
                substitutions: Vec::new(),
            };
            let expected = format!("http://{expected}/p%2Fkeep@path?q=u@v&n=2");
            let uri = outgoing_http_observation_uri(&head);
            assert_eq!(uri, expected);
            let attributes = outgoing_http_request_span_attributes(&head);
            assert!(attributes.contains(&(
                "request.uri".into(),
                AttributeValue::String(expected.clone())
            )));
            for properties in [
                RetryContext::http("GET", &uri),
                RetryContext::http_with_response("GET", &uri, Some(503), "http-status"),
            ] {
                assert_eq!(
                    properties.get("noun-uri"),
                    Some(&PredicateValue::Text(expected.clone()))
                );
            }
            assert_eq!(head.authority.as_deref(), authority);
            assert_eq!(
                outgoing_http_request_uri(&head),
                format!("http://{}/p%2Fkeep@path?q=u@v&n=2", authority.unwrap_or(""))
            );
        }
    }
}

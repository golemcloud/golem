// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::super::error::RequestHandlerError;
use super::super::route_resolver::ResolvedRouteEntry;
use super::super::{RichRequest, RouteExecutionResult};
use super::encoding::offset_text;
use super::session::{arguments_come_from_url, content_type_mismatch, declared_slot};
use super::{
    DurableStreamsHandler, MAX_ITEMS, body_response, has_header, rejection_response, response,
    route_method, route_stream_load_key,
};
use crate::service::worker::RoutedTarget;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    AppendToStreamSlotRequest, ExternalStreamProducer, StreamSessionExpiryPolicy,
    TypedStreamSlotItems, append_to_stream_slot_request::Payload,
    append_to_stream_slot_response::Result as Outcome,
};
use golem_common::schema::{SchemaGraph, SchemaType};
use golem_schema::proto::golem::schema::SchemaValue as ProtoSchemaValue;
use golem_schema::schema::render::from_untrusted_json_value;
use golem_service_base::custom_api::{CallAgentBehaviour, DurableStreamSlot};
use golem_service_base::model::auth::AuthCtx;
use http::{HeaderName, HeaderValue, StatusCode};
use prost::Message;
use tokio::io::AsyncReadExt;

const MAX_PRODUCER_NUMBER: u64 = (1 << 53) - 1;

impl DurableStreamsHandler {
    pub(super) async fn append(
        &self,
        request: &mut RichRequest,
        route: &ResolvedRouteEntry,
        behaviour: &CallAgentBehaviour,
        target: &RoutedTarget,
        session: &str,
        slot: &str,
        allow_create: bool,
        allow: &str,
        expiry_policy: Option<StreamSessionExpiryPolicy>,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        let agent_id = &target.agent_id;
        let Some(declared_slot) = declared_slot(behaviour, slot)? else {
            return Ok(response(StatusCode::NOT_FOUND));
        };
        let route_key = route_stream_load_key(
            route.route.environment_id,
            route.route.deployment_revision,
            super::route_family_id(route),
            agent_id,
            session,
            slot,
        );
        let route_limit = behaviour
            .durable_streams
            .as_ref()
            .and_then(|policy| policy.load.as_ref())
            .and_then(|load| load.max_append_requests_per_second_per_stream);
        if let Err(rejection) = self.limiter.check_append(&route_key, route_limit) {
            return Ok(rejection_response(rejection));
        }
        let mut metadata = self
            .read_slot(route, agent_id, session, slot, Vec::new(), 0, 0)
            .await?;
        if metadata.is_none() && !(allow_create && declared_slot.writable()) {
            return Ok(response(StatusCode::NOT_FOUND));
        }
        if let Some(metadata) = &metadata
            && let Some(denied) = self
                .decide_append(request, route, behaviour, agent_id, metadata)
                .await?
        {
            return Ok(denied);
        }
        let authorized_target = metadata.as_ref().map(|metadata| {
            (
                metadata.agent_fingerprint,
                metadata.invocation_key,
                metadata.stream_id,
            )
        });
        if metadata.as_ref().is_some_and(|m| m.tombstoned) {
            return Ok(response(StatusCode::GONE));
        }
        // Only a creating request sets the session's expiry policy.
        if metadata.is_some() && expiry_policy.is_some() {
            return Ok(response(StatusCode::BAD_REQUEST));
        }
        let stream_sequence = match stream_sequence_header(request.headers()) {
            Ok(sequence) => sequence,
            Err(message) => {
                return Ok(problem(
                    StatusCode::BAD_REQUEST,
                    "$headers.stream-seq",
                    message,
                ));
            }
        };
        // A missing session must not be created by an invalid append. Existing sessions keep
        // their readiness and read-only response precedence.
        let prepared = if metadata.is_none() {
            match self
                .prepare_append(request, declared_slot, None, allow)
                .await?
            {
                Ok(prepared) => Some(prepared),
                Err(response) => return Ok(response),
            }
        } else {
            None
        };
        let mut starting_input = false;
        let mut invocation_key = metadata
            .as_ref()
            .and_then(|metadata| metadata.invocation_key);
        let mut expected_fingerprint = metadata
            .as_ref()
            .and_then(|metadata| metadata.agent_fingerprint);
        let _waiting = if metadata.as_ref().is_none_or(|metadata| metadata.queued) {
            let permit = match self.limiter.try_acquire_reader(&route_key, None) {
                Ok(permit) => permit,
                Err(rejection) => return Ok(rejection_response(rejection)),
            };
            if metadata.is_none() {
                let mut existing = self
                    .read_slot(route, agent_id, session, "", Vec::new(), 0, 0)
                    .await?;
                let sets_expiry = expiry_policy.is_some();
                if existing.is_none() {
                    // Items that the deployed route refuses must not create a session. An append to
                    // an existing session is checked only against that session's schema, below.
                    if let Some((_, _, body)) = &prepared
                        && let Err((path, detail)) =
                            body.encode(&input_element_schema(behaviour, declared_slot)?)
                    {
                        return Ok(problem(StatusCode::BAD_REQUEST, &path, &detail));
                    }
                    if !arguments_come_from_url(behaviour) {
                        let path = request
                            .underlying
                            .uri()
                            .path()
                            .rsplit_once("/streams/")
                            .map(|(session_path, _)| session_path)
                            .unwrap_or_default();
                        let path = super::resource_url(request, route, behaviour, path)?;
                        return Ok(problem(
                            StatusCode::NOT_FOUND,
                            "$",
                            &format!(
                                "Create the session with PUT {path} and its non-stream arguments first"
                            ),
                        ));
                    }
                    let (created, fingerprint) = match self
                        .create(request, route, behaviour, target, session, expiry_policy)
                        .await
                    {
                        Ok(Ok(created)) => created,
                        Ok(Err(denied)) => return Ok(denied),
                        Err(RequestHandlerError::ParameterParsingFailed { error, .. })
                            if matches!(*error, RequestHandlerError::MissingValue { .. }) =>
                        {
                            return Ok(response(StatusCode::NOT_FOUND));
                        }
                        Err(error) => return Err(error),
                    };
                    expected_fingerprint = fingerprint;
                    starting_input = !created.replayed;
                    invocation_key = created.invocation_key;
                    if created.replayed {
                        existing = self
                            .read_slot(route, agent_id, session, "", Vec::new(), 0, 0)
                            .await?;
                        if existing.is_none() {
                            request.accepted_invocation = None;
                            return Ok(response(StatusCode::NOT_FOUND));
                        }
                    }
                }
                if let Some(existing) = existing {
                    if invocation_key.is_some() && existing.invocation_key != invocation_key
                        || expected_fingerprint.is_some_and(|fingerprint| {
                            existing.agent_fingerprint != Some(fingerprint)
                        })
                    {
                        request.accepted_invocation = None;
                        return Ok(response(StatusCode::NOT_FOUND));
                    }
                    // A session found after the slot lookup belongs to another creating request.
                    // Decide send before disclosing its existence or waiting on its input.
                    if let Some(denied) = self
                        .decide_append(request, route, behaviour, agent_id, &existing)
                        .await?
                    {
                        request.accepted_invocation = None;
                        return Ok(denied);
                    }
                    if sets_expiry {
                        request.accepted_invocation = None;
                        return Ok(response(StatusCode::BAD_REQUEST));
                    }
                    invocation_key = existing.invocation_key;
                    expected_fingerprint = existing.agent_fingerprint;
                }
            }
            metadata = self.read_slot_admitted(route, agent_id, session, slot, Vec::new(), 0, 0,
                golem_api_grpc::proto::golem::workerexecutor::v1::StreamSlotReadAdmission::WaitReady, invocation_key).await?;
            Some(permit)
        } else {
            None
        };
        let Some(metadata) = metadata else {
            return Ok(response(StatusCode::NOT_FOUND));
        };
        if invocation_key.is_some() && metadata.invocation_key != invocation_key
            || expected_fingerprint
                .is_some_and(|fingerprint| metadata.agent_fingerprint != Some(fingerprint))
        {
            request.accepted_invocation = None;
            return Ok(response(StatusCode::NOT_FOUND));
        }
        // A competing create may have accepted the session after our first lookup. Only the
        // request that actually started it carries input under start authority. A queued
        // invocation that now has a stream needs a decision on that stream too.
        if !starting_input
            && authorized_target
                != Some((
                    metadata.agent_fingerprint,
                    metadata.invocation_key,
                    metadata.stream_id,
                ))
            && let Some(denied) = self
                .decide_append(request, route, behaviour, agent_id, &metadata)
                .await?
        {
            request.accepted_invocation = None;
            return Ok(denied);
        }
        if metadata.tombstoned {
            return Ok(response(StatusCode::GONE));
        }
        if !metadata.writable {
            return Ok(read_only_response(allow));
        }
        let (producer, close, body) = match prepared {
            Some(prepared) => prepared,
            None => match self
                .prepare_append(request, declared_slot, Some(&metadata), allow)
                .await?
            {
                Ok(prepared) => prepared,
                Err(response) => return Ok(response),
            },
        };
        let graph: SchemaGraph = metadata
            .element_schema
            .clone()
            .ok_or_else(|| anyhow::anyhow!("ready input stream schema missing"))?
            .try_into()
            .map_err(anyhow::Error::msg)?;
        let payload = match body.encode(&graph) {
            Ok(payload) => payload,
            Err((path, detail)) => return Ok(problem(StatusCode::BAD_REQUEST, &path, &detail)),
        };
        let append = self
            .worker_service
            .append_to_stream_slot(
                agent_id,
                AppendToStreamSlotRequest {
                    agent_id: Some((*agent_id).into()),
                    environment_id: Some(route.route.environment_id.into()),
                    auth_ctx: Some(AuthCtx::System.into()),
                    route_scope: super::route_scope(route),
                    session: session.into(),
                    slot: slot.into(),
                    payload,
                    close,
                    producer: producer.clone(),
                    stream_sequence,
                    expected_invocation_key: metadata.invocation_key,
                    expected_agent_fingerprint: metadata.agent_fingerprint,
                    expected_method: route_method(route).into(),
                },
            )
            .await?;
        let outcome = append
            .result
            .ok_or_else(|| anyhow::anyhow!("empty append stream response"))?;
        if matches!(&outcome, Outcome::NotFound(_)) {
            return Ok(response(StatusCode::NOT_FOUND));
        }
        append_response(
            outcome,
            producer.as_ref(),
            append.stream_head_offset,
            append.stream_closed,
            allow,
        )
    }

    async fn prepare_append(
        &self,
        request: &mut RichRequest,
        declared_slot: &DurableStreamSlot,
        metadata: Option<&golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess>,
        allow: &str,
    ) -> Result<
        Result<(Option<ExternalStreamProducer>, bool, AppendBody), RouteExecutionResult>,
        RequestHandlerError,
    > {
        let producer = match producer_headers(request.headers()) {
            Ok(producer) => producer,
            Err(message) => return Ok(Err(problem(StatusCode::BAD_REQUEST, "$headers", &message))),
        };
        let close = request
            .header_string_value("stream-closed")?
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let mut body = Vec::new();
        request
            .underlying
            .take_body()
            .into_async_read()
            .take((self.max_append_body_bytes as u64).saturating_add(1))
            .read_to_end(&mut body)
            .await
            .map_err(anyhow::Error::from)?;
        if body.len() > self.max_append_body_bytes {
            return Ok(Err(problem(
                StatusCode::PAYLOAD_TOO_LARGE,
                "$",
                "Append body exceeds the configured limit",
            )));
        }
        let binary = declared_slot.representation
            == golem_service_base::custom_api::DurableStreamRepresentation::Bytes;
        if !body.is_empty() {
            if !has_header(request, "content-type") {
                return Ok(Err(problem(
                    StatusCode::BAD_REQUEST,
                    "$headers.content-type",
                    "Content-Type is required for an append body",
                )));
            }
            if content_type_mismatch(request, &declared_slot.content_type)? {
                if let Some(metadata) = metadata.filter(|metadata| metadata.closed) {
                    return append_response(
                        Outcome::Closed(Default::default()),
                        producer.as_ref(),
                        metadata.head_offset.clone(),
                        Some(metadata.closed),
                        allow,
                    )
                    .map(Err);
                }
                return Ok(Err(response(StatusCode::CONFLICT)));
            }
        }
        let body = match AppendBody::parse(binary, body, close) {
            Ok(body) => body,
            Err((path, detail)) => {
                return Ok(Err(problem(StatusCode::BAD_REQUEST, &path, &detail)));
            }
        };
        if let AppendBody::Json(items) = &body
            && items.len() > MAX_ITEMS as usize
        {
            return Ok(Err(problem(
                StatusCode::PAYLOAD_TOO_LARGE,
                "$",
                &format!("An append may contain at most {MAX_ITEMS} JSON messages"),
            )));
        }
        Ok(Ok((producer, close, body)))
    }
}

/// The element schema that the deployed route gives an input slot.
fn input_element_schema(
    behaviour: &CallAgentBehaviour,
    slot: &DurableStreamSlot,
) -> anyhow::Result<SchemaGraph> {
    let field = behaviour
        .method_input
        .input_schema
        .fields()
        .iter()
        .find(|field| field.name == slot.canonical_name)
        .ok_or_else(|| anyhow::anyhow!("compiled input stream field missing"))?;
    let mut graph = behaviour.method_input.graph.clone();
    let SchemaType::Stream {
        inner: Some(element),
        ..
    } = graph
        .resolve_ref(&field.schema)
        .map_err(|error| anyhow::anyhow!(error.to_string()))?
    else {
        anyhow::bail!("compiled input stream element schema missing");
    };
    graph.root = (**element).clone();
    Ok(graph)
}

fn producer_headers(headers: &http::HeaderMap) -> Result<Option<ExternalStreamProducer>, String> {
    let names = ["producer-id", "producer-epoch", "producer-seq"];
    if names.iter().all(|name| !headers.contains_key(*name)) {
        return Ok(None);
    }
    let mut values = Vec::new();
    for name in names {
        let mut entries = headers.get_all(name).iter();
        let value = entries
            .next()
            .ok_or_else(|| format!("Missing {name}: producer headers are all-or-none"))?;
        if entries.next().is_some() {
            return Err(format!("Repeated {name}"));
        }
        values.push(value.to_str().map_err(|_| format!("Invalid {name}"))?);
    }
    if values[0].is_empty() {
        return Err("Producer-Id must not be empty".into());
    }
    let number = |index: usize| {
        let value = values[index];
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(format!(
                "{} must be a non-negative decimal integer",
                names[index]
            ));
        }
        value
            .parse::<u64>()
            .ok()
            .filter(|value| *value <= MAX_PRODUCER_NUMBER)
            .ok_or_else(|| format!("{} must be at most {MAX_PRODUCER_NUMBER}", names[index]))
    };
    Ok(Some(ExternalStreamProducer {
        id: values[0].into(),
        epoch: number(1)?,
        sequence: number(2)?,
    }))
}

enum AppendBody {
    Empty,
    Bytes(Vec<u8>),
    Json(Vec<serde_json::Value>),
}

impl AppendBody {
    fn parse(binary: bool, body: Vec<u8>, close: bool) -> Result<Self, (String, String)> {
        if body.is_empty() {
            return if close {
                Ok(Self::Empty)
            } else {
                Err((
                    "$".into(),
                    "Empty append requires Stream-Closed: true".into(),
                ))
            };
        }
        if binary {
            return Ok(Self::Bytes(body));
        }
        let json: serde_json::Value =
            serde_json::from_slice(&body).map_err(|e| ("$".into(), e.to_string()))?;
        let values = match json {
            serde_json::Value::Array(values) => values,
            value => vec![value],
        };
        if values.is_empty() {
            return Err(("$".into(), "An append array must not be empty".into()));
        }
        Ok(Self::Json(values))
    }

    fn encode(&self, graph: &SchemaGraph) -> Result<Option<Payload>, (String, String)> {
        let values = match self {
            Self::Empty => return Ok(None),
            Self::Bytes(bytes) => return Ok(Some(Payload::PackedU8(bytes.clone()))),
            Self::Json(values) => values,
        };
        let values = values
            .iter()
            .enumerate()
            .map(|(index, json)| {
                let value = from_untrusted_json_value(graph, &graph.root, json)
                    .map_err(|e| (format!("$[{index}]"), e.to_string()))?;
                let proto: ProtoSchemaValue = value
                    .try_into()
                    .map_err(|e: String| (format!("$[{index}]"), e))?;
                Ok(proto.encode_to_vec())
            })
            .collect::<Result<Vec<_>, (String, String)>>()?;
        Ok(Some(Payload::Values(TypedStreamSlotItems { values })))
    }
}

fn append_response(
    outcome: Outcome,
    producer: Option<&ExternalStreamProducer>,
    stream_head_offset: Vec<u8>,
    stream_closed: Option<bool>,
    allow: &str,
) -> Result<RouteExecutionResult, RequestHandlerError> {
    let mut result = response(StatusCode::NO_CONTENT);
    let (offset, sequence) = match outcome {
        Outcome::Accepted(value) => {
            crate::metrics::record_durable_stream_append("accepted");
            if producer.is_some() {
                result.status = StatusCode::OK;
            }
            (value.offset, producer.map(|p| p.sequence))
        }
        Outcome::Duplicate(value) => {
            crate::metrics::record_durable_stream_append("duplicate");
            (value.offset, value.highest_sequence)
        }
        Outcome::EpochFenced(value) => {
            crate::metrics::record_durable_stream_append("fenced");
            result.status = StatusCode::FORBIDDEN;
            result.headers.insert(
                HeaderName::from_static("producer-epoch"),
                HeaderValue::from(value.current_epoch),
            );
            return Ok(result);
        }
        Outcome::SequenceGap(value) => {
            crate::metrics::record_durable_stream_append("gap");
            result.status = StatusCode::CONFLICT;
            result.headers.insert(
                HeaderName::from_static("producer-expected-seq"),
                HeaderValue::from(value.expected),
            );
            result.headers.insert(
                HeaderName::from_static("producer-received-seq"),
                HeaderValue::from(value.received),
            );
            return Ok(result);
        }
        Outcome::StreamSequenceConflict(_) => return Ok(response(StatusCode::CONFLICT)),
        Outcome::Closed(_) => {
            result.status = StatusCode::CONFLICT;
            (stream_head_offset, None)
        }
        Outcome::Gone(_) => return Ok(response(StatusCode::GONE)),
        Outcome::NotFound(_) => return Ok(response(StatusCode::NOT_FOUND)),
        Outcome::ReadOnly(_) => return Ok(read_only_response(allow)),
        Outcome::Failure(_) => return Err(anyhow::anyhow!("unmapped append failure").into()),
    };
    result.headers.insert(
        HeaderName::from_static("stream-next-offset"),
        offset_text(&offset)?.parse().map_err(anyhow::Error::from)?,
    );
    if stream_closed.ok_or_else(|| anyhow::anyhow!("append outcome has no stream metadata"))? {
        result.headers.insert(
            HeaderName::from_static("stream-closed"),
            HeaderValue::from_static("true"),
        );
    }
    if let (Some(producer), Some(sequence)) = (producer, sequence) {
        result.headers.insert(
            HeaderName::from_static("producer-epoch"),
            HeaderValue::from(producer.epoch),
        );
        result.headers.insert(
            HeaderName::from_static("producer-seq"),
            HeaderValue::from(sequence),
        );
    }
    Ok(result)
}

fn stream_sequence_header(headers: &http::HeaderMap) -> Result<Option<String>, &'static str> {
    let mut values = headers.get_all("stream-seq").iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err("Stream-Seq must occur once");
    }
    let value = value
        .to_str()
        .map_err(|_| "Stream-Seq must be ASCII text")?;
    if value.is_empty() || value.bytes().any(|byte| byte.is_ascii_control()) {
        return Err("Stream-Seq must be nonempty ASCII text without control characters");
    }
    Ok(Some(value.to_owned()))
}

fn read_only_response(allow: &str) -> RouteExecutionResult {
    let mut result = response(StatusCode::METHOD_NOT_ALLOWED);
    result.headers.insert(
        http::header::ALLOW,
        allow.parse().expect("static Allow header is valid"),
    );
    result
}

fn problem(status: StatusCode, path: &str, detail: &str) -> RouteExecutionResult {
    body_response(
        status,
        serde_json::json!({
            "type": "about:blank", "status": status.as_u16(), "path": path, "detail": detail
        })
        .to_string()
        .into_bytes(),
        "application/problem+json",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn decode_body(
        graph: &SchemaGraph,
        binary: bool,
        body: &[u8],
        close: bool,
    ) -> Result<Option<Payload>, (String, String)> {
        AppendBody::parse(binary, body.to_vec(), close)?.encode(graph)
    }
    use golem_common::schema::{SchemaType, SchemaValue};
    use golem_schema::schema::render::to_json_value;
    use test_r::test;

    #[test]
    fn stream_sequence_is_optional_opaque_text_and_must_occur_once() {
        let mut headers = http::HeaderMap::new();
        assert_eq!(stream_sequence_header(&headers), Ok(None));
        for value in ["001", "aZ-09", "10", "2"] {
            headers.insert("stream-seq", value.parse().unwrap());
            assert_eq!(stream_sequence_header(&headers), Ok(Some(value.to_owned())));
        }
        for value in [
            HeaderValue::from_static(""),
            HeaderValue::from_static("a\tb"),
            HeaderValue::from_bytes(&[0xff]).unwrap(),
        ] {
            headers.insert("stream-seq", value);
            assert!(stream_sequence_header(&headers).is_err());
        }
        headers.insert("stream-seq", HeaderValue::from_static("1"));
        headers.append("stream-seq", HeaderValue::from_static("2"));
        assert!(stream_sequence_header(&headers).is_err());
    }

    #[test]
    fn producer_headers_validate_each_field_and_both_numeric_boundaries() {
        let mut headers = http::HeaderMap::new();
        assert!(producer_headers(&headers).unwrap().is_none());
        for (name, value) in [("producer-id", "p"), ("producer-epoch", "0")] {
            headers.insert(name, value.parse().unwrap());
            assert!(producer_headers(&headers).is_err());
        }
        headers.insert("producer-seq", "9007199254740991".parse().unwrap());
        let producer = producer_headers(&headers).unwrap().unwrap();
        assert_eq!(producer.epoch, 0);
        assert_eq!(producer.sequence, MAX_PRODUCER_NUMBER);
        for name in ["producer-epoch", "producer-seq"] {
            for invalid in [
                "",
                "-1",
                "1.5",
                "1e2",
                "9007199254740992",
                "18446744073709551616",
            ] {
                let mut bad = headers.clone();
                bad.insert(name, invalid.parse().unwrap());
                assert!(producer_headers(&bad).is_err(), "{name}={invalid}");
            }
            let mut repeated = headers.clone();
            repeated.append(name, "0".parse().unwrap());
            assert!(producer_headers(&repeated).is_err());
        }
        headers.insert("producer-id", "".parse().unwrap());
        assert!(producer_headers(&headers).is_err());
    }

    #[test]
    fn append_framing_is_one_level_and_validates_the_entire_batch() {
        let strings = SchemaGraph::anonymous(SchemaType::string());
        let values = |body: &[u8]| {
            let Some(Payload::Values(items)) = decode_body(&strings, false, body, false).unwrap()
            else {
                panic!("expected typed items");
            };
            items
                .values
                .into_iter()
                .map(|encoded| {
                    let proto = ProtoSchemaValue::decode(encoded.as_slice()).unwrap();
                    let value: SchemaValue = proto.try_into().unwrap();
                    to_json_value(&strings, &strings.root, &value).unwrap()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            values(br#"["a","longer"]"#),
            vec![serde_json::json!("a"), serde_json::json!("longer")]
        );
        assert_eq!(values(br#""single""#), vec![serde_json::json!("single")]);
        for body in [
            br#"["valid",9]"#.as_slice(),
            br#"[["nested"]]"#,
            b"[]",
            b"not json",
        ] {
            assert!(decode_body(&strings, false, body, true).is_err());
        }
        assert_eq!(
            decode_body(&strings, false, br#"["valid",9]"#, false)
                .unwrap_err()
                .0,
            "$[1]"
        );
        assert!(decode_body(&strings, false, b"", false).is_err());
        assert_eq!(decode_body(&strings, false, b"", true).unwrap(), None);
        let bytes = SchemaGraph::anonymous(SchemaType::u8());
        assert_eq!(
            decode_body(&bytes, true, &[0, 255, 10], false).unwrap(),
            Some(Payload::PackedU8(vec![0, 255, 10]))
        );
    }

    #[test]
    fn duplicate_reports_original_offset_and_highest_sequence_not_current_tail() {
        let original = golem_common::model::durable_stream::StreamOffset::new(
            golem_common::model::OplogIndex::from_u64(31),
            2,
        );
        let result = append_response(
            Outcome::Duplicate(
                golem_api_grpc::proto::golem::workerexecutor::v1::AppendDuplicate {
                    offset: original.as_bytes().to_vec(),
                    highest_sequence: Some(9),
                },
            ),
            Some(&ExternalStreamProducer {
                id: "p".into(),
                epoch: 4,
                sequence: 2,
            }),
            Vec::new(),
            Some(false),
            "PUT, HEAD, GET, DELETE, POST",
        )
        .unwrap();
        assert_eq!(result.status, StatusCode::NO_CONTENT);
        assert_eq!(
            result.headers[&HeaderName::from_static("stream-next-offset")],
            original.to_string().parse::<HeaderValue>().unwrap()
        );
        assert_eq!(
            result.headers[&HeaderName::from_static("producer-seq")],
            HeaderValue::from_static("9")
        );
        assert_eq!(
            result.headers[&HeaderName::from_static("producer-epoch")],
            HeaderValue::from_static("4")
        );
        assert!(!result.headers.contains_key("stream-closed"));
    }

    #[test]
    fn append_response_rejects_missing_stream_metadata() {
        let offset = golem_common::model::durable_stream::StreamOffset::new(
            golem_common::model::OplogIndex::from_u64(31),
            2,
        );
        assert!(
            append_response(
                Outcome::Accepted(
                    golem_api_grpc::proto::golem::workerexecutor::v1::AppendAccepted {
                        offset: offset.as_bytes().to_vec(),
                    },
                ),
                None,
                Vec::new(),
                None,
                "PUT, HEAD, GET, DELETE, POST",
            )
            .is_err()
        );
    }

    #[test]
    fn problem_responses_are_not_cacheable() {
        let result = problem(StatusCode::NOT_FOUND, "$", "missing");
        assert_eq!(result.headers[&http::header::CACHE_CONTROL], "no-store");
    }
}

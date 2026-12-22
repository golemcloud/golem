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

//! Finds secret stand-ins in an outgoing request head and substitutes their values.
//!
//! Stand-ins are substituted only in header values and in the URL path and query (5.4 Rule 3).
//! The scheme, the authority and the body are never scanned or rewritten.

use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::authorization::context::OperatorBypass;
use crate::durable_host::call_coordinator::authorize_live_permissions_at_serialized_initiation_with;
use crate::durable_host::concurrent::initiation::InitiationAccess;
use crate::durable_host::concurrent::{
    DurableAccess, authorize_live_permissions_at_serialized_access_with,
};
use crate::durable_host::secrets::resolver::{
    EgressHolder, STAND_IN_PREFIX, SecretEgressOperation, SecretEgressResolution,
    authorization_refusal,
};
use crate::workerctx::WorkerCtx;
use golem_common::base_model::oplog::secret::SecretStandInIdentity;
use golem_common::model::card::PermissionTarget;
use golem_common::model::card::network_target::NormalizedHttpTarget;
use golem_common::model::oplog::payload::egress_auth::{EgressAuthContext, EgressAuthKind};
use golem_common::model::oplog::payload::types::{
    SecretEgressError, SecretSubstitution, SecretSubstitutionLocation, SerializableHttpErrorCode,
    SerializableP3HttpClientSend,
};
use golem_common::schema::SchemaValue;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use http::{HeaderMap, HeaderValue, Method, Request, Uri};
use std::collections::{BTreeSet, HashMap};
use std::fmt;
use wasmtime::component::HasData;
use wasmtime_wasi_http::p3::bindings::http::types::{
    DnsErrorPayload, ErrorCode, FieldSizePayload, TlsAlertReceivedPayload,
};

const STAND_IN_HEX_LEN: usize = 64;

/// A stand-in found at one location of a request head.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct StandInOccurrence {
    pub location: OccurrenceLocation,
    pub stand_in: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum OccurrenceLocation {
    Header(String),
    Path,
    Query,
}

impl OccurrenceLocation {
    pub fn recorded(&self) -> SecretSubstitutionLocation {
        match self {
            Self::Header(name) => SecretSubstitutionLocation::Header(name.clone()),
            Self::Path => SecretSubstitutionLocation::Path,
            Self::Query => SecretSubstitutionLocation::Query,
        }
    }
}

/// Every distinct (location, stand-in) pair of a recorded request head, in a stable order.
pub fn scan_request_head(head: &SerializableP3HttpClientSend) -> Vec<StandInOccurrence> {
    let mut found = BTreeSet::new();
    for (name, values) in &head.headers {
        for value in values {
            for stand_in in find_stand_ins(value) {
                found.insert(StandInOccurrence {
                    location: OccurrenceLocation::Header(name.to_ascii_lowercase()),
                    stand_in: stand_in.to_owned(),
                });
            }
        }
    }
    if let Some(path_with_query) = &head.path_with_query {
        let (path, query) = split_path_and_query(path_with_query);
        for stand_in in find_stand_ins(path.as_bytes()) {
            found.insert(StandInOccurrence {
                location: OccurrenceLocation::Path,
                stand_in: stand_in.to_owned(),
            });
        }
        if let Some(query) = query {
            for stand_in in find_stand_ins(query.as_bytes()) {
                found.insert(StandInOccurrence {
                    location: OccurrenceLocation::Query,
                    stand_in: stand_in.to_owned(),
                });
            }
        }
    }
    found.into_iter().collect()
}

/// A stand-in is the prefix followed by exactly 64 lowercase hex digits, with no identifier
/// character directly before it and no letter or digit directly after it. A longer or
/// differently cased string only resembles a stand-in and passes through unchanged.
fn find_stand_ins(bytes: &[u8]) -> impl Iterator<Item = &str> {
    stand_in_ranges(bytes).map(move |(start, end)| {
        std::str::from_utf8(&bytes[start..end]).expect("stand-ins are ASCII")
    })
}

fn stand_in_ranges(bytes: &[u8]) -> impl Iterator<Item = (usize, usize)> + '_ {
    let prefix = STAND_IN_PREFIX.as_bytes();
    let token_len = prefix.len() + STAND_IN_HEX_LEN;
    let mut position = 0;
    std::iter::from_fn(move || {
        while position + token_len <= bytes.len() {
            let start = position;
            position += 1;
            if &bytes[start..start + prefix.len()] != prefix {
                continue;
            }
            if start > 0 && is_identifier_byte(bytes[start - 1]) {
                continue;
            }
            let end = start + token_len;
            if !bytes[start + prefix.len()..end]
                .iter()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            {
                continue;
            }
            if bytes.get(end).is_some_and(u8::is_ascii_alphanumeric) {
                continue;
            }
            position = end;
            return Some((start, end));
        }
        None
    })
}

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn split_path_and_query(path_with_query: &str) -> (&str, Option<&str>) {
    match path_with_query.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (path_with_query, None),
    }
}

/// A secret value that cannot be placed where its stand-in is. The error names the location,
/// never the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidSubstitution(pub OccurrenceLocation);

impl InvalidSubstitution {
    pub fn error_code(&self) -> ErrorCode {
        let location = match &self.0 {
            OccurrenceLocation::Header(name) => format!("header {name}"),
            OccurrenceLocation::Path => "path".to_string(),
            OccurrenceLocation::Query => "query".to_string(),
        };
        ErrorCode::InternalError(Some(format!("secret value is not valid in {location}")))
    }
}

/// The values of one request's stand-ins, keyed by stand-in. Values exist only in host memory
/// while the request is sent; `Debug` never prints them.
#[derive(Clone, Default)]
pub struct SubstitutionValues {
    values: HashMap<String, String>,
}

impl fmt::Debug for SubstitutionValues {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubstitutionValues")
            .field("stand_ins", &self.values.len())
            .finish()
    }
}

impl SubstitutionValues {
    pub fn insert(&mut self, stand_in: String, value: String) {
        self.values.insert(stand_in, value);
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Substitutes the stand-ins of a request head. A CONNECT request sends only its authority,
    /// and the transport logs the path that it strips, so a path or query stand-in fails it.
    pub fn substitute_head<B>(&self, request: &mut Request<B>) -> Result<(), InvalidSubstitution> {
        if request.method() == Method::CONNECT
            && let Some(path_and_query) = request.uri().path_and_query()
        {
            let (path, query) = split_path_and_query(path_and_query.as_str());
            if stand_in_ranges(path.as_bytes()).next().is_some() {
                return Err(InvalidSubstitution(OccurrenceLocation::Path));
            }
            if query.is_some_and(|query| stand_in_ranges(query.as_bytes()).next().is_some()) {
                return Err(InvalidSubstitution(OccurrenceLocation::Query));
            }
        }
        *request.uri_mut() = self.substitute_uri(request.uri())?;
        self.substitute_headers(request.headers_mut())
    }

    /// Substitutes path and query stand-ins. Each value is percent-encoded as a component, so a
    /// parser decodes exactly the value and sees no extra segment or parameter.
    fn substitute_uri(&self, uri: &Uri) -> Result<Uri, InvalidSubstitution> {
        let Some(path_and_query) = uri.path_and_query() else {
            return Ok(uri.clone());
        };
        let (path, query) = split_path_and_query(path_and_query.as_str());
        let path = self.substitute_text(path, &OccurrenceLocation::Path)?;
        let query = query
            .map(|query| self.substitute_text(query, &OccurrenceLocation::Query))
            .transpose()?;
        let rewritten = match query {
            Some(query) => format!("{path}?{query}"),
            None => path,
        };
        if rewritten == path_and_query.as_str() {
            return Ok(uri.clone());
        }
        let mut parts = uri.clone().into_parts();
        parts.path_and_query = Some(
            rewritten
                .parse()
                .map_err(|_| InvalidSubstitution(OccurrenceLocation::Path))?,
        );
        Uri::from_parts(parts).map_err(|_| InvalidSubstitution(OccurrenceLocation::Path))
    }

    fn substitute_text(
        &self,
        text: &str,
        location: &OccurrenceLocation,
    ) -> Result<String, InvalidSubstitution> {
        let mut result = String::with_capacity(text.len());
        let mut copied = 0;
        for (start, end) in stand_in_ranges(text.as_bytes()) {
            let value = self
                .values
                .get(&text[start..end])
                .ok_or_else(|| InvalidSubstitution(location.clone()))?;
            result.push_str(&text[copied..start]);
            percent_encode_component(value, &mut result);
            copied = end;
        }
        result.push_str(&text[copied..]);
        Ok(result)
    }

    /// Substitutes stand-ins in header values, whole or inside a value, and marks each rewritten
    /// header sensitive. A value that is not a valid header value fails the request.
    fn substitute_headers(&self, headers: &mut HeaderMap) -> Result<(), InvalidSubstitution> {
        for (name, value) in headers.iter_mut() {
            let bytes = value.as_bytes();
            let mut rewritten: Option<Vec<u8>> = None;
            let mut copied = 0;
            for (start, end) in stand_in_ranges(bytes) {
                let stand_in = std::str::from_utf8(&bytes[start..end]).expect("ASCII");
                let secret = self.values.get(stand_in).ok_or_else(|| {
                    InvalidSubstitution(OccurrenceLocation::Header(name.as_str().to_owned()))
                })?;
                let buffer = rewritten.get_or_insert_with(|| Vec::with_capacity(bytes.len()));
                buffer.extend_from_slice(&bytes[copied..start]);
                buffer.extend_from_slice(secret.as_bytes());
                copied = end;
            }
            if let Some(mut buffer) = rewritten {
                buffer.extend_from_slice(&bytes[copied..]);
                let mut substituted = HeaderValue::from_bytes(&buffer).map_err(|_| {
                    InvalidSubstitution(OccurrenceLocation::Header(name.as_str().to_owned()))
                })?;
                substituted.set_sensitive(true);
                *value = substituted;
            }
        }
        Ok(())
    }

    /// Drops any text of an error code that contains a substituted value, in plain or
    /// percent-encoded form. Transport errors can echo the substituted URL.
    pub fn redact_error(&self, error: ErrorCode) -> ErrorCode {
        if self.values.is_empty() {
            return error;
        }
        let leaks = |text: &Option<String>| {
            text.as_deref().is_some_and(|text| {
                self.values.values().any(|value| {
                    let mut encoded = String::new();
                    percent_encode_component(value, &mut encoded);
                    text.contains(value.as_str()) || text.contains(&encoded)
                })
            })
        };
        let scrub = |text: Option<String>| if leaks(&text) { None } else { text };
        match error {
            ErrorCode::InternalError(text) => ErrorCode::InternalError(scrub(text)),
            ErrorCode::DnsError(DnsErrorPayload { rcode, info_code }) => {
                ErrorCode::DnsError(DnsErrorPayload {
                    rcode: scrub(rcode),
                    info_code,
                })
            }
            ErrorCode::TlsAlertReceived(TlsAlertReceivedPayload {
                alert_id,
                alert_message,
            }) => ErrorCode::TlsAlertReceived(TlsAlertReceivedPayload {
                alert_id,
                alert_message: scrub(alert_message),
            }),
            ErrorCode::HttpResponseContentCoding(text) => {
                ErrorCode::HttpResponseContentCoding(scrub(text))
            }
            ErrorCode::HttpResponseTransferCoding(text) => {
                ErrorCode::HttpResponseTransferCoding(scrub(text))
            }
            ErrorCode::HttpRequestHeaderSize(Some(payload)) => {
                ErrorCode::HttpRequestHeaderSize(Some(scrub_field(payload, &scrub)))
            }
            ErrorCode::HttpRequestTrailerSize(payload) => {
                ErrorCode::HttpRequestTrailerSize(scrub_field(payload, &scrub))
            }
            ErrorCode::HttpResponseHeaderSize(payload) => {
                ErrorCode::HttpResponseHeaderSize(scrub_field(payload, &scrub))
            }
            ErrorCode::HttpResponseTrailerSize(payload) => {
                ErrorCode::HttpResponseTrailerSize(scrub_field(payload, &scrub))
            }
            other => other,
        }
    }
}

fn scrub_field(
    payload: FieldSizePayload,
    scrub: &impl Fn(Option<String>) -> Option<String>,
) -> FieldSizePayload {
    FieldSizePayload {
        field_name: scrub(payload.field_name),
        field_size: payload.field_size,
    }
}

/// The checked substitutions of one request: what its `Start` records, and the values it sends.
#[derive(Debug, Default)]
pub struct ResolvedRequest {
    pub substitutions: Vec<SecretSubstitution>,
    pub values: SubstitutionValues,
}

/// Resolves the stand-ins of a new request in the live initiation of its send, after its
/// network permission was granted: each one must belong to the sender, the sender must hold the
/// secret, and the request's origin must be a destination of the secret's current revision.
/// A refusal is the error the send records; nothing is sent.
pub async fn resolve_new_request<Ctx: WorkerCtx>(
    access: &mut (impl InitiationAccess<Ctx> + ?Sized),
    occurrences: Vec<StandInOccurrence>,
    destination: NormalizedHttpTarget,
) -> Result<Result<ResolvedRequest, SerializableHttpErrorCode>, WorkerExecutorError> {
    let stand_ins = occurrences
        .iter()
        .map(|occurrence| occurrence.stand_in.clone())
        .collect::<BTreeSet<_>>();
    let holder = access
        .window(move |ctx| holder_stand_ins(ctx, stand_ins))
        .await?;
    let (holder, secrets) = match holder {
        Ok(holder) => holder,
        Err(error) => return Ok(Err(refusal(error, None, &destination))),
    };
    let mut resolved = ResolvedRequest::default();
    let mut recorded = HashMap::new();
    for (stand_in, (identity, path)) in secrets {
        let location = first_location(&occurrences, &stand_in);
        let resolution = holder
            .resolve(
                &identity,
                Some(&path),
                SecretEgressOperation::HostClient {
                    destination: Box::new(destination.clone()),
                    location: (),
                    revision: None,
                },
                async |targets: Vec<PermissionTarget>, bypass: OperatorBypass| {
                    Ok(authorize_live_permissions_at_serialized_initiation_with(
                        access, &targets, bypass,
                    )
                    .await?
                    .map(|_| ())
                    .map_err(authorization_refusal))
                },
            )
            .await?;
        let resolution = match resolution {
            Ok(SecretEgressResolution::HostClient(resolution)) => resolution,
            Ok(SecretEgressResolution::Disguise) => unreachable!("a host client resolution"),
            Err(error) => return Ok(Err(refusal(error, Some(&path), &destination))),
        };
        let SchemaValue::String(value) = *resolution.material.0 else {
            return Ok(Err(invalid_value(location)));
        };
        recorded.insert(stand_in.clone(), (identity, path, resolution.revision));
        resolved.values.insert(stand_in, value);
    }
    // One entry per (secret, location), in the scan's order.
    for occurrence in &occurrences {
        let (identity, path, revision) = &recorded[&occurrence.stand_in];
        resolved.substitutions.push(SecretSubstitution {
            environment_id: identity.environment_id,
            owner: identity.owner.clone(),
            secret_id: identity.secret_id,
            path: path.clone(),
            revision: *revision,
            location: occurrence.location.recorded(),
            auth: None,
            deployment_revision: None,
        });
    }
    Ok(Ok(resolved))
}

/// Re-decides the recorded substitutions of a request before a resend actually sends it: the
/// sender's current `hold` and network authority (5.3 Rule 24), and the destinations and value
/// of each recorded revision (5.4 Rules 5 and 6). A deleted revision refuses the resend.
pub async fn recheck_recorded_request<T: 'static, D: HasData + ?Sized, Ctx: WorkerCtx>(
    store: &(impl DurableAccess<T, D> + ?Sized),
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    head: &SerializableP3HttpClientSend,
    destination: Result<NormalizedHttpTarget, String>,
) -> Result<Result<SubstitutionValues, SerializableHttpErrorCode>, WorkerExecutorError> {
    let occurrences = scan_request_head(head);
    if occurrences.is_empty() {
        return Ok(Ok(SubstitutionValues::default()));
    }
    let Ok(destination) = destination else {
        return Ok(Err(
            EgressAuthKind::Destination.http_error(EgressAuthContext::None)
        ));
    };
    let stand_ins = occurrences
        .iter()
        .map(|occurrence| occurrence.stand_in.clone())
        .collect::<BTreeSet<_>>();
    let holder = store.with(|mut access| holder_stand_ins(get_ctx(access.data_mut()), stand_ins));
    let (holder, secrets) = match holder {
        Ok(holder) => holder,
        Err(error) => return Ok(Err(refusal(error, None, &destination))),
    };
    let mut values = SubstitutionValues::default();
    for (stand_in, (identity, path)) in secrets {
        let Some(recorded) = head.substitutions.iter().find(|recorded| {
            recorded.environment_id == identity.environment_id
                && recorded.owner == identity.owner
                && recorded.secret_id == identity.secret_id
        }) else {
            return Ok(Err(refusal(
                SecretEgressError::StandInUnavailable,
                Some(&path),
                &destination,
            )));
        };
        let resolution = holder
            .resolve(
                &identity,
                Some(&recorded.path),
                SecretEgressOperation::HostClient {
                    destination: Box::new(destination.clone()),
                    location: (),
                    revision: Some(recorded.revision),
                },
                async |targets: Vec<PermissionTarget>, bypass: OperatorBypass| {
                    Ok(authorize_live_permissions_at_serialized_access_with(
                        store, get_ctx, &targets, bypass,
                    )
                    .await?
                    .map(|_| ())
                    .map_err(authorization_refusal))
                },
            )
            .await?;
        let resolution = match resolution {
            Ok(SecretEgressResolution::HostClient(resolution)) => resolution,
            Ok(SecretEgressResolution::Disguise) => unreachable!("a host client resolution"),
            Err(error) => return Ok(Err(refusal(error, Some(&recorded.path), &destination))),
        };
        let SchemaValue::String(value) = *resolution.material.0 else {
            return Ok(Err(invalid_value(first_location(&occurrences, &stand_in))));
        };
        values.insert(stand_in, value);
    }
    Ok(Ok(values))
}

type HolderStandIns = (
    EgressHolder,
    Vec<(String, (SecretStandInIdentity, Vec<String>))>,
);

/// Maps each stand-in to the secret it names for this sender. A stand-in another agent minted,
/// or one that names nothing, is refused like a secret the sender does not hold.
fn holder_stand_ins<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    stand_ins: BTreeSet<String>,
) -> Result<HolderStandIns, SecretEgressError> {
    let holder = EgressHolder::of(ctx)?;
    let secrets = stand_ins
        .into_iter()
        .map(|stand_in| {
            holder
                .stand_in(ctx, &stand_in)
                .map(|secret| (stand_in, secret))
                .ok_or(SecretEgressError::StandInUnavailable)
        })
        .collect::<Result<_, _>>()?;
    Ok((holder, secrets))
}

fn first_location(occurrences: &[StandInOccurrence], stand_in: &str) -> OccurrenceLocation {
    occurrences
        .iter()
        .find(|occurrence| occurrence.stand_in == stand_in)
        .map(|occurrence| occurrence.location.clone())
        .expect("every resolved stand-in was found in the request")
}

fn invalid_value(location: OccurrenceLocation) -> SerializableHttpErrorCode {
    let ErrorCode::InternalError(message) = InvalidSubstitution(location).error_code() else {
        unreachable!("an internal error")
    };
    SerializableHttpErrorCode::InternalError(message)
}

/// The egress-auth error of a refused secret. Refusals that name no kind of their own (a
/// stand-in that is not the sender's, a tool or entity invocation, a principal-owned secret)
/// are `hold` refusals: the sender holds no usable secret.
pub fn refusal(
    error: SecretEgressError,
    path: Option<&[String]>,
    destination: &NormalizedHttpTarget,
) -> SerializableHttpErrorCode {
    let kind = match error {
        SecretEgressError::HoldDenied
        | SecretEgressError::StandInUnavailable
        | SecretEgressError::UnsupportedInvocation
        | SecretEgressError::UnsupportedOwner
        | SecretEgressError::InvalidHandle => EgressAuthKind::Hold,
        SecretEgressError::NetworkDenied => EgressAuthKind::Network,
        SecretEgressError::DestinationRejected => EgressAuthKind::Destination,
        SecretEgressError::Unavailable => EgressAuthKind::DeletedRevision,
        SecretEgressError::Canonical(kind) => kind,
    };
    let path = path.filter(|_| {
        matches!(
            error,
            SecretEgressError::HoldDenied | SecretEgressError::Unavailable
        )
    });
    let context = match kind {
        EgressAuthKind::Destination | EgressAuthKind::Network | EgressAuthKind::TokenEndpoint => {
            EgressAuthContext::Origin(destination)
        }
        EgressAuthKind::Hold | EgressAuthKind::DeletedRevision | EgressAuthKind::ConsentPending => {
            path.map_or(EgressAuthContext::None, EgressAuthContext::Path)
        }
        EgressAuthKind::BodyTooLarge => EgressAuthContext::None,
    };
    kind.http_error(context)
}

/// Percent-encodes every byte outside RFC 3986 `unreserved`.
fn percent_encode_component(value: &str, out: &mut String) {
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::oplog::payload::types::{
        SerializableHttpMethod, SerializableP3HttpScheme,
    };
    use test_r::test;

    fn stand_in(seed: char) -> String {
        format!(
            "{STAND_IN_PREFIX}{}",
            seed.to_string().repeat(STAND_IN_HEX_LEN)
        )
    }

    fn head(headers: &[(&str, &str)], path_with_query: &str) -> SerializableP3HttpClientSend {
        let mut map: Vec<(String, Vec<Vec<u8>>)> = Vec::new();
        for (name, value) in headers {
            match map.iter_mut().find(|(known, _)| known == name) {
                Some((_, values)) => values.push(value.as_bytes().to_vec()),
                None => map.push((name.to_string(), vec![value.as_bytes().to_vec()])),
            }
        }
        SerializableP3HttpClientSend {
            method: SerializableHttpMethod::Post,
            scheme: Some(SerializableP3HttpScheme::Https),
            authority: Some("api.example.com".into()),
            path_with_query: Some(path_with_query.into()),
            headers: map,
            options: None,
            substitutions: Vec::new(),
        }
    }

    #[test]
    fn header_scan_finds_whole_and_mid_value_stand_ins_but_not_look_alikes() {
        let a = stand_in('a');
        let b = stand_in('b');
        let longer = format!("{a}0");
        let upper = format!("{STAND_IN_PREFIX}{}", "A".repeat(STAND_IN_HEX_LEN));
        let glued = format!("x{a}");
        let scanned = scan_request_head(&head(
            &[
                ("Authorization", &format!("Bearer {a}")),
                ("cookie", &format!("k={b};x=1")),
                ("x-longer", &longer),
                ("x-upper", &upper),
                ("x-glued", &glued),
            ],
            "/",
        ));
        assert_eq!(
            scanned,
            vec![
                StandInOccurrence {
                    location: OccurrenceLocation::Header("authorization".into()),
                    stand_in: a,
                },
                StandInOccurrence {
                    location: OccurrenceLocation::Header("cookie".into()),
                    stand_in: b,
                },
            ],
            "a 65-digit, an upper-case and a glued look-alike are not stand-ins"
        );
    }

    #[test]
    fn path_and_query_rewrite_percent_encodes_the_value_as_one_component() {
        let a = stand_in('a');
        let b = stand_in('b');
        let value_a = "p+q/r=s&t%u v";
        let value_b = "k=1&admin=true";
        let mut values = SubstitutionValues::default();
        values.insert(a.clone(), value_a.into());
        values.insert(b.clone(), value_b.into());
        let uri: Uri = format!("https://api.example.com/v1/{a}/items?key={b}&page=2")
            .parse()
            .unwrap();

        let rewritten = values.substitute_uri(&uri).unwrap();

        let parsed = url::Url::parse(&rewritten.to_string()).unwrap();
        let segments: Vec<String> = parsed
            .path_segments()
            .unwrap()
            .map(percent_encoding_decode)
            .collect();
        assert_eq!(segments, vec!["v1", value_a, "items"]);
        let pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            pairs,
            vec![
                ("key".to_string(), value_b.to_string()),
                ("page".to_string(), "2".to_string())
            ],
            "the value adds no query parameter"
        );
        assert_eq!(rewritten.authority().unwrap().as_str(), "api.example.com");
    }

    fn percent_encoding_decode(segment: &str) -> String {
        let bytes = segment.as_bytes();
        let mut out = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' {
                out.push(u8::from_str_radix(&segment[index + 1..index + 3], 16).unwrap());
                index += 3;
            } else {
                out.push(bytes[index]);
                index += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn body_is_never_scanned() {
        // The recorded head has no body; a body stand-in never reaches the scan, so a request
        // whose only stand-in is in its body records no substitution.
        assert!(scan_request_head(&head(&[("content-type", "application/json")], "/")).is_empty());
    }

    #[test]
    fn header_rewrite_substitutes_mid_value_and_marks_the_header_sensitive() {
        let a = stand_in('a');
        let mut values = SubstitutionValues::default();
        values.insert(a.clone(), "v-123".into());
        let mut headers = HeaderMap::new();
        headers.insert("cookie", format!("k={a};x=1").parse().unwrap());
        headers.insert("x-plain", "plain".parse().unwrap());

        values.substitute_headers(&mut headers).unwrap();

        assert_eq!(headers["cookie"], "k=v-123;x=1");
        assert!(headers["cookie"].is_sensitive());
        assert!(!headers["x-plain"].is_sensitive());
    }

    #[test]
    fn header_rewrite_rejects_values_that_would_split_the_header() {
        let a = stand_in('a');
        let mut values = SubstitutionValues::default();
        values.insert(a.clone(), "v\r\nx-injected: 1".into());
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {a}").parse().unwrap());

        assert_eq!(
            values.substitute_headers(&mut headers),
            Err(InvalidSubstitution(OccurrenceLocation::Header(
                "authorization".into()
            )))
        );
    }

    #[test]
    fn connect_refuses_request_target_stand_ins_but_substitutes_headers() {
        let a = stand_in('a');
        let mut values = SubstitutionValues::default();
        values.insert(a.clone(), "v-123".into());
        let connect = |path_with_query: &str| {
            http::Request::builder()
                .method(Method::CONNECT)
                .uri(format!("http://api.example.com{path_with_query}"))
                .header("proxy-authorization", format!("Bearer {a}"))
                .body(())
                .unwrap()
        };

        assert_eq!(
            values.substitute_head(&mut connect(&format!("/{a}"))),
            Err(InvalidSubstitution(OccurrenceLocation::Path))
        );
        assert_eq!(
            values.substitute_head(&mut connect(&format!("/?key={a}"))),
            Err(InvalidSubstitution(OccurrenceLocation::Query))
        );
        let mut request = connect("/");
        values.substitute_head(&mut request).unwrap();
        assert_eq!(request.headers()["proxy-authorization"], "Bearer v-123");
    }

    #[test]
    fn error_text_holding_a_value_is_dropped() {
        let mut values = SubstitutionValues::default();
        values.insert(stand_in('a'), "v/1 2".into());
        assert!(matches!(
            values.redact_error(ErrorCode::InternalError(Some(
                "error sending https://api.example.com/?k=v%2F1%202".into()
            ))),
            ErrorCode::InternalError(None)
        ));
        assert!(matches!(
            values.redact_error(ErrorCode::InternalError(Some("connection reset".into()))),
            ErrorCode::InternalError(Some(text)) if text == "connection reset"
        ));
    }
}

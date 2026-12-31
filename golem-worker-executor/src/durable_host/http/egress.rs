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
//! Stand-ins are found in headers, path/query and HTTP credentials. URL credentials become
//! Basic headers on the physical request; the scheme, host, port and body are never substituted.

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
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use golem_common::base_model::oplog::secret::SecretStandInIdentity;
use golem_common::model::card::PermissionTarget;
use golem_common::model::card::network_target::{NetworkTargetError, NormalizedHttpTarget};
use golem_common::model::oplog::payload::egress_auth::{EgressAuthContext, EgressAuthKind};
use golem_common::model::oplog::payload::types::{
    SecretEgressError, SecretSubstitution, SecretSubstitutionLocation, SerializableHttpErrorCode,
    SerializableP3HttpClientSend, SerializableP3HttpScheme,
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
    UserInfo,
    BasicHeader,
}

impl OccurrenceLocation {
    pub fn recorded(&self) -> SecretSubstitutionLocation {
        match self {
            Self::Header(name) => SecretSubstitutionLocation::Header(name.clone()),
            Self::Path => SecretSubstitutionLocation::Path,
            Self::Query => SecretSubstitutionLocation::Query,
            Self::UserInfo => SecretSubstitutionLocation::UserInfo,
            Self::BasicHeader => SecretSubstitutionLocation::BasicHeader,
        }
    }
}

/// Every distinct (location, stand-in) pair of a recorded request head, in a stable order.
pub fn scan_request_head(head: &SerializableP3HttpClientSend) -> Vec<StandInOccurrence> {
    let mut found = BTreeSet::new();
    for (name, values) in &head.headers {
        for value in values {
            let credentials = name
                .eq_ignore_ascii_case("authorization")
                .then(|| basic_credentials(value))
                .flatten();
            let location = if credentials.is_some() {
                OccurrenceLocation::BasicHeader
            } else {
                OccurrenceLocation::Header(name.to_ascii_lowercase())
            };
            for stand_in in find_stand_ins(credentials.as_deref().unwrap_or(value)) {
                found.insert(StandInOccurrence {
                    location: location.clone(),
                    stand_in: stand_in.to_owned(),
                });
            }
        }
    }
    if let Some(info) = head.authority.as_deref().and_then(user_info) {
        for field in [&info.username, &info.password] {
            for stand_in in find_stand_ins(field) {
                found.insert(StandInOccurrence {
                    location: OccurrenceLocation::UserInfo,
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

/// Only canonical standard base64 is eligible. Unrelated credentials retain their exact bytes.
fn basic_credentials(value: &[u8]) -> Option<Vec<u8>> {
    let value = std::str::from_utf8(value).ok()?.trim_matches([' ', '\t']);
    let (scheme, encoded) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let encoded = encoded.trim_matches([' ', '\t']);
    let decoded = STANDARD.decode(encoded).ok()?;
    (STANDARD.encode(&decoded) == encoded).then_some(decoded)
}

struct UserInfo<'a> {
    username: Vec<u8>,
    password: Vec<u8>,
    host: &'a str,
    valid_escapes: bool,
    has_stand_in: bool,
}

fn user_info(authority: &str) -> Option<UserInfo<'_>> {
    let (credentials, host) = authority.split_once('@')?;
    let (username, password) = credentials.split_once(':').unwrap_or((credentials, ""));
    let (username, valid_username) = decode_user_info(username);
    let (password, valid_password) = decode_user_info(password);
    let has_stand_in = [&username, &password]
        .iter()
        .any(|field| find_stand_ins(field).next().is_some());
    Some(UserInfo {
        username,
        password,
        host,
        valid_escapes: valid_username && valid_password,
        has_stand_in,
    })
}

/// HTTP alone may authorize a credential-free target when its user info carries a stand-in.
/// The common target parser still rejects literal-only user info and all WebSocket user info.
pub fn http_target(
    request: &SerializableP3HttpClientSend,
) -> Result<NormalizedHttpTarget, NetworkTargetError> {
    let invalid = || NetworkTargetError::InvalidUrl("outgoing HTTP target".into());
    let mut authority = request.authority.as_deref().ok_or_else(invalid)?;
    if let Some(info) = user_info(authority)
        && info.has_stand_in
    {
        // A second '@' is ambiguous, not part of the destination. No secret value is needed.
        if info.host.contains('@') {
            return Err(invalid());
        }
        authority = info.host;
    }
    if authority.is_empty() {
        return Err(invalid());
    }
    golem_common::model::card::network_target::http_target(&request_uri(request, authority))
}

pub(crate) fn request_uri(request: &SerializableP3HttpClientSend, authority: &str) -> String {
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

/// Preserve malformed escapes during discovery so an adjacent stand-in still receives the
/// normal checked resolution and a location-only preflight refusal, rather than disappearing.
fn decode_user_info(field: &str) -> (Vec<u8>, bool) {
    let mut decoded = Vec::with_capacity(field.len());
    let mut valid_escapes = true;
    let mut bytes = field.as_bytes().iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let mut escape = bytes.clone();
            if let (Some(high), Some(low)) = (escape.next(), escape.next())
                && let (Some(high), Some(low)) =
                    (char::from(high).to_digit(16), char::from(low).to_digit(16))
            {
                decoded.push((high * 16 + low) as u8);
                bytes = escape;
                continue;
            }
            valid_escapes = false;
        }
        decoded.push(byte);
    }
    (decoded, valid_escapes)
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

/// A failed substitution. Errors name the location or conflict, never the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidSubstitution {
    InvalidValue(OccurrenceLocation),
    ConflictingAuthorization,
}

impl InvalidSubstitution {
    pub fn error_code(&self) -> ErrorCode {
        let Self::InvalidValue(location) = self else {
            return ErrorCode::InternalError(Some(
                "URL user info conflicts with Authorization header".to_string(),
            ));
        };
        let location = match location {
            OccurrenceLocation::Header(name) => format!("header {name}"),
            OccurrenceLocation::Path => "path".to_string(),
            OccurrenceLocation::Query => "query".to_string(),
            OccurrenceLocation::UserInfo => "user info".to_string(),
            OccurrenceLocation::BasicHeader => "basic header".to_string(),
        };
        ErrorCode::InternalError(Some(format!("secret value is not valid in {location}")))
    }
}

/// The values of one request's stand-ins, keyed by stand-in. Values exist only in host memory
/// while the request is sent; `Debug` never prints them.
#[derive(Default)]
pub struct SubstitutionValues {
    values: HashMap<String, String>,
    encoded_credential: Option<String>,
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
    pub fn substitute_head<B>(
        &mut self,
        request: &mut Request<B>,
    ) -> Result<(), InvalidSubstitution> {
        if request.method() == Method::CONNECT
            && let Some(path_and_query) = request.uri().path_and_query()
        {
            let (path, query) = split_path_and_query(path_and_query.as_str());
            if stand_in_ranges(path.as_bytes()).next().is_some() {
                return Err(InvalidSubstitution::InvalidValue(OccurrenceLocation::Path));
            }
            if query.is_some_and(|query| stand_in_ranges(query.as_bytes()).next().is_some()) {
                return Err(InvalidSubstitution::InvalidValue(OccurrenceLocation::Query));
            }
        }
        let mut uri = self.substitute_uri(request.uri())?;
        let mut headers = request.headers().clone();
        self.substitute_headers(&mut headers)?;
        if let Some(info) = uri.authority().and_then(|a| user_info(a.as_str()))
            && info.has_stand_in
        {
            let invalid = || InvalidSubstitution::InvalidValue(OccurrenceLocation::UserInfo);
            if request.method() == Method::CONNECT {
                return Err(invalid());
            }
            if headers.contains_key(http::header::AUTHORIZATION) {
                return Err(InvalidSubstitution::ConflictingAuthorization);
            }
            if info.host.contains('@') || !info.valid_escapes {
                return Err(invalid());
            }
            let authorization = self.basic_header(
                &info.username,
                &info.password,
                &OccurrenceLocation::UserInfo,
            )?;
            let host_header = HeaderValue::from_str(info.host).map_err(|_| invalid())?;
            let authority = info.host.parse().map_err(|_| invalid())?;
            let mut parts = uri.into_parts();
            parts.authority = Some(authority);
            uri = Uri::from_parts(parts).map_err(|_| invalid())?;
            headers.insert(http::header::HOST, host_header);
            headers.insert(http::header::AUTHORIZATION, authorization);
        }
        // Nothing partially rewritten escapes if any later field fails validation.
        *request.uri_mut() = uri;
        *request.headers_mut() = headers;
        Ok(())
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
                .map_err(|_| InvalidSubstitution::InvalidValue(OccurrenceLocation::Path))?,
        );
        Uri::from_parts(parts)
            .map_err(|_| InvalidSubstitution::InvalidValue(OccurrenceLocation::Path))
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
                .ok_or_else(|| InvalidSubstitution::InvalidValue(location.clone()))?;
            result.push_str(&text[copied..start]);
            percent_encode_component(value, &mut result);
            copied = end;
        }
        result.push_str(&text[copied..]);
        Ok(result)
    }

    /// Substitutes stand-ins in header values, whole or inside a value, and marks each rewritten
    /// header sensitive. A value that is not a valid header value fails the request.
    fn substitute_headers(&mut self, headers: &mut HeaderMap) -> Result<(), InvalidSubstitution> {
        let authorization_count = headers.get_all(http::header::AUTHORIZATION).iter().count();
        for (name, value) in headers.iter_mut() {
            // Host is generated from the authority, not a guest header eligible for substitution.
            if name == http::header::HOST {
                continue;
            }
            let bytes = value.as_bytes();
            if name == http::header::AUTHORIZATION
                && let Some(decoded) = basic_credentials(bytes)
                && find_stand_ins(&decoded).next().is_some()
            {
                let invalid = || InvalidSubstitution::InvalidValue(OccurrenceLocation::BasicHeader);
                if authorization_count != 1 {
                    return Err(invalid());
                }
                let separator = decoded
                    .iter()
                    .position(|byte| *byte == b':')
                    .ok_or_else(invalid)?;
                *value = self.basic_header(
                    &decoded[..separator],
                    &decoded[separator + 1..],
                    &OccurrenceLocation::BasicHeader,
                )?;
                continue;
            }
            if find_stand_ins(bytes).next().is_some() {
                let location = OccurrenceLocation::Header(name.as_str().to_owned());
                let rewritten = self.substitute_bytes(bytes, &location)?;
                let mut substituted = HeaderValue::from_bytes(&rewritten)
                    .map_err(|_| InvalidSubstitution::InvalidValue(location))?;
                substituted.set_sensitive(true);
                *value = substituted;
            }
        }
        Ok(())
    }

    fn substitute_bytes(
        &self,
        bytes: &[u8],
        location: &OccurrenceLocation,
    ) -> Result<Vec<u8>, InvalidSubstitution> {
        let mut result = Vec::with_capacity(bytes.len());
        let mut copied = 0;
        for (start, end) in stand_in_ranges(bytes) {
            let stand_in = std::str::from_utf8(&bytes[start..end]).expect("ASCII");
            let secret = self
                .values
                .get(stand_in)
                .ok_or_else(|| InvalidSubstitution::InvalidValue(location.clone()))?;
            result.extend_from_slice(&bytes[copied..start]);
            result.extend_from_slice(secret.as_bytes());
            copied = end;
        }
        result.extend_from_slice(&bytes[copied..]);
        Ok(result)
    }

    fn basic_header(
        &mut self,
        username: &[u8],
        password: &[u8],
        location: &OccurrenceLocation,
    ) -> Result<HeaderValue, InvalidSubstitution> {
        let username = self.substitute_bytes(username, location)?;
        let password = self.substitute_bytes(password, location)?;
        if username.contains(&b':') || username.iter().chain(&password).any(u8::is_ascii_control) {
            return Err(InvalidSubstitution::InvalidValue(location.clone()));
        }
        let mut credentials = username;
        credentials.push(b':');
        credentials.extend_from_slice(&password);
        let encoded = STANDARD.encode(credentials);
        let mut header = HeaderValue::from_str(&format!("Basic {encoded}"))
            .map_err(|_| InvalidSubstitution::InvalidValue(location.clone()))?;
        header.set_sensitive(true);
        self.encoded_credential = Some(encoded);
        Ok(header)
    }

    /// Drops text containing a substituted value or a complete generated Basic credential,
    /// including percent-encoded forms. Transport errors can echo a URI or header.
    pub fn redact_error(&self, error: ErrorCode) -> ErrorCode {
        if self.values.is_empty() {
            return error;
        }
        let leaks = |text: &Option<String>| {
            text.as_deref().is_some_and(|text| {
                self.values
                    .values()
                    .chain(self.encoded_credential.iter())
                    .any(|value| {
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
            Ok(_) => unreachable!("a host client resolution"),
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
            Ok(_) => unreachable!("a host client resolution"),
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
    let ErrorCode::InternalError(message) =
        InvalidSubstitution::InvalidValue(location).error_code()
    else {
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
    use golem_common::model::oplog::payload::types::SerializableHttpMethod;
    use test_r::test;

    fn stand_in(seed: char) -> String {
        format!(
            "{STAND_IN_PREFIX}{}",
            seed.to_string().repeat(STAND_IN_HEX_LEN)
        )
    }

    fn head(headers: &[(&str, &str)], path_with_query: &str) -> SerializableP3HttpClientSend {
        let mut map: HashMap<String, Vec<Vec<u8>>> = HashMap::new();
        for (name, value) in headers {
            map.entry(name.to_string())
                .or_default()
                .push(value.as_bytes().to_vec());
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
    fn basic_auth_encoded_errors_are_redacted_and_debug_never_exposes_credentials() {
        let a = stand_in('a');
        for (authority, authorization, secret, encoded) in [
            (
                "api.example.com:443".to_string(),
                Some(format!("Basic {}", STANDARD.encode(format!("user:{a}")))),
                "xy",
                "dXNlcjp4eQ==",
            ),
            (
                "api.example.com:443".to_string(),
                Some(format!("Basic {}", STANDARD.encode(format!("{a}:pw")))),
                "bob",
                "Ym9iOnB3",
            ),
            (
                format!("user:{a}@api.example.com:443"),
                None,
                "x:y",
                "dXNlcjp4Onk=",
            ),
        ] {
            let mut values = SubstitutionValues::default();
            values.insert(a.clone(), secret.into());
            let mut request = Request::builder()
                .uri(format!("https://{authority}/"))
                .body(())
                .unwrap();
            if let Some(authorization) = authorization {
                request
                    .headers_mut()
                    .insert("authorization", authorization.parse().unwrap());
            }
            values.substitute_head(&mut request).unwrap();
            assert!(!format!("{values:?} {request:?}").contains(encoded));
            let values = std::sync::Arc::new(values);
            let shared = values.clone();
            assert!(matches!(
                shared.redact_error(ErrorCode::InternalError(Some(format!("header {encoded}")))),
                ErrorCode::InternalError(None)
            ));
            let escaped = encoded.replace('=', "%3D");
            assert!(matches!(
                values.redact_error(ErrorCode::InternalError(Some(escaped))),
                ErrorCode::InternalError(None)
            ));
            assert!(matches!(
                values.redact_error(ErrorCode::TlsAlertReceived(TlsAlertReceivedPayload {
                    alert_id: Some(42),
                    alert_message: Some(format!("header {encoded}"))
                })),
                ErrorCode::TlsAlertReceived(TlsAlertReceivedPayload {
                    alert_id: Some(42),
                    alert_message: None
                })
            ));
            assert!(
                matches!(values.redact_error(ErrorCode::InternalError(Some("connection reset".into()))), ErrorCode::InternalError(Some(text)) if text == "connection reset")
            );
        }
    }

    #[test]
    fn basic_auth_rewrites_either_field_with_fresh_padding_and_sensitive_headers() {
        let a = stand_in('a');
        for (credential, secret, expected) in [
            (format!("user:{a}"), "x", "Basic dXNlcjp4"),
            (format!("user:{a}"), "xy", "Basic dXNlcjp4eQ=="),
            (format!("user:{a}"), "x:y", "Basic dXNlcjp4Onk="),
            (format!("user:{a}"), "é", "Basic dXNlcjrDqQ=="),
            (format!("{a}:pw"), "bob", "Basic Ym9iOnB3"),
        ] {
            for (prefix, suffix) in [("", ""), (" ", " "), ("\t", "\t"), (" \t", " \t")] {
                let mut values = SubstitutionValues::default();
                values.insert(a.clone(), secret.into());
                let mut request = Request::builder()
                    .uri("https://api.example.com/p")
                    .header(
                        "authorization",
                        format!("{prefix}basic {}{suffix}", STANDARD.encode(&credential)),
                    )
                    .body(())
                    .unwrap();

                values.substitute_head(&mut request).unwrap();

                assert_eq!(request.headers()["authorization"], expected);
                assert!(request.headers()["authorization"].is_sensitive());
                assert_eq!(request.uri(), "https://api.example.com/p");
            }
        }
    }

    #[test]
    fn basic_auth_user_info_becomes_basic_and_cleans_both_authority_and_host() {
        let a = stand_in('a');
        let mut values = SubstitutionValues::default();
        values.insert(a.clone(), "x:y".into());
        let authority = format!("u+%2520:%67{}@Example.COM:8443", &a[1..]);
        let mut request = Request::builder()
            .uri(format!("https://{authority}/p?q=1"))
            .header("host", &authority)
            .body(())
            .unwrap();

        values.substitute_head(&mut request).unwrap();

        assert_eq!(request.uri(), "https://Example.COM:8443/p?q=1");
        assert_eq!(request.headers()["host"], "Example.COM:8443");
        assert_eq!(request.headers()["authorization"], "Basic dSslMjA6eDp5");
        assert!(request.headers()["authorization"].is_sensitive());
    }

    #[test]
    fn basic_auth_user_info_preserves_empty_fields_and_decodes_only_once() {
        let a = stand_in('a');
        let mut values = SubstitutionValues::default();
        values.insert(a.clone(), "bob".into());
        for (credentials, expected) in [
            (format!("{a}:pw"), "bob:pw"),
            (format!(":{a}"), ":bob"),
            (a.clone(), "bob:"),
            (format!("u+%2520:{a}%3A%2B%25"), "u+%20:bob:+%"),
        ] {
            let mut request = Request::builder()
                .uri(format!("https://{credentials}@api.example.com:443/"))
                .body(())
                .unwrap();
            values.substitute_head(&mut request).unwrap();
            let encoded = request.headers()["authorization"]
                .as_bytes()
                .strip_prefix(b"Basic ")
                .unwrap();
            assert_eq!(STANDARD.decode(encoded).unwrap(), expected.as_bytes());
            assert_eq!(request.uri(), "https://api.example.com:443/");
            assert_eq!(request.headers()["host"], "api.example.com:443");
        }
    }

    #[test]
    fn basic_auth_leaves_unrelated_header_bytes_unchanged() {
        let mut values = SubstitutionValues::default();
        for original in [
            "Basic dXNlcjpwdw==",
            "basic   dXNlcjpwdw==",
            " \tbasIC   dXNlcjpwdw== \t",
            "Basic Zh==",
            "Basic Zh== \t",
            "Basic !!!",
            "Basic !!! \t",
        ] {
            let mut request = Request::builder()
                .uri("https://api.example.com/")
                .header("authorization", original)
                .body(())
                .unwrap();
            values.substitute_head(&mut request).unwrap();
            assert_eq!(request.headers()["authorization"], original);
            assert!(!request.headers()["authorization"].is_sensitive());
        }
    }

    #[test]
    fn basic_auth_rejects_ambiguous_or_invalid_credentials_without_partial_rewrite() {
        let a = stand_in('a');
        for (credential, secret) in [
            (format!("{a}:pw"), "a:b"),
            (format!("user:{a}"), "a\r\nb"),
            (format!("user:{a}"), "a\0b"),
            (format!("user:{a}"), "a\u{7f}b"),
            (a.clone(), "x"),
        ] {
            let mut values = SubstitutionValues::default();
            values.insert(a.clone(), secret.into());
            let mut request = Request::builder()
                .uri(format!("https://api.example.com/{a}"))
                .header(
                    "authorization",
                    format!("Basic {}", STANDARD.encode(credential)),
                )
                .body(())
                .unwrap();
            let original_uri = request.uri().clone();
            let original_headers = request.headers().clone();
            assert_eq!(
                values.substitute_head(&mut request),
                Err(InvalidSubstitution::InvalidValue(
                    OccurrenceLocation::BasicHeader
                ))
            );
            assert_eq!(request.uri(), &original_uri);
            assert_eq!(request.headers(), &original_headers);
        }
        let mut values = SubstitutionValues::default();
        values.insert(a.clone(), "x".into());
        for (authority, method, authorization) in [
            (
                format!("user:{a}@api.example.com:443"),
                Method::CONNECT,
                None,
            ),
            (
                format!("user:{a}@api.example.com:443"),
                Method::CONNECT,
                Some("Bearer literal"),
            ),
            (
                format!("user:{a}%zz@api.example.com:443"),
                Method::GET,
                None,
            ),
            (
                format!("user%3Aname:{a}@api.example.com:443"),
                Method::GET,
                None,
            ),
            (
                format!("user%00:{a}@api.example.com:443"),
                Method::GET,
                None,
            ),
            (
                format!("user:{a}%7F@api.example.com:443"),
                Method::GET,
                None,
            ),
        ] {
            let mut request = Request::builder()
                .method(method)
                .uri(format!("https://{authority}/"))
                .header("x-key", &a)
                .body(())
                .unwrap();
            if let Some(authorization) = authorization {
                request
                    .headers_mut()
                    .insert("authorization", authorization.parse().unwrap());
            }
            let original_uri = request.uri().clone();
            let original_headers = request.headers().clone();
            assert_eq!(
                values.substitute_head(&mut request),
                Err(InvalidSubstitution::InvalidValue(
                    OccurrenceLocation::UserInfo
                ))
            );
            assert_eq!(request.uri(), &original_uri);
            assert_eq!(request.headers(), &original_headers);
        }
        values.insert(a.clone(), "user\0name".into());
        let mut request = Request::builder()
            .uri(format!("https://{a}:password@api.example.com:443/"))
            .body(())
            .unwrap();
        assert_eq!(
            values.substitute_head(&mut request),
            Err(InvalidSubstitution::InvalidValue(
                OccurrenceLocation::UserInfo
            ))
        );
        values.insert(a.clone(), "x".into());
        let mut request = Request::builder()
            .uri("https://api.example.com/")
            .header(
                "authorization",
                format!("Basic {}", STANDARD.encode(format!("user:{a}"))),
            )
            .header("authorization", "Bearer literal")
            .body(())
            .unwrap();
        assert_eq!(
            values.substitute_head(&mut request),
            Err(InvalidSubstitution::InvalidValue(
                OccurrenceLocation::BasicHeader
            ))
        );
    }

    #[test]
    fn raw_user_info_authorization_conflict_is_explicit_and_atomic() {
        let a = stand_in('a');
        let mut values = SubstitutionValues::default();
        values.insert(a.clone(), "valid-password".into());
        let mut request = Request::builder()
            .uri(format!("https://user:{a}@api.example.com:443/"))
            .header("authorization", "Bearer literal")
            .header("x-key", &a)
            .body(())
            .unwrap();
        let original_uri = request.uri().clone();
        let original_headers = request.headers().clone();

        let error = values.substitute_head(&mut request).unwrap_err();

        assert_eq!(error, InvalidSubstitution::ConflictingAuthorization);
        assert!(matches!(
            error.error_code(),
            ErrorCode::InternalError(Some(text))
                if text == "URL user info conflicts with Authorization header"
        ));
        assert_eq!(request.uri(), &original_uri);
        assert_eq!(request.headers(), &original_headers);
    }

    #[test]
    fn basic_auth_substitutes_once_and_never_substitutes_the_generated_host() {
        let a = stand_in('a');
        let b = stand_in('b');
        let mut values = SubstitutionValues::default();
        values.insert(a.clone(), b.clone());
        values.insert(b.clone(), "must-not-appear".into());
        let mut request = Request::builder()
            .uri(format!("https://user:{a}@api.example.com:443/"))
            .header("host", format!("user:{a}@api.example.com:443"))
            .body(())
            .unwrap();
        values.substitute_head(&mut request).unwrap();
        assert_eq!(
            STANDARD
                .decode(
                    request.headers()["authorization"]
                        .as_bytes()
                        .strip_prefix(b"Basic ")
                        .unwrap()
                )
                .unwrap(),
            format!("user:{b}").as_bytes()
        );
        let mut request = Request::builder()
            .uri(format!("https://{a}:443/"))
            .header("host", format!("{a}:443"))
            .header("x-key", &a)
            .body(())
            .unwrap();
        values.substitute_head(&mut request).unwrap();
        assert_eq!(request.uri().host(), Some(a.as_str()));
        assert_eq!(request.headers()["host"], format!("{a}:443"));
        assert_eq!(request.headers()["x-key"], b);
    }

    #[test]
    fn basic_auth_http_target_strips_only_eligible_user_info_and_preserves_destination() {
        let a = stand_in('a');
        for (authority, expected_host, expected_port) in [
            (format!("user:{a}@Example.COM.:8443"), "example.com", 8443),
            (
                format!("%67{}:pw@api.example.com:443", &a[1..]),
                "api.example.com",
                443,
            ),
            (format!("{a}@api.example.com"), "api.example.com", 443),
        ] {
            let mut request = head(&[], "/p?q=1");
            request.authority = Some(authority);
            let target = http_target(&request).unwrap();
            assert_eq!(
                (target.host.as_str(), target.port),
                (expected_host, expected_port)
            );
            assert_eq!(target.scheme, "https");
            assert_eq!(target.path, "/p");
        }
        for (authority, path) in [
            ("user:pw@api.example.com:443".to_string(), "/".to_string()),
            ("user:pw@api.example.com:443".to_string(), format!("/{a}")),
            (
                format!("user:{a}@other@api.example.com:443"),
                "/".to_string(),
            ),
        ] {
            let mut request = head(&[], &path);
            request.authority = Some(authority);
            assert!(http_target(&request).is_err());
        }
        assert!(
            golem_common::model::card::network_target::http_target("ftp://api.example.com/")
                .is_err()
        );
        assert!(
            golem_common::model::card::network_target::websocket_target(&format!(
                "wss://user:{a}@api.example.com:443/"
            ))
            .is_err()
        );
    }

    #[test]
    fn http_targets_require_a_nonempty_authority() {
        for authority in [
            None,
            Some(String::new()),
            Some(format!("user:{}@", stand_in('a'))),
        ] {
            for path in [
                None,
                Some(""),
                Some("/api.example.com/p"),
                Some("//api.example.com/p"),
            ] {
                let mut request = head(&[], "/");
                request.authority = authority.clone();
                request.path_with_query = path.map(str::to_string);
                assert_eq!(
                    http_target(&request),
                    Err(NetworkTargetError::InvalidUrl(
                        "outgoing HTTP target".into()
                    )),
                    "a path must not supply the destination when the authority is {authority:?}"
                );
            }
        }
        for path in [None, Some("")] {
            let mut request = head(&[], "/");
            request.path_with_query = path.map(str::to_string);
            let target = http_target(&request).unwrap();
            assert_eq!(target.host, "api.example.com");
            assert_eq!(target.port, 443);
            assert_eq!(target.path, "/");
        }
    }

    #[test]
    fn http_targets_preserve_long_builder_created_requests() {
        let credential_authority = format!("user:{}@127.0.0.1:8080", stand_in('a'));
        for authority in ["127.0.0.1:8080", credential_authority.as_str()] {
            for total_len in [65_534, 65_535, 65_630] {
                if total_len == 65_630 && authority == "127.0.0.1:8080" {
                    continue;
                }
                let path = format!(
                    "/{}",
                    "x".repeat(total_len - "http://".len() - authority.len() - 1)
                );
                let uri = Uri::builder()
                    .scheme("http")
                    .authority(authority)
                    .path_and_query(path.as_str())
                    .build()
                    .unwrap();
                assert_eq!(uri.to_string().len(), total_len);
                let mut request = head(&[], uri.path_and_query().unwrap().as_str());
                request.scheme = Some(SerializableP3HttpScheme::Http);
                request.authority = Some(uri.authority().unwrap().to_string());
                let target = http_target(&request).unwrap();
                assert_eq!(target.scheme, "http");
                assert_eq!(target.host, "127.0.0.1");
                assert_eq!(target.port, 8080);
                assert_eq!(target.path, path);
            }
        }
    }

    #[test]
    fn basic_auth_malformed_user_info_is_discovered_and_authorized_but_refused_preflight() {
        let a = stand_in('a');
        for credentials in [
            format!("user:{a}%"),
            format!("user:{a}%2"),
            format!("u%zz:{a}"),
            format!("user:{a}%z2"),
        ] {
            let mut recorded = head(&[], "/p?q=1");
            recorded.authority = Some(format!("{credentials}@api.example.com:8443"));
            assert_eq!(
                scan_request_head(&recorded),
                vec![StandInOccurrence {
                    location: OccurrenceLocation::UserInfo,
                    stand_in: a.clone(),
                }]
            );
            let uri = format!("https://{credentials}@api.example.com:8443/p?q=1");
            let target = http_target(&recorded).unwrap();
            assert_eq!(target.host, "api.example.com");
            assert_eq!(target.port, 8443);
            let mut values = SubstitutionValues::default();
            values.insert(a.clone(), "valid-password".into());
            let mut request = Request::builder().uri(uri).body(()).unwrap();
            let original = request.uri().clone();
            assert_eq!(
                values.substitute_head(&mut request),
                Err(InvalidSubstitution::InvalidValue(
                    OccurrenceLocation::UserInfo
                ))
            );
            assert_eq!(request.uri(), &original);
            assert!(request.headers().is_empty());
        }
    }

    #[test]
    fn basic_auth_scan_records_decoded_credentials_and_user_info_without_host_tokens() {
        let a = stand_in('a');
        let b = stand_in('b');
        for (prefix, suffix) in [("", ""), (" ", " "), ("\t", "\t"), (" \t", " \t")] {
            let mut request = head(
                &[(
                    "Authorization",
                    &format!(
                        "{prefix}bAsIc {}{suffix}",
                        STANDARD.encode(format!("{a}:{b}"))
                    ),
                )],
                "/",
            );
            request.authority = Some(format!("%67{}:{b}@{a}:443", &a[1..]));

            assert_eq!(
                scan_request_head(&request),
                vec![
                    StandInOccurrence {
                        location: OccurrenceLocation::UserInfo,
                        stand_in: a.clone()
                    },
                    StandInOccurrence {
                        location: OccurrenceLocation::UserInfo,
                        stand_in: b.clone()
                    },
                    StandInOccurrence {
                        location: OccurrenceLocation::BasicHeader,
                        stand_in: a.clone()
                    },
                    StandInOccurrence {
                        location: OccurrenceLocation::BasicHeader,
                        stand_in: b.clone()
                    },
                ]
            );
        }
    }

    #[test]
    fn basic_auth_scan_rejects_non_http_whitespace() {
        let encoded = STANDARD.encode(format!("user:{}", stand_in('a')));
        let mut headers = vec![
            format!("Basic\t{encoded}"),
            format!("Basic {}\t{}", &encoded[..4], &encoded[4..]),
        ];
        for whitespace in ["\r", "\n", "\u{b}", "\u{c}"] {
            headers.extend([
                format!("{whitespace}Basic {encoded}"),
                format!("Basic {whitespace}{encoded}"),
                format!("Basic {encoded}{whitespace}"),
            ]);
        }
        for header in headers {
            assert!(scan_request_head(&head(&[("authorization", &header)], "/")).is_empty());
        }
    }

    #[test]
    fn basic_auth_scan_preserves_token_boundaries_and_ignores_other_schemes() {
        let a = stand_in('a');
        let request = head(
            &[
                (
                    "authorization",
                    &format!("Basic {}", STANDARD.encode(format!("x{a}:{a}0"))),
                ),
                (
                    "authorization",
                    &format!("Digest {}", STANDARD.encode(format!("user:{a}"))),
                ),
                ("x-encoded", &STANDARD.encode(format!("user:{a}"))),
                ("authorization", "Basic !!!"),
            ],
            "/",
        );
        assert!(scan_request_head(&request).is_empty());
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
            Err(InvalidSubstitution::InvalidValue(
                OccurrenceLocation::Header("authorization".into())
            ))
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
            Err(InvalidSubstitution::InvalidValue(OccurrenceLocation::Path))
        );
        assert_eq!(
            values.substitute_head(&mut connect(&format!("/?key={a}"))),
            Err(InvalidSubstitution::InvalidValue(OccurrenceLocation::Query))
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

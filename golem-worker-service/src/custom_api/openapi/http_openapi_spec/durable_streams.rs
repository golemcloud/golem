// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1 (the "License");
// you may obtain a copy at http://license.golem.cloud/LICENSE.

use super::super::route_schema::StreamSlotSchema;
use super::super::schema_mapping::render_output_schema;
use super::*;
use golem_service_base::custom_api::{
    AgentSelection, DurableStreamRepresentation, MethodParameter,
};

const OFFSET: &str = "GolemDSOffset";
const READ_OFFSET: &str = "GolemDSReadOffset";
const SESSION: &str = "GolemDSSessionId";
const FORK: &str = "GolemDSForkName";
const STREAM_ERROR: &str = "GolemDSStreamError";
const TERMINAL: &str = "GolemDSStreamTerminal";
const OUTCOME: &str = "GolemDSInvocationOutcome";
const MANIFEST: &str = "GolemDSManifest";
const PROBLEM: &str = "GolemDSProblem";
const CONFLICT: &str = "GolemDSIdempotencyKeyConflict";
const EXPIRED: &str = "GolemDSIdempotencyKeyExpired";

pub(super) fn emit(
    route: &RichCompiledRoute,
    schema: &RouteSchema,
    graph: &SchemaGraph,
    components: &mut Map<String, Value>,
    security_schemes: &mut Map<String, Value>,
    paths: &mut BTreeMap<String, Map<String, Value>>,
    public_origin: &str,
) -> Result<(), String> {
    let RichRouteBehaviour::CallAgent(behaviour) = &route.behavior else {
        unreachable!()
    };
    let call = schema
        .call_agent
        .as_ref()
        .ok_or("DS route schema missing")?;
    let slots = call.stream_slots.as_ref().ok_or("DS slots missing")?;
    let policy = behaviour
        .durable_streams
        .as_ref()
        .ok_or("Durable Streams route policy missing")?;
    add_components(components)?;
    let base = render_full_path(&route.path);
    let mut session_name = "session".to_string();
    while call.path_params.iter().any(|p| p.name == session_name) {
        session_name.insert_str(0, "ds_");
    }
    let session_path = format!(
        "{}/invocations/{{{session_name}}}",
        base.trim_end_matches('/')
    );
    let url_bound = behaviour.method_parameters.iter().all(|p| {
        matches!(
            p,
            MethodParameter::Path { .. } | MethodParameter::Query { .. }
        )
    });
    let mut creation_parameters = Vec::new();
    add_route_parameters(route, schema, graph, components, &mut creation_parameters)?;
    let creation_body = build_request_body(
        &schema.request_body,
        graph,
        components,
        &mut creation_parameters,
    )?;
    let identity_parameter = match &behaviour.agent_selection {
        AgentSelection::Query { name } => {
            let index = creation_parameters
                .iter()
                .position(|p| p["in"] == "query" && p["name"] == name.as_str())
                .expect("Lowered agent ID query selector is missing");
            Some(creation_parameters.remove(index))
        }
        _ => None,
    };
    let path_parameters: Vec<_> = creation_parameters
        .iter()
        .filter(|p| p["in"] == "path")
        .cloned()
        .collect();
    let mut session_parameters = path_parameters.clone();
    session_parameters.push(path_parameter(&session_name, reference(SESSION)));
    let mut operation = |path: &str,
                         method: &str,
                         label: &str,
                         mut parameters: Vec<Value>,
                         body: Option<Value>,
                         responses: Value,
                         slot: Option<&StreamSlotSchema>|
     -> Result<(), String> {
        if let Some(selector) = &identity_parameter {
            parameters.push(selector.clone());
        }
        let mut op = json!({
            "operationId": format!("{}-{}-{}-{}", behaviour.agent_type.0, behaviour.method_name, method, hex_path(path)),
            "summary": label,
            "parameters": parameters,
            "responses": responses,
        });
        if let Some(description) = &behaviour.method_description {
            op["description"] = json!(description);
        }
        if let Some(slot) = slot.filter(|_| method == "put") {
            let media = &slot.content_type;
            let contract = if body.is_some() {
                format!(
                    "Stream-Forked-From must be a same-server path in this route family. The optional initial body must be {media}."
                )
            } else {
                format!(
                    "Body must be empty. Content-Type is optional; when supplied it must be {media}."
                )
            };
            op["description"] = json!(
                format!(
                    "{}\n\n{contract}",
                    behaviour.method_description.as_deref().unwrap_or_default()
                )
                .trim()
            );
        }
        op["x-golem-route-mode"] = json!(behaviour.route_mode.as_str());
        op["security"] = build_security(&route.security, security_schemes, public_origin)?;
        if let Some(body) = body {
            op["requestBody"] = body;
        }
        let item = paths.entry(path.into()).or_default();
        item.insert(
            "x-golem-route-mode".into(),
            json!(behaviour.route_mode.as_str()),
        );
        if let Some(slot) = slot {
            item.insert("x-golem-stream-slot".into(), json!({
                "name": slot.public_name,
                "content-type": slot.content_type,
                "representation": if slot.representation == DurableStreamRepresentation::Bytes { "bytes" } else { "json" },
                "direction": if slot.writable { "input" } else { "output" },
                "element-schema-ref": format!("#/components/schemas/{}", slot_component(&base, &slot.public_name)),
            }));
        }
        insert_operation(item, method, op)
    };

    let mut create_responses = responses(
        &[("201", "Session created"), ("400", "Invalid arguments")],
        false,
    );
    create_responses["201"]["headers"] =
        json!({"Location": header("Created session URL", string_schema())});
    add_invocation_response_headers(&mut create_responses);
    let mut create_parameters = creation_parameters.clone();
    create_parameters.extend(expiry_parameters());
    operation(
        &base,
        "put",
        "create-session",
        create_parameters,
        creation_body.clone(),
        create_responses,
        None,
    )?;
    let mut parameters = creation_parameters.clone();
    parameters.push(path_parameter(&session_name, reference(SESSION)));
    parameters.extend(expiry_parameters());
    let mut ensure_responses = responses(
        &[
            ("201", "Session created"),
            ("200", "Existing invocation"),
            ("400", "Invalid arguments"),
        ],
        false,
    );
    add_idempotency_key_conflict(&mut ensure_responses);
    ensure_responses["409"] = json!({
        "description": "The session expired; its session ID is never used again",
        "content": {"application/problem+json": {"schema": reference(EXPIRED)}},
    });
    add_invocation_response_headers(&mut ensure_responses);
    operation(
        &session_path,
        "put",
        "ensure-session",
        parameters,
        creation_body,
        ensure_responses,
        None,
    )?;
    for method in ["get", "head"] {
        let mut r = responses(
            &[(
                "200",
                "Session metadata with application/json Content-Type; HEAD has no body",
            )],
            false,
        );
        r["200"]["headers"] = json!({"Stream-Closed": header("Present as true only when all slots are closed or deleted; otherwise omitted", json!({"type":"string","enum":["true"]})), "Cache-Control": header("Session metadata is not cached", string_schema())});
        if method == "head" {
            add_expiry_response_headers(&mut r["200"]["headers"]);
        }
        if method == "get" {
            r["200"]["content"] = json!({"application/json":{"schema":reference(MANIFEST)}});
        }
        operation(
            &session_path,
            method,
            &format!("{method}-session"),
            session_parameters.clone(),
            None,
            r,
            None,
        )?;
    }
    if policy.allow_invocation_delete {
        let mut cancel = responses(
            &[(
                "204",
                "Open streams cooperatively cancelled; history retained. Does not interrupt agent execution.",
            )],
            false,
        );
        cancel["204"]["description"] = json!(
            "Open streams cooperatively cancelled; repeated cancellation succeeds. Does not interrupt agent execution."
        );
        operation(
            &session_path,
            "delete",
            "cancel-session",
            session_parameters.clone(),
            None,
            cancel,
            None,
        )?;
    }

    let mut fork_name = "fork".to_string();
    while call.path_params.iter().any(|p| p.name == fork_name) {
        fork_name.insert_str(0, "ds_");
    }
    let fork_session_path = format!(
        "{}/forks/{{{fork_name}}}/invocations/{{{session_name}}}",
        base.trim_end_matches('/')
    );
    let mut fork_parameters = session_parameters.clone();
    fork_parameters.push(path_parameter(&fork_name, reference(FORK)));
    for method in ["get", "head"] {
        let mut r = responses(&[("200", "Fork manifest and immutable fork point")], false);
        r["200"]["headers"] = json!({"Stream-Closed": header("Present as true only when all slots are closed or deleted; otherwise omitted", json!({"type":"string","enum":["true"]})), "Cache-Control": header("Session metadata is not cached", string_schema())});
        if method == "head" {
            add_expiry_response_headers(&mut r["200"]["headers"]);
        }
        if method == "get" {
            r["200"]["content"] = json!({"application/json":{"schema":reference(MANIFEST)}});
        }
        operation(
            &fork_session_path,
            method,
            &format!("{method}-fork"),
            fork_parameters.clone(),
            None,
            r,
            None,
        )?;
    }

    for slot in slots {
        let element = render_output_schema(graph, &slot.element, components)?;
        insert_component(
            components,
            &slot_component(&base, &slot.public_name),
            element.clone(),
        )?;
        let path = format!(
            "{session_path}/streams/{}",
            slot.public_name.replace('$', "%24")
        );
        let fork_path = format!(
            "{fork_session_path}/streams/{}",
            slot.public_name.replace('$', "%24")
        );
        let media = &slot.content_type;
        let data_schema = if slot.representation == DurableStreamRepresentation::Bytes {
            arbitrary_binary_schema()
        } else {
            json!({"type":"array", "items": element})
        };
        let mut parameters = session_parameters.clone();
        parameters.extend(expiry_parameters());
        if url_bound {
            parameters.extend(
                creation_parameters
                    .iter()
                    .filter(|p| p["in"] != "path")
                    .cloned(),
            );
        }
        let mut r = responses(
            &[
                ("201", "Session and slot created"),
                ("200", "Existing slot"),
                (
                    "400",
                    "Body must be empty; optional Content-Type must match the slot. Lazy creation requires all method arguments in the URL",
                ),
                ("409", "Content type mismatch or tombstoned slot"),
            ],
            false,
        );
        if url_bound {
            r["409"] = json!({
                "description": "Content type mismatch, tombstoned slot, or expired session. Only an expired session has a body.",
                "content": {"application/problem+json": {"schema": reference(EXPIRED)}},
            });
            add_idempotency_key_conflict(&mut r);
        }
        for code in ["201", "200"] {
            r[code]["headers"] = metadata_headers(false, true);
        }
        add_invocation_response_headers(&mut r);
        operation(
            &path,
            "put",
            &format!("ensure-{}", slot.public_name),
            parameters,
            None,
            r,
            Some(slot),
        )?;
        let mut r = responses(
            &[("200", "Stream metadata"), ("410", "Slot deleted")],
            false,
        );
        r["200"]["headers"] = metadata_headers(false, true);
        for (path, parameters) in [(&path, &session_parameters), (&fork_path, &fork_parameters)] {
            operation(
                path,
                "head",
                &format!("head-{}", slot.public_name),
                parameters.clone(),
                None,
                r.clone(),
                Some(slot),
            )?;
        }
        let mut parameters = session_parameters.clone();
        parameters.push(query_parameter("offset", false, reference(READ_OFFSET)));
        parameters.push(query_parameter(
            "live",
            false,
            json!({"type":"string","enum":["long-poll","sse"]}),
        ));
        parameters.push(query_parameter(
            "cursor",
            false,
            json!({"type":"integer","minimum":0,"maximum":u64::MAX - 180}),
        ));
        parameters.push(header_parameter("If-None-Match", false, string_schema()));
        let mut r = responses(
            &[
                (
                    "200",
                    "Catch-up or live data; SSE emits data arrays or base64 byte batches, followed by control events with streamNextOffset and upToDate. Control has streamClosed: true at EOF, otherwise string streamCursor. At the EOF of a cancelled stream, control also has streamCancelled: true.",
                ),
                ("204", "Long-poll reached EOF or timed out without items"),
                ("304", "Closed stream matches If-None-Match"),
                ("400", "Invalid offset, live mode or cursor"),
                ("410", "Slot deleted"),
                (
                    "429",
                    "Gateway live-reader admission or catch-up rate limit exceeded",
                ),
            ],
            false,
        );
        r["200"]["content"] = json!({media: {"schema":data_schema}, "text/event-stream":{"schema":{"type":"string"}}});
        for code in ["200", "204", "304"] {
            r[code]["headers"] = metadata_headers(true, false);
        }
        for path in [&path, &fork_path] {
            let mut parameters = parameters.clone();
            if path == &fork_path {
                parameters.push(path_parameter(&fork_name, reference(FORK)));
            }
            operation(
                path,
                "get",
                &format!("read-{}", slot.public_name),
                parameters,
                None,
                r.clone(),
                Some(slot),
            )?;
        }
        if slot.allow_stream_delete {
            for (path, parameters) in [(&path, &session_parameters), (&fork_path, &fork_parameters)]
            {
                operation(
                    path,
                    "delete",
                    &format!("delete-{}", slot.public_name),
                    parameters.clone(),
                    None,
                    responses(
                        &[
                            ("204", "Slot cancelled and tombstoned"),
                            ("410", "Slot already deleted"),
                        ],
                        false,
                    ),
                    Some(slot),
                )?;
            }
        }
        if slot.writable && slot.allow_external_writes {
            let mut parameters = session_parameters.clone();
            parameters.extend(expiry_parameters());
            if url_bound {
                parameters.extend(creation_parameters.iter().filter(|p| p["in"] != "path").cloned().map(|mut p| {
                    p["required"] = json!(false);
                    p["description"] = json!("Required according to the method schema only when this POST creates the session; ignored for an existing session.");
                    p
                }));
            }
            for name in [
                "Producer-Id",
                "Producer-Epoch",
                "Producer-Seq",
                "Stream-Closed",
            ] {
                let schema = match name {
                    "Producer-Id" => json!({"type":"string","minLength":1}),
                    "Stream-Closed" => {
                        json!({"type":"string","description":"Case-insensitive true closes atomically; other values are ignored."})
                    }
                    _ => json!({"type":"integer","minimum":0,"maximum":9007199254740991u64}),
                };
                let mut p = header_parameter(name, false, schema);
                p["description"] = json!(
                    "Supply all three Producer-* headers together or omit all. Retry with the same tuple after a lost response."
                );
                parameters.push(p);
            }
            let input = render_input_schema(graph, &slot.element, components)?;
            let append_schema = if slot.representation == DurableStreamRepresentation::Bytes {
                arbitrary_binary_schema()
            } else {
                json!({"anyOf":[{"allOf":[input.clone(), {"not":{"type":"array"}}]}, {"type":"array","minItems":1,"maxItems":4096,"items":input}]})
            };
            let body = json!({"required":false,"description":"Nonempty typed body requires its content type. JSON arrays flatten one level; array-valued messages require an outer batch. Empty body is valid only with Stream-Closed: true and ignores Content-Type. Create the session first if method arguments cannot all be supplied in the URL.","content":{media:{"schema":append_schema}}});
            let mut r = responses(
                &[
                    ("200", "Producer append accepted"),
                    (
                        "204",
                        "Ordinary append, duplicate producer append, or close accepted",
                    ),
                    ("400", "Invalid body or producer headers"),
                    ("403", "Producer epoch fenced"),
                    (
                        "409",
                        "Closed stream, content type mismatch or producer sequence gap",
                    ),
                    ("410", "Slot deleted"),
                    ("413", "Append body or message count exceeds limit"),
                    ("429", "Append rate limit exceeded"),
                ],
                true,
            );
            for code in ["200", "204", "403", "409"] {
                let mut headers = json!({});
                if code != "403" {
                    headers["Stream-Next-Offset"] = header(
                        "Next offset on success or closed-stream conflict",
                        reference(OFFSET),
                    );
                    headers["Stream-Closed"] = header(
                        "Present as true on closed success or closed-stream conflict; otherwise omitted",
                        json!({"type":"string","enum":["true"]}),
                    );
                }
                let producer_headers: &[&str] = match code {
                    "403" => &["Producer-Epoch"],
                    "409" => &["Producer-Expected-Seq", "Producer-Received-Seq"],
                    _ => &["Producer-Epoch", "Producer-Seq"],
                };
                for name in producer_headers {
                    headers[*name] = header(
                        "Producer outcome; present when applicable",
                        json!({"type":"integer","minimum":0,"maximum":9007199254740991u64}),
                    );
                }
                r[code]["headers"] = headers;
            }
            for path in [&path, &fork_path] {
                let mut parameters = parameters.clone();
                if path == &fork_path {
                    parameters.retain(|p| p["in"] == "path" || p["in"] == "header");
                    parameters.push(path_parameter(&fork_name, reference(FORK)));
                }
                let mut responses = r.clone();
                if path != &fork_path && url_bound {
                    responses["400"]["description"] = json!(
                        "Invalid body or producer headers, or an expiry header on an existing session. Error responses may be bodyless."
                    );
                    responses["409"]["description"] = json!(
                        "Closed stream, content type mismatch, producer sequence gap, or a lazy creation that names an expired session. Only an expired session has a body."
                    );
                    responses["409"]["content"] =
                        json!({"application/problem+json": {"schema": reference(EXPIRED)}});
                    add_idempotency_key_conflict(&mut responses);
                    add_invocation_response_headers(&mut responses);
                } else {
                    // Only a request that creates the session sets its expiry policy.
                    parameters.retain(|p| {
                        !matches!(p["name"].as_str(), Some("Stream-TTL" | "Stream-Expires-At"))
                    });
                }
                operation(
                    path,
                    "post",
                    &format!("append-{}", slot.public_name),
                    parameters,
                    Some(body.clone()),
                    responses,
                    Some(slot),
                )?;
            }
        }
        let mut create_fork_parameters = fork_parameters.clone();
        create_fork_parameters.extend(expiry_parameters());
        create_fork_parameters.extend([
            header_parameter("Stream-Forked-From", true, string_schema()),
            header_parameter("Stream-Fork-Offset", false, reference(OFFSET)),
            header_parameter(
                "Stream-Fork-Sub-Offset",
                false,
                json!({"type":"integer","minimum":0}),
            ),
            header_parameter("Stream-Closed", false, json!({"type":"boolean"})),
        ]);
        let fork_body = json!({"required":false,"content":{media:{"schema":if slot.representation == DurableStreamRepresentation::Bytes { arbitrary_binary_schema() } else { json!({"type":"array","items":element}) }}}});
        let mut fork_responses = responses(
            &[
                ("201", "Fork created"),
                ("200", "Matching fork already exists"),
                (
                    "403",
                    "Initial body or Stream-Closed supplied for a read-only slot",
                ),
                (
                    "409",
                    "Fork configuration conflicts, target is tombstoned, or source is soft-deleted",
                ),
                ("413", "Fork copy or initial body exceeds its limit"),
                ("429", "Fork rate limited"),
            ],
            false,
        );
        for code in ["201", "200"] {
            fork_responses[code]["headers"] = metadata_headers(false, true);
            fork_responses[code]["headers"]["Location"] = header("Fork slot URL", string_schema());
        }
        fork_responses["429"]["headers"]["Retry-After"] =
            header("Retry delay in seconds, when available", string_schema());
        operation(
            &fork_path,
            "put",
            &format!("fork-{}", slot.public_name),
            create_fork_parameters,
            Some(fork_body),
            fork_responses,
            Some(slot),
        )?;
    }
    Ok(())
}

fn hex_path(path: &str) -> String {
    path.bytes().map(|b| format!("{b:02x}")).collect()
}

fn slot_component(base: &str, slot: &str) -> String {
    format!("GolemDSSlot_{}_{}", hex_path(base), hex_path(slot))
}

fn reference(name: &str) -> Value {
    json!({"$ref":format!("#/components/schemas/{name}")})
}
fn header(description: &str, schema: Value) -> Value {
    json!({"description":description,"schema":schema})
}

fn metadata_headers(read: bool, expiry: bool) -> Value {
    let mut headers = json!({
        "Stream-Next-Offset": header("Next read cursor", reference(OFFSET)),
        "Stream-Closed": header("Present as true only when closed (on reads only at EOF); otherwise omitted", json!({"type":"string","enum":["true"]})),
        "Stream-Cancelled": header("Cancellation terminal", json!({"type":"boolean"})),
        "Stream-Up-To-Date": header("Read reached current head", json!({"type":"boolean"})),
        "Cache-Control": header("Caching policy", string_schema()),
        "ETag": header("Stream entity tag", string_schema()),
    });
    if expiry {
        add_expiry_response_headers(&mut headers);
    }
    if read {
        headers["Stream-Cursor"] = header(
            "Long-poll collapsing cursor; SSE carries streamCursor in control events instead",
            string_schema(),
        );
        headers["Stream-SSE-Data-Encoding"] = header(
            "Present for byte-stream SSE data events",
            json!({"type":"string","enum":["base64"]}),
        );
    }
    headers
}

fn expiry_parameters() -> [Value; 2] {
    [
        header_parameter(
            "Stream-TTL",
            false,
            json!({"type":"string","pattern":"^(0|[1-9][0-9]*)$","description":"Sliding idle timeout in whole seconds. Mutually exclusive with Stream-Expires-At."}),
        ),
        header_parameter(
            "Stream-Expires-At",
            false,
            json!({"type":"string","format":"date-time","description":"Future absolute session expiry. Mutually exclusive with Stream-TTL."}),
        ),
    ]
}

fn add_expiry_response_headers(headers: &mut Value) {
    headers["Stream-TTL"] = header(
        "Configured sliding idle timeout in whole seconds",
        json!({"type":"string","pattern":"^(0|[1-9][0-9]*)$"}),
    );
    headers["Stream-Expires-At"] = header(
        "Configured absolute session expiry",
        json!({"type":"string","format":"date-time"}),
    );
}

fn add_idempotency_key_conflict(responses: &mut Value) {
    responses["422"] = json!({
        "description": "The session ID was already used for a different request",
        "content": {"application/problem+json": {"schema": reference(CONFLICT)}},
    });
}

fn responses(entries: &[(&str, &str)], problem: bool) -> Value {
    let mut result = json!({
        "400":{"description":"Invalid request, malformed expiry policy, or conflicting Stream-TTL and Stream-Expires-At headers"},
        "404":{"description":"Session or slot not found"},
        "503":{"description":"Executor unavailable","headers":{"Retry-After":header("Retry delay in seconds", string_schema())}},
    });
    for (code, description) in entries {
        result[*code] = json!({"description":description});
    }
    if problem {
        for code in ["400", "404", "413"] {
            if !result[code].is_null() {
                let description = result[code]["description"].as_str().unwrap();
                result[code]["description"] =
                    json!(format!("{description}. Error responses may be bodyless."));
                result[code]["content"] =
                    json!({"application/problem+json":{"schema":reference(PROBLEM)}});
            }
        }
    }
    result
}

fn insert_component(
    components: &mut Map<String, Value>,
    name: &str,
    schema: Value,
) -> Result<(), String> {
    if let Some(existing) = components.get(name) {
        if existing != &schema {
            return Err(format!("conflicting component schema {name}"));
        }
    } else {
        components.insert(name.into(), schema);
    }
    Ok(())
}

fn add_components(components: &mut Map<String, Value>) -> Result<(), String> {
    for (name, schema) in [
        (OFFSET, json!({"type":"string","pattern":"^[0-9a-f]{48}$"})),
        (
            READ_OFFSET,
            json!({"type":"string","pattern":"^([0-9a-f]{48}|-1|now)$","default":"-1"}),
        ),
        (
            SESSION,
            json!({"type":"string","format":"uuid","pattern":"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$"}),
        ),
        (
            FORK,
            json!({"type":"string","pattern":"^[A-Za-z0-9._-]{1,128}$"}),
        ),
        (
            PROBLEM,
            json!({"type":"object","required":["path","detail"],"properties":{"path":{"type":"string"},"detail":{"type":"string"}}}),
        ),
        (
            CONFLICT,
            json!({"type":"object","required":["error"],"properties":{
                "type":{"type":"string"},"status":{"type":"integer"},
                "error":{"type":"string","const":"idempotency-key-conflict"}
            }}),
        ),
        (
            EXPIRED,
            json!({"type":"object","required":["error"],"properties":{
                "type":{"type":"string"},"status":{"type":"integer"},
                "error":{"type":"string","const":"idempotency-key-expired"}
            }}),
        ),
        (
            STREAM_ERROR,
            json!({"oneOf":[
                {"type":"object","required":["kind","value"],"properties":{
                    "kind":{"const":"failed"},
                    "value":{"type":"object","required":["graph","value"],"properties":{"graph":{"type":"object"},"value":{}}}
                }},
                {"type":"object","required":["kind","message"],"properties":{"kind":{"const":"trapped"},"message":{"type":"string"}}},
                {"type":"object","required":["kind"],"properties":{"kind":{"const":"cancelled"}}},
                {"type":"object","required":["kind"],"properties":{"kind":{"const":"abandoned"}}},
                {"type":"object","required":["kind","message"],"properties":{"kind":{"const":"interrupted"},"message":{"type":"string"}}},
                {"type":"object","required":["kind","message"],"properties":{"kind":{"const":"resource-exhausted"},"message":{"type":"string"}}}
            ]}),
        ),
        (
            TERMINAL,
            json!({"oneOf":[
                {"type":"object","required":["kind"],"properties":{"kind":{"const":"finished"}}},
                {"type":"object","required":["kind","error"],"properties":{"kind":{"const":"failed"},"error":reference(STREAM_ERROR)}},
                {"type":"object","required":["kind"],"properties":{"kind":{"const":"consumer-cancelled"},"details":{"type":["string","null"]}}}
            ]}),
        ),
        (
            OUTCOME,
            json!({"oneOf":[
                {"type":"object","required":["kind"],"properties":{"kind":{"const":"completed"}}},
                {"type":"object","required":["kind","error"],"properties":{"kind":{"const":"failed"},"error":{"type":"string"}}}
            ]}),
        ),
        (
            MANIFEST,
            json!({"type":"object","required":["session","streams","closed","fork"],"properties":{
                "session":reference(SESSION),"closed":{"type":"boolean"},"streams":{"type":"array","items":{
                    "type":"object","required":["name","contentType","nextOffset","closed","cancelled","deleted"],"properties":{
                        "name":{"type":"string"},"contentType":{"type":"string"},"nextOffset":reference(OFFSET),
                        "closed":{"type":"boolean"},"cancelled":{"type":"boolean"},"deleted":{"type":"boolean"},
                        "terminal":reference(TERMINAL)
                    }
                }},"outcome":reference(OUTCOME),"fork":{"anyOf":[{"type":"object","required":["sourcePath","forkOffset","subOffset"],"properties":{
                    "sourcePath":{"type":"string"},"forkOffset":reference(OFFSET),"subOffset":{"type":"integer","minimum":0}
                }},{"type":"null"}]}
            }}),
        ),
    ] {
        insert_component(components, name, schema)?;
    }
    Ok(())
}

use golem_rust::agentic::{Config, ConfigValueError};
use golem_rust::bindings::golem::api::oplog::{
    AgentInvocation, OplogEntry, OplogIndex, PublicCaller, PublicOplogEntry, PublicPrincipal,
    enrich_oplog_entries,
};
use golem_rust::oplog_processor::exports::golem::api::oplog_processor::Guest as OplogProcessorGuest;
use golem_rust::oplog_processor::golem::agent::common::Principal;
use golem_rust::oplog_processor::golem::agent::invocation_context;
use golem_rust::schema::wit::wire::AgentId;
use golem_rust::secrets::GuestSecretHandle;
use golem_rust::wasip3::http::{client, types};
use golem_rust::wasip3::{wit_future, wit_stream};
use golem_rust::{
    ConfigSchema, FromSchema, Schema, agent_client, decode_schema_value, encode_schema_graph,
};
use uuid::Uuid;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

#[agent_client]
pub trait SecretHandleAgent {
    fn secret_handles(&self, additional: Vec<GuestSecretHandle>) -> Vec<GuestSecretHandle>;
}

async fn provider_handles(providers: &str) -> Result<Vec<GuestSecretHandle>, String> {
    let mut handles = Vec::new();
    for provider in providers.split(',') {
        let id = Uuid::parse_str(provider).map_err(|error| error.to_string())?;
        let client = SecretHandleAgentClient::get_by_id(&id.into())
            .await
            .map_err(|error| error.to_string())?;
        handles = client
            .secret_handles(handles)
            .await
            .map_err(|error| format!("{error:?}"))?
            .value;
    }
    Ok(handles)
}

async fn probe_secrets(providers: &str) -> Result<Vec<String>, String> {
    let handles = provider_handles(providers).await?;
    let expected = encode_schema_graph(
        &golem_rust::schema::try_into_schema_graph::<String>()
            .map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let mut values = Vec::with_capacity(handles.len());
    for handle in handles {
        let borrowed = handle
            .borrow_handle()
            .ok_or_else(|| "secret handle was transferred".to_string())?;
        let value =
            golem_rust::bindings::golem::secrets::reveal::reveal(&borrowed, expected.clone())
                .await
                .map_err(|error| format!("{error:?}"))?;
        let value = decode_schema_value(value).map_err(|error| error.to_string())?;
        values.push(String::from_value(&value).map_err(|error| error.to_string())?);
    }
    Ok(values)
}

/// Disguises the first provider handle and sends a GET to each comma-separated URL with the
/// stand-in in an `x-api-key` header, as an operator-authorized processor invocation. Returns
/// each status or failure.
async fn probe_egress(
    providers: &str,
    urls: &str,
) -> Result<Vec<Result<u16, ProbeFailure>>, String> {
    let handle = provider_handles(providers)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| "no secret provider handle".to_string())?;
    let secret = handle
        .take()
        .ok_or_else(|| "secret handle was transferred".to_string())?;
    let stand_in = golem_rust::bindings::golem::secrets::disguise::disguise(&secret)
        .await
        .map_err(|error| format!("disguise:{error:?}"))?;
    let mut results = Vec::new();
    for url in urls.split(',') {
        results.push(send_http_get(url, "x-api-key", &stand_in).await);
    }
    Ok(results)
}

const EGRESS_AUTH_PREFIX: &str = "golem-egress-auth: ";

/// Why one probe request failed.
#[derive(serde::Serialize)]
enum ProbeFailure {
    /// Golem refused the request's stand-in; `kind` is the egress-auth kind.
    EgressAuth { kind: String },
    /// Any other error, as its debug text.
    Other { error: String },
}

async fn send_http_get(url: &str, header: &str, value: &str) -> Result<u16, ProbeFailure> {
    let other = |error: String| ProbeFailure::Other { error };
    let headers = types::Fields::from_list(&[(header.to_string(), value.as_bytes().to_vec())])
        .map_err(|err| other(format!("invalid headers: {err:?}")))?;
    let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));
    let (request, transmit) = types::Request::new(headers, None, trailers_rx, None);
    request.set_method(&types::Method::Get).unwrap();
    set_request_uri(&request, url).map_err(other)?;
    let (send_result, _, _) = futures::join!(
        async { client::send(request).await },
        async { transmit.await },
        async { trailers_tx.write(Ok(None)).await }
    );
    let response = send_result.map_err(|error| match &error {
        types::ErrorCode::InternalError(Some(text)) if text.starts_with(EGRESS_AUTH_PREFIX) => {
            ProbeFailure::EgressAuth {
                kind: text[EGRESS_AUTH_PREFIX.len()..]
                    .split(": ")
                    .next()
                    .unwrap_or_default()
                    .to_string(),
            }
        }
        _ => other(format!("{error:?}")),
    })?;
    Ok(response.get_status_code())
}

/// Per-batch delivery record posted to the callback URL.
#[derive(serde::Serialize)]
struct BatchCallback {
    /// Source agent ID
    source_worker_id: String,
    /// Account that owns the agent
    account_id: String,
    /// Agent type of the source agent
    agent_type: Option<String>,
    /// Index of the first entry in this batch
    first_entry_index: u64,
    /// Number of entries in this batch
    entry_count: u64,
    /// Invocations observed in this batch (only AgentInvocationFinished entries)
    invocations: Vec<InvocationRecord>,
    /// Enriched durable host-call entries (Start/End/Cancelled) observed in this
    /// batch, derived from the output of `enrich-oplog-entries`
    durable_entries: Vec<DurableEntryRecord>,
    /// The caller that the processor runs this batch as
    caller: CallerRecord,
    secret_probe: Option<Result<Vec<String>, String>>,
    egress_probe: Option<Result<Vec<Result<u16, ProbeFailure>>, String>>,
    settings: Option<Settings>,
    initializer_config_denied: bool,
}

#[derive(serde::Serialize)]
struct CallerRecord {
    original: PrincipalRecord,
    immediate: PrincipalRecord,
}

/// A principal's kind, with the account ID of an account and the agent ID of an agent.
#[derive(serde::Serialize)]
struct PrincipalRecord {
    kind: String,
    account_id: Option<String>,
    agent_id: Option<String>,
}

impl From<Principal> for PrincipalRecord {
    fn from(principal: Principal) -> Self {
        let (kind, account_id, agent_id) = match principal {
            Principal::User(_) => ("user", None, None),
            Principal::Account(account) => (
                "account",
                Some(
                    Uuid::from_u64_pair(
                        account.account_id.uuid.high_bits,
                        account.account_id.uuid.low_bits,
                    )
                    .to_string(),
                ),
                None,
            ),
            Principal::Agent(agent) => (
                "agent",
                None,
                Some(
                    Uuid::from_u64_pair(
                        agent.agent_id.uuid.high_bits,
                        agent.agent_id.uuid.low_bits,
                    )
                    .to_string(),
                ),
            ),
            Principal::Tool(_) => ("tool", None, None),
            Principal::Anonymous => ("anonymous", None, None),
        };
        Self {
            kind: kind.to_string(),
            account_id,
            agent_id,
        }
    }
}

#[derive(serde::Serialize)]
struct InvocationRecord {
    oplog_index: u64,
    fn_name: String,
    /// The principal that started the chain, when the start was in this batch
    original_caller: Option<CallerRoleRecord>,
    /// The principal that made the call, when the start was in this batch
    immediate_caller: Option<CallerRoleRecord>,
}

/// One role of an invocation's caller, as `enrich-oplog-entries` shows it.
#[derive(Clone, serde::Serialize)]
struct CallerRoleRecord {
    /// "user", "account", "agent", "tool" or "anonymous"
    kind: String,
    /// The subject of the principal's pair; none for an anonymous principal
    subject: Option<String>,
}

impl CallerRoleRecord {
    fn new(principal: &PublicPrincipal) -> Self {
        let (kind, pair) = match principal {
            PublicPrincipal::User(user) => ("user", Some(&user.pair)),
            PublicPrincipal::Account(account) => ("account", Some(&account.pair)),
            PublicPrincipal::Agent(agent) => ("agent", Some(&agent.pair)),
            PublicPrincipal::Tool(tool) => ("tool", Some(&tool.pair)),
            PublicPrincipal::Anonymous => ("anonymous", None),
        };
        Self {
            kind: kind.to_string(),
            subject: pair.map(|pair| pair.subject.clone()),
        }
    }
}

/// An invocation whose start this processor saw, until its end.
struct StartedInvocation {
    fn_name: String,
    caller: Option<(CallerRoleRecord, CallerRoleRecord)>,
}

fn caller_roles(caller: &PublicCaller) -> Option<(CallerRoleRecord, CallerRoleRecord)> {
    Some((
        CallerRoleRecord::new(&caller.original),
        CallerRoleRecord::new(&caller.immediate),
    ))
}

/// Evidence of an enriched durable host-call entry, taken from the enriched
/// `public-oplog-entry` returned by the host's `enrich-oplog-entries` call.
#[derive(serde::Serialize)]
struct DurableEntryRecord {
    oplog_index: u64,
    /// "start", "end" or "cancelled"
    kind: String,
    /// The durable function name (present for `start` entries)
    function_name: Option<String>,
    /// The oplog index of the matching `start` entry (present for `end` and
    /// `cancelled` entries)
    start_index: Option<u64>,
    /// Whether the entry carried a typed-schema-value payload
    /// (`request`, `response` or `partial`)
    has_payload: bool,
}

thread_local! {
    static CURRENT_INVOCATIONS: RefCell<HashMap<String, StartedInvocation>> =
        RefCell::new(HashMap::new());
    static INITIALIZER_CONFIG_DENIED: Cell<bool> = const { Cell::new(false) };
}

struct OplogProcessorComponent;

#[derive(ConfigSchema)]
struct ProcessorConfig {
    #[config_schema(rename = "callback-url")]
    callback_url: Option<String>,
    #[config_schema(rename = "secret-provider")]
    secret_provider: Option<String>,
    #[config_schema(rename = "egress-probe-url")]
    egress_probe_url: Option<String>,
    #[config_schema(default = r#"{"batchLimit":11,"labels":["rust-default"]}"#)]
    settings: Option<Settings>,
}

#[derive(Schema, serde::Serialize)]
struct Settings {
    batch_limit: u32,
    labels: Vec<String>,
}

#[ctor::ctor]
fn probe_config_before_batch() {
    if std::env::var_os("PROBE_PROCESSOR_CONFIG_ON_INIT").is_some() {
        INITIALIZER_CONFIG_DENIED.set(matches!(
            Config::<ProcessorConfig>::new().get(),
            Err(ConfigValueError::PermissionDenied)
        ));
    }
}

impl OplogProcessorGuest for OplogProcessorComponent {
    fn describe_installation_config()
    -> golem_rust::oplog_processor::exports::golem::api::oplog_processor::InstallationConfigSchema
    {
        golem_rust::oplog_processor::installation_config_schema::<ProcessorConfig>()
    }

    async fn process(
        account_info: golem_rust::oplog_processor::exports::golem::api::oplog_processor::AccountInfo,
        agent_id: AgentId,
        metadata: golem_rust::oplog_processor::host::AgentMetadata,
        first_entry_index: OplogIndex,
        entries: Vec<OplogEntry>,
    ) -> Result<(), String> {
        if entries.is_empty() {
            return Ok(());
        }

        let ProcessorConfig {
            callback_url,
            secret_provider,
            egress_probe_url,
            settings,
        } = Config::new()
            .get()
            .map_err(|error| format!("failed reading processor config: {error:?}"))?;
        let (secret_probe, egress_probe) = match (secret_provider, egress_probe_url) {
            (Some(providers), Some(urls)) => (None, Some(probe_egress(&providers, &urls).await)),
            (Some(providers), None) => (Some(probe_secrets(&providers).await), None),
            (None, _) => (None, None),
        };

        let account_id = Uuid::from_u64_pair(
            account_info.account_id.uuid.high_bits,
            account_info.account_id.uuid.low_bits,
        );

        let source_agent_id =
            Uuid::from_u64_pair(agent_id.uuid.high_bits, agent_id.uuid.low_bits).to_string();

        let mut invocations: Vec<InvocationRecord> = Vec::new();
        let mut durable_entries: Vec<DurableEntryRecord> = Vec::new();

        let indexed_entries: Vec<(OplogIndex, OplogEntry)> = entries
            .into_iter()
            .enumerate()
            .map(|(idx, entry)| ((first_entry_index + (idx as u64)), entry))
            .collect();
        let entry_count = indexed_entries.len() as u64;
        let oplog_indexes: Vec<OplogIndex> = indexed_entries
            .iter()
            .map(|(oplog_index, _)| *oplog_index)
            .collect();
        let enriched_entries = enrich_oplog_entries(
            metadata.environment_id.clone(),
            metadata.agent_id.clone(),
            indexed_entries,
            metadata.component_revision,
        )
        .await
        .unwrap();
        for (oplog_index, entry) in oplog_indexes
            .iter()
            .zip(enriched_entries.iter().map(|entry| &entry.entry))
        {
            match entry {
                PublicOplogEntry::Start(params) => durable_entries.push(DurableEntryRecord {
                    oplog_index: *oplog_index,
                    kind: "start".to_string(),
                    function_name: Some(params.function_name.clone()),
                    start_index: None,
                    has_payload: params.request.is_some(),
                }),
                PublicOplogEntry::End(params) => durable_entries.push(DurableEntryRecord {
                    oplog_index: *oplog_index,
                    kind: "end".to_string(),
                    function_name: None,
                    start_index: Some(params.start_index),
                    has_payload: params.response.is_some(),
                }),
                PublicOplogEntry::Cancelled(params) => durable_entries.push(DurableEntryRecord {
                    oplog_index: *oplog_index,
                    kind: "cancelled".to_string(),
                    function_name: None,
                    start_index: Some(params.start_index),
                    has_payload: params.partial.is_some(),
                }),
                _ => {}
            }
            if let PublicOplogEntry::AgentInvocationStarted(params) = entry {
                let (function_name, caller) = match &params.invocation {
                    AgentInvocation::AgentInitialization(init_params) => (
                        "agent-initialization".to_string(),
                        caller_roles(&init_params.caller),
                    ),
                    AgentInvocation::AgentMethodInvocation(method_params) => (
                        method_params.method_name.clone(),
                        caller_roles(&method_params.caller),
                    ),
                    AgentInvocation::ExternalTool(tool_params) => (
                        "external-tool".to_string(),
                        caller_roles(&tool_params.caller),
                    ),
                    AgentInvocation::SaveSnapshot(snapshot_params) => (
                        "save-snapshot".to_string(),
                        caller_roles(&snapshot_params.caller),
                    ),
                    AgentInvocation::LoadSnapshot(snapshot_params) => (
                        "load-snapshot".to_string(),
                        caller_roles(&snapshot_params.caller),
                    ),
                    AgentInvocation::ProcessOplogEntries(process_params) => (
                        "process-oplog-entries".to_string(),
                        caller_roles(&process_params.caller),
                    ),
                    AgentInvocation::ManualUpdate(_) => ("manual-update".to_string(), None),
                    AgentInvocation::WebhookDelivery(delivery_params) => (
                        "webhook-delivery".to_string(),
                        caller_roles(&delivery_params.caller),
                    ),
                };
                CURRENT_INVOCATIONS.with(|ci| {
                    ci.borrow_mut().insert(
                        source_agent_id.clone(),
                        StartedInvocation {
                            fn_name: function_name,
                            caller,
                        },
                    );
                });
            } else if let PublicOplogEntry::AgentInvocationFinished(_params) = entry {
                let started = if let Some(started) =
                    CURRENT_INVOCATIONS.with(|ci| ci.borrow_mut().remove(&source_agent_id.clone()))
                {
                    started
                } else {
                    // AgentInvocationStarted was in a previous batch sent to a
                    // different plugin worker (e.g. shard reassignment / locality
                    // recovery spawned a new instance). Still record the invocation
                    // so we don't silently lose callbacks.
                    println!(
                        "AgentInvocationFinished without corresponding AgentInvocationStarted"
                    );
                    StartedInvocation {
                        fn_name: "unknown".to_string(),
                        caller: None,
                    }
                };
                let (original_caller, immediate_caller) = match started.caller {
                    Some((original, immediate)) => (Some(original), Some(immediate)),
                    None => (None, None),
                };

                invocations.push(InvocationRecord {
                    oplog_index: *oplog_index,
                    fn_name: started.fn_name,
                    original_caller,
                    immediate_caller,
                });
            }
        }

        if let Some(url) = callback_url {
            let caller = invocation_context::caller();
            let batch = BatchCallback {
                source_worker_id: source_agent_id,
                account_id: account_id.to_string(),
                agent_type: metadata.agent_type_name.clone(),
                first_entry_index,
                entry_count,
                invocations,
                durable_entries,
                caller: CallerRecord {
                    original: caller.original.into(),
                    immediate: caller.immediate.into(),
                },
                secret_probe,
                egress_probe,
                settings,
                initializer_config_denied: INITIALIZER_CONFIG_DENIED.get(),
            };
            let json = serde_json::to_string(&batch).map_err(|err| err.to_string())?;
            send_http_post(&url, json.into_bytes()).await?;
        }

        Ok(())
    }
}

async fn send_http_post(url: &str, body: Vec<u8>) -> Result<(), String> {
    let headers =
        types::Fields::from_list(&[("content-type".to_string(), b"application/json".to_vec())])
            .map_err(|err| format!("invalid headers: {err:?}"))?;

    let (mut body_tx, body_rx) = wit_stream::new();
    let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));

    let (request, transmit) = types::Request::new(headers, Some(body_rx), trailers_rx, None);
    request.set_method(&types::Method::Post).unwrap();
    set_request_uri(&request, url)?;

    let (send_result, transmit_result, ()) = futures::join!(
        async { client::send(request).await },
        async { transmit.await },
        async {
            let remaining = body_tx.write_all(body).await;
            assert!(remaining.is_empty());
            let _ = trailers_tx.write(Ok(None)).await;
            drop(body_tx);
        }
    );

    let response = send_result.map_err(|err| format!("HTTP transport error: {err:?}"))?;
    transmit_result.map_err(|err| format!("HTTP request body error: {err:?}"))?;
    drop(response);

    Ok(())
}

fn set_request_uri(request: &types::Request, url: &str) -> Result<(), String> {
    let uri: http::Uri = url
        .parse()
        .map_err(|err| format!("invalid callback URL {url}: {err}"))?;
    match uri.scheme_str() {
        Some("http") => request.set_scheme(Some(&types::Scheme::Http)).unwrap(),
        Some("https") => request.set_scheme(Some(&types::Scheme::Https)).unwrap(),
        Some(scheme) => return Err(format!("unsupported callback URL scheme: {scheme}")),
        None => return Err(format!("callback URL must include a scheme: {url}")),
    }

    let authority = uri
        .authority()
        .ok_or_else(|| format!("callback URL must include an authority: {url}"))?;
    let path_with_query = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
    let normalized_path_with_query;
    let path_with_query = if path_with_query.starts_with('?') {
        normalized_path_with_query = format!("/{path_with_query}");
        normalized_path_with_query.as_str()
    } else {
        path_with_query
    };

    request.set_authority(Some(authority.as_str())).unwrap();
    request.set_path_with_query(Some(path_with_query)).unwrap();

    Ok(())
}

golem_rust::oplog_processor::export_oplog_processor!(OplogProcessorComponent with_types_in golem_rust::oplog_processor);

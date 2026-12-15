use golem_rust::SchemaValue;
use golem_rust::agentic::{
    AgentInitiator, AgentInvocationResult, AgentStream, AgentTypeName, DirectAgentInput,
    EnrichedAgentMethod, EnrichedParameterSchema, ExclusiveAgent, ExtendedAgentConstructor,
    ExtendedAgentType, InvocationContext, ResolvedAgent, Schema, SnapshotData,
    SnapshotRestoreContext, custom_error, get_agent_id, get_agent_type_by_name,
    register_agent_initiator, register_agent_type,
};
use golem_rust::golem_agentic::golem::agent::common::{
    AgentMode, AgentType, AgentTypeKind, Snapshotting,
};
use golem_rust::golem_agentic::golem::agent::host::WasmRpc;
use golem_rust::schema::wit::{
    direct,
    wire::{AgentError, SchemaValueTree},
};

struct MethodFailure {
    count: i64,
    failed_once: bool,
    type_name: &'static str,
}

impl MethodFailure {
    fn new(type_name: &'static str) -> Self {
        Self {
            count: 0,
            failed_once: false,
            type_name,
        }
    }
    fn fail(&mut self) -> i64 {
        self.count += 7;
        self.count
    }
    fn value(&self) -> i64 {
        self.count
    }
    fn increment(&mut self) -> i64 {
        self.count += 1;
        self.count
    }
    fn declared_error(&self) -> Result<i64, String> {
        Err("declared error".into())
    }
    fn panic(&self) -> i64 {
        panic!("method panicked")
    }
}

// The Rust macro encodes Result as a declared value. Use the SDK's ExclusiveAgent
// error channel explicitly to distinguish it from a declared Result and a trap.
#[golem_rust::async_trait::async_trait(?Send)]
impl ExclusiveAgent for MethodFailure {
    fn get_agent_id(&self) -> golem_rust::AgentId {
        get_agent_id()
    }

    async fn invoke(
        &mut self,
        method_name: String,
        input: SchemaValueTree,
        _context: InvocationContext,
    ) -> Result<AgentInvocationResult, AgentError> {
        let mut input = DirectAgentInput::new(input).map_err(custom_error)?;
        if method_name == "fail_input" {
            let stream = input.take::<AgentStream<u32>>().map_err(custom_error)?;
            input.finish().map_err(custom_error)?;
            drop(stream);
            self.fail();
            return Err(custom_error("method gave up with an input stream"));
        }
        if method_name == "fail_once" {
            let value = input.take::<i64>().map_err(custom_error)?;
            input.finish().map_err(custom_error)?;
            if !self.failed_once {
                self.failed_once = true;
                return Err(custom_error("method gave up once"));
            }
            let value = direct::encode_async(&value).await.map_err(custom_error)?;
            return Ok(AgentInvocationResult { value: Some(value) });
        }
        if method_name == "fail_after_http" || method_name == "fail_stream_after_http" {
            let url = input.take::<String>().map_err(custom_error)?;
            input.finish().map_err(custom_error)?;
            let request = golem_rust::http::Request::post(url)
                .body(Vec::new())
                .map_err(custom_error)?;
            let response = golem_rust::http::send(request)
                .await
                .map_err(custom_error)?;
            if method_name == "fail_stream_after_http" {
                let (started, reading) = futures::channel::oneshot::channel();
                golem_rust::agentic::spawn_local(async move {
                    started.send(()).unwrap();
                    golem_rust::http::response_bytes(response).await.unwrap();
                });
                reading.await.map_err(custom_error)?;
            } else {
                golem_rust::http::response_bytes(response)
                    .await
                    .map_err(custom_error)?;
            }
            let _ = std::time::SystemTime::now();
            self.fail();
            return Err(custom_error("method gave up"));
        }
        input.finish().map_err(custom_error)?;
        if method_name == "fail_stream_after_dropping_rpc" {
            let rpc = WasmRpc::upsert(
                self.type_name.to_string(),
                golem_rust::encode_schema_value(&SchemaValue::Record {
                    fields: vec![SchemaValue::String("rpc-target".into())],
                })
                .map_err(custom_error)?,
            )
            .await
            .map_err(|error| custom_error(format!("{error:?}")))?;
            let input = golem_rust::encode_schema_value(&SchemaValue::Record { fields: vec![] })
                .map_err(custom_error)?;
            let mut call = Box::pin(rpc.invoke_and_await("value".into(), input, None));
            let pending = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(call.as_mut().poll(cx).is_pending())
            })
            .await;
            return Err(custom_error(format!(
                "method gave up after dropping a call (pending: {pending})"
            )));
        }
        let value = match method_name.as_str() {
            "fail" => {
                self.fail();
                return Err(custom_error("method gave up"));
            }
            "value" => direct::encode_async(&self.value()).await,
            "increment" => direct::encode_async(&self.increment()).await,
            "declared_error" => direct::encode_async(&self.declared_error()).await,
            "panic" => direct::encode_async(&self.panic()).await,
            _ => return Err(golem_rust::agentic::invalid_method_error(method_name)),
        }
        .map_err(custom_error)?;
        Ok(AgentInvocationResult { value: Some(value) })
    }

    fn get_definition(&self) -> AgentType {
        get_agent_type_by_name(&AgentTypeName(self.type_name.into())).unwrap()
    }

    async fn save_snapshot_base(&self) -> Result<SnapshotData, String> {
        Err("snapshots disabled".into())
    }
}

struct Initiator(&'static str);

#[golem_rust::async_trait::async_trait(?Send)]
impl AgentInitiator for Initiator {
    async fn initiate(
        &self,
        params: SchemaValueTree,
        _context: InvocationContext,
    ) -> Result<ResolvedAgent, AgentError> {
        let mut input = DirectAgentInput::new(params).map_err(custom_error)?;
        let name = input.take::<String>().map_err(custom_error)?;
        input.finish().map_err(custom_error)?;
        if name == "fail-constructor" {
            return Err(custom_error("constructor gave up"));
        }
        Ok(ResolvedAgent::exclusive(MethodFailure::new(self.0)))
    }

    async fn restore(
        &self,
        _snapshot: SnapshotData,
        _context: SnapshotRestoreContext,
    ) -> Result<ResolvedAgent, String> {
        Err("snapshots disabled".into())
    }
}

golem_rust::ctor::__support::ctor_parse!(
    #[ctor]
    fn register_method_failure() {
        golem_rust::agentic::install_agent_exports();
        for (type_name, mode) in [
            ("RustMethodFailure", AgentMode::Durable),
            ("RustEphemeralMethodFailure", AgentMode::Ephemeral),
        ] {
            register_agent_type(
                AgentTypeName(type_name.into()),
                ExtendedAgentType {
                    type_name: type_name.into(),
                    kind: AgentTypeKind::Regular,
                    description: String::new(),
                    source_language: "rust".into(),
                    constructor: ExtendedAgentConstructor {
                        name: None,
                        description: String::new(),
                        prompt_hint: None,
                        input_schema: vec![(
                            "name".into(),
                            EnrichedParameterSchema::Value(
                                String::get_type().get_schema_graph().unwrap(),
                            ),
                        )],
                    },
                    methods: [
                        "fail",
                        "fail_once",
                        "fail_input",
                        "fail_after_http",
                        "fail_stream_after_http",
                        "fail_stream_after_dropping_rpc",
                        "value",
                        "increment",
                        "declared_error",
                        "panic",
                    ]
                    .into_iter()
                    .map(|name| EnrichedAgentMethod {
                        name: name.into(),
                        description: String::new(),
                        prompt_hint: None,
                        http_endpoint: vec![],
                        input_schema: if name == "fail_input" {
                            vec![(
                                "input".into(),
                                EnrichedParameterSchema::Value(
                                    <AgentStream<u32>>::get_type().get_schema_graph().unwrap(),
                                ),
                            )]
                        } else if name == "fail_once" {
                            vec![(
                                "value".into(),
                                EnrichedParameterSchema::Value(
                                    i64::get_type().get_schema_graph().unwrap(),
                                ),
                            )]
                        } else if name == "fail_after_http" || name == "fail_stream_after_http" {
                            vec![(
                                "url".into(),
                                EnrichedParameterSchema::Value(
                                    String::get_type().get_schema_graph().unwrap(),
                                ),
                            )]
                        } else {
                            vec![]
                        },
                        output_schema: vec![(
                            "return_value".into(),
                            if name == "declared_error" {
                                <Result<i64, String>>::get_type()
                                    .get_schema_graph()
                                    .unwrap()
                            } else if name == "fail_stream_after_http"
                                || name == "fail_stream_after_dropping_rpc"
                            {
                                <AgentStream<String>>::get_type()
                                    .get_schema_graph()
                                    .unwrap()
                            } else {
                                i64::get_type().get_schema_graph().unwrap()
                            },
                        )],
                        read_only: None,
                    })
                    .collect(),
                    sorted_method_indices: vec![],
                    dependencies: vec![],
                    mode,
                    serial: true,
                    http_mount: None,
                    snapshotting: Snapshotting::Disabled,
                    config: vec![],
                    a2a: None,
                },
            );
            register_agent_initiator(type_name, std::sync::Arc::new(Initiator(type_name)));
        }
    }
);

use golem_rust::agentic::{Config, Secret};
use golem_rust::bindings::golem::secrets::{disguise, reveal, types};
use golem_rust::secrets::GuestSecretHandle;
use golem_rust::{
    ConfigSchema, FromSchema, FromWire, IntoSchema, IntoWire, Schema, WireSchema, agent_definition,
    agent_implementation, decode_schema_value, encode_schema_graph, read_only,
};
use golem_rust::{PromiseId, blocking_await_promise, create_promise};
use serde::Serialize;
use serde_json::json;

#[derive(Clone, Schema, Serialize)]
pub struct StaticDefaultSettings {
    pub label: String,
    pub count: u32,
}

#[derive(Clone, Schema, Serialize)]
#[schema(union)]
pub enum StaticDefaultChoice {
    #[schema(prefix = "selected:")]
    Text(String),
    #[schema(prefix = "other:")]
    Other(String),
}

#[derive(ConfigSchema, Serialize)]
pub struct StaticDefaultFields {
    pub settings: StaticDefaultSettings,
    pub choice: StaticDefaultChoice,
    pub slots: (Option<i32>, Option<i32>, String),
    pub omitted: Option<String>,
}

pub struct StaticDefaults(StaticDefaultFields);

fn static_default(path: &[String]) -> Option<String> {
    match path.last()?.as_str() {
        "settings" => Some(r#"{"label":"code-default","count":31}"#),
        "choice" => Some(r#""selected:value""#),
        "slots" => Some(r#"[null,7,"retained"]"#),
        _ => None,
    }
    .map(str::to_string)
}

impl golem_rust::agentic::ConfigSchema for StaticDefaults {
    type RpcType = StaticDefaultFieldsRpc;

    fn describe_config(
        path: &[String],
    ) -> Vec<golem_rust::agentic::ExtendedAgentConfigDeclaration> {
        let mut declarations = StaticDefaultFields::describe_config(path);
        for declaration in &mut declarations {
            declaration.default_value = static_default(&declaration.path).map(|default| {
                golem_rust::schema::render::from_json_value(
                    &declaration.value_type,
                    &declaration.value_type.root,
                    &serde_json::from_str(&default).unwrap(),
                )
                .unwrap()
            });
        }
        declarations
    }

    fn describe_wire_config(
        path: &[String],
        builder: &mut golem_rust::schema::wit::direct::WireSchemaBuilder,
    ) -> Vec<golem_rust::golem_agentic::golem::agent::common::AgentConfigDeclaration> {
        let mut declarations = StaticDefaultFields::describe_wire_config(path, builder);
        for (declaration, native) in declarations.iter_mut().zip(Self::describe_config(path)) {
            declaration.default_value = native
                .default_value
                .as_ref()
                .map(|value| golem_rust::schema::wit::encode_value(value).unwrap());
        }
        declarations
    }

    fn load(path: &[String]) -> Result<Self, golem_rust::agentic::ConfigValueError> {
        StaticDefaultFields::load(path).map(Self)
    }
}

#[agent_definition]
pub trait StaticDefaultsAgent {
    fn new(name: String, #[agent_config] config: Config<StaticDefaults>) -> Self;

    fn read(&self) -> String;
}

struct StaticDefaultsAgentImpl {
    config: Config<StaticDefaults>,
}

#[agent_implementation]
impl StaticDefaultsAgent for StaticDefaultsAgentImpl {
    fn new(_name: String, #[agent_config] config: Config<StaticDefaults>) -> Self {
        Self { config }
    }

    fn read(&self) -> String {
        serde_json::to_string(&self.config.get().expect("static config is stored").0).unwrap()
    }
}

#[derive(ConfigSchema)]
pub struct NestedConfig {
    #[config_schema(secret)]
    pub nested_secret: Secret<i32>,
    pub a: bool,
    pub b: Vec<i32>,
}

#[derive(ConfigSchema, Serialize)]
pub struct AliasedNestedConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub c: Option<i32>,
}

#[derive(ConfigSchema)]
pub struct ConfigAgentConfig {
    pub foo: i32,
    pub bar: String,
    #[config_schema(secret)]
    pub secret: Secret<String>,
    #[config_schema(nested)]
    pub nested: NestedConfig,
    #[config_schema(nested)]
    pub aliased_nested: AliasedNestedConfig,
}

#[agent_definition]
pub trait ConfigAgent {
    fn new(name: String, #[agent_config] config: Config<ConfigAgentConfig>) -> Self;

    fn echo_local_config(&self) -> String;
}

struct ConfigAgentImpl {
    config: Config<ConfigAgentConfig>,
}

#[agent_implementation]
impl ConfigAgent for ConfigAgentImpl {
    fn new(_name: String, #[agent_config] config: Config<ConfigAgentConfig>) -> Self {
        Self { config }
    }

    fn echo_local_config(&self) -> String {
        let config = self.config.get().expect("config access should be allowed");
        let result_json = json!({
            "foo": config.foo,
            "bar": config.bar,
            "secret": config.secret.get().expect("secret reveal should be allowed"),
            "nested": {
              "nestedSecret": config.nested.nested_secret.get().expect("secret reveal should be allowed"),
              "a": config.nested.a,
              "b": config.nested.b,
            },
            "aliasedNested": config.aliased_nested
        });

        serde_json::to_string(&result_json).unwrap()
    }
}

#[derive(ConfigSchema, Serialize)]
pub struct NestedLocalAgentConfig {
    pub a: bool,
    pub b: Vec<i32>,
}

#[derive(ConfigSchema)]
pub struct LocalConfigAgentConfig {
    pub foo: i32,
    pub bar: String,
    #[config_schema(nested)]
    pub nested: NestedLocalAgentConfig,
    #[config_schema(nested)]
    pub aliased_nested: AliasedNestedConfig,
}

#[agent_definition]
pub trait LocalConfigAgent {
    fn new(name: String, #[agent_config] config: Config<LocalConfigAgentConfig>) -> Self;

    fn echo_local_config(&self) -> String;
}

struct LocalConfigAgentImpl {
    config: Config<LocalConfigAgentConfig>,
}

#[agent_implementation]
impl LocalConfigAgent for LocalConfigAgentImpl {
    fn new(_name: String, #[agent_config] config: Config<LocalConfigAgentConfig>) -> Self {
        Self { config }
    }

    fn echo_local_config(&self) -> String {
        let config = self.config.get().expect("config access should be allowed");
        let result_json = json!({
            "foo": config.foo,
            "bar": config.bar,
            "nested": config.nested,
            "aliasedNested": config.aliased_nested
        });

        serde_json::to_string(&result_json).unwrap()
    }
}

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema, Serialize)]
pub struct ComplexSecret {
    foo: String,
    bar: u32,
}

#[derive(ConfigSchema)]
pub struct SharedConfigAgentConfig {
    #[config_schema(secret)]
    pub secret: Secret<String>,
    #[config_schema(secret)]
    pub complex_secret: Secret<ComplexSecret>,
}

#[agent_definition]
pub trait SharedConfigAgent {
    fn new(name: String, #[agent_config] config: Config<SharedConfigAgentConfig>) -> Self;

    fn echo_local_config(&self) -> String;

    fn create_replay_gate(&self) -> PromiseId;

    fn reveal_secret_then_await_replay_gate(&self, promise_id: PromiseId) -> String;

    fn reveal_held_secret_across_replay_gates(
        &self,
        before_delete: PromiseId,
        after_delete: PromiseId,
    ) -> String;
}

struct SharedConfigAgentImpl {
    config: Config<SharedConfigAgentConfig>,
}

#[agent_implementation]
impl SharedConfigAgent for SharedConfigAgentImpl {
    fn new(_name: String, #[agent_config] config: Config<SharedConfigAgentConfig>) -> Self {
        Self { config }
    }

    fn echo_local_config(&self) -> String {
        let config = self.config.get().expect("config access should be allowed");
        let result_json = json!({
            "secret": config.secret.get().expect("secret reveal should be allowed"),
            "complexSecret": config.complex_secret.get().expect("secret reveal should be allowed"),
        });

        serde_json::to_string(&result_json).unwrap()
    }

    fn create_replay_gate(&self) -> PromiseId {
        create_promise()
    }

    fn reveal_secret_then_await_replay_gate(&self, promise_id: PromiseId) -> String {
        let config = self.config.get().expect("config access should be allowed");
        let secret = config
            .secret
            .get()
            .expect("secret reveal should be allowed");
        blocking_await_promise(&promise_id);
        secret
    }

    fn reveal_held_secret_across_replay_gates(
        &self,
        before_delete: PromiseId,
        after_delete: PromiseId,
    ) -> String {
        let config = self.config.get().expect("config access should be allowed");
        let secret = config
            .secret
            .handle()
            .expect("secret handle access should be allowed");
        let graph = golem_rust::schema::try_into_schema_graph::<String>().unwrap();
        let expected = encode_schema_graph(&graph).unwrap();
        let before = secret
            .with_handle(|handle| reveal::reveal(handle, &expected))
            .unwrap()
            .expect("first reveal should succeed");
        let before = String::from_value(&decode_schema_value(before).unwrap()).unwrap();
        blocking_await_promise(&before_delete);
        let error = secret
            .with_handle(|handle| reveal::reveal(handle, &expected))
            .unwrap()
            .expect_err("held handle must fail after deletion");
        assert!(matches!(error, types::SecretError::Unavailable(_)));
        blocking_await_promise(&after_delete);
        json!({"before": before, "error": "unavailable"}).to_string()
    }
}

#[derive(ConfigSchema)]
pub struct LocalCasingSharedConfigAgentConfig {
    #[config_schema(secret)]
    pub secret_path: Secret<String>,
}

#[agent_definition]
pub trait LocalCasingSharedConfigAgent {
    fn new(
        name: String,
        #[agent_config] config: Config<LocalCasingSharedConfigAgentConfig>,
    ) -> Self;

    fn echo_local_config(&self) -> String;
}

struct LocalCasingSharedConfigAgentImpl {
    config: Config<LocalCasingSharedConfigAgentConfig>,
}

#[agent_implementation]
impl LocalCasingSharedConfigAgent for LocalCasingSharedConfigAgentImpl {
    fn new(
        _name: String,
        #[agent_config] config: Config<LocalCasingSharedConfigAgentConfig>,
    ) -> Self {
        Self { config }
    }

    fn echo_local_config(&self) -> String {
        let config = self.config.get().expect("config access should be allowed");
        let result_json = json!({
            "secretPath": config.secret_path.get().expect("secret reveal should be allowed"),
        });

        serde_json::to_string(&result_json).unwrap()
    }
}

#[derive(ConfigSchema)]
pub struct SecretHandleAgentConfig {
    #[config_schema(secret)]
    pub secret_path: Secret<String>,
}

#[agent_definition(snapshotting = "enabled")]
pub trait SecretHandleAgent {
    fn new(name: String, #[agent_config] config: Config<SecretHandleAgentConfig>) -> Self;

    fn secret_id_result(&self) -> Result<String, String>;

    fn secret_metadata_result(&self) -> Result<String, String>;

    fn reveal_secret_result(&self) -> Result<String, String>;

    fn reveal_secret_digest(&self) -> Result<String, String>;

    fn reveal_across_rotation(&self, release: PromiseId) -> Vec<Result<String, String>>;

    async fn disguise_secret_results(&mut self, count: u32) -> Vec<Result<String, String>>;

    fn disguise_cancellation_promise(&self) -> PromiseId;

    async fn disguise_cancel_creator(
        &mut self,
        release: PromiseId,
        with_waiter: bool,
    ) -> (bool, Option<Result<String, String>>);

    #[read_only(cache = "no_cache")]
    async fn disguise_secret_read_only(&mut self) -> Vec<Result<String, String>>;

    fn saved_secret_stand_in(&self) -> Option<String>;

    fn check_disguise_during_snapshots(&mut self);

    fn set_secret(&mut self, secret: GuestSecretHandle);

    fn secret_handles(&self, additional: Vec<GuestSecretHandle>) -> Vec<GuestSecretHandle>;
}

struct SecretHandleAgentImpl {
    secret: GuestSecretHandle,
    stand_in: Option<String>,
    snapshot_disguise: bool,
}

#[agent_implementation]
impl SecretHandleAgent for SecretHandleAgentImpl {
    fn new(_name: String, #[agent_config] config: Config<SecretHandleAgentConfig>) -> Self {
        Self {
            secret: config
                .get()
                .expect("config access should be allowed")
                .secret_path
                .handle()
                .expect("secret handle access should be allowed"),
            stand_in: None,
            snapshot_disguise: false,
        }
    }

    fn secret_id_result(&self) -> Result<String, String> {
        self.secret
            .with_handle(types::id)
            .map(|id| format!("{:02x?}", id.bytes))
            .ok_or_else(|| "secret handle has already been transferred".to_string())
    }

    fn secret_metadata_result(&self) -> Result<String, String> {
        self.secret
            .with_handle(types::metadata)
            .map(|metadata| format!("{metadata:?}"))
            .ok_or_else(|| "secret handle has already been transferred".to_string())
    }

    fn reveal_secret_result(&self) -> Result<String, String> {
        let inner_graph = golem_rust::schema::try_into_schema_graph::<String>()
            .map_err(|error| error.to_string())?;
        let expected_type = encode_schema_graph(&inner_graph).map_err(|error| error.to_string())?;
        let value = self
            .secret
            .with_handle(|handle| reveal::reveal(handle, &expected_type))
            .ok_or_else(|| "secret handle has already been transferred".to_string())?
            .map_err(|error| format!("{error:?}"))?;
        let value = decode_schema_value(value).map_err(|error| error.to_string())?;
        String::from_value(&value).map_err(|error| error.to_string())
    }

    fn reveal_secret_digest(&self) -> Result<String, String> {
        self.reveal_secret_result()
            .map(|value| blake3::hash(value.as_bytes()).to_hex().to_string())
    }

    fn reveal_across_rotation(&self, release: PromiseId) -> Vec<Result<String, String>> {
        let first = self.reveal_secret_result();
        blocking_await_promise(&release);
        vec![first, self.reveal_secret_result()]
    }

    async fn disguise_secret_results(&mut self, count: u32) -> Vec<Result<String, String>> {
        let secret = self.secret.take().expect("secret handle is held");
        let results = futures::future::join_all((0..count).map(|_| async {
            let result = disguise::disguise(&secret).await;
            println!("disguise call completed");
            result
        }))
        .await
        .into_iter()
        .map(|result| result.map_err(|error| format!("{error:?}")))
        .collect::<Vec<_>>();
        self.secret = GuestSecretHandle::new(secret);
        if let Some(Ok(stand_in)) = results.first() {
            self.stand_in = Some(stand_in.clone());
        }
        results
    }

    async fn disguise_secret_read_only(&mut self) -> Vec<Result<String, String>> {
        self.disguise_secret_results(1).await
    }

    fn disguise_cancellation_promise(&self) -> PromiseId {
        create_promise()
    }

    async fn disguise_cancel_creator(
        &mut self,
        release: PromiseId,
        with_waiter: bool,
    ) -> (bool, Option<Result<String, String>>) {
        let secret = self.secret.take().expect("secret handle is held");
        let creator = async {
            match futures::future::select(
                Box::pin(disguise::disguise(&secret)),
                Box::pin(golem_rust::await_promise(&release)),
            )
            .await
            {
                futures::future::Either::Left(_) => false,
                futures::future::Either::Right((_, pending)) => {
                    drop(pending);
                    println!("disguise creator canceled");
                    true
                }
            }
        };
        let waiter = async {
            if with_waiter {
                Some(
                    disguise::disguise(&secret)
                        .await
                        .map_err(|error| format!("{error:?}")),
                )
            } else {
                None
            }
        };
        let result = futures::join!(creator, waiter);
        self.secret = GuestSecretHandle::new(secret);
        result
    }

    fn saved_secret_stand_in(&self) -> Option<String> {
        self.stand_in.clone()
    }

    fn check_disguise_during_snapshots(&mut self) {
        self.snapshot_disguise = true;
    }

    fn set_secret(&mut self, secret: GuestSecretHandle) {
        self.secret = secret;
    }

    fn secret_handles(&self, additional: Vec<GuestSecretHandle>) -> Vec<GuestSecretHandle> {
        std::iter::once(self.secret.clone())
            .chain(additional)
            .collect()
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        if self.snapshot_disguise {
            let config = Config::<SecretHandleAgentConfig>::new();
            let secret = config
                .get()
                .map_err(|error| format!("{error:?}"))?
                .secret_path
                .handle()
                .map_err(|error| format!("{error:?}"))?
                .take()
                .expect("snapshot config handle is held");
            let result = disguise::disguise(&secret).await;
            match (&self.stand_in, result) {
                (
                    None,
                    Err(types::SecretError::EgressAuth(types::EgressAuthError::StandInUnavailable)),
                ) => {}
                (Some(expected), Ok(actual)) if expected == &actual => {}
                _ => {
                    return Err("unexpected snapshot disguise result".into());
                }
            }
        }
        serde_json::to_vec(&(&self.stand_in, self.snapshot_disguise))
            .map_err(|error| error.to_string())
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        let config = Config::<SecretHandleAgentConfig>::new();
        let (stand_in, snapshot_disguise): (Option<String>, bool) =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        if snapshot_disguise {
            let secret = config
                .get()
                .map_err(|error| format!("{error:?}"))?
                .secret_path
                .handle()
                .map_err(|error| format!("{error:?}"))?
                .take()
                .expect("snapshot config handle is held");
            let result = disguise::disguise(&secret).await;
            match (&stand_in, result) {
                (
                    None,
                    Err(types::SecretError::EgressAuth(types::EgressAuthError::StandInUnavailable)),
                ) => {}
                (Some(expected), Ok(actual)) if expected == &actual => {}
                _ => {
                    return Err("unexpected restore disguise result".into());
                }
            }
        }
        Ok(Self {
            secret: config
                .get()
                .expect("config access should be allowed")
                .secret_path
                .handle()
                .expect("secret handle access should be allowed"),
            stand_in,
            snapshot_disguise,
        })
    }
}

#[derive(ConfigSchema)]
pub struct RpcLocalConfigAgentConfig {
    pub foo: i32,
    pub nested_a: Option<bool>,
}

#[agent_definition]
pub trait RpcLocalConfigAgent {
    fn new(name: String, #[agent_config] config: Config<RpcLocalConfigAgentConfig>) -> Self;

    async fn echo_local_config(&self) -> String;
}

struct RpcLocalConfigAgentImpl {
    name: String,
    config: Config<RpcLocalConfigAgentConfig>,
}

#[agent_implementation]
impl RpcLocalConfigAgent for RpcLocalConfigAgentImpl {
    fn new(name: String, #[agent_config] config: Config<RpcLocalConfigAgentConfig>) -> Self {
        Self { name, config }
    }

    async fn echo_local_config(&self) -> String {
        let config = self.config.get().expect("config access should be allowed");
        // A keyed create sets the overrides on a new agent; an existing agent keeps its
        // configuration and is reused.
        let created = LocalConfigAgentClient::create(
            self.name.clone(),
            golem_rust::CreateOptions {
                keyed: true,
                config: LocalConfigAgentConfigRpc {
                    foo: Some(config.foo.clone()),
                    nested: NestedLocalAgentConfigRpc {
                        a: config.nested_a,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                env: Vec::new(),
            },
        )
        .await;
        let client = match created {
            Ok(client) => client,
            Err(golem_rust::GolemReflectError::Conflict(_)) => {
                LocalConfigAgentClient::upsert(self.name.clone())
            }
            Err(error) => panic!("failed to create the LocalConfigAgent: {error}"),
        };
        client.echo_local_config().await
    }
}

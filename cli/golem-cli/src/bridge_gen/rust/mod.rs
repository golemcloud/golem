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

//! Schema-native Rust bridge SDK generator.
//!
//! The generator walks the agent's schema-native [`AgentTypeSchema`] and emits
//! a Rust client crate whose request/response codecs build
//! [`golem_common::schema::SchemaValue`] request bodies directly (and decode
//! the `TypedSchemaValue` responses) — wire-identical to the TypeScript
//! generator and to the server's own (de)serialization, by construction. There
//! is no dependency on the legacy `AnalysedType` / `IntoValue` / `FromValue`
//! surface.

use crate::bridge_gen::parameter_naming::ParameterNaming;
use crate::bridge_gen::rust::rust::{is_valid_rust_ident, to_rust_ident};
use crate::bridge_gen::type_naming::{TypeNaming, user_supplied_fields};
use crate::bridge_gen::{
    BridgeGenerator, BridgeMode, bridge_client_directory_name,
    validate_host_managed_agent_bridge_policy,
};
use crate::fs;
use crate::sdk_overrides::{RustDependency, sdk_overrides, workspace_root};
use anyhow::{anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use golem_common::model::agent::{AgentConfigSource, AgentMode};
use golem_common::schema::agent::{
    AgentConfigDeclarationSchema, AgentMethodSchema, AgentTypeSchema, InputSchema, OutputSchema,
    contains_stream_in_graph, typed_schema_value_with_projected_defs,
};
use golem_common::schema::find_host_managed_type;
use golem_common::schema::graph::{SchemaGraph, SchemaTypeDef};
use golem_common::schema::multimodal::multimodal_variant_cases;
use golem_common::schema::schema_type::{
    BinaryRestrictions, NamedFieldType, PermissionCardSpec, QuantitySpec, SchemaType,
    TextRestrictions, VariantCaseType,
};
use golem_common::schema::schema_value::SchemaValue;
use golem_common::schema::unstructured::{
    unstructured_binary_restrictions, unstructured_text_restrictions,
};
use heck::{ToSnakeCase, ToUpperCamelCase};
use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;
use syn::Index;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value, value};
use tracing::debug;

pub mod config;
#[allow(clippy::module_inception)]
mod rust;
mod schema_graph;
pub mod tool;
mod type_name;
mod wire;

pub use config::RustBridgeGeneratorConfig;
pub use type_name::RustTypeName;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RustBridgeMode {
    ExternalRest,
    GuestWasmRpc,
}

impl RustBridgeMode {
    fn bridge_mode(self) -> BridgeMode {
        match self {
            RustBridgeMode::ExternalRest => BridgeMode::External,
            RustBridgeMode::GuestWasmRpc => BridgeMode::Guest,
        }
    }
}

struct GuestMethodNames {
    await_name: Ident,
    trigger_name: Ident,
    schedule_name: Ident,
    internal_name: Ident,
    scheduled_time_param: Ident,
    scope_card_param: Ident,
    param_names: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
struct RustRuntimeConfig {
    mode: RustBridgeMode,
    reexport_golem_server_at_root: bool,
    reexport_reconnect_policy_at_root: bool,
}

impl RustRuntimeConfig {
    fn new(mode: RustBridgeMode) -> Self {
        Self {
            mode,
            reexport_golem_server_at_root: false,
            reexport_reconnect_policy_at_root: false,
        }
    }

    fn with_root_golem_server_reexport(mut self, reexport: bool) -> Self {
        self.reexport_golem_server_at_root = reexport;
        self
    }

    /// Datetimes outside the four-digit, non-negative RFC 3339 year range have no
    /// canonical text form, and a `SignedDuration` can exceed the s64 nanosecond range of a
    /// `duration` value, so both codecs check these before encoding and after decoding.
    fn scalar_checks() -> TokenStream {
        quote! {
            pub fn check_datetime(value: &jiff::Timestamp) -> Result<jiff::Timestamp, String> {
                let year = value.to_zoned_datetime(jiff::tz::TimeZone::UTC).year();
                if (0..=9999).contains(&year) {
                    Ok(*value)
                } else {
                    Err(format!("Datetime {value:?} has year {year}, outside the supported range 0..=9999"))
                }
            }

            pub fn duration_nanoseconds(value: &jiff::SignedDuration) -> Result<i64, String> {
                i64::try_from(value.as_nanos()).map_err(|_| {
                    format!("Duration {value} does not fit the signed 64-bit nanosecond range")
                })
            }
        }
    }

    fn with_root_reconnect_policy_reexport(mut self, reexport: bool) -> Self {
        self.reexport_reconnect_policy_at_root = reexport;
        self
    }

    fn generated_prelude(&self) -> TokenStream {
        let scalar_checks = Self::scalar_checks();
        match self.mode {
            RustBridgeMode::ExternalRest => {
                let root_golem_server_reexport = self
                    .reexport_golem_server_at_root
                    .then(|| quote! { pub use golem_client::bridge::GolemServer; });
                let root_reconnect_policy_reexport = self
                    .reexport_reconnect_policy_at_root
                    .then(|| quote! { pub use golem_client::bridge::ReconnectPolicy; });

                quote! {
                    #root_golem_server_reexport
                    #root_reconnect_policy_reexport

                    pub mod __golem_bridge_runtime {
                    pub use golem_client::bridge::GolemServer;
                    pub use golem_client::bridge::ReconnectPolicy;

                    #scalar_checks

                    /// The failure of a call of the client.
                    #[derive(Debug, Clone)]
                    pub enum ClientError {
                        InvocationFailed { message: String },
                        /// The agent does not exist: an unknown ID, the ID of an agent of another
                        /// type, or an agent that no longer has the fingerprint its client pinned.
                        NotFound { message: String },
                        /// A keyed create found an existing agent with the key.
                        Conflict { message: String },
                        /// A streaming call could not reach the server within its reconnect window.
                        Unreachable {
                            endpoint: String,
                            window: std::time::Duration,
                            last_cause: String,
                        },
                    }

                    impl std::fmt::Display for ClientError {
                        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                            match self {
                                ClientError::InvocationFailed { message }
                                | ClientError::NotFound { message }
                                | ClientError::Conflict { message } => write!(f, "{message}"),
                                ClientError::Unreachable { endpoint, window, last_cause } => {
                                    write!(f, "{endpoint} was unreachable for {window:?}: {last_cause}")
                                }
                            }
                        }
                    }

                    impl std::error::Error for ClientError {}

                    impl From<golem_client::bridge::ClientError> for ClientError {
                        fn from(error: golem_client::bridge::ClientError) -> Self {
                            match error {
                                golem_client::bridge::ClientError::InvocationFailed { message } => {
                                    ClientError::InvocationFailed { message }
                                }
                                golem_client::bridge::ClientError::Unreachable { endpoint, window, last_cause } => {
                                    ClientError::Unreachable { endpoint, window, last_cause }
                                }
                            }
                        }
                    }

                    impl From<golem_client::invocation_session::SessionTransportError> for ClientError {
                        fn from(error: golem_client::invocation_session::SessionTransportError) -> Self {
                            golem_client::bridge::ClientError::from(error).into()
                        }
                    }

                    impl From<golem_client::Error<golem_client::api::AgentError>> for ClientError {
                        fn from(error: golem_client::Error<golem_client::api::AgentError>) -> Self {
                            let message = error.to_string();
                            match error {
                                golem_client::Error::Item(golem_client::api::AgentError::Error404(_)) => ClientError::NotFound { message },
                                golem_client::Error::Item(golem_client::api::AgentError::Error409(_)) => ClientError::Conflict { message },
                                _ => ClientError::InvocationFailed { message },
                            }
                        }
                    }

                    impl From<golem_client::Error<golem_client::api::WorkerError>> for ClientError {
                        fn from(error: golem_client::Error<golem_client::api::WorkerError>) -> Self {
                            let message = error.to_string();
                            match error {
                                golem_client::Error::Item(golem_client::api::WorkerError::Error404(_)) => ClientError::NotFound { message },
                                _ => ClientError::InvocationFailed { message },
                            }
                        }
                    }

                    /// Options of `create`. `C` is the agent type's local configuration: `()`
                    /// without one, the `Option` of the value of one declaration, or a tuple of
                    /// these in declaration order.
                    #[derive(Debug, Clone, Default)]
                    pub struct CreateOptions<C = ()> {
                        /// Creates the keyed agent of the constructor parameters, which fails with
                        /// [`ClientError::Conflict`] when that agent exists. Without it, each create
                        /// makes a new agent with a new ID.
                        pub keyed: bool,
                        /// Overrides of the local configuration values; `None` keeps a value.
                        pub config: C,
                        /// Environment variables added to the ones the manifest defines.
                        pub env: std::collections::HashMap<String, String>,
                    }

                    pub(super) fn api_context(config: &golem_client::bridge::Configuration) -> golem_client::Context {
                        golem_client::Context {
                            client: reqwest_middleware::ClientWithMiddleware::from(
                                reqwest::Client::builder().build().unwrap(),
                            ),
                            base_url: config.server.url(),
                            security_token: config.server.token(),
                        }
                    }

                    /// Resolves the ID of the configured environment of the configured application
                    /// in the account of the server token.
                    pub(super) async fn environment_id(config: &golem_client::bridge::Configuration) -> Result<uuid::Uuid, ClientError> {
                        golem_client::bridge::environment_id(&config.server.url(), &config.server.token(), &config.app_name, &config.env_name)
                            .await
                            .map_err(|error| ClientError::InvocationFailed { message: error.to_string() })
                    }

                    pub(super) async fn create_agent(
                        config: &golem_client::bridge::Configuration,
                        agent_type_name: &str,
                        constructor_parameters: schema::SchemaValue,
                        keyed: bool,
                        agent_config: Vec<golem_client::model::AgentConfigEntryDto>,
                        env: std::collections::HashMap<String, String>,
                    ) -> Result<golem_client::model::AgentReference, ClientError> {
                        let environment_id = environment_id(config).await?;
                        let api_client = golem_client::api::AgentClientLive {
                            context: api_context(config),
                        };
                        Ok(golem_client::api::AgentClient::create_agent(
                            &api_client,
                            &environment_id,
                            agent_type_name,
                            None,
                            &golem_client::model::CreateAgentRequest {
                                parameters: schema::ExternalSchemaValue::try_from(constructor_parameters)
                                    .map_err(|__e| ClientError::InvocationFailed {
                                        message: format!("Failed to validate constructor parameters: {__e}"),
                                    })?,
                                config: Some(agent_config),
                                env: Some(env),
                                keyed: Some(keyed),
                            },
                        ).await?)
                    }

                    pub(super) async fn upsert_agent(
                        config: &golem_client::bridge::Configuration,
                        agent_type_name: &str,
                        constructor_parameters: schema::SchemaValue,
                    ) -> Result<golem_client::model::AgentReference, ClientError> {
                        let environment_id = environment_id(config).await?;
                        let api_client = golem_client::api::AgentClientLive {
                            context: api_context(config),
                        };
                        Ok(golem_client::api::AgentClient::upsert_agent(
                            &api_client,
                            &environment_id,
                            agent_type_name,
                            &golem_client::model::AgentKeyRequest {
                                parameters: schema::ExternalSchemaValue::try_from(constructor_parameters)
                                    .map_err(|__e| ClientError::InvocationFailed {
                                        message: format!("Failed to validate constructor parameters: {__e}"),
                                    })?,
                            },
                        ).await?)
                    }

                    /// The fingerprint of the existing agent of `agent_type_name` with the ID.
                    pub(super) async fn agent_fingerprint(
                        config: &golem_client::bridge::Configuration,
                        agent_type_name: &str,
                        agent_id: golem_common::model::AgentId,
                    ) -> Result<uuid::Uuid, ClientError> {
                        let environment_id = environment_id(config).await?;
                        let api_client = golem_client::api::WorkerClientLive {
                            context: api_context(config),
                        };
                        let metadata = golem_client::api::WorkerClient::get_worker_metadata(
                            &api_client,
                            &environment_id,
                            &agent_id.0,
                            None,
                        ).await?;
                        if metadata.agent_type_name.as_ref().map(|name| name.0.as_str()) != Some(agent_type_name) {
                            return Err(ClientError::NotFound {
                                message: format!("Agent {} is not a {agent_type_name} agent", agent_id.0),
                            });
                        }
                        Ok(metadata.fingerprint.0)
                    }

                    #[derive(Debug, Clone)]
                    pub struct EphemeralInvocationResult<T> {
                        pub agent_id: golem_common::model::AgentId,
                        pub idempotency_key: uuid::Uuid,
                        pub value: T,
                    }

                    impl<T> EphemeralInvocationResult<T> {
                        pub fn actor_id(&self) -> &golem_common::model::AgentId {
                            &self.agent_id
                        }
                    }

                    #[derive(Debug, Clone)]
                    pub struct EphemeralInvocationReceipt {
                        pub agent_id: golem_common::model::AgentId,
                        pub idempotency_key: uuid::Uuid,
                    }

                    impl EphemeralInvocationReceipt {
                        pub fn actor_id(&self) -> &golem_common::model::AgentId {
                            &self.agent_id
                        }
                    }

                    pub mod schema {
                        pub use golem_common::schema::*;
                    }

                    pub mod agentic {
                        pub use golem_common::agentic::*;
                    }
                }
                }
            }
            RustBridgeMode::GuestWasmRpc => quote! {
                use golem_rust::schema::wit::wire as __wire;
                pub mod __golem_bridge_runtime {
                    #scalar_checks

                    #[derive(Debug, Clone)]
                    pub enum ClientError {
                        SchemaEncodeFailed { message: String },
                        SchemaDecodeFailed { message: String },
                        RpcFailed { message: String },
                        MissingResult { method: String },
                        ConfigEncodingFailed { message: String },
                        /// The agent does not exist: an unknown ID, or the ID of an agent of
                        /// another type.
                        NotFound { message: String },
                        /// A keyed create found an existing agent with the key.
                        Conflict { message: String },
                        /// The caller lacks the permission for the operation. Creating an agent
                        /// and invoking a method need the applicable permission on the target.
                        /// Observing or cancelling an invocation needs the caller to be the
                        /// starter of the invocation or a manager of its target.
                        PermissionDenied { message: String },
                        /// The awaited invocation was cancelled.
                        Cancelled { message: String },
                        /// The invocation is already running, and running invocations cannot be
                        /// cancelled.
                        CannotCancelRunning { message: String },
                        /// The call would wait for an invocation of its target that the call
                        /// itself descends from, so it would never run.
                        ReentrantCall { message: String },
                    }

                    impl From<golem_rust::golem_agentic::golem::agent::host::RpcError> for ClientError {
                        fn from(error: golem_rust::golem_agentic::golem::agent::host::RpcError) -> Self {
                            golem_rust::agentic::reflection::agentic_rpc_error_to_reflect(error).into()
                        }
                    }

                    impl From<golem_rust::GolemReflectError> for ClientError {
                        fn from(error: golem_rust::GolemReflectError) -> Self {
                            match error {
                                golem_rust::GolemReflectError::RemoteNotFound(message) => ClientError::NotFound { message },
                                golem_rust::GolemReflectError::Conflict(message) => ClientError::Conflict { message },
                                golem_rust::GolemReflectError::Denied(message) => ClientError::PermissionDenied { message },
                                golem_rust::GolemReflectError::Cancelled(message) => ClientError::Cancelled { message },
                                golem_rust::GolemReflectError::CannotCancelRunning(message) => ClientError::CannotCancelRunning { message },
                                golem_rust::GolemReflectError::ReentrantCall(message) => ClientError::ReentrantCall { message },
                                golem_rust::GolemReflectError::SchemaEncode(message) => ClientError::SchemaEncodeFailed { message },
                                golem_rust::GolemReflectError::SchemaDecode(message) => ClientError::SchemaDecodeFailed { message },
                                error => ClientError::RpcFailed { message: error.to_string() },
                            }
                        }
                    }

                    pub mod schema {
                        pub use golem_rust::SchemaValue;
                        pub use golem_rust::schema::{
                            BinaryValuePayload, DurationValuePayload, QuantityValue,
                            ResultValuePayload, TextValuePayload, UnionValuePayload,
                            VariantValuePayload,
                        };
                    }

                    pub mod agentic {
                        pub use golem_rust::agentic::*;
                    }
                }
            },
        }
    }
}

/// User-supplied input shape for a constructor or method.
enum RustInput {
    /// Ordinary positional parameters: `(param_name, schema)` in order.
    Params(Vec<(String, SchemaType)>),
    /// Multimodal input: `(case_name, payload_schema)` per modality.
    Multimodal(Vec<(String, SchemaType)>),
}

/// Output shape for a method.
#[allow(clippy::large_enum_variant)]
enum RustOutput {
    /// No return value.
    Unit,
    /// A single returned value of the given schema.
    Single(SchemaType),
    /// Multimodal output: `(case_name, payload_schema)` per modality.
    Multimodal(Vec<(String, SchemaType)>),
}

pub struct RustBridgeGenerator {
    target_path: Utf8PathBuf,
    agent_type: AgentTypeSchema,
    testing: bool,
    mode: RustBridgeMode,
    same_language: bool,
    config: RustBridgeGeneratorConfig,

    type_naming: TypeNaming<RustTypeName>,
    /// Distinct text-language restriction sets discovered while generating, each
    /// mapped to the generated `crate::languages::*` enum name.
    generated_language_enums: Vec<(Vec<String>, String)>,
    /// Distinct binary mime-type restriction sets discovered while generating,
    /// each mapped to the generated `crate::mimetypes::*` enum name.
    generated_mimetypes_enums: Vec<(Vec<String>, String)>,
    /// Distinct quantity units (base unit and allowed suffixes) discovered while
    /// generating, each mapped to the generated `crate::units::*` marker name.
    generated_quantity_units: Vec<((String, Vec<String>), String)>,
    /// Distinct multimodal modality sets discovered while generating, each
    /// mapped to the generated `crate::Multimodal*` enum name.
    known_multimodals: Vec<(Vec<(String, SchemaType)>, String)>,
    schema_graphs: schema_graph::SchemaGraphRegistry,
    stream_items: Vec<SchemaType>,
}

impl BridgeGenerator for RustBridgeGenerator {
    fn new(
        agent_type: AgentTypeSchema,
        target_path: &Utf8Path,
        testing: bool,
    ) -> anyhow::Result<Self> {
        Self::new_with_mode(
            agent_type,
            target_path,
            testing,
            RustBridgeMode::ExternalRest,
        )
    }

    fn generate(&mut self) -> anyhow::Result<()> {
        let cargo_toml_path = self.target_path.join("Cargo.toml");
        let lib_rs_path = self.target_path.join("src/lib.rs");

        if !self.target_path.exists() {
            std::fs::create_dir_all(&self.target_path)?;
        }
        let src_dir = self.target_path.join("src");
        if !src_dir.exists() {
            std::fs::create_dir_all(&src_dir)?;
        }

        self.generate_cargo_toml(&cargo_toml_path)?;
        self.generate_lib_rs(&lib_rs_path)?;

        Ok(())
    }
}

impl RustBridgeGenerator {
    pub fn new_with_mode(
        agent_type: AgentTypeSchema,
        target_path: &Utf8Path,
        testing: bool,
        mode: RustBridgeMode,
    ) -> anyhow::Result<Self> {
        Self::new_with_mode_and_config(agent_type, target_path, testing, mode, Default::default())
    }

    pub fn new_with_mode_and_config(
        agent_type: AgentTypeSchema,
        target_path: &Utf8Path,
        testing: bool,
        mode: RustBridgeMode,
        config: RustBridgeGeneratorConfig,
    ) -> anyhow::Result<Self> {
        Self::new_with_mode_and_extra_reserved_names(
            agent_type,
            target_path,
            testing,
            mode,
            std::iter::empty::<String>(),
            config,
        )
    }

    pub(crate) fn new_guest_with_extra_reserved_names(
        agent_type: AgentTypeSchema,
        target_path: &Utf8Path,
        testing: bool,
        extra: impl IntoIterator<Item = String>,
    ) -> anyhow::Result<Self> {
        Self::new_with_mode_and_extra_reserved_names(
            agent_type,
            target_path,
            testing,
            RustBridgeMode::GuestWasmRpc,
            extra,
            Default::default(),
        )
    }

    fn new_with_mode_and_extra_reserved_names(
        agent_type: AgentTypeSchema,
        target_path: &Utf8Path,
        testing: bool,
        mode: RustBridgeMode,
        extra: impl IntoIterator<Item = String>,
        config: RustBridgeGeneratorConfig,
    ) -> anyhow::Result<Self> {
        validate_host_managed_agent_bridge_policy(&agent_type, mode.bridge_mode())?;
        let same_language = agent_type.source_language.eq_ignore_ascii_case("rust");
        let type_naming = match mode {
            RustBridgeMode::ExternalRest => TypeNaming::new_with_reserved_names(
                &agent_type,
                same_language,
                [
                    "__golem_bridge_client",
                    "__golem_bridge_runtime",
                    "__golem_bridge_types",
                    "AgentBinary",
                    "AgentText",
                    "CreateOptions",
                    "Quantity",
                    "QuantityUnit",
                    "QuantityValue",
                    "UnstructuredText",
                    "UnstructuredBinary",
                    "AnyLanguage",
                    "AllowedLanguages",
                    "AllowedMimeTypes",
                    "languages",
                    "mimetypes",
                    "units",
                ]
                .into_iter()
                .map(|name| RustTypeName(name.to_string())),
            )?,
            RustBridgeMode::GuestWasmRpc => {
                let reserved_names = [
                    RustTypeName("__golem_bridge_runtime".to_string()),
                    RustTypeName(Self::guest_client_struct_name_string(
                        &agent_type.type_name.0,
                    )),
                    RustTypeName(format!(
                        "{}WithScopeCard",
                        Self::guest_client_struct_name_string(&agent_type.type_name.0)
                    )),
                    RustTypeName("__golem_bridge_types".to_string()),
                    RustTypeName("AgentBinary".to_string()),
                    RustTypeName("AgentText".to_string()),
                    RustTypeName("languages".to_string()),
                    RustTypeName("mimetypes".to_string()),
                    RustTypeName("units".to_string()),
                ]
                .into_iter()
                .chain(extra.into_iter().map(RustTypeName));
                TypeNaming::new_with_reserved_names(&agent_type, same_language, reserved_names)?
            }
        };

        Ok(Self {
            target_path: target_path.to_path_buf(),
            agent_type,
            testing,
            mode,
            same_language,
            config,
            type_naming,
            generated_language_enums: Vec::new(),
            generated_mimetypes_enums: Vec::new(),
            generated_quantity_units: Vec::new(),
            known_multimodals: Vec::new(),
            schema_graphs: schema_graph::SchemaGraphRegistry::default(),
            stream_items: Vec::new(),
        })
    }

    /// Generates the Cargo.toml manifest file
    fn generate_cargo_toml(&self, path: &Utf8Path) -> anyhow::Result<()> {
        let mut doc = DocumentMut::new();

        doc["package"] = Item::Table(Default::default());
        doc["package"]["name"] = value(self.package_crate_name());
        doc["package"]["version"] = value("0.0.1");
        doc["package"]["edition"] = value("2021");
        doc["package"]["description"] = value("Generated by golem-cli");

        doc["dependencies"] = Item::Table(Table::default());
        match self.mode {
            RustBridgeMode::ExternalRest => {
                let golem_source = if self.testing {
                    GolemDependencySource::Path(workspace_root()?)
                } else {
                    match sdk_overrides()?.golem_repo_root()? {
                        Some(repo_root) => GolemDependencySource::Path(repo_root),
                        None => GolemDependencySource::GitMain,
                    }
                };
                doc["features"] = Item::Table(Table::default());
                doc["features"]["default"] = string_array(&["client"]);
                doc["features"]["client"] = string_array(&[
                    "dep:golem-client",
                    "dep:golem-common",
                    "dep:reqwest",
                    "dep:reqwest-middleware",
                    "uuid/v4",
                ]);
                doc["features"]["serde"] =
                    string_array(&["dep:serde", "jiff/serde", "url/serde", "uuid/serde"]);

                doc["dependencies"]["jiff"] = dep("1.0.1", &[]);
                doc["dependencies"]["golem-client"] =
                    optional(golem_source.dep_item("golem-client", &[])?)?;
                doc["dependencies"]["golem-common"] =
                    optional(golem_source.dep_item("golem-common", &["client"])?)?;
                doc["dependencies"]["reqwest"] = optional_dep("0.13", &["rustls"]);
                doc["dependencies"]["reqwest-middleware"] = optional_dep("0.5", &[]);
                doc["dependencies"]["serde"] = optional_dep("1", &["derive", "std"]);
                doc["dependencies"]["serde_json"] = dep("1", &[]);
                doc["dependencies"]["url"] = dep("2.5.7", &[]);
                doc["dependencies"]["uuid"] = dep("1.18.1", &[]);
            }
            RustBridgeMode::GuestWasmRpc => {
                let sdk_dependency = if self.testing {
                    RustDependency::Path(workspace_root()?.join("sdks/rust/golem-rust"))
                } else {
                    sdk_overrides()?.golem_rust_dependency()
                };
                doc["dependencies"]["jiff"] = dep("1.0.1", &[]);
                doc["dependencies"]["golem-rust"] = sdk_dependency.as_toml_item(&[
                    "export_golem_agentic",
                    "macro",
                    "serde_json_types",
                ])?;
                doc["dependencies"]["serde"] = dep("1", &["derive"]);
                doc["dependencies"]["url"] = dep("2.5.7", &[]);
                doc["dependencies"]["uuid"] = dep("1.18.1", &["v4"]);
            }
        }
        for (name, dependency) in self.config.dependencies() {
            doc["dependencies"][name] = config::dependency_item(dependency);
        }

        std::fs::write(path, doc.to_string())
            .map_err(|e| anyhow!("Failed to write Cargo.toml file: {e}"))?;

        Ok(())
    }

    /// Generates the lib.rs source file
    fn generate_lib_rs(&mut self, path: &Utf8Path) -> anyhow::Result<()> {
        let tokens = self.generate_lib_rs_tokens()?;
        debug!("raw lib.rs:\n {}", tokens);
        let formatted = prettyplease::unparse(&syn::parse2(tokens)?);
        std::fs::write(path, formatted).map_err(|e| anyhow!("Failed to write lib.rs file: {e}"))?;
        Ok(())
    }

    /// Generates the TokenStream for lib.rs content
    fn generate_lib_rs_tokens(&mut self) -> anyhow::Result<TokenStream> {
        match self.mode {
            RustBridgeMode::ExternalRest => self.generate_external_lib_rs_tokens(),
            RustBridgeMode::GuestWasmRpc => self.generate_guest_lib_rs_tokens(),
        }
    }

    fn generate_external_lib_rs_tokens(&mut self) -> anyhow::Result<TokenStream> {
        let agent_type_name = self.agent_type.type_name.0.clone();
        let client_struct_name = Ident::new(&agent_type_name, Span::call_site());

        let constructor_input = self.agent_type.constructor.input_schema.clone();
        let constructor_param_defs = self.input_param_defs(&constructor_input)?;
        let constructor_params_value = self.input_param_value(&constructor_input)?;

        let mut methods = Vec::new();
        for method in self.agent_type.methods.clone() {
            methods.extend(self.methods(&method)?);
        }

        let local_configs: Vec<AgentConfigDeclarationSchema> = self
            .agent_type
            .config
            .iter()
            .filter(|c| c.source == AgentConfigSource::Local)
            .cloned()
            .collect();

        let mut config_param_names = Vec::new();
        let mut config_param_types = Vec::new();
        let mut config_encode_stmts = Vec::new();
        for config in &local_configs {
            let param_name_str = format!(
                "config_{}",
                config
                    .path
                    .iter()
                    .map(|s| s.to_snake_case())
                    .collect::<Vec<_>>()
                    .join("_")
            );
            let param_name = Ident::new(&self.to_rust_ident(&param_name_str), Span::call_site());
            let param_type = self.type_reference(&config.value_type, false)?;
            config_param_names.push(param_name.clone());
            config_param_types.push(quote! { Option<#param_type> });

            let path_segments: Vec<TokenStream> = config
                .path
                .iter()
                .map(|s| quote! { #s.to_string() })
                .collect();
            let value_encode =
                self.emit_encode_expr(quote! { value }, &config.value_type, false, 0)?;
            let config_graph = typed_schema_value_with_projected_defs(
                &self.agent_type.schema,
                config.value_type.clone(),
                SchemaValue::Bool(false),
            )
            .graph()
            .clone();
            let config_graph_json = serde_json::to_string(&config_graph)?;
            config_encode_stmts.push(quote! {
                if let Some(value) = #param_name {
                    let __config_value: crate::__golem_bridge_runtime::schema::SchemaValue = (|| -> Result<crate::__golem_bridge_runtime::schema::SchemaValue, String> {
                        #value_encode
                    })().map_err(|__e| crate::__golem_bridge_runtime::ClientError::InvocationFailed { message: format!("Failed to encode config value: {__e}") })?;
                    let __config_graph: crate::__golem_bridge_runtime::schema::SchemaGraph =
                        serde_json::from_str(#config_graph_json)
                            .map_err(|__e| crate::__golem_bridge_runtime::ClientError::InvocationFailed { message: format!("Failed to load config schema: {__e}") })?;
                    let __config_json = golem_common::schema::render::to_json_value(
                        &__config_graph,
                        &__config_graph.root,
                        &__config_value,
                    ).map_err(|__e| crate::__golem_bridge_runtime::ClientError::InvocationFailed { message: format!("Failed to render config value: {__e}") })?;
                    agent_config.push(golem_client::model::AgentConfigEntryDto {
                        path: vec![#(#path_segments),*],
                        value: __config_json.into(),
                    });
                }
            });
        }

        let durable = self.agent_type.mode == AgentMode::Durable;
        let config_type = match config_param_types.as_slice() {
            [] => quote! { () },
            [config_type] => quote! { #config_type },
            config_types => quote! { (#(#config_types),*) },
        };
        let bind_config = match config_param_names.as_slice() {
            [] => quote! {},
            [name] => quote! { let #name = options.config; },
            names => quote! { let (#(#names),*) = options.config; },
        };
        let global_config = self.global_config();

        let upsert_doc = if durable {
            "Addresses the keyed agent of the constructor parameters. It does not contact the server: the server creates the agent on the first invocation when it is missing."
        } else {
            "Addresses the agent type; each invocation runs on a new one-shot instance."
        };
        let actor_id_method_name = durable.then(|| {
            let mut names = ParameterNaming::new();
            for method in &self.agent_type.methods {
                names.reserve(self.method_ident(method).to_string());
                names.reserve(self.trigger_method_ident(method).to_string());
                names.reserve(self.schedule_method_ident(method).to_string());
                names.reserve(self.internal_method_ident(method).to_string());
            }
            Self::ident_from_name(names.fresh("actor_id"))
        });
        let durable_constructors = durable.then(|| {
            quote! {
                /// Creates an agent, and returns after its initialization.
                ///
                /// With `keyed`, it creates the keyed agent of the constructor parameters and fails
                /// with [`ClientError::Conflict`](crate::__golem_bridge_runtime::ClientError::Conflict)
                /// when that agent exists; otherwise the new agent has no key and a new ID. `config`
                /// overrides local configuration values, and `env` adds environment variables to the
                /// ones the manifest defines.
                pub async fn create(#(#constructor_param_defs,)* options: crate::__golem_bridge_runtime::CreateOptions<#config_type>) -> Result<Self, crate::__golem_bridge_runtime::ClientError> {
                    let constructor_parameters: crate::__golem_bridge_runtime::schema::SchemaValue = #constructor_params_value;
                    let mut agent_config = Vec::new();
                    #bind_config
                    #(#config_encode_stmts)*
                    let config = CONFIG.get().expect("Configuration has not been set");
                    let reference = crate::__golem_bridge_runtime::create_agent(
                        config,
                        #agent_type_name,
                        constructor_parameters,
                        options.keyed,
                        agent_config,
                        options.env,
                    ).await?;
                    let agent_id = golem_common::model::AgentId(reference.agent_id);
                    Ok(Self {
                        constructor_parameters: None,
                        target: Some((agent_id, reference.agent_fingerprint)),
                        agent_id: std::sync::Arc::new(std::sync::OnceLock::from(agent_id)),
                    })
                }

                /// Addresses the existing agent with the ID. It never creates the agent: an unknown
                /// ID, or the ID of an agent of another type, fails with
                /// [`ClientError::NotFound`](crate::__golem_bridge_runtime::ClientError::NotFound).
                pub async fn get_by_id(agent_id: golem_common::model::AgentId) -> Result<Self, crate::__golem_bridge_runtime::ClientError> {
                    let config = CONFIG.get().expect("Configuration has not been set");
                    let fingerprint = crate::__golem_bridge_runtime::agent_fingerprint(config, #agent_type_name, agent_id).await?;
                    Ok(Self {
                        constructor_parameters: None,
                        target: Some((agent_id, fingerprint)),
                        agent_id: std::sync::Arc::new(std::sync::OnceLock::from(agent_id)),
                    })
                }

                /// Returns the ID of the agent. A client of `upsert` asks the server the first time,
                /// and the server creates the agent when it is missing.
                pub async fn agent_id(&self) -> Result<golem_common::model::AgentId, crate::__golem_bridge_runtime::ClientError> {
                    if let Some(agent_id) = self.agent_id.get() {
                        return Ok(*agent_id);
                    }
                    let config = CONFIG.get().expect("Configuration has not been set");
                    let reference = crate::__golem_bridge_runtime::upsert_agent(
                        config,
                        #agent_type_name,
                        self.keyed_parameters()?.clone(),
                    ).await?;
                    let agent_id = golem_common::model::AgentId(reference.agent_id);
                    Ok(*self.agent_id.get_or_init(|| agent_id))
                }

                /// Returns the ID of the actor; the same as `agent_id`.
                pub async fn #actor_id_method_name(&self) -> Result<golem_common::model::AgentId, crate::__golem_bridge_runtime::ClientError> {
                    self.agent_id().await
                }
            }
        });
        let client_fields = if durable {
            quote! {
                /// The constructor parameters used by a client of `upsert` to address the agent by key.
                constructor_parameters: Option<crate::__golem_bridge_runtime::schema::SchemaValue>,
                /// The ID and the fingerprint of the agent of a client of `create` or `get_by_id`;
                /// its invocations name the agent by them.
                target: Option<(golem_common::model::AgentId, uuid::Uuid)>,
                agent_id: std::sync::Arc<std::sync::OnceLock<golem_common::model::AgentId>>,
            }
        } else {
            quote! {
                constructor_parameters: Option<crate::__golem_bridge_runtime::schema::SchemaValue>,
            }
        };
        let upsert_fields = if durable {
            quote! {
                constructor_parameters: Some(constructor_parameters),
                target: None,
                agent_id: std::sync::Arc::new(std::sync::OnceLock::new()),
            }
        } else {
            quote! { constructor_parameters: Some(constructor_parameters), }
        };
        let invocation_target = if durable {
            quote! {
                let (agent_id, parameters, expected_fingerprint) = match &self.target {
                    Some((agent_id, fingerprint)) => (Some(agent_id.0), None, Some(*fingerprint)),
                    None => (None, Some(self.keyed_parameters()?.clone()), None),
                };
            }
        } else {
            quote! {
                let (agent_id, parameters, expected_fingerprint) =
                    (None, Some(self.keyed_parameters()?.clone()), None);
            }
        };

        let (portable_type_definitions, client_type_definitions, type_codecs) =
            self.external_type_parts()?;
        let (portable_multimodals, client_multimodals, multimodal_codecs) =
            self.external_multimodal_parts()?;
        let languages = self.languages_module();
        let mimetypes = self.mimetypes_module();
        let units = self.units_module();
        let portable_helpers = self.external_portable_helpers();
        let helper_codecs = self.external_helper_codecs();
        let runtime_prelude = RustRuntimeConfig::new(self.mode)
            .with_root_golem_server_reexport(!self.root_type_name_conflicts("GolemServer"))
            .with_root_reconnect_policy_reexport(!self.root_type_name_conflicts("ReconnectPolicy"))
            .generated_prelude();

        let tokens = quote! {
            #![allow(unused)]
            #![allow(non_snake_case)]
            #![allow(clippy::all)]

            #portable_helpers

            #portable_type_definitions

            #portable_multimodals

            #languages

            #mimetypes

            #units

            #[cfg(feature = "client")]
            mod __golem_bridge_client {
            use super::*;

            #runtime_prelude

            #client_type_definitions

            #client_multimodals

            #helper_codecs

            #type_codecs

            #multimodal_codecs

            #[derive(Debug, Clone)]
            pub struct #client_struct_name {
                #client_fields
            }

            impl #client_struct_name {
                #[doc = #upsert_doc]
                pub fn upsert(#(#constructor_param_defs),*) -> Result<Self, crate::__golem_bridge_runtime::ClientError> {
                    let constructor_parameters: crate::__golem_bridge_runtime::schema::SchemaValue = #constructor_params_value;
                    Ok(Self { #upsert_fields })
                }

                #durable_constructors

                /// Returns the configured worker service URL.
                pub fn worker_service_url() -> reqwest::Url {
                    CONFIG.get().expect("Configuration has not been set").server.url()
                }

                /// Returns the configured authentication token.
                pub fn auth_token() -> golem_client::Security {
                    CONFIG.get().expect("Configuration has not been set").server.token()
                }

                /// The constructor parameters that name a keyed agent.
                fn keyed_parameters(&self) -> Result<&crate::__golem_bridge_runtime::schema::SchemaValue, crate::__golem_bridge_runtime::ClientError> {
                    self.constructor_parameters.as_ref().ok_or_else(|| crate::__golem_bridge_runtime::ClientError::InvocationFailed {
                        message: format!("The {} client addresses an agent by ID and has no constructor parameters", #agent_type_name),
                    })
                }

                #(#methods)*

                async fn invoke(
                    &self,
                    method_name: &str,
                    method_parameters: crate::__golem_bridge_runtime::schema::SchemaValue,
                    mode: golem_client::model::AgentInvocationMode,
                    schedule_at: Option<jiff::Timestamp>,
                ) -> Result<golem_client::model::AgentInvocationResult, crate::__golem_bridge_runtime::ClientError> {
                    let config = CONFIG.get().expect("Configuration has not been set");
                    #invocation_target
                    let environment_id = crate::__golem_bridge_runtime::environment_id(config).await?;
                    let client = golem_client::api::AgentClientLive {
                        context: crate::__golem_bridge_runtime::api_context(config),
                    };
                    let response = golem_client::api::AgentClient::invoke_agent(
                        &client,
                        &environment_id,
                        #agent_type_name,
                        None,
                        &golem_client::model::AgentInvocationRequest {
                            agent_id,
                            parameters: parameters
                                .map(crate::__golem_bridge_runtime::schema::ExternalSchemaValue::try_from)
                                .transpose()
                                .map_err(|__e| crate::__golem_bridge_runtime::ClientError::InvocationFailed {
                                    message: format!("Failed to validate constructor parameters: {__e}"),
                                })?,
                            method: method_name.to_string(),
                            method_parameters: crate::__golem_bridge_runtime::schema::ExternalSchemaValue::try_from(
                                method_parameters,
                            ).map_err(|__e| crate::__golem_bridge_runtime::ClientError::InvocationFailed {
                                message: format!("Failed to validate method parameters: {__e}"),
                            })?,
                            mode,
                            schedule_at,
                            expected_fingerprint,
                        },
                    )
                    .await?;
                    Ok(response)
                }
            }

            #global_config

            pub use crate::__golem_bridge_runtime::CreateOptions;
            }

            #[cfg(feature = "client")]
            pub use __golem_bridge_client::*;
        };

        Ok(tokens)
    }

    fn generate_guest_lib_rs_tokens(&mut self) -> anyhow::Result<TokenStream> {
        let agent_type_name = self.agent_type.type_name.0.clone();
        let client_struct_name = Ident::new(
            &Self::guest_client_struct_name_string(&agent_type_name),
            Span::call_site(),
        );

        let constructor_input = self.agent_type.constructor.input_schema.clone();
        let constructor_param_names = self.input_param_ident_names_unique(&constructor_input)?;
        let constructor_param_defs =
            self.input_param_defs_with_ident_names(&constructor_input, &constructor_param_names)?;
        let constructor_params_value =
            self.guest_input_wire(&constructor_input, &constructor_param_names, false)?;

        let local_configs: Vec<AgentConfigDeclarationSchema> = self
            .agent_type
            .config
            .iter()
            .filter(|c| c.source == AgentConfigSource::Local)
            .cloned()
            .collect();

        let mut impl_names = ParameterNaming::new();
        let guest_method_names = self.allocate_guest_method_names(&mut impl_names)?;
        let durable = self.agent_type.mode == AgentMode::Durable;
        let upsert_method_name = Self::ident_from_name(impl_names.fresh("upsert"));
        let create_method_name = durable.then(|| Self::ident_from_name(impl_names.fresh("create")));
        let get_by_id_method_name =
            durable.then(|| Self::ident_from_name(impl_names.fresh("get_by_id")));
        let agent_id_method_name =
            durable.then(|| Self::ident_from_name(impl_names.fresh("agent_id")));
        let actor_id_method_name =
            durable.then(|| Self::ident_from_name(impl_names.fresh("actor_id")));
        let with_scope_card_method_name =
            Self::ident_from_name(impl_names.fresh("with_scope_card"));
        let set_default_scope_card_method_name =
            Self::ident_from_name(impl_names.fresh("set_default_scope_card"));
        let clear_default_scope_card_method_name =
            Self::ident_from_name(impl_names.fresh("clear_default_scope_card"));
        let scoped_client_struct_name = Ident::new(
            &format!("{client_struct_name}WithScopeCard"),
            Span::call_site(),
        );

        let mut methods = Vec::new();
        let mut scoped_methods = Vec::new();
        for (method, names) in self
            .agent_type
            .methods
            .clone()
            .iter()
            .zip(guest_method_names.iter())
        {
            methods.extend(self.guest_methods(method, names)?);
            scoped_methods.push(self.guest_await_method_via(
                method,
                names,
                quote! { self.client },
                quote! { Some(self.scope_card) },
            )?);
        }

        let mut config_param_names = Vec::new();
        let mut config_param_types = Vec::new();
        let mut config_encode_stmts = Vec::new();
        let mut config_names = ParameterNaming::new();
        config_names.reserve_many(constructor_param_names.clone());
        let options_param =
            Self::ident_from_name(config_names.fresh(self.to_rust_ident("__golem_bridge_options")));
        let agent_config_values = Self::ident_from_name(
            config_names.fresh(self.to_rust_ident("__golem_bridge_agent_config_values")),
        );
        for config in &local_configs {
            let param_name_str = format!(
                "__golem_bridge_config_{}",
                config
                    .path
                    .iter()
                    .map(|s| s.to_snake_case())
                    .collect::<Vec<_>>()
                    .join("_")
            );
            let param_name =
                Self::ident_from_name(config_names.fresh(self.to_rust_ident(&param_name_str)));
            let param_type = self.type_reference(&config.value_type, false)?;
            config_param_names.push(param_name.clone());
            config_param_types.push(quote! { Option<#param_type> });

            let path_segments: Vec<TokenStream> = config
                .path
                .iter()
                .map(|s| quote! { #s.to_string() })
                .collect();
            let value_encode = self.guest_wire_tree(quote! { value }, &config.value_type, false)?;
            let config_graph = typed_schema_value_with_projected_defs(
                &self.agent_type.schema,
                config.value_type.clone(),
                SchemaValue::Bool(false),
            )
            .graph()
            .clone();
            let config_graph = schema_graph::graph_clone(self.schema_graphs.intern(config_graph));
            config_encode_stmts.push(quote! {
                if let Some(value) = #param_name {
                    let __config_value = #value_encode.map_err(|message| crate::__golem_bridge_runtime::ClientError::ConfigEncodingFailed { message })?;
                    #agent_config_values.push(golem_rust::golem_agentic::golem::agent::common::TypedAgentConfigValue {
                        path: vec![#(#path_segments),*],
                        value: __wire::TypedSchemaValue { graph: #config_graph, value: __config_value },
                    });
                }
            });
        }

        let config_type = match config_param_types.as_slice() {
            [] => quote! { () },
            [config_type] => quote! { #config_type },
            config_types => quote! { (#(#config_types),*) },
        };
        let bind_config = match config_param_names.as_slice() {
            [] => quote! {},
            [name] => quote! { let #name = #options_param.config; },
            names => quote! { let (#(#names),*) = #options_param.config; },
        };
        let upsert_doc = if durable {
            "Connects to the keyed agent of the constructor parameters, and creates it when it is missing. An initialized agent is reused without rerunning its constructor."
        } else {
            "Connects to the agent type; each invocation runs on a new one-shot instance."
        };
        let new_client = quote! {
            Self {
                wasm_rpc,
                __golem_default_scope_card: ::core::default::Default::default(),
            }
        };
        let durable_constructors = durable.then(|| {
            let create_method_name = create_method_name.as_ref().expect("durable agents allocate create");
            let get_by_id_method_name = get_by_id_method_name.as_ref().expect("durable agents allocate get_by_id");
            let agent_id_method_name = agent_id_method_name.as_ref().expect("durable agents allocate agent_id");
            let actor_id_method_name = actor_id_method_name.as_ref().expect("durable agents allocate actor_id");
            quote! {
                /// Creates a durable agent, and returns after its successful initialization.
                ///
                /// With `keyed`, it creates the keyed agent of the constructor parameters and fails
                /// with [`golem_rust::GolemReflectError::Conflict`] when it already exists. Otherwise
                /// the new agent has no key and a new ID. `config` overrides the agent's local
                /// configuration, and `env` adds environment variables to the ones the manifest defines.
                pub async fn #create_method_name(
                    #(#constructor_param_defs,)*
                    #options_param: golem_rust::CreateOptions<#config_type>,
                ) -> Result<Self, crate::__golem_bridge_runtime::ClientError> {
                    let mut #agent_config_values = Vec::new();
                    #bind_config
                    #(#config_encode_stmts)*
                    let constructor_value = #constructor_params_value;
                    let wasm_rpc = golem_rust::agentic::__create_agent(
                        #agent_type_name,
                        constructor_value,
                        golem_rust::CreateOptions {
                            keyed: #options_param.keyed,
                            config: #agent_config_values,
                            env: #options_param.env,
                        },
                    )
                    .await
                    .map_err(crate::__golem_bridge_runtime::ClientError::from)?;
                    Ok(#new_client)
                }

                /// Connects to the existing agent with the ID. It never creates the agent: an
                /// unknown ID, or the ID of an agent of another type, fails with
                /// [`golem_rust::GolemReflectError::RemoteNotFound`].
                pub async fn #get_by_id_method_name(agent_id: &golem_rust::AgentId) -> Result<Self, crate::__golem_bridge_runtime::ClientError> {
                    let wasm_rpc = golem_rust::agentic::__get_agent_by_id(#agent_type_name, agent_id)
                        .await
                        .map_err(crate::__golem_bridge_runtime::ClientError::from)?;
                    Ok(#new_client)
                }

                /// Returns the ID of the agent. On a client of `upsert` it creates the agent when it
                /// is missing, without invoking a method.
                pub async fn #agent_id_method_name(&self) -> Result<golem_rust::AgentId, crate::__golem_bridge_runtime::ClientError> {
                    golem_rust::agentic::__agent_id(&self.wasm_rpc)
                        .await
                        .map_err(crate::__golem_bridge_runtime::ClientError::from)
                }

                /// Returns the ID of the actor; the same as the agent ID accessor.
                pub async fn #actor_id_method_name(&self) -> Result<golem_rust::AgentId, crate::__golem_bridge_runtime::ClientError> {
                    self.#agent_id_method_name().await
                }
            }
        });

        let type_definitions = self.type_definitions()?;
        let multimodals = self.multimodals()?;
        let stream_factories = self.guest_stream_factories()?;
        let languages = self.languages_module();
        let mimetypes = self.mimetypes_module();
        let units = self.units_module();
        let helper_types = self.guest_helper_types();
        let runtime_prelude = RustRuntimeConfig::new(self.mode).generated_prelude();
        let schema_graphs = self.schema_graphs.definitions();

        let tokens = quote! {
            #![allow(unused)]
            #![allow(non_snake_case)]
            #![allow(clippy::all)]

            #runtime_prelude

            #schema_graphs

            #[derive(Debug)]
            pub struct #client_struct_name {
                wasm_rpc: golem_rust::golem_agentic::golem::agent::host::WasmRpc,
                __golem_default_scope_card: golem_rust::permissions::__DefaultScopeCard,
            }

            impl #client_struct_name {
                #[doc = #upsert_doc]
                pub async fn #upsert_method_name(#(#constructor_param_defs),*) -> Result<Self, crate::__golem_bridge_runtime::ClientError> {
                    let constructor_value = #constructor_params_value;
                    let wasm_rpc = golem_rust::agentic::__upsert_agent(#agent_type_name, constructor_value)
                        .await
                        .map_err(crate::__golem_bridge_runtime::ClientError::from)?;
                    Ok(#new_client)
                }

                #durable_constructors

                /// Returns a view of this client whose awaited method calls lend
                /// `scope_card` to the callee for the duration of each invocation.
                ///
                /// The card is borrowed, never consumed. Trigger and scheduled
                /// invocations do not accept a scope card.
                pub fn #with_scope_card_method_name<'a>(
                    &'a self,
                    scope_card: &'a golem_rust::permissions::ScopeCard,
                ) -> #scoped_client_struct_name<'a> {
                    #scoped_client_struct_name {
                        client: self,
                        scope_card,
                    }
                }

                /// Lends `scope_card` to the callee of every awaited method call
                /// of this client that does not use its own scope card.
                ///
                /// A scope card is valid only during the invocation that derived it.
                /// Clear the default, or drop the client, before that invocation ends;
                /// a later awaited call with the retired default fails with `denied`.
                ///
                /// The default is a weak borrow: it does not keep the scope card alive, and an
                /// awaited call panics once the scope card is dropped.
                pub fn #set_default_scope_card_method_name(
                    &mut self,
                    scope_card: &golem_rust::permissions::ScopeCard,
                ) {
                    self.__golem_default_scope_card.set(scope_card);
                }

                /// Stops lending the client's default scope card.
                pub fn #clear_default_scope_card_method_name(&mut self) {
                    self.__golem_default_scope_card.clear();
                }

                #(#methods)*
            }

            /// A view of an agent client whose awaited method calls lend a
            /// scope card to the callee.
            pub struct #scoped_client_struct_name<'a> {
                client: &'a #client_struct_name,
                scope_card: &'a golem_rust::permissions::ScopeCard,
            }

            impl<'a> #scoped_client_struct_name<'a> {
                #(#scoped_methods)*
            }

            #stream_factories

            #type_definitions

            #multimodals

            #languages

            #mimetypes

            #units

            #helper_types
        };

        Ok(tokens)
    }

    fn guest_stream_factories(&mut self) -> anyhow::Result<TokenStream> {
        let mut factories = Vec::new();
        let mut names = ParameterNaming::new();
        for (_, name) in self.type_naming.types() {
            names.reserve(name.0.clone());
        }
        let mut index = 0;
        while index < self.stream_items.len() {
            let item = self.stream_items[index].clone();
            let json = serde_json::to_value(&item)?;
            let label = match self.type_naming.type_name_for_type(&item) {
                Some(RustTypeName(name)) => name.to_snake_case(),
                _ => json["kind"]
                    .as_str()
                    .ok_or_else(|| anyhow!("Missing schema kind"))?
                    .to_snake_case(),
            };
            let name = Self::ident_from_name(names.fresh(format!("new_{label}_stream")));
            let doc = format!(
                "Creates a native stream with item schema `{json}`.\n\nUse this factory instead of `AgentStream::new` for generated items: its consuming, fallible codecs preserve this schema even when multiple schemas share a Rust type. Write concurrently with the awaited invocation or reader; each write waits for acceptance. A codec rejection consumes the item, sends nothing, and leaves the writer usable. Dropping the writer produces EOF. Dropping the reader is observed by subsequent writes. Forward the unread reader directly to transfer the original endpoint without decoding items."
            );
            let ty = self.type_reference(&item, false)?;
            let encode = self.guest_wire_tree(quote! { item }, &item, true)?;
            let decode = self.guest_wire_decode_expr(quote! { root }, &item, false, 0)?;
            factories.push(quote! {
                #[doc = #doc]
                pub fn #name() -> (golem_rust::agentic::AgentStreamWriter<#ty>, golem_rust::agentic::AgentStream<#ty>) {
                    golem_rust::agentic::AgentStream::new_with_wire_codecs(
                        |item: #ty| async move { #encode },
                        |tree: __wire::SchemaValueTree| -> Result<#ty, String> {
                            let root = tree.root;
                            let mut reader = golem_rust::schema::wit::direct::WireReader::new(tree.value_nodes);
                            let __reader = &mut reader;
                            let value = #decode?;
                            reader.finish().map_err(|e| e.to_string())?;
                            Ok(value)
                        },
                    )
                }
            });
            index += 1;
        }
        Ok(quote! { #(#factories)* })
    }

    fn global_config(&self) -> TokenStream {
        quote! {
            static CONFIG: std::sync::OnceLock<golem_client::bridge::Configuration> = std::sync::OnceLock::new();

            /// Configures the client with the default reconnect window for streaming calls.
            pub fn configure(server: golem_client::bridge::GolemServer, app_name: &str, env_name: &str) {
                configure_with_reconnect(
                    server,
                    app_name,
                    env_name,
                    golem_client::bridge::ReconnectPolicy::Within(golem_client::bridge::DEFAULT_RECONNECT_WINDOW),
                );
            }

            /// Configures the client with the reconnect policy of its streaming calls.
            pub fn configure_with_reconnect(
                server: golem_client::bridge::GolemServer,
                app_name: &str,
                env_name: &str,
                reconnect: golem_client::bridge::ReconnectPolicy,
            ) {
                CONFIG
                    .set(golem_client::bridge::Configuration {
                        app_name: app_name.to_string(),
                        env_name: env_name.to_string(),
                        server,
                        reconnect,
                    })
                    .map_err(|_| ())
                    .expect("Configuration has already been set");
            }
        }
    }

    fn external_portable_helpers(&self) -> TokenStream {
        let client_name = &self.agent_type.type_name.0;
        let quantity = Self::external_quantity_type();
        let helper_reexports = [
            "AgentBinary",
            "AgentText",
            "Quantity",
            "QuantityUnit",
            "QuantityValue",
            "UnstructuredText",
            "UnstructuredBinary",
            "AnyLanguage",
            "AllowedLanguages",
            "AllowedMimeTypes",
        ]
        .into_iter()
        .map(|name| {
            let ident = Ident::new(name, Span::call_site());
            if name == client_name {
                quote! {
                    #[cfg(not(feature = "client"))]
                    pub use __golem_bridge_types::#ident;
                }
            } else {
                quote! { pub use __golem_bridge_types::#ident; }
            }
        });

        quote! {
            pub mod __golem_bridge_types {
            #[derive(Debug, Clone, PartialEq, Eq)]
            #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
            pub struct AgentBinary {
                pub bytes: Vec<u8>,
                pub mime_type: Option<String>,
            }

            #[derive(Debug, Clone, PartialEq, Eq)]
            #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
            pub struct AgentText {
                pub text: String,
                pub language: Option<String>,
            }

            #quantity

            pub trait AllowedLanguages: std::fmt::Debug + Clone {
                fn all() -> &'static [&'static str];
                fn from_language_code(code: &str) -> Option<Self> where Self: Sized;
                fn to_language_code(&self) -> String;
            }

            #[derive(Debug, Clone, PartialEq, Eq)]
            #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
            pub struct AnyLanguage(String);

            impl AnyLanguage {
                pub fn new(code: impl Into<String>) -> Self { Self(code.into()) }
            }

            impl AllowedLanguages for AnyLanguage {
                fn all() -> &'static [&'static str] { &[] }
                fn from_language_code(code: &str) -> Option<Self> { Some(Self::new(code)) }
                fn to_language_code(&self) -> String { self.0.clone() }
            }

            #[derive(Debug, Clone)]
            #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
            pub enum UnstructuredText<LC: AllowedLanguages = AnyLanguage> {
                Url(String),
                Text { text: String, language_code: Option<LC> },
            }

            impl<T: AllowedLanguages> UnstructuredText<T> {
                pub fn from_inline(text: impl Into<String>, language_code: T) -> Self {
                    Self::Text { text: text.into(), language_code: Some(language_code) }
                }
            }

            impl UnstructuredText<AnyLanguage> {
                pub fn from_url_any(url: impl Into<String>) -> Self { Self::Url(url.into()) }
                pub fn from_inline_any(text: impl Into<String>) -> Self {
                    Self::Text { text: text.into(), language_code: None }
                }
            }

            pub trait AllowedMimeTypes: std::fmt::Debug + Clone {
                fn all() -> &'static [&'static str];
                fn from_mime_type(mime_type: &str) -> Option<Self> where Self: Sized;
                fn to_mime_type(&self) -> String;
            }

            impl AllowedMimeTypes for String {
                fn all() -> &'static [&'static str] { &[] }
                fn from_mime_type(mime_type: &str) -> Option<Self> { Some(mime_type.to_string()) }
                fn to_mime_type(&self) -> String { self.clone() }
            }

            #[derive(Debug, Clone)]
            #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
            pub enum UnstructuredBinary<MT: AllowedMimeTypes = String> {
                Url(String),
                Inline { data: Vec<u8>, mime_type: MT },
            }

            impl<T: AllowedMimeTypes> UnstructuredBinary<T> {
                pub fn from_inline(data: Vec<u8>, mime_type: T) -> Self {
                    Self::Inline { data, mime_type }
                }
                pub fn from_url(url: impl Into<String>) -> Self { Self::Url(url.into()) }
            }
            }

            #(#helper_reexports)*
        }
    }

    /// The portable counterpart of the SDK's `Quantity<U>`: the unit marker `U`
    /// carries the accepted units, and every constructor checks the unit.
    fn external_quantity_type() -> TokenStream {
        quote! {
            pub trait QuantityUnit: 'static {
                fn base_unit() -> &'static str;

                /// If empty, only the base unit is accepted.
                fn allowed_suffixes() -> &'static [&'static str] {
                    &[]
                }
            }

            #[derive(Debug, Clone, PartialEq, Eq)]
            #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
            pub struct QuantityValue {
                pub mantissa: i64,
                pub scale: i32,
                pub unit: String,
            }

            #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
            #[cfg_attr(feature = "serde", serde(try_from = "QuantityValue", into = "QuantityValue", bound = ""))]
            pub struct Quantity<U: QuantityUnit> {
                value: QuantityValue,
                _unit: std::marker::PhantomData<U>,
            }

            impl<U: QuantityUnit> Quantity<U> {
                pub fn new(mantissa: i64, scale: i32, unit: impl Into<String>) -> Result<Self, String> {
                    Self::from_quantity_value(QuantityValue { mantissa, scale, unit: unit.into() })
                }

                pub fn from_quantity_value(value: QuantityValue) -> Result<Self, String> {
                    let allowed = U::allowed_suffixes();
                    let unit_allowed = if allowed.is_empty() {
                        value.unit == U::base_unit()
                    } else {
                        allowed.contains(&value.unit.as_str())
                    };
                    if !unit_allowed {
                        return Err(format!("Quantity unit '{}' is not allowed", value.unit));
                    }
                    Ok(Self { value, _unit: std::marker::PhantomData })
                }

                pub fn as_quantity_value(&self) -> &QuantityValue {
                    &self.value
                }

                pub fn into_quantity_value(self) -> QuantityValue {
                    self.value
                }
            }

            impl<U: QuantityUnit> Clone for Quantity<U> {
                fn clone(&self) -> Self {
                    Self { value: self.value.clone(), _unit: std::marker::PhantomData }
                }
            }

            impl<U: QuantityUnit> std::fmt::Debug for Quantity<U> {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.debug_struct("Quantity").field("value", &self.value).finish()
                }
            }

            impl<U: QuantityUnit> PartialEq for Quantity<U> {
                fn eq(&self, other: &Self) -> bool {
                    self.value == other.value
                }
            }

            impl<U: QuantityUnit> Eq for Quantity<U> {}

            impl<U: QuantityUnit> TryFrom<QuantityValue> for Quantity<U> {
                type Error = String;

                fn try_from(value: QuantityValue) -> Result<Self, String> {
                    Self::from_quantity_value(value)
                }
            }

            impl<U: QuantityUnit> From<Quantity<U>> for QuantityValue {
                fn from(value: Quantity<U>) -> Self {
                    value.value
                }
            }
        }
    }

    /// Bare `text` and `binary` values in guest bridges. The SDK spells them as
    /// annotated `String` and `Vec<u8>` fields, which drop the language and the
    /// MIME type, so the bridge carries the whole value as in external bridges.
    fn guest_helper_types(&self) -> TokenStream {
        let reexports = ["AgentBinary", "AgentText"]
            .into_iter()
            .filter(|name| !self.root_type_name_conflicts(name))
            .map(|name| {
                let ident = Ident::new(name, Span::call_site());
                quote! { pub use __golem_bridge_types::#ident; }
            });
        quote! {
            pub mod __golem_bridge_types {
                #[derive(Debug, Clone, PartialEq, Eq)]
                pub struct AgentBinary {
                    pub bytes: Vec<u8>,
                    pub mime_type: Option<String>,
                }

                #[derive(Debug, Clone, PartialEq, Eq)]
                pub struct AgentText {
                    pub text: String,
                    pub language: Option<String>,
                }
            }

            #(#reexports)*
        }
    }

    fn external_helper_codecs(&self) -> TokenStream {
        quote! {
            fn encode_unstructured_text<T: crate::__golem_bridge_types::AllowedLanguages>(
                value: crate::__golem_bridge_types::UnstructuredText<T>,
            ) -> Result<crate::__golem_bridge_runtime::schema::SchemaValue, String> {
                match value {
                    crate::__golem_bridge_types::UnstructuredText::Text { text, language_code } => Ok(
                        crate::__golem_bridge_runtime::schema::SchemaValue::Variant(
                            crate::__golem_bridge_runtime::schema::VariantValuePayload {
                                case: 0,
                                payload: Some(Box::new(crate::__golem_bridge_runtime::schema::SchemaValue::Text(
                                    crate::__golem_bridge_runtime::schema::TextValuePayload {
                                        text,
                                        language: language_code.map(|code| code.to_language_code()),
                                    },
                                ))),
                            },
                        ),
                    ),
                    crate::__golem_bridge_types::UnstructuredText::Url(url) => Ok(
                        crate::__golem_bridge_runtime::schema::SchemaValue::Variant(
                            crate::__golem_bridge_runtime::schema::VariantValuePayload {
                                case: 1,
                                payload: Some(Box::new(crate::__golem_bridge_runtime::schema::SchemaValue::Url { url })),
                            },
                        ),
                    ),
                }
            }

            fn decode_unstructured_text<T: crate::__golem_bridge_types::AllowedLanguages>(
                value: crate::__golem_bridge_runtime::schema::SchemaValue,
            ) -> Result<crate::__golem_bridge_types::UnstructuredText<T>, String> {
                match value {
                    crate::__golem_bridge_runtime::schema::SchemaValue::Variant(
                        crate::__golem_bridge_runtime::schema::VariantValuePayload { case: 0, payload },
                    ) => match payload.map(|payload| *payload) {
                        Some(crate::__golem_bridge_runtime::schema::SchemaValue::Text(payload)) => {
                            let language_code = payload.language
                                .map(|code| T::from_language_code(&code).ok_or_else(||
                                    format!("Language code '{code}' is not allowed for UnstructuredText")))
                                .transpose()?;
                            Ok(crate::__golem_bridge_types::UnstructuredText::Text { text: payload.text, language_code })
                        }
                        Some(other) => Err(format!("Expected inline UnstructuredText payload, got: {other:?}")),
                        None => Err("Missing inline UnstructuredText payload".to_string()),
                    },
                    crate::__golem_bridge_runtime::schema::SchemaValue::Variant(
                        crate::__golem_bridge_runtime::schema::VariantValuePayload { case: 1, payload },
                    ) => match payload.map(|payload| *payload) {
                        Some(crate::__golem_bridge_runtime::schema::SchemaValue::Url { url }) =>
                            Ok(crate::__golem_bridge_types::UnstructuredText::Url(url)),
                        Some(other) => Err(format!("Expected UnstructuredText URL payload, got: {other:?}")),
                        None => Err("Missing UnstructuredText URL payload".to_string()),
                    },
                    other => Err(format!("Expected UnstructuredText schema value, got: {other:?}")),
                }
            }

            fn encode_unstructured_binary<T: crate::__golem_bridge_types::AllowedMimeTypes>(
                value: crate::__golem_bridge_types::UnstructuredBinary<T>,
            ) -> Result<crate::__golem_bridge_runtime::schema::SchemaValue, String> {
                match value {
                    crate::__golem_bridge_types::UnstructuredBinary::Inline { data, mime_type } => Ok(
                        crate::__golem_bridge_runtime::schema::SchemaValue::Variant(
                            crate::__golem_bridge_runtime::schema::VariantValuePayload {
                                case: 0,
                                payload: Some(Box::new(crate::__golem_bridge_runtime::schema::SchemaValue::Binary(
                                    crate::__golem_bridge_runtime::schema::BinaryValuePayload {
                                        bytes: data,
                                        mime_type: Some(mime_type.to_mime_type()),
                                    },
                                ))),
                            },
                        ),
                    ),
                    crate::__golem_bridge_types::UnstructuredBinary::Url(url) => Ok(
                        crate::__golem_bridge_runtime::schema::SchemaValue::Variant(
                            crate::__golem_bridge_runtime::schema::VariantValuePayload {
                                case: 1,
                                payload: Some(Box::new(crate::__golem_bridge_runtime::schema::SchemaValue::Url { url })),
                            },
                        ),
                    ),
                }
            }

            fn decode_unstructured_binary<T: crate::__golem_bridge_types::AllowedMimeTypes>(
                value: crate::__golem_bridge_runtime::schema::SchemaValue,
            ) -> Result<crate::__golem_bridge_types::UnstructuredBinary<T>, String> {
                match value {
                    crate::__golem_bridge_runtime::schema::SchemaValue::Variant(
                        crate::__golem_bridge_runtime::schema::VariantValuePayload { case: 0, payload },
                    ) => match payload.map(|payload| *payload) {
                        Some(crate::__golem_bridge_runtime::schema::SchemaValue::Binary(payload)) => {
                            let allowed = T::all().iter().copied().collect::<Vec<_>>();
                            let mime_type = payload.mime_type
                                .or_else(|| allowed.first().map(|value| (*value).to_string()))
                                .unwrap_or_default();
                            if !allowed.is_empty() && !allowed.contains(&mime_type.as_str()) {
                                return Err(format!("Mime type '{mime_type}' is not allowed. Allowed mime types: {}", allowed.join(",")));
                            }
                            let mime_type = T::from_mime_type(&mime_type)
                                .ok_or_else(|| format!("Failed to convert mime type '{mime_type}' to AllowedMimeType"))?;
                            Ok(crate::__golem_bridge_types::UnstructuredBinary::Inline { data: payload.bytes, mime_type })
                        }
                        Some(other) => Err(format!("Expected inline UnstructuredBinary payload, got: {other:?}")),
                        None => Err("Missing inline UnstructuredBinary payload".to_string()),
                    },
                    crate::__golem_bridge_runtime::schema::SchemaValue::Variant(
                        crate::__golem_bridge_runtime::schema::VariantValuePayload { case: 1, payload },
                    ) => match payload.map(|payload| *payload) {
                        Some(crate::__golem_bridge_runtime::schema::SchemaValue::Url { url }) =>
                            Ok(crate::__golem_bridge_types::UnstructuredBinary::Url(url)),
                        Some(other) => Err(format!("Expected UnstructuredBinary URL payload, got: {other:?}")),
                        None => Err("Missing UnstructuredBinary URL payload".to_string()),
                    },
                    other => Err(format!("Expected UnstructuredBinary schema value, got: {other:?}")),
                }
            }
        }
    }

    // --- Input / output shape resolution -----------------------------------

    fn rust_input(&self, input: &InputSchema) -> anyhow::Result<RustInput> {
        let fields = user_supplied_fields(input);
        if let [field] = fields.as_slice()
            && let Some(cases) = multimodal_variant_cases(self.type_naming.graph(), &field.schema)?
                .map(|c| c.to_vec())
        {
            return Ok(RustInput::Multimodal(self.multimodal_pairs(&cases)?));
        }
        Ok(RustInput::Params(
            fields
                .iter()
                .map(|f| (f.name.clone(), f.schema.clone()))
                .collect(),
        ))
    }

    fn rust_output(&self, output: &OutputSchema) -> anyhow::Result<RustOutput> {
        match output {
            OutputSchema::Unit => Ok(RustOutput::Unit),
            OutputSchema::Single(ty) => {
                if let Some(cases) =
                    multimodal_variant_cases(self.type_naming.graph(), ty)?.map(|c| c.to_vec())
                {
                    return Ok(RustOutput::Multimodal(self.multimodal_pairs(&cases)?));
                }
                Ok(RustOutput::Single((**ty).clone()))
            }
        }
    }

    fn multimodal_pairs(
        &self,
        cases: &[VariantCaseType],
    ) -> anyhow::Result<Vec<(String, SchemaType)>> {
        cases
            .iter()
            .map(|case| {
                let payload = case.payload.clone().ok_or_else(|| {
                    anyhow!(
                        "Multimodal case `{}` has no payload schema; expected a modality body",
                        case.name
                    )
                })?;
                Ok((case.name.clone(), payload))
            })
            .collect()
    }

    /// Resolve a [`SchemaType::Ref`] against [`TypeNaming::graph`] and return an
    /// owned copy of the def body (so callers can recurse with `&mut self`).
    fn resolve_ref_owned(&self, typ: &SchemaType) -> SchemaType {
        match typ {
            SchemaType::Ref { id, .. } => {
                let def: &SchemaTypeDef = self
                    .type_naming
                    .graph()
                    .lookup(id)
                    .expect("Ref points to a def in the shared graph");
                def.body.clone()
            }
            other => other.clone(),
        }
    }

    // --- Method generation --------------------------------------------------

    fn methods(&mut self, method: &AgentMethodSchema) -> anyhow::Result<Vec<TokenStream>> {
        if method.uses_streams(&self.agent_type.schema) {
            return Ok(vec![self.streaming_method(method)?]);
        }
        Ok(vec![
            self.await_method(method)?,
            self.trigger_method(method)?,
            self.schedule_method(method)?,
            self.internal_method(method)?,
        ])
    }

    fn streaming_method(&mut self, method: &AgentMethodSchema) -> anyhow::Result<TokenStream> {
        let name = self.method_ident(method);
        let method_name = method.name.as_str();
        let param_names = self.input_param_ident_names_unique(&method.input_schema)?;
        let param_defs =
            self.input_param_defs_with_ident_names(&method.input_schema, &param_names)?;
        let method_parameters =
            self.streaming_input_value_with_ident_names(&method.input_schema, &param_names)?;
        let return_type = self.output_return_type(&method.output_schema)?;
        let return_type = return_type.unwrap_or_else(|| quote! { () });

        let input_graph = self.projected_input_graph(&method.input_schema);
        let constructor_graph =
            self.projected_input_graph(&self.agent_type.constructor.input_schema);
        let output_graph = method.output_schema.schema().map(|root| SchemaGraph {
            defs: self.agent_type.schema.defs.clone(),
            root: root.clone(),
        });
        let input_graph_json = serde_json::to_string(&input_graph)?;
        let constructor_graph_json = serde_json::to_string(&constructor_graph)?;
        let output_graph_json = output_graph
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let output_graph = match output_graph_json {
            Some(graph) => quote! {
                Some(serde_json::from_str::<crate::__golem_bridge_runtime::schema::SchemaGraph>(#graph)
                    .map_err(|__error| crate::__golem_bridge_runtime::ClientError::InvocationFailed {
                        message: format!("Failed to load output schema: {__error}"),
                    })?)
            },
            None => quote! { None },
        };
        let decode = match self.rust_output(&method.output_schema)? {
            RustOutput::Single(output) => {
                let decode =
                    self.emit_streaming_decode_expr(quote! { __value }, &output, false, 0)?;
                quote! {
                    |__value, __stream_context| {
                        let __value = __value.ok_or_else(||
                            "streaming invocation returned no result value".to_string()
                        )?;
                        #decode
                    }
                }
            }
            RustOutput::Multimodal(cases) => {
                let decode = self.multimodal_list_decode_mode(&cases, quote! { __value }, true)?;
                quote! {
                    |__value, __stream_context| {
                        let __value = __value.ok_or_else(||
                            "streaming invocation returned no result value".to_string()
                        )?;
                        #decode
                    }
                }
            }
            RustOutput::Unit => quote! {
                |__value, _stream_context| {
                    if __value.is_some() {
                        Err("unit streaming invocation returned a value".to_string())
                    } else {
                        Ok(())
                    }
                }
            },
        };
        let agent_type_name = self.agent_type.type_name.0.as_str();
        let key_target = quote! {
            golem_common::model::invocation_session_public::PublicAgentTarget::Key {
                constructor_parameters: golem_client::invocation_session::encode_generated_streamless_value(
                    &__constructor_graph,
                    self.keyed_parameters()?,
                ).map_err(|__error| crate::__golem_bridge_runtime::ClientError::InvocationFailed {
                    message: format!("Failed to encode constructor parameters: {__error}"),
                })?,
            }
        };
        let target = if self.agent_type.mode == AgentMode::Durable {
            quote! {
                match &self.target {
                    Some((agent_id, fingerprint)) => golem_common::model::invocation_session_public::PublicAgentTarget::Id {
                        agent_id: *agent_id,
                        expected_fingerprint: Some(golem_common::model::AgentFingerprint(*fingerprint)),
                    },
                    None => #key_target,
                }
            }
        } else {
            key_target
        };

        Ok(quote! {
            pub async fn #name(
                &self,
                #(#param_defs),*
            ) -> Result<#return_type, crate::__golem_bridge_runtime::ClientError> {
                let __input_graph: crate::__golem_bridge_runtime::schema::SchemaGraph =
                    serde_json::from_str(#input_graph_json)
                        .map_err(|__error| crate::__golem_bridge_runtime::ClientError::InvocationFailed {
                            message: format!("Failed to load input schema: {__error}"),
                        })?;
                let __constructor_graph: crate::__golem_bridge_runtime::schema::SchemaGraph =
                    serde_json::from_str(#constructor_graph_json)
                        .map_err(|__error| crate::__golem_bridge_runtime::ClientError::InvocationFailed {
                            message: format!("Failed to load constructor schema: {__error}"),
                        })?;
                let __stream_context =
                    golem_client::invocation_session::GeneratedEncodeContext::new(__input_graph.clone());
                let method_parameters: crate::__golem_bridge_runtime::schema::SchemaValue =
                    #method_parameters;
                let target = #target;
                let config = CONFIG.get().expect("Configuration has not been set");
                let request = golem_client::invocation_session::GeneratedInvocationRequest {
                    base_url: config.server.url(),
                    security: config.server.token(),
                    selector: golem_common::model::invocation_session_public::InvocationSelector {
                        agent_type: #agent_type_name.to_string(),
                        application: config.app_name.clone(),
                        target,
                        environment: config.env_name.clone(),
                        method: #method_name.to_string(),
                    },
                    config: Vec::new(),
                    idempotency_key: uuid::Uuid::new_v4().to_string(),
                    input_graph: __input_graph,
                    output_graph: #output_graph,
                    reconnect: config.reconnect,
                };
                golem_client::invocation_session::invoke_generated(
                    request,
                    method_parameters,
                    __stream_context,
                    #decode,
                ).await.map_err(crate::__golem_bridge_runtime::ClientError::from)
            }
        })
    }

    fn projected_input_graph(&self, input: &InputSchema) -> SchemaGraph {
        let fields = user_supplied_fields(input)
            .into_iter()
            .map(|field| NamedFieldType {
                name: field.name.clone(),
                body: field.schema.clone(),
                metadata: field.metadata.clone(),
            })
            .collect();
        SchemaGraph {
            defs: self.agent_type.schema.defs.clone(),
            root: SchemaType::record(fields),
        }
    }

    fn streaming_input_value_with_ident_names(
        &mut self,
        input: &InputSchema,
        names: &[String],
    ) -> anyhow::Result<TokenStream> {
        let record_body = match self.rust_input(input)? {
            RustInput::Params(params) => {
                if params.len() != names.len() {
                    bail!("parameter name allocation does not match input parameter count");
                }
                let mut field_encodings = Vec::new();
                for ((_, schema), name) in params.iter().zip(names) {
                    let ident = Self::ident_from_name(name);
                    let encoding =
                        self.emit_streaming_encode_expr(quote! { #ident }, schema, false, 0)?;
                    field_encodings.push(quote! { #encoding? });
                }
                quote! {
                    Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Record {
                        fields: vec![#(#field_encodings),*],
                    })
                }
            }
            RustInput::Multimodal(cases) => {
                if names.len() != 1 {
                    bail!("multimodal input must have exactly one allocated parameter name");
                }
                let parameter = Self::ident_from_name(&names[0]);
                let encoded =
                    self.multimodal_list_encode_mode(&cases, quote! { #parameter }, true)?;
                quote! {
                    Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Record {
                        fields: vec![#encoded?],
                    })
                }
            }
        };
        Ok(quote! {
            (|| -> Result<crate::__golem_bridge_runtime::schema::SchemaValue, String> {
                #record_body
            })().map_err(|__error| crate::__golem_bridge_runtime::ClientError::InvocationFailed {
                message: format!("Failed to encode streaming parameters: {__error}"),
            })?
        })
    }

    fn guest_methods(
        &mut self,
        method: &AgentMethodSchema,
        names: &GuestMethodNames,
    ) -> anyhow::Result<Vec<TokenStream>> {
        if method.uses_streams(&self.agent_type.schema) {
            return Ok(vec![
                self.guest_await_method(method, names)?,
                self.guest_internal_method(method, names)?,
            ]);
        }
        Ok(vec![
            self.guest_await_method(method, names)?,
            self.guest_trigger_method(method, names)?,
            self.guest_schedule_method(method, names)?,
            self.guest_internal_method(method, names)?,
        ])
    }

    fn allocate_guest_method_names(
        &self,
        impl_names: &mut ParameterNaming,
    ) -> anyhow::Result<Vec<GuestMethodNames>> {
        let user_bases = self
            .agent_type
            .methods
            .iter()
            .map(|method| self.to_rust_ident(&method.name))
            .collect::<Vec<_>>();

        let await_names = user_bases
            .iter()
            .map(|base| Self::ident_from_name(impl_names.fresh(base)))
            .collect::<Vec<_>>();
        user_bases
            .iter()
            .zip(await_names)
            .zip(self.agent_type.methods.iter())
            .map(|((base, await_name), method)| {
                let trigger_name =
                    Self::ident_from_name(impl_names.fresh(format!("trigger_{base}")));
                let schedule_name =
                    Self::ident_from_name(impl_names.fresh(format!("schedule_{base}")));
                let internal_name = Self::ident_from_name(
                    impl_names.fresh(format!("__golem_bridge_invoke_{base}")),
                );

                let param_names = self.input_param_ident_names_unique(&method.input_schema)?;
                let mut signature_names = ParameterNaming::new();
                signature_names.reserve_many(param_names.clone());
                let scheduled_time_param = Self::ident_from_name(
                    signature_names.fresh(self.to_rust_ident("__golem_bridge_scheduled_time")),
                );
                let scope_card_param = Self::ident_from_name(
                    signature_names.fresh(self.to_rust_ident("__golem_bridge_scope_card")),
                );
                Ok(GuestMethodNames {
                    await_name,
                    trigger_name,
                    schedule_name,
                    internal_name,
                    scheduled_time_param,
                    scope_card_param,
                    param_names,
                })
            })
            .collect()
    }

    fn method_ident(&self, method: &AgentMethodSchema) -> Ident {
        let name = self.to_rust_ident(&method.name);
        Ident::new(&name, Span::call_site())
    }

    fn trigger_method_ident(&self, method: &AgentMethodSchema) -> Ident {
        let name = format!("trigger_{}", self.to_rust_ident(&method.name));
        Ident::new(&name, Span::call_site())
    }

    fn schedule_method_ident(&self, method: &AgentMethodSchema) -> Ident {
        let name = format!("schedule_{}", self.to_rust_ident(&method.name));
        Ident::new(&name, Span::call_site())
    }

    fn internal_method_ident(&self, method: &AgentMethodSchema) -> Ident {
        let name = format!("__{}", self.to_rust_ident(&method.name));
        Ident::new(&name, Span::call_site())
    }

    fn guest_await_method(
        &mut self,
        method: &AgentMethodSchema,
        names: &GuestMethodNames,
    ) -> anyhow::Result<TokenStream> {
        self.guest_await_method_via(method, names, quote! { self }, quote! { None })
    }

    /// Generates the awaited method, which calls the internal method on
    /// `client` and lends it `scope_card`.
    fn guest_await_method_via(
        &mut self,
        method: &AgentMethodSchema,
        names: &GuestMethodNames,
        client: TokenStream,
        scope_card: TokenStream,
    ) -> anyhow::Result<TokenStream> {
        let name = &names.await_name;
        let internal_name = &names.internal_name;
        let return_type = self.output_return_type(&method.output_schema)?;
        let param_defs =
            self.input_param_defs_with_ident_names(&method.input_schema, &names.param_names)?;
        let param_refs = self.input_param_refs_with_ident_names(&names.param_names);
        let name_lit = method.name.as_str();
        let ephemeral = self.agent_type.mode == AgentMode::Ephemeral;

        match return_type {
            Some(return_type) if ephemeral => Ok(quote! {
                pub async fn #name(&self, #(#param_defs),*) -> Result<golem_rust::InvocationOutput<#return_type>, crate::__golem_bridge_runtime::ClientError> {
                    let (metadata, result) = #client.#internal_name(#(#param_refs,)* #scope_card).await?;
                    let value = result.ok_or_else(|| crate::__golem_bridge_runtime::ClientError::MissingResult { method: #name_lit.to_string() })?;
                    Ok(golem_rust::InvocationOutput { metadata, value })
                }
            }),
            Some(return_type) => Ok(quote! {
                pub async fn #name(&self, #(#param_defs),*) -> Result<#return_type, crate::__golem_bridge_runtime::ClientError> {
                    let result = #client.#internal_name(#(#param_refs,)* #scope_card).await?;
                    result.ok_or_else(|| crate::__golem_bridge_runtime::ClientError::MissingResult { method: #name_lit.to_string() })
                }
            }),
            None if ephemeral => Ok(quote! {
                pub async fn #name(&self, #(#param_defs),*) -> Result<golem_rust::InvocationOutput<()>, crate::__golem_bridge_runtime::ClientError> {
                    let (metadata, _) = #client.#internal_name(#(#param_refs,)* #scope_card).await?;
                    Ok(golem_rust::InvocationOutput { metadata, value: () })
                }
            }),
            None => Ok(quote! {
                pub async fn #name(&self, #(#param_defs),*) -> Result<(), crate::__golem_bridge_runtime::ClientError> {
                    let _result = #client.#internal_name(#(#param_refs,)* #scope_card).await?;
                    Ok(())
                }
            }),
        }
    }

    fn guest_trigger_method(
        &mut self,
        method: &AgentMethodSchema,
        names: &GuestMethodNames,
    ) -> anyhow::Result<TokenStream> {
        let name = &names.trigger_name;
        let param_defs =
            self.input_param_defs_with_ident_names(&method.input_schema, &names.param_names)?;
        let name_lit = method.name.as_str();
        let params_wire = self.guest_input_wire(&method.input_schema, &names.param_names, false)?;
        let (handle_type, decoder) = self.guest_handle_decoder(method)?;

        Ok(quote! {
            pub async fn #name(&self, #(#param_defs),*) -> Result<golem_rust::Invocation<#handle_type>, crate::__golem_bridge_runtime::ClientError> {
                let method_parameters = #params_wire;
                let invocation = self.wasm_rpc.trigger(#name_lit.to_string(), method_parameters).await?;
                Ok(golem_rust::Invocation::__from_agentic(invocation, #decoder)?)
            }
        })
    }

    fn guest_schedule_method(
        &mut self,
        method: &AgentMethodSchema,
        names: &GuestMethodNames,
    ) -> anyhow::Result<TokenStream> {
        let name = &names.schedule_name;
        let scheduled_time_param = &names.scheduled_time_param;
        let param_defs =
            self.input_param_defs_with_ident_names(&method.input_schema, &names.param_names)?;
        let name_lit = method.name.as_str();
        let params_wire = self.guest_input_wire(&method.input_schema, &names.param_names, false)?;
        let (handle_type, decoder) = self.guest_handle_decoder(method)?;

        Ok(quote! {
            pub async fn #name(&self, #(#param_defs,)* #scheduled_time_param: golem_rust::ScheduledTime) -> Result<golem_rust::Invocation<#handle_type>, crate::__golem_bridge_runtime::ClientError> {
                let method_parameters = #params_wire;
                let invocation = self.wasm_rpc.schedule(#scheduled_time_param, #name_lit.to_string(), method_parameters).await?;
                Ok(golem_rust::Invocation::__from_agentic(invocation, #decoder)?)
            }
        })
    }

    /// The result type of the handle `trigger_*` and `schedule_*` return, and the decoder of its
    /// result.
    fn guest_handle_decoder(
        &mut self,
        method: &AgentMethodSchema,
    ) -> anyhow::Result<(TokenStream, TokenStream)> {
        let name_lit = method.name.as_str();
        match self.output_return_type(&method.output_schema)? {
            Some(return_type) => {
                let decode_body = self.guest_output_wire(&method.output_schema)?;
                Ok((
                    return_type.clone(),
                    quote! {
                        |__response: Option<golem_rust::schema::wit::wire::SchemaValueTree>| -> Result<#return_type, golem_rust::GolemReflectError> {
                            let __value = __response.ok_or_else(|| golem_rust::GolemReflectError::MalformedRemoteOutput(
                                format!("method `{}` returned unit instead of a value", #name_lit),
                            ))?;
                            (|| -> Result<#return_type, String> {
                                #decode_body
                            })().map_err(golem_rust::GolemReflectError::SchemaDecode)
                        }
                    },
                ))
            }
            None => Ok((
                quote! { () },
                quote! {
                    |__response: Option<golem_rust::schema::wit::wire::SchemaValueTree>| -> Result<(), golem_rust::GolemReflectError> {
                        match __response {
                            None => Ok(()),
                            Some(_) => Err(golem_rust::GolemReflectError::MalformedRemoteOutput(
                                format!("method `{}` returned a value instead of unit", #name_lit),
                            )),
                        }
                    }
                },
            )),
        }
    }

    fn guest_internal_method(
        &mut self,
        method: &AgentMethodSchema,
        names: &GuestMethodNames,
    ) -> anyhow::Result<TokenStream> {
        let name_lit = method.name.as_str();
        let name = &names.internal_name;
        let scope_card_param = &names.scope_card_param;
        let param_defs =
            self.input_param_defs_with_ident_names(&method.input_schema, &names.param_names)?;
        let return_type = self.output_return_type(&method.output_schema)?;
        let params_wire = self.guest_input_wire(&method.input_schema, &names.param_names, true)?;
        let ephemeral = self.agent_type.mode == AgentMode::Ephemeral;

        match return_type {
            Some(return_type) if ephemeral => {
                let decode_body = self.guest_output_wire(&method.output_schema)?;
                Ok(quote! {
                    async fn #name(&self, #(#param_defs,)* #scope_card_param: Option<&golem_rust::permissions::ScopeCard>) -> Result<(golem_rust::InvocationMetadata, Option<#return_type>), crate::__golem_bridge_runtime::ClientError> {
                        let #scope_card_param = self.__golem_default_scope_card.resolve(#scope_card_param);
                        let method_parameters = #params_wire;
                        let completed = golem_rust::permissions::__invoke_and_await(&self.wasm_rpc, #name_lit, method_parameters, #scope_card_param.as_ref()).await?;
                        let metadata = golem_rust::InvocationMetadata::from(completed.metadata);
                        match completed.result {
                            Some(__value) => {
                                let __decoded: #return_type = (|| -> Result<#return_type, String> {
                                    #decode_body
                                })().map_err(|__e| crate::__golem_bridge_runtime::ClientError::SchemaDecodeFailed { message: __e })?;
                                Ok((metadata, Some(__decoded)))
                            }
                            None => Ok((metadata, None)),
                        }
                    }
                })
            }
            Some(return_type) => {
                let decode_body = self.guest_output_wire(&method.output_schema)?;
                Ok(quote! {
                    async fn #name(&self, #(#param_defs,)* #scope_card_param: Option<&golem_rust::permissions::ScopeCard>) -> Result<Option<#return_type>, crate::__golem_bridge_runtime::ClientError> {
                        let #scope_card_param = self.__golem_default_scope_card.resolve(#scope_card_param);
                        let method_parameters = #params_wire;
                        let completed = golem_rust::permissions::__invoke_and_await(&self.wasm_rpc, #name_lit, method_parameters, #scope_card_param.as_ref()).await?;
                        match completed.result {
                            Some(__value) => {
                                let __decoded: #return_type = (|| -> Result<#return_type, String> {
                                    #decode_body
                                })().map_err(|__e| crate::__golem_bridge_runtime::ClientError::SchemaDecodeFailed { message: __e })?;
                                Ok(Some(__decoded))
                            }
                            None => Ok(None),
                        }
                    }
                })
            }
            None if ephemeral => Ok(quote! {
                async fn #name(&self, #(#param_defs,)* #scope_card_param: Option<&golem_rust::permissions::ScopeCard>) -> Result<(golem_rust::InvocationMetadata, Option<()>), crate::__golem_bridge_runtime::ClientError> {
                    let #scope_card_param = self.__golem_default_scope_card.resolve(#scope_card_param);
                    let method_parameters = #params_wire;
                    let completed = golem_rust::permissions::__invoke_and_await(&self.wasm_rpc, #name_lit, method_parameters, #scope_card_param.as_ref()).await?;
                    Ok((golem_rust::InvocationMetadata::from(completed.metadata), Some(())))
                }
            }),
            None => Ok(quote! {
                async fn #name(&self, #(#param_defs,)* #scope_card_param: Option<&golem_rust::permissions::ScopeCard>) -> Result<Option<()>, crate::__golem_bridge_runtime::ClientError> {
                    let #scope_card_param = self.__golem_default_scope_card.resolve(#scope_card_param);
                    let method_parameters = #params_wire;
                    golem_rust::permissions::__invoke_and_await(&self.wasm_rpc, #name_lit, method_parameters, #scope_card_param.as_ref()).await?;
                    Ok(Some(()))
                }
            }),
        }
    }

    fn await_method(&mut self, method: &AgentMethodSchema) -> anyhow::Result<TokenStream> {
        let name = self.method_ident(method);
        let internal_name = self.internal_method_ident(method);
        let return_type = self.output_return_type(&method.output_schema)?;
        let param_defs = self.input_param_defs(&method.input_schema)?;
        let param_refs = self.input_param_refs(&method.input_schema)?;
        let ephemeral = self.agent_type.mode == AgentMode::Ephemeral;

        match return_type {
            Some(return_type) if ephemeral => Ok(quote! {
                pub async fn #name(&self, #(#param_defs),*) -> Result<crate::__golem_bridge_runtime::EphemeralInvocationResult<#return_type>, crate::__golem_bridge_runtime::ClientError> {
                    let (agent_id, idempotency_key, result) = self.#internal_name(golem_client::model::AgentInvocationMode::Await, None, #(#param_refs),*).await?;
                    Ok(crate::__golem_bridge_runtime::EphemeralInvocationResult { agent_id, idempotency_key, value: result.unwrap() })
                }
            }),
            Some(return_type) => Ok(quote! {
                pub async fn #name(&self, #(#param_defs),*) -> Result<#return_type, crate::__golem_bridge_runtime::ClientError> {
                    let (_, _, result) = self.#internal_name(golem_client::model::AgentInvocationMode::Await, None, #(#param_refs),*).await?;
                    let result = result.unwrap(); // always Some because of Await
                    Ok(result)
                }
            }),
            None if ephemeral => Ok(quote! {
                pub async fn #name(&self, #(#param_defs),*) -> Result<crate::__golem_bridge_runtime::EphemeralInvocationResult<()>, crate::__golem_bridge_runtime::ClientError> {
                    let (agent_id, idempotency_key, _) = self.#internal_name(golem_client::model::AgentInvocationMode::Await, None, #(#param_refs),*).await?;
                    Ok(crate::__golem_bridge_runtime::EphemeralInvocationResult { agent_id, idempotency_key, value: () })
                }
            }),
            None => Ok(quote! {
                pub async fn #name(&self, #(#param_defs),*) -> Result<(), crate::__golem_bridge_runtime::ClientError> {
                    let _result = self.#internal_name(golem_client::model::AgentInvocationMode::Await, None, #(#param_refs),*).await?;
                    Ok(())
                }
            }),
        }
    }

    fn trigger_method(&mut self, method: &AgentMethodSchema) -> anyhow::Result<TokenStream> {
        let name = self.trigger_method_ident(method);
        let internal_name = self.internal_method_ident(method);
        let param_defs = self.input_param_defs(&method.input_schema)?;
        let param_refs = self.input_param_refs(&method.input_schema)?;

        if self.agent_type.mode == AgentMode::Ephemeral {
            return Ok(quote! {
                pub async fn #name(&self, #(#param_defs),*) -> Result<crate::__golem_bridge_runtime::EphemeralInvocationReceipt, crate::__golem_bridge_runtime::ClientError> {
                    let (agent_id, idempotency_key, _) = self.#internal_name(golem_client::model::AgentInvocationMode::Schedule, None, #(#param_refs),*).await?;
                    Ok(crate::__golem_bridge_runtime::EphemeralInvocationReceipt { agent_id, idempotency_key })
                }
            });
        }
        Ok(quote! {
            pub async fn #name(&self, #(#param_defs),*) -> Result<(), crate::__golem_bridge_runtime::ClientError> {
                let _ = self.#internal_name(golem_client::model::AgentInvocationMode::Schedule, None, #(#param_refs),*).await?;
                Ok(())
            }
        })
    }

    fn schedule_method(&mut self, method: &AgentMethodSchema) -> anyhow::Result<TokenStream> {
        let name = self.schedule_method_ident(method);
        let internal_name = self.internal_method_ident(method);
        let param_defs = self.input_param_defs(&method.input_schema)?;
        let param_refs = self.input_param_refs(&method.input_schema)?;

        if self.agent_type.mode == AgentMode::Ephemeral {
            return Ok(quote! {
                pub async fn #name(&self, when: jiff::Timestamp, #(#param_defs),*) -> Result<crate::__golem_bridge_runtime::EphemeralInvocationReceipt, crate::__golem_bridge_runtime::ClientError> {
                    let (agent_id, idempotency_key, _) = self.#internal_name(golem_client::model::AgentInvocationMode::Schedule, Some(when), #(#param_refs),*).await?;
                    Ok(crate::__golem_bridge_runtime::EphemeralInvocationReceipt { agent_id, idempotency_key })
                }
            });
        }
        Ok(quote! {
            pub async fn #name(&self, when: jiff::Timestamp, #(#param_defs),*) -> Result<(), crate::__golem_bridge_runtime::ClientError> {
                let _ = self.#internal_name(golem_client::model::AgentInvocationMode::Schedule, Some(when), #(#param_refs),*).await?;
                Ok(())
            }
        })
    }

    fn internal_method(&mut self, method: &AgentMethodSchema) -> anyhow::Result<TokenStream> {
        let name_lit = method.name.as_str();
        let name = self.internal_method_ident(method);
        let param_defs = self.input_param_defs(&method.input_schema)?;
        let params_value = self.input_param_value(&method.input_schema)?;
        let return_type = self.output_return_type(&method.output_schema)?;

        match return_type {
            Some(return_type) => {
                let decode_body = self.output_decode_expr(&method.output_schema)?;
                Ok(quote! {
                    async fn #name(&self, mode: golem_client::model::AgentInvocationMode, when: Option<jiff::Timestamp>, #(#param_defs),*) -> Result<(golem_common::model::AgentId, uuid::Uuid, Option<#return_type>), crate::__golem_bridge_runtime::ClientError> {
                        let method_parameters: crate::__golem_bridge_runtime::schema::SchemaValue = #params_value;
                        let response = self.invoke(#name_lit, method_parameters, mode, when).await?;
                        let agent_id = golem_common::model::AgentId(response.agent_id);
                        let idempotency_key = response.idempotency_key;
                        match response.result {
                            Some(__typed) => {
                                let (_, __value) = __typed.into_inner().into_parts();
                                let __decoded: #return_type = (|| -> Result<#return_type, String> {
                                    #decode_body
                                })().map_err(|__e| crate::__golem_bridge_runtime::ClientError::InvocationFailed { message: format!("Failed to decode result value: {__e}") })?;
                                Ok((agent_id, idempotency_key, Some(__decoded)))
                            }
                            None => Ok((agent_id, idempotency_key, None)),
                        }
                    }
                })
            }
            None => Ok(quote! {
                async fn #name(&self, mode: golem_client::model::AgentInvocationMode, when: Option<jiff::Timestamp>, #(#param_defs),*) -> Result<(golem_common::model::AgentId, uuid::Uuid, Option<()>), crate::__golem_bridge_runtime::ClientError> {
                    let method_parameters: crate::__golem_bridge_runtime::schema::SchemaValue = #params_value;
                    let response = self.invoke(#name_lit, method_parameters, mode, when).await?;
                    Ok((golem_common::model::AgentId(response.agent_id), response.idempotency_key, response.result.map(|_| ())))
                }
            }),
        }
    }

    // --- Input parameter surface -------------------------------------------

    /// `name: type` parameter definitions for a constructor or method.
    fn input_param_defs(&mut self, input: &InputSchema) -> anyhow::Result<Vec<TokenStream>> {
        let names = self.input_param_ident_names(input)?;
        self.input_param_defs_with_ident_names(input, &names)
    }

    fn input_param_defs_with_ident_names(
        &mut self,
        input: &InputSchema,
        names: &[String],
    ) -> anyhow::Result<Vec<TokenStream>> {
        match self.rust_input(input)? {
            RustInput::Params(params) => {
                if params.len() != names.len() {
                    bail!("parameter name allocation does not match input parameter count");
                }
                let mut result = Vec::new();
                for ((_, schema), name) in params.iter().zip(names) {
                    let ident = Self::ident_from_name(name);
                    let typ = self.type_reference(schema, false)?;
                    result.push(quote! { #ident: #typ });
                }
                Ok(result)
            }
            RustInput::Multimodal(cases) => {
                if names.len() != 1 {
                    bail!("multimodal input must have exactly one allocated parameter name");
                }
                let name = self.get_or_create_multimodal(&cases);
                let name = Ident::new(&name, Span::call_site());
                let param_name = Self::ident_from_name(&names[0]);
                Ok(vec![quote! { #param_name: Vec<#name> }])
            }
        }
    }

    /// Bare parameter idents for forwarding to the internal method.
    fn input_param_refs(&mut self, input: &InputSchema) -> anyhow::Result<Vec<TokenStream>> {
        let names = self.input_param_ident_names(input)?;
        Ok(self.input_param_refs_with_ident_names(&names))
    }

    fn input_param_refs_with_ident_names(&self, names: &[String]) -> Vec<TokenStream> {
        names
            .iter()
            .map(|name| {
                let ident = Self::ident_from_name(name);
                quote! { #ident }
            })
            .collect()
    }

    fn input_param_ident_names(&self, input: &InputSchema) -> anyhow::Result<Vec<String>> {
        match self.rust_input(input)? {
            RustInput::Params(params) => Ok(params
                .iter()
                .map(|(name, _)| self.to_rust_ident(name))
                .collect()),
            RustInput::Multimodal(_) => Ok(vec!["values".to_string()]),
        }
    }

    fn input_param_ident_names_unique(&self, input: &InputSchema) -> anyhow::Result<Vec<String>> {
        let mut naming = ParameterNaming::new();
        Ok(self
            .input_param_ident_names(input)?
            .into_iter()
            .map(|name| naming.fresh(name))
            .collect())
    }

    fn ident_from_name(name: impl AsRef<str>) -> Ident {
        Ident::new(name.as_ref(), Span::call_site())
    }

    /// Block expression encoding the input parameters into a schema-native
    /// `record`.
    fn input_param_value(&mut self, input: &InputSchema) -> anyhow::Result<TokenStream> {
        self.input_param_schema_value(input)
    }

    /// Block expression of type `SchemaValue` encoding the input parameters
    /// into a schema-native `record`.
    fn input_param_schema_value(&mut self, input: &InputSchema) -> anyhow::Result<TokenStream> {
        let names = self.input_param_ident_names(input)?;
        self.input_param_schema_value_with_ident_names(input, &names)
    }

    fn input_param_schema_value_with_ident_names(
        &mut self,
        input: &InputSchema,
        names: &[String],
    ) -> anyhow::Result<TokenStream> {
        let encode_error = match self.mode {
            RustBridgeMode::ExternalRest => quote! {
                crate::__golem_bridge_runtime::ClientError::InvocationFailed { message: format!("Failed to encode parameters: {__e}") }
            },
            RustBridgeMode::GuestWasmRpc => quote! {
                crate::__golem_bridge_runtime::ClientError::SchemaEncodeFailed { message: format!("Failed to encode parameters: {__e}") }
            },
        };
        let record_body = match self.rust_input(input)? {
            RustInput::Params(params) => {
                if params.len() != names.len() {
                    bail!("parameter name allocation does not match input parameter count");
                }
                let mut field_encs = Vec::new();
                for ((_, schema), name) in params.iter().zip(names) {
                    let ident = Self::ident_from_name(name);
                    let enc = self.emit_encode_expr(quote! { #ident }, schema, false, 0)?;
                    field_encs.push(quote! { #enc? });
                }
                quote! {
                    Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Record { fields: vec![#(#field_encs),*] })
                }
            }
            RustInput::Multimodal(cases) => {
                if names.len() != 1 {
                    bail!("multimodal input must have exactly one allocated parameter name");
                }
                let param_name = Self::ident_from_name(&names[0]);
                let list = self.multimodal_list_encode(&cases, quote! { #param_name })?;
                quote! {
                    Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Record { fields: vec![#list?] })
                }
            }
        };

        Ok(quote! {
            {
                (|| -> Result<crate::__golem_bridge_runtime::schema::SchemaValue, String> {
                    #record_body
                })().map_err(|__e| #encode_error)?
            }
        })
    }

    // --- Output surface -----------------------------------------------------

    fn output_return_type(&mut self, output: &OutputSchema) -> anyhow::Result<Option<TokenStream>> {
        match self.rust_output(output)? {
            RustOutput::Unit => Ok(None),
            RustOutput::Single(schema) => Ok(Some(self.type_reference(&schema, false)?)),
            RustOutput::Multimodal(cases) => {
                let name = self.get_or_create_multimodal(&cases);
                let name = Ident::new(&name, Span::call_site());
                Ok(Some(quote! { Vec<#name> }))
            }
        }
    }

    /// Expression of type `Result<ReturnType, String>` decoding the bare output
    /// `SchemaValue` (`__value`) into the method return value.
    fn output_decode_expr(&mut self, output: &OutputSchema) -> anyhow::Result<TokenStream> {
        match self.rust_output(output)? {
            RustOutput::Unit => Ok(quote! { Ok(()) }),
            RustOutput::Single(schema) => {
                self.emit_decode_expr(quote! { __value }, &schema, false, 0)
            }
            RustOutput::Multimodal(cases) => {
                let decode = self.multimodal_list_decode(&cases, quote! { __value })?;
                Ok(decode)
            }
        }
    }

    // --- Multimodal ---------------------------------------------------------

    fn get_or_create_multimodal(&mut self, cases: &[(String, SchemaType)]) -> String {
        if let Some((_, name)) = self.known_multimodals.iter().find(|(c, _)| c == cases) {
            return name.clone();
        }
        if self.mode == RustBridgeMode::GuestWasmRpc {
            let name = format!("Multimodal{}", self.known_multimodals.len());
            self.known_multimodals.push((cases.to_vec(), name.clone()));
            return name;
        }

        let mut index = self.known_multimodals.len();
        let name = loop {
            let candidate = format!("Multimodal{index}");
            if !self.root_type_name_conflicts(&candidate)
                && !self
                    .known_multimodals
                    .iter()
                    .any(|(_, name)| name == &candidate)
            {
                break candidate;
            }
            index += 1;
        };
        self.known_multimodals.push((cases.to_vec(), name.clone()));
        name
    }

    /// `Result<SchemaValue, String>` expression encoding a `Vec<MultimodalN>`
    /// (`values_expr`) into a `list<variant<…>>`.
    fn multimodal_list_encode(
        &mut self,
        cases: &[(String, SchemaType)],
        values_expr: TokenStream,
    ) -> anyhow::Result<TokenStream> {
        self.multimodal_list_encode_mode(cases, values_expr, false)
    }

    fn multimodal_list_encode_mode(
        &mut self,
        cases: &[(String, SchemaType)],
        values_expr: TokenStream,
        streaming: bool,
    ) -> anyhow::Result<TokenStream> {
        let name = self.get_or_create_multimodal(cases);
        let encode_fn = Ident::new(
            &format!(
                "{}_{name}",
                if streaming {
                    "encode_streaming"
                } else {
                    "encode"
                }
            ),
            Span::call_site(),
        );
        let context = streaming.then(|| quote! { , &__stream_context });
        Ok(quote! {
            #values_expr
                .into_iter()
                .map(|__m| #encode_fn(__m #context))
                .collect::<Result<Vec<crate::__golem_bridge_runtime::schema::SchemaValue>, String>>()
                .map(|__elems| crate::__golem_bridge_runtime::schema::SchemaValue::List { elements: __elems })
        })
    }

    /// `Result<Vec<MultimodalN>, String>` expression decoding a `list<variant<…>>`
    /// (`value_expr`) into a `Vec<MultimodalN>`.
    fn multimodal_list_decode(
        &mut self,
        cases: &[(String, SchemaType)],
        value_expr: TokenStream,
    ) -> anyhow::Result<TokenStream> {
        self.multimodal_list_decode_mode(cases, value_expr, false)
    }

    fn multimodal_list_decode_mode(
        &mut self,
        cases: &[(String, SchemaType)],
        value_expr: TokenStream,
        streaming: bool,
    ) -> anyhow::Result<TokenStream> {
        let name = self.get_or_create_multimodal(cases);
        let enum_ident = Ident::new(&name, Span::call_site());
        let decode_fn = Ident::new(
            &format!(
                "{}_{name}",
                if streaming {
                    "decode_streaming"
                } else {
                    "decode"
                }
            ),
            Span::call_site(),
        );
        let context = streaming.then(|| quote! { , &__stream_context });
        Ok(quote! {
            match #value_expr {
                crate::__golem_bridge_runtime::schema::SchemaValue::List { elements } => {
                    elements.into_iter().map(|__e| #decode_fn(__e #context)).collect::<Result<Vec<#enum_ident>, String>>()
                }
                __other => Err(format!("Expected a multimodal list value, got {:?}", __other)),
            }
        })
    }

    fn external_multimodal_parts(
        &mut self,
    ) -> anyhow::Result<(TokenStream, TokenStream, TokenStream)> {
        let generate_streaming_codecs = self.generate_streaming_codecs();
        let mut portable_definitions = Vec::new();
        let mut client_definitions = Vec::new();
        let mut codecs = Vec::new();

        for (cases, name) in self.known_multimodals.clone() {
            let enum_ident = Ident::new(&name, Span::call_site());
            let streaming = cases
                .iter()
                .any(|(_, payload)| contains_stream_in_graph(&self.agent_type.schema, payload));
            let mut variants = Vec::new();
            let mut encode_arms = Vec::new();
            let mut decode_arms = Vec::new();
            let mut streaming_encode_arms = Vec::new();
            let mut streaming_decode_arms = Vec::new();

            for (index, (case_name, payload)) in cases.iter().enumerate() {
                let case_ident = Ident::new(&self.to_rust_case_name(case_name), Span::call_site());
                let payload_type = self.type_reference(payload, false)?;
                variants.push(quote! { #case_ident(#payload_type) });
                let index = index as u32;

                if !streaming {
                    let encoded = self.emit_encode_expr(quote! { __inner }, payload, false, 0)?;
                    let decoded = self.emit_decode_expr(quote! { __pv }, payload, false, 0)?;
                    encode_arms.push(quote! {
                        #enum_ident::#case_ident(__inner) => Ok(
                            crate::__golem_bridge_runtime::schema::SchemaValue::Variant(
                                crate::__golem_bridge_runtime::schema::VariantValuePayload {
                                    case: #index,
                                    payload: Some(Box::new(#encoded?)),
                                },
                            ),
                        ),
                    });
                    decode_arms.push(quote! {
                        #index => {
                            let __p = payload.ok_or_else(|| format!("Missing multimodal payload for case {}", #case_name))?;
                            let __pv = *__p;
                            Ok(#enum_ident::#case_ident(#decoded?))
                        }
                    });
                }

                if generate_streaming_codecs {
                    let encoded =
                        self.emit_streaming_encode_expr(quote! { __inner }, payload, false, 0)?;
                    let decoded =
                        self.emit_streaming_decode_expr(quote! { __pv }, payload, false, 0)?;
                    streaming_encode_arms.push(quote! {
                        #enum_ident::#case_ident(__inner) => Ok(
                            crate::__golem_bridge_runtime::schema::SchemaValue::Variant(
                                crate::__golem_bridge_runtime::schema::VariantValuePayload {
                                    case: #index,
                                    payload: Some(Box::new(#encoded?)),
                                },
                            ),
                        ),
                    });
                    streaming_decode_arms.push(quote! {
                        #index => {
                            let __p = payload.ok_or_else(|| format!("Missing multimodal payload for case {}", #case_name))?;
                            let __pv = *__p;
                            Ok(#enum_ident::#case_ident(#decoded?))
                        }
                    });
                }
            }

            let derive = self.derive_attribute(&name, false, streaming);
            let definition = quote! {
                #derive
                pub enum #enum_ident { #(#variants),* }
            };
            if streaming {
                client_definitions.push(definition);
            } else {
                portable_definitions.push(definition);
            }

            let encode_fn = Ident::new(&format!("encode_{name}"), Span::call_site());
            let decode_fn = Ident::new(&format!("decode_{name}"), Span::call_site());
            let ordinary_codecs = if streaming {
                quote! {}
            } else {
                quote! {
                    fn #encode_fn(value: #enum_ident) -> Result<crate::__golem_bridge_runtime::schema::SchemaValue, String> {
                        match value { #(#encode_arms)* }
                    }
                    fn #decode_fn(value: crate::__golem_bridge_runtime::schema::SchemaValue) -> Result<#enum_ident, String> {
                        match value {
                            crate::__golem_bridge_runtime::schema::SchemaValue::Variant(
                                crate::__golem_bridge_runtime::schema::VariantValuePayload { case, payload },
                            ) => match case {
                                #(#decode_arms)*
                                __other => Err(format!("Invalid multimodal variant case index: {}", __other)),
                            },
                            __other => Err(format!("Expected variant value, got {:?}", __other)),
                        }
                    }
                }
            };
            let streaming_codecs = if generate_streaming_codecs {
                let encode_fn = Ident::new(&format!("encode_streaming_{name}"), Span::call_site());
                let decode_fn = Ident::new(&format!("decode_streaming_{name}"), Span::call_site());
                quote! {
                    fn #encode_fn(
                        value: #enum_ident,
                        __stream_context: &golem_client::invocation_session::GeneratedEncodeContext,
                    ) -> Result<crate::__golem_bridge_runtime::schema::SchemaValue, String> {
                        match value { #(#streaming_encode_arms)* }
                    }
                    fn #decode_fn(
                        value: crate::__golem_bridge_runtime::schema::SchemaValue,
                        __stream_context: &golem_client::invocation_session::GeneratedDecodeContext,
                    ) -> Result<#enum_ident, String> {
                        match value {
                            crate::__golem_bridge_runtime::schema::SchemaValue::Variant(
                                crate::__golem_bridge_runtime::schema::VariantValuePayload { case, payload },
                            ) => match case {
                                #(#streaming_decode_arms)*
                                __other => Err(format!("Invalid multimodal variant case index: {}", __other)),
                            },
                            __other => Err(format!("Expected variant value, got {:?}", __other)),
                        }
                    }
                }
            } else {
                quote! {}
            };
            codecs.push(quote! { #ordinary_codecs #streaming_codecs });
        }

        Ok((
            quote! { #(#portable_definitions)* },
            quote! { #(#client_definitions)* },
            quote! { #(#codecs)* },
        ))
    }

    fn multimodals(&mut self) -> anyhow::Result<TokenStream> {
        if self.known_multimodals.is_empty() {
            return Ok(quote! {});
        }

        let generate_streaming_codecs = self.generate_streaming_codecs();
        let mut items = Vec::new();
        for (cases, name) in self.known_multimodals.clone() {
            let enum_ident = Ident::new(&name, Span::call_site());
            let streaming = cases
                .iter()
                .any(|(_, payload)| contains_stream_in_graph(&self.agent_type.schema, payload));

            if self.mode == RustBridgeMode::GuestWasmRpc {
                let typ = SchemaType::Variant {
                    cases: cases
                        .iter()
                        .map(|(name, payload)| VariantCaseType {
                            name: name.clone(),
                            payload: Some(payload.clone()),
                            metadata: Default::default(),
                        })
                        .collect(),
                    metadata: Default::default(),
                };
                let definition = self.emit_typedef(&enum_ident, &typ)?;
                let encode_fn = Self::ident_from_name(format!("encode_{name}"));
                let decode_fn = Self::ident_from_name(format!("decode_{name}"));
                let encode = self.guest_wire_encode_body(&enum_ident, &typ)?;
                let decode = self.guest_wire_decode_body(&enum_ident, &typ)?;
                let visitors = self.guest_wire_visitors(&enum_ident, &typ)?;
                items.push(quote! {
                    #definition
                    fn #encode_fn(value: &#enum_ident, __writer: &mut golem_rust::schema::wit::direct::WireWriter) -> Result<i32, String> { #encode }
                    fn #decode_fn(value: i32, __reader: &mut golem_rust::schema::wit::direct::WireReader) -> Result<#enum_ident, String> { #decode }
                    #visitors
                });
                continue;
            }

            let mut variants = Vec::new();
            let mut encode_arms = Vec::new();
            let mut decode_arms = Vec::new();
            let mut streaming_encode_arms = Vec::new();
            let mut streaming_decode_arms = Vec::new();

            for (idx, (case_name, payload)) in cases.iter().enumerate() {
                let case_ident = Ident::new(&self.to_rust_case_name(case_name), Span::call_site());
                let payload_type = self.type_reference(payload, false)?;
                variants.push(quote! { #case_ident(#payload_type) });

                let idx_u32 = idx as u32;
                if !streaming || self.mode == RustBridgeMode::GuestWasmRpc {
                    let enc = self.emit_encode_expr(quote! { __inner }, payload, false, 0)?;
                    encode_arms.push(quote! {
                        #enum_ident::#case_ident(__inner) => Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Variant(crate::__golem_bridge_runtime::schema::VariantValuePayload {
                            case: #idx_u32,
                            payload: Some(Box::new(#enc?)),
                        })),
                    });

                    let dec = self.emit_decode_expr(quote! { __pv }, payload, false, 0)?;
                    decode_arms.push(quote! {
                        #idx_u32 => {
                            let __p = payload.ok_or_else(|| format!("Missing multimodal payload for case {}", #case_name))?;
                            let __pv = *__p;
                            Ok(#enum_ident::#case_ident(#dec?))
                        }
                    });
                }

                if generate_streaming_codecs {
                    let streaming_enc =
                        self.emit_streaming_encode_expr(quote! { __inner }, payload, false, 0)?;
                    streaming_encode_arms.push(quote! {
                        #enum_ident::#case_ident(__inner) => Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Variant(crate::__golem_bridge_runtime::schema::VariantValuePayload {
                            case: #idx_u32,
                            payload: Some(Box::new(#streaming_enc?)),
                        })),
                    });

                    let streaming_dec =
                        self.emit_streaming_decode_expr(quote! { __pv }, payload, false, 0)?;
                    streaming_decode_arms.push(quote! {
                        #idx_u32 => {
                            let __p = payload.ok_or_else(|| format!("Missing multimodal payload for case {}", #case_name))?;
                            let __pv = *__p;
                            Ok(#enum_ident::#case_ident(#streaming_dec?))
                        }
                    });
                }
            }

            let encode_fn = Ident::new(&format!("encode_{name}"), Span::call_site());
            let decode_fn = Ident::new(&format!("decode_{name}"), Span::call_site());
            let streaming_encode_fn =
                Ident::new(&format!("encode_streaming_{name}"), Span::call_site());
            let streaming_decode_fn =
                Ident::new(&format!("decode_streaming_{name}"), Span::call_site());
            let contains_host_managed = self.mode == RustBridgeMode::GuestWasmRpc
                && cases.iter().try_fold(false, |found, (_, payload)| {
                    Ok::<_, anyhow::Error>(
                        found
                            || find_host_managed_type(&self.agent_type.schema, payload)?.is_some(),
                    )
                })?;
            let derive = self.derive_attribute(
                &name,
                contains_host_managed || (streaming && self.mode == RustBridgeMode::GuestWasmRpc),
                streaming,
            );
            let ordinary_codecs = if streaming && self.mode == RustBridgeMode::ExternalRest {
                quote! {}
            } else {
                quote! {
                    fn #encode_fn(value: #enum_ident) -> Result<crate::__golem_bridge_runtime::schema::SchemaValue, String> {
                        match value {
                            #(#encode_arms)*
                        }
                    }

                    fn #decode_fn(value: crate::__golem_bridge_runtime::schema::SchemaValue) -> Result<#enum_ident, String> {
                        match value {
                            crate::__golem_bridge_runtime::schema::SchemaValue::Variant(crate::__golem_bridge_runtime::schema::VariantValuePayload { case, payload }) => match case {
                                #(#decode_arms)*
                                __other => Err(format!("Invalid multimodal variant case index: {}", __other)),
                            },
                            __other => Err(format!("Expected variant value, got {:?}", __other)),
                        }
                    }
                }
            };
            let streaming_codecs = if generate_streaming_codecs {
                quote! {
                    fn #streaming_encode_fn(
                        value: #enum_ident,
                        __stream_context: &golem_client::invocation_session::GeneratedEncodeContext,
                    ) -> Result<crate::__golem_bridge_runtime::schema::SchemaValue, String> {
                        match value {
                            #(#streaming_encode_arms)*
                        }
                    }

                    fn #streaming_decode_fn(
                        value: crate::__golem_bridge_runtime::schema::SchemaValue,
                        __stream_context: &golem_client::invocation_session::GeneratedDecodeContext,
                    ) -> Result<#enum_ident, String> {
                        match value {
                            crate::__golem_bridge_runtime::schema::SchemaValue::Variant(crate::__golem_bridge_runtime::schema::VariantValuePayload { case, payload }) => match case {
                                #(#streaming_decode_arms)*
                                __other => Err(format!("Invalid multimodal variant case index: {}", __other)),
                            },
                            __other => Err(format!("Expected variant value, got {:?}", __other)),
                        }
                    }
                }
            } else {
                quote! {}
            };

            items.push(quote! {
                #derive
                pub enum #enum_ident {
                    #(#variants),*
                }

                #ordinary_codecs

                #streaming_codecs
            });
        }

        Ok(quote! {
            #(#items)*
        })
    }

    // --- Type definitions + codecs -----------------------------------------

    fn generate_streaming_codecs(&self) -> bool {
        self.mode == RustBridgeMode::ExternalRest
            && self
                .agent_type
                .methods
                .iter()
                .any(|method| method.uses_streams(&self.agent_type.schema))
    }

    fn external_type_parts(&mut self) -> anyhow::Result<(TokenStream, TokenStream, TokenStream)> {
        let generate_streaming_codecs = self.generate_streaming_codecs();
        let types: Vec<(SchemaType, RustTypeName)> = self
            .type_naming
            .types()
            .map(|(typ, name)| (typ.clone(), name.clone()))
            .collect();
        let mut portable_definitions = Vec::new();
        let mut client_definitions = Vec::new();
        let mut codecs = Vec::new();

        for (typ, RustTypeName(name_str)) in &types {
            let name_ident = Ident::new(name_str, Span::call_site());
            let resolved = self.resolve_ref_owned(typ);
            let streaming = contains_stream_in_graph(&self.agent_type.schema, &resolved);
            let definition = self.emit_typedef(&name_ident, &resolved)?;
            if streaming {
                client_definitions.push(definition);
            } else {
                portable_definitions.push(definition);
            }

            let encode_fn = Ident::new(&format!("encode_{name_str}"), Span::call_site());
            let decode_fn = Ident::new(&format!("decode_{name_str}"), Span::call_site());
            let ordinary_codecs = if streaming {
                quote! {}
            } else {
                let encode_body = self.emit_encode_body(&name_ident, &resolved)?;
                let decode_body = self.emit_decode_body(&name_ident, &resolved)?;
                quote! {
                    fn #encode_fn(value: #name_ident) -> Result<crate::__golem_bridge_runtime::schema::SchemaValue, String> {
                        #encode_body
                    }

                    fn #decode_fn(value: crate::__golem_bridge_runtime::schema::SchemaValue) -> Result<#name_ident, String> {
                        #decode_body
                    }
                }
            };
            let streaming_codecs = if generate_streaming_codecs {
                let streaming_encode_fn =
                    Ident::new(&format!("encode_streaming_{name_str}"), Span::call_site());
                let streaming_decode_fn =
                    Ident::new(&format!("decode_streaming_{name_str}"), Span::call_site());
                let streaming_encode_body =
                    self.emit_encode_body_mode(&name_ident, &resolved, true)?;
                let streaming_decode_body =
                    self.emit_decode_body_mode(&name_ident, &resolved, true)?;
                quote! {
                    fn #streaming_encode_fn(
                        value: #name_ident,
                        __stream_context: &golem_client::invocation_session::GeneratedEncodeContext,
                    ) -> Result<crate::__golem_bridge_runtime::schema::SchemaValue, String> {
                        #streaming_encode_body
                    }

                    fn #streaming_decode_fn(
                        value: crate::__golem_bridge_runtime::schema::SchemaValue,
                        __stream_context: &golem_client::invocation_session::GeneratedDecodeContext,
                    ) -> Result<#name_ident, String> {
                        #streaming_decode_body
                    }
                }
            } else {
                quote! {}
            };
            codecs.push(quote! { #ordinary_codecs #streaming_codecs });
        }

        Ok((
            quote! { #(#portable_definitions)* },
            quote! { #(#client_definitions)* },
            quote! { #(#codecs)* },
        ))
    }

    fn type_definitions(&mut self) -> anyhow::Result<TokenStream> {
        let generate_streaming_codecs = self.generate_streaming_codecs();
        let types: Vec<(SchemaType, RustTypeName)> = self
            .type_naming
            .types()
            .map(|(t, n)| (t.clone(), n.clone()))
            .collect();

        let mut defs = Vec::new();
        for (typ, RustTypeName(name_str)) in &types {
            let name_ident = Ident::new(name_str, Span::call_site());
            let resolved = self.resolve_ref_owned(typ);

            let typedef = self.emit_typedef(&name_ident, &resolved)?;
            let encode_fn = Ident::new(&format!("encode_{name_str}"), Span::call_site());
            let decode_fn = Ident::new(&format!("decode_{name_str}"), Span::call_site());
            let ordinary_codecs = if self.mode == RustBridgeMode::GuestWasmRpc {
                let encode = self.guest_wire_encode_body(&name_ident, &resolved)?;
                let decode = self.guest_wire_decode_body(&name_ident, &resolved)?;
                let visitors = self.guest_wire_visitors(&name_ident, &resolved)?;
                quote! {
                    fn #encode_fn(value: &#name_ident, __writer: &mut golem_rust::schema::wit::direct::WireWriter) -> Result<i32, String> {
                        #encode
                    }
                    fn #decode_fn(value: i32, __reader: &mut golem_rust::schema::wit::direct::WireReader) -> Result<#name_ident, String> {
                        #decode
                    }
                    #visitors
                }
            } else if self.mode == RustBridgeMode::ExternalRest
                && contains_stream_in_graph(&self.agent_type.schema, &resolved)
            {
                quote! {}
            } else {
                let encode_body = self.emit_encode_body(&name_ident, &resolved)?;
                let decode_body = self.emit_decode_body(&name_ident, &resolved)?;
                quote! {
                    fn #encode_fn(value: #name_ident) -> Result<crate::__golem_bridge_runtime::schema::SchemaValue, String> {
                        #encode_body
                    }

                    fn #decode_fn(value: crate::__golem_bridge_runtime::schema::SchemaValue) -> Result<#name_ident, String> {
                        #decode_body
                    }
                }
            };
            let streaming_codecs = if generate_streaming_codecs {
                let streaming_encode_fn =
                    Ident::new(&format!("encode_streaming_{name_str}"), Span::call_site());
                let streaming_decode_fn =
                    Ident::new(&format!("decode_streaming_{name_str}"), Span::call_site());
                let streaming_encode_body =
                    self.emit_encode_body_mode(&name_ident, &resolved, true)?;
                let streaming_decode_body =
                    self.emit_decode_body_mode(&name_ident, &resolved, true)?;
                quote! {
                    fn #streaming_encode_fn(
                        value: #name_ident,
                        __stream_context: &golem_client::invocation_session::GeneratedEncodeContext,
                    ) -> Result<crate::__golem_bridge_runtime::schema::SchemaValue, String> {
                        #streaming_encode_body
                    }

                    fn #streaming_decode_fn(
                        value: crate::__golem_bridge_runtime::schema::SchemaValue,
                        __stream_context: &golem_client::invocation_session::GeneratedDecodeContext,
                    ) -> Result<#name_ident, String> {
                        #streaming_decode_body
                    }
                }
            } else {
                quote! {}
            };

            defs.push(quote! {
                #typedef

                #ordinary_codecs

                #streaming_codecs
            });
        }

        Ok(quote! { #(#defs)* })
    }

    /// Emit the `pub struct` / `pub enum` / `pub type` definition for a named
    /// type, given its already-resolved body.
    fn emit_typedef(&mut self, name: &Ident, resolved: &SchemaType) -> anyhow::Result<TokenStream> {
        let contains_host_managed = self.mode == RustBridgeMode::GuestWasmRpc
            && find_host_managed_type(&self.agent_type.schema, resolved)?.is_some();
        let streaming = contains_stream_in_graph(&self.agent_type.schema, resolved);
        let derive = self.derive_attribute(
            &name.to_string(),
            contains_host_managed || (streaming && self.mode == RustBridgeMode::GuestWasmRpc),
            streaming,
        );
        match resolved {
            SchemaType::Record { fields, .. } => {
                let mut emitted = Vec::new();
                for field in fields {
                    let ident = Ident::new(&self.to_rust_ident(&field.name), Span::call_site());
                    let ty = self.type_reference(&field.body, true)?;
                    emitted.push(quote! { pub #ident: #ty });
                }
                Ok(quote! {
                    #derive
                    pub struct #name {
                        #(#emitted),*
                    }
                })
            }
            SchemaType::Variant { cases, .. } => {
                let mut emitted = Vec::new();
                for case in cases {
                    let case_ident =
                        Ident::new(&self.to_rust_case_name(&case.name), Span::call_site());
                    match &case.payload {
                        Some(payload) => {
                            let ty = self.type_reference(payload, true)?;
                            emitted.push(quote! { #case_ident(#ty) });
                        }
                        None => emitted.push(quote! { #case_ident }),
                    }
                }
                Ok(quote! {
                    #derive
                    pub enum #name {
                        #(#emitted),*
                    }
                })
            }
            SchemaType::Enum { cases, .. } => {
                let emitted = cases
                    .iter()
                    .map(|c| {
                        let ident = Ident::new(&self.to_rust_case_name(c), Span::call_site());
                        quote! { #ident }
                    })
                    .collect::<Vec<_>>();
                Ok(quote! {
                    #derive
                    pub enum #name {
                        #(#emitted),*
                    }
                })
            }
            SchemaType::Flags { flags, .. } => {
                let emitted = flags
                    .iter()
                    .map(|f| {
                        let ident = Ident::new(&self.to_rust_ident(f), Span::call_site());
                        quote! { pub #ident: bool }
                    })
                    .collect::<Vec<_>>();
                Ok(quote! {
                    #derive
                    pub struct #name {
                        #(#emitted),*
                    }
                })
            }
            SchemaType::Union { spec, .. } => {
                let mut emitted = Vec::new();
                for branch in &spec.branches {
                    let branch_ident =
                        Ident::new(&self.to_rust_case_name(&branch.tag), Span::call_site());
                    let ty = self.type_reference(&branch.body, true)?;
                    emitted.push(quote! { #branch_ident(#ty) });
                }
                Ok(quote! {
                    #derive
                    pub enum #name {
                        #(#emitted),*
                    }
                })
            }
            other => {
                // Aliases to structural / scalar forms.
                let ty = self.type_reference(other, true)?;
                Ok(quote! { pub type #name = #ty; })
            }
        }
    }

    fn derive_attribute(
        &self,
        type_name: &str,
        omit_builtins: bool,
        debug_only: bool,
    ) -> TokenStream {
        let builtins: &[&str] = if omit_builtins {
            &[]
        } else if debug_only {
            &["Debug"]
        } else {
            &["Debug", "Clone"]
        };
        let include_serde_derives =
            self.mode == RustBridgeMode::ExternalRest && !omit_builtins && !debug_only;
        let mut deduplication_builtins = builtins.to_vec();
        if include_serde_derives {
            deduplication_builtins.extend(["serde::Serialize", "serde::Deserialize"]);
        }
        let additional = self.config.derives_for(
            type_name,
            &deduplication_builtins,
            !omit_builtins,
            !omit_builtins && !debug_only,
        );
        if builtins.is_empty() && additional.is_empty() {
            quote! {}
        } else {
            let builtins = builtins
                .iter()
                .map(|path| syn::parse_str::<syn::Path>(path).expect("built-in derive path"));
            let serde_derive = include_serde_derives.then(|| {
                quote! {
                    #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
                }
            });
            quote! {
                #[derive(#(#builtins,)* #(#additional),*)]
                #serde_derive
            }
        }
    }

    /// Body of `encode_<Name>` given the resolved type body. The generated
    /// `encode_<Name>` function binds its argument as `value`.
    fn emit_encode_body(
        &mut self,
        name: &Ident,
        resolved: &SchemaType,
    ) -> anyhow::Result<TokenStream> {
        self.emit_encode_body_mode(name, resolved, false)
    }

    fn emit_encode_body_mode(
        &mut self,
        name: &Ident,
        resolved: &SchemaType,
        streaming: bool,
    ) -> anyhow::Result<TokenStream> {
        match resolved {
            SchemaType::Record { fields, .. } => {
                let field_idents = fields
                    .iter()
                    .map(|f| Ident::new(&self.to_rust_ident(&f.name), Span::call_site()))
                    .collect::<Vec<_>>();
                let mut field_encs = Vec::new();
                for (field, ident) in fields.iter().zip(&field_idents) {
                    let enc = self.emit_encode_expr_mode(
                        quote! { #ident },
                        &field.body,
                        true,
                        0,
                        streaming,
                    )?;
                    field_encs.push(quote! { #enc? });
                }
                Ok(quote! {
                    let #name { #(#field_idents),* } = value;
                    Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Record { fields: vec![#(#field_encs),*] })
                })
            }
            SchemaType::Variant { cases, .. } => {
                let mut arms = Vec::new();
                for (idx, case) in cases.iter().enumerate() {
                    let case_ident =
                        Ident::new(&self.to_rust_case_name(&case.name), Span::call_site());
                    let idx_u32 = idx as u32;
                    match &case.payload {
                        Some(payload) => {
                            let enc = self.emit_encode_expr_mode(
                                quote! { __inner }, payload, true, 0, streaming,
                            )?;
                            arms.push(quote! {
                                #name::#case_ident(__inner) => Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Variant(crate::__golem_bridge_runtime::schema::VariantValuePayload {
                                    case: #idx_u32,
                                    payload: Some(Box::new(#enc?)),
                                })),
                            });
                        }
                        None => arms.push(quote! {
                            #name::#case_ident => Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Variant(crate::__golem_bridge_runtime::schema::VariantValuePayload {
                                case: #idx_u32,
                                payload: None,
                            })),
                        }),
                    }
                }
                Ok(quote! {
                    match value {
                        #(#arms)*
                    }
                })
            }
            SchemaType::Enum { cases, .. } => {
                let mut arms = Vec::new();
                for (idx, case) in cases.iter().enumerate() {
                    let case_ident = Ident::new(&self.to_rust_case_name(case), Span::call_site());
                    let idx_u32 = idx as u32;
                    arms.push(quote! {
                        #name::#case_ident => Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Enum { case: #idx_u32 }),
                    });
                }
                Ok(quote! {
                    match value {
                        #(#arms)*
                    }
                })
            }
            SchemaType::Flags { flags, .. } => {
                let flag_idents = flags
                    .iter()
                    .map(|f| Ident::new(&self.to_rust_ident(f), Span::call_site()))
                    .collect::<Vec<_>>();
                Ok(quote! {
                    let #name { #(#flag_idents),* } = value;
                    Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Flags { bits: vec![#(#flag_idents),*] })
                })
            }
            SchemaType::Union { spec, .. } => {
                let mut arms = Vec::new();
                for branch in &spec.branches {
                    let branch_ident =
                        Ident::new(&self.to_rust_case_name(&branch.tag), Span::call_site());
                    let tag = branch.tag.as_str();
                    let enc = self.emit_encode_expr_mode(
                        quote! { __inner },
                        &branch.body,
                        true,
                        0,
                        streaming,
                    )?;
                    arms.push(quote! {
                        #name::#branch_ident(__inner) => Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Union(crate::__golem_bridge_runtime::schema::UnionValuePayload {
                            tag: #tag.to_string(),
                            body: Box::new(#enc?),
                        })),
                    });
                }
                Ok(quote! {
                    match value {
                        #(#arms)*
                    }
                })
            }
            other => self.emit_encode_structural_mode(quote! { value }, other, true, 0, streaming),
        }
    }

    /// Body of `decode_<Name>` given the resolved type body. The generated
    /// `decode_<Name>` function binds its argument as `value`.
    fn emit_decode_body(
        &mut self,
        name: &Ident,
        resolved: &SchemaType,
    ) -> anyhow::Result<TokenStream> {
        self.emit_decode_body_mode(name, resolved, false)
    }

    fn emit_decode_body_mode(
        &mut self,
        name: &Ident,
        resolved: &SchemaType,
        streaming: bool,
    ) -> anyhow::Result<TokenStream> {
        match resolved {
            SchemaType::Record { fields, .. } => {
                let n = fields.len();
                let mut field_inits = Vec::new();
                for field in fields {
                    let ident = Ident::new(&self.to_rust_ident(&field.name), Span::call_site());
                    let dec = self.emit_decode_expr_mode(
                        quote! { __it.next().unwrap() },
                        &field.body,
                        true,
                        0,
                        streaming,
                    )?;
                    field_inits.push(quote! { #ident: #dec? });
                }
                Ok(quote! {
                    match value {
                        crate::__golem_bridge_runtime::schema::SchemaValue::Record { fields } => {
                            if fields.len() != #n {
                                return Err(format!("Expected record with {} fields, got {}", #n, fields.len()));
                            }
                            let mut __it = fields.into_iter();
                            Ok(#name { #(#field_inits),* })
                        }
                        __other => Err(format!("Expected record value, got {:?}", __other)),
                    }
                })
            }
            SchemaType::Variant { cases, .. } => {
                let mut arms = Vec::new();
                for (idx, case) in cases.iter().enumerate() {
                    let case_ident =
                        Ident::new(&self.to_rust_case_name(&case.name), Span::call_site());
                    let idx_u32 = idx as u32;
                    match &case.payload {
                        Some(payload) => {
                            let dec = self.emit_decode_expr_mode(
                                quote! { __pv },
                                payload,
                                true,
                                0,
                                streaming,
                            )?;
                            arms.push(quote! {
                                #idx_u32 => {
                                    let __p = payload.ok_or_else(|| format!("Missing payload for variant case {}", #idx_u32))?;
                                    let __pv = *__p;
                                    Ok(#name::#case_ident(#dec?))
                                }
                            });
                        }
                        None => arms.push(quote! {
                            #idx_u32 => match payload {
                                None => Ok(#name::#case_ident),
                                Some(_) => Err(format!("Unexpected payload for variant case {}", #idx_u32)),
                            },
                        }),
                    }
                }
                Ok(quote! {
                    match value {
                        crate::__golem_bridge_runtime::schema::SchemaValue::Variant(crate::__golem_bridge_runtime::schema::VariantValuePayload { case, payload }) => match case {
                            #(#arms)*
                            __other => Err(format!("Invalid variant case index: {}", __other)),
                        },
                        __other => Err(format!("Expected variant value, got {:?}", __other)),
                    }
                })
            }
            SchemaType::Enum { cases, .. } => {
                let mut arms = Vec::new();
                for (idx, case) in cases.iter().enumerate() {
                    let case_ident = Ident::new(&self.to_rust_case_name(case), Span::call_site());
                    let idx_u32 = idx as u32;
                    arms.push(quote! { #idx_u32 => Ok(#name::#case_ident), });
                }
                Ok(quote! {
                    match value {
                        crate::__golem_bridge_runtime::schema::SchemaValue::Enum { case } => match case {
                            #(#arms)*
                            __other => Err(format!("Invalid enum case index: {}", __other)),
                        },
                        __other => Err(format!("Expected enum value, got {:?}", __other)),
                    }
                })
            }
            SchemaType::Flags { flags, .. } => {
                let n = flags.len();
                let mut field_inits = Vec::new();
                for (idx, flag) in flags.iter().enumerate() {
                    let ident = Ident::new(&self.to_rust_ident(flag), Span::call_site());
                    field_inits.push(quote! { #ident: bits[#idx] });
                }
                Ok(quote! {
                    match value {
                        crate::__golem_bridge_runtime::schema::SchemaValue::Flags { bits } => {
                            if bits.len() != #n {
                                return Err(format!("Expected flags with {} bits, got {}", #n, bits.len()));
                            }
                            Ok(#name { #(#field_inits),* })
                        }
                        __other => Err(format!("Expected flags value, got {:?}", __other)),
                    }
                })
            }
            SchemaType::Union { spec, .. } => {
                let mut arms = Vec::new();
                for branch in &spec.branches {
                    let branch_ident =
                        Ident::new(&self.to_rust_case_name(&branch.tag), Span::call_site());
                    let tag = branch.tag.as_str();
                    let dec = self.emit_decode_expr_mode(
                        quote! { __bv },
                        &branch.body,
                        true,
                        0,
                        streaming,
                    )?;
                    arms.push(quote! {
                        #tag => Ok(#name::#branch_ident(#dec?)),
                    });
                }
                Ok(quote! {
                    match value {
                        crate::__golem_bridge_runtime::schema::SchemaValue::Union(crate::__golem_bridge_runtime::schema::UnionValuePayload { tag, body }) => {
                            let __bv = *body;
                            match tag.as_str() {
                                #(#arms)*
                                __other => Err(format!("Unknown union branch tag: {}", __other)),
                            }
                        }
                        __other => Err(format!("Expected union value, got {:?}", __other)),
                    }
                })
            }
            other => self.emit_decode_structural_mode(quote! { value }, other, true, 0, streaming),
        }
    }

    // --- Codec dispatchers --------------------------------------------------

    /// `Result<SchemaValue, String>` expression encoding `val` (a value of the
    /// Rust type for `typ`). Named types delegate to their `encode_<Name>`
    /// function; everything else is encoded inline.
    fn emit_encode_expr(
        &mut self,
        val: TokenStream,
        typ: &SchemaType,
        box_recursive: bool,
        depth: usize,
    ) -> anyhow::Result<TokenStream> {
        self.emit_encode_expr_mode(val, typ, box_recursive, depth, false)
    }

    fn emit_streaming_encode_expr(
        &mut self,
        val: TokenStream,
        typ: &SchemaType,
        box_recursive: bool,
        depth: usize,
    ) -> anyhow::Result<TokenStream> {
        self.emit_encode_expr_mode(val, typ, box_recursive, depth, true)
    }

    fn uuid_type_tokens(&self) -> TokenStream {
        match self.mode {
            RustBridgeMode::ExternalRest => quote! { uuid::Uuid },
            RustBridgeMode::GuestWasmRpc => quote! { golem_rust::Uuid },
        }
    }

    fn json_type_tokens(&self) -> TokenStream {
        match self.mode {
            RustBridgeMode::ExternalRest => quote! { serde_json::Value },
            RustBridgeMode::GuestWasmRpc => quote! { golem_rust::serde_json::Value },
        }
    }

    fn emit_encode_expr_mode(
        &mut self,
        val: TokenStream,
        typ: &SchemaType,
        box_recursive: bool,
        depth: usize,
        streaming: bool,
    ) -> anyhow::Result<TokenStream> {
        let inner = if let Some(RustTypeName(n)) = self.type_naming.type_name_for_type(typ).cloned()
        {
            let encode_fn = Ident::new(
                &if streaming {
                    format!("encode_streaming_{n}")
                } else {
                    format!("encode_{n}")
                },
                Span::call_site(),
            );
            let call = if streaming {
                quote! { #encode_fn(#val, &__stream_context) }
            } else {
                quote! { #encode_fn(#val) }
            };
            if box_recursive && self.type_naming.is_recursive_ref(typ) {
                if streaming {
                    quote! { #encode_fn(*#val, &__stream_context) }
                } else {
                    quote! { #encode_fn(*#val) }
                }
            } else {
                call
            }
        } else {
            self.emit_encode_structural_mode(val, typ, box_recursive, depth, streaming)?
        };
        // Keep nested `?` inside the encoder's String error boundary; a bare
        // `Ok(..)` leaf would otherwise leave the error type unconstrained.
        Ok(quote! { { let __r: Result<_, String> = (|| { #inner })(); __r } })
    }

    /// `Result<RustType, String>` expression decoding `val` (a `SchemaValue`)
    /// into the Rust type for `typ`.
    fn emit_decode_expr(
        &mut self,
        val: TokenStream,
        typ: &SchemaType,
        box_recursive: bool,
        depth: usize,
    ) -> anyhow::Result<TokenStream> {
        self.emit_decode_expr_mode(val, typ, box_recursive, depth, false)
    }

    fn emit_streaming_decode_expr(
        &mut self,
        val: TokenStream,
        typ: &SchemaType,
        box_recursive: bool,
        depth: usize,
    ) -> anyhow::Result<TokenStream> {
        self.emit_decode_expr_mode(val, typ, box_recursive, depth, true)
    }

    fn emit_decode_expr_mode(
        &mut self,
        val: TokenStream,
        typ: &SchemaType,
        box_recursive: bool,
        depth: usize,
        streaming: bool,
    ) -> anyhow::Result<TokenStream> {
        let inner = if let Some(RustTypeName(n)) = self.type_naming.type_name_for_type(typ).cloned()
        {
            let decode_fn = Ident::new(
                &if streaming {
                    format!("decode_streaming_{n}")
                } else {
                    format!("decode_{n}")
                },
                Span::call_site(),
            );
            if box_recursive && self.type_naming.is_recursive_ref(typ) {
                if streaming {
                    quote! { #decode_fn(#val, __stream_context).map(Box::new) }
                } else {
                    quote! { #decode_fn(#val).map(Box::new) }
                }
            } else {
                if streaming {
                    quote! { #decode_fn(#val, __stream_context) }
                } else {
                    quote! { #decode_fn(#val) }
                }
            }
        } else {
            self.emit_decode_structural_mode(val, typ, box_recursive, depth, streaming)?
        };
        // Pin the error type to `String` so callers can apply `?` to the
        // expression regardless of context.
        Ok(quote! { { let __r: Result<_, String> = { #inner }; __r } })
    }

    fn emit_encode_structural_mode(
        &mut self,
        val: TokenStream,
        typ: &SchemaType,
        box_recursive: bool,
        depth: usize,
        streaming: bool,
    ) -> anyhow::Result<TokenStream> {
        // Role-marked unstructured-text/binary variant → ergonomic wrapper.
        let text_restrictions = {
            let graph = self.type_naming.graph();
            unstructured_text_restrictions(graph, typ)?.cloned()
        };
        if let Some(restrictions) = text_restrictions {
            let ty = self.unstructured_text_type(&restrictions);
            return Ok(match self.mode {
                RustBridgeMode::ExternalRest => quote! { encode_unstructured_text(#val) },
                RustBridgeMode::GuestWasmRpc => {
                    quote! { <#ty as crate::__golem_bridge_runtime::agentic::Schema>::to_schema_value(#val) }
                }
            });
        }
        let binary_restrictions = {
            let graph = self.type_naming.graph();
            unstructured_binary_restrictions(graph, typ)?.cloned()
        };
        if let Some(restrictions) = binary_restrictions {
            let ty = self.unstructured_binary_type(&restrictions);
            return Ok(match self.mode {
                RustBridgeMode::ExternalRest => quote! { encode_unstructured_binary(#val) },
                RustBridgeMode::GuestWasmRpc => {
                    quote! { <#ty as crate::__golem_bridge_runtime::agentic::Schema>::to_schema_value(#val) }
                }
            });
        }
        let e = Ident::new(&format!("__e{depth}"), Span::call_site());
        let next = depth + 1;
        let rendered = match typ {
            SchemaType::Bool { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Bool(#val)) }
            }
            SchemaType::S8 { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::S8(#val)) }
            }
            SchemaType::S16 { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::S16(#val)) }
            }
            SchemaType::S32 { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::S32(#val)) }
            }
            SchemaType::S64 { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::S64(#val)) }
            }
            SchemaType::U8 { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::U8(#val)) }
            }
            SchemaType::U16 { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::U16(#val)) }
            }
            SchemaType::U32 { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::U32(#val)) }
            }
            SchemaType::U64 { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::U64(#val)) }
            }
            SchemaType::F32 { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::F32(#val)) }
            }
            SchemaType::F64 { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::F64(#val)) }
            }
            SchemaType::Char { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Char(#val)) }
            }
            SchemaType::String { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::String(#val)) }
            }
            SchemaType::Json { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Json(#val.to_string())) }
            }
            SchemaType::Option { inner, .. } => {
                let inner_enc = self.emit_encode_expr_mode(
                    quote! { #e },
                    inner,
                    box_recursive,
                    next,
                    streaming,
                )?;
                quote! {
                    match #val {
                        Some(#e) => Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Option { inner: Some(Box::new(#inner_enc?)) }),
                        None => Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Option { inner: None }),
                    }
                }
            }
            SchemaType::List { element, .. } => {
                let inner_enc =
                    self.emit_encode_expr_mode(quote! { #e }, element, false, next, streaming)?;
                quote! {
                    #val
                        .into_iter()
                        .map(|#e| #inner_enc)
                        .collect::<Result<Vec<crate::__golem_bridge_runtime::schema::SchemaValue>, String>>()
                        .map(|__elems| crate::__golem_bridge_runtime::schema::SchemaValue::List { elements: __elems })
                }
            }
            SchemaType::FixedList {
                element, length, ..
            } => {
                let inner_enc =
                    self.emit_encode_expr_mode(quote! { #e }, element, false, next, streaming)?;
                let len = *length as usize;
                quote! {
                    {
                        let __elems = #val
                            .into_iter()
                            .map(|#e| #inner_enc)
                            .collect::<Result<Vec<crate::__golem_bridge_runtime::schema::SchemaValue>, String>>()?;
                        if __elems.len() != #len {
                            Err(format!("Expected fixed-list of length {}, got {}", #len, __elems.len()))
                        } else {
                            Ok(crate::__golem_bridge_runtime::schema::SchemaValue::FixedList { elements: __elems })
                        }
                    }
                }
            }
            SchemaType::Map { key, value, .. } => {
                let k = Ident::new(&format!("__k{depth}"), Span::call_site());
                let v = Ident::new(&format!("__v{depth}"), Span::call_site());
                let key_enc =
                    self.emit_encode_expr_mode(quote! { #k }, key, false, next, streaming)?;
                let val_enc =
                    self.emit_encode_expr_mode(quote! { #v }, value, false, next, streaming)?;
                quote! {
                    #val
                        .into_iter()
                        .map(|(#k, #v)| Ok::<(crate::__golem_bridge_runtime::schema::SchemaValue, crate::__golem_bridge_runtime::schema::SchemaValue), String>((#key_enc?, #val_enc?)))
                        .collect::<Result<Vec<(crate::__golem_bridge_runtime::schema::SchemaValue, crate::__golem_bridge_runtime::schema::SchemaValue)>, String>>()
                        .map(|__entries| crate::__golem_bridge_runtime::schema::SchemaValue::Map { entries: __entries })
                }
            }
            SchemaType::Tuple { elements, .. } => {
                let t = Ident::new(&format!("__t{depth}"), Span::call_site());
                let mut parts = Vec::new();
                for (idx, item) in elements.iter().enumerate() {
                    let index = Index::from(idx);
                    let enc = self.emit_encode_expr_mode(
                        quote! { #t.#index },
                        item,
                        box_recursive,
                        next,
                        streaming,
                    )?;
                    parts.push(quote! { #enc? });
                }
                quote! {
                    {
                        let #t = #val;
                        Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Tuple { elements: vec![#(#parts),*] })
                    }
                }
            }
            SchemaType::Result { spec, .. } => {
                let ok_arm = match spec.ok.as_deref() {
                    Some(ok_type) => {
                        let enc = self.emit_encode_expr_mode(
                            quote! { __r },
                            ok_type,
                            box_recursive,
                            next,
                            streaming,
                        )?;
                        quote! { Ok(__r) => Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Result(crate::__golem_bridge_runtime::schema::ResultValuePayload::Ok { value: Some(Box::new(#enc?)) })), }
                    }
                    None => {
                        quote! { Ok(_) => Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Result(crate::__golem_bridge_runtime::schema::ResultValuePayload::Ok { value: None })), }
                    }
                };
                let err_arm = match spec.err.as_deref() {
                    Some(err_type) => {
                        let enc = self.emit_encode_expr_mode(
                            quote! { __r },
                            err_type,
                            box_recursive,
                            next,
                            streaming,
                        )?;
                        quote! { Err(__r) => Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Result(crate::__golem_bridge_runtime::schema::ResultValuePayload::Err { value: Some(Box::new(#enc?)) })), }
                    }
                    None => {
                        quote! { Err(_) => Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Result(crate::__golem_bridge_runtime::schema::ResultValuePayload::Err { value: None })), }
                    }
                };
                quote! {
                    match #val {
                        #ok_arm
                        #err_arm
                    }
                }
            }
            SchemaType::Text { .. } => quote! {{
                let __text = #val;
                Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Text(
                    crate::__golem_bridge_runtime::schema::TextValuePayload {
                        text: __text.text,
                        language: __text.language,
                    }
                ))
            }},
            SchemaType::Binary { .. } => quote! {{
                let __binary = #val;
                Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Binary(
                    crate::__golem_bridge_runtime::schema::BinaryValuePayload {
                        bytes: __binary.bytes,
                        mime_type: __binary.mime_type,
                    }
                ))
            }},
            SchemaType::Quantity { spec, .. } => {
                let (allowed, message) =
                    Self::quantity_unit_check(spec, quote! { __q.unit.as_str() });
                quote! {{
                    let __q = (#val).into_quantity_value();
                    if #allowed {
                        Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Quantity(
                            crate::__golem_bridge_runtime::schema::QuantityValue {
                                mantissa: __q.mantissa,
                                scale: __q.scale,
                                unit: __q.unit,
                            }
                        ))
                    } else {
                        Err(#message)
                    }
                }}
            }
            SchemaType::Path { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Path { path: #val }) }
            }
            SchemaType::Url { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Url { url: String::from(#val) }) }
            }
            SchemaType::Uuid { .. } => {
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Uuid(#val)) }
            }
            SchemaType::Datetime { .. } => {
                quote! {
                    crate::__golem_bridge_runtime::check_datetime(&#val)
                        .map(|__dt| crate::__golem_bridge_runtime::schema::SchemaValue::Datetime { value: __dt })
                }
            }
            SchemaType::Duration { .. } => {
                quote! {
                    crate::__golem_bridge_runtime::duration_nanoseconds(&#val)
                        .map(|__nanoseconds| crate::__golem_bridge_runtime::schema::SchemaValue::Duration(crate::__golem_bridge_runtime::schema::DurationValuePayload { nanoseconds: __nanoseconds }))
                }
            }
            SchemaType::Secret { .. } if self.mode == RustBridgeMode::GuestWasmRpc => {
                quote! { Ok(<golem_rust::secrets::GuestSecretHandle as golem_rust::IntoSchema>::to_value(&#val)) }
            }
            SchemaType::QuotaToken { .. } if self.mode == RustBridgeMode::GuestWasmRpc => {
                quote! { Ok(<golem_rust::quota::QuotaToken as golem_rust::IntoSchema>::to_value(&#val)) }
            }
            SchemaType::PermissionCard { spec, .. }
                if self.mode == RustBridgeMode::GuestWasmRpc =>
            {
                let card = permission_card_type(spec);
                quote! { Ok(<#card as golem_rust::IntoSchema>::to_value(&#val)) }
            }
            SchemaType::Ref { .. }
            | SchemaType::Record { .. }
            | SchemaType::Variant { .. }
            | SchemaType::Enum { .. }
            | SchemaType::Flags { .. }
            | SchemaType::Union { .. } => {
                bail!("Expected a generated type name for {typ:?} during encoding")
            }
            SchemaType::Secret { .. }
            | SchemaType::QuotaToken { .. }
            | SchemaType::PermissionCard { .. }
            | SchemaType::Future { .. } => {
                bail!("SchemaType variant has no Rust bridge encoding yet; type = {typ:?}")
            }
            SchemaType::Stream { inner, .. } if self.mode == RustBridgeMode::GuestWasmRpc => {
                if inner.is_none() {
                    bail!("Cannot generate an untyped Rust AgentStream");
                }
                quote! { Ok(crate::__golem_bridge_runtime::schema::SchemaValue::Stream(#val.into_schema_stream())) }
            }
            SchemaType::Stream { inner, .. } if streaming => {
                let item = inner
                    .as_deref()
                    .ok_or_else(|| anyhow!("Cannot generate an untyped Rust AgentStream"))?;
                let item_json = serde_json::to_string(&item)?;
                let item_encode =
                    self.emit_encode_expr_mode(quote! { __stream_item }, item, false, next, true)?;
                quote! {
                    __stream_context.register_input(
                        #val,
                        serde_json::from_str::<crate::__golem_bridge_runtime::schema::SchemaType>(#item_json)
                            .map_err(|__error| __error.to_string())?,
                        |__stream_item, __stream_context| #item_encode,
                    )
                }
            }
            SchemaType::Stream { .. } => {
                bail!("stream values require the public streaming invocation codec")
            }
        };
        Ok(rendered)
    }

    fn emit_decode_structural_mode(
        &mut self,
        val: TokenStream,
        typ: &SchemaType,
        box_recursive: bool,
        depth: usize,
        streaming: bool,
    ) -> anyhow::Result<TokenStream> {
        // Role-marked unstructured-text/binary variant → ergonomic wrapper.
        let text_restrictions = {
            let graph = self.type_naming.graph();
            unstructured_text_restrictions(graph, typ)?.cloned()
        };
        if let Some(restrictions) = text_restrictions {
            let ty = self.unstructured_text_type(&restrictions);
            return Ok(match self.mode {
                RustBridgeMode::ExternalRest => quote! { decode_unstructured_text::<_>(#val) },
                RustBridgeMode::GuestWasmRpc => quote! {
                    <#ty as crate::__golem_bridge_runtime::agentic::Schema>::from_schema_value(
                        #val,
                        <#ty as crate::__golem_bridge_runtime::agentic::Schema>::get_type(),
                    )
                },
            });
        }
        let binary_restrictions = {
            let graph = self.type_naming.graph();
            unstructured_binary_restrictions(graph, typ)?.cloned()
        };
        if let Some(restrictions) = binary_restrictions {
            let ty = self.unstructured_binary_type(&restrictions);
            return Ok(match self.mode {
                RustBridgeMode::ExternalRest => quote! { decode_unstructured_binary::<_>(#val) },
                RustBridgeMode::GuestWasmRpc => quote! {
                    <#ty as crate::__golem_bridge_runtime::agentic::Schema>::from_schema_value(
                        #val,
                        <#ty as crate::__golem_bridge_runtime::agentic::Schema>::get_type(),
                    )
                },
            });
        }
        let e = Ident::new(&format!("__e{depth}"), Span::call_site());
        let next = depth + 1;
        let rendered = match typ {
            SchemaType::Bool { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::Bool(__b) => Ok(__b), __other => Err(format!("Expected bool value, got {:?}", __other)) }
            },
            SchemaType::S8 { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::S8(__b) => Ok(__b), __other => Err(format!("Expected s8 value, got {:?}", __other)) }
            },
            SchemaType::S16 { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::S16(__b) => Ok(__b), __other => Err(format!("Expected s16 value, got {:?}", __other)) }
            },
            SchemaType::S32 { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::S32(__b) => Ok(__b), __other => Err(format!("Expected s32 value, got {:?}", __other)) }
            },
            SchemaType::S64 { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::S64(__b) => Ok(__b), __other => Err(format!("Expected s64 value, got {:?}", __other)) }
            },
            SchemaType::U8 { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::U8(__b) => Ok(__b), __other => Err(format!("Expected u8 value, got {:?}", __other)) }
            },
            SchemaType::U16 { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::U16(__b) => Ok(__b), __other => Err(format!("Expected u16 value, got {:?}", __other)) }
            },
            SchemaType::U32 { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::U32(__b) => Ok(__b), __other => Err(format!("Expected u32 value, got {:?}", __other)) }
            },
            SchemaType::U64 { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::U64(__b) => Ok(__b), __other => Err(format!("Expected u64 value, got {:?}", __other)) }
            },
            SchemaType::F32 { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::F32(__b) => Ok(__b), __other => Err(format!("Expected f32 value, got {:?}", __other)) }
            },
            SchemaType::F64 { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::F64(__b) => Ok(__b), __other => Err(format!("Expected f64 value, got {:?}", __other)) }
            },
            SchemaType::Char { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::Char(__b) => Ok(__b), __other => Err(format!("Expected char value, got {:?}", __other)) }
            },
            SchemaType::String { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::String(__b) => Ok(__b), __other => Err(format!("Expected string value, got {:?}", __other)) }
            },
            SchemaType::Json { .. } => {
                let json_type = self.json_type_tokens();
                quote! {
                    match #val {
                        crate::__golem_bridge_runtime::schema::SchemaValue::Json(__b) => __b.parse::<#json_type>().map_err(|__error| __error.to_string()),
                        __other => Err(format!("Expected json value, got {:?}", __other)),
                    }
                }
            }
            SchemaType::Option { inner, .. } => {
                let inner_dec = self.emit_decode_expr_mode(
                    quote! { #e },
                    inner,
                    box_recursive,
                    next,
                    streaming,
                )?;
                quote! {
                    match #val {
                        crate::__golem_bridge_runtime::schema::SchemaValue::Option { inner } => match inner {
                            Some(__bx) => { let #e = *__bx; Ok(Some(#inner_dec?)) },
                            None => Ok(None),
                        },
                        __other => Err(format!("Expected option value, got {:?}", __other)),
                    }
                }
            }
            SchemaType::List { element, .. } => {
                let inner_dec =
                    self.emit_decode_expr_mode(quote! { #e }, element, false, next, streaming)?;
                quote! {
                    match #val {
                        crate::__golem_bridge_runtime::schema::SchemaValue::List { elements } => {
                            elements.into_iter().map(|#e| #inner_dec).collect::<Result<Vec<_>, String>>()
                        }
                        __other => Err(format!("Expected list value, got {:?}", __other)),
                    }
                }
            }
            SchemaType::FixedList {
                element, length, ..
            } => {
                let inner_dec =
                    self.emit_decode_expr_mode(quote! { #e }, element, false, next, streaming)?;
                let len = *length as usize;
                quote! {
                    match #val {
                        crate::__golem_bridge_runtime::schema::SchemaValue::FixedList { elements } => {
                            if elements.len() != #len {
                                return Err(format!("Expected fixed-list of length {}, got {}", #len, elements.len()));
                            }
                            elements.into_iter().map(|#e| #inner_dec).collect::<Result<Vec<_>, String>>()
                        }
                        __other => Err(format!("Expected fixed-list value, got {:?}", __other)),
                    }
                }
            }
            SchemaType::Map { key, value, .. } => {
                let k = Ident::new(&format!("__k{depth}"), Span::call_site());
                let v = Ident::new(&format!("__v{depth}"), Span::call_site());
                let key_dec =
                    self.emit_decode_expr_mode(quote! { #k }, key, false, next, streaming)?;
                let val_dec =
                    self.emit_decode_expr_mode(quote! { #v }, value, false, next, streaming)?;
                quote! {
                    match #val {
                        crate::__golem_bridge_runtime::schema::SchemaValue::Map { entries } => {
                            entries.into_iter().map(|(#k, #v)| Ok::<_, String>((#key_dec?, #val_dec?))).collect::<Result<Vec<_>, String>>()
                        }
                        __other => Err(format!("Expected map value, got {:?}", __other)),
                    }
                }
            }
            SchemaType::Tuple { elements, .. } => {
                if elements.is_empty() {
                    quote! {
                        match #val {
                            crate::__golem_bridge_runtime::schema::SchemaValue::Tuple { elements } if elements.is_empty() => Ok(()),
                            __other => Err(format!("Expected empty tuple value, got {:?}", __other)),
                        }
                    }
                } else {
                    let n = elements.len();
                    let mut parts = Vec::new();
                    for item in elements {
                        let dec = self.emit_decode_expr_mode(
                            quote! { __it.next().unwrap() },
                            item,
                            box_recursive,
                            next,
                            streaming,
                        )?;
                        parts.push(quote! { #dec? });
                    }
                    let tuple_expr = if parts.len() == 1 {
                        quote! { ( #(#parts),* , ) }
                    } else {
                        quote! { ( #(#parts),* ) }
                    };
                    quote! {
                        match #val {
                            crate::__golem_bridge_runtime::schema::SchemaValue::Tuple { elements } => {
                                if elements.len() != #n {
                                    return Err(format!("Expected tuple with {} elements, got {}", #n, elements.len()));
                                }
                                let mut __it = elements.into_iter();
                                Ok(#tuple_expr)
                            }
                            __other => Err(format!("Expected tuple value, got {:?}", __other)),
                        }
                    }
                }
            }
            SchemaType::Result { spec, .. } => {
                let ok_arm = match spec.ok.as_deref() {
                    Some(ok_type) => {
                        let dec = self.emit_decode_expr_mode(
                            quote! { __ov },
                            ok_type,
                            box_recursive,
                            next,
                            streaming,
                        )?;
                        quote! {
                            crate::__golem_bridge_runtime::schema::SchemaValue::Result(crate::__golem_bridge_runtime::schema::ResultValuePayload::Ok { value }) => {
                                let __ov = *value.ok_or_else(|| "Missing ok value".to_string())?;
                                Ok(Ok(#dec?))
                            }
                        }
                    }
                    None => quote! {
                        crate::__golem_bridge_runtime::schema::SchemaValue::Result(crate::__golem_bridge_runtime::schema::ResultValuePayload::Ok { value: None }) => Ok(Ok(())),
                        crate::__golem_bridge_runtime::schema::SchemaValue::Result(crate::__golem_bridge_runtime::schema::ResultValuePayload::Ok { value: Some(_) }) => Err("Unexpected ok value".to_string()),
                    },
                };
                let err_arm = match spec.err.as_deref() {
                    Some(err_type) => {
                        let dec = self.emit_decode_expr_mode(
                            quote! { __ev },
                            err_type,
                            box_recursive,
                            next,
                            streaming,
                        )?;
                        quote! {
                            crate::__golem_bridge_runtime::schema::SchemaValue::Result(crate::__golem_bridge_runtime::schema::ResultValuePayload::Err { value }) => {
                                let __ev = *value.ok_or_else(|| "Missing err value".to_string())?;
                                Ok(Err(#dec?))
                            }
                        }
                    }
                    None => quote! {
                        crate::__golem_bridge_runtime::schema::SchemaValue::Result(crate::__golem_bridge_runtime::schema::ResultValuePayload::Err { value: None }) => Ok(Err(())),
                        crate::__golem_bridge_runtime::schema::SchemaValue::Result(crate::__golem_bridge_runtime::schema::ResultValuePayload::Err { value: Some(_) }) => Err("Unexpected err value".to_string()),
                    },
                };
                quote! {
                    match #val {
                        #ok_arm
                        #err_arm
                        __other => Err(format!("Expected result value, got {:?}", __other)),
                    }
                }
            }
            SchemaType::Text { .. } => quote! {
                match #val {
                    crate::__golem_bridge_runtime::schema::SchemaValue::Text(__text) => {
                        Ok(crate::__golem_bridge_types::AgentText {
                            text: __text.text,
                            language: __text.language,
                        })
                    }
                    __other => Err(format!("Expected text value, got {:?}", __other)),
                }
            },
            SchemaType::Binary { .. } => quote! {
                match #val {
                    crate::__golem_bridge_runtime::schema::SchemaValue::Binary(__binary) => {
                        Ok(crate::__golem_bridge_types::AgentBinary {
                            bytes: __binary.bytes,
                            mime_type: __binary.mime_type,
                        })
                    }
                    __other => Err(format!("Expected binary value, got {:?}", __other)),
                }
            },
            SchemaType::Quantity { spec, .. } => {
                let ty = self.quantity_type(spec);
                let (allowed, message) =
                    Self::quantity_unit_check(spec, quote! { __q.unit.as_str() });
                quote! {
                    match #val {
                        crate::__golem_bridge_runtime::schema::SchemaValue::Quantity(__q) => {
                            if #allowed {
                                <#ty>::new(__q.mantissa, __q.scale, __q.unit).map_err(|__error| __error.to_string())
                            } else {
                                Err(#message)
                            }
                        }
                        __other => Err(format!("Expected quantity value, got {:?}", __other)),
                    }
                }
            }
            SchemaType::Path { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::Path { path } => Ok(path), __other => Err(format!("Expected path value, got {:?}", __other)) }
            },
            SchemaType::Url { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::Url { url } => url::Url::parse(&url).map_err(|__error| format!("Invalid url {url:?}: {__error}")), __other => Err(format!("Expected url value, got {:?}", __other)) }
            },
            SchemaType::Uuid { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::Uuid(uuid) => Ok(uuid), __other => Err(format!("Expected UUID value, got {:?}", __other)) }
            },
            SchemaType::Datetime { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::Datetime { value } => crate::__golem_bridge_runtime::check_datetime(&value), __other => Err(format!("Expected datetime value, got {:?}", __other)) }
            },
            SchemaType::Duration { .. } => quote! {
                match #val { crate::__golem_bridge_runtime::schema::SchemaValue::Duration(__p) => Ok(jiff::SignedDuration::from_nanos(__p.nanoseconds)), __other => Err(format!("Expected duration value, got {:?}", __other)) }
            },
            SchemaType::Secret { .. } if self.mode == RustBridgeMode::GuestWasmRpc => quote! {
                <golem_rust::secrets::GuestSecretHandle as golem_rust::FromSchema>::from_value(&#val)
                    .map_err(|__error| __error.to_string())
            },
            SchemaType::QuotaToken { .. } if self.mode == RustBridgeMode::GuestWasmRpc => quote! {
                <golem_rust::quota::QuotaToken as golem_rust::FromSchema>::from_value(&#val)
                    .map_err(|__error| __error.to_string())
            },
            SchemaType::PermissionCard { spec, .. }
                if self.mode == RustBridgeMode::GuestWasmRpc =>
            {
                let card = permission_card_type(spec);
                quote! {
                    <#card as golem_rust::FromSchema>::from_value(&#val)
                        .map_err(|__error| __error.to_string())
                }
            }
            SchemaType::Ref { .. }
            | SchemaType::Record { .. }
            | SchemaType::Variant { .. }
            | SchemaType::Enum { .. }
            | SchemaType::Flags { .. }
            | SchemaType::Union { .. } => {
                bail!("Expected a generated type name for {typ:?} during decoding")
            }
            SchemaType::Secret { .. }
            | SchemaType::QuotaToken { .. }
            | SchemaType::PermissionCard { .. }
            | SchemaType::Future { .. } => {
                bail!("SchemaType variant has no Rust bridge decoding yet; type = {typ:?}")
            }
            SchemaType::Stream { inner, .. } if self.mode == RustBridgeMode::GuestWasmRpc => {
                let item = inner
                    .as_deref()
                    .ok_or_else(|| anyhow!("Cannot generate an untyped Rust AgentStream"))?;
                let item_decode =
                    self.emit_decode_expr(quote! { __stream_item }, item, false, next)?;
                quote! {
                    match #val {
                        crate::__golem_bridge_runtime::schema::SchemaValue::Stream(__stream) => {
                            Ok(golem_rust::agentic::AgentStream::from_schema_stream(
                                __stream, |__stream_item| #item_decode,
                            ))
                        }
                        __other => Err(format!("Expected stream value, got {:?}", __other)),
                    }
                }
            }
            SchemaType::Stream { inner, .. } if streaming => {
                let item = inner
                    .as_deref()
                    .ok_or_else(|| anyhow!("Cannot generate an untyped Rust AgentStream"))?;
                let item_json = serde_json::to_string(&item)?;
                let item_decode =
                    self.emit_decode_expr_mode(quote! { __stream_item }, item, false, next, true)?;
                quote! {
                    match #val {
                        crate::__golem_bridge_runtime::schema::SchemaValue::Stream(__stream) => {
                            __stream_context.register_output(
                                __stream,
                                serde_json::from_str::<crate::__golem_bridge_runtime::schema::SchemaType>(#item_json)
                                    .map_err(|__error| __error.to_string())?,
                                |__stream_item, __stream_context| #item_decode,
                            )
                        }
                        __other => Err(format!("Expected stream value, got {:?}", __other)),
                    }
                }
            }
            SchemaType::Stream { .. } => {
                bail!("stream values require the public streaming invocation codec")
            }
        };
        Ok(rendered)
    }

    // --- Type references ----------------------------------------------------

    /// The Rust type referencing `typ`. Named types resolve to their generated
    /// identifier; everything else is rendered inline. `box_recursive` boxes a
    /// recursive ref in a by-value position (inside a type definition).
    fn type_reference(
        &mut self,
        typ: &SchemaType,
        box_recursive: bool,
    ) -> anyhow::Result<TokenStream> {
        if let Some(RustTypeName(n)) = self.type_naming.type_name_for_type(typ).cloned() {
            let ident = Ident::new(&n, Span::call_site());
            if box_recursive && self.type_naming.is_recursive_ref(typ) {
                return Ok(quote! { Box<#ident> });
            }
            return Ok(quote! { #ident });
        }

        // Role-marked unstructured-text/binary variant → ergonomic wrapper type.
        let text_restrictions = {
            let graph = self.type_naming.graph();
            unstructured_text_restrictions(graph, typ)?.cloned()
        };
        if let Some(restrictions) = text_restrictions {
            return Ok(self.unstructured_text_type(&restrictions));
        }
        let binary_restrictions = {
            let graph = self.type_naming.graph();
            unstructured_binary_restrictions(graph, typ)?.cloned()
        };
        if let Some(restrictions) = binary_restrictions {
            return Ok(self.unstructured_binary_type(&restrictions));
        }

        match typ {
            SchemaType::Bool { .. } => Ok(quote! { bool }),
            SchemaType::S8 { .. } => Ok(quote! { i8 }),
            SchemaType::S16 { .. } => Ok(quote! { i16 }),
            SchemaType::S32 { .. } => Ok(quote! { i32 }),
            SchemaType::S64 { .. } => Ok(quote! { i64 }),
            SchemaType::U8 { .. } => Ok(quote! { u8 }),
            SchemaType::U16 { .. } => Ok(quote! { u16 }),
            SchemaType::U32 { .. } => Ok(quote! { u32 }),
            SchemaType::U64 { .. } => Ok(quote! { u64 }),
            SchemaType::F32 { .. } => Ok(quote! { f32 }),
            SchemaType::F64 { .. } => Ok(quote! { f64 }),
            SchemaType::Char { .. } => Ok(quote! { char }),
            SchemaType::String { .. } => Ok(quote! { String }),
            SchemaType::Json { .. } => Ok(self.json_type_tokens()),
            SchemaType::Option { inner, .. } => {
                let inner = self.type_reference(inner, box_recursive)?;
                Ok(quote! { Option<#inner> })
            }
            SchemaType::List { element, .. } => {
                let inner = self.type_reference(element, false)?;
                Ok(quote! { Vec<#inner> })
            }
            SchemaType::FixedList { element, .. } => {
                let inner = self.type_reference(element, false)?;
                Ok(quote! { Vec<#inner> })
            }
            // A `map` value is a list of key-value pairs. The Vec keeps the pairs as they
            // arrive, order included, works for every key kind (float keys too), and lets
            // the caller collect into whichever map type it wants.
            SchemaType::Map { key, value, .. } => {
                let k = self.type_reference(key, false)?;
                let v = self.type_reference(value, false)?;
                Ok(quote! { Vec<(#k, #v)> })
            }
            SchemaType::Tuple { elements, .. } => {
                let mut items = Vec::new();
                for item in elements {
                    items.push(self.type_reference(item, box_recursive)?);
                }
                if items.len() == 1 {
                    Ok(quote! { ( #(#items),* , ) })
                } else {
                    Ok(quote! { ( #(#items),* ) })
                }
            }
            SchemaType::Result { spec, .. } => {
                let ok = match spec.ok.as_deref() {
                    Some(t) => self.type_reference(t, box_recursive)?,
                    None => quote! { () },
                };
                let err = match spec.err.as_deref() {
                    Some(t) => self.type_reference(t, box_recursive)?,
                    None => quote! { () },
                };
                Ok(quote! { Result<#ok, #err> })
            }
            SchemaType::Text { .. } => Ok(quote! { crate::__golem_bridge_types::AgentText }),
            SchemaType::Binary { .. } => Ok(quote! { crate::__golem_bridge_types::AgentBinary }),
            SchemaType::Quantity { spec, .. } => Ok(self.quantity_type(spec)),
            // A `path` value is a path in the agent's file system, so a caller-side `PathBuf`
            // would invite local file-system calls on the wrong machine; a `String` also
            // cannot fail to encode.
            SchemaType::Path { .. } => Ok(quote! { String }),
            SchemaType::Url { .. } => Ok(quote! { url::Url }),
            SchemaType::Uuid { .. } => Ok(self.uuid_type_tokens()),
            SchemaType::Datetime { .. } => Ok(quote! { jiff::Timestamp }),
            SchemaType::Duration { .. } => Ok(quote! { jiff::SignedDuration }),
            SchemaType::Secret { .. } if self.mode == RustBridgeMode::GuestWasmRpc => {
                Ok(quote! { golem_rust::secrets::GuestSecretHandle })
            }
            SchemaType::QuotaToken { .. } if self.mode == RustBridgeMode::GuestWasmRpc => {
                Ok(quote! { golem_rust::quota::QuotaToken })
            }
            SchemaType::PermissionCard { spec, .. }
                if self.mode == RustBridgeMode::GuestWasmRpc =>
            {
                Ok(permission_card_type(spec))
            }
            SchemaType::Ref { .. }
            | SchemaType::Variant { .. }
            | SchemaType::Enum { .. }
            | SchemaType::Flags { .. }
            | SchemaType::Record { .. }
            | SchemaType::Union { .. } => Err(anyhow!("Missing type name for {typ:?}")),
            SchemaType::Secret { .. }
            | SchemaType::QuotaToken { .. }
            | SchemaType::PermissionCard { .. }
            | SchemaType::Future { .. } => Err(anyhow!(
                "Cannot emit Rust type reference for unsupported schema variant: {typ:?}"
            )),
            SchemaType::Stream {
                inner: Some(inner), ..
            } => {
                if self.mode == RustBridgeMode::GuestWasmRpc && !self.stream_items.contains(inner) {
                    self.stream_items.push((**inner).clone());
                }
                let item = self.type_reference(inner, false)?;
                if self.mode == RustBridgeMode::GuestWasmRpc {
                    Ok(quote! { golem_rust::agentic::AgentStream<#item> })
                } else {
                    Ok(quote! { golem_client::invocation_session::AgentStream<#item> })
                }
            }
            SchemaType::Stream { inner: None, .. } => {
                Err(anyhow!("Cannot generate an untyped Rust AgentStream"))
            }
        }
    }

    // --- Text / binary restriction enums ------------------------------------

    fn unstructured_text_type(&mut self, restrictions: &TextRestrictions) -> TokenStream {
        match &restrictions.languages {
            Some(langs) if !langs.is_empty() => {
                let enum_ty = self.get_languages_enum(langs);
                match self.mode {
                    RustBridgeMode::ExternalRest => {
                        quote! { crate::__golem_bridge_types::UnstructuredText<#enum_ty> }
                    }
                    RustBridgeMode::GuestWasmRpc => {
                        quote! { crate::__golem_bridge_runtime::agentic::UnstructuredText<#enum_ty> }
                    }
                }
            }
            _ => match self.mode {
                RustBridgeMode::ExternalRest => {
                    quote! { crate::__golem_bridge_types::UnstructuredText }
                }
                RustBridgeMode::GuestWasmRpc => {
                    quote! { crate::__golem_bridge_runtime::agentic::UnstructuredText }
                }
            },
        }
    }

    fn unstructured_binary_type(&mut self, restrictions: &BinaryRestrictions) -> TokenStream {
        match &restrictions.mime_types {
            Some(mimes) if !mimes.is_empty() => {
                let enum_ty = self.get_mimetypes_enum(mimes);
                match self.mode {
                    RustBridgeMode::ExternalRest => {
                        quote! { crate::__golem_bridge_types::UnstructuredBinary<#enum_ty> }
                    }
                    RustBridgeMode::GuestWasmRpc => {
                        quote! { crate::__golem_bridge_runtime::agentic::UnstructuredBinary<#enum_ty> }
                    }
                }
            }
            _ if self.mode == RustBridgeMode::GuestWasmRpc => {
                quote! { crate::__golem_bridge_runtime::agentic::UnstructuredBinary<String> }
            }
            _ => quote! { crate::__golem_bridge_types::UnstructuredBinary },
        }
    }

    fn get_languages_enum(&mut self, languages: &[String]) -> TokenStream {
        let languages = languages.to_vec();
        let name = if let Some((_, name)) = self
            .generated_language_enums
            .iter()
            .find(|(l, _)| *l == languages)
        {
            name.clone()
        } else {
            let name = format!("Languages{}", self.generated_language_enums.len());
            self.generated_language_enums
                .push((languages, name.clone()));
            name
        };
        let ident = Ident::new(&name, Span::call_site());
        quote! { crate::languages::#ident }
    }

    fn get_mimetypes_enum(&mut self, mime_types: &[String]) -> TokenStream {
        let mime_types = mime_types.to_vec();
        let name = if let Some((_, name)) = self
            .generated_mimetypes_enums
            .iter()
            .find(|(m, _)| *m == mime_types)
        {
            name.clone()
        } else {
            let name = format!("Mimetypes{}", self.generated_mimetypes_enums.len());
            self.generated_mimetypes_enums
                .push((mime_types, name.clone()));
            name
        };
        let ident = Ident::new(&name, Span::call_site());
        quote! { crate::mimetypes::#ident }
    }

    fn get_quantity_unit(&mut self, spec: &QuantitySpec) -> TokenStream {
        let key = (spec.base_unit.clone(), spec.allowed_suffixes.clone());
        let name = if let Some((_, name)) = self
            .generated_quantity_units
            .iter()
            .find(|(k, _)| *k == key)
        {
            name.clone()
        } else {
            let base = format!(
                "Unit{}",
                spec.base_unit
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                    .collect::<String>()
                    .to_upper_camel_case()
            );
            let mut name = base.clone();
            let mut index = 1;
            while self
                .generated_quantity_units
                .iter()
                .any(|(_, n)| *n == name)
            {
                name = format!("{base}{index}");
                index += 1;
            }
            self.generated_quantity_units.push((key, name.clone()));
            name
        };
        let ident = Ident::new(&name, Span::call_site());
        quote! { crate::units::#ident }
    }

    fn quantity_type(&mut self, spec: &QuantitySpec) -> TokenStream {
        let unit = self.get_quantity_unit(spec);
        match self.mode {
            RustBridgeMode::ExternalRest => {
                quote! { crate::__golem_bridge_types::Quantity<#unit> }
            }
            RustBridgeMode::GuestWasmRpc => quote! { golem_rust::Quantity<#unit> },
        }
    }

    /// Boolean expression telling whether `unit` (a `&str`) is one of the units
    /// the schema accepts, and the message for a unit it does not accept.
    fn quantity_unit_check(spec: &QuantitySpec, unit: TokenStream) -> (TokenStream, TokenStream) {
        let allowed = if spec.allowed_suffixes.is_empty() {
            vec![spec.base_unit.clone()]
        } else {
            spec.allowed_suffixes.clone()
        };
        let expected = allowed.join(", ");
        (
            quote! { [#(#allowed),*].contains(&#unit) },
            quote! { format!("Quantity unit '{}' is not allowed; expected one of: {}", #unit, #expected) },
        )
    }

    fn units_module(&self) -> TokenStream {
        if self.generated_quantity_units.is_empty() {
            return quote! {};
        }
        let crate_name = self.package_crate_name();
        let markers = self
            .generated_quantity_units
            .iter()
            .map(|((base, suffixes), name)| {
                let ident = Ident::new(name, Span::call_site());
                let doc = format!("The unit of quantities measured in `{base}`.");
                let unit_impl = match self.mode {
                    RustBridgeMode::ExternalRest => quote! {
                        impl crate::__golem_bridge_types::QuantityUnit for #ident {
                            fn base_unit() -> &'static str { #base }
                            fn allowed_suffixes() -> &'static [&'static str] { &[#(#suffixes),*] }
                        }
                    },
                    RustBridgeMode::GuestWasmRpc => {
                        let type_id = format!("{crate_name}.units.{name}");
                        quote! {
                            impl golem_rust::QuantityUnit for #ident {
                                fn type_id() -> golem_rust::schema::TypeId { golem_rust::schema::TypeId::new(#type_id) }
                                fn base_unit() -> &'static str { #base }
                                fn allowed_suffixes() -> &'static [&'static str] { &[#(#suffixes),*] }
                            }
                        }
                    }
                };
                quote! {
                    #[doc = #doc]
                    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
                    pub struct #ident;

                    #unit_impl
                }
            });
        quote! {
            pub mod units {
                #(#markers)*
            }
        }
    }

    fn languages_module(&self) -> TokenStream {
        if self.generated_language_enums.is_empty() {
            return quote! {};
        }
        let mut enums = Vec::new();
        for (codes, name) in &self.generated_language_enums {
            let ident = Ident::new(name, Span::call_site());
            let mut cases = Vec::new();
            let mut code_strings = Vec::new();
            let mut from_cases = Vec::new();
            let mut to_cases = Vec::new();
            for code in codes {
                let case_ident = Ident::new(
                    &to_rust_ident(code, false).to_upper_camel_case(),
                    Span::call_site(),
                );
                cases.push(quote! { #case_ident });
                code_strings.push(quote! { #code });
                from_cases.push(quote! { #code => Some(Self::#case_ident) });
                to_cases.push(quote! { Self::#case_ident => #code.to_string() });
            }
            let trait_path = match self.mode {
                RustBridgeMode::ExternalRest => {
                    quote! { crate::__golem_bridge_types::AllowedLanguages }
                }
                RustBridgeMode::GuestWasmRpc => {
                    quote! { crate::__golem_bridge_runtime::agentic::AllowedLanguages }
                }
            };
            let derive = self.derive_attribute(name, false, false);
            enums.push(quote! {
                #derive
                pub enum #ident {
                    #(#cases),*
                }

                impl #trait_path for #ident {
                    fn all() -> &'static [&'static str] {
                        &[#(#code_strings),*]
                    }

                    fn from_language_code(code: &str) -> Option<Self> {
                        match code {
                            #(#from_cases,)*
                            _ => None,
                        }
                    }

                    fn to_language_code(&self) -> String {
                        match self {
                            #(#to_cases),*
                        }
                    }
                }
            });
        }
        quote! {
            pub mod languages {
                #(#enums)*
            }
        }
    }

    fn mimetypes_module(&self) -> TokenStream {
        if self.generated_mimetypes_enums.is_empty() {
            return quote! {};
        }
        let mut enums = Vec::new();
        for (mimes, name) in &self.generated_mimetypes_enums {
            let ident = Ident::new(name, Span::call_site());
            let mime_type_arg = Ident::new("mime_type", Span::call_site());
            let from_method = self.mime_type_from_method(&mime_type_arg);
            let to_method = self.mime_type_to_method();
            let mut cases = Vec::new();
            let mut code_strings = Vec::new();
            let mut from_cases = Vec::new();
            let mut to_cases = Vec::new();
            for mime in mimes {
                let case_ident = Ident::new(
                    &to_rust_ident(mime, false).to_upper_camel_case(),
                    Span::call_site(),
                );
                cases.push(quote! { #case_ident });
                code_strings.push(quote! { #mime });
                from_cases.push(quote! { #mime => Some(Self::#case_ident) });
                to_cases.push(quote! { Self::#case_ident => #mime.to_string() });
            }
            let trait_path = match self.mode {
                RustBridgeMode::ExternalRest => {
                    quote! { crate::__golem_bridge_types::AllowedMimeTypes }
                }
                RustBridgeMode::GuestWasmRpc => {
                    quote! { crate::__golem_bridge_runtime::agentic::AllowedMimeTypes }
                }
            };
            let derive = self.derive_attribute(name, false, false);
            enums.push(quote! {
                #derive
                pub enum #ident {
                    #(#cases),*
                }

                impl #trait_path for #ident {
                    fn all() -> &'static [&'static str] {
                        &[#(#code_strings),*]
                    }

                    #from_method {
                        match #mime_type_arg {
                            #(#from_cases,)*
                            _ => None,
                        }
                    }

                    #to_method {
                        match self {
                            #(#to_cases),*
                        }
                    }
                }
            });
        }
        quote! {
            pub mod mimetypes {
                #(#enums)*
            }
        }
    }

    fn mime_type_from_method(&self, arg: &Ident) -> TokenStream {
        match self.mode {
            RustBridgeMode::ExternalRest => {
                quote! { fn from_mime_type(#arg: &str) -> Option<Self> }
            }
            RustBridgeMode::GuestWasmRpc => quote! { fn from_string(#arg: &str) -> Option<Self> },
        }
    }

    fn mime_type_to_method(&self) -> TokenStream {
        match self.mode {
            RustBridgeMode::ExternalRest => quote! { fn to_mime_type(&self) -> String },
            RustBridgeMode::GuestWasmRpc => quote! { fn to_string(&self) -> String },
        }
    }

    // --- Identifier helpers -------------------------------------------------

    fn to_rust_ident(&self, name: &str) -> String {
        to_rust_ident(name, self.same_language)
    }

    fn to_rust_case_name(&self, name: &str) -> String {
        if self.same_language && is_valid_rust_ident(name) {
            to_rust_ident(name, true)
        } else {
            to_rust_ident(name, false).to_upper_camel_case()
        }
    }

    fn package_crate_name(&self) -> String {
        Self::package_crate_name_for_mode(&self.agent_type.type_name, self.mode)
    }

    fn package_crate_name_for_mode(
        agent_type_name: &golem_common::model::agent::AgentTypeName,
        mode: RustBridgeMode,
    ) -> String {
        match mode {
            RustBridgeMode::ExternalRest => {
                bridge_client_directory_name(agent_type_name, BridgeMode::External)
            }
            RustBridgeMode::GuestWasmRpc => {
                bridge_client_directory_name(agent_type_name, BridgeMode::Guest)
            }
        }
    }

    fn guest_client_struct_name_string(agent_type_name: &str) -> String {
        if agent_type_name == "__golem_bridge_runtime" {
            "__GolemBridgeRuntimeClient".to_string()
        } else {
            agent_type_name.to_string()
        }
    }

    fn root_type_name_conflicts(&self, name: &str) -> bool {
        self.agent_type.type_name.0 == name
            || self
                .type_naming
                .types()
                .any(|(_, type_name)| type_name.0 == name)
    }
}

// TODO: use published version when available
enum GolemDependencySource {
    Path(std::path::PathBuf),
    GitMain,
}

impl GolemDependencySource {
    fn dep_item(&self, crate_path: &str, features: &[&str]) -> anyhow::Result<Item> {
        match self {
            GolemDependencySource::Path(repo_root) => {
                let dependency_path = repo_root.join(crate_path);
                Ok(path_dep(fs::path_to_str(&dependency_path)?, features))
            }
            GolemDependencySource::GitMain => Ok(git_dep(
                "https://github.com/golemcloud/golem",
                "main",
                features,
            )),
        }
    }
}

/// The `golem_rust::permissions` card type of a permission-card parameter or
/// result: a template card for `polymorphic: true`, a concrete card otherwise.
fn permission_card_type(spec: &PermissionCardSpec) -> TokenStream {
    if spec.polymorphic {
        quote! { golem_rust::permissions::PolymorphicPermissionCard }
    } else {
        quote! { golem_rust::permissions::PermissionCard }
    }
}

fn add_features(entry: &mut InlineTable, features: &[&str]) {
    if !features.is_empty() {
        let mut feature_items = Array::default();
        for feature in features {
            feature_items.push(*feature);
        }
        entry.insert("default-features", Value::from(false));
        entry.insert("features", Value::Array(feature_items));
    }
}

fn dep(version: &str, features: &[&str]) -> Item {
    if features.is_empty() {
        return value(version);
    }

    let mut entry = InlineTable::new();
    entry.insert("version", Value::from(version));
    add_features(&mut entry, features);
    Item::Value(Value::InlineTable(entry))
}

fn optional_dep(version: &str, features: &[&str]) -> Item {
    let mut entry = InlineTable::new();
    entry.insert("version", Value::from(version));
    entry.insert("optional", Value::from(true));
    add_features(&mut entry, features);
    Item::Value(Value::InlineTable(entry))
}

fn optional(mut item: Item) -> anyhow::Result<Item> {
    match item.as_value_mut() {
        Some(Value::InlineTable(entry)) => {
            entry.insert("optional", Value::from(true));
            Ok(item)
        }
        _ => bail!("generated dependency must be an inline table"),
    }
}

fn string_array(items: &[&str]) -> Item {
    let mut values = Array::default();
    for item in items {
        values.push(*item);
    }
    Item::Value(Value::Array(values))
}

fn git_dep(url: &str, branch: &str, features: &[&str]) -> Item {
    let mut entry = InlineTable::new();
    entry.insert("git", Value::from(url));
    entry.insert("branch", Value::from(branch));
    add_features(&mut entry, features);
    Item::Value(Value::InlineTable(entry))
}

fn path_dep(path: &str, features: &[&str]) -> Item {
    let mut entry = InlineTable::new();
    entry.insert("path", Value::from(path));
    add_features(&mut entry, features);
    Item::Value(Value::InlineTable(entry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::agent::{AgentMode, AgentTypeName, Snapshotting};
    use golem_common::schema::{
        AgentConstructorSchema, AgentMethodSchema, InputSchema, NamedField, OutputSchema,
        SchemaGraph, SchemaType,
    };
    use golem_schema::Empty;
    use test_r::test;

    #[test]
    fn package_crate_name_is_mode_separated() {
        let agent_type_name = AgentTypeName("AlphaAgent".to_string());

        assert_eq!(
            RustBridgeGenerator::package_crate_name_for_mode(
                &agent_type_name,
                RustBridgeMode::ExternalRest
            ),
            "alpha-agent-client"
        );
        assert_eq!(
            RustBridgeGenerator::package_crate_name_for_mode(
                &agent_type_name,
                RustBridgeMode::GuestWasmRpc
            ),
            "alpha-agent-guest-client"
        );
    }

    #[test]
    fn external_generation_preserves_rest_cargo_dependencies_and_api_shape() {
        let dir = tempfile::TempDir::new().unwrap();
        let target_path =
            Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-client")).unwrap();
        let mut agent_type = minimal_agent_type("AlphaAgent");
        agent_type.mode = AgentMode::Durable;
        agent_type.config.push(AgentConfigDeclarationSchema {
            source: AgentConfigSource::Local,
            default_value: None,
            path: vec!["settings".to_string()],
            value_type: SchemaType::option(SchemaType::string()),
        });
        let mut generator = RustBridgeGenerator::new(agent_type, &target_path, true).unwrap();

        generator.generate().unwrap();

        let cargo_toml = std::fs::read_to_string(target_path.join("Cargo.toml")).unwrap();
        assert!(cargo_toml.contains("name = \"alpha-agent-client\""));
        for dependency in [
            "jiff",
            "golem-client",
            "golem-common",
            "reqwest",
            "reqwest-middleware",
            "serde_json",
            "url",
            "uuid",
        ] {
            assert!(
                cargo_toml.contains(&format!("{dependency} = ")),
                "missing external REST dependency {dependency}:\n{cargo_toml}"
            );
        }
        assert!(cargo_toml.contains("[features]"));
        assert!(cargo_toml.contains("default = [\"client\"]"));
        assert!(
            cargo_toml
                .contains("serde = [\"dep:serde\", \"jiff/serde\", \"url/serde\", \"uuid/serde\"]")
        );
        assert!(cargo_toml.contains("uuid = \"1.18.1\""));
        assert!(cargo_toml.contains("\"uuid/v4\""));
        assert!(cargo_toml.contains("optional = true"));
        assert!(!cargo_toml.contains("golem-rust"));

        let lib_rs = std::fs::read_to_string(target_path.join("src/lib.rs")).unwrap();
        for rest_shape in [
            "pub fn upsert(",
            "pub async fn create(",
            "pub async fn get_by_id(",
            "pub async fn agent_id(",
            "pub fn configure(",
            "server: golem_client::bridge::GolemServer",
            "pub mod __golem_bridge_runtime",
            "pub use golem_client::bridge::GolemServer",
            "pub enum ClientError",
            "pub struct CreateOptions",
            "pub use golem_common::schema::*",
            "pub use golem_common::agentic::*",
            "golem_client::bridge::environment_id(",
            "golem_client::api::AgentClient::create_agent",
            "golem_client::api::AgentClient::upsert_agent",
            "golem_client::api::AgentClient::invoke_agent",
            "reqwest_middleware::ClientWithMiddleware",
        ] {
            assert!(
                lib_rs.contains(rest_shape),
                "missing external REST API shape {rest_shape}:\n{lib_rs}"
            );
        }
        assert!(
            lib_rs.contains("golem_common::schema::render::to_json_value"),
            "external config must use the application-JSON renderer:\n{lib_rs}"
        );
        assert!(!lib_rs.contains("golem_rust"));
    }

    #[test]
    fn terminology_synonyms_actor_identity_avoids_user_methods() {
        let mut agent_type = minimal_agent_type("AlphaAgent");
        agent_type.mode = AgentMode::Durable;
        agent_type.methods.push(AgentMethodSchema {
            name: "actor_id".to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(vec![]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        });
        for external in [true, false] {
            let mut generator = if external {
                RustBridgeGenerator::new(agent_type.clone(), Utf8Path::new("."), true).unwrap()
            } else {
                RustBridgeGenerator::new_guest_with_extra_reserved_names(
                    agent_type.clone(),
                    Utf8Path::new("."),
                    true,
                    std::iter::empty::<String>(),
                )
                .unwrap()
            };
            let rendered = prettyplease::unparse(
                &syn::parse2(generator.generate_lib_rs_tokens().unwrap()).unwrap(),
            );
            assert!(rendered.contains("pub async fn actor_id("), "{rendered}");
            assert!(rendered.contains("pub async fn actor_id1("), "{rendered}");
            assert!(rendered.contains("self.agent_id().await"), "{rendered}");
            assert!(rendered.contains("pub async fn agent_id("), "{rendered}");
        }
    }

    #[test]
    fn external_streaming_method_uses_shared_session_runtime_recursively() {
        let mut agent_type = minimal_agent_type("AlphaAgent");
        agent_type.methods.push(AgentMethodSchema {
            name: "exchange".to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(vec![NamedField::user_supplied(
                "sources",
                SchemaType::list(SchemaType::stream(Some(SchemaType::u8()))),
            )]),
            output_schema: OutputSchema::Single(Box::new(SchemaType::result(
                golem_common::schema::ResultSpec {
                    ok: Some(Box::new(SchemaType::option(SchemaType::stream(Some(
                        SchemaType::binary(BinaryRestrictions::default()),
                    ))))),
                    err: Some(Box::new(SchemaType::string())),
                },
            ))),
            http_endpoint: vec![],
            read_only: None,
        });
        agent_type.methods.push(AgentMethodSchema {
            name: "status".to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(vec![]),
            output_schema: OutputSchema::Single(Box::new(SchemaType::string())),
            http_endpoint: vec![],
            read_only: None,
        });
        let mut generator = RustBridgeGenerator::new(agent_type, Utf8Path::new("."), true).unwrap();

        let rendered = prettyplease::unparse(
            &syn::parse2(generator.generate_lib_rs_tokens().unwrap()).unwrap(),
        );

        assert!(rendered.contains("AgentStream<u8>"));
        assert!(rendered.contains("crate::__golem_bridge_types::AgentBinary"));
        assert!(rendered.contains("invoke_generated("));
        assert!(rendered.contains("register_input("));
        assert!(rendered.contains("register_output("));
        assert!(rendered.contains("PublicAgentTarget::Key"));
        assert!(!rendered.contains("Streaming calls name their agent"));
        assert!(!rendered.contains("pub async fn trigger_exchange("));
        assert!(!rendered.contains("pub async fn schedule_exchange("));
        assert!(rendered.contains("pub async fn trigger_status("));
        assert!(rendered.contains("pub async fn schedule_status("));
    }

    #[test]
    fn guest_runtime_prelude_uses_golem_rust_paths() {
        let rendered = RustRuntimeConfig::new(RustBridgeMode::GuestWasmRpc)
            .generated_prelude()
            .to_string();

        assert!(rendered.contains("pub enum ClientError"));
        assert!(rendered.contains("pub use golem_rust :: SchemaValue"));
        assert!(rendered.contains("pub use golem_rust :: schema"));
        assert!(rendered.contains("pub use golem_rust :: agentic :: *"));
        assert!(!rendered.contains("golem_common"));
        assert!(!rendered.contains("golem_client"));
    }

    #[test]
    fn guest_generation_keeps_get_agent_method_name_when_constructor_collides() {
        let dir = tempfile::TempDir::new().unwrap();
        let target_path =
            Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
        let mut agent_type = minimal_agent_type("AlphaAgent");
        agent_type.mode = AgentMode::Durable;
        agent_type.methods.push(AgentMethodSchema {
            name: "get".to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(vec![]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        });
        let mut generator = RustBridgeGenerator::new_with_mode(
            agent_type,
            &target_path,
            true,
            RustBridgeMode::GuestWasmRpc,
        )
        .unwrap();

        generator.generate().unwrap();

        let lib_rs = std::fs::read_to_string(target_path.join("src/lib.rs")).unwrap();
        assert!(
            lib_rs.contains("pub async fn get(&self")
                || lib_rs.contains("pub async fn get(\n        &self"),
            "macro-compatible guest bridge should keep the user method named get public as get; generated source:\n{lib_rs}"
        );
    }

    #[test]
    fn ephemeral_guest_generation_does_not_reserve_absent_create_helper() {
        let dir = tempfile::TempDir::new().unwrap();
        let target_path =
            Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
        let mut agent_type = minimal_agent_type("AlphaAgent");
        agent_type.config.push(AgentConfigDeclarationSchema {
            source: AgentConfigSource::Local,
            default_value: None,
            path: vec!["foo".to_string()],
            value_type: SchemaType::string(),
        });
        agent_type.methods.push(AgentMethodSchema {
            name: "create".to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(vec![]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        });
        let mut generator = RustBridgeGenerator::new_with_mode(
            agent_type,
            &target_path,
            true,
            RustBridgeMode::GuestWasmRpc,
        )
        .unwrap();

        generator.generate().unwrap();

        let lib_rs = std::fs::read_to_string(target_path.join("src/lib.rs")).unwrap();
        assert!(
            lib_rs.contains("pub async fn create(\n        &self"),
            "ephemeral agents do not generate a create constructor, so the user method should keep that public name; generated source:\n{lib_rs}"
        );
    }

    #[test]
    fn guest_generation_schedule_name_matches_macro_collision_order() {
        let dir = tempfile::TempDir::new().unwrap();
        let target_path =
            Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
        let mut agent_type = minimal_agent_type("AlphaAgent");
        for method_name in ["run", "schedule_run"] {
            agent_type.methods.push(AgentMethodSchema {
                name: method_name.to_string(),
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::parameters(vec![]),
                output_schema: OutputSchema::Unit,
                http_endpoint: vec![],
                read_only: None,
            });
        }
        let mut generator = RustBridgeGenerator::new_with_mode(
            agent_type,
            &target_path,
            true,
            RustBridgeMode::GuestWasmRpc,
        )
        .unwrap();

        generator.generate().unwrap();

        let lib_rs = std::fs::read_to_string(target_path.join("src/lib.rs")).unwrap();
        let method_start = lib_rs
            .find("pub async fn schedule_run1(")
            .expect("generated guest client should expose the deconflicted schedule_run1");
        let body_start = method_start
            + lib_rs[method_start..]
                .find('{')
                .expect("generated method should have a body");
        let mut depth = 0usize;
        let mut method_end = None;
        for (offset, ch) in lib_rs[body_start..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        method_end = Some(body_start + offset + ch.len_utf8());
                        break;
                    }
                }
                _ => {}
            }
        }
        let method_src = &lib_rs[method_start..method_end.expect("method body should close")];

        assert!(
            method_src.contains("golem_rust::Invocation<()>"),
            "schedule_run1 should return the handle of the scheduled invocation:\n{method_src}"
        );
        assert!(
            method_src.contains(".schedule(golem_bridge_scheduled_time"),
            "schedule_run1 should call the scheduler:\n{method_src}"
        );
        assert!(
            method_src.contains("\"run\""),
            "schedule_run1 should target the run method to match macro client name allocation:\n{method_src}"
        );
        assert!(
            method_src.contains("MalformedRemoteOutput")
                && method_src.contains("returned a value instead of unit"),
            "the unit handle decoder of schedule_run1 should reject a value:\n{method_src}"
        );
        assert!(
            !lib_rs.contains("schedule_cancelable"),
            "generated guest client must not expose cancelable schedule wrappers:\n{lib_rs}"
        );
    }

    fn minimal_agent_type(type_name: &str) -> AgentTypeSchema {
        AgentTypeSchema {
            kind: golem_common::schema::agent::AgentTypeKind::Regular,
            type_name: AgentTypeName(type_name.to_string()),
            description: String::new(),
            source_language: String::new(),
            schema: SchemaGraph::empty(),
            constructor: AgentConstructorSchema {
                name: None,
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::parameters(vec![]),
            },
            methods: vec![],
            dependencies: vec![],
            mode: AgentMode::Ephemeral,
            serial: true,
            http_mount: None,
            snapshotting: Snapshotting::Disabled(Empty {}),
            config: vec![],
            a2a: None,
        }
    }
}

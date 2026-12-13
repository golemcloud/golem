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

mod javascript;
mod schema_graph;
pub mod tool;
#[allow(dead_code)]
pub(crate) mod ts_writer;
mod type_name;

pub use type_name::TypeScriptTypeName;

use crate::bridge_gen::parameter_naming::ParameterNaming;
use crate::bridge_gen::type_naming::{TypeNaming, user_supplied_fields};
use crate::bridge_gen::typescript::javascript::escape_js_ident;
use crate::bridge_gen::typescript::ts_writer::{
    FunctionWriter, TsAnonymousFunctionWriter, TsFunctionWriter, TsWriter, indent,
};
use crate::bridge_gen::{
    BridgeGenerator, BridgeMode, bridge_client_directory_name, projected_input_schema_graph,
    projected_schema_graph, validate_host_managed_agent_bridge_policy,
};
use crate::fs;
use crate::sdk_overrides::{sdk_overrides, workspace_root};
use anyhow::anyhow;
use camino::{Utf8Path, Utf8PathBuf};
use golem_common::model::agent::{AgentConfigSource, AgentMode};
use golem_common::schema::agent::{
    AgentConfigDeclarationSchema, AgentMethodSchema, AgentTypeSchema, InputSchema, OutputSchema,
    contains_stream_in_graph,
};
use golem_common::schema::graph::{SchemaGraph, reachable_defs};
use golem_common::schema::multimodal::multimodal_variant_cases;
use golem_common::schema::schema_type::{
    BinaryRestrictions, QuantitySpec, SchemaType, TextRestrictions, UnionSpec, VariantCaseType,
};
use golem_common::schema::unstructured::{
    unstructured_binary_restrictions, unstructured_text_restrictions,
};
use heck::{ToLowerCamelCase, ToUpperCamelCase};
use indoc::formatdoc;
use serde_json::json;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

/// User-supplied input shape for a constructor or method, derived from an
/// [`InputSchema`]. Multimodal input (a single user field whose schema is the
/// structural `list<variant<… Role::Multimodal>>`) is detected up front so the
/// generators can keep the ergonomic single-array surface.
pub(crate) enum TsInput {
    /// Ordinary positional parameters: `(param_name, schema)` in order.
    Params(Vec<(String, SchemaType)>),
    /// Multimodal input: `(case_name, payload_schema)` per modality.
    Multimodal(Vec<(String, SchemaType)>),
}

/// Output shape for a method, derived from an [`OutputSchema`].
#[allow(clippy::large_enum_variant)]
pub(crate) enum TsOutput {
    /// No return value.
    Unit,
    /// A single returned value of the given schema.
    Single(SchemaType),
    /// Multimodal output: `(case_name, payload_schema)` per modality.
    Multimodal(Vec<(String, SchemaType)>),
}

struct ExternalConstructorNames {
    config_parameters: Vec<String>,
    config_values: Vec<String>,
    parameters: String,
    public_parameters: String,
    phantom_id: String,
    agent_config: String,
    public_config: String,
    config: String,
    create_response: String,
}

const TS_BRIDGE_PACKAGE_NAME: &str = "@golemcloud/golem-ts-bridge";
const TS_SDK_PACKAGE_NAME: &str = "@golemcloud/golem-ts-sdk";
pub(crate) const MULTIMODAL_INPUT_NAME: &str = "multimodalInput";
/// Guest-mode shape of a bare `text` value; the same shape as the external
/// runtime's `AgentText`.
const GUEST_TEXT_TYPE: &str = "{ text: string; language?: string }";
/// Guest-mode shape of a bare `binary` value; the same shape as the external
/// runtime's `AgentBinary`.
const GUEST_BINARY_TYPE: &str = "{ bytes: Uint8Array; mimeType?: string }";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeScriptBridgeMode {
    ExternalRest,
    GuestWasmRpc,
}

impl TypeScriptBridgeMode {
    fn bridge_mode(self) -> BridgeMode {
        match self {
            TypeScriptBridgeMode::ExternalRest => BridgeMode::External,
            TypeScriptBridgeMode::GuestWasmRpc => BridgeMode::Guest,
        }
    }
}

/// The result type a guest bridge exposes for a `result<ok, err>` schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GuestResultRepr {
    /// The TS SDK `Result<T, E>` (`{ tag: 'ok' | 'err', val }`), re-exported as `base.Result`.
    Sdk,
    /// Effect's `Result.Result<T, E>`. The `Result` module of `effect` is imported under the
    /// given alias, which does not collide with the generated names.
    Effect(String),
}

pub struct TypeScriptBridgeGenerator {
    pub(crate) target_path: Utf8PathBuf,
    pub(crate) type_naming: TypeNaming<TypeScriptTypeName>,
    pub(crate) agent_type: AgentTypeSchema,
    testing: bool,
    same_language: bool,
    mode: TypeScriptBridgeMode,
    pub(crate) schema_graphs: RefCell<schema_graph::SchemaGraphRegistry>,
    streaming_type_names: HashMap<String, String>,
    guest_result_repr: GuestResultRepr,
}

impl BridgeGenerator for TypeScriptBridgeGenerator {
    fn new(
        agent_type: AgentTypeSchema,
        target_path: &Utf8Path,
        testing: bool,
    ) -> anyhow::Result<Self> {
        TypeScriptBridgeGenerator::new(agent_type, target_path, testing)
    }

    fn generate(&mut self) -> anyhow::Result<()> {
        let library_name = self.library_name();

        let ts_path = self.target_path.join(format!("{library_name}.ts"));
        let package_json_path = self.target_path.join("package.json");
        let tsconfig_json_path = self.target_path.join("tsconfig.json");
        let test_path = self.target_path.join("test.ts");

        if !self.target_path.exists() {
            std::fs::create_dir_all(&self.target_path)?;
        }
        self.generate_ts(&ts_path)?;
        self.generate_package_json(&package_json_path)?;
        self.generate_tsconfig_json(&tsconfig_json_path)?;
        if self.testing && self.mode == TypeScriptBridgeMode::ExternalRest {
            self.generate_test(&test_path)?;
        }

        Ok(())
    }
}

impl TypeScriptBridgeGenerator {
    pub fn new(
        agent_type: AgentTypeSchema,
        target_path: &Utf8Path,
        testing: bool,
    ) -> anyhow::Result<Self> {
        Self::new_with_mode(
            agent_type,
            target_path,
            testing,
            TypeScriptBridgeMode::ExternalRest,
        )
    }

    pub fn new_with_mode(
        agent_type: AgentTypeSchema,
        target_path: &Utf8Path,
        testing: bool,
        mode: TypeScriptBridgeMode,
    ) -> anyhow::Result<Self> {
        Self::new_with_mode_and_reserved(agent_type, target_path, testing, mode, Vec::new())
    }

    pub(crate) fn new_guest_with_extra_reserved_names(
        agent_type: AgentTypeSchema,
        target_path: &Utf8Path,
        testing: bool,
        reserved: Vec<String>,
    ) -> anyhow::Result<Self> {
        Self::new_with_mode_and_reserved(
            agent_type,
            target_path,
            testing,
            TypeScriptBridgeMode::GuestWasmRpc,
            reserved,
        )
    }

    pub(crate) fn new_with_mode_and_reserved(
        agent_type: AgentTypeSchema,
        target_path: &Utf8Path,
        testing: bool,
        mode: TypeScriptBridgeMode,
        mut reserved: Vec<String>,
    ) -> anyhow::Result<Self> {
        validate_host_managed_agent_bridge_policy(&agent_type, mode.bridge_mode())?;
        let same_language = agent_type
            .source_language
            .eq_ignore_ascii_case("typescript")
            || agent_type.source_language.eq_ignore_ascii_case("ts");
        reserved.push(agent_type.type_name.0.clone());
        let schema_graph_registry_name = {
            let mut naming = ParameterNaming::new();
            naming.reserve_many(reserved.iter().cloned());
            naming.fresh("__golemSchemaGraphs")
        };
        reserved.push(schema_graph_registry_name.clone());
        let type_naming = TypeNaming::new_with_reserved_names(
            &agent_type,
            same_language,
            reserved.into_iter().map(TypeScriptTypeName::from),
        )?;
        let mut used_names = type_naming
            .types()
            .map(|(_, name)| name.to_string())
            .collect::<HashSet<_>>();
        used_names.insert(agent_type.type_name.0.clone());
        let mut streaming_type_names = HashMap::new();
        for (_, name) in type_naming.types() {
            let original = name.to_string();
            let base = format!("{original}Streaming");
            let mut candidate = base.clone();
            let mut suffix = 2;
            while !used_names.insert(candidate.clone()) {
                candidate = format!("{base}{suffix}");
                suffix += 1;
            }
            streaming_type_names.insert(original, candidate);
        }
        Ok(Self {
            target_path: target_path.to_path_buf(),
            type_naming,
            agent_type,
            testing,
            same_language,
            mode,
            schema_graphs: RefCell::new(schema_graph::SchemaGraphRegistry::new(
                schema_graph_registry_name,
            )),
            streaming_type_names,
            guest_result_repr: GuestResultRepr::Sdk,
        })
    }

    pub(crate) fn set_guest_result_repr(&mut self, repr: GuestResultRepr) {
        self.guest_result_repr = repr;
    }

    /// The TS type of a `result<ok, err>` value in this bridge.
    fn result_type(&self, ok_type: &str, err_type: &str) -> String {
        match (self.mode, &self.guest_result_repr) {
            (TypeScriptBridgeMode::GuestWasmRpc, GuestResultRepr::Sdk) => {
                format!("base.Result<{ok_type}, {err_type}>")
            }
            (TypeScriptBridgeMode::GuestWasmRpc, GuestResultRepr::Effect(alias)) => {
                format!("{alias}.Result<{ok_type}, {err_type}>")
            }
            (TypeScriptBridgeMode::ExternalRest, _) => {
                format!("base.JsonResult<{ok_type}, {err_type}>")
            }
        }
    }

    /// Resolve the user-supplied input shape of an [`InputSchema`].
    /// Auto-injected fields are omitted; a single field whose schema is the
    /// structural multimodal form is surfaced as [`TsInput::Multimodal`].
    pub(crate) fn ts_input(&self, input: &InputSchema) -> anyhow::Result<TsInput> {
        let fields = user_supplied_fields(input);
        if let [field] = fields.as_slice()
            && let Some(cases) = multimodal_variant_cases(self.type_naming.graph(), &field.schema)?
        {
            return Ok(TsInput::Multimodal(self.multimodal_cases(cases)?));
        }
        let mut naming = ParameterNaming::new();
        naming.reserve("base");
        if let GuestResultRepr::Effect(alias) = &self.guest_result_repr {
            naming.reserve_many(["Effect", alias.as_str()]);
        }
        naming.reserve(self.agent_type.type_name.0.clone());
        for (_, type_name) in self.type_naming.types() {
            naming.reserve(format!("encode{type_name}"));
            naming.reserve(format!("decode{type_name}"));
        }
        if self.mode == TypeScriptBridgeMode::ExternalRest {
            naming.reserve("uuidv4");
            naming.reserve(self.global_config_var_name());
        }
        if self.testing {
            naming.reserve_many(["readStdin", "__json", "__result"]);
        }
        Ok(TsInput::Params(
            fields
                .iter()
                .map(|f| (naming.fresh(self.to_js_ident(&f.name)), f.schema.clone()))
                .collect(),
        ))
    }

    /// Resolve the output shape of an [`OutputSchema`]. A `Single` whose
    /// schema is the structural multimodal form is surfaced as
    /// [`TsOutput::Multimodal`].
    pub(crate) fn ts_output(&self, output: &OutputSchema) -> anyhow::Result<TsOutput> {
        match output {
            OutputSchema::Unit => Ok(TsOutput::Unit),
            OutputSchema::Single(ty) => {
                if let Some(cases) = multimodal_variant_cases(self.type_naming.graph(), ty)? {
                    return Ok(TsOutput::Multimodal(self.multimodal_cases(cases)?));
                }
                Ok(TsOutput::Single((**ty).clone()))
            }
        }
    }

    /// Whether the generated client surface for `input` is empty, i.e. there
    /// are no user-supplied parameters (auto-injected fields don't count).
    fn input_is_unit(&self, input: &InputSchema) -> bool {
        user_supplied_fields(input).is_empty()
    }

    /// Convert the variant cases of a multimodal `list<variant<…>>` into
    /// `(case_name, payload_schema)` pairs. Each modality carries a payload.
    fn multimodal_cases(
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

    /// Resolve all [`SchemaType::Ref`] indirections against [`TypeNaming::graph`].
    /// For inline schema types this returns the input unchanged.
    fn resolve_ref<'a>(&'a self, typ: &'a SchemaType) -> &'a SchemaType {
        self.type_naming
            .graph()
            .resolve_ref(typ)
            .expect("bridge schemas contain only resolvable references")
    }

    pub(crate) fn bridge_package_dep(testing: bool) -> anyhow::Result<String> {
        if testing {
            return Ok(fs::path_to_str(
                &workspace_root()?.join("sdks/ts/packages/golem-ts-bridge"),
            )?
            .to_string());
        }

        sdk_overrides()?.ts_package_dep("golem-ts-bridge")
    }

    pub(crate) fn sdk_package_dep(testing: bool) -> anyhow::Result<String> {
        if testing {
            return Ok(
                fs::path_to_str(&workspace_root()?.join("sdks/ts/packages/golem-ts-sdk"))?
                    .to_string(),
            );
        }
        sdk_overrides()?.ts_package_dep("golem-ts-sdk")
    }

    /// Generates the client library's package.json
    fn generate_package_json(&self, path: &Utf8Path) -> anyhow::Result<()> {
        let scripts = if self.testing {
            json!(
              {
                "build": "tsc",
                "test": "npx tsx test.ts"
            })
        } else {
            json!({
                "build": "tsc",
            })
        };
        let dependencies = match self.mode {
            TypeScriptBridgeMode::ExternalRest => json!({
                "uuid": "^13",
                (TS_BRIDGE_PACKAGE_NAME): Self::bridge_package_dep(self.testing)?,
            }),
            TypeScriptBridgeMode::GuestWasmRpc => json!({
                (TS_SDK_PACKAGE_NAME): Self::sdk_package_dep(self.testing)?,
            }),
        };
        let package_json = json! {
            {
                "name": self.library_name(),
                "version": "0.0.1",
                "description": "Generated by golem-cli",
                "type": "module",
                "main": format!("{}.js", self.library_name()),
                "types": format!("{}.d.ts", self.library_name()),
                "scripts": scripts,
                "dependencies": dependencies,
                "devDependencies": {
                    "typescript": "^5.9",
                    "tsx": "^4.7",
                    "@types/node": "^25",
                },
                "pnpm": {
                    "onlyBuiltDependencies": ["esbuild"],
                }
            }
        };
        std::fs::write(path, serde_json::to_string_pretty(&package_json)?)
            .map_err(|e| anyhow!("Failed to write package.json file: {e}"))?;
        Ok(())
    }

    /// Generates the client library's tsconfig.json
    fn generate_tsconfig_json(&self, path: &Utf8Path) -> anyhow::Result<()> {
        let mut include = vec![format!("{}.ts", self.library_name())];
        if self.testing {
            include.push("test.ts".to_string());
        }

        let tsconfig_json = json! {
            {
                "compilerOptions": {
                    "target": "es2020",
                    "module": "esnext",
                    "moduleResolution": "node",
                    "strict": true,
                    "esModuleInterop": true,
                    "skipLibCheck": true,
                    "forceConsistentCasingInFileNames": true,
                    "declaration": true,
                },
                "include": include
            }
        };
        std::fs::write(path, serde_json::to_string_pretty(&tsconfig_json)?)
            .map_err(|e| anyhow!("Failed to write tsconfig.json file: {e}"))?;
        Ok(())
    }

    /// Generates the test.ts module. This module exposes encoding/decoding functions via
    /// stdin/out to be used from tests only. The test module is not usable by itself and
    /// should never be part of the generated NPM package outside of Golem's internal tests.
    fn generate_test(&self, path: &Utf8Path) -> anyhow::Result<()> {
        let mut writer = TsWriter::new();
        let mut body = TsWriter::new();
        let helper_names = self.test_method_helper_names();

        self.generate_test_imports(&mut writer);
        self.generate_test_type_definitions(&mut body)?;
        self.generate_test_read_stdin_helper(&mut body);
        self.generate_test_method_functions(&mut body, &helper_names)?;
        self.generate_test_functions_map(&mut body, &helper_names);
        self.generate_test_main_handler(&mut body, &helper_names)?;
        self.generate_test_entry_point(&mut body);
        let schema_graphs = self.schema_graphs.borrow().definitions();
        if !schema_graphs.is_empty() {
            writer.write_line("");
            writer.write_line(schema_graphs);
        }
        writer.write_line(body.finish_string());

        writer.finish(path)
    }

    /// Writes the imports section of the test module.
    fn generate_test_imports(&self, writer: &mut TsWriter) {
        self.generate_runtime_import(writer);
    }

    /// Defines the test types and their corresponding encode/decode functions. These types and functions are
    /// also generated into the main module, but there they are private. For testing, we duplicate
    /// them in the test module.
    fn generate_test_type_definitions(&self, writer: &mut TsWriter) -> anyhow::Result<()> {
        self.generate_ts_type_definitions(writer)
    }

    /// Write a helper function to the test module to read a JSON from stdin
    fn generate_test_read_stdin_helper(&self, writer: &mut TsWriter) {
        let mut read_stdin = writer.begin_export_async_function("readStdin");
        read_stdin.result("any");
        read_stdin.write_line("let input = '';");
        read_stdin.write_line("for await (const chunk of process.stdin) {");
        read_stdin.indent();
        read_stdin.write_line("input += chunk;");
        read_stdin.unindent();
        read_stdin.write_line("}");
        read_stdin.write_line("return JSON.parse(input);");
        drop(read_stdin);

        writer.write_line("");
    }

    /// Generate encode/decode test functions for each agent method's input and output schema
    fn generate_test_method_functions(
        &self,
        writer: &mut TsWriter,
        helper_names: &[[String; 4]],
    ) -> anyhow::Result<()> {
        // Generate test functions for each method using the same code generators as the main library
        for (method_def, names) in self.agent_type.methods.iter().zip(helper_names) {
            if method_def.uses_streams(&self.agent_type.schema) {
                continue;
            }
            self.generate_test_method_encode_input(writer, method_def, &names[0])?;
            writer.write_line("");
            self.generate_test_method_decode_input(writer, method_def, &names[1])?;
            writer.write_line("");
            self.generate_test_method_encode_output(writer, method_def, &names[2])?;
            writer.write_line("");
            self.generate_test_method_decode_output(writer, method_def, &names[3])?;
            writer.write_line("");
        }
        Ok(())
    }

    /// Generates a test function that simulates the encoding of an agent method's parameters. The
    /// input coming from stdin is supposed to match the generated method's parameter signature, and
    /// it encodes the values into a SchemaValue to be passed to the invocation API.
    fn generate_test_method_encode_input(
        &self,
        writer: &mut TsWriter,
        method_def: &AgentMethodSchema,
        function_name: &str,
    ) -> anyhow::Result<()> {
        let mut encode_input = writer.begin_export_async_function(function_name);
        encode_input.result("void");
        encode_input.write_line("const __json = await readStdin();");
        if !self.input_is_unit(&method_def.input_schema) {
            encode_input.write("const [");
            self.write_parameter_name_list(&mut encode_input, &method_def.input_schema)?;
            encode_input.write_line("] = __json;");
        }
        encode_input.write_line("const __result: base.SchemaValue = ");
        self.write_encode_input_record(
            &mut encode_input,
            &method_def.input_schema,
            MULTIMODAL_INPUT_NAME,
        )?;
        encode_input.write_line("console.log(JSON.stringify(__result));");
        Ok(())
    }

    /// Generates a test function that simulates the decoding of an agent method's parameters. The input
    /// coming from the stdin is a SchemaValue, and it decodes it into the method's parameter
    /// signature.
    fn generate_test_method_decode_input(
        &self,
        writer: &mut TsWriter,
        method_def: &AgentMethodSchema,
        function_name: &str,
    ) -> anyhow::Result<()> {
        let mut decode_input = writer.begin_export_async_function(function_name);
        decode_input.result("void");
        decode_input.write_line("const __jsonResult: base.SchemaValue = await readStdin();");
        decode_input.write_line("const __decoded = (() => {");
        decode_input.indent();
        self.write_decode_input(&mut decode_input, &method_def.input_schema, "__jsonResult")?;
        decode_input.unindent();
        decode_input.write_line("})();");
        decode_input.write_line("console.log(JSON.stringify(__decoded));");
        Ok(())
    }

    /// Generates a test function that simulates the encoding of an agent method's return value. The
    /// input coming from stdin is supposed to match the generated method's return signature, and it
    /// encodes the values into a SchemaValue to be passed to the invocation API.
    fn generate_test_method_encode_output(
        &self,
        writer: &mut TsWriter,
        method_def: &AgentMethodSchema,
        function_name: &str,
    ) -> anyhow::Result<()> {
        let mut encode_output = writer.begin_export_async_function(function_name);
        encode_output.result("void");
        if matches!(method_def.output_schema, OutputSchema::Unit) {
            encode_output.write_line("console.log('void');");
        } else {
            encode_output.write_line("const __json = await readStdin();");
            encode_output.write_line("const __result: base.SchemaValue =");
            self.write_encode_output_value(
                &mut encode_output,
                &method_def.output_schema,
                "__json",
            )?;
            encode_output.write_line("console.log(JSON.stringify(__result));");
        }
        Ok(())
    }

    /// Generates a test function that simulates the decoding of an agent method's return value. The
    /// input coming from the stdin is a SchemaValue, and it decodes it into the method's return signature.
    fn generate_test_method_decode_output(
        &self,
        writer: &mut TsWriter,
        method_def: &AgentMethodSchema,
        function_name: &str,
    ) -> anyhow::Result<()> {
        let mut decode_output = writer.begin_export_async_function(function_name);
        decode_output.result("void");
        if matches!(method_def.output_schema, OutputSchema::Unit) {
            decode_output.write_line("console.log('void');");
        } else {
            decode_output.write_line("const __jsonResult: base.SchemaValue = await readStdin();");
            decode_output.write_line("const __typed = { value: __jsonResult };");
            decode_output.write_line("const __decoded = (() => {");
            decode_output.indent();
            self.write_decode_output(&mut decode_output, &method_def.output_schema, "__typed")?;
            decode_output.unindent();
            decode_output.write_line("})();");
            decode_output.write_line("console.log(JSON.stringify(__decoded));");
        }
        Ok(())
    }

    /// Generates a map of encode/decode pairs keyed by the method name
    fn generate_test_functions_map(&self, writer: &mut TsWriter, helper_names: &[[String; 4]]) {
        // Create a map of available functions
        writer.write_line("const testFunctions: { [key: string]: () => Promise<void> | void } = {");
        writer.indent();
        for (method_def, names) in self.agent_type.methods.iter().zip(helper_names) {
            if method_def.uses_streams(&self.agent_type.schema) {
                continue;
            }
            for name in names {
                writer.write_line(format!("{name},"));
            }
        }
        writer.unindent();
        writer.write_line("};");
        writer.write_line("");
    }

    /// Generates the main function for the test module
    fn generate_test_main_handler(
        &self,
        writer: &mut TsWriter,
        helper_names: &[[String; 4]],
    ) -> anyhow::Result<()> {
        let mut main = writer.begin_export_async_function("main");
        main.result("void");

        self.generate_test_main_arg_validation(&mut main, helper_names)?;
        self.generate_test_main_function_lookup(&mut main);
        self.generate_test_main_function_call(&mut main);

        Ok(())
    }

    /// Generates the command line argument validation part of the test module's main function
    fn generate_test_main_arg_validation(
        &self,
        main: &mut TsFunctionWriter<'_>,
        helper_names: &[[String; 4]],
    ) -> anyhow::Result<()> {
        main.write_line("const args = process.argv.slice(2);");
        main.write_line("if (args.length === 0) {");
        main.indent();
        main.write_line("console.error('Usage: npx tsx test.ts <function-name>');");
        main.write_line("console.error('Available functions:');");

        for names in helper_names {
            main.write_line(format!(
                "console.error('  {}, {}, {}, {}');",
                names[0], names[1], names[2], names[3]
            ));
        }

        main.write_line("process.exit(1);");
        main.unindent();
        main.write_line("}");

        Ok(())
    }

    /// Lookup an encode/decode function based on the provided function name
    fn generate_test_main_function_lookup(&self, main: &mut TsFunctionWriter<'_>) {
        main.write_line("const functionName = args[0];");
        main.write_line("const fn = testFunctions[functionName];");
        main.write_line("if (!fn) {");
        main.indent();
        main.write_line("console.error(`Unknown function: ${functionName}`);");
        main.write_line(
            "console.error('Available functions:', Object.keys(testFunctions).join(', '));",
        );
        main.write_line("process.exit(1);");
        main.unindent();
        main.write_line("}");
    }

    /// Call the encode/decode function based on the provided function name
    fn generate_test_main_function_call(&self, main: &mut TsFunctionWriter<'_>) {
        main.write_line("try {");
        main.indent();
        main.write_line("await fn();");
        main.unindent();
        main.write_line("} catch (error) {");
        main.indent();
        main.write_line("console.error('Error:', error);");
        main.write_line("process.exit(1);");
        main.unindent();
        main.write_line("}");
    }

    /// Entry point of the test module
    fn generate_test_entry_point(&self, writer: &mut TsWriter) {
        writer.write_line("");
        writer.write_line("main();");
    }

    /// Generates the client module
    fn generate_ts(&self, path: &Utf8Path) -> anyhow::Result<()> {
        let mut writer = TsWriter::new();
        let mut body = TsWriter::new();

        let config_var = self.global_config_var_name();

        self.generate_ts_imports(&mut writer);
        if self.mode == TypeScriptBridgeMode::ExternalRest {
            self.generate_ts_config_global(&mut body, &config_var);
        }
        self.generate_ts_type_definitions(&mut body)?;
        if self.mode == TypeScriptBridgeMode::ExternalRest {
            self.generate_ts_class(&mut body, &config_var)?;
            self.generate_ts_configure_function(&mut body, &config_var);
        } else {
            self.generate_guest_ts_class(&mut body)?;
        }
        let schema_graphs = self.schema_graphs.borrow().definitions();
        if !schema_graphs.is_empty() {
            writer.write_line("");
            writer.write_line(schema_graphs);
        }
        writer.write_line(body.finish_string());

        writer.finish(path)
    }

    /// Generates the import section of the client library
    fn generate_ts_imports(&self, writer: &mut TsWriter) {
        if self.mode == TypeScriptBridgeMode::ExternalRest {
            writer.import_item("v4", "uuidv4", "uuid");
        }
        self.generate_runtime_import(writer);
    }

    fn generate_runtime_import(&self, writer: &mut TsWriter) {
        match self.mode {
            TypeScriptBridgeMode::ExternalRest => {
                writer.import_module("base", TS_BRIDGE_PACKAGE_NAME)
            }
            TypeScriptBridgeMode::GuestWasmRpc => {
                writer.import_item("bridge", "base", TS_SDK_PACKAGE_NAME);
            }
        }
    }

    fn generate_guest_ts_class(&self, writer: &mut TsWriter) -> anyhow::Result<()> {
        let class_name = &self.agent_type.type_name.0;
        let mut member_naming = ParameterNaming::new();
        member_naming.reserve_many(["resolved", "scopeCard", "withScopeCard", "constructor"]);
        if self.agent_type.mode == AgentMode::Durable {
            member_naming.reserve("agentId");
        }
        let method_names: Vec<_> = self
            .agent_type
            .methods
            .iter()
            .map(|method| member_naming.fresh(self.to_js_ident(&method.name)))
            .collect();
        let actor_id_name = member_naming.fresh("actorId");
        writer.write_doc(&self.agent_type.description);
        writer.begin_export_class(class_name);
        writer.declare_field("resolved", "base.RemoteAgentHandle", None);
        writer.declare_field("scopeCard", "base.ScopeCard | undefined", None);
        let mut constructor = writer.begin_private_constructor();
        constructor.param("resolved", "base.RemoteAgentHandle");
        constructor.param("scopeCard?", "base.ScopeCard");
        constructor.write_line("this.resolved = resolved;");
        constructor.write_line("this.scopeCard = scopeCard;");
        drop(constructor);

        self.generate_guest_constructors(writer, class_name)?;
        writer.write_doc(
            "Returns a client for the same agent whose awaited calls borrow `scopeCard` as their default scope card. Trigger and schedule never send a scope card.",
        );
        let mut with_scope_card = writer.begin_method("withScopeCard");
        with_scope_card.param("scopeCard", "base.ScopeCard | undefined");
        with_scope_card.result(class_name);
        with_scope_card.write_line(format!(
            "return new {class_name}(this.resolved, scopeCard);"
        ));
        drop(with_scope_card);
        if self.agent_type.mode == AgentMode::Durable {
            writer.write_doc("Returns the durable agent's runtime identity.");
            let mut getter = writer.begin_method("get agentId");
            getter.result("string");
            getter.write_line("return this.resolved.agentId;");
            drop(getter);
            let mut getter = writer.begin_method(&format!("get {actor_id_name}"));
            getter.result("string");
            getter.write_line("return this.agentId;");
        }
        for (method, member_name) in self.agent_type.methods.iter().zip(method_names) {
            self.generate_guest_remote_method(writer, method, &member_name)?;
        }
        writer.end_export_class();
        Ok(())
    }

    fn generate_guest_constructors(
        &self,
        writer: &mut TsWriter,
        class_name: &str,
    ) -> anyhow::Result<()> {
        let local_configs: Vec<_> = self
            .agent_type
            .config
            .iter()
            .filter(|config| config.source == AgentConfigSource::Local)
            .collect();
        if self.agent_type.mode == AgentMode::Durable {
            self.generate_guest_constructor(writer, class_name, "get", false, false, &[])?;
            self.generate_guest_constructor(writer, class_name, "getPhantom", true, false, &[])?;
        }
        self.generate_guest_constructor(writer, class_name, "newPhantom", false, true, &[])?;
        if !local_configs.is_empty() {
            if self.agent_type.mode == AgentMode::Durable {
                self.generate_guest_constructor(
                    writer,
                    class_name,
                    "getWithConfig",
                    false,
                    false,
                    &local_configs,
                )?;
                self.generate_guest_constructor(
                    writer,
                    class_name,
                    "getPhantomWithConfig",
                    true,
                    false,
                    &local_configs,
                )?;
            }
            self.generate_guest_constructor(
                writer,
                class_name,
                "newPhantomWithConfig",
                false,
                true,
                &local_configs,
            )?;
        }
        Ok(())
    }

    fn generate_guest_constructor(
        &self,
        writer: &mut TsWriter,
        class_name: &str,
        name: &str,
        explicit_phantom: bool,
        new_phantom: bool,
        local_configs: &[&AgentConfigDeclarationSchema],
    ) -> anyhow::Result<()> {
        let mut naming = ParameterNaming::new();
        match self.ts_input(&self.agent_type.constructor.input_schema)? {
            TsInput::Params(params) => {
                naming.reserve_many(params.iter().map(|(name, _)| name.clone()));
            }
            TsInput::Multimodal(_) => naming.reserve(MULTIMODAL_INPUT_NAME),
        }
        let config_names = local_configs
            .iter()
            .map(|config| naming.fresh(Self::guest_config_parameter_name(config)))
            .collect::<Vec<_>>();
        let phantom_id = naming.fresh("phantomId");
        let constructor_payload = naming.fresh("constructorPayload");
        let agent_config = naming.fresh("agentConfig");
        let resolved = naming.fresh("resolved");

        if new_phantom {
            writer.write_doc(&format!(
                "{}\n{}",
                self.new_phantom_description(),
                self.agent_type.constructor.description
            ));
        }
        let mut method = writer.begin_static_method(name);
        if explicit_phantom {
            method.param(&phantom_id, "base.Uuid");
        }
        self.write_parameter_list(&mut method, &self.agent_type.constructor.input_schema)?;
        self.write_guest_config_parameter_list(&mut method, local_configs, &config_names)?;
        method.result(class_name);
        method.write_line(format!("const {constructor_payload}: base.SchemaValue = "));
        self.write_encode_input_record(
            &mut method,
            &self.agent_type.constructor.input_schema,
            MULTIMODAL_INPUT_NAME,
        )?;
        if new_phantom && self.agent_type.mode == AgentMode::Durable {
            method.write_line(format!("const {phantom_id} = base.Uuid.generate();"));
        } else if !explicit_phantom {
            method.write_line(format!("const {phantom_id} = undefined;"));
        }
        self.write_guest_config_encoding(&mut method, local_configs, &config_names, &agent_config)?;
        let agent_mode = match self.agent_type.mode {
            AgentMode::Durable => "durable",
            AgentMode::Ephemeral => "ephemeral",
        };
        method.write_line(format!(
            "const {resolved} = base.resolveRemoteAgent({}, {constructor_payload}, {phantom_id}, {agent_config}, {agent_mode:?});",
            serde_json::to_string(self.agent_type.type_name.as_str())?,
        ));
        method.write_line(format!("return new {class_name}({resolved});"));
        Ok(())
    }

    fn new_phantom_description(&self) -> &'static str {
        match self.agent_type.mode {
            AgentMode::Durable => "Creates a new agent instance with a fresh random phantom id.",
            AgentMode::Ephemeral => {
                "Creates a local logical proxy; each invocation receives a fresh final identity."
            }
        }
    }

    pub(crate) fn guest_config_parameter_name(config: &AgentConfigDeclarationSchema) -> String {
        format!(
            "config{}",
            config
                .path
                .iter()
                .map(|segment| segment.to_upper_camel_case())
                .collect::<String>()
        )
    }

    pub(crate) fn write_guest_config_parameter_list(
        &self,
        writer: &mut TsFunctionWriter<'_>,
        local_configs: &[&AgentConfigDeclarationSchema],
        parameter_names: &[String],
    ) -> anyhow::Result<()> {
        for (config, parameter_name) in local_configs.iter().zip(parameter_names) {
            writer.param(
                &format!("{parameter_name}?"),
                &self.type_reference(&config.value_type)?,
            );
        }
        Ok(())
    }

    pub(crate) fn write_guest_config_encoding(
        &self,
        writer: &mut TsFunctionWriter<'_>,
        local_configs: &[&AgentConfigDeclarationSchema],
        parameter_names: &[String],
        agent_config_name: &str,
    ) -> anyhow::Result<()> {
        writer.write_line(format!(
            "const {agent_config_name}: base.AgentConfigEntry[] = [];"
        ));
        for (config, param_name) in local_configs.iter().zip(parameter_names) {
            let path = serde_json::to_string(&config.path)?;
            let encoded = self.encode_schema_value(param_name, &config.value_type)?;
            let graph = self.config_schema_graph(&config.value_type);
            writer.write_line(format!("if ({param_name} !== undefined) {{"));
            writer.indent();
            writer.write_line(format!(
                "{agent_config_name}.push({{ path: {path}, value: {{ graph: {graph}, value: {encoded} }} }});"
            ));
            writer.unindent();
            writer.write_line("}");
        }
        Ok(())
    }

    fn config_schema_graph(&self, typ: &SchemaType) -> String {
        let graph = SchemaGraph {
            defs: reachable_defs(self.type_naming.graph(), typ),
            root: typ.clone(),
        };
        self.schema_graphs.borrow_mut().intern(graph)
    }

    fn public_codec(&self, typ: &SchemaType) -> String {
        let graph = projected_schema_graph(self.type_naming.graph(), typ);
        let graph = self.schema_graphs.borrow_mut().intern(graph);
        format!("base.publicValueCodec({graph})")
    }

    fn public_input_codec(&self, input: &InputSchema) -> String {
        let graph = projected_input_schema_graph(self.type_naming.graph(), input);
        let graph = self.schema_graphs.borrow_mut().intern(graph);
        format!("base.publicValueCodec({graph})")
    }

    fn public_multimodal_codec(&self, cases: &[(String, SchemaType)]) -> String {
        let root = SchemaType::List {
            element: Box::new(SchemaType::Variant {
                cases: cases
                    .iter()
                    .map(|(name, payload)| VariantCaseType {
                        name: name.clone(),
                        payload: Some(payload.clone()),
                        metadata: Default::default(),
                    })
                    .collect(),
                metadata: Default::default(),
            }),
            metadata: Default::default(),
        };
        self.public_codec(&root)
    }

    fn validate_public_value(&self, value: &str, typ: &SchemaType, policy: &str) -> String {
        format!("{}.validate({value}, {policy:?})", self.public_codec(typ))
    }

    fn generate_guest_remote_method(
        &self,
        writer: &mut TsWriter,
        method: &AgentMethodSchema,
        member_name: &str,
    ) -> anyhow::Result<()> {
        let args = self.input_type_list(&method.input_schema)?;
        let result = self.output_result_type(&method.output_schema)?;
        let method_name = serde_json::to_string(&method.name)?;
        let mut encode = self.build_encode_args_fn(method)?.trim().to_string();
        let mut decode = self
            .build_guest_decode_result_fn(method)?
            .trim()
            .to_string();
        let mut remote = "this.resolved";
        if let (TsInput::Params(params), TsOutput::Single(output)) = (
            self.ts_input(&method.input_schema)?,
            self.ts_output(&method.output_schema)?,
        ) && params.iter().all(|(_, typ)| Self::guest_wire_eligible(typ))
            && Self::guest_wire_eligible(&output)
        {
            let fields = params
                .iter()
                .enumerate()
                .map(|(i, (_, typ))| self.encode_guest_wire(&format!("__args[{i}]"), typ))
                .collect::<anyhow::Result<Vec<_>>>()?;
            encode = format!(
                "(__args: [{args}]) => {{ const __writer = new base.SchemaValueWriter(); const root = __writer.add({{ tag: 'record-value', val: [{}] }}); return {{ valueNodes: __writer.valueNodes, root }}; }}",
                fields.join(", ")
            );
            let direct_decode = self.decode_guest_wire("__tree.root", &output)?;
            decode = format!(
                "(__tree: Parameters<typeof base.schemaValueFromWit>[0] | undefined): {result} => {{ const __fallback = {decode}; if (!__tree) return __fallback(undefined); if (__tree.valueNodes.some((n: Parameters<typeof base.schemaValueFromWit>[0]['valueNodes'][number]) => n.tag === 'secret-value' || n.tag === 'quota-token-handle' || n.tag === 'permission-card-handle' || n.tag === 'stream-value')) return __fallback(base.schemaValueFromWit(__tree)); return ({direct_decode}) as {result}; }}"
            );
            remote = "base.wireRemoteAgent(this.resolved)!";
        }
        let ephemeral = self.agent_type.mode == AgentMode::Ephemeral;
        let await_result = if ephemeral {
            format!("{{ metadata: base.RemoteInvocationResult['metadata']; value: {result} }}")
        } else {
            result.clone()
        };
        if method.uses_streams(&self.agent_type.schema) {
            let invoke = if ephemeral {
                "invokeAndAwaitWithMetadata"
            } else {
                "invokeAndAwait"
            };
            let decode_result = if ephemeral {
                "base.ownSchemaValueStreams(__result.value); return { metadata: __result.metadata, value: __decode(__result.value) };"
            } else {
                "base.ownSchemaValueStreams(__result); return __decode(__result);"
            };
            writer.write_doc(&format!(
                "{}\n\nNative streams move into this awaited call and cannot be reused. Returned streams are lazy; unread forwarding preserves the endpoint. Use abortable(signal, ...) for cancellation and withScopeCard(scopeCard, ...) to borrow a scope card for one call; null sends no scope card. Trigger and schedule are unavailable for stream methods.",
                method.description
            ));
            writer.write_line(formatdoc! {"
                readonly {member_name}: {{
                  (...args: [{args}]): Promise<{await_result}>;
                  abortable(signal: AbortSignal, ...args: [{args}]): Promise<{await_result}>;
                  withScopeCard(scopeCard: base.ScopeCard | null, ...args: [{args}]): Promise<{await_result}>;
                }} = (() => {{
                  const __encode = {encode};
                  const __decode = {decode};
                  const __await = async (signal: AbortSignal | undefined, scopeCard: base.ScopeCard | undefined, ...__args: [{args}]): Promise<{await_result}> => {{
                    base.throwIfAborted(signal);
                    const __result = await base.withNativeStreamScope(() => __encode(__args),
                      __value => this.resolved.{invoke}({method_name}, __value, signal, scopeCard));
                    return base.withNativeStreamScope(() => {{ {decode_result} }});
                  }};
                  return Object.assign((...__args: [{args}]) => __await(undefined, this.scopeCard, ...__args), {{
                    abortable: (signal: AbortSignal, ...__args: [{args}]) => __await(signal, this.scopeCard, ...__args),
                    withScopeCard: (scopeCard: base.ScopeCard | null, ...__args: [{args}]) => __await(undefined, scopeCard ?? undefined, ...__args),
                  }});
                }})();
            "});
            return Ok(());
        }
        let trigger_result = if ephemeral {
            "base.RemoteInvocationResult['metadata']"
        } else {
            "void"
        };
        let cancel_result = if ephemeral {
            "ReturnType<base.RemoteAgentHandle['scheduleCancelableWithMetadata']>"
        } else {
            "ReturnType<base.RemoteAgentHandle['scheduleCancelable']>"
        };
        let schedule_result = if ephemeral {
            "ReturnType<base.RemoteAgentHandle['scheduleCancelableWithMetadata']>"
        } else {
            "ReturnType<base.RemoteAgentHandle['scheduleCancelable']>"
        };
        let await_call = if ephemeral {
            format!(
                "const __result = await {remote}.invokeAndAwaitWithMetadata({method_name}, __encode(__args), signal, scopeCard); return {{ metadata: __result.metadata, value: __decode(__result.value) }};"
            )
        } else {
            format!(
                "const __result = await {remote}.invokeAndAwait({method_name}, __encode(__args), signal, scopeCard); return __decode(__result);"
            )
        };
        let trigger_call = if ephemeral {
            format!("return {remote}.invokeWithMetadata({method_name}, __encode(__args));")
        } else {
            format!("{remote}.invoke({method_name}, __encode(__args));")
        };
        let cancel_call = if ephemeral {
            format!(
                "return {remote}.scheduleCancelableWithMetadata(at, {method_name}, __encode(__args));"
            )
        } else {
            format!("return {remote}.scheduleCancelable(at, {method_name}, __encode(__args));")
        };
        let schedule_call = if ephemeral {
            format!(
                "return {remote}.scheduleCancelableWithMetadata(at, {method_name}, __encode(__args));"
            )
        } else {
            format!("return {remote}.scheduleCancelable(at, {method_name}, __encode(__args));")
        };
        writer.write_doc(&format!(
            "{}\n\nUse withScopeCard(scopeCard, ...) to borrow a scope card for one awaited call; null sends no scope card. Trigger and schedule never send a scope card.",
            method.description
        ));
        writer.write_line(formatdoc! {"
            readonly {member_name}: {{
              (...args: [{args}]): Promise<{await_result}>;
              abortable(signal: AbortSignal, ...args: [{args}]): Promise<{await_result}>;
              withScopeCard(scopeCard: base.ScopeCard | null, ...args: [{args}]): Promise<{await_result}>;
              trigger(...args: [{args}]): {trigger_result};
              schedule(at: Parameters<base.RemoteAgentHandle['schedule']>[0], ...args: [{args}]): {schedule_result};
              scheduleCancelable(at: Parameters<base.RemoteAgentHandle['schedule']>[0], ...args: [{args}]): {cancel_result};
            }} = (() => {{
              const __encode = {encode};
              const __decode = {decode};
              const __await = async (signal: AbortSignal | undefined, scopeCard: base.ScopeCard | undefined, ...__args: [{args}]): Promise<{await_result}> => {{ {await_call} }};
              const __call = (...__args: [{args}]) => __await(undefined, this.scopeCard, ...__args);
              return Object.assign(__call, {{
                abortable: (signal: AbortSignal, ...__args: [{args}]) => __await(signal, this.scopeCard, ...__args),
                withScopeCard: (scopeCard: base.ScopeCard | null, ...__args: [{args}]) => __await(undefined, scopeCard ?? undefined, ...__args),
                trigger: (...__args: [{args}]): {trigger_result} => {{ {trigger_call} }},
                schedule: (at: Parameters<base.RemoteAgentHandle['schedule']>[0], ...__args: [{args}]): {schedule_result} => {{ {schedule_call} }},
                scheduleCancelable: (at: Parameters<base.RemoteAgentHandle['schedule']>[0], ...__args: [{args}]): {cancel_result} => {{ {cancel_call} }},
              }});
            }})();
        "});
        Ok(())
    }

    fn guest_wire_scalar(typ: &SchemaType) -> Option<&'static str> {
        match typ {
            SchemaType::Bool { .. } => Some("bool"),
            SchemaType::S8 { .. } => Some("s8"),
            SchemaType::S16 { .. } => Some("s16"),
            SchemaType::S32 { .. } => Some("s32"),
            SchemaType::S64 { .. } => Some("s64"),
            SchemaType::U8 { .. } => Some("u8"),
            SchemaType::U16 { .. } => Some("u16"),
            SchemaType::U32 { .. } => Some("u32"),
            SchemaType::U64 { .. } => Some("u64"),
            SchemaType::F32 { .. } => Some("f32"),
            SchemaType::F64 { .. } => Some("f64"),
            SchemaType::Char { .. } => Some("char"),
            SchemaType::String { .. } => Some("string"),
            _ => None,
        }
    }

    fn guest_wire_eligible(typ: &SchemaType) -> bool {
        Self::guest_wire_scalar(typ).is_some()
            || match typ {
                SchemaType::List { element, .. } => Self::guest_wire_eligible(element),
                SchemaType::Record { fields, .. } => fields
                    .iter()
                    .all(|field| Self::guest_wire_eligible(&field.body)),
                _ => false,
            }
    }

    fn encode_guest_wire(&self, value: &str, typ: &SchemaType) -> anyhow::Result<String> {
        if let Some(tag) = Self::guest_wire_scalar(typ) {
            return Ok(format!("__writer.scalar('{tag}', {value})"));
        }
        Ok(match typ {
            SchemaType::List { element, .. } => format!(
                "__writer.add({{ tag: 'list-value', val: Array.from({value} as Iterable<any>, (__item: any) => ({})) }})",
                self.encode_guest_wire("__item", element)?
            ),
            SchemaType::Record { fields, .. } => {
                let fields = fields
                    .iter()
                    .zip(self.member_names(fields.iter().map(|field| field.name.as_str())))
                    .map(|(field, name)| {
                        self.encode_guest_wire(&format!("{value}.{name}"), &field.body)
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                format!(
                    "__writer.add({{ tag: 'record-value', val: [{}] }})",
                    fields.join(", ")
                )
            }
            _ => anyhow::bail!("unsupported direct guest schema"),
        })
    }

    fn decode_guest_wire(&self, index: &str, typ: &SchemaType) -> anyhow::Result<String> {
        let fallback = self.decode_schema_value(
            "base.schemaValueFromWit({ valueNodes: __tree.valueNodes, root: __index })",
            typ,
        )?;
        let (tag, value) = if let Some(tag) = Self::guest_wire_scalar(typ) {
            (tag, "__node.val".to_string())
        } else {
            match typ {
                SchemaType::List { element, .. } => {
                    let decoded = self.decode_guest_wire("__item", element)?;
                    let items = format!("__node.val.map((__item: number) => ({decoded}))");
                    (
                        "list",
                        if matches!(**element, SchemaType::U8 { .. }) {
                            format!("new Uint8Array({items})")
                        } else {
                            items
                        },
                    )
                }
                SchemaType::Record { fields, .. } => {
                    let fields = fields
                        .iter()
                        .zip(self.member_names(fields.iter().map(|field| field.name.as_str())))
                        .enumerate()
                        .map(|(i, (field, name))| {
                            Ok(format!(
                                "{name}: {}",
                                self.decode_guest_wire(&format!("__node.val[{i}]"), &field.body)?
                            ))
                        })
                        .collect::<anyhow::Result<Vec<_>>>()?;
                    ("record", format!("({{ {} }})", fields.join(", ")))
                }
                _ => anyhow::bail!("unsupported direct guest schema"),
            }
        };
        Ok(format!(
            "((__index: number): any => {{ const __node: any = __tree.valueNodes[__index]; return __node?.tag === '{tag}-value' ? {value} : ({fallback}); }})({index})"
        ))
    }

    pub(crate) fn build_guest_decode_result_fn(
        &self,
        method: &AgentMethodSchema,
    ) -> anyhow::Result<String> {
        let mut decode = TsAnonymousFunctionWriter::new();
        decode.param("value", "base.SchemaValue | undefined");
        self.write_decode_output(
            &mut decode,
            &method.output_schema,
            "value === undefined ? undefined : { value }",
        )?;
        Ok(decode.build())
    }

    /// Generates the global variables of the client library.
    ///
    /// Configuration is stored in a global variable, set by the exported `configure` function,
    /// instead of being passed to the agent constructors. The primary reason for this is to
    /// make the agent constructors look exactly like they do in agent-to-agent communication,
    /// and to help the REPL use case by allowing pre-configuration of the client classes.
    fn generate_ts_config_global(&self, writer: &mut TsWriter, config_var: &str) {
        writer.declare_global(
            config_var,
            "base.Configuration | undefined",
            Some("undefined"),
        );
    }

    /// Generates a type definition and an encode/decode function pair for custom types used
    /// by the agent.
    pub(crate) fn generate_ts_type_definitions(&self, writer: &mut TsWriter) -> anyhow::Result<()> {
        if self.has_external_streams() {
            for (typ, name) in self.type_naming.types() {
                writer.write_line(format!(
                    "export type {} = {};",
                    self.streaming_type_name(name),
                    self.streaming_type_definition(typ)?
                ));
            }
        }
        for (typ, name) in self.type_naming.types() {
            self.generate_ts_schema_type_def(writer, name, typ)?;
            if !self.has_external_streams()
                || !contains_stream_in_graph(&self.agent_type.schema, typ)
            {
                self.generate_ts_schema_type_encode(writer, name, typ)?;
                self.generate_ts_schema_type_decode(writer, name, typ)?;
            }
            if self.has_external_streams() {
                writer.write_line(format!(
                    "function encodePublic{name}(value: {}, stream: any): any {{ return {}; }}",
                    self.streaming_type_name(name),
                    self.encode_public_value_body("value", typ, "stream")?
                ));
                writer.write_line(format!(
                    "function decodePublic{name}(value: any, stream: any): {} {{ return {}; }}",
                    self.streaming_type_name(name),
                    self.decode_public_value_body("value", typ)?
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn has_external_streams(&self) -> bool {
        self.mode == TypeScriptBridgeMode::ExternalRest
            && self
                .agent_type
                .methods
                .iter()
                .any(|method| method.uses_streams(&self.agent_type.schema))
    }

    /// Generates the agent client class
    fn generate_ts_class(&self, writer: &mut TsWriter, config_var: &str) -> anyhow::Result<()> {
        let class_name = &self.agent_type.type_name.0;

        writer.write_doc(&self.agent_type.description);
        writer.begin_export_class(class_name);

        self.generate_ts_class_fields(writer);
        self.generate_ts_class_constructor(writer);
        self.generate_ts_constructor_methods(writer, class_name, config_var)?;
        self.generate_ts_config_getter(writer, config_var);
        if self.agent_type.mode == AgentMode::Durable {
            self.generate_ts_agent_id_getter(writer);
        }
        self.generate_ts_get_configuration(writer, config_var);
        self.generate_ts_remote_methods(writer, class_name)?;

        writer.end_export_class();

        Ok(())
    }

    /// Generates fields of the agent client class.
    ///
    /// We store the encoded parameters, phantom ID, and agent ID of the targeted agent.
    fn generate_ts_class_fields(&self, writer: &mut TsWriter) {
        writer.declare_field("parameters", "base.SchemaValue", None);
        if self.has_external_streams() {
            writer.declare_field("publicParameters", "base.PublicValue", None);
            writer.declare_field(
                "publicConfig",
                "Array<{ path: string[]; value: base.PublicValue }>",
                None,
            );
        }
        writer.declare_field("phantomId", "base.PhantomId | undefined", None);
        if self.agent_type.mode == AgentMode::Ephemeral {
            writer.declare_field("#agentConfig", "base.AgentConfigEntry[]", None);
        }
        if self.agent_type.mode == AgentMode::Durable {
            writer.declare_field("_agentId", "base.AgentId", None);
        }
    }

    /// Generates the private constructor of the agent class. The user-facing constructors
    /// are static methods matching the agent-to-agent API (get, getPhantom, newPhantom)
    fn generate_ts_class_constructor(&self, writer: &mut TsWriter) {
        let mut constructor = writer.begin_private_constructor();
        constructor.param("parameters", "base.SchemaValue");
        constructor.param("phantomId", "base.PhantomId | undefined");
        if self.agent_type.mode == AgentMode::Ephemeral {
            constructor.param("agentConfig", "base.AgentConfigEntry[]");
        }
        if self.agent_type.mode == AgentMode::Durable {
            constructor.param("agentId", "base.AgentId");
        }
        if self.has_external_streams() {
            constructor.param("publicParameters", "base.PublicValue");
            constructor.param(
                "publicConfig",
                "Array<{ path: string[]; value: base.PublicValue }>",
            );
        }
        constructor.write_line("this.parameters = parameters;");
        if self.has_external_streams() {
            constructor.write_line("this.publicParameters = publicParameters;");
            constructor.write_line("this.publicConfig = publicConfig;");
        }
        constructor.write_line("this.phantomId = phantomId;");
        if self.agent_type.mode == AgentMode::Ephemeral {
            constructor.write_line("this.#agentConfig = agentConfig;");
        }
        if self.agent_type.mode == AgentMode::Durable {
            constructor.write_line("this._agentId = agentId;");
        }
    }

    /// Generates the static methods for constructing agent clients. For durable agents we
    /// generate the durable constructors. Ephemeral agents only expose the migration-named
    /// `newPhantom`, which creates a local logical proxy.
    fn generate_ts_constructor_methods(
        &self,
        writer: &mut TsWriter,
        class_name: &str,
        config_var: &str,
    ) -> anyhow::Result<()> {
        if self.agent_type.mode == AgentMode::Durable {
            self.generate_ts_constructor_get_method(writer, class_name, config_var)?;
        }

        if self.agent_type.mode == AgentMode::Durable {
            self.generate_ts_constructor_get_phantom_method(writer, class_name, config_var)?;
        }
        self.generate_ts_constructor_new_phantom_method(writer, class_name, config_var)?;

        // Generate WithConfig variants if there are local config declarations
        let local_configs: Vec<_> = self
            .agent_type
            .config
            .iter()
            .filter(|c| c.source == AgentConfigSource::Local)
            .collect();

        if !local_configs.is_empty() {
            if self.agent_type.mode == AgentMode::Durable {
                self.generate_ts_constructor_get_with_config_method(
                    writer,
                    class_name,
                    config_var,
                    &local_configs,
                )?;
            }
            if self.agent_type.mode == AgentMode::Durable {
                self.generate_ts_constructor_get_phantom_with_config_method(
                    writer,
                    class_name,
                    config_var,
                    &local_configs,
                )?;
            }
            self.generate_ts_constructor_new_phantom_with_config_method(
                writer,
                class_name,
                config_var,
                &local_configs,
            )?;
        }

        Ok(())
    }

    /// Generates the `get` constructor method
    fn generate_ts_constructor_get_method(
        &self,
        writer: &mut TsWriter,
        class_name: &str,
        config_var: &str,
    ) -> anyhow::Result<()> {
        let names = self.external_constructor_names(&[])?;
        writer.write_doc(&format!(
            "Gets or creates an instance of this agent\n{}",
            self.agent_type.constructor.description
        ));
        let mut get = writer.begin_static_async_method("get");
        self.write_parameter_list(&mut get, &self.agent_type.constructor.input_schema)?;
        get.result(class_name);

        get.write_line(format!("const {}: base.SchemaValue = ", names.parameters));
        self.write_encode_input_record(
            &mut get,
            &self.agent_type.constructor.input_schema,
            MULTIMODAL_INPUT_NAME,
        )?;
        self.write_public_constructor_parameters(&mut get, &names)?;
        self.write_empty_public_config(&mut get, &names);
        get.write_line(format!("const {} = undefined;", names.phantom_id));
        self.write_create_agent_call(&mut get, config_var, "[]", &names);
        get.write_line(format!(
            "return new {class_name}({}, {}, {}.agentId{});",
            names.parameters,
            names.phantom_id,
            names.create_response,
            self.external_public_constructor_args(&names)
        ));

        Ok(())
    }

    /// Generates the `getPhantom` constructor method
    fn generate_ts_constructor_get_phantom_method(
        &self,
        writer: &mut TsWriter,
        class_name: &str,
        config_var: &str,
    ) -> anyhow::Result<()> {
        let names = self.external_constructor_names(&[])?;
        writer.write_doc(&format!(
            "Gets or creates a phantom instance of this agent with a specific phantom ID\n{}",
            self.agent_type.constructor.description
        ));
        let mut get_phantom = writer.begin_static_async_method("getPhantom");
        get_phantom.param(&names.phantom_id, "base.PhantomId");
        self.write_parameter_list(&mut get_phantom, &self.agent_type.constructor.input_schema)?;
        get_phantom.result(class_name);

        get_phantom.write_line(format!("const {}: base.SchemaValue = ", names.parameters));
        self.write_encode_input_record(
            &mut get_phantom,
            &self.agent_type.constructor.input_schema,
            MULTIMODAL_INPUT_NAME,
        )?;
        self.write_public_constructor_parameters(&mut get_phantom, &names)?;
        self.write_empty_public_config(&mut get_phantom, &names);
        self.write_create_agent_call(&mut get_phantom, config_var, "[]", &names);
        get_phantom.write_line(format!(
            "return new {class_name}({}, {}, {}.agentId{});",
            names.parameters,
            names.phantom_id,
            names.create_response,
            self.external_public_constructor_args(&names)
        ));

        Ok(())
    }

    /// Generates the `newPhantom` constructor method
    fn generate_ts_constructor_new_phantom_method(
        &self,
        writer: &mut TsWriter,
        class_name: &str,
        config_var: &str,
    ) -> anyhow::Result<()> {
        let names = self.external_constructor_names(&[])?;
        writer.write_doc(&format!(
            "{}\n{}",
            self.new_phantom_description(),
            self.agent_type.constructor.description
        ));
        let mut new_phantom = writer.begin_static_async_method("newPhantom");
        self.write_parameter_list(&mut new_phantom, &self.agent_type.constructor.input_schema)?;
        new_phantom.result(class_name);

        new_phantom.write_line(format!("const {}: base.SchemaValue = ", names.parameters));
        self.write_encode_input_record(
            &mut new_phantom,
            &self.agent_type.constructor.input_schema,
            MULTIMODAL_INPUT_NAME,
        )?;
        self.write_public_constructor_parameters(&mut new_phantom, &names)?;
        self.write_empty_public_config(&mut new_phantom, &names);
        if self.agent_type.mode == AgentMode::Ephemeral {
            new_phantom.write_line(format!("const {} = undefined;", names.phantom_id));
            new_phantom.write_line(format!(
                "return new {class_name}({}, {}, []{});",
                names.parameters,
                names.phantom_id,
                self.external_public_constructor_args(&names)
            ));
        } else {
            new_phantom.write_line(format!("const {} = uuidv4();", names.phantom_id));
            self.write_create_agent_call(&mut new_phantom, config_var, "[]", &names);
            new_phantom.write_line(format!(
                "return new {class_name}({}, {}, {}.agentId{});",
                names.parameters,
                names.phantom_id,
                names.create_response,
                self.external_public_constructor_args(&names)
            ));
        }

        Ok(())
    }

    /// Writes the `await base.createAgent(...)` call into the constructor
    fn write_create_agent_call(
        &self,
        writer: &mut TsFunctionWriter<'_>,
        config_var: &str,
        agent_config_expr: &str,
        names: &ExternalConstructorNames,
    ) {
        let agent_type_name = &self.agent_type.type_name.0;
        writer.write_line(format!("const {} = {config_var};", names.config));
        writer.write_line(format!(
            "if (!{}) {{ throw new Error(\"{agent_type_name} configuration is not set\"); }}",
            names.config
        ));
        writer.write_line(format!(
            "const {} = await base.createAgent({}.server, {{",
            names.create_response, names.config
        ));
        writer.indent();
        writer.write_line(format!("appName: {}.application,", names.config));
        writer.write_line(format!("envName: {}.environment,", names.config));
        writer.write_line(format!("agentTypeName: \"{agent_type_name}\","));
        writer.write_line(format!("parameters: {},", names.parameters));
        writer.write_line(format!("phantomId: {},", names.phantom_id));
        writer.write_line(format!("config: {agent_config_expr},"));
        writer.unindent();
        writer.write_line("});");
    }

    /// Generates the `getWithConfig` constructor method
    fn generate_ts_constructor_get_with_config_method(
        &self,
        writer: &mut TsWriter,
        class_name: &str,
        config_var: &str,
        local_configs: &[&AgentConfigDeclarationSchema],
    ) -> anyhow::Result<()> {
        let names = self.external_constructor_names(local_configs)?;
        writer.write_doc(&format!(
            "Gets or creates an instance of this agent with configuration\n{}",
            self.agent_type.constructor.description
        ));
        let mut method = writer.begin_static_async_method("getWithConfig");
        self.write_parameter_list(&mut method, &self.agent_type.constructor.input_schema)?;
        self.write_config_parameter_list(&mut method, local_configs, &names.config_parameters)?;
        method.result(class_name);

        method.write_line(format!("const {}: base.SchemaValue = ", names.parameters));
        self.write_encode_input_record(
            &mut method,
            &self.agent_type.constructor.input_schema,
            MULTIMODAL_INPUT_NAME,
        )?;
        self.write_public_constructor_parameters(&mut method, &names)?;
        method.write_line(format!("const {} = undefined;", names.phantom_id));
        self.write_config_encoding(&mut method, local_configs, &names)?;
        self.write_create_agent_call(&mut method, config_var, &names.agent_config, &names);
        method.write_line(format!(
            "return new {class_name}({}, {}, {}.agentId{});",
            names.parameters,
            names.phantom_id,
            names.create_response,
            self.external_public_constructor_args(&names)
        ));

        Ok(())
    }

    /// Generates the `getPhantomWithConfig` constructor method
    fn generate_ts_constructor_get_phantom_with_config_method(
        &self,
        writer: &mut TsWriter,
        class_name: &str,
        config_var: &str,
        local_configs: &[&AgentConfigDeclarationSchema],
    ) -> anyhow::Result<()> {
        let names = self.external_constructor_names(local_configs)?;
        writer.write_doc(&format!(
            "Gets or creates a phantom instance of this agent with configuration and a specific phantom ID\n{}",
            self.agent_type.constructor.description
        ));
        let mut method = writer.begin_static_async_method("getPhantomWithConfig");
        method.param(&names.phantom_id, "base.PhantomId");
        self.write_parameter_list(&mut method, &self.agent_type.constructor.input_schema)?;
        self.write_config_parameter_list(&mut method, local_configs, &names.config_parameters)?;
        method.result(class_name);

        method.write_line(format!("const {}: base.SchemaValue = ", names.parameters));
        self.write_encode_input_record(
            &mut method,
            &self.agent_type.constructor.input_schema,
            MULTIMODAL_INPUT_NAME,
        )?;
        self.write_public_constructor_parameters(&mut method, &names)?;
        self.write_config_encoding(&mut method, local_configs, &names)?;
        self.write_create_agent_call(&mut method, config_var, &names.agent_config, &names);
        method.write_line(format!(
            "return new {class_name}({}, {}, {}.agentId{});",
            names.parameters,
            names.phantom_id,
            names.create_response,
            self.external_public_constructor_args(&names)
        ));

        Ok(())
    }

    /// Generates the `newPhantomWithConfig` constructor method
    fn generate_ts_constructor_new_phantom_with_config_method(
        &self,
        writer: &mut TsWriter,
        class_name: &str,
        config_var: &str,
        local_configs: &[&AgentConfigDeclarationSchema],
    ) -> anyhow::Result<()> {
        let names = self.external_constructor_names(local_configs)?;
        writer.write_doc(&format!(
            "{}\n{}",
            self.new_phantom_description(),
            self.agent_type.constructor.description
        ));
        let mut method = writer.begin_static_async_method("newPhantomWithConfig");
        self.write_parameter_list(&mut method, &self.agent_type.constructor.input_schema)?;
        self.write_config_parameter_list(&mut method, local_configs, &names.config_parameters)?;
        method.result(class_name);

        method.write_line(format!("const {}: base.SchemaValue = ", names.parameters));
        self.write_encode_input_record(
            &mut method,
            &self.agent_type.constructor.input_schema,
            MULTIMODAL_INPUT_NAME,
        )?;
        self.write_public_constructor_parameters(&mut method, &names)?;
        method.write_line(if self.agent_type.mode == AgentMode::Ephemeral {
            format!("const {} = undefined;", names.phantom_id)
        } else {
            format!("const {} = uuidv4();", names.phantom_id)
        });
        self.write_config_encoding(&mut method, local_configs, &names)?;
        if self.agent_type.mode == AgentMode::Ephemeral {
            method.write_line(format!(
                "return new {class_name}({}, {}, {}{});",
                names.parameters,
                names.phantom_id,
                names.agent_config,
                self.external_public_constructor_args(&names)
            ));
        } else {
            self.write_create_agent_call(&mut method, config_var, &names.agent_config, &names);
            method.write_line(format!(
                "return new {class_name}({}, {}, {}.agentId{});",
                names.parameters,
                names.phantom_id,
                names.create_response,
                self.external_public_constructor_args(&names)
            ));
        }

        Ok(())
    }

    fn external_constructor_names(
        &self,
        local_configs: &[&AgentConfigDeclarationSchema],
    ) -> anyhow::Result<ExternalConstructorNames> {
        let mut naming = ParameterNaming::new();
        match self.ts_input(&self.agent_type.constructor.input_schema)? {
            TsInput::Params(params) => {
                naming.reserve_many(params.into_iter().map(|(name, _)| name));
            }
            TsInput::Multimodal(_) => naming.reserve(MULTIMODAL_INPUT_NAME),
        }
        let config_parameters = local_configs
            .iter()
            .map(|config| {
                naming.fresh(format!(
                    "config{}",
                    config
                        .path
                        .iter()
                        .map(|part| part.to_upper_camel_case())
                        .collect::<String>()
                ))
            })
            .collect::<Vec<_>>();
        let config_values = local_configs
            .iter()
            .map(|_| naming.fresh("configValue"))
            .collect();
        Ok(ExternalConstructorNames {
            config_parameters,
            config_values,
            parameters: naming.fresh("parameters"),
            public_parameters: naming.fresh("publicParameters"),
            phantom_id: naming.fresh("phantomId"),
            agent_config: naming.fresh("agentConfig"),
            public_config: naming.fresh("publicConfig"),
            config: naming.fresh("__config"),
            create_response: naming.fresh("__createResponse"),
        })
    }

    /// Writes optional config parameters to the method signature
    fn write_config_parameter_list(
        &self,
        writer: &mut TsFunctionWriter<'_>,
        local_configs: &[&AgentConfigDeclarationSchema],
        config_names: &[String],
    ) -> anyhow::Result<()> {
        for (config, param_name) in local_configs.iter().zip(config_names) {
            let param_type = if self.has_external_streams() {
                self.streaming_type_reference(&config.value_type)?
            } else {
                self.type_reference(&config.value_type)?
            };
            writer.param(&format!("{param_name}?"), &param_type);
        }
        Ok(())
    }

    /// Writes code that builds the agentConfig array from optional config params
    fn write_config_encoding(
        &self,
        writer: &mut TsFunctionWriter<'_>,
        local_configs: &[&AgentConfigDeclarationSchema],
        names: &ExternalConstructorNames,
    ) -> anyhow::Result<()> {
        writer.write_line(format!(
            "const {}: base.AgentConfigEntry[] = [];",
            names.agent_config
        ));
        if self.has_external_streams() {
            writer.write_line(format!(
                "const {}: base.AgentConfigEntry[] = [];",
                names.public_config
            ));
        }
        for ((config, param_name), application_name) in local_configs
            .iter()
            .zip(&names.config_parameters)
            .zip(&names.config_values)
        {
            let path = serde_json::to_string(&config.path)?;
            let encoded_value = self.encode_schema_value(param_name, &config.value_type)?;
            let application_value = format!(
                "{}.application({encoded_value})",
                self.public_codec(&config.value_type)
            );
            writer.write_line(format!("if ({param_name} !== undefined) {{"));
            writer.indent();
            writer.write_line(format!("const {application_name} = {application_value};"));
            writer.write_line(format!(
                "{}.push({{ path: {path}, value: {application_name} }});",
                names.agent_config
            ));
            if self.has_external_streams() {
                writer.write_line(format!(
                    "{}.push({{ path: {path}, value: {application_name} }});",
                    names.public_config
                ));
            }
            writer.unindent();
            writer.write_line("}");
        }
        Ok(())
    }

    fn write_public_constructor_parameters(
        &self,
        writer: &mut TsFunctionWriter<'_>,
        names: &ExternalConstructorNames,
    ) -> anyhow::Result<()> {
        if self.has_external_streams() {
            let value = self.encode_public_input_with_stream(
                &self.agent_type.constructor.input_schema,
                "((_value: any) => { throw new Error('constructor streams are unsupported'); })",
                MULTIMODAL_INPUT_NAME,
            )?;
            writer.write_line(format!(
                "const {} = {}.validate({value}, 'none');",
                names.public_parameters,
                self.public_input_codec(&self.agent_type.constructor.input_schema)
            ));
        }
        Ok(())
    }

    fn write_empty_public_config(
        &self,
        writer: &mut TsFunctionWriter<'_>,
        names: &ExternalConstructorNames,
    ) {
        if self.has_external_streams() {
            writer.write_line(format!(
                "const {}: Array<{{ path: string[]; value: base.PublicValue }}> = [];",
                names.public_config
            ));
        }
    }

    fn external_public_constructor_args(&self, names: &ExternalConstructorNames) -> String {
        if self.has_external_streams() {
            format!(", {}, {}", names.public_parameters, names.public_config)
        } else {
            String::new()
        }
    }

    /// Generates a private helper method for getting the global configuration and failing if it is missing
    fn generate_ts_config_getter(&self, writer: &mut TsWriter, config_var: &str) {
        let mut get_config = writer.begin_private_method("__getConfig");
        get_config.result("base.Configuration");
        get_config.write_line(format!("if (!{config_var}) {{"));
        get_config.indent();
        get_config.write_line(format!(
            "  throw new Error(\"{} configuration is not set\");",
            self.agent_type.type_name.0
        ));
        get_config.unindent();
        get_config.write_line("}");
        get_config.write_line(format!("return {};", config_var));
    }

    /// Generates a public getter for the agent's identity
    fn generate_ts_agent_id_getter(&self, writer: &mut TsWriter) {
        writer
            .write_doc("Returns the agent's identity, containing the component ID and agent name.");
        let mut get_agent_id = writer.begin_method("get agentId");
        get_agent_id.result("base.AgentId");
        get_agent_id.write_line("return this._agentId;");
        drop(get_agent_id);
        let mut names = self.external_member_names();
        for method in &self.agent_type.methods {
            names.fresh(self.to_js_ident(&method.name));
        }
        let actor_id_name = names.fresh("actorId");
        let mut getter = writer.begin_method(&format!("get {actor_id_name}"));
        getter.result("base.AgentId");
        getter.write_line("return this.agentId;");
    }

    /// Generates a public static method to access the current configuration
    fn generate_ts_get_configuration(&self, writer: &mut TsWriter, config_var: &str) {
        writer.write_doc("Returns the current configuration, or throws if not configured.");
        let mut get_configuration = writer.begin_static_method("getConfiguration");
        get_configuration.result("base.Configuration");
        get_configuration.write_line(format!("if (!{config_var}) {{"));
        get_configuration.indent();
        get_configuration.write_line(format!(
            "  throw new Error(\"{} configuration is not set\");",
            self.agent_type.type_name.0
        ));
        get_configuration.unindent();
        get_configuration.write_line("}");
        get_configuration.write_line(format!("return {};", config_var));
    }

    /// Generates the remote agent methods
    fn generate_ts_remote_methods(
        &self,
        writer: &mut TsWriter,
        _class_name: &str,
    ) -> anyhow::Result<()> {
        let mut names = self.external_member_names();
        for method_def in &self.agent_type.methods {
            let name = names.fresh(self.to_js_ident(&method_def.name));
            self.generate_ts_remote_method(writer, method_def, &name)?;
        }
        Ok(())
    }

    fn external_member_names(&self) -> ParameterNaming {
        let mut names = ParameterNaming::new();
        names.reserve_many([
            "parameters",
            "phantomId",
            "_agentId",
            "constructor",
            "__getConfig",
            "agentId",
        ]);
        names
    }

    /// Generates a specific remote agent method. Agent methods are exposed the same was as agent-to-agent communication,
    /// instead of a simple method, it is an object which is callable (in that case acting as an async 'invoke and await' call),
    /// but also expose a `trigger` and a `schedule` method.
    fn generate_ts_remote_method(
        &self,
        writer: &mut TsWriter,
        method_def: &AgentMethodSchema,
        member_name: &str,
    ) -> anyhow::Result<()> {
        if method_def.uses_streams(&self.agent_type.schema) {
            return self.generate_ts_streaming_remote_method(writer, method_def, member_name);
        }
        let get_server_config_fn = self.build_get_server_config_fn();
        let get_around_invoke_hook_fn = self.build_get_around_invoke_hook_fn();
        let get_method_request_fn = self.build_get_method_request_fn(method_def);
        let encode_args_fn = self.build_encode_args_fn(method_def)?;
        let decode_result_fn = self.build_decode_result_fn(method_def)?;

        writer.write_doc(&method_def.description);
        writer.declare_field(
            member_name,
            &format!(
                "base.{}<[{}], {}>",
                if self.agent_type.mode == AgentMode::Ephemeral {
                    "EphemeralRemoteMethod"
                } else {
                    "RemoteMethod"
                },
                self.input_type_list(&method_def.input_schema)?,
                self.output_result_type(&method_def.output_schema)?
            ),
            Some(&formatdoc! {"
                base.{}(
                    {},
                    {},
                    {},
                    {},
                    {},
                )
            ",
                if self.agent_type.mode == AgentMode::Ephemeral { "createEphemeralRemoteMethod" } else { "createRemoteMethod" },
                get_server_config_fn.trim(),
                get_around_invoke_hook_fn.trim(),
                get_method_request_fn.trim(),
                encode_args_fn.trim(),
                decode_result_fn.trim(),
            }),
        );

        Ok(())
    }

    fn generate_ts_streaming_remote_method(
        &self,
        writer: &mut TsWriter,
        method: &AgentMethodSchema,
        member_name: &str,
    ) -> anyhow::Result<()> {
        let args = self.streaming_input_type_list(&method.input_schema)?;
        let result = self.streaming_output_result_type(&method.output_schema)?;
        let mut encode = TsAnonymousFunctionWriter::new();
        encode.param("__args", &format!("[{args}]"));
        encode.param("stream", "any");
        self.destructure_args_tuple(
            &mut encode,
            "__args",
            &method.input_schema,
            "__multimodalInput",
        )?;
        encode.write("return ");
        let encoded_input = self.encode_public_input(&method.input_schema, "__multimodalInput")?;
        encode.write_line(format!(
            "{}.validate({encoded_input}, 'provisional');",
            self.public_input_codec(&method.input_schema)
        ));
        let decode_body = match self.ts_output(&method.output_schema)? {
            TsOutput::Unit => "return undefined;".to_string(),
            TsOutput::Single(typ) => {
                let validated = self.validate_public_value("(value as any).value", &typ, "stable");
                let decoded = self.decode_public_value("__validatedResult", &typ)?;
                format!("const __validatedResult = {validated}; return {decoded};")
            }
            TsOutput::Multimodal(cases) => {
                let validated = format!(
                    "{}.validate((value as any).value, 'stable')",
                    self.public_multimodal_codec(&cases)
                );
                let decoded = self.decode_streaming_multimodal("__validatedResult", &cases)?;
                format!("const __validatedResult = {validated}; return {decoded};")
            }
        };
        writer.write_doc(&method.description);
        writer.write_line(format!(
            "readonly {member_name}: base.StreamingRemoteMethod<[{args}], {result}> = base.createStreamingRemoteMethod<[{args}], {result}>(() => this.__getConfig(), () => ({{ application: this.__getConfig().application, environment: this.__getConfig().environment, agentType: {:?}, constructorParameters: this.publicParameters, phantomId: this.phantomId, config: this.publicConfig, method: {:?} }}), {}, (value: any, stream: any) => {{ {decode_body} }});",
            self.agent_type.type_name.0, method.name, encode.build().trim()
        ));
        Ok(())
    }

    fn encode_public_input(
        &self,
        input: &InputSchema,
        multimodal_input: &str,
    ) -> anyhow::Result<String> {
        self.encode_public_input_with_stream(input, "stream", multimodal_input)
    }

    fn encode_public_input_with_stream(
        &self,
        input: &InputSchema,
        stream: &str,
        multimodal_input: &str,
    ) -> anyhow::Result<String> {
        match self.ts_input(input)? {
            TsInput::Params(params) => {
                let fields = user_supplied_fields(input);
                Ok(format!(
                    "({{ kind: 'record', value: {{ fields: [{}] }} }})",
                    fields
                        .iter()
                        .zip(params.iter())
                        .map(|(_, (parameter, typ))| self
                            .encode_public_value_with_stream(parameter, typ, stream))
                        .collect::<anyhow::Result<Vec<_>>>()?
                        .join(", ")
                ))
            }
            TsInput::Multimodal(cases) => {
                let fields = user_supplied_fields(input);
                let [_field] = fields.as_slice() else {
                    anyhow::bail!("multimodal input must have exactly one user-supplied field")
                };
                let arms = cases
                    .iter()
                    .enumerate()
                    .map(|(index, (name, payload))| {
                        Ok(format!(
                            "if (v.type === {name:?}) return {{ kind: 'variant', value: {{ case: {index}, payload: {} }} }};",
                            self.encode_public_value_with_stream("v.value", payload, stream)?
                        ))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(" ");
                let value = format!(
                    "{{ kind: 'list', value: {{ elements: ({multimodal_input}).map((v: any) => {{ {arms} throw new Error(`Unknown multimodal type ${{v.type}}`); }}) }} }}"
                );
                Ok(format!(
                    "({{ kind: 'record', value: {{ fields: [{value}] }} }})"
                ))
            }
        }
    }

    fn encode_public_value_with_stream(
        &self,
        value: &str,
        typ: &SchemaType,
        stream: &str,
    ) -> anyhow::Result<String> {
        if let Some(name) = self.type_naming.type_name_for_type(typ) {
            return Ok(format!("encodePublic{name}({value}, {stream})"));
        }
        self.encode_public_value_body(value, typ, stream)
    }

    fn encode_public_value_body(
        &self,
        value: &str,
        typ: &SchemaType,
        stream: &str,
    ) -> anyhow::Result<String> {
        if unstructured_text_restrictions(self.type_naming.graph(), typ)?.is_some() {
            return Ok(format!("base.UnstructuredText.toSchemaValue({value})"));
        }
        if unstructured_binary_restrictions(self.type_naming.graph(), typ)?.is_some() {
            return Ok(format!("base.UnstructuredBinary.toSchemaValue({value})"));
        }
        Ok(match typ {
            SchemaType::S64 { .. } => format!("({{ kind: 's64', value: ({value}).toString() }})"),
            SchemaType::U64 { .. } => format!("({{ kind: 'u64', value: ({value}).toString() }})"),
            SchemaType::Bool { .. }
            | SchemaType::S8 { .. }
            | SchemaType::S16 { .. }
            | SchemaType::S32 { .. }
            | SchemaType::U8 { .. }
            | SchemaType::U16 { .. }
            | SchemaType::U32 { .. }
            | SchemaType::Char { .. }
            | SchemaType::String { .. }
            | SchemaType::Path { .. }
            | SchemaType::Url { .. }
            | SchemaType::Datetime { .. } => {
                let kind = match typ { SchemaType::Bool { .. } => "bool", SchemaType::S8 { .. } => "s8", SchemaType::S16 { .. } => "s16", SchemaType::S32 { .. } => "s32", SchemaType::U8 { .. } => "u8", SchemaType::U16 { .. } => "u16", SchemaType::U32 { .. } => "u32", SchemaType::Char { .. } => "char", SchemaType::String { .. } => "string", SchemaType::Path { .. } => "path", SchemaType::Url { .. } => "url", SchemaType::Datetime { .. } => "datetime", _ => unreachable!() };
                let payload = match typ { SchemaType::Path { .. } => format!("{{ path: {value} }}"), SchemaType::Url { .. } => format!("{{ url: {value} }}"), SchemaType::Datetime { .. } => format!("{{ value: base.Datetime.toISOString({value}) }}"), _ => value.to_string() };
                format!("({{ kind: '{kind}', value: {payload} }})")
            },
            SchemaType::Uuid { .. } => {
                format!("({{ kind: 'uuid', value: ({value}).toString() }})")
            }
            SchemaType::F32 { .. } | SchemaType::F64 { .. } => format!(
                "((v: number) => ({{ kind: '{}', value: Number.isNaN(v) ? {{ $float: 'nan' }} : v === Number.POSITIVE_INFINITY ? {{ $float: 'positive-infinity' }} : v === Number.NEGATIVE_INFINITY ? {{ $float: 'negative-infinity' }} : v }}))({value})",
                if matches!(typ, SchemaType::F32 { .. }) { "f32" } else { "f64" }
            ),
            SchemaType::Duration { .. } => format!("({{ kind: 'duration', value: {{ nanoseconds: ({value}).toString() }} }})"),
            SchemaType::Quantity { spec, .. } => format!(
                "((q: base.QuantityValue) => ({{ kind: 'quantity', value: {{ mantissa: q.mantissa.toString(), scale: q.scale, unit: q.unit }} }}))({})",
                Self::quantity_unit_guard(value, spec)?
            ),
            SchemaType::List { element, .. } | SchemaType::FixedList { element, .. } => format!(
                "({{ kind: '{}', value: {{ elements: Array.from({value} as Iterable<any>).map((item: any) => {}) }} }})",
                if matches!(typ, SchemaType::List { .. }) { "list" } else { "fixed-list" },
                self.encode_public_value_with_stream("item", element, stream)?
            ),
            SchemaType::Tuple { elements, .. } => format!(
                "({{ kind: 'tuple', value: {{ elements: [{}] }} }})",
                elements
                    .iter()
                    .enumerate()
                    .map(|(i, t)| self.encode_public_value_with_stream(
                        &format!("{value}[{i}]"),
                        t,
                        stream
                    ))
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(", ")
            ),
            SchemaType::Record { fields, .. } => format!(
                "({{ kind: 'record', value: {{ fields: [{}] }} }})",
                fields
                    .iter()
                    .zip(self.member_names(fields.iter().map(|f| f.name.as_str())))
                    .map(|(f, n)| self.encode_public_value_with_stream(&format!("{value}.{n}"), &f.body, stream))
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(", ")
            ),
            SchemaType::Option { inner, .. } => format!(
                "({{ kind: 'option', value: {{ inner: {value} === undefined ? null : {} }} }})",
                self.encode_public_value_with_stream(value, inner, stream)?
            ),
            SchemaType::Stream {
                inner: Some(element),
                ..
            } => {
                let wire_kind = match self.resolve_ref(element) {
                    SchemaType::U8 { .. } => "u8",
                    SchemaType::Binary { .. } => "binary",
                    _ => "json",
                };
                let encoded = self.encode_public_value_with_stream("item", element, stream)?;
                let encoded = self.validate_public_value(&encoded, element, "provisional");
                format!(
                    "({stream})({value}, (item: any) => {encoded}, {:?})",
                    wire_kind
                )
            }
            SchemaType::Binary { .. } => format!("({{ kind: 'binary', value: {{ bytes: Array.from(({value}).bytes), ...(({value}).mimeType !== undefined ? {{ mimeType: ({value}).mimeType }} : {{}}) }} }})"),
            SchemaType::Text { .. } => format!("({{ kind: 'text', value: {value} }})"),
            SchemaType::Map {
                key, value: val, ..
            } => format!(
                "({{ kind: 'map', value: {{ entries: Array.from(({value} as Map<any,any>).entries()).map(([key,val]) => [{}, {}]) }} }})",
                self.encode_public_value_with_stream("key", key, stream)?,
                self.encode_public_value_with_stream("val", val, stream)?
            ),
            SchemaType::Enum { cases, .. } => format!("((v:any) => {{ const caseIndex = [{}].indexOf(v); if (caseIndex < 0) throw new Error('unknown enum'); return {{ kind: 'enum', value: {{ case: caseIndex }} }}; }})({value})", cases.iter().map(|case| format!("{case:?}")).collect::<Vec<_>>().join(",")),
            SchemaType::Flags { flags, .. } => {
                let names = self.member_names(flags.iter().map(String::as_str));
                format!(
                    "({{ kind: 'flags', value: {{ bits: [{}].map((entry: [string, string]) => ({value} as any)[entry[1]] === true) }} }})",
                    flags
                        .iter()
                        .zip(names)
                        .map(|(wire, member)| Ok(format!(
                            "[{}, {}]",
                            serde_json::to_string(wire)?,
                            serde_json::to_string(&member)?
                        )))
                        .collect::<anyhow::Result<Vec<_>>>()?
                        .join(",")
                )
            }
            SchemaType::Variant { cases, .. } => format!(
                "((v:any) => {{ {} throw new Error('unknown variant'); }})({value})",
                cases
                    .iter()
                    .map(|c| Ok(match &c.payload {
                        Some(t) => format!(
                            "if(v.tag === {:?}) return {{ kind: 'variant', value: {{ case: {}, payload: {} }} }};",
                            c.name, cases.iter().position(|candidate| candidate.name == c.name).unwrap(),
                            self.encode_public_value_with_stream("v.val", t, stream)?
                        ),
                        None => format!(
                            "if(v.tag === {:?}) return {{ kind: 'variant', value: {{ case: {} }} }};",
                            c.name, cases.iter().position(|candidate| candidate.name == c.name).unwrap()
                        ),
                    }))
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(" ")
            ),
            SchemaType::Result { spec, .. } => {
                let ok = spec
                    .ok
                    .as_deref()
                    .map(|t| self.encode_public_value_with_stream("v.ok", t, stream))
                    .transpose()?;
                let err = spec
                    .err
                    .as_deref()
                    .map(|t| self.encode_public_value_with_stream("v.err", t, stream))
                    .transpose()?;
                format!(
                    "((v:any) => ({{ kind: 'result', value: 'ok' in v ? {{ tag: 'ok', value: {} }} : {{ tag: 'err', value: {} }} }}))({value})",
                    ok.unwrap_or_else(|| "null".to_string()),
                    err.unwrap_or_else(|| "null".to_string())
                )
            }
            SchemaType::Union { spec, .. } => format!(
                "((v:any) => {{ {} throw new Error('unknown union'); }})({value})",
                spec.branches
                    .iter()
                    .map(|b| Ok(format!(
                        "if(v.tag === {:?}) return {{ kind: 'union', value: {{ tag: {:?}, body: {} }} }};",
                        b.tag,
                        b.tag,
                        self.encode_public_value_with_stream("v.val", &b.body, stream)?
                    )))
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(" ")
            ),
            SchemaType::Ref { id, .. } => {
                let definition = self
                    .type_naming
                    .graph()
                    .lookup(id)
                    .ok_or_else(|| anyhow!("missing public schema ref {id}"))?;
                self.encode_public_value_with_stream(value, &definition.body, stream)?
            }
            other => anyhow::bail!("unsupported public streaming value: {other:?}"),
        })
    }

    fn decode_public_value(&self, value: &str, typ: &SchemaType) -> anyhow::Result<String> {
        if let Some(name) = self.type_naming.type_name_for_type(typ) {
            return Ok(format!("decodePublic{name}({value}, stream)"));
        }
        self.decode_public_value_body(value, typ)
    }

    fn decode_public_value_body(&self, value: &str, typ: &SchemaType) -> anyhow::Result<String> {
        if let Some(restrictions) = unstructured_text_restrictions(self.type_naming.graph(), typ)? {
            return Ok(format!(
                "base.UnstructuredText.fromSchemaValue('value', {value}, [{}])",
                Self::text_restriction_codes(restrictions)
            ));
        }
        if let Some(restrictions) = unstructured_binary_restrictions(self.type_naming.graph(), typ)?
        {
            return Ok(format!(
                "base.UnstructuredBinary.fromSchemaValue('value', {value}, [{}])",
                Self::binary_restriction_mimes(restrictions)
            ));
        }
        Ok(match typ {
            SchemaType::S64 { .. } | SchemaType::U64 { .. } => {
                format!("BigInt(({value} as any).value)")
            }
            SchemaType::Stream {
                inner: Some(element),
                ..
            } => {
                let wire_kind = match self.resolve_ref(element) {
                    SchemaType::U8 { .. } => "u8",
                    SchemaType::Binary { .. } => "binary",
                    _ => "json",
                };
                let validated = self.validate_public_value("item", element, "stable");
                let decoded = self.decode_public_value("__validatedItem", element)?;
                format!(
                    "stream(({value} as any).value.streamToken, (item:any) => {{ const __validatedItem = {validated}; return {decoded}; }}, {:?}, {:?})",
                    format!("{element:?}"),
                    wire_kind
                )
            }
            SchemaType::List { element, .. } | SchemaType::FixedList { element, .. }
                if matches!(**element, SchemaType::U8 { .. }) =>
            {
                format!(
                    "Uint8Array.from(({value} as any).value.elements, (item:any) => {})",
                    self.decode_public_value("item", element)?
                )
            }
            SchemaType::List { element, .. } | SchemaType::FixedList { element, .. } => format!(
                "({value} as any).value.elements.map((item:any) => {})",
                self.decode_public_value("item", element)?
            ),
            SchemaType::Record { fields, .. } => format!(
                "({{{}}})",
                fields
                    .iter()
                    .zip(self.member_names(fields.iter().map(|f| f.name.as_str())))
                    .map(|(f, n)| Ok(format!(
                        "{n}: {}",
                        self.decode_public_value(
                            &format!(
                                "({value} as any).value.fields[{}]",
                                fields
                                    .iter()
                                    .position(|candidate| candidate.name == f.name)
                                    .unwrap()
                            ),
                            &f.body
                        )?
                    )))
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(", ")
            ),
            SchemaType::Tuple { elements, .. } => format!(
                "[{}]",
                elements
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        self.decode_public_value(
                            &format!("({value} as any).value.elements[{i}]"),
                            t,
                        )
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(", ")
            ),
            SchemaType::Option { inner, .. } => format!(
                "(({value} as any).value.inner === null ? undefined : {})",
                self.decode_public_value(&format!("({value} as any).value.inner"), inner)?
            ),
            SchemaType::Binary { .. } => format!(
                "({{ bytes: Uint8Array.from(({value} as any).value.bytes), mimeType: ({value} as any).value.mimeType }})"
            ),
            SchemaType::Duration { .. } => format!("BigInt(({value} as any).value.nanoseconds)"),
            SchemaType::Quantity { spec, .. } => Self::quantity_unit_guard(
                &format!(
                    "({{ mantissa: BigInt(({value} as any).value.mantissa), scale: ({value} as any).value.scale as number, unit: ({value} as any).value.unit as string }})"
                ),
                spec,
            )?,
            SchemaType::Map {
                key, value: val, ..
            } => format!(
                "new Map(({value} as any).value.entries.map(([key,val]: any[]) => [{},{}]))",
                self.decode_public_value("key", key)?,
                self.decode_public_value("val", val)?
            ),
            SchemaType::Variant { cases, .. } => format!(
                "((v:any) => {{ {} throw new Error('unknown variant'); }})({value})",
                cases
                    .iter()
                    .map(|case| Ok(match &case.payload {
                        Some(payload) => format!(
                            "if(v.value.case === {}) return {{ tag: {:?}, val: {} }};",
                            cases
                                .iter()
                                .position(|candidate| candidate.name == case.name)
                                .unwrap(),
                            case.name,
                            self.decode_public_value("v.value.payload", payload)?
                        ),
                        None => format!(
                            "if(v.value.case === {}) return {{ tag: {:?} }};",
                            cases
                                .iter()
                                .position(|candidate| candidate.name == case.name)
                                .unwrap(),
                            case.name
                        ),
                    }))
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(" ")
            ),
            SchemaType::Result { spec, .. } => {
                let ok = spec
                    .ok
                    .as_deref()
                    .map(|typ| self.decode_public_value("v.value.value", typ))
                    .transpose()?;
                let err = spec
                    .err
                    .as_deref()
                    .map(|typ| self.decode_public_value("v.value.value", typ))
                    .transpose()?;
                format!(
                    "((v:any) => v.value.tag === 'ok' ? {{ ok: {} }} : {{ err: {} }})({value})",
                    ok.unwrap_or_else(|| "undefined".to_string()),
                    err.unwrap_or_else(|| "undefined".to_string())
                )
            }
            SchemaType::Union { spec, .. } => format!(
                "((v:any) => {{ {} throw new Error('unknown union'); }})({value})",
                spec.branches
                    .iter()
                    .map(|branch| Ok(format!(
                        "if(v.value.tag === {:?}) return {{ tag: {:?}, val: {} }};",
                        branch.tag,
                        branch.tag,
                        self.decode_public_value("v.value.body", &branch.body)?
                    )))
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(" ")
            ),
            SchemaType::Flags { flags, .. } => format!(
                "({{{}}})",
                flags
                    .iter()
                    .zip(self.member_names(flags.iter().map(String::as_str)))
                    .map(|(wire, member)| Ok(format!(
                        "{member}: ({value} as any).value.bits[{}] === true",
                        flags
                            .iter()
                            .position(|candidate| candidate == wire)
                            .unwrap()
                    )))
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(", ")
            ),
            SchemaType::F32 { .. } | SchemaType::F64 { .. } => format!(
                "((n: any): number => typeof n.value === 'number' ? n.value : n.value.$float === 'nan' ? Number.NaN : n.value.$float === 'positive-infinity' ? Number.POSITIVE_INFINITY : Number.NEGATIVE_INFINITY)({value})"
            ),
            SchemaType::Bool { .. } => format!("(({value} as any).value as boolean)"),
            SchemaType::S8 { .. }
            | SchemaType::S16 { .. }
            | SchemaType::S32 { .. }
            | SchemaType::U8 { .. }
            | SchemaType::U16 { .. }
            | SchemaType::U32 { .. } => format!("(({value} as any).value as number)"),
            SchemaType::Char { .. } | SchemaType::String { .. } => {
                format!("(({value} as any).value as string)")
            }
            SchemaType::Path { .. } => format!("(({value} as any).value.path as string)"),
            SchemaType::Url { .. } => format!("(({value} as any).value.url as string)"),
            SchemaType::Uuid { .. } => {
                format!("base.Uuid.parse(({value} as any).value as string)")
            }
            SchemaType::Datetime { .. } => {
                format!("base.Datetime.parse(({value} as any).value.value as string)")
            }
            SchemaType::Text { .. } => format!("(({value} as any).value as base.AgentText)"),
            SchemaType::Enum { cases, .. } => format!(
                "((v: any) => {{ {} throw new Error('unknown enum'); }})(({value} as any).value.case)",
                cases
                    .iter()
                    .enumerate()
                    .map(|(index, case)| format!("if(v === {index}) return {case:?} as const;"))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            SchemaType::Ref { id, .. } => {
                let definition = self
                    .type_naming
                    .graph()
                    .lookup(id)
                    .ok_or_else(|| anyhow!("missing public schema ref {id}"))?;
                self.decode_public_value(value, &definition.body)?
            }
            other => anyhow::bail!("unsupported public streaming decode: {other:?}"),
        })
    }

    fn decode_streaming_multimodal(
        &self,
        value: &str,
        cases: &[(String, SchemaType)],
    ) -> anyhow::Result<String> {
        let arms = cases
            .iter()
            .enumerate()
            .map(|(index, (name, payload))| {
                Ok(format!(
                    "if (item.value.case === {index}) return {{ type: {name:?} as const, value: {} }};",
                    self.decode_public_value("item.value.payload", payload)?
                ))
            })
            .collect::<anyhow::Result<Vec<_>>>()?
            .join(" ");
        Ok(format!(
            "({value} as any).value.elements.map((item: any) => {{ {arms} throw new Error(`Unknown multimodal case index: ${{item.value.case}}`); }})"
        ))
    }

    /// Builds the function that extracts the configured server for the remote method implementation
    fn build_get_server_config_fn(&self) -> String {
        let mut get_server_config = TsAnonymousFunctionWriter::new();
        get_server_config.write_line("return this.__getConfig().server;");
        get_server_config.build()
    }

    /// Builds the function that extracts the configured around invoke hook for the remote method implementation
    fn build_get_around_invoke_hook_fn(&self) -> String {
        let mut get_server_config = TsAnonymousFunctionWriter::new();
        get_server_config.write_line("return this.__getConfig().aroundInvokeHook;");
        get_server_config.build()
    }

    /// Builds the function that constructs the base invocation request, with no method parameters set yet
    fn build_get_method_request_fn(&self, method_def: &AgentMethodSchema) -> String {
        let mut get_method_request = TsAnonymousFunctionWriter::new();
        get_method_request.write_line("return {");
        get_method_request.indent();
        get_method_request.write_line("appName: this.__getConfig().application,");
        get_method_request.write_line("envName: this.__getConfig().environment,");
        get_method_request.write_line(format!(
            "agentTypeName: \"{}\",",
            self.agent_type.type_name.0
        ));
        get_method_request.write_line("parameters: this.parameters,");
        get_method_request.write_line("phantomId: this.phantomId,");
        if self.agent_type.mode == AgentMode::Ephemeral {
            get_method_request.write_line("config: this.#agentConfig,");
        }
        get_method_request.write_line(format!("methodName: \"{}\",", method_def.name));
        get_method_request.write_line("mode: \"await\",");
        get_method_request
            .write_line("methodParameters: { kind: 'record', value: { fields: [] } }");
        get_method_request.unindent();
        get_method_request.write_line("};");
        get_method_request.build()
    }

    /// Builds the function that takes the method's parameters and encodes them into a SchemaValue,
    /// to be injected into the invocation request
    pub(crate) fn build_encode_args_fn(
        &self,
        method_def: &AgentMethodSchema,
    ) -> anyhow::Result<String> {
        let mut parameter_naming = ParameterNaming::new();
        match self.ts_input(&method_def.input_schema)? {
            TsInput::Params(params) => {
                parameter_naming.reserve_many(params.iter().map(|(name, _)| name.clone()));
            }
            TsInput::Multimodal(_) => parameter_naming.reserve(MULTIMODAL_INPUT_NAME),
        }

        let args_tuple_name = parameter_naming.fresh("__args");
        let multimodal_input_name = parameter_naming.fresh("__multimodalInput");
        let method_parameters_name = parameter_naming.fresh("__methodParameters");

        let mut encode_args = TsAnonymousFunctionWriter::new();
        encode_args.param(
            &args_tuple_name,
            &format!("[{}]", self.input_type_list(&method_def.input_schema)?),
        );
        self.destructure_args_tuple(
            &mut encode_args,
            &args_tuple_name,
            &method_def.input_schema,
            &multimodal_input_name,
        )?;
        let schema_value_type = "base.SchemaValue";
        encode_args.write_line(format!(
            "const {method_parameters_name}: {schema_value_type} = "
        ));
        self.write_encode_input_record(
            &mut encode_args,
            &method_def.input_schema,
            &multimodal_input_name,
        )?;
        encode_args.write_line(format!("return {method_parameters_name};"));
        Ok(encode_args.build())
    }

    /// Builds the function that takes the invocation API's result `TypedSchemaValue` and decodes it
    /// to the function's expected return type
    fn build_decode_result_fn(&self, method_def: &AgentMethodSchema) -> anyhow::Result<String> {
        let mut decode_result = TsAnonymousFunctionWriter::new();
        decode_result.param("result", "base.AgentInvocationResult");
        self.write_decode_output(
            &mut decode_result,
            &method_def.output_schema,
            "result.result",
        )?;
        Ok(decode_result.build())
    }

    /// Generates the global function to set the client's configuration
    fn generate_ts_configure_function(&self, writer: &mut TsWriter, config_var: &str) {
        writer.write_doc("Sets the global configuration for this agent client");
        let mut configure = writer.begin_export_function("configure");
        configure.param("config", "base.Configuration");
        configure.write_line(format!("{} = config;", config_var));
    }

    /// Generates an encode function mapping a TypeScript value of the named type
    /// to its schema-native `SchemaValue` wire form.
    fn generate_ts_schema_type_encode(
        &self,
        writer: &mut TsWriter,
        ts_name: &TypeScriptTypeName,
        typ: &SchemaType,
    ) -> anyhow::Result<()> {
        let encode_fn_name = format!("encode{ts_name}");

        let mut func = writer.begin_function(&encode_fn_name);
        func.param("value", ts_name.as_str());
        func.result("base.SchemaValue");

        // Encode the actual structure, not delegate to itself: resolve through
        // `Ref` and emit the body shape directly via the `_body` builder, which
        // skips the named-type lookup that would otherwise map back here.
        let inner_typ = self.resolve_ref(typ);
        let body = self.encode_schema_value_body("value", inner_typ)?;
        func.write_line(format!("return {body};"));

        Ok(())
    }

    /// Generates a decode function mapping a schema-native `SchemaValue` wire
    /// value back to a TypeScript value of the named type.
    fn generate_ts_schema_type_decode(
        &self,
        writer: &mut TsWriter,
        ts_name: &TypeScriptTypeName,
        typ: &SchemaType,
    ) -> anyhow::Result<()> {
        let decode_fn_name = format!("decode{ts_name}");

        let mut func = writer.begin_function(&decode_fn_name);
        func.param("value", "base.SchemaValue");
        func.result(ts_name.as_str());

        // Decode the actual structure, not delegate to itself: resolve through
        // `Ref` and emit the body shape directly via the `_body` builder, which
        // skips the named-type lookup that would otherwise map back here.
        let inner_typ = self.resolve_ref(typ);
        let body = self.decode_schema_value_body("value", inner_typ)?;
        func.write_line(format!("return {body};"));

        Ok(())
    }

    /// Writes an exported type definition
    fn generate_ts_schema_type_def(
        &self,
        writer: &mut TsWriter,
        ts_name: &TypeScriptTypeName,
        typ: &SchemaType,
    ) -> anyhow::Result<()> {
        let def = self.type_definition(typ)?;
        writer.export_type(ts_name, &def);
        Ok(())
    }

    /// Writes a `return <list>.value.elements.map(...)` statement reconstructing
    /// a multimodal TS array from a `list<variant<…>>` `SchemaValue` referenced
    /// by `list_expr` (variant case index → modality name).
    fn write_decode_multimodal_list<W: FunctionWriter>(
        &self,
        writer: &mut W,
        cases: &[(String, SchemaType)],
        list_expr: &str,
    ) -> anyhow::Result<()> {
        let discriminator = if self.mode == TypeScriptBridgeMode::GuestWasmRpc {
            "tag"
        } else {
            "kind"
        };
        let elements = if self.mode == TypeScriptBridgeMode::GuestWasmRpc {
            "elements"
        } else {
            "value.elements"
        };
        let case_index = if self.mode == TypeScriptBridgeMode::GuestWasmRpc {
            "caseIndex"
        } else {
            "value.case"
        };
        let payload = if self.mode == TypeScriptBridgeMode::GuestWasmRpc {
            "payload"
        } else {
            "value.payload"
        };
        writer.write_line(format!("if ({list_expr}.{discriminator} !== 'list') {{"));
        writer.indent();
        writer.write_line(format!(
            "throw new Error(`Invalid value. Expected a multimodal list value, got ${{{list_expr}.{discriminator}}}`);"
        ));
        writer.unindent();
        writer.write_line("}");
        writer.write_line(format!(
            "return {list_expr}.{elements}.map((item: any) => {{"
        ));
        writer.indent();
        for (idx, (name, schema)) in cases.iter().enumerate() {
            let if_or_else = if idx == 0 { "if" } else { "else if" };
            writer.write_line(format!("{if_or_else} (item.{case_index} === {idx}) {{"));
            writer.indent();
            let decoded = self.decode_schema_value(&format!("item.{payload}"), schema)?;
            writer.write_line(format!(
                "return {{ type: '{name}' as const, value: {decoded} }};"
            ));
            writer.unindent();
            writer.write_line("}");
        }
        writer.write_line(format!(
            "throw new Error(`Unknown multimodal case index: ${{item.{case_index}}}`);"
        ));
        writer.unindent();
        writer.write_line("});");
        Ok(())
    }

    /// Writes a `return` statement that decodes the method's output
    /// `TypedSchemaValue` (`{ value: SchemaValue }`, referenced by `typed_expr`)
    /// into the TS return value. The output wire is the bare value the server
    /// pairs with the method output schema: a single value inline, a multimodal
    /// `list<variant<…>>`, or nothing (unit).
    fn write_decode_output<W: FunctionWriter>(
        &self,
        writer: &mut W,
        output: &OutputSchema,
        typed_expr: &str,
    ) -> anyhow::Result<()> {
        match self.ts_output(output)? {
            TsOutput::Unit => {
                writer.write_line("return;");
                Ok(())
            }
            other => {
                writer.write_line(format!("const __out = {typed_expr};"));
                writer.write_line("if (!__out) {");
                writer.indent();
                writer.write_line("throw new Error('Invalid result value: missing result value');");
                writer.unindent();
                writer.write_line("}");
                let schema_value_type = "base.SchemaValue";
                match other {
                    TsOutput::Unit => unreachable!(),
                    TsOutput::Single(schema) => {
                        if self.mode == TypeScriptBridgeMode::ExternalRest
                            && Self::external_application_eligible(&schema)
                        {
                            writer.write_line(format!(
                                "const __application: any = {}.application(__out.value);",
                                self.public_codec(&schema)
                            ));
                            writer.write_line(format!(
                                "return {};",
                                self.decode_application("__application", &schema)?
                            ));
                            return Ok(());
                        }
                        if self.mode == TypeScriptBridgeMode::ExternalRest {
                            writer.write_line(format!(
                                "const __outValue: {schema_value_type} = {}.validate(__out.value, 'none') as {schema_value_type};",
                                self.public_codec(&schema)
                            ));
                        } else {
                            writer.write_line(format!(
                                "const __outValue: {schema_value_type} = __out.value;"
                            ));
                        }
                        let decoded = self.decode_schema_value("__outValue", &schema)?;
                        writer.write_line(format!("return {decoded};"));
                    }
                    TsOutput::Multimodal(cases) => {
                        if self.mode == TypeScriptBridgeMode::ExternalRest {
                            writer.write_line(format!(
                                "const __outValue: {schema_value_type} = {}.validate(__out.value, 'none') as {schema_value_type};",
                                self.public_multimodal_codec(&cases)
                            ));
                        } else {
                            writer.write_line(format!(
                                "const __outValue: {schema_value_type} = __out.value;"
                            ));
                        }
                        self.write_decode_multimodal_list(writer, &cases, "__outValue")?;
                    }
                }
                Ok(())
            }
        }
    }

    fn external_application_eligible(typ: &SchemaType) -> bool {
        match typ {
            SchemaType::F32 { .. } | SchemaType::F64 { .. } => false,
            SchemaType::List { element, .. } => Self::external_application_eligible(element),
            SchemaType::Record { fields, .. } => fields
                .iter()
                .all(|field| Self::external_application_eligible(&field.body)),
            _ => Self::guest_wire_scalar(typ).is_some(),
        }
    }

    fn decode_application(&self, value: &str, typ: &SchemaType) -> anyhow::Result<String> {
        Ok(match typ {
            SchemaType::S64 { .. } | SchemaType::U64 { .. } => format!("BigInt({value})"),
            SchemaType::List { element, .. } if matches!(**element, SchemaType::U8 { .. }) => {
                format!("new Uint8Array({value})")
            }
            SchemaType::List { element, .. } => {
                let item = self.decode_application("__item", element)?;
                if item == "__item" {
                    value.to_string()
                } else {
                    format!("{value}.map((__item: any) => ({item}))")
                }
            }
            SchemaType::Record { fields, .. } => {
                let mut identity = true;
                let fields = fields
                    .iter()
                    .zip(self.member_names(fields.iter().map(|field| field.name.as_str())))
                    .map(|(field, name)| {
                        let source = format!("{value}[{}]", serde_json::to_string(&field.name)?);
                        let decoded = self.decode_application(&source, &field.body)?;
                        identity &= name == field.name && decoded == source;
                        Ok(format!("{name}: {decoded}"))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                if identity {
                    value.to_string()
                } else {
                    format!("({{ {} }})", fields.join(", "))
                }
            }
            _ => value.to_string(),
        })
    }

    /// Writes a `return` statement that decodes the input `record` `SchemaValue`
    /// (referenced by `value_expr`) back into the TS argument list. Only used by
    /// the generated test harness (the inverse of `write_encode_input_record`).
    fn write_decode_input<W: FunctionWriter>(
        &self,
        writer: &mut W,
        input: &InputSchema,
        value_expr: &str,
    ) -> anyhow::Result<()> {
        writer.write_line(format!("const __rec: base.SchemaValue = {value_expr};"));
        let discriminator = if self.mode == TypeScriptBridgeMode::GuestWasmRpc {
            "tag"
        } else {
            "kind"
        };
        let fields = if self.mode == TypeScriptBridgeMode::GuestWasmRpc {
            "fields"
        } else {
            "value.fields"
        };
        writer.write_line(format!("if (__rec.{discriminator} !== 'record') {{"));
        writer.indent();
        writer.write_line(
            format!("throw new Error(`Invalid input value. Expected a record value, got ${{__rec.{discriminator}}}`);")
        );
        writer.unindent();
        writer.write_line("}");
        match self.ts_input(input)? {
            TsInput::Params(params) => {
                writer.write_line("return [");
                writer.indent();
                for (idx, (_, schema)) in params.iter().enumerate() {
                    let elem = format!("__rec.{fields}[{idx}]");
                    let decoded = self.decode_schema_value(&elem, schema)?;
                    writer.write_line(format!("{decoded},"));
                }
                writer.unindent();
                writer.write_line("];");
            }
            TsInput::Multimodal(cases) => {
                writer.write_line(format!(
                    "const __parts: base.SchemaValue = __rec.{fields}[0];"
                ));
                self.write_decode_multimodal_list(writer, &cases, "__parts")?;
            }
        }
        Ok(())
    }

    /// Destructures the function arguments coming in `tuple` as a TypeScript tuple
    fn destructure_args_tuple<Target: FunctionWriter>(
        &self,
        writer: &mut Target,
        tuple: &str,
        input: &InputSchema,
        multimodal_input_name: &str,
    ) -> anyhow::Result<()> {
        match self.ts_input(input)? {
            TsInput::Params(params) => {
                let param_names: Vec<String> =
                    params.iter().map(|(name, _)| name.clone()).collect();
                writer.write_line(format!("const [{}] = {};", param_names.join(", "), tuple));
                Ok(())
            }
            TsInput::Multimodal(_) => {
                // For multimodal input, extract the array from the args tuple
                writer.write_line(format!("const {multimodal_input_name} = {tuple}[0];"));
                Ok(())
            }
        }
    }

    /// Writes the `{ kind: 'list', value: { elements: <input>.map(...) } }`
    /// expression for a multimodal value, mapping each TS `{ type, value }`
    /// element to a `variant` `SchemaValue` whose case index is the modality's
    /// position in the schema (matching the server's `parts` `list<variant<…>>`).
    /// `terminator` is appended after the closing braces (`,` inside a field
    /// list, `;` as a statement value).
    fn write_multimodal_list_expr<Target: FunctionWriter>(
        &self,
        writer: &mut Target,
        cases: &[(String, SchemaType)],
        multimodal_input_name: &str,
        terminator: &str,
    ) -> anyhow::Result<()> {
        let (list_open, variant_open, variant_close, list_close) =
            if self.mode == TypeScriptBridgeMode::GuestWasmRpc {
                (
                    "{ tag: 'list', elements: ",
                    "{ tag: 'variant', caseIndex: ",
                    " }",
                    " }",
                )
            } else {
                (
                    "{ kind: 'list', value: { elements: ",
                    "{ kind: 'variant', value: { case: ",
                    " } }",
                    " } }",
                )
            };
        writer.write_line(format!(
            "{list_open}{multimodal_input_name}.map((item: any) => {{"
        ));
        writer.indent();
        for (idx, (name, schema)) in cases.iter().enumerate() {
            let if_or_else = if idx == 0 { "if" } else { "else if" };
            writer.write_line(format!("{if_or_else} (item.type === '{name}') {{"));
            writer.indent();
            let payload_expr = self.encode_schema_value("item.value", schema)?;
            writer.write_line(format!(
                "return {variant_open}{idx}, payload: {payload_expr}{variant_close};"
            ));
            writer.unindent();
            writer.write_line("}");
        }
        writer.write_line("throw new Error(`Unknown multimodal type: ${item.type}`);");
        writer.unindent();
        writer.write_line(format!("}}){list_close}{terminator}"));
        Ok(())
    }

    /// Encodes the declared input parameters into a schema-native `record`
    /// `SchemaValue` whose fields are the parameters in declaration order, as
    /// expected by the server's `json_input_schema_value_to_typed_schema_value`.
    /// Multimodal input is a single `parts` field of type `list<variant<…>>`.
    pub(crate) fn write_encode_input_record<Target: FunctionWriter>(
        &self,
        writer: &mut Target,
        input: &InputSchema,
        multimodal_input_name: &str,
    ) -> anyhow::Result<()> {
        writer.indent();
        writer.write_line(if self.mode == TypeScriptBridgeMode::GuestWasmRpc {
            "base.withCapabilityAdoptionTransaction((): base.SchemaValue => ({ tag: 'record', fields: ["
        } else {
            "{ kind: 'record', value: { fields: ["
        });
        writer.indent();
        match self.ts_input(input)? {
            TsInput::Params(params) => {
                for (name, schema) in &params {
                    let field_expr = self.encode_schema_value(name, schema)?;
                    writer.write_line(format!("{field_expr},"));
                }
            }
            TsInput::Multimodal(cases) => {
                self.write_multimodal_list_expr(writer, &cases, multimodal_input_name, ",")?;
            }
        }
        writer.unindent();
        writer.write_line(if self.mode == TypeScriptBridgeMode::GuestWasmRpc {
            "] }));"
        } else {
            "] } };"
        });
        writer.unindent();
        Ok(())
    }

    /// Encodes a method's return value into the bare output `SchemaValue` that
    /// the server pairs with the method's output schema (single value inline or
    /// a multimodal `list<variant<…>>`). Only used by the generated test
    /// harness; the unit case is handled by the caller. `value_var` holds the
    /// TS return value.
    fn write_encode_output_value<Target: FunctionWriter>(
        &self,
        writer: &mut Target,
        output: &OutputSchema,
        value_var: &str,
    ) -> anyhow::Result<()> {
        writer.indent();
        match self.ts_output(output)? {
            TsOutput::Unit => {
                writer.write_line(if self.mode == TypeScriptBridgeMode::GuestWasmRpc {
                    "{ tag: 'tuple', elements: [] };"
                } else {
                    "{ kind: 'tuple', value: { elements: [] } };"
                });
            }
            TsOutput::Single(schema) => {
                let value_expr = self.encode_schema_value(value_var, &schema)?;
                writer.write_line(format!("{value_expr};"));
            }
            TsOutput::Multimodal(cases) => {
                self.write_multimodal_list_expr(writer, &cases, value_var, ";")?;
            }
        }
        writer.unindent();
        Ok(())
    }

    /// Decodes a schema-native `SchemaValue` wire value (`value`) into a TS
    /// value of the given [`SchemaType`]. Named types delegate to their
    /// generated `decode<Name>` function; everything else is decoded inline.
    pub(crate) fn decode_schema_value(
        &self,
        value: &str,
        typ: &SchemaType,
    ) -> anyhow::Result<String> {
        if let Some(name) = self.type_naming.type_name_for_type(typ) {
            return Ok(format!("decode{}({})", name, value));
        }
        self.decode_schema_value_body(value, typ)
    }

    fn decode_guest_schema_value_body(
        &self,
        value: &str,
        typ: &SchemaType,
    ) -> anyhow::Result<String> {
        if let Some(restrictions) = unstructured_text_restrictions(self.type_naming.graph(), typ)? {
            let text_type = self.unstructured_text_type(restrictions);
            return Ok(format!(
                "((n: any): {text_type} => (n.caseIndex === 0 ? base.UnstructuredText.fromInline(n.payload.text, n.payload.language) : base.UnstructuredText.fromUrl(n.payload.value)) as {text_type})(({value} as any))"
            ));
        }
        if let Some(restrictions) = unstructured_binary_restrictions(self.type_naming.graph(), typ)?
        {
            let binary_type = self.unstructured_binary_type(restrictions);
            return Ok(format!(
                "((n: any): {binary_type} => (n.caseIndex === 0 ? base.UnstructuredBinary.fromInline(n.payload.bytes, n.payload.mimeType) : base.UnstructuredBinary.fromUrl(n.payload.value)) as {binary_type})(({value} as any))"
            ));
        }
        let rendered = match typ {
            SchemaType::String { .. } | SchemaType::Char { .. } => {
                format!("((n: any) => n.value as string)({value})")
            }
            SchemaType::S64 { .. } | SchemaType::U64 { .. } => {
                format!("((n: any) => n.value as bigint)({value})")
            }
            SchemaType::F64 { .. }
            | SchemaType::F32 { .. }
            | SchemaType::U32 { .. }
            | SchemaType::S32 { .. }
            | SchemaType::U16 { .. }
            | SchemaType::S16 { .. }
            | SchemaType::U8 { .. }
            | SchemaType::S8 { .. } => format!("((n: any) => n.value as number)({value})"),
            SchemaType::Bool { .. } => format!("((n: any) => n.value as boolean)({value})"),
            SchemaType::Option { inner, .. } => {
                let decode = self.decode_schema_value("n.value", inner)?;
                format!("((n: any) => n.value === undefined ? undefined : {decode})({value})")
            }
            SchemaType::List { element, .. } | SchemaType::FixedList { element, .. } => {
                let decode = self.decode_schema_value("item", element)?;
                if matches!(**element, SchemaType::U8 { .. }) {
                    format!(
                        "((n: any) => new Uint8Array(n.elements.map((item: any) => ({decode}))))({value})"
                    )
                } else {
                    format!("((n: any) => n.elements.map((item: any) => ({decode})))({value})")
                }
            }
            SchemaType::Tuple { elements, .. } => {
                let items = elements
                    .iter()
                    .enumerate()
                    .map(|(i, typ)| self.decode_schema_value(&format!("n.elements[{i}]"), typ))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                format!("((n: any) => [{}])({value})", items.join(", "))
            }
            SchemaType::Record { fields, .. } => {
                let names = self.member_names(fields.iter().map(|field| field.name.as_str()));
                let fields = fields
                    .iter()
                    .zip(names)
                    .enumerate()
                    .map(|(i, (field, name))| {
                        Ok(format!(
                            "{name}: {}",
                            self.decode_schema_value(&format!("n.fields[{i}]"), &field.body)?
                        ))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                format!("((n: any) => ({{ {} }}))({value})", fields.join(", "))
            }
            SchemaType::Enum { cases, .. } => {
                let cases_array = cases
                    .iter()
                    .map(|c| format!("'{c}'"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let cases_union = cases
                    .iter()
                    .map(|c| format!("'{c}'"))
                    .collect::<Vec<_>>()
                    .join(" | ");
                format!(
                    "((n: any) => {{ const __cases = [{cases_array}]; const __i = n.caseIndex; if (__i < 0 || __i >= __cases.length) {{ throw new Error(`Invalid enum case index ${{__i}}`); }} return __cases[__i] as ({cases_union}); }})({value})"
                )
            }
            SchemaType::Flags { flags, .. } => {
                let names = self.member_names(flags.iter().map(String::as_str));
                format!(
                    "((n: any) => ({{ {} }}))({value})",
                    names
                        .iter()
                        .enumerate()
                        .map(|(i, name)| format!("{name}: n.flags[{i}]"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
            SchemaType::Variant { cases, .. } => {
                let arms = cases
                    .iter()
                    .enumerate()
                    .map(|(i, case)| {
                        Ok(match &case.payload {
                            Some(typ) => format!(
                                "if (n.caseIndex === {i}) return {{ tag: '{}', val: {} }};",
                                case.name,
                                self.decode_schema_value("n.payload", typ)?
                            ),
                            None => format!(
                                "if (n.caseIndex === {i}) return {{ tag: '{}' }};",
                                case.name
                            ),
                        })
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                format!(
                    "((n: any) => {{ {} throw new Error(`Unknown variant case index ${{n.caseIndex}}`); }})({value})",
                    arms.join(" ")
                )
            }
            SchemaType::Map {
                key, value: val, ..
            } => format!(
                "((n: any) => new Map(n.entries.map((entry: any) => [{}, {}])))({value})",
                self.decode_schema_value("entry.key", key)?,
                self.decode_schema_value("entry.value", val)?
            ),
            SchemaType::Result { spec, .. } => {
                let (make_ok, make_err) = match &self.guest_result_repr {
                    GuestResultRepr::Sdk => {
                        ("base.Result.ok".to_string(), "base.Result.err".to_string())
                    }
                    GuestResultRepr::Effect(alias) => {
                        (format!("{alias}.succeed"), format!("{alias}.fail"))
                    }
                };
                let ok = match spec.ok.as_deref() {
                    Some(typ) => self.decode_schema_value("n.result.value", typ)?,
                    None => "undefined".to_string(),
                };
                let err = match spec.err.as_deref() {
                    Some(typ) => self.decode_schema_value("n.result.value", typ)?,
                    None => "undefined".to_string(),
                };
                format!(
                    "((n: any) => n.result.tag === 'ok' ? {make_ok}({ok}) : {make_err}({err}))({value})"
                )
            }
            SchemaType::Union { spec, .. } => {
                let arms = spec
                    .branches
                    .iter()
                    .map(|branch| {
                        Ok(format!(
                            "if (n.unionTag === '{}') return {{ tag: '{}', val: {} }};",
                            branch.tag,
                            branch.tag,
                            self.decode_schema_value("n.body", &branch.body)?
                        ))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                format!(
                    "((n: any) => {{ {} throw new Error(`Unknown union branch tag ${{n.unionTag}}`); }})({value})",
                    arms.join(" ")
                )
            }
            SchemaType::Path { .. } | SchemaType::Url { .. } => {
                format!("((n: any) => n.value as string)({value})")
            }
            SchemaType::Uuid { .. } => {
                format!("((n: any) => base.Uuid.from(n.value))({value})")
            }
            SchemaType::Datetime { .. } => {
                format!("((n: any) => n.value as base.Datetime)({value})")
            }
            SchemaType::Duration { .. } => format!("((n: any) => n.nanoseconds)({value})"),
            SchemaType::Stream {
                inner: Some(inner), ..
            } => format!(
                "base.agentStreamFromHandle<{}>(({} as Extract<base.SchemaValue, {{ tag: 'stream' }}>).handle, {})",
                self.type_reference(inner)?,
                value,
                self.guest_stream_item_codec(inner)?
            ),
            SchemaType::Secret { .. } => {
                format!("base.secretHandleFromSchemaValue({value})")
            }
            SchemaType::QuotaToken { .. } => {
                format!("base.quotaTokenFromSchemaValue({value})")
            }
            SchemaType::PermissionCard { spec, .. } if spec.polymorphic => {
                format!("base.polymorphicPermissionCardFromSchemaValue({value})")
            }
            SchemaType::PermissionCard { .. } => {
                format!("base.permissionCardFromSchemaValue({value})")
            }
            SchemaType::Ref { .. } => anyhow::bail!(
                "Unresolved SchemaType::Ref reached guest decode; value expr = {value}"
            ),
            SchemaType::Text { .. } => format!(
                "((n: any): {GUEST_TEXT_TYPE} => (n.language === undefined ? {{ text: n.text }} : {{ text: n.text, language: n.language }}))({value})"
            ),
            SchemaType::Binary { .. } => format!(
                "((n: any): {GUEST_BINARY_TYPE} => (n.mimeType === undefined ? {{ bytes: n.bytes }} : {{ bytes: n.bytes, mimeType: n.mimeType }}))({value})"
            ),
            SchemaType::Quantity { spec, .. } => {
                Self::quantity_unit_guard(&format!("(({value}) as any).value"), spec)?
            }
            SchemaType::Future { .. } | SchemaType::Stream { .. } => {
                anyhow::bail!(
                    "SchemaType variant has no TypeScript bridge decoding yet; type = {typ:?}"
                )
            }
        };
        Ok(rendered)
    }

    /// Inline schema-native decode for a single [`SchemaType`], without the
    /// named-type lookup. `value` is a `SchemaValue` wire-node expression
    /// (`{ kind, value }`); the result is a TS value expression.
    fn decode_schema_value_body(&self, value: &str, typ: &SchemaType) -> anyhow::Result<String> {
        if self.mode == TypeScriptBridgeMode::GuestWasmRpc {
            return self.decode_guest_schema_value_body(value, typ);
        }
        // Role-marked unstructured-text/binary variant → ergonomic wrapper.
        if let Some(restrictions) = unstructured_text_restrictions(self.type_naming.graph(), typ)? {
            return Ok(format!(
                "base.UnstructuredText.fromSchemaValue('value', {value}, [{}])",
                Self::text_restriction_codes(restrictions)
            ));
        }
        if let Some(restrictions) = unstructured_binary_restrictions(self.type_naming.graph(), typ)?
        {
            return Ok(format!(
                "base.UnstructuredBinary.fromSchemaValue('value', {value}, [{}])",
                Self::binary_restriction_mimes(restrictions)
            ));
        }
        let rendered = match typ {
            SchemaType::String { .. } | SchemaType::Char { .. } => {
                format!("((n: any) => n.value as string)({value})")
            }
            SchemaType::U64 { .. } | SchemaType::S64 { .. } => {
                format!("((n: any) => BigInt(n.value))({value})")
            }
            SchemaType::F64 { .. } | SchemaType::F32 { .. } => {
                format!(
                    "((n: any) => typeof n.value === 'number' ? n.value : n.value.$float === 'nan' ? Number.NaN : n.value.$float === 'positive-infinity' ? Number.POSITIVE_INFINITY : Number.NEGATIVE_INFINITY)({value})"
                )
            }
            SchemaType::U32 { .. }
            | SchemaType::S32 { .. }
            | SchemaType::U16 { .. }
            | SchemaType::S16 { .. }
            | SchemaType::U8 { .. }
            | SchemaType::S8 { .. } => {
                format!("((n: any) => n.value as number)({value})")
            }
            SchemaType::Bool { .. } => {
                format!("((n: any) => n.value as boolean)({value})")
            }
            SchemaType::Option { inner, .. } => {
                let inner_decode = self.decode_schema_value("item", inner)?;
                format!("base.decodeOption({value}, (item) => ({inner_decode}))")
            }
            SchemaType::List { element, .. } => {
                // Special handling for lists of u8 which are Uint8Array
                if matches!(**element, SchemaType::U8 { .. }) {
                    format!(
                        "((n: any) => new Uint8Array(n.value.elements.map((e: any) => e.value as number)))({value})"
                    )
                } else {
                    let inner_decode = self.decode_schema_value("item", element)?;
                    format!(
                        "((n: any) => n.value.elements.map((item: any) => ({inner_decode})))({value})"
                    )
                }
            }
            SchemaType::Enum { cases, .. } => {
                let cases_array = cases
                    .iter()
                    .map(|case| format!("\"{}\"", case))
                    .collect::<Vec<_>>()
                    .join(", ");
                let cases_union = cases
                    .iter()
                    .map(|case| format!("\"{}\"", case))
                    .collect::<Vec<_>>()
                    .join(" | ");
                format!(
                    "((n: any) => {{ const __cases = [{cases_array}]; const __i = n.value.case; if (__i < 0 || __i >= __cases.length) {{ throw new Error(`Invalid enum case index ${{__i}}`); }} return __cases[__i] as ({cases_union}); }})({value})"
                )
            }
            SchemaType::Flags { flags, .. } => {
                // Wire form is a positional `bits` boolean array; `base.decodeFlags`
                // maps it onto the JS-cased fields of the `initial` shape (every
                // field starts `false`) using the declaration-ordered pairs.
                let names = self.member_names(flags.iter().map(String::as_str));
                let flag_initializers = names
                    .iter()
                    .map(|name| format!("{name}: false"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let flag_pairs = flags
                    .iter()
                    .zip(&names)
                    .map(|(original, name)| format!("['{original}', '{name}']"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("base.decodeFlags({value}, {{ {flag_initializers} }}, [{flag_pairs}])")
            }
            SchemaType::Tuple { elements, .. } => {
                let items: Vec<String> = elements
                    .iter()
                    .enumerate()
                    .map(|(idx, item_type)| {
                        self.decode_schema_value(&format!("n.value.elements[{idx}]"), item_type)
                    })
                    .collect::<anyhow::Result<_>>()?;
                format!("((n: any) => [{}])({value})", items.join(", "))
            }
            SchemaType::Record { fields, .. } => {
                let names = self.member_names(fields.iter().map(|field| field.name.as_str()));
                let field_decoders: Vec<String> = fields
                    .iter()
                    .zip(names)
                    .enumerate()
                    .map(|(idx, (field, js_field_name))| {
                        let field_decode = self
                            .decode_schema_value(&format!("n.value.fields[{idx}]"), &field.body)?;
                        Ok::<_, anyhow::Error>(format!("{js_field_name}: {field_decode}"))
                    })
                    .collect::<anyhow::Result<_>>()?;
                format!(
                    "((n: any) => ({{ {} }}))({value})",
                    field_decoders.join(", ")
                )
            }
            SchemaType::Variant { cases, .. } => {
                let arms = cases
                    .iter()
                    .enumerate()
                    .map(|(idx, case)| match &case.payload {
                        Some(case_type) => {
                            let value_decode =
                                self.decode_schema_value("n.value.payload", case_type)?;
                            Ok::<_, anyhow::Error>(format!(
                                "if (n.value.case === {idx}) {{ return {{ tag: '{}', val: {value_decode} }}; }}",
                                case.name
                            ))
                        }
                        None => Ok(format!(
                            "if (n.value.case === {idx}) {{ return {{ tag: '{}' }}; }}",
                            case.name
                        )),
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(" ");
                format!(
                    "((n: any) => {{ {arms} throw new Error(`Unknown variant case index ${{n.value.case}}`); }})({value})"
                )
            }
            SchemaType::Result { spec, .. } => {
                let ok_expr = match spec.ok.as_deref() {
                    Some(ok_type) => {
                        let decoded = self.decode_schema_value("n.value.value", ok_type)?;
                        format!("{{ ok: {decoded} }}")
                    }
                    None => "{ ok: undefined }".to_string(),
                };
                let err_expr = match spec.err.as_deref() {
                    Some(err_type) => {
                        let decoded = self.decode_schema_value("n.value.value", err_type)?;
                        format!("{{ err: {decoded} }}")
                    }
                    None => "{ err: undefined }".to_string(),
                };
                format!("((n: any) => n.value.tag === 'ok' ? {ok_expr} : {err_expr})({value})")
            }
            SchemaType::Ref { .. } => {
                // The named-type ref should have already been resolved via
                // `type_name_for_type` in `decode_schema_value`; reaching here
                // means a Ref slipped through without a registered name.
                anyhow::bail!(
                    "Unresolved SchemaType::Ref reached decode_schema_value_body; \
                         missing name in type_naming. value expr = {value}"
                );
            }
            SchemaType::FixedList { element, .. } => {
                // Same wire shape as `list`; the length contract is validated
                // by the server. `Uint8Array` for `fixed-list<u8>`.
                if matches!(**element, SchemaType::U8 { .. }) {
                    format!(
                        "((n: any) => new Uint8Array(n.value.elements.map((e: any) => e.value as number)))({value})"
                    )
                } else {
                    let inner_decode = self.decode_schema_value("item", element)?;
                    format!(
                        "((n: any) => n.value.elements.map((item: any) => ({inner_decode})))({value})"
                    )
                }
            }
            SchemaType::Map {
                key, value: val, ..
            } => {
                let key_decode = self.decode_schema_value("entry[0]", key)?;
                let val_decode = self.decode_schema_value("entry[1]", val)?;
                format!(
                    "((n: any) => new Map(n.value.entries.map((entry: any) => [{key_decode}, {val_decode}])))({value})"
                )
            }
            SchemaType::Union { spec, .. } => {
                let arms = spec
                    .branches
                    .iter()
                    .map(|branch| {
                        let decoded = self.decode_schema_value("n.value.body", &branch.body)?;
                        Ok::<_, anyhow::Error>(format!(
                            "if (n.value.tag === '{}') {{ return {{ tag: '{}', val: {decoded} }}; }}",
                            branch.tag, branch.tag
                        ))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(" ");
                format!(
                    "((n: any) => {{ {arms} throw new Error(`Unknown union branch tag ${{n.value.tag}}`); }})({value})"
                )
            }
            SchemaType::Text { .. } => format!(
                "((n: any): base.AgentText => (n.value.language === undefined ? {{ text: n.value.text }} : {{ text: n.value.text, language: n.value.language }}))({value})"
            ),
            SchemaType::Binary { .. } => format!(
                "((n: any): base.AgentBinary => (n.value.mimeType === undefined ? {{ bytes: Uint8Array.from(n.value.bytes) }} : {{ bytes: Uint8Array.from(n.value.bytes), mimeType: n.value.mimeType }}))({value})"
            ),
            SchemaType::Path { .. } => {
                format!("((n: any) => n.value.path as string)({value})")
            }
            SchemaType::Url { .. } => {
                format!("((n: any) => n.value.url as string)({value})")
            }
            SchemaType::Uuid { .. } => {
                format!("((n: any) => base.Uuid.parse(n.value as string))({value})")
            }
            SchemaType::Datetime { .. } => {
                format!("((n: any) => base.Datetime.parse(n.value.value as string))({value})")
            }
            SchemaType::Duration { .. } => {
                format!("((n: any) => BigInt(n.value.nanoseconds))({value})")
            }
            SchemaType::Quantity { spec, .. } => Self::quantity_unit_guard(
                &format!(
                    "((n: any) => ({{ mantissa: BigInt(n.value.mantissa), scale: n.value.scale as number, unit: n.value.unit as string }}))({value})"
                ),
                spec,
            )?,
            SchemaType::Secret { .. }
            | SchemaType::QuotaToken { .. }
            | SchemaType::PermissionCard { .. }
            | SchemaType::Future { .. }
            | SchemaType::Stream { .. } => {
                anyhow::bail!(
                    "SchemaType variant has no TypeScript bridge decoding yet; type = {typ:?}"
                );
            }
        };
        Ok(rendered)
    }

    /// Encodes a TS value of the given [`SchemaType`] into its schema-native
    /// `SchemaValue` wire form. Named types delegate to their generated
    /// `encode<Name>` function; everything else is encoded inline.
    pub(crate) fn encode_schema_value(
        &self,
        value: &str,
        typ: &SchemaType,
    ) -> anyhow::Result<String> {
        if let Some(name) = self.type_naming.type_name_for_type(typ) {
            return Ok(if self.has_external_streams() {
                format!("encode{}(({}) as any)", name, value)
            } else {
                format!("encode{}({})", name, value)
            });
        }
        self.encode_schema_value_body(value, typ)
    }

    fn encode_guest_schema_value_body(
        &self,
        value: &str,
        typ: &SchemaType,
    ) -> anyhow::Result<String> {
        if let Some(restrictions) = unstructured_text_restrictions(self.type_naming.graph(), typ)? {
            let text_type = self.unstructured_text_type(restrictions);
            return Ok(format!(
                "((v: {text_type}) => v.tag === 'inline' ? {{ tag: 'variant', caseIndex: 0, payload: {{ tag: 'text', text: v.val, language: v.languageCode }} }} : {{ tag: 'variant', caseIndex: 1, payload: {{ tag: 'url', value: v.val }} }})({value})"
            ));
        }
        if let Some(restrictions) = unstructured_binary_restrictions(self.type_naming.graph(), typ)?
        {
            let binary_type = self.unstructured_binary_type(restrictions);
            return Ok(format!(
                "((v: {binary_type}) => v.tag === 'inline' ? {{ tag: 'variant', caseIndex: 0, payload: {{ tag: 'binary', bytes: v.val as Uint8Array, mimeType: v.mimeType }} }} : {{ tag: 'variant', caseIndex: 1, payload: {{ tag: 'url', value: v.val as string }} }})({value})"
            ));
        }
        let rendered = match typ {
            SchemaType::Bool { .. } => format!("{{ tag: 'bool', value: {value} }}"),
            SchemaType::S8 { .. } => format!("{{ tag: 's8', value: {value} }}"),
            SchemaType::S16 { .. } => format!("{{ tag: 's16', value: {value} }}"),
            SchemaType::S32 { .. } => format!("{{ tag: 's32', value: {value} }}"),
            SchemaType::S64 { .. } => format!("{{ tag: 's64', value: {value} }}"),
            SchemaType::U8 { .. } => format!("{{ tag: 'u8', value: {value} }}"),
            SchemaType::U16 { .. } => format!("{{ tag: 'u16', value: {value} }}"),
            SchemaType::U32 { .. } => format!("{{ tag: 'u32', value: {value} }}"),
            SchemaType::U64 { .. } => format!("{{ tag: 'u64', value: {value} }}"),
            SchemaType::F32 { .. } => format!("{{ tag: 'f32', value: {value} }}"),
            SchemaType::F64 { .. } => format!("{{ tag: 'f64', value: {value} }}"),
            SchemaType::Char { .. } => format!("{{ tag: 'char', value: {value} }}"),
            SchemaType::String { .. } => format!("{{ tag: 'string', value: {value} }}"),
            SchemaType::Option { inner, .. } => format!(
                "((v: any) => ({{ tag: 'option', value: v === undefined ? undefined : {} }}))({value})",
                self.encode_schema_value("v", inner)?
            ),
            SchemaType::List { element, .. } => format!(
                "{{ tag: 'list', elements: Array.from({value} as Iterable<any>).map((item: any) => ({})) }}",
                self.encode_schema_value("item", element)?
            ),
            SchemaType::FixedList { element, .. } => format!(
                "{{ tag: 'fixed-list', elements: Array.from({value} as Iterable<any>).map((item: any) => ({})) }}",
                self.encode_schema_value("item", element)?
            ),
            SchemaType::Tuple { elements, .. } => format!(
                "{{ tag: 'tuple', elements: [{}] }}",
                elements
                    .iter()
                    .enumerate()
                    .map(|(i, typ)| self.encode_schema_value(&format!("{value}[{i}]"), typ))
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(", ")
            ),
            SchemaType::Record { fields, .. } => format!(
                "{{ tag: 'record', fields: [{}] }}",
                fields
                    .iter()
                    .zip(self.member_names(fields.iter().map(|field| field.name.as_str())))
                    .map(|(field, name)| self
                        .encode_schema_value(&format!("{value}.{name}"), &field.body))
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(", ")
            ),
            SchemaType::Enum { cases, .. } => format!(
                "((v: any) => {{ const caseIndex = [{}].indexOf(v); if (caseIndex < 0) throw new Error(`Invalid enum value ${{v}}`); return {{ tag: 'enum', caseIndex }} as base.SchemaValue; }})({value})",
                cases
                    .iter()
                    .map(|c| format!("'{c}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            SchemaType::Flags { flags, .. } => format!(
                "{{ tag: 'flags', flags: [{}] }}",
                self.member_names(flags.iter().map(String::as_str))
                    .iter()
                    .map(|name| format!("{value}.{name}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            SchemaType::Variant { cases, .. } => {
                let arms = cases.iter().enumerate().map(|(i, case)| Ok(match &case.payload { Some(typ) => format!("if (v.tag === '{}') return {{ tag: 'variant', caseIndex: {i}, payload: {} }};", case.name, self.encode_schema_value("v.val", typ)?), None => format!("if (v.tag === '{}') return {{ tag: 'variant', caseIndex: {i} }};", case.name) })).collect::<anyhow::Result<Vec<_>>>()?;
                format!(
                    "((v: any) => {{ {} throw new Error(`Unknown variant case ${{v.tag}}`); }})({value})",
                    arms.join(" ")
                )
            }
            SchemaType::Map {
                key, value: val, ..
            } => format!(
                "{{ tag: 'map', entries: Array.from(({value} as Map<any, any>).entries()).map((entry: any) => ({{ key: {}, value: {} }})) }}",
                self.encode_schema_value("entry[0]", key)?,
                self.encode_schema_value("entry[1]", val)?
            ),
            SchemaType::Result { spec, .. } => {
                let (is_ok, ok_value, err_value) = match &self.guest_result_repr {
                    GuestResultRepr::Sdk => ("v.tag === 'ok'", "v.val", "v.val"),
                    GuestResultRepr::Effect(_) => {
                        ("v._tag === 'Success'", "v.success", "v.failure")
                    }
                };
                let ok = match spec.ok.as_deref() {
                    Some(typ) => format!(
                        "{{ tag: 'ok', value: {} }}",
                        self.encode_schema_value(ok_value, typ)?
                    ),
                    None => "{ tag: 'ok' }".to_string(),
                };
                let err = match spec.err.as_deref() {
                    Some(typ) => format!(
                        "{{ tag: 'err', value: {} }}",
                        self.encode_schema_value(err_value, typ)?
                    ),
                    None => "{ tag: 'err' }".to_string(),
                };
                format!(
                    "((v: any) => ({{ tag: 'result', result: {is_ok} ? {ok} : {err} }}))({value})"
                )
            }
            SchemaType::Union { spec, .. } => {
                let arms = spec.branches.iter().map(|branch| Ok(format!("if (v.tag === '{}') return {{ tag: 'union', unionTag: '{}', body: {} }};", branch.tag, branch.tag, self.encode_schema_value("v.val", &branch.body)?))).collect::<anyhow::Result<Vec<_>>>()?;
                format!(
                    "((v: any) => {{ {} throw new Error(`Unknown union branch ${{v.tag}}`); }})({value})",
                    arms.join(" ")
                )
            }
            SchemaType::Path { .. } => format!("{{ tag: 'path', value: {value} }}"),
            SchemaType::Url { .. } => format!("{{ tag: 'url', value: {value} }}"),
            SchemaType::Uuid { .. } => format!("{{ tag: 'uuid', value: {value} }}"),
            SchemaType::Datetime { .. } => {
                format!("{{ tag: 'datetime', value: {value} }}")
            }
            SchemaType::Duration { .. } => format!("{{ tag: 'duration', nanoseconds: {value} }}"),
            SchemaType::Stream {
                inner: Some(inner), ..
            } => format!(
                "{{ tag: 'stream', handle: base.agentStreamToHandle({value}, {}) }}",
                self.guest_stream_item_codec(inner)?
            ),
            SchemaType::Secret { .. } => {
                format!("base.secretHandleToSchemaValue({value})")
            }
            SchemaType::QuotaToken { .. } => {
                format!("base.quotaTokenToSchemaValue({value})")
            }
            SchemaType::PermissionCard { spec, .. } if spec.polymorphic => {
                format!("base.polymorphicPermissionCardToSchemaValue({value})")
            }
            SchemaType::PermissionCard { .. } => {
                format!("base.permissionCardToSchemaValue({value})")
            }
            SchemaType::Ref { .. } => anyhow::bail!(
                "Unresolved SchemaType::Ref reached guest encode; value expr = {value}"
            ),
            SchemaType::Text { .. } => format!(
                "((v: {GUEST_TEXT_TYPE}): base.SchemaValue => ({{ tag: 'text', text: v.text, language: v.language }}))({value})"
            ),
            SchemaType::Binary { .. } => format!(
                "((v: {GUEST_BINARY_TYPE}): base.SchemaValue => ({{ tag: 'binary', bytes: v.bytes, mimeType: v.mimeType }}))({value})"
            ),
            SchemaType::Quantity { spec, .. } => format!(
                "{{ tag: 'quantity', value: {} }}",
                Self::quantity_unit_guard(value, spec)?
            ),
            SchemaType::Future { .. } | SchemaType::Stream { .. } => {
                anyhow::bail!(
                    "SchemaType variant has no TypeScript bridge encoding yet; type = {typ:?}"
                )
            }
        };
        Ok(rendered)
    }

    fn guest_stream_item_codec(&self, typ: &SchemaType) -> anyhow::Result<String> {
        let graph = projected_schema_graph(self.type_naming.graph(), typ);
        let graph = self.schema_graphs.borrow_mut().intern(graph);
        Ok(format!(
            "({{ get graph() {{ return {graph}; }}, toValue: (item: any): base.SchemaValue => base.withCapabilityAdoptionTransaction((): base.SchemaValue => ({})), fromValue: (item: base.SchemaValue): {} => ({}) }} satisfies base.SchemaCodec)",
            self.encode_schema_value("item", typ)?,
            self.type_reference(typ)?,
            self.decode_schema_value("item", typ)?
        ))
    }

    /// Inline schema-native encode for a single [`SchemaType`], without the
    /// named-type lookup. `value` is a TS value expression; the result is a
    /// `SchemaValue` wire-node expression (`{ kind, value }`).
    fn encode_schema_value_body(&self, value: &str, typ: &SchemaType) -> anyhow::Result<String> {
        if self.mode == TypeScriptBridgeMode::GuestWasmRpc {
            return self.encode_guest_schema_value_body(value, typ);
        }
        // Role-marked unstructured-text/binary variant → ergonomic wrapper.
        if unstructured_text_restrictions(self.type_naming.graph(), typ)?.is_some() {
            return Ok(format!("base.UnstructuredText.toSchemaValue({value})"));
        }
        if unstructured_binary_restrictions(self.type_naming.graph(), typ)?.is_some() {
            return Ok(format!("base.UnstructuredBinary.toSchemaValue({value})"));
        }
        let rendered = match typ {
            SchemaType::Bool { .. } => format!("{{ kind: 'bool', value: {value} }}"),
            SchemaType::S8 { .. } => format!("{{ kind: 's8', value: {value} }}"),
            SchemaType::S16 { .. } => format!("{{ kind: 's16', value: {value} }}"),
            SchemaType::S32 { .. } => format!("{{ kind: 's32', value: {value} }}"),
            SchemaType::S64 { .. } => {
                format!("{{ kind: 's64', value: ({value}).toString() }}")
            }
            SchemaType::U8 { .. } => format!("{{ kind: 'u8', value: {value} }}"),
            SchemaType::U16 { .. } => format!("{{ kind: 'u16', value: {value} }}"),
            SchemaType::U32 { .. } => format!("{{ kind: 'u32', value: {value} }}"),
            SchemaType::U64 { .. } => {
                format!("{{ kind: 'u64', value: ({value}).toString() }}")
            }
            SchemaType::F32 { .. } | SchemaType::F64 { .. } => format!(
                "((v: number) => ({{ kind: '{}', value: Number.isNaN(v) ? {{ $float: 'nan' }} : v === Number.POSITIVE_INFINITY ? {{ $float: 'positive-infinity' }} : v === Number.NEGATIVE_INFINITY ? {{ $float: 'negative-infinity' }} : v }}))({value})",
                if matches!(typ, SchemaType::F32 { .. }) {
                    "f32"
                } else {
                    "f64"
                }
            ),
            SchemaType::Char { .. } => format!("{{ kind: 'char', value: {value} }}"),
            SchemaType::String { .. } => format!("{{ kind: 'string', value: {value} }}"),
            SchemaType::Option { inner, .. } => {
                let inner_encode = self.encode_schema_value("item", inner)?;
                format!("base.encodeOption({value}, (item) => ({inner_encode}))")
            }
            SchemaType::List { element, .. } => {
                // `Array.from` handles both plain arrays and the `Uint8Array`
                // surface used for `list<u8>`.
                let inner_encode = self.encode_schema_value("item", element)?;
                format!(
                    "{{ kind: 'list', value: {{ elements: Array.from({value} as Iterable<any>).map((item: any) => ({inner_encode})) }} }}"
                )
            }
            SchemaType::Enum { cases, .. } => {
                let cases_array = cases
                    .iter()
                    .map(|case| format!("\"{}\"", case))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "((v: any) => {{ const __i = [{cases_array}].indexOf(v); if (__i < 0) {{ throw new Error(`Invalid enum value ${{v}}`); }} return {{ kind: 'enum', value: {{ case: __i }} }}; }})({value})"
                )
            }
            SchemaType::Flags { flags, .. } => {
                // Wire form is a positional `bits` boolean array aligned with the
                // declared flag names; `base.encodeFlags` reads the JS-cased
                // fields in declaration order.
                let names = self.member_names(flags.iter().map(String::as_str));
                let flag_pairs = flags
                    .iter()
                    .zip(names)
                    .map(|(original, name)| format!("['{original}', '{name}']"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("base.encodeFlags({value} as Record<string, boolean>, [{flag_pairs}])")
            }
            SchemaType::Tuple { elements, .. } => {
                let items: Vec<String> = elements
                    .iter()
                    .enumerate()
                    .map(|(idx, item_type)| {
                        self.encode_schema_value(&format!("{value}[{idx}]"), item_type)
                    })
                    .collect::<anyhow::Result<_>>()?;
                format!(
                    "{{ kind: 'tuple', value: {{ elements: [{}] }} }}",
                    items.join(", ")
                )
            }
            SchemaType::Record { fields, .. } => {
                let names = self.member_names(fields.iter().map(|field| field.name.as_str()));
                let items: Vec<String> = fields
                    .iter()
                    .zip(names)
                    .map(|(field, js_field_name)| {
                        self.encode_schema_value(&format!("{value}.{js_field_name}"), &field.body)
                    })
                    .collect::<anyhow::Result<_>>()?;
                format!(
                    "{{ kind: 'record', value: {{ fields: [{}] }} }}",
                    items.join(", ")
                )
            }
            SchemaType::Variant { cases, .. } => {
                let arms = cases
                    .iter()
                    .enumerate()
                    .map(|(idx, case)| match &case.payload {
                        Some(case_type) => {
                            let encoded = self.encode_schema_value("v.val", case_type)?;
                            Ok::<_, anyhow::Error>(format!(
                                "if (v.tag === '{}') {{ return {{ kind: 'variant', value: {{ case: {idx}, payload: {encoded} }} }}; }}",
                                case.name
                            ))
                        }
                        None => Ok(format!(
                            "if (v.tag === '{}') {{ return {{ kind: 'variant', value: {{ case: {idx} }} }}; }}",
                            case.name
                        )),
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(" ");
                format!(
                    "((v: any) => {{ {arms} throw new Error(`Unknown variant case ${{v.tag}}`); }})({value})"
                )
            }
            SchemaType::Result { spec, .. } => {
                // Discriminator MUST be `'ok' in v`. `v.ok !== undefined` would
                // route `{ ok: undefined }` (a valid `Ok(())` / `Ok(None)`
                // payload) to the err branch.
                let ok_expr = match spec.ok.as_deref() {
                    Some(ok_type) => {
                        let encoded = self.encode_schema_value("(v as any).ok", ok_type)?;
                        format!("{{ tag: 'ok', value: {encoded} }}")
                    }
                    None => "{ tag: 'ok', value: null }".to_string(),
                };
                let err_expr = match spec.err.as_deref() {
                    Some(err_type) => {
                        let encoded = self.encode_schema_value("(v as any).err", err_type)?;
                        format!("{{ tag: 'err', value: {encoded} }}")
                    }
                    None => "{ tag: 'err', value: null }".to_string(),
                };
                format!(
                    "((v: any) => ({{ kind: 'result', value: ('ok' in v) ? {ok_expr} : {err_expr} }}))({value})"
                )
            }
            SchemaType::Ref { .. } => {
                // Refs are resolved via the type_naming lookup in
                // `encode_schema_value`; reaching here means a Ref slipped
                // through without a registered name.
                anyhow::bail!(
                    "Unresolved SchemaType::Ref reached encode_schema_value_body; \
                         missing name in type_naming. value expr = {value}"
                );
            }
            SchemaType::FixedList { element, .. } => {
                // Same wire shape as `list`; `Array.from` handles `Uint8Array`.
                let inner_encode = self.encode_schema_value("item", element)?;
                format!(
                    "{{ kind: 'fixed-list', value: {{ elements: Array.from({value} as Iterable<any>).map((item: any) => ({inner_encode})) }} }}"
                )
            }
            SchemaType::Map {
                key, value: val, ..
            } => {
                let key_encode = self.encode_schema_value("entry[0]", key)?;
                let val_encode = self.encode_schema_value("entry[1]", val)?;
                format!(
                    "{{ kind: 'map', value: {{ entries: Array.from(({value} as Map<any, any>).entries()).map((entry: any) => [{key_encode}, {val_encode}]) }} }}"
                )
            }
            SchemaType::Union { spec, .. } => {
                let arms = spec
                    .branches
                    .iter()
                    .map(|branch| {
                        let encoded = self.encode_schema_value("v.val", &branch.body)?;
                        Ok::<_, anyhow::Error>(format!(
                            "if (v.tag === '{}') {{ return {{ kind: 'union', value: {{ tag: '{}', body: {encoded} }} }}; }}",
                            branch.tag, branch.tag
                        ))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(" ");
                format!(
                    "((v: any) => {{ {arms} throw new Error(`Unknown union branch ${{v.tag}}`); }})({value})"
                )
            }
            SchemaType::Text { .. } => format!(
                "((v: base.AgentText): base.SchemaValue => ({{ kind: 'text', value: v.language === undefined ? {{ text: v.text }} : {{ text: v.text, language: v.language }} }}))({value})"
            ),
            SchemaType::Binary { .. } => format!(
                "((v: base.AgentBinary): base.SchemaValue => ({{ kind: 'binary', value: v.mimeType === undefined ? {{ bytes: Array.from(v.bytes) }} : {{ bytes: Array.from(v.bytes), mimeType: v.mimeType }} }}))({value})"
            ),
            SchemaType::Path { .. } => {
                format!("{{ kind: 'path', value: {{ path: {value} }} }}")
            }
            SchemaType::Url { .. } => {
                format!("{{ kind: 'url', value: {{ url: {value} }} }}")
            }
            SchemaType::Uuid { .. } => {
                format!("{{ kind: 'uuid', value: ({value}).toString() }}")
            }
            SchemaType::Datetime { .. } => {
                format!(
                    "{{ kind: 'datetime', value: {{ value: base.Datetime.toISOString({value}) }} }}"
                )
            }
            SchemaType::Duration { .. } => {
                format!("{{ kind: 'duration', value: {{ nanoseconds: ({value}).toString() }} }}")
            }
            SchemaType::Quantity { spec, .. } => format!(
                "((q: base.QuantityValue): base.SchemaValue => ({{ kind: 'quantity', value: {{ mantissa: q.mantissa.toString(), scale: q.scale, unit: q.unit }} }}))({})",
                Self::quantity_unit_guard(value, spec)?
            ),
            SchemaType::Secret { .. }
            | SchemaType::QuotaToken { .. }
            | SchemaType::PermissionCard { .. }
            | SchemaType::Future { .. }
            | SchemaType::Stream { .. } => {
                anyhow::bail!(
                    "SchemaType variant has no TypeScript bridge encoding yet; type = {typ:?}"
                );
            }
        };
        Ok(rendered)
    }

    /// Wraps the quantity expression `value` in a check that its unit is one
    /// the schema allows: an allowed suffix, or the base unit when the schema
    /// lists no suffixes.
    fn quantity_unit_guard(value: &str, spec: &QuantitySpec) -> anyhow::Result<String> {
        let allowed = if spec.allowed_suffixes.is_empty() {
            std::slice::from_ref(&spec.base_unit)
        } else {
            spec.allowed_suffixes.as_slice()
        };
        let allowed = serde_json::to_string(allowed)?;
        Ok(format!(
            "((q: base.QuantityValue): base.QuantityValue => {{ const __allowed: string[] = {allowed}; if (!__allowed.includes(q.unit)) throw new Error(`Quantity unit ${{q.unit}} is not allowed; expected one of ${{__allowed.join(', ')}}`); return q; }})({value})"
        ))
    }

    fn unstructured_text_type(&self, restrictions: &TextRestrictions) -> String {
        let type_name = "base.UnstructuredTextType";
        match &restrictions.languages {
            Some(langs) if !langs.is_empty() => format!(
                "{type_name}<[{}]>",
                langs
                    .iter()
                    .map(|l| format!("'{l}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            _ => type_name.to_string(),
        }
    }

    fn unstructured_binary_type(&self, restrictions: &BinaryRestrictions) -> String {
        let type_name = "base.UnstructuredBinaryType";
        match &restrictions.mime_types {
            Some(mimes) if !mimes.is_empty() => format!(
                "{type_name}<[{}]>",
                mimes
                    .iter()
                    .map(|m| format!("'{m}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            _ => type_name.to_string(),
        }
    }

    /// Comma-separated, single-quoted list of allowed BCP-47 language codes for
    /// a text type (empty when unrestricted).
    fn text_restriction_codes(restrictions: &TextRestrictions) -> String {
        restrictions
            .languages
            .as_ref()
            .map_or(String::new(), |langs| {
                langs
                    .iter()
                    .map(|l| format!("'{l}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
    }

    /// Comma-separated, single-quoted list of allowed MIME types for a binary
    /// type (empty when unrestricted).
    fn binary_restriction_mimes(restrictions: &BinaryRestrictions) -> String {
        restrictions
            .mime_types
            .as_ref()
            .map_or(String::new(), |mimes| {
                mimes
                    .iter()
                    .map(|m| format!("'{m}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
    }

    /// Comma-separated, labelled TS element list of the user-supplied input
    /// parameters, used as the `RemoteMethod` args-tuple element list. The
    /// trailing optional parameters are optional tuple elements. Multimodal
    /// input is a single `(…)[]` array parameter.
    pub(crate) fn input_type_list(&self, input: &InputSchema) -> anyhow::Result<String> {
        Ok(match self.ts_input(input)? {
            TsInput::Params(params) => self
                .param_declarations(&params, false)?
                .into_iter()
                .map(|(name, typ)| format!("{name}: {typ}"))
                .collect::<Vec<_>>()
                .join(", "),
            TsInput::Multimodal(cases) => {
                format!("({})[]", self.multimodal_tagged_union(&cases)?)
            }
        })
    }

    fn streaming_input_type_list(&self, input: &InputSchema) -> anyhow::Result<String> {
        Ok(match self.ts_input(input)? {
            TsInput::Params(params) => self
                .param_declarations(&params, true)?
                .into_iter()
                .map(|(name, typ)| format!("{name}: {typ}"))
                .collect::<Vec<_>>()
                .join(", "),
            TsInput::Multimodal(cases) => {
                format!("({})[]", self.streaming_multimodal_tagged_union(&cases)?)
            }
        })
    }

    /// `(name, type)` declarations of positional parameters. Option
    /// parameters that only have Option parameters after them can be omitted:
    /// they are declared as `name?` with the inner type. An Option parameter
    /// that has a required parameter after it keeps the `T | undefined` type.
    pub(crate) fn param_declarations(
        &self,
        params: &[(String, SchemaType)],
        streaming: bool,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let type_reference = |schema: &SchemaType| {
            if streaming {
                self.streaming_type_reference(schema)
            } else {
                self.type_reference(schema)
            }
        };
        let optional_from = self.optional_suffix_start(params.iter().map(|(_, schema)| schema));
        params
            .iter()
            .enumerate()
            .map(|(index, (name, schema))| {
                if index < optional_from {
                    return Ok((name.clone(), type_reference(schema)?));
                }
                Ok((
                    format!("{name}?"),
                    type_reference(self.omittable_param_type(schema))?,
                ))
            })
            .collect()
    }

    /// The type an omittable `name?` parameter is declared with: the inner
    /// type of an inline Option, or the named alias (which already includes
    /// `| undefined`).
    pub(crate) fn omittable_param_type<'a>(&self, schema: &'a SchemaType) -> &'a SchemaType {
        match schema {
            SchemaType::Option { inner, .. }
                if self.type_naming.type_name_for_type(schema).is_none() =>
            {
                inner
            }
            _ => schema,
        }
    }

    /// Index of the first parameter of the trailing run of Option parameters.
    pub(crate) fn optional_suffix_start<'a>(
        &self,
        schemas: impl DoubleEndedIterator<Item = &'a SchemaType> + ExactSizeIterator,
    ) -> usize {
        let count = schemas.len();
        count
            - schemas
                .rev()
                .take_while(|schema| matches!(self.resolve_ref(schema), SchemaType::Option { .. }))
                .count()
    }

    /// Renders a `Union` schema as a TypeScript discriminated union matching
    /// the `{ tag, val }` shape produced by the encode/decode helpers.
    fn union_tagged_type(&self, spec: &UnionSpec) -> anyhow::Result<String> {
        Ok(spec
            .branches
            .iter()
            .map(|branch| {
                Ok::<String, anyhow::Error>(format!(
                    "{{ tag: '{}'; val: {} }}",
                    branch.tag,
                    self.type_reference(&branch.body)?
                ))
            })
            .collect::<Result<Vec<_>, _>>()?
            .join(" | "))
    }

    /// TS `{ type: 'name'; value: T } | …` union for a multimodal modality list.
    fn multimodal_tagged_union(&self, cases: &[(String, SchemaType)]) -> anyhow::Result<String> {
        Ok(cases
            .iter()
            .map(|(name, schema)| {
                Ok::<String, anyhow::Error>(format!(
                    "{{ type: '{name}'; value: {} }}",
                    self.type_reference(schema)?
                ))
            })
            .collect::<Result<Vec<_>, _>>()?
            .join(" | "))
    }

    pub(crate) fn streaming_multimodal_tagged_union(
        &self,
        cases: &[(String, SchemaType)],
    ) -> anyhow::Result<String> {
        Ok(cases
            .iter()
            .map(|(name, schema)| {
                Ok(format!(
                    "{{ type: '{name}'; value: {} }}",
                    self.streaming_type_reference(schema)?
                ))
            })
            .collect::<anyhow::Result<Vec<_>>>()?
            .join(" | "))
    }

    /// Writes the comma-separated parameter names for destructuring the input.
    fn write_parameter_name_list(
        &self,
        writer: &mut TsFunctionWriter<'_>,
        input: &InputSchema,
    ) -> anyhow::Result<()> {
        match self.ts_input(input)? {
            TsInput::Params(params) => {
                let param_names: Vec<String> =
                    params.iter().map(|(name, _)| name.clone()).collect();
                writer.write(param_names.join(", "));
            }
            TsInput::Multimodal(_) => {
                writer.write(MULTIMODAL_INPUT_NAME);
            }
        }
        Ok(())
    }

    pub(crate) fn write_parameter_list(
        &self,
        writer: &mut TsFunctionWriter<'_>,
        input: &InputSchema,
    ) -> anyhow::Result<()> {
        match self.ts_input(input)? {
            TsInput::Params(params) => {
                for (name, typ) in self.param_declarations(&params, self.has_external_streams())? {
                    writer.param(&name, &typ);
                }
                Ok(())
            }
            TsInput::Multimodal(cases) => {
                let union = if self.has_external_streams() {
                    self.streaming_multimodal_tagged_union(&cases)?
                } else {
                    self.multimodal_tagged_union(&cases)?
                };
                writer.param(MULTIMODAL_INPUT_NAME, &format!("({union})[]"));
                Ok(())
            }
        }
    }

    fn output_result_type(&self, output: &OutputSchema) -> anyhow::Result<String> {
        Ok(match self.ts_output(output)? {
            TsOutput::Unit => "void".to_string(),
            TsOutput::Single(schema) => self.type_reference(&schema)?,
            TsOutput::Multimodal(cases) => {
                format!("({})[]", self.multimodal_tagged_union(&cases)?)
            }
        })
    }

    fn streaming_output_result_type(&self, output: &OutputSchema) -> anyhow::Result<String> {
        Ok(match self.ts_output(output)? {
            TsOutput::Unit => "void".to_string(),
            TsOutput::Single(schema) => self.streaming_type_reference(&schema)?,
            TsOutput::Multimodal(cases) => {
                format!("({})[]", self.streaming_multimodal_tagged_union(&cases)?)
            }
        })
    }

    pub(crate) fn streaming_type_name(&self, name: &TypeScriptTypeName) -> &str {
        self.streaming_type_names
            .get(&name.to_string())
            .expect("every generated TypeScript type has a streaming type name")
    }

    pub(crate) fn streaming_type_reference(&self, typ: &SchemaType) -> anyhow::Result<String> {
        if let Some(name) = self.type_naming.type_name_for_type(typ) {
            return Ok(self.streaming_type_name(name).to_string());
        }
        if let Some(restrictions) = unstructured_text_restrictions(self.type_naming.graph(), typ)? {
            return Ok(self.unstructured_text_type(restrictions));
        }
        if let Some(restrictions) = unstructured_binary_restrictions(self.type_naming.graph(), typ)?
        {
            return Ok(self.unstructured_binary_type(restrictions));
        }
        Ok(match typ {
            SchemaType::String { .. }
            | SchemaType::Char { .. }
            | SchemaType::Path { .. }
            | SchemaType::Url { .. } => "string".to_string(),
            SchemaType::Datetime { .. } => "base.Datetime".to_string(),
            SchemaType::Uuid { .. } => "base.Uuid".to_string(),
            SchemaType::Enum { .. } => self.streaming_type_definition(typ)?,
            SchemaType::F64 { .. }
            | SchemaType::F32 { .. }
            | SchemaType::U32 { .. }
            | SchemaType::S32 { .. }
            | SchemaType::U16 { .. }
            | SchemaType::S16 { .. }
            | SchemaType::U8 { .. }
            | SchemaType::S8 { .. } => "number".to_string(),
            SchemaType::U64 { .. } | SchemaType::S64 { .. } | SchemaType::Duration { .. } => {
                "bigint".to_string()
            }
            SchemaType::Bool { .. } => "boolean".to_string(),
            SchemaType::Option { inner, .. } => {
                format!("{} | undefined", self.streaming_type_reference(inner)?)
            }
            SchemaType::List { element, .. } | SchemaType::FixedList { element, .. } => {
                if matches!(**element, SchemaType::U8 { .. }) {
                    "Uint8Array".to_string()
                } else {
                    format!("{}[]", self.streaming_type_reference(element)?)
                }
            }
            SchemaType::Tuple { elements, .. } => format!(
                "[{}]",
                elements
                    .iter()
                    .map(|item| self.streaming_type_reference(item))
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(", ")
            ),
            SchemaType::Result { spec, .. } => {
                let ok = spec
                    .ok
                    .as_deref()
                    .map(|typ| self.streaming_type_reference(typ))
                    .transpose()?
                    .unwrap_or_else(|| "void".to_string());
                let err = spec
                    .err
                    .as_deref()
                    .map(|typ| self.streaming_type_reference(typ))
                    .transpose()?
                    .unwrap_or_else(|| "void".to_string());
                format!("base.JsonResult<{ok}, {err}>")
            }
            SchemaType::Variant { .. } | SchemaType::Flags { .. } | SchemaType::Record { .. } => {
                self.streaming_type_definition(typ)?
            }
            SchemaType::Ref { .. } => self.streaming_type_reference(self.resolve_ref(typ))?,
            SchemaType::Map { key, value, .. } => format!(
                "Map<{}, {}>",
                self.streaming_type_reference(key)?,
                self.streaming_type_reference(value)?
            ),
            SchemaType::Union { spec, .. } => spec
                .branches
                .iter()
                .map(|branch| {
                    Ok(format!(
                        "{{ tag: '{}'; val: {} }}",
                        branch.tag,
                        self.streaming_type_reference(&branch.body)?
                    ))
                })
                .collect::<anyhow::Result<Vec<_>>>()?
                .join(" | "),
            SchemaType::Stream {
                inner: Some(inner), ..
            } => format!(
                "base.AgentStream<{}>",
                self.streaming_type_reference(inner)?
            ),
            SchemaType::Binary { .. } => "base.AgentBinary".to_string(),
            SchemaType::Text { .. } => "base.AgentText".to_string(),
            SchemaType::Quantity { .. } => "base.QuantityValue".to_string(),
            SchemaType::Secret { .. }
            | SchemaType::QuotaToken { .. }
            | SchemaType::PermissionCard { .. }
            | SchemaType::Future { .. }
            | SchemaType::Stream { inner: None, .. } => anyhow::bail!(
                "Cannot emit public TypeScript streaming type for unsupported schema variant: {typ:?}"
            ),
        })
    }

    fn streaming_type_definition(&self, typ: &SchemaType) -> anyhow::Result<String> {
        if let Some(restrictions) = unstructured_text_restrictions(self.type_naming.graph(), typ)? {
            return Ok(self.unstructured_text_type(restrictions));
        }
        if let Some(restrictions) = unstructured_binary_restrictions(self.type_naming.graph(), typ)?
        {
            return Ok(self.unstructured_binary_type(restrictions));
        }
        Ok(match self.resolve_ref(typ) {
            SchemaType::Variant { cases, .. } => cases
                .iter()
                .map(|case| match &case.payload {
                    Some(payload) => Ok(format!(
                        "{{ tag: '{}'; val: {} }}",
                        case.name,
                        self.streaming_type_reference(payload)?
                    )),
                    None => Ok(format!("{{ tag: '{}' }}", case.name)),
                })
                .collect::<anyhow::Result<Vec<_>>>()?
                .join(" | "),
            SchemaType::Result { spec, .. } => {
                let ok = spec
                    .ok
                    .as_deref()
                    .map(|typ| self.streaming_type_reference(typ))
                    .transpose()?
                    .unwrap_or_else(|| "void".to_string());
                let err = spec
                    .err
                    .as_deref()
                    .map(|typ| self.streaming_type_reference(typ))
                    .transpose()?
                    .unwrap_or_else(|| "void".to_string());
                format!("base.JsonResult<{ok}, {err}>")
            }
            SchemaType::Option { inner, .. } => {
                format!("{} | undefined", self.streaming_type_reference(inner)?)
            }
            SchemaType::Enum { cases, .. } => cases
                .iter()
                .map(|case| format!("{case:?}"))
                .collect::<Vec<_>>()
                .join(" | "),
            SchemaType::Flags { flags, .. } => format!(
                "{{\n{}\n}}",
                self.member_names(flags.iter().map(String::as_str))
                    .iter()
                    .map(|name| format!("  {name}: boolean;"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
            SchemaType::Record { fields, .. } => format!(
                "{{\n{}\n}}",
                fields
                    .iter()
                    .zip(self.member_names(fields.iter().map(|field| field.name.as_str())))
                    .map(|(field, name)| match &field.body {
                        SchemaType::Option { inner, .. } => Ok(format!(
                            "  {name}?: {};",
                            self.streaming_type_reference(inner)?
                        )),
                        other => Ok(format!(
                            "  {name}: {};",
                            self.streaming_type_reference(other)?
                        )),
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join("\n")
            ),
            SchemaType::Tuple { elements, .. } => format!(
                "[{}]",
                elements
                    .iter()
                    .map(|item| self.streaming_type_reference(item))
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join(", ")
            ),
            SchemaType::List { element, .. } | SchemaType::FixedList { element, .. } => {
                if matches!(**element, SchemaType::U8 { .. }) {
                    "Uint8Array".to_string()
                } else {
                    format!("{}[]", self.streaming_type_reference(element)?)
                }
            }
            SchemaType::Map { key, value, .. } => format!(
                "Map<{}, {}>",
                self.streaming_type_reference(key)?,
                self.streaming_type_reference(value)?
            ),
            SchemaType::Union { spec, .. } => spec
                .branches
                .iter()
                .map(|branch| {
                    Ok(format!(
                        "{{ tag: '{}'; val: {} }}",
                        branch.tag,
                        self.streaming_type_reference(&branch.body)?
                    ))
                })
                .collect::<anyhow::Result<Vec<_>>>()?
                .join(" | "),
            SchemaType::String { .. }
            | SchemaType::Char { .. }
            | SchemaType::Path { .. }
            | SchemaType::Url { .. } => "string".to_string(),
            SchemaType::Datetime { .. } => "base.Datetime".to_string(),
            SchemaType::Uuid { .. } => "base.Uuid".to_string(),
            SchemaType::F64 { .. }
            | SchemaType::F32 { .. }
            | SchemaType::U32 { .. }
            | SchemaType::S32 { .. }
            | SchemaType::U16 { .. }
            | SchemaType::S16 { .. }
            | SchemaType::U8 { .. }
            | SchemaType::S8 { .. } => "number".to_string(),
            SchemaType::U64 { .. } | SchemaType::S64 { .. } | SchemaType::Duration { .. } => {
                "bigint".to_string()
            }
            SchemaType::Bool { .. } => "boolean".to_string(),
            SchemaType::Stream {
                inner: Some(inner), ..
            } => format!(
                "base.AgentStream<{}>",
                self.streaming_type_reference(inner)?
            ),
            SchemaType::Binary { .. } => "base.AgentBinary".to_string(),
            SchemaType::Text { .. } => "base.AgentText".to_string(),
            SchemaType::Quantity { .. } => "base.QuantityValue".to_string(),
            SchemaType::Ref { .. } => unreachable!("Ref was resolved before streaming definition"),
            SchemaType::Secret { .. }
            | SchemaType::QuotaToken { .. }
            | SchemaType::PermissionCard { .. }
            | SchemaType::Future { .. }
            | SchemaType::Stream { inner: None, .. } => anyhow::bail!(
                "Cannot emit public TypeScript streaming definition for unsupported schema variant: {typ:?}"
            ),
        })
    }

    pub(crate) fn type_reference(&self, typ: &SchemaType) -> anyhow::Result<String> {
        match self.type_naming.type_name_for_type(typ) {
            Some(name) => Ok(name.to_string()),
            None => {
                // Role-marked unstructured-text/binary variant → ergonomic
                // wrapper type (`base.UnstructuredTextType` / `base.UnstructuredBinaryType`).
                if let Some(restrictions) =
                    unstructured_text_restrictions(self.type_naming.graph(), typ)?
                {
                    return Ok(self.unstructured_text_type(restrictions));
                }
                if let Some(restrictions) =
                    unstructured_binary_restrictions(self.type_naming.graph(), typ)?
                {
                    return Ok(self.unstructured_binary_type(restrictions));
                }
                match typ {
                    SchemaType::String { .. } => Ok("string".to_string()),
                    SchemaType::Char { .. } => Ok("string".to_string()),
                    SchemaType::F64 { .. } => Ok("number".to_string()),
                    SchemaType::F32 { .. } => Ok("number".to_string()),
                    SchemaType::U64 { .. } | SchemaType::S64 { .. } => Ok("bigint".to_string()),
                    SchemaType::U32 { .. } => Ok("number".to_string()),
                    SchemaType::S32 { .. } => Ok("number".to_string()),
                    SchemaType::U16 { .. } => Ok("number".to_string()),
                    SchemaType::S16 { .. } => Ok("number".to_string()),
                    SchemaType::U8 { .. } => Ok("number".to_string()),
                    SchemaType::S8 { .. } => Ok("number".to_string()),
                    SchemaType::Bool { .. } => Ok("boolean".to_string()),
                    SchemaType::Option { inner, .. } => {
                        let inner_ts_type = self.type_reference(inner)?;
                        Ok(format!("{} | undefined", inner_ts_type)) // TODO: use ? in parameter and field positions
                    }
                    SchemaType::List { element, .. } => {
                        if matches!(**element, SchemaType::U8 { .. }) {
                            Ok("Uint8Array".to_string())
                        } else {
                            let inner_ts_type = self.type_reference(element)?;
                            Ok(format!("{}[]", inner_ts_type))
                        }
                    }
                    SchemaType::Tuple { elements, .. } => {
                        let types: Vec<String> = elements
                            .iter()
                            .map(|item| self.type_reference(item))
                            .collect::<Result<_, _>>()?;
                        Ok(format!("[{}]", types.join(", ")))
                    }
                    SchemaType::Result { spec, .. } => {
                        let ok_type = spec
                            .ok
                            .as_deref()
                            .map(|t| self.type_reference(t))
                            .transpose()?
                            .unwrap_or("void".to_string());
                        let err_type = spec
                            .err
                            .as_deref()
                            .map(|t| self.type_reference(t))
                            .transpose()?
                            .unwrap_or("void".to_string());
                        Ok(self.result_type(&ok_type, &err_type))
                    }
                    // Named-composite refs resolve via [`type_name_for_type`]
                    // above; reaching this arm means the type_naming pass
                    // did not register a name for an anonymous composite.
                    // Fall through to an inline `type_definition`.
                    SchemaType::Variant { .. }
                    | SchemaType::Enum { .. }
                    | SchemaType::Flags { .. }
                    | SchemaType::Record { .. } => self.type_definition(typ),
                    SchemaType::Ref { .. } => self.type_definition(typ),
                    // Bare text/binary rich scalars have no TS surface; the
                    // ergonomic wrapper types are reached only via the
                    // role-marked unstructured variant intercepted above.
                    SchemaType::Text { .. } | SchemaType::Binary { .. } => {
                        Ok(self.rich_scalar_type(typ).to_string())
                    }
                    SchemaType::Quantity { .. } => Ok("base.QuantityValue".to_string()),
                    // Same wire shape as `list`; `Uint8Array` for
                    // `fixed-list<u8>`.
                    SchemaType::FixedList { element, .. } => {
                        if matches!(**element, SchemaType::U8 { .. }) {
                            Ok("Uint8Array".to_string())
                        } else {
                            let inner_ts_type = self.type_reference(element)?;
                            Ok(format!("{}[]", inner_ts_type))
                        }
                    }
                    SchemaType::Map { key, value, .. } => {
                        let key_type = self.type_reference(key)?;
                        let value_type = self.type_reference(value)?;
                        Ok(format!("Map<{key_type}, {value_type}>"))
                    }
                    SchemaType::Union { spec, .. } => self.union_tagged_type(spec),
                    SchemaType::Path { .. } => Ok("string".to_string()),
                    SchemaType::Url { .. } => Ok("string".to_string()),
                    SchemaType::Uuid { .. } => Ok("base.Uuid".to_string()),
                    SchemaType::Datetime { .. } => Ok("base.Datetime".to_string()),
                    SchemaType::Duration { .. } => Ok("bigint".to_string()),
                    SchemaType::Secret { .. }
                        if self.mode == TypeScriptBridgeMode::GuestWasmRpc =>
                    {
                        Ok("base.SecretHandle".to_string())
                    }
                    SchemaType::QuotaToken { .. }
                        if self.mode == TypeScriptBridgeMode::GuestWasmRpc =>
                    {
                        Ok("base.QuotaToken".to_string())
                    }
                    SchemaType::PermissionCard { spec, .. }
                        if self.mode == TypeScriptBridgeMode::GuestWasmRpc && spec.polymorphic =>
                    {
                        Ok("base.PolymorphicPermissionCard".to_string())
                    }
                    SchemaType::PermissionCard { .. }
                        if self.mode == TypeScriptBridgeMode::GuestWasmRpc =>
                    {
                        Ok("base.PermissionCard".to_string())
                    }
                    SchemaType::Stream {
                        inner: Some(inner), ..
                    } => Ok(format!("base.AgentStream<{}>", self.type_reference(inner)?)),
                    SchemaType::Secret { .. }
                    | SchemaType::QuotaToken { .. }
                    | SchemaType::PermissionCard { .. }
                    | SchemaType::Future { .. }
                    | SchemaType::Stream { inner: None, .. } => Err(anyhow!(
                        "Cannot emit TypeScript type reference for unsupported schema variant: {typ:?}"
                    )),
                }
            }
        }
    }

    fn type_definition(&self, typ: &SchemaType) -> anyhow::Result<String> {
        if let Some(restrictions) = unstructured_text_restrictions(self.type_naming.graph(), typ)? {
            return Ok(self.unstructured_text_type(restrictions));
        }
        if let Some(restrictions) = unstructured_binary_restrictions(self.type_naming.graph(), typ)?
        {
            return Ok(self.unstructured_binary_type(restrictions));
        }
        // Resolve through `Ref` so the body shape drives the type definition.
        let resolved = self.resolve_ref(typ);
        match resolved {
            SchemaType::Variant { cases, .. } => {
                let mut case_defs = Vec::new();
                for case in cases {
                    let case_name = &case.name;
                    match &case.payload {
                        Some(ty) => {
                            let case_type = self.type_reference(ty)?;
                            case_defs
                                .push(format!("{{\n  tag: '{case_name}'\n  val: {case_type}\n}}"));
                        }
                        None => {
                            // No type means it's a unit variant
                            case_defs.push(format!("{{\n  tag: '{case_name}'\n}}"));
                        }
                    }
                }
                let cases = format!("\n{}", case_defs.join(" |\n"));
                Ok(cases)
            }
            SchemaType::Result { spec, .. } => {
                let ok_type = spec
                    .ok
                    .as_deref()
                    .map(|t| self.type_reference(t))
                    .transpose()?
                    .unwrap_or("void".to_string());
                let err_type = spec
                    .err
                    .as_deref()
                    .map(|t| self.type_reference(t))
                    .transpose()?
                    .unwrap_or("void".to_string());
                Ok(self.result_type(&ok_type, &err_type))
            }
            SchemaType::Option { inner, .. } => {
                let inner_ts_type = self.type_reference(inner)?;
                Ok(format!("{} | undefined", inner_ts_type))
            }
            SchemaType::Enum { cases, .. } => {
                let cases = cases
                    .iter()
                    .map(|case| format!("\"{}\"", case))
                    .collect::<Vec<_>>();
                Ok(cases.join(" | "))
            }
            SchemaType::Flags { flags, .. } => {
                let mut flags_def = String::new();
                flags_def.push_str("{\n");
                for flag_name in self.member_names(flags.iter().map(String::as_str)) {
                    flags_def.push_str(&format!("  {flag_name}: boolean;\n"));
                }
                flags_def.push('}');
                Ok(flags_def)
            }
            SchemaType::Record { fields, .. } => {
                let mut record_def = String::new();
                record_def.push_str("{\n");
                for (field, js_name) in fields
                    .iter()
                    .zip(self.member_names(fields.iter().map(|field| field.name.as_str())))
                {
                    let field_str = if let SchemaType::Option { inner, .. } = &field.body {
                        let field_type = self.type_reference(inner)?;
                        format!("{js_name}?: {field_type};\n")
                    } else {
                        let field_type = self.type_reference(&field.body)?;
                        format!("{js_name}: {field_type};\n")
                    };
                    let indented = indent(&field_str, 2);
                    record_def.push_str(&indented);
                }
                record_def.push('}');
                Ok(record_def)
            }
            SchemaType::Tuple { elements, .. } => {
                let types: Vec<String> = elements
                    .iter()
                    .map(|item| self.type_reference(item))
                    .collect::<Result<_, _>>()?;
                Ok(format!("[{}]", types.join(", ")))
            }
            SchemaType::List { element, .. } => {
                if matches!(**element, SchemaType::U8 { .. }) {
                    Ok("Uint8Array".to_string())
                } else {
                    let inner_type = self.type_reference(element)?;
                    Ok(format!("{}[]", inner_type))
                }
            }
            SchemaType::String { .. } => Ok("string".to_string()),
            SchemaType::Char { .. } => Ok("string".to_string()),
            SchemaType::F64 { .. } => Ok("number".to_string()),
            SchemaType::F32 { .. } => Ok("number".to_string()),
            SchemaType::U64 { .. } | SchemaType::S64 { .. } => Ok("bigint".to_string()),
            SchemaType::U32 { .. } => Ok("number".to_string()),
            SchemaType::S32 { .. } => Ok("number".to_string()),
            SchemaType::U16 { .. } => Ok("number".to_string()),
            SchemaType::S16 { .. } => Ok("number".to_string()),
            SchemaType::U8 { .. } => Ok("number".to_string()),
            SchemaType::S8 { .. } => Ok("number".to_string()),
            SchemaType::Bool { .. } => Ok("boolean".to_string()),
            // Refs are resolved by [`resolve_ref`] above.
            SchemaType::Ref { .. } => {
                unreachable!("Ref was resolved to its body via resolve_ref")
            }
            SchemaType::FixedList { element, .. } => {
                if matches!(**element, SchemaType::U8 { .. }) {
                    Ok("Uint8Array".to_string())
                } else {
                    let inner_type = self.type_reference(element)?;
                    Ok(format!("{}[]", inner_type))
                }
            }
            SchemaType::Map { key, value, .. } => {
                let key_type = self.type_reference(key)?;
                let value_type = self.type_reference(value)?;
                Ok(format!("Map<{key_type}, {value_type}>"))
            }
            SchemaType::Union { spec, .. } => self.union_tagged_type(spec),
            SchemaType::Path { .. } => Ok("string".to_string()),
            SchemaType::Url { .. } => Ok("string".to_string()),
            SchemaType::Uuid { .. } => Ok("base.Uuid".to_string()),
            SchemaType::Datetime { .. } => Ok("base.Datetime".to_string()),
            SchemaType::Duration { .. } => Ok("bigint".to_string()),
            SchemaType::Secret { .. } if self.mode == TypeScriptBridgeMode::GuestWasmRpc => {
                Ok("base.SecretHandle".to_string())
            }
            SchemaType::QuotaToken { .. } if self.mode == TypeScriptBridgeMode::GuestWasmRpc => {
                Ok("base.QuotaToken".to_string())
            }
            SchemaType::PermissionCard { spec, .. }
                if self.mode == TypeScriptBridgeMode::GuestWasmRpc && spec.polymorphic =>
            {
                Ok("base.PolymorphicPermissionCard".to_string())
            }
            SchemaType::PermissionCard { .. }
                if self.mode == TypeScriptBridgeMode::GuestWasmRpc =>
            {
                Ok("base.PermissionCard".to_string())
            }
            SchemaType::Stream {
                inner: Some(inner), ..
            } => Ok(format!("base.AgentStream<{}>", self.type_reference(inner)?)),
            SchemaType::Text { .. } | SchemaType::Binary { .. } => {
                Ok(self.rich_scalar_type(resolved).to_string())
            }
            SchemaType::Quantity { .. } => Ok("base.QuantityValue".to_string()),
            SchemaType::Secret { .. }
            | SchemaType::QuotaToken { .. }
            | SchemaType::PermissionCard { .. }
            | SchemaType::Future { .. }
            | SchemaType::Stream { inner: None, .. } => Err(anyhow!(
                "Cannot emit TypeScript type definition for unsupported schema variant: {typ:?}"
            )),
        }
    }

    /// TS type of a bare `text` or `binary` value.
    fn rich_scalar_type(&self, typ: &SchemaType) -> &'static str {
        match (typ, self.mode) {
            (SchemaType::Text { .. }, TypeScriptBridgeMode::ExternalRest) => "base.AgentText",
            (SchemaType::Text { .. }, TypeScriptBridgeMode::GuestWasmRpc) => GUEST_TEXT_TYPE,
            (_, TypeScriptBridgeMode::ExternalRest) => "base.AgentBinary",
            (_, TypeScriptBridgeMode::GuestWasmRpc) => GUEST_BINARY_TYPE,
        }
    }

    pub(crate) fn library_name(&self) -> String {
        bridge_client_directory_name(&self.agent_type.type_name, self.mode.bridge_mode())
    }

    fn global_config_var_name(&self) -> String {
        format!(
            "{}Configuration",
            self.agent_type.type_name.0.to_lower_camel_case()
        )
    }

    fn test_method_helper_names(&self) -> Vec<[String; 4]> {
        let mut naming = ParameterNaming::new();
        for (_, type_name) in self.type_naming.types() {
            naming.reserve(format!("encode{type_name}"));
            naming.reserve(format!("decode{type_name}"));
        }
        self.agent_type
            .methods
            .iter()
            .map(|method| {
                let method_name = self.to_method_pascal(&method.name);
                [
                    naming.fresh(format!("encode{method_name}Input")),
                    naming.fresh(format!("decode{method_name}Input")),
                    naming.fresh(format!("encode{method_name}Output")),
                    naming.fresh(format!("decode{method_name}Output")),
                ]
            })
            .collect()
    }

    /// Converts a name to a JS/TS identifier.
    pub(crate) fn to_js_ident(&self, name: &str) -> String {
        if self.same_language {
            escape_js_ident(name)
        } else {
            escape_js_ident(name.to_lower_camel_case())
        }
    }

    pub(crate) fn member_names<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let mut naming = ParameterNaming::new();
        names
            .into_iter()
            .map(|name| naming.fresh(self.to_js_ident(name)))
            .collect()
    }

    /// Converts a method name to PascalCase for use in generated function names like `encodeXxxInput`.
    /// These are internal generated names, not user-facing API names, so always use PascalCase.
    fn to_method_pascal(&self, name: &str) -> String {
        name.to_upper_camel_case()
    }
}

#[cfg(test)]
mod streaming_tests {
    use super::*;
    use golem_common::model::Empty;
    use golem_common::model::agent::{AgentTypeName, Snapshotting};
    use golem_common::schema::{AgentConstructorSchema, NamedField, SchemaGraph};
    use tempfile::TempDir;
    use test_r::test;

    #[test]
    fn external_recursive_streaming_method_uses_websocket_only_for_direct_invocation() {
        let nested_input = SchemaType::list(SchemaType::stream(Some(SchemaType::binary(
            BinaryRestrictions::default(),
        ))));
        let recursive_output = SchemaType::option(SchemaType::stream(Some(SchemaType::list(
            SchemaType::stream(Some(SchemaType::u8())),
        ))));
        let agent_type = AgentTypeSchema {
            kind: golem_common::schema::agent::AgentTypeKind::Regular,
            type_name: AgentTypeName("StreamingFixture".to_string()),
            description: String::new(),
            source_language: "rust".to_string(),
            schema: SchemaGraph::empty(),
            constructor: AgentConstructorSchema {
                name: None,
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::parameters(vec![]),
            },
            methods: vec![AgentMethodSchema {
                name: "exchange".to_string(),
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::parameters(vec![NamedField::user_supplied(
                    "lanes",
                    nested_input,
                )]),
                output_schema: OutputSchema::Single(Box::new(recursive_output)),
                http_endpoint: vec![],
                read_only: None,
            }],
            dependencies: vec![],
            mode: AgentMode::Durable,
            http_mount: None,
            snapshotting: Snapshotting::Disabled(Empty {}),
            config: vec![],
        };
        let dir = TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        let mut generator = TypeScriptBridgeGenerator::new(agent_type, target, false).unwrap();
        generator.generate().unwrap();

        let client = std::fs::read_to_string(target.join("streaming-fixture-client.ts")).unwrap();
        assert!(
            client.contains("base.AgentStream<base.AgentBinary>[]"),
            "{client}"
        );
        assert!(
            client.contains("base.AgentStream<base.AgentStream<number>[]> | undefined"),
            "{client}"
        );
        assert!(
            client.contains("base.createStreamingRemoteMethod"),
            "{client}"
        );
        assert!(
            client.contains("kind: 'list', value: { elements:"),
            "{client}"
        );
        assert!(client.contains("(value as any).value"), "{client}");
        assert!(client.contains(".value.streamToken"), "{client}");
        assert!(!client.contains("$stream"), "{client}");
        assert!(!client.contains("$option"), "{client}");
        assert!(!client.contains("readonly exchange:") || !client.contains("exchange.trigger"));
        assert!(!client.contains("exchange.schedule"));
    }
}

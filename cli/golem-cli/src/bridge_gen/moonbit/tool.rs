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

use super::mbt_writer::MoonBitWriter;
use super::moonbit::{
    to_moonbit_constructor_ident, to_moonbit_term_ident, unique_idents_with_reserved,
};
use super::{
    MoonBitBridgeGenerator, emit_schema_graph_literal, guest_codec_source,
    moonbit_char_option_literal, moonbit_string_literal,
};
use crate::bridge_gen::tool_bridge_client_directory_name;
use crate::bridge_gen::tool_common::{
    command_path, field_names, global_surfaces, idx_to_usize, synthetic_agent_type,
};
use crate::fs;
use anyhow::{Context, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use golem_common::schema::agent::contains_stream_in_graph;
use golem_common::schema::find_host_managed_type;
use golem_common::schema::graph::{SchemaGraph, reachable_defs};
use golem_common::schema::tool::canonical::{CanonicalInputField, CanonicalSurfaceRef};
use golem_common::schema::tool::{CommandBody, CommandNode, Tool};
use golem_common::schema::{AgentMethodSchema, InputSchema, OutputSchema};
use heck::ToUpperCamelCase;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone)]
struct ClientNode {
    index: usize,
    struct_name: String,
    provided: Vec<CanonicalSurfaceRef>,
}

type CollectedNames = (
    BTreeMap<usize, ClientNode>,
    BTreeMap<usize, String>,
    Vec<String>,
);

/// Generates a MoonBit guest tool-client module.
pub struct MoonBitToolBridgeGenerator {
    tool: Tool,
    tool_name: String,
    rpc_tool_name: String,
    target_path: Utf8PathBuf,
    inner: MoonBitBridgeGenerator,
    clients: BTreeMap<usize, ClientNode>,
    error_names: BTreeMap<usize, String>,
}

impl MoonBitToolBridgeGenerator {
    pub fn new(tool: Tool, target_path: &Utf8Path, testing: bool) -> anyhow::Result<Self> {
        let tool_name = tool
            .name()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("tool command tree must contain a root command"))?;
        Self::new_with_rpc_tool_name(tool, tool_name, target_path, testing)
    }

    pub fn new_with_rpc_tool_name(
        tool: Tool,
        rpc_tool_name: String,
        target_path: &Utf8Path,
        testing: bool,
    ) -> anyhow::Result<Self> {
        let tool_name = tool
            .name()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("tool command tree must contain a root command"))?;
        let (clients, error_names, reserved) = collect_names(&tool, &tool_name)?;
        let mut synthetic = synthetic_agent_type(&tool, &tool_name)?;
        add_error_multimodal_collection_methods(&tool, &mut synthetic);
        let inner = MoonBitBridgeGenerator::new_guest_with_extra_reserved_names(
            synthetic,
            target_path,
            testing,
            reserved,
        )?;
        Ok(Self {
            tool,
            tool_name,
            rpc_tool_name,
            target_path: target_path.to_path_buf(),
            inner,
            clients,
            error_names,
        })
    }

    pub fn generate(&mut self) -> anyhow::Result<()> {
        if !self.target_path.exists() {
            fs::create_dir_all(&self.target_path)?;
        }
        self.write_module_file()?;
        self.write_client()?;
        Ok(())
    }

    fn write_module_file(&self) -> anyhow::Result<()> {
        self.inner
            .write_module_file_with_name(&tool_bridge_client_directory_name(&self.rpc_tool_name))
    }

    fn write_client(&mut self) -> anyhow::Result<()> {
        let client_dir = self.target_path.join("client");
        fs::create_dir_all(&client_dir)?;
        let content = self.generate_client_source()?;
        let imports = [
            (
                "@asyncCore.",
                "\"golemcloud/golem_sdk/async-core\" @asyncCore",
            ),
            (
                "@types.",
                "\"golemcloud/golem_sdk/interface/golem/core/types\" @types",
            ),
            ("@model.", "\"golemcloud/golem_sdk/schema_model\" @model"),
            ("@schema.", "\"golemcloud/golem_sdk/schema\""),
            (
                "@model_host.",
                "\"golemcloud/golem_sdk/schema_model_host\" @model_host",
            ),
            ("@tool.", "\"golemcloud/golem_sdk/tool\""),
            ("@rpc.", "\"golemcloud/golem_sdk/rpc\""),
            (
                "@systemClock.",
                "\"golemcloud/golem_sdk/interface/wasi/clocks/system-clock\" @systemClock",
            ),
        ]
        .into_iter()
        .filter_map(|(usage, import)| content.contains(usage).then_some(import))
        .map(|import| format!("  {import},"))
        .collect::<Vec<_>>()
        .join("\n");
        fs::write_str(
            client_dir.join("moon.pkg"),
            format!("import {{\n{imports}\n}}\n\nsupported_targets = \"+wasm\"\n"),
        )?;
        fs::write_str(client_dir.join("client.mbt"), content)?;
        Ok(())
    }

    fn generate_client_source(&mut self) -> anyhow::Result<String> {
        let mut writer = MoonBitWriter::new();
        writer.line("// Generated by golem-cli. Do not edit.");
        writer.blank();

        self.client_items(&mut writer)?;
        self.error_items(&mut writer)?;
        self.inner.write_type_definitions(&mut writer)?;
        self.inner.write_guest_codec_support(&mut writer);
        self.inner.write_codecs(&mut writer)?;
        self.inner.write_multimodals(&mut writer)?;
        Ok(writer.finish())
    }

    fn client_items(&mut self, writer: &mut MoonBitWriter) -> anyhow::Result<()> {
        let clients = self.clients.values().cloned().collect::<Vec<_>>();
        for client in clients {
            let node = self.node(client.index)?.clone();
            write_doc(writer, &node);
            writer.line("///|");
            writer.line(format!("pub(all) struct {} {{", client.struct_name));
            writer.indent();
            writer.line("client : @tool.ToolClient");
            writer.line("inherited : Array[(String, @model.SchemaValue)]");
            writer.dedent();
            writer.line("}");
            writer.blank();

            if client.index == 0 {
                writer.line("///|");
                writer.line(format!(
                    "pub fn {}::new() -> {} {{",
                    client.struct_name, client.struct_name
                ));
                writer.indent();
                writer.line(format!(
                    "{{ client: @tool.ToolClient::new({}), inherited: [], }}",
                    moonbit_string_literal(&self.rpc_tool_name)
                ));
                writer.dedent();
                writer.line("}");
                writer.blank();
            }

            writer.line("///|");
            writer.line(format!(
                "pub fn {}::drop(self : {}) -> Unit {{",
                client.struct_name, client.struct_name
            ));
            writer.indent();
            writer.line("self.client.drop()");
            writer.dedent();
            writer.line("}");
            writer.blank();

            self.client_methods(writer, &client)?;
        }
        Ok(())
    }

    fn client_methods(
        &mut self,
        writer: &mut MoonBitWriter,
        client: &ClientNode,
    ) -> anyhow::Result<()> {
        let mut planned = Vec::new();
        let mut preferred = Vec::new();
        if self.node(client.index)?.body.is_some() {
            let name = if client.index == 0 {
                &self.tool_name
            } else {
                &self.node(client.index)?.name
            };
            planned.push((client.index, false));
            preferred.push(to_moonbit_term_ident(name, false));
        }
        for child_index in self.child_indices(client.index)? {
            let child = self.node(child_index)?;
            let has_subcommands = !child.subcommands.is_empty();
            if has_subcommands || child.body.is_some() {
                planned.push((child_index, has_subcommands));
                preferred.push(to_moonbit_term_ident(&child.name, false));
            }
        }
        let names = unique_idents_with_reserved(preferred, &["new", "drop"]);
        let mut generated_names = BTreeSet::from(["new".to_string(), "drop".to_string()]);
        for ((index, accessor), name) in planned.iter().zip(&names) {
            let mut surfaces = vec![name.clone()];
            if !accessor {
                let body = self.node(*index)?.body.as_ref().context("missing body")?;
                surfaces.push(format!("trigger_{name}"));
                surfaces.push(format!("get_{name}_invocation"));
                if !body.stdin.as_ref().is_some_and(|s| s.required) {
                    surfaces.push(format!("schedule_{name}"));
                }
            }
            for surface in surfaces {
                if !generated_names.insert(surface.clone()) {
                    return Err(anyhow!(
                        "generated MoonBit tool client method collision: {surface}"
                    ));
                }
            }
        }
        for ((index, accessor), name) in planned.into_iter().zip(names) {
            if accessor {
                self.accessor_method(writer, index, client, &name)?;
            } else {
                self.leaf_method(writer, index, client, &name, None)?;
                let body = self.node(index)?.body.as_ref().context("missing body")?;
                let scheduled = !body.stdin.as_ref().is_some_and(|s| s.required);
                self.leaf_method(writer, index, client, &name, Some(false))?;
                if scheduled {
                    self.leaf_method(writer, index, client, &name, Some(true))?;
                }
            }
            writer.blank();
        }
        Ok(())
    }

    fn accessor_method(
        &mut self,
        writer: &mut MoonBitWriter,
        child_index: usize,
        parent: &ClientNode,
        method_name: &str,
    ) -> anyhow::Result<()> {
        let child_client = self
            .clients
            .get(&child_index)
            .cloned()
            .context("missing child client")?;
        let child = self.node(child_index)?.clone();
        let fields = global_surfaces(&self.tool, child_index)
            .into_iter()
            .filter(|surface| !parent.provided.contains(surface))
            .map(|surface| self.field(child_index, surface))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let param_names = self.param_names(&fields);
        let params = self.param_decls(&fields, &param_names)?;

        write_doc(writer, &child);
        writer.line("///|");
        writer.line("#warnings(\"-unused_try\")");
        writer.line(format!(
            "pub fn {}::{}(self : {}{}) -> {} {{",
            parent.struct_name,
            method_name,
            parent.struct_name,
            format_params(&params),
            child_client.struct_name
        ));
        writer.indent();
        writer.line("let inherited = self.inherited.copy()");
        for (field, param) in fields.iter().zip(&param_names) {
            let encoded = guest_codec_source(
                self.inner
                    .encode_expr_with_multimodal(param, &field.type_)?,
            );
            if !contains_identifier(&encoded, param) {
                writer.line(format!("let _ = {param}"));
            }
            writer.line(format!("let encoded = try {{ {encoded} }} catch{{"));
            writer.indent();
            writer.line(
                "error => abort(\"failed to encode inherited tool parameter: \" + repr(error))",
            );
            writer.dedent();
            writer.line("}");
            writer.line(format!(
                "inherited.push(({}, encoded))",
                moonbit_string_literal(&field.name)
            ));
        }
        writer.line(format!(
            "{{ client: @tool.ToolClient::new({}), inherited, }}",
            moonbit_string_literal(&self.rpc_tool_name)
        ));
        writer.dedent();
        writer.line("}");
        Ok(())
    }

    fn leaf_method(
        &mut self,
        writer: &mut MoonBitWriter,
        command_index: usize,
        client: &ClientNode,
        method_name: &str,
        accepted: Option<bool>,
    ) -> anyhow::Result<()> {
        let node = self.node(command_index)?.clone();
        let body = node
            .body
            .as_ref()
            .context("leaf method needs command body")?;
        let (_, remaining_fields) = self.leaf_fields(command_index, &client.provided)?;
        let model = self.canonical_model_expr(command_index)?;
        let param_names = self.param_names(&remaining_fields);
        let mut params = self.param_decls(&remaining_fields, &param_names)?;
        let stdin = match (&body.stdin, accepted) {
            (_, Some(true)) => "None",
            (Some(stdin), _) if stdin.required => {
                params.push("stdin : @asyncCore.Stream[Byte]".to_string());
                "Some(stdin)"
            }
            (Some(_), _) => {
                params.push("stdin : @asyncCore.Stream[Byte]?".to_string());
                "stdin"
            }
            (None, _) => "None",
        };
        let error_type = self.error_type(command_index, body);
        let success_type = self.success_type(body)?;
        let has_stdout = body.stdout.is_some();
        let has_stderr = body.stderr.is_some();
        let has_output = accepted.is_none() && (has_stdout || has_stderr);
        let handle_type =
            format!("@rpc.Invocation[Result[{success_type}, @tool.ToolError[{error_type}]]]");
        let client_success_type = if accepted.is_some() {
            handle_type.clone()
        } else if has_output {
            format!("@tool.TypedToolInvocation[{success_type}, {error_type}]")
        } else {
            success_type.clone()
        };

        write_doc(writer, &node);
        writer.line("///|");
        writer.line("#warnings(\"-unused_try\")");
        let emitted_name = match accepted {
            None => method_name.to_string(),
            Some(false) => format!("trigger_{method_name}"),
            Some(true) => format!("schedule_{method_name}"),
        };
        if accepted == Some(true) {
            params.insert(0, "__golem_scheduled_at : @systemClock.Instant".to_string());
        }
        writer.line(format!(
            "pub async fn {}::{}(self : {}{}) -> Result[{}, @tool.ToolError[{}]] {{",
            client.struct_name,
            emitted_name,
            client.struct_name,
            format_params(&params),
            client_success_type,
            error_type
        ));
        writer.indent();
        writer.line(format!("let model : @tool.CanonicalInputModel = {model}"));
        writer.line("let values = self.inherited.copy()");
        for (field, param) in remaining_fields.iter().zip(&param_names) {
            let encoded = guest_codec_source(
                self.inner
                    .encode_expr_with_multimodal(param, &field.type_)?,
            );
            if !contains_identifier(&encoded, param) {
                writer.line(format!("let _ = {param}"));
            }
            writer.line(format!("let encoded = try {{ {encoded} }} catch{{"));
            writer.indent();
            writer.line(format!(
                "error => return Err(@tool.tool_protocol_error(\"failed to encode tool parameter {}: \" + repr(error)))",
                field.name.replace('"', "\\\"")
            ));
            writer.dedent();
            writer.line("}");
            writer.line(format!(
                "values.push(({}, encoded))",
                moonbit_string_literal(&field.name)
            ));
        }
        writer.line("let input = try {");
        writer.indent();
        writer.line("@tool.build_canonical_input(model, values)");
        writer.dedent();
        writer.line("} catch{");
        writer.indent();
        writer.line("error => return Err(@tool.tool_protocol_error(repr(error)))");
        writer.dedent();
        writer.line("}");

        let path = moonbit_string_array(
            &command_path(&self.tool, command_index)?
                .into_iter()
                .skip(1)
                .collect::<Vec<_>>(),
        );
        let error_decoder = if body.errors.is_empty() {
            "fn(_, _) { None }".to_string()
        } else {
            error_decoder_name(
                self.error_names
                    .get(&command_index)
                    .context("missing error enum")?,
            )
        };
        let wire_error_decoder = if body.errors.is_empty() {
            "fn(_, _) { None }".to_string()
        } else {
            let names = moonbit_string_array(
                &body
                    .errors
                    .iter()
                    .map(|error| error.name.clone())
                    .collect::<Vec<_>>(),
            );
            format!(
                "fn(name, payload) {{ if !{names}.contains(name) {{ return None }}; let decoded = @model_host.typed_schema_value_from_wit(payload) catch {{ error => return Some(Err(repr(error))) }}; let outcome = {error_decoder}(name, decoded); if outcome is Some(Err(_)) {{ decoded.value.release_resources(@model_host.resource_drops()) }}; outcome }}"
            )
        };
        if let Some(scheduled) = accepted {
            let call = if scheduled {
                format!(
                    "self.client.schedule(__golem_scheduled_at, {path}, input, {error_decoder})"
                )
            } else {
                format!("self.client.trigger({path}, input, {stdin}, {error_decoder})")
            };
            writer.line(format!("match {call} {{"));
            writer.indent();
            writer.line("Err(error) => Err(error)");
            writer.line("Ok(invocation) => Ok(invocation.map(fn(outcome) {");
            writer.indent();
            writer.line("outcome.bind(fn(result) {");
            writer.indent();
            self.result_decode(writer, body, false)?;
            writer.dedent();
            writer.line("})");
            writer.dedent();
            writer.line("}))");
            writer.dedent();
            writer.line("}");
            writer.dedent();
            writer.line("}");
            if !scheduled {
                writer.blank();
                writer.line("///|");
                writer.line(format!("pub fn {}::get_{}_invocation(_self : {}, id : @rpc.InvocationId) -> {handle_type} {{", client.struct_name, method_name, client.struct_name));
                writer.indent();
                writer.line(format!(
                    "@tool.get_invocation(id, {wire_error_decoder}, fn(result) {{"
                ));
                writer.indent();
                self.result_decode(writer, body, true)?;
                writer.dedent();
                writer.line("})");
                writer.dedent();
                writer.line("}");
            }
            return Ok(());
        }
        if has_output {
            writer.line("let input = try {");
            writer.indent();
            writer.line("errdefer {");
            writer.indent();
            writer.line("input.value.rollback_input_resources(@model_host.resource_drops())");
            if let Some(spec) = &body.stdin {
                writer.line(if spec.required {
                    "@asyncCore.protect_from_cancel(() => { stdin.drop() })"
                } else {
                    "if stdin is Some(stream) { @asyncCore.protect_from_cancel(() => { stream.drop() }) }"
                });
            }
            writer.dedent();
            writer.line("}");
            writer.line("@model.typed_schema_value_to_wit_async(input)");
            writer.dedent();
            writer.line("} catch {");
            writer.indent();
            writer.line("error => return Err(@tool.tool_protocol_error(\"failed to encode tool input: \" + repr(error)))");
            writer.dedent();
            writer.line("}");
            writer.line(format!(
                "match self.client.start({path}, input, {stdin}, {has_stdout}, {has_stderr}, {wire_error_decoder}) {{"
            ));
            writer.indent();
            writer.line("Err(error) => Err(error)");
            writer.line(format!(
                "Ok(invocation) => @tool.typed_invocation(invocation, {has_stdout}, {has_stderr}, fn(result) {{"
            ));
            writer.indent();
            self.result_decode(writer, body, true)?;
            writer.dedent();
            writer.line("})");
            writer.dedent();
            writer.line("}");
            writer.dedent();
            writer.line("}");
            return Ok(());
        }

        let invoke = if body.errors.is_empty() {
            format!("self.client.invoke_and_await_no_tool_error({path}, input, {stdin})")
        } else {
            format!("self.client.invoke_and_await({path}, input, {stdin}, {error_decoder})")
        };
        writer.line(format!("match {invoke} {{"));
        writer.indent();
        writer.line("Err(error) => Err(error)");
        writer.line("Ok(result) => {");
        writer.indent();
        self.result_decode(writer, body, false)?;
        writer.dedent();
        writer.line("}");
        writer.dedent();
        writer.line("}");
        writer.dedent();
        writer.line("}");
        Ok(())
    }

    fn result_decode(
        &self,
        writer: &mut MoonBitWriter,
        body: &CommandBody,
        wire: bool,
    ) -> anyhow::Result<()> {
        if wire {
            writer.line("let result_value = match result.result {");
            writer.indent();
            writer.line("None => None");
            writer.line("Some(value) => try { Some(@model_host.typed_schema_value_from_wit(value)) } catch {");
            writer.indent();
            writer.line("error => return Err(@tool.tool_protocol_error(\"failed to decode tool result: \" + repr(error)))");
            writer.dedent();
            writer.line("}");
            writer.dedent();
            writer.line("}");
        } else {
            writer.line("let result_value = result.result");
        }
        if let Some(result) = &body.result {
            writer.line("let typed = match @tool.expect_value(result_value) {");
            writer.indent();
            writer.line("Ok(value) => value");
            writer.line("Err(error) => return Err(error)");
            writer.dedent();
            writer.line("}");
            let decoded = guest_codec_source(
                self.inner
                    .decode_expr_with_multimodal("typed.value", &result.type_)?,
            );
            writer.line(format!("let decoded = try {{ {decoded} }} catch{{"));
            writer.indent();
            writer.line("error => return Err(@tool.tool_protocol_error(\"failed to decode tool result: \" + repr(error)))");
            writer.dedent();
            writer.line("}");
            writer.line("Ok(decoded)");
        } else {
            writer.line("match @tool.expect_no_value(result_value) {");
            writer.indent();
            writer.line("Err(error) => Err(error)");
            writer.line("Ok(_) => Ok(())");
            writer.dedent();
            writer.line("}");
        }
        Ok(())
    }

    fn success_type(&self, body: &CommandBody) -> anyhow::Result<String> {
        let value = body
            .result
            .as_ref()
            .map(|result| self.inner.type_reference_with_multimodal(&result.type_))
            .transpose()?;
        Ok(value.unwrap_or_else(|| "Unit".to_string()))
    }

    fn error_items(&self, writer: &mut MoonBitWriter) -> anyhow::Result<()> {
        for (command_index, error_name) in &self.error_names {
            let body = self
                .node(*command_index)?
                .body
                .as_ref()
                .context("error enum command has no body")?;
            let variants = error_variant_names(body);
            // Streams and host-managed values (secrets, quota tokens, permission cards) have
            // no `Eq`, so an error that carries one cannot derive it.
            let mut comparable = true;
            for payload in body.errors.iter().filter_map(|case| case.payload.as_ref()) {
                if contains_stream_in_graph(&self.tool.schema, payload)
                    || find_host_managed_type(&self.tool.schema, payload)?.is_some()
                {
                    comparable = false;
                }
            }
            writer.line("///|");
            if comparable {
                writer.line("#derive(Eq)");
            }
            writer.line(format!("pub(all) enum {error_name} {{"));
            writer.indent();
            for (case, variant) in body.errors.iter().zip(&variants) {
                if let Some(payload) = &case.payload {
                    writer.line(format!(
                        "{variant}({})",
                        self.inner.type_reference_with_multimodal(payload)?
                    ));
                } else {
                    writer.line(variant);
                }
            }
            writer.dedent();
            writer.line("}");
            writer.blank();
            if comparable {
                writer.line(format!(
                    "pub extend {error_name} with Eq::{{equal, not_equal}}"
                ));
                writer.blank();
            }

            writer.line("///|");
            writer.line(format!(
                "fn {}(name : String, value : @model.TypedSchemaValue) -> Result[{error_name}, String]? {{",
                error_decoder_name(error_name)
            ));
            writer.indent();
            writer.line("match name {");
            writer.indent();
            let mut grouped = BTreeMap::<&str, Vec<_>>::new();
            for (case, variant) in body.errors.iter().zip(&variants) {
                grouped
                    .entry(case.name.as_str())
                    .or_default()
                    .push((case, variant));
            }
            for (name, cases) in grouped {
                writer.line(format!("{} => {{", moonbit_string_literal(name)));
                writer.indent();
                for (case, variant) in cases {
                    let (typ, decode) = match &case.payload {
                        Some(payload) => (
                            self.inner.type_reference_with_multimodal(payload)?,
                            guest_codec_source(
                                self.inner
                                    .decode_expr_with_multimodal("value.value", payload)?,
                            ),
                        ),
                        None => (
                            "Unit".to_string(),
                            guest_codec_source(self.inner.decode_expr(
                                "value.value",
                                &golem_common::schema::SchemaType::tuple(vec![]),
                                0,
                            )?),
                        ),
                    };
                    writer.line(format!("let decoded : {typ}? = try {{"));
                    writer.indent();
                    writer.line(format!("Some({decode})"));
                    writer.dedent();
                    writer.line("} catch{");
                    writer.indent();
                    writer.line("_ => None");
                    writer.dedent();
                    writer.line("}");
                    writer.line(if case.payload.is_some() {
                        "if decoded is Some(payload) {"
                    } else {
                        "if decoded is Some(_) {"
                    });
                    writer.indent();
                    if case.payload.is_some() {
                        writer.line(format!("return Some(Ok({error_name}::{variant}(payload)))"));
                    } else {
                        writer.line(format!("return Some(Ok({error_name}::{variant}))"));
                    }
                    writer.dedent();
                    writer.line("}");
                }
                writer.line("Some(Err(\"remote tool error payload is malformed for case `\" + name + \"`\"))");
                writer.dedent();
                writer.line("}");
            }
            writer.line("_ => None");
            writer.dedent();
            writer.line("}");
            writer.dedent();
            writer.line("}");
            writer.blank();
        }
        Ok(())
    }

    fn canonical_model_expr(&self, command_index: usize) -> anyhow::Result<String> {
        let model = self
            .tool
            .canonical_input_model(command_index)
            .map_err(|error| anyhow!("failed to build canonical tool input model: {error}"))?;
        let field_graphs = model
            .fields
            .iter()
            .map(|field| FieldGraph {
                graph: SchemaGraph {
                    defs: reachable_defs(&self.tool.schema, &field.type_),
                    root: field.type_.clone(),
                },
            })
            .collect::<Vec<_>>();
        let field_exprs = model
            .fields
            .iter()
            .zip(&field_graphs)
            .map(|(field, field_graph)| {
                format!(
                    "@tool.CanonicalInputField::{{ name: {}, aliases: {}, short: {}, type_: {} }}",
                    moonbit_string_literal(&field.name),
                    moonbit_string_array(&field.aliases),
                    moonbit_char_option_literal(field.short),
                    emit_schema_graph_literal(&field_graph.graph)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        Ok(format!(
            "@tool.CanonicalInputModel::{{ fields: [{field_exprs}], record_graph: {} }}",
            emit_schema_graph_literal(&model.record_schema)
        ))
    }

    fn leaf_fields(
        &self,
        command_index: usize,
        provided: &[CanonicalSurfaceRef],
    ) -> anyhow::Result<(Vec<CanonicalInputField>, Vec<CanonicalInputField>)> {
        let provided_fields = provided
            .iter()
            .map(|surface| self.field(command_index, *surface))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let provided_names = provided_fields
            .iter()
            .flat_map(field_names)
            .collect::<BTreeSet<_>>();
        let mut remaining = Vec::new();
        for surface in self.tool.canonical_input_surfaces(command_index) {
            let field = self.field(command_index, surface)?;
            if provided.contains(&surface)
                || field_names(&field)
                    .into_iter()
                    .any(|name| provided_names.contains(&name))
            {
                continue;
            }
            remaining.push(field);
        }
        Ok((provided_fields, remaining))
    }

    fn param_names(&self, fields: &[CanonicalInputField]) -> Vec<String> {
        let mut reserved = vec![
            "self",
            "__golem_scheduled_at",
            "stdin",
            "client",
            "inherited",
            "drop_tool_stdout",
            "encoded",
            "model",
            "values",
            "input",
            "result",
            "typed",
            "decoded",
            "stdout",
            "error",
            "value",
            "payload",
            "e0",
            "k0",
            "v0",
            "entries0",
            "m0",
            "entry0",
            "elems0",
            "tup0",
            "p0",
            "vp",
            "ub",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        for index in 0..64 {
            reserved.push(format!("te0_{index}"));
        }
        let reserved = reserved.iter().map(String::as_str).collect::<Vec<_>>();
        unique_idents_with_reserved(
            fields
                .iter()
                .map(|field| to_moonbit_term_ident(&field.name, false))
                .collect(),
            &reserved,
        )
    }

    fn param_decls(
        &self,
        fields: &[CanonicalInputField],
        names: &[String],
    ) -> anyhow::Result<Vec<String>> {
        fields
            .iter()
            .zip(names)
            .map(|(field, name)| {
                Ok(format!(
                    "{name} : {}",
                    self.inner.type_reference_with_multimodal(&field.type_)?
                ))
            })
            .collect()
    }

    fn error_type(&self, command_index: usize, body: &CommandBody) -> String {
        if body.errors.is_empty() {
            "@tool.NoToolError".to_string()
        } else {
            self.error_names
                .get(&command_index)
                .expect("error enum name")
                .clone()
        }
    }

    fn node(&self, index: usize) -> anyhow::Result<&CommandNode> {
        self.tool
            .commands
            .nodes
            .get(index)
            .ok_or_else(|| anyhow!("command node index {index} out of bounds"))
    }

    fn child_indices(&self, index: usize) -> anyhow::Result<Vec<usize>> {
        self.node(index)?
            .subcommands
            .iter()
            .map(|index| idx_to_usize(*index))
            .collect()
    }

    fn field(
        &self,
        command_index: usize,
        surface: CanonicalSurfaceRef,
    ) -> anyhow::Result<CanonicalInputField> {
        self.tool
            .canonical_field_for_surface(command_index, surface)
            .ok_or_else(|| {
                anyhow!("canonical surface {surface:?} did not resolve for command {command_index}")
            })
    }
}

fn add_error_multimodal_collection_methods(
    tool: &Tool,
    synthetic: &mut golem_common::schema::AgentTypeSchema,
) {
    let schemas = tool.commands.nodes.iter().flat_map(|node| {
        node.body
            .iter()
            .flat_map(|body| body.errors.iter().filter_map(|case| case.payload.clone()))
    });
    synthetic.methods.extend(
        schemas
            .enumerate()
            .map(|(index, schema)| AgentMethodSchema {
                name: format!("__tool_multimodal_{index}"),
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::parameters(vec![]),
                output_schema: OutputSchema::Single(Box::new(schema)),
                http_endpoint: vec![],
                read_only: None,
            }),
    );
}

struct FieldGraph {
    graph: SchemaGraph,
}

fn format_params(params: &[String]) -> String {
    if params.is_empty() {
        String::new()
    } else {
        format!(", {}", params.join(", "))
    }
}

fn moonbit_string_array(values: &[String]) -> String {
    format!(
        "[{}]",
        values
            .iter()
            .map(|value| moonbit_string_literal(value))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn write_doc(writer: &mut MoonBitWriter, node: &CommandNode) {
    writer.doc(&node.doc.summary);
    if !node.doc.summary.is_empty() && !node.doc.description.is_empty() {
        writer.line("///");
    }
    writer.doc(&node.doc.description);
}

fn error_variant_names(body: &CommandBody) -> Vec<String> {
    unique_idents_with_reserved(
        body.errors
            .iter()
            .map(|case| to_moonbit_constructor_ident(&case.name, false))
            .collect(),
        &[],
    )
}

fn error_decoder_name(error_name: &str) -> String {
    format!("decode_{}_error", to_moonbit_term_ident(error_name, false))
}

fn contains_identifier(source: &str, identifier: &str) -> bool {
    source.match_indices(identifier).any(|(start, _)| {
        let end = start + identifier.len();
        let before = source[..start].chars().next_back();
        let after = source[end..].chars().next();
        !before.is_some_and(is_identifier_char) && !after.is_some_and(is_identifier_char)
    })
}

fn is_identifier_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn collect_names(tool: &Tool, tool_name: &str) -> anyhow::Result<CollectedNames> {
    let mut clients = BTreeMap::new();
    let mut error_names = BTreeMap::new();
    let mut reserved = BTreeSet::new();
    let mut used = ["CodecError", "UnstructuredText", "UnstructuredBinary"]
        .into_iter()
        .map(str::to_string)
        .collect();
    collect_node_names(
        tool,
        tool_name,
        0,
        Vec::new(),
        Vec::new(),
        &mut clients,
        &mut error_names,
        &mut used,
        &mut reserved,
    )?;
    Ok((clients, error_names, reserved.into_iter().collect()))
}

#[allow(clippy::too_many_arguments)]
fn collect_node_names(
    tool: &Tool,
    tool_name: &str,
    index: usize,
    path: Vec<String>,
    provided: Vec<CanonicalSurfaceRef>,
    clients: &mut BTreeMap<usize, ClientNode>,
    error_names: &mut BTreeMap<usize, String>,
    used: &mut BTreeSet<String>,
    reserved: &mut BTreeSet<String>,
) -> anyhow::Result<()> {
    let node = tool
        .commands
        .nodes
        .get(index)
        .context("command index out of bounds")?;
    if !node.subcommands.is_empty() || index == 0 {
        let struct_name = unique_name(client_struct_name(tool_name, &path), used);
        reserved.insert(struct_name.clone());
        clients.insert(
            index,
            ClientNode {
                index,
                struct_name,
                provided: provided.clone(),
            },
        );
    }
    if node
        .body
        .as_ref()
        .is_some_and(|body| !body.errors.is_empty())
    {
        let error_name = unique_name(error_enum_name(tool_name, &path), used);
        reserved.insert(error_name.clone());
        error_names.insert(index, error_name);
    }
    for child_index in &node.subcommands {
        let child_index = idx_to_usize(*child_index)?;
        let child = tool
            .commands
            .nodes
            .get(child_index)
            .context("child command index out of bounds")?;
        let mut child_path = path.clone();
        child_path.push(child.name.clone());
        let mut child_provided = provided.clone();
        child_provided.extend(
            global_surfaces(tool, child_index)
                .into_iter()
                .filter(|surface| !provided.contains(surface)),
        );
        collect_node_names(
            tool,
            tool_name,
            child_index,
            child_path,
            child_provided,
            clients,
            error_names,
            used,
            reserved,
        )?;
    }
    Ok(())
}

fn client_struct_name(tool_name: &str, path: &[String]) -> String {
    projected_type_name(tool_name, path, "Client")
}

fn error_enum_name(tool_name: &str, path: &[String]) -> String {
    projected_type_name(tool_name, path, "Error")
}

fn projected_type_name(tool_name: &str, path: &[String], suffix: &str) -> String {
    let mut name = tool_name.to_upper_camel_case();
    for segment in path {
        name.push_str(&segment.to_upper_camel_case());
    }
    if name.is_empty() || !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        name = format!("Tool{name}");
    }
    name.push_str(suffix);
    name
}

fn unique_name(preferred: String, used: &mut BTreeSet<String>) -> String {
    if used.insert(preferred.clone()) {
        return preferred;
    }
    for suffix in 2.. {
        let candidate = format!("{preferred}{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::schema::graph::SchemaTypeDef;
    use golem_common::schema::metadata::TypeId;
    use golem_common::schema::schema_type::VariantCaseType;
    use golem_common::schema::tool::validation::validate_tool;
    use golem_common::schema::tool::{
        CommandBody, CommandIndex, CommandTree, Doc, ErrorCase, ErrorKind, Formatter, Globals,
        OptionShape, OptionSpec, Positional, Positionals, ResultSpec, StreamSpec,
    };
    use golem_common::schema::{MetadataEnvelope, Role, SchemaType, SecretSpec};
    use test_r::test;

    fn doc(summary: &str) -> Doc {
        Doc {
            summary: summary.to_string(),
            description: String::new(),
            examples: vec![],
        }
    }

    fn body() -> CommandBody {
        CommandBody {
            prompt_hint: None,
            positionals: Positionals::default(),
            options: vec![],
            flags: vec![],
            constraints: vec![],
            stdin: None,
            stdout: None,
            stderr: None,
            result: None,
            errors: vec![],
            annotations: None,
        }
    }

    fn node(name: &str) -> CommandNode {
        CommandNode {
            name: name.to_string(),
            aliases: vec![],
            doc: doc(name),
            http: None,
            globals: Globals::default(),
            subcommands: vec![],
            body: None,
        }
    }

    fn positional(name: &str, type_: SchemaType) -> Positional {
        Positional {
            name: name.to_string(),
            doc: doc(name),
            value_name: None,
            type_,
            default: None,
            required: true,
            accepts_stdio: false,
        }
    }

    fn option(long: &str, shape: OptionShape) -> OptionSpec {
        OptionSpec {
            long: long.to_string(),
            short: None,
            aliases: vec![],
            doc: doc(long),
            value_name: None,
            shape,
            default: None,
            required: false,
            env_var: None,
        }
    }

    fn multimodal_string() -> SchemaType {
        let variant = SchemaType::variant(vec![VariantCaseType {
            name: "text".to_string(),
            payload: Some(SchemaType::string()),
            metadata: MetadataEnvelope::default(),
        }]);
        let mut multimodal = SchemaType::list(variant);
        multimodal.metadata_mut().role = Some(Role::Multimodal);
        multimodal
    }

    fn test_tool() -> Tool {
        let mut root = node("search");
        root.body = Some(CommandBody {
            positionals: Positionals {
                fixed: vec![positional("pattern", SchemaType::string())],
                tail: None,
            },
            stdin: Some(StreamSpec {
                doc: doc("stdin"),
                mime: vec![],
                required: false,
            }),
            stdout: Some(StreamSpec {
                doc: doc("stdout"),
                mime: vec![],
                required: false,
            }),
            result: Some(ResultSpec {
                type_: SchemaType::list(SchemaType::string()),
                doc: doc("matches"),
                formatters: vec![],
                default_formatter: String::new(),
            }),
            errors: vec![
                ErrorCase {
                    name: "bad-pattern".to_string(),
                    doc: doc("bad pattern"),
                    kind: ErrorKind::UsageError,
                    exit_code: 2,
                    payload: Some(SchemaType::string()),
                },
                ErrorCase {
                    name: "no-match".to_string(),
                    doc: doc("no match"),
                    kind: ErrorKind::RuntimeError,
                    exit_code: 1,
                    payload: None,
                },
            ],
            ..body()
        });
        root.subcommands = vec![
            CommandIndex(1),
            CommandIndex(3),
            CommandIndex(4),
            CommandIndex(5),
            CommandIndex(6),
        ];

        let mut admin = node("admin");
        admin.globals.options = vec![option("profile", OptionShape::Scalar(SchemaType::string()))];
        admin.subcommands = vec![CommandIndex(2)];

        let mut reset = node("reset");
        reset.body = Some(CommandBody {
            stdout: Some(StreamSpec {
                doc: doc("stdout"),
                mime: vec![],
                required: true,
            }),
            ..body()
        });

        let mut required_pair = node("required-pair");
        required_pair.body = Some(CommandBody {
            stdout: Some(StreamSpec {
                doc: doc("stdout"),
                mime: vec![],
                required: true,
            }),
            result: Some(ResultSpec {
                type_: SchemaType::u64(),
                doc: doc("value"),
                formatters: vec![],
                default_formatter: String::new(),
            }),
            ..body()
        });

        let mut value_only = node("value-only");
        value_only.body = Some(CommandBody {
            result: Some(ResultSpec {
                type_: SchemaType::u64(),
                doc: doc("value"),
                formatters: vec![],
                default_formatter: String::new(),
            }),
            ..body()
        });

        let mut optional_stdout = node("optional-stdout");
        optional_stdout.body = Some(CommandBody {
            stdout: Some(StreamSpec {
                doc: doc("stdout"),
                mime: vec![],
                required: false,
            }),
            ..body()
        });

        let mut empty = node("empty");
        empty.body = Some(body());

        Tool {
            version: "1".to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree {
                nodes: vec![
                    root,
                    admin,
                    reset,
                    required_pair,
                    value_only,
                    optional_stdout,
                    empty,
                ],
            },
            schema: SchemaGraph::empty(),
        }
    }

    #[test]
    fn tool_generation_separates_presented_root_from_rpc_name() {
        let dir = tempfile::TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        let mut generator = MoonBitToolBridgeGenerator::new_with_rpc_tool_name(
            test_tool(),
            "runtime-search".to_string(),
            target,
            true,
        )
        .unwrap();
        generator.generate().unwrap();
        let source = std::fs::read_to_string(target.join("client/client.mbt")).unwrap();
        for expected in [
            "pub(all) struct SearchClient",
            "pub(all) struct SearchAdminClient",
            "pub(all) enum SearchError",
            "pub async fn SearchClient::search(",
            "pub fn SearchClient::admin(",
            "pub async fn SearchAdminClient::reset(",
            "self.client.start([],",
            "self.client.start([\"admin\", \"reset\"],",
            "self.client.start([\"required-pair\"],",
            "self.client.invoke_and_await_no_tool_error([\"value-only\"],",
            "self.client.start([\"optional-stdout\"],",
            "self.client.invoke_and_await_no_tool_error([\"empty\"],",
        ] {
            assert!(source.contains(expected), "missing {expected}:\n{source}");
        }
        assert_eq!(
            source
                .matches("@tool.ToolClient::new(\"runtime-search\")")
                .count(),
            2,
            "{source}"
        );
        assert!(!source.contains("@tool.ToolClient::new(\"search\")"));
        let manifest = std::fs::read_to_string(target.join("moon.mod")).unwrap();
        assert!(manifest.contains("name = \"runtime-search-tool-guest-client\""));
    }

    #[test]
    fn tool_generation_emits_native_api() {
        let dir = tempfile::TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        let mut generator = MoonBitToolBridgeGenerator::new(test_tool(), target, true).unwrap();
        generator.generate().unwrap();

        let source = std::fs::read_to_string(target.join("client/client.mbt")).unwrap();
        for expected in [
            "pub(all) struct SearchClient",
            "pub async fn SearchClient::search(",
            "pub fn SearchClient::admin(",
            "pub async fn SearchAdminClient::reset(",
            "#derive(Eq)\npub(all) enum SearchError",
            "pub extend SearchError with Eq::{equal, not_equal}",
            "@tool.build_canonical_input(model, values)",
            "@tool.CanonicalInputModel::{ fields:",
            "@asyncCore.Stream[Byte]?",
            "pub fn SearchAdminClient::drop",
            "pub async fn SearchClient::trigger_value_only(",
            "pub async fn SearchClient::schedule_value_only(",
            "pub fn SearchClient::get_value_only_invocation(",
            "@rpc.Invocation[Result[UInt64, @tool.ToolError[@tool.NoToolError]]]",
            "self.client.trigger([\"value-only\"],",
            "self.client.schedule(__golem_scheduled_at, [\"value-only\"],",
            "@model.typed_schema_value_to_wit_async(input)",
        ] {
            assert!(source.contains(expected), "missing {expected}:\n{source}");
        }
        assert!(source.contains("::trigger_required_pair("));
        assert!(source.contains("::schedule_required_pair("));
        assert!(source.contains("::get_required_pair_invocation("));
        assert!(!source.contains("async_invoke_and_await"));
        let package = std::fs::read_to_string(target.join("client/moon.pkg")).unwrap();
        assert!(package.contains("golemcloud/golem_sdk/rpc"));
        assert!(package.contains("golemcloud/golem_sdk/interface/wasi/clocks/system-clock"));
    }

    #[test]
    fn tool_generation_accepts_required_outputs_and_preserves_stdin_restrictions() {
        for (stdout, stderr) in [(true, false), (false, true), (true, true)] {
            for required_stdin in [false, true] {
                let dir = tempfile::TempDir::new().unwrap();
                let target = Utf8Path::from_path(dir.path()).unwrap();
                let mut tool = test_tool();
                let body = tool.commands.nodes[0].body.as_mut().unwrap();
                let output = StreamSpec {
                    doc: doc("output"),
                    mime: vec![],
                    required: true,
                };
                body.stdout = stdout.then(|| output.clone());
                body.stderr = stderr.then_some(output);
                body.stdin.as_mut().unwrap().required = required_stdin;
                let mut generator = MoonBitToolBridgeGenerator::new(tool, target, true).unwrap();
                generator.generate().unwrap();
                let source = std::fs::read_to_string(target.join("client/client.mbt")).unwrap();
                assert!(source.contains("::trigger_search("));
                assert!(source.contains("::get_search_invocation("));
                assert_eq!(source.contains("::schedule_search("), !required_stdin);
                assert!(
                    source.contains("self.client.trigger([], input, Some(stdin),")
                        || !required_stdin
                );
                assert!(source.contains("@tool.get_invocation(id,"));
            }
        }
    }

    #[test]
    fn tool_generation_preserves_deadline_arguments_and_prehost_stdin_cleanup() {
        for required in [false, true] {
            let dir = tempfile::TempDir::new().unwrap();
            let target = Utf8Path::from_path(dir.path()).unwrap();
            let mut tool = test_tool();
            let body = tool.commands.nodes[0].body.as_mut().unwrap();
            body.stdin.as_mut().unwrap().required = required;
            body.positionals
                .fixed
                .push(positional("scheduled_at", SchemaType::string()));
            body.positionals
                .fixed
                .push(positional("__golem_scheduled_at", SchemaType::string()));
            let mut generator = MoonBitToolBridgeGenerator::new(tool, target, true).unwrap();
            generator.generate().unwrap();
            let source = std::fs::read_to_string(target.join("client/client.mbt")).unwrap();
            assert!(source.contains("scheduled_at : String"), "{source}");
            if !required {
                assert!(
                    source.contains("__golem_scheduled_at : @systemClock.Instant"),
                    "{source}"
                );
                assert!(
                    !source.contains("__golem_scheduled_at : String"),
                    "{source}"
                );
            }
            let start = source.find("pub async fn SearchClient::search(").unwrap();
            let end = source[start..].find("match self.client.start").unwrap() + start;
            let prehost = &source[start..end];
            assert!(prehost.contains("errdefer {"), "{prehost}");
            assert!(
                prehost.contains(if required {
                    "@asyncCore.protect_from_cancel(() => { stdin.drop() })"
                } else {
                    "if stdin is Some(stream) { @asyncCore.protect_from_cancel(() => { stream.drop() }) }"
                }),
                "{prehost}"
            );
            assert!(!prehost.contains("drop_sync"), "{prehost}");
            assert!(
                source.contains(".contains(name) { return None }"),
                "{source}"
            );
            assert!(
                source.contains("if outcome is Some(Err(_)) { decoded.value.release_resources"),
                "{source}"
            );
        }
    }

    #[test]
    fn tool_generation_avoids_fixed_codec_type_names() {
        let dir = tempfile::TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        let mut tool = test_tool();
        tool.commands.nodes[0].name = "codec".to_string();
        let mut generator = MoonBitToolBridgeGenerator::new(tool, target, true).unwrap();
        generator.generate().unwrap();

        let source = std::fs::read_to_string(target.join("client/client.mbt")).unwrap();
        assert!(source.contains("pub(all) enum CodecError2"), "{source}");
    }

    #[test]
    fn tool_generation_supports_valid_multimodal_results() {
        let mut root = node("render");
        root.body = Some(CommandBody {
            result: Some(ResultSpec {
                type_: multimodal_string(),
                doc: doc("rendered modalities"),
                formatters: vec![Formatter {
                    name: "json".to_string(),
                    doc: doc("json"),
                }],
                default_formatter: "json".to_string(),
            }),
            ..body()
        });
        let tool = Tool {
            version: "1".to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree { nodes: vec![root] },
            schema: SchemaGraph::empty(),
        };
        validate_tool(&tool).expect("multimodal output is a valid tool result schema");

        let dir = tempfile::TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        let mut generator = MoonBitToolBridgeGenerator::new(tool, target, true).unwrap();
        generator
            .generate()
            .expect("valid multimodal tool result should generate");
    }

    #[test]
    fn tool_generation_supports_valid_multimodal_error_payloads() {
        let mut root = node("render");
        root.body = Some(CommandBody {
            errors: vec![ErrorCase {
                name: "render-failed".to_string(),
                doc: doc("render failed"),
                kind: ErrorKind::RuntimeError,
                exit_code: 1,
                payload: Some(multimodal_string()),
            }],
            ..body()
        });
        let tool = Tool {
            version: "1".to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree { nodes: vec![root] },
            schema: SchemaGraph::empty(),
        };
        validate_tool(&tool).expect("multimodal output is a valid tool error payload schema");

        let dir = tempfile::TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        let mut generator = MoonBitToolBridgeGenerator::new(tool, target, true).unwrap();
        generator
            .generate()
            .expect("valid multimodal tool error payload should generate");
    }

    #[test]
    fn tool_generation_omits_eq_for_error_payloads_without_eq() {
        for (name, error, payload) in [
            (
                "echo-secret",
                "EchoSecretError",
                SchemaType::secret(SecretSpec::default()),
            ),
            (
                "echo-stream",
                "EchoStreamError",
                SchemaType::stream(Some(SchemaType::u32())),
            ),
        ] {
            let mut root = node(name);
            root.body = Some(CommandBody {
                errors: vec![ErrorCase {
                    name: "returned".to_string(),
                    doc: doc("returned"),
                    kind: ErrorKind::RuntimeError,
                    exit_code: 1,
                    payload: Some(payload),
                }],
                ..body()
            });
            let tool = Tool {
                version: "1".to_string(),
                requires_filesystem: false,
                http_mount: None,
                commands: CommandTree { nodes: vec![root] },
                schema: SchemaGraph::empty(),
            };
            validate_tool(&tool).expect("valid tool error payload");

            let dir = tempfile::TempDir::new().unwrap();
            let target = Utf8Path::from_path(dir.path()).unwrap();
            let mut generator = MoonBitToolBridgeGenerator::new(tool, target, true).unwrap();
            generator.generate().unwrap();
            let source = std::fs::read_to_string(target.join("client/client.mbt")).unwrap();
            assert!(
                source.contains(&format!("pub(all) enum {error}")),
                "{source}"
            );
            assert!(
                !source.contains(&format!("#derive(Eq)\npub(all) enum {error}")),
                "{source}"
            );
            assert!(
                !source.contains(&format!("pub extend {error} with Eq")),
                "{source}"
            );
        }
    }

    #[test]
    fn tool_generation_preserves_canonical_definition_order() {
        let a = TypeId::new("example.A");
        let b = TypeId::new("example.B");
        let mut root = node("ordered");
        root.body = Some(CommandBody {
            positionals: Positionals {
                fixed: vec![
                    positional("b", SchemaType::ref_to(b.clone())),
                    positional("a", SchemaType::ref_to(a.clone())),
                ],
                tail: None,
            },
            ..body()
        });
        let tool = Tool {
            version: "1".to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree { nodes: vec![root] },
            schema: SchemaGraph {
                defs: vec![
                    SchemaTypeDef {
                        id: a,
                        name: Some("A".to_string()),
                        body: SchemaType::string(),
                    },
                    SchemaTypeDef {
                        id: b,
                        name: Some("B".to_string()),
                        body: SchemaType::string(),
                    },
                ],
                root: SchemaType::record(vec![]),
            },
        };
        validate_tool(&tool).expect("tool with named positional types is valid");
        let canonical = tool
            .canonical_input_record_schema(0)
            .expect("valid tool has a canonical input record schema");
        let expected_graph = emit_schema_graph_literal(&canonical);

        let dir = tempfile::TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        let mut generator = MoonBitToolBridgeGenerator::new(tool, target, true).unwrap();
        generator.generate().unwrap();

        let source = std::fs::read_to_string(target.join("client/client.mbt")).unwrap();
        let model_start = source
            .find("let model : @tool.CanonicalInputModel")
            .unwrap();
        let model_end = source[model_start..].find("let values =").unwrap() + model_start;
        let generated_model = &source[model_start..model_end];
        assert!(
            generated_model.contains(&expected_graph),
            "generated canonical input graph differs from Tool::canonical_input_record_schema:\nexpected graph:\n{expected_graph}\ngenerated model:\n{generated_model}"
        );
    }

    #[test]
    fn tool_generation_supports_transitive_type_aliases() {
        let outer = TypeId::new("example.Outer");
        let inner = TypeId::new("example.Inner");
        let mut root = node("alias");
        root.body = Some(CommandBody {
            positionals: Positionals {
                fixed: vec![positional("value", SchemaType::ref_to(outer.clone()))],
                tail: None,
            },
            ..body()
        });
        let tool = Tool {
            version: "1".to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree { nodes: vec![root] },
            schema: SchemaGraph {
                defs: vec![
                    SchemaTypeDef {
                        id: outer,
                        name: Some("Outer".to_string()),
                        body: SchemaType::ref_to(inner.clone()),
                    },
                    SchemaTypeDef {
                        id: inner,
                        name: Some("Inner".to_string()),
                        body: SchemaType::string(),
                    },
                ],
                root: SchemaType::record(vec![]),
            },
        };
        validate_tool(&tool).expect("transitive non-recursive aliases are valid");

        let dir = tempfile::TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        let mut generator = MoonBitToolBridgeGenerator::new(tool, target, true).unwrap();
        generator
            .generate()
            .expect("valid transitive type aliases should generate");
    }
}

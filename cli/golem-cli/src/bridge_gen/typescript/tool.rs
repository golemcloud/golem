// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1

use super::javascript::escape_js_ident;
use super::schema_graph::SchemaGraphRegistry;
use super::ts_writer::TsWriter;
use super::{GuestResultRepr, TypeScriptBridgeGenerator};

/// The name the Effect dialect imports Effect's `Result` module under. It is reserved for
/// the tool's generated names, so no client, error or schema type can take it.
const EFFECT_RESULT_ALIAS: &str = "EffectResult";
use crate::bridge_gen::parameter_naming::ParameterNaming;
use crate::bridge_gen::tool_bridge_client_directory_name;
use crate::bridge_gen::tool_common::{ToolPlan, idx_to_usize, synthetic_agent_type};
use anyhow::{Context, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use golem_common::schema::SchemaType;
use golem_common::schema::graph::{SchemaGraph, reachable_defs};
use golem_common::schema::tool::canonical::{CanonicalInputField, CanonicalSurfaceRef};
use golem_common::schema::tool::{CommandBody, CommandNode, Tool};
use heck::ToUpperCamelCase;
use serde_json::json;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

const SDK: &str = "@golemcloud/golem-ts-sdk";

#[derive(Clone, Copy)]
enum SourceDialect {
    Promise,
    Effect,
}

#[derive(Clone)]
struct ClientNode {
    index: usize,
    class_name: String,
}

type CollectedNames = (
    BTreeMap<usize, ClientNode>,
    BTreeMap<usize, String>,
    Vec<String>,
);

pub struct TypeScriptToolBridgeGenerator {
    plan: ToolPlan,
    tool_name: String,
    rpc_tool_name: String,
    target_path: Utf8PathBuf,
    testing: bool,
    inner: TypeScriptBridgeGenerator,
    clients: BTreeMap<usize, ClientNode>,
    error_names: BTreeMap<usize, String>,
    schema_graphs: RefCell<SchemaGraphRegistry>,
}

impl TypeScriptToolBridgeGenerator {
    pub fn new(tool: Tool, target_path: &Utf8Path, testing: bool) -> anyhow::Result<Self> {
        let tool_name = tool
            .name()
            .context("tool command tree must contain a root command")?
            .to_string();
        Self::new_with_rpc_tool_name(tool, tool_name, target_path, testing)
    }

    pub fn new_with_rpc_tool_name(
        tool: Tool,
        rpc_tool_name: String,
        target_path: &Utf8Path,
        testing: bool,
    ) -> anyhow::Result<Self> {
        let tool_name = tool
            .commands
            .nodes
            .first()
            .context("tool command tree must contain a root command")?
            .name
            .clone();
        let plan = ToolPlan::new(tool, |_| anyhow!("child out of bounds"))?;
        let (clients, error_names, reserved) = collect_names(&plan);
        let synthetic = synthetic_agent_type(&plan, &tool_name)?;
        let inner = TypeScriptBridgeGenerator::new_guest_with_extra_reserved_names(
            synthetic,
            target_path,
            testing,
            reserved,
        )?;
        let schema_graph_registry_name = inner.schema_graphs.borrow().name().to_string();
        Ok(Self {
            plan,
            tool_name,
            rpc_tool_name,
            target_path: target_path.to_path_buf(),
            testing,
            inner,
            clients,
            error_names,
            schema_graphs: RefCell::new(SchemaGraphRegistry::new(schema_graph_registry_name)),
        })
    }

    pub fn generate(&mut self) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.target_path)?;
        let package_name = tool_bridge_client_directory_name(&self.rpc_tool_name);
        let dependency = TypeScriptBridgeGenerator::sdk_package_dep(self.testing)?;
        let package = json!({
            "name": package_name, "version": "0.0.1", "type": "module",
            "main": format!("{package_name}.js"), "types": format!("{package_name}.d.ts"),
            "scripts": { "build": "tsc" },
            "dependencies": { (SDK): dependency },
            "devDependencies": { "typescript": "^5.9", "@types/node": "^25" }
        });
        std::fs::write(
            self.target_path.join("package.json"),
            serde_json::to_string_pretty(&package)?,
        )?;
        let tsconfig = json!({ "compilerOptions": {
            "target": "es2020", "module": "esnext", "moduleResolution": "node",
            "strict": true, "declaration": true, "skipLibCheck": true
        }, "include": [format!("{package_name}.ts")] });
        std::fs::write(
            self.target_path.join("tsconfig.json"),
            serde_json::to_string_pretty(&tsconfig)?,
        )?;
        let source = self.source()?;
        std::fs::write(self.target_path.join(format!("{package_name}.ts")), source)?;
        Ok(())
    }

    pub(crate) fn source(&mut self) -> anyhow::Result<String> {
        self.source_for(SourceDialect::Promise)
    }

    pub(crate) fn source_effect(&mut self) -> anyhow::Result<String> {
        self.source_for(SourceDialect::Effect)
    }

    fn source_for(&mut self, dialect: SourceDialect) -> anyhow::Result<String> {
        let mut out = String::from("// Generated by golem-cli. Do not edit.\n");
        match dialect {
            SourceDialect::Promise => {
                self.inner.set_guest_result_repr(GuestResultRepr::Sdk);
                out.push_str("import { bridge as base } from '@golemcloud/golem-ts-sdk';\n")
            }
            SourceDialect::Effect => {
                self.inner.set_guest_result_repr(GuestResultRepr::Effect(
                    EFFECT_RESULT_ALIAS.to_string(),
                ));
                out.push_str(&format!("import {{ BridgeTool as base }} from '@golemcloud/effect-golem';\nimport {{ Effect, Result as {EFFECT_RESULT_ALIAS}, Scope }} from 'effect';\n"))
            }
        }
        let mut body = String::from("\ntype ToolInputStream = base.ToolInputStream;\n\n");
        body.push_str("function protocol(context: string, error?: unknown): base.ToolRuntimeError<never> {\n  const detail = error instanceof Error ? `: ${error.message}` : '';\n  return { tag: 'rpc', error: { tag: 'protocol-error', val: `${context}${detail}` } };\n}\n\n");
        self.write_errors(&mut body)?;
        for client in self.clients.values().cloned().collect::<Vec<_>>() {
            self.write_client(&mut body, &client, dialect)?;
        }
        let mut types = TsWriter::new();
        self.inner.generate_ts_type_definitions(&mut types)?;
        body.push_str(&types.finish_string());
        let mut used = ParameterNaming::new();
        used.reserve_many(["protocol", "ToolInputStream", EFFECT_RESULT_ALIAS]);
        for client in self.clients.values() {
            used.reserve(&client.class_name);
        }
        used.reserve_many(self.error_names.values().cloned());
        for (_, name) in self.inner.type_naming.types() {
            used.reserve(name.to_string());
            used.reserve(format!("encode{name}"));
            used.reserve(format!("decode{name}"));
        }
        used.reserve(self.schema_graphs.borrow().name());
        for (index, old_name) in self
            .clients
            .iter()
            .map(|(index, client)| (*index, &client.class_name))
            .chain(self.error_names.iter().map(|(index, name)| (*index, name)))
        {
            let stem = std::iter::once(self.tool_name.clone())
                .chain(self.plan.reachable_path(index)?.iter().cloned())
                .map(|part| part.to_upper_camel_case())
                .collect::<String>();
            if stem.is_empty() || !stem.starts_with(|c: char| c.is_ascii_alphabetic()) {
                let synonym = used.fresh(old_name.replacen("Tool", "Function", 1));
                body.push_str(&format!("export {{ {old_name} as {synonym} }};\n"));
            }
        }
        let schema_graphs = self.schema_graphs.borrow().definitions();
        if !schema_graphs.is_empty() {
            out.push('\n');
            out.push_str(&schema_graphs);
        }
        out.push_str(&body);
        Ok(out)
    }

    pub(crate) fn root_client_class_name(&self) -> anyhow::Result<&str> {
        self.clients
            .get(&0)
            .map(|client| client.class_name.as_str())
            .context("missing root tool client")
    }

    fn write_client(
        &mut self,
        out: &mut String,
        client: &ClientNode,
        dialect: SourceDialect,
    ) -> anyhow::Result<()> {
        let inherited = match dialect {
            SourceDialect::Promise => "base.SchemaValue[]",
            SourceDialect::Effect => "Array<() => base.SchemaValue>",
        };
        out.push_str(&format!("export class {} {{\n  constructor(private readonly runtime: base.ToolClientRuntime, private readonly inherited: {inherited}) {{}}\n", client.class_name));
        if client.index == 0 {
            out.push_str(&format!("  static create(runtime: base.ToolClientRuntime = base.createToolClientRuntime({})): {} {{ return new {}(runtime, []); }}\n  static newClient(): {} {{ return this.create(); }}\n", q(&self.rpc_tool_name)?, client.class_name, client.class_name, client.class_name));
        }
        let mut member_names = ParameterNaming::new();
        member_names.reserve_many(["constructor", "create", "newClient", "runtime", "inherited"]);
        let mut planned = Vec::new();
        if self.node(client.index)?.body.is_some() {
            let preferred = if client.index == 0 {
                &self.tool_name
            } else {
                &self.node(client.index)?.name
            };
            planned.push((
                client.index,
                false,
                member_names.fresh(escape_js_ident(preferred)),
            ));
        }
        for child in self.child_indices(client.index)? {
            let node = self.node(child)?;
            if !node.subcommands.is_empty() || node.body.is_some() {
                planned.push((
                    child,
                    !node.subcommands.is_empty(),
                    member_names.fresh(escape_js_ident(&node.name)),
                ));
            }
        }
        for (index, accessor, name) in planned {
            if accessor {
                self.write_accessor(out, index, &name, dialect)?;
            } else {
                match dialect {
                    SourceDialect::Promise => self.write_leaf(out, index, &name)?,
                    SourceDialect::Effect => self.write_effect_leaf(out, index, &name)?,
                }
                self.write_handle_methods(out, index, &name, dialect)?;
            }
        }
        out.push_str("}\n\n");
        Ok(())
    }

    fn write_accessor(
        &self,
        out: &mut String,
        child_index: usize,
        name: &str,
        dialect: SourceDialect,
    ) -> anyhow::Result<()> {
        let child = self
            .clients
            .get(&child_index)
            .context("missing child client")?;
        let fields = self
            .plan
            .accessor_fields(child_index, |s| self.field(child_index, s))?;
        let names = self.param_names(
            &fields,
            &["runtime", "inherited", "stdin", &child.class_name],
        );
        let params = self.params(&fields, &names, false)?;
        let encoded = fields
            .iter()
            .zip(&names)
            .map(|(f, n)| self.inner.encode_schema_value(n, &f.type_))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let encoded = match dialect {
            SourceDialect::Promise => encoded.join(", "),
            SourceDialect::Effect => encoded
                .iter()
                .map(|value| format!("() => ({value})"))
                .collect::<Vec<_>>()
                .join(", "),
        };
        out.push_str(&format!(
            "  {name}({}): {} {{ return new {}(this.runtime, [...this.inherited, {encoded}]); }}\n",
            params.join(", "),
            child.class_name,
            child.class_name
        ));
        Ok(())
    }

    fn write_effect_leaf(&self, out: &mut String, index: usize, name: &str) -> anyhow::Result<()> {
        let body = self
            .node(index)?
            .body
            .as_ref()
            .context("leaf command has no body")?;
        let fields = self.plan.leaf_fields(index, |s| self.field(index, s))?;
        let graph = self
            .schema_graphs
            .borrow_mut()
            .intern(self.plan.record_schema(&fields)?);
        let remaining = fields.remaining;
        let error_type = self
            .error_names
            .get(&index)
            .map(String::as_str)
            .unwrap_or("never");
        let decode_error = format!("decode{error_type}");
        let names = self.param_names(
            &remaining,
            &["stdin", "runtime", "inherited", &decode_error],
        );
        let mut params = self.params(
            &remaining,
            &names,
            matches!(&body.stdin, Some(stdin) if stdin.required),
        )?;
        let stdin = match &body.stdin {
            Some(s) if s.required => {
                params.push(format!(
                    "stdin: base.ToolInputStream<base.ToolRuntimeError<{error_type}>>"
                ));
                "stdin"
            }
            Some(_) => {
                params.push(format!(
                    "stdin?: base.ToolInputStream<base.ToolRuntimeError<{error_type}>>"
                ));
                "stdin"
            }
            None => "undefined",
        };
        let result = self.return_type(body)?;
        let encoded = remaining
            .iter()
            .zip(&names)
            .map(|(f, n)| self.inner.encode_schema_value(n, &f.type_))
            .collect::<anyhow::Result<Vec<_>>>()?
            .join(", ");
        let path = serde_json::to_string(&self.plan.path(index)[1..])?;
        let has_stdout = body.stdout.is_some();
        let has_stderr = body.stderr.is_some();
        let has_output = has_stdout || has_stderr;
        let value_type = if has_output {
            format!("base.StartedToolInvocation<{result}, {error_type}>")
        } else {
            result
        };
        let requirements = if has_output {
            "base.ToolRequirements | Scope.Scope"
        } else {
            "base.ToolRequirements"
        };
        let scoped = if has_output { "" } else { "Effect.scoped(" };
        out.push_str(&format!("  {name}({}): Effect.Effect<{value_type}, base.ToolRuntimeError<{error_type}>, {requirements}> {{\n    const runtime = this.runtime; const inherited = this.inherited;\n    return {scoped}Effect.gen(function*() {{\n      const typedInput: base.TypedSchemaValue = yield* Effect.try({{ try: () => {{ const fields: base.SchemaValue[] = [...inherited.map(encode => encode()), {encoded}]; return {{ graph: {graph}, value: {{ tag: 'record' as const, fields }} }}; }}, catch: error => protocol('failed to encode tool input', error) }});\n      const invocation = yield* runtime.start<{error_type}>({path}, typedInput, {stdin}, {has_stdout}, {has_stderr});\n", params.join(", ")));
        if has_output {
            if has_stdout {
                out.push_str("      if (invocation.stdout === undefined) return yield* Effect.fail(protocol('tool invocation did not provide declared stdout stream'));\n");
            }
            if has_stderr {
                out.push_str("      if (invocation.stderr === undefined) return yield* Effect.fail(protocol('tool invocation did not provide declared stderr stream'));\n");
            }
            out.push_str("      const decoded = invocation.result.pipe(Effect.flatMap(invocationResult => Effect.try({ try: () => {\n");
            self.write_result(out, body, true)?;
            out.push_str("      }, catch: error => protocol('invalid tool result', error) })), Effect.catch(error => { try {\n");
            self.write_invocation_error(out, body, error_type, "        ", SourceDialect::Effect);
            out.push_str(&format!("      }} catch (mapped) {{ return Effect.fail(mapped as base.ToolRuntimeError<{error_type}>); }} }}));\n      return base.startedToolInvocation(invocation.stdout, invocation.stderr, decoded, invocation.cancel);\n"));
        } else {
            out.push_str("      const invocationResult = yield* invocation.result.pipe(Effect.catch(error => { try {\n");
            self.write_invocation_error(out, body, error_type, "        ", SourceDialect::Effect);
            out.push_str(&format!("      }} catch (mapped) {{ return Effect.fail(mapped as base.ToolRuntimeError<{error_type}>); }} }}));\n      return yield* Effect.try({{ try: () => {{\n"));
            self.write_result(out, body, true)?;
            out.push_str("      }, catch: error => protocol('invalid tool result', error) });\n");
        }
        if has_output {
            out.push_str("    });\n  }\n");
        } else {
            out.push_str("    }));\n  }\n");
        }
        Ok(())
    }

    fn write_leaf(&self, out: &mut String, index: usize, name: &str) -> anyhow::Result<()> {
        let body = self
            .node(index)?
            .body
            .as_ref()
            .context("leaf command has no body")?;
        let fields = self.plan.leaf_fields(index, |s| self.field(index, s))?;
        let graph = self.plan.record_schema(&fields)?;
        let remaining = fields.remaining;
        let graph = self.schema_graphs.borrow_mut().intern(graph);
        let error_type = self
            .error_names
            .get(&index)
            .map(String::as_str)
            .unwrap_or("never");
        let decode_error = format!("decode{error_type}");
        let names = self.param_names(
            &remaining,
            &["stdin", "runtime", "inherited", &decode_error],
        );
        let mut params = self.params(
            &remaining,
            &names,
            matches!(&body.stdin, Some(stdin) if stdin.required),
        )?;
        let stdin = match &body.stdin {
            Some(s) if s.required => {
                params.push("stdin: ToolInputStream".into());
                "stdin"
            }
            Some(_) => {
                params.push("stdin?: ToolInputStream".into());
                "stdin"
            }
            None => "undefined",
        };
        let return_type = self.return_type(body)?;
        let encoded = remaining
            .iter()
            .zip(&names)
            .map(|(f, n)| self.inner.encode_schema_value(n, &f.type_))
            .collect::<anyhow::Result<Vec<_>>>()?
            .join(", ");
        let path = serde_json::to_string(&self.plan.path(index)[1..])?;
        let has_stdout = body.stdout.is_some();
        let has_stderr = body.stderr.is_some();
        let has_output = has_stdout || has_stderr;
        let method_return = if has_output {
            format!("base.StartedToolInvocation<{return_type}>")
        } else {
            format!("Promise<{return_type}>")
        };
        let async_ = if has_output { "" } else { "async " };
        out.push_str(&format!("  {async_}{name}({}): {method_return} {{\n    let typedInput: base.TypedSchemaValue;\n    try {{\n      const fields: base.SchemaValue[] = [...this.inherited, {encoded}];\n      typedInput = {{ graph: {graph}, value: {{ tag: 'record', fields }} }};\n    }} catch (error) {{ throw protocol('failed to encode tool input', error); }}\n    let invocation: ReturnType<base.ToolClientRuntime['start']>;\n    try {{ invocation = this.runtime.start({path}, typedInput, {stdin}, {has_stdout}, {has_stderr}); }} catch (error) {{\n", params.join(", ")));
        self.write_invocation_error(out, body, error_type, "      ", SourceDialect::Promise);
        out.push_str("    }\n");
        if has_output {
            if has_stdout {
                out.push_str("    if (invocation.stdout === undefined) { invocation.cancel(); throw protocol('tool invocation did not provide declared stdout stream'); }\n");
            }
            if has_stderr {
                out.push_str("    if (invocation.stderr === undefined) { invocation.cancel(); throw protocol('tool invocation did not provide declared stderr stream'); }\n");
            }
            out.push_str("    const settledResult = base.mapSettledToolResult(invocation.settledResult, (invocationResult) => {\n      try {\n");
            self.write_result(out, body, false)?;
            out.push_str("      } catch (error) { throw protocol('invalid tool result', error); }\n    }, (error) => {\n");
            self.write_invocation_error(out, body, error_type, "      ", SourceDialect::Promise);
            out.push_str("    });\n    return base.startedToolInvocation(invocation.stdout, invocation.stderr, settledResult, () => invocation.cancel());\n");
        } else {
            out.push_str("    const invocationOutcome = await invocation.settledResult;\n    if (invocationOutcome.status === 'rejected') { const error = invocationOutcome.reason;\n");
            self.write_invocation_error(out, body, error_type, "      ", SourceDialect::Promise);
            out.push_str(
                "    }\n    const invocationResult = invocationOutcome.value;\n    try {\n",
            );
            self.write_result(out, body, false)?;
            out.push_str("    } catch (error) { if ((error as any)?.tag === 'rpc') throw error; throw protocol('invalid tool result', error); }\n");
        }
        out.push_str("  }\n");
        Ok(())
    }

    fn write_handle_methods(
        &self,
        out: &mut String,
        index: usize,
        name: &str,
        dialect: SourceDialect,
    ) -> anyhow::Result<()> {
        let body = self
            .node(index)?
            .body
            .as_ref()
            .context("leaf command has no body")?;
        let fields = self.plan.leaf_fields(index, |s| self.field(index, s))?;
        let graph = self.plan.record_schema(&fields)?;
        let remaining = fields.remaining;
        let graph = self.schema_graphs.borrow_mut().intern(graph);
        let names = self.param_names(&remaining, &["stdin", "at", "id"]);
        let encoded = remaining
            .iter()
            .zip(&names)
            .map(|(field, name)| self.inner.encode_schema_value(name, &field.type_))
            .collect::<anyhow::Result<Vec<_>>>()?
            .join(", ");
        let result = self.return_type(body)?;
        let error = self
            .error_names
            .get(&index)
            .map(String::as_str)
            .unwrap_or("never");
        let path = serde_json::to_string(&self.plan.path(index)[1..])?;
        let effect = matches!(dialect, SourceDialect::Effect);
        let inherited = if effect {
            "this.inherited.map(encode => encode())"
        } else {
            "this.inherited"
        };
        let decode_name = format!("$decode{name}");
        let error_name = format!("$error{name}");
        if effect {
            out.push_str(&format!("  private {decode_name}(invocationResult: base.ToolInvocationResult): Effect.Effect<{result}, base.ToolRuntimeError<{error}>> {{\n    return Effect.suspend(() => {{ try {{\n"));
            if body.result.is_none() {
                out.push_str("      if (invocationResult.result !== undefined) throw new Error('unexpected tool result');\n      return Effect.void;\n");
            } else {
                out.push_str("      return Effect.try({ try: () => {\n");
                self.write_result(out, body, true)?;
                out.push_str(
                    "      }, catch: error => protocol('invalid tool result', error) });\n",
                );
            }
            out.push_str("    } catch (error) { return Effect.fail(protocol('invalid tool result', error)); } });\n  }\n");
        } else {
            out.push_str(&format!("  private {decode_name}(invocationResult: base.ToolInvocationResult): {result} {{\n"));
            self.write_result(out, body, false)?;
            out.push_str("  }\n");
        }
        out.push_str(&format!(
            "  private {error_name}(error: unknown): never {{\n"
        ));
        self.write_invocation_error(out, body, error, "    ", dialect);
        out.push_str("  }\n");
        for scheduled in [false, true] {
            let operation = if scheduled { "schedule" } else { "trigger" };
            let mut args = self.params(
                &remaining,
                &names,
                !scheduled && body.stdin.as_ref().is_some_and(|stdin| stdin.required),
            )?;
            if scheduled {
                args.insert(0, "at: base.Datetime".to_string());
            }
            if !scheduled && let Some(stdin) = &body.stdin {
                let optional = if stdin.required { "" } else { "?" };
                args.push(format!("stdin{optional}: ToolInputStream"));
            }
            let stdin = if !scheduled && body.stdin.is_some() {
                "stdin"
            } else {
                "undefined"
            };
            let at = if scheduled { "at" } else { "undefined" };
            let return_type = if effect {
                format!(
                    "Effect.Effect<base.Invocation<{result}, base.ToolRuntimeError<{error}>>, base.ToolRuntimeError<{error}>, base.ToolRequirements | Scope.Scope>"
                )
            } else {
                format!("Promise<base.Invocation<{result}>>")
            };
            out.push_str(&format!(
                "  ${operation}{name}({}): {return_type} {{\n",
                args.join(", ")
            ));
            let input = format!(
                "{{ graph: {graph}, value: {{ tag: 'record' as const, fields: [...{inherited}, {encoded}] }} }}"
            );
            if effect {
                out.push_str(&format!("    return Effect.try({{ try: (): base.TypedSchemaValue => ({input}), catch: error => protocol('failed to encode tool input', error) }}).pipe(Effect.flatMap(input => this.runtime.accept!({path}, input, {stdin}, {at}, value => this.{decode_name}(value), error => this.{error_name}(error))));\n"));
            } else {
                out.push_str(&format!("    return this.runtime.accept!({path}, {input}, {stdin}, {at}, value => this.{decode_name}(value), error => this.{error_name}(error));\n"));
            }
            out.push_str("  }\n");
        }
        let return_type = if effect {
            format!(
                "Effect.Effect<base.Invocation<{result}, base.ToolRuntimeError<{error}>>, base.ToolRuntimeError<{error}>, base.ToolRequirements | Scope.Scope>"
            )
        } else {
            format!("base.Invocation<{result}>")
        };
        out.push_str(&format!("  $get{name}Invocation(id: base.InvocationId): {return_type} {{\n    return this.runtime.getInvocation!(id, value => this.{decode_name}(value), error => this.{error_name}(error));\n  }}\n"));
        Ok(())
    }

    fn write_invocation_error(
        &self,
        out: &mut String,
        body: &CommandBody,
        error_type: &str,
        indent: &str,
        dialect: SourceDialect,
    ) {
        let rpc_error = match dialect {
            SourceDialect::Promise => {
                out.push_str(&format!("{indent}if ((error as any)?.tag === 'rpc' || (error as any)?.tag === 'tool') throw error;\n{indent}if (!base.isRpcError(error)) throw error;\n"));
                "error"
            }
            SourceDialect::Effect => {
                out.push_str(&format!("{indent}if ((error as any)?.tag === 'tool') throw error;\n{indent}const rpcError = (error as any)?.tag === 'rpc' ? (error as any).error : error;\n{indent}if (!base.isRpcError(rpcError)) throw error;\n"));
                "rpcError"
            }
        };
        if body.errors.is_empty() {
            out.push_str(&format!(
                "{indent}throw {{ tag: 'rpc', error: {rpc_error} }} satisfies base.ToolRuntimeError<never>;\n"
            ));
        } else {
            out.push_str(&format!("{indent}try {{ throw base.splitToolRpcError({rpc_error}, (name, payload) => {{ const declared = decode{error_type}(name, payload); if (declared === undefined) throw {{ tag: 'rpc', error: {rpc_error} }}; return declared; }}); }} catch (decodeError) {{ if ((decodeError as any)?.tag === 'rpc' || (decodeError as any)?.tag === 'tool') throw decodeError; throw protocol('failed to decode declared tool error', decodeError); }}\n"));
        }
    }

    fn write_result(
        &self,
        out: &mut String,
        body: &CommandBody,
        wire_result: bool,
    ) -> anyhow::Result<()> {
        if body.result.is_none() {
            out.push_str("      if (invocationResult.result !== undefined) throw new Error('tool result unexpectedly contained a value');\n");
        }
        let decoded = if let Some(result) = &body.result {
            out.push_str("      if (invocationResult.result === undefined) throw new Error('tool result did not contain a value');\n");
            if wire_result {
                out.push_str("      return base.decodeWire(invocationResult.result, liftedResult => {\n      const resultValue = liftedResult!;\n");
            }
            let graph = self.schema_graph(&result.type_);
            let result_value = if wire_result {
                "resultValue"
            } else {
                "invocationResult.result"
            };
            out.push_str(&format!(
                "      const expectedResultGraph = {graph};\n      if (!base.schemaValueConforms(expectedResultGraph, {result_value})) throw new Error('tool result value does not conform to the declared result');\n"
            ));
            Some(
                self.inner
                    .decode_schema_value(result_value, &result.type_)?,
            )
        } else {
            None
        };
        match decoded {
            Some(value) if wire_result => {
                out.push_str(&format!("      return {value};\n      }});\n"))
            }
            Some(value) => out.push_str(&format!("      return {value};\n")),
            None => out.push_str("      return;\n"),
        }
        Ok(())
    }

    fn write_errors(&self, out: &mut String) -> anyhow::Result<()> {
        for (&index, name) in &self.error_names {
            let body = self
                .node(index)?
                .body
                .as_ref()
                .context("error command has no body")?;
            let variants = error_variant_names(body);
            let arms = body
                .errors
                .iter()
                .zip(&variants)
                .map(|(case, variant)| {
                    Ok(match &case.payload {
                        Some(payload) => format!(
                            "{{ readonly tag: {}; readonly value: {} }}",
                            q(variant)?,
                            self.inner.type_reference(payload)?
                        ),
                        None => format!("{{ readonly tag: {} }}", q(variant)?),
                    })
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            out.push_str(&format!("export type {name} = {};\n", arms.join(" | ")));
            out.push_str(&format!(
                "function decode{name}(name: string, typed: base.TypedSchemaValue): {name} | undefined {{\n"
            ));
            for (case, variant) in body.errors.iter().zip(&variants) {
                let payload = case
                    .payload
                    .clone()
                    .unwrap_or_else(|| SchemaType::tuple(vec![]));
                let graph = self.schema_graph(&payload);
                let decoded = self.inner.decode_schema_value("typed.value", &payload)?;
                let result = if case.payload.is_some() {
                    format!("{{ tag: {}, value: {decoded} }}", q(variant)?)
                } else {
                    format!("{{ tag: {} }}", q(variant)?)
                };
                out.push_str(&format!(
                    "  if (name === {}) {{ const expectedGraph = {graph}; if (!base.typedSchemaValueConforms(expectedGraph, typed)) throw new Error('remote tool error payload did not conform to the declared error case'); return {result}; }}\n",
                    q(&case.name)?
                ));
            }
            out.push_str("  return undefined;\n}\n\n");
        }
        Ok(())
    }

    fn return_type(&self, body: &CommandBody) -> anyhow::Result<String> {
        Ok(match &body.result {
            Some(r) => self.inner.type_reference(&r.type_)?,
            None => "void".into(),
        })
    }

    /// Parameter declarations. When no required parameter follows, the
    /// trailing run of Option fields can be omitted.
    fn params(
        &self,
        fields: &[CanonicalInputField],
        names: &[String],
        followed_by_required: bool,
    ) -> anyhow::Result<Vec<String>> {
        let optional_from = if followed_by_required {
            fields.len()
        } else {
            self.inner
                .optional_suffix_start(fields.iter().map(|f| &f.type_))
        };
        fields
            .iter()
            .zip(names)
            .enumerate()
            .map(|(index, (f, n))| {
                Ok(if index < optional_from {
                    format!("{n}: {}", self.inner.type_reference(&f.type_)?)
                } else {
                    format!(
                        "{n}?: {}",
                        self.inner
                            .type_reference(self.inner.omittable_param_type(&f.type_))?
                    )
                })
            })
            .collect()
    }

    fn param_names(&self, fields: &[CanonicalInputField], reserved: &[&str]) -> Vec<String> {
        let mut naming = ParameterNaming::new();
        naming.reserve_many(reserved.iter().copied());
        naming.reserve_many([
            "base",
            "protocol",
            "typedInput",
            "fields",
            "invocation",
            "error",
            "decodeError",
            "expectedResultGraph",
        ]);
        if matches!(self.inner.guest_result_repr, GuestResultRepr::Effect(_)) {
            naming.reserve_many(["Effect", EFFECT_RESULT_ALIAS, "Scope"]);
        }
        for (_, type_name) in self.inner.type_naming.types() {
            naming.reserve(format!("encode{type_name}"));
            naming.reserve(format!("decode{type_name}"));
        }
        fields
            .iter()
            .map(|field| naming.fresh(escape_js_ident(&field.name)))
            .collect()
    }

    fn schema_graph(&self, typ: &SchemaType) -> String {
        self.schema_graphs.borrow_mut().intern(SchemaGraph {
            defs: reachable_defs(&self.plan.tool.schema, typ),
            root: typ.clone(),
        })
    }
    fn node(&self, i: usize) -> anyhow::Result<&CommandNode> {
        self.plan
            .tool
            .commands
            .nodes
            .get(i)
            .ok_or_else(|| anyhow!("command node {i} out of bounds"))
    }
    fn child_indices(&self, i: usize) -> anyhow::Result<Vec<usize>> {
        self.node(i)?
            .subcommands
            .iter()
            .map(|i| idx_to_usize(*i))
            .collect()
    }
    fn field(&self, i: usize, s: CanonicalSurfaceRef) -> anyhow::Result<CanonicalInputField> {
        self.plan
            .tool
            .canonical_field_for_surface(i, s)
            .ok_or_else(|| anyhow!("canonical surface {s:?} did not resolve"))
    }
}
fn q(s: &str) -> anyhow::Result<String> {
    Ok(serde_json::to_string(s)?)
}
fn unique(preferred: String, used: &mut BTreeSet<String>) -> String {
    let mut n = preferred.clone();
    let mut i = 1;
    while !used.insert(n.clone()) {
        n = format!("{preferred}{i}");
        i += 1;
    }
    n
}
fn type_ident(parts: impl IntoIterator<Item = String>, suffix: &str) -> String {
    let mut n = parts
        .into_iter()
        .map(|p| p.to_upper_camel_case())
        .collect::<String>();
    if n.is_empty() || !n.starts_with(|c: char| c.is_ascii_alphabetic()) {
        n = format!("Tool{n}");
    }
    format!("{}{suffix}", escape_js_ident(n))
}
fn error_variant_names(body: &CommandBody) -> Vec<String> {
    let mut n = ParameterNaming::new();
    body.errors
        .iter()
        .map(|e| n.fresh(type_ident([e.name.clone()], "")))
        .collect()
}
fn collect_names(plan: &ToolPlan) -> CollectedNames {
    let mut clients = BTreeMap::new();
    let mut errors = BTreeMap::new();
    let mut used = BTreeSet::from([
        "protocol".to_string(),
        "ToolInputStream".to_string(),
        EFFECT_RESULT_ALIAS.to_string(),
    ]);
    for (index, node, _) in plan.preorder() {
        let path = plan.path(index);
        if index == 0 || !node.subcommands.is_empty() {
            let class_name = unique(type_ident(path.iter().cloned(), "Client"), &mut used);
            clients.insert(index, ClientNode { index, class_name });
        }
        if node.body.as_ref().is_some_and(|b| !b.errors.is_empty()) {
            errors.insert(
                index,
                unique(type_ident(path.iter().cloned(), "Error"), &mut used),
            );
        }
    }
    (clients, errors, used.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge_gen::effect::effect_tool::EffectToolBridgeGenerator;
    use golem_common::schema::tool::{
        CommandIndex, CommandTree, Doc, Globals, Positionals, ResultSpec,
    };
    use test_r::test;

    fn presented_tool() -> Tool {
        let node = |name: &str, subcommands| CommandNode {
            name: name.to_string(),
            aliases: vec![],
            doc: Doc::default(),
            http: None,
            globals: Globals::default(),
            subcommands,
            body: Some(CommandBody {
                prompt_hint: None,
                resource_read: None,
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
            }),
        };
        Tool {
            version: "1.0.0".to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree {
                nodes: vec![
                    node("presented-search", vec![CommandIndex(1)]),
                    node("find", vec![]),
                ],
            },
            schema: SchemaGraph::empty(),
        }
    }

    #[test]
    fn fallback_function_names_alias_the_existing_generated_clients() {
        let mut tool = presented_tool();
        tool.commands.nodes[0].name = "123".to_string();
        let mut generator =
            TypeScriptToolBridgeGenerator::new(tool, Utf8Path::new("unused"), true).unwrap();
        let source = generator.source().unwrap();
        assert!(source.contains("export class Tool123Client"), "{source}");
        assert!(
            source.contains("export { Tool123Client as Function123Client };"),
            "{source}"
        );
        let source =
            TypeScriptToolBridgeGenerator::new(presented_tool(), Utf8Path::new("unused"), true)
                .unwrap()
                .source()
                .unwrap();
        assert!(!source.contains(" as Function"), "{source}");
    }

    #[test]
    fn actor_id_getters_preserve_preexisting_method_names() {
        use golem_common::model::agent::AgentMode;
        use golem_common::schema::{AgentMethodSchema, InputSchema, OutputSchema};

        let plan = ToolPlan::new(presented_tool(), |_| anyhow!("invalid child")).unwrap();
        let mut schema = synthetic_agent_type(&plan, "IdentityFixture").unwrap();
        schema.mode = AgentMode::Durable;
        schema.methods = ["actorId", "actorId1", "agentId"]
            .into_iter()
            .map(|name| AgentMethodSchema {
                name: name.to_string(),
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::parameters(vec![]),
                output_schema: OutputSchema::Unit,
                http_endpoint: vec![],
                read_only: None,
            })
            .collect();
        let mut generator = TypeScriptBridgeGenerator::new_guest_with_extra_reserved_names(
            schema,
            Utf8Path::new("unused"),
            true,
            vec![],
        )
        .unwrap();
        let mut writer = TsWriter::new();
        generator.generate_guest_ts_class(&mut writer).unwrap();
        let guest = writer.finish_string();
        assert!(guest.contains("  agentId(): ReturnType"), "{guest}");
        assert!(guest.contains("  actorId2(): ReturnType"), "{guest}");
        assert!(guest.contains("readonly actorId:"), "{guest}");
        assert!(guest.contains("readonly actorId1:"), "{guest}");
        let mut writer = TsWriter::new();
        generator.generate_ts_agent_id_getter(&mut writer);
        generator
            .generate_ts_remote_methods(&mut writer, "IdentityFixture")
            .unwrap();
        let external = writer.finish_string();
        assert!(
            external.contains("async actorId2(): Promise<base.AgentId>"),
            "{external}"
        );
        assert!(external.contains("readonly actorId:"), "{external}");
        assert!(external.contains("readonly actorId1:"), "{external}");
        generator.agent_type.mode = AgentMode::Ephemeral;
        let mut writer = TsWriter::new();
        generator.generate_ts_class(&mut writer, "config").unwrap();
        let ephemeral = writer.finish_string();
        assert!(!ephemeral.contains("agentId(): "), "{ephemeral}");
        assert!(!ephemeral.contains("actorId2("), "{ephemeral}");
        assert!(ephemeral.contains("readonly actorId:"), "{ephemeral}");
        assert!(ephemeral.contains("readonly actorId1:"), "{ephemeral}");
    }

    #[test]
    fn declared_results_are_decoded_from_bare_values() {
        let mut tool = presented_tool();
        tool.commands.nodes[1].body.as_mut().unwrap().result = Some(ResultSpec {
            doc: Doc::default(),
            type_: SchemaType::string(),
            formatters: vec![],
            default_formatter: String::new(),
        });
        let mut generator =
            TypeScriptToolBridgeGenerator::new(tool, Utf8Path::new("unused"), true).unwrap();
        let promise = generator.source().unwrap();
        let effect = generator.source_effect().unwrap();
        assert!(
            promise
                .contains("base.schemaValueConforms(expectedResultGraph, invocationResult.result)"),
            "{promise}"
        );
        assert!(
            effect.contains("base.decodeWire(invocationResult.result, liftedResult =>"),
            "{effect}"
        );
        assert!(
            effect.contains("base.schemaValueConforms(expectedResultGraph, resultValue)"),
            "{effect}"
        );
        for source in [promise, effect] {
            assert!(
                source.contains("throw new Error('tool result did not contain a value')"),
                "{source}"
            );
            assert!(!source.contains("typedSchemaValueConforms"), "{source}");
        }
    }

    fn assert_presented_tool_package(target: &Utf8Path, effect: bool) {
        let package: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(target.join("package.json")).unwrap())
                .unwrap();
        assert_eq!(package["name"], "lookup-tool-tool-guest-client");
        assert_eq!(package["main"], "lookup-tool-tool-guest-client.js");
        assert_eq!(package["types"], "lookup-tool-tool-guest-client.d.ts");
        let source =
            std::fs::read_to_string(target.join("lookup-tool-tool-guest-client.ts")).unwrap();
        assert!(
            source.contains("export class PresentedSearchClient"),
            "{source}"
        );
        assert!(source.contains("presented_search("), "{source}");
        assert!(source.contains("find("), "{source}");
        assert!(source.contains("$triggerfind("), "{source}");
        assert!(
            source.contains("$schedulefind(at: base.Datetime"),
            "{source}"
        );
        assert!(
            source.contains("$getfindInvocation(id: base.InvocationId)"),
            "{source}"
        );
        assert!(
            source.contains("this.runtime.accept!([\"find\"]"),
            "{source}"
        );
        assert!(source.contains("base.Invocation<"), "{source}");
        assert!(
            source.contains("base.createToolClientRuntime(\"lookup-tool\")"),
            "{source}"
        );
        assert!(
            !source.contains("base.createToolClientRuntime(\"presented-search\")"),
            "{source}"
        );
        if effect {
            assert!(
                source.contains("try: (): base.TypedSchemaValue =>"),
                "{source}"
            );
            assert!(
                source.contains("base.client(PresentedSearchClient, \"lookup-tool\")"),
                "{source}"
            );
        }
    }

    #[test]
    fn typescript_presented_tool_generation_keeps_rpc_lookup_identity() {
        let dir = tempfile::TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        TypeScriptToolBridgeGenerator::new_with_rpc_tool_name(
            presented_tool(),
            "lookup-tool".to_string(),
            target,
            true,
        )
        .unwrap()
        .generate()
        .unwrap();
        assert_presented_tool_package(target, false);
    }

    #[test]
    fn effect_presented_tool_generation_keeps_rpc_lookup_identity() {
        let dir = tempfile::TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        EffectToolBridgeGenerator::new_with_rpc_tool_name(
            presented_tool(),
            "lookup-tool".to_string(),
            target,
            true,
        )
        .unwrap()
        .generate()
        .unwrap();
        assert_presented_tool_package(target, true);
    }
}

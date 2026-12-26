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

//! Go guest tool client generator.
//!
//! A generated tool client declares the tool with `tool.DefineToolClient`,
//! under an identity type of its own, and each command with the same field-bound spec a Go tool is written with,
//! mirroring the published metadata. The guest SDK then builds the canonical
//! input record, invokes through tool RPC and decodes the result exactly as for
//! a tool declared in Go, so the generator emits no codec. Command values also
//! expose Trigger, Schedule and Invocation, returning typed golem.Invocation
//! handles through that same runtime:
//!
//! ```go
//! res, err := vcs.Commit.Call(func(a *vcs.CommitArgs) { a.Message = "fix" })
//! ```

use super::go::{
    go_string, lower_first, to_exported_ident, to_field_ident, to_unexported_ident, unique_idents,
    unique_idents_with_reserved,
};
use super::go_writer::GoWriter;
use super::restriction;
use super::type_ref::VALUES;
use super::{GOLEM_PKG, GoBridgeGenerator, TOOL_PKG};
use crate::bridge_gen::tool_bridge_client_directory_name;
use crate::bridge_gen::tool_common::{ToolPlan, synthetic_agent_type};
use crate::fs;
use anyhow::{Context, anyhow};
use camino::Utf8Path;
use golem_common::schema::schema_type::SchemaType;
use golem_common::schema::schema_value::{ResultValuePayload, SchemaValue};
use golem_common::schema::tool::canonical::CanonicalSurfaceRef;
use golem_common::schema::tool::{CommandNode, ErrorKind, FlagShape, OptionShape, Tool};
use std::collections::BTreeMap;

/// Generates a Go guest TOOL client module.
pub struct GoToolBridgeGenerator {
    plan: ToolPlan,
    tool_name: String,
    rpc_tool_name: String,
    inner: GoBridgeGenerator,
    names: ToolNames,
}

/// The package-level names a tool client declares. They share Go's single
/// package namespace with the generated types, so they are reserved before any
/// type is named.
struct ToolNames {
    /// The tool's identity type.
    marker: String,
    /// Per node with a body: the command's variable.
    commands: BTreeMap<usize, String>,
    /// Per node with a body: the argument struct.
    args: BTreeMap<usize, String>,
    /// Per node with globals: the globals struct.
    globals: BTreeMap<usize, String>,
    /// Per non-root node that has subcommands: the unexported group variable.
    groups: BTreeMap<usize, String>,
    /// The error variables, in declaration order.
    errors: Vec<ErrorVar>,
    /// Per (command, case name): the variable its case is matched with.
    error_of: BTreeMap<(usize, String), String>,
}

struct ErrorVar {
    ident: String,
    name: String,
    kind: ErrorKind,
    exit_code: u8,
    payload: Option<SchemaType>,
    summary: String,
}

const TOOL_VAR: &str = "Tool";

impl GoToolBridgeGenerator {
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
        _testing: bool,
    ) -> anyhow::Result<Self> {
        let tool_name = tool
            .name()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("tool command tree must contain a root command"))?;
        let plan = ToolPlan::new(tool, |index| anyhow!("missing command node {index}"))?;
        let names = ToolNames::new(&plan)?;
        let synthetic = synthetic_agent_type(&plan, &tool_name)?;
        let inner = GoBridgeGenerator::new_tool_guest(
            synthetic,
            target_path,
            tool_bridge_client_directory_name(&rpc_tool_name),
            names.reserved(),
        )?;
        Ok(Self {
            plan,
            tool_name,
            rpc_tool_name,
            inner,
            names,
        })
    }

    pub fn generate(&mut self) -> anyhow::Result<()> {
        if !self.inner.target_path.exists() {
            fs::create_dir_all(&self.inner.target_path)?;
        }
        self.inner.write_file("go.mod", self.inner.go_mod()?)?;
        self.inner
            .write_file("types.go", self.inner.types_file()?)?;
        self.inner
            .write_file("registry.go", self.inner.registry_file()?)?;
        self.inner.write_file("client.go", self.client_file()?)?;
        Ok(())
    }

    fn node(&self, index: usize) -> anyhow::Result<&CommandNode> {
        self.plan
            .tool
            .commands
            .nodes
            .get(index)
            .with_context(|| format!("missing command node {index}"))
    }

    fn client_file(&self) -> anyhow::Result<String> {
        let mut writer = GoWriter::new();
        writer.import(TOOL_PKG);

        let root = self.node(0)?;
        let summary = root.doc.summary.trim();
        writer.doc(&if summary.is_empty() {
            format!("{TOOL_VAR} is the {} tool.", self.tool_name)
        } else {
            format!(
                "{TOOL_VAR} is the {} tool: {}",
                self.tool_name,
                lower_first(summary)
            )
        });
        let marker = &self.names.marker;
        writer.doc(&format!(
            "{marker} identifies the {} tool, so its commands and errors cannot be used for another.",
            self.tool_name
        ));
        writer.line(format!("type {marker} struct{{}}"));
        writer.blank();
        writer.line(format!(
            "var {TOOL_VAR} = tool.DefineToolClient[{marker}]({})",
            go_string(&self.rpc_tool_name)
        ));
        writer.blank();

        let (function, function_marker) = self.function_names();
        writer.line(format!("type {function_marker} = {marker}"));
        writer.blank();
        writer.line(format!("var {function} = {TOOL_VAR}"));
        writer.blank();

        for error in &self.names.errors {
            self.write_error(error, &mut writer)?;
        }
        for (index, _, _) in self.plan.preorder() {
            self.write_node(index, &mut writer)?;
        }
        Ok(writer.finish(&self.inner.package_name()))
    }

    fn function_names(&self) -> (String, String) {
        // Allocate synonyms after every existing declaration, including user
        // types and their cases, so no existing public identifier moves.
        let taken = self
            .names
            .reserved()
            .into_iter()
            .chain(self.inner.named_types().into_iter().map(|(_, name)| name))
            .chain(self.inner.quantity_units.names())
            .chain(self.inner.content_markers.names())
            .chain(self.inner.case_names.values().flatten().cloned())
            .collect::<Vec<_>>();
        let reserved = taken.iter().map(String::as_str).collect::<Vec<_>>();
        let mut names = unique_idents_with_reserved(
            vec![
                "Function".to_string(),
                format!("{}Function", to_exported_ident(&self.tool_name)),
            ],
            &reserved,
        )
        .into_iter();
        (names.next().expect("a name"), names.next().expect("a name"))
    }

    /// The Go expression a node's children are declared on.
    fn parent_expr(&self, index: usize) -> String {
        if index == 0 {
            TOOL_VAR.to_string()
        } else {
            self.names.groups[&index].clone()
        }
    }

    fn write_node(&self, index: usize, writer: &mut GoWriter) -> anyhow::Result<()> {
        let node = self.node(index)?.clone();
        if index != 0 && !node.subcommands.is_empty() {
            let parent = self.plan.parent_of(index)?;
            writer.line(format!(
                "var {} = {}.Group({})",
                self.names.groups[&index],
                self.parent_expr(parent),
                go_string(&node.name)
            ));
            writer.blank();
        }
        if let Some(globals) = self.names.globals.get(&index) {
            self.write_globals(index, globals, writer)?;
        }
        if node.body.is_some() {
            self.write_command(index, writer)?;
        } else if index != 0 && node.subcommands.is_empty() {
            let parent = self.plan.parent_of(index)?;
            writer.line(format!(
                "var _ = {}.Group({})",
                self.parent_expr(parent),
                go_string(&node.name)
            ));
            writer.blank();
        }
        Ok(())
    }

    fn write_globals(&self, index: usize, name: &str, writer: &mut GoWriter) -> anyhow::Result<()> {
        let node = self.node(index)?;
        let mut surfaces = Vec::new();
        for i in 0..node.globals.options.len() {
            surfaces.push(CanonicalSurfaceRef::GlobalOption {
                node: index,
                index: i,
            });
        }
        for i in 0..node.globals.flags.len() {
            surfaces.push(CanonicalSurfaceRef::GlobalFlag {
                node: index,
                index: i,
            });
        }
        let fields = self.fields(index, &surfaces, &[], writer)?;

        writer.doc(&format!(
            "{name} holds the global options of {}, which every command below it inherits.",
            self.label(index)
        ));
        write_struct(name, &[], &fields, false, writer);
        writer.line(format!(
            "var _ = {}.Globals[{name}](func(g *{name}, s *tool.GlobalsSpec) {{",
            self.parent_expr(index)
        ));
        writer.indent();
        for field in &fields {
            writer.line(format!("s.{}", field.binding("g")));
        }
        writer.dedent();
        writer.line("})");
        writer.blank();
        Ok(())
    }

    fn write_command(&self, index: usize, writer: &mut GoWriter) -> anyhow::Result<()> {
        let node = self.node(index)?.clone();
        let body = node.body.as_ref().context("command without a body")?;
        let var = &self.names.commands[&index];
        let args = &self.names.args[&index];

        let embedded = self.ancestor_globals(index)?;
        let surfaces = self
            .plan
            .tool
            .canonical_input_surfaces(index)
            .into_iter()
            .filter(|s| {
                !matches!(
                    s,
                    CanonicalSurfaceRef::GlobalOption { .. }
                        | CanonicalSurfaceRef::GlobalFlag { .. }
                )
            })
            .collect::<Vec<_>>();
        let reserved = embedded.iter().map(String::as_str).collect::<Vec<_>>();
        let mut fields = self.fields(index, &surfaces, &reserved, writer)?;
        if let Some(stdin) = &body.stdin {
            writer.import("io");
            let mut taken = reserved.clone();
            taken.extend(fields.iter().map(|f| f.ident.as_str()));
            let ident = unique_idents_with_reserved(vec!["Stdin".to_string()], &taken)
                .pop()
                .expect("one identifier");
            fields.push(Field {
                ident: ident.clone(),
                typ: "io.Reader".to_string(),
                tag: None,
                spec_method: "Stdin",
                settings: if stdin.required { "" } else { ".Optional()" }.to_string(),
            });
        }

        let result = match &body.result {
            Some(result) => self.inner.render(&result.type_, writer)?,
            None => unit(writer),
        };
        let args_type = if embedded.is_empty() && fields.is_empty() {
            unit(writer)
        } else {
            writer.doc(&format!(
                "{args} holds the arguments of {}.",
                self.label(index)
            ));
            write_struct(args, &embedded, &fields, true, writer);
            args.clone()
        };

        let summary = node.doc.summary.trim();
        writer.doc(&if summary.is_empty() {
            format!("{var} runs {}.", self.label(index))
        } else {
            format!("{var} {}", lower_first(summary))
        });
        writer.doc(&format!(
            "{var}.Trigger and {var}.Schedule return typed invocation handles; {var}.Invocation rebuilds a handle from its ID."
        ));
        let outputs = [("Stdout", &body.stdout), ("Stderr", &body.stderr)]
            .into_iter()
            .filter_map(|(method, spec)| {
                spec.as_ref().map(|spec| {
                    format!(
                        "s.{method}(){}",
                        if spec.required { ".Required()" } else { "" }
                    )
                })
            })
            .collect::<Vec<_>>();
        let (constructor, name_arg) = match (
            index == 0 || !node.subcommands.is_empty(),
            !outputs.is_empty(),
        ) {
            (true, false) => ("Body", String::new()),
            (true, true) => ("OutputBody", String::new()),
            (false, false) => ("Command", format!("{}, ", go_string(&node.name))),
            (false, true) => ("OutputCommand", format!("{}, ", go_string(&node.name))),
        };
        let owner = if index == 0 || !node.subcommands.is_empty() {
            self.parent_expr(index)
        } else {
            self.parent_expr(self.plan.parent_of(index)?)
        };
        let raises = body
            .errors
            .iter()
            .map(|case| self.names.error_of[&(index, case.name.clone())].clone())
            .collect::<Vec<_>>();
        if fields.is_empty() && raises.is_empty() && outputs.is_empty() {
            writer.line(format!(
                "var {var} = {owner}.{constructor}[{args_type}, {result}]({name_arg}nil)"
            ));
        } else {
            writer.line(format!(
                "var {var} = {owner}.{constructor}[{args_type}, {result}]({name_arg}func(a *{args_type}, s *tool.CommandSpec) {{"
            ));
            writer.indent();
            for field in &fields {
                writer.line(format!("s.{}", field.binding("a")));
            }
            for output in &outputs {
                writer.line(output.clone());
            }
            if !raises.is_empty() {
                writer.line(format!("s.Raises({})", raises.join(", ")));
            }
            writer.dedent();
            writer.line("})");
        }
        writer.blank();
        Ok(())
    }

    /// The globals structs a command's arguments embed, root first.
    fn ancestor_globals(&self, index: usize) -> anyhow::Result<Vec<String>> {
        let mut chain = vec![index];
        let mut at = index;
        while at != 0 {
            at = self.plan.parent_of(at)?;
            chain.push(at);
        }
        chain.reverse();
        Ok(chain
            .into_iter()
            .filter_map(|node| self.names.globals.get(&node).cloned())
            .collect())
    }

    fn label(&self, index: usize) -> String {
        format!("`{}`", self.plan.path(index).join(" "))
    }

    /// The struct fields and spec bindings of canonical input surfaces.
    fn fields(
        &self,
        command_index: usize,
        surfaces: &[CanonicalSurfaceRef],
        reserved: &[&str],
        writer: &mut GoWriter,
    ) -> anyhow::Result<Vec<Field>> {
        let mut canonical = Vec::with_capacity(surfaces.len());
        for surface in surfaces {
            canonical.push(
                self.plan
                    .tool
                    .canonical_field_for_surface(command_index, *surface)
                    .with_context(|| format!("unresolved input surface {surface:?}"))?,
            );
        }
        let idents = unique_idents_with_reserved(
            canonical.iter().map(|f| to_field_ident(&f.name)).collect(),
            reserved,
        );

        let mut out = Vec::with_capacity(surfaces.len());
        for ((surface, field), ident) in surfaces.iter().zip(&canonical).zip(idents) {
            let typ = self.inner.render(&field.type_, writer)?;
            let (method, default) = self.binding_of(command_index, *surface, &typ)?;
            let mut settings = String::new();
            if go_kebab(&ident) != field.name {
                settings.push_str(&format!(".Name({})", go_string(&field.name)));
            }
            if let Some(default) = default {
                settings.push_str(&format!(".Default({default})"));
            }
            out.push(Field {
                ident,
                typ,
                tag: self.inner.restriction_tag(&field.type_)?,
                spec_method: method,
                settings,
            });
        }
        Ok(out)
    }

    /// The spec method a surface binds with, and the Go literal of its default
    /// when it has one a literal can spell. `typ` is the field's Go type, which
    /// spells a non-empty list or map default.
    fn binding_of(
        &self,
        command_index: usize,
        surface: CanonicalSurfaceRef,
        typ: &str,
    ) -> anyhow::Result<(&'static str, Option<String>)> {
        let option = |o: &golem_common::schema::tool::OptionSpec| {
            let method = match o.shape {
                OptionShape::RepeatableList(_) => "List",
                OptionShape::RepeatableMap(_) => "Map",
                _ => "Option",
            };
            let default = match (&o.shape, &o.default) {
                (OptionShape::Scalar(t) | OptionShape::OptionalScalar(t), Some(v)) => {
                    self.literal(t, v)
                }
                (OptionShape::RepeatableList(_), Some(SchemaValue::List { elements }))
                    if elements.is_empty() =>
                {
                    Some("nil".to_string())
                }
                (OptionShape::RepeatableList(l), Some(SchemaValue::List { elements })) => elements
                    .iter()
                    .map(|e| self.literal(&l.item_type, e))
                    .collect::<Option<Vec<_>>>()
                    .map(|items| format!("{typ}{{{}}}", items.join(", "))),
                (OptionShape::RepeatableMap(_), Some(SchemaValue::Map { entries }))
                    if entries.is_empty() =>
                {
                    Some("nil".to_string())
                }
                (OptionShape::RepeatableMap(m), Some(SchemaValue::Map { entries })) => {
                    let SchemaType::Map { key, value, .. } = self.inner.resolve(&m.map_type) else {
                        return (method, None);
                    };
                    entries
                        .iter()
                        .map(|(k, v)| {
                            Some(format!(
                                "{}: {}",
                                self.literal(key, k)?,
                                self.literal(value, v)?
                            ))
                        })
                        .collect::<Option<Vec<_>>>()
                        .map(|items| format!("{typ}{{{}}}", items.join(", ")))
                }
                _ => None,
            };
            (method, default)
        };
        let flag = |f: &golem_common::schema::tool::FlagSpec| match f.shape {
            FlagShape::BoolFlag(shape) => ("Flag", shape.default.then(|| "true".to_string())),
            FlagShape::CountFlag(_) => ("CountFlag", None),
        };
        let body = || {
            self.node(command_index)
                .ok()
                .and_then(|node| node.body.as_ref())
                .context("surface of a command without a body")
        };
        Ok(match surface {
            CanonicalSurfaceRef::GlobalOption { node, index } => {
                let o = &self.node(node)?.globals.options[index];
                check_default(&o.long, o.default.as_ref())?;
                spelled(&o.long, o.default.as_ref(), option(o))?
            }
            CanonicalSurfaceRef::GlobalFlag { node, index } => {
                flag(&self.node(node)?.globals.flags[index])
            }
            CanonicalSurfaceRef::BodyPositional { index } => {
                let p = &body()?.positionals.fixed[index];
                check_default(&p.name, p.default.as_ref())?;
                spelled(
                    &p.name,
                    p.default.as_ref(),
                    (
                        "Positional",
                        p.default.as_ref().and_then(|v| self.literal(&p.type_, v)),
                    ),
                )?
            }
            CanonicalSurfaceRef::BodyTail => ("Tail", None),
            CanonicalSurfaceRef::BodyOption { index } => {
                let o = &body()?.options[index];
                check_default(&o.long, o.default.as_ref())?;
                spelled(&o.long, o.default.as_ref(), option(o))?
            }
            CanonicalSurfaceRef::BodyFlag { index } => flag(&body()?.flags[index]),
        })
    }

    /// A Go literal for a default value of a primitive, rich scalar, quantity
    /// or enum type. A default no literal spells is left to the caller, who sets the
    /// field.
    fn literal(&self, typ: &SchemaType, value: &SchemaValue) -> Option<String> {
        Some(match value {
            SchemaValue::Bool(b) => b.to_string(),
            SchemaValue::S8(n) => n.to_string(),
            SchemaValue::S16(n) => n.to_string(),
            SchemaValue::S32(n) => n.to_string(),
            SchemaValue::S64(n) => n.to_string(),
            SchemaValue::U8(n) => n.to_string(),
            SchemaValue::U16(n) => n.to_string(),
            SchemaValue::U32(n) => n.to_string(),
            SchemaValue::U64(n) => n.to_string(),
            // Go has no negative-zero constant, so -0.0 has no literal.
            SchemaValue::F32(n) if n.is_finite() && !(*n == 0.0 && n.is_sign_negative()) => {
                format!("{n:?}")
            }
            SchemaValue::F64(n) if n.is_finite() && !(*n == 0.0 && n.is_sign_negative()) => {
                format!("{n:?}")
            }
            SchemaValue::Char(c) => format!("{}", *c as u32),
            SchemaValue::String(s) => go_string(s),
            // Untyped constants, which Go converts to the field's named type
            // (values.Path, values.URL, values.Text, time.Duration).
            SchemaValue::Path { path } => go_string(path),
            SchemaValue::Url { url } => go_string(url),
            SchemaValue::Text(text) => go_string(&text.text),
            SchemaValue::Duration(duration) => duration.nanoseconds.to_string(),
            SchemaValue::Uuid(uuid) => format!(
                "{VALUES}.UUID{{{}}}",
                uuid.as_bytes()
                    .iter()
                    .map(|b| format!("{b:#04x}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            SchemaValue::Binary(binary) => format!(
                "{VALUES}.Binary{{{}}}",
                binary
                    .bytes
                    .iter()
                    .map(|b| format!("{b:#04x}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            SchemaValue::Datetime { value } => format!(
                "time.Unix({}, {}).UTC()",
                value.as_nanosecond().div_euclid(1_000_000_000),
                value.as_nanosecond().rem_euclid(1_000_000_000)
            ),
            SchemaValue::Enum { case } => {
                let name = self.inner.named(typ)?;
                self.inner
                    .case_idents(&name)
                    .into_iter()
                    .nth(*case as usize)?
            }
            // A quantity's type is named by its unit marker.
            SchemaValue::Quantity(quantity) => format!(
                "{VALUES}.Quantity[{}]{{Mantissa: {}, Scale: {}, Unit: {}}}",
                self.inner.named(typ)?,
                quantity.mantissa,
                quantity.scale,
                go_string(&quantity.unit)
            ),
            _ => return None,
        })
    }

    fn write_error(&self, error: &ErrorVar, writer: &mut GoWriter) -> anyhow::Result<()> {
        let payload = match &error.payload {
            Some(payload) => self.inner.render(payload, writer)?,
            None => unit(writer),
        };
        writer.doc(&if error.summary.is_empty() {
            format!(
                "{} is the {} error of {}.",
                error.ident, error.name, self.tool_name
            )
        } else {
            format!(
                "{} is the {} error of {}: {}",
                error.ident,
                error.name,
                self.tool_name,
                lower_first(&error.summary)
            )
        });
        let kind = match error.kind {
            ErrorKind::UsageError => "tool.UsageError",
            ErrorKind::RuntimeError => "tool.RuntimeError",
        };
        writer.line(format!(
            "var {} = tool.DefineToolError[{payload}]({TOOL_VAR}, {}, tool.ErrorSpec{{Kind: {kind}, ExitCode: {}}})",
            error.ident,
            go_string(&error.name),
            error.exit_code
        ));
        writer.blank();
        Ok(())
    }
}

impl ToolNames {
    fn new(plan: &ToolPlan) -> anyhow::Result<Self> {
        let tool = &plan.tool;
        let mut commands = Vec::new();
        let mut globals = Vec::new();
        let mut groups = BTreeMap::new();
        for (index, node) in tool.commands.nodes.iter().enumerate() {
            let path = plan.reachable_path(index)?;
            let stem = if index == 0 {
                "Root".to_string()
            } else {
                to_exported_ident(&path[1..].join("-"))
            };
            if node.body.is_some() {
                commands.push((index, stem.clone()));
            }
            if !node.globals.options.is_empty() || !node.globals.flags.is_empty() {
                globals.push((index, format!("{stem}Globals")));
            }
            if index != 0 && !node.subcommands.is_empty() {
                groups.insert(
                    index,
                    format!("{}Group", to_unexported_ident(&path[1..].join("-"))),
                );
            }
        }

        // One variable per case name, unless two commands give the same name
        // different payloads; those get a variable per command.
        let mut by_name: BTreeMap<String, Vec<(usize, &golem_common::schema::tool::ErrorCase)>> =
            BTreeMap::new();
        for (index, node) in tool.commands.nodes.iter().enumerate() {
            if let Some(body) = &node.body {
                for case in &body.errors {
                    by_name
                        .entry(case.name.clone())
                        .or_default()
                        .push((index, case));
                }
            }
        }
        let command_stem: BTreeMap<usize, String> = commands.iter().cloned().collect();
        let mut error_candidates = Vec::new();
        for (name, uses) in &by_name {
            let shared = uses.iter().all(|(_, c)| c.payload == uses[0].1.payload);
            if shared {
                error_candidates.push((format!("Err{}", to_exported_ident(name)), uses.clone()));
            } else {
                for (index, case) in uses {
                    error_candidates.push((
                        format!("Err{}{}", command_stem[index], to_exported_ident(name)),
                        vec![(*index, *case)],
                    ));
                }
            }
        }

        // Every exported name shares one namespace, so they are made unique
        // together, in a stable order.
        let tool_name = tool
            .commands
            .nodes
            .first()
            .map(|n| n.name.as_str())
            .unwrap_or_default();
        let mut all = vec![
            TOOL_VAR.to_string(),
            format!("{}Tool", to_exported_ident(tool_name)),
        ];
        all.extend(commands.iter().map(|(_, stem)| stem.clone()));
        all.extend(commands.iter().map(|(_, stem)| format!("{stem}Args")));
        all.extend(globals.iter().map(|(_, name)| name.clone()));
        all.extend(error_candidates.iter().map(|(ident, _)| ident.clone()));
        all.extend(groups.values().cloned());
        let unique = unique_idents(all);
        let mut it = unique.into_iter().skip(1);
        let marker = it.next().expect("a name");

        let command_vars = commands
            .iter()
            .map(|(index, _)| (*index, it.next().expect("a name")))
            .collect::<BTreeMap<_, _>>();
        let args = commands
            .iter()
            .map(|(index, _)| (*index, it.next().expect("a name")))
            .collect::<BTreeMap<_, _>>();
        let globals = globals
            .iter()
            .map(|(index, _)| (*index, it.next().expect("a name")))
            .collect::<BTreeMap<_, _>>();
        let mut errors = Vec::new();
        let mut error_of = BTreeMap::new();
        for (_, uses) in error_candidates {
            let ident = it.next().expect("a name");
            let case = uses[0].1;
            for (index, case) in &uses {
                error_of.insert((*index, case.name.clone()), ident.clone());
            }
            errors.push(ErrorVar {
                ident,
                name: case.name.clone(),
                kind: case.kind,
                exit_code: case.exit_code,
                payload: case.payload.clone(),
                summary: case.doc.summary.trim().to_string(),
            });
        }
        let groups = groups
            .keys()
            .map(|index| (*index, it.next().expect("a name")))
            .collect::<BTreeMap<_, _>>();

        Ok(Self {
            marker,
            commands: command_vars,
            args,
            globals,
            groups,
            errors,
            error_of,
        })
    }

    fn reserved(&self) -> Vec<String> {
        let mut out = vec![TOOL_VAR.to_string(), self.marker.clone()];
        out.extend(self.commands.values().cloned());
        out.extend(self.args.values().cloned());
        out.extend(self.globals.values().cloned());
        out.extend(self.errors.iter().map(|e| e.ident.clone()));
        out.extend(self.groups.values().cloned());
        out
    }
}

/// Refuses a declared default the generator has no Go spelling for, rather
/// than generating the field without it. That includes any default of an
/// optional (`option<T>`) field, which the Go SDK does not accept.
fn spelled(
    name: &str,
    declared: Option<&SchemaValue>,
    binding: (&'static str, Option<String>),
) -> anyhow::Result<(&'static str, Option<String>)> {
    if declared.is_some() && binding.1.is_none() {
        anyhow::bail!("the default of {name} has no Go spelling in a tool client");
    }
    Ok(binding)
}

/// Refuses a default the Go value types cannot carry whole: `values.Text`
/// has no language and `values.Binary` no MIME type, so such a default would
/// reach the tool changed.
fn check_default(name: &str, value: Option<&SchemaValue>) -> anyhow::Result<()> {
    let Some(value) = value else {
        return Ok(());
    };
    let carried = match value {
        SchemaValue::Text(text) => text.language.is_none(),
        SchemaValue::Binary(binary) => binary.mime_type.is_none(),
        SchemaValue::List { elements }
        | SchemaValue::FixedList { elements }
        | SchemaValue::Tuple { elements }
        | SchemaValue::Record { fields: elements } => {
            for element in elements {
                check_default(name, Some(element))?;
            }
            true
        }
        SchemaValue::Map { entries } => {
            for (key, value) in entries {
                check_default(name, Some(key))?;
                check_default(name, Some(value))?;
            }
            true
        }
        SchemaValue::Option { inner } => {
            check_default(name, inner.as_deref())?;
            true
        }
        SchemaValue::Variant(variant) => {
            check_default(name, variant.payload.as_deref())?;
            true
        }
        SchemaValue::Result(
            ResultValuePayload::Ok { value } | ResultValuePayload::Err { value },
        ) => {
            check_default(name, value.as_deref())?;
            true
        }
        _ => true,
    };
    if !carried {
        anyhow::bail!(
            "the default of {name} carries a language or MIME type, which a Go tool client cannot represent"
        );
    }
    Ok(())
}

/// One generated struct field and the spec call that binds it: the spec
/// method, applied to the field of the struct variable, then its settings.
struct Field {
    ident: String,
    typ: String,
    tag: Option<String>,
    spec_method: &'static str,
    settings: String,
}

impl Field {
    fn binding(&self, var: &str) -> String {
        format!(
            "{}(&{var}.{}){}",
            self.spec_method, self.ident, self.settings
        )
    }
}

fn write_struct(
    name: &str,
    embedded: &[String],
    fields: &[Field],
    allow_empty: bool,
    writer: &mut GoWriter,
) {
    if embedded.is_empty() && fields.is_empty() && allow_empty {
        writer.line(format!("type {name} struct{{}}"));
        writer.blank();
        return;
    }
    writer.line(format!("type {name} struct {{"));
    writer.indent();
    for e in embedded {
        writer.line(e);
    }
    let idents = fields.iter().map(|f| f.ident.clone()).collect::<Vec<_>>();
    let types = fields.iter().map(|f| f.typ.clone()).collect::<Vec<_>>();
    let tags = fields.iter().map(|f| f.tag.clone()).collect::<Vec<_>>();
    for line in restriction::field_lines(&idents, &types, &tags, &vec![false; idents.len()]) {
        writer.line(line);
    }
    writer.dedent();
    writer.line("}");
    writer.blank();
}

/// The wire name the guest SDK derives from a Go field name, which decides
/// whether a binding has to name its field explicitly. It must stay the same
/// as the SDK's own `kebab`.
fn go_kebab(name: &str) -> String {
    let chars = name.chars().collect::<Vec<_>>();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if c.is_uppercase() {
            let prev_lower =
                i > 0 && (chars[i - 1].is_lowercase() || chars[i - 1].is_ascii_digit());
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            let prev_upper = i > 0 && chars[i - 1].is_uppercase();
            if i > 0 && (prev_lower || (prev_upper && next_lower)) {
                out.push('-');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// The SDK's unit type, which a command without arguments or a result, and an
/// error without a payload, is declared with.
fn unit(writer: &mut GoWriter) -> String {
    writer.import(GOLEM_PKG);
    "golem.Unit".to_string()
}

#[cfg(test)]
mod tests {
    use super::{GoToolBridgeGenerator, go_kebab};
    use camino::Utf8Path;
    use golem_common::schema::graph::{SchemaGraph, SchemaTypeDef};
    use golem_common::schema::metadata::TypeId;
    use golem_common::schema::schema_type::SchemaType;
    use golem_common::schema::tool::{
        CommandBody, CommandNode, CommandTree, Doc, Globals, Positionals, ResultSpec, Tool,
    };
    use test_r::test;

    #[test]
    fn mixed_group_embeds_globals_in_ancestor_order_even_when_the_leaf_precedes_it() {
        use crate::bridge_gen::tool_test_fixture::{body, grep_tool, node};
        use golem_common::schema::tool::CommandIndex;

        let mut tool = grep_tool();
        let mut group = node("edit");
        group.body = Some(body());
        group.subcommands = vec![CommandIndex(1)];
        let root = &mut tool.commands.nodes[0];
        group.globals.flags = std::mem::take(&mut root.globals.flags);
        root.subcommands = vec![CommandIndex(2)];
        tool.commands.nodes.push(group);
        let generator = GoToolBridgeGenerator::new(tool, Utf8Path::new("grep"), true).unwrap();
        let source = generator.client_file().unwrap();
        for expected in [
            "type EditArgs struct {\n\tRootGlobals\n\tEditGlobals\n}",
            "type EditReplaceArgs struct {\n\tRootGlobals\n\tEditGlobals\n\tPattern",
            "var Edit = editGroup.Body[",
            "var EditReplace = editGroup.OutputCommand[",
        ] {
            assert!(source.contains(expected), "missing {expected}:\n{source}");
        }
    }

    fn tool_schema() -> Tool {
        Tool {
            version: "1".to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree {
                nodes: vec![CommandNode {
                    name: "presented-search".to_string(),
                    aliases: vec![],
                    http: None,
                    doc: Doc {
                        summary: String::new(),
                        description: String::new(),
                        examples: vec![],
                    },
                    globals: Globals::default(),
                    subcommands: vec![],
                    body: None,
                }],
            },
            schema: SchemaGraph {
                defs: vec![],
                root: SchemaType::record(vec![]),
            },
        }
    }

    #[test]
    fn presented_tool_generation_keeps_rpc_lookup_identity() {
        let tool = tool_schema();
        let dir = tempfile::TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        let mut generator = GoToolBridgeGenerator::new_with_rpc_tool_name(
            tool,
            "lookup-tool".to_string(),
            target,
            true,
        )
        .unwrap();
        generator.generate().unwrap();
        let client = std::fs::read_to_string(target.join("client.go")).unwrap();
        assert!(
            client.contains("type PresentedSearchTool struct{}"),
            "{client}"
        );
        assert!(
            client.contains("tool.DefineToolClient[PresentedSearchTool](\"lookup-tool\")"),
            "{client}"
        );
        assert!(client.contains("var Function = Tool"), "{client}");
        assert!(
            client.contains("type PresentedSearchFunction = PresentedSearchTool"),
            "{client}"
        );
        assert_eq!(client.matches("tool.DefineToolClient[").count(), 1);
        assert!(!client.contains("(\"presented-search\")"), "{client}");
        for file in ["client.go", "types.go", "registry.go"] {
            let source = std::fs::read_to_string(target.join(file)).unwrap();
            assert!(
                source.contains("package lookuptooltoolguestclient"),
                "{source}"
            );
        }
        let module = std::fs::read_to_string(target.join("go.mod")).unwrap();
        assert!(
            module.contains("module golem.local/bridge/lookup-tool-tool-guest-client"),
            "{module}"
        );
    }

    #[test]
    fn function_synonyms_do_not_rename_user_types() {
        for user_name in ["Function", "PresentedSearchFunction"] {
            let mut tool = tool_schema();
            let id = TypeId::new(user_name);
            tool.schema.defs.push(SchemaTypeDef {
                id: id.clone(),
                name: Some(user_name.to_string()),
                body: SchemaType::record_from_fields([("value", SchemaType::string())]),
            });
            tool.commands.nodes[0].body = Some(CommandBody {
                positionals: Positionals::default(),
                options: vec![],
                flags: vec![],
                constraints: vec![],
                stdin: None,
                stdout: None,
                stderr: None,
                result: Some(ResultSpec {
                    type_: SchemaType::ref_to(id),
                    doc: tool.commands.nodes[0].doc.clone(),
                    formatters: vec![],
                    default_formatter: String::new(),
                }),
                errors: vec![],
                annotations: None,
                prompt_hint: None,
                resource_read: None,
            });
            let generator =
                GoToolBridgeGenerator::new(tool, Utf8Path::new("unused"), true).unwrap();
            let client = generator.client_file().unwrap();
            let types = generator.inner.types_file().unwrap();
            assert!(
                types.contains(&format!("type {user_name} struct")),
                "{types}"
            );
            let (function, marker) = generator.function_names();
            if user_name == "Function" {
                assert_eq!(function, "Function2");
                assert!(client.contains("var Function2 = Tool"), "{client}");
            } else {
                assert_eq!(marker, "PresentedSearchFunction2");
                assert!(
                    client.contains("type PresentedSearchFunction2 = PresentedSearchTool"),
                    "{client}"
                );
            }
            assert!(client.contains("var Root = Tool."), "{client}");
        }
    }

    #[test]
    fn go_kebab_matches_the_sdk() {
        for (input, expected) in [
            ("Name", "name"),
            ("GitDir", "git-dir"),
            ("URLPath", "url-path"),
            ("MaxCount", "max-count"),
            ("HTTP", "http"),
            ("Retry2Times", "retry2-times"),
            ("ID", "id"),
        ] {
            assert_eq!(go_kebab(input), expected, "{input}");
        }
    }
}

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

//! Go bridge SDK generator.
//!
//! Each generated client is a Go module of its own, named
//! `golem.local/bridge/<client-dir>`. The `.local` suffix can never resolve on a
//! module proxy, so a consumer that forgets the `replace` pointing at the
//! generated directory fails loudly instead of fetching something else.
//!
//! The generated **types** are the same in both modes, because the value
//! vocabulary they are built from lives in the shared `core/values` package. What
//! differs is how a call is made:
//!
//! - **Guest** mode sits directly on the guest SDK. The target is declared with
//!   `golem.DefineFullAgentClient`, each method with a typed descriptor, and every
//!   conversion is done by the SDK's own reflective codec — so the generator
//!   emits no codec at all. The sum types are registered with the SDK
//!   (`DefineVariant`, `DefineEnum`, `DefineFlags`, `DefineUnion`), which is also
//!   what a hand-written Go agent would write.
//! - **External** mode calls through the `bridge` runtime over REST. With no
//!   SDK beneath it, the generator writes the value conversions itself; see
//!   [`external`].
//!
//! RPC values are positional, so a generated field or parameter name never has
//! to match the schema's: only order and type travel.

pub mod content;
pub mod decl;
pub mod external;
#[allow(clippy::module_inception)]
pub mod go;
pub mod go_writer;
pub mod quantity;
pub mod restriction;
pub mod tool;
pub mod type_name;
pub mod type_ref;

pub use type_name::GoTypeName;

use crate::bridge_gen::go::go::{
    go_string, lower_first, one_field_struct, to_exported_ident, to_field_ident, to_param_ident,
    to_unexported_ident, unique_idents, unique_idents_with_reserved,
};
use crate::bridge_gen::go::go_writer::GoWriter;
use crate::bridge_gen::go::type_ref::{VALUES, VALUES_PKG};
use crate::bridge_gen::type_naming::{TypeNaming, user_supplied_fields};
use crate::bridge_gen::{
    BridgeGenerator, BridgeMode, bridge_client_directory_name,
    validate_host_managed_agent_bridge_policy,
};
use crate::fs;
use crate::sdk_overrides::{GO_CORE_MODULE, GO_SDK_MODULE, sdk_overrides};
use crate::versions;
use anyhow::{Context, bail};
use camino::{Utf8Path, Utf8PathBuf};
use golem_common::model::agent::{AgentConfigSource, AgentMode};
use golem_common::schema::agent::AgentConfigDeclarationSchema;
use golem_common::schema::agent::contains_stream_in_graph;
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::schema_type::{DiscriminatorRule, SchemaType};
use golem_common::schema::{AgentMethodSchema, AgentTypeSchema, InputSchema, OutputSchema};
use std::collections::HashMap;

/// Import path of the guest SDK.
pub const GOLEM_PKG: &str = GO_SDK_MODULE;
/// The Go SDK's tool package.
pub const TOOL_PKG: &str = "github.com/golemcloud/golem/sdks/go/golem/tool";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoBridgeMode {
    ExternalRest,
    GuestWasmRpc,
}

impl GoBridgeMode {
    fn bridge_mode(self) -> BridgeMode {
        match self {
            GoBridgeMode::ExternalRest => BridgeMode::External,
            GoBridgeMode::GuestWasmRpc => BridgeMode::Guest,
        }
    }
}

pub struct GoBridgeGenerator {
    target_path: Utf8PathBuf,
    agent_type: AgentTypeSchema,
    mode: GoBridgeMode,
    type_naming: TypeNaming<GoTypeName>,
    names: AgentNames,
    quantity_units: quantity::QuantityUnits,
    content_markers: content::ContentMarkers,
    /// Names for the item variants of multimodal lists that are a method's
    /// only input or its output, which the shared type naming leaves unnamed.
    modality_names: Vec<(SchemaType, String)>,
    /// The client directory when it is not derived from the agent type: a tool
    /// client is named after the tool.
    client_dir: Option<String>,
    /// Per enum, variant or union type name: its case identifiers, allocated
    /// once for the package so they clash with no other package-level name.
    case_names: HashMap<String, Vec<String>>,
}

/// The package-level names the generator emits for the agent itself. They
/// share Go's single package namespace with the generated types, so they are
/// reserved before any type is named.
struct AgentNames {
    /// The agent's exported stem, e.g. `CounterAgent`.
    agent: String,
    id: String,
    client: String,
    upsert: String,
    create: String,
    get_by_id: String,
    /// The guest client's panicking forms of `upsert`, `create` and `get_by_id`.
    must_upsert: String,
    must_create: String,
    must_get_by_id: String,
    /// The typed configuration struct and its option, when the agent declares
    /// local configuration.
    config: Option<(String, String)>,
    /// Per method, in schema order: the input struct's name.
    inputs: Vec<String>,
    /// Per method, in schema order: the Go method name on the client.
    methods: Vec<String>,
}

impl AgentNames {
    fn new(agent_type: &AgentTypeSchema) -> Self {
        let agent = to_exported_ident(agent_type.type_name.as_str());
        let methods = unique_idents_with_reserved(
            agent_type
                .methods
                .iter()
                .map(|m| to_exported_ident(&m.name))
                .collect(),
            // Methods on the client struct that a schema method must not
            // shadow.
            &["AgentID", "MustAgentID", "WithScopeCard"],
        );
        let inputs = methods.iter().map(|m| format!("{agent}{m}Input")).collect();
        Self {
            id: format!("{agent}ID"),
            client: format!("{agent}Client"),
            upsert: format!("Upsert{agent}"),
            create: format!("Create{agent}"),
            get_by_id: format!("Get{agent}ByID"),
            must_upsert: format!("MustUpsert{agent}"),
            must_create: format!("MustCreate{agent}"),
            must_get_by_id: format!("MustGet{agent}ByID"),
            config: agent_type
                .config
                .iter()
                .any(|c| c.source == AgentConfigSource::Local)
                .then(|| (format!("{agent}Config"), format!("With{agent}Config"))),
            agent,
            inputs,
            methods,
        }
    }

    fn reserved(&self) -> Vec<String> {
        let mut out = vec![
            self.id.clone(),
            self.client.clone(),
            self.upsert.clone(),
            self.create.clone(),
            self.get_by_id.clone(),
            self.must_upsert.clone(),
            self.must_create.clone(),
            self.must_get_by_id.clone(),
        ];
        if let Some((config, option)) = &self.config {
            out.push(config.clone());
            out.push(option.clone());
        }
        out.extend(self.inputs.iter().cloned());
        out
    }
}

impl BridgeGenerator for GoBridgeGenerator {
    fn new(
        agent_type: AgentTypeSchema,
        target_path: &Utf8Path,
        _testing: bool,
    ) -> anyhow::Result<Self> {
        Self::new_with_mode(agent_type, target_path, GoBridgeMode::ExternalRest)
    }

    fn generate(&mut self) -> anyhow::Result<()> {
        if !self.target_path.exists() {
            fs::create_dir_all(&self.target_path)?;
        }
        match self.mode {
            GoBridgeMode::GuestWasmRpc => {
                self.write_file("go.mod", self.go_mod()?)?;
                self.write_file("types.go", self.types_file()?)?;
                self.write_file("registry.go", self.registry_file()?)?;
                self.write_file("client.go", self.guest_client_file()?)?;
                Ok(())
            }
            GoBridgeMode::ExternalRest => {
                self.write_file("go.mod", self.external_go_mod()?)?;
                self.write_file("types.go", self.types_file()?)?;
                let (client, codec) = self.external_files()?;
                self.write_file("codec.go", codec)?;
                self.write_file("client.go", client)?;
                Ok(())
            }
        }
    }
}

impl GoBridgeGenerator {
    pub fn new_with_mode(
        agent_type: AgentTypeSchema,
        target_path: &Utf8Path,
        mode: GoBridgeMode,
    ) -> anyhow::Result<Self> {
        validate_host_managed_agent_bridge_policy(&agent_type, mode.bridge_mode())?;
        if input_uses_streams(&agent_type.schema, &agent_type.constructor.input_schema) {
            bail!(
                "the Go bridge cannot generate a client for {}: its constructor takes a stream",
                agent_type.type_name.as_str()
            );
        }
        let names = AgentNames::new(&agent_type);
        let quantity_units = quantity::QuantityUnits::collect(&agent_type, &names.reserved());
        let content_markers = content::ContentMarkers::collect(
            &agent_type,
            &names
                .reserved()
                .into_iter()
                .chain(quantity_units.names())
                .collect::<Vec<_>>(),
        );
        let same_language = agent_type.source_language.eq_ignore_ascii_case("go");
        let type_naming = TypeNaming::new_with_reserved_names(
            &agent_type,
            same_language,
            names
                .reserved()
                .into_iter()
                .chain(quantity_units.names())
                .chain(content_markers.names())
                .map(GoTypeName::from),
        )?;

        let mut generator = Self {
            target_path: target_path.to_path_buf(),
            agent_type,
            mode,
            type_naming,
            names,
            quantity_units,
            content_markers,
            modality_names: Vec::new(),
            client_dir: None,
            case_names: HashMap::new(),
        };
        generator.modality_names = generator.name_modalities();
        generator.case_names = generator.allocate_case_names(&[]);
        Ok(generator)
    }

    /// A guest generator for the types of a tool client: the agent type is the
    /// tool's synthetic one, the directory is the tool client's, and the names
    /// the tool client declares are reserved before any type is named.
    pub(crate) fn new_tool_guest(
        agent_type: AgentTypeSchema,
        target_path: &Utf8Path,
        client_dir: String,
        reserved: Vec<String>,
    ) -> anyhow::Result<Self> {
        let names = AgentNames::new(&agent_type);
        let quantity_units = quantity::QuantityUnits::collect(&agent_type, &reserved);
        let content_markers = content::ContentMarkers::collect(
            &agent_type,
            &reserved
                .iter()
                .cloned()
                .chain(quantity_units.names())
                .collect::<Vec<_>>(),
        );
        let tool_names = reserved.clone();
        let type_naming = TypeNaming::new_with_reserved_names(
            &agent_type,
            false,
            reserved
                .into_iter()
                .chain(quantity_units.names())
                .chain(content_markers.names())
                .map(GoTypeName::from),
        )?;
        let mut generator = Self {
            target_path: target_path.to_path_buf(),
            agent_type,
            mode: GoBridgeMode::GuestWasmRpc,
            type_naming,
            names,
            quantity_units,
            content_markers,
            modality_names: Vec::new(),
            client_dir: Some(client_dir),
            case_names: HashMap::new(),
        };
        generator.case_names = generator.allocate_case_names(&tool_names);
        Ok(generator)
    }

    /// The directory a generated client lives in, which also names its module.
    pub fn client_dir_name(&self) -> String {
        match &self.client_dir {
            Some(dir) => dir.clone(),
            None => {
                bridge_client_directory_name(&self.agent_type.type_name, self.mode.bridge_mode())
            }
        }
    }

    /// The Go package name: the client directory with everything but letters
    /// and digits removed, since a package name must be an identifier.
    pub fn package_name(&self) -> String {
        self.client_dir_name()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase()
    }

    pub fn module_path(&self) -> String {
        format!("golem.local/bridge/{}", self.client_dir_name())
    }

    fn write_file(&self, name: &str, content: String) -> anyhow::Result<()> {
        let path = self.target_path.join(name);
        fs::write(&path, content).with_context(|| format!("failed to write {path}"))
    }

    fn resolve<'a>(&'a self, typ: &'a SchemaType) -> &'a SchemaType {
        self.type_naming
            .graph()
            .resolve_ref(typ)
            .expect("bridge schemas contain only resolvable references")
    }

    /// The generated name of a schema type that has a named declaration, if it
    /// does. A reference resolves to its definition's name.
    ///
    /// A quantity's name is that of its unit marker.
    fn named(&self, typ: &SchemaType) -> Option<String> {
        if let Some(spelled) = self.content_type(typ) {
            return Some(spelled);
        }
        if let Some((_, name)) = self
            .modality_names
            .iter()
            .find(|(t, _)| t == typ || t == self.resolve(typ))
        {
            return Some(name.clone());
        }
        if let SchemaType::Quantity { spec, .. } = self.resolve(typ) {
            return self.quantity_units.name_for(spec).map(str::to_string);
        }
        if let Some(name) = self.type_naming.type_name_for_type(typ) {
            return Some(name.name.clone());
        }
        let resolved = self.resolve(typ);
        if resolved != typ {
            return self
                .type_naming
                .type_name_for_type(resolved)
                .map(|n| n.name.clone());
        }
        None
    }

    /// Names the custom item variants of multimodal lists the shared type
    /// naming left unnamed: `<Agent><Method>Modality`, or `…InputModality`
    /// for an input.
    fn name_modalities(&self) -> Vec<(SchemaType, String)> {
        let mut found: Vec<(SchemaType, String)> = Vec::new();
        let mut consider = |typ: &SchemaType, stem: String| {
            if let Some(content::Content::Multimodal(element)) =
                content::content(self.resolve(typ), &|t| self.resolve(t))
                && self.type_naming.type_name_for_type(element).is_none()
                && !found.iter().any(|(t, _)| t == element)
            {
                found.push((element.clone(), stem));
            }
        };
        for (idx, method) in self.agent_type.methods.iter().enumerate() {
            let stem = format!("{}{}", self.names.agent, self.names.methods[idx]);
            if let [field] = user_supplied_fields(&method.input_schema).as_slice() {
                consider(&field.schema, format!("{stem}InputModality"));
            }
            if let OutputSchema::Single(output) = &method.output_schema {
                consider(output, format!("{stem}Modality"));
            }
        }
        let taken = self
            .type_naming
            .types()
            .map(|(_, n)| n.name.clone())
            .chain(self.names.reserved())
            .chain(self.quantity_units.names())
            .chain(self.content_markers.names())
            .collect::<Vec<_>>();
        let taken = taken.iter().map(String::as_str).collect::<Vec<_>>();
        let idents =
            unique_idents_with_reserved(found.iter().map(|(_, n)| n.clone()).collect(), &taken);
        found
            .into_iter()
            .zip(idents)
            .map(|((typ, _), name)| (typ, name))
            .collect()
    }

    /// Every type the package declares: the shared naming's, then the
    /// multimodal item variants named here.
    /// The case identifiers of every enum, variant and union declared in the
    /// package, `<Type><Case>`, each kept clear of the type names, the names
    /// the generator emits for the agent, `extra`, and the cases allocated
    /// before it.
    fn allocate_case_names(&self, extra: &[String]) -> HashMap<String, Vec<String>> {
        let named = self.named_types();
        let mut taken: Vec<String> = named
            .iter()
            .map(|(_, name)| name.clone())
            .chain(self.names.reserved())
            .chain(self.quantity_units.names())
            .chain(self.content_markers.names())
            .chain(extra.iter().cloned())
            .collect();
        let mut out = HashMap::new();
        for (typ, name) in named {
            if self.spelled_by_sdk(typ) {
                continue;
            }
            let cases: Vec<&str> = match self.resolve(typ) {
                SchemaType::Enum { cases, .. } => cases.iter().map(String::as_str).collect(),
                SchemaType::Variant { cases, .. } => {
                    cases.iter().map(|c| c.name.as_str()).collect()
                }
                SchemaType::Union { spec, .. } => {
                    spec.branches.iter().map(|b| b.tag.as_str()).collect()
                }
                _ => continue,
            };
            let reserved = taken.iter().map(String::as_str).collect::<Vec<_>>();
            let idents = unique_idents_with_reserved(
                cases
                    .iter()
                    .map(|case| format!("{name}{}", to_exported_ident(case)))
                    .collect(),
                &reserved,
            );
            taken.extend(idents.iter().cloned());
            out.insert(name, idents);
        }
        out
    }

    /// The case identifiers of the enum, variant or union declared as `name`.
    pub(crate) fn case_idents(&self, name: &str) -> Vec<String> {
        self.case_names.get(name).cloned().unwrap_or_default()
    }

    fn named_types(&self) -> Vec<(&SchemaType, String)> {
        self.type_naming
            .types()
            .map(|(t, n)| (t, n.name.clone()))
            .chain(self.modality_names.iter().map(|(t, n)| (t, n.clone())))
            .collect()
    }

    /// The shared Go type of role-marked content, which the SDK spells itself.
    fn content_type(&self, typ: &SchemaType) -> Option<String> {
        Some(
            match content::content(self.resolve(typ), &|t| self.resolve(t))? {
                content::Content::Text(languages) => format!(
                    "values.UnstructuredText[{}]",
                    self.content_markers.marker(true, &languages)
                ),
                content::Content::Binary(mime_types) => format!(
                    "values.UnstructuredBinary[{}]",
                    self.content_markers.marker(false, &mime_types)
                ),
                content::Content::BasicMultimodal => {
                    "values.MultimodalOf[values.Modality]".to_string()
                }
                content::Content::Multimodal(element) => {
                    format!("values.MultimodalOf[{}]", self.named(element)?)
                }
            },
        )
    }

    /// True for a named type the SDK's content types replace: role-marked
    /// content, and the modality variant of a basic multimodal list.
    fn spelled_by_sdk(&self, typ: &SchemaType) -> bool {
        let resolved = self.resolve(typ);
        content::content(resolved, &|t| self.resolve(t)).is_some()
            || content::is_basic_modality(resolved, &|t| self.resolve(t))
    }

    fn restriction_tag(&self, typ: &SchemaType) -> anyhow::Result<Option<String>> {
        restriction::restriction_tag(typ, &|t| self.resolve(t))
    }

    fn render(&self, typ: &SchemaType, writer: &mut GoWriter) -> anyhow::Result<String> {
        let streams = match self.mode {
            GoBridgeMode::GuestWasmRpc => type_ref::Streams::Guest,
            GoBridgeMode::ExternalRest => type_ref::Streams::External,
        };
        type_ref::render(
            typ,
            &|t| self.named(t),
            &|t| self.resolve(t),
            streams,
            writer,
        )
    }

    /// The structure a named alias stands for: `body` rendered without its
    /// own name. An alias cannot refer to itself, so a definition that reaches
    /// itself only through tuples, lists, options and the like, directly or
    /// through other aliases, is refused.
    fn render_alias_body(
        &self,
        name: &str,
        body: &SchemaType,
        writer: &mut GoWriter,
    ) -> anyhow::Result<String> {
        let (rendered, aliases) = self.render_alias_structure(body, writer)?;
        let named = self.named_types();
        let mut seen: Vec<String> = Vec::new();
        let mut pending = aliases;
        while let Some(alias) = pending.pop() {
            if alias == name {
                bail!(
                    "the Go bridge cannot spell {name}: it contains itself without a record, \
                     variant or union in between, and a Go alias cannot refer to itself"
                );
            }
            if seen.contains(&alias) {
                continue;
            }
            if let Some((typ, _)) = named.iter().find(|(_, n)| *n == alias) {
                let alias_body = self.resolve(typ);
                pending.extend(
                    self.render_alias_structure(alias_body, &mut GoWriter::new())?
                        .1,
                );
            }
            seen.push(alias);
        }
        Ok(rendered)
    }

    /// Renders an alias body, and returns with it the aliases the rendering
    /// names: the named definitions without a declaration of their own.
    fn render_alias_structure(
        &self,
        body: &SchemaType,
        writer: &mut GoWriter,
    ) -> anyhow::Result<(String, Vec<String>)> {
        let streams = match self.mode {
            GoBridgeMode::GuestWasmRpc => type_ref::Streams::Guest,
            GoBridgeMode::ExternalRest => type_ref::Streams::External,
        };
        let aliases = std::cell::RefCell::new(Vec::new());
        let rendered = type_ref::render(
            body,
            &|t| {
                if std::ptr::eq(t, body) {
                    return None;
                }
                let found = self.named(t);
                if let Some(found) = &found {
                    let resolved = self.resolve(t);
                    if !self.spelled_by_sdk(t)
                        && !decl::declares(resolved)
                        && !matches!(resolved, SchemaType::Quantity { .. })
                    {
                        aliases.borrow_mut().push(found.clone());
                    }
                }
                found
            },
            &|t| self.resolve(t),
            streams,
            writer,
        )?;
        Ok((rendered, aliases.into_inner()))
    }

    // --- go.mod ---------------------------------------------------------

    fn go_mod(&self) -> anyhow::Result<String> {
        let overrides = sdk_overrides()?;
        let version = overrides.go_sdk_dep();
        let mut out = format!(
            "// Code generated by golem-cli. DO NOT EDIT.\n\
             //\n\
             // A generated bridge client. A consumer requires this module and\n\
             // points a replace at the directory it was generated into.\n\
             module {module}\n\n\
             go {go}\n\n\
             require (\n\
             \t{GO_SDK_MODULE} {version}\n\
             \t{GO_CORE_MODULE} {version}\n\
             )\n",
            module = self.module_path(),
            go = versions::build_tool::GO_MIN,
        );
        // A replace in a dependency's go.mod is ignored, so these only matter
        // when the client is built on its own — which is how it is tested.
        let replace = overrides.go_sdk_replace();
        if !replace.is_empty() {
            out.push_str(&replace);
            out.push('\n');
        }
        out.push_str(&format!(
            "\nreplace go.bytecodealliance.org/pkg => {}\n",
            versions::go_dep::GO_PKG_FORK
        ));
        Ok(out)
    }

    // --- types.go -------------------------------------------------------

    fn types_file(&self) -> anyhow::Result<String> {
        let mut writer = GoWriter::new();
        let render = |t: &SchemaType, w: &mut GoWriter| self.render(t, w);
        let tag = |t: &SchemaType| self.restriction_tag(t);
        for (typ, name) in self.named_types() {
            if self.spelled_by_sdk(typ) {
                continue;
            }
            let body = self.resolve(typ);
            if !decl::declares(body) {
                // A quantity is spelled by its unit marker, never by this name.
                if self.named(typ).as_deref() == Some(name.as_str()) {
                    let rendered = self.render_alias_body(&name, body, &mut writer)?;
                    decl::write_alias(&name, &rendered, body.metadata(), &mut writer);
                }
                continue;
            }
            let cases = self.case_idents(&name);
            decl::write(&name, body, &cases, &render, &tag, &mut writer)?;
        }
        self.quantity_units.write(&mut writer);
        self.content_markers.write(&mut writer);
        Ok(writer.finish(&self.package_name()))
    }

    // --- registry.go ----------------------------------------------------

    /// Registers each generated sum type with the guest SDK, exactly as a
    /// hand-written Go agent would. Without it the SDK would read a variant's
    /// interface as unsupported and a flags struct as a record of booleans.
    fn registry_file(&self) -> anyhow::Result<String> {
        let mut writer = GoWriter::new();
        let mut any = false;
        for (typ, name) in self.named_types() {
            if self.spelled_by_sdk(typ) {
                continue;
            }
            let name = &name;
            match self.resolve(typ) {
                SchemaType::Enum { cases, .. } => {
                    writer.import(GOLEM_PKG);
                    let args = cases.iter().map(|c| go_string(c)).collect::<Vec<_>>();
                    writer.line(format!(
                        "var _ = golem.DefineEnum[{name}]({})",
                        args.join(", ")
                    ));
                    writer.blank();
                    any = true;
                }
                SchemaType::Flags { .. } => {
                    writer.import(GOLEM_PKG);
                    writer.line(format!("var _ = golem.DefineFlags[{name}]()"));
                    writer.blank();
                    any = true;
                }
                SchemaType::Variant { cases, .. } => {
                    writer.import(GOLEM_PKG);
                    let idents = self.case_idents(name);
                    writer.line(format!("var _ = golem.DefineVariant[{name}]("));
                    writer.indent();
                    for (case, ident) in cases.iter().zip(&idents) {
                        let ctor = if case.payload.is_some() {
                            "WrappedCase"
                        } else {
                            "Case"
                        };
                        writer.line(format!("golem.{ctor}[{ident}]({}),", go_string(&case.name)));
                    }
                    writer.dedent();
                    writer.line(")");
                    writer.blank();
                    any = true;
                }
                SchemaType::Union { spec, .. } => {
                    writer.import(GOLEM_PKG);
                    let idents = self.case_idents(name);
                    writer.line(format!("var _ = golem.DefineUnion[{name}]("));
                    writer.indent();
                    for (branch, ident) in spec.branches.iter().zip(&idents) {
                        writer.line(format!(
                            "golem.WrappedBranch[{ident}]({}, {}),",
                            go_string(&branch.tag),
                            discriminator(&branch.discriminator)
                        ));
                    }
                    writer.dedent();
                    writer.line(")");
                    writer.blank();
                    any = true;
                }
                _ => {}
            }
        }
        if !any {
            writer.line("// There is no sum type to register.");
        }
        Ok(writer.finish(&self.package_name()))
    }

    // --- client.go (guest) ----------------------------------------------

    /// The option overriding configuration, as a doc reference.
    fn config_option_hint(&self) -> String {
        match &self.names.config {
            Some((_, option)) => format!(" ({option})"),
            None => " (golem.WithConfigEntries)".to_string(),
        }
    }

    /// The local configuration declarations a caller may override.
    fn local_configs(&self) -> Vec<&AgentConfigDeclarationSchema> {
        self.agent_type
            .config
            .iter()
            .filter(|c| c.source == AgentConfigSource::Local)
            .collect()
    }

    /// The typed configuration struct's field names, one per local
    /// declaration: the path segments joined.
    fn config_field_idents(&self) -> Vec<String> {
        unique_idents(
            self.local_configs()
                .iter()
                .map(|c| c.path.iter().map(|s| to_field_ident(s)).collect())
                .collect(),
        )
    }

    /// The typed configuration struct, with one optional field per local
    /// declaration. Shared by both modes; only the option applying it differs.
    fn write_config_struct(&self, writer: &mut GoWriter) -> anyhow::Result<()> {
        let Some((config, _)) = &self.names.config else {
            return Ok(());
        };
        writer.doc(&format!(
            "{config} overrides {}'s configuration; unset fields keep the\n\
             provisioned values.",
            self.agent_type.type_name.as_str()
        ));
        writer.line(format!("type {config} struct {{"));
        writer.indent();
        for (decl, ident) in self.local_configs().iter().zip(self.config_field_idents()) {
            let typ = self.render(&decl.value_type, writer)?;
            writer.import(VALUES_PKG);
            writer.line(format!("// {}", decl.path.join(".")));
            writer.line(format!("{ident} {VALUES}.Option[{typ}]"));
        }
        writer.dedent();
        writer.line("}");
        writer.blank();
        Ok(())
    }

    fn write_guest_config(&self, writer: &mut GoWriter) -> anyhow::Result<()> {
        let Some((config, option)) = &self.names.config else {
            return Ok(());
        };
        self.write_config_struct(writer)?;
        writer.doc(&format!(
            "{option} applies the set fields of cfg as configuration overrides."
        ));
        writer.line(format!("func {option}(cfg {config}) golem.CreateOpt {{"));
        writer.indent();
        writer.line("var entries []golem.ConfigEntry");
        for (decl, ident) in self.local_configs().iter().zip(self.config_field_idents()) {
            let path = decl
                .path
                .iter()
                .map(|s| go_string(s))
                .collect::<Vec<_>>()
                .join(", ");
            writer.line(format!("if v, ok := cfg.{ident}.Get(); ok {{"));
            writer.indent();
            writer.line(format!(
                "entries = append(entries, golem.ConfigEntryOf([]string{{{path}}}, v))"
            ));
            writer.dedent();
            writer.line("}");
        }
        writer.line("return golem.WithConfigEntries(entries...)");
        writer.dedent();
        writer.line("}");
        writer.blank();
        Ok(())
    }

    fn guest_client_file(&self) -> anyhow::Result<String> {
        let mut writer = GoWriter::new();
        writer.import(GOLEM_PKG);
        let n = &self.names;
        let agent_name = self.agent_type.type_name.as_str();
        let remote = format!("{}Remote", to_unexported_ident(&n.agent));

        // The id: the constructor's arguments, which identify an instance.
        self.write_input_struct(
            &n.id,
            &format!(
                "{} identifies a {agent_name} instance: its constructor arguments.",
                n.id
            ),
            &self.agent_type.constructor.input_schema,
            &mut writer,
        )?;

        let ephemeral = matches!(self.agent_type.mode, AgentMode::Ephemeral);
        let spec = if ephemeral {
            "golem.AgentClientSpec{Mode: golem.Ephemeral}"
        } else {
            "golem.AgentClientSpec{}"
        };
        writer.line(format!(
            "var {remote} = golem.DefineFullAgentClient[{}]({}, {spec})",
            n.id,
            go_string(agent_name)
        ));
        writer.blank();

        // One input struct and one descriptor per method.
        let mut outputs = Vec::with_capacity(self.agent_type.methods.len());
        for (idx, method) in self.agent_type.methods.iter().enumerate() {
            // A method without parameters takes golem.Unit, as a hand-written
            // Go agent's would, rather than an empty struct of its own.
            let input = if user_supplied_fields(&method.input_schema).is_empty() {
                "golem.Unit".to_string()
            } else {
                let input = n.inputs[idx].clone();
                self.write_input_struct(
                    &input,
                    &format!("{input} holds the arguments of {}.", method.name),
                    &method.input_schema,
                    &mut writer,
                )?;
                input
            };
            let output = match &method.output_schema {
                OutputSchema::Unit => "golem.Unit".to_string(),
                OutputSchema::Single(typ) => self.render(typ, &mut writer)?,
            };
            writer.line(format!(
                "var {} = {remote}.Method[{input}, {output}]({})",
                descriptor_var(&n.agent, &n.methods[idx]),
                go_string(&method.name)
            ));
            writer.blank();
            outputs.push(output);
        }

        self.write_guest_config(&mut writer)?;

        // The client.
        writer.doc(&format!(
            "{} calls a {agent_name} agent. Each method has the forms of a\n\
             golem.MethodDef: it calls, triggers, schedules or starts the call\n\
             asynchronously, and a failed call returns the SDK's own error, so its\n\
             classification survives. The Must forms panic on it instead.",
            n.client
        ));
        writer.line(format!(
            "type {} {}",
            n.client,
            one_field_struct("client", &format!("golem.Client[{}]", n.id))
        ));
        writer.blank();

        writer.doc(&format!(
            "{} returns a client for the keyed {agent_name} agent of the constructor\n\
             parameters id{}. It returns an error when the host cannot resolve the\n\
             target.",
            n.upsert,
            if ephemeral {
                "; each call runs on a new one-shot instance"
            } else {
                ", which the host creates when it is missing"
            }
        ));
        writer.line(format!(
            "func {}(id {}) ({}, error) {{",
            n.upsert, n.id, n.client
        ));
        writer.indent();
        writer.line(format!("c, err := {remote}.Upsert(id)"));
        writer.line(format!("return {}{{client: c}}, err", n.client));
        writer.dedent();
        writer.line("}");
        writer.blank();
        write_must_constructor(
            &n.must_upsert,
            &n.upsert,
            &format!("id {}", n.id),
            "id",
            &n.client,
            &mut writer,
        );

        // An ephemeral agent has no durable identity: it is neither created
        // nor addressed by an ID.
        if !ephemeral {
            writer.doc(&format!(
                "{} creates a {agent_name} agent with the constructor parameters id, and\n\
                 returns a client for it once its constructor has finished. Without\n\
                 golem.Keyed the new agent has a new ID and no key; a keyed create of\n\
                 an existing key fails with a golem.RemoteCallError of kind\n\
                 golem.RemoteConflict. Options also override configuration{} and add\n\
                 environment variables (golem.WithEnv).",
                n.create,
                self.config_option_hint()
            ));
            writer.line(format!(
                "func {}(id {}, opts ...golem.CreateOpt) ({}, error) {{",
                n.create, n.id, n.client
            ));
            writer.indent();
            writer.line(format!("c, err := {remote}.Create(id, opts...)"));
            writer.line(format!("return {}{{client: c}}, err", n.client));
            writer.dedent();
            writer.line("}");
            writer.blank();
            write_must_constructor(
                &n.must_create,
                &n.create,
                &format!("id {}, opts ...golem.CreateOpt", n.id),
                "id, opts...",
                &n.client,
                &mut writer,
            );

            writer.doc(&format!(
                "{} returns a client for the existing {agent_name} agent with the ID. It\n\
                 never creates the agent: an unknown ID, or the ID of an agent of\n\
                 another type, is a golem.RemoteCallError of kind golem.RemoteNotFound.",
                n.get_by_id
            ));
            writer.line(format!(
                "func {}(id golem.AgentID) ({}, error) {{",
                n.get_by_id, n.client
            ));
            writer.indent();
            writer.line(format!("c, err := {remote}.GetByID(id)"));
            writer.line(format!("return {}{{client: c}}, err", n.client));
            writer.dedent();
            writer.line("}");
            writer.blank();
            write_must_constructor(
                &n.must_get_by_id,
                &n.get_by_id,
                "id golem.AgentID",
                "id",
                &n.client,
                &mut writer,
            );

            writer.doc(
                "AgentID returns the ID of the client's agent. On a client of the upsert\n\
                 form the host creates the agent when it is missing.",
            );
            writer.line(format!(
                "func (c {}) AgentID() (golem.AgentID, error) {{",
                n.client
            ));
            writer.indent();
            writer.line("return c.client.AgentID()");
            writer.dedent();
            writer.line("}");
            writer.blank();
            writer.doc("MustAgentID is AgentID that panics on a failure.");
            writer.line(format!(
                "func (c {}) MustAgentID() golem.AgentID {{",
                n.client
            ));
            writer.indent();
            writer.line("return c.client.MustAgentID()");
            writer.dedent();
            writer.line("}");
            writer.blank();
        }

        // A scope card rides on the awaited calls only: the host refuses one
        // on a trigger or a schedule.
        writer.doc(
            "WithScopeCard returns a copy of the client whose awaited calls — the\n\
             call and Must forms — carry card as their scope card, lending the\n\
             callee its grants for that invocation. The Trigger and Schedule\n\
             forms never carry one. The card is lent, not moved.\n\
             \n\
             A scope card is valid only during the invocation that derived it. Use\n\
             the copy for calls within that invocation, and do not keep it for a\n\
             later one: the host denies an awaited call that carries a scope card\n\
             from another invocation.",
        );
        writer.line(format!(
            "func (c {client}) WithScopeCard(card golem.ScopeCard) {client} {{",
            client = n.client
        ));
        writer.indent();
        writer.line(format!(
            "return {}{{client: c.client.WithScopeCard(card)}}",
            n.client
        ));
        writer.dedent();
        writer.line("}");
        writer.blank();

        let names = GuestMethodNames::new(&n.methods);
        for (idx, method) in self.agent_type.methods.iter().enumerate() {
            self.write_guest_method(idx, method, &outputs[idx], &names, &mut writer)?;
        }

        Ok(writer.finish(&self.package_name()))
    }

    /// A struct holding the fields of an input schema, in schema order.
    fn write_input_struct(
        &self,
        name: &str,
        doc: &str,
        input: &InputSchema,
        writer: &mut GoWriter,
    ) -> anyhow::Result<()> {
        let fields = user_supplied_fields(input);
        let mut rendered = Vec::with_capacity(fields.len());
        for field in &fields {
            rendered.push(self.render(&field.schema, writer)?);
        }
        let idents = unique_idents(fields.iter().map(|f| to_field_ident(&f.name)).collect());
        let tags = fields
            .iter()
            .map(|f| self.restriction_tag(&f.schema))
            .collect::<anyhow::Result<Vec<_>>>()?;
        writer.doc(doc);
        if fields.is_empty() {
            writer.line(format!("type {name} struct{{}}"));
        } else {
            writer.line(format!("type {name} struct {{"));
            writer.indent();
            for line in
                restriction::field_lines(&idents, &rendered, &tags, &vec![false; idents.len()])
            {
                writer.line(line);
            }
            writer.dedent();
            writer.line("}");
        }
        writer.blank();
        Ok(())
    }

    fn write_guest_method(
        &self,
        idx: usize,
        method: &golem_common::schema::AgentMethodSchema,
        output: &str,
        names: &GuestMethodNames,
        writer: &mut GoWriter,
    ) -> anyhow::Result<()> {
        let n = &self.names;
        let fields = user_supplied_fields(&method.input_schema);
        let mut params = Vec::with_capacity(fields.len());
        for field in &fields {
            params.push(self.render(&field.schema, writer)?);
        }
        // Parameter names avoid the receiver and the locals the bodies use.
        let param_idents = unique_idents_with_reserved(
            fields.iter().map(|f| to_param_ident(&f.name)).collect(),
            &["c", "ctx", "context", "err", "at", "golem", "time"],
        );
        let field_idents = unique_idents(fields.iter().map(|f| to_field_ident(&f.name)).collect());

        let signature = param_idents
            .iter()
            .zip(&params)
            .map(|(name, typ)| format!("{name} {typ}"))
            .collect::<Vec<_>>()
            .join(", ");
        let input_type = if fields.is_empty() {
            "golem.Unit"
        } else {
            n.inputs[idx].as_str()
        };
        let input = format!(
            "{input_type}{{{}}}",
            field_idents
                .iter()
                .zip(&param_idents)
                .map(|(f, p)| format!("{f}: {p}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let descriptor = descriptor_var(&n.agent, &n.methods[idx]);
        let unit = matches!(method.output_schema, OutputSchema::Unit);
        let client = &n.client;
        let streams = method_uses_streams(&self.agent_type.schema, method);
        writer.import("context");
        if !streams {
            writer.import("time");
        }
        let mut func = |doc: String, name: &str, sig: &str, ret: &str, body: Vec<String>| {
            writer.doc(&doc);
            let ret = if ret.is_empty() {
                String::new()
            } else {
                format!(" {ret}")
            };
            writer.line(format!("func (c {client}) {name}({sig}){ret} {{"));
            writer.indent();
            for line in body {
                writer.line(line);
            }
            writer.dedent();
            writer.line("}");
            writer.blank();
        };

        let call = &names.call[idx];
        let must_call = &names.must_call[idx];
        let doc = if method.description.trim().is_empty() {
            format!("{call} calls {}.", method.name)
        } else {
            format!("{call} {}", lower_first(method.description.trim()))
        };
        let (ret, body) = if unit {
            (
                "error".to_string(),
                vec![
                    format!("_, err := {descriptor}.Call(ctx, c.client, {input})"),
                    "return err".to_string(),
                ],
            )
        } else {
            (
                format!("({output}, error)"),
                vec![format!("return {descriptor}.Call(ctx, c.client, {input})")],
            )
        };
        let call_signature = if signature.is_empty() {
            "ctx context.Context".to_string()
        } else {
            format!("ctx context.Context, {signature}")
        };
        func(doc, call, &call_signature, &ret, body);
        func(
            format!("{must_call} is {call} that panics on a failed call."),
            must_call,
            &call_signature,
            if unit { "" } else { output },
            vec![if unit {
                format!("{descriptor}.MustCall(ctx, c.client, {input})")
            } else {
                format!("return {descriptor}.MustCall(ctx, c.client, {input})")
            }],
        );
        // A trigger or a schedule cannot hand a stream back, so a method that
        // takes or returns one only has the forms that wait for it.
        if streams {
            return Ok(());
        }
        let handle = format!("*golem.Invocation[{output}]");
        let trigger = &names.trigger[idx];
        let must_trigger = &names.must_trigger[idx];
        func(
            format!(
                "{trigger} starts {} without waiting for it to run, and returns the\n\
                 handle of the invocation once the target has accepted it.",
                method.name
            ),
            trigger,
            &signature,
            &format!("({handle}, error)"),
            vec![format!("return {descriptor}.Trigger(c.client, {input})")],
        );
        func(
            format!("{must_trigger} is {trigger} that panics on a failed call."),
            must_trigger,
            &signature,
            &handle,
            vec![format!(
                "return {descriptor}.MustTrigger(c.client, {input})"
            )],
        );
        let schedule_signature = if signature.is_empty() {
            "at time.Time".to_string()
        } else {
            format!("at time.Time, {signature}")
        };
        let schedule = &names.schedule[idx];
        let must_schedule = &names.must_schedule[idx];
        func(
            format!(
                "{schedule} enqueues {} to run at at, and returns the handle of the\n\
                 invocation, which can cancel it until it starts.",
                method.name
            ),
            schedule,
            &schedule_signature,
            &format!("({handle}, error)"),
            vec![format!(
                "return {descriptor}.Schedule(c.client, at, {input})"
            )],
        );
        func(
            format!("{must_schedule} is {schedule} that panics on a failed call."),
            must_schedule,
            &schedule_signature,
            &handle,
            vec![format!(
                "return {descriptor}.MustSchedule(c.client, at, {input})"
            )],
        );
        let invocation = &names.invocation[idx];
        func(
            format!(
                "{invocation} rebuilds the handle of an invocation of {} from the ID\n\
                 that {trigger} or {schedule} returned. It makes no remote call.",
                method.name
            ),
            invocation,
            "id golem.InvocationID",
            &handle,
            vec![format!("return {descriptor}.Invocation(id)")],
        );
        Ok(())
    }
}

/// A Must constructor: the error-returning one that panics instead.
fn write_must_constructor(
    must: &str,
    fallible: &str,
    params: &str,
    args: &str,
    client: &str,
    w: &mut GoWriter,
) {
    w.doc(&format!("{must} is {fallible} that panics on a failure."));
    w.line(format!("func {must}({params}) {client} {{"));
    w.indent();
    w.line(format!("return golem.Must({fallible}({args}))"));
    w.dedent();
    w.line("}");
    w.blank();
}

/// The guest client methods each agent method produces: the forms of a
/// `golem.MethodDef`. They share the client's method set, so a schema method
/// called `trigger-x` must not take the name of `x`'s trigger.
struct GuestMethodNames {
    call: Vec<String>,
    must_call: Vec<String>,
    trigger: Vec<String>,
    must_trigger: Vec<String>,
    schedule: Vec<String>,
    must_schedule: Vec<String>,
    invocation: Vec<String>,
}

impl GuestMethodNames {
    fn new(methods: &[String]) -> Self {
        let count = methods.len();
        let forms: [fn(&str) -> String; 7] = [
            |m| m.to_string(),
            |m| format!("Must{m}"),
            |m| format!("Trigger{m}"),
            |m| format!("MustTrigger{m}"),
            |m| format!("Schedule{m}"),
            |m| format!("MustSchedule{m}"),
            |m| format!("{m}Invocation"),
        ];
        let all = forms
            .iter()
            .flat_map(|form| methods.iter().map(|m| form(m)))
            .collect();
        let unique = unique_idents(all);
        let mut chunks = unique.chunks(count.max(1)).map(<[String]>::to_vec);
        let mut next = || chunks.next().unwrap_or_default();
        Self {
            call: next(),
            must_call: next(),
            trigger: next(),
            must_trigger: next(),
            schedule: next(),
            must_schedule: next(),
            invocation: next(),
        }
    }
}

/// True when a user-supplied field of the input carries a stream.
fn input_uses_streams(graph: &SchemaGraph, input: &InputSchema) -> bool {
    user_supplied_fields(input)
        .iter()
        .any(|f| contains_stream_in_graph(graph, &f.schema))
}

/// True when a method takes or returns a stream anywhere in its schema.
pub(super) fn method_uses_streams(graph: &SchemaGraph, method: &AgentMethodSchema) -> bool {
    input_uses_streams(graph, &method.input_schema)
        || matches!(&method.output_schema, OutputSchema::Single(t) if contains_stream_in_graph(graph, t))
}

/// The unexported variable a method's descriptor is bound to.
fn descriptor_var(agent: &str, method: &str) -> String {
    format!("{}{method}Method", to_unexported_ident(agent))
}

/// The guest SDK constructor for a union discriminator.
fn discriminator(rule: &DiscriminatorRule) -> String {
    match rule {
        DiscriminatorRule::Prefix { prefix } => format!("golem.ByPrefix({})", go_string(prefix)),
        DiscriminatorRule::Suffix { suffix } => format!("golem.BySuffix({})", go_string(suffix)),
        DiscriminatorRule::Contains { substring } => {
            format!("golem.ByContains({})", go_string(substring))
        }
        DiscriminatorRule::Regex { regex } => format!("golem.ByRegex({})", go_string(regex)),
        DiscriminatorRule::FieldEquals(field) => match &field.literal {
            Some(literal) => format!(
                "golem.ByFieldEquals({}, {})",
                go_string(&field.field_name),
                go_string(literal)
            ),
            None => format!("golem.ByFieldPresent({})", go_string(&field.field_name)),
        },
        DiscriminatorRule::FieldAbsent { field_name } => {
            format!("golem.ByFieldAbsent({})", go_string(field_name))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn a_method_named_like_another_form_keeps_its_name() {
        let names = GuestMethodNames::new(&["Poll".to_string(), "MustPoll".to_string()]);
        assert_eq!(names.call, ["Poll", "MustPoll"]);
        assert_eq!(names.must_call, ["MustPoll2", "MustMustPoll"]);
        assert_eq!(names.invocation, ["PollInvocation", "MustPollInvocation"]);
        assert_eq!(
            names.must_trigger,
            ["MustTriggerPoll", "MustTriggerMustPoll"]
        );
    }
}

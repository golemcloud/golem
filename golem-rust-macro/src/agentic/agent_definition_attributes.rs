// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use proc_macro2::TokenStream;
use quote::quote;
use syn::parse::Parser;
use syn::punctuated::Punctuated;
use syn::{Error, Expr, ExprArray, ExprLit, Lit, Token};

pub struct AgentDefinitionAttributes {
    pub name: Option<syn::LitStr>,
    pub filesystem_mount: Option<syn::LitStr>,
    pub agent_kind: syn::Ident,
    pub agent_mode: TokenStream,
    pub agent_is_durable: bool,
    pub http_mount: Option<TokenStream>,
    pub snapshotting: TokenStream,
    pub snapshotting_enabled: bool,
    pub runtime_image_snapshots: bool,
    pub serial: bool,
    pub a2a: Option<ParsedA2a>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AgentDefinitionKind {
    Regular,
    HttpRouter,
}

pub fn parse_agent_definition_attributes(
    attrs: TokenStream,
    definition_kind: AgentDefinitionKind,
) -> Result<AgentDefinitionAttributes, Error> {
    let mut name = None;
    let kind = match definition_kind {
        AgentDefinitionKind::Regular => syn::parse_quote!(Regular),
        AgentDefinitionKind::HttpRouter => syn::parse_quote!(HttpRouter),
    };
    let mut mode = quote! {
        golem_rust::golem_agentic::golem::agent::common::AgentMode::Durable
    };
    let mut agent_is_durable = true;
    let disabled_snapshotting = quote! {
        golem_rust::golem_agentic::golem::agent::common::Snapshotting::Disabled
    };
    let mut snapshotting_trigger = None;
    let mut snapshot_kind = None;
    let mut serial = false;
    let mut a2a = None;
    let mut http = ParsedHttpMount {
        mount: None,
        cors: vec![],
        auth: false,
        phantom_agent: false,
        agent_id_binding: None,
        create_route: None,
        webhook_suffix: None,
        static_files: vec![],
        filesystem_bindings: vec![],
        file_response_headers: vec![],
        openapi_provider_method: None,
    };

    if attrs.is_empty() {
        return Ok(AgentDefinitionAttributes {
            name,
            filesystem_mount: None,
            agent_kind: kind,
            agent_mode: mode,
            agent_is_durable,
            http_mount: None,
            snapshotting: disabled_snapshotting,
            snapshotting_enabled: false,
            runtime_image_snapshots: false,
            serial,
            a2a,
        });
    }

    let parser = Punctuated::<Expr, Token![,]>::parse_terminated;
    let exprs = parser.parse2(attrs)?;

    let mut seen = std::collections::HashSet::new();
    for expr in exprs.iter() {
        let key = match expr {
            Expr::Assign(assign) => match &*assign.left {
                Expr::Path(path) => Some(quote! { #path }.to_string()),
                _ => None,
            },
            Expr::Path(path)
                if path.path.is_ident("ephemeral") || path.path.is_ident("durable") =>
            {
                Some("mode".into())
            }
            Expr::Path(path) if path.path.is_ident("serial") => Some("serial".into()),
            Expr::Call(call) if matches!(&*call.func, Expr::Path(path) if path.path.is_ident("agent_id")) => {
                Some("agent_id".into())
            }
            _ if is_call_to(expr, "a2a") => Some("a2a".into()),
            _ => None,
        };
        let key = key.map(|key| {
            if key == "phantom_actor" {
                "phantom_agent".to_string()
            } else {
                key
            }
        });
        if let Some(key) = key
            && !seen.insert(key)
        {
            return Err(Error::new_spanned(
                expr,
                "duplicate agent option; declare each option once",
            ));
        }
        if is_call_to(expr, "a2a") {
            if kind == "HttpRouter" {
                return Err(Error::new_spanned(expr, "HTTP routers cannot declare a2a"));
            }
            a2a = Some(parse_a2a(expr)?);
            continue;
        }
        if let Expr::Path(p) = expr {
            if p.path.is_ident("ephemeral") {
                mode = quote! { golem_rust::golem_agentic::golem::agent::common::AgentMode::Ephemeral };
                agent_is_durable = false;
                continue;
            } else if p.path.is_ident("durable") {
                mode =
                    quote! { golem_rust::golem_agentic::golem::agent::common::AgentMode::Durable };
                agent_is_durable = true;
                continue;
            } else if p.path.is_ident("serial") {
                serial = true;
                continue;
            }
        }

        if let Expr::Assign(assign) = expr
            && let Expr::Path(left) = &*assign.left
        {
            if left.path.is_ident("name") {
                if let Expr::Lit(ExprLit {
                    lit: Lit::Str(lit), ..
                }) = &*assign.right
                {
                    if lit.value().trim().is_empty() {
                        return Err(Error::new_spanned(lit, "agent name must not be empty"));
                    }
                    name = Some(lit.clone());
                    continue;
                }
                return Err(Error::new_spanned(
                    &assign.right,
                    "name must be a string literal",
                ));
            }
            if left.path.is_ident("mode") {
                if let Expr::Lit(ExprLit {
                    lit: Lit::Str(lit), ..
                }) = &*assign.right
                {
                    mode = match lit.value().as_str() {
                        "ephemeral" => {
                            agent_is_durable = false;
                            quote! { golem_rust::golem_agentic::golem::agent::common::AgentMode::Ephemeral }
                        }
                        "durable" => {
                            agent_is_durable = true;
                            quote! { golem_rust::golem_agentic::golem::agent::common::AgentMode::Durable }
                        }
                        other => {
                            return Err(Error::new_spanned(
                                lit,
                                format!("invalid mode `{}`", other),
                            ));
                        }
                    };
                    continue;
                } else {
                    return Err(Error::new_spanned(
                        &assign.right,
                        "mode must be a string literal",
                    ));
                }
            }

            if left.path.is_ident("serial") {
                if let Expr::Lit(ExprLit {
                    lit: Lit::Bool(lit),
                    ..
                }) = &*assign.right
                {
                    serial = lit.value;
                    continue;
                }
                return Err(Error::new_spanned(
                    &assign.right,
                    "serial must be a boolean literal",
                ));
            }

            if left.path.is_ident("snapshotting") {
                if let Expr::Lit(ExprLit {
                    lit: Lit::Str(lit), ..
                }) = &*assign.right
                {
                    snapshotting_trigger = parse_snapshotting_value(lit)?;
                    continue;
                } else {
                    return Err(Error::new_spanned(
                        &assign.right,
                        "snapshotting must be a string literal",
                    ));
                }
            }

            if left.path.is_ident("snapshot_kind") {
                if let Expr::Lit(ExprLit {
                    lit: Lit::Str(lit), ..
                }) = &*assign.right
                {
                    snapshot_kind = Some((lit.clone(), parse_snapshot_kind_value(lit)?));
                    continue;
                } else {
                    return Err(Error::new_spanned(
                        &assign.right,
                        "snapshot_kind must be a string literal",
                    ));
                }
            }
        }
        parse_http_expr(expr, &mut http)?;
    }

    let snapshotting_enabled = snapshotting_trigger.is_some();
    // Without a declared kind, an implementation without snapshot hooks takes runtime images.
    let runtime_image_snapshots = snapshotting_enabled
        && !matches!(&snapshot_kind, Some((lit, _)) if lit.value() == "application");
    let snapshotting = match (snapshotting_trigger, snapshot_kind) {
        (None, Some((lit, _))) => {
            return Err(Error::new_spanned(
                lit,
                "snapshot_kind needs enabled snapshotting; declare a snapshotting trigger too",
            ));
        }
        (None, None) => disabled_snapshotting,
        (Some(trigger), kind) => {
            let kind_type =
                quote! { golem_rust::golem_agentic::golem::agent::common::SnapshotKind };
            // `_custom_snapshot_hooks` is the parameter of the generated agent type descriptor.
            let kind = match kind {
                Some((_, kind)) => quote! { #kind },
                None => quote! {
                    if _custom_snapshot_hooks {
                        #kind_type::Application
                    } else {
                        #kind_type::RuntimeImage
                    }
                },
            };
            quote! {
                golem_rust::golem_agentic::golem::agent::common::Snapshotting::Enabled(
                    golem_rust::golem_agentic::golem::agent::common::EnabledSnapshotting {
                        trigger: #trigger,
                        kind: Some(#kind),
                    }
                )
            }
        }
    };

    let has_filesystem = !http.filesystem_bindings.is_empty();
    if http.agent_id_binding.is_some()
        && (!agent_is_durable || kind == "HttpRouter" || http.phantom_agent || http.mount.is_none())
    {
        return Err(Error::new(
            proc_macro2::Span::call_site(),
            "agent_id requires a regular durable HTTP mount without phantom_agent",
        ));
    }
    if http.create_route.is_some() && http.agent_id_binding.is_none() {
        return Err(Error::new(
            proc_macro2::Span::call_site(),
            "create_route requires agent_id",
        ));
    }
    if let Some(name) = &name
        && kind != "HttpRouter"
    {
        return Err(Error::new_spanned(
            name,
            "explicit names are only supported for router registrations",
        ));
    }
    if has_filesystem && (!agent_is_durable || kind == "HttpRouter" || http.phantom_agent) {
        return Err(Error::new(
            proc_macro2::Span::call_site(),
            "filesystem_bindings require a durable, regular, non-phantom agent",
        ));
    }
    if (!http.static_files.is_empty() || http.openapi_provider_method.is_some())
        && kind != "HttpRouter"
    {
        return Err(Error::new(
            proc_macro2::Span::call_site(),
            "static_files and openapi_provider_method require an HTTP router",
        ));
    }
    if !http.file_response_headers.is_empty()
        && match definition_kind {
            AgentDefinitionKind::Regular => http.filesystem_bindings.is_empty(),
            AgentDefinitionKind::HttpRouter => http.static_files.is_empty(),
        }
    {
        return Err(Error::new(
            proc_macro2::Span::call_site(),
            "file_response_headers require filesystem_bindings on an agent or static_files on an HTTP router",
        ));
    }
    if (has_filesystem || !http.static_files.is_empty() || http.openapi_provider_method.is_some())
        && http.mount.is_none()
    {
        return Err(Error::new(
            proc_macro2::Span::call_site(),
            "file mappings and OpenAPI providers require a mount",
        ));
    }
    if kind == "HttpRouter" {
        if agent_is_durable || snapshotting_enabled || http.phantom_agent {
            return Err(Error::new(
                proc_macro2::Span::call_site(),
                "HTTP routers must be ephemeral, non-phantom, with snapshotting disabled",
            ));
        }
        let mount = http.mount.as_ref().ok_or_else(|| {
            Error::new(
                proc_macro2::Span::call_site(),
                "HTTP routers require a literal mount",
            )
        })?;
        let parsed = golem_schema::http::FileMapping::compile(&mount.value(), "/mount")
            .map_err(|_| Error::new_spanned(mount, "router mount must be a literal absolute path, without captures, query, wildcard, or trailing slash"))?;
        if !matches!(parsed, golem_schema::http::FileMapping::Exact(_)) {
            return Err(Error::new_spanned(
                mount,
                "router mount cannot contain a wildcard",
            ));
        }
    }
    let filesystem_mount = (has_filesystem && http.agent_id_binding.is_none())
        .then(|| http.mount.clone())
        .flatten();
    let exposure_path = if kind == "HttpRouter" || has_filesystem {
        Some(compile_exposure_mount(
            http.mount.as_ref().unwrap(),
            has_filesystem,
        )?)
    } else {
        None
    };
    let http_tokens = http.mount.map(|mount| {
        let cors = http.cors;
        let auth = http.auth;
        let phantom_agent = http.phantom_agent;
        let agent_id_binding = match http.agent_id_binding {
            Some(binding) => quote! { Some(#binding) },
            None => quote! { None },
        };
        let create_route = match http.create_route {
            Some(path) => quote! { Some(golem_rust::agentic::get_http_create_route(#path).expect("Invalid HTTP create route")) },
            None => quote! { None },
        };
        let exposure_path = exposure_path.map(|path| quote! { mount.path_prefix = #path; });
        let static_files = http.static_files;
        let filesystem_bindings = http.filesystem_bindings;
        let file_response_headers = http.file_response_headers;
        let provider = match http.openapi_provider_method {
            Some(name) => quote! { Some(#name.to_string()) },
            None => quote! { None },
        };
        let webhook_suffix = if let Some(suffix) = http.webhook_suffix {
            quote! { Some(#suffix.to_string()) }
        } else {
            quote! { None }
        };

        quote! {
            {
            let mut mount = golem_rust::agentic::get_http_mount_details(
                #mount,
                #auth,
                #phantom_agent,
                golem_rust::golem_agentic::golem::agent::common::CorsOptions {
                    allowed_patterns: vec![ #( #cors.to_string() ),* ],
                },
                #webhook_suffix,
            ).expect("Invalid HTTP mount configuration");
            #exposure_path
            mount.agent_id_binding = #agent_id_binding;
            mount.create_route = #create_route;
            mount.static_bindings = vec![#(#static_files),*];
            mount.filesystem_bindings = vec![#(#filesystem_bindings),*];
            mount.file_response_headers = vec![#(#file_response_headers),*];
            mount.openapi_provider_method = #provider;
            mount
            }
        }
    });

    Ok(AgentDefinitionAttributes {
        name,
        filesystem_mount,
        agent_kind: kind,
        agent_mode: mode,
        agent_is_durable,
        http_mount: http_tokens,
        snapshotting,
        snapshotting_enabled,
        runtime_image_snapshots,
        serial,
        a2a,
    })
}

/// The `a2a(...)` option of `#[agent_definition]`.
pub struct ParsedA2a {
    pub handler: syn::LitStr,
    accepts: Vec<syn::LitStr>,
    produces: Vec<syn::LitStr>,
    skills: Vec<ParsedA2aSkill>,
}

struct ParsedA2aSkill {
    id: syn::LitStr,
    name: syn::LitStr,
    description: Option<syn::LitStr>,
    tags: Vec<syn::LitStr>,
    examples: Vec<syn::LitStr>,
}

impl ParsedA2a {
    /// The `a2a` field of the generated `AgentType`.
    pub fn to_tokens(&self) -> TokenStream {
        let handler = &self.handler;
        let accepts = &self.accepts;
        let produces = &self.produces;
        let skills = self.skills.iter().map(|skill| {
            let ParsedA2aSkill {
                id,
                name,
                description,
                tags,
                examples,
            } = skill;
            let description = match description {
                Some(description) => quote! { Some(#description.to_string()) },
                None => quote! { None },
            };
            quote! {
                golem_rust::golem_agentic::golem::agent::common::A2aSkill {
                    id: #id.to_string(),
                    name: #name.to_string(),
                    description: #description,
                    tags: vec![#(#tags.to_string()),*],
                    examples: vec![#(#examples.to_string()),*],
                }
            }
        });
        quote! {
            Some(golem_rust::golem_agentic::golem::agent::common::A2aDetails {
                handler: #handler.to_string(),
                accepts: vec![#(#accepts.to_string()),*],
                produces: vec![#(#produces.to_string()),*],
                skills: vec![#(#skills),*],
            })
        }
    }
}

fn is_call_to(expr: &Expr, name: &str) -> bool {
    matches!(expr, Expr::Call(call) if matches!(&*call.func, Expr::Path(path) if path.path.is_ident(name)))
}

/// The `key = value` arguments of `name(...)`, each key at most once.
fn named_arguments<'a>(
    call: &'a syn::ExprCall,
    name: &str,
    allowed: &[&str],
) -> Result<Vec<(String, &'a Expr)>, Error> {
    let mut seen = std::collections::HashSet::new();
    let mut arguments = Vec::new();
    for arg in &call.args {
        let Expr::Assign(assign) = arg else {
            return Err(Error::new_spanned(
                arg,
                format!("{name} takes `key = value` arguments"),
            ));
        };
        let key = match &*assign.left {
            Expr::Path(path) if path.path.get_ident().is_some() => {
                path.path.get_ident().unwrap().to_string()
            }
            other => {
                return Err(Error::new_spanned(
                    other,
                    format!("{name} takes `key = value` arguments"),
                ));
            }
        };
        if !allowed.contains(&key.as_str()) {
            return Err(Error::new_spanned(
                &assign.left,
                format!(
                    "unknown {name} option `{key}`; expected one of: {}",
                    allowed.join(", ")
                ),
            ));
        }
        if !seen.insert(key.clone()) {
            return Err(Error::new_spanned(
                &assign.left,
                format!("duplicate {name} option `{key}`"),
            ));
        }
        arguments.push((key, &*assign.right));
    }
    Ok(arguments)
}

fn string_literal(expr: &Expr, what: &str) -> Result<syn::LitStr, Error> {
    match expr {
        Expr::Lit(ExprLit {
            lit: Lit::Str(lit), ..
        }) => Ok(lit.clone()),
        other => Err(Error::new_spanned(
            other,
            format!("{what} must be a string literal"),
        )),
    }
}

fn string_literals(expr: &Expr, what: &str) -> Result<Vec<syn::LitStr>, Error> {
    match expr {
        Expr::Array(ExprArray { elems, .. }) => elems
            .iter()
            .map(|elem| string_literal(elem, what))
            .collect(),
        other => Err(Error::new_spanned(
            other,
            format!("{what} must be an array of string literals"),
        )),
    }
}

fn parse_a2a(expr: &Expr) -> Result<ParsedA2a, Error> {
    let Expr::Call(call) = expr else {
        unreachable!("parse_a2a is called on a2a(...) only")
    };
    let mut handler = None;
    let mut accepts = vec![];
    let mut produces = vec![];
    let mut skills = vec![];
    for (key, value) in named_arguments(call, "a2a", &["handler", "accepts", "produces", "skills"])?
    {
        match key.as_str() {
            "handler" => {
                let lit = string_literal(value, "a2a handler")?;
                if lit.value().trim().is_empty() {
                    return Err(Error::new_spanned(lit, "a2a handler must not be empty"));
                }
                handler = Some(lit);
            }
            "accepts" => accepts = string_literals(value, "a2a accepts")?,
            "produces" => produces = string_literals(value, "a2a produces")?,
            _ => skills = parse_a2a_skills(value)?,
        }
    }
    let handler = handler.ok_or_else(|| {
        Error::new_spanned(
            call,
            "a2a requires a handler, such as a2a(handler = \"on_message\")",
        )
    })?;
    Ok(ParsedA2a {
        handler,
        accepts,
        produces,
        skills,
    })
}

fn parse_a2a_skills(expr: &Expr) -> Result<Vec<ParsedA2aSkill>, Error> {
    let Expr::Array(ExprArray { elems, .. }) = expr else {
        return Err(Error::new_spanned(
            expr,
            "a2a skills must be an array of skill(...) entries",
        ));
    };
    elems
        .iter()
        .map(|elem| {
            let Expr::Call(call) = elem else {
                return Err(Error::new_spanned(
                    elem,
                    "each a2a skill must be skill(id = \"...\", name = \"...\", ...)",
                ));
            };
            if !is_call_to(elem, "skill") {
                return Err(Error::new_spanned(
                    &call.func,
                    "each a2a skill must be skill(id = \"...\", name = \"...\", ...)",
                ));
            }
            let mut id = None;
            let mut name = None;
            let mut description = None;
            let mut tags = vec![];
            let mut examples = vec![];
            for (key, value) in named_arguments(
                call,
                "skill",
                &["id", "name", "description", "tags", "examples"],
            )? {
                match key.as_str() {
                    "id" => id = Some(string_literal(value, "skill id")?),
                    "name" => name = Some(string_literal(value, "skill name")?),
                    "description" => {
                        description = Some(string_literal(value, "skill description")?)
                    }
                    "tags" => tags = string_literals(value, "skill tags")?,
                    _ => examples = string_literals(value, "skill examples")?,
                }
            }
            let required = |value: Option<syn::LitStr>, key: &str| {
                value.ok_or_else(|| Error::new_spanned(call, format!("skill requires `{key}`")))
            };
            Ok(ParsedA2aSkill {
                id: required(id, "id")?,
                name: required(name, "name")?,
                description,
                tags,
                examples,
            })
        })
        .collect()
}

struct ParsedHttpMount {
    mount: Option<syn::LitStr>,
    cors: Vec<syn::LitStr>,
    auth: bool,
    phantom_agent: bool,
    agent_id_binding: Option<TokenStream>,
    create_route: Option<syn::LitStr>,
    webhook_suffix: Option<syn::LitStr>,
    static_files: Vec<TokenStream>,
    filesystem_bindings: Vec<TokenStream>,
    file_response_headers: Vec<TokenStream>,
    openapi_provider_method: Option<syn::LitStr>,
}

fn parse_http_expr(expr: &Expr, out: &mut ParsedHttpMount) -> Result<(), Error> {
    if let Expr::Call(call) = expr
        && matches!(&*call.func, Expr::Path(path) if path.path.is_ident("agent_id"))
    {
        let mut source = None;
        let mut seen = std::collections::HashSet::new();
        for arg in &call.args {
            let Expr::Assign(assign) = arg else {
                return Err(Error::new_spanned(arg, "expected path/query = name"));
            };
            let Expr::Path(key) = &*assign.left else {
                return Err(Error::new_spanned(arg, "invalid agent_id option"));
            };
            let key = quote! { #key }.to_string();
            if !seen.insert(key.clone()) {
                return Err(Error::new_spanned(arg, "duplicate agent_id option"));
            }
            match key.as_str() {
                "path" | "query" => {
                    if source.is_some() {
                        return Err(Error::new_spanned(
                            arg,
                            "declare exactly one agent_id source",
                        ));
                    }
                    let Expr::Lit(ExprLit {
                        lit: Lit::Str(name),
                        ..
                    }) = &*assign.right
                    else {
                        return Err(Error::new_spanned(
                            arg,
                            "selector name must be a string literal",
                        ));
                    };
                    if name.value().trim().is_empty() {
                        return Err(Error::new_spanned(name, "selector name must not be empty"));
                    }
                    source = Some((key, name.clone()));
                }
                _ => return Err(Error::new_spanned(arg, "unknown agent_id option")),
            }
        }
        let (source, name) = source
            .ok_or_else(|| Error::new_spanned(expr, "declare exactly one agent_id source"))?;
        let variant = syn::Ident::new(
            if source == "path" { "Path" } else { "Query" },
            proc_macro2::Span::call_site(),
        );
        out.agent_id_binding = Some(quote! {
            golem_rust::golem_agentic::golem::agent::common::AgentIdBinding::#variant(
                golem_rust::golem_agentic::golem::agent::common::AgentIdBindingDetails { name: #name.to_string() }
            )
        });
        return Ok(());
    }
    if let Expr::Assign(assign) = expr
        && let Expr::Path(left) = &*assign.left
        && let Some(ident) = left.path.get_ident()
    {
        match ident.to_string().as_str() {
            "create_route" => {
                let Expr::Lit(ExprLit {
                    lit: Lit::Str(path),
                    ..
                }) = &*assign.right
                else {
                    return Err(Error::new_spanned(
                        &assign.right,
                        "create_route must be a string literal",
                    ));
                };
                for segment in path.value().split('/').skip(1) {
                    if segment.contains(['{', '}'])
                        && segment != "{agent-type}"
                        && segment != "{agent-version}"
                    {
                        return Err(Error::new_spanned(
                            path,
                            "create_route can contain only literals and system variables",
                        ));
                    }
                }
                compile_exposure_mount(path, true)?;
                out.create_route = Some(path.clone());
                return Ok(());
            }
            "static_files" => {
                out.static_files = parse_file_mappings(&assign.right)?;
                return Ok(());
            }
            "filesystem_bindings" => {
                out.filesystem_bindings = parse_file_mappings(&assign.right)?;
                return Ok(());
            }
            "file_response_headers" => {
                out.file_response_headers = parse_file_response_headers(&assign.right)?;
                return Ok(());
            }
            "openapi_provider_method" => {
                if let Expr::Lit(ExprLit {
                    lit: Lit::Str(lit), ..
                }) = &*assign.right
                {
                    out.openapi_provider_method = Some(lit.clone());
                    return Ok(());
                }
                return Err(Error::new_spanned(
                    &assign.right,
                    "openapi_provider_method must be a method name string",
                ));
            }
            "mount" => {
                return if let Expr::Lit(ExprLit {
                    lit: Lit::Str(lit), ..
                }) = &*assign.right
                {
                    out.mount = Some(lit.clone());
                    Ok(())
                } else {
                    Err(Error::new_spanned(
                        &assign.right,
                        "mount must be a string literal",
                    ))
                };
            }
            "webhook_suffix" => {
                return if let Expr::Lit(ExprLit {
                    lit: Lit::Str(lit), ..
                }) = &*assign.right
                {
                    out.webhook_suffix = Some(lit.clone());
                    Ok(())
                } else {
                    Err(Error::new_spanned(
                        &assign.right,
                        "webhook-suffix must be a string literal",
                    ))
                };
            }
            "auth" => {
                return if let Expr::Lit(ExprLit {
                    lit: Lit::Bool(b), ..
                }) = &*assign.right
                {
                    out.auth = b.value;
                    Ok(())
                } else {
                    Err(Error::new_spanned(
                        &assign.right,
                        "auth must be a boolean literal",
                    ))
                };
            }
            "phantom_agent" | "phantom_actor" => {
                return if let Expr::Lit(ExprLit {
                    lit: Lit::Bool(b), ..
                }) = &*assign.right
                {
                    out.phantom_agent = b.value;
                    Ok(())
                } else {
                    Err(Error::new_spanned(
                        &assign.right,
                        "phantom-agent must be a boolean literal",
                    ))
                };
            }
            "cors" => {
                return if let Expr::Array(ExprArray { elems, .. }) = &*assign.right {
                    for elem in elems {
                        if let Expr::Lit(ExprLit {
                            lit: Lit::Str(lit), ..
                        }) = elem
                        {
                            out.cors.push(lit.clone());
                        } else {
                            return Err(Error::new_spanned(
                                elem,
                                "cors entries must be string literals",
                            ));
                        }
                    }
                    Ok(())
                } else {
                    Err(Error::new_spanned(
                        &assign.right,
                        "cors must be an array of string literals",
                    ))
                };
            }
            _ => {}
        }
    }

    Err(Error::new_spanned(
        expr,
        "Unknown agent_definition parameter. Valid parameters are: name, mode, snapshotting, snapshot_kind, mount, agent_id, create_route, auth, phantom_agent, cors, webhook_suffix, static_files, filesystem_bindings, file_response_headers, openapi_provider_method",
    ))
}

fn parse_file_response_headers(expr: &Expr) -> Result<Vec<TokenStream>, Error> {
    let Expr::Array(array) = expr else {
        return Err(Error::new_spanned(
            expr,
            "file_response_headers must be an array of (name, value) string pairs",
        ));
    };
    array
        .elems
        .iter()
        .map(|entry| {
            let Expr::Tuple(pair) = entry else {
                return Err(Error::new_spanned(entry, "expected (name, value)"));
            };
            if pair.elems.len() != 2 {
                return Err(Error::new_spanned(
                    entry,
                    "expected exactly two strings: (name, value)",
                ));
            }
            let mut values = pair.elems.iter().map(|value| match value {
                Expr::Lit(ExprLit {
                    lit: Lit::Str(lit), ..
                }) => Ok(lit),
                _ => Err(Error::new_spanned(
                    value,
                    "header names and values must be string literals",
                )),
            });
            let name = values.next().unwrap()?;
            let value = values.next().unwrap()?;
            Ok(quote! {
                golem_rust::golem_schema::http::wit::wire::FileResponseHeader {
                    name: #name.to_string(), value: #value.to_string(),
                }
            })
        })
        .collect()
}

fn compile_exposure_mount(mount: &syn::LitStr, variables: bool) -> Result<TokenStream, Error> {
    let value = mount.value();
    let path = value
        .strip_prefix('/')
        .ok_or_else(|| Error::new_spanned(mount, "mount must be an absolute path"))?;
    let common = quote! { golem_rust::golem_agentic::golem::agent::common };
    let http = quote! { golem_rust::golem_schema::http::wit::wire };
    let segments = path.split('/').filter(|_| !path.is_empty()).map(|segment| {
        if variables && let Some(name) = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            if name.is_empty() || name.contains(['{', '}', '*']) {
                return Err(Error::new_spanned(mount, "filesystem mount captures must name constructor parameters"));
            }
            let system = match name {
                "agent-type" => Some(quote! { AgentType }),
                "agent-version" => Some(quote! { AgentVersion }),
                _ => None,
            };
            if let Some(system) = system {
                return Ok(quote! { #common::PathSegment::SystemVariable(#common::SystemVariable::#system) });
            }
            return Ok(quote! { #common::PathSegment::Segment(#http::PathSegment::PathVariable(#http::PathVariable { variable_name: #name.to_string() })) });
        }
        let parsed = golem_schema::http::FileMapping::compile(&format!("/{segment}"), "/mount")
            .map_err(|_| Error::new_spanned(mount, "mount contains an unsafe or non-literal path segment"))?;
        match parsed {
            golem_schema::http::FileMapping::Exact(mapping) if mapping.public_path.len() == 1 => {
                let segment = &mapping.public_path[0];
                Ok(quote! { #common::PathSegment::Segment(#http::PathSegment::Literal(#segment.to_string())) })
            },
            _ => Err(Error::new_spanned(mount, "mount cannot contain empty segments or wildcards")),
        }
    }).collect::<Result<Vec<_>, _>>()?;
    Ok(quote! { vec![#(#segments),*] })
}

fn parse_file_mappings(expr: &Expr) -> Result<Vec<TokenStream>, Error> {
    let Expr::Array(array) = expr else {
        return Err(Error::new_spanned(
            expr,
            "file mappings must be an array of (source, target) string pairs",
        ));
    };
    let mut seen = std::collections::HashSet::new();
    array.elems.iter().map(|entry| {
        let Expr::Tuple(pair) = entry else {
            return Err(Error::new_spanned(entry, "expected (source, target)"));
        };
        if pair.elems.len() != 2 { return Err(Error::new_spanned(entry, "expected exactly two strings: (source, target)")); }
        let strings = pair.elems.iter().map(|value| match value {
            Expr::Lit(ExprLit { lit: Lit::Str(lit), .. }) => Ok(lit.value()),
            _ => Err(Error::new_spanned(value, "mapping paths must be string literals")),
        }).collect::<Result<Vec<_>, _>>()?;
        let mapping = golem_schema::http::FileMapping::compile(&strings[0], &strings[1])
            .map_err(|error| Error::new_spanned(entry, format!("invalid file mapping ({error}); use an absolute source and canonical target, with terminal /* and /$1 for subtrees")))?;
        if !seen.insert(mapping.clone()) { return Err(Error::new_spanned(entry, "duplicate compiled source + target mapping; remove this pair")); }
        let http = quote! { golem_rust::golem_schema::http::wit::wire };
        Ok(match mapping {
            golem_schema::http::FileMapping::Exact(golem_schema::http::ExactFileMapping { public_path, file_path }) => quote! {
                #http::FileMapping::Exact(#http::ExactFileMapping {
                    public_path: vec![#(#public_path.to_string()),*], file_path: #file_path.to_string(),
                })
            },
            golem_schema::http::FileMapping::Subtree(golem_schema::http::SubtreeFileMapping { public_prefix, filesystem_root }) => quote! {
                #http::FileMapping::Subtree(#http::SubtreeFileMapping {
                    public_prefix: vec![#(#public_prefix.to_string()),*], filesystem_root: #filesystem_root.to_string(),
                })
            },
        })
    }).collect()
}

fn parse_snapshotting_value(lit: &syn::LitStr) -> Result<Option<TokenStream>, Error> {
    let config = quote! { golem_rust::golem_agentic::golem::agent::common::SnapshottingConfig };
    let value = lit.value();
    match value.as_str() {
        "disabled" => Ok(None),
        "enabled" => Ok(Some(quote! { #config::Default })),
        other => {
            if let Some(inner) = other
                .strip_prefix("periodic(")
                .and_then(|s| s.strip_suffix(')'))
            {
                let duration = inner.parse::<humantime::Duration>().map_err(|e| {
                    Error::new_spanned(
                        lit,
                        format!("invalid duration in periodic(`{}`): {}", inner, e),
                    )
                })?;
                let nanos: u64 = duration.as_nanos() as u64;
                Ok(Some(quote! { #config::Periodic(#nanos) }))
            } else if let Some(inner) = other
                .strip_prefix("every(")
                .and_then(|s| s.strip_suffix(')'))
            {
                let count: u16 = inner.parse().map_err(|_| {
                    Error::new_spanned(
                        lit,
                        format!("invalid count in every(`{}`), expected a u16 value", inner),
                    )
                })?;
                Ok(Some(quote! { #config::EveryNInvocation(#count) }))
            } else {
                Err(Error::new_spanned(
                    lit,
                    format!(
                        "invalid snapshotting value `{}`. Valid values are: disabled, enabled, periodic(<duration>), every(<count>)",
                        other
                    ),
                ))
            }
        }
    }
}

fn parse_snapshot_kind_value(lit: &syn::LitStr) -> Result<TokenStream, Error> {
    let kind = quote! { golem_rust::golem_agentic::golem::agent::common::SnapshotKind };
    match lit.value().as_str() {
        "application" => Ok(quote! { #kind::Application }),
        "runtime-image" => Ok(quote! { #kind::RuntimeImage }),
        other => Err(Error::new_spanned(
            lit,
            format!(
                "invalid snapshot_kind value `{other}`. Valid values are: application, runtime-image"
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use test_r::test;

    #[test]
    fn agent_id_options_and_restrictions() {
        for (attrs, variant) in [
            (
                quote! { mount = "/c/{instance}", agent_id(path = "instance"), create_route = "/c" },
                "Path",
            ),
            (
                quote! { mount = "/c/{instance}", agent_id(path = "instance"), filesystem_bindings = [("/*", "/public/$1")] },
                "Path",
            ),
            (
                quote! { mount = "/c", agent_id(query = "instance"), create_route = "/{agent-type}/create" },
                "Query",
            ),
            (
                quote! { mount = "/c", agent_id(query = "instance"), filesystem_bindings = [("/*", "/public/$1")] },
                "Query",
            ),
        ] {
            let parsed =
                parse_agent_definition_attributes(attrs, AgentDefinitionKind::Regular).unwrap();
            let tokens = parsed.http_mount.unwrap().to_string();
            assert!(
                tokens.contains(&format!("AgentIdBinding :: {variant}")),
                "{tokens}"
            );
            assert!(!tokens.contains("optional"), "{tokens}");
            assert!(tokens.contains("mount . agent_id_binding"), "{tokens}");
            assert!(tokens.contains("mount . create_route"), "{tokens}");
        }
        for attrs in [
            quote! { mount = "/c", agent_id() },
            quote! { mount = "/c", agent_id(query = "") },
            quote! { mount = "/c", agent_id(path = "a", query = "b") },
            quote! { mount = "/c", agent_id(query = "a", optional = true) },
            quote! { mount = "/c", agent_id(query = "a"), agent_id(query = "b") },
            quote! { ephemeral, mount = "/c", agent_id(query = "a") },
            quote! { agent_id(query = "a") },
            quote! { mount = "/c", phantom_agent = true, agent_id(query = "a") },
            quote! { mount = "/c", create_route = "/c/create" },
            quote! { mount = "/c", agent_id(query = "a"), create_route = "/c/{a}" },
            quote! { mount = "/c", agent_id(query = "a"), create_route = "/c/{*rest}" },
            quote! { mount = "/c", agent_id(query = "a"), create_route = "/c?x=1" },
            quote! { mount = "/c", agent_id(query = "a"), create_route = "c" },
            quote! { mount = "/c", agent_id(query = "a"), create_route = 1 },
        ] {
            assert!(
                parse_agent_definition_attributes(attrs, AgentDefinitionKind::Regular).is_err()
            );
        }
        assert!(
            parse_agent_definition_attributes(
                quote! { ephemeral, mount = "/c", agent_id(query = "a") },
                AgentDefinitionKind::HttpRouter
            )
            .is_err()
        );
    }

    #[test]
    fn mapping_corpus_emits_structural_metadata_in_order() {
        let corpus: Value = serde_json::from_str(include_str!(
            "../../../golem-service-base/tests/fixtures/http-handlers/corpus.json"
        ))
        .unwrap();
        for case in corpus["cases"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["suite"] == "mapping")
        {
            let pairs = case["input"]["mappings"]
                .as_array()
                .unwrap()
                .iter()
                .map(|pair| {
                    let source = pair[0].as_str().unwrap();
                    let target = pair[1].as_str().unwrap();
                    quote! { (#source, #target) }
                });
            let expression = syn::parse2(quote! { [#(#pairs),*] }).unwrap();
            let actual = parse_file_mappings(&expression);
            if case["expect"].get("error").is_some() {
                assert!(actual.is_err(), "{}", case["id"]);
                continue;
            }
            let actual = actual.unwrap();
            let expected = case["expect"]["compiled"].as_array().unwrap();
            assert_eq!(actual.len(), expected.len(), "{}", case["id"]);
            for (actual, expected) in actual.iter().zip(expected) {
                let (variant, record, segments_key, target_key) = if expected.get("Exact").is_some()
                {
                    ("Exact", "ExactFileMapping", "public_path", "file_path")
                } else {
                    (
                        "Subtree",
                        "SubtreeFileMapping",
                        "public_prefix",
                        "filesystem_root",
                    )
                };
                let variant_ident = syn::Ident::new(variant, proc_macro2::Span::call_site());
                let record_ident = syn::Ident::new(record, proc_macro2::Span::call_site());
                let segments_ident = syn::Ident::new(segments_key, proc_macro2::Span::call_site());
                let target_ident = syn::Ident::new(target_key, proc_macro2::Span::call_site());
                let segments = expected[variant][segments_key]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap());
                let target = expected[variant][target_key].as_str().unwrap();
                let expected = quote! { golem_rust::golem_schema::http::wit::wire::FileMapping::#variant_ident(
                    golem_rust::golem_schema::http::wit::wire::#record_ident {
                        #segments_ident: vec![#(#segments.to_string()),*], #target_ident: #target.to_string(),
                    }
                ) };
                assert_eq!(actual.to_string(), expected.to_string(), "{}", case["id"]);
            }
        }
    }

    #[test]
    fn exposure_mount_and_owner_diagnostics() {
        for (kind, attrs) in [
            (AgentDefinitionKind::HttpRouter, quote! { mount = "/" }),
            (
                AgentDefinitionKind::HttpRouter,
                quote! { ephemeral, mount = "/", snapshotting = "enabled" },
            ),
            (
                AgentDefinitionKind::HttpRouter,
                quote! { ephemeral, mount = "/{id}" },
            ),
            (
                AgentDefinitionKind::Regular,
                quote! { ephemeral, mount = "/files", filesystem_bindings = [("/*", "/public/$1")] },
            ),
            (
                AgentDefinitionKind::Regular,
                quote! { phantom_agent = true, mount = "/files", filesystem_bindings = [("/*", "/public/$1")] },
            ),
            (
                AgentDefinitionKind::Regular,
                quote! { mount = "/files//", filesystem_bindings = [("/*", "/public/$1")] },
            ),
            (
                AgentDefinitionKind::Regular,
                quote! { mount = "/files/*", filesystem_bindings = [("/*", "/public/$1")] },
            ),
            (
                AgentDefinitionKind::Regular,
                quote! { mount = "/", filesystem_bindings = [("/*", "/a/$1")], filesystem_bindings = [] },
            ),
        ] {
            assert!(
                parse_agent_definition_attributes(attrs.clone(), kind).is_err(),
                "{attrs}"
            );
        }
        let mount: syn::LitStr = syn::parse_quote!("/%66iles/{id}");
        let compiled = compile_exposure_mount(&mount, true).unwrap().to_string();
        assert!(compiled.contains("\"files\""));
        assert!(!compiled.contains("%66"));
    }

    #[test]
    fn agents_are_concurrent_unless_they_are_serial() {
        for attrs in [
            quote! { serial },
            quote! { serial = true },
            quote! { ephemeral, serial },
        ] {
            let parsed =
                parse_agent_definition_attributes(attrs.clone(), AgentDefinitionKind::Regular)
                    .unwrap_or_else(|error| panic!("{attrs}: {error}"));
            assert!(parsed.serial, "{attrs}");
        }
        for attrs in [
            quote! {},
            quote! { durable },
            quote! { ephemeral },
            quote! { serial = false },
            quote! { ephemeral, serial = false },
        ] {
            let parsed =
                parse_agent_definition_attributes(attrs.clone(), AgentDefinitionKind::Regular)
                    .unwrap_or_else(|error| panic!("{attrs}: {error}"));
            assert!(!parsed.serial, "{attrs}");
        }
        for attrs in [
            quote! { serial = "true" },
            quote! { serial = false, serial = true },
            quote! { serial, serial = true },
        ] {
            assert!(
                parse_agent_definition_attributes(attrs.clone(), AgentDefinitionKind::Regular)
                    .is_err(),
                "{attrs}"
            );
        }
    }

    #[test]
    fn public_agent_definition_rejects_kind() {
        let error = parse_agent_definition_attributes(
            quote! { kind = "http-router" },
            AgentDefinitionKind::Regular,
        )
        .err()
        .expect("kind must not be publicly settable");
        assert!(
            error
                .to_string()
                .contains("Unknown agent_definition parameter")
        );
    }

    #[test]
    fn phantom_actor_option_shares_duplicate_detection() {
        let error = parse_agent_definition_attributes(
            quote! { phantom_agent = true, phantom_actor = true },
            AgentDefinitionKind::Regular,
        )
        .err()
        .expect("synonymous options must be duplicates");
        assert!(error.to_string().contains("duplicate agent option"));
    }

    #[test]
    fn file_response_headers_are_ordered_string_pairs() {
        let expression: Expr = syn::parse_quote!([
            ("content-security-policy", "default-src 'self'"),
            ("referrer-policy", "same-origin")
        ]);
        let headers = parse_file_response_headers(&expression).unwrap();
        assert_eq!(headers.len(), 2);
        assert!(
            headers[0]
                .to_string()
                .contains("\"content-security-policy\"")
        );
        assert!(headers[0].to_string().contains("\"default-src 'self'\""));
        assert!(headers[1].to_string().contains("\"referrer-policy\""));
        assert!(headers[1].to_string().contains("\"same-origin\""));

        for invalid in [
            quote! { file_response_headers = ["content-security-policy"] },
            quote! { file_response_headers = [("content-security-policy", 1)] },
            quote! { file_response_headers = [("content-security-policy", "default-src 'self'")] },
        ] {
            assert!(
                parse_agent_definition_attributes(invalid, AgentDefinitionKind::Regular).is_err()
            );
        }
    }
}

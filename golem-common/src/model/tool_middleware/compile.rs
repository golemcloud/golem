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

use crate::model::agent::AgentTypeName;
use crate::model::component::{ComponentId, ComponentName, ComponentPackageMetadata};
use crate::model::deployment::DeploymentRevision;
use crate::model::tool::{
    CompiledToolBinding, SecretKeyScope, ToolBindingInput, ToolBindingOwner, ToolName,
    ToolRegistration, ToolSource,
};
use crate::model::tool_middleware::{
    CompiledToolDeclarationMiddlewareChain, CompiledToolMiddlewareChain,
    CompiledToolMiddlewareOccurrence, RegisteredToolMiddleware, ToolMiddlewareInstallation,
    ToolMiddlewareMergeMode, ToolMiddlewareSource,
};
use crate::schema::tool::compatibility::{ToolCompatibilityMode, compile_tool_compatibility};
use crate::schema::tool::validation::{validate_tool, validate_tool_middleware};
use crate::schema::tool::{ErrorCase, Tool, ToolMiddlewareScope};
use crate::schema::validation::is_equivalent_cross_graph;
use crate::schema::{SchemaGraph, SchemaType, SchemaTypeDef, TypeId, TypedSchemaValue};
use golem_schema::schema::render::from_untrusted_json_value;
use golem_schema::schema::validation::validate_value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolMiddlewareCompileDiagnostic {
    pub agent_type_name: Option<AgentTypeName>,
    pub tool_name: Option<ToolName>,
    pub middleware_name: Option<String>,
    pub message: String,
}

/// The middleware chains of a deployment: one per declaration. A caller reaches a declaration
/// through the declaration's chain, so the deployment compiles no per-caller chains.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledToolMiddlewareChains {
    pub declaration_chains: BTreeMap<ToolName, CompiledToolDeclarationMiddlewareChain>,
    pub warnings: Vec<ToolMiddlewareCompileDiagnostic>,
    pub errors: Vec<ToolMiddlewareCompileDiagnostic>,
}

/// The middleware chain of one owner's binding to a dynamically resolved tool.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledOwnerToolMiddlewareChain {
    pub chain: Option<CompiledToolMiddlewareChain>,
    pub warnings: Vec<ToolMiddlewareCompileDiagnostic>,
    pub errors: Vec<ToolMiddlewareCompileDiagnostic>,
}

struct ChainCompileContext<'a> {
    owner: Option<&'a ToolBindingOwner>,
    tool_name: &'a ToolName,
    package_tool: Option<(&'a str, &'a ToolName)>,
    config_keys_readable: &'a crate::model::tool::ConfigKeyScope,
    secret_keys_readable: &'a crate::model::tool::SecretKeyScope,
    secret_keys_revealable: &'a crate::model::tool::SecretKeyScope,
}

impl<'a> From<&'a CompiledToolBinding> for ChainCompileContext<'a> {
    fn from(binding: &'a CompiledToolBinding) -> Self {
        Self {
            owner: Some(&binding.owner),
            tool_name: &binding.tool_name,
            package_tool: None,
            config_keys_readable: &binding.config_keys_readable,
            secret_keys_readable: &binding.secret_keys_readable,
            secret_keys_revealable: &binding.secret_keys_revealable,
        }
    }
}

#[derive(Clone)]
struct CompiledMiddleware {
    effective_definition: Tool,
    occurrences: Vec<CompiledToolMiddlewareOccurrence>,
}

impl CompiledMiddleware {
    fn for_owner(
        self,
        deployment_revision: DeploymentRevision,
        tool_name: ToolName,
        owner: ToolBindingOwner,
    ) -> CompiledToolMiddlewareChain {
        CompiledToolMiddlewareChain {
            deployment_revision,
            owner,
            tool_name,
            effective_definition: self.effective_definition,
            occurrences: self.occurrences,
        }
    }
}

/// Compiles one chain against a tool definition discovered after deployment.
///
/// Unlike the bulk deployment compiler this entry point does not require a synthetic registered
/// tool. The caller supplies the activation binding that owns authority scopes, while the actual
/// discovered definition is used for every compatibility and presentation decision.
#[allow(clippy::too_many_arguments)]
pub fn compile_tool_middleware_chain(
    deployment_revision: DeploymentRevision,
    tool: &Tool,
    binding: &CompiledToolBinding,
    middleware_registrations: &[RegisteredToolMiddleware],
    environment_wide_installations: &[ToolMiddlewareInstallation],
    environment_binding: Option<&ToolBindingInput>,
    owner_binding: Option<&ToolBindingInput>,
    compatibility_mode: ToolCompatibilityMode,
) -> CompiledOwnerToolMiddlewareChain {
    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    let context = ChainCompileContext::from(binding);
    let chain = compile_one_chain(
        tool,
        &context,
        middleware_registrations,
        environment_wide_installations,
        environment_binding,
        owner_binding,
        &BTreeMap::new(),
        compatibility_mode,
        &mut warnings,
        &mut errors,
    );
    CompiledOwnerToolMiddlewareChain {
        chain: chain.map(|chain| {
            chain.for_owner(
                deployment_revision,
                binding.tool_name.clone(),
                binding.owner.clone(),
            )
        }),
        warnings,
        errors,
    }
}

/// Purely compiles pinned middleware chains. It performs no repository access and has no
/// deployment side effects.
#[allow(clippy::too_many_arguments)]
pub fn compile_tool_middleware_chains(
    deployment_revision: DeploymentRevision,
    registered_tools: &[ToolRegistration],
    tool_bindings: &[CompiledToolBinding],
    middleware_registrations: &[RegisteredToolMiddleware],
    environment_wide_installations: &[ToolMiddlewareInstallation],
    environment_tool_bindings: &BTreeMap<ToolName, ToolBindingInput>,
    agent_tool_binding_inputs: &BTreeMap<AgentTypeName, BTreeMap<ToolName, ToolBindingInput>>,
    _component_names: &BTreeMap<ComponentId, ComponentName>,
    component_packages: &BTreeMap<ComponentId, &ComponentPackageMetadata>,
    compatibility_mode: ToolCompatibilityMode,
) -> CompiledToolMiddlewareChains {
    let tools = registered_tools
        .iter()
        .map(|tool| (tool.name.clone(), tool))
        .collect::<BTreeMap<_, _>>();
    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    let mut declaration_chains = BTreeMap::new();
    let mut invalid_registry = false;

    // Releases are durable inputs and cannot be assumed to have passed the current validator.
    // Validate the complete registries once, including entries not selected by a binding.
    for tool in registered_tools {
        if let Err(validation_errors) = validate_tool(&tool.definition) {
            invalid_registry = true;
            let descriptor = match tool.definition.name() {
                Some(name) => format!("invalid registered tool descriptor `{name}`"),
                None => "invalid registered tool descriptor".to_string(),
            };
            for error in validation_errors {
                errors.push(global_diagnostic(None, format!("{descriptor}: {error}")));
            }
        }
    }
    for middleware in middleware_registrations {
        if let Err(validation_errors) = validate_tool_middleware(&middleware.definition) {
            invalid_registry = true;
            for error in validation_errors {
                errors.push(global_diagnostic(
                    Some(middleware.definition.name.clone()),
                    format!("invalid registered middleware descriptor: {error}"),
                ));
            }
        }
    }
    let mut identities = BTreeMap::<&str, &str>::new();
    for middleware in middleware_registrations {
        for identity in std::iter::once(middleware.definition.name.as_str())
            .chain(middleware.definition.aliases.iter().map(String::as_str))
        {
            if let Some(first) = identities.insert(identity, &middleware.definition.name) {
                invalid_registry = true;
                errors.push(global_diagnostic(
                    Some(middleware.definition.name.clone()),
                    format!(
                        "duplicate middleware registry identity `{identity}` (also registered by `{first}`)"
                    ),
                ));
            }
        }
    }

    if invalid_registry {
        return CompiledToolMiddlewareChains {
            declaration_chains,
            warnings,
            errors,
        };
    }

    // Bindings are already filtered to activations that can produce chains. Installed
    // middleware outside that set is still deployment configuration and must not evade
    // parameter validation merely because no compiled tool binding currently selects it.
    if tool_bindings.is_empty() && registered_tools.is_empty() {
        validate_unselected_parameters(
            environment_wide_installations,
            middleware_registrations,
            true,
            None,
            None,
            &mut errors,
        );
    }
    for (tool_name, binding) in environment_tool_bindings {
        if tools.contains_key(tool_name) {
            continue;
        }
        if !tool_bindings
            .iter()
            .filter(|item| &item.tool_name == tool_name)
            .any(|item| {
                let owner_binding = match &item.owner {
                    ToolBindingOwner::AgentType { agent_type_name } => agent_tool_binding_inputs
                        .get(agent_type_name)
                        .and_then(|bindings| bindings.get(tool_name)),
                    ToolBindingOwner::ComponentBaseline { .. } | ToolBindingOwner::Declaration => {
                        None
                    }
                };
                owner_binding.is_none_or(|binding| {
                    binding.middleware.is_none()
                        || binding.middleware_merge_mode.unwrap_or_default()
                            != ToolMiddlewareMergeMode::Replace
                })
            })
        {
            validate_unselected_parameters(
                binding.middleware.as_deref().unwrap_or_default(),
                middleware_registrations,
                false,
                None,
                Some(tool_name),
                &mut errors,
            );
        }
    }
    for (agent_type_name, bindings) in agent_tool_binding_inputs {
        for (tool_name, binding) in bindings {
            if tools.contains_key(tool_name) {
                errors.push(ToolMiddlewareCompileDiagnostic {
                    agent_type_name: Some(agent_type_name.clone()),
                    tool_name: Some(tool_name.clone()),
                    middleware_name: None,
                    message: format!("caller middleware cannot override declaration `{tool_name}`"),
                });
                continue;
            }
            if !tool_bindings.iter().any(|item| {
                matches!(
                    &item.owner,
                    ToolBindingOwner::AgentType { agent_type_name: owner }
                        if owner == agent_type_name
                ) && &item.tool_name == tool_name
            }) {
                validate_unselected_parameters(
                    binding.middleware.as_deref().unwrap_or_default(),
                    middleware_registrations,
                    false,
                    Some(agent_type_name),
                    Some(tool_name),
                    &mut errors,
                );
            }
        }
    }

    for binding in tool_bindings {
        if !tools.contains_key(&binding.tool_name) {
            errors.push(diagnostic(
                &ChainCompileContext::from(binding),
                None,
                "compiled binding has no registered leaf tool",
            ));
        }
    }
    for tool in registered_tools {
        let policy = &tool.configuration.binding;
        let mut context = ChainCompileContext {
            owner: None,
            tool_name: &tool.name,
            package_tool: None,
            config_keys_readable: &policy.config_keys_readable,
            secret_keys_readable: &policy.secret_keys_readable,
            secret_keys_revealable: &policy.secret_keys_revealable,
        };
        if tool.release_id.is_none()
            && let ToolSource::Component { component_id, .. } = &tool.source
            && let Some(package) = component_packages.get(component_id)
            && let Some(source_name) = tool
                .definition
                .name()
                .and_then(|name| ToolName::try_from(name).ok())
            && let Some(published) = package.tool_guest_names.get(&source_name)
        {
            context.package_tool = Some((&package.package_digest, published));
        }
        if let Some(chain) = compile_one_chain(
            &tool.definition,
            &context,
            middleware_registrations,
            environment_wide_installations,
            None,
            Some(policy),
            component_packages,
            compatibility_mode,
            &mut warnings,
            &mut errors,
        ) {
            declaration_chains.insert(
                tool.name.clone(),
                CompiledToolDeclarationMiddlewareChain {
                    deployment_revision,
                    tool_name: tool.name.clone(),
                    effective_definition: chain.effective_definition,
                    occurrences: chain.occurrences,
                },
            );
        }
    }
    CompiledToolMiddlewareChains {
        declaration_chains,
        warnings,
        errors,
    }
}

#[allow(clippy::too_many_arguments)]
fn compile_one_chain(
    tool: &Tool,
    binding: &ChainCompileContext<'_>,
    middleware_registrations: &[RegisteredToolMiddleware],
    environment_wide_installations: &[ToolMiddlewareInstallation],
    environment: Option<&ToolBindingInput>,
    owner_binding: Option<&ToolBindingInput>,
    component_packages: &BTreeMap<ComponentId, &ComponentPackageMetadata>,
    compatibility_mode: ToolCompatibilityMode,
    warnings: &mut Vec<ToolMiddlewareCompileDiagnostic>,
    errors: &mut Vec<ToolMiddlewareCompileDiagnostic>,
) -> Option<CompiledMiddleware> {
    let per_tool = effective_installations(environment, owner_binding);
    let mut resolved = Vec::new();
    let mut valid = true;
    for (installation, environment_wide) in environment_wide_installations
        .iter()
        .map(|i| (i, true))
        .chain(per_tool.iter().map(|i| (i, false)))
    {
        match resolve_registration(installation, middleware_registrations, environment_wide) {
            Ok(registration) => resolved.push((installation, registration)),
            Err(message) => {
                errors.push(diagnostic(
                    binding,
                    Some(installation.name.to_string()),
                    message,
                ));
                valid = false;
            }
        }
    }
    if !valid {
        return None;
    }

    let environment_wide_count = environment_wide_installations.len();
    let mut effective = tool.clone();
    let mut compiled_reversed = Vec::with_capacity(resolved.len());
    for (occurrence_index, (installation, registration)) in resolved.iter().enumerate().rev() {
        let next = effective.clone();
        let parameters = match compile_parameters(installation, registration) {
            Ok(parameters) => Some(parameters),
            Err(message) => {
                errors.push(diagnostic(
                    binding,
                    Some(installation.name.to_string()),
                    format!("occurrence {} parameters: {message}", occurrence_index + 1),
                ));
                valid = false;
                None
            }
        };
        let (expected, presented, compatibility, next_effective) = match &registration
            .definition
            .scope
        {
            ToolMiddlewareScope::Universal => (None, None, None, next.clone()),
            ToolMiddlewareScope::Monomorphic(scope) => {
                let mut expected = scope.expected.clone();
                let mut presented = scope.presented.clone();
                // The archive descriptor has no target identity. Use the resolved sources of
                // this binding and occurrence, without changing the shared registration.
                if let Some((digest, published)) = binding.package_tool
                    && registration.release_id.is_none()
                    && let ToolMiddlewareSource::Component { component_id, .. } =
                        &registration.source
                    && component_packages
                        .get(component_id)
                        .is_some_and(|package| package.package_digest == digest)
                    && next.name() == Some(binding.tool_name.as_str())
                    && let Some(expected) = &mut expected
                    && expected.name() == Some(published.as_str())
                {
                    expected.commands.nodes[0].name = binding.tool_name.to_string();
                    if presented.name() == Some(published.as_str()) {
                        presented.commands.nodes[0].name = binding.tool_name.to_string();
                    }
                }
                let compatibility = match &expected {
                    Some(expected) => {
                        match compile_tool_compatibility(expected, &next, compatibility_mode) {
                            Ok(compiled) => {
                                for warning in &compiled.warnings {
                                    warnings.push(diagnostic(
                                            binding,
                                            Some(installation.name.to_string()),
                                            format!(
                                                "{}: input `{}` is discarded before invoking the next tool",
                                                warning.path, warning.name
                                            ),
                                        ));
                                }
                                Some(compiled)
                            }
                            Err(es) => {
                                for error in es {
                                    errors.push(diagnostic(
                                        binding,
                                        Some(installation.name.to_string()),
                                        format!("{}: {}", error.path, error.message),
                                    ));
                                }
                                valid = false;
                                None
                            }
                        }
                    }
                    None => None,
                };
                let synthesized =
                    match synthesize_effective_definition(&presented, expected.as_ref(), &next) {
                        Ok(tool) => tool,
                        Err(message) => {
                            errors.push(diagnostic(
                                binding,
                                Some(installation.name.to_string()),
                                message,
                            ));
                            valid = false;
                            presented.clone()
                        }
                    };
                (expected, Some(presented), compatibility, synthesized)
            }
        };
        effective = next_effective;
        let Some(parameters) = parameters else {
            continue;
        };
        let requested_readable = installation
            .secret_keys_readable
            .clone()
            .unwrap_or(SecretKeyScope::All);
        let requested_revealable = installation
            .secret_keys_revealable
            .clone()
            .unwrap_or(SecretKeyScope::All);
        if matches!(&requested_readable, SecretKeyScope::Keys(_))
            && !requested_readable.is_subset_of(binding.secret_keys_readable)
        {
            warnings.push(diagnostic(
                binding,
                Some(installation.name.to_string()),
                format!(
                    "occurrence {} readable secret selector contains keys outside the enclosing binding scope; unavailable keys were removed",
                    occurrence_index + 1
                ),
            ));
        }
        if matches!(&requested_revealable, SecretKeyScope::Keys(_))
            && !requested_revealable.is_subset_of(binding.secret_keys_revealable)
        {
            warnings.push(diagnostic(
                binding,
                Some(installation.name.to_string()),
                format!(
                    "occurrence {} revealable secret selector contains keys outside the enclosing binding scope; unavailable keys were removed",
                    occurrence_index + 1
                ),
            ));
        }
        let secret_keys_readable = binding
            .secret_keys_readable
            .intersection(&requested_readable);
        let candidate_revealable = binding
            .secret_keys_revealable
            .intersection(&requested_revealable);
        if !candidate_revealable.is_subset_of(&secret_keys_readable) {
            warnings.push(diagnostic(
                binding,
                Some(installation.name.to_string()),
                format!(
                    "occurrence {} revealable secret scope was reduced by its readable scope",
                    occurrence_index + 1
                ),
            ));
        }
        let secret_keys_revealable = candidate_revealable.intersection(&secret_keys_readable);
        compiled_reversed.push(CompiledToolMiddlewareOccurrence {
            middleware: (*registration).clone(),
            parameters,
            provision: registration.provision.clone(),
            config_keys_readable: binding.config_keys_readable.clone(),
            secret_keys_readable,
            secret_keys_revealable,
            filesystem_access: installation.filesystem_access,
            expected_definition: expected,
            presented_definition: presented,
            next_effective_definition: next,
            compatibility,
        });
    }
    if !valid {
        return None;
    }
    compiled_reversed.reverse();
    debug_assert_eq!(
        compiled_reversed.len(),
        environment_wide_count + per_tool.len()
    );
    Some(CompiledMiddleware {
        effective_definition: effective,
        occurrences: compiled_reversed,
    })
}

/// Compiles presentation metadata for a dynamically discovered tool without requiring registry
/// identity fields that do not exist in a discovery observation.
#[allow(clippy::too_many_arguments)]
pub fn compile_discovered_tool_middleware_chain(
    deployment_revision: DeploymentRevision,
    tool: &Tool,
    owner: &ToolBindingOwner,
    tool_name: &ToolName,
    config_keys_readable: &crate::model::tool::ConfigKeyScope,
    secret_keys_readable: &crate::model::tool::SecretKeyScope,
    secret_keys_revealable: &crate::model::tool::SecretKeyScope,
    middleware_registrations: &[RegisteredToolMiddleware],
    environment_wide_installations: &[ToolMiddlewareInstallation],
    environment_binding: Option<&ToolBindingInput>,
    owner_binding: Option<&ToolBindingInput>,
    compatibility_mode: ToolCompatibilityMode,
) -> CompiledOwnerToolMiddlewareChain {
    let context = ChainCompileContext {
        owner: Some(owner),
        tool_name,
        package_tool: None,
        config_keys_readable,
        secret_keys_readable,
        secret_keys_revealable,
    };
    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    let chain = compile_one_chain(
        tool,
        &context,
        middleware_registrations,
        environment_wide_installations,
        environment_binding,
        owner_binding,
        &BTreeMap::new(),
        compatibility_mode,
        &mut warnings,
        &mut errors,
    );
    CompiledOwnerToolMiddlewareChain {
        chain: chain
            .map(|chain| chain.for_owner(deployment_revision, tool_name.clone(), owner.clone())),
        warnings,
        errors,
    }
}

fn compile_parameters(
    installation: &ToolMiddlewareInstallation,
    registration: &RegisteredToolMiddleware,
) -> Result<TypedSchemaValue, String> {
    let graph = &registration.definition.parameter_schema;
    let value = from_untrusted_json_value(graph, &graph.root, &installation.parameters.0)
        .map_err(|error| error.to_string())?;
    validate_value(graph, &graph.root, &value).map_err(|errors| {
        errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    Ok(TypedSchemaValue::new(graph.clone(), value))
}

fn validate_unselected_parameters(
    installations: &[ToolMiddlewareInstallation],
    registrations: &[RegisteredToolMiddleware],
    environment_wide: bool,
    agent_type_name: Option<&AgentTypeName>,
    tool_name: Option<&ToolName>,
    errors: &mut Vec<ToolMiddlewareCompileDiagnostic>,
) {
    for (index, installation) in installations.iter().enumerate() {
        let message = match resolve_registration(installation, registrations, environment_wide) {
            Ok(registration) => compile_parameters(installation, registration)
                .err()
                .map(|message| format!("occurrence {} parameters: {message}", index + 1)),
            Err(message) => Some(message),
        };
        let Some(message) = message else { continue };
        errors.push(ToolMiddlewareCompileDiagnostic {
            agent_type_name: agent_type_name.cloned(),
            tool_name: tool_name.cloned(),
            middleware_name: Some(installation.name.to_string()),
            message,
        });
    }
}

pub fn effective_installations(
    environment: Option<&ToolBindingInput>,
    owner: Option<&ToolBindingInput>,
) -> Vec<ToolMiddlewareInstallation> {
    let environment = environment
        .and_then(|b| b.middleware.as_ref())
        .cloned()
        .unwrap_or_default();
    let Some(owner_binding) = owner else {
        return environment;
    };
    let Some(owner_installations) = &owner_binding.middleware else {
        return environment;
    };
    match owner_binding.middleware_merge_mode.unwrap_or_default() {
        ToolMiddlewareMergeMode::Prepend => owner_installations
            .iter()
            .chain(&environment)
            .cloned()
            .collect(),
        ToolMiddlewareMergeMode::Append => environment
            .iter()
            .chain(owner_installations)
            .cloned()
            .collect(),
        ToolMiddlewareMergeMode::Replace => owner_installations.clone(),
    }
}

/// The outer command presentation, independent of the leaf tool's discovered schema.
/// Compatibility and parameter compilation still belong to full activation resolution.
pub fn tool_middleware_command_presentation<'a>(
    registrations: &'a [RegisteredToolMiddleware],
    environment_wide: &[ToolMiddlewareInstallation],
    environment_binding: Option<&ToolBindingInput>,
    owner_binding: Option<&ToolBindingInput>,
) -> Result<Option<&'a Tool>, String> {
    let per_tool = effective_installations(environment_binding, owner_binding);
    let mut presented = None;
    for (installation, environment_wide) in environment_wide
        .iter()
        .map(|installation| (installation, true))
        .chain(per_tool.iter().map(|installation| (installation, false)))
    {
        let registration = resolve_registration(installation, registrations, environment_wide)?;
        if presented.is_none()
            && let ToolMiddlewareScope::Monomorphic(scope) = &registration.definition.scope
        {
            presented = Some(&scope.presented);
        }
    }
    Ok(presented)
}

fn resolve_registration<'a>(
    installation: &ToolMiddlewareInstallation,
    registrations: &'a [RegisteredToolMiddleware],
    environment_wide: bool,
) -> Result<&'a RegisteredToolMiddleware, String> {
    let matches = registrations
        .iter()
        .filter(|r| {
            r.definition.name == installation.name.as_str()
                || r.definition
                    .aliases
                    .iter()
                    .any(|a| a == installation.name.as_str())
        })
        .collect::<Vec<_>>();
    let [registration] = matches.as_slice() else {
        return Err(if matches.is_empty() {
            "unresolved middleware name"
        } else {
            "duplicate middleware name"
        }
        .to_string());
    };
    if installation
        .version
        .as_ref()
        .is_some_and(|v| v != &registration.definition.version)
    {
        return Err(format!(
            "requested version does not match definition version {}",
            registration.definition.version
        ));
    }
    if installation
        .account
        .as_ref()
        .is_some_and(|a| a != &registration.owner_account_email)
    {
        return Err(format!(
            "requested account does not match owner {}",
            registration.owner_account_email
        ));
    }
    if environment_wide
        && matches!(
            registration.definition.scope,
            ToolMiddlewareScope::Monomorphic(_)
        )
    {
        return Err(
            "monomorphic middleware cannot be installed in the environment-wide middleware list; install it on a tool binding"
                .to_string(),
        );
    }
    Ok(registration)
}

pub fn synthesize_effective_definition(
    presented: &Tool,
    expected: Option<&Tool>,
    next: &Tool,
) -> Result<Tool, String> {
    let mut result = presented.clone();
    let expected_known = expected.map(command_errors).unwrap_or_default();
    let next_errors = command_errors(next);
    let mut candidates = BTreeMap::<String, ErrorCase>::new();
    for (path, next_cases) in &next_errors {
        let known = expected_known.get(path);
        for inherited in next_cases {
            if known.is_some_and(|known| known.iter().any(|item| item.name == inherited.name)) {
                continue;
            }
            if let Some(existing) = candidates.get(&inherited.name) {
                if !equivalent_error_case(existing, &next.schema, inherited, &next.schema) {
                    return Err(format!(
                        "inherited error `{}` has different payload schemas in callable next commands",
                        inherited.name
                    ));
                }
            } else {
                candidates.insert(inherited.name.clone(), inherited.clone());
            }
        }
    }
    let mut imported_ids = BTreeMap::new();
    let paths = command_nodes(&result);
    let presented_schema = result.schema.clone();
    // A presented command may invoke any next command. Conservatively expose every unknown error
    // at every outward command so callers can handle the complete vocabulary.
    for index in paths.values() {
        let Some(body) = result.commands.nodes[*index].body.as_mut() else {
            continue;
        };
        for inherited in candidates.values() {
            if let Some(existing) = body
                .errors
                .iter()
                .find(|error| error.name == inherited.name)
            {
                if !equivalent_error_case(existing, &presented_schema, inherited, &next.schema) {
                    return Err(format!(
                        "inherited error `{}` collides with a different payload schema",
                        inherited.name
                    ));
                }
            } else {
                let mut inherited = inherited.clone();
                if let Some(payload) = inherited.payload.as_mut() {
                    import_reachable_type(
                        payload,
                        &next.schema,
                        &mut result.schema,
                        &mut imported_ids,
                    )?;
                }
                body.errors.push(inherited);
            }
        }
    }
    if let Err(errors) = validate_tool(&result) {
        return Err(format!("invalid synthesized tool descriptor: {errors:?}"));
    }
    Ok(result)
}

fn equivalent_error_case(
    left: &ErrorCase,
    left_graph: &SchemaGraph,
    right: &ErrorCase,
    right_graph: &SchemaGraph,
) -> bool {
    left.kind == right.kind
        && left.exit_code == right.exit_code
        && match (&left.payload, &right.payload) {
            (None, None) => true,
            (Some(left), Some(right)) => {
                is_equivalent_cross_graph(left_graph, left, right_graph, right)
            }
            _ => false,
        }
}

fn import_reachable_type(
    ty: &mut SchemaType,
    source: &SchemaGraph,
    target: &mut SchemaGraph,
    imported: &mut BTreeMap<TypeId, TypeId>,
) -> Result<(), String> {
    rewrite_type_refs(ty, &mut |id| {
        import_definition(id, source, target, imported)
    })
}

fn import_definition(
    source_id: &TypeId,
    source: &SchemaGraph,
    target: &mut SchemaGraph,
    imported: &mut BTreeMap<TypeId, TypeId>,
) -> Result<TypeId, String> {
    if let Some(id) = imported.get(source_id) {
        return Ok(id.clone());
    }
    let source_def = source.lookup(source_id).ok_or_else(|| {
        format!("inherited error payload references missing definition `{source_id}`")
    })?;
    let occupied = target
        .defs
        .iter()
        .map(|def| def.id.clone())
        .chain(imported.values().cloned())
        .collect::<BTreeSet<_>>();
    let mut suffix = 0;
    let imported_id = loop {
        let candidate = TypeId::new(format!(
            "middleware-inherited-{suffix}-{}",
            source_id.as_str()
        ));
        if !occupied.contains(&candidate) {
            break candidate;
        }
        suffix += 1;
    };
    // Insert the mapping before descending so recursive definitions terminate.
    imported.insert(source_id.clone(), imported_id.clone());
    let mut body = source_def.body.clone();
    rewrite_type_refs(&mut body, &mut |id| {
        import_definition(id, source, target, imported)
    })?;
    target.defs.push(SchemaTypeDef {
        id: imported_id.clone(),
        name: source_def.name.clone(),
        body,
    });
    Ok(imported_id)
}

fn rewrite_type_refs(
    ty: &mut SchemaType,
    rewrite: &mut impl FnMut(&TypeId) -> Result<TypeId, String>,
) -> Result<(), String> {
    match ty {
        SchemaType::Ref { id, .. } => *id = rewrite(id)?,
        SchemaType::Record { fields, .. } => {
            for field in fields {
                rewrite_type_refs(&mut field.body, rewrite)?;
            }
        }
        SchemaType::Variant { cases, .. } => {
            for case in cases {
                if let Some(payload) = &mut case.payload {
                    rewrite_type_refs(payload, rewrite)?;
                }
            }
        }
        SchemaType::Tuple { elements, .. } => {
            for element in elements {
                rewrite_type_refs(element, rewrite)?;
            }
        }
        SchemaType::List { element, .. } | SchemaType::FixedList { element, .. } => {
            rewrite_type_refs(element, rewrite)?
        }
        SchemaType::Map { key, value, .. } => {
            rewrite_type_refs(key, rewrite)?;
            rewrite_type_refs(value, rewrite)?;
        }
        SchemaType::Option { inner, .. }
        | SchemaType::Secret {
            spec: crate::schema::SecretSpec { inner, .. },
            ..
        } => rewrite_type_refs(inner, rewrite)?,
        SchemaType::Result { spec, .. } => {
            if let Some(ok) = &mut spec.ok {
                rewrite_type_refs(ok, rewrite)?;
            }
            if let Some(err) = &mut spec.err {
                rewrite_type_refs(err, rewrite)?;
            }
        }
        SchemaType::Union { spec, .. } => {
            for branch in &mut spec.branches {
                rewrite_type_refs(&mut branch.body, rewrite)?;
            }
        }
        SchemaType::Future { inner, .. } | SchemaType::Stream { inner, .. } => {
            if let Some(inner) = inner {
                rewrite_type_refs(inner, rewrite)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn command_nodes(tool: &Tool) -> BTreeMap<Vec<String>, usize> {
    fn visit(
        tool: &Tool,
        index: usize,
        path: &mut Vec<String>,
        out: &mut BTreeMap<Vec<String>, usize>,
    ) {
        let Some(node) = tool.commands.nodes.get(index) else {
            return;
        };
        path.push(node.name.clone());
        if node.body.is_some() {
            out.insert(path.clone(), index);
        }
        let children = node.subcommands.clone();
        for child in children {
            if let Some(index) = child.as_usize() {
                visit(tool, index, path, out);
            }
        }
        path.pop();
    }
    let mut out = BTreeMap::new();
    visit(tool, 0, &mut Vec::new(), &mut out);
    out
}

fn command_errors(tool: &Tool) -> BTreeMap<Vec<String>, Vec<ErrorCase>> {
    command_nodes(tool)
        .into_iter()
        .filter_map(|(mut path, index)| {
            // Tool roots are presentation names, not part of the inner command vocabulary.
            path.remove(0);
            tool.commands.nodes[index]
                .body
                .as_ref()
                .map(|body| (path, body.errors.clone()))
        })
        .collect()
}

fn diagnostic(
    binding: &ChainCompileContext<'_>,
    middleware_name: Option<String>,
    message: impl Into<String>,
) -> ToolMiddlewareCompileDiagnostic {
    ToolMiddlewareCompileDiagnostic {
        agent_type_name: match binding.owner {
            Some(ToolBindingOwner::AgentType { agent_type_name }) => Some(agent_type_name.clone()),
            Some(ToolBindingOwner::ComponentBaseline { .. } | ToolBindingOwner::Declaration)
            | None => None,
        },
        tool_name: Some(binding.tool_name.clone()),
        middleware_name,
        message: message.into(),
    }
}

fn global_diagnostic(
    middleware_name: Option<String>,
    message: impl Into<String>,
) -> ToolMiddlewareCompileDiagnostic {
    ToolMiddlewareCompileDiagnostic {
        agent_type_name: None,
        tool_name: None,
        middleware_name,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests;

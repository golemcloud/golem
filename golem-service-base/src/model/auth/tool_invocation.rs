// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::{AuthCtx, Authorizer, CompatibilityAuthorizer};
use crate::model::tool_command::resolve_tool_command;
use golem_common::model::InvocationId;
use golem_common::model::authority::{
    CatalogOperation, Decision, Operation, Resource, Target, ToolTarget,
};
use golem_common::model::card::owner::{OwnerPattern, ToolOwnerPattern};
use golem_common::model::card::{
    CanonicalToolFlag, ClassPermissionTarget, PartChecks, PermissionTarget, ToolArgPattern,
    ToolIdentifier, ToolInvocation, ToolResourcePattern, ToolVerb,
};
use golem_common::model::environment::{EnvironmentId, EnvironmentIdentity};
use golem_common::model::tool::ToolName;
use golem_common::model::type_id::TypeId;
use golem_common::schema::TypedSchemaValue;
use golem_common::schema::tool::Tool;

/// The selected command of a fresh imported-tool invocation, before its type ID exists.
#[derive(Clone, Debug)]
pub struct ImportedToolInvocation {
    pub environment_id: EnvironmentId,
    pub tool_name: ToolName,
    pub command_path: Vec<String>,
    pub unique: InvocationId,
    pub input: TypedSchemaValue,
}

/// A denied candidate is not retained or reserved. The worker must decide and audit the
/// refusal on this declaration after the allocation transaction has ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolTypeIdAllocation {
    Allowed(TypeId),
    Denied(TypeId),
}

/// Returns a denial witness only when no positive grant could admit this declaration.
/// A possible command-specific grant requires the authoritative definition and exact admission.
pub fn tool_invocation_denial_preflight(
    auth: &AuthCtx,
    identity: &EnvironmentIdentity,
    tool_name: &ToolName,
    submitted_path: &[String],
) -> Result<Option<(Operation, Vec<PartChecks>)>, String> {
    let surface = match auth {
        AuthCtx::System => return Ok(None),
        AuthCtx::User(ctx) => &ctx.effective_surface,
        AuthCtx::Agent(ctx) => &ctx.effective_surface,
        AuthCtx::AdminImpersonation(ctx) => &ctx.effective_surface,
    };
    let owner = ToolOwnerPattern::Tool {
        account: identity.account_email.clone(),
        application: identity.application_name.clone(),
        environment: identity.environment_name.clone(),
        tool: tool_name.to_string(),
    };
    if surface
        .lower
        .iter()
        .flat_map(|grant| &grant.positive)
        .any(|grant| {
            matches!(grant, PermissionTarget::Tool(grant)
            if grant.owner.subsumes(&owner)
                && grant.verb.is_none_or(|verb| verb == ToolVerb::Invoke))
        })
    {
        return Ok(None);
    }
    let operation = Operation::single(
        CatalogOperation::InvokeTool,
        Resource::Command(submitted_path.join(" ")),
        Target::Tool(ToolTarget {
            environment_id: identity.environment_id,
            tool_name: tool_name.clone(),
        }),
    )
    .map_err(|error| error.to_string())?;
    let check = PermissionTarget::Tool(ClassPermissionTarget {
        owner,
        verb: Some(ToolVerb::Invoke),
        resource: ToolResourcePattern::AnyInvocation,
    });
    Ok(Some((operation, vec![vec![check].into()])))
}

/// Decodes the selected command's actual canonical arguments for permission admission.
pub fn tool_invocation(
    definition: &Tool,
    path: &[String],
    input: &TypedSchemaValue,
) -> Result<ToolInvocation, String> {
    let resolved =
        resolve_tool_command(definition, path, input).map_err(|error| format!("{error:?}"))?;
    let mut invocation = ToolInvocation {
        command_path: path
            .iter()
            .map(|part| ToolIdentifier::parse(part))
            .collect::<Result<_, _>>()?,
        flags: Vec::new(),
        positionals: Vec::new(),
    };
    for arg in resolved.args {
        match arg {
            ToolArgPattern::LongFlag { name, value } => {
                invocation.flags.push(CanonicalToolFlag { name, value })
            }
            ToolArgPattern::Positional(value) => invocation.positionals.push(value),
            ToolArgPattern::ShortFlags { .. } => {
                return Err("canonical tool arguments must use primary long names".into());
            }
        }
    }
    Ok(invocation)
}

/// The InvokeTool operation and exact declaration check, including the actual arguments.
pub fn tool_invocation_authorization(
    identity: &EnvironmentIdentity,
    tool_name: ToolName,
    invocation: &ToolInvocation,
) -> Result<(Operation, Vec<PartChecks>), String> {
    let operation = Operation::single(
        CatalogOperation::InvokeTool,
        Resource::Command(
            invocation
                .command_path
                .iter()
                .map(|part| part.0.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        ),
        Target::Tool(ToolTarget {
            environment_id: identity.environment_id,
            tool_name: tool_name.clone(),
        }),
    )
    .map_err(|error| error.to_string())?;
    let check = PermissionTarget::Tool(ClassPermissionTarget {
        owner: ToolOwnerPattern::Tool {
            account: identity.account_email.clone(),
            application: identity.application_name.clone(),
            environment: identity.environment_name.clone(),
            tool: tool_name.to_string(),
        },
        verb: Some(ToolVerb::Invoke),
        resource: ToolResourcePattern::Request(invocation.clone()),
    });
    Ok((operation, vec![vec![check].into()]))
}

/// The ViewTool operation and explicit view permission on the declaration.
pub fn tool_view_authorization(
    identity: &EnvironmentIdentity,
    tool_name: ToolName,
) -> Result<(Operation, Vec<PartChecks>), String> {
    let operation = Operation::single(
        CatalogOperation::ViewTool,
        Resource::None,
        Target::Tool(ToolTarget {
            environment_id: identity.environment_id,
            tool_name: tool_name.clone(),
        }),
    )
    .map_err(|error| error.to_string())?;
    let check = PermissionTarget::Tool(ClassPermissionTarget {
        owner: ToolOwnerPattern::Tool {
            account: identity.account_email.clone(),
            application: identity.application_name.clone(),
            environment: identity.environment_name.clone(),
            tool: tool_name.to_string(),
        },
        verb: Some(ToolVerb::View),
        resource: ToolResourcePattern::AnyInvocation,
    });
    Ok((operation, vec![vec![check].into()]))
}

/// Only the local compatibility evaluator runs here. Audit, metrics and routing remain
/// at ordinary worker admission, outside the environment allocation lock.
pub async fn evaluate_tool_type_id(
    invocation: &ImportedToolInvocation,
    identity: &EnvironmentIdentity,
    actual: &ToolInvocation,
    auth: &AuthCtx,
    type_id: TypeId,
) -> Result<ToolTypeIdAllocation, String> {
    if invocation.environment_id != identity.environment_id {
        return Err(
            "tool invocation and consumer identity belong to different environments".into(),
        );
    }
    let (operation, checks) =
        tool_invocation_authorization(identity, invocation.tool_name.clone(), actual)?;
    let request = auth.entry_request("", operation);
    Ok(
        match CompatibilityAuthorizer::new(auth, checks)
            .decide(&request)
            .await
        {
            Decision::Allow(_) => ToolTypeIdAllocation::Allowed(type_id),
            Decision::Deny(_) => ToolTypeIdAllocation::Denied(type_id),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::account::{AccountEmail, AccountId};
    use golem_common::model::application::{ApplicationId, ApplicationName};
    use golem_common::model::card::recipient::RecipientPattern;
    use golem_common::model::card::{
        EffectiveSurface, ToolInvocationValue, decide_with_checks, parse_permission,
    };
    use golem_common::model::environment::EnvironmentName;
    use golem_common::schema::SchemaValue;
    use golem_mcp_import::tool::{Limits, ProjectedTool};
    use golem_schema::schema::render::json_value::from_untrusted_json_value;
    use serde_json::json;
    use test_r::test;

    fn identity() -> EnvironmentIdentity {
        EnvironmentIdentity {
            environment_id: EnvironmentId::new(),
            account_id: AccountId::new(),
            account_email: AccountEmail::new("owner@example.com"),
            application_id: ApplicationId::new(),
            application_name: ApplicationName("app".into()),
            environment_name: EnvironmentName("prod".into()),
        }
    }

    fn tool_input(path: &str) -> (Tool, TypedSchemaValue) {
        let tool = ProjectedTool::new(
            &json!({
                "name": "reader", "inputSchema": {
                    "type": "object", "properties": {"path": {"type": "string"}},
                    "required": ["path"], "additionalProperties": false
                }
            }),
            "reader",
            Limits::default(),
        )
        .unwrap()
        .definition;
        let graph = tool.canonical_input_record_schema(0).unwrap();
        let value = from_untrusted_json_value(&graph, &graph.root, &json!({"path": path})).unwrap();
        (tool, TypedSchemaValue::new(graph, value))
    }

    fn allowed(permission: &str, operation: &Operation, checks: &[PartChecks]) -> bool {
        let holder = RecipientPattern::parse("owner@example.com").unwrap();
        let surface = EffectiveSurface::from_grants(
            &[parse_permission(permission).unwrap()],
            &[],
            &[],
            &[],
            &holder,
        )
        .unwrap();
        matches!(
            decide_with_checks(&surface, operation, checks),
            Decision::Allow(_)
        )
    }

    #[test]
    async fn invocation_preflight_denies_only_without_a_possible_invoke_grant() {
        let identity = identity();
        let name = ToolName::try_from("reader").unwrap();
        for (permission, denied) in [
            ("tool(*/*/*/*) @ * : view : *", true),
            (
                "tool(owner@example.com/app/prod/other) @ * : invoke : *",
                true,
            ),
            (
                "tool(owner@example.com/app/prod/reader) @ * : invoke : fetch /allowed",
                false,
            ),
            (
                "tool(owner@example.com/app/prod/reader) @ * : * : fetch /allowed",
                false,
            ),
        ] {
            let holder = RecipientPattern::parse("owner@example.com").unwrap();
            let surface = EffectiveSurface::from_grants(
                &[parse_permission(permission).unwrap()],
                &[],
                &[],
                &[],
                &holder,
            )
            .unwrap();
            let auth = AuthCtx::agent_with_effective_surface(
                identity.account_id,
                identity.account_email.clone(),
                surface,
            );
            let preflight = tool_invocation_denial_preflight(
                &auth,
                &identity,
                &name,
                &["unresolved-alias".into()],
            )
            .unwrap();
            assert_eq!(preflight.is_some(), denied, "{permission}");
            if let Some((operation, checks)) = preflight {
                let request = auth.entry_request("", operation);
                assert!(matches!(
                    CompatibilityAuthorizer::new(&auth, checks)
                        .decide(&request)
                        .await,
                    Decision::Deny(_),
                ));
            }
        }
        assert!(
            tool_invocation_denial_preflight(&AuthCtx::system(), &identity, &name, &[])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn typed_tool_input_retains_actual_arguments_and_rejects_invalid_values() {
        let (definition, input) = tool_input("/private/actual");
        let invocation = tool_invocation(&definition, &[], &input).unwrap();
        assert_eq!(
            invocation.flags,
            vec![CanonicalToolFlag {
                name: ToolIdentifier("path".into()),
                value: Some(ToolInvocationValue::Literal("/private/actual".into())),
            }]
        );
        assert!(tool_invocation(&definition, &["missing".into()], &input).is_err());
        let invalid = TypedSchemaValue::new(
            input.graph().clone(),
            SchemaValue::Record { fields: vec![] },
        );
        assert!(tool_invocation(&definition, &[], &invalid).is_err());
    }

    #[test]
    fn declaration_admission_checks_name_environment_command_and_actual_argument() {
        let (definition, input) = tool_input("/workspace/file");
        let invocation = tool_invocation(&definition, &[], &input).unwrap();
        let identity = identity();
        let name = ToolName::try_from("reader").unwrap();
        let (operation, checks) =
            tool_invocation_authorization(&identity, name.clone(), &invocation).unwrap();
        for (permission, expected) in [
            (
                "tool(owner@example.com/app/prod/reader) @ owner@example.com : invoke : . --path=/workspace/**",
                true,
            ),
            (
                "tool(owner@example.com/app/prod/writer) @ owner@example.com : invoke : *",
                false,
            ),
            (
                "tool(owner@example.com/app/dev/reader) @ owner@example.com : invoke : *",
                false,
            ),
            (
                "tool(owner@example.com/app/prod/reader) @ owner@example.com : invoke : . --path=/private/**",
                false,
            ),
            (
                "tool(owner@example.com/app/prod/reader) @ owner@example.com : invoke : other --path=/workspace/**",
                false,
            ),
            (
                "tool(owner@example.com/app/prod/reader) @ owner@example.com : view : *",
                false,
            ),
        ] {
            assert_eq!(
                allowed(permission, &operation, &checks),
                expected,
                "{permission}"
            );
        }
        let (view, checks) = tool_view_authorization(&identity, name).unwrap();
        assert!(allowed(
            "tool(owner@example.com/app/prod/reader) @ owner@example.com : view : *",
            &view,
            &checks
        ));
        assert!(!allowed(
            "tool(owner@example.com/app/prod/reader) @ owner@example.com : invoke : *",
            &view,
            &checks
        ));
    }
}

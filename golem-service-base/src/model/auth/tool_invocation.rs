// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::{AuthCtx, Authorizer, CompatibilityAuthorizer};
use crate::model::component::Component;
use golem_common::model::authority::{
    CatalogOperation, Decision, Operation, Resource, Target, ToolTarget,
};
use golem_common::model::card::owner::{AgentOwnerLeafPattern, AgentOwnerPattern};
use golem_common::model::card::{
    AgentResourcePattern, AgentVerb, ClassPermissionTarget, PartChecks, PermissionTarget,
};
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::tool::ToolName;
use golem_common::model::type_id::TypeId;
use golem_common::model::{AgentId, InvocationId};

/// The selected command of a fresh imported-tool invocation, before its type ID exists.
#[derive(Clone, Debug)]
pub struct ImportedToolInvocation {
    pub environment_id: EnvironmentId,
    pub component_id: ComponentId,
    pub component_revision: ComponentRevision,
    pub tool_name: ToolName,
    pub command_path: Vec<String>,
    pub unique: InvocationId,
    /// Preserves method-specific access on invocation sessions. Absence means Invoke/Any.
    pub method_name: Option<String>,
}

/// A denied candidate is not retained or reserved. The worker must decide and audit the
/// refusal on this exact owner after the allocation transaction has ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolTypeIdAllocation {
    Allowed(TypeId),
    Denied(TypeId),
}

/// The ordinary InvokeTool operation and today's exact-owner compatibility check.
pub fn tool_invocation_authorization(
    component: &Component,
    owner: AgentId,
    tool_name: ToolName,
    command_path: &[String],
    method_name: Option<&str>,
) -> Result<(Operation, Vec<PartChecks>), String> {
    let operation = Operation::single(
        CatalogOperation::InvokeTool,
        Resource::Command(command_path.join(" ")),
        Target::Tool(ToolTarget {
            environment_id: component.environment_id,
            tool_name,
        }),
    )
    .map_err(|error| error.to_string())?;
    let check = PermissionTarget::Agent(ClassPermissionTarget {
        owner: AgentOwnerPattern::Agent {
            account: component.account_email.clone(),
            application: component.application_name.clone(),
            environment: component.environment_name.clone(),
            component: component.component_name.clone(),
            agent: AgentOwnerLeafPattern::agent(owner, None),
        },
        verb: Some(AgentVerb::Invoke),
        resource: method_name
            .map(|name| {
                AgentResourcePattern::Method(golem_common::model::card::AgentMethodName(
                    name.to_string(),
                ))
            })
            .unwrap_or(AgentResourcePattern::Any),
    });
    Ok((operation, vec![vec![check].into()]))
}

/// Only the local compatibility evaluator runs here. Audit, metrics and routing remain
/// at ordinary worker admission, outside the environment allocation lock.
pub async fn evaluate_tool_type_id(
    invocation: &ImportedToolInvocation,
    component: &Component,
    auth: &AuthCtx,
    type_id: TypeId,
) -> Result<ToolTypeIdAllocation, String> {
    let owner =
        AgentId::standalone_tool_invocation(invocation.environment_id, type_id, invocation.unique);
    let (operation, checks) = tool_invocation_authorization(
        component,
        owner,
        invocation.tool_name.clone(),
        &invocation.command_path,
        invocation.method_name.as_deref(),
    )?;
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

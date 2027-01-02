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

use super::class::card_permission_classes;
use super::monomorphization::{
    AgentPermissionMonomorphizationContext, resolve_permissions_for_agent_context,
};
use super::owner::*;
use super::recipient::{RecipientOwnerContext, RecipientPattern};
use super::{PermissionPattern, PolymorphicPermissionPattern};
use crate::base_model::{AgentId, RESERVED_TYPE_TAG};
use crate::model::account::AccountEmail;
use crate::model::agent::AgentTypeName;
use crate::model::application::ApplicationName;
use crate::model::component::ComponentName;
use crate::model::environment::EnvironmentName;

/// Conservative proof bounds for every holder that can bind a template card.
/// Positives overapproximate authority; only concrete negatives provide proof evidence.
/// These bounds do not replace the template's stored grants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateCardEnvelope {
    pub lower_positive: Vec<PermissionPattern>,
    pub lower_negative: Vec<PermissionPattern>,
    pub upper_positive: Vec<PermissionPattern>,
    pub upper_negative: Vec<PermissionPattern>,
}

/// Bounds all instantiations admitted by the card's binding recipients.
/// Every ceiling binds at installation, including ceilings addressed to other recipients.
pub fn permission_card_envelope(
    lower_positive: &[PolymorphicPermissionPattern],
    lower_negative: &[PolymorphicPermissionPattern],
    upper_positive: &[PolymorphicPermissionPattern],
    upper_negative: &[PolymorphicPermissionPattern],
) -> Result<TemplateCardEnvelope, String> {
    let mut ceilings = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let bindings = lower_positive
        .iter()
        .chain(upper_positive)
        .chain(upper_negative)
        .map(PolymorphicPermissionPattern::recipient)
        .filter(|recipient| seen.insert(*recipient))
        .collect::<Vec<_>>();
    for permission in upper_positive {
        if let Some(concrete) = permission.as_concrete() {
            ceilings.push(concrete);
        } else {
            for binding in &bindings {
                ceilings.push(permission_envelope(permission, binding)?);
            }
        }
    }
    Ok(TemplateCardEnvelope {
        lower_positive: permission_envelopes_for_recipient_patterns(lower_positive)?,
        lower_negative: negative_permission_envelopes_for_recipient_patterns(lower_negative)?,
        upper_positive: ceilings,
        upper_negative: negative_permission_envelopes_for_recipient_patterns(upper_negative)?,
    })
}

pub fn permission_envelopes_for_recipient_patterns(
    permissions: &[PolymorphicPermissionPattern],
) -> Result<Vec<PermissionPattern>, String> {
    permission_envelopes_for_recipient_patterns_with_polarity(permissions, true)
}

/// Only structurally concrete denials provide universal proof evidence.
pub fn negative_permission_envelopes_for_recipient_patterns(
    permissions: &[PolymorphicPermissionPattern],
) -> Result<Vec<PermissionPattern>, String> {
    permission_envelopes_for_recipient_patterns_with_polarity(permissions, false)
}

fn permission_envelopes_for_recipient_patterns_with_polarity(
    permissions: &[PolymorphicPermissionPattern],
    positive: bool,
) -> Result<Vec<PermissionPattern>, String> {
    let mut result = Vec::new();
    for permission in permissions {
        if positive {
            result.push(permission_envelope(permission, permission.recipient())?);
        } else if let Some(concrete) = permission.as_concrete() {
            result.push(concrete);
        }
    }
    Ok(result)
}

fn permission_envelope(
    permission: &PolymorphicPermissionPattern,
    binding: &RecipientPattern,
) -> Result<PermissionPattern, String> {
    if let Some(concrete) = permission.as_concrete() {
        return Ok(concrete);
    }
    if let RecipientPattern::Tool {
        account,
        application,
        environment,
        tool_name,
    } = binding
    {
        let context = super::ToolPermissionMonomorphizationContext {
            account: account.clone(),
            application: application.clone(),
            environment: environment.clone(),
            tool_name: tool_name.clone(),
        };
        return super::monomorphization::resolve_permissions_for_tool_context(
            std::slice::from_ref(permission),
            &context,
        )
        .map(|mut permissions| permissions.remove(0));
    }
    let context = recipient_envelope_context(binding);
    let mut resolved =
        resolve_permissions_for_agent_context(std::slice::from_ref(permission), &context).remove(0);
    if uses_context_agent_owner(permission) {
        widen_context_agent_owner(&mut resolved, &context);
    }
    macro_rules! normalize {
        ($($variant:ident: $class:ty,)+) => {
            match &mut resolved {
                $(PermissionPattern::$variant(p) => p.owner = p.owner.envelope(),)+
            }
        };
    }
    card_permission_classes!(normalize);
    Ok(resolved)
}

trait EnvelopeOwner: Sized {
    fn envelope(&self) -> Self;
}

impl EnvelopeOwner for AgentOrToolOwnerPattern {
    fn envelope(&self) -> Self {
        match self {
            Self::Agent(owner) => Self::Agent(owner.envelope()),
            Self::Tool(owner) => Self::Tool(owner.envelope()),
        }
    }
}

impl EnvelopeOwner for EmptyOwnerPattern {
    fn envelope(&self) -> Self {
        self.clone()
    }
}

// Synthetic context wildcards denote regions, not literal owner path segments.
macro_rules! envelope_owner {
    ($owner:ident, $any:ident, $account_variant:ident, $($variant:ident { $account:ident, $($field:ident),+ }),+ $(,)?) => {
        impl EnvelopeOwner for $owner {
            fn envelope(&self) -> Self {
                match self {
                    Self::$any => self.clone(),
                    Self::$account_variant { account } => {
                        if account.as_str() == "*" { Self::$any } else { self.clone() }
                    }
                    $(Self::$variant { $account, $($field),+ } => {
                        let _ = ($($field),+);
                        if $account.as_str() == "*" { return Self::$any; }
                        envelope_owner!(@fields $account_variant, $account; $($field),+);
                        self.clone()
                    })*
                }
            }
        }
    };
    (@fields $account_variant:ident, $account:ident; $application:ident $(, $rest:ident)*) => {
        if $application.0 == "*" { return Self::$account_variant { account: $account.clone() }; }
        envelope_owner!(@environment $account, $application; $($rest),*);
    };
    (@environment $account:ident, $application:ident;) => {};
    (@environment $account:ident, $application:ident; $environment:ident $(, $rest:ident)*) => {
        if $environment.0 == "*" { return Self::application_envelope($account.clone(), $application.clone()); }
        envelope_owner!(@component $account, $application, $environment; $($rest),*);
    };
    (@component $account:ident, $application:ident, $environment:ident;) => {};
    (@component $account:ident, $application:ident, $environment:ident; $component:ident $(, $rest:ident)*) => {
        if $component.0 == "*" { return Self::environment_envelope($account.clone(), $application.clone(), $environment.clone()); }
    };
}

macro_rules! ancestor_envelopes {
    ($owner:ident, $application_variant:ident $(, $environment_variant:ident)?) => {
        impl $owner {
            fn application_envelope(account: AccountEmail, application: ApplicationName) -> Self {
                Self::$application_variant { account, application }
            }
            $(fn environment_envelope(account: AccountEmail, application: ApplicationName, environment: EnvironmentName) -> Self {
                Self::$environment_variant { account, application, environment }
            })?
        }
    };
}

envelope_owner!(
    ApplicationOwnerPattern,
    AnyApplications,
    AccountApplications,
    Application {
        account,
        application
    }
);
envelope_owner!(
    EnvironmentOwnerPattern,
    AnyEnvironments,
    AccountEnvironments,
    ApplicationEnvironments {
        account,
        application
    },
    Environment {
        account,
        application,
        environment
    }
);
envelope_owner!(
    ComponentOwnerPattern,
    AnyComponents,
    AccountComponents,
    ApplicationComponents {
        account,
        application
    },
    EnvironmentComponents {
        account,
        application,
        environment
    },
    Component {
        account,
        application,
        environment,
        component
    }
);
envelope_owner!(
    AgentOwnerPattern,
    AnyAgents,
    AccountAgents,
    ApplicationAgents {
        account,
        application
    },
    EnvironmentAgents {
        account,
        application,
        environment
    },
    ComponentAgents {
        account,
        application,
        environment,
        component
    },
    Agent {
        account,
        application,
        environment,
        component,
        agent
    }
);
impl EnvelopeOwner for ToolOwnerPattern {
    fn envelope(&self) -> Self {
        let (account, application, environment) = match self {
            Self::AnyTools => return self.clone(),
            Self::AccountTools { account } => (account, None, None),
            Self::ApplicationTools {
                account,
                application,
            } => (account, Some(application), None),
            Self::EnvironmentTools {
                account,
                application,
                environment,
            }
            | Self::Tool {
                account,
                application,
                environment,
                ..
            } => (account, Some(application), Some(environment)),
        };
        if account.as_str() == "*" {
            return Self::AnyTools;
        }
        if application.is_some_and(|application| application.0 == "*") {
            return Self::AccountTools {
                account: account.clone(),
            };
        }
        if environment.is_some_and(|environment| environment.0 == "*") {
            return Self::ApplicationTools {
                account: account.clone(),
                application: application.unwrap().clone(),
            };
        }
        self.clone()
    }
}
ancestor_envelopes!(EnvironmentOwnerPattern, ApplicationEnvironments);
ancestor_envelopes!(
    ComponentOwnerPattern,
    ApplicationComponents,
    EnvironmentComponents
);
ancestor_envelopes!(AgentOwnerPattern, ApplicationAgents, EnvironmentAgents);

impl EnvelopeOwner for AccountOwnerPattern {
    fn envelope(&self) -> Self {
        match self {
            Self::Account { account } if account.as_str() == "*" => Self::Any,
            _ => self.clone(),
        }
    }
}

fn uses_context_agent_owner(permission: &PolymorphicPermissionPattern) -> bool {
    (match permission {
        PolymorphicPermissionPattern::Filesystem(pattern) => match &pattern.owner {
            PolymorphicAgentOrToolOwnerPattern::Agent(owner) => owner,
            PolymorphicAgentOrToolOwnerPattern::Tool(_) => return false,
        },
        PolymorphicPermissionPattern::Oplog(pattern) => match &pattern.owner {
            PolymorphicAgentOrToolOwnerPattern::Agent(owner) => owner,
            PolymorphicAgentOrToolOwnerPattern::Tool(_) => return false,
        },
        PolymorphicPermissionPattern::Env(pattern) => &pattern.owner,
        PolymorphicPermissionPattern::Config(pattern) => &pattern.owner,
        PolymorphicPermissionPattern::Agent(pattern) => &pattern.owner,
        _ => return false,
    }) == &PolymorphicAgentOwnerPattern::Agent
}

fn widen_context_agent_owner(
    permission: &mut PermissionPattern,
    context: &AgentPermissionMonomorphizationContext,
) {
    let owner_envelope = match &context.owner {
        RecipientOwnerContext::AgentType(agent_type) if agent_type.0 != "*" => {
            AgentOwnerPattern::Agent {
                account: context.account.clone(),
                application: context.application.clone(),
                environment: context.environment.clone(),
                component: context.component.clone(),
                agent: AgentOwnerLeafPattern::AgentTypeWildcard(agent_type.clone()),
            }
        }
        _ => AgentOwnerPattern::ComponentAgents {
            account: context.account.clone(),
            application: context.application.clone(),
            environment: context.environment.clone(),
            component: context.component.clone(),
        },
    };

    macro_rules! widen {
        ($pattern:expr) => {{ $pattern.owner = owner_envelope.clone() }};
    }

    match permission {
        PermissionPattern::Filesystem(pattern) => {
            pattern.owner = AgentOrToolOwnerPattern::Agent(owner_envelope)
        }
        PermissionPattern::Env(pattern) => widen!(pattern),
        PermissionPattern::Oplog(pattern) => {
            pattern.owner = AgentOrToolOwnerPattern::Agent(owner_envelope)
        }
        PermissionPattern::Config(pattern) => widen!(pattern),
        PermissionPattern::Agent(pattern) => widen!(pattern),
        _ => {}
    }
}

fn recipient_envelope_context(
    recipient: &RecipientPattern,
) -> AgentPermissionMonomorphizationContext {
    let wildcard_account = || AccountEmail::new("*");
    let wildcard_application = || ApplicationName("*".to_string());
    let wildcard_environment = || EnvironmentName("*".to_string());
    let wildcard_component = || ComponentName("*".to_string());
    let wildcard_agent_type = || AgentTypeName("*".to_string());
    let placeholder_agent = || AgentOwnerLeaf {
        agent_id: AgentId::from_parts(RESERVED_TYPE_TAG, 0),
        agent_type: None,
    };

    match recipient {
        RecipientPattern::Tool { .. } => {
            unreachable!("declaration envelopes use their tool context")
        }
        RecipientPattern::Any => AgentPermissionMonomorphizationContext {
            account: wildcard_account(),
            application: wildcard_application(),
            environment: wildcard_environment(),
            component: wildcard_component(),
            agent: placeholder_agent(),
            owner: RecipientOwnerContext::AgentType(wildcard_agent_type()),
        },
        RecipientPattern::Account { account }
        | RecipientPattern::AccountEnvironments { account }
        | RecipientPattern::AccountAgents { account } => AgentPermissionMonomorphizationContext {
            account: account.clone(),
            application: wildcard_application(),
            environment: wildcard_environment(),
            component: wildcard_component(),
            agent: placeholder_agent(),
            owner: RecipientOwnerContext::AgentType(wildcard_agent_type()),
        },
        RecipientPattern::ApplicationEnvironments {
            account,
            application,
        }
        | RecipientPattern::ApplicationAgents {
            account,
            application,
        } => AgentPermissionMonomorphizationContext {
            account: account.clone(),
            application: application.clone(),
            environment: wildcard_environment(),
            component: wildcard_component(),
            agent: placeholder_agent(),
            owner: RecipientOwnerContext::AgentType(wildcard_agent_type()),
        },
        RecipientPattern::Environment {
            account,
            application,
            environment,
        }
        | RecipientPattern::EnvironmentAgents {
            account,
            application,
            environment,
        } => AgentPermissionMonomorphizationContext {
            account: account.clone(),
            application: application.clone(),
            environment: environment.clone(),
            component: wildcard_component(),
            agent: placeholder_agent(),
            owner: RecipientOwnerContext::AgentType(wildcard_agent_type()),
        },
        RecipientPattern::ComponentAgents {
            account,
            application,
            environment,
            component,
        } => AgentPermissionMonomorphizationContext {
            account: account.clone(),
            application: application.clone(),
            environment: environment.clone(),
            component: component.clone(),
            agent: placeholder_agent(),
            owner: RecipientOwnerContext::AgentType(wildcard_agent_type()),
        },
        RecipientPattern::ComponentExternalToolOwner {
            account,
            application,
            environment,
            component,
        } => AgentPermissionMonomorphizationContext {
            account: account.clone(),
            application: application.clone(),
            environment: environment.clone(),
            component: component.clone(),
            agent: placeholder_agent(),
            owner: RecipientOwnerContext::ComponentExternalToolOwner,
        },
        RecipientPattern::Agent {
            account,
            application,
            environment,
            component,
            agent_type,
        } => AgentPermissionMonomorphizationContext {
            account: account.clone(),
            application: application.clone(),
            environment: environment.clone(),
            component: component.clone(),
            agent: placeholder_agent(),
            owner: RecipientOwnerContext::AgentType(agent_type.clone()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::card::{parse_permission, parse_polymorphic_permission};
    use test_r::test;

    const RECIPIENT: &str = "owner@example.com/app/prod/component/~external-tool-owner";
    const RUNTIME_OWNER: &str = "00000000-4567-89ab-8def-0123456789ab";

    fn cart(n: u128) -> AgentOwnerLeaf {
        AgentOwnerLeaf {
            agent_id: crate::base_model::AgentId::from_parts(7, n),
            agent_type: Some(AgentTypeName("Cart".to_string())),
        }
    }

    #[test]
    fn template_envelope_covers_broad_binding_regions() {
        for recipient in [
            "*",
            "owner@example.com/*/*/*/*",
            "owner@example.com/app/*/*/*",
            "owner@example.com/app/prod/*/*",
        ] {
            for (class, owner) in [
                ("agent", "?agent"),
                ("agent", "?component/Other(*)"),
                ("component", "?component"),
                ("environment", "?env"),
                ("application", "?app"),
                ("account", "?account"),
                ("tool", "?env/*"),
                ("tool", "?env/grep"),
                ("network", ""),
            ] {
                let slot = super::super::parse_polymorphic_permission_fields(
                    class,
                    owner,
                    recipient,
                    "*",
                    if class == "account" { "" } else { "*" },
                )
                .unwrap();
                let mut context = recipient_envelope_context(slot.recipient());
                context.account = AccountEmail::new("owner@example.com");
                context.application = ApplicationName("app".to_string());
                context.environment = EnvironmentName("prod".to_string());
                context.component = ComponentName("component".to_string());
                context.agent = cart(1);
                let actual =
                    resolve_permissions_for_agent_context(std::slice::from_ref(&slot), &context);
                let envelope = permission_card_envelope(&[slot], &[], &[], &[]).unwrap();
                assert!(
                    envelope.lower_positive[0].subsumes(&actual[0]),
                    "{class}({owner}) @ {recipient}"
                );
                let converted = PolymorphicPermissionPattern::from(actual[0].clone());
                assert_eq!(converted.as_concrete(), Some(actual[0].clone()));
            }
        }
    }

    #[test]
    fn template_agent_envelope_is_structural_and_covers_actual_instances() {
        let recipient = "owner@example.com/app/prod/component/Cart";
        let slot =
            parse_polymorphic_permission(&format!("filesystem(?agent) @ {recipient} : read : /**"))
                .unwrap();
        let envelope =
            permission_card_envelope(std::slice::from_ref(&slot), &[], &[], &[]).unwrap();
        let literal = parse_permission(&format!(
            "filesystem(owner@example.com/app/prod/component/00000007-0000-8000-8000-000000000009) @ {recipient} : read : /**"
        )).unwrap();
        let PermissionPattern::Filesystem(pattern) = &envelope.lower_positive[0] else {
            panic!()
        };
        assert!(matches!(
            &pattern.owner,
            AgentOrToolOwnerPattern::Agent(AgentOwnerPattern::Agent {
                agent: AgentOwnerLeafPattern::AgentTypeWildcard(_),
                ..
            })
        ));
        for agent in [cart(1), cart(2)] {
            let mut context = recipient_envelope_context(slot.recipient());
            context.agent = agent;
            let actual =
                resolve_permissions_for_agent_context(std::slice::from_ref(&slot), &context);
            assert!(envelope.lower_positive[0].subsumes(&actual[0]));
            assert!(!literal.subsumes(&actual[0]));
        }
        let mut other_type = recipient_envelope_context(slot.recipient());
        other_type.agent = AgentOwnerLeaf {
            agent_id: crate::base_model::AgentId::from_parts(8, 1),
            agent_type: Some(AgentTypeName("Other".to_string())),
        };
        let actual =
            resolve_permissions_for_agent_context(std::slice::from_ref(&slot), &other_type);
        assert!(!envelope.lower_positive[0].subsumes(&actual[0]));
        let converted = PolymorphicPermissionPattern::from(literal.clone());
        assert_eq!(converted.as_concrete(), Some(literal));
        assert!(!converted.has_slots());
        assert!(slot.has_slots());
    }

    #[test]
    fn template_ceilings_bind_across_recipients_and_slot_denials_give_no_proof() {
        let first = parse_polymorphic_permission(
            "filesystem(?agent) @ owner@example.com/app/prod/first/Cart : read : /**",
        )
        .unwrap();
        let second = parse_polymorphic_permission(
            "filesystem(?agent) @ owner@example.com/app/prod/second/Cart : read : /**",
        )
        .unwrap();
        let envelope = permission_card_envelope(
            std::slice::from_ref(&first),
            std::slice::from_ref(&first),
            std::slice::from_ref(&second),
            std::slice::from_ref(&first),
        )
        .unwrap();
        assert!(envelope.lower_negative.is_empty());
        assert!(envelope.upper_negative.is_empty());
        let mut context = recipient_envelope_context(first.recipient());
        context.agent = cart(1);
        let actual = resolve_permissions_for_agent_context(std::slice::from_ref(&second), &context);
        assert!(
            envelope
                .upper_positive
                .iter()
                .any(|p| p.subsumes(&actual[0]))
        );
        assert!(
            envelope
                .upper_positive
                .iter()
                .all(|p| p.recipient() == second.recipient())
        );
        for bounds in [
            permission_card_envelope(
                std::slice::from_ref(&first),
                &[],
                std::slice::from_ref(&second),
                &[],
            ),
            permission_card_envelope(&[], &[], &[first.clone(), second.clone()], &[]),
            permission_card_envelope(
                &[],
                &[],
                std::slice::from_ref(&second),
                std::slice::from_ref(&first),
            ),
        ] {
            assert!(
                bounds
                    .unwrap()
                    .upper_positive
                    .iter()
                    .any(|p| p.subsumes(&actual[0]))
            );
        }
        let own = permission_envelopes_for_recipient_patterns(&[second]).unwrap();
        assert!(!own[0].subsumes(&actual[0]));
        assert!(first.has_slots());
    }

    #[test]
    fn external_tool_owner_envelope_uses_component_wide_agent_authority() {
        let permission =
            parse_polymorphic_permission(&format!("filesystem(?agent) @ {RECIPIENT} : read : /**"))
                .unwrap();

        let envelope = permission_envelopes_for_recipient_patterns(&[permission]).unwrap();
        let PermissionPattern::Filesystem(pattern) = &envelope[0] else {
            panic!("expected filesystem permission")
        };
        assert!(matches!(
            pattern.owner,
            AgentOrToolOwnerPattern::Agent(AgentOwnerPattern::ComponentAgents { .. })
        ));

        let runtime_target = parse_permission(&format!(
            "filesystem(owner@example.com/app/prod/component/{RUNTIME_OWNER}) @ {RECIPIENT} : read : /**"
        ))
        .unwrap();
        assert!(envelope[0].subsumes(&runtime_target));
    }

    #[test]
    fn negative_external_tool_owner_envelope_omits_instance_relative_denial() {
        let permission =
            parse_polymorphic_permission(&format!("filesystem(?agent) @ {RECIPIENT} : read : /**"))
                .unwrap();

        let envelope = negative_permission_envelopes_for_recipient_patterns(&[permission]).unwrap();

        assert!(envelope.is_empty());
    }

    #[test]
    fn negative_external_tool_owner_envelope_retains_concrete_denial() {
        let permission = parse_polymorphic_permission(&format!(
            "filesystem(owner@example.com/app/prod/component/*) @ {RECIPIENT} : read : /**"
        ))
        .unwrap();

        let envelope = negative_permission_envelopes_for_recipient_patterns(&[permission]).unwrap();

        assert_eq!(envelope.len(), 1);
        let PermissionPattern::Filesystem(pattern) = &envelope[0] else {
            panic!("expected filesystem permission")
        };
        assert!(matches!(
            pattern.owner,
            AgentOrToolOwnerPattern::Agent(AgentOwnerPattern::ComponentAgents { .. })
        ));
    }

    #[test]
    fn a_named_external_tool_owner_literal_is_not_an_owner() {
        assert!(
            parse_polymorphic_permission(&format!(
                "filesystem(owner@example.com/app/prod/component/~external-tool-owner) @ {RECIPIENT} : read : /**"
            ))
            .is_err()
        );
    }

    #[test]
    fn runtime_monomorphization_targets_generated_exact_external_tool_owner() {
        let permission =
            parse_polymorphic_permission(&format!("filesystem(?agent) @ {RECIPIENT} : read : /**"))
                .unwrap();
        let mut context = recipient_envelope_context(permission.recipient());
        let runtime_owner = AgentOwnerLeaf {
            agent_id: RUNTIME_OWNER.parse().unwrap(),
            agent_type: None,
        };
        context.agent = runtime_owner.clone();

        let resolved = resolve_permissions_for_agent_context(&[permission], &context);
        let PermissionPattern::Filesystem(pattern) = &resolved[0] else {
            panic!("expected filesystem permission")
        };
        assert!(matches!(
            &pattern.owner,
            AgentOrToolOwnerPattern::Agent(AgentOwnerPattern::Agent { agent: AgentOwnerLeafPattern::Agent(agent), .. })
                if *agent == runtime_owner
        ));
    }
}

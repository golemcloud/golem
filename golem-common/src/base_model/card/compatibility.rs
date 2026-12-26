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

//! A decision answered from today's card checks. Call sites build the decision request of the
//! decision API, and pass beside it the card checks that they make today, so that moving a check
//! to `decide` changes no answer. The switch to the new card model replaces this module.

use super::owner::AgentOwnerPattern;
use super::{
    AccountPermissionShareVerb, AccountTokenVerb, AccountUsageVerb, AccountVerb,
    AgentResourcePattern, AgentVerb, ApplicationVerb, CardAlgebraError, CardId, CardVerb,
    ClassPermissionTarget, ComponentVerb, EffectiveSurface, EnvironmentAgentSecretVerb,
    EnvironmentDomainRegistrationVerb, EnvironmentHttpApiDeploymentVerb,
    EnvironmentMcpDeploymentVerb, EnvironmentResourceDefinitionVerb, EnvironmentRetryPolicyVerb,
    EnvironmentSecuritySchemeVerb, EnvironmentVerb, FilesystemVerb, OplogVerb, PermissionTarget,
    SystemVerb, ToolVerb,
};
use crate::base_model::authority::{
    self as decision, CatalogOperation, Decision, Denial, GrantorCard, Grantors, Operation,
    OperationPart, Verb,
};

/// Today's card checks for one part of an operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartChecks {
    /// The card checks that the call site makes for the part today. An empty list denies.
    Checks(Vec<PermissionTarget>),
    /// The entry point checks nothing for the part today, as for the tool part of a hosted exec.
    NotCheckedToday,
    /// Today's alternative check lists for the part, tried in order: the part is allowed by the
    /// first list whose checks all allow it, as a permission share is visible to its owner or to
    /// its recipient. Only that list's cards support the part. No list, or an empty list,
    /// denies.
    AnyChecks(Vec<Vec<PermissionTarget>>),
}

impl From<Vec<PermissionTarget>> for PartChecks {
    fn from(checks: Vec<PermissionTarget>) -> Self {
        Self::Checks(checks)
    }
}

/// Decides `operation` from today's checks. `checks[i]` holds the card checks that the call site
/// makes today for part `i` of the operation.
///
/// A part is allowed when it has checks, each of its checks belongs to the part
/// (`check_belongs_to_part`) and `surface` allows it. A management part of an operation that is
/// not a listing also needs a check besides today's view checks of its scopes, unless the part is
/// the view of a scope itself: those checks show that the caller may see where the part acts,
/// not that it may do the part. A management part that changes a resource also needs a check
/// that is not a view check: a view check shows that the caller may see the resource, not that
/// it may change it. A part of an operation on one deployed resource also needs a check of that
/// resource's class. A part that today's code does not check
/// (`PartChecks::NotCheckedToday`) is allowed. The operation is allowed when every part is
/// allowed; otherwise the denial is the denial of the first part that fails, in the operation's
/// order. An error inside the evaluation, an empty check list, or a check list that does not
/// match the parts, denies.
pub fn decide_with_checks(
    surface: &EffectiveSurface,
    operation: &Operation,
    checks: &[PartChecks],
) -> Decision {
    let parts = operation.parts();
    if checks.len() != parts.len() {
        return Decision::Deny(parts.first().map(denial).unwrap_or(Denial::Forbidden {
            missing_grant: None,
        }));
    }

    let name = operation.name();
    let mut cards: Vec<CardId> = Vec::new();
    for (part, part_checks) in parts.iter().zip(checks) {
        let allowing = match part_checks {
            PartChecks::Checks(part_checks) => {
                allowing_part_cards(surface, name, part.verb, part_checks)
            }
            PartChecks::NotCheckedToday => continue,
            PartChecks::AnyChecks(alternatives) => {
                first_allowing_alternative(surface, name, part.verb, alternatives)
            }
        };
        match allowing {
            Ok(Some(allowing)) => {
                for card in allowing {
                    if !cards.contains(&card) {
                        cards.push(card);
                    }
                }
            }
            Ok(None) | Err(_) => return Decision::Deny(denial(part)),
        }
    }

    Decision::Allow(Grantors {
        cards: cards
            .into_iter()
            .map(|card_id| GrantorCard {
                card_id,
                ancestors: Vec::new(),
                presented_by: None,
            })
            .collect(),
    })
}

/// The card check that answers `agent : exec` on an agent: the `invoke : *` authority on the same
/// agent, which admitted hosted tool calls before `exec` existed.
pub fn exec_check(owner: AgentOwnerPattern) -> PermissionTarget {
    PermissionTarget::Agent(ClassPermissionTarget {
        owner,
        verb: Some(AgentVerb::Invoke),
        resource: AgentResourcePattern::Any,
    })
}

/// Whether `check` is a card check that today's code makes for the part with `verb` of
/// `operation`. It keeps a call site from answering one operation with the check of another. A
/// check of a deployed resource belongs only to an operation on one resource of its class: its
/// own verb, or the view that today's code checks first.
pub fn check_belongs_to_part(
    operation: CatalogOperation,
    verb: Verb,
    check: &PermissionTarget,
) -> bool {
    use PermissionTarget as Check;

    if let Some((class, checked)) = deployed_check(check) {
        return deployed_operation(operation).is_some_and(|(own_class, own_verb)| {
            class == own_class
                && checked
                    .is_some_and(|checked| checked == own_verb || checked == DeployedVerb::View)
        });
    }
    if is_management(verb) && (is_scope_view_gate(check) || management_check(verb, check)) {
        return true;
    }
    match (verb, check) {
        (Verb::Agent(decision::AgentVerb::Exec), Check::Agent(check)) => {
            check.verb == Some(AgentVerb::Invoke) && check.resource == AgentResourcePattern::Any
        }
        (Verb::Agent(verb), Check::Agent(check)) => {
            agent_verb(verb).is_some() && check.verb == agent_verb(verb)
        }
        (Verb::Oplog(decision::OplogVerb::Read), Check::Oplog(check)) => {
            check.verb == Some(OplogVerb::Read)
        }
        (Verb::Filesystem(decision::FilesystemVerb::List), Check::Filesystem(check)) => {
            matches!(
                check.verb,
                Some(FilesystemVerb::Stat | FilesystemVerb::List)
            )
        }
        (Verb::Filesystem(decision::FilesystemVerb::Read), Check::Filesystem(check)) => {
            check.verb == Some(FilesystemVerb::Read)
        }
        (Verb::Invocation(decision::InvocationVerb::Cancel), Check::Agent(check)) => {
            check.verb == Some(AgentVerb::CancelInvocation)
        }
        (Verb::Invocation(decision::InvocationVerb::Read), Check::Agent(check)) => {
            check.verb == Some(AgentVerb::View)
        }
        (Verb::Promise(decision::PromiseVerb::Send), Check::Agent(check)) => {
            check.verb == Some(AgentVerb::Invoke)
        }
        (Verb::Tool(decision::ToolVerb::View), Check::Agent(check)) => {
            check.verb == Some(AgentVerb::View)
        }
        (Verb::Tool(decision::ToolVerb::Invoke), Check::Agent(check)) => {
            check.verb == Some(AgentVerb::Invoke)
        }
        (Verb::Tool(decision::ToolVerb::Invoke), Check::Tool(check)) => {
            check.verb == Some(ToolVerb::Invoke)
        }
        (Verb::Tool(decision::ToolVerb::View), Check::Tool(check)) => {
            check.verb == Some(ToolVerb::View)
        }
        (Verb::Account(verb), Check::Account(check)) => {
            verb == decision::AccountVerb::Update && check.verb == Some(AccountVerb::Update)
        }
        (Verb::Account(verb), Check::System(check)) => match verb {
            decision::AccountVerb::Create => check.verb == Some(SystemVerb::CreateAccount),
            decision::AccountVerb::ViewAccountSummariesReport => {
                check.verb == Some(SystemVerb::ViewAccountSummariesReport)
            }
            decision::AccountVerb::ViewAccountCountsReport => {
                check.verb == Some(SystemVerb::ViewAccountCountsReport)
            }
            _ => false,
        },
        (Verb::Account(verb), Check::AccountToken(check)) => match verb {
            decision::AccountVerb::CreateApiTokens => check.verb == Some(AccountTokenVerb::Create),
            decision::AccountVerb::ViewApiTokens => check.verb == Some(AccountTokenVerb::View),
            decision::AccountVerb::RevokeApiTokens => matches!(
                check.verb,
                Some(AccountTokenVerb::View | AccountTokenVerb::Delete)
            ),
            _ => false,
        },
        (Verb::Application(decision::ApplicationVerb::Create), Check::Application(check)) => {
            check.verb == Some(ApplicationVerb::Create)
        }
        (Verb::Environment(verb), Check::Environment(check)) => match verb {
            decision::EnvironmentVerb::Create => check.verb == Some(EnvironmentVerb::Create),
            // A change of a deployed resource is checked today on its own class, not as a deploy.
            decision::EnvironmentVerb::Deploy => {
                check.verb == Some(EnvironmentVerb::Deploy)
                    && deployed_operation(operation).is_none()
            }
            _ => false,
        },
        (
            Verb::EnvironmentDomainRegistration(
                decision::EnvironmentDomainRegistrationVerb::Create,
            ),
            Check::EnvironmentDomainRegistration(check),
        ) => check.verb == Some(EnvironmentDomainRegistrationVerb::Create),
        (Verb::Secret(verb), Check::EnvironmentAgentSecret(check)) => {
            secret_verb(verb).is_some() && check.verb == secret_verb(verb)
        }
        (Verb::Card(verb), Check::Card(check)) => match verb {
            decision::CardVerb::Inspect => check.verb == Some(CardVerb::Inspect),
            decision::CardVerb::Revoke => check.verb == Some(CardVerb::Revoke),
            _ => false,
        },
        _ => false,
    }
}

/// Whether a part with `verb` manages the registry's resources: an account, its usage, shares
/// and plans, an application, an environment and what it deploys, a component, a resource
/// definition, a secret, or a card.
fn is_management(verb: Verb) -> bool {
    use decision::SecretVerb as Secret;
    match verb {
        Verb::Account(_)
        | Verb::AccountUsage(_)
        | Verb::AccountPermissionShare(_)
        | Verb::Application(_)
        | Verb::Environment(_)
        | Verb::EnvironmentDomainRegistration(_)
        | Verb::Component(_)
        | Verb::Card(_) => true,
        Verb::Quota(verb) => verb != decision::QuotaVerb::Reserve,
        Verb::Secret(verb) => !matches!(verb, Secret::Hold | Secret::Reveal),
        _ => false,
    }
}

/// Whether a management part with `verb` is the view of an account, an application, an
/// environment or its deployments, whose own check is the view check of that scope.
fn is_scope_view(verb: Verb) -> bool {
    matches!(
        verb,
        Verb::Account(decision::AccountVerb::View)
            | Verb::Application(decision::ApplicationVerb::View)
            | Verb::Environment(
                decision::EnvironmentVerb::View | decision::EnvironmentVerb::ViewDeployment
            )
    )
}

/// Whether a management part with `verb` only reads: the view of a scope, of a resource in it,
/// of a plan, usage, tokens or reports, or the inspection of a card.
fn is_view(verb: Verb) -> bool {
    use decision::AccountVerb as Account;
    use decision::EnvironmentVerb as Env;
    is_scope_view(verb)
        || matches!(
            verb,
            Verb::Account(
                Account::ViewPlan
                    | Account::ViewApiTokens
                    | Account::ViewAccountCountsReport
                    | Account::ViewAccountSummariesReport
                    | Account::ViewInstallation
            ) | Verb::AccountUsage(decision::AccountUsageVerb::View)
                | Verb::AccountPermissionShare(decision::AccountPermissionShareVerb::View)
                | Verb::Environment(Env::ViewDeploymentPlan | Env::ViewAgentTypes | Env::ViewTools)
                | Verb::EnvironmentDomainRegistration(
                    decision::EnvironmentDomainRegistrationVerb::View
                )
                | Verb::Component(decision::ComponentVerb::View)
                | Verb::Quota(decision::QuotaVerb::View)
                | Verb::Secret(decision::SecretVerb::View)
                | Verb::Card(decision::CardVerb::Inspect)
        )
}

/// Whether `check` only lets the caller see something: today's view of a scope, of a resource
/// in it, of a plan, usage or tokens, or the inspection of a card.
fn is_view_check(check: &PermissionTarget) -> bool {
    use PermissionTarget as Check;
    is_scope_view_gate(check)
        || deployed_check(check).is_some_and(|(_, verb)| verb == Some(DeployedVerb::View))
        || match check {
            Check::Account(check) => check.verb == Some(AccountVerb::ViewPlan),
            Check::AccountUsage(check) => check.verb == Some(AccountUsageVerb::View),
            Check::AccountPermissionShare(check) => {
                check.verb == Some(AccountPermissionShareVerb::View)
            }
            Check::AccountToken(check) => check.verb == Some(AccountTokenVerb::View),
            Check::Environment(check) => matches!(
                check.verb,
                Some(
                    EnvironmentVerb::ViewDeploymentPlan
                        | EnvironmentVerb::ViewAgentTypes
                        | EnvironmentVerb::ViewTools
                )
            ),
            Check::EnvironmentDomainRegistration(check) => {
                check.verb == Some(EnvironmentDomainRegistrationVerb::View)
            }
            Check::EnvironmentResourceDefinition(check) => {
                check.verb == Some(EnvironmentResourceDefinitionVerb::View)
            }
            Check::EnvironmentAgentSecret(check) => {
                check.verb == Some(EnvironmentAgentSecretVerb::View)
            }
            Check::Component(check) => check.verb == Some(ComponentVerb::View),
            Check::Card(check) => check.verb == Some(CardVerb::Inspect),
            _ => false,
        }
}

/// Today's view check of the account, application, environment or deployment that holds the
/// target of a management part. Today's code checks it first, when it reads that parent, and the
/// part's decision checks it in the same place.
fn is_scope_view_gate(check: &PermissionTarget) -> bool {
    use PermissionTarget as Check;
    match check {
        Check::Account(check) => check.verb == Some(AccountVerb::View),
        Check::Application(check) => check.verb == Some(ApplicationVerb::View),
        Check::Environment(check) => matches!(
            check.verb,
            Some(EnvironmentVerb::View | EnvironmentVerb::ViewDeployment)
        ),
        _ => false,
    }
}

/// Whether `check` is today's check of a management part with `verb`, apart from the view checks
/// of its scopes and the checks of a deployed resource. A mutation also accepts the view check of
/// its own resource, which today's code makes first, so that a caller that may not see the
/// resource finds nothing.
fn management_check(verb: Verb, check: &PermissionTarget) -> bool {
    use PermissionTarget as Check;
    use decision::EnvironmentVerb as Env;

    match (verb, check) {
        (Verb::Account(part), Check::Account(check)) => match part {
            decision::AccountVerb::View => check.verb == Some(AccountVerb::View),
            decision::AccountVerb::Update => check.verb == Some(AccountVerb::Update),
            decision::AccountVerb::Delete => check.verb == Some(AccountVerb::Delete),
            decision::AccountVerb::SetPlan => check.verb == Some(AccountVerb::SetPlan),
            decision::AccountVerb::ViewPlan => check.verb == Some(AccountVerb::ViewPlan),
            _ => false,
        },
        (Verb::AccountUsage(part), Check::AccountUsage(check)) => match part {
            decision::AccountUsageVerb::View => check.verb == Some(AccountUsageVerb::View),
            decision::AccountUsageVerb::Update => check.verb == Some(AccountUsageVerb::Update),
        },
        // Clearing a resource override reads the account's plan, behind today's plan check.
        (Verb::AccountUsage(decision::AccountUsageVerb::Update), Check::Account(check)) => {
            check.verb == Some(AccountVerb::ViewPlan)
        }
        (Verb::AccountPermissionShare(part), Check::AccountPermissionShare(check)) => {
            check.verb == Some(AccountPermissionShareVerb::View)
                || check.verb
                    == Some(match part {
                        decision::AccountPermissionShareVerb::View => {
                            AccountPermissionShareVerb::View
                        }
                        decision::AccountPermissionShareVerb::Create => {
                            AccountPermissionShareVerb::Create
                        }
                        decision::AccountPermissionShareVerb::Update => {
                            AccountPermissionShareVerb::Update
                        }
                        decision::AccountPermissionShareVerb::Delete => {
                            AccountPermissionShareVerb::Delete
                        }
                    })
        }
        (Verb::Application(part), Check::Application(check)) => match part {
            decision::ApplicationVerb::Update => check.verb == Some(ApplicationVerb::Update),
            decision::ApplicationVerb::Delete => check.verb == Some(ApplicationVerb::Delete),
            _ => false,
        },
        (Verb::Environment(part), Check::Environment(check)) => match part {
            Env::Update => check.verb == Some(EnvironmentVerb::Update),
            Env::Delete => check.verb == Some(EnvironmentVerb::Delete),
            // Rollback is checked today as a deploy.
            Env::Rollback => check.verb == Some(EnvironmentVerb::Deploy),
            Env::ViewDeploymentPlan => check.verb == Some(EnvironmentVerb::ViewDeploymentPlan),
            Env::ViewAgentTypes => check.verb == Some(EnvironmentVerb::ViewAgentTypes),
            Env::ViewTools => check.verb == Some(EnvironmentVerb::ViewTools),
            _ => false,
        },
        // A deployment on a domain reads the domain's registration, behind today's view check of
        // the registration.
        (Verb::Environment(Env::Deploy), Check::EnvironmentDomainRegistration(check)) => {
            check.verb == Some(EnvironmentDomainRegistrationVerb::View)
        }
        (
            Verb::EnvironmentDomainRegistration(part),
            Check::EnvironmentDomainRegistration(check),
        ) => {
            check.verb == Some(EnvironmentDomainRegistrationVerb::View)
                || check.verb
                    == Some(match part {
                        decision::EnvironmentDomainRegistrationVerb::View => {
                            EnvironmentDomainRegistrationVerb::View
                        }
                        decision::EnvironmentDomainRegistrationVerb::Create => {
                            EnvironmentDomainRegistrationVerb::Create
                        }
                        decision::EnvironmentDomainRegistrationVerb::Delete => {
                            EnvironmentDomainRegistrationVerb::Delete
                        }
                    })
        }
        (Verb::Component(part), Check::Component(check)) => {
            check.verb == Some(ComponentVerb::View)
                || check.verb
                    == Some(match part {
                        decision::ComponentVerb::View => ComponentVerb::View,
                        decision::ComponentVerb::Create => ComponentVerb::Create,
                        decision::ComponentVerb::Update => ComponentVerb::Update,
                        decision::ComponentVerb::Delete => ComponentVerb::Delete,
                    })
        }
        // Today's resource definitions merge into `quota`.
        (Verb::Quota(part), Check::EnvironmentResourceDefinition(check)) => {
            check.verb == Some(EnvironmentResourceDefinitionVerb::View)
                || check.verb
                    == match part {
                        decision::QuotaVerb::View => Some(EnvironmentResourceDefinitionVerb::View),
                        decision::QuotaVerb::Create => {
                            Some(EnvironmentResourceDefinitionVerb::Create)
                        }
                        decision::QuotaVerb::Update => {
                            Some(EnvironmentResourceDefinitionVerb::Update)
                        }
                        decision::QuotaVerb::Delete => {
                            Some(EnvironmentResourceDefinitionVerb::Delete)
                        }
                        _ => None,
                    }
        }
        _ => false,
    }
}

/// A class of today's deployed resources. These classes merge into the environment: a read of
/// one resource is the part `environment : view-deployment`, and a change of one is the part
/// `environment : deploy`, so only the operation shows the class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeployedClass {
    HttpApiDeployment,
    McpDeployment,
    RetryPolicy,
    SecurityScheme,
}

/// A verb of a deployed resource that an operation checks today.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeployedVerb {
    View,
    Create,
    Update,
    Delete,
}

/// The class and verb of `check` when it is a check of a deployed resource. A check without a
/// verb, or of `restore`, has no verb here: no operation checks it today.
fn deployed_check(check: &PermissionTarget) -> Option<(DeployedClass, Option<DeployedVerb>)> {
    macro_rules! verb {
        ($verb:expr, $verbs:ident) => {
            match $verb {
                Some($verbs::View) => Some(DeployedVerb::View),
                Some($verbs::Create) => Some(DeployedVerb::Create),
                Some($verbs::Update) => Some(DeployedVerb::Update),
                Some($verbs::Delete) => Some(DeployedVerb::Delete),
                Some($verbs::Restore) | None => None,
            }
        };
    }
    use PermissionTarget as Check;
    Some(match check {
        Check::EnvironmentHttpApiDeployment(check) => (
            DeployedClass::HttpApiDeployment,
            verb!(check.verb, EnvironmentHttpApiDeploymentVerb),
        ),
        Check::EnvironmentMcpDeployment(check) => (
            DeployedClass::McpDeployment,
            verb!(check.verb, EnvironmentMcpDeploymentVerb),
        ),
        Check::EnvironmentRetryPolicy(check) => (
            DeployedClass::RetryPolicy,
            verb!(check.verb, EnvironmentRetryPolicyVerb),
        ),
        Check::EnvironmentSecurityScheme(check) => (
            DeployedClass::SecurityScheme,
            verb!(check.verb, EnvironmentSecuritySchemeVerb),
        ),
        _ => return None,
    })
}

/// The class of the deployed resource that `operation` acts on, and the verb that today's code
/// checks on it, or `None` for an operation that does not act on one deployed resource.
fn deployed_operation(operation: CatalogOperation) -> Option<(DeployedClass, DeployedVerb)> {
    use CatalogOperation as Op;
    use DeployedClass::*;
    Some(match operation {
        Op::ViewHttpApiDeployment | Op::ViewHttpApiDeploymentRevision => {
            (HttpApiDeployment, DeployedVerb::View)
        }
        Op::CreateHttpApiDeployment => (HttpApiDeployment, DeployedVerb::Create),
        Op::UpdateHttpApiDeployment => (HttpApiDeployment, DeployedVerb::Update),
        Op::DeleteHttpApiDeployment => (HttpApiDeployment, DeployedVerb::Delete),
        Op::ViewMcpDeployment | Op::ViewMcpDeploymentRevision => {
            (McpDeployment, DeployedVerb::View)
        }
        Op::CreateMcpDeployment => (McpDeployment, DeployedVerb::Create),
        Op::UpdateMcpDeployment => (McpDeployment, DeployedVerb::Update),
        Op::DeleteMcpDeployment => (McpDeployment, DeployedVerb::Delete),
        Op::ViewRetryPolicy => (RetryPolicy, DeployedVerb::View),
        Op::CreateRetryPolicy => (RetryPolicy, DeployedVerb::Create),
        Op::UpdateRetryPolicy => (RetryPolicy, DeployedVerb::Update),
        Op::DeleteRetryPolicy => (RetryPolicy, DeployedVerb::Delete),
        Op::ViewSecurityScheme => (SecurityScheme, DeployedVerb::View),
        Op::CreateSecurityScheme => (SecurityScheme, DeployedVerb::Create),
        // The OAuth administration of a security scheme is checked today as its update.
        Op::UpdateSecurityScheme | Op::ManageMcpOauth => (SecurityScheme, DeployedVerb::Update),
        Op::DeleteSecurityScheme => (SecurityScheme, DeployedVerb::Delete),
        _ => return None,
    })
}

/// Today's agent verb for an agent part.
fn agent_verb(verb: decision::AgentVerb) -> Option<AgentVerb> {
    use decision::AgentVerb as Part;

    match verb {
        Part::Create | Part::Invoke => Some(AgentVerb::Invoke),
        Part::View => Some(AgentVerb::View),
        Part::Delete => Some(AgentVerb::Delete),
        Part::SimulateCrash => Some(AgentVerb::SimulateCrash),
        Part::Resume => Some(AgentVerb::Resume),
        Part::UpdateRevision => Some(AgentVerb::UpdateRevision),
        Part::Fork => Some(AgentVerb::Fork),
        Part::Revert => Some(AgentVerb::Revert),
        Part::ActivateProcessor => Some(AgentVerb::ActivatePlugin),
        Part::DeactivateProcessor => Some(AgentVerb::DeactivatePlugin),
        _ => None,
    }
}

/// Today's environment secret verb for a secret part.
fn secret_verb(verb: decision::SecretVerb) -> Option<EnvironmentAgentSecretVerb> {
    use decision::SecretVerb as Part;

    match verb {
        Part::View => Some(EnvironmentAgentSecretVerb::View),
        Part::Create => Some(EnvironmentAgentSecretVerb::Create),
        Part::Update => Some(EnvironmentAgentSecretVerb::Update),
        Part::Delete => Some(EnvironmentAgentSecretVerb::Delete),
        _ => None,
    }
}

/// Whether today's `checks` allow the part with `verb` of `operation`, as `decide_with_checks`
/// decides one part. Listings use it for each row and for each agent type, which have no
/// decision of their own.
pub fn checks_allow(
    surface: &EffectiveSurface,
    operation: CatalogOperation,
    verb: Verb,
    checks: &[PermissionTarget],
) -> bool {
    matches!(
        allowing_part_cards(surface, operation, verb, checks),
        Ok(Some(_))
    )
}

/// The cards of the first of `alternatives` that allows a part with `verb`, or `None` when no
/// alternative allows it. An alternative whose evaluation fails does not allow the part, and the
/// next one is tried, as today's code tries it.
fn first_allowing_alternative(
    surface: &EffectiveSurface,
    operation: CatalogOperation,
    verb: Verb,
    alternatives: &[Vec<PermissionTarget>],
) -> Result<Option<Vec<CardId>>, CardAlgebraError> {
    for alternative in alternatives {
        if let Ok(Some(cards)) = allowing_part_cards(surface, operation, verb, alternative) {
            return Ok(Some(cards));
        }
    }
    Ok(None)
}

/// The cards that allow the part with `verb` of `operation`, as [`allowing_cards`] finds them,
/// or `None` when `checks` cannot show that the caller may do the part:
/// - a management part of an operation that is not a listing, other than the view of a scope,
///   whose checks are only today's view checks of its scopes;
/// - a management part that changes a resource, whose checks are only view checks;
/// - a part of an operation on one deployed resource, without a check of that resource's class.
fn allowing_part_cards(
    surface: &EffectiveSurface,
    operation: CatalogOperation,
    verb: Verb,
    checks: &[PermissionTarget],
) -> Result<Option<Vec<CardId>>, CardAlgebraError> {
    let listing = operation.row_operation().is_some();
    let only_scope_views = is_management(verb)
        && !listing
        && !is_scope_view(verb)
        && checks.iter().all(is_scope_view_gate);
    let only_views = is_management(verb) && !is_view(verb) && checks.iter().all(is_view_check);
    let without_own_class = deployed_operation(operation).is_some()
        && !checks.iter().any(|check| deployed_check(check).is_some());
    if only_scope_views || only_views || without_own_class {
        return Ok(None);
    }
    allowing_cards(surface, operation, verb, checks)
}

/// The cards that allow every check of a part with `verb`, or `None` when the part has no check,
/// or one check does not belong to the part or is not allowed.
fn allowing_cards(
    surface: &EffectiveSurface,
    operation: CatalogOperation,
    verb: Verb,
    checks: &[PermissionTarget],
) -> Result<Option<Vec<CardId>>, CardAlgebraError> {
    if checks.is_empty() {
        return Ok(None);
    }
    let mut cards = Vec::new();
    for check in checks {
        if !check_belongs_to_part(operation, verb, check) || !surface.authorize(check)? {
            return Ok(None);
        }
        cards.extend(allowing_card(surface, check)?);
    }
    Ok(Some(cards))
}

/// The card whose grant allows `check`. A surface built from cards keeps one lower bound per card,
/// in the order of `source_card_ids`; a surface built from loose grants names no card.
fn allowing_card(
    surface: &EffectiveSurface,
    check: &PermissionTarget,
) -> Result<Option<CardId>, CardAlgebraError> {
    if surface.source_card_ids.len() != surface.lower.len() {
        return Ok(None);
    }
    for (card_id, lower) in surface.source_card_ids.iter().zip(&surface.lower) {
        if lower.allows(check)? {
            return Ok(Some(*card_id));
        }
    }
    Ok(None)
}

/// The denial of a failed part: an unknown ID for a target of a designated kind, else a `403` that
/// names no grant.
fn denial(part: &OperationPart) -> Denial {
    match part.target.kind().designated_kind() {
        Some(kind) => Denial::LooksUnknown { kind },
        None => Denial::Forbidden {
            missing_grant: None,
        },
    }
}

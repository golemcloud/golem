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

use super::class::{card_permission_classes, *};
use super::owner::{
    AccountOwnerPattern, AgentOwnerLeafPattern, AgentOwnerPattern, ApplicationOwnerPattern,
    ComponentOwnerPattern, EmptyOwnerPattern, EnvironmentOwnerPattern,
    PolymorphicAccountOwnerPattern, PolymorphicAgentOwnerPattern,
    PolymorphicApplicationOwnerPattern, PolymorphicComponentOwnerPattern,
    PolymorphicEmptyOwnerPattern, PolymorphicEnvironmentOwnerPattern, PolymorphicToolOwnerPattern,
    ToolOwnerPattern,
};
use super::pattern::{
    PermissionPattern, PolymorphicManifestPermissionPattern, PolymorphicPermissionPattern,
    RenderedPermissionFields,
};
use super::recipient::{PolymorphicRecipientPattern, RecipientPattern};

pub fn render_permission(permission: &PermissionPattern) -> Result<String, String> {
    macro_rules! render_case {
        ($($variant:ident: $class:ty,)+) => {
            match permission {
                $(PermissionPattern::$variant(pattern) => render_class_permission(
                    <$class as PermissionClass>::NAME,
                    &pattern.owner,
                    &pattern.recipient,
                    pattern.verb.as_ref(),
                    &pattern.resource,
                ),)+
            }
        };
    }

    card_permission_classes!(render_case)
}

pub fn render_permission_fields(
    permission: &PermissionPattern,
) -> Result<RenderedPermissionFields, String> {
    macro_rules! render_case {
        ($($variant:ident: $class:ty,)+) => {
            match permission {
                $(PermissionPattern::$variant(pattern) => render_class_permission_fields(
                    <$class as PermissionClass>::NAME,
                    &pattern.owner,
                    &pattern.recipient,
                    pattern.verb.as_ref(),
                    &pattern.resource,
                ),)+
            }
        };
    }

    card_permission_classes!(render_case)
}

pub fn render_polymorphic_permission(
    permission: &PolymorphicPermissionPattern,
) -> Result<String, String> {
    macro_rules! render_case {
        ($($variant:ident: $class:ty,)+) => {
            match permission {
                $(PolymorphicPermissionPattern::$variant(pattern) => render_class_permission(
                    <$class as PermissionClass>::NAME,
                    &pattern.owner,
                    &pattern.recipient,
                    pattern.verb.as_ref(),
                    &pattern.resource,
                ),)+
            }
        };
    }

    card_permission_classes!(render_case)
}

pub fn render_polymorphic_permission_fields(
    permission: &PolymorphicPermissionPattern,
) -> Result<RenderedPermissionFields, String> {
    macro_rules! render_case {
        ($($variant:ident: $class:ty,)+) => {
            match permission {
                $(PolymorphicPermissionPattern::$variant(pattern) => render_class_permission_fields(
                    <$class as PermissionClass>::NAME,
                    &pattern.owner,
                    &pattern.recipient,
                    pattern.verb.as_ref(),
                    &pattern.resource,
                ),)+
            }
        };
    }

    card_permission_classes!(render_case)
}

pub fn render_polymorphic_manifest_permission(
    permission: &PolymorphicManifestPermissionPattern,
) -> Result<String, String> {
    macro_rules! render_case {
        ($($variant:ident: $class:ty,)+) => {
            match permission {
                $(PolymorphicManifestPermissionPattern::$variant(pattern) => render_class_permission(
                    <$class as PermissionClass>::NAME,
                    &pattern.owner,
                    &pattern.recipient,
                    pattern.verb.as_ref(),
                    &pattern.resource,
                ),)+
            }
        };
    }

    card_permission_classes!(render_case)
}

fn render_class_permission<Owner, Recipient, Verb, Resource>(
    class_name: &'static str,
    owner: &Owner,
    recipient: &Recipient,
    verb: Option<&Verb>,
    resource: &Resource,
) -> Result<String, String>
where
    Owner: RenderFragment,
    Recipient: RenderFragment,
    Verb: RenderFragment,
    Resource: RenderFragment,
{
    let fields = render_class_permission_fields(class_name, owner, recipient, verb, resource)?;
    Ok(format!(
        "{}({}) @ {} : {} : {}",
        fields.class, fields.owner, fields.recipient, fields.verb, fields.resource,
    ))
}

fn render_class_permission_fields<Owner, Recipient, Verb, Resource>(
    class_name: &'static str,
    owner: &Owner,
    recipient: &Recipient,
    verb: Option<&Verb>,
    resource: &Resource,
) -> Result<RenderedPermissionFields, String>
where
    Owner: RenderFragment,
    Recipient: RenderFragment,
    Verb: RenderFragment,
    Resource: RenderFragment,
{
    Ok(RenderedPermissionFields {
        class: class_name,
        owner: owner.render_fragment()?,
        recipient: recipient.render_fragment()?,
        verb: verb
            .map(RenderFragment::render_fragment)
            .transpose()?
            .unwrap_or_else(|| "*".to_string()),
        resource: resource.render_fragment()?,
    })
}

pub(super) trait RenderFragment {
    fn render_fragment(&self) -> Result<String, String>;
}

impl RenderFragment for PolymorphicEmptyOwnerPattern {
    fn render_fragment(&self) -> Result<String, String> {
        match self {
            Self::Concrete(_) => Ok(String::new()),
        }
    }
}

impl RenderFragment for EmptyOwnerPattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(String::new())
    }
}

impl RenderFragment for PolymorphicAccountOwnerPattern {
    fn render_fragment(&self) -> Result<String, String> {
        match self {
            Self::Concrete(owner) => owner.render_fragment(),
            Self::Account => Ok("?account".to_string()),
        }
    }
}

impl RenderFragment for AccountOwnerPattern {
    fn render_fragment(&self) -> Result<String, String> {
        match self {
            Self::Any => Ok("*".to_string()),
            Self::Account { account } => Ok(account.as_str().to_string()),
        }
    }
}

impl RenderFragment for PolymorphicApplicationOwnerPattern {
    fn render_fragment(&self) -> Result<String, String> {
        match self {
            Self::Concrete(owner) => owner.render_fragment(),
            Self::AccountApplications => Ok("?account/*".to_string()),
            Self::AccountApplication { application } => Ok(format!("?account/{}", application.0)),
            Self::App => Ok("?app".to_string()),
        }
    }
}

impl RenderFragment for ApplicationOwnerPattern {
    fn render_fragment(&self) -> Result<String, String> {
        match self {
            Self::AnyApplications => Ok("*/*".to_string()),
            Self::AccountApplications { account } => Ok(format!("{}/*", account.as_str())),
            Self::Application {
                account,
                application,
            } => Ok(format!("{}/{}", account.as_str(), application.0)),
        }
    }
}

impl RenderFragment for PolymorphicEnvironmentOwnerPattern {
    fn render_fragment(&self) -> Result<String, String> {
        match self {
            Self::Concrete(owner) => owner.render_fragment(),
            Self::AccountEnvironments => Ok("?account/*/*".to_string()),
            Self::AccountApplicationEnvironments { application } => {
                Ok(format!("?account/{}/*", application.0))
            }
            Self::AccountEnvironment {
                application,
                environment,
            } => Ok(format!("?account/{}/{}", application.0, environment.0)),
            Self::ApplicationEnvironments => Ok("?app/*".to_string()),
            Self::ApplicationEnvironment { environment } => Ok(format!("?app/{}", environment.0)),
            Self::Env => Ok("?env".to_string()),
        }
    }
}

impl RenderFragment for EnvironmentOwnerPattern {
    fn render_fragment(&self) -> Result<String, String> {
        match self {
            Self::AnyEnvironments => Ok("*/*/*".to_string()),
            Self::AccountEnvironments { account } => Ok(format!("{}/*/*", account.as_str())),
            Self::ApplicationEnvironments {
                account,
                application,
            } => Ok(format!("{}/{}/*", account.as_str(), application.0)),
            Self::Environment {
                account,
                application,
                environment,
            } => Ok(format!(
                "{}/{}/{}",
                account.as_str(),
                application.0,
                environment.0
            )),
        }
    }
}

impl RenderFragment for PolymorphicComponentOwnerPattern {
    fn render_fragment(&self) -> Result<String, String> {
        match self {
            Self::Concrete(owner) => owner.render_fragment(),
            Self::AccountComponents => Ok("?account/*/*/*".to_string()),
            Self::AccountApplicationComponents { application } => {
                Ok(format!("?account/{}/*/*", application.0))
            }
            Self::AccountEnvironmentComponents {
                application,
                environment,
            } => Ok(format!("?account/{}/{}/*", application.0, environment.0)),
            Self::AccountComponent {
                application,
                environment,
                component,
            } => Ok(format!(
                "?account/{}/{}/{}",
                application.0, environment.0, component.0
            )),
            Self::ApplicationComponents => Ok("?app/*/*".to_string()),
            Self::ApplicationEnvironmentComponents { environment } => {
                Ok(format!("?app/{}/*", environment.0))
            }
            Self::ApplicationComponent {
                environment,
                component,
            } => Ok(format!("?app/{}/{}", environment.0, component.0)),
            Self::EnvComponents => Ok("?env/*".to_string()),
            Self::EnvComponent { component } => Ok(format!("?env/{}", component.0)),
            Self::Component => Ok("?component".to_string()),
        }
    }
}

impl RenderFragment for ComponentOwnerPattern {
    fn render_fragment(&self) -> Result<String, String> {
        match self {
            Self::AnyComponents => Ok("*/*/*/*".to_string()),
            Self::AccountComponents { account } => Ok(format!("{}/*/*/*", account.as_str())),
            Self::ApplicationComponents {
                account,
                application,
            } => Ok(format!("{}/{}/*/*", account.as_str(), application.0)),
            Self::EnvironmentComponents {
                account,
                application,
                environment,
            } => Ok(format!(
                "{}/{}/{}/*",
                account.as_str(),
                application.0,
                environment.0
            )),
            Self::Component {
                account,
                application,
                environment,
                component,
            } => Ok(format!(
                "{}/{}/{}/{}",
                account.as_str(),
                application.0,
                environment.0,
                component.0
            )),
        }
    }
}

/// Gives the owner text of an agent leaf: the agent ID, or `Type(*)`. The type name of a
/// concrete leaf is not part of the text.
fn render_agent_leaf(agent: &AgentOwnerLeafPattern) -> String {
    match agent {
        AgentOwnerLeafPattern::Agent(agent) => agent.agent_id.to_string(),
        AgentOwnerLeafPattern::AgentTypeWildcard(agent_type) => format!("{}(*)", agent_type.0),
    }
}

impl RenderFragment for PolymorphicAgentOwnerPattern {
    fn render_fragment(&self) -> Result<String, String> {
        match self {
            Self::Concrete(owner) => owner.render_fragment(),
            Self::AccountAgents => Ok("?account/*/*/*/*".to_string()),
            Self::AccountApplicationAgents { application } => {
                Ok(format!("?account/{}/*/*/*", application.0))
            }
            Self::AccountEnvironmentAgents {
                application,
                environment,
            } => Ok(format!("?account/{}/{}/*/*", application.0, environment.0)),
            Self::AccountComponentAgents {
                application,
                environment,
                component,
            } => Ok(format!(
                "?account/{}/{}/{}/*",
                application.0, environment.0, component.0
            )),
            Self::AccountAgent {
                application,
                environment,
                component,
                agent,
            } => Ok(format!(
                "?account/{}/{}/{}/{}",
                application.0,
                environment.0,
                component.0,
                render_agent_leaf(agent)
            )),
            Self::ApplicationAgents => Ok("?app/*/*/*".to_string()),
            Self::ApplicationEnvironmentAgents { environment } => {
                Ok(format!("?app/{}/*/*", environment.0))
            }
            Self::ApplicationComponentAgents {
                environment,
                component,
            } => Ok(format!("?app/{}/{}/*", environment.0, component.0)),
            Self::ApplicationAgent {
                environment,
                component,
                agent,
            } => Ok(format!(
                "?app/{}/{}/{}",
                environment.0,
                component.0,
                render_agent_leaf(agent)
            )),
            Self::EnvAgents => Ok("?env/*/*".to_string()),
            Self::EnvComponentAgents { component } => Ok(format!("?env/{}/*", component.0)),
            Self::EnvAgent { component, agent } => {
                Ok(format!("?env/{}/{}", component.0, render_agent_leaf(agent)))
            }
            Self::ComponentAgents => Ok("?component/*".to_string()),
            Self::ComponentAgent { agent } => {
                Ok(format!("?component/{}", render_agent_leaf(agent)))
            }
            Self::Agent => Ok("?agent".to_string()),
        }
    }
}

impl RenderFragment for AgentOwnerPattern {
    fn render_fragment(&self) -> Result<String, String> {
        match self {
            Self::AnyAgents => Ok("*/*/*/*/*".to_string()),
            Self::AccountAgents { account } => Ok(format!("{}/*/*/*/*", account.as_str())),
            Self::ApplicationAgents {
                account,
                application,
            } => Ok(format!("{}/{}/*/*/*", account.as_str(), application.0)),
            Self::EnvironmentAgents {
                account,
                application,
                environment,
            } => Ok(format!(
                "{}/{}/{}/*/*",
                account.as_str(),
                application.0,
                environment.0
            )),
            Self::ComponentAgents {
                account,
                application,
                environment,
                component,
            } => Ok(format!(
                "{}/{}/{}/{}/*",
                account.as_str(),
                application.0,
                environment.0,
                component.0
            )),
            Self::Agent {
                account,
                application,
                environment,
                component,
                agent,
            } => Ok(format!(
                "{}/{}/{}/{}/{}",
                account.as_str(),
                application.0,
                environment.0,
                component.0,
                render_agent_leaf(agent)
            )),
        }
    }
}

impl RenderFragment for PolymorphicToolOwnerPattern {
    fn render_fragment(&self) -> Result<String, String> {
        match self {
            Self::Concrete(owner) => owner.render_fragment(),
            Self::AccountTools => Ok("?account/*/*/*/*".to_string()),
            Self::AccountApplicationTools { application } => {
                Ok(format!("?account/{}/*/*/*", application.0))
            }
            Self::AccountEnvironmentTools {
                application,
                environment,
            } => Ok(format!("?account/{}/{}/*/*", application.0, environment.0)),
            Self::AccountComponentTools {
                application,
                environment,
                component,
            } => Ok(format!(
                "?account/{}/{}/{}/*",
                application.0, environment.0, component.0
            )),
            Self::AccountTool {
                application,
                environment,
                component,
                tool,
            } => Ok(format!(
                "?account/{}/{}/{}/{}",
                application.0, environment.0, component.0, tool
            )),
            Self::ApplicationTools => Ok("?app/*/*/*".to_string()),
            Self::ApplicationEnvironmentTools { environment } => {
                Ok(format!("?app/{}/*/*", environment.0))
            }
            Self::ApplicationComponentTools {
                environment,
                component,
            } => Ok(format!("?app/{}/{}/*", environment.0, component.0)),
            Self::ApplicationTool {
                environment,
                component,
                tool,
            } => Ok(format!("?app/{}/{}/{}", environment.0, component.0, tool)),
            Self::EnvTools => Ok("?env/*/*".to_string()),
            Self::EnvComponentTools { component } => Ok(format!("?env/{}/*", component.0)),
            Self::EnvTool { component, tool } => Ok(format!("?env/{}/{}", component.0, tool)),
            Self::ComponentTools => Ok("?component/*".to_string()),
            Self::ComponentTool { tool } => Ok(format!("?component/{}", tool)),
        }
    }
}

impl RenderFragment for ToolOwnerPattern {
    fn render_fragment(&self) -> Result<String, String> {
        match self {
            Self::AnyTools => Ok("*/*/*/*/*".to_string()),
            Self::AccountTools { account } => Ok(format!("{}/*/*/*/*", account.as_str())),
            Self::ApplicationTools {
                account,
                application,
            } => Ok(format!("{}/{}/*/*/*", account.as_str(), application.0)),
            Self::EnvironmentTools {
                account,
                application,
                environment,
            } => Ok(format!(
                "{}/{}/{}/*/*",
                account.as_str(),
                application.0,
                environment.0
            )),
            Self::ComponentTools {
                account,
                application,
                environment,
                component,
            } => Ok(format!(
                "{}/{}/{}/{}/*",
                account.as_str(),
                application.0,
                environment.0,
                component.0
            )),
            Self::Tool {
                account,
                application,
                environment,
                component,
                tool,
            } => Ok(format!(
                "{}/{}/{}/{}/{}",
                account.as_str(),
                application.0,
                environment.0,
                component.0,
                tool
            )),
        }
    }
}

impl RenderFragment for PolymorphicRecipientPattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(self.render())
    }
}

impl RenderFragment for RecipientPattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(self.render())
    }
}

trait VerbNames {
    const NAMES: &'static [&'static str];
}

pub fn permission_class_metadata() -> Vec<PermissionClassMetadata> {
    macro_rules! metadata_case {
        ($($variant:ident: $class:ty,)+) => {
            vec![$(
                PermissionClassMetadata {
                    class_name: <$class as PermissionClass>::NAME,
                    verbs: <<$class as PermissionClass>::Verb as VerbNames>::NAMES,
                },
            )+]
        };
    }

    card_permission_classes!(metadata_case)
}

macro_rules! render_verb {
    ($ty:ty { $($variant:ident => $name:literal),+ $(,)? }) => {
        impl $ty {
            /// The verb's name in the card syntax, for example `connect`.
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }
        }

        impl RenderFragment for $ty {
            fn render_fragment(&self) -> Result<String, String> {
                Ok(self.as_str().to_string())
            }
        }

        impl VerbNames for $ty {
            const NAMES: &'static [&'static str] = &[$($name,)+];
        }
    };
}

render_verb!(FilesystemVerb { Read => "read", Write => "write", List => "list", Stat => "stat", Delete => "delete" });
render_verb!(NetworkVerb { Connect => "connect" });
render_verb!(EnvVerb { Read => "read" });
render_verb!(OplogVerb { Read => "read" });
render_verb!(ConfigVerb { Read => "read" });
render_verb!(SecretVerb { Hold => "hold", Mint => "mint", Reveal => "reveal" });
render_verb!(AgentVerb { Invoke => "invoke", View => "view", Delete => "delete", SimulateCrash => "simulate-crash", Resume => "resume", UpdateRevision => "update-revision", Fork => "fork", Revert => "revert", CancelInvocation => "cancel-invocation", ActivatePlugin => "activate-plugin", DeactivatePlugin => "deactivate-plugin" });
render_verb!(ToolVerb { Invoke => "invoke" });
render_verb!(KvVerb { Read => "read", Write => "write", Delete => "delete", List => "list" });
render_verb!(BlobVerb { Read => "read", Write => "write", Delete => "delete", List => "list" });
render_verb!(RdbmsVerb { Query => "query", Mutate => "mutate", Unanalyzed => "unanalyzed" });
render_verb!(CardVerb { Derive => "derive", Revoke => "revoke", Inspect => "inspect", Install => "install" });
render_verb!(SystemVerb { CreateAccount => "create-account", ImpersonateUser => "impersonate-user", ViewDefaultPlan => "view-default-plan", ViewAccountSummariesReport => "view-account-summaries-report", ViewAccountCountsReport => "view-account-counts-report", OverrideDeletionHold => "override-deletion-hold" });
render_verb!(PlanVerb { View => "view", Create => "create", Update => "update" });
render_verb!(AccountVerb { View => "view", Update => "update", Delete => "delete", SetPlan => "set-plan", ViewPlan => "view-plan", HoldDeletion => "hold-deletion" });
render_verb!(AccountUsageVerb { View => "view", Update => "update" });
render_verb!(AccountTokenVerb { View => "view", Create => "create", Delete => "delete" });
render_verb!(AccountPluginVerb { View => "view", Register => "register", Delete => "delete", Restore => "restore" });
render_verb!(AccountToolReleaseVerb { View => "view", Publish => "publish", DePublish => "de-publish", Restore => "restore" });
render_verb!(AccountToolMiddlewareReleaseVerb { View => "view", Publish => "publish", DePublish => "de-publish", Restore => "restore" });
render_verb!(ApplicationVerb { View => "view", Create => "create", Update => "update", Delete => "delete" });
render_verb!(EnvironmentVerb { View => "view", Create => "create", Update => "update", Delete => "delete", Deploy => "deploy", Rollback => "rollback", ViewDeployment => "view-deployment", ViewDeploymentPlan => "view-deployment-plan", ViewAgentTypes => "view-agent-types", ViewTools => "view-tools", WriteDeploymentRecord => "write-deployment-record" });
render_verb!(EnvironmentPluginGrantVerb { View => "view", Create => "create", Delete => "delete" });
render_verb!(EnvironmentToolGrantVerb { View => "view", Create => "create", Delete => "delete", Restore => "restore" });
render_verb!(EnvironmentToolMiddlewareGrantVerb { View => "view", Create => "create", Delete => "delete", Restore => "restore" });
render_verb!(EnvironmentDomainRegistrationVerb { View => "view", Create => "create", Delete => "delete" });
render_verb!(EnvironmentSecuritySchemeVerb { View => "view", Create => "create", Update => "update", Delete => "delete", Restore => "restore" });
render_verb!(EnvironmentHttpApiDeploymentVerb { View => "view", Create => "create", Update => "update", Delete => "delete", Restore => "restore" });
render_verb!(EnvironmentMcpDeploymentVerb { View => "view", Create => "create", Update => "update", Delete => "delete", Restore => "restore" });
render_verb!(EnvironmentAgentSecretVerb { View => "view", Create => "create", Update => "update", Delete => "delete", Restore => "restore" });
render_verb!(EnvironmentResourceDefinitionVerb { View => "view", Create => "create", Update => "update", Delete => "delete", Restore => "restore" });
render_verb!(EnvironmentRetryPolicyVerb { View => "view", Create => "create", Update => "update", Delete => "delete", Restore => "restore" });
render_verb!(EnvironmentVolumeVerb { View => "view", Create => "create", Update => "update", Delete => "delete" });
render_verb!(ComponentVerb { View => "view", Create => "create", Update => "update", Delete => "delete" });
render_verb!(AccountOauth2IdentityVerb { View => "view", Link => "link", Unlink => "unlink" });
render_verb!(EnvironmentInitialFilesVerb { View => "view", Update => "update", Delete => "delete", List => "list" });
render_verb!(EnvironmentKvBucketVerb { View => "view", Create => "create", Delete => "delete", Clear => "clear" });
render_verb!(EnvironmentBlobBucketVerb { View => "view", Create => "create", Delete => "delete", Clear => "clear" });
render_verb!(AccountPermissionShareVerb { View => "view", Create => "create", Update => "update", Delete => "delete" });

impl RenderFragment for AccountResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(String::new())
    }
}
impl RenderFragment for ApplicationResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(String::new())
    }
}
impl RenderFragment for AccountUsageResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(String::new())
    }
}
impl RenderFragment for SystemResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(String::new())
    }
}

fn render_dot_segments<T>(segments: &[T], render: impl FnMut(&T) -> String) -> String {
    segments.iter().map(render).collect::<Vec<_>>().join(".")
}

fn render_slash_segments<T>(segments: &[T], render: impl FnMut(&T) -> String) -> String {
    format!(
        "/{}",
        segments.iter().map(render).collect::<Vec<_>>().join("/")
    )
}

impl RenderFragment for FilesystemResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        match self {
            Self::Path(path) => Ok(render_slash_segments(
                &path.segments,
                |segment| match segment {
                    FilesystemPathSegmentPattern::Literal(value) => value.clone(),
                    FilesystemPathSegmentPattern::Star => "*".to_string(),
                    FilesystemPathSegmentPattern::GlobStar => "**".to_string(),
                },
            )),
        }
    }
}

impl RenderFragment for NetworkResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::HostPort { host, ports } => {
                let host = render_network_host(host);
                match ports {
                    PortPattern::Any => host,
                    PortPattern::Single(port) => format!("{host}:{port}"),
                    PortPattern::Range { start, end } => format!("{host}:{start}-{end}"),
                }
            }
            Self::SocketAddress { host, port, .. } => {
                format!("{}:{port}", render_network_host(host))
            }
            Self::Lookup { host } => render_network_host(host),
        })
    }
}

fn render_network_host(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

impl RenderFragment for EnvResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::VarName(name) => name.0.clone(),
        })
    }
}

impl RenderFragment for OplogResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::Range { start, end } => [
                start.map(|value| format!("start={value}")),
                end.map(|value| format!("end={value}")),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(":"),
        })
    }
}

macro_rules! render_dot_key_resource {
    ($resource:ty, $path:ident, $segment:ident, $any:ident, $key_variant:ident) => {
        impl RenderFragment for $resource {
            fn render_fragment(&self) -> Result<String, String> {
                Ok(match self {
                    Self::$any => "*".to_string(),
                    Self::$key_variant($path) => {
                        render_dot_segments(&$path.segments, |segment| match segment {
                            $segment::Literal(value) => value.clone(),
                            $segment::Star => "*".to_string(),
                            $segment::GlobStar => "**".to_string(),
                        })
                    }
                })
            }
        }
    };
}

render_dot_key_resource!(
    ConfigResourcePattern,
    path,
    ConfigKeySegmentPattern,
    Any,
    Key
);
render_dot_key_resource!(
    SecretResourcePattern,
    path,
    SecretKeySegmentPattern,
    Any,
    Key
);
render_dot_key_resource!(
    EnvironmentAgentSecretResourcePattern,
    path,
    EnvironmentAgentSecretKeySegmentPattern,
    Any,
    Key
);

impl RenderFragment for AgentResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::Method(name) => name.0.clone(),
            Self::OplogIndex(index) => index.to_string(),
            Self::InvocationId(AgentInvocationIdPattern::Uuid(id)) => id.to_string(),
            Self::InvocationId(AgentInvocationIdPattern::Identifier(id)) => id.0.clone(),
            Self::PluginName(name) => name.0.clone(),
            Self::Empty => String::new(),
        })
    }
}

impl RenderFragment for ToolResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::AnyInvocation => "*".to_string(),
            Self::Request(_) => return Err("a tool request is not a permission pattern".into()),
            Self::Invocation(invocation) => {
                let command = if invocation.command_path.is_empty() {
                    ".".to_string()
                } else {
                    invocation
                        .command_path
                        .iter()
                        .map(|part| part.0.clone())
                        .collect::<Vec<_>>()
                        .join(".")
                };
                let mut parts = vec![command];
                parts.extend(invocation.flags.iter().map(|flag| match &flag.value {
                    Some(value) => format!("--{}={}", flag.name.0, render_tool_value(value)),
                    None => format!("--{}", flag.name.0),
                }));
                if !invocation.positionals.is_empty() {
                    parts.push("--".into());
                    parts.extend(invocation.positionals.iter().map(render_tool_value));
                }
                parts.join(" ")
            }
        })
    }
}

fn render_tool_value(value: &ToolValuePattern) -> String {
    let value = value.render_glob();
    if value.is_empty() || value.chars().any(char::is_whitespace) {
        format!("\"{value}\"")
    } else {
        value
    }
}

impl RenderFragment for KvResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        let Self::StoreKey { store, key_pattern } = self;
        Ok(format!("{store}.{key_pattern}"))
    }
}
impl RenderFragment for BlobResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        let Self::BucketKey {
            bucket,
            key_pattern,
        } = self;
        Ok(format!("{bucket}.{key_pattern}"))
    }
}
impl RenderFragment for RdbmsResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Table {
                database,
                schema,
                table,
            } => format!("{database}.{schema}.{table}"),
            Self::Database { database } => format!("database({database})"),
        })
    }
}
impl RenderFragment for CardResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::InstallTarget(target) => target.render(),
        })
    }
}
impl RenderFragment for PlanResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::Plan(PlanIdPattern::Identifier(id)) => id.0.clone(),
            Self::Plan(PlanIdPattern::PlanId(id)) => id.to_string(),
        })
    }
}
impl RenderFragment for AccountTokenResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::Token(id) => id.to_string(),
        })
    }
}
impl RenderFragment for AccountPluginResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::Name(name) => name.0.clone(),
        })
    }
}
impl RenderFragment for AccountToolReleaseResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::Name(name) => name.to_string(),
        })
    }
}
impl RenderFragment for AccountToolMiddlewareReleaseResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::Name(name) => name.to_string(),
        })
    }
}
impl RenderFragment for AccountPermissionShareResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::Name(name) => name.0.clone(),
        })
    }
}
impl RenderFragment for AccountOauth2IdentityResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::Identity {
                provider,
                external_id,
            } => format!("{provider}/{external_id}"),
        })
    }
}
impl RenderFragment for EnvironmentResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::Revision { revision } => format!("@rev={revision}"),
        })
    }
}

macro_rules! render_environment_named_resource {
    ($($ty:ty),+ $(,)?) => {$(
        impl RenderFragment for $ty {
            fn render_fragment(&self) -> Result<String, String> {
                Ok(match self { Self::Any => "*".to_string(), Self::Name(name) => name.0.clone() })
            }
        }
    )+};
}

render_environment_named_resource!(
    EnvironmentPluginGrantResourcePattern,
    EnvironmentSecuritySchemeResourcePattern,
    EnvironmentMcpDeploymentResourcePattern,
    EnvironmentResourceDefinitionResourcePattern,
    EnvironmentRetryPolicyResourcePattern,
    EnvironmentKvBucketResourcePattern,
    EnvironmentBlobBucketResourcePattern,
    EnvironmentVolumeResourcePattern,
);

impl RenderFragment for EnvironmentToolGrantResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::Name(name) => name.to_string(),
        })
    }
}
impl RenderFragment for EnvironmentToolMiddlewareGrantResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::Name(name) => name.to_string(),
        })
    }
}

impl RenderFragment for EnvironmentDomainRegistrationResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::Domain(domain) => domain
                .labels
                .iter()
                .map(|label| label.0.clone())
                .collect::<Vec<_>>()
                .join("."),
        })
    }
}
impl RenderFragment for EnvironmentHttpApiDeploymentResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::DomainPath { domain, path_glob } => format!("{domain}.{path_glob}"),
        })
    }
}
impl RenderFragment for ComponentResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        Ok(match self {
            Self::Any => "*".to_string(),
            Self::Revision { revision } => format!("@rev={revision}"),
        })
    }
}
impl RenderFragment for EnvironmentInitialFilesResourcePattern {
    fn render_fragment(&self) -> Result<String, String> {
        let Self::Path(path) = self;
        Ok(render_slash_segments(
            &path.segments,
            |segment| match segment {
                EnvironmentInitialFilesPathSegmentPattern::Literal(value) => value.clone(),
                EnvironmentInitialFilesPathSegmentPattern::Star => "*".to_string(),
                EnvironmentInitialFilesPathSegmentPattern::GlobStar => "**".to_string(),
            },
        ))
    }
}

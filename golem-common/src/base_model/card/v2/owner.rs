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

use super::parsing::quoted_text;
use super::{CardId, ParseError};
use crate::base_model::account_path::AccountPath;
use crate::base_model::agent::AgentTypeName;
use crate::base_model::application::ApplicationName;
use crate::base_model::authority::{
    AccountVerb, ArtifactVerb, Class, EntityIdText, PackageVerb, Verb,
};
use crate::base_model::caller::write_string;
use crate::base_model::environment::EnvironmentName;
use crate::base_model::sealed_id::{SealedId, SealedIdKind};
use crate::base_model::tool::ToolName;
use crate::base_model::{AgentFingerprint, AgentId, OplogIndex, PromiseId};
use std::fmt::{Display, Formatter};
use std::str::FromStr;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AccountPattern {
    Holder,
    Exact(AccountPath),
    Subtree(AccountPath),
}

impl FromStr for AccountPattern {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = || ParseError::InvalidOwner(text.into());
        match text.strip_suffix("/**") {
            None if text == "?account" => Ok(Self::Holder),
            None => text.parse().map(Self::Exact).map_err(|_| invalid()),
            Some("") => Ok(Self::Subtree(AccountPath::root())),
            Some("/") => Err(invalid()),
            Some(path) => path.parse().map(Self::Subtree).map_err(|_| invalid()),
        }
    }
}

impl Display for AccountPattern {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Holder => f.write_str("?account"),
            Self::Exact(path) => Display::fmt(path, f),
            Self::Subtree(path) if path.is_root() => f.write_str("/**"),
            Self::Subtree(path) => write!(f, "{path}/**"),
        }
    }
}

text_codec!(AccountPattern);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EnvironmentPattern {
    Holder,
    HolderApplication,
    Path {
        account: AccountPattern,
        application: Option<ApplicationName>,
        environment: Option<EnvironmentName>,
    },
}

impl FromStr for EnvironmentPattern {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "?env" => return Ok(Self::Holder),
            "?app/*" => return Ok(Self::HolderApplication),
            _ => {}
        }
        let invalid = || ParseError::InvalidOwner(text.into());
        let (account, rest) = text.split_once("/-/").ok_or_else(invalid)?;
        if account == "/" {
            return Err(invalid());
        }
        let account: AccountPattern = if account.is_empty() { "/" } else { account }.parse()?;
        if matches!(account, AccountPattern::Subtree(_)) {
            return Err(invalid());
        }
        let (application, environment) = rest.split_once('/').ok_or_else(invalid)?;
        if environment.contains('/') || (application == "*" && environment != "*") {
            return Err(invalid());
        }
        Ok(Self::Path {
            account,
            application: if application == "*" {
                None
            } else {
                Some(ApplicationName::try_from(application).map_err(|_| invalid())?)
            },
            environment: if environment == "*" {
                None
            } else {
                Some(EnvironmentName::try_from(environment).map_err(|_| invalid())?)
            },
        })
    }
}

impl Display for EnvironmentPattern {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Holder => f.write_str("?env"),
            Self::HolderApplication => f.write_str("?app/*"),
            Self::Path {
                account,
                application,
                environment,
            } => write!(
                f,
                "{}/-/{}/{}",
                account.to_string().trim_end_matches('/'),
                application.as_ref().map(|n| n.0.as_str()).unwrap_or("*"),
                environment.as_ref().map(|n| n.0.as_str()).unwrap_or("*")
            ),
        }
    }
}

text_codec!(EnvironmentPattern);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum OwnerPattern {
    Account(AccountPattern),
    Environment(EnvironmentPattern),
    AgentType {
        environment: EnvironmentPattern,
        agent_type: AgentTypeName,
    },
    Agent(AgentId),
    HolderAgent,
    Tool {
        environment: EnvironmentPattern,
        tool_name: ToolName,
    },
    ToolField(Vec<String>),
    ToolSelf,
    Entity(EntityIdText),
}

impl FromStr for OwnerPattern {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = || ParseError::InvalidOwner(text.into());
        match text {
            "?agent" => return Ok(Self::HolderAgent),
            "{ self }" => return Ok(Self::ToolSelf),
            _ => {}
        }
        if let Some(field) = text
            .strip_prefix("{ field: ")
            .and_then(|t| t.strip_suffix(" }"))
        {
            let path = quoted_text(field)?;
            if path.split('.').any(|s| {
                s.is_empty()
                    || !s.bytes().enumerate().all(|(i, c)| {
                        c.is_ascii_alphabetic()
                            || c == b'_'
                            || (i > 0 && (c.is_ascii_digit() || c == b'-'))
                    })
            }) {
                return Err(invalid());
            }
            return Ok(Self::ToolField(
                path.split('.').map(str::to_owned).collect(),
            ));
        }
        if let Ok(id) = text.parse::<AgentId>()
            && id.is_issued()
        {
            return Ok(Self::Agent(id));
        }
        if let Ok(environment) = text.parse::<EnvironmentPattern>() {
            return Ok(Self::Environment(environment));
        }
        if let Some((environment, leaf)) = text.rsplit_once('/')
            && let Ok(environment) = environment.parse::<EnvironmentPattern>()
        {
            return match leaf.strip_suffix("(*)") {
                Some(name)
                    if name.is_empty()
                        || name.chars().any(|c| {
                            c.is_whitespace() || c.is_control() || "?*()@:{}[]".contains(c)
                        }) =>
                {
                    Err(invalid())
                }
                Some(name) => Ok(Self::AgentType {
                    environment,
                    agent_type: AgentTypeName(name.into()),
                }),
                None => Ok(Self::Tool {
                    environment,
                    tool_name: ToolName::try_from(leaf).map_err(|_| invalid())?,
                }),
            };
        }
        text.parse().map(Self::Account)
    }
}

impl OwnerPattern {
    /// Reads an exact entity ID only in a class that governs such entities: an invocation ID in
    /// `invocation`; a card ID, a promise ID, an invocation ID or a sealed webhook ID in `card`; a
    /// promise ID in `promise`; and an opaque ID in `webhook`, `artifact` and `package`. `card`
    /// takes no other opaque ID, because it could not tell an artifact or a 1.6 name from any
    /// other text. A sealed webhook ID is recognized by its form alone, without its key. Other
    /// owners use the shared selector grammar, which reads an issued agent ID first.
    pub fn parse_for_class(class: Class, text: &str) -> Result<Self, ParseError> {
        if let Ok(owner) = text.parse() {
            return Ok(owner);
        }
        let entity = match class {
            Class::Invocation => is_invocation_id(text),
            Class::Card => {
                text.parse::<CardId>().is_ok()
                    || is_promise_id(text)
                    || is_invocation_id(text)
                    || SealedId::is_well_formed(SealedIdKind::Webhook, text)
            }
            Class::Promise => is_promise_id(text),
            Class::Webhook | Class::Artifact | Class::Package => {
                !text.is_empty()
                    && text.as_bytes()[0].is_ascii_alphanumeric()
                    && text.bytes().all(|c| {
                        c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b'/' | b':')
                    })
            }
            _ => false,
        };
        if entity {
            Ok(Self::Entity(EntityIdText(text.into())))
        } else {
            Err(ParseError::InvalidOwner(text.into()))
        }
    }

    /// Whether a grant of `class` may name this owner, for `verb` or, with `None`, for `*`.
    /// Most classes accept an account subtree; `artifact : read` takes one artifact, and
    /// `account : view-installation` takes only `/` or `/**`. An entity ID, the tool at a field
    /// and the tool itself are owners only in the classes that govern them.
    pub fn validate_for_class(&self, class: Class, verb: Option<Verb>) -> Result<(), ParseError> {
        let account = matches!(self, Self::Account(_));
        let subtree = matches!(self, Self::Account(AccountPattern::Subtree(_)));
        let environment = matches!(self, Self::Environment(_));
        let wide = environment || subtree;
        let agent = matches!(
            self,
            Self::Agent(_) | Self::HolderAgent | Self::AgentType { .. }
        );
        let tool = matches!(self, Self::Tool { .. });
        let tool_self = matches!(self, Self::ToolSelf);
        let entity = matches!(self, Self::Entity(_));
        let admitted = match class {
            Class::Filesystem | Class::PrincipalSecret => wide || agent || tool || tool_self,
            Class::Oplog => wide || agent || tool,
            Class::Agent => wide || agent,
            Class::Tool => wide || tool || matches!(self, Self::ToolField(_)),
            Class::Invocation => wide || agent || tool || entity,
            Class::Promise | Class::Webhook => wide || entity,
            Class::Artifact => match verb {
                Some(Verb::Artifact(ArtifactVerb::Read)) => entity,
                Some(Verb::Artifact(ArtifactVerb::View)) => wide,
                _ => wide || entity,
            },
            Class::Package => match verb {
                Some(Verb::Package(PackageVerb::Publish)) => account,
                Some(_) => entity || subtree,
                None => account || entity,
            },
            Class::Card => account || environment || entity,
            Class::Account => match verb {
                Some(Verb::Account(AccountVerb::ViewInstallation)) => matches!(
                    self,
                    Self::Account(AccountPattern::Exact(path) | AccountPattern::Subtree(path))
                        if path.is_root()
                ),
                _ => account,
            },
            Class::Network
            | Class::Plan
            | Class::AccountUsage
            | Class::AccountPermissionShare
            | Class::AccountDomainRegistration => account,
            Class::Application | Class::Environment | Class::Domain | Class::Protocol => {
                account || environment
            }
            Class::Secret
            | Class::SharedConfig
            | Class::Quota
            | Class::Kv
            | Class::Blob
            | Class::Rdbms
            | Class::EnvironmentDomainRegistration
            | Class::EnvironmentInitialFiles
            | Class::EnvironmentKvBucket
            | Class::EnvironmentBlobBucket
            | Class::Component => wide,
        };
        if admitted {
            Ok(())
        } else {
            Err(ParseError::InvalidOwnerForClass {
                class: class.name().into(),
                owner: self.to_string(),
            })
        }
    }
}

/// Accepts only the canonical text of an invocation ID: a lowercase hyphenated UUID.
fn is_invocation_id(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|id| id.hyphenated().to_string() == text)
}

/// Accepts only the canonical text of a promise ID: `<issued agent ID>/<fingerprint>/<oplog index>`.
fn is_promise_id(text: &str) -> bool {
    let mut parts = text.rsplitn(3, '/');
    let (Some(index), Some(fingerprint), Some(agent_id)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let (Ok(agent_id), Ok(fingerprint), Ok(index)) = (
        agent_id.parse::<AgentId>(),
        fingerprint.parse::<Uuid>(),
        index.parse::<u64>(),
    ) else {
        return false;
    };
    agent_id.is_issued()
        && PromiseId {
            agent_id,
            fingerprint: AgentFingerprint(fingerprint),
            oplog_idx: OplogIndex::from_u64(index),
        }
        .to_string()
            == text
}

impl Display for OwnerPattern {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Account(account) => Display::fmt(account, f),
            Self::Environment(environment) => Display::fmt(environment, f),
            Self::AgentType {
                environment,
                agent_type,
            } => write!(f, "{environment}/{}(*)", agent_type.0),
            Self::Agent(id) => Display::fmt(id, f),
            Self::HolderAgent => f.write_str("?agent"),
            Self::Tool {
                environment,
                tool_name,
            } => write!(f, "{environment}/{tool_name}"),
            Self::ToolField(path) => {
                f.write_str("{ field: ")?;
                write_string(f, &path.join("."))?;
                f.write_str(" }")
            }
            Self::ToolSelf => f.write_str("{ self }"),
            Self::Entity(id) => f.write_str(&id.0),
        }
    }
}

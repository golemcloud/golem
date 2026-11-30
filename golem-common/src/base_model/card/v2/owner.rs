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

use super::ParseError;
use crate::base_model::AgentId;
use crate::base_model::account_path::AccountPath;
use crate::base_model::agent::AgentTypeName;
use crate::base_model::application::ApplicationName;
use crate::base_model::authority::{Class, EntityIdText};
use crate::base_model::environment::EnvironmentName;
use crate::base_model::tool::ToolName;
use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AccountPattern {
    Holder,
    Exact(AccountPath),
    Subtree(AccountPath),
}

impl FromStr for AccountPattern {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text == "?account" {
            return Ok(Self::Holder);
        }
        if text == "/**" {
            return Ok(Self::Subtree(AccountPath::root()));
        }
        if let Some(path) = text.strip_suffix("/**") {
            if path == "/" {
                return Err(ParseError::InvalidOwner(text.into()));
            }
            return path
                .parse()
                .map(Self::Subtree)
                .map_err(|_| ParseError::InvalidOwner(text.into()));
        }
        text.parse()
            .map(Self::Exact)
            .map_err(|_| ParseError::InvalidOwner(text.into()))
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

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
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

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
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
        if text == "?agent" {
            return Ok(Self::HolderAgent);
        }
        if text == "{ self }" {
            return Ok(Self::ToolSelf);
        }
        if let Some(field) = text
            .strip_prefix("{ field: ")
            .and_then(|t| t.strip_suffix(" }"))
        {
            let path = super::parsing::quoted_text(field)?;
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
            if let Some(name) = leaf.strip_suffix("(*)") {
                if name.is_empty()
                    || name
                        .chars()
                        .any(|c| c.is_whitespace() || c.is_control() || "?*()@:{}[]".contains(c))
                {
                    return Err(invalid());
                }
                return Ok(Self::AgentType {
                    environment,
                    agent_type: AgentTypeName(name.into()),
                });
            }
            return Ok(Self::Tool {
                environment,
                tool_name: ToolName::try_from(leaf).map_err(|_| invalid())?,
            });
        }
        text.parse().map(Self::Account)
    }
}

impl OwnerPattern {
    /// Reads an exact entity ID only in a class that governs such entities. Other owners use
    /// the shared selector grammar.
    pub fn parse_for_class(class: Class, text: &str) -> Result<Self, ParseError> {
        if let Ok(owner) = text.parse() {
            return Ok(owner);
        }
        if matches!(
            class,
            Class::Invocation
                | Class::Promise
                | Class::Webhook
                | Class::Artifact
                | Class::Package
                | Class::Card
        ) && !text.is_empty()
            && text.as_bytes()[0].is_ascii_alphanumeric()
            && text
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b'/' | b':'))
        {
            return Ok(Self::Entity(EntityIdText(text.into())));
        }
        Err(ParseError::InvalidOwner(text.into()))
    }

    /// The secret classes distinguish environment-owned secrets from principal-owned secrets.
    /// Other classes apply their catalog's owner rules separately.
    pub fn validate_for_class(&self, class: Class) -> Result<(), ParseError> {
        let wider = matches!(
            self,
            Self::Environment(_) | Self::Account(AccountPattern::Subtree(_))
        );
        let principal = matches!(
            self,
            Self::Agent(_)
                | Self::HolderAgent
                | Self::AgentType { .. }
                | Self::Tool { .. }
                | Self::ToolSelf
        );
        if (class == Class::Secret && !wider)
            || (class == Class::PrincipalSecret && !(wider || principal))
        {
            return Err(ParseError::InvalidOwnerForClass {
                class: class.name().into(),
                owner: self.to_string(),
            });
        }
        Ok(())
    }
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
            Self::ToolField(path) => write!(
                f,
                "{{ field: {} }}",
                serde_json::to_string(&path.join(".")).map_err(|_| std::fmt::Error)?
            ),
            Self::ToolSelf => f.write_str("{ self }"),
            Self::Entity(id) => f.write_str(&id.0),
        }
    }
}

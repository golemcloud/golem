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

use super::{CardId, OwnerPattern, ParseError, Recipient};
use crate::base_model::authority::{
    AccountVerb, AgentVerb, CardVerb, Class, NetworkVerb, PrincipalSecretVerb, SecretVerb,
    ToolVerb, Verb,
};
use crate::base_model::caller::Pair;
use crate::base_model::card::ResourcePattern as ParseResource;
use crate::base_model::card::rendering::RenderFragment;
use crate::base_model::card::{
    BlobResourcePattern, FilesystemResourcePattern, KvResourcePattern, NetworkResourcePattern,
    OplogResourcePattern, RdbmsResourcePattern, SecretResourcePattern, ToolResourcePattern,
};
use crate::base_model::{AgentFingerprint, AgentId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::{Display, Formatter};

/// A grant whose class, owner, verb and resource satisfy the class catalog. Every constructor
/// and decoder checks the catalog, so no value holds a verb, an owner or a resource that its
/// class does not take.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "GrantRecord", into = "GrantRecord")]
pub struct Grant {
    class: Class,
    owner: OwnerPattern,
    pub recipient: Recipient,
    verb: Option<Verb>,
    resource: ResourcePattern,
    /// Issuance records the current fingerprint of every agent named by ID in the owner or
    /// recipient. Fingerprints are record data and never part of the grant's text.
    pub agent_fingerprints: BTreeMap<AgentId, AgentFingerprint>,
}

impl Grant {
    pub fn new(
        class: Class,
        owner: OwnerPattern,
        recipient: Recipient,
        verb: Option<Verb>,
        resource: ResourcePattern,
    ) -> Result<Self, ParseError> {
        if let Some(verb) = verb
            && verb.class() != class
        {
            return Err(ParseError::UnknownVerb {
                class: class.name().into(),
                verb: verb.name().into(),
            });
        }
        owner.validate_for_class(class, verb)?;
        let text = resource.to_string();
        if contains_placeholder(&text) {
            return Err(ParseError::PlaceholderInResource);
        }
        if !resource.admitted(class, verb) {
            return Err(ParseError::InvalidResource {
                class: class.name().into(),
                resource: text,
            });
        }
        Ok(Self {
            class,
            owner,
            recipient,
            verb,
            resource,
            agent_fingerprints: BTreeMap::new(),
        })
    }

    pub fn class(&self) -> Class {
        self.class
    }

    pub fn owner(&self) -> &OwnerPattern {
        &self.owner
    }

    /// `None` is the wildcard verb, not a second list of class verbs.
    pub fn verb(&self) -> Option<Verb> {
        self.verb
    }

    pub fn resource(&self) -> &ResourcePattern {
        &self.resource
    }

    /// Whether this grant's verb names `verb`. A wildcard names the verbs that [`star_covers`]
    /// admits and that this grant's owner may hold, so `account(/acme/**) : *` does not name
    /// `view-installation`. Owners and resources are not compared.
    pub fn covers_verb(&self, verb: Verb) -> bool {
        verb.class() == self.class
            && match self.verb {
                Some(named) => named == verb,
                None => {
                    star_covers(verb)
                        && self
                            .owner
                            .validate_for_class(self.class, Some(verb))
                            .is_ok()
                }
            }
    }
}

/// Whether the wildcard verb covers `verb`. `limit`, the management verbs of `secret` and
/// `principal-secret`, the tool verb `view` and the network verb `prove-identity` must be named.
pub fn star_covers(verb: Verb) -> bool {
    !matches!(
        verb,
        Verb::Agent(AgentVerb::Limit)
            | Verb::Tool(ToolVerb::Limit | ToolVerb::View)
            | Verb::Account(AccountVerb::Limit)
            | Verb::Network(NetworkVerb::ProveIdentity)
            | Verb::Secret(
                SecretVerb::View | SecretVerb::Create | SecretVerb::Update | SecretVerb::Delete
            )
            | Verb::PrincipalSecret(PrincipalSecretVerb::Update)
    )
}

pub(super) fn contains_placeholder(resource: &str) -> bool {
    ["?account", "?app", "?env", "?agent", "?component", "${"]
        .iter()
        .any(|slot| resource.contains(slot))
}

fn plain_text(text: &str) -> bool {
    !text.is_empty()
        && text != "*"
        && !text.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '@' | '[' | ']' | '{' | '}')
        })
}

/// A domain under an account's wildcard registration: lowercase DNS labels, at least two of
/// them, with no wildcard and no IP address.
fn is_domain(text: &str) -> bool {
    let labels: Vec<&str> = text.split('.').collect();
    labels.len() >= 2
        && !labels.last().unwrap().bytes().all(|c| c.is_ascii_digit())
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub(super) struct GrantRecord {
    pub(super) class: Class,
    pub(super) owner: OwnerPattern,
    pub(super) recipient: Recipient,
    pub(super) verb: Option<Verb>,
    pub(super) resource: ResourcePattern,
    pub(super) agent_fingerprints: BTreeMap<AgentId, AgentFingerprint>,
}

impl TryFrom<GrantRecord> for Grant {
    type Error = ParseError;

    fn try_from(record: GrantRecord) -> Result<Self, Self::Error> {
        let mut grant = Self::new(
            record.class,
            record.owner,
            record.recipient,
            record.verb,
            record.resource,
        )?;
        grant.agent_fingerprints = record.agent_fingerprints;
        Ok(grant)
    }
}

impl From<Grant> for GrantRecord {
    fn from(grant: Grant) -> Self {
        Self {
            class: grant.class,
            owner: grant.owner,
            recipient: grant.recipient,
            verb: grant.verb,
            resource: grant.resource,
            agent_fingerprints: grant.agent_fingerprints,
        }
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinarySerializer for Grant {
    fn serialize<O: desert_rust::BinaryOutput>(
        &self,
        context: &mut desert_rust::SerializationContext<O>,
    ) -> desert_rust::Result<()> {
        desert_rust::BinarySerializer::serialize(&GrantRecord::from(self.clone()), context)
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinaryDeserializer for Grant {
    fn deserialize(
        context: &mut desert_rust::DeserializationContext<'_>,
    ) -> desert_rust::Result<Self> {
        let record: GrantRecord = desert_rust::BinaryDeserializer::deserialize(context)?;
        Self::try_from(record)
            .map_err(|error| desert_rust::Error::DeserializationFailure(error.to_string()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum ResourcePattern {
    Any,
    Empty,
    Filesystem(FilesystemResourcePattern),
    Network(NetworkResourcePattern),
    Secret(SecretResourcePattern),
    Tool(ToolResourcePattern),
    Oplog(OplogResourcePattern),
    Kv(KvResourcePattern),
    Blob(BlobResourcePattern),
    Rdbms(RdbmsResourcePattern),
    Pair(Pair),
    Card(CardId),
    Text(String),
}

impl ResourcePattern {
    pub fn parse(class: Class, text: &str) -> Result<Self, ParseError> {
        let invalid = || ParseError::InvalidResource {
            class: class.name().into(),
            resource: text.into(),
        };
        if text == "*" {
            return Ok(Self::Any);
        }
        if text.is_empty() {
            return Ok(Self::Empty);
        }
        match class {
            Class::Filesystem => FilesystemResourcePattern::parse_resource(text)
                .map(Self::Filesystem)
                .map_err(|_| invalid()),
            Class::Network => NetworkResourcePattern::parse_resource(text)
                .map(Self::Network)
                .map_err(|_| invalid()),
            Class::Secret | Class::PrincipalSecret => SecretResourcePattern::parse_resource(text)
                .map(Self::Secret)
                .map_err(|_| invalid()),
            Class::Tool => ToolResourcePattern::parse_resource(text)
                .map(Self::Tool)
                .map_err(|_| invalid()),
            Class::Oplog => OplogResourcePattern::parse_resource(text)
                .map(Self::Oplog)
                .map_err(|_| invalid()),
            Class::Kv => KvResourcePattern::parse_resource(text)
                .map(Self::Kv)
                .map_err(|_| invalid()),
            Class::Blob => BlobResourcePattern::parse_resource(text)
                .map(Self::Blob)
                .map_err(|_| invalid()),
            Class::Rdbms => RdbmsResourcePattern::parse_resource(text)
                .map(Self::Rdbms)
                .map_err(|_| invalid()),
            Class::Card if text.starts_with('(') => {
                text.parse().map(Self::Pair).map_err(|_| invalid())
            }
            Class::Card => text.parse().map(Self::Card).map_err(|_| invalid()),
            _ if plain_text(text) => Ok(Self::Text(text.into())),
            _ => Err(invalid()),
        }
    }

    /// Whether a grant of `class` with `verb` may name this resource. `card : install` takes a
    /// destination pair, `card : revoke` and `card : inspect` take a card ID, and a wildcard
    /// `card` grant takes only `*`. A wildcard domain registration takes one domain.
    /// `agent : invoke` and `agent : create` select methods and `tool : invoke` selects commands;
    /// every other named `agent` or `tool` verb takes an empty resource or `*`.
    fn admitted(&self, class: Class, verb: Option<Verb>) -> bool {
        let selects = matches!(
            verb,
            Some(Verb::Agent(AgentVerb::Invoke | AgentVerb::Create) | Verb::Tool(ToolVerb::Invoke))
        );
        let selects_nothing = matches!(verb, Some(Verb::Agent(_) | Verb::Tool(_))) && !selects;
        match self {
            Self::Any => true,
            Self::Empty => {
                !selects && !matches!(class, Class::Card | Class::AccountDomainRegistration)
            }
            Self::Filesystem(_) => class == Class::Filesystem,
            Self::Network(_) => class == Class::Network,
            Self::Secret(_) => matches!(class, Class::Secret | Class::PrincipalSecret),
            Self::Tool(_) => class == Class::Tool && !selects_nothing,
            Self::Oplog(_) => class == Class::Oplog,
            Self::Kv(_) => class == Class::Kv,
            Self::Blob(_) => class == Class::Blob,
            Self::Rdbms(_) => class == Class::Rdbms,
            Self::Pair(_) => verb == Some(Verb::Card(CardVerb::Install)),
            Self::Card(_) => matches!(verb, Some(Verb::Card(CardVerb::Revoke | CardVerb::Inspect))),
            Self::Text(text) => {
                plain_text(text)
                    && !selects_nothing
                    && !matches!(
                        class,
                        Class::Filesystem
                            | Class::Network
                            | Class::Secret
                            | Class::PrincipalSecret
                            | Class::Tool
                            | Class::Oplog
                            | Class::Kv
                            | Class::Blob
                            | Class::Rdbms
                            | Class::Card
                    )
                    && (class != Class::AccountDomainRegistration || is_domain(text))
            }
        }
    }
}

impl Display for ResourcePattern {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Any => return f.write_str("*"),
            Self::Empty => return Ok(()),
            Self::Filesystem(r) => r.render_fragment(),
            Self::Network(r) => r.render_fragment(),
            Self::Secret(r) => r.render_fragment(),
            Self::Tool(r) => r.render_fragment(),
            Self::Oplog(r) => r.render_fragment(),
            Self::Kv(r) => r.render_fragment(),
            Self::Blob(r) => r.render_fragment(),
            Self::Rdbms(r) => r.render_fragment(),
            Self::Pair(pair) => return Display::fmt(pair, f),
            Self::Card(id) => return Display::fmt(id, f),
            Self::Text(text) => return f.write_str(text),
        }
        .map_err(|_| std::fmt::Error)?;
        f.write_str(&text)
    }
}

impl Display for Grant {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}({}) @ {} : {} :",
            self.class.name(),
            self.owner,
            self.recipient,
            self.verb.map(|v| v.name()).unwrap_or("*")
        )?;
        if self.resource != ResourcePattern::Empty {
            write!(f, " {}", self.resource)?;
        }
        Ok(())
    }
}

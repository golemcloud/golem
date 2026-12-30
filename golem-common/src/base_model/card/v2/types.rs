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

use super::{CardId, Grant, Recipient};
use crate::base_model::account::AccountId;
use crate::base_model::agent::AgentTypeName;
use crate::base_model::authority::{CardTokenId, EntityIdText, SessionRef};
use crate::base_model::caller::Pair;
use crate::base_model::entity::EntityInvocationRef;
use crate::base_model::environment::EnvironmentId;
use crate::base_model::tool::ToolName;
use crate::base_model::{AgentFingerprint, AgentId, InvocationId, Timestamp};
use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct Card {
    pub id: CardId,
    pub ancestors: Vec<CardId>,
    pub grants: Vec<Grant>,
    pub except: Vec<Grant>,
    pub conditions: Vec<Condition>,
    pub bounds: Vec<Bound>,
    pub token_permission: bool,
    pub confinement: Option<InvocationRef>,
    pub revoked_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum Condition {
    SourceNetworks(Vec<SourceNetwork>),
}

/// A validated CIDR range from trusted ingress, shared by card and token conditions.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SourceNetwork(pub ipnet::IpNet);

/// A range inside `::ffff:0:0/96` becomes its IPv4 form, because a source address is compared in
/// its canonical form.
impl FromStr for SourceNetwork {
    type Err = ipnet::AddrParseError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        text.parse::<ipnet::IpNet>().map(|network| {
            let network = match network {
                ipnet::IpNet::V6(v6) => v6
                    .prefix_len()
                    .checked_sub(96)
                    .zip(v6.addr().to_ipv4_mapped())
                    .and_then(|(length, v4)| ipnet::Ipv4Net::new(v4, length).ok())
                    .map_or(network, ipnet::IpNet::V4),
                ipnet::IpNet::V4(_) => network,
            };
            Self(network.trunc())
        })
    }
}

impl Display for SourceNetwork {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

text_codec!(SourceNetwork);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum Bound {
    Time(Timestamp),
    Agent {
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
    },
    Invocation(InvocationRef),
    SelfBound,
}

/// An invocation ID and its placement. An invocation of an agent is pinned to that agent's
/// lifetime; a standalone tool invocation has no agent lifetime. An invocation of a tool or a
/// tool middleware that an agent hosts is named by its owner's lifetime, its entity and its
/// `Start` index, so two invocations of one entity under one owner stay distinct.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum InvocationRef {
    Agent {
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
        invocation_id: InvocationId,
    },
    Tool {
        environment_id: EnvironmentId,
        tool_name: ToolName,
        invocation_id: InvocationId,
    },
    Entity(EntityInvocationRef),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum EntityRef {
    Agent {
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
    },
    Invocation(InvocationRef),
    Promise(EntityIdText),
    Webhook(EntityIdText),
    Artifact(EntityIdText),
    Secret(EntityIdText),
    Package(EntityIdText),
}

/// Declaration identity excludes the revision: an update changes the card, not its ID.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum TypeOrTool {
    AgentType {
        environment_id: EnvironmentId,
        agent_type: AgentTypeName,
    },
    Tool {
        environment_id: EnvironmentId,
        tool_name: ToolName,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum LimitTarget {
    Account(AccountId),
    AgentType {
        environment_id: EnvironmentId,
        agent_type: AgentTypeName,
    },
    Agent {
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
    },
    Tool {
        environment_id: EnvironmentId,
        tool_name: ToolName,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "LimitRecord", into = "LimitRecord")]
pub struct Limit {
    pub target: LimitTarget,
    grants: Vec<Grant>,
    except: Vec<Grant>,
}

impl Limit {
    pub fn new(
        target: LimitTarget,
        grants: Vec<Grant>,
        except: Vec<Grant>,
    ) -> Result<Self, LimitError> {
        if grants
            .iter()
            .chain(&except)
            .any(|grant| *grant.recipient() != Recipient::Any)
        {
            return Err(LimitError::Recipient);
        }
        Ok(Self {
            target,
            grants,
            except,
        })
    }

    pub fn grants(&self) -> &[Grant] {
        &self.grants
    }

    pub fn except(&self) -> &[Grant] {
        &self.except
    }
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub(super) struct LimitRecord {
    pub(super) target: LimitTarget,
    pub(super) grants: Vec<Grant>,
    pub(super) except: Vec<Grant>,
}

impl TryFrom<LimitRecord> for Limit {
    type Error = LimitError;

    fn try_from(record: LimitRecord) -> Result<Self, Self::Error> {
        Self::new(record.target, record.grants, record.except)
    }
}

impl From<Limit> for LimitRecord {
    fn from(limit: Limit) -> Self {
        Self {
            target: limit.target,
            grants: limit.grants,
            except: limit.except,
        }
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinarySerializer for Limit {
    fn serialize<O: desert_rust::BinaryOutput>(
        &self,
        context: &mut desert_rust::SerializationContext<O>,
    ) -> desert_rust::Result<()> {
        desert_rust::BinarySerializer::serialize(&LimitRecord::from(self.clone()), context)
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinaryDeserializer for Limit {
    fn deserialize(
        context: &mut desert_rust::DeserializationContext<'_>,
    ) -> desert_rust::Result<Self> {
        let record: LimitRecord = desert_rust::BinaryDeserializer::deserialize(context)?;
        Self::try_from(record)
            .map_err(|error| desert_rust::Error::DeserializationFailure(error.to_string()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LimitError {
    #[error("a limit grant's recipient must be '*'")]
    Recipient,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct CreationRecord {
    pub entity: EntityRef,
    pub issuance: u32,
    pub creator: Option<Pair>,
    /// The invocation that holds the creation card: a tool invocation that created the entity,
    /// or an agent invocation to which the card is confined.
    pub creating_instance: Option<InvocationRef>,
    pub grants: Vec<Grant>,
    pub except: Vec<Grant>,
    pub bounds: Vec<Bound>,
    pub conditions: Vec<Condition>,
    pub token_permission: bool,
    /// The invocation that alone may use the creation card, inherited from the admitting cards.
    pub confinement: Option<InvocationRef>,
    pub revoked_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct Token {
    pub id: CardTokenId,
    pub value_hash: [u8; 32],
    pub card: CardId,
    pub maker: Option<Pair>,
    pub expires_at: Option<Timestamp>,
    pub source_networks: Vec<SourceNetwork>,
    pub session: Option<SessionRef>,
    pub revoked_at: Option<Timestamp>,
}

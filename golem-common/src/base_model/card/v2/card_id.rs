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

use super::{EntityRef, InvocationRef, TypeOrTool};
use crate::base_model::authority::EntityIdText;
use crate::base_model::caller::Pair;
use crate::base_model::entity::{AgentEntity, EntityInvocationRef};
use crate::base_model::environment::EnvironmentId;
use crate::base_model::tool::ToolName;
use crate::base_model::{AgentFingerprint, AgentId, InvocationId, OplogIndex};
use data_encoding::BASE32_NOPAD;
use std::fmt::{Display, Formatter};
use std::str::FromStr;
use uuid::Uuid;

/// A locator, never a credential. Version 1 uses a version byte and a kind byte, followed by
/// fields in declaration order. Integers and UTF-8 byte lengths are big-endian; UUIDs occupy
/// sixteen bytes. Variant tags are explicit and independent of Rust enum discriminants.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CardId {
    Stored(Uuid),
    Creation {
        entity: EntityRef,
        issuance: u32,
    },
    Initial {
        holder: Pair,
        declared_by: TypeOrTool,
    },
    Narrowing {
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
        entry: OplogIndex,
    },
    /// The child that attaching a card installs in an invocation wallet. Its record is the
    /// invocation's acceptance record.
    Lent {
        invocation: InvocationRef,
        ordinal: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CardIdError {
    #[error("unknown card ID prefix")]
    Prefix,
    #[error("card ID payload must be lowercase unpadded base32")]
    Base32,
    #[error("unknown card ID version")]
    Version,
    #[error("invalid card ID payload or kind")]
    Payload,
}

impl CardId {
    fn kind(&self) -> u8 {
        match self {
            Self::Stored(_) => 0,
            Self::Creation { .. } => 1,
            Self::Initial { .. } => 2,
            Self::Narrowing { .. } => 3,
            Self::Lent { .. } => 4,
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut out = vec![1, self.kind()];
        match self {
            Self::Stored(id) => out.extend(id.as_bytes()),
            Self::Creation { entity, issuance } => {
                match entity {
                    EntityRef::Agent {
                        agent_id,
                        fingerprint,
                    } => {
                        out.push(0);
                        out.extend(agent_id.as_uuid().as_bytes());
                        out.extend(fingerprint.0.as_bytes());
                    }
                    EntityRef::Invocation(invocation) => {
                        out.push(1);
                        write_invocation(&mut out, invocation);
                    }
                    EntityRef::Promise(id) => {
                        out.push(2);
                        write_text(&mut out, &id.0);
                    }
                    EntityRef::Webhook(id) => {
                        out.push(3);
                        write_text(&mut out, &id.0);
                    }
                    EntityRef::Artifact(id) => {
                        out.push(4);
                        write_text(&mut out, &id.0);
                    }
                    EntityRef::Secret(id) => {
                        out.push(5);
                        write_text(&mut out, &id.0);
                    }
                    EntityRef::Package(id) => {
                        out.push(6);
                        write_text(&mut out, &id.0);
                    }
                }
                out.extend(issuance.to_be_bytes());
            }
            Self::Initial {
                holder,
                declared_by,
            } => {
                write_text(&mut out, &holder.issuer);
                write_text(&mut out, &holder.subject);
                match declared_by {
                    TypeOrTool::AgentType {
                        environment_id,
                        agent_type,
                    } => {
                        out.push(0);
                        out.extend(environment_id.0.as_bytes());
                        write_text(&mut out, &agent_type.0);
                    }
                    TypeOrTool::Tool {
                        environment_id,
                        tool_name,
                    } => {
                        out.push(1);
                        out.extend(environment_id.0.as_bytes());
                        write_text(&mut out, tool_name.as_str());
                    }
                }
            }
            Self::Narrowing {
                agent_id,
                fingerprint,
                entry,
            } => {
                out.extend(agent_id.as_uuid().as_bytes());
                out.extend(fingerprint.0.as_bytes());
                out.extend(entry.as_u64().to_be_bytes());
            }
            Self::Lent {
                invocation,
                ordinal,
            } => {
                write_invocation(&mut out, invocation);
                out.extend(ordinal.to_be_bytes());
            }
        }
        out
    }
}

/// The text prefix of each kind, indexed by the kind byte.
const PREFIXES: [&str; 5] = ["card_s_", "card_c_", "card_i_", "card_n_", "card_l_"];

fn write_text(out: &mut Vec<u8>, text: &str) {
    out.extend((text.len() as u64).to_be_bytes());
    out.extend(text.as_bytes());
}

fn write_invocation(out: &mut Vec<u8>, invocation: &InvocationRef) {
    match invocation {
        InvocationRef::Agent {
            agent_id,
            fingerprint,
            invocation_id,
        } => {
            out.push(0);
            out.extend(agent_id.as_uuid().as_bytes());
            out.extend(fingerprint.0.as_bytes());
            out.extend(invocation_id.0.as_bytes());
        }
        InvocationRef::Tool {
            environment_id,
            tool_name,
            invocation_id,
        } => {
            out.push(1);
            out.extend(environment_id.0.as_bytes());
            write_text(out, tool_name.as_str());
            out.extend(invocation_id.0.as_bytes());
        }
        InvocationRef::Entity(invocation) => {
            out.push(2);
            out.extend(invocation.environment_id().0.as_bytes());
            out.extend(invocation.agent_id().as_uuid().as_bytes());
            out.extend(invocation.fingerprint().0.as_bytes());
            out.push(match invocation.entity() {
                AgentEntity::Tool(_) => 0,
                AgentEntity::ToolMiddleware(_) => 1,
            });
            write_text(out, invocation.entity().name());
            out.extend(invocation.start_index().as_u64().to_be_bytes());
        }
    }
}

impl Display for CardId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let prefix = PREFIXES[self.kind() as usize];
        write!(
            f,
            "{prefix}{}",
            BASE32_NOPAD.encode(&self.bytes()).to_ascii_lowercase()
        )
    }
}

impl FromStr for CardId {
    type Err = CardIdError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (kind, text) = PREFIXES
            .iter()
            .enumerate()
            .find_map(|(kind, prefix)| text.strip_prefix(prefix).map(|text| (kind as u8, text)))
            .ok_or(CardIdError::Prefix)?;
        if !text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || matches!(b, b'2'..=b'7'))
        {
            return Err(CardIdError::Base32);
        }
        let bytes = BASE32_NOPAD
            .decode(text.to_ascii_uppercase().as_bytes())
            .map_err(|_| CardIdError::Base32)?;
        let mut input = IdReader(&bytes);
        if input.array::<1>()? != [1] {
            return Err(CardIdError::Version);
        }
        if input.array::<1>()? != [kind] {
            return Err(CardIdError::Payload);
        }
        let id = match kind {
            0 => Self::Stored(input.uuid()?),
            1 => {
                let entity = match input.array::<1>()?[0] {
                    0 => EntityRef::Agent {
                        agent_id: input.agent()?,
                        fingerprint: AgentFingerprint(input.uuid()?),
                    },
                    1 => EntityRef::Invocation(input.invocation()?),
                    tag @ 2..=6 => {
                        let id = EntityIdText(input.text()?);
                        match tag {
                            2 => EntityRef::Promise(id),
                            3 => EntityRef::Webhook(id),
                            4 => EntityRef::Artifact(id),
                            5 => EntityRef::Secret(id),
                            _ => EntityRef::Package(id),
                        }
                    }
                    _ => return Err(CardIdError::Payload),
                };
                Self::Creation {
                    entity,
                    issuance: u32::from_be_bytes(input.array()?),
                }
            }
            2 => {
                let holder = Pair::new(input.text()?, input.text()?);
                let declared_by = match input.array::<1>()?[0] {
                    0 => TypeOrTool::AgentType {
                        environment_id: EnvironmentId(input.uuid()?),
                        agent_type: input.text()?.parse().map_err(|_| CardIdError::Payload)?,
                    },
                    1 => TypeOrTool::Tool {
                        environment_id: EnvironmentId(input.uuid()?),
                        tool_name: input.tool_name()?,
                    },
                    _ => return Err(CardIdError::Payload),
                };
                Self::Initial {
                    holder,
                    declared_by,
                }
            }
            3 => Self::Narrowing {
                agent_id: input.agent()?,
                fingerprint: AgentFingerprint(input.uuid()?),
                entry: OplogIndex::from_u64(u64::from_be_bytes(input.array()?)),
            },
            4 => Self::Lent {
                invocation: input.invocation()?,
                ordinal: u32::from_be_bytes(input.array()?),
            },
            _ => return Err(CardIdError::Payload),
        };
        if !input.0.is_empty() {
            return Err(CardIdError::Payload);
        }
        Ok(id)
    }
}

struct IdReader<'a>(&'a [u8]);

impl<'a> IdReader<'a> {
    fn take(&mut self, size: usize) -> Result<&'a [u8], CardIdError> {
        let (head, tail) = self.0.split_at_checked(size).ok_or(CardIdError::Payload)?;
        self.0 = tail;
        Ok(head)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N], CardIdError> {
        self.take(N)?.try_into().map_err(|_| CardIdError::Payload)
    }
    fn uuid(&mut self) -> Result<Uuid, CardIdError> {
        Ok(Uuid::from_bytes(self.array()?))
    }
    fn agent(&mut self) -> Result<AgentId, CardIdError> {
        let id = AgentId(self.uuid()?);
        if id.is_issued() {
            Ok(id)
        } else {
            Err(CardIdError::Payload)
        }
    }
    fn text(&mut self) -> Result<String, CardIdError> {
        let size =
            usize::try_from(u64::from_be_bytes(self.array()?)).map_err(|_| CardIdError::Payload)?;
        String::from_utf8(self.take(size)?.to_vec()).map_err(|_| CardIdError::Payload)
    }
    fn tool_name(&mut self) -> Result<ToolName, CardIdError> {
        self.text()?
            .as_str()
            .try_into()
            .map_err(|_| CardIdError::Payload)
    }
    fn invocation(&mut self) -> Result<InvocationRef, CardIdError> {
        Ok(match self.array::<1>()?[0] {
            0 => InvocationRef::Agent {
                agent_id: self.agent()?,
                fingerprint: AgentFingerprint(self.uuid()?),
                invocation_id: InvocationId(self.uuid()?),
            },
            1 => InvocationRef::Tool {
                environment_id: EnvironmentId(self.uuid()?),
                tool_name: self.tool_name()?,
                invocation_id: InvocationId(self.uuid()?),
            },
            2 => {
                let environment_id = EnvironmentId(self.uuid()?);
                let agent_id = self.agent()?;
                let fingerprint = AgentFingerprint(self.uuid()?);
                let entity = match self.array::<1>()?[0] {
                    0 => AgentEntity::Tool(self.tool_name()?),
                    1 => AgentEntity::ToolMiddleware(
                        self.text()?
                            .as_str()
                            .try_into()
                            .map_err(|_| CardIdError::Payload)?,
                    ),
                    _ => return Err(CardIdError::Payload),
                };
                let start_index = OplogIndex::from_u64(u64::from_be_bytes(self.array()?));
                InvocationRef::Entity(
                    EntityInvocationRef::new(
                        environment_id,
                        agent_id,
                        fingerprint,
                        entity,
                        start_index,
                    )
                    .map_err(|_| CardIdError::Payload)?,
                )
            }
            _ => return Err(CardIdError::Payload),
        })
    }
}

text_codec!(CardId);

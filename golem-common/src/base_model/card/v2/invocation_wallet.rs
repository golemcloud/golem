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

use super::{Bound, Card, CardId, InvocationRef};

/// The cards that one invocation holds on top of its principal's wallet. They end with the
/// invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvocationWallet {
    invocation: InvocationRef,
    child: Option<Card>,
    unpersisted: Vec<Card>,
    issued: Vec<Card>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvocationWalletError {
    #[error("the child must have a lent card ID of the invocation and be bound and confined to it")]
    Child,
    #[error("a time bound of the child has digits below a millisecond")]
    ChildTimeBound,
    #[error("an agent invocation installs into the agent's wallet")]
    AgentInstall,
    #[error("an agent invocation holds only the issued cards that are confined to it")]
    AgentIssue,
    #[error("a card in an invocation wallet is confined to another invocation")]
    ConfinedElsewhere,
}

impl InvocationWallet {
    /// `child` is the child of the attached card, if the call had one. `unpersisted` and
    /// `issued` are the cards that the invocation installed without persisting and the cards
    /// issued to it. An agent invocation installs into the agent's wallet, and only the issued
    /// cards confined to it stay with the invocation.
    pub fn new(
        invocation: InvocationRef,
        child: Option<Card>,
        unpersisted: Vec<Card>,
        issued: Vec<Card>,
    ) -> Result<Self, InvocationWalletError> {
        if let Some(child) = &child {
            Self::check_child(&invocation, child)?;
        }
        match invocation {
            InvocationRef::Agent { .. } => {
                if !unpersisted.is_empty() {
                    return Err(InvocationWalletError::AgentInstall);
                }
                if issued.iter().any(|card| card.confinement.is_none()) {
                    return Err(InvocationWalletError::AgentIssue);
                }
            }
            InvocationRef::Tool { .. } | InvocationRef::Entity(_) => {}
        }
        if unpersisted
            .iter()
            .chain(&issued)
            .any(|card| matches!(&card.confinement, Some(of) if *of != invocation))
        {
            return Err(InvocationWalletError::ConfinedElsewhere);
        }
        Ok(Self {
            invocation,
            child,
            unpersisted,
            issued,
        })
    }

    /// Whether `child` can be the child in the wallet of `invocation`: it has a lent card ID of
    /// that invocation, it is bound and confined to it, and each of its time bounds has whole
    /// milliseconds, the precision that the stores keep.
    pub fn check_child(
        invocation: &InvocationRef,
        child: &Card,
    ) -> Result<(), InvocationWalletError> {
        match child {
            Card {
                id: CardId::Lent { invocation: of, .. },
                confinement: Some(confined),
                bounds,
                ..
            } if of == invocation
                && confined == invocation
                && bounds
                    .iter()
                    .any(|bound| matches!(bound, Bound::Invocation(to) if to == invocation)) => {}
            _ => return Err(InvocationWalletError::Child),
        }
        if !child.has_whole_millisecond_time_bounds() {
            return Err(InvocationWalletError::ChildTimeBound);
        }
        Ok(())
    }

    pub fn invocation(&self) -> &InvocationRef {
        &self.invocation
    }

    pub fn child(&self) -> Option<&Card> {
        self.child.as_ref()
    }

    /// The child, then the unpersisted installs, then the issued cards.
    pub fn cards(&self) -> impl Iterator<Item = &Card> {
        self.child
            .iter()
            .chain(&self.unpersisted)
            .chain(&self.issued)
    }
}

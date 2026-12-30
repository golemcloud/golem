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

use crate::repo::card_store::{CardStoreRepo, CardStoreRepoError, StoredCardRecord};
use crate::services::registry_change_notifier::RegistryChangeFence;
use golem_common::base_model::caller::{GolemSubject, Pair};
use golem_common::base_model::card::v2::{Card, CardId};
use golem_common::model::golem_issuer::GolemIssuer;
use golem_common::{SafeDisplay, error_forwarding};
use golem_service_base::repo::{RepoError, SqlDateTime};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum CardStoreError {
    #[error("The wallet of agent {0} is kept in the agent's oplog, not in the registry")]
    AgentWallet(Pair),
    #[error(transparent)]
    Store(CardStoreRepoError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

impl SafeDisplay for CardStoreError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::AgentWallet(_) | Self::Store(_) => self.to_string(),
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

impl From<CardStoreRepoError> for CardStoreError {
    fn from(error: CardStoreRepoError) -> Self {
        match error {
            CardStoreRepoError::InternalError(error) => Self::InternalError(error),
            other => Self::Store(other),
        }
    }
}

error_forwarding!(CardStoreError, RepoError);

/// The 2.0 card store: the records of stored cards with their full ancestor lists, the wallets
/// of people, accounts and tools, and the tombstones of stored cards, initial cards, narrowings
/// and the creation cards of invocations. An agent's wallet is folded from its oplog, so the
/// store refuses agent holders.
pub struct CardStoreService {
    repo: Arc<dyn CardStoreRepo>,
    golem_issuer: GolemIssuer,
    fence: RegistryChangeFence,
}

impl CardStoreService {
    pub fn new(
        repo: Arc<dyn CardStoreRepo>,
        golem_issuer: GolemIssuer,
        fence: RegistryChangeFence,
    ) -> Self {
        Self {
            repo,
            golem_issuer,
            fence,
        }
    }

    /// Writes the record of a derived stored card, with its full ancestor list.
    pub async fn store(&self, card: Card) -> Result<(), CardStoreError> {
        let record = StoredCardRecord::new(card, SqlDateTime::now())?;
        Ok(self.repo.insert(&record).await?)
    }

    pub async fn get(&self, card_id: &CardId) -> Result<Option<Card>, CardStoreError> {
        Ok(self
            .repo
            .get(card_id)
            .await?
            .map(StoredCardRecord::into_card))
    }

    pub async fn install(&self, holder: &Pair, card_id: &CardId) -> Result<(), CardStoreError> {
        self.refuse_agent(holder)?;
        let installed = self.repo.install(holder, card_id).await?;
        self.fence.complete_addition(installed);
        Ok(())
    }

    /// Ends only this holder's installation of the card. Returns whether the wallet held it.
    /// Returns after the removal fence, also when the wallet did not hold the card.
    pub async fn uninstall(&self, holder: &Pair, card_id: &CardId) -> Result<bool, CardStoreError> {
        self.refuse_agent(holder)?;
        let removed = self.repo.uninstall(holder, card_id).await?;
        Ok(self.fence.complete_removal(removed).await)
    }

    pub async fn wallet(&self, holder: &Pair) -> Result<Vec<Card>, CardStoreError> {
        self.refuse_agent(holder)?;
        Ok(self
            .repo
            .wallet(holder)
            .await?
            .into_iter()
            .map(StoredCardRecord::into_card)
            .collect())
    }

    /// Writes the card's tombstone and returns whether the card was live before. Descendants end
    /// through their own ancestor lists, so nothing else changes. Returns after the removal
    /// fence, also when the card already had a tombstone.
    pub async fn revoke(&self, card_id: &CardId) -> Result<bool, CardStoreError> {
        let tombstoned = self.repo.revoke(card_id, &SqlDateTime::now()).await?;
        Ok(self.fence.complete_removal(tombstoned).await)
    }

    /// Whether the card or any card of its ancestor list has a tombstone in this store, read by
    /// ID in one pass over the whole list. The creation card of an entity other than an
    /// invocation keeps its tombstone with its entity, and it is not read here.
    pub async fn is_revoked(&self, card: &Card) -> Result<bool, CardStoreError> {
        if card.revoked_at.is_some() {
            return Ok(true);
        }
        let mut ids = Vec::with_capacity(card.ancestors.len() + 1);
        ids.push(card.id.clone());
        ids.extend(card.ancestors.iter().cloned());
        Ok(!self.repo.revoked(&ids).await?.is_empty())
    }

    fn refuse_agent(&self, holder: &Pair) -> Result<(), CardStoreError> {
        if holder.issuer == self.golem_issuer.as_str()
            && matches!(
                holder.subject.parse::<GolemSubject>(),
                Ok(GolemSubject::Agent { .. })
            )
        {
            Err(CardStoreError::AgentWallet(holder.clone()))
        } else {
            Ok(())
        }
    }
}

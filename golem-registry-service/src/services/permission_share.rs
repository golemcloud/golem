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

use super::account::{AccountError, AccountService, account_permission_target};
use super::registry_change_notifier::{RegistryChangeNotifier, RequiresNotificationSignalExt};
use crate::repo::model::audit::DeletableRevisionAuditFields;
use crate::repo::model::card::CardRecord;
use crate::repo::model::permission_share::{
    PermissionShareAuthExtRevisionRecord, PermissionShareRepoError, PermissionShareRevisionRecord,
};
use crate::repo::permission_share::PermissionShareRepo;
use crate::services::decision::{Decisions, account_target, hide_refusal, refused_check};
use golem_common::model::account::{Account, AccountEmail, AccountId};
use golem_common::model::authority::{CatalogOperation, Operation, OperationShapeError, Resource};
use golem_common::model::card::owner::AccountOwnerPattern;
use golem_common::model::card::recipient::RecipientPattern;
use golem_common::model::card::{
    AccountPermissionShareResourcePattern, AccountPermissionShareVerb, AccountVerb, Card,
    CardAlgebraError, CardId, CardManagedBy, CardManagedByPermissionShare, CardParseError,
    ClassPermissionTarget, DelegationSurface, PartChecks, PermissionPattern, PermissionTarget,
    parse_permission_grant,
};
use golem_common::model::permission_share::{
    PermissionShare, PermissionShareCreation, PermissionShareData, PermissionShareId,
    PermissionShareName, PermissionShareRevision, PermissionShareUpdate,
};
use golem_common::{SafeDisplay, error_forwarding};
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use std::sync::Arc;

const MAX_CARD_TREE_DELETE_ATTEMPTS: usize = 5;

#[derive(Debug, thiserror::Error)]
pub enum PermissionShareError {
    #[error("There is already a permission share with this name")]
    PermissionShareAlreadyExists,
    #[error("Permission share {0} not found")]
    PermissionShareNotFound(PermissionShareId),
    #[error("Permission share for name {0} not found")]
    PermissionShareByNameNotFound(PermissionShareName),
    #[error("Target account {0} not found")]
    TargetAccountNotFound(String),
    #[error("Invalid permission grant {grant}: {message}")]
    InvalidGrant { grant: String, message: String },
    #[error("Permission grant recipient must be '*' or target account '{target_account}'")]
    InvalidRecipient { target_account: String },
    #[error("Permission grants are not delegable by the caller: {0}")]
    GrantNotDelegable(String),
    #[error("Concurrent update attempt")]
    ConcurrentModification,
    #[error(transparent)]
    Unauthorized(#[from] AuthorizationError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

impl SafeDisplay for PermissionShareError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::PermissionShareAlreadyExists => self.to_string(),
            Self::PermissionShareNotFound(_) => self.to_string(),
            Self::PermissionShareByNameNotFound(_) => self.to_string(),
            Self::TargetAccountNotFound(_) => self.to_string(),
            Self::InvalidGrant { .. } => self.to_string(),
            Self::InvalidRecipient { .. } => self.to_string(),
            Self::GrantNotDelegable(_) => self.to_string(),
            Self::ConcurrentModification => self.to_string(),
            Self::Unauthorized(inner) => inner.to_safe_string(),
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

error_forwarding!(PermissionShareError, PermissionShareRepoError, AccountError);

pub struct PermissionShareService {
    permission_share_repo: Arc<dyn PermissionShareRepo>,
    account_service: Arc<AccountService>,
    registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
    decisions: Decisions,
}

impl PermissionShareService {
    pub fn new(
        permission_share_repo: Arc<dyn PermissionShareRepo>,
        account_service: Arc<AccountService>,
        registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
        decisions: Decisions,
    ) -> Self {
        Self {
            permission_share_repo,
            account_service,
            registry_change_notifier,
            decisions,
        }
    }

    pub async fn create(
        &self,
        owner_account_id: AccountId,
        data: PermissionShareCreation,
        auth: &AuthCtx,
    ) -> Result<PermissionShare, PermissionShareError> {
        let owner_account = self.get_account(owner_account_id).await?;
        self.decide_in_account(
            auth,
            true,
            CatalogOperation::CreatePermissionShare,
            Resource::Name(data.name.0.clone()),
            &owner_account,
            share_check(
                &owner_account.email,
                AccountPermissionShareVerb::Create,
                AccountPermissionShareResourcePattern::Any,
            ),
        )
        .await?;

        let target_account = self
            .get_account_by_email(&data.target_account_email)
            .await?;

        let id = PermissionShareId::new();
        let card =
            self.permission_share_card(id, &data.data, target_account.email.as_str(), auth)?;
        let revision = PermissionShareRevisionRecord::creation(
            id,
            data.name,
            data.data,
            auth.actor_account_id(),
        );

        for attempt in 0..MAX_CARD_TREE_DELETE_ATTEMPTS {
            match self
                .permission_share_repo
                .create(
                    owner_account_id.0,
                    target_account.id.0,
                    revision.clone(),
                    card.clone(),
                )
                .await
            {
                Ok(record) => {
                    return Ok(record
                        .signal_new_events_available(&self.registry_change_notifier)
                        .try_into()?);
                }
                Err(PermissionShareRepoError::CardTreeChangedDuringDelete)
                    if attempt + 1 < MAX_CARD_TREE_DELETE_ATTEMPTS =>
                {
                    continue;
                }
                Err(PermissionShareRepoError::ShareViolatesUniqueness) => {
                    return Err(PermissionShareError::PermissionShareAlreadyExists);
                }
                Err(other) => return Err(other.into()),
            }
        }

        Err(PermissionShareError::ConcurrentModification)
    }

    pub async fn update(
        &self,
        permission_share_id: PermissionShareId,
        update: PermissionShareUpdate,
        auth: &AuthCtx,
    ) -> Result<PermissionShare, PermissionShareError> {
        let record = self.get_record_by_id(permission_share_id).await?;
        let owner_account_email = record.owner_account_email();
        let target_account_email = record.target_account_email();
        let mut share: PermissionShare = record.share.try_into()?;

        decide_on_share(
            &self.decisions,
            auth,
            CatalogOperation::UpdatePermissionShare,
            &share,
            &owner_account_email,
            &target_account_email,
            Some(AccountPermissionShareVerb::Update),
        )
        .await?;

        if share.revision != update.current_revision {
            return Err(PermissionShareError::ConcurrentModification);
        }

        let replacement_card = self.permission_share_card(
            permission_share_id,
            &update.data,
            target_account_email.as_str(),
            auth,
        )?;

        share.revision = share.revision.next()?;
        share.name = update.name;
        share.data = update.data;

        let audit = DeletableRevisionAuditFields::new(auth.actor_account_id().0);

        let revision = PermissionShareRevisionRecord::from_model(share, audit);

        for attempt in 0..MAX_CARD_TREE_DELETE_ATTEMPTS {
            match self
                .permission_share_repo
                .update(revision.clone(), replacement_card.clone())
                .await
            {
                Ok(record) => {
                    let permission_share: PermissionShare = record
                        .signal_new_events_available(&self.registry_change_notifier)
                        .try_into()?;

                    return Ok(permission_share);
                }
                Err(PermissionShareRepoError::CardTreeChangedDuringDelete)
                    if attempt + 1 < MAX_CARD_TREE_DELETE_ATTEMPTS =>
                {
                    continue;
                }
                Err(PermissionShareRepoError::ShareViolatesUniqueness) => {
                    return Err(PermissionShareError::PermissionShareAlreadyExists);
                }
                Err(PermissionShareRepoError::ConcurrentModification) => {
                    return Err(PermissionShareError::ConcurrentModification);
                }
                Err(other) => return Err(other.into()),
            }
        }

        Err(PermissionShareError::ConcurrentModification)
    }

    pub async fn delete(
        &self,
        permission_share_id: PermissionShareId,
        current_revision: PermissionShareRevision,
        auth: &AuthCtx,
    ) -> Result<PermissionShare, PermissionShareError> {
        let record = self.get_record_by_id(permission_share_id).await?;
        let owner_account_email = record.owner_account_email();
        let target_account_email = record.target_account_email();
        let mut share: PermissionShare = record.share.try_into()?;

        decide_on_share(
            &self.decisions,
            auth,
            CatalogOperation::DeletePermissionShare,
            &share,
            &owner_account_email,
            &target_account_email,
            Some(AccountPermissionShareVerb::Delete),
        )
        .await?;

        if share.revision != current_revision {
            return Err(PermissionShareError::ConcurrentModification);
        }

        share.revision = current_revision.next()?;

        let audit = DeletableRevisionAuditFields::deletion(auth.actor_account_id().0);

        let revision = PermissionShareRevisionRecord::from_model(share, audit);

        for attempt in 0..MAX_CARD_TREE_DELETE_ATTEMPTS {
            match self.permission_share_repo.delete(revision.clone()).await {
                Ok(record) => {
                    let permission_share: PermissionShare = record
                        .signal_new_events_available(&self.registry_change_notifier)
                        .try_into()?;

                    return Ok(permission_share);
                }
                Err(PermissionShareRepoError::CardTreeChangedDuringDelete)
                    if attempt + 1 < MAX_CARD_TREE_DELETE_ATTEMPTS =>
                {
                    continue;
                }
                Err(PermissionShareRepoError::ConcurrentModification) => {
                    return Err(PermissionShareError::ConcurrentModification);
                }
                Err(other) => return Err(other.into()),
            }
        }

        Err(PermissionShareError::ConcurrentModification)
    }

    pub async fn get(
        &self,
        permission_share_id: PermissionShareId,
        auth: &AuthCtx,
    ) -> Result<PermissionShare, PermissionShareError> {
        let record = self.get_record_by_id(permission_share_id).await?;
        let owner_account_email = record.owner_account_email();
        let target_account_email = record.target_account_email();
        let share: PermissionShare = record.share.try_into()?;

        decide_on_share(
            &self.decisions,
            auth,
            CatalogOperation::ViewPermissionShare,
            &share,
            &owner_account_email,
            &target_account_email,
            None,
        )
        .await?;

        Ok(share)
    }

    async fn get_record_by_id(
        &self,
        permission_share_id: PermissionShareId,
    ) -> Result<PermissionShareAuthExtRevisionRecord, PermissionShareError> {
        self.permission_share_repo
            .get_by_id(permission_share_id.0)
            .await?
            .ok_or(PermissionShareError::PermissionShareNotFound(
                permission_share_id,
            ))
    }

    pub async fn get_by_owner_and_name(
        &self,
        owner_account_id: AccountId,
        name: &str,
        auth: &AuthCtx,
    ) -> Result<PermissionShare, PermissionShareError> {
        let owner_account = self.get_account(owner_account_id).await?;
        let record = self
            .permission_share_repo
            .get_by_owner_and_name(owner_account_id.0, name)
            .await?;
        self.decide_in_account(
            auth,
            record.is_some(),
            CatalogOperation::ViewPermissionShare,
            Resource::Name(name.to_string()),
            &owner_account,
            share_check(
                &owner_account.email,
                AccountPermissionShareVerb::View,
                AccountPermissionShareResourcePattern::Name(PermissionShareName(name.to_string())),
            ),
        )
        .await?;

        record
            .ok_or_else(|| {
                PermissionShareError::PermissionShareByNameNotFound(PermissionShareName(
                    name.to_string(),
                ))
            })?
            .try_into()
            .map_err(Into::into)
    }

    pub async fn get_for_owner(
        &self,
        owner_account_id: AccountId,
        auth: &AuthCtx,
    ) -> Result<Vec<PermissionShare>, PermissionShareError> {
        let owner_account = self.get_account(owner_account_id).await?;
        let listing = self.decide_listing(auth, &owner_account).await?;

        let shares = self
            .permission_share_repo
            .get_for_owner(owner_account_id.0)
            .await?
            .into_iter()
            .map(|record| record.try_into().map_err(Into::into))
            .collect::<Result<Vec<_>, PermissionShareError>>()?;

        self.visible_rows(auth, listing, &owner_account, shares)
            .await
    }

    pub async fn get_for_target(
        &self,
        target_account_id: AccountId,
        auth: &AuthCtx,
    ) -> Result<Vec<PermissionShare>, PermissionShareError> {
        let target_account = self.get_account(target_account_id).await?;
        let listing = self.decide_listing(auth, &target_account).await?;

        let shares = self
            .permission_share_repo
            .get_for_target(target_account_id.0)
            .await?
            .into_iter()
            .map(|record| record.try_into().map_err(Into::into))
            .collect::<Result<Vec<_>, PermissionShareError>>()?;

        self.visible_rows(auth, listing, &target_account, shares)
            .await
    }

    pub async fn active_share_cards_for_target(
        &self,
        target_account_id: AccountId,
    ) -> Result<Vec<Card>, PermissionShareError> {
        self.permission_share_repo
            .active_cards_for_target(target_account_id.0)
            .await?
            .into_iter()
            .map(|record| {
                record
                    .try_into()
                    .map_err(PermissionShareRepoError::from)
                    .map_err(Into::into)
            })
            .collect()
    }

    /// The account that a permission share targets: its ID and email.
    pub async fn target_account(
        &self,
        permission_share_id: PermissionShareId,
    ) -> Result<(AccountId, AccountEmail), PermissionShareError> {
        let record = self.get_record_by_id(permission_share_id).await?;
        Ok((
            AccountId(record.share.target_account_id),
            record.target_account_email(),
        ))
    }

    /// The account `account_id`, without an access check, as the owner or the recipient of
    /// permission shares: a missing account is "target account not found".
    async fn get_account(&self, account_id: AccountId) -> Result<Account, PermissionShareError> {
        self.account_service
            .get_unchecked(account_id)
            .await
            .map_err(|err| match err {
                AccountError::AccountNotFound(_) => {
                    PermissionShareError::TargetAccountNotFound(account_id.to_string())
                }
                other => other.into(),
            })
    }

    /// Decides `operation` with `resource` on the permission shares of `account`, in one
    /// decision: today's view check of the account, whose refusal is "target account not found",
    /// then `check`, whose refusal keeps its error. `found` tells whether the target of the
    /// operation exists (see [`Decisions::for_target`]).
    async fn decide_in_account(
        &self,
        auth: &AuthCtx,
        found: bool,
        operation: CatalogOperation,
        resource: Resource,
        account: &Account,
        check: PermissionTarget,
    ) -> Result<(), PermissionShareError> {
        let view = account_permission_target(&account.email, AccountVerb::View);
        self.decisions
            .for_target(found)
            .decide_checks(
                auth,
                Operation::single(operation, resource, account_target(account.id)),
                vec![view.clone(), check],
            )
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    PermissionShareError::TargetAccountNotFound(account.id.to_string())
                })
            })?;
        Ok(())
    }

    /// Decides listing the permission shares that `account` owns or receives, from today's view
    /// check of the account, whose refusal is "target account not found". Returns the listing,
    /// for the decisions of its rows.
    async fn decide_listing(
        &self,
        auth: &AuthCtx,
        account: &Account,
    ) -> Result<Result<Operation, OperationShapeError>, PermissionShareError> {
        let listing = Operation::single(
            CatalogOperation::ListPermissionShares,
            Resource::All,
            account_target(account.id),
        );
        let view = account_permission_target(&account.email, AccountVerb::View);
        self.decisions
            .decide(auth, listing.clone(), view.clone())
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    PermissionShareError::TargetAccountNotFound(account.id.to_string())
                })
            })?;
        Ok(listing)
    }

    /// The `shares` of `listing` that the caller may view as `account`, each under its own view
    /// decision on the share of its owner. A share that the caller may not view is left out
    /// without a record or a metric; a record that cannot be written fails the listing.
    async fn visible_rows(
        &self,
        auth: &AuthCtx,
        listing: Result<Operation, OperationShapeError>,
        account: &Account,
        shares: Vec<PermissionShare>,
    ) -> Result<Vec<PermissionShare>, PermissionShareError> {
        let mut visible = Vec::with_capacity(shares.len());
        for share in shares {
            let row = listing.as_ref().map_err(Clone::clone).and_then(|listing| {
                listing.row_with_resource(
                    account_target(share.owner_account_id),
                    Resource::Name(share.name.0.clone()),
                )
            });
            let view = share_check(
                &account.email,
                AccountPermissionShareVerb::View,
                AccountPermissionShareResourcePattern::Name(share.name.clone()),
            );
            if self.decisions.decide_row(auth, row, view).await? {
                visible.push(share);
            }
        }
        Ok(visible)
    }

    async fn get_account_by_email(
        &self,
        account_email: &AccountEmail,
    ) -> Result<Account, PermissionShareError> {
        self.account_service
            .get_by_email(account_email.as_str(), &AuthCtx::System)
            .await
            .map_err(|err| match err {
                AccountError::AccountByEmailNotFound(_) | AccountError::Unauthorized(_) => {
                    PermissionShareError::TargetAccountNotFound(account_email.as_str().to_string())
                }
                other => other.into(),
            })
    }

    fn permission_share_card(
        &self,
        permission_share_id: PermissionShareId,
        data: &PermissionShareData,
        target_account: &str,
        auth: &AuthCtx,
    ) -> Result<CardRecord, PermissionShareError> {
        let parsed = self.parse_and_validate_data_for_target(data, target_account)?;
        validate_derivation(auth, &parsed)?;

        Ok(CardRecord::creation(
            CardId::new(),
            Vec::new(),
            parsed.lower_positive,
            parsed.lower_negative,
            parsed.upper_positive,
            parsed.upper_negative,
            None,
            true,
            Some(CardManagedBy::PermissionShare(
                CardManagedByPermissionShare {
                    permission_share_id: permission_share_id.0,
                },
            )),
        ))
    }

    fn parse_and_validate_data_for_target(
        &self,
        data: &PermissionShareData,
        target_account: &str,
    ) -> Result<ParsedPermissionShareData, PermissionShareError> {
        Ok(ParsedPermissionShareData {
            lower_positive: parse_and_validate_grants(&data.lower_positive, target_account)?,
            lower_negative: parse_and_validate_grants(&data.lower_negative, target_account)?,
            upper_positive: parse_and_validate_grants(&data.upper_positive, target_account)?,
            upper_negative: parse_and_validate_grants(&data.upper_negative, target_account)?,
        })
    }
}

/// Decides `operation` on `share` in one decision. Today's code checks the share's view by
/// its owner, or else by its recipient, then the share's `verb` by its owner. A refusal of
/// both views is "permission share not found", as today; every other error, an audit
/// failure included, keeps its own.
pub(crate) async fn decide_on_share(
    decisions: &Decisions,
    auth: &AuthCtx,
    operation: CatalogOperation,
    share: &PermissionShare,
    owner_account_email: &AccountEmail,
    target_account_email: &AccountEmail,
    verb: Option<AccountPermissionShareVerb>,
) -> Result<(), PermissionShareError> {
    let name = || AccountPermissionShareResourcePattern::Name(share.name.clone());
    let owner_view = share_check(
        owner_account_email,
        AccountPermissionShareVerb::View,
        name(),
    );
    let target_view = share_check(
        target_account_email,
        AccountPermissionShareVerb::View,
        name(),
    );
    let change = verb.map(|verb| share_check(owner_account_email, verb, name()));
    let alternatives = [owner_view.clone(), target_view.clone()]
        .into_iter()
        .map(|view| std::iter::once(view).chain(change.clone()).collect())
        .collect();
    decisions
        .decide_parts(
            auth,
            Operation::single(
                operation,
                Resource::Name(share.name.0.clone()),
                account_target(share.owner_account_id),
            ),
            vec![PartChecks::AnyChecks(alternatives)],
        )
        .await
        .map_err(|error| match refused_check(&error) {
            Some(check) if *check == owner_view || *check == target_view => {
                PermissionShareError::PermissionShareNotFound(share.id)
            }
            _ => error.into(),
        })?;
    Ok(())
}

/// Today's check of `verb` on `resource` among the permission shares of `account_email`.
pub(super) fn share_check(
    account_email: &AccountEmail,
    verb: AccountPermissionShareVerb,
    resource: AccountPermissionShareResourcePattern,
) -> PermissionTarget {
    PermissionTarget::AccountPermissionShare(ClassPermissionTarget {
        verb: Some(verb),
        owner: AccountOwnerPattern::Account {
            account: account_email.clone(),
        },
        resource,
    })
}

struct ParsedPermissionShareData {
    lower_positive: Vec<PermissionPattern>,
    lower_negative: Vec<PermissionPattern>,
    upper_positive: Vec<PermissionPattern>,
    upper_negative: Vec<PermissionPattern>,
}

fn parse_and_validate_grants(
    grants: &[String],
    target_account: &str,
) -> Result<Vec<PermissionPattern>, PermissionShareError> {
    grants
        .iter()
        .map(|grant| {
            let permissions =
                parse_permission_grant(grant).map_err(|err| invalid_grant(grant, err))?;
            for permission in &permissions {
                validate_recipient(permission.recipient(), target_account)?;
            }
            Ok(permissions)
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|permissions| permissions.into_iter().flatten().collect())
}

fn validate_recipient(
    recipient: &RecipientPattern,
    target_account: &str,
) -> Result<(), PermissionShareError> {
    match recipient {
        RecipientPattern::Any => Ok(()),
        RecipientPattern::Account { account } if account.as_str() == target_account => Ok(()),
        _ => Err(PermissionShareError::InvalidRecipient {
            target_account: target_account.to_string(),
        }),
    }
}

fn validate_derivation(
    auth: &AuthCtx,
    parsed: &ParsedPermissionShareData,
) -> Result<(), PermissionShareError> {
    match auth {
        AuthCtx::System => Ok(()),
        AuthCtx::Agent(_) => Err(PermissionShareError::GrantNotDelegable(
            "agent contexts cannot delegate permission grants".to_string(),
        )),
        AuthCtx::User(_) | AuthCtx::AdminImpersonation(_) => {
            validate_delegation_surface_derivation(
                auth.delegation_surface_for_card_derivation("create or update a permission share")?,
                parsed,
            )
        }
    }
}

fn validate_delegation_surface_derivation(
    delegation_surface: &DelegationSurface,
    parsed: &ParsedPermissionShareData,
) -> Result<(), PermissionShareError> {
    delegation_surface
        .validate_attenuation(
            &parsed.lower_positive,
            &parsed.lower_negative,
            &parsed.upper_positive,
            &parsed.upper_negative,
        )
        .map(|_| ())
        .map_err(derivation_error)
}

fn derivation_error(error: CardAlgebraError) -> PermissionShareError {
    PermissionShareError::GrantNotDelegable(error.to_string())
}

fn invalid_grant(grant: &str, err: CardParseError) -> PermissionShareError {
    PermissionShareError::InvalidGrant {
        grant: grant.to_string(),
        message: err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    /// A share read or change is one decision with today's checks. A caller that may see the
    /// share as neither its owner nor its recipient gets "not found"; one that may see it but
    /// not change it gets the change's 403, whichever view it passes; one that may see it and
    /// change it is allowed. These are today's answers.
    #[test]
    async fn a_share_decision_keeps_todays_answers() {
        use crate::services::decision::test_decisions;
        use golem_common::model::card::recipient::RecipientPattern;
        use golem_common::model::card::{EffectiveSurface, parse_permission};

        let owner = AccountEmail::new("owner");
        let recipient = AccountEmail::new("recipient");
        let share = PermissionShare {
            id: PermissionShareId::new(),
            revision: PermissionShareRevision::INITIAL,
            owner_account_id: AccountId::new(),
            target_account_id: AccountId::new(),
            name: PermissionShareName("team".to_string()),
            current_card_id: None,
            data: PermissionShareData {
                lower_positive: Vec::new(),
                lower_negative: Vec::new(),
                upper_positive: Vec::new(),
                upper_negative: Vec::new(),
            },
        };
        let update = share_check(
            &owner,
            AccountPermissionShareVerb::Update,
            AccountPermissionShareResourcePattern::Name(share.name.clone()),
        );
        let decisions = test_decisions();
        let owner_view = "account.permission-share(owner) @ acme : view : team";
        let recipient_view = "account.permission-share(recipient) @ acme : view : team";
        let update_grant = "account.permission-share(owner) @ acme : update : team";
        for (verb, grants, expected) in [
            (None, vec![], "not found"),
            (None, vec![update_grant], "not found"),
            (None, vec![owner_view], "allowed"),
            (None, vec![recipient_view], "allowed"),
            (
                Some(AccountPermissionShareVerb::Update),
                vec![],
                "not found",
            ),
            (
                Some(AccountPermissionShareVerb::Update),
                vec![update_grant],
                "not found",
            ),
            (
                Some(AccountPermissionShareVerb::Update),
                vec![owner_view],
                "forbidden",
            ),
            (
                Some(AccountPermissionShareVerb::Update),
                vec![recipient_view],
                "forbidden",
            ),
            (
                Some(AccountPermissionShareVerb::Update),
                vec![owner_view, recipient_view],
                "forbidden",
            ),
            (
                Some(AccountPermissionShareVerb::Update),
                vec![owner_view, update_grant],
                "allowed",
            ),
            (
                Some(AccountPermissionShareVerb::Update),
                vec![recipient_view, update_grant],
                "allowed",
            ),
        ] {
            let parsed = grants
                .iter()
                .map(|grant| parse_permission(grant).unwrap())
                .collect::<Vec<_>>();
            let surface = EffectiveSurface::from_grants(
                &parsed,
                &[],
                &[],
                &[],
                &RecipientPattern::parse("acme").unwrap(),
            )
            .unwrap();
            let auth = AuthCtx::agent_with_effective_surface(
                AccountId::new(),
                AccountEmail::new("acme"),
                surface,
            );
            let operation = match verb {
                None => CatalogOperation::ViewPermissionShare,
                Some(_) => CatalogOperation::UpdatePermissionShare,
            };
            let answer = match decide_on_share(
                &decisions, &auth, operation, &share, &owner, &recipient, verb,
            )
            .await
            {
                Ok(()) => "allowed",
                Err(PermissionShareError::PermissionShareNotFound(id)) if id == share.id => {
                    "not found"
                }
                Err(PermissionShareError::Unauthorized(
                    AuthorizationError::PermissionNotAllowed(check),
                )) if *check == update => "forbidden",
                Err(other) => panic!("{verb:?} {grants:?}: {other:?}"),
            };
            assert_eq!(answer, expected, "{verb:?} {grants:?}");
        }
    }

    #[test]
    fn tool_share_grants_use_primary_names_before_attenuation() {
        let parse = |resource: &str| {
            parse_and_validate_grants(
                &[format!("tool(*/*/*/*) @ * : invoke : {resource}")],
                "recipient@example.com",
            )
        };
        assert!(parse("status -sz").is_err());
        let parent = parse("status --cwd=/workspace/**").unwrap();
        let child = parse("status --short --cwd=/workspace/project/*").unwrap();
        assert!(parent[0].subsumes(&child[0]));
        assert!(!child[0].subsumes(&parent[0]));
        let encoded = serde_json::to_string(&child).unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<PermissionPattern>>(&encoded).unwrap(),
            child
        );
    }
}

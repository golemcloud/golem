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

use crate::repo::REGISTRY_CHANGE_ADVISORY_LOCK_KEY;
use async_trait::async_trait;
use golem_common::base_model::authority::CardTokenId;
use golem_common::base_model::caller::Pair;
use golem_common::base_model::card::v2::{CardId, LimitTarget};
use golem_common::model::account::AccountId;
use golem_common::model::auth::TokenId;
use golem_common::serialization;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::db::{LabelledPoolApi, Pool, PoolApi};
use golem_service_base::repo::SqlDateTime;
use golem_service_base::repo::{RepoError, RepoResult};
use indoc::indoc;
use sqlx::Row;
use std::str::FromStr;
use tracing::warn;
use uuid::Uuid;

/// Newtype for registry change event IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChangeEventId(pub i64);

#[must_use = "Call .signal_new_events_available(...) before using the value"]
pub struct RequiresNotificationSignal<T>(T);

pub trait RequiresSignalExt: Sized {
    fn requires_notification_signal(self) -> RequiresNotificationSignal<Self>;
}

impl<T> RequiresSignalExt for T {
    fn requires_notification_signal(self) -> RequiresNotificationSignal<Self> {
        RequiresNotificationSignal(self)
    }
}

impl<T> RequiresNotificationSignal<T> {
    pub fn new(value: T) -> Self {
        Self(value)
    }

    pub(crate) fn into_inner_after_signal(self) -> T {
        self.0
    }
}

/// The type of registry change event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i16)]
pub enum RegistryEventType {
    DeploymentChanged = 0,
    AccountTokensInvalidated = 1,
    EnvironmentPermissionsChanged = 2,
    DomainRegistrationChanged = 3,
    SecuritySchemeChanged = 4,
    ResourceDefinitionChanged = 5,
    RetryPolicyChanged = 6,
    AgentSecretChanged = 7,
    ApplicationDeleted = 8,
    EnvironmentDeleted = 9,
    CardRevoked = 10,
    AccountChanged = 11,
    WalletCardInstalled = 12,
    WalletCardUninstalled = 13,
    CardTombstoned = 14,
    CardTokenRevoked = 15,
    AccountTokenRevoked = 16,
    CardLimitChanged = 17,
    CardDeclarationsChanged = 18,
}

impl RegistryEventType {
    /// Whether an event of this type can remove authority that a subscriber cached before it.
    /// Writing such an event moves the journal's removal number. A limit or declaration
    /// replacement counts as a removal because the event does not show whether it only adds
    /// authority.
    pub fn removes_authority(self) -> bool {
        match self {
            Self::AccountTokensInvalidated
            | Self::EnvironmentPermissionsChanged
            | Self::SecuritySchemeChanged
            | Self::ApplicationDeleted
            | Self::EnvironmentDeleted
            | Self::CardRevoked
            | Self::AccountChanged
            | Self::WalletCardUninstalled
            | Self::CardTombstoned
            | Self::CardTokenRevoked
            | Self::AccountTokenRevoked
            | Self::CardLimitChanged
            | Self::CardDeclarationsChanged => true,
            Self::DeploymentChanged
            | Self::DomainRegistrationChanged
            | Self::ResourceDefinitionChanged
            | Self::RetryPolicyChanged
            | Self::AgentSecretChanged
            | Self::WalletCardInstalled => false,
        }
    }
}

impl TryFrom<i16> for RegistryEventType {
    type Error = RepoError;

    fn try_from(value: i16) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(RegistryEventType::DeploymentChanged),
            1 => Ok(RegistryEventType::AccountTokensInvalidated),
            2 => Ok(RegistryEventType::EnvironmentPermissionsChanged),
            3 => Ok(RegistryEventType::DomainRegistrationChanged),
            4 => Ok(RegistryEventType::SecuritySchemeChanged),
            5 => Ok(RegistryEventType::ResourceDefinitionChanged),
            6 => Ok(RegistryEventType::RetryPolicyChanged),
            7 => Ok(RegistryEventType::AgentSecretChanged),
            8 => Ok(RegistryEventType::ApplicationDeleted),
            9 => Ok(RegistryEventType::EnvironmentDeleted),
            10 => Ok(RegistryEventType::CardRevoked),
            11 => Ok(RegistryEventType::AccountChanged),
            12 => Ok(RegistryEventType::WalletCardInstalled),
            13 => Ok(RegistryEventType::WalletCardUninstalled),
            14 => Ok(RegistryEventType::CardTombstoned),
            15 => Ok(RegistryEventType::CardTokenRevoked),
            16 => Ok(RegistryEventType::AccountTokenRevoked),
            17 => Ok(RegistryEventType::CardLimitChanged),
            18 => Ok(RegistryEventType::CardDeclarationsChanged),
            other => Err(RepoError::InternalError(anyhow::anyhow!(
                "Unknown registry event type: {other}"
            ))),
        }
    }
}

impl From<RegistryEventType> for i16 {
    fn from(value: RegistryEventType) -> Self {
        value as i16
    }
}

/// A registry change event with a typed payload.
#[derive(Debug, Clone, PartialEq)]
pub enum RegistryChangeEvent {
    DeploymentChanged {
        event_id: ChangeEventId,
        environment_id: Uuid,
        deployment_revision_id: i64,
        current_deployment_revision_id: i64,
    },
    AccountTokensInvalidated {
        event_id: ChangeEventId,
        account_id: Uuid,
    },
    EnvironmentPermissionsChanged {
        event_id: ChangeEventId,
        environment_id: Uuid,
        grantee_account_id: Uuid,
    },
    DomainRegistrationChanged {
        event_id: ChangeEventId,
        environment_id: Uuid,
        domains: Vec<String>,
    },
    SecuritySchemeChanged {
        event_id: ChangeEventId,
        environment_id: Uuid,
    },
    RetryPolicyChanged {
        event_id: ChangeEventId,
        environment_id: Uuid,
    },
    ResourceDefinitionChanged {
        event_id: ChangeEventId,
        environment_id: Uuid,
        resource_definition_id: Uuid,
        resource_name: String,
    },
    AgentSecretChanged {
        event_id: ChangeEventId,
        environment_id: Uuid,
    },
    ApplicationDeleted {
        event_id: ChangeEventId,
        application_id: Uuid,
        account_id: Uuid,
        app_name: String,
        environment_ids: Vec<Uuid>,
    },
    EnvironmentDeleted {
        event_id: ChangeEventId,
        environment_id: Uuid,
        app_name: String,
        env_name: String,
    },
    CardRevoked {
        event_id: ChangeEventId,
        card_ids: Vec<Uuid>,
    },
    /// The account's tree node changed: its segment, display name or local lifecycle. Account
    /// tree caches evict the node; the event is not forwarded to registry invalidation streams.
    AccountChanged {
        event_id: ChangeEventId,
        account_id: Uuid,
    },
    WalletCardInstalled {
        event_id: ChangeEventId,
        holder: Pair,
        card_id: CardId,
    },
    WalletCardUninstalled {
        event_id: ChangeEventId,
        holder: Pair,
        card_id: CardId,
    },
    CardTombstoned {
        event_id: ChangeEventId,
        card_id: CardId,
    },
    CardTokenRevoked {
        event_id: ChangeEventId,
        token_id: CardTokenId,
    },
    AccountTokenRevoked {
        event_id: ChangeEventId,
        account_id: AccountId,
        token_id: TokenId,
    },
    CardLimitChanged {
        event_id: ChangeEventId,
        target: LimitTarget,
    },
    /// Declared initial cards changed somewhere. Declarations have no stored card IDs, so
    /// subscribers drop every cache entry derived from a declaration.
    CardDeclarationsChanged { event_id: ChangeEventId },
}

impl RegistryChangeEvent {
    pub fn event_id(&self) -> ChangeEventId {
        match self {
            Self::DeploymentChanged { event_id, .. } => *event_id,
            Self::AccountTokensInvalidated { event_id, .. } => *event_id,
            Self::EnvironmentPermissionsChanged { event_id, .. } => *event_id,
            Self::DomainRegistrationChanged { event_id, .. } => *event_id,
            Self::SecuritySchemeChanged { event_id, .. } => *event_id,
            Self::RetryPolicyChanged { event_id, .. } => *event_id,
            Self::ResourceDefinitionChanged { event_id, .. } => *event_id,
            Self::AgentSecretChanged { event_id, .. } => *event_id,
            Self::ApplicationDeleted { event_id, .. } => *event_id,
            Self::EnvironmentDeleted { event_id, .. } => *event_id,
            Self::CardRevoked { event_id, .. } => *event_id,
            Self::AccountChanged { event_id, .. } => *event_id,
            Self::WalletCardInstalled { event_id, .. } => *event_id,
            Self::WalletCardUninstalled { event_id, .. } => *event_id,
            Self::CardTombstoned { event_id, .. } => *event_id,
            Self::CardTokenRevoked { event_id, .. } => *event_id,
            Self::AccountTokenRevoked { event_id, .. } => *event_id,
            Self::CardLimitChanged { event_id, .. } => *event_id,
            Self::CardDeclarationsChanged { event_id } => *event_id,
        }
    }
}

/// The current numbers of the journal. `committed` is the number of the latest committed event,
/// and `pending_fence` is the number of the latest committed event that removes authority. Both
/// stay when retention cleanup deletes the events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegistryChangeWatermark {
    pub committed: ChangeEventId,
    pub pending_fence: ChangeEventId,
}

/// The columns of the card model events. Every other event leaves them empty.
#[derive(Debug, Clone, Default)]
pub struct AuthorityEventColumns {
    pub holder: Option<Pair>,
    pub card_id: Option<CardId>,
    pub token_id: Option<Uuid>,
    pub limit_target: Option<LimitTarget>,
}

impl AuthorityEventColumns {
    fn decode(
        holder_issuer: Option<String>,
        holder_subject: Option<String>,
        card_id: Option<String>,
        token_id: Option<Uuid>,
        limit_target: Option<Vec<u8>>,
    ) -> RepoResult<Self> {
        let holder = match (holder_issuer, holder_subject) {
            (Some(issuer), Some(subject)) => Some(Pair::new(issuer, subject)),
            (None, None) => None,
            _ => {
                return Err(RepoError::InternalError(anyhow::anyhow!(
                    "Registry change event has only one part of a holder pair"
                )));
            }
        };
        let card_id = card_id
            .map(|text| {
                CardId::from_str(&text).map_err(|e| {
                    RepoError::InternalError(anyhow::anyhow!("Invalid card ID in event: {e}"))
                })
            })
            .transpose()?;
        let limit_target = limit_target
            .map(|bytes| {
                serialization::decode(&bytes)
                    .map_err(|e| RepoError::InternalError(anyhow::anyhow!(e)))
            })
            .transpose()?;
        Ok(Self {
            holder,
            card_id,
            token_id,
            limit_target,
        })
    }

    fn encoded_limit_target(&self) -> RepoResult<Option<Vec<u8>>> {
        self.limit_target
            .as_ref()
            .map(|target| {
                serialization::serialize(target)
                    .map_err(|e| RepoError::InternalError(anyhow::anyhow!(e)))
            })
            .transpose()
    }
}

/// Flat row representation matching the DB schema, used only for deserialization.
struct RegistryChangeEventRow {
    event_id: ChangeEventId,
    event_type: RegistryEventType,
    environment_id: Option<Uuid>,
    deployment_revision_id: Option<i64>,
    current_deployment_revision_id: Option<i64>,
    account_id: Option<Uuid>,
    grantee_account_id: Option<Uuid>,
    domains: Vec<String>,
    resource_definition_id: Option<Uuid>,
    resource_name: Option<String>,
    application_id: Option<Uuid>,
    /// Set for ApplicationDeleted and EnvironmentDeleted: the application's
    /// human-readable name.
    app_name: Option<String>,
    /// Set for ApplicationDeleted: the UUIDs of all non-deleted environments
    /// under the deleted application.
    environment_ids: Vec<Uuid>,
    /// Set for EnvironmentDeleted: the environment's human-readable name.
    env_name: Option<String>,
    card_ids: Vec<Uuid>,
    authority: AuthorityEventColumns,
}

impl TryFrom<RegistryChangeEventRow> for RegistryChangeEvent {
    type Error = RepoError;

    fn try_from(row: RegistryChangeEventRow) -> Result<Self, Self::Error> {
        match row.event_type {
            RegistryEventType::DeploymentChanged => {
                let environment_id = row.environment_id.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "DeploymentChanged event missing environment_id"
                    ))
                })?;
                let deployment_revision_id = row.deployment_revision_id.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "DeploymentChanged event missing deployment_revision_id"
                    ))
                })?;
                let current_deployment_revision_id =
                    row.current_deployment_revision_id.ok_or_else(|| {
                        RepoError::InternalError(anyhow::anyhow!(
                            "DeploymentChanged event missing current_deployment_revision_id"
                        ))
                    })?;
                Ok(RegistryChangeEvent::DeploymentChanged {
                    event_id: row.event_id,
                    environment_id,
                    deployment_revision_id,
                    current_deployment_revision_id,
                })
            }
            RegistryEventType::AccountTokensInvalidated => {
                let account_id = row.account_id.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "AccountTokensInvalidated event missing account_id"
                    ))
                })?;
                Ok(RegistryChangeEvent::AccountTokensInvalidated {
                    event_id: row.event_id,
                    account_id,
                })
            }
            RegistryEventType::EnvironmentPermissionsChanged => {
                let environment_id = row.environment_id.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "EnvironmentPermissionsChanged event missing environment_id"
                    ))
                })?;
                let grantee_account_id = row.grantee_account_id.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "EnvironmentPermissionsChanged event missing grantee_account_id"
                    ))
                })?;
                Ok(RegistryChangeEvent::EnvironmentPermissionsChanged {
                    event_id: row.event_id,
                    environment_id,
                    grantee_account_id,
                })
            }
            RegistryEventType::DomainRegistrationChanged => {
                let environment_id = row.environment_id.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "DomainRegistrationChanged event missing environment_id"
                    ))
                })?;
                Ok(RegistryChangeEvent::DomainRegistrationChanged {
                    event_id: row.event_id,
                    environment_id,
                    domains: row.domains,
                })
            }
            RegistryEventType::SecuritySchemeChanged => {
                let environment_id = row.environment_id.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "SecuritySchemeChanged event missing environment_id"
                    ))
                })?;
                Ok(RegistryChangeEvent::SecuritySchemeChanged {
                    event_id: row.event_id,
                    environment_id,
                })
            }
            RegistryEventType::RetryPolicyChanged => {
                let environment_id = row.environment_id.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "RetryPolicyChanged event missing environment_id"
                    ))
                })?;
                Ok(RegistryChangeEvent::RetryPolicyChanged {
                    event_id: row.event_id,
                    environment_id,
                })
            }
            RegistryEventType::ResourceDefinitionChanged => {
                let environment_id = row.environment_id.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "ResourceDefinitionChanged event missing environment_id"
                    ))
                })?;
                let resource_definition_id = row.resource_definition_id.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "ResourceDefinitionChanged event missing resource_definition_id"
                    ))
                })?;
                let resource_name = row.resource_name.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "ResourceDefinitionChanged event missing resource_name"
                    ))
                })?;
                Ok(RegistryChangeEvent::ResourceDefinitionChanged {
                    event_id: row.event_id,
                    environment_id,
                    resource_definition_id,
                    resource_name,
                })
            }
            RegistryEventType::AgentSecretChanged => {
                let environment_id = row.environment_id.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "AgentSecretChanged event missing environment_id"
                    ))
                })?;
                Ok(RegistryChangeEvent::AgentSecretChanged {
                    event_id: row.event_id,
                    environment_id,
                })
            }
            RegistryEventType::ApplicationDeleted => {
                let application_id = row.application_id.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "ApplicationDeleted event missing application_id"
                    ))
                })?;
                let account_id = row.account_id.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "ApplicationDeleted event missing account_id"
                    ))
                })?;
                let app_name = row.app_name.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "ApplicationDeleted event missing app_name"
                    ))
                })?;
                Ok(RegistryChangeEvent::ApplicationDeleted {
                    event_id: row.event_id,
                    application_id,
                    account_id,
                    app_name,
                    environment_ids: row.environment_ids,
                })
            }
            RegistryEventType::EnvironmentDeleted => {
                let environment_id = row.environment_id.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "EnvironmentDeleted event missing environment_id"
                    ))
                })?;
                let app_name = row.app_name.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "EnvironmentDeleted event missing app_name"
                    ))
                })?;
                let env_name = row.env_name.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "EnvironmentDeleted event missing env_name"
                    ))
                })?;
                Ok(RegistryChangeEvent::EnvironmentDeleted {
                    event_id: row.event_id,
                    environment_id,
                    app_name,
                    env_name,
                })
            }
            RegistryEventType::CardRevoked => {
                if row.card_ids.is_empty() {
                    return Err(RepoError::InternalError(anyhow::anyhow!(
                        "CardRevoked event missing card_ids"
                    )));
                }
                Ok(RegistryChangeEvent::CardRevoked {
                    event_id: row.event_id,
                    card_ids: row.card_ids,
                })
            }
            RegistryEventType::AccountChanged => {
                let account_id = row.account_id.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "AccountChanged event missing account_id"
                    ))
                })?;
                Ok(RegistryChangeEvent::AccountChanged {
                    event_id: row.event_id,
                    account_id,
                })
            }
            RegistryEventType::WalletCardInstalled => {
                Ok(RegistryChangeEvent::WalletCardInstalled {
                    event_id: row.event_id,
                    holder: row
                        .authority
                        .holder
                        .ok_or_else(|| missing("WalletCardInstalled", "holder"))?,
                    card_id: row
                        .authority
                        .card_id
                        .ok_or_else(|| missing("WalletCardInstalled", "card_id"))?,
                })
            }
            RegistryEventType::WalletCardUninstalled => {
                Ok(RegistryChangeEvent::WalletCardUninstalled {
                    event_id: row.event_id,
                    holder: row
                        .authority
                        .holder
                        .ok_or_else(|| missing("WalletCardUninstalled", "holder"))?,
                    card_id: row
                        .authority
                        .card_id
                        .ok_or_else(|| missing("WalletCardUninstalled", "card_id"))?,
                })
            }
            RegistryEventType::CardTombstoned => Ok(RegistryChangeEvent::CardTombstoned {
                event_id: row.event_id,
                card_id: row
                    .authority
                    .card_id
                    .ok_or_else(|| missing("CardTombstoned", "card_id"))?,
            }),
            RegistryEventType::CardTokenRevoked => Ok(RegistryChangeEvent::CardTokenRevoked {
                event_id: row.event_id,
                token_id: CardTokenId(
                    row.authority
                        .token_id
                        .ok_or_else(|| missing("CardTokenRevoked", "token_id"))?,
                ),
            }),
            RegistryEventType::AccountTokenRevoked => {
                Ok(RegistryChangeEvent::AccountTokenRevoked {
                    event_id: row.event_id,
                    account_id: AccountId(
                        row.account_id
                            .ok_or_else(|| missing("AccountTokenRevoked", "account_id"))?,
                    ),
                    token_id: TokenId(
                        row.authority
                            .token_id
                            .ok_or_else(|| missing("AccountTokenRevoked", "token_id"))?,
                    ),
                })
            }
            RegistryEventType::CardLimitChanged => Ok(RegistryChangeEvent::CardLimitChanged {
                event_id: row.event_id,
                target: row
                    .authority
                    .limit_target
                    .ok_or_else(|| missing("CardLimitChanged", "limit_target"))?,
            }),
            RegistryEventType::CardDeclarationsChanged => {
                Ok(RegistryChangeEvent::CardDeclarationsChanged {
                    event_id: row.event_id,
                })
            }
        }
    }
}

fn missing(event: &str, field: &str) -> RepoError {
    RepoError::InternalError(anyhow::anyhow!("{event} event missing {field}"))
}

/// Maps raw registry event rows to typed events.
///
/// This mapping layer is also where we keep temporary compatibility handling for
/// legacy rows during rolling deployments that introduce breaking event-shape
/// changes.
fn try_map_registry_change_event_row(
    row: RegistryChangeEventRow,
) -> RepoResult<Option<RegistryChangeEvent>> {
    if matches!(row.event_type, RegistryEventType::DeploymentChanged)
        && row.current_deployment_revision_id.is_none()
    {
        warn!(
            event_id = row.event_id.0,
            deployment_revision_id = ?row.deployment_revision_id,
            "Skipping legacy DeploymentChanged registry event without current_deployment_revision_id"
        );
        // TODO: remove this compatibility skip path in some of the next release cycles.
        return Ok(None);
    }

    RegistryChangeEvent::try_from(row).map(Some)
}

/// Data for inserting a new registry change event (no event_id yet).
#[derive(Debug, Clone)]
pub struct NewRegistryChangeEvent {
    pub event_type: RegistryEventType,
    pub environment_id: Option<Uuid>,
    pub deployment_revision_id: Option<i64>,
    pub current_deployment_revision_id: Option<i64>,
    pub account_id: Option<Uuid>,
    pub grantee_account_id: Option<Uuid>,
    pub domains: Vec<String>,
    pub resource_definition_id: Option<Uuid>,
    pub resource_name: Option<String>,
    pub application_id: Option<Uuid>,
    pub app_name: Option<String>,
    pub environment_ids: Vec<Uuid>,
    pub env_name: Option<String>,
    pub card_ids: Vec<Uuid>,
    pub authority: AuthorityEventColumns,
}

impl NewRegistryChangeEvent {
    fn authority_event(
        event_type: RegistryEventType,
        account_id: Option<Uuid>,
        authority: AuthorityEventColumns,
    ) -> Self {
        Self {
            event_type,
            environment_id: None,
            deployment_revision_id: None,
            current_deployment_revision_id: None,
            account_id,
            grantee_account_id: None,
            domains: Vec::new(),
            resource_definition_id: None,
            resource_name: None,
            application_id: None,
            app_name: None,
            environment_ids: Vec::new(),
            env_name: None,
            card_ids: Vec::new(),
            authority,
        }
    }

    pub fn wallet_card_installed(holder: Pair, card_id: CardId) -> Self {
        Self::authority_event(
            RegistryEventType::WalletCardInstalled,
            None,
            AuthorityEventColumns {
                holder: Some(holder),
                card_id: Some(card_id),
                ..Default::default()
            },
        )
    }

    pub fn wallet_card_uninstalled(holder: Pair, card_id: CardId) -> Self {
        Self::authority_event(
            RegistryEventType::WalletCardUninstalled,
            None,
            AuthorityEventColumns {
                holder: Some(holder),
                card_id: Some(card_id),
                ..Default::default()
            },
        )
    }

    pub fn card_tombstoned(card_id: CardId) -> Self {
        Self::authority_event(
            RegistryEventType::CardTombstoned,
            None,
            AuthorityEventColumns {
                card_id: Some(card_id),
                ..Default::default()
            },
        )
    }

    pub fn card_token_revoked(token_id: CardTokenId) -> Self {
        Self::authority_event(
            RegistryEventType::CardTokenRevoked,
            None,
            AuthorityEventColumns {
                token_id: Some(token_id.0),
                ..Default::default()
            },
        )
    }

    pub fn account_token_revoked(account_id: AccountId, token_id: TokenId) -> Self {
        Self::authority_event(
            RegistryEventType::AccountTokenRevoked,
            Some(account_id.0),
            AuthorityEventColumns {
                token_id: Some(token_id.0),
                ..Default::default()
            },
        )
    }

    pub fn card_limit_changed(target: LimitTarget) -> Self {
        Self::authority_event(
            RegistryEventType::CardLimitChanged,
            None,
            AuthorityEventColumns {
                limit_target: Some(target),
                ..Default::default()
            },
        )
    }

    pub fn card_declarations_changed() -> Self {
        Self::authority_event(
            RegistryEventType::CardDeclarationsChanged,
            None,
            AuthorityEventColumns::default(),
        )
    }

    pub fn deployment_changed(
        environment_id: Uuid,
        deployment_revision_id: i64,
        current_deployment_revision_id: i64,
    ) -> Self {
        Self {
            event_type: RegistryEventType::DeploymentChanged,
            environment_id: Some(environment_id),
            deployment_revision_id: Some(deployment_revision_id),
            current_deployment_revision_id: Some(current_deployment_revision_id),
            account_id: None,
            grantee_account_id: None,
            domains: Vec::new(),
            resource_definition_id: None,
            resource_name: None,
            application_id: None,
            app_name: None,
            environment_ids: Vec::new(),
            env_name: None,
            card_ids: Vec::new(),
            authority: AuthorityEventColumns::default(),
        }
    }

    pub fn domain_registration_changed(environment_id: Uuid, domains: Vec<String>) -> Self {
        Self {
            event_type: RegistryEventType::DomainRegistrationChanged,
            environment_id: Some(environment_id),
            deployment_revision_id: None,
            current_deployment_revision_id: None,
            account_id: None,
            grantee_account_id: None,
            domains,
            resource_definition_id: None,
            resource_name: None,
            application_id: None,
            app_name: None,
            environment_ids: Vec::new(),
            env_name: None,
            card_ids: Vec::new(),
            authority: AuthorityEventColumns::default(),
        }
    }

    pub fn account_tokens_invalidated(account_id: Uuid) -> Self {
        Self {
            event_type: RegistryEventType::AccountTokensInvalidated,
            environment_id: None,
            deployment_revision_id: None,
            current_deployment_revision_id: None,
            account_id: Some(account_id),
            grantee_account_id: None,
            domains: Vec::new(),
            resource_definition_id: None,
            resource_name: None,
            application_id: None,
            app_name: None,
            environment_ids: Vec::new(),
            env_name: None,
            card_ids: Vec::new(),
            authority: AuthorityEventColumns::default(),
        }
    }

    pub fn environment_permissions_changed(environment_id: Uuid, grantee_account_id: Uuid) -> Self {
        Self {
            event_type: RegistryEventType::EnvironmentPermissionsChanged,
            environment_id: Some(environment_id),
            deployment_revision_id: None,
            current_deployment_revision_id: None,
            account_id: None,
            grantee_account_id: Some(grantee_account_id),
            domains: Vec::new(),
            resource_definition_id: None,
            resource_name: None,
            application_id: None,
            app_name: None,
            environment_ids: Vec::new(),
            env_name: None,
            card_ids: Vec::new(),
            authority: AuthorityEventColumns::default(),
        }
    }

    pub fn security_scheme_changed(environment_id: Uuid) -> Self {
        Self {
            event_type: RegistryEventType::SecuritySchemeChanged,
            environment_id: Some(environment_id),
            deployment_revision_id: None,
            current_deployment_revision_id: None,
            account_id: None,
            grantee_account_id: None,
            domains: Vec::new(),
            resource_definition_id: None,
            resource_name: None,
            application_id: None,
            app_name: None,
            environment_ids: Vec::new(),
            env_name: None,
            card_ids: Vec::new(),
            authority: AuthorityEventColumns::default(),
        }
    }

    pub fn retry_policy_changed(environment_id: Uuid) -> Self {
        Self {
            event_type: RegistryEventType::RetryPolicyChanged,
            environment_id: Some(environment_id),
            deployment_revision_id: None,
            current_deployment_revision_id: None,
            account_id: None,
            grantee_account_id: None,
            domains: Vec::new(),
            resource_definition_id: None,
            resource_name: None,
            application_id: None,
            app_name: None,
            environment_ids: Vec::new(),
            env_name: None,
            card_ids: Vec::new(),
            authority: AuthorityEventColumns::default(),
        }
    }

    pub fn resource_definition_changed(
        environment_id: Uuid,
        resource_definition_id: Uuid,
        resource_name: String,
    ) -> Self {
        Self {
            event_type: RegistryEventType::ResourceDefinitionChanged,
            environment_id: Some(environment_id),
            deployment_revision_id: None,
            current_deployment_revision_id: None,
            account_id: None,
            grantee_account_id: None,
            domains: Vec::new(),
            resource_definition_id: Some(resource_definition_id),
            resource_name: Some(resource_name),
            application_id: None,
            app_name: None,
            environment_ids: Vec::new(),
            env_name: None,
            card_ids: Vec::new(),
            authority: AuthorityEventColumns::default(),
        }
    }

    pub fn agent_secret_changed(environment_id: Uuid) -> Self {
        Self {
            event_type: RegistryEventType::AgentSecretChanged,
            environment_id: Some(environment_id),
            deployment_revision_id: None,
            current_deployment_revision_id: None,
            account_id: None,
            grantee_account_id: None,
            domains: Vec::new(),
            resource_definition_id: None,
            resource_name: None,
            application_id: None,
            app_name: None,
            environment_ids: Vec::new(),
            env_name: None,
            card_ids: Vec::new(),
            authority: AuthorityEventColumns::default(),
        }
    }

    pub fn application_deleted(
        application_id: Uuid,
        account_id: Uuid,
        app_name: String,
        environment_ids: Vec<Uuid>,
    ) -> Self {
        Self {
            event_type: RegistryEventType::ApplicationDeleted,
            environment_id: None,
            deployment_revision_id: None,
            current_deployment_revision_id: None,
            account_id: Some(account_id),
            grantee_account_id: None,
            domains: Vec::new(),
            resource_definition_id: None,
            resource_name: None,
            application_id: Some(application_id),
            app_name: Some(app_name),
            environment_ids,
            env_name: None,
            card_ids: Vec::new(),
            authority: AuthorityEventColumns::default(),
        }
    }

    pub fn environment_deleted(environment_id: Uuid, app_name: String, env_name: String) -> Self {
        Self {
            event_type: RegistryEventType::EnvironmentDeleted,
            environment_id: Some(environment_id),
            deployment_revision_id: None,
            current_deployment_revision_id: None,
            account_id: None,
            grantee_account_id: None,
            domains: Vec::new(),
            resource_definition_id: None,
            resource_name: None,
            application_id: None,
            app_name: Some(app_name),
            environment_ids: Vec::new(),
            env_name: Some(env_name),
            card_ids: Vec::new(),
            authority: AuthorityEventColumns::default(),
        }
    }

    pub fn cards_revoked(card_ids: Vec<Uuid>) -> Self {
        Self {
            event_type: RegistryEventType::CardRevoked,
            environment_id: None,
            deployment_revision_id: None,
            current_deployment_revision_id: None,
            account_id: None,
            grantee_account_id: None,
            domains: Vec::new(),
            resource_definition_id: None,
            resource_name: None,
            application_id: None,
            app_name: None,
            environment_ids: Vec::new(),
            env_name: None,
            card_ids,
            authority: AuthorityEventColumns::default(),
        }
    }

    pub fn account_changed(account_id: Uuid) -> Self {
        Self {
            event_type: RegistryEventType::AccountChanged,
            environment_id: None,
            deployment_revision_id: None,
            current_deployment_revision_id: None,
            account_id: Some(account_id),
            grantee_account_id: None,
            domains: Vec::new(),
            resource_definition_id: None,
            resource_name: None,
            application_id: None,
            app_name: None,
            environment_ids: Vec::new(),
            env_name: None,
            card_ids: Vec::new(),
            authority: AuthorityEventColumns::default(),
        }
    }
}

/// Database operations for the registry_change_events outbox table.
#[async_trait]
pub trait RegistryChangeRepo: Send + Sync {
    /// Fetch all events with event_id > last_seen, ordered by event_id ASC.
    async fn get_events_since(
        &self,
        last_seen_event_id: ChangeEventId,
    ) -> RepoResult<Vec<RegistryChangeEvent>>;

    /// Get the latest event_id, if any.
    async fn get_latest_event_id(&self) -> RepoResult<Option<ChangeEventId>>;

    /// Get the latest committed number and the latest removal number of the journal.
    async fn get_watermark(&self) -> RepoResult<RegistryChangeWatermark>;

    /// Stores the lease policy when the journal has none, and returns the stored policy as
    /// `(lease_duration_ms, clock_rate_margin_ms)`.
    async fn claim_lease_policy(
        &self,
        lease_duration_ms: i64,
        clock_rate_margin_ms: i64,
    ) -> RepoResult<(i64, i64)>;

    /// Delete events older than the given cutoff.
    async fn cleanup_old_events(&self, retention_seconds: i64) -> RepoResult<u64>;

    /// Runs the periodic cleanup loop. Sleeps for `interval` between iterations,
    /// deletes events older than `retention`, and logs results.
    /// Never returns — intended to be run as a background task.
    async fn run_cleanup_loop(
        &self,
        retention: std::time::Duration,
        interval: std::time::Duration,
    ) -> anyhow::Result<()> {
        loop {
            tokio::time::sleep(interval).await;
            match self.cleanup_old_events(retention.as_secs() as i64).await {
                Ok(count) => {
                    if count > 0 {
                        tracing::info!("Cleaned up {count} old deployment change events");
                    }
                }
                Err(e) => {
                    tracing::warn!("Failed to clean up old deployment change events: {e}");
                }
            }
        }
    }
}

static METRICS_SVC_NAME: &str = "registry_change";

pub struct DbRegistryChangeRepo<DBP: Pool> {
    db_pool: DBP,
}

impl<DBP: Pool> DbRegistryChangeRepo<DBP> {
    pub fn new(db_pool: DBP) -> Self {
        Self { db_pool }
    }

    fn with_ro(&self, api_name: &'static str) -> DBP::LabelledApi {
        self.db_pool.with_ro(METRICS_SVC_NAME, api_name)
    }

    fn with_rw(&self, api_name: &'static str) -> DBP::LabelledApi {
        self.db_pool.with_rw(METRICS_SVC_NAME, api_name)
    }
}

// Postgres implementation.
#[async_trait]
#[golem_async_trait::region_simple]
impl RegistryChangeRepo for DbRegistryChangeRepo<PostgresPool> {
    async fn get_events_since(
        &self,
        last_seen_event_id: ChangeEventId,
    ) -> RepoResult<Vec<RegistryChangeEvent>> {
        let rows = self
            .with_ro("get_events_since")
            .fetch_all(
                sqlx::query(indoc! { r#"
                    SELECT event_id, event_type, environment_id,
                           deployment_revision_id, current_deployment_revision_id, account_id,
                           grantee_account_id, domains,
                           resource_definition_id, resource_name,
                           application_id, environment_ids, app_name, env_name, card_ids,
                           holder_issuer, holder_subject, card_id, token_id, limit_target
                    FROM registry_change_events
                    WHERE event_id > $1
                    ORDER BY event_id ASC
                "#})
                .bind(last_seen_event_id.0),
            )
            .await?;

        let mut events = Vec::with_capacity(rows.len());

        for row in &rows {
            let event_type_raw: i16 = row.try_get("event_type").map_err(RepoError::from)?;
            let domains: Option<Vec<String>> = row.try_get("domains").map_err(RepoError::from)?;
            let environment_ids: Option<Vec<Uuid>> =
                row.try_get("environment_ids").map_err(RepoError::from)?;
            let parsed_row = RegistryChangeEventRow {
                event_id: ChangeEventId(row.try_get("event_id").map_err(RepoError::from)?),
                event_type: RegistryEventType::try_from(event_type_raw)?,
                environment_id: row.try_get("environment_id").map_err(RepoError::from)?,
                deployment_revision_id: row
                    .try_get("deployment_revision_id")
                    .map_err(RepoError::from)?,
                current_deployment_revision_id: row
                    .try_get("current_deployment_revision_id")
                    .map_err(RepoError::from)?,
                account_id: row.try_get("account_id").map_err(RepoError::from)?,
                grantee_account_id: row.try_get("grantee_account_id").map_err(RepoError::from)?,
                domains: domains.unwrap_or_default(),
                resource_definition_id: row
                    .try_get("resource_definition_id")
                    .map_err(RepoError::from)?,
                resource_name: row.try_get("resource_name").map_err(RepoError::from)?,
                application_id: row.try_get("application_id").map_err(RepoError::from)?,
                app_name: row.try_get("app_name").map_err(RepoError::from)?,
                environment_ids: environment_ids.unwrap_or_default(),
                env_name: row.try_get("env_name").map_err(RepoError::from)?,
                card_ids: deserialize_card_ids(row.try_get("card_ids").map_err(RepoError::from)?)?,
                authority: AuthorityEventColumns::decode(
                    row.try_get("holder_issuer").map_err(RepoError::from)?,
                    row.try_get("holder_subject").map_err(RepoError::from)?,
                    row.try_get("card_id").map_err(RepoError::from)?,
                    row.try_get("token_id").map_err(RepoError::from)?,
                    row.try_get("limit_target").map_err(RepoError::from)?,
                )?,
            };

            if let Some(event) = try_map_registry_change_event_row(parsed_row)? {
                events.push(event);
            }
        }

        Ok(events)
    }

    async fn get_latest_event_id(&self) -> RepoResult<Option<ChangeEventId>> {
        let row = self
            .with_ro("get_latest_event_id")
            .fetch_optional(sqlx::query(indoc! { r#"
                    SELECT event_id FROM registry_change_events
                    ORDER BY event_id DESC
                    LIMIT 1
                "#}))
            .await?;

        match row {
            Some(row) => Ok(Some(ChangeEventId(
                row.try_get("event_id").map_err(RepoError::from)?,
            ))),
            None => Ok(None),
        }
    }

    async fn get_watermark(&self) -> RepoResult<RegistryChangeWatermark> {
        let (committed, pending_fence): (i64, i64) = self
            .with_ro("get_watermark")
            .fetch_one_as(sqlx::query_as(indoc! { r#"
                    SELECT committed_event_id, removal_event_id
                    FROM registry_change_state
                    WHERE state_id = 1
                "#}))
            .await?;

        Ok(RegistryChangeWatermark {
            committed: ChangeEventId(committed),
            pending_fence: ChangeEventId(pending_fence),
        })
    }

    async fn claim_lease_policy(
        &self,
        lease_duration_ms: i64,
        clock_rate_margin_ms: i64,
    ) -> RepoResult<(i64, i64)> {
        self.with_rw("claim_lease_policy")
            .fetch_one_as(
                sqlx::query_as(CLAIM_LEASE_POLICY)
                    .bind(lease_duration_ms)
                    .bind(clock_rate_margin_ms),
            )
            .await
    }

    async fn cleanup_old_events(&self, retention_seconds: i64) -> RepoResult<u64> {
        let cutoff = SqlDateTime::new(
            jiff::Timestamp::now() - jiff::SignedDuration::from_secs(retention_seconds),
        );
        let result = self
            .with_rw("cleanup_old_events")
            .execute(
                sqlx::query(indoc! { r#"
                    DELETE FROM registry_change_events WHERE changed_at < $1
                "#})
                .bind(cutoff),
            )
            .await?;

        Ok(result.rows_affected())
    }
}

// SQLite implementation.
#[async_trait]
#[golem_async_trait::region_simple]
impl RegistryChangeRepo for DbRegistryChangeRepo<SqlitePool> {
    async fn get_events_since(
        &self,
        last_seen_event_id: ChangeEventId,
    ) -> RepoResult<Vec<RegistryChangeEvent>> {
        let rows = self
            .with_ro("get_events_since")
            .fetch_all(
                sqlx::query(indoc! { r#"
                    SELECT event_id, event_type, environment_id,
                           deployment_revision_id, current_deployment_revision_id, account_id,
                           grantee_account_id, domains,
                           resource_definition_id, resource_name,
                           application_id, environment_ids, app_name, env_name, card_ids,
                           holder_issuer, holder_subject, card_id, token_id, limit_target
                    FROM registry_change_events
                    WHERE event_id > $1
                    ORDER BY event_id ASC
                "#})
                .bind(last_seen_event_id.0),
            )
            .await?;

        let mut events = Vec::with_capacity(rows.len());

        for row in &rows {
            let event_type_raw: i16 = row.try_get("event_type").map_err(RepoError::from)?;
            let domains_json: Option<String> = row.try_get("domains").map_err(RepoError::from)?;
            let domains: Vec<String> = match domains_json {
                Some(json) if !json.is_empty() => serde_json::from_str(&json).map_err(|e| {
                    RepoError::InternalError(anyhow::anyhow!("Failed to deserialize domains: {e}"))
                })?,
                _ => Vec::new(),
            };
            // SQLite stores UUID arrays as JSON strings
            let environment_ids_json: Option<String> =
                row.try_get("environment_ids").map_err(RepoError::from)?;
            let environment_ids: Vec<Uuid> = match environment_ids_json {
                Some(json) if !json.is_empty() => {
                    let strings: Vec<String> = serde_json::from_str(&json).map_err(|e| {
                        RepoError::InternalError(anyhow::anyhow!(
                            "Failed to deserialize environment_ids: {e}"
                        ))
                    })?;
                    strings
                        .iter()
                        .map(|s| {
                            Uuid::parse_str(s).map_err(|e| {
                                RepoError::InternalError(anyhow::anyhow!(
                                    "Invalid UUID in environment_ids: {e}"
                                ))
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?
                }
                _ => Vec::new(),
            };
            let parsed_row = RegistryChangeEventRow {
                event_id: ChangeEventId(row.try_get("event_id").map_err(RepoError::from)?),
                event_type: RegistryEventType::try_from(event_type_raw)?,
                environment_id: row.try_get("environment_id").map_err(RepoError::from)?,
                deployment_revision_id: row
                    .try_get("deployment_revision_id")
                    .map_err(RepoError::from)?,
                current_deployment_revision_id: row
                    .try_get("current_deployment_revision_id")
                    .map_err(RepoError::from)?,
                account_id: row.try_get("account_id").map_err(RepoError::from)?,
                grantee_account_id: row.try_get("grantee_account_id").map_err(RepoError::from)?,
                domains,
                resource_definition_id: row
                    .try_get("resource_definition_id")
                    .map_err(RepoError::from)?,
                resource_name: row.try_get("resource_name").map_err(RepoError::from)?,
                application_id: row.try_get("application_id").map_err(RepoError::from)?,
                app_name: row.try_get("app_name").map_err(RepoError::from)?,
                environment_ids,
                env_name: row.try_get("env_name").map_err(RepoError::from)?,
                card_ids: deserialize_card_ids(row.try_get("card_ids").map_err(RepoError::from)?)?,
                authority: AuthorityEventColumns::decode(
                    row.try_get("holder_issuer").map_err(RepoError::from)?,
                    row.try_get("holder_subject").map_err(RepoError::from)?,
                    row.try_get("card_id").map_err(RepoError::from)?,
                    row.try_get("token_id").map_err(RepoError::from)?,
                    row.try_get("limit_target").map_err(RepoError::from)?,
                )?,
            };

            if let Some(event) = try_map_registry_change_event_row(parsed_row)? {
                events.push(event);
            }
        }

        Ok(events)
    }

    async fn get_latest_event_id(&self) -> RepoResult<Option<ChangeEventId>> {
        let row = self
            .with_ro("get_latest_event_id")
            .fetch_optional(sqlx::query(indoc! { r#"
                    SELECT event_id FROM registry_change_events
                    ORDER BY event_id DESC
                    LIMIT 1
                "#}))
            .await?;

        match row {
            Some(row) => Ok(Some(ChangeEventId(
                row.try_get("event_id").map_err(RepoError::from)?,
            ))),
            None => Ok(None),
        }
    }

    async fn get_watermark(&self) -> RepoResult<RegistryChangeWatermark> {
        let (committed, pending_fence): (i64, i64) = self
            .with_ro("get_watermark")
            .fetch_one_as(sqlx::query_as(indoc! { r#"
                    SELECT committed_event_id, removal_event_id
                    FROM registry_change_state
                    WHERE state_id = 1
                "#}))
            .await?;

        Ok(RegistryChangeWatermark {
            committed: ChangeEventId(committed),
            pending_fence: ChangeEventId(pending_fence),
        })
    }

    async fn claim_lease_policy(
        &self,
        lease_duration_ms: i64,
        clock_rate_margin_ms: i64,
    ) -> RepoResult<(i64, i64)> {
        self.with_rw("claim_lease_policy")
            .fetch_one_as(
                sqlx::query_as(CLAIM_LEASE_POLICY)
                    .bind(lease_duration_ms)
                    .bind(clock_rate_margin_ms),
            )
            .await
    }

    async fn cleanup_old_events(&self, retention_seconds: i64) -> RepoResult<u64> {
        let cutoff = SqlDateTime::new(
            jiff::Timestamp::now() - jiff::SignedDuration::from_secs(retention_seconds),
        );
        let result = self
            .with_rw("cleanup_old_events")
            .execute(
                sqlx::query(indoc! { r#"
                    DELETE FROM registry_change_events WHERE changed_at < $1
                "#})
                .bind(cutoff),
            )
            .await?;

        Ok(result.rows_affected())
    }
}

/// Stores the lease policy in the journal state row unless it holds one. One statement locks
/// the row, so concurrent registries agree on the first policy stored.
const CLAIM_LEASE_POLICY: &str = indoc! { r#"
    UPDATE registry_change_state
    SET lease_duration_ms = COALESCE(lease_duration_ms, $1),
        clock_rate_margin_ms = COALESCE(clock_rate_margin_ms, $2)
    WHERE state_id = 1
    RETURNING lease_duration_ms, clock_rate_margin_ms
"#};

/// Takes the next event number from the journal state row. The row stays locked until the
/// transaction ends, so numbers are consecutive in commit order and a rollback returns its
/// number. An event that removes authority also moves the removal number.
const NEXT_EVENT_ID: &str = indoc! { r#"
    UPDATE registry_change_state
    SET committed_event_id = committed_event_id + 1,
        removal_event_id = CASE WHEN $1 THEN committed_event_id + 1 ELSE removal_event_id END
    WHERE state_id = 1
    RETURNING committed_event_id
"#};

/// Create a registry change event inside an existing transaction.
///
/// Postgres acquires an advisory transaction lock, takes the next event number, inserts the
/// event row, and sends `pg_notify('registry_change', event_id)` in the same transaction.
/// SQLite takes the next event number and inserts the event row in the same transaction and
/// relies on signal_new_events_available being called after the transaction is finished.
///
/// Postgres uses native `text[]` for the domains column; SQLite stores
/// domains as a JSON string. We provide one inherent impl per supported
/// pool type so `trait_gen`-expanded callers can invoke
/// `DbRegistryChangeRepo::<PostgresPool>::create_change_event_in_tx(...)`
/// or `DbRegistryChangeRepo::<SqlitePool>::create_change_event_in_tx(...)`.
impl DbRegistryChangeRepo<PostgresPool> {
    pub async fn create_change_event_in_tx(
        tx: &mut <<PostgresPool as Pool>::LabelledApi as LabelledPoolApi>::LabelledTransaction,
        event: &NewRegistryChangeEvent,
    ) -> RepoResult<ChangeEventId> {
        tx.execute(
            sqlx::query("SELECT pg_advisory_xact_lock($1)").bind(REGISTRY_CHANGE_ADVISORY_LOCK_KEY),
        )
        .await?;

        let event_type: i16 = event.event_type.into();
        let domains: &[String] = &event.domains;
        let environment_ids: &[Uuid] = &event.environment_ids;
        let card_ids = serialize_card_ids(&event.card_ids)?;
        let limit_target = event.authority.encoded_limit_target()?;
        let (event_id,): (i64,) = tx
            .fetch_one_as(sqlx::query_as(NEXT_EVENT_ID).bind(event.event_type.removes_authority()))
            .await?;
        let event_id = ChangeEventId(event_id);
        tx.execute(
                sqlx::query(indoc! { r#"
                    INSERT INTO registry_change_events
                        (event_type, environment_id, deployment_revision_id, current_deployment_revision_id,
                         account_id, grantee_account_id, domains,
                         resource_definition_id, resource_name,
                         application_id, environment_ids, app_name, env_name, card_ids,
                         holder_issuer, holder_subject, card_id, token_id, limit_target, event_id)
                    VALUES ($1, $2, $3, $4, $5, $6, $7::text[], $8, $9, $10, $11::uuid[], $12, $13, $14,
                            $15, $16, $17, $18, $19, $20)
                "#})
                .bind(event_type)
                .bind(event.environment_id)
                .bind(event.deployment_revision_id)
                .bind(event.current_deployment_revision_id)
                .bind(event.account_id)
                .bind(event.grantee_account_id)
                .bind(domains)
                .bind(event.resource_definition_id)
                .bind(&event.resource_name)
                .bind(event.application_id)
                .bind(environment_ids)
                .bind(event.app_name.as_deref())
                .bind(event.env_name.as_deref())
                .bind(card_ids)
                .bind(event.authority.holder.as_ref().map(|holder| holder.issuer.as_str()))
                .bind(event.authority.holder.as_ref().map(|holder| holder.subject.as_str()))
                .bind(event.authority.card_id.as_ref().map(ToString::to_string))
                .bind(event.authority.token_id)
                .bind(limit_target)
                .bind(event_id.0),
            )
            .await?;

        tx.execute(sqlx::query("SELECT pg_notify('registry_change', $1::text)").bind(event_id.0))
            .await?;

        Ok(event_id)
    }
}

impl DbRegistryChangeRepo<SqlitePool> {
    pub async fn create_change_event_in_tx(
        tx: &mut <<SqlitePool as Pool>::LabelledApi as LabelledPoolApi>::LabelledTransaction,
        event: &NewRegistryChangeEvent,
    ) -> RepoResult<ChangeEventId> {
        let event_type: i16 = event.event_type.into();
        let card_ids = serialize_card_ids(&event.card_ids)?;
        let domains_json = if event.domains.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&event.domains).map_err(|e| {
                RepoError::InternalError(anyhow::anyhow!("Failed to serialize domains: {e}"))
            })?)
        };
        // SQLite stores UUID arrays as JSON strings
        let environment_ids_json = if event.environment_ids.is_empty() {
            None
        } else {
            let strings: Vec<String> = event
                .environment_ids
                .iter()
                .map(|id| id.to_string())
                .collect();
            Some(serde_json::to_string(&strings).map_err(|e| {
                RepoError::InternalError(anyhow::anyhow!(
                    "Failed to serialize environment_ids: {e}"
                ))
            })?)
        };
        let limit_target = event.authority.encoded_limit_target()?;
        let (event_id,): (i64,) = tx
            .fetch_one_as(sqlx::query_as(NEXT_EVENT_ID).bind(event.event_type.removes_authority()))
            .await?;
        tx.execute(
                sqlx::query(indoc! { r#"
                    INSERT INTO registry_change_events
                        (event_type, environment_id, deployment_revision_id, current_deployment_revision_id,
                         account_id, grantee_account_id, domains,
                         resource_definition_id, resource_name,
                         application_id, environment_ids, app_name, env_name, card_ids,
                         holder_issuer, holder_subject, card_id, token_id, limit_target, event_id)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14,
                            $15, $16, $17, $18, $19, $20)
                "#})
                .bind(event_type)
                .bind(event.environment_id)
                .bind(event.deployment_revision_id)
                .bind(event.current_deployment_revision_id)
                .bind(event.account_id)
                .bind(event.grantee_account_id)
                .bind(&domains_json)
                .bind(event.resource_definition_id)
                .bind(&event.resource_name)
                .bind(event.application_id)
                .bind(environment_ids_json.as_deref())
                .bind(event.app_name.as_deref())
                .bind(event.env_name.as_deref())
                .bind(card_ids)
                .bind(event.authority.holder.as_ref().map(|holder| holder.issuer.as_str()))
                .bind(event.authority.holder.as_ref().map(|holder| holder.subject.as_str()))
                .bind(event.authority.card_id.as_ref().map(ToString::to_string))
                .bind(event.authority.token_id)
                .bind(limit_target)
                .bind(event_id),
            )
            .await?;

        Ok(ChangeEventId(event_id))
    }
}

fn serialize_card_ids(card_ids: &[Uuid]) -> RepoResult<Option<Vec<u8>>> {
    if card_ids.is_empty() {
        Ok(None)
    } else {
        serialization::serialize(&card_ids.to_vec())
            .map(Some)
            .map_err(|e| RepoError::InternalError(anyhow::anyhow!(e)))
    }
}

fn deserialize_card_ids(bytes: Option<Vec<u8>>) -> RepoResult<Vec<Uuid>> {
    match bytes {
        Some(bytes) => {
            serialization::decode(&bytes).map_err(|e| RepoError::InternalError(anyhow::anyhow!(e)))
        }
        None => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn current_event_rows_decode_successfully() {
        let event_id = ChangeEventId(1);
        let environment_id = Uuid::new_v4();
        let account_id = Uuid::new_v4();
        let grantee_account_id = Uuid::new_v4();
        let resource_definition_id = Uuid::new_v4();
        let application_id = Uuid::new_v4();
        let app_name = "my-app".to_string();
        let env_name = "my-env".to_string();

        let cases = vec![
            RegistryChangeEventRow {
                event_id,
                event_type: RegistryEventType::DeploymentChanged,
                environment_id: Some(environment_id),
                deployment_revision_id: Some(42),
                current_deployment_revision_id: Some(41),
                account_id: None,
                grantee_account_id: None,
                domains: Vec::new(),
                resource_definition_id: None,
                resource_name: None,
                application_id: None,
                app_name: None,
                environment_ids: Vec::new(),
                env_name: None,
                card_ids: Vec::new(),
                authority: AuthorityEventColumns::default(),
            },
            RegistryChangeEventRow {
                event_id,
                event_type: RegistryEventType::AccountTokensInvalidated,
                environment_id: None,
                deployment_revision_id: None,
                current_deployment_revision_id: None,
                account_id: Some(account_id),
                grantee_account_id: None,
                domains: Vec::new(),
                resource_definition_id: None,
                resource_name: None,
                application_id: None,
                app_name: None,
                environment_ids: Vec::new(),
                env_name: None,
                card_ids: Vec::new(),
                authority: AuthorityEventColumns::default(),
            },
            RegistryChangeEventRow {
                event_id,
                event_type: RegistryEventType::EnvironmentPermissionsChanged,
                environment_id: Some(environment_id),
                deployment_revision_id: None,
                current_deployment_revision_id: None,
                account_id: None,
                grantee_account_id: Some(grantee_account_id),
                domains: Vec::new(),
                resource_definition_id: None,
                resource_name: None,
                application_id: None,
                app_name: None,
                environment_ids: Vec::new(),
                env_name: None,
                card_ids: Vec::new(),
                authority: AuthorityEventColumns::default(),
            },
            RegistryChangeEventRow {
                event_id,
                event_type: RegistryEventType::DomainRegistrationChanged,
                environment_id: Some(environment_id),
                deployment_revision_id: None,
                current_deployment_revision_id: None,
                account_id: None,
                grantee_account_id: None,
                domains: vec!["example.com".to_string()],
                resource_definition_id: None,
                resource_name: None,
                application_id: None,
                app_name: None,
                environment_ids: Vec::new(),
                env_name: None,
                card_ids: Vec::new(),
                authority: AuthorityEventColumns::default(),
            },
            RegistryChangeEventRow {
                event_id,
                event_type: RegistryEventType::SecuritySchemeChanged,
                environment_id: Some(environment_id),
                deployment_revision_id: None,
                current_deployment_revision_id: None,
                account_id: None,
                grantee_account_id: None,
                domains: Vec::new(),
                resource_definition_id: None,
                resource_name: None,
                application_id: None,
                app_name: None,
                environment_ids: Vec::new(),
                env_name: None,
                card_ids: Vec::new(),
                authority: AuthorityEventColumns::default(),
            },
            RegistryChangeEventRow {
                event_id,
                event_type: RegistryEventType::RetryPolicyChanged,
                environment_id: Some(environment_id),
                deployment_revision_id: None,
                current_deployment_revision_id: None,
                account_id: None,
                grantee_account_id: None,
                domains: Vec::new(),
                resource_definition_id: None,
                resource_name: None,
                application_id: None,
                app_name: None,
                environment_ids: Vec::new(),
                env_name: None,
                card_ids: Vec::new(),
                authority: AuthorityEventColumns::default(),
            },
            RegistryChangeEventRow {
                event_id,
                event_type: RegistryEventType::ResourceDefinitionChanged,
                environment_id: Some(environment_id),
                deployment_revision_id: None,
                current_deployment_revision_id: None,
                account_id: None,
                grantee_account_id: None,
                domains: Vec::new(),
                resource_definition_id: Some(resource_definition_id),
                resource_name: Some("res-name".to_string()),
                application_id: None,
                app_name: None,
                environment_ids: Vec::new(),
                env_name: None,
                card_ids: Vec::new(),
                authority: AuthorityEventColumns::default(),
            },
            RegistryChangeEventRow {
                event_id,
                event_type: RegistryEventType::AgentSecretChanged,
                environment_id: Some(environment_id),
                deployment_revision_id: None,
                current_deployment_revision_id: None,
                account_id: None,
                grantee_account_id: None,
                domains: Vec::new(),
                resource_definition_id: None,
                resource_name: None,
                application_id: None,
                app_name: None,
                environment_ids: Vec::new(),
                env_name: None,
                card_ids: Vec::new(),
                authority: AuthorityEventColumns::default(),
            },
            RegistryChangeEventRow {
                event_id,
                event_type: RegistryEventType::ApplicationDeleted,
                environment_id: None,
                deployment_revision_id: None,
                current_deployment_revision_id: None,
                account_id: Some(account_id),
                grantee_account_id: None,
                domains: Vec::new(),
                resource_definition_id: None,
                app_name: Some(app_name.clone()),
                resource_name: None,
                application_id: Some(application_id),
                environment_ids: vec![environment_id],
                env_name: None,
                card_ids: Vec::new(),
                authority: AuthorityEventColumns::default(),
            },
            RegistryChangeEventRow {
                event_id,
                event_type: RegistryEventType::EnvironmentDeleted,
                environment_id: Some(environment_id),
                deployment_revision_id: None,
                current_deployment_revision_id: None,
                account_id: None,
                grantee_account_id: None,
                domains: Vec::new(),
                resource_definition_id: None,
                resource_name: None,
                application_id: None,
                app_name: Some(app_name.clone()),
                environment_ids: Vec::new(),
                env_name: Some(env_name.clone()),
                card_ids: Vec::new(),
                authority: AuthorityEventColumns::default(),
            },
            RegistryChangeEventRow {
                event_id,
                event_type: RegistryEventType::AccountChanged,
                environment_id: None,
                deployment_revision_id: None,
                current_deployment_revision_id: None,
                account_id: Some(account_id),
                grantee_account_id: None,
                domains: Vec::new(),
                resource_definition_id: None,
                resource_name: None,
                application_id: None,
                app_name: None,
                environment_ids: Vec::new(),
                env_name: None,
                card_ids: Vec::new(),
                authority: AuthorityEventColumns::default(),
            },
        ];

        let holder = Pair::new("https://login.acme.example", "alice");
        let card_id = CardId::Stored(Uuid::new_v4());
        let authority_rows = [
            (
                RegistryEventType::WalletCardInstalled,
                None,
                AuthorityEventColumns {
                    holder: Some(holder.clone()),
                    card_id: Some(card_id.clone()),
                    ..Default::default()
                },
            ),
            (
                RegistryEventType::WalletCardUninstalled,
                None,
                AuthorityEventColumns {
                    holder: Some(holder),
                    card_id: Some(card_id.clone()),
                    ..Default::default()
                },
            ),
            (
                RegistryEventType::CardTombstoned,
                None,
                AuthorityEventColumns {
                    card_id: Some(card_id),
                    ..Default::default()
                },
            ),
            (
                RegistryEventType::CardTokenRevoked,
                None,
                AuthorityEventColumns {
                    token_id: Some(Uuid::new_v4()),
                    ..Default::default()
                },
            ),
            (
                RegistryEventType::AccountTokenRevoked,
                Some(account_id),
                AuthorityEventColumns {
                    token_id: Some(Uuid::new_v4()),
                    ..Default::default()
                },
            ),
            (
                RegistryEventType::CardLimitChanged,
                None,
                AuthorityEventColumns {
                    limit_target: Some(LimitTarget::Account(AccountId(account_id))),
                    ..Default::default()
                },
            ),
            (
                RegistryEventType::CardDeclarationsChanged,
                None,
                AuthorityEventColumns::default(),
            ),
        ];
        let cases = cases.into_iter().chain(authority_rows.into_iter().map(
            |(event_type, account_id, authority)| RegistryChangeEventRow {
                event_id,
                event_type,
                environment_id: None,
                deployment_revision_id: None,
                current_deployment_revision_id: None,
                account_id,
                grantee_account_id: None,
                domains: Vec::new(),
                resource_definition_id: None,
                resource_name: None,
                application_id: None,
                app_name: None,
                environment_ids: Vec::new(),
                env_name: None,
                card_ids: Vec::new(),
                authority,
            },
        ));

        for row in cases {
            let decoded = RegistryChangeEvent::try_from(row);
            assert!(decoded.is_ok(), "expected row to decode, got {decoded:?}");
        }
    }

    #[test]
    fn authority_rows_without_their_payload_fail_to_decode() {
        for event_type in [
            RegistryEventType::WalletCardInstalled,
            RegistryEventType::WalletCardUninstalled,
            RegistryEventType::CardTombstoned,
            RegistryEventType::CardTokenRevoked,
            RegistryEventType::AccountTokenRevoked,
            RegistryEventType::CardLimitChanged,
        ] {
            let row = RegistryChangeEventRow {
                event_id: ChangeEventId(1),
                event_type,
                environment_id: None,
                deployment_revision_id: None,
                current_deployment_revision_id: None,
                account_id: None,
                grantee_account_id: None,
                domains: Vec::new(),
                resource_definition_id: None,
                resource_name: None,
                application_id: None,
                app_name: None,
                environment_ids: Vec::new(),
                env_name: None,
                card_ids: Vec::new(),
                authority: AuthorityEventColumns::default(),
            };
            assert!(
                RegistryChangeEvent::try_from(row).is_err(),
                "{event_type:?} decoded without its payload"
            );
        }
        assert!(
            AuthorityEventColumns::decode(Some("https://issuer".into()), None, None, None, None)
                .is_err()
        );
        assert!(
            AuthorityEventColumns::decode(None, None, Some("not-a-card-id".into()), None, None)
                .is_err()
        );
    }

    #[test]
    fn legacy_deployment_row_without_current_revision_is_skipped() {
        let event_id = ChangeEventId(1);
        let environment_id = Uuid::new_v4();

        let legacy_row = RegistryChangeEventRow {
            event_id: ChangeEventId(2),
            event_type: RegistryEventType::DeploymentChanged,
            environment_id: Some(environment_id),
            deployment_revision_id: Some(43),
            current_deployment_revision_id: None,
            account_id: None,
            grantee_account_id: None,
            domains: Vec::new(),
            resource_definition_id: None,
            resource_name: None,
            application_id: None,
            app_name: None,
            environment_ids: Vec::new(),
            env_name: None,
            card_ids: Vec::new(),
            authority: AuthorityEventColumns::default(),
        };

        let valid_row = RegistryChangeEventRow {
            event_id,
            event_type: RegistryEventType::DeploymentChanged,
            environment_id: Some(environment_id),
            deployment_revision_id: Some(42),
            current_deployment_revision_id: Some(41),
            account_id: None,
            grantee_account_id: None,
            domains: Vec::new(),
            resource_definition_id: None,
            resource_name: None,
            application_id: None,
            app_name: None,
            environment_ids: Vec::new(),
            env_name: None,
            card_ids: Vec::new(),
            authority: AuthorityEventColumns::default(),
        };

        let skipped = try_map_registry_change_event_row(legacy_row).expect("row mapping failed");
        let decoded = try_map_registry_change_event_row(valid_row).expect("row mapping failed");

        assert!(skipped.is_none());
        assert_eq!(decoded.expect("expected valid row").event_id(), event_id);
    }

    #[test]
    fn malformed_non_legacy_rows_still_error() {
        let malformed_row = RegistryChangeEventRow {
            event_id: ChangeEventId(3),
            event_type: RegistryEventType::AccountTokensInvalidated,
            environment_id: None,
            deployment_revision_id: None,
            current_deployment_revision_id: None,
            account_id: None,
            grantee_account_id: None,
            domains: Vec::new(),
            resource_definition_id: None,
            resource_name: None,
            application_id: None,
            app_name: None,
            environment_ids: Vec::new(),
            env_name: None,
            card_ids: Vec::new(),
            authority: AuthorityEventColumns::default(),
        };

        let result = try_map_registry_change_event_row(malformed_row);
        assert!(result.is_err(), "expected malformed row to error");
    }
}

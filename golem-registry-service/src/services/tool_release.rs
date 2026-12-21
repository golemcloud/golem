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

use super::account::{AccountError, AccountService};
use super::component::ComponentService;
use super::release_grant_lifecycle::{
    PublicationDecision, ReleaseLifecycle, ReleaseManagementDecision, publication_decision,
    release_management_decision,
};
use crate::repo::model::tool_release::{
    TOOL_RELEASE_LIFECYCLE_DE_PUBLISHED, TOOL_RELEASE_LIFECYCLE_PUBLISHED,
    TOOL_RELEASE_LIFECYCLE_SUPERSEDED, TOOL_RELEASE_ORIGIN_PROTECTED_SYSTEM, ToolReleaseRecord,
    ToolReleaseWithOwnerRecord,
};
use crate::repo::tool_release::{ToolReleaseRepo, ToolReleaseRepoError};
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::card::owner::AccountOwnerPattern;
use golem_common::model::card::{
    AccountToolReleaseResourcePattern, AccountToolReleaseVerb, ClassPermissionTarget,
    PermissionTarget,
};
use golem_common::model::diff;
use golem_common::model::environment::Environment;
use golem_common::model::tool::{
    TOOL_METADATA_WIT_VERSION, ToolName, ToolRegistration, ToolSource,
};
use golem_common::model::tool_release::{
    SystemToolAvailability, SystemToolReleaseProvision, ToolPublication, ToolPublicationPlanAction,
    ToolPublicationPlanEntry, ToolRelease, ToolReleaseId, ToolReleaseLifecycle, ToolReleaseOrigin,
    ToolReleaseReference, tool_metadata_digest,
};
use golem_common::schema::tool::Tool;
use golem_common::{SafeDisplay, error_forwarding};
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum ToolReleaseError {
    #[error("Tool release {0} not found")]
    ToolReleaseNotFound(ToolReleaseId),
    #[error("Tool release not found")]
    ReferencedToolReleaseNotFound,
    #[error("Parent account {0} not found")]
    ParentAccountNotFound(AccountId),
    #[error("Tool {0} selected for publication is not implemented by this deployment")]
    PublicationToolNotFound(ToolName),
    #[error("Tool {0} was selected for publication more than once")]
    DuplicatePublication(ToolName),
    #[error("Tool {0} is not owned by the publishing environment's account")]
    PublicationOwnerMismatch(ToolName),
    #[error("Tool {0} cannot be published from a host source")]
    PublicationHostSource(ToolName),
    #[error("Tool release coordinate already exists with different immutable metadata")]
    ImmutableReleaseConflict,
    #[error(
        "Tool release coordinate is followed by a grant in a version-checked environment; use a new version"
    )]
    StrictFollowingGrantConflict,
    #[error("A de-published tool release must be restored explicitly before publication")]
    DePublishedReleaseRequiresExplicitRestore,
    #[error("Only a published tool release can be de-published")]
    ToolReleaseNotPublished,
    #[error("Only a de-published tool release can be restored")]
    ToolReleaseNotDePublished,
    #[error("Protected system tool releases cannot be modified")]
    ProtectedToolRelease,
    #[error(transparent)]
    Unauthorized(#[from] AuthorizationError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

impl SafeDisplay for ToolReleaseError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::InternalError(_) => "Internal error".to_string(),
            Self::Unauthorized(inner) => inner.to_safe_string(),
            other => other.to_string(),
        }
    }
}

error_forwarding!(ToolReleaseError, AccountError, ToolReleaseRepoError);

pub struct ToolReleaseService {
    tool_release_repo: Arc<dyn ToolReleaseRepo>,
    account_service: Arc<AccountService>,
    component_service: Arc<ComponentService>,
    builtin_tool_owner_account_id: AccountId,
}

type PublicationAssessment = PublicationDecision<ToolReleaseId>;

impl ToolReleaseService {
    pub fn new(
        tool_release_repo: Arc<dyn ToolReleaseRepo>,
        account_service: Arc<AccountService>,
        component_service: Arc<ComponentService>,
        builtin_tool_owner_account_id: AccountId,
    ) -> Self {
        Self {
            tool_release_repo,
            account_service,
            component_service,
            builtin_tool_owner_account_id,
        }
    }

    pub fn prepare_publications(
        &self,
        environment: &Environment,
        registered_tools: &BTreeMap<ToolName, ToolRegistration>,
        publish_tools: &[ToolName],
        auth: &AuthCtx,
    ) -> Result<Vec<ToolReleaseRecord>, ToolReleaseError> {
        let mut seen = BTreeSet::new();
        let mut records = Vec::with_capacity(publish_tools.len());

        for name in publish_tools {
            Self::validate_publication_selection(environment, name, &mut seen, auth)?;
            let tool = registered_tools
                .get(name)
                .ok_or_else(|| ToolReleaseError::PublicationToolNotFound(name.clone()))?;
            if tool.definition.name() != Some(name.as_str()) {
                return Err(ToolReleaseError::PublicationToolNotFound(name.clone()));
            }
            if tool.owner_account_id != environment.owner_account_id {
                return Err(ToolReleaseError::PublicationOwnerMismatch(name.clone()));
            }
            if !matches!(tool.source, ToolSource::Component { .. }) {
                return Err(ToolReleaseError::PublicationHostSource(name.clone()));
            }
            records.push(ToolReleaseRecord::from_registered_tool(
                tool,
                environment.version_check,
                auth.actor_account_id(),
            )?);
        }

        Ok(records)
    }

    pub async fn plan_publications(
        &self,
        environment: &Environment,
        publications: Vec<ToolPublication>,
        auth: &AuthCtx,
    ) -> Result<Vec<ToolPublicationPlanEntry>, ToolReleaseError> {
        let mut seen = BTreeSet::new();
        let mut entries = Vec::with_capacity(publications.len());
        for publication in publications {
            Self::validate_publication_selection(environment, &publication.name, &mut seen, auth)?;
            if publication.definition.name() != Some(publication.name.as_str()) {
                return Err(ToolReleaseError::PublicationToolNotFound(publication.name));
            }
            let metadata_digest =
                tool_metadata_digest(TOOL_METADATA_WIT_VERSION, &publication.definition)?;
            let assessment = self
                .assess_publication(
                    environment.owner_account_id,
                    &publication.name,
                    &publication.definition,
                    TOOL_METADATA_WIT_VERSION,
                    metadata_digest,
                    environment.version_check,
                )
                .await?;
            let (action, reason) = match assessment {
                PublicationAssessment::NoChange(_) => {
                    (ToolPublicationPlanAction::NoChange, None)
                }
                PublicationAssessment::Publish => (ToolPublicationPlanAction::Publish, None),
                PublicationAssessment::ImmutableConflict => (
                    ToolPublicationPlanAction::Conflict,
                    Some(
                        "this coordinate already has different content; use a new version or disable versionCheck for this environment"
                            .to_string(),
                    ),
                ),
                PublicationAssessment::StrictFollowingGrantConflict => (
                    ToolPublicationPlanAction::Conflict,
                    Some(
                        "this coordinate is followed by a grant in a version-checked environment; use a new version"
                            .to_string(),
                    ),
                ),
                PublicationAssessment::DePublishedConflict => (
                    ToolPublicationPlanAction::Conflict,
                    Some(
                        "this release is de-published; restore it explicitly before deploying"
                            .to_string(),
                    ),
                ),
            };
            entries.push(ToolPublicationPlanEntry {
                action,
                name: publication.name.to_string(),
                version: publication.definition.version,
                reason,
            });
        }
        Ok(entries)
    }

    pub async fn publications_need_change(
        &self,
        candidates: &mut [ToolReleaseRecord],
    ) -> Result<bool, ToolReleaseError> {
        let mut changed = false;
        for candidate in candidates {
            let name =
                ToolName::try_from(candidate.tool_name.clone()).map_err(anyhow::Error::msg)?;
            let assessment = self
                .assess_publication(
                    AccountId(candidate.owner_account_id),
                    &name,
                    candidate.tool_definition.value(),
                    &candidate.metadata_version,
                    candidate.metadata_digest.into(),
                    candidate.immutable,
                )
                .await?;
            match existing_release_or_conflict(assessment)? {
                Some(existing_id) => candidate.tool_release_id = existing_id.0,
                None => changed = true,
            }
        }
        Ok(changed)
    }

    fn validate_publication_selection(
        environment: &Environment,
        name: &ToolName,
        seen: &mut BTreeSet<ToolName>,
        auth: &AuthCtx,
    ) -> Result<(), ToolReleaseError> {
        if !seen.insert(name.clone()) {
            return Err(ToolReleaseError::DuplicatePublication(name.clone()));
        }
        authorize_account_tool_release_permission(
            auth,
            &environment.owner_account_email,
            AccountToolReleaseVerb::Publish,
            name.clone(),
        )?;
        Ok(())
    }

    async fn assess_publication(
        &self,
        owner_account_id: AccountId,
        name: &ToolName,
        definition: &Tool,
        metadata_version: &str,
        metadata_digest: diff::Hash,
        immutable: bool,
    ) -> Result<PublicationAssessment, ToolReleaseError> {
        let Some(existing) = self
            .tool_release_repo
            .get_by_coordinates(owner_account_id.0, name.as_str(), &definition.version)
            .await?
        else {
            return Ok(publication_decision(None, immutable, false));
        };
        let lifecycle = release_lifecycle(existing.release.lifecycle)?;
        let content_matches = existing.release.tool_definition.value() == definition
            && existing.release.metadata_version == metadata_version
            && diff::Hash::from(existing.release.metadata_digest) == metadata_digest;
        let strict_following_grant_exists = lifecycle == ReleaseLifecycle::Published
            && !content_matches
            && !immutable
            && self
                .tool_release_repo
                .strict_following_grant_exists(existing.release.tool_release_id)
                .await?;
        Ok(publication_decision(
            Some((
                ToolReleaseId(existing.release.tool_release_id),
                lifecycle,
                content_matches,
            )),
            immutable,
            strict_following_grant_exists,
        ))
    }

    pub async fn get(
        &self,
        release_id: ToolReleaseId,
        auth: &AuthCtx,
    ) -> Result<ToolRelease, ToolReleaseError> {
        let record = self.get_record(release_id).await?;
        authorize_account_tool_release_permission(
            auth,
            &AccountEmail::new(&record.owner_account_email),
            AccountToolReleaseVerb::View,
            ToolName::try_from(record.release.tool_name.clone()).map_err(anyhow::Error::msg)?,
        )
        .map_err(|_| ToolReleaseError::ToolReleaseNotFound(release_id))?;
        record.release.try_into().map_err(Into::into)
    }

    pub async fn list_in_account(
        &self,
        account_id: AccountId,
        auth: &AuthCtx,
    ) -> Result<Vec<ToolRelease>, ToolReleaseError> {
        let account =
            self.account_service
                .get(account_id, auth)
                .await
                .map_err(|err| match err {
                    AccountError::AccountNotFound(id) => {
                        ToolReleaseError::ParentAccountNotFound(id)
                    }
                    other => other.into(),
                })?;

        let mut releases = Vec::new();
        for record in self.tool_release_repo.list_by_owner(account_id.0).await? {
            let name =
                ToolName::try_from(record.release.tool_name.clone()).map_err(anyhow::Error::msg)?;
            if authorize_account_tool_release_permission(
                auth,
                &account.email,
                AccountToolReleaseVerb::View,
                name,
            )
            .is_ok()
            {
                releases.push(record.release.try_into()?);
            }
        }
        Ok(releases)
    }

    pub async fn de_publish(
        &self,
        release_id: ToolReleaseId,
        auth: &AuthCtx,
    ) -> Result<ToolRelease, ToolReleaseError> {
        let record = self
            .authorize_management(release_id, AccountToolReleaseVerb::DePublish, auth)
            .await?;
        match release_management_decision(
            record.release.origin == TOOL_RELEASE_ORIGIN_PROTECTED_SYSTEM,
            release_lifecycle(record.release.lifecycle)?,
            ReleaseLifecycle::Published,
        ) {
            ReleaseManagementDecision::Protected => {
                return Err(ToolReleaseError::ProtectedToolRelease);
            }
            ReleaseManagementDecision::InvalidLifecycle => {
                return Err(ToolReleaseError::ToolReleaseNotPublished);
            }
            ReleaseManagementDecision::Change => {}
        }
        self.tool_release_repo
            .de_publish(release_id.0, auth.actor_account_id().0)
            .await?
            .ok_or(ToolReleaseError::ToolReleaseNotFound(release_id))?
            .release
            .try_into()
            .map_err(Into::into)
    }

    pub async fn restore(
        &self,
        release_id: ToolReleaseId,
        auth: &AuthCtx,
    ) -> Result<ToolRelease, ToolReleaseError> {
        let record = self
            .authorize_management(release_id, AccountToolReleaseVerb::Restore, auth)
            .await?;
        match release_management_decision(
            record.release.origin == TOOL_RELEASE_ORIGIN_PROTECTED_SYSTEM,
            release_lifecycle(record.release.lifecycle)?,
            ReleaseLifecycle::DePublished,
        ) {
            ReleaseManagementDecision::Protected => {
                return Err(ToolReleaseError::ProtectedToolRelease);
            }
            ReleaseManagementDecision::InvalidLifecycle => {
                return Err(ToolReleaseError::ToolReleaseNotDePublished);
            }
            ReleaseManagementDecision::Change => {}
        }
        self.tool_release_repo
            .restore(release_id.0, auth.actor_account_id().0)
            .await?
            .ok_or(ToolReleaseError::ToolReleaseNotFound(release_id))?
            .release
            .try_into()
            .map_err(Into::into)
    }

    pub(crate) async fn resolve_published_reference(
        &self,
        reference: &ToolReleaseReference,
    ) -> Result<ToolReleaseWithOwnerRecord, ToolReleaseError> {
        let (record, allows_superseded) = match reference {
            ToolReleaseReference::ById(reference) => (
                self.tool_release_repo
                    .get_by_id(reference.release_id.0)
                    .await?,
                true,
            ),
            ToolReleaseReference::ByCoordinates(reference) => {
                let account = self
                    .account_service
                    .get_by_email(reference.account.as_str(), &AuthCtx::System)
                    .await
                    .map_err(|_| ToolReleaseError::ReferencedToolReleaseNotFound)?;
                (
                    self.tool_release_repo
                        .get_by_coordinates(
                            account.id.0,
                            reference.name.as_str(),
                            &reference.version,
                        )
                        .await?,
                    false,
                )
            }
        };
        let record = record.ok_or(ToolReleaseError::ReferencedToolReleaseNotFound)?;

        let release: ToolRelease = record.release.clone().try_into()?;
        if release.lifecycle != ToolReleaseLifecycle::Published
            && !(allows_superseded && release.lifecycle == ToolReleaseLifecycle::Superseded)
        {
            return Err(ToolReleaseError::ReferencedToolReleaseNotFound);
        }
        Ok(record)
    }

    pub(crate) async fn resolve_user_grantable_reference(
        &self,
        reference: &ToolReleaseReference,
    ) -> Result<ToolReleaseWithOwnerRecord, ToolReleaseError> {
        let record = self.resolve_published_reference(reference).await?;
        let release: ToolRelease = record.release.clone().try_into()?;
        if !is_user_grantable(release.origin, release.system_availability) {
            return Err(ToolReleaseError::ReferencedToolReleaseNotFound);
        }
        Ok(record)
    }

    pub(crate) async fn resolve_auto_grantable_system_release(
        &self,
        release_id: ToolReleaseId,
    ) -> Result<ToolReleaseWithOwnerRecord, ToolReleaseError> {
        let record = self.get_record(release_id).await?;
        let release: ToolRelease = record.release.clone().try_into()?;
        if release.lifecycle != ToolReleaseLifecycle::Published
            || release.origin != ToolReleaseOrigin::ProtectedSystem
            || !matches!(
                release.system_availability,
                Some(SystemToolAvailability::AutoGranted | SystemToolAvailability::Ambient)
            )
        {
            return Err(ToolReleaseError::ReferencedToolReleaseNotFound);
        }
        Ok(record)
    }

    pub async fn provision_system_release(
        &self,
        provision: SystemToolReleaseProvision,
    ) -> Result<ToolRelease, ToolReleaseError> {
        if !is_valid_system_release_source(&provision.source, provision.availability) {
            return Err(ToolReleaseError::InternalError(anyhow::anyhow!(
                "system tool release availability does not match its source"
            )));
        }
        if let ToolSource::Component {
            component_id,
            component_revision,
            component_name,
        } = &provision.source
        {
            let component = self
                .component_service
                .get_source_component_revision(
                    *component_id,
                    *component_revision,
                    &AuthCtx::system(),
                )
                .await
                .map_err(|error| {
                    anyhow::anyhow!("invalid system tool component source: {error}")
                })?;
            let deployed = self
                .component_service
                .get_all_deployed_component_versions(*component_id, &AuthCtx::system())
                .await
                .map_err(|error| {
                    anyhow::anyhow!("invalid system tool component source: {error}")
                })?;
            let exported = component.metadata.tools().get(&provision.name);
            if component.account_id != self.builtin_tool_owner_account_id
                || component.component_name != *component_name
                || !deployed
                    .iter()
                    .any(|value| value.revision == *component_revision)
                || exported.map(|value| &value.definition) != Some(&provision.definition)
            {
                return Err(ToolReleaseError::InternalError(anyhow::anyhow!(
                    "system tool component source does not match its owner, deployed revision, name, or exported metadata"
                )));
            }
        }
        let candidate = ToolReleaseRecord::from_system_provision(
            self.builtin_tool_owner_account_id,
            provision,
            AccountId::SYSTEM,
        )?;
        match self.tool_release_repo.create(candidate.clone()).await {
            Ok(record) => record.release.try_into().map_err(Into::into),
            Err(ToolReleaseRepoError::CoordinateAlreadyExists) => {
                let existing = self
                    .tool_release_repo
                    .get_by_coordinates(
                        candidate.owner_account_id,
                        &candidate.tool_name,
                        &candidate.tool_version,
                    )
                    .await?
                    .ok_or(ToolReleaseError::ImmutableReleaseConflict)?;
                if !existing.release.immutable_fields_match(&candidate) {
                    return Err(ToolReleaseError::ImmutableReleaseConflict);
                }
                existing.release.try_into().map_err(Into::into)
            }
            Err(other) => Err(other.into()),
        }
    }

    pub(crate) async fn preflight_system_component_release(
        &self,
        name: &ToolName,
        version: &str,
        definition: &Tool,
        component_name: &golem_common::model::component::ComponentName,
        wasm_hash: diff::Hash,
    ) -> Result<bool, ToolReleaseError> {
        let Some(existing) = self
            .tool_release_repo
            .get_by_coordinates(self.builtin_tool_owner_account_id.0, name.as_str(), version)
            .await?
        else {
            return Ok(false);
        };
        let release: ToolRelease = existing.release.try_into()?;
        let ToolSource::Component {
            component_id,
            component_revision,
            component_name: recorded_name,
        } = release.source
        else {
            return Err(ToolReleaseError::ImmutableReleaseConflict);
        };
        let component = self
            .component_service
            .get_source_component_revision(component_id, component_revision, &AuthCtx::system())
            .await
            .map_err(|_| ToolReleaseError::ImmutableReleaseConflict)?;
        let deployed = self
            .component_service
            .get_all_deployed_component_versions(component_id, &AuthCtx::system())
            .await
            .map_err(|_| ToolReleaseError::ImmutableReleaseConflict)?;
        if release.definition != *definition
            || release.metadata_version != TOOL_METADATA_WIT_VERSION
            || !release.immutable
            || release.lifecycle != ToolReleaseLifecycle::Published
            || release.origin != ToolReleaseOrigin::ProtectedSystem
            || release.system_availability != Some(SystemToolAvailability::Grantable)
            || recorded_name != *component_name
            || component.component_name != *component_name
            || component.account_id != self.builtin_tool_owner_account_id
            || !deployed
                .iter()
                .any(|value| value.revision == component_revision)
            || component
                .metadata
                .tools()
                .get(name)
                .map(|tool| &tool.definition)
                != Some(definition)
        {
            return Err(ToolReleaseError::ImmutableReleaseConflict);
        }
        if component.wasm_hash != wasm_hash {
            tracing::warn!(
                tool_name = %name,
                tool_version = version,
                component_name = %component_name,
                "Built-in tool coordinate remains bound to its original component; bump the tool version to publish changed implementation bytes"
            );
        }
        Ok(true)
    }

    async fn authorize_management(
        &self,
        release_id: ToolReleaseId,
        verb: AccountToolReleaseVerb,
        auth: &AuthCtx,
    ) -> Result<ToolReleaseWithOwnerRecord, ToolReleaseError> {
        let record = self.get_record(release_id).await?;
        let name =
            ToolName::try_from(record.release.tool_name.clone()).map_err(anyhow::Error::msg)?;
        authorize_account_tool_release_permission(
            auth,
            &AccountEmail::new(&record.owner_account_email),
            AccountToolReleaseVerb::View,
            name.clone(),
        )
        .map_err(|_| ToolReleaseError::ToolReleaseNotFound(release_id))?;
        authorize_account_tool_release_permission(
            auth,
            &AccountEmail::new(&record.owner_account_email),
            verb,
            name,
        )?;
        Ok(record)
    }

    async fn get_record(
        &self,
        release_id: ToolReleaseId,
    ) -> Result<ToolReleaseWithOwnerRecord, ToolReleaseError> {
        self.tool_release_repo
            .get_by_id(release_id.0)
            .await?
            .ok_or(ToolReleaseError::ToolReleaseNotFound(release_id))
    }
}

/// What a deploy does with one publication: it uses the existing release (`Some`), it
/// publishes a new release (`None`), or it refuses the deploy with the error of the conflict.
fn existing_release_or_conflict(
    assessment: PublicationAssessment,
) -> Result<Option<ToolReleaseId>, ToolReleaseError> {
    match assessment {
        PublicationAssessment::NoChange(existing_id) => Ok(Some(existing_id)),
        PublicationAssessment::Publish => Ok(None),
        PublicationAssessment::ImmutableConflict => Err(ToolReleaseError::ImmutableReleaseConflict),
        PublicationAssessment::StrictFollowingGrantConflict => {
            Err(ToolReleaseError::StrictFollowingGrantConflict)
        }
        PublicationAssessment::DePublishedConflict => {
            Err(ToolReleaseError::DePublishedReleaseRequiresExplicitRestore)
        }
    }
}

fn release_lifecycle(value: i16) -> Result<ReleaseLifecycle, ToolReleaseError> {
    match value {
        TOOL_RELEASE_LIFECYCLE_PUBLISHED => Ok(ReleaseLifecycle::Published),
        TOOL_RELEASE_LIFECYCLE_SUPERSEDED => Ok(ReleaseLifecycle::Superseded),
        TOOL_RELEASE_LIFECYCLE_DE_PUBLISHED => Ok(ReleaseLifecycle::DePublished),
        value => Err(anyhow::anyhow!("unknown tool release lifecycle {value}").into()),
    }
}

fn is_user_grantable(
    origin: ToolReleaseOrigin,
    availability: Option<SystemToolAvailability>,
) -> bool {
    origin == ToolReleaseOrigin::Ordinary || availability == Some(SystemToolAvailability::Grantable)
}

fn is_valid_system_release_source(
    source: &ToolSource,
    availability: SystemToolAvailability,
) -> bool {
    matches!(
        (availability, source),
        (SystemToolAvailability::Ambient, ToolSource::Host { .. })
            | (SystemToolAvailability::Grantable, _)
            | (SystemToolAvailability::AutoGranted, _)
    )
}

fn authorize_account_tool_release_permission(
    auth: &AuthCtx,
    account_email: &AccountEmail,
    verb: AccountToolReleaseVerb,
    name: ToolName,
) -> Result<(), AuthorizationError> {
    auth.authorize_permission(&PermissionTarget::AccountToolRelease(
        ClassPermissionTarget {
            verb: Some(verb),
            owner: AccountOwnerPattern::Account {
                account: account_email.clone(),
            },
            resource: AccountToolReleaseResourcePattern::Name(name),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        PublicationAssessment, ToolReleaseError, existing_release_or_conflict, is_user_grantable,
        is_valid_system_release_source,
    };
    use golem_common::model::component::{ComponentId, ComponentName, ComponentRevision};
    use golem_common::model::tool::{HostToolId, ToolSource};
    use golem_common::model::tool_release::{
        SystemToolAvailability, ToolReleaseId, ToolReleaseOrigin,
    };
    use test_r::test;

    #[test]
    fn a_deploy_refuses_each_publication_conflict_with_its_own_error() {
        let id = ToolReleaseId::new();
        assert!(matches!(
            existing_release_or_conflict(PublicationAssessment::NoChange(id)),
            Ok(Some(existing)) if existing == id
        ));
        assert!(matches!(
            existing_release_or_conflict(PublicationAssessment::Publish),
            Ok(None)
        ));
        assert!(matches!(
            existing_release_or_conflict(PublicationAssessment::StrictFollowingGrantConflict),
            Err(ToolReleaseError::StrictFollowingGrantConflict)
        ));
        assert!(matches!(
            existing_release_or_conflict(PublicationAssessment::ImmutableConflict),
            Err(ToolReleaseError::ImmutableReleaseConflict)
        ));
        assert!(matches!(
            existing_release_or_conflict(PublicationAssessment::DePublishedConflict),
            Err(ToolReleaseError::DePublishedReleaseRequiresExplicitRestore)
        ));
    }

    #[test]
    fn user_grants_accept_ordinary_and_grantable_system_releases_only() {
        assert!(is_user_grantable(ToolReleaseOrigin::Ordinary, None));
        assert!(is_user_grantable(
            ToolReleaseOrigin::ProtectedSystem,
            Some(SystemToolAvailability::Grantable)
        ));
        assert!(!is_user_grantable(
            ToolReleaseOrigin::ProtectedSystem,
            Some(SystemToolAvailability::AutoGranted)
        ));
        assert!(!is_user_grantable(
            ToolReleaseOrigin::ProtectedSystem,
            Some(SystemToolAvailability::Ambient)
        ));
    }

    #[test]
    fn protected_release_source_matches_availability() {
        let host = ToolSource::Host {
            host_tool_id: HostToolId::try_from("native".to_string()).unwrap(),
            implementation_version: "1".to_string(),
        };
        let component = ToolSource::Component {
            component_id: ComponentId::new(),
            component_revision: ComponentRevision::INITIAL,
            component_name: ComponentName("builtin".to_string()),
        };

        assert!(is_valid_system_release_source(
            &host,
            SystemToolAvailability::Ambient
        ));
        assert!(is_valid_system_release_source(
            &component,
            SystemToolAvailability::Grantable
        ));
        assert!(!is_valid_system_release_source(
            &component,
            SystemToolAvailability::Ambient
        ));
        assert!(is_valid_system_release_source(
            &host,
            SystemToolAvailability::Grantable
        ));
        assert!(is_valid_system_release_source(
            &host,
            SystemToolAvailability::AutoGranted
        ));
        assert!(is_valid_system_release_source(
            &component,
            SystemToolAvailability::AutoGranted
        ));
    }
}

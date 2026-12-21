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

use super::ApiResult;
use crate::api::error::ApiError;
use crate::services::account_resource_override::AccountResourceOverrideService;
use crate::services::account_usage::AccountUsageService;
use crate::services::auth::AuthService;
use golem_common::base_model::api;
use golem_common::model::account::AccountId;
use golem_common::model::account_usage::{
    AccountResourcePolicy, AccountUsage, AdminResourceGrantChange, AdminResourceGrantChangeValue,
    AdminResourceGrantDimension, AdminResourceGrantEventType, AdminResourceGrantReason,
    DEFAULT_ACCOUNT_USAGE_HISTORY_PERIODS, MemoryLimit, MonthlyUsageModeTransition,
    SetAdminResourceGrant, SetMemoryLimit, SetMonthlyUsageMode, SetStorageLimit, StorageLimit,
};
use golem_common::model::poem::datetime::OpenApiTimestamp;
use golem_service_base::api_tags::ApiTags;
use golem_service_base::model::auth::GolemSecurityScheme;
use golem_service_support::recorded_http_api_request;
use jiff::Timestamp;
use poem_openapi::param::{Path, Query};
use poem_openapi::payload::Json;
use poem_openapi::*;
use std::sync::Arc;
use tracing::Instrument;

pub struct AccountUsageApi {
    account_usage_service: Arc<AccountUsageService>,
    account_resource_override_service: Arc<AccountResourceOverrideService>,
    auth_service: Arc<AuthService>,
}

// Poem attaches response examples to schemas, so DELETE needs its own response schema to show the
// cleared transition rather than the granted transition used by PUT.
#[derive(Object)]
#[oai(example, rename_all = "camelCase", skip_serializing_if_is_none)]
struct ClearedAdminResourceGrantChange {
    account_id: AccountId,
    dimension: AdminResourceGrantDimension,
    event_type: AdminResourceGrantEventType,
    reason: AdminResourceGrantReason,
    actor_account_id: AccountId,
    changed_at: OpenApiTimestamp,
    old_value: u64,
    new_value: AdminResourceGrantChangeValue,
    expires_at: Option<OpenApiTimestamp>,
}

impl poem_openapi::types::Example for ClearedAdminResourceGrantChange {
    fn example() -> Self {
        Self {
            account_id: AccountId(uuid::Uuid::from_u128(1)),
            dimension: AdminResourceGrantDimension::MonthlyComputeGcu,
            event_type: AdminResourceGrantEventType::OverrideCleared,
            reason: AdminResourceGrantReason::Support,
            actor_account_id: AccountId(uuid::Uuid::from_u128(2)),
            changed_at: OpenApiTimestamp(
                Timestamp::new(1_700_000_000, 0).expect("example timestamp is valid"),
            ),
            old_value: 10,
            new_value: AdminResourceGrantChangeValue::from_raw(
                AdminResourceGrantDimension::MonthlyComputeGcu,
                5,
            ),
            expires_at: None,
        }
    }
}

impl From<AdminResourceGrantChange> for ClearedAdminResourceGrantChange {
    fn from(value: AdminResourceGrantChange) -> Self {
        Self {
            account_id: value.account_id,
            dimension: value.dimension,
            event_type: value.event_type,
            reason: value.reason,
            actor_account_id: value.actor_account_id,
            changed_at: OpenApiTimestamp(value.changed_at),
            old_value: value.old_value,
            new_value: value.new_value,
            expires_at: value.expires_at.map(OpenApiTimestamp),
        }
    }
}

#[OpenApi(
    prefix_path = "/v1/accounts",
    tag = ApiTags::RegistryService,
    tag = ApiTags::Account
)]
impl AccountUsageApi {
    pub fn new(
        account_usage_service: Arc<AccountUsageService>,
        account_resource_override_service: Arc<AccountResourceOverrideService>,
        auth_service: Arc<AuthService>,
    ) -> Self {
        Self {
            account_usage_service,
            account_resource_override_service,
            auth_service,
        }
    }

    /// Get account usage for a UTC calendar month.
    ///
    /// Compute is reported in GCU, memory in allocated linear-memory GB-seconds, and durable and
    /// ephemeral storage in GB-month using byte-seconds / (1024^3 * 730 * 3600). `asOf` is when
    /// the registry last received a usage snapshot for the period, or the response time if no
    /// snapshot exists. Metering status distinguishes enabled meters that measured zero from
    /// disabled meters. `unknown` means no usage producer has reported metering state for the
    /// period. Durable and ephemeral storage both use storage metering.
    #[oai(
        path = "/:account_id/usage",
        method = "get",
        operation_id = "get_account_usage"
    )]
    async fn get_usage(
        &self,
        account_id: Path<AccountId>,
        /// Billing period in YYYY-MM format. Defaults to the current UTC calendar month.
        period: Query<Option<String>>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<AccountUsage>> {
        let record =
            recorded_http_api_request!("get_account_usage", account_id = account_id.0.to_string());
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let response = match period.0 {
            Some(period) => {
                let period = period.parse().map_err(|message: String| {
                    ApiError::bad_request(api::error_code::INVALID_USAGE_PERIOD, message)
                })?;
                self.account_usage_service
                    .get_usage_for_period(account_id.0, period, &auth)
                    .instrument(record.span.clone())
                    .await?
            }
            None => {
                self.account_usage_service
                    .get_usage(account_id.0, &auth)
                    .instrument(record.span.clone())
                    .await?
            }
        };

        record.result(Ok(Json(response)))
    }

    /// Get sparse account usage for closed UTC calendar months, newest first.
    ///
    /// Each item uses the same metrics and metering-status contract as current usage. The response
    /// does not include plan or limit metadata because historical limits are not snapshotted.
    #[oai(
        path = "/:account_id/usage/history",
        method = "get",
        operation_id = "get_account_usage_history"
    )]
    async fn get_usage_history(
        &self,
        account_id: Path<AccountId>,
        last: Query<Option<usize>>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Vec<AccountUsage>>> {
        let record = recorded_http_api_request!(
            "get_account_usage_history",
            account_id = account_id.0.to_string()
        );
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let response = self
            .account_usage_service
            .get_usage_history(
                account_id.0,
                last.0.unwrap_or(DEFAULT_ACCOUNT_USAGE_HISTORY_PERIODS),
                &auth,
            )
            .instrument(record.span.clone())
            .await?;
        record.result(Ok(Json(response)))
    }

    /// Get the current account resource policy.
    ///
    /// The policy combines Plan Row monthly amounts with current UTC-period usage and both
    /// per-agent safety limits. Enabled monthly dimensions report measured usage and remaining
    /// capacity. Disabled dimensions omit the monthly amount, usage, remaining capacity, and
    /// behavior. `unknown` means no producer has reported metering state; it does not mean disabled
    /// or measured zero. Compute uses GCU, allocated linear memory uses GB-seconds, storage uses
    /// GB-month, and per-agent limits use bytes. Monthly behavior is `hardLimit` or
    /// `includedAllowance`, according to the account's current usage mode.
    #[oai(
        path = "/:account_id/limits",
        method = "get",
        operation_id = "get_account_limits"
    )]
    async fn get_limits(
        &self,
        account_id: Path<AccountId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<AccountResourcePolicy>> {
        let record =
            recorded_http_api_request!("get_account_limits", account_id = account_id.0.to_string());
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let policy = self
            .account_usage_service
            .get_resource_policy(account_id.0, &auth)
            .instrument(record.span.clone())
            .await?;
        record.result(Ok(Json(policy)))
    }

    /// Explicitly enter or leave paid-overage mode.
    ///
    /// Only the account owner can enable overage, and the current Plan Row must permit it.
    /// Administrators impersonating the account may force `hardLimit`, but cannot enable overage.
    /// Each successful transition records immutable consent history. Requests that repeat the
    /// current mode are rejected and do not add history.
    #[oai(
        path = "/:account_id/monthly-usage-mode",
        method = "put",
        operation_id = "set_account_monthly_usage_mode"
    )]
    async fn set_monthly_usage_mode(
        &self,
        account_id: Path<AccountId>,
        request: Json<SetMonthlyUsageMode>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<MonthlyUsageModeTransition>> {
        let record = recorded_http_api_request!(
            "set_account_monthly_usage_mode",
            account_id = account_id.0.to_string()
        );
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let response = self
            .account_usage_service
            .set_monthly_usage_mode(account_id.0, request.0.mode, &auth)
            .instrument(record.span.clone())
            .await
            .map(Json)
            .map_err(ApiError::from);
        record.result(response)
    }

    /// Set a storage-per-agent override for the authenticated account owner.
    #[oai(
        path = "/:account_id/resource-overrides/max-storage-per-agent",
        method = "put",
        operation_id = "set_account_storage_override"
    )]
    async fn set_storage_override(
        &self,
        account_id: Path<AccountId>,
        request: Json<SetStorageLimit>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<StorageLimit>> {
        let record = recorded_http_api_request!(
            "set_account_storage_override",
            account_id = account_id.0.to_string()
        );
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let response = self
            .account_resource_override_service
            .set_max_disk_space_per_worker(account_id.0, request.0.value, &auth)
            .instrument(record.span.clone())
            .await
            .map(Json)
            .map_err(ApiError::from);

        record.result(response)
    }

    /// Clear a storage-per-agent override for an account.
    #[oai(
        path = "/:account_id/resource-overrides/max-storage-per-agent",
        method = "delete",
        operation_id = "clear_account_storage_override"
    )]
    async fn clear_storage_override(
        &self,
        account_id: Path<AccountId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<StorageLimit>> {
        let record = recorded_http_api_request!(
            "clear_account_storage_override",
            account_id = account_id.0.to_string()
        );
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let response = self
            .account_resource_override_service
            .clear_max_disk_space_per_worker(account_id.0, &auth)
            .instrument(record.span.clone())
            .await
            .map(Json)
            .map_err(ApiError::from);

        record.result(response)
    }

    /// Set the maximum linear memory per agent for the authenticated account owner.
    #[oai(
        path = "/:account_id/resource-overrides/max-memory-per-agent",
        method = "put",
        operation_id = "set_account_max_memory_override"
    )]
    async fn set_max_memory_override(
        &self,
        account_id: Path<AccountId>,
        request: Json<SetMemoryLimit>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<MemoryLimit>> {
        let record = recorded_http_api_request!(
            "set_account_max_memory_override",
            account_id = account_id.0.to_string()
        );
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let response = self
            .account_resource_override_service
            .set_max_memory_per_worker(account_id.0, request.0.value, &auth)
            .instrument(record.span.clone())
            .await
            .map(Json)
            .map_err(ApiError::from);
        record.result(response)
    }

    /// Clear the maximum linear memory per-agent override.
    #[oai(
        path = "/:account_id/resource-overrides/max-memory-per-agent",
        method = "delete",
        operation_id = "clear_account_max_memory_override"
    )]
    async fn clear_max_memory_override(
        &self,
        account_id: Path<AccountId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<MemoryLimit>> {
        let record = recorded_http_api_request!(
            "clear_account_max_memory_override",
            account_id = account_id.0.to_string()
        );
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let response = self
            .account_resource_override_service
            .clear_max_memory_per_worker(account_id.0, &auth)
            .instrument(record.span.clone())
            .await
            .map(Json)
            .map_err(ApiError::from);
        record.result(response)
    }

    /// Grant an account additional resources.
    ///
    /// This operation requires an administrator token. Promotional grants require a future
    /// expiry. Grants do not change the account's paid-overage consent.
    #[oai(
        path = "/:account_id/resource-grants/:dimension",
        method = "put",
        operation_id = "set_account_admin_resource_grant"
    )]
    async fn set_admin_resource_grant(
        &self,
        account_id: Path<AccountId>,
        dimension: Path<AdminResourceGrantDimension>,
        request: Json<SetAdminResourceGrant>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<AdminResourceGrantChange>> {
        let record = recorded_http_api_request!(
            "set_account_admin_resource_grant",
            account_id = account_id.0.to_string(),
            dimension = dimension.0.to_string()
        );
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let response = self
            .account_resource_override_service
            .set_admin_grant(account_id.0, dimension.0, request.0, &auth)
            .instrument(record.span.clone())
            .await
            .map(Json)
            .map_err(ApiError::from);
        record.result(response)
    }

    /// Clear an active admin resource grant.
    #[oai(
        path = "/:account_id/resource-grants/:dimension",
        method = "delete",
        operation_id = "clear_account_admin_resource_grant"
    )]
    async fn clear_admin_resource_grant(
        &self,
        account_id: Path<AccountId>,
        dimension: Path<AdminResourceGrantDimension>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<ClearedAdminResourceGrantChange>> {
        let record = recorded_http_api_request!(
            "clear_account_admin_resource_grant",
            account_id = account_id.0.to_string(),
            dimension = dimension.0.to_string()
        );
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let response = self
            .account_resource_override_service
            .clear_admin_grant(account_id.0, dimension.0, &auth)
            .instrument(record.span.clone())
            .await
            .map(ClearedAdminResourceGrantChange::from)
            .map(Json)
            .map_err(ApiError::from);
        record.result(response)
    }
}

#[cfg(test)]
mod tests {
    use super::ClearedAdminResourceGrantChange;
    use golem_common::model::account_usage::{
        AdminResourceGrantChange, AdminResourceGrantEventType,
    };
    use poem_openapi::types::Example;
    use test_r::test;

    #[test]
    fn admin_resource_grant_response_examples_match_the_operation() {
        assert_eq!(
            AdminResourceGrantChange::example().event_type,
            AdminResourceGrantEventType::OverrideGranted
        );
        assert_eq!(
            ClearedAdminResourceGrantChange::example().event_type,
            AdminResourceGrantEventType::OverrideCleared
        );
    }
}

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
use crate::services::account::AccountService;
use crate::services::auth::AuthService;
use crate::services::token::TokenService;
use golem_common::model::Page;
use golem_common::model::account::{
    Account, AccountCreation, AccountDeletionHold, AccountDeletionHoldCreation, AccountEmail,
    AccountId, AccountRevision, AccountSetPlan, AccountUpdate,
};
use golem_common::model::auth::{Token, TokenCreation, TokenWithSecret};
use golem_common::model::plan::Plan;
use golem_schema::Empty;
use golem_service_base::api_tags::ApiTags;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::GolemSecurityScheme;
use golem_service_support::recorded_http_api_request;
use poem_openapi::param::{Path, Query};
use poem_openapi::payload::Json;
use poem_openapi::*;
use std::sync::Arc;
use tracing::Instrument;

pub struct AccountsApi {
    account_service: Arc<AccountService>,
    token_service: Arc<TokenService>,
    auth_service: Arc<AuthService>,
}

#[OpenApi(
    prefix_path = "/v1/accounts",
    tag = ApiTags::RegistryService,
    tag = ApiTags::Account
)]
impl AccountsApi {
    pub fn new(
        account_service: Arc<AccountService>,
        token_service: Arc<TokenService>,
        auth_service: Arc<AuthService>,
    ) -> Self {
        Self {
            account_service,
            token_service,
            auth_service,
        }
    }

    /// Create a new account. The response is the created account data.
    #[oai(path = "/", method = "post", operation_id = "create_account")]
    async fn create_account(
        &self,
        data: Json<AccountCreation>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Account>> {
        let record = recorded_http_api_request!("create_account", account_name = data.name.clone());

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .create_account_internal(data.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn create_account_internal(
        &self,
        data: AccountCreation,
        auth: AuthCtx,
    ) -> ApiResult<Json<Account>> {
        let result = self.account_service.create(data, &auth).await?;
        Ok(Json(result))
    }

    /// Retrieve an account for a given Account ID
    #[oai(path = "/:account_id", method = "get", operation_id = "get_account")]
    async fn get_account(
        &self,
        account_id: Path<AccountId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Account>> {
        let record =
            recorded_http_api_request!("get_account", account_id = account_id.0.to_string());

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .get_account_internal(account_id.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn get_account_internal(
        &self,
        account_id: AccountId,
        auth: AuthCtx,
    ) -> ApiResult<Json<Account>> {
        let result = self.account_service.view(account_id, &auth).await?;
        Ok(Json(result))
    }

    /// Retrieve an account by email address.
    #[oai(
        path = "/by-email/:account_email",
        method = "get",
        operation_id = "get_account_by_email"
    )]
    async fn get_account_by_email(
        &self,
        account_email: Path<AccountEmail>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Account>> {
        let record = recorded_http_api_request!(
            "get_account_by_email",
            account_email = account_email.0.to_string()
        );
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let response = self
            .get_account_by_email_internal(account_email.0, auth)
            .instrument(record.span.clone())
            .await;
        record.result(response)
    }

    async fn get_account_by_email_internal(
        &self,
        account_email: AccountEmail,
        auth: AuthCtx,
    ) -> ApiResult<Json<Account>> {
        Ok(Json(
            self.account_service
                .get_by_email(account_email.as_str(), &auth)
                .await?,
        ))
    }

    /// Get an account's plan
    #[oai(
        path = "/:account_id/plan",
        method = "get",
        operation_id = "get_account_plan"
    )]
    async fn get_account_plan(
        &self,
        account_id: Path<AccountId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Plan>> {
        let record =
            recorded_http_api_request!("get_account_plan", account_id = account_id.0.to_string());

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .get_account_plan_internal(account_id.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn get_account_plan_internal(
        &self,
        account_id: AccountId,
        auth: AuthCtx,
    ) -> ApiResult<Json<Plan>> {
        let plan = self.account_service.get_plan(account_id, &auth).await?;

        Ok(Json(plan))
    }

    /// Update account
    ///
    /// Allows the user to change mutable account details such as name.
    ///
    /// The account email is immutable after account creation.
    ///
    /// Changing the planId is not allowed and the request will be rejected.
    /// The response is the updated account data.
    #[oai(
        path = "/:account_id",
        method = "patch",
        operation_id = "update_account"
    )]
    async fn update_account(
        &self,
        account_id: Path<AccountId>,
        data: Json<AccountUpdate>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Account>> {
        let record =
            recorded_http_api_request!("update_account", account_id = account_id.0.to_string());

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .update_account_internal(account_id.0, data.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn update_account_internal(
        &self,
        account_id: AccountId,
        data: AccountUpdate,
        auth: AuthCtx,
    ) -> ApiResult<Json<Account>> {
        let result = self.account_service.update(account_id, data, &auth).await?;
        Ok(Json(result))
    }

    /// Set the plan of an account
    #[oai(
        path = "/:account_id/plan",
        method = "put",
        operation_id = "set_account_plan"
    )]
    async fn set_account_plan(
        &self,
        account_id: Path<AccountId>,
        payload: Json<AccountSetPlan>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Account>> {
        let record =
            recorded_http_api_request!("set_account_plan", account_id = account_id.0.to_string());

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .set_account_plan_internal(account_id.0, payload.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn set_account_plan_internal(
        &self,
        account_id: AccountId,
        payload: AccountSetPlan,
        auth: AuthCtx,
    ) -> ApiResult<Json<Account>> {
        let result = self
            .account_service
            .set_plan(account_id, payload, &auth)
            .await?;
        Ok(Json(result))
    }

    /// List all tokens of an account.
    /// The format of each element is the same as the data object in the oauth2 endpoint's response.
    #[oai(
        path = "/:account_id/tokens",
        method = "get",
        operation_id = "list_account_tokens",
        tag = ApiTags::Token
    )]
    async fn list_account_tokens(
        &self,
        account_id: Path<AccountId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Page<Token>>> {
        let record = recorded_http_api_request!(
            "list_account_tokens",
            account_id = account_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .list_account_tokens_internal(account_id.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn list_account_tokens_internal(
        &self,
        account_id: AccountId,
        auth: AuthCtx,
    ) -> ApiResult<Json<Page<Token>>> {
        let tokens = self
            .token_service
            .list_in_account(account_id, &auth)
            .await?;
        Ok(Json(Page {
            values: tokens.into_iter().map(|t| t.without_secret()).collect(),
        }))
    }

    #[oai(
        path = "/:account_id/tokens",
        method = "post",
        operation_id = "create_token",
        tag = ApiTags::Token
    )]

    /// Create new token
    ///
    /// Creates a new token with a given expiration date.
    /// The response not only contains the token data but also the secret which can be passed as a bearer token to the Authorization header to the Golem Cloud REST API.
    ///
    // Note that this is the only time this secret is returned!
    async fn create_token(
        &self,
        account_id: Path<AccountId>,
        request: Json<TokenCreation>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<TokenWithSecret>> {
        let record =
            recorded_http_api_request!("create_token", account_id = account_id.0.to_string());

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .create_token_internal(account_id.0, request.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn create_token_internal(
        &self,
        account_id: AccountId,
        request: TokenCreation,
        auth: AuthCtx,
    ) -> ApiResult<Json<TokenWithSecret>> {
        let result = self
            .token_service
            .create(account_id, request.expires_at, &auth)
            .await?;

        Ok(Json(result))
    }

    /// Delete an account.
    ///
    /// The delete fails with 409 while the account has a deletion hold. The error lists the
    /// reasons of the holds.
    #[oai(
        path = "/:account_id",
        method = "delete",
        operation_id = "delete_account"
    )]
    async fn delete_account(
        &self,
        account_id: Path<AccountId>,
        current_revision: Query<AccountRevision>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Empty>> {
        let record =
            recorded_http_api_request!("delete_account", account_id = account_id.0.to_string());

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .delete_account_internal(account_id.0, current_revision.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn delete_account_internal(
        &self,
        account_id: AccountId,
        current_revision: AccountRevision,
        auth: AuthCtx,
    ) -> ApiResult<Json<Empty>> {
        self.account_service
            .delete(account_id, current_revision, &auth)
            .await?;
        Ok(Json(Empty {}))
    }

    /// List the deletion holds of an account.
    ///
    /// While an account has a deletion hold, the account cannot be deleted.
    #[oai(
        path = "/:account_id/deletion-holds",
        method = "get",
        operation_id = "list_account_deletion_holds"
    )]
    async fn list_account_deletion_holds(
        &self,
        account_id: Path<AccountId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Page<AccountDeletionHold>>> {
        let record = recorded_http_api_request!(
            "list_account_deletion_holds",
            account_id = account_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .list_account_deletion_holds_internal(account_id.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn list_account_deletion_holds_internal(
        &self,
        account_id: AccountId,
        auth: AuthCtx,
    ) -> ApiResult<Json<Page<AccountDeletionHold>>> {
        let values = self
            .account_service
            .list_deletion_holds(account_id, &auth)
            .await?;
        Ok(Json(Page { values }))
    }

    /// Place a deletion hold on an account.
    ///
    /// The holder is the account of the caller. An administrator with the
    /// `override-deletion-hold` permission can also place a hold for another holder. When the
    /// holder has a hold on the account already, the reason replaces the reason of that hold.
    #[oai(
        path = "/:account_id/deletion-holds/:holder_account_id",
        method = "put",
        operation_id = "place_account_deletion_hold"
    )]
    async fn place_account_deletion_hold(
        &self,
        account_id: Path<AccountId>,
        holder_account_id: Path<AccountId>,
        payload: Json<AccountDeletionHoldCreation>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<AccountDeletionHold>> {
        let record = recorded_http_api_request!(
            "place_account_deletion_hold",
            account_id = account_id.0.to_string(),
            holder_account_id = holder_account_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .place_account_deletion_hold_internal(
                account_id.0,
                holder_account_id.0,
                payload.0,
                auth,
            )
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn place_account_deletion_hold_internal(
        &self,
        account_id: AccountId,
        holder_account_id: AccountId,
        payload: AccountDeletionHoldCreation,
        auth: AuthCtx,
    ) -> ApiResult<Json<AccountDeletionHold>> {
        let result = self
            .account_service
            .place_deletion_hold(account_id, holder_account_id, payload, &auth)
            .await?;
        Ok(Json(result))
    }

    /// Remove a deletion hold from an account.
    ///
    /// The holder removes its own hold. An administrator with the `override-deletion-hold`
    /// permission can remove the hold of any holder. Removing a hold that does not exist succeeds.
    #[oai(
        path = "/:account_id/deletion-holds/:holder_account_id",
        method = "delete",
        operation_id = "remove_account_deletion_hold"
    )]
    async fn remove_account_deletion_hold(
        &self,
        account_id: Path<AccountId>,
        holder_account_id: Path<AccountId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Empty>> {
        let record = recorded_http_api_request!(
            "remove_account_deletion_hold",
            account_id = account_id.0.to_string(),
            holder_account_id = holder_account_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .remove_account_deletion_hold_internal(account_id.0, holder_account_id.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn remove_account_deletion_hold_internal(
        &self,
        account_id: AccountId,
        holder_account_id: AccountId,
        auth: AuthCtx,
    ) -> ApiResult<Json<Empty>> {
        self.account_service
            .remove_deletion_hold(account_id, holder_account_id, &auth)
            .await?;
        Ok(Json(Empty {}))
    }
}

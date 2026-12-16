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

use golem_client::api::RegistryServiceClient;
use golem_common::model::api::error_code;
use golem_common::model::auth::AccountRole;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::TestDslExtended;
use integration_tests::api_error::assert_api_error;
use test_r::{inherit_test_dep, test};

inherit_test_dep!(EnvBasedTestDependencies);

#[test]
#[tracing::instrument]
async fn normal_user_cannot_see_reports(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let client = user.registry_service_client().await;

    {
        let result = client.get_account_summaries_report().await;
        assert_api_error(&result, 403, error_code::AUTH_FORBIDDEN);
    }

    {
        let result = client.get_account_count_report().await;
        assert_api_error(&result, 403, error_code::AUTH_FORBIDDEN);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn marketing_admin_can_see_reports(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user_with_roles(&[AccountRole::MarketingAdmin]).await?;
    let client = user.registry_service_client().await;

    {
        let result = client.get_account_summaries_report().await?;
        assert!(!result.values.is_empty())
    }

    {
        let result = client.get_account_count_report().await?;
        assert!(result.total_accounts >= 1);
        assert!(result.total_active_accounts >= 1);
    }

    Ok(())
}

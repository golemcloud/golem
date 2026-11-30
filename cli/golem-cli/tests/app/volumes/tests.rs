// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//     http://license.golem.cloud/LICENSE
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::{TestContext, exercise_catalog};
use crate::Tracing;
use std::time::Duration;
use test_r::{inherit_test_dep, test};

inherit_test_dep!(Tracing);

#[test]
async fn volume_catalog_cli_round_trip(_tracing: &Tracing) -> anyhow::Result<()> {
    let mut ctx = TestContext::new();
    ctx.start_server().await;
    tokio::time::timeout(Duration::from_secs(120), exercise_catalog(ctx)).await?
}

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

mod description;
mod generator;
mod list_view;
mod metadata;
mod plan;
mod repo;
mod snippet;
#[allow(clippy::module_inception)]
mod template;

pub use description::TemplateDescription;
pub use generator::InMemoryFs;
pub(super) use generator::on_demand_common_marker;
pub use list_view::TemplateListView;
pub use metadata::AppTemplateMetadata;
pub use plan::{
    MovedPathKind, MultiComponentLayoutUpgradePlan, MultiComponentLayoutUpgradePlanStep,
    SafeTemplatePlan, SafeTemplatePlanStep, TemplatePlan, TemplatePlanBuilder, TemplatePlanStep,
    TextEdit, UnsafeTemplatePlan, UnsafeTemplatePlanStep,
};
pub use repo::AppTemplateRepo;
pub use repo::TEMPLATES_DIR;
pub use template::{
    AppTemplate, AppTemplateAgent, AppTemplateCommon, AppTemplateCommonOnDemand,
    AppTemplateComponent, AppTemplateName, AppTemplatesForLanguage,
};

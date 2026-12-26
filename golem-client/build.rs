use std::env::var_os;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use golem_openapi_client_generator::parse_openapi_specs;

fn main() {
    let out_dir = var_os("OUT_DIR").unwrap();

    let root_yaml_path = PathBuf::from("../openapi/golem-service.yaml");
    let local_yaml_path = PathBuf::from("openapi/golem-service.yaml");

    println!("Starting code generation for Golem OpenAPI client.");

    println!("Output directory: {out_dir:?}");
    println!("Workspace OpenAPI file: {root_yaml_path:?}");

    // Only the file this build actually reads from is tracked. The local copy is written by this
    // script, so tracking it while it is (re)created would make the script stale on the very next
    // cargo invocation and recompile golem-client and all of its dependents.
    if root_yaml_path.exists() {
        println!("cargo::rerun-if-changed={}", root_yaml_path.display());
        // Copying the file to the crate so it gets packaged
        std::fs::create_dir_all(local_yaml_path.parent().unwrap()).unwrap();
        copy_if_different(root_yaml_path.clone(), local_yaml_path.clone()).unwrap();
    } else {
        println!("cargo::rerun-if-changed={}", local_yaml_path.display());
    };
    generate(local_yaml_path.clone(), out_dir)
}

fn generate(yaml_path: PathBuf, out_dir: OsString) {
    golem_openapi_client_generator::generate(
        parse_openapi_specs(&[yaml_path]).expect("Failed to parse OpenAPI spec."),
        Path::new(&out_dir),
        "golem-client",
        "0.0.0",
        false,
        true,
        &[
            // account
            ("Account", "golem_common::model::account::Account"),
            (
                "AccountCreation",
                "golem_common::model::account::AccountCreation",
            ),
            (
                "AccountDeletionHold",
                "golem_common::model::account::AccountDeletionHold",
            ),
            (
                "AccountDeletionHoldCreation",
                "golem_common::model::account::AccountDeletionHoldCreation",
            ),
            (
                "AccountSetPlan",
                "golem_common::model::account::AccountSetPlan",
            ),
            (
                "AccountUpdate",
                "golem_common::model::account::AccountUpdate",
            ),
            // account usage
            (
                "AccountUsage",
                "golem_common::model::account_usage::AccountUsage",
            ),
            (
                "AccountUsageMetrics",
                "golem_common::model::account_usage::AccountUsageMetrics",
            ),
            (
                "AccountUsageMetering",
                "golem_common::model::account_usage::AccountUsageMetering",
            ),
            (
                "AccountResourcePolicy",
                "golem_common::model::account_usage::AccountResourcePolicy",
            ),
            (
                "AdminResourceGrant",
                "golem_common::model::account_usage::AdminResourceGrant",
            ),
            (
                "AdminResourceGrantChange",
                "golem_common::model::account_usage::AdminResourceGrantChange",
            ),
            (
                "AdminResourceGrantChangeValue",
                "golem_common::model::account_usage::AdminResourceGrantChangeValue",
            ),
            (
                "ClearedAdminResourceGrantChange",
                "golem_common::model::account_usage::AdminResourceGrantChange",
            ),
            (
                "AdminResourceGrantDimension",
                "golem_common::model::account_usage::AdminResourceGrantDimension",
            ),
            (
                "AdminResourceGrantEventType",
                "golem_common::model::account_usage::AdminResourceGrantEventType",
            ),
            (
                "AdminResourceGrantReason",
                "golem_common::model::account_usage::AdminResourceGrantReason",
            ),
            (
                "SetAdminResourceGrant",
                "golem_common::model::account_usage::SetAdminResourceGrant",
            ),
            (
                "MonthlyResourceLimits",
                "golem_common::model::account_usage::MonthlyResourceLimits",
            ),
            (
                "MonthlyComputeLimit",
                "golem_common::model::account_usage::MonthlyComputeLimit",
            ),
            (
                "MonthlyMemoryLimit",
                "golem_common::model::account_usage::MonthlyMemoryLimit",
            ),
            (
                "MonthlyStorageLimit",
                "golem_common::model::account_usage::MonthlyStorageLimit",
            ),
            (
                "MonthlyLimitBehavior",
                "golem_common::model::account_usage::MonthlyLimitBehavior",
            ),
            (
                "MonthlyUsageMode",
                "golem_common::model::account_usage::MonthlyUsageMode",
            ),
            (
                "MonthlyUsageModeTransitionSource",
                "golem_common::model::account_usage::MonthlyUsageModeTransitionSource",
            ),
            (
                "MonthlyUsageModeTransition",
                "golem_common::model::account_usage::MonthlyUsageModeTransition",
            ),
            (
                "SetMonthlyUsageMode",
                "golem_common::model::account_usage::SetMonthlyUsageMode",
            ),
            (
                "MonthlyComputeUnit",
                "golem_common::model::account_usage::MonthlyComputeUnit",
            ),
            (
                "MonthlyMemoryUnit",
                "golem_common::model::account_usage::MonthlyMemoryUnit",
            ),
            (
                "MonthlyStorageUnit",
                "golem_common::model::account_usage::MonthlyStorageUnit",
            ),
            (
                "MeteringStatus",
                "golem_common::model::account_usage::MeteringStatus",
            ),
            (
                "StorageLimit",
                "golem_common::model::account_usage::StorageLimit",
            ),
            (
                "SetStorageLimit",
                "golem_common::model::account_usage::SetStorageLimit",
            ),
            (
                "AccountUsagePeriod",
                "golem_common::model::account_usage::AccountUsagePeriod",
            ),
            (
                "MemoryLimit",
                "golem_common::model::account_usage::MemoryLimit",
            ),
            (
                "ResourceLimitValue",
                "golem_common::model::account_usage::ResourceLimitValue",
            ),
            (
                "StorageResourceLimitValue",
                "golem_common::model::account_usage::StorageResourceLimitValue",
            ),
            (
                "SetMemoryLimit",
                "golem_common::model::account_usage::SetMemoryLimit",
            ),
            // agent
            (
                "JsonComponentModelValue",
                "golem_common::model::agent::JsonComponentModelValue",
            ),
            (
                "DeployedRegisteredAgentType",
                "golem_common::model::agent::DeployedRegisteredAgentType",
            ),
            (
                "RegisteredAgentTypeImplementer",
                "golem_common::model::agent::RegisteredAgentTypeImplementer",
            ),
            (
                "UntypedJsonDataValue",
                "golem_common::model::agent::UntypedJsonDataValue",
            ),
            (
                "UntypedDataValue",
                "golem_common::model::agent::UntypedDataValue",
            ),
            // application
            (
                "Application",
                "golem_common::model::application::Application",
            ),
            (
                "ApplicationCreation",
                "golem_common::model::application::ApplicationCreation",
            ),
            (
                "ApplicationUpdate",
                "golem_common::model::application::ApplicationUpdate",
            ),
            // agent secret
            (
                "AgentSecretDto",
                "golem_common::model::external_agent_secret::AgentSecretDto",
            ),
            (
                "AgentSecretCreation",
                "golem_common::model::external_agent_secret::AgentSecretCreation",
            ),
            (
                "AgentSecretUpdate",
                "golem_common::model::external_agent_secret::AgentSecretUpdate",
            ),
            (
                "AgentSecretOAuthDto",
                "golem_common::model::agent_secret::AgentSecretOAuthDto",
            ),
            (
                "OAuthDefinition",
                "golem_common::model::agent_secret::OAuthDefinition",
            ),
            (
                "OAuthSecretStatus",
                "golem_common::model::agent_secret::OAuthSecretStatus",
            ),
            (
                "SecretSelector",
                "golem_common::model::agent_secret::SecretSelector",
            ),
            (
                "ExternalSchemaValue",
                "golem_common::schema::ExternalSchemaValue",
            ),
            (
                "ExternalTypedSchemaValue",
                "golem_common::schema::ExternalTypedSchemaValue",
            ),
            // retry policy
            (
                "RetryPolicyDto",
                "golem_common::model::retry_policy::RetryPolicyDto",
            ),
            (
                "RetryPolicyCreation",
                "golem_common::model::retry_policy::RetryPolicyCreation",
            ),
            (
                "RetryPolicyUpdate",
                "golem_common::model::retry_policy::RetryPolicyUpdate",
            ),
            ("Volume", "golem_common::base_model::volume::Volume"),
            ("VolumeConfig", "golem_common::base_model::volume::VolumeConfig"),
            ("VolumeConfigInput", "golem_common::base_model::volume::VolumeConfigInput"),
            ("VolumeKind", "golem_common::base_model::volume::VolumeKind"),
            ("VolumeCreation", "golem_common::base_model::volume::VolumeCreation"),
            ("VolumeUpdate", "golem_common::base_model::volume::VolumeUpdate"),
            // auth
            ("Token", "golem_common::model::auth::Token"),
            ("TokenCreation", "golem_common::model::auth::TokenCreation"),
            (
                "TokenWithSecret",
                "golem_common::model::auth::TokenWithSecret",
            ),
            // component
            (
                "AgentFileOptions",
                "golem_common::model::component::AgentFileOptions",
            ),
            (
                "AgentFilePermissions",
                "golem_common::model::component::AgentFilePermissions",
            ),
            (
                "AgentTypeProvisionConfig",
                "golem_common::base_model::component_metadata::AgentTypeProvisionConfig",
            ),
            (
                "ConfigBinding",
                "golem_common::base_model::component_metadata::ConfigBinding",
            ),
            (
                "ConfigBindingDto",
                "golem_common::model::component::ConfigBindingDto",
            ),
            (
                "ConfigBindingSource",
                "golem_common::base_model::component_metadata::ConfigBindingSource",
            ),
            (
                "ConfigBindingOrigin",
                "golem_common::base_model::component_metadata::ConfigBindingOrigin",
            ),
            (
                "ConfigOriginLocation",
                "golem_common::base_model::component_metadata::ConfigOriginLocation",
            ),
            (
                "AgentTypeProvisionConfigCreation",
                "golem_common::model::component::AgentTypeProvisionConfigCreation",
            ),
            (
                "AgentTypeProvisionConfigUpdate",
                "golem_common::model::component::AgentTypeProvisionConfigUpdate",
            ),
            (
                "ComponentCreation",
                "golem_common::model::component::ComponentCreation",
            ),
            (
                "ComponentDto",
                "golem_common::model::component::ComponentDto",
            ),
            (
                "ComponentPackageMetadata",
                "golem_common::model::component::ComponentPackageMetadata",
            ),
            (
                "ComponentUpdate",
                "golem_common::model::component::ComponentUpdate",
            ),
            (
                "InitialAgentFile",
                "golem_common::model::component::InitialAgentFile",
            ),
            (
                "ToolMiddleware",
                "golem_common::schema::tool::ToolMiddleware",
            ),
            (
                "ToolMiddlewareName",
                "golem_common::model::tool_middleware::ToolMiddlewareName",
            ),
            (
                "ToolMiddlewareDeploymentMetadata",
                "golem_common::model::tool_middleware::ToolMiddlewareDeploymentMetadata",
            ),
            // deployment
            ("Deployment", "golem_common::model::deployment::Deployment"),
            (
                "CurrentDeployment",
                "golem_common::model::deployment::CurrentDeployment",
            ),
            (
                "DeploymentCreation",
                "golem_common::model::deployment::DeploymentCreation",
            ),
            (
                "DeploymentRollback",
                "golem_common::model::deployment::DeploymentRollback",
            ),
            (
                "DeploymentPlan",
                "golem_common::model::deployment::DeploymentPlan",
            ),
            (
                "DeploymentPlanComponentEntry",
                "golem_common::model::deployment::DeploymentPlanComponentEntry",
            ),
            (
                "DeploymentPlanMcpImportEntry",
                "golem_common::model::deployment::DeploymentPlanMcpImportEntry",
            ),
            (
                "McpImportDeployment",
                "golem_common::model::mcp_import::McpImportDeployment",
            ),
            (
                "DeploymentSummary",
                "golem_common::model::deployment::DeploymentSummary",
            ),
            (
                "DeployedRegisteredTool",
                "golem_common::model::tool::DeployedRegisteredTool",
            ),
            ("Tool", "golem_common::schema::tool::Tool"),
            ("ToolSource", "golem_common::model::tool::ToolSource"),
            ("RegisteredToolMiddleware", "golem_common::model::tool_middleware::RegisteredToolMiddleware"),
            ("ToolMiddlewareSource", "golem_common::model::tool_middleware::ToolMiddlewareSource"),
            ("ToolMiddlewareRelease", "golem_common::model::tool_middleware_release::ToolMiddlewareRelease"),
            ("ToolMiddlewareReleaseMetadata", "golem_common::model::tool_middleware_release::ToolMiddlewareReleaseMetadata"),
            ("ToolMiddlewareReleaseReference", "golem_common::model::tool_middleware_release::ToolMiddlewareReleaseReference"),
            ("ToolMiddlewareReleaseById", "golem_common::model::tool_middleware_release::ToolMiddlewareReleaseById"),
            ("ToolMiddlewareReleaseByCoordinates", "golem_common::model::tool_middleware_release::ToolMiddlewareReleaseByCoordinates"),
            ("ToolMiddlewareReleaseLifecycle", "golem_common::model::tool_middleware_release::ToolMiddlewareReleaseLifecycle"),
            ("ToolMiddlewareReleaseOrigin", "golem_common::model::tool_middleware_release::ToolMiddlewareReleaseOrigin"),
            ("ToolMiddlewarePublication", "golem_common::model::tool_middleware_release::ToolMiddlewarePublication"),
            ("ToolMiddlewarePublicationPlanAction", "golem_common::model::tool_middleware_release::ToolMiddlewarePublicationPlanAction"),
            ("ToolMiddlewarePublicationPlanEntry", "golem_common::model::tool_middleware_release::ToolMiddlewarePublicationPlanEntry"),
            (
                "ToolRelease",
                "golem_common::model::tool_release::ToolRelease",
            ),
            (
                "ToolReleaseMetadata",
                "golem_common::model::tool_release::ToolReleaseMetadata",
            ),
            (
                "ToolReleaseReference",
                "golem_common::model::tool_release::ToolReleaseReference",
            ),
            (
                "ToolReleaseById",
                "golem_common::model::tool_release::ToolReleaseById",
            ),
            (
                "ToolReleaseByCoordinates",
                "golem_common::model::tool_release::ToolReleaseByCoordinates",
            ),
            (
                "ToolReleaseLifecycle",
                "golem_common::model::tool_release::ToolReleaseLifecycle",
            ),
            (
                "ToolReleaseOrigin",
                "golem_common::model::tool_release::ToolReleaseOrigin",
            ),
            (
                "SystemToolAvailability",
                "golem_common::model::tool_release::SystemToolAvailability",
            ),
            (
                "ToolPublication",
                "golem_common::model::tool_release::ToolPublication",
            ),
            (
                "ToolPublicationPlanAction",
                "golem_common::model::tool_release::ToolPublicationPlanAction",
            ),
            (
                "ToolPublicationPlanEntry",
                "golem_common::model::tool_release::ToolPublicationPlanEntry",
            ),
            (
                "EnvironmentToolGrant",
                "golem_common::model::environment_tool_grant::EnvironmentToolGrant",
            ),
            (
                "EnvironmentToolGrantCreation",
                "golem_common::model::environment_tool_grant::EnvironmentToolGrantCreation",
            ),
            (
                "EnvironmentToolGrantDeletion",
                "golem_common::model::environment_tool_grant::EnvironmentToolGrantDeletion",
            ),
            ("EnvironmentToolMiddlewareGrant", "golem_common::model::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrant"),
            ("EnvironmentToolMiddlewareGrantCreation", "golem_common::model::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrantCreation"),
            ("EnvironmentToolMiddlewareGrantDeletion", "golem_common::model::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrantDeletion"),
            ("EnvironmentToolMiddlewareGrantLifecycle", "golem_common::model::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrantLifecycle"),
            ("EnvironmentToolMiddlewareGrantWithDetails", "golem_common::model::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrantWithDetails"),
            ("EnvironmentToolMiddlewareGrantReconciliation", "golem_common::model::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrantReconciliation"),
            ("EnvironmentToolMiddlewareValidation", "golem_common::model::environment_tool_middleware_grant::EnvironmentToolMiddlewareValidation"),
            ("EnvironmentToolMiddlewareValidationResult", "golem_common::model::environment_tool_middleware_grant::EnvironmentToolMiddlewareValidationResult"),
            (
                "EnvironmentToolGrantLifecycle",
                "golem_common::model::environment_tool_grant::EnvironmentToolGrantLifecycle",
            ),
            (
                "EnvironmentToolGrantWithDetails",
                "golem_common::model::environment_tool_grant::EnvironmentToolGrantWithDetails",
            ),
            (
                "EnvironmentToolGrantReconciliation",
                "golem_common::model::environment_tool_grant::EnvironmentToolGrantReconciliation",
            ),
            (
                "EnvironmentToolValidation",
                "golem_common::model::environment_tool_grant::EnvironmentToolValidation",
            ),
            (
                "EnvironmentToolValidationResult",
                "golem_common::model::environment_tool_grant::EnvironmentToolValidationResult",
            ),
            // domain_registration
            (
                "DomainRegistration",
                "golem_common::model::domain_registration::DomainRegistration",
            ),
            (
                "DomainRegistrationCreation",
                "golem_common::model::domain_registration::DomainRegistrationCreation",
            ),
            // environment
            (
                "Environment",
                "golem_common::model::environment::Environment",
            ),
            (
                "EnvironmentCreation",
                "golem_common::model::environment::EnvironmentCreation",
            ),
            (
                "EnvironmentUpdate",
                "golem_common::model::environment::EnvironmentUpdate",
            ),
            (
                "EnvironmentWithDetails",
                "golem_common::model::environment::EnvironmentWithDetails",
            ),
            // environment_plugin_grant
            (
                "EnvironmentPluginGrant",
                "golem_common::model::environment_plugin_grant::EnvironmentPluginGrant",
            ),
            (
                "EnvironmentPluginGrantWithDetails",
                "golem_common::model::environment_plugin_grant::EnvironmentPluginGrantWithDetails",
            ),
            (
                "EnvironmentPluginGrantCreation",
                "golem_common::model::environment_plugin_grant::EnvironmentPluginGrantCreation",
            ),
            // permission_share
            (
                "PermissionShare",
                "golem_common::model::permission_share::PermissionShare",
            ),
            (
                "PermissionShareCreation",
                "golem_common::model::permission_share::PermissionShareCreation",
            ),
            (
                "PermissionShareData",
                "golem_common::model::permission_share::PermissionShareData",
            ),
            (
                "PermissionShareUpdate",
                "golem_common::model::permission_share::PermissionShareUpdate",
            ),
            // login
            ("OAuth2Login", "golem_common::model::login::OAuth2Login"),
            (
                "OAuth2WebflowData",
                "golem_common::model::login::OAuth2WebflowData",
            ),
            // mcp deployment
            (
                "McpDeployment",
                "golem_common::model::mcp_deployment::McpDeployment",
            ),
            (
                "McpDeploymentCreation",
                "golem_common::model::mcp_deployment::McpDeploymentCreation",
            ),
            (
                "McpDeploymentUpdate",
                "golem_common::model::mcp_deployment::McpDeploymentUpdate",
            ),
            // plan
            ("Plan", "golem_common::model::plan::Plan"),
            // plugin_registration
            (
                "ComponentTransformerPluginSpec",
                "golem_common::model::plugin_registration::ComponentTransformerPluginSpec",
            ),
            (
                "OplogProcessorPluginSpec",
                "golem_common::model::plugin_registration::OplogProcessorPluginSpec",
            ),
            (
                "PluginRegistrationCreation",
                "golem_common::model::plugin_registration::PluginRegistrationCreation",
            ),
            (
                "PluginRegistrationDto",
                "golem_common::model::plugin_registration::PluginRegistrationDto",
            ),
            // quotas
            (
                "ResourceDefinition",
                "golem_common::model::quota::ResourceDefinition",
            ),
            (
                "ResourceDefinitionCreation",
                "golem_common::model::quota::ResourceDefinitionCreation",
            ),
            (
                "ResourceDefinitionUpdate",
                "golem_common::model::quota::ResourceDefinitionUpdate",
            ),
            // reports
            (
                "AccountCountsReport",
                "golem_common::model::reports::AccountCountsReport",
            ),
            (
                "AccountSummaryReport",
                "golem_common::model::reports::AccountSummaryReport",
            ),
            // security_scheme
            (
                "SecuritySchemeCreation",
                "golem_common::model::security_scheme::SecuritySchemeCreation",
            ),
            (
                "SecuritySchemeDto",
                "golem_common::model::security_scheme::SecuritySchemeDto",
            ),
            (
                "SecuritySchemeUpdate",
                "golem_common::model::security_scheme::SecuritySchemeUpdate",
            ),
            // worker
            (
                "AgentFileSystemNode",
                "golem_common::base_model::worker::AgentFileSystemNode",
            ),
            (
                "AgentFileSystemNodeKind",
                "golem_common::base_model::worker::AgentFileSystemNodeKind",
            ),
            (
                "TypedAgentConfigEntry",
                "golem_common::base_model::worker::TypedAgentConfigEntry",
            ),
            (
                "RevertWorkerTarget",
                "golem_common::base_model::worker::RevertWorkerTarget",
            ),
            (
                "AgentConfigEntryDto",
                "golem_common::base_model::worker::AgentConfigEntryDto",
            ),
            (
                "AgentMetadataDto",
                "golem_common::base_model::worker::AgentMetadataDto",
            ),
            (
                "AgentUpdateMode",
                "golem_common::base_model::worker::AgentUpdateMode",
            ),
            (
                "SerializableToolRpcError",
                "golem_common::model::tool::SerializableToolRpcError",
            ),
            (
                "SerializableToolError",
                "golem_common::model::tool::SerializableToolError",
            ),
            // oplog
            ("PublicCaller", "golem_common::model::caller::PublicCaller"),
            ("OplogCursor", "golem_common::model::oplog::OplogCursor"),
            ("OplogInclude", "golem_common::model::oplog::OplogInclude"),
            ("OplogScan", "golem_common::model::oplog::OplogScan"),
            (
                "OplogScanAllowance",
                "golem_common::model::oplog::OplogScanAllowance",
            ),
            (
                "PublicOplogEntry",
                "golem_common::model::oplog::PublicOplogEntry",
            ),
            (
                "PublicOplogEntryWithIndex",
                "golem_common::model::oplog::PublicOplogEntryWithIndex",
            ),
            (
                "PublicOplogEntryRead",
                "golem_common::model::oplog::PublicOplogEntryRead",
            ),
            (
                "OplogRevisionScan",
                "golem_common::model::oplog::OplogRevisionScan",
            ),
            (
                "PublicOplogPageEntry",
                "golem_common::model::oplog::PublicOplogPageEntry",
            ),
            (
                "OmittedOplogEntry",
                "golem_common::model::oplog::OmittedOplogEntry",
            ),
            (
                "AgentLogPageEntry",
                "golem_common::model::oplog::AgentLogPageEntry",
            ),
            ("AgentLogLine", "golem_common::model::oplog::AgentLogLine"),
            (
                "OmittedAgentLogLine",
                "golem_common::model::oplog::OmittedAgentLogLine",
            ),
            // http_api_deployment
            (
                "HttpApiDeploymentScheme",
                "golem_common::model::http_api_deployment::HttpApiDeploymentScheme",
            ),
            (
                "HttpApiDeployment",
                "golem_common::model::http_api_deployment::HttpApiDeployment",
            ),
            (
                "HttpApiDeploymentCreation",
                "golem_common::model::http_api_deployment::HttpApiDeploymentCreation",
            ),
            (
                "HttpApiDeploymentUpdate",
                "golem_common::model::http_api_deployment::HttpApiDeploymentUpdate",
            ),
            // common
            ("Empty", "golem_schema::Empty"),
            ("ErrorBody", "golem_common::model::error::ErrorBody"),
            ("ErrorsBody", "golem_common::model::error::ErrorsBody"),
            (
                "ForbiddenErrorBody",
                "golem_common::model::error::ForbiddenErrorBody",
            ),
            ("ScanCursor", "golem_common::model::ScanCursor"),
            ("PageScanRequest", "golem_common::model::PageScanRequest"),
            ("PageScanGrant", "golem_common::model::PageScanGrant"),
            ("UntypedJsonBody", "golem_common::model::UntypedJsonBody"),
            ("VersionInfo", "golem_common::model::VersionInfo"),
            ("AgentFilter", "golem_common::model::AgentFilter"),
            ("AgentId", "golem_common::model::AgentId"),
            (
                "AgentResourceDescription",
                "golem_common::model::AgentResourceDescription",
            ),
            ("AgentStatus", "golem_common::model::AgentStatus"),
            // schema model (the OpenAPI spec exposes these for 3rd-party
            // consumers; golem-client must alias them to the real Rust types
            // rather than regenerate structs from the typed schemas)
            ("AgentTypeSchema", "golem_common::schema::AgentTypeSchema"),
            (
                "RegisteredAgentTypeSchema",
                "golem_common::schema::RegisteredAgentTypeSchema",
            ),
            (
                "AgentConstructorSchema",
                "golem_common::schema::AgentConstructorSchema",
            ),
            (
                "AgentMethodSchema",
                "golem_common::schema::AgentMethodSchema",
            ),
            (
                "AgentDependencySchema",
                "golem_common::schema::AgentDependencySchema",
            ),
            (
                "AgentConfigDeclarationSchema",
                "golem_common::schema::agent::AgentConfigDeclarationSchema",
            ),
            (
                "OplogProcessorConfigDeclaration",
                "golem_common::model::component_metadata::OplogProcessorConfigDeclaration",
            ),
            ("InputSchema", "golem_common::schema::InputSchema"),
            ("OutputSchema", "golem_common::schema::OutputSchema"),
            ("NamedField", "golem_common::schema::NamedField"),
            ("FieldSource", "golem_common::schema::FieldSource"),
            ("SchemaGraph", "golem_common::schema::SchemaGraph"),
            ("SchemaTypeDef", "golem_common::schema::SchemaTypeDef"),
            ("TypedSchemaValue", "golem_common::schema::TypedSchemaValue"),
            ("SchemaValue", "golem_common::schema::SchemaValue"),
            ("SchemaType", "golem_common::schema::SchemaType"),
            ("NamedFieldType", "golem_common::schema::NamedFieldType"),
            ("VariantCaseType", "golem_common::schema::VariantCaseType"),
            ("ResultSpec", "golem_common::schema::ResultSpec"),
            ("TextRestrictions", "golem_common::schema::TextRestrictions"),
            (
                "BinaryRestrictions",
                "golem_common::schema::BinaryRestrictions",
            ),
            ("PathDirection", "golem_common::schema::PathDirection"),
            ("PathKind", "golem_common::schema::PathKind"),
            ("PathSpec", "golem_common::schema::PathSpec"),
            ("UrlRestrictions", "golem_common::schema::UrlRestrictions"),
            ("QuantityValue", "golem_common::schema::QuantityValue"),
            ("QuantitySpec", "golem_common::schema::QuantitySpec"),
            ("UnionSpec", "golem_common::schema::UnionSpec"),
            ("UnionBranch", "golem_common::schema::UnionBranch"),
            (
                "DiscriminatorRule",
                "golem_common::schema::DiscriminatorRule",
            ),
            (
                "FieldDiscriminator",
                "golem_common::schema::FieldDiscriminator",
            ),
            ("SecretSpec", "golem_common::schema::SecretSpec"),
            ("QuotaTokenSpec", "golem_common::schema::QuotaTokenSpec"),
            ("MetadataEnvelope", "golem_common::schema::MetadataEnvelope"),
            ("Role", "golem_common::schema::Role"),
            ("TypeId", "golem_common::schema::TypeId"),
            ("Tool", "golem_common::schema::tool::Tool"),
        ],
        &[
            "/v1/runtime/envs/{environment_id}/agents/{agent_id}/connect",
            "/v1/login/oauth2/web/callback",
        ],
    )
    .expect("Failed to generate client code from OpenAPI spec.");
}

fn copy_if_different(
    src: impl AsRef<Path> + Sized,
    dst: impl AsRef<Path> + Sized,
) -> std::io::Result<()> {
    if dst.as_ref().exists() {
        let a = std::fs::read(&src)?;
        let b = std::fs::read(&dst)?;
        if a != b {
            std::fs::copy(src, dst)?;
        }
        Ok(())
    } else {
        std::fs::copy(src, dst)?;
        Ok(())
    }
}

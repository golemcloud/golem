use crate::model::cli_output::{
    CLI_OUTPUT_TYPE_FIELD, StructuredOutput, command_output_type_names,
    focused_command_output_schema, to_structured_output_value, to_structured_output_value_masked,
};
use crate::model::deploy::{ComponentUploadSize, DeployPlanView, UploadSizes};
use crate::model::masking::MaskingConfig;
use golem_common::model::card::{
    CardId, PolymorphicCard, PublicInvocationWalletPin, WalletVersionToken,
};
use golem_common::model::component_metadata::OplogProcessorConfigDeclaration;
use golem_common::schema::IntoSchema;
use jiff::Timestamp as JiffTimestamp;
use proptest::prelude::*;
use quote::ToTokens;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use syn::{Expr, ImplItem, Item, ItemImpl, Lit, Type};
use test_r::test;
use uuid::uuid;
use walkdir::WalkDir;

type OutputDocumentStrategy = BoxedStrategy<Value>;

struct StructuredOutputTestEntry {
    rust_type: &'static str,
    output_type: &'static str,
    examples: fn() -> Vec<Value>,
    arbitrary: fn() -> OutputDocumentStrategy,
}

macro_rules! registry_entry {
    ($rust_type:literal, $output_type:literal, $arbitrary:expr) => {
        StructuredOutputTestEntry {
            rust_type: $rust_type,
            output_type: $output_type,
            examples: || {
                let mut runner = proptest::test_runner::TestRunner::deterministic();
                vec![
                    ($arbitrary)()
                        .new_tree(&mut runner)
                        .expect("example strategy should produce a value")
                        .current(),
                ]
            },
            arbitrary: $arbitrary,
        }
    };
}

static STRUCTURED_OUTPUT_TEST_REGISTRY: &[StructuredOutputTestEntry] = &[
    registry_entry!(
        "AccountDeleteView",
        "account.delete",
        arb_account_delete_result
    ),
    registry_entry!("AccountGetView", "account.get", arb_account_get_result),
    registry_entry!(
        "AccountLimitsView",
        "account.limits.show",
        arb_account_limits_result
    ),
    registry_entry!("AccountNewView", "account.new", arb_account_new_result),
    registry_entry!(
        "PermissionShareDeleteView",
        "account.permission-share.delete",
        arb_permission_share_delete_result
    ),
    registry_entry!(
        "PermissionShareGetView",
        "account.permission-share.get",
        arb_permission_share_get_result
    ),
    registry_entry!(
        "PermissionShareListView",
        "account.permission-share.list",
        arb_permission_share_list_result
    ),
    registry_entry!(
        "PermissionShareNewView",
        "account.permission-share.new",
        arb_permission_share_new_result
    ),
    registry_entry!(
        "PermissionShareUpdateView",
        "account.permission-share.update",
        arb_permission_share_update_result
    ),
    registry_entry!(
        "AccountUpdateView",
        "account.update",
        arb_account_update_result
    ),
    registry_entry!(
        "AccountUsageView",
        "account.usage.show",
        arb_account_usage_result
    ),
    registry_entry!(
        "AccountUsageListView",
        "account.usage.history",
        arb_account_usage_list_result
    ),
    registry_entry!("CardGetView", "card.get", arb_card_get_result),
    registry_entry!("CardListView", "card.list", arb_card_list_result),
    registry_entry!("CardRevokeView", "card.revoke", arb_card_revoke_result),
    registry_entry!(
        "DeploymentInitialCardsView",
        "card.list.deployment",
        arb_card_list_deployment_result
    ),
    registry_entry!(
        "AgentInitialCardAtCreationView",
        "card.list.at-creation",
        arb_card_list_at_creation_result
    ),
    registry_entry!("AgentTypeView", "agent-type.get", arb_agent_type_get_result),
    registry_entry!(
        "AgentTypeListView",
        "agent-type.list",
        arb_agent_type_list_result
    ),
    registry_entry!(
        "InvocationCancelView",
        "invocation.cancel",
        arb_invocation_cancel_result
    ),
    registry_entry!(
        "InvocationGetView",
        "invocation.get",
        arb_invocation_get_result
    ),
    registry_entry!(
        "InvocationGetMatchesView",
        "invocation.get-matches",
        arb_invocation_get_matches_result
    ),
    registry_entry!(
        "InvocationListView",
        "invocation.list",
        arb_invocation_list_result
    ),
    registry_entry!(
        "InvocationTraceView",
        "invocation.trace",
        arb_invocation_trace_result
    ),
    registry_entry!(
        "InvocationTimelineView",
        "invocation.timeline",
        arb_invocation_timeline_result
    ),
    registry_entry!(
        "InvocationDiffView",
        "invocation.diff",
        arb_invocation_diff_result
    ),
    registry_entry!("AgentDeleteView", "agent.delete", arb_agent_delete_result),
    registry_entry!(
        "AgentDeleteAllView",
        "agent.delete-all",
        arb_agent_delete_all_result
    ),
    registry_entry!(
        "AgentFileContentsResult",
        "agent.file-contents",
        arb_agent_file_contents_result
    ),
    registry_entry!("AgentFilesView", "agent.files", arb_agent_files_result),
    registry_entry!("AgentGetView", "agent.get", arb_agent_get_result),
    registry_entry!("InvokeResultView", "agent.invoke", arb_agent_invoke_result),
    registry_entry!("ToolInvokeView", "tool.invoke", arb_tool_invoke_result),
    registry_entry!(
        "ToolInvocationSessionView",
        "tool.invoke-session",
        arb_tool_invoke_session_result
    ),
    registry_entry!(
        "ToolInvokeHelpView",
        "tool.invoke-help",
        arb_tool_invoke_help_result
    ),
    registry_entry!(
        "AgentInvocationSessionEvent",
        "agent.invoke-session",
        arb_agent_invocation_session_event
    ),
    registry_entry!(
        "AgentsMetadataResponseView",
        "agent.list",
        arb_agent_list_result
    ),
    registry_entry!("AgentCreateView", "agent.create", arb_agent_create_result),
    registry_entry!("AgentLogEntryView", "agent.log", arb_agent_log_entry),
    registry_entry!("AgentLogPageView", "agent.log-page", arb_agent_log_page),
    registry_entry!("AgentOplogEntryView", "agent.oplog", arb_agent_oplog_result),
    registry_entry!(
        "AgentOplogExportReportView",
        "agent.oplog-export",
        arb_agent_oplog_export_report
    ),
    registry_entry!(
        "AgentOplogExportHeaderView",
        "agent.oplog-export-header",
        arb_agent_oplog_export_header
    ),
    registry_entry!(
        "AgentOplogExportAgentView",
        "agent.oplog-export-agent",
        arb_agent_oplog_export_agent
    ),
    registry_entry!(
        "AgentOplogExportLinkView",
        "agent.oplog-export-link",
        arb_agent_oplog_export_link
    ),
    registry_entry!(
        "AgentOplogExportEntryView",
        "agent.oplog-export-entry",
        arb_agent_oplog_export_entry
    ),
    registry_entry!(
        "AgentOplogExportCoverageView",
        "agent.oplog-export-coverage",
        arb_agent_oplog_export_coverage
    ),
    registry_entry!(
        "AgentOplogPageView",
        "agent.oplog-page",
        arb_agent_oplog_page_result
    ),
    registry_entry!(
        "AgentTimelineView",
        "agent.timeline",
        arb_agent_timeline_result
    ),
    registry_entry!("AgentDiffView", "agent.diff", arb_agent_diff_result),
    registry_entry!(
        "AgentProcessorToggleResult",
        "agent.processor-toggle",
        arb_agent_processor_toggle_result
    ),
    registry_entry!(
        "AgentRedeployResult",
        "agent.redeploy",
        arb_agent_redeploy_result
    ),
    registry_entry!("AgentResumeResult", "agent.resume", arb_agent_resume_result),
    registry_entry!("AgentRevertResult", "agent.revert", arb_agent_revert_result),
    registry_entry!(
        "AgentSimulateCrashResult",
        "agent.simulate-crash",
        arb_agent_simulate_crash_result
    ),
    registry_entry!("AgentStreamEvent", "agent.stream", arb_agent_stream_event),
    registry_entry!(
        "TryUpdateAllWorkersView",
        "agent.update",
        arb_agent_update_result
    ),
    registry_entry!("AgentUpsertView", "agent.upsert", arb_agent_upsert_result),
    registry_entry!(
        "TokenDeleteView",
        "api-token.delete",
        arb_token_delete_result
    ),
    registry_entry!("TokenListView", "api-token.list", arb_token_list_result),
    registry_entry!("TokenNewView", "api-token.new", arb_token_new_result),
    registry_entry!(
        "HttpApiDeploymentGetView",
        "api.deployment.get",
        arb_api_deployment_get_result
    ),
    registry_entry!(
        "HttpApiDeploymentListView",
        "api.deployment.list",
        arb_api_deployment_list_result
    ),
    registry_entry!(
        "DomainRegistrationDeleteView",
        "api.domain.delete",
        arb_api_domain_delete_result
    ),
    registry_entry!(
        "HttpApiDomainListView",
        "api.domain.list",
        arb_api_domain_list_result
    ),
    registry_entry!(
        "DomainRegistrationNewView",
        "api.domain.register",
        arb_api_domain_register_result
    ),
    registry_entry!(
        "HttpSecuritySchemeCreateView",
        "api.security-scheme.create",
        arb_api_security_scheme_create_result
    ),
    registry_entry!(
        "HttpSecuritySchemeDeleteView",
        "api.security-scheme.delete",
        arb_api_security_scheme_delete_result
    ),
    registry_entry!(
        "HttpSecuritySchemeGetView",
        "api.security-scheme.get",
        arb_api_security_scheme_get_result
    ),
    registry_entry!(
        "HttpSecuritySchemeListView",
        "api.security-scheme.list",
        arb_api_security_scheme_list_result
    ),
    registry_entry!(
        "HttpSecuritySchemeUpdateView",
        "api.security-scheme.update",
        arb_api_security_scheme_update_result
    ),
    registry_entry!("BuildResult", "build", arb_build_result),
    registry_entry!("CleanResult", "clean", arb_clean_result),
    registry_entry!("ConfigListView", "config.list", arb_config_list_result),
    registry_entry!("ConfigGetView", "config.get", arb_config_get_result),
    registry_entry!("DeployPlanView", "deploy.plan", arb_deploy_plan_result),
    registry_entry!("DeployResultView", "deploy", arb_deploy_result),
    registry_entry!(
        "GenerateBridgeResult",
        "generate-bridge",
        arb_generate_bridge_result
    ),
    registry_entry!("NewAppResult", "new", arb_new_app_result),
    registry_entry!("TemplateListView", "templates", arb_template_list_result),
    registry_entry!(
        "ComponentGetView",
        "component.get",
        arb_component_get_result
    ),
    registry_entry!(
        "ComponentListView",
        "component.list",
        arb_component_list_result
    ),
    registry_entry!(
        "ComponentManifestTraceView",
        "component.manifest-trace",
        arb_component_manifest_trace_result
    ),
    registry_entry!("PackageDigest", "package.digest", arb_package_digest),
    registry_entry!(
        "PackageInstallResult",
        "package.install",
        arb_package_install_result
    ),
    registry_entry!(
        "DeploymentNewView",
        "deploy.deployment",
        arb_deployment_create_result
    ),
    registry_entry!("DeploymentDiff", "deploy.diff", arb_deployment_diff_result),
    registry_entry!(
        "DeploymentListView",
        "deploy.deployments",
        arb_deployment_list_result
    ),
    registry_entry!(
        "EnvironmentListView",
        "environment.list",
        arb_environment_list_result
    ),
    registry_entry!(
        "EnvironmentToolGrantCreateView",
        "tool.grant.create",
        arb_environment_tool_grant_create_result
    ),
    registry_entry!(
        "EnvironmentToolGrantGetView",
        "tool.grant.get",
        arb_environment_tool_grant_get_result
    ),
    registry_entry!(
        "EnvironmentToolGrantListView",
        "tool.grant.list",
        arb_environment_tool_grant_list_result
    ),
    registry_entry!(
        "EnvironmentToolGrantDeleteView",
        "tool.grant.delete",
        arb_environment_tool_grant_delete_result
    ),
    registry_entry!(
        "EnvironmentToolGrantRestoreView",
        "tool.grant.restore",
        arb_environment_tool_grant_restore_result
    ),
    registry_entry!(
        "EnvironmentSyncDeploymentOptionsResult",
        "environment.sync-deployment-options",
        arb_environment_sync_deployment_options_result
    ),
    registry_entry!("ToolReleaseView", "tool.release", arb_tool_release_result),
    registry_entry!(
        "ToolReleaseListView",
        "tool.release.list",
        arb_tool_release_list_result
    ),
    registry_entry!("DeployedToolView", "tool.get", arb_deployed_tool_result),
    registry_entry!(
        "DeployedToolListView",
        "tool.list",
        arb_deployed_tool_list_result
    ),
    registry_entry!(
        "DeployedToolMiddlewareView",
        "tool.middleware.get",
        arb_deployed_tool_middleware_result
    ),
    registry_entry!(
        "DeployedToolMiddlewareListView",
        "tool.middleware.list",
        arb_deployed_tool_middleware_list_result
    ),
    registry_entry!(
        "ToolMiddlewareReleaseView",
        "tool.middleware.release",
        arb_tool_middleware_release_result
    ),
    registry_entry!(
        "ToolMiddlewareReleaseListView",
        "tool.middleware.release.list",
        arb_tool_middleware_release_list_result
    ),
    registry_entry!(
        "EnvironmentToolMiddlewareGrantCreateView",
        "tool.middleware.grant.create",
        arb_environment_tool_middleware_grant_create_result
    ),
    registry_entry!(
        "EnvironmentToolMiddlewareGrantGetView",
        "tool.middleware.grant.get",
        arb_environment_tool_middleware_grant_get_result
    ),
    registry_entry!(
        "EnvironmentToolMiddlewareGrantListView",
        "tool.middleware.grant.list",
        arb_environment_tool_middleware_grant_list_result
    ),
    registry_entry!(
        "EnvironmentToolMiddlewareGrantDeleteView",
        "tool.middleware.grant.delete",
        arb_environment_tool_middleware_grant_delete_result
    ),
    registry_entry!(
        "EnvironmentToolMiddlewareGrantRestoreView",
        "tool.middleware.grant.restore",
        arb_environment_tool_middleware_grant_restore_result
    ),
    registry_entry!(
        "EnvironmentSetupPlanView",
        "deploy.environment-setup-plan",
        arb_environment_setup_plan_result
    ),
    registry_entry!(
        "EnvironmentToolGrantPlanView",
        "deploy.environment-tool-grants",
        arb_environment_tool_grant_plan_result
    ),
    registry_entry!(
        "PluginRegistrationGetView",
        "plugin.get",
        arb_plugin_get_result
    ),
    registry_entry!("PluginListView", "plugin.list", arb_plugin_list_result),
    registry_entry!(
        "PluginRegistrationRegisterView",
        "plugin.register",
        arb_plugin_register_result
    ),
    registry_entry!(
        "PluginUnregisterView",
        "plugin.unregister",
        arb_plugin_unregister_result
    ),
    registry_entry!(
        "ProfileConfigSetFormatResult",
        "profile.config.set-format",
        arb_profile_config_set_format_result
    ),
    registry_entry!(
        "ProfileDeleteView",
        "profile.delete",
        arb_profile_delete_result
    ),
    registry_entry!("ProfileView", "profile.get", arb_profile_get_result),
    registry_entry!("ProfileListView", "profile.list", arb_profile_list_result),
    registry_entry!(
        "ProfileCreateResult",
        "profile.new",
        arb_profile_create_result
    ),
    registry_entry!(
        "ProfileSwitchResult",
        "profile.switch",
        arb_profile_switch_result
    ),
    registry_entry!(
        "ResourceDefinitionCreateView",
        "resource.create",
        arb_resource_create_result
    ),
    registry_entry!(
        "ResourceDefinitionDeleteView",
        "resource.delete",
        arb_resource_delete_result
    ),
    registry_entry!(
        "ResourceDefinitionGetView",
        "resource.get",
        arb_resource_get_result
    ),
    registry_entry!(
        "ResourceDefinitionListView",
        "resource.list",
        arb_resource_list_result
    ),
    registry_entry!(
        "ResourceDefinitionUpdateView",
        "resource.update",
        arb_resource_update_result
    ),
    registry_entry!(
        "McpImportAuthorizeView",
        "api.mcp-import.authorize",
        arb_mcp_import_authorize_result
    ),
    registry_entry!(
        "McpImportCompleteView",
        "api.mcp-import.complete",
        arb_mcp_import_complete_result
    ),
    registry_entry!(
        "McpImportDisconnectView",
        "api.mcp-import.disconnect",
        arb_mcp_import_disconnect_result
    ),
    registry_entry!(
        "McpImportStatusView",
        "api.mcp-import.status",
        arb_mcp_import_status_result
    ),
    registry_entry!(
        "McpImportToolsView",
        "api.mcp-import.tools",
        arb_mcp_import_tools_result
    ),
    registry_entry!(
        "RetryPolicyCreateView",
        "retry-policy.create",
        arb_retry_policy_create_result
    ),
    registry_entry!(
        "RetryPolicyDeleteView",
        "retry-policy.delete",
        arb_retry_policy_delete_result
    ),
    registry_entry!(
        "RetryPolicyGetView",
        "retry-policy.get",
        arb_retry_policy_get_result
    ),
    registry_entry!(
        "RetryPolicyListView",
        "retry-policy.list",
        arb_retry_policy_list_result
    ),
    registry_entry!(
        "RetryPolicyUpdateView",
        "retry-policy.update",
        arb_retry_policy_update_result
    ),
    registry_entry!("VolumeEntryView", "volume.entry", arb_volume_entry_result),
    registry_entry!("VolumeListView", "volume.list", arb_volume_list_result),
    registry_entry!(
        "VolumeDeleteView",
        "volume.delete",
        arb_volume_delete_result
    ),
    registry_entry!(
        "SecretCreateView",
        "secret.create",
        arb_secret_create_result
    ),
    registry_entry!(
        "SecretDeleteView",
        "secret.delete",
        arb_secret_delete_result
    ),
    registry_entry!("SecretGetView", "secret.get", arb_secret_get_result),
    registry_entry!("SecretListView", "secret.list", arb_secret_list_result),
    registry_entry!(
        "SecretUpdateView",
        "secret.update",
        arb_secret_update_result
    ),
];

#[derive(Debug, Clone)]
struct OutputImpl {
    rust_type: String,
    kind: String,
    file: PathBuf,
    tuple_field_type: Option<String>,
}

impl OutputImpl {
    fn type_name(&self) -> String {
        self.kind.clone()
    }
}

#[derive(Default)]
struct SourceSummary {
    outputs: Vec<OutputImpl>,
    tuple_field_types_by_struct: BTreeMap<String, String>,
}

#[test]
fn cli_output_schema_source_kinds_are_consistent() {
    let summary = &*SOURCE_SUMMARY;
    let mut errors = Vec::new();

    if let Ok(path) = std::env::var("GOLEM_CLI_OUTPUT_SUMMARY_MD") {
        if let Some(parent) = Path::new(&path).parent() {
            std::fs::create_dir_all(parent)
                .unwrap_or_else(|err| panic!("failed to create {}: {err}", parent.display()));
        }
        std::fs::write(&path, render_markdown_summary(&summary.outputs))
            .unwrap_or_else(|err| panic!("failed to write {path}: {err}"));
    }

    let mut by_type_name = BTreeMap::<String, Vec<&OutputImpl>>::new();
    for output in &summary.outputs {
        by_type_name
            .entry(output.type_name())
            .or_default()
            .push(output);
    }

    for (type_name, outputs) in by_type_name {
        if outputs.len() > 1 {
            errors.push(format!(
                "duplicate CLI output $type {type_name}: {}",
                outputs
                    .iter()
                    .map(|output| output.rust_type.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }

    for output in &summary.outputs {
        if !is_valid_kind(&output.kind) {
            errors.push(format!(
                "{} has invalid KIND {:?}",
                output.rust_type, output.kind
            ));
        }

        if let Some(tuple_field_type) = &output.tuple_field_type
            && is_known_non_object_type(tuple_field_type)
        {
            errors.push(format!(
                        "{} is a StructuredOutput tuple wrapper around non-object type `{}`; use a named output struct instead",
                        output.rust_type, tuple_field_type,
                    ));
        }
    }

    assert!(errors.is_empty(), "\n{}", errors.join("\n"));
}

#[test]
fn cli_output_schema_matches_source_registry() {
    let source_entries = source_output_entries();
    let schema = load_command_output_schema();
    let schema_entries = schema_output_entries(&schema);
    let registry_entries = registry_output_entries();

    assert_eq!(registry_entries, source_entries);
    assert_eq!(schema_entries, source_entries);

    let definitions = schema
        .get("definitions")
        .and_then(Value::as_object)
        .expect("schema must have object definitions");
    let one_of_refs = schema
        .get("oneOf")
        .and_then(Value::as_array)
        .expect("schema must have array oneOf")
        .iter()
        .map(|entry| {
            entry
                .get("$ref")
                .and_then(Value::as_str)
                .expect("oneOf entry must have string $ref")
                .strip_prefix("#/definitions/")
                .expect("oneOf $ref must point to #/definitions")
                .to_string()
        })
        .collect::<BTreeSet<_>>();

    let schema_types = schema_entries.keys().cloned().collect::<BTreeSet<_>>();
    let definition_types = definitions.keys().cloned().collect::<BTreeSet<_>>();

    let missing_definitions = schema_types
        .difference(&definition_types)
        .cloned()
        .collect::<Vec<_>>();
    assert!(
        missing_definitions.is_empty(),
        "each output type must have a schema definition, missing: {missing_definitions:?}"
    );
    assert_eq!(
        one_of_refs, schema_types,
        "oneOf refs must match output types"
    );

    LazyLock::force(&COMMAND_OUTPUT_SCHEMA_VALIDATOR);
}

#[test]
fn cli_output_schema_types_lists_only_type_names() {
    let types = command_output_type_names().expect("type names should render");
    let types = types.as_array().expect("types output must be an array");

    assert!(
        types.iter().all(Value::is_string),
        "types output must contain only strings"
    );
    assert!(types.iter().any(|value| value == "agent.oplog"));
    assert!(types.iter().any(|value| value == "agent.stream"));
}

#[test]
fn cli_output_schema_output_definitions_have_agent_metadata() {
    let schema = load_command_output_schema();
    let definitions = schema_definitions(&schema);

    for output_type in schema_output_entries(&schema).keys() {
        let definition = definitions
            .get(output_type)
            .unwrap_or_else(|| panic!("missing definition for {output_type}"));
        for field in ["description", "x-golem-output-mode"] {
            assert!(
                definition.get(field).is_some(),
                "{output_type} must define top-level {field} metadata"
            );
        }

        let output_mode = definition
            .get("x-golem-output-mode")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{output_type} must define string x-golem-output-mode"));
        assert!(
            matches!(output_mode, "single" | "stream" | "multi-document"),
            "{output_type} has invalid x-golem-output-mode {output_mode:?}"
        );

        // Each output type has one owner: the command that emits it, or the typed MCP tool that
        // returns it. The MCP tests check that a tool owner is a typed tool of the server.
        match (
            definition.get("x-golem-command"),
            definition.get("x-golem-mcp-tool"),
        ) {
            (Some(_), None) => {}
            (None, Some(tool)) => {
                let tool = tool
                    .as_str()
                    .unwrap_or_else(|| panic!("{output_type} must define string x-golem-mcp-tool"));
                assert!(
                    !tool.trim().is_empty(),
                    "{output_type} must define non-empty x-golem-mcp-tool"
                );
                assert!(
                    definition.get("x-golem-commands").is_none(),
                    "{output_type} is owned by a tool and must not list commands"
                );
                continue;
            }
            _ => panic!(
                "{output_type} must define exactly one of x-golem-command and x-golem-mcp-tool"
            ),
        }
        let primary_command = definition
            .get("x-golem-command")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{output_type} must define string x-golem-command"));
        assert!(
            !primary_command.trim().is_empty(),
            "{output_type} must define non-empty x-golem-command"
        );

        if let Some(commands) = definition.get("x-golem-commands") {
            let commands = commands
                .as_array()
                .unwrap_or_else(|| panic!("{output_type} x-golem-commands must be an array"));
            assert!(
                !commands.is_empty(),
                "{output_type} x-golem-commands must not be empty"
            );
            assert!(
                commands.iter().all(|command| command
                    .as_str()
                    .is_some_and(|command| !command.trim().is_empty())),
                "{output_type} x-golem-commands must contain only non-empty strings"
            );
            assert!(
                commands.iter().any(|command| command == primary_command),
                "{output_type} x-golem-commands must include x-golem-command"
            );
        }
    }
}

#[test]
fn cli_output_schema_export_documents_are_multi_document() {
    let schema = load_command_output_schema();
    let definitions = schema_definitions(&schema);
    for output_type in [
        "agent.oplog-export-header",
        "agent.oplog-export-agent",
        "agent.oplog-export-link",
        "agent.oplog-export-entry",
        "agent.oplog-export-coverage",
    ] {
        let definition = &definitions[output_type];
        assert_eq!(
            definition["x-golem-output-mode"], "multi-document",
            "{output_type}"
        );
        assert_eq!(
            definition["x-golem-command"], "agent oplog",
            "{output_type}"
        );
    }
    assert_eq!(definitions["agent.oplog"]["x-golem-output-mode"], "stream");
}

#[test]
fn cli_output_schema_commands_resolve_in_clap_tree() {
    use crate::command::GolemCliCommand;
    use clap::CommandFactory;

    let schema = load_command_output_schema();
    let definitions = schema_definitions(&schema);
    let root = GolemCliCommand::command();
    let mut unknown = BTreeSet::new();
    for output_type in schema_output_entries(&schema).keys() {
        let definition = &definitions[output_type];
        let commands = definition
            .get("x-golem-command")
            .into_iter()
            .chain(
                definition
                    .get("x-golem-commands")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten(),
            )
            .filter_map(Value::as_str);
        for command in commands {
            let resolves = command
                .split(' ')
                .try_fold(&root, |parent, name| parent.find_subcommand(name))
                .is_some();
            if !resolves {
                unknown.insert(format!("{output_type}: `{command}`"));
            }
        }
    }
    assert!(
        unknown.is_empty(),
        "output types name commands that are not in the CLI:\n  {}",
        unknown.into_iter().collect::<Vec<_>>().join("\n  ")
    );
}

#[test]
fn cli_output_schema_focus_prunes_unrelated_definitions() {
    let schema = focused_command_output_schema(&["agent.oplog".to_string()])
        .expect("focused schema should render");
    let definitions = schema_definitions(&schema);

    assert!(definitions.contains_key("agent.oplog"));
    assert!(definitions.contains_key("PublicOplogEntry"));
    assert!(definitions.contains_key("PublicOplogEntryAttribution"));
    assert!(definitions.contains_key("PublicEntityInvocation"));
    assert!(!definitions.contains_key("agent.list"));
    assert!(!definitions.contains_key("component.list"));

    let entries = schema_output_entries(&schema);
    assert_eq!(
        entries.keys().collect::<Vec<_>>(),
        vec![&"agent.oplog".to_string()]
    );

    let validator = jsonschema::options()
        .build(&schema)
        .expect("focused command output schema must be valid JSON schema");
    let example = (arb_agent_oplog_result())
        .new_tree(&mut proptest::test_runner::TestRunner::deterministic())
        .expect("oplog strategy should produce value")
        .current();
    assert!(
        validator.is_valid(&example),
        "focused schema should accept agent.oplog example: {:?}",
        validator
            .iter_errors(&example)
            .map(|error| error.to_string())
            .collect::<Vec<_>>()
    );
}

#[test]
fn cli_output_schema_focus_supports_multiple_types() {
    let schema =
        focused_command_output_schema(&["agent.oplog".to_string(), "agent.stream".to_string()])
            .expect("focused schema should render");
    let definitions = schema_definitions(&schema);

    assert!(definitions.contains_key("agent.oplog"));
    assert!(definitions.contains_key("agent.stream"));
    assert!(!definitions.contains_key("agent.list"));

    let entries = schema_output_entries(&schema);
    assert_eq!(
        entries.keys().cloned().collect::<BTreeSet<_>>(),
        BTreeSet::from_iter(["agent.oplog".to_string(), "agent.stream".to_string()])
    );
}

#[test]
fn cli_output_schema_focus_deduplicates_requested_types() {
    let schema =
        focused_command_output_schema(&["agent.oplog".to_string(), "agent.oplog".to_string()])
            .expect("focused schema should render");

    let one_of = schema
        .get("oneOf")
        .and_then(Value::as_array)
        .expect("focused schema must have oneOf");
    assert_eq!(one_of.len(), 1);

    let validator = jsonschema::options()
        .build(&schema)
        .expect("focused command output schema must be valid JSON schema");
    let example = (arb_agent_oplog_result())
        .new_tree(&mut proptest::test_runner::TestRunner::deterministic())
        .expect("oplog strategy should produce value")
        .current();
    assert!(validator.is_valid(&example));
}

#[test]
fn cli_output_schema_focus_rejects_helper_definition_names() {
    let error = focused_command_output_schema(&["JsonValue".to_string()])
        .expect_err("helper definition should not be accepted as an output type");

    assert!(error.to_string().contains("Unknown output type: JsonValue"));
}

#[test]
fn cli_output_schema_focus_rejects_unknown_type() {
    let error = focused_command_output_schema(&["unknown".to_string()])
        .expect_err("unknown output type should fail");

    assert!(error.to_string().contains("Unknown output type: unknown"));
}

#[test]
fn agent_list_structured_output_masks_secret_config_paths() {
    let output = crate::model::agent::AgentsMetadataResponseView {
        agents: vec![sample_agent_metadata_view()],
        cursor: None,
    };

    let value = hidden_structured_output(output);

    assert_eq!(value["agents"][0]["config"][0]["value"], json!("***"));
    assert_eq!(
        value["agents"][0]["defaultConfig"][0]["value"],
        json!("***")
    );
    assert!(!value.to_string().contains("runtime-secret"));
    assert!(!value.to_string().contains("default-secret"));
}

#[test]
fn agent_get_structured_output_masks_secret_config_paths() {
    let value = hidden_structured_output(crate::model::agent::AgentGetView {
        metadata: sample_agent_metadata_view(),
        precise: true,
    });

    assert_eq!(value["metadata"]["config"][0]["value"], json!("***"));
    assert_eq!(value["metadata"]["defaultConfig"][0]["value"], json!("***"));
    assert_no_plaintext(&value, &["runtime-secret", "default-secret"]);
}

/// `agent get` shows the class and the divergence of a failed update in its update history,
/// and its JSON keeps both fields.
#[test]
fn agent_get_renders_the_failure_class_and_divergence_of_a_failed_update() {
    use crate::model::text_format::MessageWithFields;
    use golem_common::model::OplogIndex;
    use golem_common::model::oplog::{
        PublicDurableFunctionType, ReplayDivergence, ReplayHostCall, ReplayStep,
        StartIdentityField, UpdateFailureClass,
    };

    colored::control::set_override(false);
    let mut metadata = sample_agent_metadata_view();
    metadata.updates = vec![golem_common::model::agent::UpdateRecord::FailedUpdate(
        golem_common::model::agent::FailedUpdate {
            timestamp: "2024-01-01T00:00:00Z".parse().unwrap(),
            target_revision: golem_common::model::component::ComponentRevision::new(2).unwrap(),
            details: Some("UPDATE_REPLAY_FAILED: diverged".to_string()),
            pending_update_index: Some(OplogIndex::from_u64(9)),
            mode: golem_common::model::agent::AgentUpdateMode::Automatic,
            snapshot_assisted_details: None,
            failure_class: UpdateFailureClass::Divergence,
            divergence: Some(Box::new(ReplayDivergence {
                oplog_index: OplogIndex::from_u64(7),
                expected: ReplayStep::HostCall(ReplayHostCall {
                    function_name: "random::get_random_bytes".to_string(),
                    durable_function_type: PublicDurableFunctionType::ReadLocal(
                        golem_schema::Empty {},
                    ),
                    parent_start_index: None,
                    invocation_id: None,
                    observational_owner: None,
                    carries_request: true,
                    request: None,
                }),
                actual: ReplayStep::end_of_history(),
                mismatched: vec![StartIdentityField::FunctionName],
                replay_start: None,
            })),
        },
    )];
    let view = crate::model::agent::AgentGetView {
        metadata,
        precise: true,
    };

    let history = view
        .fields()
        .into_iter()
        .find_map(|(name, value)| (name == "Update history").then_some(value))
        .expect("the update history is shown");
    assert!(
        history.contains("Failed update to 2 (divergence)"),
        "{history}"
    );
    assert!(
        history.contains(
            "Unexpected oplog entry at 7: expected Start { random::get_random_bytes, ReadLocal"
        ),
        "{history}"
    );
    assert!(
        history.contains("got the end of the recorded history (mismatched: function-name)"),
        "{history}"
    );

    let value = hidden_structured_output(view);
    let failed = &value["metadata"]["updates"][0];
    assert_eq!(failed["failureClass"], json!("divergence"));
    assert_eq!(failed["divergence"]["oplogIndex"], json!(7));
    assert_eq!(
        failed["divergence"]["actual"]["type"],
        json!("EndOfHistory")
    );
}

#[test]
fn component_get_and_list_structured_outputs_mask_secret_payloads() {
    let component = sample_component_view();

    let get =
        hidden_structured_output(crate::model::component::ComponentGetView(component.clone()));
    let list = hidden_structured_output(crate::model::component::ComponentListView {
        components: vec![component],
    });

    for value in [get, list] {
        assert_no_plaintext(
            &value,
            &[
                "component-env-secret",
                "component-config-secret",
                "component-plugin-secret",
                "tool-env-secret",
                "tool-config-secret",
                "middleware-env-secret",
                "middleware-config-secret",
                "middleware-plugin-secret",
            ],
        );
        assert!(value.to_string().contains("***"));
    }
}

#[test]
fn component_get_masks_nested_processor_installation_parameters() {
    use crate::model::component::ComponentGetView;
    use crate::model::text_format::MessageWithFields;

    let mut component = sample_component_view();
    let mut plugin = component
        .agent_type_provision_configs
        .values()
        .next()
        .unwrap()
        .plugins[0]
        .clone();
    let settings =
        json!({"token": "nested-processor-secret", "labels": ["nested-label", 7, true, null]});
    plugin
        .parameters
        .insert("settings".into(), settings.to_string());
    plugin.parameters.insert(
        "items".into(),
        json!([{"label": "array-label"}]).to_string(),
    );
    component
        .agent_type_provision_configs
        .values_mut()
        .next()
        .unwrap()
        .plugins = vec![plugin.clone()];
    component
        .tools
        .values_mut()
        .next()
        .unwrap()
        .configuration
        .provision
        .plugins = vec![plugin.clone()];
    component
        .tool_middlewares
        .values_mut()
        .next()
        .unwrap()
        .provision
        .plugins = vec![plugin];

    let view = ComponentGetView(component);
    let text = view
        .clone()
        .fields_masked(MaskingConfig::hide_secrets())
        .unwrap()
        .into_iter()
        .map(|(_, value)| value)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!text.contains("nested-processor-secret"));
    assert!(!text.contains("nested-label"));
    assert!(!text.contains("array-label"));
    assert_eq!(text.matches("settings=").count(), 3);
    let hidden = hidden_structured_output(view.clone());
    let visible = to_structured_output_value_masked(view, MaskingConfig::show_secrets()).unwrap();
    assert_no_plaintext(
        &hidden,
        &["nested-processor-secret", "nested-label", "array-label"],
    );
    assert!(COMMAND_OUTPUT_SCHEMA_VALIDATOR.is_valid(&hidden));
    for (output, expected) in [
        (
            &hidden,
            json!({"token": "***", "labels": ["***", "***", "***", null]}),
        ),
        (&visible, settings),
    ] {
        for provision in [
            &output["agentTypeProvisionConfigs"]["agent"],
            &output["tools"]["grep"]["configuration"]["provision"],
            &output["toolMiddlewares"]["audit"]["provision"],
        ] {
            assert_eq!(
                provision["plugins"][0]["parameters"]["settings"],
                expected.to_string()
            );
        }
    }
    assert_eq!(
        hidden["tools"]["grep"]["configuration"]["provision"]["plugins"][0]["parameters"]["items"],
        json!([{"label": "***"}]).to_string()
    );
}

#[test]
fn component_metadata_displays_tools_middlewares_and_files() {
    use crate::model::component::{ComponentGetView, ComponentView};
    use crate::model::text_format::MessageWithFields;
    use golem_common::model::component_metadata::ComponentMetadata;

    let sample = sample_component_view();
    let mut metadata = ComponentMetadata::from_parts_with_tools_and_middlewares(
        Default::default(),
        vec![],
        vec![],
        BTreeMap::new(),
        sample.tools.clone(),
        sample.tool_middlewares.clone(),
    )
    .with_component_provision_config(
        golem_common::model::component_metadata::ComponentProvisionConfig {
            files: sample.files.clone(),
            ..Default::default()
        },
    );
    metadata.set_oplog_processor_config(sample.oplog_processor_config.clone().unwrap());
    let component = ComponentView::new(golem_common::model::component::ComponentDto {
        id: sample.component_id,
        revision: golem_common::model::component::ComponentRevision::new(sample.component_revision)
            .unwrap(),
        environment_id: sample.environment_id,
        component_name: sample.component_name.clone(),
        hash: Default::default(),
        wasm_hash: Default::default(),
        package_metadata: None,
        application_id: golem_common::model::application::ApplicationId(uuid::Uuid::nil()),
        account_id: golem_common::model::account::AccountId(uuid::Uuid::nil()),
        component_size: sample.component_size,
        created_at: sample.created_at,
        metadata: metadata.into(),
    });
    assert_eq!(component.tools, sample.tools);
    assert_eq!(component.tool_middlewares, sample.tool_middlewares);
    assert_eq!(component.files, sample.files);
    let fields = ComponentGetView(component.clone())
        .fields_masked(MaskingConfig {
            show_secrets: false,
        })
        .unwrap()
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    assert_eq!(fields["Tools"], "grep 1.0.0");
    assert_eq!(fields["Tool middlewares"], "audit 2.3.0");
    assert!(fields["Initial file system"].contains("290 MiB"));
    let tool_files = &fields["[tool grep] Initial file system"];
    assert!(tool_files.contains("ro "));
    assert!(tool_files.contains("/.vpod/rust.snap"));
    assert!(tool_files.contains("290 MiB"));
    let middleware_files = &fields["[tool middleware audit] Initial file system"];
    assert!(middleware_files.contains("rw "));
    assert!(middleware_files.contains("/.vpod/rust.snap"));
    assert!(middleware_files.contains("0 B"));
    let text = format!("{fields:?}");
    assert!(!text.contains("middleware-config-secret"));
    assert!(!text.contains("middleware-env-secret"));
    assert!(!text.contains("middleware-plugin-secret"));

    let validator = &*COMMAND_OUTPUT_SCHEMA_VALIDATOR;
    for show_secrets in [false, true] {
        let get = to_structured_output_value_masked(
            ComponentGetView(component.clone()),
            MaskingConfig { show_secrets },
        )
        .unwrap();
        let list = to_structured_output_value_masked(
            crate::model::component::ComponentListView {
                components: vec![component.clone()],
            },
            MaskingConfig { show_secrets },
        )
        .unwrap();
        assert!(validator.is_valid(&get));
        assert!(validator.is_valid(&list));
        for value in [&get, &list["components"][0]] {
            assert_eq!(value["files"], serde_json::to_value(&sample.files).unwrap());
            assert_eq!(
                value["oplogProcessorConfig"]["fields"][0]["default_value"],
                json!({"kind": "u32", "value": 7})
            );
            assert_eq!(
                value["tools"]["grep"]["configuration"]["provision"]["files"][0]["size"],
                json!(304087040)
            );
            assert_eq!(
                value["toolMiddlewares"]["audit"]["provision"]["files"][0],
                json!({
                    "contentHash": "0000000000000000000000000000000000000000000000000000000000000000", "path": "/.vpod/rust.snap", "permissions": "read-write", "size": 0
                })
            );
            assert_eq!(
                value["toolMiddlewares"]["audit"]["provision"]["config"]["nested"]["token"],
                json!(if show_secrets {
                    "middleware-config-secret"
                } else {
                    "***"
                })
            );
            assert_eq!(
                value["toolMiddlewares"]["audit"]["provision"]["env"]["API_TOKEN"],
                json!(if show_secrets {
                    "middleware-env-secret"
                } else {
                    "***"
                })
            );
            assert_eq!(
                value["toolMiddlewares"]["audit"]["provision"]["plugins"][0]["parameters"]["apiKey"],
                json!(if show_secrets {
                    "middleware-plugin-secret"
                } else {
                    "***"
                })
            );
        }
    }

    let mut empty = component;
    empty
        .tools
        .values_mut()
        .next()
        .unwrap()
        .configuration
        .provision = Default::default();
    let fields = ComponentGetView(empty.clone()).fields();
    assert!(fields.iter().any(|(name, _)| name == "Tools"));
    assert!(
        !fields
            .iter()
            .any(|(name, _)| name.starts_with("[tool grep]"))
    );
    empty.tools.clear();
    empty.tool_middlewares.clear();
    let fields = ComponentGetView(empty).fields();
    assert!(
        !fields
            .iter()
            .any(|(name, _)| name == "Tools" || name == "Tool middlewares")
    );
}

#[test]
fn component_manifest_trace_structured_output_masks_secret_payloads() {
    use crate::model::app::{AgentLayerId, ComponentLayerId};
    use crate::model::cascade::property::Property;
    use crate::model::cascade::property::map::MapMergeMode;
    use crate::model::cascade::property::vec::VecMergeMode;
    use crate::model::masking::Masked;

    let mut field = arb_static_config_field()
        .new_tree(&mut proptest::test_runner::TestRunner::deterministic())
        .unwrap()
        .current();
    field.fill = json!({"password": "resolved-config-secret"}).into();
    let mut trace = crate::model::component::ComponentManifestTraceView {
        component_name: golem_common::model::component::ComponentName("component".to_string()),
        manifest_only: false,
        properties: sample_component_layer_properties(),
        agents: std::collections::BTreeMap::from([(
            golem_common::model::agent::AgentTypeName("Agent".to_string()),
            sample_agent_layer_properties(),
        )]),
        resolved_config: Some(vec![field]),
    };
    let component_layer = ComponentLayerId::ComponentCommon(trace.component_name.clone());
    for mode in [
        MapMergeMode::Upsert,
        MapMergeMode::Remove,
        MapMergeMode::Replace,
    ] {
        trace.properties.env.apply_layer(
            &component_layer,
            None,
            (
                mode,
                indexmap::IndexMap::from([
                    ("API_TOKEN".into(), "updated-env-secret".into()),
                    ("PUBLIC_LABEL".into(), "visible-label".into()),
                ]),
            ),
        );
    }
    for mode in [VecMergeMode::Prepend, VecMergeMode::Replace] {
        trace.properties.plugins.apply_layer(
            &component_layer,
            None,
            (
                mode,
                vec![crate::model::app_raw::PluginInstallation {
                    account: None,
                    name: Some("plugin".into()),
                    version: Some("1.0.0".into()),
                    component: None,
                    installation_name: "plugin".into(),
                    parameters: std::collections::HashMap::from([
                        ("token".into(), json!("updated-plugin-secret")),
                        ("limit".into(), json!(7)),
                        ("settings".into(), json!({"batchLimit": 7, "labels": ["manifest-plugin-label", true, null]})),
                    ]),
                }],
            ),
        );
    }
    let properties = trace.agents.values_mut().next().unwrap();
    let agent_layer =
        AgentLayerId::AgentCommon(golem_common::model::agent::AgentTypeName("Agent".into()));
    for value in [
        Some(json!({"db": {"password": "updated-config-secret"}, "other": [false, 23, null]})),
        Some(json!(["replaced-config-secret"])),
        None,
    ] {
        properties.config.apply_layer(&agent_layer, None, value);
    }
    let visible =
        to_structured_output_value_masked(trace.clone(), MaskingConfig::show_secrets()).unwrap();
    assert_eq!(
        visible["properties"]["config"]["value"]["db"]["password"],
        "manifest-config-secret"
    );
    assert_eq!(
        visible["resolvedConfig"][0]["fill"]["password"],
        "resolved-config-secret"
    );
    let parameters = &visible["properties"]["plugins"]["value"][0]["parameters"];
    assert_eq!(parameters["limit"], json!(7));
    assert_eq!(
        parameters["settings"],
        json!({"batchLimit": 7, "labels": ["manifest-plugin-label", true, null]})
    );
    assert!(visible["properties"].get("configSchema").is_none());
    assert!(visible["properties"].get("configInputs").is_none());
    let masked = trace.clone().masked(MaskingConfig::hide_secrets()).unwrap();
    let yaml_value = serde_yaml::to_value(&masked).unwrap();
    let yaml_json = serde_json::to_value(yaml_value).unwrap();
    let value = hidden_structured_output(trace);

    assert!(COMMAND_OUTPUT_SCHEMA_VALIDATOR.is_valid(&visible));
    assert!(COMMAND_OUTPUT_SCHEMA_VALIDATOR.is_valid(&value));
    assert!(value["properties"].get("configSchema").is_none());
    let secrets = [
        "manifest-config-secret",
        "manifest-env-secret",
        "manifest-plugin-secret",
        "resolved-config-secret",
        "agent-config-secret",
        "agent-env-secret",
        "updated-env-secret",
        "updated-plugin-secret",
        "manifest-plugin-label",
        "updated-config-secret",
        "replaced-config-secret",
    ];
    assert_no_plaintext(&value, &secrets);
    assert_no_plaintext(&yaml_json, &secrets);
    for secret in secrets {
        assert!(
            visible.to_string().contains(secret),
            "show-secrets lost {secret}"
        );
    }
    assert_eq!(
        value["properties"]["env"]["value"]["PUBLIC_LABEL"],
        "visible-label"
    );
    let parameters = &value["properties"]["plugins"]["value"][0]["parameters"];
    assert_eq!(parameters["limit"], json!(7));
    assert_eq!(
        parameters["settings"],
        json!({"batchLimit": "***", "labels": ["***", "***", null]})
    );
    assert!(
        value.to_string().contains("FROM_AGENT"),
        "the agent initial card is not a secret and stays visible"
    );
    assert!(value.to_string().contains("***"));
}

#[test]
fn deploy_plan_serializers_use_prepared_upload_sizes() {
    let diff = empty_deployment_diff();
    let tools = Default::default();
    let sizes = UploadSizes::from(BTreeMap::from([
        (
            "changed".into(),
            ComponentUploadSize {
                wasm_bytes: 137,
                file_bytes: 19,
            },
        ),
        (
            "files-only".into(),
            ComponentUploadSize {
                wasm_bytes: 0,
                file_bytes: 23,
            },
        ),
        ("empty-file".into(), ComponentUploadSize::default()),
    ]));
    let view = || DeployPlanView {
        deployment_diff: &diff,
        tool_publications: &tools,
        environment_setup: None,
        upload_sizes: &sizes,
        deployment_version: None,
    };
    let expected = json!({
        "components": {
            "changed": { "wasmBytes": 137, "fileBytes": 19 },
            "files-only": { "wasmBytes": 0, "fileBytes": 23 },
            "empty-file": { "wasmBytes": 0, "fileBytes": 0 }
        },
        "totalBytes": 179
    });
    assert_eq!(
        serde_json::to_value(view()).unwrap()["uploadSizes"],
        expected
    );
    assert_eq!(
        to_structured_output_value(view()).unwrap()["uploadSizes"],
        expected
    );
    assert_eq!(hidden_structured_output(view())["uploadSizes"], expected);
}

#[test]
fn remote_declaration_display_preserves_shared_configuration_and_caller_sets() {
    use crate::model::deploy::{
        DeploymentDisplay, DeploymentDisplayContext, DeploymentDisplayMode,
    };
    use golem_common::model::diff::{Deployment, Diffable};

    let deployment = Deployment {
        remote_tools: BTreeMap::from([(
            "search-west".into(),
            sample_remote_declaration("remote-binding-secret").into(),
        )]),
        ..Default::default()
    };
    let diff = Deployment::diff(&deployment, &Deployment::default())
        .unwrap()
        .unwrap();
    for show_secrets in [false, true] {
        let display = DeploymentDisplay::from_context(DeploymentDisplayContext {
            masking: MaskingConfig { show_secrets },
            mode: DeploymentDisplayMode::Full,
            deployment: &deployment,
            diff: &diff,
            agent_types_by_component: &Default::default(),
        })
        .unwrap();
        let rendered = serde_yaml::to_string(&display).unwrap();
        let value = serde_json::to_value(display).unwrap();
        let tool = &value["remoteTools"]["search-west"];
        assert_eq!(tool["tool"], "guest-search");
        assert_eq!(tool["components"], json!(["api", "batch"]));
        assert_eq!(tool["agents"], json!(["SearchAgent"]));
        assert!(tool.get("bindings").is_none());
        let configuration = &tool["configuration"];
        assert_eq!(
            configuration["binding"]["account"],
            "shared-owner@example.com"
        );
        assert_eq!(
            configuration["binding"]["middleware"][0]["account"],
            "middleware@example.com"
        );
        assert_eq!(tool["ownerAccount"], "publisher@example.com");
        if show_secrets {
            assert_eq!(configuration["binding"]["parameters"]["limit"], 17);
        } else {
            assert!(
                configuration["binding"]["parameters"]
                    .as_str()
                    .unwrap()
                    .starts_with("<masked-secret:")
            );
        }
        assert_eq!(configuration["binding"]["filesystemAccess"], "denied");
        assert_eq!(
            configuration["initialPermissions"]["lowerBound"]["positive"],
            json!(["filesystem(?agent) @ * : read : /docs/**"])
        );
        for secret in [
            "remote-binding-secret",
            "remote-provision-secret",
            "remote-env-secret",
            "remote-middleware-secret",
        ] {
            assert_eq!(rendered.contains(secret), show_secrets, "{secret}");
        }
    }
}

fn sample_remote_declaration(
    binding_secret: &str,
) -> golem_common::model::diff::RemoteToolDeployment {
    use golem_common::model::tool::{
        ConfigKeyScope, SecretKeyScope, ToolBindingInput, ToolFilesystemAccess, ToolProvisionConfig,
    };
    use golem_common::model::{account::AccountEmail, json::NormalizedJsonValue};
    golem_common::model::diff::RemoteToolDeployment {
        tool: "guest-search".try_into().unwrap(),
        release_id: golem_common::model::tool_release::ToolReleaseId::new(),
        version: "1.2.0".into(),
        source_digest: fixed_hash("remote-source"),
        owner_account_id: golem_common::model::account::AccountId::new(),
        owner_account_email: AccountEmail::new("Publisher@Example.COM"),
        metadata_version: "0.1.0".into(),
        metadata_digest: fixed_hash("remote-metadata"),
        provision: (&ToolProvisionConfig {
            config: NormalizedJsonValue::new(
                json!({"apiToken": "remote-provision-secret", "region": "west"}),
            ),
            env: BTreeMap::from([("API_TOKEN".into(), "remote-env-secret".into())]),
            ..Default::default()
        })
            .into(),
        binding: ToolBindingInput {
            account: Some(AccountEmail::new("Shared-Owner@Example.COM")),
            parameters: NormalizedJsonValue::new(json!({"apiToken": binding_secret, "limit": 17})),
            config_keys_readable: ConfigKeyScope::All,
            secret_keys_readable: SecretKeyScope::All,
            secret_keys_revealable: SecretKeyScope::Keys(BTreeSet::new()),
            filesystem_access: ToolFilesystemAccess::Denied,
            middleware: Some(vec![
                golem_common::model::tool_middleware::ToolMiddlewareInstallation {
                    name: "audit".try_into().unwrap(),
                    version: None,
                    account: Some(AccountEmail::new("Middleware@Example.COM")),
                    parameters: NormalizedJsonValue::new(
                        json!({"apiToken": "remote-middleware-secret", "level": "full"}),
                    ),
                    secret_keys_readable: None,
                    secret_keys_revealable: None,
                    filesystem_access: ToolFilesystemAccess::Unset,
                },
            ]),
            middleware_merge_mode: Some(
                golem_common::model::tool_middleware::ToolMiddlewareMergeMode::Replace,
            ),
            ..Default::default()
        },
        initial_permissions:
            golem_common::model::component::AgentTypeInitialPermissions::from_patterns(
                vec![
                    golem_common::model::card::parse_polymorphic_permission(
                        "filesystem(?agent) @ * : read : /docs/**",
                    )
                    .unwrap(),
                ],
                vec![],
                vec![],
                vec![],
            ),
        components: BTreeSet::from([
            golem_common::model::component::ComponentName("batch".into()),
            golem_common::model::component::ComponentName("api".into()),
        ]),
        agents: BTreeSet::from([golem_common::model::agent::AgentTypeName(
            "SearchAgent".into(),
        )]),
    }
}

#[test]
fn deploy_diff_and_plan_structured_outputs_mask_secret_payloads() {
    let diff = sample_deployment_diff_with_secret_updates();
    let diff_value = hidden_structured_output(diff.clone());
    let plan_value = hidden_structured_output(DeployPlanView {
        deployment_diff: &diff,
        tool_publications: &Default::default(),
        environment_setup: None,
        upload_sizes: &UploadSizes::default(),
        deployment_version: None,
    });

    for value in [diff_value, plan_value] {
        assert_no_plaintext(
            &value,
            &[
                "deploy-env-secret-old",
                "deploy-env-secret-new",
                "deploy-config-secret-old",
                "deploy-config-secret-new",
                "remote-binding-secret-old",
                "remote-binding-secret-new",
                "remote-provision-secret",
                "remote-env-secret",
                "remote-middleware-secret",
            ],
        );
        assert!(value.to_string().contains("<masked-secret:"));
    }
}

#[test]
fn deploy_preview_shows_processor_default_changes_without_values() {
    use crate::model::deploy::{
        DeploymentDisplay, DeploymentDisplayContext, DeploymentDisplayMode,
    };
    use golem_common::model::agent::AgentConfigSource;
    use golem_common::model::component_metadata::OplogProcessorConfigDeclaration;
    use golem_common::model::diff::{self, Diffable};
    use golem_common::schema::agent::AgentConfigDeclarationSchema;
    use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue};

    let deployment = |default: &str| diff::Deployment {
        components: BTreeMap::from([(
            "processor".into(),
            diff::Component {
                wasm_hash: fixed_hash("processor wasm"),
                package_metadata: None,
                oplog_processor_config: Some(OplogProcessorConfigDeclaration {
                    schema: SchemaGraph::empty(),
                    fields: vec![AgentConfigDeclarationSchema {
                        source: AgentConfigSource::Local,
                        path: vec!["label".into()],
                        value_type: SchemaType::string(),
                        default_value: Some(SchemaValue::String(default.into())),
                    }],
                }),
                agent_types: BTreeMap::new(),
                component_config: diff::ComponentConfig::default().into(),
                agent_type_provision_configs: BTreeMap::new(),
                tool_deployment_configs: BTreeMap::new(),
                tool_middleware_deployment_configs: BTreeMap::new(),
            }
            .into(),
        )]),
        ..Default::default()
    };
    let current = deployment("previous-default-value");
    let updated = deployment("replacement-default-value");
    let diff = updated.diff_with_current(&current).unwrap().unwrap();
    let display = |deployment| {
        DeploymentDisplay::from_context(DeploymentDisplayContext {
            masking: MaskingConfig::hide_secrets(),
            mode: DeploymentDisplayMode::ChangedOnly,
            deployment,
            diff: &diff,
            agent_types_by_component: &Default::default(),
        })
        .unwrap()
    };
    let preview = display(&updated)
        .unified_yaml_diff_with_current(&display(&current))
        .unwrap();

    for prefix in ['-', '+'] {
        assert!(
            preview.lines().any(|line| {
                line.starts_with(prefix) && line.contains("oplogProcessorConfigHash:")
            }),
            "missing changed fingerprint in {preview:?}"
        );
    }
    assert!(!preview.contains("previous-default-value"));
    assert!(!preview.contains("replacement-default-value"));
}

#[test]
fn deploy_outputs_mask_nested_processor_installation_parameters() {
    use crate::model::deploy::{
        DeploymentDisplay, DeploymentDisplayContext, DeploymentDisplayMode,
    };
    use crate::model::masking::mask_secret_with_fingerprint;
    use golem_common::model::diff::{self, Diffable, HashOf};

    let deployment = |token: &str| {
        let settings = json!({"token": token, "labels": ["nested-label", 7, null]});
        let plugin = diff::PluginInstallation {
            installation_name: "audit".into(),
            name: "processor".into(),
            version: "1.0.0".into(),
            grant_id: None,
            priority: 0,
            parameters: BTreeMap::from([
                ("settings".into(), settings.to_string()),
                ("apiKey".into(), json!("top-level-secret").to_string()),
                ("limit".into(), "7".into()),
            ]),
        };
        diff::Deployment {
            remote_tools: BTreeMap::from([(
                "search".into(),
                HashOf::form_value(diff::RemoteToolDeployment {
                    tool: "search".try_into().unwrap(),
                    release_id: golem_common::model::tool_release::ToolReleaseId(uuid::Uuid::nil()),
                    version: "1.0.0".into(),
                    source_digest: fixed_hash("tool wasm"),
                    owner_account_id: golem_common::model::account::AccountId(uuid::Uuid::nil()),
                    owner_account_email: golem_common::model::account::AccountEmail::new(
                        "publisher@example.com",
                    ),
                    metadata_version: "0.1.0".into(),
                    metadata_digest: fixed_hash("tool metadata"),
                    provision: diff::ToolProvision {
                        config: json!({}).into(),
                        env: BTreeMap::new(),
                        plugins: vec![plugin],
                        files: vec![],
                    },
                    initial_permissions: Default::default(),
                    binding: Default::default(),
                    components: BTreeSet::new(),
                    agents: BTreeSet::new(),
                }),
            )]),
            ..Default::default()
        }
    };
    let current = deployment("old-nested-secret");
    let new = deployment("new-nested-secret");
    let diff = new.diff_with_current(&current).unwrap().unwrap();
    let display = |deployment, masking| {
        DeploymentDisplay::from_context(DeploymentDisplayContext {
            masking,
            mode: DeploymentDisplayMode::ChangedOnly,
            deployment,
            diff: &diff,
            agent_types_by_component: &Default::default(),
        })
        .unwrap()
    };
    let hidden_preview = display(&new, MaskingConfig::hide_secrets())
        .unified_yaml_diff_with_current(&display(&current, MaskingConfig::hide_secrets()))
        .unwrap();
    let old_fingerprint = mask_secret_with_fingerprint(&json!("old-nested-secret").to_string());
    let new_fingerprint = mask_secret_with_fingerprint(&json!("new-nested-secret").to_string());
    for secret in [
        "old-nested-secret",
        "new-nested-secret",
        "nested-label",
        "top-level-secret",
    ] {
        assert!(
            !hidden_preview.contains(secret),
            "text preview leaked {secret}"
        );
    }
    assert!(hidden_preview.contains(&old_fingerprint));
    assert!(hidden_preview.contains(&new_fingerprint));

    let hidden = hidden_structured_output(diff.clone());
    let plan = hidden_structured_output(DeployPlanView {
        deployment_diff: &diff,
        tool_publications: &Default::default(),
        environment_setup: None,
        upload_sizes: &UploadSizes::default(),
        deployment_version: None,
    });
    let visible = to_structured_output_value_masked(diff, MaskingConfig::show_secrets()).unwrap();
    assert!(COMMAND_OUTPUT_SCHEMA_VALIDATOR.is_valid(&hidden));
    assert!(COMMAND_OUTPUT_SCHEMA_VALIDATOR.is_valid(&plan));
    for output in [&hidden, &plan["deploymentDiff"]] {
        assert_no_plaintext(
            output,
            &["new-nested-secret", "nested-label", "top-level-secret"],
        );
        let parameters = &output["remoteTools"]["search"]["provision"]["plugins"][0]["parameters"];
        assert_eq!(
            parameters["apiKey"],
            mask_secret_with_fingerprint(&json!("top-level-secret").to_string())
        );
        assert_eq!(parameters["limit"], "7");
        let settings: Value =
            serde_json::from_str(parameters["settings"].as_str().unwrap()).unwrap();
        assert_eq!(
            settings,
            json!({"token": new_fingerprint, "labels": [
                mask_secret_with_fingerprint(&json!("nested-label").to_string()),
                mask_secret_with_fingerprint("7"),
                null,
            ]})
        );
    }
    let settings =
        &visible["remoteTools"]["search"]["provision"]["plugins"][0]["parameters"]["settings"];
    assert_eq!(
        settings.as_str().unwrap(),
        json!({"token": "new-nested-secret", "labels": ["nested-label", 7, null]}).to_string()
    );
}

fn hidden_structured_output<Output: StructuredOutput>(output: Output) -> Value {
    to_structured_output_value_masked(output, MaskingConfig::hide_secrets())
        .expect("output should serialize with hidden secrets")
}

fn assert_no_plaintext(value: &Value, plaintexts: &[&str]) {
    let serialized = value.to_string();
    for plaintext in plaintexts {
        assert!(
            !serialized.contains(plaintext),
            "structured output leaked plaintext {plaintext}: {serialized}"
        );
    }
}

fn sample_agent_metadata_view() -> crate::model::agent::AgentMetadataView {
    crate::model::agent::AgentMetadataView {
        component_name: golem_common::model::component::ComponentName("component".to_string()),
        agent_id: golem_common::model::AgentId::from_parts(7, 1),
        agent_type: Some(golem_common::model::agent::AgentTypeName(
            "Agent".to_string(),
        )),
        agent_key: Some("Agent()".to_string()),
        origin: golem_common::model::agent::AgentOrigin::Keyed,
        fingerprint: golem_common::model::AgentFingerprint(uuid::Uuid::nil()),
        created_by: golem_common::model::account::AccountId(uuid::Uuid::nil()),
        environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
        env: BTreeMap::new().into_iter().collect(),
        default_env: BTreeMap::new().into_iter().collect(),
        config: vec![golem_common::model::agent::AgentConfigEntryDto {
            path: vec!["db".to_string(), "password".to_string()],
            value: golem_common::base_model::json::NormalizedJsonValue(json!("runtime-secret")),
        }],
        default_config: vec![golem_common::model::agent::AgentConfigEntryDto {
            path: vec!["db".to_string(), "password".to_string()],
            value: golem_common::base_model::json::NormalizedJsonValue(json!("default-secret")),
        }],
        status: golem_common::model::AgentStatus::Idle,
        underlying_status: None,
        component_revision: golem_common::model::component::ComponentRevision::new(1).unwrap(),
        retry_count: 0,
        pending_invocation_count: 0,
        updates: vec![],
        created_at: "2024-01-01T00:00:00Z".parse().unwrap(),
        last_error: None,
        last_error_kind: None,
        component_size: 0,
        total_linear_memory_size: 0,
        exported_resource_instances: BTreeMap::new().into_iter().collect(),
        source_language: crate::agent_id_display::SourceLanguage::default(),
        secret_config_paths: BTreeSet::from_iter(["db.password".to_string()]),
    }
}

fn sample_component_view() -> crate::model::component::ComponentView {
    let agent_type_name = golem_common::model::agent::AgentTypeName("agent".to_string());
    let tool_name = golem_common::model::tool::ToolName::try_from("grep").unwrap();
    let mut component = crate::model::component::ComponentView {
        component_name: golem_common::model::component::ComponentName("component".to_string()),
        component_id: golem_common::model::component::ComponentId(uuid::Uuid::nil()),
        component_revision: 1,
        component_size: 0,
        created_at: fixed_datetime(),
        environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
        exports: vec![],
        agent_types: vec![sample_agent_type_schema(agent_type_name.clone())],
        oplog_processor_config: Some(OplogProcessorConfigDeclaration {
            schema: golem_common::schema::SchemaGraph::empty(),
            fields: vec![golem_common::schema::agent::AgentConfigDeclarationSchema {
                source: golem_common::model::agent::AgentConfigSource::Local,
                path: vec!["limit".into()],
                value_type: golem_common::schema::SchemaType::u32(),
                default_value: Some(7u32.to_value()),
            }],
        }),
        agent_type_provision_configs: BTreeMap::from_iter([(
            agent_type_name,
            golem_common::model::component_metadata::AgentTypeProvisionConfig {
                env: BTreeMap::from_iter([(
                    "API_TOKEN".to_string(),
                    "component-env-secret".to_string(),
                )]),
                config: vec![
                    golem_common::model::agent::TypedAgentConfigEntry {
                        path: vec!["db".to_string(), "password".to_string()],
                        value: typed_schema_string("component-config-secret"),
                    }
                    .into(),
                ],
                plugins: vec![golem_common::model::component::InstalledPlugin {
                    installation_id: Default::default(),
                    installation_name: "test-installation".to_string(),
                    environment_plugin_grant_id: Some(
                        golem_common::model::environment_plugin_grant::EnvironmentPluginGrantId(
                            uuid::Uuid::nil(),
                        ),
                    ),
                    priority: golem_common::model::component::PluginPriority(1),
                    parameters: BTreeMap::from_iter([(
                        "apiKey".to_string(),
                        "component-plugin-secret".to_string(),
                    )]),
                    plugin_registration_id: Some(
                        golem_common::model::plugin_registration::PluginRegistrationId(
                            uuid::Uuid::nil(),
                        ),
                    ),
                    plugin_name: "plugin".to_string(),
                    plugin_version: "1.0.0".to_string(),
                    oplog_processor_component_id: None,
                    oplog_processor_component_revision: None,
                    installed_by: golem_common::model::account::AccountId(uuid::Uuid::nil()),
                }],
                files: vec![],
                initial_permissions: PolymorphicCard {
                    card_id: CardId(uuid!("a741846a-2562-4065-8a06-fd9dbee52198")),
                    parent_ids: vec![CardId(uuid!("cd6d7717-4df1-4e9a-ac26-5bf524c1a732"))],
                    lower_negative: Vec::new(),
                    lower_positive: Vec::new(),
                    upper_negative: Vec::new(),
                    upper_positive: Vec::new(),
                    system_card: false,
                    created_at: fixed_datetime(),
                    expires_at: None,
                },
            },
        )]),
        tools: BTreeMap::from([(
            tool_name,
            golem_common::model::tool::ToolDeploymentMetadata {
                definition: golem_common::schema::tool::Tool {
                    version: "1.0.0".to_string(),
                    requires_filesystem: false,
                    http_mount: None,
                    commands: golem_common::schema::tool::CommandTree {
                        nodes: vec![golem_common::schema::tool::CommandNode {
                            name: "grep".to_string(),
                            aliases: Vec::new(),
                            doc: golem_common::schema::tool::Doc::default(),
                            http: None,
                            globals: golem_common::schema::tool::Globals::default(),
                            subcommands: Vec::new(),
                            body: None,
                        }],
                    },
                    schema: golem_common::schema::SchemaGraph::empty(),
                },
                configuration: golem_common::model::tool::ToolDeclarationConfig {
                    tools: BTreeSet::from([golem_common::model::tool::ToolName::try_from(
                        "nested-search",
                    )
                    .unwrap()]),
                    provision: golem_common::model::tool::ToolProvisionConfig {
                        config: golem_common::model::json::NormalizedJsonValue::new(json!({
                            "apiToken": "tool-config-secret"
                        })),
                        env: BTreeMap::from([(
                            "TOOL_TOKEN".to_string(),
                            "tool-env-secret".to_string(),
                        )]),
                        plugins: Vec::new(),
                        files: Vec::new(),
                    },
                    binding: golem_common::model::tool::ToolBindingInput {
                        version: Some("1.0.0".to_string()),
                        parameters: golem_common::model::json::NormalizedJsonValue::new(
                            json!({ "index": "docs" }),
                        ),
                        account: Some(golem_common::model::account::AccountEmail::new(
                            "component-owner@example.com",
                        )),
                        config_keys_readable: golem_common::model::tool::ConfigKeyScope::All,
                        secret_keys_readable: golem_common::model::tool::SecretKeyScope::All,
                        secret_keys_revealable: golem_common::model::tool::SecretKeyScope::Keys(
                            BTreeSet::new(),
                        ),
                        filesystem_access: Default::default(),
                        middleware: None,
                        middleware_merge_mode: None,
                    },
                    initial_permissions: Default::default(),
                },
                components: BTreeSet::from([golem_common::model::component::ComponentName(
                    "component".to_string(),
                )]),
                agents: BTreeSet::from([golem_common::model::agent::AgentTypeName(
                    "SearchAgent".to_string(),
                )]),
            },
        )]),
        tool_middlewares: BTreeMap::new(),
        files: vec![],
    };
    let tool = component.tools.values_mut().next().unwrap();
    tool.configuration.provision.files = vec![golem_common::model::component::InitialAgentFile {
        content_hash: golem_common::model::agent::AgentFileContentHash(
            "0000000000000000000000000000000000000000000000000000000000000000"
                .parse()
                .unwrap(),
        ),
        path: golem_common::model::component::AgentFilePath::from_abs_str("/.vpod/rust.snap")
            .unwrap(),
        permissions: golem_common::model::component::AgentFilePermissions::ReadOnly,
        size: 304087040,
    }];
    component.files = tool.configuration.provision.files.clone();
    let mut provision = tool.configuration.provision.clone();
    provision.config = golem_common::model::json::NormalizedJsonValue::new(json!({
        "nested": { "token": "middleware-config-secret" }
    }));
    provision.env = BTreeMap::from([("API_TOKEN".into(), "middleware-env-secret".into())]);
    provision.plugins = component
        .agent_type_provision_configs
        .values()
        .next()
        .unwrap()
        .plugins
        .clone();
    provision.plugins[0].parameters =
        BTreeMap::from([("apiKey".into(), "middleware-plugin-secret".into())]);
    provision.files[0].permissions =
        golem_common::model::component::AgentFilePermissions::ReadWrite;
    provision.files[0].size = 0;
    component.tool_middlewares.insert(
        golem_common::model::tool_middleware::ToolMiddlewareName::try_from("audit").unwrap(),
        golem_common::model::tool_middleware::ToolMiddlewareDeploymentMetadata {
            definition: golem_common::schema::tool::ToolMiddleware {
                name: "audit".into(),
                version: "2.3.0".into(),
                aliases: vec![],
                doc: Default::default(),
                scope: golem_common::schema::tool::ToolMiddlewareScope::Universal,
                skip_on_cache_hit: false,
                parameter_schema: golem_common::schema::SchemaGraph::empty(),
            },
            provision,
        },
    );
    component
}

fn sample_agent_type_schema(
    agent_type_name: golem_common::model::agent::AgentTypeName,
) -> golem_common::schema::agent::AgentTypeSchema {
    golem_common::schema::agent::AgentTypeSchema {
        kind: golem_common::schema::agent::AgentTypeKind::Regular,
        type_name: agent_type_name,
        description: String::new(),
        source_language: String::new(),
        schema: golem_common::schema::SchemaGraph::empty(),
        constructor: golem_common::schema::agent::AgentConstructorSchema {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: golem_common::schema::agent::InputSchema::parameters([
                golem_common::schema::agent::NamedField::user_supplied(
                    "value",
                    golem_common::schema::SchemaType::string(),
                ),
            ]),
        },
        methods: vec![golem_common::schema::agent::AgentMethodSchema {
            name: "method".to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: golem_common::schema::agent::InputSchema::parameters([
                golem_common::schema::agent::NamedField::user_supplied(
                    "name",
                    golem_common::schema::SchemaType::string(),
                ),
            ]),
            output_schema: golem_common::schema::agent::OutputSchema::Single(Box::new(
                golem_common::schema::SchemaType::u64(),
            )),
            http_endpoint: vec![],
            read_only: None,
        }],
        dependencies: vec![],
        mode: golem_common::model::agent::AgentMode::Durable,
        serial: true,
        http_mount: None,
        snapshotting: golem_common::model::agent::Snapshotting::Disabled(golem_schema::Empty {}),
        config: vec![golem_common::schema::agent::AgentConfigDeclarationSchema {
            source: golem_common::model::agent::AgentConfigSource::Secret,
            default_value: None,
            path: vec!["db".to_string(), "password".to_string()],
            value_type: golem_common::schema::SchemaType::string(),
        }],
        a2a: None,
    }
}

fn typed_schema_string(value: &str) -> golem_common::schema::TypedSchemaValue {
    golem_common::schema::TypedSchemaValue::new(
        golem_common::schema::SchemaGraph::anonymous(golem_common::schema::SchemaType::string()),
        golem_common::schema::SchemaValue::String(value.to_string()),
    )
}

fn sample_agent_layer_properties() -> crate::model::app::AgentLayerProperties {
    use crate::model::cascade::property::Property;

    let layer = crate::model::app::AgentLayerId::AgentCommon(
        golem_common::model::agent::AgentTypeName("Agent".to_string()),
    );
    let mut properties = crate::model::app::AgentLayerProperties::default();
    properties.config.apply_layer(
        &layer,
        None,
        Some(json!({ "db": { "password": "agent-config-secret" } })),
    );
    properties.env.apply_layer(
        &layer,
        None,
        (
            crate::model::cascade::property::map::MapMergeMode::Upsert,
            indexmap::IndexMap::from_iter([(
                "API_TOKEN".to_string(),
                "agent-env-secret".to_string(),
            )]),
        ),
    );
    properties.initial_card.apply_layer(
        &layer,
        None,
        Some(crate::model::app_raw::ManifestInitialCard {
            lower_bound: crate::model::app_raw::ManifestInitialCardBound {
                positive: vec!["env(?agent) @ ?agent : read : FROM_AGENT".to_string()],
                negative: Vec::new(),
            },
            upper_bound: Default::default(),
        }),
    );
    properties
}

fn sample_component_layer_properties() -> crate::model::app::ComponentLayerProperties {
    use crate::model::cascade::property::Property;

    let layer = crate::model::app::ComponentLayerId::ComponentCommon(
        golem_common::model::component::ComponentName("component".to_string()),
    );
    let mut properties = crate::model::app::ComponentLayerProperties::default();
    properties.guest_language.apply_layer(
        &layer,
        None,
        Some(crate::model::language::GuestLanguage::Effect),
    );
    properties.config.apply_layer(
        &layer,
        None,
        Some(json!({ "db": { "password": "manifest-config-secret" } })),
    );
    properties.env.apply_layer(
        &layer,
        None,
        (
            crate::model::cascade::property::map::MapMergeMode::Upsert,
            indexmap::IndexMap::from_iter([(
                "API_TOKEN".to_string(),
                "manifest-env-secret".to_string(),
            )]),
        ),
    );
    properties.plugins.apply_layer(
        &layer,
        None,
        (
            crate::model::cascade::property::vec::VecMergeMode::Append,
            vec![crate::model::app_raw::PluginInstallation {
                installation_name: "test-installation".to_string(),
                account: None,
                name: Some("plugin".to_string()),
                version: Some("1.0.0".to_string()),
                component: None,
                parameters: std::collections::HashMap::from_iter([(
                    "apiKey".to_string(),
                    json!("manifest-plugin-secret"),
                )]),
            }],
        ),
    );
    properties
        .tool_bindings
        .apply_layer(&layer, None, vec!["search".to_string()]);
    properties
}

fn sample_deployment_diff_with_secret_updates() -> golem_common::model::diff::DeploymentDiff {
    use golem_common::model::diff::{Diffable, HashOf};

    let mut current = golem_common::model::diff::Deployment::default();
    let mut new = golem_common::model::diff::Deployment::default();
    let wasm_hash = fixed_hash("wasm");

    let remote = sample_remote_declaration("remote-binding-secret-old");
    let mut updated = remote.clone();
    updated.binding.parameters = golem_common::model::json::NormalizedJsonValue::new(
        json!({"apiToken": "remote-binding-secret-new", "limit": 23}),
    );
    current
        .remote_tools
        .insert("search-west".into(), remote.into());
    new.remote_tools
        .insert("search-west".into(), updated.into());

    current.components.insert(
        "component".to_string(),
        HashOf::form_value(golem_common::model::diff::Component {
            component_config: golem_common::model::diff::ComponentConfig::default().into(),
            wasm_hash,
            package_metadata: None,
            oplog_processor_config: None,
            agent_types: BTreeMap::new(),
            agent_type_provision_configs: BTreeMap::from_iter([(
                "agent".to_string(),
                HashOf::form_value(sample_diff_provision_config(
                    "deploy-env-secret-old",
                    "deploy-config-secret-old",
                )),
            )]),
            tool_deployment_configs: BTreeMap::new(),
            tool_middleware_deployment_configs: BTreeMap::new(),
        }),
    );
    new.components.insert(
        "component".to_string(),
        HashOf::form_value(golem_common::model::diff::Component {
            component_config: golem_common::model::diff::ComponentConfig::default().into(),
            wasm_hash,
            package_metadata: None,
            oplog_processor_config: None,
            agent_types: BTreeMap::new(),
            agent_type_provision_configs: BTreeMap::from_iter([(
                "agent".to_string(),
                HashOf::form_value(sample_diff_provision_config(
                    "deploy-env-secret-new",
                    "deploy-config-secret-new",
                )),
            )]),
            tool_deployment_configs: BTreeMap::new(),
            tool_middleware_deployment_configs: BTreeMap::new(),
        }),
    );

    golem_common::model::diff::Deployment::diff(&new, &current)
        .expect("sample deployments should diff")
        .expect("sample deployments should differ")
}

fn sample_diff_provision_config(
    env_secret: &str,
    config_secret: &str,
) -> golem_common::model::diff::AgentTypeProvisionConfig {
    golem_common::model::diff::AgentTypeProvisionConfig {
        env: BTreeMap::from_iter([("API_TOKEN".to_string(), env_secret.to_string())]),
        config: BTreeMap::from_iter([(
            "db.password".to_string(),
            golem_common::base_model::json::NormalizedJsonValue(json!(config_secret)),
        )]),
        files_by_path: BTreeMap::new(),
        plugins_by_installation_name: BTreeMap::new(),
        initial_permissions: golem_common::model::diff::AgentTypeInitialPermission {
            lower_positive: Vec::new(),
            lower_negative: Vec::new(),
            upper_positive: Vec::new(),
            upper_negative: Vec::new(),
        },
    }
}

fn fixed_hash(input: &str) -> golem_common::model::diff::Hash {
    golem_common::model::diff::Hash::new(blake3::hash(input.as_bytes()))
}

#[test]
fn cli_output_schema_validates_schema_native_secret_outputs() {
    let validator = &*COMMAND_OUTPUT_SCHEMA_VALIDATOR;

    let secret = golem_client::model::AgentSecretDto {
        id: golem_common::model::agent_secret::AgentSecretId(uuid::Uuid::nil()),
        environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
        path: golem_common::model::agent_secret::CanonicalAgentSecretPath(vec![
            "token".to_string(),
        ]),
        revision: golem_common::model::agent_secret::AgentSecretRevision::new(1)
            .expect("static secret revision should be valid"),
        secret_type: golem_common::schema::SchemaGraph::anonymous(
            golem_common::schema::SchemaType::string(),
        ),
        has_value: true,
        destinations: vec!["https://example.com".to_string()],
    };

    let outputs = vec![
        to_structured_output_value_masked(
            crate::model::secret::SecretCreateView {
                action: crate::model::create_action::CreateAction::Created,
                secret: secret.clone().into(),
            },
            MaskingConfig::hide_secrets(),
        )
        .expect("secret.create should serialize"),
        to_structured_output_value_masked(
            crate::model::secret::SecretGetView(secret.clone().into()),
            MaskingConfig::hide_secrets(),
        )
        .expect("secret.get should serialize"),
        to_structured_output_value_masked(
            crate::model::secret::SecretUpdateView(secret.clone().into()),
            MaskingConfig::hide_secrets(),
        )
        .expect("secret.update should serialize"),
        to_structured_output_value_masked(
            crate::model::secret::SecretListView {
                secrets: vec![secret.into()],
                environment_name: "generated-environment".to_string(),
                show_ids: false,
            },
            MaskingConfig::hide_secrets(),
        )
        .expect("secret.list should serialize"),
    ];

    for output in outputs {
        assert!(
            validator.is_valid(&output),
            "schema should accept schema-native secret output: {:?}",
            validator
                .iter_errors(&output)
                .map(|error| error.to_string())
                .collect::<Vec<_>>()
        );

        let secret_view = output
            .get("secrets")
            .and_then(Value::as_array)
            .and_then(|secrets| secrets.first())
            .unwrap_or(&output);

        assert_eq!(secret_view["secretType"]["root"]["kind"], json!("string"));
        assert_eq!(secret_view["hasValue"], json!(true));
        assert_eq!(secret_view["destinations"], json!(["https://example.com"]));
        assert!(secret_view.get("secretValue").is_none());
    }
}

#[test]
fn agent_oplog_structured_output_exposes_secret_metadata_without_stdout_bytes() {
    use golem_common::model::oplog::public_oplog_entry::StartParams;
    use golem_common::model::oplog::{
        PublicAgentEntity, PublicAgentEntityKind, PublicDurableFunctionType, PublicEntityCallMode,
        PublicEntityInvocation, PublicEntityInvocationContext, PublicEntityInvocationOperation,
        PublicOplogEntry, PublicOplogEntryAttribution, PublicToolInvocationOperation,
    };
    use golem_common::model::{OplogIndex, Timestamp};
    use golem_common::schema::schema_type::SecretSpec;
    use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, SecretValuePayload};
    use golem_schema::Empty;
    use golem_schema::schema::schema_value::SecretOwner;

    let secret_id = uuid::Uuid::from_u128(1);
    let environment_id = uuid::Uuid::from_u128(2);
    let agent_id = uuid::Uuid::from_u128(3);
    let fingerprint = uuid::Uuid::from_u128(4);
    for (owner, expected_owner) in [
        (SecretOwner::Environment, json!({ "kind": "environment" })),
        (
            SecretOwner::Agent {
                agent_id,
                fingerprint,
            },
            json!({ "kind": "agent", "agentId": agent_id, "fingerprint": fingerprint }),
        ),
        (
            SecretOwner::Tool {
                tool_name: "audit".into(),
            },
            json!({ "kind": "tool", "toolName": "audit" }),
        ),
    ] {
        let request = golem_common::schema::TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::secret(SecretSpec::default())),
            SchemaValue::Secret(SecretValuePayload {
                secret_id,
                environment_id: environment_id.into(),
                owner,
                config_key: Some(vec!["database".to_string(), "password".to_string()]),
                resolved_at: JiffTimestamp::new(1_700_000_000, 0).unwrap(),
                category: Some("api-key".to_string()),
            }),
        );
        let output = to_structured_output_value(crate::model::agent::oplog::AgentOplogEntryView {
            index: 12,
            attribution: PublicOplogEntryAttribution::entity(PublicEntityInvocationContext {
                invocation: PublicEntityInvocation {
                    entity: PublicAgentEntity {
                        kind: PublicAgentEntityKind::Tool,
                        name: "filesystem".to_string(),
                    },
                    start_index: OplogIndex::from_u64(11),
                    env_overlay: Some(std::collections::BTreeMap::from([(
                        "COLUMNS".to_string(),
                        "132".to_string(),
                    )])),
                    call_mode: PublicEntityCallMode::Synchronous,
                    operation: Some(PublicEntityInvocationOperation::Tool(
                        PublicToolInvocationOperation {
                            command_path: vec!["files".to_string(), "lookup".to_string()],
                            has_stdin: false,
                            has_stdout: true,
                            has_stderr: false,
                            declares_stdout: true,
                            declares_stderr: false,
                        },
                    )),
                },
                ancestors: Vec::new(),
            }),
            entry: PublicOplogEntry::Start(StartParams {
                timestamp: Timestamp::from(0),
                parent_start_index: None,
                function_name: "golem::entity::invoke".to_string(),
                invocation_id: None,
                observational_owner: None,
                request: Some(request),
                durable_function_type: PublicDurableFunctionType::WriteLocal(Empty {}),
                span_started: None,
                denial: None,
            })
            .into(),
        })
        .expect("agent.oplog should serialize");

        let validator = &*COMMAND_OUTPUT_SCHEMA_VALIDATOR;
        assert!(
            validator.is_valid(&output),
            "schema rejected agent.oplog secret metadata: {:?}",
            validator
                .iter_errors(&output)
                .map(|error| error.to_string())
                .collect::<Vec<_>>()
        );

        let metadata = &output["entry"]["request"]["value"]["value"];
        assert_eq!(metadata["secretId"], json!(secret_id));
        assert_eq!(metadata["environmentId"], json!({ "uuid": environment_id }));
        assert_eq!(metadata["owner"], expected_owner);
        assert_eq!(metadata["configKey"], json!(["database", "password"]));
        assert!(metadata.get("version").is_none());
        assert_eq!(metadata["resolvedAt"], json!("2023-11-14T22:13:20Z"));
        assert_eq!(metadata["category"], json!("api-key"));
        assert!(metadata.get("secretValue").is_none());

        let operation = &output["attribution"]["invocation"]["operation"];
        assert_eq!(operation["hasStdout"], json!(true));
        assert_eq!(operation["declaresStdout"], json!(true));
        assert!(operation.get("stdout").is_none());

        for required in ["environmentId", "owner"] {
            let mut missing_identity = output.clone();
            missing_identity["entry"]["request"]["value"]["value"]
                .as_object_mut()
                .unwrap()
                .remove(required);
            assert!(!validator.is_valid(&missing_identity));
        }
    }
}

/// A quota-token value always carries `transferId`, as `null` or as a UUID. The schema accepts
/// both, and rejects the value when the key is missing.
#[test]
fn cli_output_schema_requires_the_transfer_id_of_a_quota_token() {
    use crate::model::agent::oplog::AgentOplogEntryView;
    use golem_common::model::oplog::public_oplog_entry::EndParams;
    use golem_common::model::oplog::{PublicOplogEntry, PublicOplogEntryAttribution};
    use golem_common::model::{OplogIndex, Timestamp};
    use golem_common::schema::{
        QuotaTokenSpec, QuotaTokenValuePayload, SchemaGraph, SchemaType, SchemaValue,
        TypedSchemaValue,
    };

    let validator = &*COMMAND_OUTPUT_SCHEMA_VALIDATOR;
    let transfer_id = uuid::Uuid::from_u128(5);
    for (transfer, expected) in [(None, json!(null)), (Some(transfer_id), json!(transfer_id))] {
        let response = TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::quota_token(QuotaTokenSpec {
                resource_name: Some("api-calls".to_string()),
            })),
            SchemaValue::QuotaToken(QuotaTokenValuePayload {
                environment_id: uuid::Uuid::from_u128(2).into(),
                resource_name: "api-calls".to_string(),
                expected_use: 3,
                last_credit: 10,
                last_credit_at: JiffTimestamp::new(1_700_000_000, 0).unwrap(),
                transfer_id: transfer,
            }),
        );
        let output = to_structured_output_value(AgentOplogEntryView {
            index: 4,
            attribution: PublicOplogEntryAttribution::agent(),
            entry: PublicOplogEntry::End(EndParams {
                timestamp: Timestamp::from(0),
                start_index: OplogIndex::from_u64(3),
                response: Some(response),
                forced_commit: false,
                span_finished: None,
                span_attributes: None,
            })
            .into(),
        })
        .expect("agent.oplog should serialize");

        assert!(
            validator.is_valid(&output),
            "schema rejected a quota token with transferId {expected}: {:?}",
            validator
                .iter_errors(&output)
                .map(|error| error.to_string())
                .collect::<Vec<_>>()
        );
        let value = &output["entry"]["response"]["value"];
        assert_eq!(value["kind"], json!("quota-token"));
        assert_eq!(value["value"]["transferId"], expected);

        let mut missing = output.clone();
        missing["entry"]["response"]["value"]["value"]
            .as_object_mut()
            .expect("the quota token should be a JSON object")
            .remove("transferId");
        assert!(
            !validator.is_valid(&missing),
            "schema must reject a quota token without transferId: {missing}"
        );
    }
}

#[test]
fn cli_output_schema_validates_schema_native_component_and_agent_outputs() {
    let validator = &*COMMAND_OUTPUT_SCHEMA_VALIDATOR;
    let mut runner = proptest::test_runner::TestRunner::deterministic();

    let component = arb_component_view()
        .new_tree(&mut runner)
        .expect("component strategy should produce a value")
        .current();
    let agent_type = arb_deployed_registered_agent_type()
        .new_tree(&mut runner)
        .expect("agent type strategy should produce a value")
        .current();

    let outputs = vec![
        to_structured_output_value(crate::model::component::ComponentGetView(component.clone()))
            .expect("component.get should serialize"),
        to_structured_output_value(crate::model::component::ComponentListView {
            components: vec![component],
        })
        .expect("component.list should serialize"),
        to_structured_output_value(crate::model::agent::AgentTypeListView {
            agent_types: vec![agent_type],
        })
        .expect("agent-type.list should serialize"),
        to_structured_output_value(crate::model::agent::oplog::AgentOplogEntryView {
            index: 0,
            attribution: golem_common::model::oplog::PublicOplogEntryAttribution::agent(),
            entry: sample_public_oplog_entries()
                .into_iter()
                .next()
                .expect("sample oplog entries should not be empty")
                .into(),
        })
        .expect("agent.oplog should serialize"),
    ];

    for output in outputs {
        assert!(
            validator.is_valid(&output),
            "schema should accept schema-native output: {:?}",
            validator
                .iter_errors(&output)
                .map(|error| error.to_string())
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn cli_output_schema_validates_agent_id_mounts_and_rejects_old_selectors() {
    use golem_common::model::agent::{AgentIdBinding, AgentIdBindingDetails};

    let schema = load_command_output_schema();
    let mount_schema = json!({
        "$ref": "#/definitions/HttpMountDetails",
        "definitions": schema["definitions"],
    });
    let validator = jsonschema::options().build(&mount_schema).unwrap();
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let mut mount = arb_http_mount_details()
        .new_tree(&mut runner)
        .unwrap()
        .current();
    for binding in [
        AgentIdBinding::Path(AgentIdBindingDetails { name: "id".into() }),
        AgentIdBinding::Query(AgentIdBindingDetails { name: "id".into() }),
    ] {
        mount.agent_id_binding = Some(binding);
        for create_route in [None, Some(vec![])] {
            mount.create_route = create_route;
            let value = serde_json::to_value(&mount).unwrap();
            assert!(validator.is_valid(&value));

            let mut optional_selector = value.clone();
            optional_selector["agentIdBinding"]["optional"] = json!(false);
            assert!(!validator.is_valid(&optional_selector));

            let mut old_selector = value.clone();
            let object = old_selector.as_object_mut().unwrap();
            let binding = object.remove("agentIdBinding").unwrap();
            object.insert("phantomIdBinding".into(), binding);
            assert!(!validator.is_valid(&old_selector));

            let mut display_path = value;
            display_path["createRoute"] = json!("/create");
            assert!(!validator.is_valid(&display_path));
        }
    }
    mount.agent_id_binding = None;
    assert!(validator.is_valid(&serde_json::to_value(&mount).unwrap()));
}

#[test]
fn cli_output_schema_accepts_every_sample_oplog_entry() {
    let validator = &*COMMAND_OUTPUT_SCHEMA_VALIDATOR;
    for entry in sample_public_oplog_entries() {
        let entry_type =
            serde_json::to_value(&entry).expect("oplog entry should serialize")["type"].clone();
        let output = to_structured_output_value(crate::model::agent::oplog::AgentOplogEntryView {
            index: 0,
            attribution: golem_common::model::oplog::PublicOplogEntryAttribution::agent(),
            entry: entry.into(),
        })
        .expect("agent.oplog should serialize");
        assert!(
            validator.is_valid(&output),
            "schema should accept the {entry_type} oplog entry: {:?}",
            validator
                .iter_errors(&output)
                .map(|error| error.to_string())
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn rest_json_of_oplog_entries_equals_their_serde_json() {
    use golem_common::model::oplog::{
        OmittedOplogEntry, PublicOplogEntryAttribution, PublicOplogEntryWithIndex,
        PublicOplogPageEntry,
    };
    use poem_openapi::types::ToJSON;

    let entries = sample_public_oplog_entries();
    assert!(!entries.is_empty());
    for (index, entry) in entries.into_iter().enumerate() {
        let entry_type = entry.entry_type();
        let bare = serde_json::to_value(&entry).unwrap();
        assert_eq!(
            Some(bare),
            entry.to_json(),
            "bare {entry_type} entry differs"
        );

        let with_index = PublicOplogEntryWithIndex {
            oplog_index: golem_common::model::oplog::OplogIndex::from_u64(index as u64 + 1),
            attribution: PublicOplogEntryAttribution::agent(),
            entry,
        };
        let serde_form = serde_json::to_value(&with_index).unwrap();
        assert_eq!(
            Some(serde_form),
            with_index.to_json(),
            "indexed {entry_type} entry differs"
        );

        let page_entry = PublicOplogPageEntry::Included(with_index);
        let serde_form = serde_json::to_value(&page_entry).unwrap();
        assert_eq!(
            Some(serde_form),
            page_entry.to_json(),
            "page {entry_type} entry differs"
        );
    }

    let omitted = PublicOplogPageEntry::Omitted(OmittedOplogEntry {
        oplog_index: golem_common::model::oplog::OplogIndex::from_u64(9),
        attribution: PublicOplogEntryAttribution::agent(),
        timestamp: golem_common::model::Timestamp::from(1_700_000_000_123u64),
        entry_type: "Start".to_string(),
        size: 123,
        component_revision: golem_common::model::component::ComponentRevision::new(3).unwrap(),
    });
    assert_eq!(
        Some(serde_json::to_value(&omitted).unwrap()),
        omitted.to_json()
    );
}

/// Every sample oplog entry reads back from its JSON text as the same entry, bare, in a page
/// entry, and in a line of an `agent.oplog` document.
#[test]
fn oplog_entries_read_back_from_their_json_text() {
    use crate::model::agent::oplog::{AgentOplogEntryContent, AgentOplogEntryView};
    use golem_common::model::oplog::{
        OmittedOplogEntry, PublicOplogEntry, PublicOplogEntryAttribution,
        PublicOplogEntryWithIndex, PublicOplogPageEntry,
    };

    for (index, entry) in sample_public_oplog_entries().into_iter().enumerate() {
        let entry_type = entry.entry_type();
        let text = serde_json::to_string(&entry).unwrap();
        assert_eq!(
            serde_json::from_str::<PublicOplogEntry>(&text).unwrap(),
            entry,
            "{entry_type} entry"
        );

        // A `serde_json::Value` gives the JSON text of its own numbers, so the entry that it
        // gives writes the same `Value` again.
        let value = serde_json::to_value(&entry).unwrap();
        let from_value = serde_json::from_value::<PublicOplogEntry>(value.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(&from_value).unwrap(),
            value,
            "{entry_type} entry from a value"
        );

        let page_entry = PublicOplogPageEntry::Included(PublicOplogEntryWithIndex {
            oplog_index: golem_common::model::oplog::OplogIndex::from_u64(index as u64 + 1),
            attribution: PublicOplogEntryAttribution::agent(),
            entry: entry.clone(),
        });
        let text = serde_json::to_string(&page_entry).unwrap();
        assert_eq!(
            serde_json::from_str::<PublicOplogPageEntry>(&text).unwrap(),
            page_entry,
            "{entry_type} page entry"
        );

        let line = serde_json::to_string(&AgentOplogEntryView {
            index: index as u64 + 1,
            attribution: PublicOplogEntryAttribution::agent(),
            entry: AgentOplogEntryContent::Full(entry),
        })
        .unwrap();
        let view = serde_json::from_str::<AgentOplogEntryView>(&line).unwrap();
        assert_eq!(
            serde_json::to_string(&view).unwrap(),
            line,
            "{entry_type} document line"
        );
    }

    let omitted = PublicOplogPageEntry::Omitted(OmittedOplogEntry {
        oplog_index: golem_common::model::oplog::OplogIndex::from_u64(9),
        attribution: PublicOplogEntryAttribution::agent(),
        timestamp: golem_common::model::Timestamp::from(1_700_000_000_123u64),
        entry_type: "Start".to_string(),
        size: 123,
        component_revision: golem_common::model::component::ComponentRevision::new(3).unwrap(),
    });
    let text = serde_json::to_string(&omitted).unwrap();
    assert_eq!(
        serde_json::from_str::<PublicOplogPageEntry>(&text).unwrap(),
        omitted
    );
}

/// The CLI reads a REST oplog page and gets the claims of a caller as a JSON object, in the page
/// entry and in the `agent.oplog` document. The read has the normal number handling of JSON: a
/// number that no `f64` holds exactly is rounded, and the claims stay an object.
#[test]
fn oplog_page_entry_gives_the_claims_of_its_callers_as_an_object() {
    use crate::model::agent::oplog::test_support::{CLAIMS, entry_of_a_user_with};
    use crate::model::agent::oplog::{AgentOplogEntryContent, AgentOplogEntryView};
    use golem_common::model::caller::PublicPrincipal;
    use golem_common::model::oplog::{
        PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryAttribution,
        PublicOplogEntryWithIndex, PublicOplogPageEntry,
    };

    fn claims_of_original(entry: &PublicOplogEntry) -> Option<Value> {
        if let PublicOplogEntry::AgentInvocationStarted(params) = entry
            && let PublicAgentInvocation::AgentMethodInvocation(invocation) = &params.invocation
            && let PublicPrincipal::User(user) = &invocation.caller.original
        {
            user.claims
                .as_ref()
                .map(|claims| claims.to_value().unwrap())
        } else {
            None
        }
    }

    for (claims, expected) in [
        (CLAIMS, serde_json::from_str::<Value>(CLAIMS).unwrap()),
        (
            r#"{"sub":"bob","n":18446744073709551617}"#,
            json!({"sub": "bob", "n": 18446744073709551617f64}),
        ),
    ] {
        let view = entry_of_a_user_with(Some(claims));
        let AgentOplogEntryContent::Full(entry) = view.entry.clone() else {
            panic!("the view holds no full entry");
        };

        // The server sends the claims as the object that Golem recorded.
        let page_entry = PublicOplogPageEntry::Included(PublicOplogEntryWithIndex {
            oplog_index: golem_common::model::oplog::OplogIndex::from_u64(2),
            attribution: PublicOplogEntryAttribution::agent(),
            entry,
        });
        let text = serde_json::to_string(&page_entry).unwrap();
        assert!(text.contains(&format!(r#""claims":{claims}"#)), "{text}");

        // The CLI reads the page entry.
        let PublicOplogPageEntry::Included(read) =
            serde_json::from_str::<PublicOplogPageEntry>(&text).unwrap()
        else {
            panic!("the page entry is not included");
        };
        assert_eq!(claims_of_original(&read.entry), Some(expected.clone()));

        // A reader of the `agent.oplog` document line gets the same object.
        let line = serde_json::to_string(&view).unwrap();
        let read = serde_json::from_str::<AgentOplogEntryView>(&line).unwrap();
        let AgentOplogEntryContent::Full(read) = &read.entry else {
            panic!("the document line holds no full entry");
        };
        assert_eq!(claims_of_original(read), Some(expected));
    }

    // A number beyond the `f64` range is not a number that the reader can hold. The server
    // still sends the object, and the read of the page fails with an error.
    let claims = r#"{"sub":"bob","n":1e400}"#;
    let AgentOplogEntryContent::Full(entry) = entry_of_a_user_with(Some(claims)).entry else {
        panic!("the view holds no full entry");
    };
    let text = serde_json::to_string(&PublicOplogPageEntry::Included(PublicOplogEntryWithIndex {
        oplog_index: golem_common::model::oplog::OplogIndex::from_u64(2),
        attribution: PublicOplogEntryAttribution::agent(),
        entry,
    }))
    .unwrap();
    assert!(text.contains(&format!(r#""claims":{claims}"#)), "{text}");
    assert!(serde_json::from_str::<PublicOplogPageEntry>(&text).is_err());
}

/// Every structured format prints the claims of a caller as an object, for `agent oplog
/// --show-claims` and for `agent oplog --show-claims --page`. The formats print a
/// `serde_json::Value`, so the claims have the normal number handling of JSON.
#[test]
fn every_structured_format_prints_the_claims_as_an_object() {
    use crate::command_handler::log::{
        TOON_FRAME_END, TOON_FRAME_START, render_command_output_document,
    };
    use crate::model::agent::oplog::AgentOplogPageView;
    use crate::model::agent::oplog::test_support::{
        CLAIMS, CLAIMS_POINTER, entry_of_a_signed_in_user, entry_of_a_user_with,
    };
    use crate::model::format::Format;

    // What a reader of the format gets from the rendered document.
    fn read(format: Format, rendered: &str) -> Value {
        match format {
            Format::Json | Format::PrettyJson => serde_json::from_str(rendered).unwrap(),
            Format::Yaml | Format::PrettyYaml => serde_yaml::from_str(rendered).unwrap(),
            Format::Toon => {
                let document = rendered
                    .trim()
                    .strip_prefix(TOON_FRAME_START)
                    .and_then(|rest| rest.strip_suffix(TOON_FRAME_END))
                    .unwrap_or_else(|| panic!("no TOON frame in:\n{rendered}"));
                crate::toon::decode::decode(document.trim_matches('\n')).unwrap()
            }
            Format::Text => unreachable!("text is not a structured format"),
        }
    }

    let expected: Value = serde_json::from_str(CLAIMS).unwrap();
    let page_pointer = format!("/entries/0{CLAIMS_POINTER}");
    for format in [
        Format::Json,
        Format::PrettyJson,
        Format::Yaml,
        Format::PrettyYaml,
        Format::Toon,
    ] {
        for with_claims in [true, false] {
            let view = entry_of_a_signed_in_user(with_claims);
            let page = AgentOplogPageView {
                entries: vec![view.clone()],
                cursor: None,
            };
            for (command, pointer, rendered) in [
                (
                    "agent oplog",
                    CLAIMS_POINTER,
                    render_command_output_document(format, false, view),
                ),
                (
                    "agent oplog --page",
                    page_pointer.as_str(),
                    render_command_output_document(format, false, page),
                ),
            ] {
                let rendered = rendered.unwrap();
                let context = format!("{command}, {format:?}:\n{rendered}");
                let document = read(format, &rendered);
                match document.pointer(pointer) {
                    Some(claims) => {
                        assert!(
                            with_claims,
                            "claims that the entry does not hold: {context}"
                        );
                        assert!(claims.is_object(), "{context}");
                        assert_eq!(claims, &expected, "{context}");
                    }
                    None => assert!(!with_claims, "no claims: {context}"),
                }
            }
        }
    }

    // A number that no `f64` holds exactly is rounded, and the claims stay an object.
    let long = entry_of_a_user_with(Some(r#"{"sub":"bob","n":18446744073709551617}"#));
    let rendered = render_command_output_document(Format::Json, false, long).unwrap();
    let document = read(Format::Json, &rendered);
    let claims = document.pointer(CLAIMS_POINTER).unwrap();
    assert_eq!(claims["sub"], "bob", "{rendered}");
    assert_eq!(claims["n"], json!(18446744073709551617f64), "{rendered}");

    // A number beyond the `f64` range is not a number that the output can hold. The command
    // fails with an error, and it never prints the claims as a string.
    let beyond = entry_of_a_user_with(Some(r#"{"sub":"bob","n":1e400}"#));
    assert!(render_command_output_document(Format::Json, false, beyond).is_err());
}

#[test]
fn cli_output_schema_rejects_invalid_tool_definition() {
    let validator = &*COMMAND_OUTPUT_SCHEMA_VALIDATOR;
    let output = to_structured_output_value(crate::model::component::ComponentGetView(
        sample_component_view(),
    ))
    .expect("component.get should serialize");

    for path in [
        "/tools/grep/definition",
        "/toolMiddlewares/audit/definition",
    ] {
        let mut invalid = output.clone();
        *invalid
            .pointer_mut(path)
            .expect("component.get should contain the sample definition") = json!({});
        assert!(
            !validator.is_valid(&invalid),
            "schema must reject an untyped definition at {path}"
        );
    }
}

/// Only Golem interrupts an agent, so a timeline has no `interrupt` control.
#[test]
fn cli_output_schema_rejects_an_interrupt_control_on_a_timeline() {
    use crate::model::timeline::{AgentTimelineView, InvocationTimelineView, TimelinePageView};
    use crate::timeline::{TimelineEntry, TimelineEvent};
    use golem_common::model::caller::{
        AccountAuthentication, Pair, PublicAccountPrincipal, PublicCaller, PublicPrincipal,
    };

    let validator = &*COMMAND_OUTPUT_SCHEMA_VALIDATOR;
    let account = PublicPrincipal::Account(PublicAccountPrincipal {
        pair: Pair::new("https://golem.example", "account:acc0"),
        account_id: golem_common::model::account::AccountId(uuid::Uuid::from_u128(0xacc0)),
        authentication: AccountAuthentication::ApiToken,
    });
    let page = || TimelinePageView {
        entries: vec![TimelineEntry {
            oplog_index: golem_common::model::oplog::OplogIndex::from_u64(4),
            timestamp: "2026-12-15T10:00:00Z"
                .parse()
                .expect("the sample timestamp should parse"),
            invocation_id: None,
            event: TimelineEvent::Control {
                action: "simulate-crash".to_string(),
                actor: PublicCaller {
                    original: account.clone(),
                    immediate: account.clone(),
                    tokens: Vec::new(),
                },
            },
        }],
        cursor: None,
        incomplete: false,
    };
    let documents = [
        to_structured_output_value(AgentTimelineView(page()))
            .expect("agent.timeline should serialize"),
        to_structured_output_value(InvocationTimelineView(page()))
            .expect("invocation.timeline should serialize"),
    ];

    for document in documents {
        assert!(
            validator.is_valid(&document),
            "schema should accept a simulated crash control: {:?}",
            validator
                .iter_errors(&document)
                .map(|error| error.to_string())
                .collect::<Vec<_>>()
        );
        let mut interrupt = document.clone();
        *interrupt
            .pointer_mut("/entries/0/action")
            .expect("the document should contain the control action") = json!("interrupt");
        assert!(
            !validator.is_valid(&interrupt),
            "schema must reject an interrupt control in {document}"
        );
    }
}

// PROVISIONAL bug_finder reproducer — remove if the finding is rejected.
#[test]
fn cli_output_schema_rejects_out_of_range_tool_command_index() {
    let validator = &*COMMAND_OUTPUT_SCHEMA_VALIDATOR;
    let mut output = to_structured_output_value(crate::model::component::ComponentGetView(
        sample_component_view(),
    ))
    .expect("component.get should serialize");

    *output
        .pointer_mut("/tools/grep/definition/commands/nodes/0/subcommands")
        .expect("component.get should contain the sample tool command") = json!([2147483648_u64]);

    assert!(
        serde_json::from_value::<golem_common::schema::tool::Tool>(
            output["tools"]["grep"]["definition"].clone()
        )
        .is_err(),
        "fixture must exceed the typed CommandIndex range"
    );
    assert!(
        !validator.is_valid(&output),
        "schema must reject a command index that cannot deserialize as i32"
    );
}

#[test]
fn cli_output_schema_validates_caller_tool_list_replacement_traces() {
    use crate::model::app::{AgentLayerId, ComponentLayerId};
    use crate::model::cascade::property::Property;

    let component_id = ComponentLayerId::ComponentCommon(
        golem_common::model::component::ComponentName("app:main".into()),
    );
    let agent_id =
        AgentLayerId::AgentCommon(golem_common::model::agent::AgentTypeName("Search".into()));
    let mut component = crate::model::app::ComponentLayerProperties::default();
    let mut agent = crate::model::app::AgentLayerProperties::default();
    component
        .tool_bindings
        .apply_layer(&component_id, None, vec!["search".into()]);
    agent
        .tool_bindings
        .apply_layer(&agent_id, None, vec!["search".into()]);

    let schema = load_command_output_schema();
    for (definition, populated, cleared) in [
        (
            "ComponentLayerToolBindingsProperty",
            serde_json::to_value(&component.tool_bindings).unwrap(),
            {
                component
                    .tool_bindings
                    .apply_layer(&component_id, None, vec![]);
                serde_json::to_value(&component.tool_bindings).unwrap()
            },
        ),
        (
            "AgentLayerToolBindingsProperty",
            serde_json::to_value(&agent.tool_bindings).unwrap(),
            {
                agent.tool_bindings.apply_layer(&agent_id, None, vec![]);
                serde_json::to_value(&agent.tool_bindings).unwrap()
            },
        ),
    ] {
        let validator = jsonschema::options()
            .build(&json!({
                "$ref": format!("#/definitions/{definition}"),
                "definitions": schema["definitions"],
            }))
            .unwrap();
        assert!(validator.is_valid(&populated), "{definition}: {populated}");
        assert!(validator.is_valid(&cleared), "{definition}: {cleared}");
        assert_eq!(populated["trace"][0]["names"], json!(["search"]));
        assert_eq!(cleared["trace"][1]["names"], json!([]));
        assert_eq!(cleared["value"], json!({}));
        assert_eq!(populated["value"]["search"]["parameters"], json!({}));

        for old_type in ["upsert", "remove"] {
            let mut invalid = populated.clone();
            invalid["trace"][0]["type"] = json!(old_type);
            assert!(!validator.is_valid(&invalid));
        }
        let mut map_names = populated.clone();
        map_names["trace"][0]["names"] = json!({"search": {}});
        assert!(!validator.is_valid(&map_names));
        let mut old_bindings = populated;
        let trace = old_bindings["trace"][0].as_object_mut().unwrap();
        trace.remove("names");
        trace.insert("bindings".into(), json!({"search": {}}));
        assert!(!validator.is_valid(&old_bindings));
    }
}

#[test]
fn cli_output_schema_rejects_noncanonical_node_http_router_ports() {
    let validator = &*COMMAND_OUTPUT_SCHEMA_VALIDATOR;
    let mut output = (arb_component_manifest_trace_result())
        .new_tree(&mut proptest::test_runner::TestRunner::deterministic())
        .expect("component.manifest-trace strategy should produce a value")
        .current();

    let routers = output
        .pointer_mut("/properties/nodeHttpRouters/value")
        .expect("component.manifest-trace should contain node HTTP routers");
    let router = routers["3000"].clone();
    *routers = json!({ "03000": router });

    assert!(
        serde_json::from_value::<crate::model::app_raw::Application>(json!({
            "app": "test-app",
            "components": { "app:main": { "nodeHttpRouters": routers } }
        }))
        .is_err(),
        "fixture must use a port rejected by the manifest contract"
    );
    assert!(
        !validator.is_valid(&output),
        "schema must reject trace router ports rejected by the manifest contract"
    );
}

#[test]
fn cli_output_schema_validates_discriminated_documents() {
    let schema = load_command_output_schema();
    let validator = &*COMMAND_OUTPUT_SCHEMA_VALIDATOR;

    let definitions = schema_definitions(&schema);
    for output_type in schema_output_entries(&schema).keys() {
        if !is_discriminator_only_definition(
            definitions
                .get(output_type)
                .unwrap_or_else(|| panic!("missing definition for {output_type}")),
        ) {
            continue;
        }

        let value = json!({ CLI_OUTPUT_TYPE_FIELD: output_type });
        assert!(
            validator.is_valid(&value),
            "schema should accept minimal document for {output_type}: {:?}",
            validator
                .iter_errors(&value)
                .map(|error| error.to_string())
                .collect::<Vec<_>>()
        );
    }

    let missing_type = json!({ "ok": true });
    assert!(
        !validator.is_valid(&missing_type),
        "schema must reject output documents without {CLI_OUTPUT_TYPE_FIELD}"
    );

    let unknown_type = json!({ CLI_OUTPUT_TYPE_FIELD: "unknown" });
    assert!(
        !validator.is_valid(&unknown_type),
        "schema must reject unknown output document types"
    );
}

#[test]
fn cli_output_schema_exact_registered_schemas_reject_extra_fields() {
    let schema = load_command_output_schema();
    let definitions = schema_definitions(&schema);
    let validator = &*COMMAND_OUTPUT_SCHEMA_VALIDATOR;

    for entry in STRUCTURED_OUTPUT_TEST_REGISTRY.iter().filter(|entry| {
        !definition_allows_additional_properties(
            definitions
                .get(entry.output_type)
                .unwrap_or_else(|| panic!("missing definition for {}", entry.output_type)),
        )
    }) {
        for mut example in (entry.examples)() {
            let Some(object) = example.as_object_mut() else {
                panic!("example for {} must be an object", entry.output_type);
            };
            object.insert("unexpectedExtraField".to_string(), json!(true));

            assert!(
                !validator.is_valid(&example),
                "exact schema should reject extra fields for {}",
                entry.output_type,
            );
        }
    }
}

#[test]
fn cli_output_schema_validates_tool_http_declarations() {
    use golem_schema::http::{
        DurableStreamRouteOptions, FileResponseHeader, HeaderVariable, HttpMethod, HttpRouteMode,
        LiteralSegment, PathSegment, QueryVariable,
    };
    use golem_schema::schema::tool::{
        CommandHttp, ToolHttpEndpoint, ToolHttpMount, ToolHttpPrefix,
    };

    let mut release = sample_tool_release();
    release.definition.http_mount = Some(ToolHttpMount {
        path_prefix: vec![PathSegment::Literal(LiteralSegment {
            value: "reports".into(),
        })],
    });
    let endpoint = ToolHttpEndpoint {
        route_id: Some("report".into()),
        http_method: HttpMethod::Post(golem_schema::Empty {}),
        path_suffix: Vec::new(),
        query_vars: vec![QueryVariable {
            query_param_name: "q".into(),
            variable_name: "query".into(),
        }],
        header_vars: vec![HeaderVariable {
            header_name: "X-Region".into(),
            variable_name: "region".into(),
        }],
        response_headers: vec![FileResponseHeader {
            name: "X-Result".into(),
            value: "ready".into(),
        }],
        mode: Some(HttpRouteMode::DurableStreams),
        durable_streams: Some(DurableStreamRouteOptions {
            slots: Vec::new(),
            load: None,
        }),
    };
    let mut default_endpoint = endpoint.clone();
    default_endpoint.route_id = None;
    default_endpoint.mode = None;
    default_endpoint.durable_streams = None;
    for declaration in [
        CommandHttp::Endpoint(endpoint),
        CommandHttp::Endpoint(default_endpoint),
        CommandHttp::Prefix(ToolHttpPrefix {
            path_suffix: Vec::new(),
        }),
    ] {
        release.definition.commands.nodes[0].http = Some(declaration);
        let output = to_structured_output_value(crate::model::tool_release::ToolReleaseView {
            release: release.clone(),
        })
        .unwrap();
        assert!(
            COMMAND_OUTPUT_SCHEMA_VALIDATOR.is_valid(&output),
            "schema rejected {output}"
        );
        let mut invalid = output;
        invalid["release"]["definition"]["commands"]["nodes"][0]["http"]["kind"] = json!("unknown");
        assert!(!COMMAND_OUTPUT_SCHEMA_VALIDATOR.is_valid(&invalid));
    }
}

#[test]
fn cli_output_schema_validates_registered_examples() {
    let validator = &*COMMAND_OUTPUT_SCHEMA_VALIDATOR;

    for entry in STRUCTURED_OUTPUT_TEST_REGISTRY {
        for example in (entry.examples)() {
            assert!(
                validator.is_valid(&example),
                "schema should accept example for {}: {:?}",
                entry.output_type,
                validator
                    .iter_errors(&example)
                    .map(|error| error.to_string())
                    .collect::<Vec<_>>()
            );
        }
    }
}

#[test]
fn cli_output_schema_accepts_fractional_memory_billable_excess() {
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let example = arb_account_limits_result()
        .new_tree(&mut runner)
        .expect("account limits strategy should produce a value")
        .current();
    assert_eq!(
        example["monthly"]["memoryGbSeconds"]["allowOverageUsage"],
        json!(0.5)
    );

    let validator = &*COMMAND_OUTPUT_SCHEMA_VALIDATOR;
    assert!(
        validator.is_valid(&example),
        "account limits schema should accept fractional memory billable excess: {:?}",
        validator
            .iter_errors(&example)
            .map(|error| error.to_string())
            .collect::<Vec<_>>()
    );
}

proptest! {
    #[test]
    fn cli_output_schema_accepts_registered_generated_examples(value in arb_registered_output_document()) {
        let validator = &*COMMAND_OUTPUT_SCHEMA_VALIDATOR;

        prop_assert!(
            validator.is_valid(&value),
            "schema should accept generated example: {:?}",
            validator
                .iter_errors(&value)
                .map(|error| error.to_string())
                .collect::<Vec<_>>()
        );
    }
}

static COMMAND_OUTPUT_SCHEMA_VALIDATOR: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    jsonschema::options()
        .build(&load_command_output_schema())
        .expect("command output schema must be a valid JSON schema")
});

fn load_command_output_schema() -> Value {
    serde_json::from_str(crate::model::cli_output::COMMAND_OUTPUT_SCHEMA_JSON)
        .expect("embedded command output schema must parse")
}

fn schema_output_entries(schema: &Value) -> BTreeMap<String, String> {
    schema
        .get("x-golem-cli-output-types")
        .and_then(Value::as_array)
        .expect("schema must have array x-golem-cli-output-types")
        .iter()
        .map(|entry| {
            let output_type = entry
                .get("type")
                .and_then(Value::as_str)
                .expect("schema output entry must have string type")
                .to_string();
            let rust_type = entry
                .get("rustType")
                .and_then(Value::as_str)
                .expect("schema output entry must have string rustType")
                .to_string();
            (output_type, rust_type)
        })
        .collect()
}

fn schema_definitions(schema: &Value) -> &serde_json::Map<String, Value> {
    schema
        .get("definitions")
        .and_then(Value::as_object)
        .expect("schema must have object definitions")
}

fn is_discriminator_only_definition(definition: &Value) -> bool {
    definition
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|required| {
            required.len() == 1
                && required
                    .first()
                    .and_then(Value::as_str)
                    .is_some_and(|field| field == CLI_OUTPUT_TYPE_FIELD)
        })
}

fn definition_allows_additional_properties(definition: &Value) -> bool {
    definition
        .get("additionalProperties")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn registry_output_entries() -> BTreeMap<String, String> {
    STRUCTURED_OUTPUT_TEST_REGISTRY
        .iter()
        .map(|entry| (entry.output_type.to_string(), entry.rust_type.to_string()))
        .collect()
}

fn source_output_entries() -> BTreeMap<String, String> {
    SOURCE_SUMMARY
        .outputs
        .iter()
        .map(|output| (output.type_name(), output.rust_type.clone()))
        .collect()
}

static SOURCE_SUMMARY: LazyLock<SourceSummary> = LazyLock::new(collect_source_summary);

fn collect_source_summary() -> SourceSummary {
    let source_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut summary = SourceSummary::default();

    for entry in WalkDir::new(&source_root)
        .into_iter()
        .filter_entry(|entry| !is_ignored_path(entry.path()))
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "rs"))
    {
        let file_path = entry.path();
        let source = std::fs::read_to_string(file_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", file_path.display()));
        let parsed = syn::parse_file(&source)
            .unwrap_or_else(|err| panic!("failed to parse {}: {err}", file_path.display()));
        let relative_path = file_path
            .strip_prefix(Path::new(env!("CARGO_MANIFEST_DIR")))
            .unwrap_or(file_path)
            .to_path_buf();

        collect_items(&parsed.items, &relative_path, &mut summary);
    }

    summary.outputs.sort_by(|left, right| {
        left.kind
            .cmp(&right.kind)
            .then(left.rust_type.cmp(&right.rust_type))
    });

    for output in &mut summary.outputs {
        output.tuple_field_type = summary
            .tuple_field_types_by_struct
            .get(&output.rust_type)
            .cloned();
    }

    summary
}

fn is_ignored_path(path: &Path) -> bool {
    path.components().any(|component| {
        let component = component.as_os_str();
        component == "target" || component == ".git"
    })
}

fn collect_items(items: &[Item], file: &Path, summary: &mut SourceSummary) {
    for item in items {
        match item {
            Item::Struct(item) => collect_struct(item, file, summary),
            Item::Impl(item) => collect_impl(item, file, summary),
            Item::Mod(item) => {
                if let Some((_, items)) = &item.content {
                    collect_items(items, file, summary);
                }
            }
            _ => {}
        }
    }
}

fn collect_struct(item: &syn::ItemStruct, file: &Path, summary: &mut SourceSummary) {
    if let syn::Fields::Unnamed(fields) = &item.fields
        && fields.unnamed.len() == 1
        && let Some(ty) = fields
            .unnamed
            .first()
            .map(|field| field.ty.to_token_stream().to_string())
    {
        summary
            .tuple_field_types_by_struct
            .insert(item.ident.to_string(), ty);
    }

    let _ = file;
}

fn collect_impl(item: &ItemImpl, file: &Path, summary: &mut SourceSummary) {
    let Some(trait_name) = item
        .trait_
        .as_ref()
        .and_then(|(_, path, _)| path.segments.last())
        .map(|segment| segment.ident.to_string())
    else {
        return;
    };

    let Some(rust_type) = type_name(&item.self_ty) else {
        return;
    };

    if trait_name.as_str() == "StructuredOutput" {
        let mut kind = None;

        for impl_item in &item.items {
            if let ImplItem::Const(constant) = impl_item
                && constant.ident == "KIND"
            {
                kind = string_literal(&constant.expr);
            }
        }

        summary.outputs.push(OutputImpl {
            rust_type,
            kind: kind.unwrap_or_else(|| "<missing-kind>".to_string()),
            file: file.to_path_buf(),
            tuple_field_type: None,
        });
    }
}

fn type_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(path) => path
            .path
            .segments
            .last()
            .map(|segment| segment.ident.to_string()),
        _ => None,
    }
}

fn string_literal(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Lit(lit) => match &lit.lit {
            Lit::Str(value) => Some(value.value()),
            _ => None,
        },
        _ => None,
    }
}

fn is_valid_kind(kind: &str) -> bool {
    let parts = kind.split('.').collect::<Vec<_>>();

    !parts.is_empty()
        && parts.iter().all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
                && part
                    .bytes()
                    .next()
                    .is_some_and(|byte| byte.is_ascii_lowercase())
        })
}

fn is_known_non_object_type(ty: &str) -> bool {
    let compact = ty.replace(' ', "");

    if compact.starts_with("Vec<")
        || compact.starts_with("Option<")
        || compact.starts_with("HashSet<")
        || compact.starts_with("BTreeSet<")
        || compact.starts_with('[')
    {
        return true;
    }

    matches!(
        compact.as_str(),
        "String"
            | "str"
            | "&str"
            | "bool"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "usize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "isize"
            | "f32"
            | "f64"
    )
}

fn render_markdown_summary(summary: &[OutputImpl]) -> String {
    let mut output = String::new();

    output.push_str("# CLI Output Source Summary\n\n");
    output.push_str("Generated from Rust source. Review `$type` names and Rust type mappings.\n\n");

    output.push_str("## Outputs\n\n");
    output.push_str("| `$type` | Rust Type | Source |\n");
    output.push_str("|---|---|---|\n");

    for item in summary {
        output.push_str(&format!(
            "| `{}` | `{}` | `{}` |\n",
            escape_table_cell(&item.type_name()),
            escape_table_cell(&item.rust_type),
            item.file.display(),
        ));
    }

    output
}

fn escape_table_cell(value: &str) -> String {
    value.replace('|', "\\|").replace('\n', " ")
}

fn arb_registered_output_document() -> BoxedStrategy<Value> {
    let strategies = STRUCTURED_OUTPUT_TEST_REGISTRY
        .iter()
        .map(|entry| (entry.arbitrary)())
        .collect::<Vec<_>>();
    proptest::strategy::Union::new(strategies).boxed()
}

fn serialized_output<T>(strategy: impl Strategy<Value = T> + 'static) -> OutputDocumentStrategy
where
    T: StructuredOutput + 'static,
{
    strategy
        .prop_map(|output| {
            to_structured_output_value(output).expect("generated DTO should serialize")
        })
        .boxed()
}

fn empty_deployment_diff() -> golem_common::model::diff::DeploymentDiff {
    golem_common::model::diff::DeploymentDiff {
        components: BTreeMap::new(),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        mcp_imports: BTreeMap::new(),
        remote_tools: BTreeMap::new(),
        published_tools: Default::default(),
        remote_tool_middleware_deployments: BTreeMap::new(),
        published_tool_middlewares: Default::default(),
        universal_tool_middlewares_changed: false,
        tool_compatibility_mode_changed: false,
        environment_tool_middleware_bindings: BTreeMap::new(),
        agent_tool_middleware_bindings: BTreeMap::new(),
    }
}

fn arb_small_string() -> BoxedStrategy<String> {
    any::<u128>()
        .prop_map(|value| uuid::Uuid::from_u128(value).to_string())
        .boxed()
}

fn arb_uuid() -> BoxedStrategy<uuid::Uuid> {
    any::<u128>().prop_map(uuid::Uuid::from_u128).boxed()
}

fn arb_agent_id() -> BoxedStrategy<golem_common::model::AgentId> {
    (any::<u32>(), any::<u128>())
        .prop_map(|(type_tag, h)| golem_common::model::AgentId::from_parts(type_tag, h >> 38))
        .boxed()
}

/// The agent ID with the generated UUID text.
fn generated_agent_id(uuid: &str) -> golem_common::model::AgentId {
    golem_common::model::AgentId(uuid::Uuid::parse_str(uuid).expect("generated UUID should parse"))
}

fn arb_small_u64() -> BoxedStrategy<u64> {
    (0u64..1000).boxed()
}

fn arb_timestamp_string() -> BoxedStrategy<String> {
    arb_datetime().prop_map(|value| value.to_string()).boxed()
}

fn arb_timestamp() -> BoxedStrategy<golem_common::model::Timestamp> {
    arb_timestamp_string()
        .prop_map(|value| value.parse().expect("generated timestamp should parse"))
        .boxed()
}

fn arb_url_string() -> BoxedStrategy<String> {
    arb_small_string()
        .prop_map(|path| format!("https://example.com/{path}"))
        .boxed()
}

fn arb_datetime() -> BoxedStrategy<JiffTimestamp> {
    (0i64..4_102_444_800i64)
        .prop_map(|seconds| {
            JiffTimestamp::new(seconds, 0).expect("generated timestamp should be in range")
        })
        .boxed()
}

fn fixed_datetime() -> JiffTimestamp {
    JiffTimestamp::UNIX_EPOCH
}

fn arb_hash() -> BoxedStrategy<golem_common::model::diff::Hash> {
    any::<u128>()
        .prop_map(|value| golem_common::model::diff::Hash::new(blake3::hash(&value.to_le_bytes())))
        .boxed()
}

fn arb_agent_status() -> BoxedStrategy<golem_common::model::AgentStatus> {
    prop_oneof![
        Just(golem_common::model::AgentStatus::Running),
        Just(golem_common::model::AgentStatus::Idle),
        Just(golem_common::model::AgentStatus::Suspended),
        Just(golem_common::model::AgentStatus::Interrupted),
        Just(golem_common::model::AgentStatus::Retrying),
        Just(golem_common::model::AgentStatus::Failed),
        Just(golem_common::model::AgentStatus::Exited),
        Just(golem_common::model::AgentStatus::Sandboxed),
    ]
    .boxed()
}

fn sample_public_oplog_entries() -> Vec<golem_common::model::oplog::PublicOplogEntry> {
    use golem_common::base_model::durable_stream::StreamConsumerObservation;
    use golem_common::base_model::oplog::attachment::{
        AcceptedAttachmentWriteEnd, ToolAttachmentId, ToolAttachmentReadObservation,
        ToolAttachmentReadOutcome, ToolAttachmentSlot,
    };
    use golem_common::base_model::retry_policy::{
        ApiImmediatePolicy, ApiPredicate, ApiPredicateTrue, ApiRetryPolicy,
    };
    use golem_common::model::component::PluginInstallationId;
    use golem_common::model::component::{ComponentRevision, PluginPriority};
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::invocation_context::{SpanId, TraceId};
    use golem_common::model::oplog::public_oplog_entry::*;
    use golem_common::model::oplog::*;
    use golem_common::model::regions::OplogRegion;
    use golem_common::model::{AgentId, InvocationId, Timestamp};
    use golem_common::schema::{
        IntoTypedSchemaValue, SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue,
    };
    use golem_schema::Empty;
    use std::iter::FromIterator;
    use uuid::Uuid;

    fn timestamp() -> Timestamp {
        Timestamp::from(0)
    }

    fn span_id(value: &str) -> SpanId {
        SpanId::from_string(value).unwrap()
    }

    fn trace_id(value: &str) -> TraceId {
        TraceId::from_string(value).unwrap()
    }

    fn span_attribute(key: &str, value: &str) -> PublicAttribute {
        PublicAttribute {
            key: key.to_string(),
            value: PublicAttributeValue::String(StringAttributeValue {
                value: value.to_string(),
            }),
        }
    }

    fn agent_id(h: u128) -> AgentId {
        AgentId::from_parts(7, h)
    }

    fn plugin(priority: i32) -> PluginInstallationDescription {
        PluginInstallationDescription {
            installation_id: PluginInstallationId::new(),
            installation_name: format!("generated-installation-{priority}"),
            plugin_priority: PluginPriority(priority),
            plugin_name: "generated-plugin".to_string(),
            plugin_version: "1.0.0".to_string(),
            parameters: BTreeMap::from_iter([("key".to_string(), "value".to_string())]),
        }
    }

    fn typed_string_value(value: &str) -> TypedSchemaValue {
        TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::string()),
            SchemaValue::String(value.to_string()),
        )
    }

    fn typed_u64_list_value(values: Vec<u64>) -> TypedSchemaValue {
        TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::list(SchemaType::u64())),
            SchemaValue::List {
                elements: values.into_iter().map(SchemaValue::U64).collect(),
            },
        )
    }

    fn span_context() -> Vec<Vec<PublicSpanData>> {
        vec![vec![PublicSpanData::LocalSpan(PublicLocalSpanData {
            span_id: SpanId::generate(),
            start: timestamp(),
            parent_id: None,
            linked_context: Some(1),
            attributes: vec![PublicAttribute {
                key: "component".to_string(),
                value: PublicAttributeValue::String(StringAttributeValue {
                    value: "generated".to_string(),
                }),
            }],
            inherited: true,
        })]]
    }

    fn method_invocation() -> PublicAgentInvocation {
        PublicAgentInvocation::AgentMethodInvocation(AgentMethodInvocationParameters {
            invocation_id: InvocationId(Uuid::from_u128(2)),
            method_name: "generated-method".to_string(),
            function_input: typed_string_value("input"),
            trace_id: TraceId::generate(),
            trace_states: vec!["trace-state".to_string()],
            invocation_context: span_context(),
            caller: relayed_caller(),
        })
    }

    /// A user with claims at the root, an agent as the immediate caller, and two tokens.
    fn relayed_caller() -> golem_common::model::caller::PublicCaller {
        use golem_common::model::caller::{
            Pair, PublicAgentPrincipal, PublicCaller, PublicPrincipal, PublicTokenProvenance,
            PublicUserPrincipal,
        };
        PublicCaller {
            original: PublicPrincipal::User(PublicUserPrincipal {
                pair: Pair::new("http://test-idp.com", "bob"),
                authenticated_at: timestamp(),
                // The members are in the order of their names, as a reader writes them again.
                claims: Some(
                    golem_common::model::caller::PublicClaims::from_json(
                        r#"{"groups":["auditors"],"sub":"bob"}"#.to_string(),
                    )
                    .unwrap(),
                ),
            }),
            immediate: PublicPrincipal::Agent(PublicAgentPrincipal {
                pair: Pair::new("https://golem.example", "agent:relay"),
                agent_id: golem_common::model::AgentId::from_parts(7, 0xc0),
                agent_type: "Relay".to_string(),
                environment_id: golem_common::model::environment::EnvironmentId(Uuid::from_u128(
                    0xe0,
                )),
            }),
            tokens: vec![
                PublicTokenProvenance {
                    id: Uuid::from_u128(0x70c1),
                    maker: Some(Pair::new("https://golem.example", "account:1")),
                },
                PublicTokenProvenance {
                    id: Uuid::from_u128(0x70c2),
                    maker: None,
                },
            ],
        }
    }

    /// An account in both roles, without claims.
    fn account_caller() -> golem_common::model::caller::PublicCaller {
        use golem_common::model::caller::{
            AccountAuthentication, Pair, PublicAccountPrincipal, PublicCaller, PublicPrincipal,
        };
        let account = PublicPrincipal::Account(PublicAccountPrincipal {
            pair: Pair::new("https://golem.example", "account:acc0"),
            account_id: golem_common::model::account::AccountId(Uuid::from_u128(0xacc0)),
            authentication: AccountAuthentication::ApiToken,
        });
        PublicCaller {
            original: account.clone(),
            immediate: account,
            tokens: Vec::new(),
        }
    }

    /// A tool at the root and an anonymous immediate caller, to cover the other kinds.
    fn tool_caller() -> golem_common::model::caller::PublicCaller {
        use golem_common::model::caller::{
            Pair, PublicCaller, PublicPrincipal, PublicToolPrincipal,
        };
        PublicCaller {
            original: PublicPrincipal::Tool(PublicToolPrincipal {
                pair: Pair::new("https://golem.example", "tool:env/grep"),
                environment_id: golem_common::model::environment::EnvironmentId(Uuid::from_u128(
                    0xe0,
                )),
                tool_name: "grep".to_string(),
            }),
            immediate: PublicPrincipal::Anonymous(golem_schema::Empty {}),
            tokens: Vec::new(),
        }
    }

    fn raw_snapshot() -> PublicSnapshotData {
        PublicSnapshotData::Raw(RawSnapshotData {
            data: vec![1, 2, 3],
            mime_type: "application/octet-stream".to_string(),
        })
    }

    fn json_snapshot() -> PublicSnapshotData {
        PublicSnapshotData::Json(JsonSnapshotData {
            data: json!({ "counter": 42 }),
        })
    }

    fn multipart_snapshot() -> PublicSnapshotData {
        PublicSnapshotData::Multipart(MultipartSnapshotData {
            mime_type: "multipart/mixed; boundary=generated".to_string(),
            parts: vec![
                MultipartSnapshotPart {
                    name: "state".to_string(),
                    content_type: "application/json".to_string(),
                    data: MultipartPartData::Json(JsonSnapshotData {
                        data: json!({ "state": "ok" }),
                    }),
                },
                MultipartSnapshotPart {
                    name: "bytes".to_string(),
                    content_type: "application/octet-stream".to_string(),
                    data: MultipartPartData::Raw(RawSnapshotData {
                        data: vec![4, 5, 6],
                        mime_type: "application/octet-stream".to_string(),
                    }),
                },
            ],
        })
    }

    let retry_policy_state = PublicRetryPolicyState::AndThen(PublicRetryPolicyStateAndThen {
        left: Box::new(PublicRetryPolicyState::Counter(
            PublicRetryPolicyStateCounter { count: 2 },
        )),
        right: Box::new(PublicRetryPolicyState::Terminal(Empty {})),
        on_right: true,
    });

    let retry_policy = PublicNamedRetryPolicy {
        name: "generated-retry".to_string(),
        priority: 10,
        predicate: ApiPredicate::True(ApiPredicateTrue {}),
        policy: ApiRetryPolicy::Immediate(ApiImmediatePolicy {}),
    };

    let attachment_read = ToolAttachmentReadObservation {
        attachment: ToolAttachmentId {
            creation_start: OplogIndex::from_u64(1),
            slot: ToolAttachmentSlot::Stdout,
        },
        logical_invocation: InvocationId(Uuid::from_u128(4)),
        observation: StreamConsumerObservation::Guest {
            parent_start_index: Some(OplogIndex::from_u64(4)),
            invocation: None,
        },
        ordinal: 0,
        read_attempt_ordinal: 2,
        outcome: ToolAttachmentReadOutcome::RawBytes {
            end: AcceptedAttachmentWriteEnd(OplogIndex::from_u64(3)),
            offset: 0,
            length: 3,
        },
        reobserves: None,
    };
    let attachment_reobservation = ToolAttachmentReadObservation {
        observation: StreamConsumerObservation::Guest {
            parent_start_index: Some(OplogIndex::from_u64(6)),
            invocation: None,
        },
        read_attempt_ordinal: 1,
        reobserves: Some(OplogIndex::from_u64(5)),
        ..attachment_read.clone()
    };

    let mut entries = vec![
        PublicOplogEntry::ToolAttachmentControl(ToolAttachmentControlParams {
            timestamp: timestamp(),
            attachment: attachment_read
                .attachment
                .into_typed_schema_value()
                .unwrap(),
            transition:
                golem_common::base_model::oplog::attachment::ToolAttachmentControl::ReaderDiscarded
                    .into_typed_schema_value()
                    .unwrap(),
        }),
        PublicOplogEntry::ToolAttachmentRead(ToolAttachmentReadParams {
            timestamp: timestamp(),
            observation: attachment_read.into_typed_schema_value().unwrap(),
            payload: Some(vec![7, 8, 9]),
        }),
        PublicOplogEntry::ToolAttachmentRead(ToolAttachmentReadParams {
            timestamp: timestamp(),
            observation: attachment_reobservation.into_typed_schema_value().unwrap(),
            payload: None,
        }),
        PublicOplogEntry::Create(CreateParams {
            timestamp: timestamp(),
            agent_id: agent_id(1),
            agent_type_name: Some(golem_common::model::agent::AgentTypeName(
                "GeneratedAgent".to_string(),
            )),
            owner_kind: golem_common::model::agent::OwnerKind::ComponentAgent,
            agent_mode: golem_common::model::agent::AgentMode::Durable,
            component_revision: ComponentRevision::new(1).unwrap(),
            env: BTreeMap::from_iter([("ENV".to_string(), "value".to_string())]),
            created_by: golem_common::model::account::AccountId::new(),
            local_agent_config: vec![PublicTypedAgentConfigEntry {
                path: vec!["config".to_string()],
                value: typed_string_value("configured"),
            }],
            environment_id: EnvironmentId::new(),
            parent: Some(agent_id(2)),
            component_size: 10,
            initial_total_linear_memory_size: 20,
            initial_active_plugins: BTreeSet::from_iter([plugin(0)]),
            instance_id: Uuid::parse_str("33a5c8d4-f05e-4e23-b982-f4d413e181cb").unwrap(),
            never_live: true,
            standalone_tool: None,
        }),
        PublicOplogEntry::Start(StartParams {
            timestamp: timestamp(),
            parent_start_index: Some(OplogIndex::from_u64(1)),
            function_name: "wasi:keyvalue/store.{get}".to_string(),
            invocation_id: Some(DurableInvocationId::new(OplogIndex::from_u64(1), 3)),
            observational_owner: Some(OplogIndex::from_u64(2)),
            request: Some(typed_string_value("request")),
            durable_function_type: PublicDurableFunctionType::WriteRemote(Empty {}),
            span_started: Some(PublicSpanStarted {
                span_id: span_id("0000000000000001"),
                trace_id: trace_id("00000000000000000000000000000002"),
                trace_states: vec!["vendor=started".to_string()],
                parent_span_id: Some(span_id("0000000000000003")),
                links: vec![PublicSpanLink {
                    trace_id: trace_id("00000000000000000000000000000004"),
                    span_id: span_id("0000000000000005"),
                    trace_states: vec!["vendor=linked".to_string()],
                }],
                started_at: timestamp(),
                attributes: vec![span_attribute("span.start", "recorded")],
                kind: PublicSpanKind::Client,
            }),
            denial: Some("access denied".to_string()),
        }),
        PublicOplogEntry::End(EndParams {
            timestamp: timestamp(),
            start_index: OplogIndex::from_u64(1),
            response: Some(typed_u64_list_value(vec![1])),
            forced_commit: false,
            span_finished: Some(PublicSpanFinished {
                span_id: span_id("0000000000000001"),
                finished_at: timestamp(),
                outcome: PublicSpanOutcome::Failed,
            }),
            span_attributes: Some(PublicSpanAttributes {
                span_id: span_id("0000000000000001"),
                attributes: vec![span_attribute("span.end", "recorded")],
            }),
        }),
        PublicOplogEntry::Cancelled(CancelledParams {
            timestamp: timestamp(),
            start_index: OplogIndex::from_u64(2),
            partial: Some(typed_string_value("partial")),
            span_finished: Some(PublicSpanFinished {
                span_id: span_id("0000000000000006"),
                finished_at: timestamp(),
                outcome: PublicSpanOutcome::Cancelled,
            }),
        }),
        PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
            ancestors: Default::default(),
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(5)),
            invocation: method_invocation(),
            wallet_pin: PublicInvocationWalletPin {
                wallet_token: WalletVersionToken {
                    wallet_id_hash: [0; 32],
                    generation: 1,
                },
                scope_card_id: None,
            },
        }),
        PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(5)),
            result: PublicAgentInvocationResult::AgentMethod(AgentInvocationOutputParameters {
                output: typed_string_value("output"),
            }),
            method_name: Some("generated-method".to_string()),
            consumed_fuel: 100,
            component_revision: ComponentRevision::new(1).unwrap(),
            awaits_settlement: true,
        }),
        PublicOplogEntry::Suspend(SuspendParams {
            timestamp: timestamp(),
        }),
        PublicOplogEntry::Error(ErrorParams {
            timestamp: timestamp(),
            kind: OplogErrorKind::Invocation,
            invocation_id: Some(InvocationId(Uuid::from_u128(6))),
            error: "generated error".to_string(),
            retry_from: OplogIndex::INITIAL,
            retry_policy_state: Some(retry_policy_state),
            retry_at: Some(timestamp()),
            retrying_start_index: Some(OplogIndex::from_u64(4)),
        }),
        PublicOplogEntry::AgentInvocationFailed(AgentInvocationFailedParams {
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(7)),
            error: "method error".to_string(),
            start_index: OplogIndex::from_u64(2),
            awaits_settlement: false,
        }),
        PublicOplogEntry::AgentInvocationSettled(AgentInvocationSettledParams {
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(7)),
            consumed_fuel: 23,
        }),
        PublicOplogEntry::FilesystemOrderingPoint(FilesystemOrderingPointParams {
            timestamp: timestamp(),
            anchor: OplogIndex::from_u64(3),
            point: 1,
        }),
        PublicOplogEntry::InvocationCancelRequested(InvocationCancelRequestedParams {
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(7)),
            entity_parent_start_index: Some(OplogIndex::from_u64(3)),
        }),
        PublicOplogEntry::InvocationCancelDelivered(InvocationCancelDeliveredParams {
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(7)),
        }),
        PublicOplogEntry::AwaitedRpc(AwaitedRpcParams {
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(7)),
            record_kind: "bound".to_string(),
        }),
        PublicOplogEntry::RecoverySucceeded(RecoverySucceededParams {
            timestamp: timestamp(),
        }),
        PublicOplogEntry::Interrupted(InterruptedParams {
            timestamp: timestamp(),
        }),
        PublicOplogEntry::Exited(ExitedParams {
            timestamp: timestamp(),
        }),
        PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
            ancestors: Default::default(),
            timestamp: timestamp(),
            not_before: Some(timestamp()),
            invocation: PublicAgentInvocation::AgentInitialization(AgentInitializationParameters {
                invocation_id: InvocationId(Uuid::from_u128(1)),
                constructor_parameters: typed_string_value("constructor"),
                trace_id: TraceId::generate(),
                trace_states: vec![],
                invocation_context: span_context(),
                caller: account_caller(),
            }),
        }),
        PublicOplogEntry::PendingUpdate(PendingUpdateParams {
            timestamp: timestamp(),
            target_revision: ComponentRevision::new(2).unwrap(),
            update_attempt_index: OplogIndex::from_u64(17),
            description: PublicUpdateDescription::SnapshotBased(SnapshotBasedUpdateParameters {
                payload: vec![7, 8, 9],
                mime_type: "application/octet-stream".to_string(),
                filesystem_snapshot: Some("u-8e1a7f2c-4d3b-4e5f-9a6b-7c8d9e0f1a2b".to_string()),
            }),
            requester: relayed_caller(),
        }),
        PublicOplogEntry::PendingUpdate(PendingUpdateParams {
            timestamp: timestamp(),
            target_revision: ComponentRevision::new(2).unwrap(),
            update_attempt_index: OplogIndex::from_u64(18),
            description: PublicUpdateDescription::Automatic(Empty {}),
            requester: account_caller(),
        }),
        PublicOplogEntry::PendingUpdate(PendingUpdateParams {
            timestamp: timestamp(),
            target_revision: ComponentRevision::new(2).unwrap(),
            update_attempt_index: OplogIndex::from_u64(19),
            description: PublicUpdateDescription::SnapshotAssistedAutomatic(
                SnapshotAssistedAutomaticUpdateParameters {},
            ),
            requester: tool_caller(),
        }),
        PublicOplogEntry::SuccessfulUpdate(SuccessfulUpdateParams {
            timestamp: timestamp(),
            target_revision: ComponentRevision::new(2).unwrap(),
            new_component_size: 30,
            new_active_plugins: BTreeSet::from_iter([plugin(1)]),
            snapshot_assisted_details: Some(PublicSnapshotAssistedUpdateDetails {
                pending_update_index: OplogIndex::from_u64(3),
                source_component_revision: ComponentRevision::new(1).unwrap(),
                source_revision_start_index: OplogIndex::INITIAL,
                snapshot_index: OplogIndex::from_u64(2),
            }),
            bootstrap: Some(OplogRegion {
                start: OplogIndex::from_u64(3),
                end: OplogIndex::from_u64(7),
            }),
        }),
        PublicOplogEntry::FailedUpdate(FailedUpdateParams {
            timestamp: timestamp(),
            target_revision: ComponentRevision::new(3).unwrap(),
            details: None,
            update_attempt_index: Some(OplogIndex::from_u64(20)),
            snapshot_assisted_details: None,
            failure_class: golem_common::model::oplog::UpdateFailureClass::TargetRejected,
            divergence: None,
        }),
        PublicOplogEntry::FailedUpdate(FailedUpdateParams {
            timestamp: timestamp(),
            target_revision: ComponentRevision::new(3).unwrap(),
            details: Some("load failed".to_string()),
            update_attempt_index: Some(OplogIndex::from_u64(21)),
            snapshot_assisted_details: Some(
                golem_common::model::oplog::PublicFailedSnapshotAssistedUpdateDetails {
                    pending_update_index: OplogIndex::from_u64(21),
                    source_component_revision: ComponentRevision::new(2).unwrap(),
                    source_revision_start_index: OplogIndex::INITIAL,
                    snapshot_index: OplogIndex::from_u64(19),
                },
            ),
            failure_class: golem_common::model::oplog::UpdateFailureClass::Divergence,
            divergence: Some(Box::new(golem_common::model::oplog::ReplayDivergence {
                oplog_index: OplogIndex::from_u64(22),
                expected: golem_common::model::oplog::ReplayStep::HostCall(
                    golem_common::model::oplog::ReplayHostCall {
                        function_name: "golem::api::generate_idempotency_key".to_string(),
                        durable_function_type:
                            golem_common::model::oplog::PublicDurableFunctionType::ReadLocal(
                                golem_schema::Empty {},
                            ),
                        parent_start_index: None,
                        invocation_id: None,
                        observational_owner: None,
                        carries_request: false,
                        request: None,
                    },
                ),
                actual: golem_common::model::oplog::ReplayStep::HostCall(
                    golem_common::model::oplog::ReplayHostCall {
                        function_name: "golem::api::get_oplog_index".to_string(),
                        durable_function_type:
                            golem_common::model::oplog::PublicDurableFunctionType::ReadLocal(
                                golem_schema::Empty {},
                            ),
                        parent_start_index: Some(OplogIndex::from_u64(20)),
                        invocation_id: Some(golem_common::model::oplog::DurableInvocationId {
                            anchor: OplogIndex::from_u64(20),
                            ordinal: 1,
                        }),
                        observational_owner: Some(OplogIndex::from_u64(20)),
                        carries_request: true,
                        request: None,
                    },
                ),
                mismatched: vec![
                    golem_common::model::oplog::StartIdentityField::FunctionName,
                    golem_common::model::oplog::StartIdentityField::InvocationId,
                    golem_common::model::oplog::StartIdentityField::ObservationalOwner,
                    golem_common::model::oplog::StartIdentityField::RequestPresence,
                    golem_common::model::oplog::StartIdentityField::Parent,
                ],
                replay_start: Some(golem_common::model::oplog::ReplayStart::snapshot(
                    OplogIndex::from_u64(19),
                    vec![OplogIndex::from_u64(23)],
                )),
            })),
        }),
        PublicOplogEntry::FailedUpdate(FailedUpdateParams {
            timestamp: timestamp(),
            target_revision: ComponentRevision::new(4).unwrap(),
            details: None,
            snapshot_assisted_details: None,
            update_attempt_index: None,
            failure_class: golem_common::model::oplog::UpdateFailureClass::TargetTrap,
            divergence: Some(Box::new(golem_common::model::oplog::ReplayDivergence {
                oplog_index: OplogIndex::from_u64(23),
                expected: golem_common::model::oplog::ReplayStep::invocation_end(),
                actual: golem_common::model::oplog::ReplayStep::described("a pending invocation"),
                mismatched: vec![],
                replay_start: Some(golem_common::model::oplog::ReplayStart::full_replay(vec![
                    OplogIndex::from_u64(17),
                    OplogIndex::from_u64(19),
                ])),
            })),
        }),
        PublicOplogEntry::GrowMemory(GrowMemoryParams {
            timestamp: timestamp(),
            delta: 64,
        }),
        PublicOplogEntry::MemorySizeReconciled(MemorySizeReconciledParams {
            timestamp: timestamp(),
            bytes: 41,
        }),
        PublicOplogEntry::CreateResource(CreateResourceParams {
            timestamp: timestamp(),
            id: AgentResourceId(1),
            name: "resource".to_string(),
            owner: "owner".to_string(),
        }),
        PublicOplogEntry::DropResource(DropResourceParams {
            timestamp: timestamp(),
            id: AgentResourceId(1),
            name: "resource".to_string(),
            owner: "owner".to_string(),
        }),
        PublicOplogEntry::Log(LogParams {
            timestamp: timestamp(),
            invocation_id: Some(InvocationId(Uuid::from_u128(7))),
            level: LogLevel::Info,
            context: "generated".to_string(),
            message: "message".to_string(),
            trace_context: Some(LogTraceContext {
                trace_id: TraceId::from_string("00112233445566778899aabbccddeeff").unwrap(),
                span_id: SpanId::from_string("0123456789abcdef").unwrap(),
            }),
        }),
        PublicOplogEntry::Restart(RestartParams {
            timestamp: timestamp(),
        }),
        PublicOplogEntry::Resumed(ResumedParams {
            timestamp: timestamp(),
            requester: Some(account_caller()),
        }),
        PublicOplogEntry::ActivatePlugin(ActivatePluginParams {
            timestamp: timestamp(),
            plugin: plugin(2),
            requester: account_caller(),
        }),
        PublicOplogEntry::DeactivatePlugin(DeactivatePluginParams {
            timestamp: timestamp(),
            plugin: plugin(3),
            requester: relayed_caller(),
        }),
        PublicOplogEntry::Revert(RevertParams {
            timestamp: timestamp(),
            dropped_region: OplogRegion {
                start: OplogIndex::from_u64(5),
                end: OplogIndex::from_u64(10),
            },
            restored_revision: ComponentRevision::new(3).unwrap(),
            requester: account_caller(),
        }),
        PublicOplogEntry::SimulatedCrash(
            golem_common::model::oplog::public_oplog_entry::SimulatedCrashParams {
                timestamp: timestamp(),
                requester: relayed_caller(),
            },
        ),
        PublicOplogEntry::ResumeRequested(
            golem_common::model::oplog::public_oplog_entry::ResumeRequestedParams {
                timestamp: timestamp(),
                requester: relayed_caller(),
            },
        ),
        PublicOplogEntry::CancelPendingInvocation(CancelPendingInvocationParams {
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(8)),
            requester: Some(tool_caller()),
            removal_reason: None,
        }),
        PublicOplogEntry::CancelPendingInvocation(CancelPendingInvocationParams {
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(7)),
            requester: None,
            removal_reason: None,
        }),
        PublicOplogEntry::CancelPendingInvocation(CancelPendingInvocationParams {
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(8)),
            requester: None,
            removal_reason: Some(
                golem_common::base_model::webhook::PendingInvocationRemovalReason::Failed,
            ),
        }),
        PublicOplogEntry::BeginRemoteTransaction(BeginRemoteTransactionParams {
            timestamp: timestamp(),
            transaction_id: golem_common::model::TransactionId::new("txn-1".to_string()),
        }),
        PublicOplogEntry::PreCommitRemoteTransaction(PreCommitRemoteTransactionParams {
            timestamp: timestamp(),
            begin_index: OplogIndex::from_u64(11),
        }),
        PublicOplogEntry::PreRollbackRemoteTransaction(PreRollbackRemoteTransactionParams {
            timestamp: timestamp(),
            begin_index: OplogIndex::from_u64(11),
        }),
        PublicOplogEntry::CommittedRemoteTransaction(CommittedRemoteTransactionParams {
            timestamp: timestamp(),
            begin_index: OplogIndex::from_u64(11),
        }),
        PublicOplogEntry::RolledBackRemoteTransaction(RolledBackRemoteTransactionParams {
            timestamp: timestamp(),
            begin_index: OplogIndex::from_u64(11),
        }),
        PublicOplogEntry::Snapshot(SnapshotParams {
            timestamp: timestamp(),
            data: raw_snapshot(),
            filesystem_snapshot: Some("p-3f2a1b0c-9d8e-4f7a-b6c5-d4e3f2a1b0c9".to_string()),
            bootstrap: Some(OplogRegion {
                start: OplogIndex::from_u64(3),
                end: OplogIndex::from_u64(7),
            }),
        }),
        PublicOplogEntry::Snapshot(SnapshotParams {
            timestamp: timestamp(),
            data: json_snapshot(),
            filesystem_snapshot: None,
            bootstrap: None,
        }),
        PublicOplogEntry::Snapshot(SnapshotParams {
            timestamp: timestamp(),
            data: multipart_snapshot(),
            filesystem_snapshot: None,
            bootstrap: None,
        }),
        PublicOplogEntry::SnapshotConfirmed(SnapshotConfirmedParams {
            timestamp: timestamp(),
            filesystem_snapshot: "p-3f2a1b0c-9d8e-4f7a-b6c5-d4e3f2a1b0c9".to_string(),
        }),
        PublicOplogEntry::PeriodicSnapshotRejections(PeriodicSnapshotRejectionsParams {
            timestamp: timestamp(),
            indexes: vec![OplogIndex::from_u64(3), OplogIndex::from_u64(5)],
        }),
        PublicOplogEntry::SpanClosed(SpanClosedParams {
            timestamp: timestamp(),
            resource_start_index: Some(OplogIndex::from_u64(12)),
            span_finished: PublicSpanFinished {
                span_id: span_id("0000000000000003"),
                finished_at: timestamp(),
                outcome: PublicSpanOutcome::Completed,
            },
        }),
        PublicOplogEntry::RpcWaiterRegistered(RpcWaiterRegisteredParams {
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(9)),
            waiter_agent_id: agent_id(5),
            waiter_environment_id: EnvironmentId(Uuid::from_u128(10)),
            waiter_fingerprint: golem_common::model::AgentFingerprint(Uuid::from_u128(11)),
        }),
        PublicOplogEntry::RpcWaitersWoken(RpcWaitersWokenParams {
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(9)),
        }),
        PublicOplogEntry::OplogProcessorCheckpoint(OplogProcessorCheckpointParams {
            timestamp: timestamp(),
            plugin: plugin(4),
            source_component_revision: ComponentRevision::INITIAL,
            target_agent_id: agent_id(3),
            confirmed_up_to: OplogIndex::from_u64(20),
            sending_up_to: OplogIndex::from_u64(21),
            last_batch_start: OplogIndex::from_u64(19),
        }),
        PublicOplogEntry::SecretStandInCreated(SecretStandInCreatedParams {
            timestamp: timestamp(),
            secret: "‹secret service.token›".to_string(),
        }),
        PublicOplogEntry::WebhookCreated(WebhookCreatedParams {
            timestamp: timestamp(),
            number: 3,
            kind: golem_common::base_model::webhook::WebhookKind::OneShot,
            options: golem_common::base_model::webhook::WebhookOptions {
                methods: vec!["POST".to_string()],
                max_body_bytes: 65_536,
                buffered_count: 1,
            },
            creation_card_id: Some(golem_common::model::card::CardId(Uuid::from_u128(31))),
        }),
        PublicOplogEntry::PromiseCreated(PromiseCreatedParams {
            timestamp: timestamp(),
            number: 4,
            schema: golem_common::schema::SchemaGraph::anonymous(
                golem_common::schema::SchemaType::string(),
            ),
            creating_invocation_id: InvocationId(Uuid::from_u128(32)),
            creation_card_id: None,
        }),
        PublicOplogEntry::ToolResultContract(ToolResultContractParams {
            timestamp: timestamp(),
            result: Some(golem_common::schema::SchemaGraph::anonymous(
                golem_common::schema::SchemaType::string(),
            )),
        }),
        PublicOplogEntry::WebhookClosed(WebhookClosedParams {
            timestamp: timestamp(),
            number: 3,
        }),
        PublicOplogEntry::PromiseCompleted(PromiseCompletedParams {
            timestamp: timestamp(),
            number: 4,
            value: golem_common::schema::TypedSchemaValue::new(
                golem_common::schema::SchemaGraph::anonymous(
                    golem_common::schema::SchemaType::string(),
                ),
                golem_common::schema::SchemaValue::String("done".to_string()),
            ),
        }),
        PublicOplogEntry::WebhookGate(WebhookGateParams {
            timestamp: timestamp(),
            number: 3,
            open: false,
        }),
        PublicOplogEntry::SetRetryPolicy(SetRetryPolicyParams {
            timestamp: timestamp(),
            invocation_id: Some(DurableInvocationId::new(OplogIndex::from_u64(1), 2)),
            policy: retry_policy,
        }),
        PublicOplogEntry::RemoveRetryPolicy(RemoveRetryPolicyParams {
            timestamp: timestamp(),
            invocation_id: None,
            name: "generated-retry".to_string(),
        }),
        PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(5)),
            result: PublicAgentInvocationResult::SaveSnapshot(SaveSnapshotResultParameters {
                snapshot: json_snapshot(),
            }),
            method_name: Some("generated-method".to_string()),
            consumed_fuel: 101,
            component_revision: ComponentRevision::new(4).unwrap(),
            awaits_settlement: true,
        }),
        PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
            ancestors: Default::default(),
            timestamp: timestamp(),
            not_before: None,
            invocation: PublicAgentInvocation::LoadSnapshot(LoadSnapshotParameters {
                snapshot: multipart_snapshot(),
                caller: tool_caller(),
            }),
        }),
        PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
            ancestors: Default::default(),
            timestamp: timestamp(),
            not_before: None,
            invocation: PublicAgentInvocation::SaveSnapshot(
                golem_common::model::oplog::SaveSnapshotParameters {
                    caller: account_caller(),
                },
            ),
        }),
        PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
            ancestors: Default::default(),
            timestamp: timestamp(),
            not_before: None,
            invocation: PublicAgentInvocation::ProcessOplogEntries(ProcessOplogEntriesParameters {
                invocation_id: InvocationId(Uuid::from_u128(3)),
                caller: account_caller(),
            }),
        }),
        PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
            ancestors: Default::default(),
            timestamp: timestamp(),
            not_before: None,
            invocation: PublicAgentInvocation::ManualUpdate(ManualUpdateParameters {
                target_revision: ComponentRevision::new(5).unwrap(),
                requester: account_caller(),
            }),
        }),
        PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
            ancestors: Default::default(),
            timestamp: timestamp(),
            not_before: None,
            invocation: PublicAgentInvocation::WebhookDelivery(
                golem_common::model::oplog::WebhookDeliveryParameters {
                    invocation_id: InvocationId(Uuid::from_u128(33)),
                    webhook_number: 3,
                    accepted_at: timestamp(),
                    request: golem_common::base_model::webhook::WebhookRequest {
                        method: "POST".to_string(),
                        headers: vec![golem_common::base_model::webhook::WebhookHeader {
                            name: "x-signature".to_string(),
                            value: vec![0, 255],
                        }],
                        body: b"{}".to_vec(),
                    },
                    caller: account_caller(),
                },
            ),
        }),
        PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(5)),
            result: PublicAgentInvocationResult::LoadSnapshot(FallibleResultParameters {
                error: Some("load failed".to_string()),
            }),
            method_name: Some("generated-method".to_string()),
            consumed_fuel: 102,
            component_revision: ComponentRevision::new(5).unwrap(),
            awaits_settlement: false,
        }),
        PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(5)),
            result: PublicAgentInvocationResult::ProcessOplogEntries(
                ProcessOplogEntriesResultParameters { error: None },
            ),
            method_name: Some("generated-method".to_string()),
            consumed_fuel: 103,
            component_revision: ComponentRevision::new(6).unwrap(),
            awaits_settlement: true,
        }),
        PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
            timestamp: timestamp(),
            invocation_id: InvocationId(Uuid::from_u128(5)),
            result: PublicAgentInvocationResult::ManualUpdate(Empty {}),
            method_name: Some("generated-method".to_string()),
            consumed_fuel: 104,
            component_revision: ComponentRevision::new(7).unwrap(),
            awaits_settlement: false,
        }),
        PublicOplogEntry::PendingUpdate(PendingUpdateParams {
            timestamp: timestamp(),
            target_revision: ComponentRevision::new(8).unwrap(),
            update_attempt_index: OplogIndex::from_u64(21),
            description: PublicUpdateDescription::Automatic(Empty {}),
            requester: account_caller(),
        }),
    ];
    let create = entries
        .iter()
        .find_map(|entry| match entry {
            PublicOplogEntry::Create(parameters) => Some(parameters.clone()),
            _ => None,
        })
        .unwrap();
    {
        let owner_kind = golem_common::model::agent::OwnerKind::OplogProcessor;
        entries.push(PublicOplogEntry::Create(CreateParams {
            owner_kind,
            ..create.clone()
        }));
    }
    entries.push(PublicOplogEntry::Create(CreateParams {
        owner_kind: golem_common::model::agent::OwnerKind::StandaloneTool,
        agent_type_name: None,
        standalone_tool: Some(golem_common::model::oplog::PublicStandaloneToolInvocation {
            tool_name: golem_common::model::tool::ToolName::try_from("weather").unwrap(),
            command_path: vec!["forecast".to_string()],
            invocation_id: InvocationId(Uuid::from_u128(4)),
            caller: account_caller(),
        }),
        ..create
    }));
    entries
}

fn arb_build_result() -> OutputDocumentStrategy {
    use crate::model::app::{BuildComponentSize, BuildPreset, BuildResult};
    use golem_common::model::component::ComponentName;

    let preset = prop::collection::vec(
        ("[a-z-]{1,12}", prop::collection::vec("[a-z-]{1,12}", 1..4))
            .prop_map(|(layer, selections)| BuildPreset { layer, selections }),
        0..4,
    );
    let component = (
        "[a-z]{1,8}:[a-z]{1,8}",
        preset,
        any::<u64>(),
        prop::option::of(any::<u64>()),
        prop_oneof![Just(None), Just(Some(0)), any::<i64>().prop_map(Some)],
    )
        .prop_map(
            |(name, preset, raw_bytes, gzip_bytes, delta_bytes)| BuildComponentSize {
                component_name: ComponentName(name),
                preset,
                raw_bytes,
                gzip_bytes,
                delta_bytes,
            },
        );
    serialized_output(
        (any::<bool>(), prop::collection::vec(component, 0..5))
            .prop_map(|(built, components)| BuildResult { built, components }),
    )
}

fn arb_clean_result() -> OutputDocumentStrategy {
    serialized_output(any::<bool>().prop_map(|cleaned| crate::model::app::CleanResult { cleaned }))
}

fn arb_deploy_result() -> OutputDocumentStrategy {
    serialized_output(
        any::<bool>().prop_map(|deployed| crate::model::deploy::DeployResultView { deployed }),
    )
}

fn arb_generate_bridge_result() -> OutputDocumentStrategy {
    serialized_output(
        any::<bool>().prop_map(
            |generated| crate::app::build::gen_bridge::GenerateBridgeResult { generated },
        ),
    )
}

fn arb_agent_type_get_result() -> OutputDocumentStrategy {
    serialized_output(
        (arb_small_string(), arb_small_string(), arb_small_string()).prop_map(
            |(agent_type, constructor, description)| crate::model::agent::AgentTypeView {
                agent_type,
                constructor,
                description,
            },
        ),
    )
}

fn arb_agent_type_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_deployed_registered_agent_type(), 0..3)
            .prop_map(|agent_types| crate::model::agent::AgentTypeListView { agent_types }),
    )
}

fn arb_deployed_registered_agent_type()
-> BoxedStrategy<golem_common::model::agent::DeployedRegisteredAgentType> {
    (
        arb_agent_type(),
        arb_uuid(),
        arb_small_u64(),
        arb_small_string(),
        arb_uuid(),
        arb_small_string(),
        proptest::option::of(arb_small_string()),
    )
        .prop_map(
            |(
                agent_type,
                component_id,
                component_revision,
                component_name,
                account_id,
                account_email,
                webhook_prefix_authority_and_path,
            )| golem_common::model::agent::DeployedRegisteredAgentType {
                type_id: golem_common::model::type_id::TypeId::try_from(42u32).unwrap(),
                agent_type,
                implemented_by: golem_common::model::agent::RegisteredAgentTypeImplementer {
                    component_id: golem_common::model::component::ComponentId(component_id),
                    component_revision: golem_common::model::component::ComponentRevision::new(
                        component_revision,
                    )
                    .expect("generated revision should be valid"),
                    component_name,
                    account_id: golem_common::model::account::AccountId(account_id),
                    account_email: golem_common::model::account::AccountEmail::new(account_email),
                },
                webhook_prefix_authority_and_path,
            },
        )
        .boxed()
}

fn arb_agent_type() -> BoxedStrategy<golem_common::schema::agent::AgentTypeSchema> {
    (
        arb_agent_type_name(),
        prop_oneof![
            Just(golem_common::schema::agent::AgentTypeKind::Regular),
            Just(golem_common::schema::agent::AgentTypeKind::HttpRouter),
        ],
        arb_small_string(),
        arb_small_string(),
        arb_agent_constructor(),
        proptest::collection::vec(arb_agent_method(), 1..3),
        proptest::collection::vec(arb_agent_dependency(), 1..2),
        arb_agent_mode(),
        proptest::option::of(arb_http_mount_details()),
        arb_snapshotting(),
        proptest::collection::vec(arb_agent_config_declaration(), 1..3),
    )
        .prop_map(
            |(
                type_name,
                kind,
                description,
                source_language,
                constructor,
                methods,
                dependencies,
                mode,
                http_mount,
                snapshotting,
                config,
            )| {
                let methods = if mode == golem_common::model::agent::AgentMode::Ephemeral {
                    methods
                        .into_iter()
                        .map(|mut method| {
                            method.read_only = None;
                            method
                        })
                        .collect()
                } else {
                    methods
                };

                golem_common::schema::agent::AgentTypeSchema {
                    kind,
                    type_name,
                    description,
                    source_language,
                    schema: golem_common::schema::SchemaGraph::empty(),
                    constructor,
                    methods,
                    dependencies,
                    mode,
                    serial: true,
                    http_mount,
                    snapshotting,
                    config,
                    a2a: None,
                }
            },
        )
        .boxed()
}

fn arb_agent_constructor() -> BoxedStrategy<golem_common::schema::agent::AgentConstructorSchema> {
    (
        proptest::option::of(arb_small_string()),
        arb_small_string(),
        proptest::option::of(arb_small_string()),
        arb_input_schema(),
    )
        .prop_map(|(name, description, prompt_hint, input_schema)| {
            golem_common::schema::agent::AgentConstructorSchema {
                name,
                description,
                prompt_hint,
                input_schema,
            }
        })
        .boxed()
}

fn arb_agent_method() -> BoxedStrategy<golem_common::schema::agent::AgentMethodSchema> {
    (
        arb_small_string(),
        arb_small_string(),
        proptest::option::of(arb_small_string()),
        arb_input_schema(),
        arb_output_schema(),
        proptest::collection::vec(arb_http_endpoint_details(), 0..3),
        proptest::option::of(arb_read_only_config()),
    )
        .prop_map(
            |(
                name,
                description,
                prompt_hint,
                input_schema,
                output_schema,
                http_endpoint,
                read_only,
            )| {
                golem_common::schema::agent::AgentMethodSchema {
                    name,
                    description,
                    prompt_hint,
                    input_schema,
                    output_schema,
                    http_endpoint,
                    read_only,
                }
            },
        )
        .boxed()
}

fn arb_agent_dependency() -> BoxedStrategy<golem_common::schema::agent::AgentDependencySchema> {
    (
        arb_small_string(),
        proptest::option::of(arb_small_string()),
        arb_agent_constructor(),
        proptest::collection::vec(arb_agent_method(), 1..2),
    )
        .prop_map(|(type_name, description, constructor, methods)| {
            golem_common::schema::agent::AgentDependencySchema {
                type_name,
                description,
                schema: golem_common::schema::SchemaGraph::empty(),
                constructor,
                methods,
            }
        })
        .boxed()
}

fn arb_agent_mode() -> BoxedStrategy<golem_common::model::agent::AgentMode> {
    prop_oneof![
        Just(golem_common::model::agent::AgentMode::Durable),
        Just(golem_common::model::agent::AgentMode::Ephemeral),
    ]
    .boxed()
}

/// Structural [`SchemaType`] strategy covering every schema-native type
/// case. Derived from the shared `golem-schema` graph strategy (we take the
/// generated graph's root), so new `SchemaType` variants are exercised
/// automatically.
fn arb_schema_type() -> BoxedStrategy<golem_common::schema::SchemaType> {
    golem_common::schema::proptest_strategies::schema_graph_strategy()
        .prop_map(|graph| graph.root)
        .boxed()
}

fn arb_metadata_envelope() -> BoxedStrategy<golem_common::schema::MetadataEnvelope> {
    (
        proptest::option::of(arb_small_string()),
        proptest::collection::vec(arb_small_string(), 0..2),
        proptest::collection::vec(arb_small_string(), 0..2),
        proptest::option::of(arb_small_string()),
        proptest::option::of(prop_oneof![
            Just(golem_common::schema::Role::Multimodal),
            Just(golem_common::schema::Role::UnstructuredText),
            Just(golem_common::schema::Role::UnstructuredBinary),
            arb_small_string().prop_map(golem_common::schema::Role::Other),
        ]),
    )
        .prop_map(|(doc, aliases, examples, deprecated, role)| {
            golem_common::schema::MetadataEnvelope {
                doc,
                aliases,
                examples,
                deprecated,
                role,
            }
        })
        .boxed()
}

fn arb_field_source() -> BoxedStrategy<golem_common::schema::FieldSource> {
    Just(golem_common::schema::FieldSource::UserSupplied).boxed()
}

fn arb_named_field() -> BoxedStrategy<golem_common::schema::NamedField> {
    (
        arb_small_string(),
        arb_field_source(),
        arb_schema_type(),
        arb_metadata_envelope(),
    )
        .prop_map(
            |(name, source, schema, metadata)| golem_common::schema::NamedField {
                name,
                source,
                schema,
                metadata,
            },
        )
        .boxed()
}

fn arb_input_schema() -> BoxedStrategy<golem_common::schema::agent::InputSchema> {
    proptest::collection::vec(arb_named_field(), 0..3)
        .prop_map(golem_common::schema::agent::InputSchema::Parameters)
        .boxed()
}

fn arb_output_schema() -> BoxedStrategy<golem_common::schema::agent::OutputSchema> {
    prop_oneof![
        Just(golem_common::schema::agent::OutputSchema::Unit),
        arb_schema_type().prop_map(|schema_type| {
            golem_common::schema::agent::OutputSchema::Single(Box::new(schema_type))
        }),
    ]
    .boxed()
}

fn arb_read_only_config() -> BoxedStrategy<golem_common::model::agent::ReadOnlyConfig> {
    arb_cache_policy()
        .prop_map(|cache_policy| golem_common::model::agent::ReadOnlyConfig { cache_policy })
        .boxed()
}

fn arb_cache_policy() -> BoxedStrategy<golem_common::model::agent::CachePolicy> {
    prop_oneof![
        Just(golem_common::model::agent::CachePolicy::NoCache(
            golem_schema::Empty {}
        )),
        Just(golem_common::model::agent::CachePolicy::UntilWrite(
            golem_schema::Empty {}
        )),
        arb_small_u64().prop_map(|duration_nanos| {
            golem_common::model::agent::CachePolicy::Ttl(
                golem_common::model::agent::CachePolicyTtl { duration_nanos },
            )
        }),
    ]
    .boxed()
}

fn arb_snapshotting() -> BoxedStrategy<golem_common::model::agent::Snapshotting> {
    prop_oneof![
        Just(golem_common::model::agent::Snapshotting::Disabled(
            golem_schema::Empty {}
        )),
        Just(golem_common::model::agent::Snapshotting::Enabled(
            golem_common::model::agent::SnapshottingConfig::Default(golem_schema::Empty {},)
        )),
        arb_small_u64().prop_map(|duration_nanos| {
            golem_common::model::agent::Snapshotting::Enabled(
                golem_common::model::agent::SnapshottingConfig::Periodic(
                    golem_common::model::agent::SnapshottingPeriodic { duration_nanos },
                ),
            )
        }),
        any::<u16>().prop_map(|count| {
            golem_common::model::agent::Snapshotting::Enabled(
                golem_common::model::agent::SnapshottingConfig::EveryNInvocation(
                    golem_common::model::agent::SnapshottingEveryNInvocation { count },
                ),
            )
        }),
    ]
    .boxed()
}

fn arb_agent_config_declaration()
-> BoxedStrategy<golem_common::schema::agent::AgentConfigDeclarationSchema> {
    (
        prop_oneof![
            Just(golem_common::model::agent::AgentConfigSource::Local),
            Just(golem_common::model::agent::AgentConfigSource::Secret),
        ],
        proptest::collection::vec(arb_small_string(), 1..3),
        arb_schema_type(),
        proptest::option::of(
            arb_small_string().prop_map(golem_common::schema::SchemaValue::String),
        ),
    )
        .prop_map(|(source, path, value_type, default_value)| {
            golem_common::schema::agent::AgentConfigDeclarationSchema {
                source,
                default_value,
                path,
                value_type,
            }
        })
        .boxed()
}

fn arb_http_mount_details() -> BoxedStrategy<golem_common::model::agent::HttpMountDetails> {
    (
        proptest::collection::vec(arb_path_segment(), 0..2),
        proptest::option::of(
            any::<bool>()
                .prop_map(|required| golem_common::model::agent::AgentHttpAuthDetails { required }),
        ),
        any::<bool>(),
        proptest::option::of(
            (any::<bool>(), arb_small_string()).prop_map(|(path, name)| {
                let details = golem_common::model::agent::AgentIdBindingDetails { name };
                if path {
                    golem_common::model::agent::AgentIdBinding::Path(details)
                } else {
                    golem_common::model::agent::AgentIdBinding::Query(details)
                }
            }),
        ),
        proptest::option::of(proptest::collection::vec(arb_path_segment(), 0..3)),
        proptest::collection::vec(arb_small_string(), 0..2),
        proptest::collection::vec(arb_path_segment(), 0..2),
        proptest::collection::vec(arb_file_mapping(), 1..3),
        proptest::collection::vec(arb_file_mapping(), 1..3),
        proptest::collection::vec((arb_small_string(), arb_small_string()), 0..3),
        proptest::option::of(arb_small_string()),
    )
        .prop_map(
            |(
                path_prefix,
                auth_details,
                phantom_agent,
                agent_id_binding,
                create_route,
                allowed_patterns,
                webhook_suffix,
                static_bindings,
                filesystem_bindings,
                file_response_headers,
                openapi_provider_method,
            )| {
                golem_common::model::agent::HttpMountDetails {
                    path_prefix,
                    auth_details,
                    phantom_agent,
                    agent_id_binding,
                    create_route,
                    cors_options: golem_common::model::agent::CorsOptions { allowed_patterns },
                    webhook_suffix,
                    static_bindings,
                    filesystem_bindings,
                    file_response_headers: file_response_headers
                        .into_iter()
                        .map(|(name, value)| golem_schema::http::FileResponseHeader { name, value })
                        .collect(),
                    openapi_provider_method,
                }
            },
        )
        .boxed()
}

fn arb_file_mapping() -> BoxedStrategy<golem_schema::http::FileMapping> {
    prop_oneof![
        (
            proptest::collection::vec(arb_small_string(), 1..3),
            arb_small_string(),
        )
            .prop_map(|(public_path, file_path)| {
                golem_schema::http::FileMapping::Exact(golem_schema::http::ExactFileMapping {
                    public_path,
                    file_path,
                })
            }),
        (
            proptest::collection::vec(arb_small_string(), 1..3),
            arb_small_string(),
        )
            .prop_map(|(public_prefix, filesystem_root)| {
                golem_schema::http::FileMapping::Subtree(golem_schema::http::SubtreeFileMapping {
                    public_prefix,
                    filesystem_root,
                })
            }),
    ]
    .boxed()
}

fn arb_http_endpoint_details() -> BoxedStrategy<golem_common::model::agent::HttpEndpointDetails> {
    use golem_schema::http::HttpRouteMode;

    (
        arb_http_method(),
        proptest::collection::vec(arb_path_segment(), 0..2),
        proptest::collection::vec(
            (arb_small_string(), arb_small_string()).prop_map(|(header_name, variable_name)| {
                golem_schema::http::HeaderVariable {
                    header_name,
                    variable_name,
                }
            }),
            0..2,
        ),
        proptest::collection::vec(
            (arb_small_string(), arb_small_string()).prop_map(
                |(query_param_name, variable_name)| golem_schema::http::QueryVariable {
                    query_param_name,
                    variable_name,
                },
            ),
            0..2,
        ),
        proptest::option::of(
            any::<bool>()
                .prop_map(|required| golem_common::model::agent::AgentHttpAuthDetails { required }),
        ),
        proptest::collection::vec(arb_small_string(), 0..2),
        prop_oneof![
            Just(None),
            (
                arb_small_string(),
                arb_small_string(),
                proptest::option::of(1u32..=16),
                proptest::option::of(1u32..=1000),
            )
                .prop_map(
                    |(
                        input_slot,
                        output_slot,
                        max_concurrent_readers_per_stream,
                        max_append_requests_per_second_per_stream,
                    )| Some(
                        golem_common::model::agent::DurableStreamRouteOptions {
                            slots: vec![
                            golem_common::model::agent::DurableStreamSlotOptions {
                                source: golem_common::model::agent::DurableStreamSlotSource::Input(
                                    golem_common::model::agent::DurableStreamInputSlotSource {
                                        name: input_slot,
                                    },
                                ),
                                name: Some("messages".to_string()),
                                content_type: None,
                            },
                            golem_common::model::agent::DurableStreamSlotOptions {
                                source: golem_common::model::agent::DurableStreamSlotSource::Output(
                                    golem_common::model::agent::DurableStreamOutputSlotSource {
                                        name: output_slot,
                                    },
                                ),
                                name: None,
                                content_type: Some("application/octet-stream".to_string()),
                            },
                        ],
                            load: Some(golem_common::model::agent::DurableStreamRouteLoadOptions {
                                max_concurrent_readers_per_stream,
                                max_append_requests_per_second_per_stream,
                            }),
                        }
                    ),
                ),
        ],
        proptest::option::of(proptest::sample::select(vec![
            HttpRouteMode::DurableStreams,
            HttpRouteMode::Plain,
            HttpRouteMode::Sse,
            HttpRouteMode::WebSocket,
        ])),
    )
        .prop_map(
            |(
                http_method,
                path_suffix,
                header_vars,
                query_vars,
                auth_details,
                allowed_patterns,
                durable_streams,
                mode,
            )| {
                golem_common::model::agent::HttpEndpointDetails {
                    http_method,
                    path_suffix,
                    header_vars,
                    query_vars,
                    auth_details,
                    cors_options: golem_common::model::agent::CorsOptions { allowed_patterns },
                    durable_streams,
                    mode,
                }
            },
        )
        .boxed()
}

fn arb_http_method() -> BoxedStrategy<golem_common::model::agent::HttpMethod> {
    use golem_common::model::agent::HttpMethod;
    use golem_schema::http as schema_http;
    prop_oneof![
        Just(HttpMethod::Method(schema_http::HttpMethod::Get(
            Default::default()
        ))),
        Just(HttpMethod::Method(schema_http::HttpMethod::Head(
            Default::default()
        ))),
        Just(HttpMethod::Method(schema_http::HttpMethod::Post(
            Default::default()
        ))),
        Just(HttpMethod::Method(schema_http::HttpMethod::Put(
            Default::default()
        ))),
        Just(HttpMethod::Method(schema_http::HttpMethod::Delete(
            Default::default()
        ))),
        Just(HttpMethod::Method(schema_http::HttpMethod::Connect(
            Default::default()
        ))),
        Just(HttpMethod::Method(schema_http::HttpMethod::Options(
            Default::default()
        ))),
        Just(HttpMethod::Method(schema_http::HttpMethod::Trace(
            Default::default()
        ))),
        Just(HttpMethod::Method(schema_http::HttpMethod::Patch(
            Default::default()
        ))),
        arb_small_string().prop_map(|value| {
            HttpMethod::Method(schema_http::HttpMethod::Custom(
                golem_schema::http::CustomHttpMethod { value },
            ))
        }),
        Just(golem_common::model::agent::HttpMethod::Any(
            golem_schema::Empty {}
        )),
    ]
    .boxed()
}

fn arb_path_segment() -> BoxedStrategy<golem_common::model::agent::PathSegment> {
    use golem_common::model::agent::PathSegment;
    use golem_schema::http as schema_http;
    prop_oneof![
        arb_small_string().prop_map(|value| {
            PathSegment::Segment(schema_http::PathSegment::Literal(
                golem_schema::http::LiteralSegment { value },
            ))
        }),
        arb_small_string().prop_map(|variable_name| {
            PathSegment::Segment(schema_http::PathSegment::PathVariable(
                golem_schema::http::PathVariable { variable_name },
            ))
        }),
        arb_small_string().prop_map(|variable_name| {
            PathSegment::Segment(schema_http::PathSegment::RemainingPathVariable(
                golem_schema::http::PathVariable { variable_name },
            ))
        }),
        prop_oneof![
            Just(golem_common::model::agent::SystemVariable::AgentType),
            Just(golem_common::model::agent::SystemVariable::AgentVersion),
        ]
        .prop_map(|value| {
            golem_common::model::agent::PathSegment::SystemVariable(
                golem_common::model::agent::SystemVariableSegment { value },
            )
        }),
    ]
    .boxed()
}

fn arb_agent_files_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            proptest::collection::vec(arb_file_node(), 0..6),
            proptest::option::of(arb_small_u64()),
        )
            .prop_map(
                |(nodes, snapshot)| crate::model::agent::files::AgentFilesView {
                    source: snapshot.map_or(
                        crate::model::agent::action_result::AgentFileSource::Live,
                        |oplog_index| {
                            crate::model::agent::action_result::AgentFileSource::Snapshot {
                                oplog_index,
                            }
                        },
                    ),
                    nodes,
                },
            ),
    )
}

fn arb_file_node() -> BoxedStrategy<crate::model::agent::files::FileNodeView> {
    (
        arb_small_string(),
        arb_small_string(),
        arb_timestamp_string(),
        arb_timestamp_string(),
        arb_small_u64(),
    )
        .prop_map(|(name, last_modified, kind, permissions, size)| {
            crate::model::agent::files::FileNodeView {
                name,
                last_modified,
                kind,
                permissions,
                size,
            }
        })
        .boxed()
}

fn arb_agent_get_result() -> OutputDocumentStrategy {
    serialized_output(
        (arb_agent_metadata_view(), any::<bool>()).prop_map(|(metadata, precise)| {
            crate::model::agent::AgentGetView { metadata, precise }
        }),
    )
}

fn arb_agent_invoke_result() -> OutputDocumentStrategy {
    (
        arb_small_string(),
        prop_oneof![Just(0u8), Just(1u8)],
        arb_value_and_type(),
        arb_format_string(),
        proptest::option::of(arb_small_string()),
    )
        .prop_map(
            |(idempotency_key, shape, result_json, result_format, background_failure)| {
                to_structured_output_value(crate::model::invoke_result_view::InvokeResultView {
                    idempotency_key,
                    result_json: (shape == 1).then_some(result_json),
                    result: None,
                    result_format: (shape != 0).then_some(result_format.to_string()),
                    background_failure,
                    is_void_result: shape == 0,
                })
                .expect("generated invoke result should serialize")
            },
        )
        .boxed()
}

fn arb_tool_invoke_help_result() -> OutputDocumentStrategy {
    ".*".prop_map(|help| {
        to_structured_output_value(crate::model::tool_invoke::ToolInvokeHelpView { help })
            .expect("generated tool invoke help should serialize")
    })
    .boxed()
}

fn arb_tool_invoke_result() -> OutputDocumentStrategy {
    use golem_client::model::NativeToolInvocationResponse;
    use golem_common::model::AgentId;

    (any::<u128>(), any::<bool>())
        .prop_map(|(key, hosted)| {
            to_structured_output_value(crate::model::tool_invoke::ToolInvokeView {
                response: NativeToolInvocationResponse {
                    invocation_id: format!("weather.{}", uuid::Uuid::from_u128(key)),
                    agent_id: hosted.then_some(AgentId::from_parts(7, 1).0),
                    idempotency_key: uuid::Uuid::from_u128(key),
                    result: None,
                    status: None,
                    component_revision: None,
                    agent_fingerprint: None,
                    oplog_index: None,
                },
            })
            .expect("generated tool invoke result should serialize")
        })
        .boxed()
}

fn arb_tool_invoke_session_result() -> OutputDocumentStrategy {
    use golem_common::model::InvocationId;
    use golem_common::model::invocation_session_public::{
        PublicInvocationResult, PublicNativeToolTarget, PublicTypedValue,
    };
    use golem_common::schema::{SchemaGraph, SchemaType};

    (any::<u128>(), any::<bool>())
        .prop_map(|(key, success)| {
            let typed = PublicTypedValue {
                graph: SchemaGraph::anonymous(if success {
                    SchemaType::string()
                } else {
                    SchemaType::u8()
                }),
                value: if success {
                    serde_json::json!({"kind": "string", "value": "done"})
                } else {
                    serde_json::json!({"kind": "u8", "value": 7})
                },
            };
            to_structured_output_value(crate::model::tool_invoke::ToolInvocationSessionView {
                target: PublicNativeToolTarget::Standalone {},
                invocation_id: golem_common::model::OwnedInvocationId::new(
                    golem_common::model::InvocationOwner::Tool(
                        golem_common::model::tool::ToolName::try_from("tool").unwrap(),
                    ),
                    InvocationId(uuid::Uuid::from_u128(key)),
                )
                .to_string(),
                idempotency_key: InvocationId(uuid::Uuid::from_u128(key)),
                result: if success {
                    PublicInvocationResult::ToolSuccess {
                        result: Some(typed),
                    }
                } else {
                    PublicInvocationResult::ToolFailure {
                        code: "custom-error".to_string(),
                        message: Some("tool failed".to_string()),
                        custom_error: Some(typed),
                    }
                },
            })
            .expect("generated tool invocation session result should serialize")
        })
        .boxed()
}

/// Structural [`TypedSchemaValue`] strategy covering every schema-native
/// value and type case. Reuses the shared `golem-schema` strategy so new
/// `SchemaValue` / `SchemaType` / `SchemaGraph` shapes are exercised
/// automatically.
fn arb_value_and_type() -> BoxedStrategy<golem_common::schema::TypedSchemaValue> {
    golem_common::schema::proptest_strategies::typed_schema_value_strategy().boxed()
}

fn arb_agent_list_result() -> OutputDocumentStrategy {
    (
        proptest::collection::vec(arb_agent_metadata_view(), 0..5),
        proptest::option::of(arb_small_string()),
    )
        .prop_map(
            |(agents, cursor)| crate::model::agent::AgentsMetadataResponseView { agents, cursor },
        )
        .prop_map(|output| {
            to_structured_output_value(output).expect("generated DTO should serialize")
        })
        .boxed()
}

fn arb_agent_create_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            arb_small_string(),
            arb_small_string(),
            arb_agent_id(),
            arb_uuid(),
        )
            .prop_map(|(component_name, agent_type, agent_id, fingerprint)| {
                crate::model::agent::AgentCreateView {
                    component_name: golem_common::model::component::ComponentName(component_name),
                    agent_type: golem_common::model::agent::AgentTypeName(agent_type),
                    agent_id,
                    agent_fingerprint: golem_common::model::AgentFingerprint(fingerprint),
                }
            }),
    )
}

fn arb_agent_upsert_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            arb_small_string(),
            arb_small_string(),
            arb_agent_id(),
            arb_uuid(),
        )
            .prop_map(|(component_name, agent_type, agent_id, fingerprint)| {
                crate::model::agent::AgentUpsertView {
                    component_name: golem_common::model::component::ComponentName(component_name),
                    agent_type: golem_common::model::agent::AgentTypeName(agent_type),
                    agent_id,
                    agent_fingerprint: golem_common::model::AgentFingerprint(fingerprint),
                }
            }),
    )
}

fn arb_agent_oplog_result() -> OutputDocumentStrategy {
    serialized_output(arb_agent_oplog_entry_view())
}

fn arb_agent_oplog_page_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            proptest::collection::vec(arb_agent_oplog_entry_view(), 0..3),
            proptest::option::of(
                (arb_small_u64(), arb_small_u64(), "([0-9a-f]{16})?").prop_map(
                    |(next_oplog_index, current_component_revision, query_hash)| {
                        golem_common::model::oplog::OplogCursor {
                            next_oplog_index,
                            current_component_revision,
                            query_hash,
                        }
                        .to_string()
                    },
                ),
            ),
        )
            .prop_map(
                |(entries, cursor)| crate::model::agent::oplog::AgentOplogPageView {
                    entries,
                    cursor,
                },
            ),
    )
}

fn arb_agent_log_entry_view()
-> BoxedStrategy<crate::model::agent::recorded_output::AgentLogEntryView> {
    use crate::model::agent::recorded_output::{AgentLogEntryKind, AgentLogEntryView};
    (
        arb_small_u64(),
        arb_timestamp(),
        prop_oneof![
            Just(AgentLogEntryKind::Stdout),
            Just(AgentLogEntryKind::Stderr),
            Just(AgentLogEntryKind::Log),
            Just(AgentLogEntryKind::Omitted),
        ],
        arb_small_string(),
        arb_small_string(),
        arb_small_string(),
        proptest::option::of(arb_small_u64()),
        proptest::option::of(
            any::<u128>()
                .prop_map(|id| golem_common::model::InvocationId(uuid::Uuid::from_u128(id))),
        ),
    )
        .prop_map(
            |(oplog_index, timestamp, kind, level, context, message, size, invocation_id)| {
                AgentLogEntryView {
                    oplog_index,
                    timestamp,
                    kind,
                    invocation_id,
                    level,
                    context,
                    message,
                    size,
                }
            },
        )
        .boxed()
}

fn arb_agent_log_entry() -> OutputDocumentStrategy {
    serialized_output(arb_agent_log_entry_view())
}

fn arb_agent_log_page() -> OutputDocumentStrategy {
    serialized_output(
        (
            proptest::collection::vec(arb_agent_log_entry_view(), 0..3),
            proptest::option::of(
                (arb_small_u64(), arb_small_u64(), "([0-9a-f]{16})?").prop_map(
                    |(next_oplog_index, current_component_revision, query_hash)| {
                        golem_common::model::oplog::OplogCursor {
                            next_oplog_index,
                            current_component_revision,
                            query_hash,
                        }
                        .to_string()
                    },
                ),
            ),
        )
            .prop_map(|(entries, cursor)| {
                crate::model::agent::recorded_output::AgentLogPageView {
                    entries,
                    cursor,
                    agent_name: None,
                }
            }),
    )
}

fn arb_keep_flags() -> BoxedStrategy<crate::oplog_export::obfuscator::KeepFlags> {
    (any::<bool>(), any::<bool>(), any::<bool>())
        .prop_map(
            |(scalars, shape, error_text)| crate::oplog_export::obfuscator::KeepFlags {
                scalars,
                shape,
                error_text,
            },
        )
        .boxed()
}

fn oplog_export_key() -> crate::oplog_export::obfuscator::TokenKey {
    crate::oplog_export::obfuscator::TokenKey::from_bytes([42; 32])
}

/// The own agent of the generated exports: the agent of the sample `Create` entry.
fn oplog_export_own_agent() -> crate::oplog_export::obfuscator::OwnAgent {
    crate::oplog_export::obfuscator::OwnAgent {
        agent_id: golem_common::model::AgentId::from_parts(7, 1),
        agent_type: Some(golem_common::model::agent::AgentTypeName(
            "GeneratedAgent".to_string(),
        )),
    }
}

fn arb_agent_oplog_export_header() -> OutputDocumentStrategy {
    use crate::oplog_export::obfuscator::{
        ExportMode, ObfuscationContext, OwnAgent, own_agent_reference,
    };
    serialized_output(
        (
            arb_keep_flags(),
            any::<bool>(),
            "[A-Za-z0-9-]{1,24}",
            proptest::option::of("[A-Za-z][A-Za-z0-9-]{0,23}"),
            any::<bool>(),
        )
            .prop_map(|(keep, filtered, name, agent_type, raw)| {
                let key = oplog_export_key();
                let h = name
                    .bytes()
                    .fold(0u128, |h, b| (h << 8 | u128::from(b)) % (1 << 90));
                let own_agent = OwnAgent {
                    agent_id: golem_common::model::AgentId::from_parts(7, h),
                    agent_type: agent_type.map(golem_common::model::agent::AgentTypeName),
                };
                let mode = if raw {
                    ExportMode::Raw
                } else {
                    ExportMode::Tokens(&key)
                };
                let ctx = ObfuscationContext::new(mode, keep, own_agent);
                crate::model::agent::oplog_export_view::AgentOplogExportHeaderView(
                    crate::oplog_export::model::OplogExportHeader {
                        obfuscate: !raw,
                        keep_scalars: keep.scalars,
                        keep_shape: keep.shape,
                        keep_error_text: keep.error_text,
                        filtered,
                        root: own_agent_reference(&ctx),
                        cli_version: "1.0.0".to_string(),
                        generated_at: "2026-01-01T00:00:00+00:00".to_string(),
                    },
                )
            }),
    )
}

fn arb_agent_oplog_export_entry() -> OutputDocumentStrategy {
    use crate::oplog_export::model::OmittedReason;
    use crate::oplog_export::obfuscator::{
        ExportMode, ObfuscationContext, render_entry, render_omitted,
    };
    use golem_common::model::oplog::{OmittedOplogEntry, PublicOplogEntryWithIndex};

    let full = (
        arb_small_u64(),
        arb_public_oplog_entry_attribution(),
        prop_oneof![
            proptest::sample::select(sample_public_oplog_entries()),
            arb_typed_value_oplog_entry(),
        ],
        arb_keep_flags(),
        proptest::option::of("[a-z:/.{}-]{1,24}"),
        any::<bool>(),
    )
        .prop_map(|(index, attribution, entry, keep, start_function, raw)| {
            let key = oplog_export_key();
            let mode = if raw {
                ExportMode::Raw
            } else {
                ExportMode::Tokens(&key)
            };
            let ctx = ObfuscationContext::new(mode, keep, oplog_export_own_agent());
            let entry = PublicOplogEntryWithIndex {
                oplog_index: golem_common::model::OplogIndex::from_u64(index + 1),
                attribution,
                entry,
            };
            render_entry(&ctx, &entry, start_function.as_deref()).entry
        });
    let omitted = (
        arb_small_u64(),
        arb_public_oplog_entry_attribution(),
        "[A-Za-z]{1,24}",
        arb_small_u64(),
        arb_keep_flags(),
        any::<bool>(),
    )
        .prop_map(|(index, attribution, entry_type, size, keep, too_large)| {
            let key = oplog_export_key();
            let ctx =
                ObfuscationContext::new(ExportMode::Tokens(&key), keep, oplog_export_own_agent());
            let omitted = OmittedOplogEntry {
                oplog_index: golem_common::model::OplogIndex::from_u64(index + 1),
                attribution,
                timestamp: golem_common::model::Timestamp::from(1_700_000_000_000),
                entry_type,
                size,
                component_revision: golem_common::model::component::ComponentRevision::new(1)
                    .unwrap(),
            };
            let reason = if too_large {
                OmittedReason::TooLarge
            } else {
                OmittedReason::HydrationFailed
            };
            render_omitted(&ctx, &omitted, reason)
        });
    serialized_output(
        prop_oneof![full, omitted]
            .prop_map(crate::model::agent::oplog_export_view::AgentOplogExportEntryView),
    )
}

/// A report built from the generated header, entry and coverage documents, read back into their
/// DTOs.
fn arb_agent_oplog_export_report() -> OutputDocumentStrategy {
    use crate::oplog_export::model::{
        OplogExportCoverage, OplogExportHeader, OplogExportReport, OplogReportHeader, ReportEntry,
    };
    fn dto<T: serde::de::DeserializeOwned>(mut document: Value) -> T {
        document
            .as_object_mut()
            .unwrap()
            .remove(CLI_OUTPUT_TYPE_FIELD);
        serde_json::from_value(document).unwrap()
    }
    serialized_output(
        (
            arb_agent_oplog_export_header(),
            proptest::collection::vec(arb_agent_oplog_export_entry(), 0..4),
            arb_agent_oplog_export_coverage(),
            1u64..1000,
            0u64..1000,
        )
            .prop_map(|(header, entries, coverage, from, span)| {
                let mut export: OplogExportHeader = dto(header);
                export.filtered = false;
                crate::model::agent::oplog_export_view::AgentOplogExportReportView(
                    OplogExportReport {
                        header: OplogReportHeader {
                            export,
                            from,
                            to: from + span,
                        },
                        entries: entries.into_iter().map(dto::<ReportEntry>).collect(),
                        coverage: OplogExportCoverage {
                            graph: None,
                            ..dto::<OplogExportCoverage>(coverage)
                        },
                    },
                )
            }),
    )
}

fn arb_coverage_list<T: std::fmt::Debug + Clone + 'static>(
    item: impl Strategy<Value = T> + 'static,
) -> BoxedStrategy<crate::oplog_export::model::CoverageList<T>> {
    (proptest::collection::vec(item, 0..3), 0u64..200)
        .prop_map(|(shown, extra)| crate::oplog_export::model::CoverageList {
            discovered: shown.len() as u64 + extra,
            shown,
        })
        .boxed()
}

fn arb_report_link_kind() -> BoxedStrategy<crate::oplog_export::model::ReportLinkKind> {
    use crate::oplog_export::model::ReportLinkKind;
    proptest::sample::select(vec![
        ReportLinkKind::RpcInvoke,
        ReportLinkKind::RpcScheduled,
        ReportLinkKind::RpcRejected,
        ReportLinkKind::RpcCreate,
        ReportLinkKind::RpcActivate,
        ReportLinkKind::Fork,
        ReportLinkKind::Parent,
    ])
    .boxed()
}

fn arb_not_exported_reason() -> BoxedStrategy<crate::oplog_export::model::NotExportedReason> {
    use crate::oplog_export::model::NotExportedReason;
    proptest::sample::select(vec![
        NotExportedReason::Depth,
        NotExportedReason::Unavailable,
        NotExportedReason::Limit,
        NotExportedReason::Replaced,
        NotExportedReason::NotFollowed,
        NotExportedReason::TooLarge,
        NotExportedReason::ReadFailed,
    ])
    .boxed()
}

fn arb_not_paired_reason() -> BoxedStrategy<crate::oplog_export::model::NotPairedReason> {
    use crate::oplog_export::model::NotPairedReason;
    proptest::sample::select(vec![
        NotPairedReason::NotExported,
        NotPairedReason::Incomplete,
        NotPairedReason::NoMatch,
    ])
    .boxed()
}

fn arb_graph_coverage() -> BoxedStrategy<crate::oplog_export::model::GraphCoverage> {
    use crate::oplog_export::model::{
        FollowRpcCoverage, GraphCoverage, LinksUnknownRef, NotExportedLink, NotPairedCall,
        TruncatedAgent, TruncationReason,
    };
    (
        0u32..5,
        0u32..5,
        arb_coverage_list(
            (
                arb_agent_id(),
                proptest::option::of(arb_small_u64()),
                proptest::sample::select(vec![
                    TruncationReason::Changed,
                    TruncationReason::Unavailable,
                    TruncationReason::ReadFailed,
                ]),
            )
                .prop_map(|(agent_id, last_exported_index, reason)| TruncatedAgent {
                    agent_id,
                    last_exported_index,
                    reason,
                }),
        ),
        arb_coverage_list(
            (
                arb_agent_id(),
                arb_small_u64(),
                arb_agent_id(),
                arb_report_link_kind(),
                arb_not_exported_reason(),
            )
                .prop_map(|(source_agent_id, oplog_index, target, kind, reason)| {
                    NotExportedLink {
                        source_agent_id,
                        oplog_index,
                        target,
                        kind,
                        reason,
                    }
                }),
        ),
        arb_coverage_list(
            (arb_agent_id(), arb_small_u64(), "[A-Za-z]{1,24}").prop_map(
                |(agent_id, index, kind)| LinksUnknownRef {
                    agent_id,
                    index,
                    kind,
                },
            ),
        ),
        arb_coverage_list(
            (arb_agent_id(), arb_small_u64(), arb_not_paired_reason()).prop_map(
                |(caller_agent_id, caller_index, reason)| NotPairedCall {
                    caller_agent_id,
                    caller_index,
                    reason,
                },
            ),
        ),
    )
        .prop_map(
            |(requested, reached, truncated_agents, not_exported, links_unknown, not_paired)| {
                GraphCoverage {
                    follow_rpc: FollowRpcCoverage { requested, reached },
                    truncated_agents,
                    not_exported,
                    links_unknown,
                    not_paired,
                }
            },
        )
        .boxed()
}

fn arb_agent_oplog_export_agent() -> OutputDocumentStrategy {
    use crate::oplog_export::model::{ReportAgentDocument, ReportAgentRef, ReportCallRef};
    let call = (arb_agent_id(), arb_small_u64()).prop_map(|(caller_agent_id, caller_index)| {
        ReportCallRef {
            caller_agent_id,
            caller_index,
        }
    });
    serialized_output(
        (
            arb_agent_id(),
            proptest::option::of("[A-Za-z][A-Za-z0-9-]{0,23}"),
            0u32..5,
            proptest::option::of(call),
        )
            .prop_map(|(agent_id, agent_type, depth, call)| {
                crate::model::agent::oplog_export_view::AgentOplogExportAgentView(
                    ReportAgentDocument {
                        agent: ReportAgentRef {
                            agent_id,
                            agent_type: agent_type.map(golem_common::model::agent::AgentTypeName),
                        },
                        depth,
                        call,
                    },
                )
            }),
    )
}

fn arb_agent_oplog_export_link() -> OutputDocumentStrategy {
    use crate::oplog_export::model::{Pairing, ReportLink};
    let pairing = prop_oneof![
        arb_small_u64().prop_map(|callee_index| Pairing::Paired { callee_index }),
        arb_not_paired_reason().prop_map(|reason| Pairing::NotPaired { reason }),
    ];
    serialized_output(
        (
            arb_agent_id(),
            arb_small_u64(),
            arb_report_link_kind(),
            proptest::option::of(arb_not_exported_reason()),
            proptest::option::of(pairing),
        )
            .prop_map(|(target, oplog_index, kind, not_exported, pairing)| {
                crate::model::agent::oplog_export_view::AgentOplogExportLinkView(ReportLink {
                    target,
                    oplog_index,
                    kind,
                    not_exported,
                    pairing,
                })
            }),
    )
}

fn arb_agent_oplog_export_coverage() -> OutputDocumentStrategy {
    use crate::oplog_export::model::{
        HostPayloadDirection, HostTypeMismatchRef, KEEP_SCALARS_WITHOUT_SHAPE_NOTE,
        OmittedEntryRef, OmittedReason, OplogExportCoverage, SchemaLessRpcValueRef,
        StartUnknownRef,
    };
    serialized_output(
        (
            arb_coverage_list(
                (
                    arb_agent_id(),
                    arb_small_u64(),
                    "[A-Za-z]{1,24}",
                    arb_small_u64(),
                    any::<bool>(),
                )
                    .prop_map(|(agent_id, index, kind, size, too_large)| {
                        OmittedEntryRef {
                            agent_id,
                            index,
                            kind,
                            size,
                            reason: if too_large {
                                OmittedReason::TooLarge
                            } else {
                                OmittedReason::HydrationFailed
                            },
                        }
                    }),
            ),
            arb_coverage_list((arb_agent_id(), arb_small_u64(), arb_small_u64()).prop_map(
                |(agent_id, index, start_index)| StartUnknownRef {
                    agent_id,
                    index,
                    start_index,
                },
            )),
            arb_coverage_list(
                (arb_agent_id(), arb_small_u64(), "[a-zA-Z.]{1,24}").prop_map(
                    |(agent_id, index, path)| SchemaLessRpcValueRef {
                        agent_id,
                        index,
                        path,
                    },
                ),
            ),
            arb_coverage_list((arb_agent_id(), arb_small_u64(), any::<bool>()).prop_map(
                |(agent_id, index, request)| HostTypeMismatchRef {
                    agent_id,
                    index,
                    direction: if request {
                        HostPayloadDirection::Request
                    } else {
                        HostPayloadDirection::Response
                    },
                },
            )),
            any::<bool>(),
            proptest::option::of(arb_graph_coverage()),
        )
            .prop_map(
                |(hydration_failures, start_unknown, schema_less, mismatches, note, graph)| {
                    let notes = if note {
                        vec![KEEP_SCALARS_WITHOUT_SHAPE_NOTE.to_string()]
                    } else {
                        vec![]
                    };
                    let mut coverage = OplogExportCoverage::new(notes);
                    coverage.hydration_failures = hydration_failures;
                    coverage.start_unknown = start_unknown;
                    coverage.schema_less_rpc_values = schema_less;
                    coverage.host_type_mismatches = mismatches;
                    coverage.graph = graph.map(Box::new);
                    coverage.update_incomplete();
                    crate::model::agent::oplog_export_view::AgentOplogExportCoverageView(coverage)
                },
            ),
    )
}

fn arb_agent_oplog_entry_view() -> BoxedStrategy<crate::model::agent::oplog::AgentOplogEntryView> {
    (
        arb_small_u64(),
        arb_public_oplog_entry_attribution(),
        prop_oneof![
            proptest::sample::select(sample_public_oplog_entries()).prop_map(Into::into),
            arb_typed_value_oplog_entry().prop_map(Into::into),
            (arb_small_u64(), "[A-Za-z]{1,24}").prop_map(|(size, entry_type)| {
                crate::model::agent::oplog::AgentOplogEntryContent::Omitted(
                    crate::model::agent::oplog::OmittedOplogEntryContent::Omitted {
                        entry_type,
                        timestamp: golem_common::model::Timestamp::from(1_700_000_000_000),
                        size,
                    },
                )
            }),
        ],
    )
        .prop_map(
            |(index, attribution, entry)| crate::model::agent::oplog::AgentOplogEntryView {
                index,
                attribution,
                entry,
            },
        )
        .boxed()
}

fn arb_public_oplog_entry_attribution()
-> BoxedStrategy<golem_common::model::oplog::PublicOplogEntryAttribution> {
    use golem_common::model::oplog::{
        PublicAgentEntity, PublicAgentEntityKind, PublicEntityCallMode, PublicEntityInvocation,
        PublicEntityInvocationContext, PublicEntityInvocationOperation,
        PublicOplogEntryAttribution, PublicToolInvocationOperation,
    };

    let invocation = || {
        (
            prop_oneof![
                Just(PublicAgentEntityKind::Tool),
                Just(PublicAgentEntityKind::ToolMiddleware),
            ],
            arb_small_string(),
            1u64..1000,
            prop_oneof![
                Just(PublicEntityCallMode::Synchronous),
                Just(PublicEntityCallMode::Asynchronous),
                Just(PublicEntityCallMode::FireAndForget),
            ],
            proptest::option::of(
                (
                    proptest::collection::vec(arb_small_string(), 0..4),
                    any::<bool>(),
                    any::<bool>(),
                    any::<bool>(),
                    any::<bool>(),
                    any::<bool>(),
                )
                    .prop_map(
                        |(
                            command_path,
                            has_stdin,
                            has_stdout,
                            has_stderr,
                            declares_stdout,
                            declares_stderr,
                        )| {
                            PublicEntityInvocationOperation::Tool(PublicToolInvocationOperation {
                                command_path,
                                has_stdin,
                                has_stdout,
                                has_stderr,
                                declares_stdout,
                                declares_stderr,
                            })
                        },
                    ),
            ),
            proptest::option::of(proptest::collection::btree_map(
                arb_small_string(),
                arb_small_string(),
                1..3,
            )),
        )
            .prop_map(
                |(kind, name, start_index, call_mode, operation, env_overlay)| {
                    PublicEntityInvocation {
                        entity: PublicAgentEntity { kind, name },
                        start_index: golem_common::model::OplogIndex::from_u64(start_index),
                        env_overlay,
                        call_mode,
                        operation,
                    }
                },
            )
    };

    prop_oneof![
        Just(PublicOplogEntryAttribution::agent()),
        (invocation(), proptest::collection::vec(invocation(), 0..4)).prop_map(
            |(invocation, ancestors)| PublicOplogEntryAttribution::entity(
                PublicEntityInvocationContext {
                    invocation,
                    ancestors,
                }
            )
        ),
    ]
    .boxed()
}

/// Oplog entry carrying a structurally-comprehensive [`TypedSchemaValue`]
/// (full `SchemaGraph` + `SchemaValue`). This is the non-masked path that
/// exercises every schema-native value/graph case against the schema's
/// `TypedSchemaValue` definition, so new variants are caught automatically.
fn arb_typed_value_oplog_entry() -> BoxedStrategy<golem_common::model::oplog::PublicOplogEntry> {
    golem_common::schema::proptest_strategies::typed_schema_value_strategy()
        .prop_map(|response| {
            golem_common::model::oplog::PublicOplogEntry::End(
                golem_common::model::oplog::public_oplog_entry::EndParams {
                    timestamp: golem_common::model::Timestamp::from(0),
                    start_index: golem_common::model::oplog::OplogIndex::from_u64(1),
                    response: Some(response),
                    forced_commit: false,
                    span_finished: None,
                    span_attributes: None,
                },
            )
        })
        .boxed()
}

fn arb_agent_stream_event() -> OutputDocumentStrategy {
    serialized_output(
        (
            arb_timestamp(),
            arb_agent_stream_event_kind(),
            arb_small_string(),
            arb_small_string(),
            arb_small_string(),
            proptest::option::of(arb_small_string()),
            proptest::option::of(arb_small_string()),
            proptest::option::of(arb_small_u64()),
            proptest::option::of(arb_small_string()),
        )
            .prop_map(
                |(
                    timestamp,
                    kind,
                    level,
                    context,
                    message,
                    function_name,
                    invocation_id,
                    number_of_missed_messages,
                    error,
                )| crate::model::agent::stream::AgentStreamEvent {
                    timestamp,
                    kind,
                    level,
                    context,
                    message,
                    function_name,
                    invocation_id,
                    number_of_missed_messages,
                    error,
                },
            ),
    )
}

fn arb_agent_invocation_session_event() -> OutputDocumentStrategy {
    serialized_output(
        (
            arb_agent_invocation_session_event_kind(),
            arb_small_string(),
            proptest::option::of(arb_small_string()),
            proptest::option::of(arb_small_u64()),
            (
                proptest::option::of(arb_small_string()),
                proptest::option::of(arb_small_string()),
                proptest::option::of(arb_small_string()),
                proptest::option::of(arb_small_u64()),
            ),
            (
                proptest::option::of(arb_small_u64()),
                proptest::option::of(arb_small_string()),
                proptest::option::of(arb_small_u64()),
                proptest::option::of(arb_json_value(1)),
            ),
            proptest::option::of(arb_small_string()),
        )
            .prop_map(
                |(
                    kind,
                    idempotency_key,
                    agent_id,
                    component_revision,
                    (outcome, reason, error, stream_id),
                    (parent_stream_id, path, offset, value),
                    stderr,
                )| {
                    crate::model::agent::invocation_session::AgentInvocationSessionEvent {
                        kind,
                        idempotency_key,
                        agent_id,
                        component_revision,
                        outcome,
                        reason,
                        error,
                        stderr,
                        stream_id,
                        parent_stream_id,
                        path,
                        offset,
                        value,
                    }
                },
            ),
    )
}

fn arb_agent_invocation_session_event_kind()
-> BoxedStrategy<crate::model::agent::invocation_session::AgentInvocationSessionEventKind> {
    use crate::model::agent::invocation_session::AgentInvocationSessionEventKind;

    prop_oneof![
        Just(AgentInvocationSessionEventKind::Accepted),
        Just(AgentInvocationSessionEventKind::Rejected),
        Just(AgentInvocationSessionEventKind::Result),
        Just(AgentInvocationSessionEventKind::Item),
        Just(AgentInvocationSessionEventKind::End),
        Just(AgentInvocationSessionEventKind::StreamError),
        Just(AgentInvocationSessionEventKind::StreamCancel),
        Just(AgentInvocationSessionEventKind::Finished),
    ]
    .boxed()
}

fn arb_agent_stream_event_kind() -> BoxedStrategy<crate::model::agent::stream::AgentStreamEventKind>
{
    prop_oneof![
        Just(crate::model::agent::stream::AgentStreamEventKind::Log),
        Just(crate::model::agent::stream::AgentStreamEventKind::Stdout),
        Just(crate::model::agent::stream::AgentStreamEventKind::Stderr),
        Just(crate::model::agent::stream::AgentStreamEventKind::StreamClosed),
        Just(crate::model::agent::stream::AgentStreamEventKind::StreamError),
        Just(crate::model::agent::stream::AgentStreamEventKind::InvocationStarted),
        Just(crate::model::agent::stream::AgentStreamEventKind::InvocationFinished),
        Just(crate::model::agent::stream::AgentStreamEventKind::MissedMessages),
    ]
    .boxed()
}

fn arb_agent_update_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            proptest::collection::vec(arb_agent_update_meta(), 0..5),
            proptest::collection::vec(arb_agent_action_error(), 0..3),
        )
            .prop_map(
                |(agents, errors)| crate::model::deploy::TryUpdateAllWorkersView { agents, errors },
            ),
    )
}

/// The field tuple shared by the two identical revision-transition metas
/// (`AgentUpdateMeta` / `AgentRedeploymentMeta`).
type AgentTransitionFields = (
    golem_common::model::component::ComponentName,
    golem_common::model::AgentId,
    golem_common::model::component::ComponentRevision,
    golem_common::model::component::ComponentRevision,
);

/// Shared field generator for the two identical revision-transition metas
/// (`AgentUpdateMeta` / `AgentRedeploymentMeta`).
fn arb_agent_transition_fields() -> BoxedStrategy<AgentTransitionFields> {
    (
        arb_small_string(),
        arb_agent_id(),
        arb_small_u64(),
        arb_small_u64(),
    )
        .prop_map(|(component_name, agent_id, from_revision, revision)| {
            (
                golem_common::model::component::ComponentName(component_name),
                agent_id,
                golem_common::model::component::ComponentRevision::new(from_revision)
                    .expect("generated revision should be valid"),
                golem_common::model::component::ComponentRevision::new(revision)
                    .expect("generated revision should be valid"),
            )
        })
        .boxed()
}

fn arb_agent_update_meta() -> BoxedStrategy<crate::model::deploy::AgentUpdateMeta> {
    arb_agent_transition_fields()
        .prop_map(|(component_name, agent_id, from_revision, revision)| {
            crate::model::deploy::AgentUpdateMeta {
                component_name,
                agent_id,
                from_revision,
                revision,
            }
        })
        .boxed()
}

fn arb_agent_redeployment_meta()
-> BoxedStrategy<crate::model::agent::action_result::AgentRedeploymentMeta> {
    (arb_agent_transition_fields(), arb_agent_id())
        .prop_map(
            |((component_name, agent_id, from_revision, revision), recreated_agent_id)| {
                crate::model::agent::action_result::AgentRedeploymentMeta {
                    component_name,
                    agent_id,
                    recreated_agent_id,
                    from_revision,
                    revision,
                }
            },
        )
        .boxed()
}

fn arb_agent_action_error() -> BoxedStrategy<crate::model::agent::AgentActionError> {
    (arb_small_string(), arb_agent_id(), arb_small_string())
        .prop_map(
            |(component_name, agent_id, error)| crate::model::agent::AgentActionError {
                component_name: golem_common::model::component::ComponentName(component_name),
                agent_id,
                error,
            },
        )
        .boxed()
}

fn arb_agent_deletion_meta() -> BoxedStrategy<crate::model::agent::action_result::AgentDeletionMeta>
{
    (arb_small_string(), arb_agent_id())
        .prop_map(|(component_name, agent_id)| {
            crate::model::agent::action_result::AgentDeletionMeta {
                component_name: golem_common::model::component::ComponentName(component_name),
                agent_id,
            }
        })
        .boxed()
}

fn arb_agent_metadata_view() -> BoxedStrategy<crate::model::agent::AgentMetadataView> {
    (
        (
            arb_small_string(),
            arb_small_string(),
            arb_small_string(),
            arb_small_string(),
            proptest::collection::btree_map(arb_small_string(), arb_small_string(), 0..4),
            proptest::collection::btree_map(arb_small_string(), arb_small_string(), 0..4),
            proptest::collection::vec(arb_agent_config_entry_dto(), 0..4),
            proptest::collection::vec(arb_agent_config_entry_dto(), 0..4),
            arb_agent_status(),
            arb_agent_status(),
        ),
        (
            arb_small_u64(),
            any::<u32>(),
            arb_small_u64(),
            proptest::collection::vec(arb_update_record(), 0..4),
            arb_timestamp_string(),
            proptest::option::of(arb_small_string()),
            proptest::option::of(prop_oneof![
                Just(golem_common::model::oplog::OplogErrorKind::Invocation),
                Just(golem_common::model::oplog::OplogErrorKind::Recovery),
            ]),
            arb_small_u64(),
            arb_small_u64(),
            proptest::collection::btree_map(
                arb_small_string(),
                arb_agent_resource_description(),
                0..4,
            ),
        ),
    )
        .prop_map(|(left, right)| {
            let (
                component_name,
                agent_id,
                created_by,
                environment_id,
                env,
                default_env,
                config,
                default_config,
                status,
                underlying_status,
            ) = left;
            let (
                component_revision,
                retry_count,
                pending_invocation_count,
                updates,
                created_at,
                last_error,
                last_error_kind,
                component_size,
                total_linear_memory_size,
                exported_resource_instances,
            ) = right;

            crate::model::agent::AgentMetadataView {
                component_name: golem_common::model::component::ComponentName(component_name),
                agent_id: generated_agent_id(&agent_id),
                agent_type: Some(golem_common::model::agent::AgentTypeName(
                    "GeneratedAgent".to_string(),
                )),
                agent_key: (component_revision % 2 == 0)
                    .then(|| format!("GeneratedAgent(\"{agent_id}\")")),
                origin: if component_revision % 2 == 0 {
                    golem_common::model::agent::AgentOrigin::Keyed
                } else if retry_count % 2 == 0 {
                    golem_common::model::agent::AgentOrigin::Created
                } else {
                    golem_common::model::agent::AgentOrigin::Forked
                },
                fingerprint: golem_common::model::AgentFingerprint(uuid::Uuid::from_u128(
                    u128::from(retry_count),
                )),
                created_by: golem_common::model::account::AccountId(
                    uuid::Uuid::parse_str(&created_by).expect("generated UUID should parse"),
                ),
                environment_id: golem_common::model::environment::EnvironmentId(
                    uuid::Uuid::parse_str(&environment_id).expect("generated UUID should parse"),
                ),
                env: env.into_iter().collect(),
                default_env: default_env.into_iter().collect(),
                config,
                default_config,
                status,
                underlying_status: (status == golem_common::model::AgentStatus::Sandboxed)
                    .then_some(underlying_status),
                component_revision: golem_common::model::component::ComponentRevision::new(
                    component_revision,
                )
                .expect("generated revision should be valid"),
                retry_count,
                pending_invocation_count,
                updates,
                created_at: created_at
                    .parse()
                    .expect("generated timestamp should parse"),
                last_error,
                last_error_kind,
                component_size,
                total_linear_memory_size,
                exported_resource_instances: exported_resource_instances.into_iter().collect(),
                source_language: crate::agent_id_display::SourceLanguage::default(),
                secret_config_paths: BTreeSet::new(),
            }
        })
        .boxed()
}

fn arb_agent_config_entry_dto() -> BoxedStrategy<golem_common::model::agent::AgentConfigEntryDto> {
    (
        proptest::collection::vec(arb_small_string(), 1..4),
        arb_json_value(2),
    )
        .prop_map(
            |(path, value)| golem_common::model::agent::AgentConfigEntryDto {
                path,
                value: golem_common::base_model::json::NormalizedJsonValue(value),
            },
        )
        .boxed()
}

fn arb_snapshot_assisted_update_metadata()
-> BoxedStrategy<golem_common::model::agent::SnapshotAssistedUpdateMetadata> {
    (
        arb_small_u64(),
        arb_small_u64(),
        arb_small_u64(),
        proptest::option::of(arb_small_string()),
    )
        .prop_map(
            |(revision, start_index, snapshot_index, filesystem_snapshot)| {
                let revision = golem_common::model::component::ComponentRevision::new(revision)
                    .expect("generated revision should be valid");
                golem_common::model::agent::SnapshotAssistedUpdateMetadata {
                    source_component_revision: revision,
                    source_revision_start_index: golem_common::model::OplogIndex::from_u64(
                        start_index,
                    ),
                    snapshot_index: golem_common::model::OplogIndex::from_u64(snapshot_index),
                    snapshot_revision: revision,
                    filesystem_snapshot,
                }
            },
        )
        .boxed()
}

fn arb_update_record() -> BoxedStrategy<golem_common::model::agent::UpdateRecord> {
    prop_oneof![
        (
            arb_timestamp(),
            arb_small_u64(),
            proptest::option::of(arb_snapshot_assisted_update_metadata()),
        )
            .prop_map(|(timestamp, target_revision, assisted)| {
                golem_common::model::agent::UpdateRecord::PendingUpdate(
                    golem_common::model::agent::PendingUpdate {
                        timestamp,
                        target_revision: golem_common::model::component::ComponentRevision::new(
                            target_revision,
                        )
                        .expect("generated revision should be valid"),
                        pending_update_index: None,
                        mode: golem_common::model::agent::AgentUpdateMode::Automatic,
                        snapshot_assisted_details: assisted,
                    },
                )
            }),
        (arb_timestamp(), arb_small_u64()).prop_map(|(timestamp, target_revision)| {
            golem_common::model::agent::UpdateRecord::SuccessfulUpdate(
                golem_common::model::agent::SuccessfulUpdate {
                    timestamp,
                    target_revision: golem_common::model::component::ComponentRevision::new(
                        target_revision,
                    )
                    .expect("generated revision should be valid"),
                    pending_update_index: None,
                    mode: golem_common::model::agent::AgentUpdateMode::Automatic,
                    snapshot_assisted_details: None,
                },
            )
        }),
        (
            arb_timestamp(),
            arb_small_u64(),
            proptest::option::of(arb_small_string()),
        )
            .prop_map(|(timestamp, target_revision, details)| {
                golem_common::model::agent::UpdateRecord::FailedUpdate(
                    golem_common::model::agent::FailedUpdate {
                        timestamp,
                        target_revision: golem_common::model::component::ComponentRevision::new(
                            target_revision,
                        )
                        .expect("generated revision should be valid"),
                        details,
                        pending_update_index: None,
                        mode: golem_common::model::agent::AgentUpdateMode::Automatic,
                        snapshot_assisted_details: None,
                        failure_class: golem_common::model::oplog::UpdateFailureClass::Operational,
                        divergence: None,
                    },
                )
            }),
    ]
    .boxed()
}

fn arb_agent_resource_description() -> BoxedStrategy<golem_common::model::AgentResourceDescription>
{
    (arb_timestamp(), arb_small_string(), arb_small_string())
        .prop_map(|(created_at, resource_owner, resource_name)| {
            golem_common::model::AgentResourceDescription {
                created_at,
                resource_owner,
                resource_name,
            }
        })
        .boxed()
}

fn arb_agent_delete_result() -> OutputDocumentStrategy {
    serialized_output(
        (any::<bool>(), arb_small_string()).prop_map(|(deleted, agent)| {
            crate::model::agent::action_result::AgentDeleteView {
                deleted,
                agent_id: generated_agent_id(&agent),
            }
        }),
    )
}

fn arb_agent_file_contents_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            any::<bool>(),
            arb_small_string(),
            arb_small_string(),
            arb_small_string(),
            arb_small_u64(),
            proptest::option::of(arb_small_u64()),
        )
            .prop_map(|(saved, agent, path, output_path, bytes, snapshot)| {
                crate::model::agent::action_result::AgentFileContentsResult {
                    saved,
                    agent_id: generated_agent_id(&agent),
                    path,
                    output_path: output_path.into(),
                    bytes: bytes as usize,
                    source: snapshot.map_or(
                        crate::model::agent::action_result::AgentFileSource::Live,
                        |oplog_index| {
                            crate::model::agent::action_result::AgentFileSource::Snapshot {
                                oplog_index,
                            }
                        },
                    ),
                }
            }),
    )
}

fn arb_agent_resume_result() -> OutputDocumentStrategy {
    serialized_output(
        (any::<bool>(), arb_small_string()).prop_map(|(resumed, agent)| {
            crate::model::agent::action_result::AgentResumeResult {
                resumed,
                agent_id: generated_agent_id(&agent),
            }
        }),
    )
}

fn arb_agent_simulate_crash_result() -> OutputDocumentStrategy {
    serialized_output(
        (any::<bool>(), arb_small_string()).prop_map(|(simulated, agent)| {
            crate::model::agent::action_result::AgentSimulateCrashResult {
                simulated,
                agent_id: generated_agent_id(&agent),
            }
        }),
    )
}

fn arb_account_delete_result() -> OutputDocumentStrategy {
    serialized_output(
        (any::<bool>(), arb_small_string()).prop_map(|(deleted, account_id)| {
            crate::model::account::AccountDeleteView {
                deleted,
                account_id: golem_common::model::account::AccountId(
                    uuid::Uuid::parse_str(&account_id).expect("generated UUID should parse"),
                ),
            }
        }),
    )
}

fn arb_account_get_result() -> OutputDocumentStrategy {
    serialized_output(arb_account().prop_map(crate::model::account::AccountGetView))
}

fn arb_account_limits_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            arb_small_u64(),
            arb_small_u64(),
            proptest::option::of(arb_small_u64()),
            arb_small_u64(),
            any::<bool>(),
            any::<bool>(),
            arb_uuid(),
            prop_oneof![
                Just(golem_common::model::account_usage::AdminResourceGrantDimension::MonthlyComputeGcu),
                Just(golem_common::model::account_usage::AdminResourceGrantDimension::MonthlyMemoryGbSeconds),
                Just(golem_common::model::account_usage::AdminResourceGrantDimension::MonthlyDurableStorageGbMonth),
                Just(golem_common::model::account_usage::AdminResourceGrantDimension::MonthlyEphemeralStorageGbMonth),
                Just(golem_common::model::account_usage::AdminResourceGrantDimension::MaxMemoryPerAgent),
                Just(golem_common::model::account_usage::AdminResourceGrantDimension::MaxStoragePerAgent),
            ],
            prop_oneof![
                Just(golem_common::model::account_usage::AdminResourceGrantReason::Promotional),
                Just(golem_common::model::account_usage::AdminResourceGrantReason::Support),
            ],
            prop_oneof![
                Just(golem_common::model::account_usage::MeteringStatus::Enabled),
                Just(golem_common::model::account_usage::MeteringStatus::Disabled),
                Just(golem_common::model::account_usage::MeteringStatus::Unknown),
            ],
        )
            .prop_map(
                |(
                    effective_value,
                    plan_default,
                    override_value,
                    ceiling,
                    user_configurable,
                    storage_enabled,
                    account_id,
                    grant_dimension,
                    grant_reason,
                    metering,
                )| {
                    let mut storage = golem_common::model::account_usage::StorageLimit::resolve(
                        storage_enabled,
                        plan_default,
                        override_value,
                        ceiling,
                        user_configurable,
                    );
                    let mut memory = golem_common::model::account_usage::MemoryLimit::resolve(
                        plan_default,
                        override_value,
                        ceiling,
                        user_configurable,
                    );
                    let (plan_amount, resolved_monthly_amount, usage, remaining, allow_overage_usage, behavior) = match metering {
                        golem_common::model::account_usage::MeteringStatus::Enabled => (
                            Some(plan_default),
                            Some(plan_default),
                            Some(effective_value as f64),
                            Some(ceiling as f64),
                            Some(0.5),
                            Some(golem_common::model::account_usage::MonthlyLimitBehavior::IncludedAllowance),
                        ),
                        golem_common::model::account_usage::MeteringStatus::Disabled => {
                            (None, None, None, None, None, None)
                        }
                        golem_common::model::account_usage::MeteringStatus::Unknown => {
                            (None, None, None, None, None, None)
                        }
                    };
                    let grant = golem_common::model::account_usage::AdminResourceGrant {
                        dimension: grant_dimension,
                        value: effective_value,
                        reason: grant_reason,
                        actor_account_id:
                            golem_common::model::account::AccountId(account_id),
                        granted_at: JiffTimestamp::new(
                            1_700_000_000,
                            0,
                        )
                        .unwrap(),
                        expires_at: Some(
                            JiffTimestamp::new(1_800_000_000, 0).unwrap(),
                        ),
                    };
                    let active_grant = |dimension| {
                        (metering == golem_common::model::account_usage::MeteringStatus::Enabled
                            && grant_dimension == dimension)
                            .then(|| grant.clone())
                    };
                    memory.active_admin_grant =
                        (grant_dimension
                            == golem_common::model::account_usage::AdminResourceGrantDimension::MaxMemoryPerAgent)
                            .then(|| grant.clone());
                    if storage_enabled {
                        storage.active_admin_grant =
                            (grant_dimension
                                == golem_common::model::account_usage::AdminResourceGrantDimension::MaxStoragePerAgent)
                                .then(|| grant.clone());
                    }
                    crate::model::account::AccountLimitsView::new(
                        golem_common::model::account_usage::AccountResourcePolicy {
                            account_id: golem_common::model::account::AccountId(account_id),
                            monthly_usage_mode: golem_common::model::account_usage::MonthlyUsageMode::AllowOverage,
                            overage_allowed_by_plan: true,
                            latest_owner_transition: Some(
                                golem_common::model::account_usage::MonthlyUsageModeTransition {
                                    actor_account_id: golem_common::model::account::AccountId(account_id),
                                    changed_at: JiffTimestamp::new(1_700_000_000, 0).unwrap(),
                                    source: golem_common::model::account_usage::MonthlyUsageModeTransitionSource::Owner,
                                    previous_mode: golem_common::model::account_usage::MonthlyUsageMode::HardLimit,
                                    new_mode: golem_common::model::account_usage::MonthlyUsageMode::AllowOverage,
                                },
                            ),
                            monthly: golem_common::model::account_usage::MonthlyResourceLimits {
                                compute_gcu: golem_common::model::account_usage::MonthlyComputeLimit {
                                    metering,
                                    plan_amount,
                                    active_admin_grant: active_grant(golem_common::model::account_usage::AdminResourceGrantDimension::MonthlyComputeGcu),
                                    resolved_monthly_amount,
                                    usage,
                                    remaining,
                                    allow_overage_usage,
                                    unit: golem_common::model::account_usage::MonthlyComputeUnit::Gcu,
                                    behavior,
                                },
                                memory_gb_seconds: golem_common::model::account_usage::MonthlyMemoryLimit {
                                    metering,
                                    plan_amount,
                                    active_admin_grant: active_grant(golem_common::model::account_usage::AdminResourceGrantDimension::MonthlyMemoryGbSeconds),
                                    resolved_monthly_amount,
                                    usage: usage.map(|value| value as u64),
                                    remaining: remaining.map(|value| value as u64),
                                    allow_overage_usage,
                                    unit: golem_common::model::account_usage::MonthlyMemoryUnit::GbSeconds,
                                    behavior,
                                },
                                durable_storage_gb_month: golem_common::model::account_usage::MonthlyStorageLimit {
                                    metering,
                                    plan_amount,
                                    active_admin_grant: active_grant(golem_common::model::account_usage::AdminResourceGrantDimension::MonthlyDurableStorageGbMonth),
                                    resolved_monthly_amount,
                                    usage,
                                    remaining,
                                    allow_overage_usage,
                                    unit: golem_common::model::account_usage::MonthlyStorageUnit::GbMonth,
                                    behavior,
                                },
                                ephemeral_storage_gb_month: golem_common::model::account_usage::MonthlyStorageLimit {
                                    metering,
                                    plan_amount,
                                    active_admin_grant: active_grant(golem_common::model::account_usage::AdminResourceGrantDimension::MonthlyEphemeralStorageGbMonth),
                                    resolved_monthly_amount,
                                    usage,
                                    remaining,
                                    allow_overage_usage,
                                    unit: golem_common::model::account_usage::MonthlyStorageUnit::GbMonth,
                                    behavior,
                                },
                            },
                            max_memory_per_agent: memory,
                            max_storage_per_agent: storage,
                        },
                    )
                },
            ),
    )
}

fn arb_account_new_result() -> OutputDocumentStrategy {
    serialized_output(arb_account().prop_map(crate::model::account::AccountNewView))
}

fn arb_account_update_result() -> OutputDocumentStrategy {
    serialized_output(arb_account().prop_map(crate::model::account::AccountUpdateView))
}

fn arb_account_usage_view() -> BoxedStrategy<crate::model::account::AccountUsageView> {
    (
        0.0f64..1_000_000.0,
        arb_small_u64(),
        0.0f64..1_000_000.0,
        0.0f64..1_000_000.0,
        1900i32..=2200,
        1u32..=12,
        prop_oneof![
            Just(golem_common::model::account_usage::MeteringStatus::Enabled),
            Just(golem_common::model::account_usage::MeteringStatus::Disabled),
            Just(golem_common::model::account_usage::MeteringStatus::Unknown),
        ],
    )
        .prop_map(
            |(
                compute_gcu,
                memory_gb_seconds,
                durable_storage_gb_month,
                ephemeral_storage_gb_month,
                year,
                month,
                metering_status,
            )| {
                crate::model::account::AccountUsageView {
                    usage: golem_common::model::account_usage::AccountUsageMetrics {
                        compute_gcu,
                        memory_gb_seconds,
                        durable_storage_gb_month,
                        ephemeral_storage_gb_month,
                        period: golem_common::model::account_usage::AccountUsagePeriod {
                            year,
                            month,
                        },
                        as_of: "2026-04-02T03:04:05Z".parse().unwrap(),
                        metering: golem_common::model::account_usage::AccountUsageMetering {
                            compute: metering_status,
                            memory: metering_status,
                            durable_storage: metering_status,
                            ephemeral_storage: metering_status,
                        },
                    },
                }
            },
        )
        .boxed()
}

fn arb_account_usage_result() -> OutputDocumentStrategy {
    serialized_output(arb_account_usage_view())
}

fn arb_account_usage_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_account_usage_view(), 0..4)
            .prop_map(|usage| crate::model::account::AccountUsageListView { usage }),
    )
}

fn arb_account() -> BoxedStrategy<golem_client::model::Account> {
    (
        arb_uuid(),
        arb_small_u64(),
        arb_small_string(),
        arb_small_string(),
        arb_uuid(),
        proptest::collection::vec(arb_account_role(), 0..4),
        arb_uuid(),
    )
        .prop_map(
            |(id, revision, name, email, plan_id, roles, account_root_card_id)| {
                golem_client::model::Account {
                    id: golem_common::model::account::AccountId(id),
                    revision: golem_common::model::account::AccountRevision::new(revision)
                        .expect("generated revision should be valid"),
                    name,
                    email: golem_common::model::account::AccountEmail::new(email),
                    plan_id: golem_common::model::plan::PlanId(plan_id),
                    roles,
                    account_root_card_id: golem_common::model::card::CardId(account_root_card_id),
                }
            },
        )
        .boxed()
}

fn arb_account_role() -> BoxedStrategy<golem_common::model::auth::AccountRole> {
    prop_oneof![
        Just(golem_common::model::auth::AccountRole::Admin),
        Just(golem_common::model::auth::AccountRole::MarketingAdmin),
        Just(golem_common::model::auth::AccountRole::BuiltinPluginOwner),
    ]
    .boxed()
}

fn arb_permission_share_delete_result() -> OutputDocumentStrategy {
    serialized_output((any::<bool>(), arb_small_string()).prop_map(
        |(deleted, permission_share_id)| crate::model::account::PermissionShareDeleteView {
            deleted,
            permission_share_id: golem_common::model::permission_share::PermissionShareId(
                uuid::Uuid::parse_str(&permission_share_id).expect("generated UUID should parse"),
            ),
        },
    ))
}

fn arb_permission_share_get_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_permission_share().prop_map(crate::model::account::PermissionShareGetView),
    )
}

fn arb_permission_share_new_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_permission_share().prop_map(crate::model::account::PermissionShareNewView),
    )
}

fn arb_permission_share_update_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_permission_share().prop_map(crate::model::account::PermissionShareUpdateView),
    )
}

fn arb_permission_share_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_permission_share(), 0..5).prop_map(|permission_shares| {
            crate::model::account::PermissionShareListView { permission_shares }
        }),
    )
}

fn arb_permission_share() -> BoxedStrategy<golem_client::model::PermissionShare> {
    (
        arb_uuid(),
        arb_small_u64(),
        arb_uuid(),
        arb_uuid(),
        arb_small_string(),
        proptest::option::of(arb_uuid()),
        arb_permission_share_data(),
    )
        .prop_map(
            |(id, revision, owner_account_id, target_account_id, name, current_card_id, data)| {
                golem_client::model::PermissionShare {
                    id: golem_common::model::permission_share::PermissionShareId(id),
                    revision: golem_common::model::permission_share::PermissionShareRevision::new(
                        revision,
                    )
                    .expect("generated revision should be valid"),
                    owner_account_id: golem_common::model::account::AccountId(owner_account_id),
                    target_account_id: golem_common::model::account::AccountId(target_account_id),
                    name: golem_common::model::permission_share::PermissionShareName(name),
                    current_card_id: current_card_id.map(golem_common::model::card::CardId),
                    data,
                }
            },
        )
        .boxed()
}

fn arb_permission_share_data()
-> BoxedStrategy<golem_common::model::permission_share::PermissionShareData> {
    (
        proptest::collection::vec(arb_small_string(), 0..4),
        proptest::collection::vec(arb_small_string(), 0..4),
        proptest::collection::vec(arb_small_string(), 0..4),
        proptest::collection::vec(arb_small_string(), 0..4),
    )
        .prop_map(
            |(lower_positive, lower_negative, upper_positive, upper_negative)| {
                golem_common::model::permission_share::PermissionShareData {
                    lower_positive,
                    lower_negative,
                    upper_positive,
                    upper_negative,
                }
            },
        )
        .boxed()
}

fn arb_card_get_result() -> OutputDocumentStrategy {
    serialized_output(arb_stored_card().prop_map(crate::model::card::CardGetView))
}

fn arb_card_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_stored_card(), 0..5)
            .prop_map(|cards| crate::model::card::CardListView { cards }),
    )
}

fn arb_card_revoke_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_uuid(), 0..5)
            .prop_map(|revoked_card_ids| crate::model::card::CardRevokeView { revoked_card_ids }),
    )
}

fn arb_card_list_deployment_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            0u64..1000,
            proptest::collection::vec(arb_declared_initial_card(), 0..4),
        )
            .prop_map(|(deployment_revision, cards)| {
                crate::model::card::DeploymentInitialCardsView::new(deployment_revision, cards)
            }),
    )
}

fn arb_card_list_at_creation_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            arb_uuid(),
            proptest::bool::ANY,
            0u64..1000,
            proptest::collection::vec(
                (arb_timestamp(), 0u64..1000).prop_map(|(timestamp, target_revision)| {
                    crate::model::card::ActorRevisionUpdate {
                        timestamp,
                        target_revision,
                    }
                }),
                0..3,
            ),
            arb_declared_initial_card(),
        )
            .prop_map(
                |(agent_id, forked, current_revision, successful_updates, card)| {
                    crate::model::card::AgentInitialCardAtCreationView::new(
                        agent_id,
                        forked,
                        current_revision,
                        successful_updates,
                        card,
                    )
                },
            ),
    )
}

fn arb_declared_initial_card() -> BoxedStrategy<crate::model::card::DeclaredInitialCard> {
    (
        arb_small_string(),
        arb_small_string(),
        arb_uuid(),
        0u64..1000,
        proptest::collection::vec(arb_small_string(), 0..4),
        proptest::collection::vec(arb_small_string(), 0..4),
        proptest::collection::vec(arb_small_string(), 0..4),
        proptest::collection::vec(arb_small_string(), 0..4),
    )
        .prop_map(
            |(
                agent_type,
                component_name,
                component_id,
                component_revision,
                lower_positive,
                lower_negative,
                upper_positive,
                upper_negative,
            )| crate::model::card::DeclaredInitialCard {
                agent_type,
                component_name,
                component_id,
                component_revision,
                lower_positive,
                lower_negative,
                upper_positive,
                upper_negative,
            },
        )
        .boxed()
}

fn arb_stored_card() -> BoxedStrategy<golem_client::model::StoredCard> {
    prop_oneof![
        arb_card().prop_map(golem_client::model::StoredCard::Concrete),
        arb_client_polymorphic_card().prop_map(golem_client::model::StoredCard::Polymorphic),
    ]
    .boxed()
}

fn arb_card() -> BoxedStrategy<golem_client::model::Card> {
    (
        arb_uuid(),
        proptest::collection::vec(arb_uuid(), 0..3),
        proptest::collection::vec(arb_small_string(), 0..4),
        proptest::collection::vec(arb_small_string(), 0..4),
        proptest::collection::vec(arb_small_string(), 0..4),
        proptest::collection::vec(arb_small_string(), 0..4),
        arb_datetime(),
        proptest::option::of(arb_datetime()),
        proptest::bool::ANY,
        proptest::option::of(arb_card_managed_by()),
    )
        .prop_map(
            |(
                card_id,
                parent_ids,
                lower_positive,
                lower_negative,
                upper_positive,
                upper_negative,
                created_at,
                expires_at,
                system_card,
                managed_by,
            )| golem_client::model::Card {
                card_id,
                parent_ids,
                lower_positive,
                lower_negative,
                upper_positive,
                upper_negative,
                created_at,
                expires_at,
                system_card,
                managed_by,
            },
        )
        .boxed()
}

fn arb_client_polymorphic_card() -> BoxedStrategy<golem_client::model::PolymorphicCard> {
    (
        arb_uuid(),
        proptest::collection::vec(arb_uuid(), 0..3),
        proptest::collection::vec(arb_small_string(), 0..4),
        proptest::collection::vec(arb_small_string(), 0..4),
        proptest::collection::vec(arb_small_string(), 0..4),
        proptest::collection::vec(arb_small_string(), 0..4),
        arb_datetime(),
        proptest::option::of(arb_datetime()),
        proptest::bool::ANY,
    )
        .prop_map(
            |(
                card_id,
                parent_ids,
                lower_positive,
                lower_negative,
                upper_positive,
                upper_negative,
                created_at,
                expires_at,
                system_card,
            )| golem_client::model::PolymorphicCard {
                card_id,
                parent_ids,
                lower_positive,
                lower_negative,
                upper_positive,
                upper_negative,
                created_at,
                expires_at,
                system_card,
            },
        )
        .boxed()
}

fn arb_card_managed_by() -> BoxedStrategy<golem_client::model::CardManagedBy> {
    prop_oneof![
        arb_uuid().prop_map(|account_id| {
            golem_client::model::CardManagedBy::AccountRoot(
                golem_client::model::CardManagedByAccountRoot { account_id },
            )
        }),
        arb_uuid().prop_map(|environment_id| {
            golem_client::model::CardManagedBy::EnvironmentDefault(
                golem_client::model::CardManagedByEnvironmentDefault { environment_id },
            )
        }),
        arb_uuid().prop_map(|permission_share_id| {
            golem_client::model::CardManagedBy::PermissionShare(
                golem_client::model::CardManagedByPermissionShare {
                    permission_share_id,
                },
            )
        }),
        (arb_uuid(), arb_small_u64(), arb_small_string()).prop_map(
            |(component_id, component_revision, agent_type)| {
                golem_client::model::CardManagedBy::AgentInitial(
                    golem_client::model::CardManagedByAgentInitial {
                        component_id,
                        component_revision,
                        agent_type,
                    },
                )
            }
        ),
    ]
    .boxed()
}

fn arb_invocation_summary() -> BoxedStrategy<golem_client::model::InvocationSummary> {
    use golem_client::model::{InvocationKind, InvocationState, InvocationSummary};

    (
        arb_uuid(),
        arb_uuid(),
        prop_oneof![
            Just(InvocationState::Scheduled),
            Just(InvocationState::Pending),
            Just(InvocationState::Running),
            Just(InvocationState::Waiting),
            Just(InvocationState::Retrying),
            Just(InvocationState::Interrupted),
            Just(InvocationState::Completed),
            Just(InvocationState::BackgroundFailed),
            Just(InvocationState::Failed),
            Just(InvocationState::Cancelled),
        ],
        proptest::option::of(prop_oneof![
            Just(InvocationKind::Method),
            Just(InvocationKind::Constructor),
            Just(InvocationKind::Tool),
        ]),
        proptest::option::of(arb_small_string()),
        proptest::option::of(arb_datetime()),
        arb_datetime(),
        any::<bool>(),
    )
        .prop_map(
            |(uuid, agent, state, kind, operation, accepted_at, changed_at, cancel_requested)| {
                InvocationSummary {
                    invocation_id: format!("{agent}.{uuid}"),
                    agent_id: agent,
                    environment_id: uuid,
                    state,
                    kind,
                    operation,
                    accepted_at,
                    changed_at,
                    cancel_requested,
                }
            },
        )
        .boxed()
}

fn arb_external_typed_schema_value() -> BoxedStrategy<golem_common::schema::ExternalTypedSchemaValue>
{
    arb_value_and_type()
        .prop_filter_map("value has an external form", |typed| {
            golem_common::schema::ExternalTypedSchemaValue::try_from(typed).ok()
        })
        .boxed()
}

fn arb_invocation_outcome() -> BoxedStrategy<golem_client::model::InvocationOutcome> {
    use golem_client::model::{
        InvocationBackgroundFailure, InvocationFailure, InvocationMethodResult, InvocationOutcome,
        InvocationToolResult, NativeToolFailure, NativeToolResult, NativeToolSuccess,
    };
    use golem_common::model::tool::SerializableToolRpcError;

    prop_oneof![
        arb_external_typed_schema_value()
            .prop_map(|value| InvocationOutcome::Method(InvocationMethodResult { value })),
        proptest::option::of(arb_external_typed_schema_value()).prop_map(|result| {
            InvocationOutcome::Tool(InvocationToolResult {
                result: NativeToolResult::Success(NativeToolSuccess { result }),
            })
        }),
        arb_small_string().prop_map(|message| {
            InvocationOutcome::Tool(InvocationToolResult {
                result: NativeToolResult::Failure(NativeToolFailure {
                    error: SerializableToolRpcError::Denied(message),
                }),
            })
        }),
        arb_small_string()
            .prop_map(|error| InvocationOutcome::Failure(InvocationFailure { error })),
        (
            proptest::option::of(arb_external_typed_schema_value()),
            arb_small_string()
        )
            .prop_map(|(value, error)| {
                InvocationOutcome::BackgroundFailure(InvocationBackgroundFailure { value, error })
            }),
    ]
    .boxed()
}

fn arb_public_caller() -> BoxedStrategy<golem_common::model::caller::PublicCaller> {
    let callers: Vec<_> = sample_public_oplog_entries()
        .into_iter()
        .filter_map(|entry| {
            if let golem_common::model::oplog::PublicOplogEntry::AgentInvocationStarted(params) =
                entry
            {
                params.invocation.caller().cloned()
            } else {
                None
            }
        })
        .collect();
    proptest::sample::select(callers).boxed()
}

fn arb_invocation_get_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            arb_invocation_summary(),
            proptest::option::of(arb_invocation_outcome()),
            proptest::option::of(arb_public_caller()),
        )
            .prop_map(|(summary, result, caller)| {
                crate::model::invocation::InvocationGetView(golem_client::model::Invocation {
                    summary,
                    result,
                    caller,
                })
            }),
    )
}

fn arb_invocation_get_matches_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(
            (
                arb_invocation_summary(),
                proptest::option::of(arb_invocation_outcome()),
                proptest::option::of(arb_public_caller()),
            )
                .prop_map(|(summary, result, caller)| {
                    crate::model::invocation::InvocationGetView(golem_client::model::Invocation {
                        summary,
                        result,
                        caller,
                    })
                }),
            2..4,
        )
        .prop_map(|invocations| crate::model::invocation::InvocationGetMatchesView { invocations }),
    )
}

fn arb_invocation_list_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            proptest::collection::vec(arb_invocation_summary(), 0..4),
            proptest::option::of(arb_small_string()),
        )
            .prop_map(|(invocations, next_cursor)| {
                crate::model::invocation::InvocationListView(golem_client::model::InvocationPage {
                    invocations,
                    next_cursor,
                })
            }),
    )
}

fn arb_call_tree_leaf() -> BoxedStrategy<crate::call_tree::CallTreeNode> {
    use crate::call_tree::{CallTreeCall, CallTreeNode, CallTreeNodeState};
    let call = proptest::option::of(proptest::sample::select(vec![
        CallTreeCall::Await,
        CallTreeCall::Trigger,
        CallTreeCall::Schedule,
        CallTreeCall::Tool,
        CallTreeCall::ToolMiddleware,
    ]));
    let state = proptest::sample::select(vec![
        CallTreeNodeState::Read,
        CallTreeNodeState::Partial,
        CallTreeNodeState::Opaque,
        CallTreeNodeState::NotStarted,
    ]);
    (
        call,
        any::<u128>(),
        proptest::option::of(arb_small_string()),
        proptest::option::of(arb_small_string()),
        proptest::option::of(any::<u64>()),
        state,
    )
        .prop_map(
            |(call, agent, invocation_id, operation, start_index, state)| CallTreeNode {
                call,
                agent_id: golem_common::model::AgentId(uuid::Uuid::from_u128(agent)),
                invocation_id,
                operation,
                start_index,
                state,
                children: vec![],
            },
        )
        .boxed()
}

fn arb_call_tree_node() -> impl Strategy<Value = crate::call_tree::CallTreeNode> {
    arb_call_tree_leaf().prop_recursive(3, 12, 3, |inner| {
        (arb_call_tree_leaf(), proptest::collection::vec(inner, 0..3)).prop_map(
            |(mut node, children)| {
                node.children = children;
                node
            },
        )
    })
}

fn arb_invocation_trace_result() -> OutputDocumentStrategy {
    serialized_output(
        (arb_call_tree_node(), any::<bool>()).prop_map(|(root, complete)| {
            crate::model::invocation::InvocationTraceView(crate::call_tree::CallTree {
                root,
                complete,
            })
        }),
    )
}

fn arb_timeline_event() -> BoxedStrategy<crate::timeline::TimelineEvent> {
    use crate::timeline::{InvocationPhase, TimelineEvent};
    prop_oneof![
        (
            prop_oneof![
                Just(InvocationPhase::Pending),
                Just(InvocationPhase::Scheduled),
                Just(InvocationPhase::Started),
                Just(InvocationPhase::Returned),
                Just(InvocationPhase::Finished),
                Just(InvocationPhase::Failed),
                Just(InvocationPhase::Settled),
                Just(InvocationPhase::Cancelled),
            ],
            proptest::option::of(arb_small_string()),
            proptest::option::of(arb_public_caller()),
            proptest::option::of(arb_small_string()),
        )
            .prop_map(|(phase, operation, caller, error)| {
                TimelineEvent::Invocation {
                    phase,
                    operation,
                    caller,
                    error,
                }
            }),
        (arb_small_string(), proptest::option::of(arb_small_string()))
            .prop_map(|(function, denial)| TimelineEvent::Wait { function, denial }),
        (arb_small_string(), proptest::option::of(arb_small_string()))
            .prop_map(|(function, denial)| TimelineEvent::Call { function, denial }),
        (arb_small_string(), proptest::option::of(arb_small_string()))
            .prop_map(|(function, denial)| TimelineEvent::RejectedCall { function, denial }),
        (
            prop_oneof![
                Just("simulate-crash"),
                Just("resume"),
                Just("cancel-invocation"),
                Just("update"),
                Just("revert"),
                Just("activate-processor"),
                Just("deactivate-processor"),
            ],
            arb_public_caller(),
        )
            .prop_map(|(action, actor)| TimelineEvent::Control {
                action: action.to_string(),
                actor,
            }),
        arb_small_string().prop_map(|error| TimelineEvent::Error { error }),
    ]
    .boxed()
}

fn arb_timeline_page() -> BoxedStrategy<crate::model::timeline::TimelinePageView> {
    let entry = (
        arb_small_u64(),
        arb_timestamp(),
        proptest::option::of((arb_uuid(), arb_uuid())),
        arb_timeline_event(),
    )
        .prop_map(
            |(index, timestamp, invocation, event)| crate::timeline::TimelineEntry {
                oplog_index: golem_common::model::oplog::OplogIndex::from_u64(index),
                timestamp,
                invocation_id: invocation.map(|(agent, invocation)| {
                    golem_common::model::OwnedInvocationId::new(
                        golem_common::model::AgentId(agent),
                        golem_common::model::InvocationId(invocation),
                    )
                    .to_string()
                }),
                event,
            },
        );
    (
        proptest::collection::vec(entry, 0..6),
        proptest::option::of(arb_small_string()),
        any::<bool>(),
    )
        .prop_map(
            |(entries, cursor, incomplete)| crate::model::timeline::TimelinePageView {
                entries,
                cursor,
                incomplete,
            },
        )
        .boxed()
}

fn arb_agent_timeline_result() -> OutputDocumentStrategy {
    serialized_output(arb_timeline_page().prop_map(crate::model::timeline::AgentTimelineView))
}

fn arb_invocation_timeline_result() -> OutputDocumentStrategy {
    serialized_output(arb_timeline_page().prop_map(crate::model::timeline::InvocationTimelineView))
}

fn arb_diff_entry() -> BoxedStrategy<crate::oplog_diff::DiffEntry> {
    use crate::oplog_diff::{DiffEntry, DiffResult};
    use golem_common::model::oplog::{
        AgentInvocationOutputParameters, FallibleResultParameters, PublicAgentInvocationResult,
    };
    use golem_common::schema::proptest_strategies::typed_schema_value_strategy;
    let result = prop_oneof![
        typed_schema_value_strategy().prop_map(DiffResult::Value),
        typed_schema_value_strategy().prop_map(|output| {
            DiffResult::Invocation(PublicAgentInvocationResult::AgentMethod(
                AgentInvocationOutputParameters { output },
            ))
        }),
        proptest::option::of(arb_small_string()).prop_map(|error| {
            DiffResult::Invocation(PublicAgentInvocationResult::LoadSnapshot(
                FallibleResultParameters { error },
            ))
        }),
        arb_small_string().prop_map(DiffResult::Text),
    ];
    (
        arb_small_u64(),
        proptest::option::of(arb_small_u64()),
        arb_small_string(),
        proptest::option::of(arb_small_string()),
        proptest::option::of(typed_schema_value_strategy()),
        proptest::option::of(result),
        proptest::option::of((
            proptest::collection::vec(any::<u8>(), 0..100),
            any::<bool>(),
        )),
        proptest::option::of(arb_small_u64()),
        any::<bool>(),
    )
        .prop_map(
            |(index, end, kind, function, request, result, body, start_offset, call_compared)| {
                DiffEntry {
                    oplog_index: golem_common::model::oplog::OplogIndex::from_u64(index),
                    end_index: end.map(golem_common::model::oplog::OplogIndex::from_u64),
                    kind,
                    function,
                    request,
                    result,
                    request_body: body.map(|(bytes, complete)| {
                        crate::oplog_diff::RequestBody::of(&bytes, complete)
                    }),
                    start_offset: start_offset.filter(|_| call_compared),
                    call_compared,
                }
            },
        )
        .boxed()
}

fn arb_diff_page() -> BoxedStrategy<crate::model::oplog_diff::DiffPageView> {
    let pair = (
        1..1000u64,
        proptest::option::of(arb_diff_entry()),
        proptest::option::of(arb_diff_entry()),
    )
        .prop_map(|(position, a, b)| crate::oplog_diff::DiffPair { position, a, b });
    let alignment = prop_oneof![
        Just(crate::oplog_diff::DiffAlignment::Entry),
        Just(crate::oplog_diff::DiffAlignment::Call),
    ];
    let not_compared = (1..1000u64, 0..1000u64, 0..1000u64).prop_map(|(position, a, b)| {
        crate::oplog_diff::NotCompared {
            position,
            a: golem_common::model::oplog::OplogIndex::from_u64(a),
            b: golem_common::model::oplog::OplogIndex::from_u64(b),
        }
    });
    (
        alignment,
        arb_small_u64(),
        proptest::collection::vec(pair, 0..4),
        proptest::collection::vec(not_compared, 0..3),
        proptest::option::of(arb_small_string()),
        any::<bool>(),
    )
        .prop_map(
            |(alignment, common, pairs, not_compared, cursor, incomplete)| {
                crate::model::oplog_diff::DiffPageView {
                    alignment,
                    common,
                    pairs,
                    not_compared,
                    cursor,
                    incomplete,
                }
            },
        )
        .boxed()
}

fn arb_agent_diff_result() -> OutputDocumentStrategy {
    serialized_output(arb_diff_page().prop_map(crate::model::oplog_diff::AgentDiffView))
}

fn arb_invocation_diff_result() -> OutputDocumentStrategy {
    serialized_output(arb_diff_page().prop_map(crate::model::oplog_diff::InvocationDiffView))
}

fn arb_invocation_cancel_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_invocation_summary().prop_map(crate::model::invocation::InvocationCancelView),
    )
}

fn arb_agent_delete_all_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            any::<bool>(),
            proptest::collection::vec(arb_agent_deletion_meta(), 0..5),
            proptest::collection::vec(arb_agent_action_error(), 0..3),
        )
            .prop_map(|(deleted, agents, errors)| {
                crate::model::agent::action_result::AgentDeleteAllView {
                    deleted,
                    agents,
                    errors,
                }
            }),
    )
}

fn arb_agent_redeploy_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            any::<bool>(),
            proptest::collection::vec(arb_agent_redeployment_meta(), 0..5),
            proptest::collection::vec(arb_agent_action_error(), 0..3),
        )
            .prop_map(|(redeployed, agents, errors)| {
                crate::model::agent::action_result::AgentRedeployResult {
                    redeployed,
                    agents,
                    errors,
                }
            }),
    )
}

fn arb_agent_revert_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            any::<bool>(),
            arb_small_string(),
            proptest::option::of(arb_small_u64()),
            proptest::option::of(arb_small_u64()),
        )
            .prop_map(
                |(reverted, agent, last_oplog_index, number_of_invocations)| {
                    crate::model::agent::action_result::AgentRevertResult {
                        reverted,
                        agent_id: generated_agent_id(&agent),
                        last_oplog_index,
                        number_of_invocations,
                    }
                },
            ),
    )
}

fn arb_agent_processor_toggle_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            any::<bool>(),
            arb_small_string(),
            arb_small_string(),
            0i32..1000,
        )
            .prop_map(|(activated, agent, processor, priority)| {
                crate::model::agent::action_result::AgentProcessorToggleResult {
                    activated,
                    agent_id: generated_agent_id(&agent),
                    processor,
                    priority,
                }
            }),
    )
}

fn arb_token_delete_result() -> OutputDocumentStrategy {
    serialized_output(
        (any::<bool>(), arb_small_string()).prop_map(|(deleted, token_id)| {
            crate::model::token::TokenDeleteView {
                deleted,
                token_id: golem_common::model::auth::TokenId(
                    uuid::Uuid::parse_str(&token_id).expect("generated UUID should parse"),
                ),
            }
        }),
    )
}

fn arb_token_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_token(), 0..5)
            .prop_map(|tokens| crate::model::token::TokenListView { tokens }),
    )
}

fn arb_token_new_result() -> OutputDocumentStrategy {
    serialized_output(arb_token_with_secret().prop_map(crate::model::token::TokenNewView))
}

fn arb_token() -> BoxedStrategy<golem_common::model::auth::Token> {
    (arb_uuid(), arb_uuid(), arb_datetime(), arb_datetime())
        .prop_map(
            |(id, account_id, created_at, expires_at)| golem_common::model::auth::Token {
                id: golem_common::model::auth::TokenId(id),
                account_id: golem_common::model::account::AccountId(account_id),
                created_at,
                expires_at,
            },
        )
        .boxed()
}

fn arb_token_with_secret() -> BoxedStrategy<golem_common::model::auth::TokenWithSecret> {
    (
        arb_uuid(),
        arb_uuid(),
        arb_small_string(),
        arb_datetime(),
        arb_datetime(),
    )
        .prop_map(|(id, account_id, secret, created_at, expires_at)| {
            golem_common::model::auth::TokenWithSecret {
                id: golem_common::model::auth::TokenId(id),
                secret: golem_common::model::auth::TokenSecret::trusted(secret),
                account_id: golem_common::model::account::AccountId(account_id),
                created_at,
                expires_at,
            }
        })
        .boxed()
}

fn arb_api_domain_delete_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            any::<bool>(),
            arb_small_string(),
            arb_small_string(),
            arb_small_string(),
        )
            .prop_map(|(deleted, domain, id, environment_id)| {
                crate::model::http_api::domain::DomainRegistrationDeleteView {
                    deleted,
                    domain: golem_common::model::domain_registration::Domain(domain),
                    id: golem_common::model::domain_registration::DomainRegistrationId(
                        uuid::Uuid::parse_str(&id).expect("generated UUID should parse"),
                    ),
                    environment_id: golem_common::model::environment::EnvironmentId(
                        uuid::Uuid::parse_str(&environment_id)
                            .expect("generated UUID should parse"),
                    ),
                }
            }),
    )
}

fn arb_api_domain_register_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_domain_registration()
            .prop_map(crate::model::http_api::domain::DomainRegistrationNewView),
    )
}

fn arb_api_domain_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_domain_registration(), 0..5)
            .prop_map(|domains| crate::model::http_api::domain::HttpApiDomainListView { domains }),
    )
}

fn arb_domain_registration()
-> BoxedStrategy<golem_common::model::domain_registration::DomainRegistration> {
    (arb_uuid(), arb_uuid(), arb_small_string())
        .prop_map(|(id, environment_id, domain)| {
            golem_common::model::domain_registration::DomainRegistration {
                id: golem_common::model::domain_registration::DomainRegistrationId(id),
                environment_id: golem_common::model::environment::EnvironmentId(environment_id),
                domain: golem_common::model::domain_registration::Domain(domain),
            }
        })
        .boxed()
}

fn arb_api_deployment_get_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_http_api_deployment()
            .prop_map(crate::model::http_api::deployment::HttpApiDeploymentGetView),
    )
}

fn arb_api_deployment_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_http_api_deployment(), 0..5).prop_map(|deployments| {
            crate::model::http_api::deployment::HttpApiDeploymentListView { deployments }
        }),
    )
}

fn arb_http_api_deployment() -> BoxedStrategy<golem_client::model::HttpApiDeployment> {
    (
        arb_uuid(),
        arb_small_u64(),
        arb_uuid(),
        arb_small_string(),
        proptest::bool::ANY,
        proptest::collection::btree_map(
            arb_agent_type_name(),
            arb_http_api_deployment_agent_options(),
            0..4,
        ),
        arb_small_string(),
        arb_small_string(),
        arb_datetime(),
    )
        .prop_map(
            |(
                id,
                revision,
                environment_id,
                domain,
                use_http,
                agents,
                webhooks_prefix,
                openapi_endpoint_prefix,
                created_at,
            )| {
                golem_client::model::HttpApiDeployment {
                    tools: BTreeMap::from([(
                        golem_common::model::tool::ToolName::try_from("ledger").unwrap(),
                        golem_common::model::http_api_deployment::HttpApiDeploymentToolOptions {
                            security_scheme: Some(golem_common::model::security_scheme::SecuritySchemeName("login".into())),
                            include: Some(vec!["ledger.post".into()]),
                            exclude: None,
                            routes: Some(BTreeMap::from([("ledger.post".into(), golem_common::model::http_api_deployment::HttpApiDeploymentToolRouteOptions {})])),
                        },
                    )]),
                    scheme: if use_http {
                        golem_common::model::http_api_deployment::HttpApiDeploymentScheme::Http
                    } else {
                        golem_common::model::http_api_deployment::HttpApiDeploymentScheme::Https
                    },
                    id: golem_common::model::http_api_deployment::HttpApiDeploymentId(id),
                    revision:
                        golem_common::model::http_api_deployment::HttpApiDeploymentRevision::new(
                            revision,
                        )
                        .expect("generated revision should be valid"),
                    environment_id: golem_common::model::environment::EnvironmentId(environment_id),
                    domain: golem_common::model::domain_registration::Domain(domain.clone()),
                    hash: golem_common::model::diff::Hash::new(blake3::hash(domain.as_bytes())),
                    agents,
                    webhooks_prefix,
                    openapi_endpoint_prefix,
                    created_at,
                }
            },
        )
        .boxed()
}

fn arb_agent_type_name() -> BoxedStrategy<golem_common::model::agent::AgentTypeName> {
    arb_small_string()
        .prop_map(golem_common::model::agent::AgentTypeName)
        .boxed()
}

fn arb_http_api_deployment_agent_options()
-> BoxedStrategy<golem_common::model::http_api_deployment::HttpApiDeploymentAgentOptions> {
    proptest::option::of(prop_oneof![
            arb_small_string().prop_map(|header_name| {
                golem_common::model::http_api_deployment::HttpApiDeploymentAgentSecurity::TestSessionHeader(
                    golem_common::model::http_api_deployment::TestSessionHeaderAgentSecurity { header_name },
                )
            }),
            arb_small_string().prop_map(|security_scheme| {
                golem_common::model::http_api_deployment::HttpApiDeploymentAgentSecurity::SecurityScheme(
                    golem_common::model::http_api_deployment::SecuritySchemeAgentSecurity {
                        security_scheme: golem_common::model::security_scheme::SecuritySchemeName(security_scheme),
                    },
                )
            }),
        ])
        .prop_map(|security| {
            golem_common::model::http_api_deployment::HttpApiDeploymentAgentOptions {
                security,
            }
        })
        .boxed()
}

fn arb_created_or_updated() -> impl Strategy<Value = crate::model::create_action::CreateAction> {
    use crate::model::create_action::CreateAction;

    prop_oneof![Just(CreateAction::Created), Just(CreateAction::Updated)]
}

fn arb_api_security_scheme_create_result() -> OutputDocumentStrategy {
    serialized_output((arb_created_or_updated(), arb_security_scheme()).prop_map(
        |(action, security_scheme)| {
            crate::model::http_api::security::HttpSecuritySchemeCreateView {
                action,
                security_scheme,
            }
        },
    ))
}

fn arb_api_security_scheme_delete_result() -> OutputDocumentStrategy {
    serialized_output(arb_security_scheme().prop_map(|scheme| {
        crate::model::http_api::security::HttpSecuritySchemeDeleteView::from(scheme)
    }))
}

fn arb_api_security_scheme_get_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_security_scheme().prop_map(crate::model::http_api::security::HttpSecuritySchemeGetView),
    )
}

fn arb_api_security_scheme_update_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_security_scheme()
            .prop_map(crate::model::http_api::security::HttpSecuritySchemeUpdateView),
    )
}

fn arb_api_security_scheme_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_security_scheme(), 0..5).prop_map(|security_schemes| {
            crate::model::http_api::security::HttpSecuritySchemeListView { security_schemes }
        }),
    )
}

fn arb_security_scheme() -> BoxedStrategy<golem_client::model::SecuritySchemeDto> {
    (
        arb_uuid(),
        arb_small_u64(),
        arb_small_string(),
        arb_uuid(),
        arb_security_scheme_provider(),
        arb_small_string(),
        arb_url_string(),
        proptest::collection::vec(arb_small_string(), 0..5),
        arb_security_scheme_login(),
    )
        .prop_map(
            |(
                id,
                revision,
                name,
                environment_id,
                provider_type,
                client_id,
                redirect_url,
                scopes,
                login,
            )| {
                golem_client::model::SecuritySchemeDto {
                    id: golem_common::model::security_scheme::SecuritySchemeId(id),
                    revision: golem_common::model::security_scheme::SecuritySchemeRevision::new(
                        revision,
                    )
                    .expect("generated revision should be valid"),
                    name: golem_common::model::security_scheme::SecuritySchemeName(name),
                    environment_id: golem_common::model::environment::EnvironmentId(environment_id),
                    provider_type,
                    client_id,
                    redirect_url,
                    scopes,
                    login,
                }
            },
        )
        .boxed()
}

fn arb_security_scheme_login()
-> BoxedStrategy<golem_common::model::security_scheme::SecuritySchemeLogin> {
    prop_oneof![
        Just(
            golem_common::model::security_scheme::SecuritySchemeLogin::Cookie(
                golem_schema::Empty {}
            )
        ),
        (
            proptest::collection::vec(arb_url_string(), 1..5),
            proptest::collection::vec(
                arb_small_string().prop_map(|subdomain| format!("https://{subdomain}.example.com")),
                1..5,
            ),
        )
            .prop_map(|(redirect_uris, origins)| {
                golem_common::model::security_scheme::SecuritySchemeLogin::AuthorizationCodePkce(
                    golem_common::model::security_scheme::AuthorizationCodePkceConfig {
                        redirect_uris,
                        origins,
                    },
                )
            }),
    ]
    .boxed()
}

fn arb_security_scheme_provider() -> BoxedStrategy<golem_common::model::security_scheme::Provider> {
    prop_oneof![
        Just(golem_common::model::security_scheme::Provider::Google(
            golem_schema::Empty {}
        )),
        Just(golem_common::model::security_scheme::Provider::Facebook(
            golem_schema::Empty {}
        )),
        Just(golem_common::model::security_scheme::Provider::Microsoft(
            golem_schema::Empty {}
        )),
        Just(golem_common::model::security_scheme::Provider::Gitlab(
            golem_schema::Empty {}
        )),
        (arb_small_string(), arb_url_string()).prop_map(|(name, issuer_url)| {
            golem_common::model::security_scheme::Provider::Custom(
                golem_common::model::security_scheme::CustomProvider { name, issuer_url },
            )
        }),
    ]
    .boxed()
}

fn arb_new_app_result() -> OutputDocumentStrategy {
    serialized_output(
        (any::<bool>(), arb_small_string(), arb_small_string()).prop_map(
            |(created, application_name, application_dir)| crate::model::app::NewAppResult {
                created,
                application_name,
                application_dir: PathBuf::from(application_dir),
            },
        ),
    )
}

fn arb_package_digest() -> OutputDocumentStrategy {
    use crate::package::{ExportKind, OmittedExport, PackageDigest};
    serialized_output(
        (any::<[u8; 32]>(), any::<bool>()).prop_map(|(bytes, has_exports)| {
            use sha2::{Digest, Sha256};
            PackageDigest {
                digest: format!("sha256:{:x}", Sha256::digest(bytes)),
                omitted_exports: if has_exports {
                    vec![
                        OmittedExport {
                            kind: ExportKind::HttpApi,
                            name: "api.example.com".into(),
                        },
                        OmittedExport {
                            kind: ExportKind::Mcp,
                            name: "mcp.example.com".into(),
                        },
                    ]
                } else {
                    vec![]
                },
            }
        }),
    )
}

fn arb_package_install_result() -> OutputDocumentStrategy {
    serialized_output(
        (arb_small_string(), arb_small_string(), any::<[u8; 32]>()).prop_map(
            |(name, version, bytes)| {
                use sha2::{Digest, Sha256};
                crate::package::PackageInstallResult {
                    name,
                    version,
                    digest: format!("sha256:{:x}", Sha256::digest(bytes)),
                }
            },
        ),
    )
}

fn arb_template_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_template_description(), 0..5)
            .prop_map(|templates| crate::app::template::TemplateListView { templates }),
    )
}

fn arb_template_description() -> BoxedStrategy<crate::app::template::TemplateDescription> {
    (arb_small_string(), arb_guest_language(), arb_small_string())
        .prop_map(
            |(name, language, description)| crate::app::template::TemplateDescription {
                name,
                language,
                description,
            },
        )
        .boxed()
}

fn arb_guest_language() -> BoxedStrategy<crate::model::language::GuestLanguage> {
    prop_oneof![
        Just(crate::model::language::GuestLanguage::TypeScript),
        Just(crate::model::language::GuestLanguage::Rust),
        Just(crate::model::language::GuestLanguage::Scala),
        Just(crate::model::language::GuestLanguage::MoonBit)
    ]
    .boxed()
}

fn arb_component_get_result() -> OutputDocumentStrategy {
    serialized_output(arb_component_view().prop_map(crate::model::component::ComponentGetView))
}

fn arb_component_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_component_view(), 0..5)
            .prop_map(|components| crate::model::component::ComponentListView { components }),
    )
}

fn arb_component_manifest_trace_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            arb_small_string(),
            arb_component_layer_properties(),
            proptest::option::of(proptest::collection::vec(arb_static_config_field(), 0..4)),
            proptest::collection::btree_map(
                arb_small_string().prop_map(golem_common::model::agent::AgentTypeName),
                arb_agent_layer_properties(),
                0..3,
            ),
        )
            .prop_map(|(component_name, properties, resolved_config, agents)| {
                crate::model::component::ComponentManifestTraceView {
                    component_name: golem_common::model::component::ComponentName(component_name),
                    manifest_only: resolved_config.is_none(),
                    properties,
                    resolved_config,
                    agents,
                }
            }),
    )
}

fn arb_agent_layer_id() -> BoxedStrategy<crate::model::app::AgentLayerId> {
    let agent_type = || arb_small_string().prop_map(golem_common::model::agent::AgentTypeName);
    prop_oneof![
        arb_small_string().prop_map(|name| {
            crate::model::app::AgentLayerId::Component(
                golem_common::model::component::ComponentName(name),
            )
        }),
        (agent_type(), arb_small_string()).prop_map(|(agent_type, template)| {
            crate::model::app::AgentLayerId::AgentTemplate(agent_type, template)
        }),
        agent_type().prop_map(crate::model::app::AgentLayerId::AgentPackage),
        agent_type().prop_map(crate::model::app::AgentLayerId::AgentCommon),
        agent_type().prop_map(crate::model::app::AgentLayerId::AgentEnvironmentPresets),
        agent_type().prop_map(crate::model::app::AgentLayerId::AgentCustomPresets),
    ]
    .boxed()
}

fn arb_agent_layer_properties() -> BoxedStrategy<crate::model::app::AgentLayerProperties> {
    (
        arb_agent_layer_id(),
        arb_agent_layer_id(),
        proptest::option::of(arb_small_string()),
        arb_json_value(1),
        proptest::collection::vec(arb_small_string(), 0..3),
        proptest::collection::hash_map(arb_small_string(), arb_small_string(), 1..3),
        proptest::collection::vec(arb_manifest_plugin_installation(), 1..3),
        proptest::collection::vec(
            (arb_small_string(), arb_manifest_initial_component_file()).prop_map(
                |(source, file)| crate::model::app::ProvisionFile {
                    source: PathBuf::from(source),
                    file,
                },
            ),
            1..3,
        ),
    )
        .prop_map(
            |(layer_id, second_layer_id, selection, config, grants, env, plugins, files)| {
                use crate::model::cascade::property::Property;

                let mut properties = crate::model::app::AgentLayerProperties::default();
                let selection = selection.as_ref();
                properties
                    .applied_layers
                    .push((layer_id.clone(), selection.cloned()));
                properties
                    .config
                    .apply_layer(&layer_id, selection, Some(config));
                properties.initial_card.apply_layer(
                    &layer_id,
                    selection,
                    Some(crate::model::app_raw::ManifestInitialCard {
                        lower_bound: crate::model::app_raw::ManifestInitialCardBound {
                            positive: grants.clone(),
                            negative: Vec::new(),
                        },
                        upper_bound: crate::model::app_raw::ManifestInitialCardBound {
                            positive: Vec::new(),
                            negative: grants,
                        },
                    }),
                );
                properties
                    .initial_card
                    .apply_layer(&second_layer_id, selection, None);
                properties.env.apply_layer(
                    &layer_id,
                    selection,
                    (
                        crate::model::cascade::property::map::MapMergeMode::Upsert,
                        env.into_iter().collect(),
                    ),
                );
                properties.plugins.apply_layer(
                    &layer_id,
                    selection,
                    (
                        crate::model::cascade::property::vec::VecMergeMode::Append,
                        plugins,
                    ),
                );
                properties.files.apply_layer(
                    &second_layer_id,
                    selection,
                    (
                        crate::model::cascade::property::vec::VecMergeMode::Prepend,
                        files,
                    ),
                );
                properties.tool_bindings.apply_layer(
                    &layer_id,
                    selection,
                    vec!["search".to_string()],
                );
                properties
                    .tool_bindings
                    .apply_layer(&second_layer_id, selection, vec![]);
                properties
            },
        )
        .boxed()
}

fn arb_component_layer_properties() -> BoxedStrategy<crate::model::app::ComponentLayerProperties> {
    (
        (
            arb_component_layer_id(),
            arb_component_layer_id(),
            proptest::option::of(arb_small_string()),
            proptest::option::of(arb_small_string()),
            arb_vec_merge_mode(),
            proptest::collection::vec(arb_manifest_build_command(), 1..3),
            arb_map_merge_mode(),
            proptest::collection::hash_map(
                arb_small_string(),
                proptest::collection::vec(arb_manifest_external_command(), 1..3),
                1..3,
            ),
        ),
        (
            arb_vec_merge_mode(),
            proptest::collection::vec(arb_small_string(), 1..3),
            arb_json_value(1),
            arb_json_value(1),
            arb_map_merge_mode(),
            proptest::collection::hash_map(arb_small_string(), arb_small_string(), 1..3),
            arb_vec_merge_mode(),
            proptest::collection::vec(arb_manifest_plugin_installation(), 1..3),
            arb_vec_merge_mode(),
            proptest::collection::vec(arb_manifest_initial_component_file(), 1..3),
        ),
    )
        .prop_map(|(left, right)| {
            use crate::model::cascade::property::Property;

            let (
                layer_id,
                second_layer_id,
                selection,
                component_wasm,
                _build_mode,
                build,
                _custom_commands_mode,
                custom_commands,
            ) = left;
            let (
                _clean_mode,
                clean,
                config_first,
                config_second,
                _env_mode,
                env,
                _plugins_mode,
                plugins,
                _files_mode,
                files,
            ) = right;

            let mut properties = crate::model::app::ComponentLayerProperties::default();
            let selection = selection.as_ref();

            properties.dependency_agents.apply_layer(
                &layer_id,
                selection,
                (
                    crate::model::cascade::property::vec::VecMergeMode::Append,
                    vec![
                        crate::model::app_raw::ComponentDependencyReference::Structured(
                            crate::model::app_raw::ComponentDependencyReferenceStruct {
                                component: "app:provider".to_string(),
                                name: "GeneratedAgent".to_string(),
                            },
                        ),
                    ],
                ),
            );
            properties.dependency_tools.apply_layer(
                &layer_id,
                selection,
                (
                    crate::model::cascade::property::vec::VecMergeMode::Append,
                    vec![
                        crate::model::app_raw::ComponentDependencyReference::Shortcut(
                            "search".to_string(),
                        ),
                    ],
                ),
            );

            properties
                .component_wasm
                .apply_layer(&layer_id, selection, None);
            properties
                .component_wasm
                .apply_layer(&second_layer_id, selection, component_wasm);
            properties.build.apply_layer(
                &layer_id,
                selection,
                (
                    crate::model::cascade::property::vec::VecMergeMode::Append,
                    build,
                ),
            );
            properties.clean.apply_layer(
                &layer_id,
                selection,
                (
                    crate::model::cascade::property::vec::VecMergeMode::Prepend,
                    clean,
                ),
            );
            properties.custom_commands.apply_layer(
                &layer_id,
                selection,
                (
                    crate::model::cascade::property::map::MapMergeMode::Upsert,
                    custom_commands.clone().into_iter().collect(),
                ),
            );
            properties.custom_commands.apply_layer(
                &second_layer_id,
                selection,
                (
                    crate::model::cascade::property::map::MapMergeMode::Replace,
                    custom_commands.clone().into_iter().collect(),
                ),
            );
            properties.custom_commands.apply_layer(
                &layer_id,
                selection,
                (
                    crate::model::cascade::property::map::MapMergeMode::Remove,
                    custom_commands.into_iter().collect(),
                ),
            );
            properties
                .config
                .apply_layer(&layer_id, selection, Some(config_first));
            properties
                .config
                .apply_layer(&second_layer_id, selection, Some(config_second));
            properties.node_http_routers.apply_layer(
                &layer_id,
                selection,
                Some(indexmap::IndexMap::from([(
                    "3000".to_string(),
                    crate::model::app_raw::NodeHttpRouter {
                        name: "Web".to_string(),
                        mount: "/web".to_string(),
                        auth: Some(true),
                        cors: Some(vec!["https://example.com".to_string()]),
                    },
                )])),
            );
            properties.env.apply_layer(
                &layer_id,
                selection,
                (
                    crate::model::cascade::property::map::MapMergeMode::Upsert,
                    env.clone().into_iter().collect(),
                ),
            );
            properties.env.apply_layer(
                &layer_id,
                selection,
                (
                    crate::model::cascade::property::map::MapMergeMode::Remove,
                    env.into_iter().collect(),
                ),
            );
            properties.plugins.apply_layer(
                &layer_id,
                selection,
                (
                    crate::model::cascade::property::vec::VecMergeMode::Replace,
                    plugins,
                ),
            );
            properties.files.apply_layer(
                &layer_id,
                selection,
                (
                    crate::model::cascade::property::vec::VecMergeMode::Append,
                    files.clone(),
                ),
            );
            properties.files.apply_layer(
                &second_layer_id,
                selection,
                (
                    crate::model::cascade::property::vec::VecMergeMode::Replace,
                    files,
                ),
            );
            properties.tool_bindings.apply_layer(
                &layer_id,
                selection,
                vec!["search".to_string(), "other".to_string()],
            );
            properties
                .tool_bindings
                .apply_layer(&second_layer_id, selection, vec![]);
            properties
                .tool_bindings
                .apply_layer(&layer_id, selection, vec!["search".to_string()]);
            properties.initial_card.apply_layer(
                &layer_id,
                selection,
                Some(crate::model::app_raw::ManifestInitialCard {
                    lower_bound: crate::model::app_raw::ManifestInitialCardBound {
                        positive: vec!["env(?agent) @ ?agent : read : GOLEM_AGENT_ID".to_string()],
                        negative: Vec::new(),
                    },
                    upper_bound: Default::default(),
                }),
            );
            properties
                .initial_card
                .apply_layer(&second_layer_id, selection, None);

            properties
        })
        .boxed()
}

fn arb_component_layer_id() -> BoxedStrategy<crate::model::app::ComponentLayerId> {
    prop_oneof![
        arb_small_string().prop_map(crate::model::app::ComponentLayerId::TemplateCommon),
        arb_small_string()
            .prop_map(crate::model::app::ComponentLayerId::TemplateEnvironmentPresets),
        arb_small_string().prop_map(crate::model::app::ComponentLayerId::TemplateCustomPresets),
        arb_small_string().prop_map(|name| {
            crate::model::app::ComponentLayerId::ComponentCommon(
                golem_common::model::component::ComponentName(name),
            )
        }),
        arb_small_string().prop_map(|name| {
            crate::model::app::ComponentLayerId::ComponentEnvironmentPresets(
                golem_common::model::component::ComponentName(name),
            )
        }),
        arb_small_string().prop_map(|name| {
            crate::model::app::ComponentLayerId::ComponentCustomPresets(
                golem_common::model::component::ComponentName(name),
            )
        }),
    ]
    .boxed()
}

fn arb_vec_merge_mode() -> BoxedStrategy<crate::model::cascade::property::vec::VecMergeMode> {
    prop_oneof![
        Just(crate::model::cascade::property::vec::VecMergeMode::Append),
        Just(crate::model::cascade::property::vec::VecMergeMode::Prepend),
        Just(crate::model::cascade::property::vec::VecMergeMode::Replace),
    ]
    .boxed()
}

fn arb_map_merge_mode() -> BoxedStrategy<crate::model::cascade::property::map::MapMergeMode> {
    prop_oneof![
        Just(crate::model::cascade::property::map::MapMergeMode::Upsert),
        Just(crate::model::cascade::property::map::MapMergeMode::Replace),
        Just(crate::model::cascade::property::map::MapMergeMode::Remove),
    ]
    .boxed()
}

fn arb_manifest_build_command() -> BoxedStrategy<crate::model::app_raw::BuildCommand> {
    prop_oneof![
        arb_manifest_external_command().prop_map(crate::model::app_raw::BuildCommand::External),
        (
            arb_small_string(),
            arb_small_string(),
            proptest::collection::hash_map(arb_small_string(), arb_small_string(), 0..3),
            proptest::option::of(arb_small_string()),
        )
            .prop_map(|(generate_quickjs_crate, wit, js_modules, world)| {
                crate::model::app_raw::BuildCommand::QuickJSCrate(
                    crate::model::app_raw::GenerateQuickJSCrate {
                        generate_quickjs_crate,
                        wit,
                        js_modules,
                        world,
                    },
                )
            }),
        (
            arb_small_string(),
            arb_small_string(),
            proptest::option::of(arb_small_string())
        )
            .prop_map(|(generate_quickjs_dts, wit, world)| {
                crate::model::app_raw::BuildCommand::QuickJSDTS(
                    crate::model::app_raw::GenerateQuickJSDTS {
                        generate_quickjs_dts,
                        wit,
                        world,
                    },
                )
            }),
        (arb_small_string(), arb_small_string(), arb_small_string()).prop_map(
            |(inject_to_prebuilt_quickjs, module, into)| {
                crate::model::app_raw::BuildCommand::InjectToPrebuiltQuickJs(
                    crate::model::app_raw::InjectToPrebuiltQuickJs {
                        inject_to_prebuilt_quickjs,
                        module,
                        into,
                    },
                )
            }
        ),
        (arb_small_string(), arb_small_string(), arb_small_string()).prop_map(
            |(preinitialize_js, module, into)| {
                crate::model::app_raw::BuildCommand::PreinitializeJs(
                    crate::model::app_raw::PreinitializeJs {
                        preinitialize_js,
                        module,
                        into,
                    },
                )
            }
        ),
    ]
    .boxed()
}

fn arb_manifest_external_command() -> BoxedStrategy<crate::model::app_raw::ExternalCommand> {
    (
        arb_small_string(),
        proptest::option::of(arb_small_string()),
        proptest::collection::hash_map(arb_small_string(), arb_small_string(), 0..3),
        proptest::collection::vec(arb_small_string(), 0..3),
        proptest::collection::vec(arb_small_string(), 0..3),
        proptest::collection::vec(arb_small_string(), 0..3),
        proptest::collection::vec(arb_small_string(), 0..3),
    )
        .prop_map(|(command, dir, env, rmdirs, mkdirs, sources, targets)| {
            crate::model::app_raw::ExternalCommand {
                command,
                dir,
                env: env.into_iter().collect(),
                rmdirs,
                mkdirs,
                sources,
                targets,
            }
        })
        .boxed()
}

fn arb_manifest_plugin_installation() -> BoxedStrategy<crate::model::app_raw::PluginInstallation> {
    (
        proptest::option::of(arb_small_string()),
        arb_small_string(),
        arb_small_string(),
        proptest::collection::hash_map(arb_small_string(), arb_json_value(2), 0..3),
    )
        .prop_map(|(account, name, version, parameters)| {
            crate::model::app_raw::PluginInstallation {
                installation_name: "test-installation".to_string(),
                account,
                name: Some(name),
                version: Some(version),
                component: None,
                parameters,
            }
        })
        .boxed()
}

fn arb_manifest_initial_component_file()
-> BoxedStrategy<crate::model::app_raw::InitialComponentFile> {
    (
        arb_small_string(),
        arb_small_string(),
        proptest::option::of(arb_agent_file_permissions()),
    )
        .prop_map(|(source_path, target_path, permissions)| {
            crate::model::app_raw::InitialComponentFile {
                source_path,
                target_path: golem_common::model::component::CanonicalFilePath::from_abs_str(
                    &format!("/{target_path}"),
                )
                .expect("generated path should be valid"),
                permissions,
            }
        })
        .boxed()
}

fn arb_component_view() -> BoxedStrategy<crate::model::component::ComponentView> {
    (
        arb_small_string(),
        arb_uuid(),
        arb_small_u64(),
        arb_small_u64(),
        Just(fixed_datetime()),
        arb_uuid(),
        proptest::collection::vec(arb_small_string(), 0..5),
        proptest::collection::vec(arb_agent_type(), 0..3),
        proptest::collection::btree_map(
            arb_agent_type_name(),
            arb_agent_type_provision_config(),
            0..3,
        ),
        0u8..3,
    )
        .prop_map(
            |(
                component_name,
                component_id,
                component_revision,
                component_size,
                created_at,
                environment_id,
                exports,
                agent_types,
                agent_type_provision_configs,
                middleware_scope,
            )| {
                let sample = sample_component_view();
                let mut tool_middlewares = sample.tool_middlewares;
                if middleware_scope != 0 {
                    tool_middlewares
                        .values_mut()
                        .next()
                        .unwrap()
                        .definition
                        .scope = golem_common::schema::tool::ToolMiddlewareScope::Monomorphic(
                        Box::new(golem_common::schema::tool::MonomorphicToolMiddlewareScope {
                            presented: sample.tools.values().next().unwrap().definition.clone(),
                            expected: (middleware_scope == 2)
                                .then(|| sample.tools.values().next().unwrap().definition.clone()),
                        }),
                    );
                }
                crate::model::component::ComponentView {
                    component_name: golem_common::model::component::ComponentName(component_name),
                    component_id: golem_common::model::component::ComponentId(component_id),
                    component_revision,
                    component_size,
                    created_at,
                    environment_id: golem_common::model::environment::EnvironmentId(environment_id),
                    exports,
                    agent_types,
                    oplog_processor_config: sample.oplog_processor_config,
                    agent_type_provision_configs,
                    tools: sample.tools,
                    tool_middlewares,
                    files: sample.files,
                }
            },
        )
        .boxed()
}

fn arb_agent_type_provision_config()
-> BoxedStrategy<golem_common::model::component_metadata::AgentTypeProvisionConfig> {
    (
        proptest::collection::btree_map(arb_small_string(), arb_small_string(), 0..3),
        proptest::collection::vec(arb_typed_agent_config_entry(), 0..3),
        proptest::collection::vec(arb_installed_plugin(), 0..2),
        proptest::collection::vec(arb_initial_agent_file(), 0..2),
        arb_polymorphic_card(),
    )
        .prop_map(|(env, config, plugins, files, initial_permission)| {
            let mut config = config.into_iter().map(golem_common::model::component_metadata::ConfigBinding::from).collect::<Vec<_>>();
            if let Some(binding) = config.first_mut() {
                binding.origins.push(
                    golem_common::model::component_metadata::ConfigBindingOrigin {
                        value_path: vec!["member".into()],
                        location: golem_common::model::component_metadata::ConfigOriginLocation::Manifest { file: "golem.yaml".into() },
                        source_path: vec!["config".into()],
                        layer: "prod".into(),
                    },
                );
                binding.origins.push(golem_common::model::component_metadata::ConfigBindingOrigin {
                    value_path: vec![],
                    location: golem_common::model::component_metadata::ConfigOriginLocation::Package(
                        golem_common::model::component_metadata::ConfigPackageOrigin {
                            source: "utilities.golem".into(),
                            package_digest: "sha256:package-content".into(),
                        }),
                    source_path: vec!["agents".into(), "Main".into(), "config".into()],
                    layer: "package".into(),
                });
            }
            golem_common::model::component_metadata::AgentTypeProvisionConfig {
                env,
                config,
                plugins,
                files,
                initial_permissions: initial_permission,
            }
        })
        .boxed()
}

fn arb_typed_agent_config_entry() -> BoxedStrategy<golem_common::model::agent::TypedAgentConfigEntry>
{
    (
        proptest::collection::vec(arb_small_string(), 1..3),
        arb_small_string(),
    )
        .prop_map(
            |(path, value)| golem_common::model::agent::TypedAgentConfigEntry {
                path,
                value: golem_common::schema::TypedSchemaValue::new(
                    golem_common::schema::SchemaGraph::anonymous(
                        golem_common::schema::SchemaType::string(),
                    ),
                    golem_common::schema::SchemaValue::String(value),
                ),
            },
        )
        .boxed()
}

fn arb_installed_plugin() -> BoxedStrategy<golem_common::model::component::InstalledPlugin> {
    (
        arb_uuid(),
        0i32..1000,
        proptest::collection::btree_map(arb_small_string(), arb_small_string(), 0..3),
        arb_uuid(),
        arb_small_string(),
        arb_small_string(),
        proptest::option::of(arb_uuid()),
        proptest::option::of(arb_small_u64()),
    )
        .prop_map(
            |(
                environment_plugin_grant_id,
                priority,
                parameters,
                plugin_registration_id,
                plugin_name,
                plugin_version,
                oplog_processor_component_id,
                oplog_processor_component_revision,
            )| {
                golem_common::model::component::InstalledPlugin {
                    installation_id: Default::default(),
                    installation_name: "test-installation".to_string(),
                    // An installation from a component of the application has neither a grant nor
                    // a registration.
                    environment_plugin_grant_id: (priority % 2 == 1).then_some(
                        golem_common::model::environment_plugin_grant::EnvironmentPluginGrantId(
                            environment_plugin_grant_id,
                        ),
                    ),
                    priority: golem_common::model::component::PluginPriority(priority),
                    parameters,
                    plugin_registration_id: (priority % 2 == 1).then_some(
                        golem_common::model::plugin_registration::PluginRegistrationId(
                            plugin_registration_id,
                        ),
                    ),
                    plugin_name,
                    plugin_version,
                    oplog_processor_component_id: oplog_processor_component_id
                        .map(golem_common::model::component::ComponentId),
                    oplog_processor_component_revision: oplog_processor_component_revision.map(
                        |revision| {
                            golem_common::model::component::ComponentRevision::new(revision)
                                .expect("generated revision should be valid")
                        },
                    ),
                    installed_by: golem_common::model::account::AccountId(plugin_registration_id),
                }
            },
        )
        .boxed()
}

fn arb_initial_agent_file() -> BoxedStrategy<golem_common::model::component::InitialAgentFile> {
    (
        arb_hash(),
        arb_small_string(),
        arb_agent_file_permissions(),
        arb_small_u64(),
    )
        .prop_map(|(content_hash, path, permissions, size)| {
            golem_common::model::component::InitialAgentFile {
                content_hash: golem_common::model::agent::AgentFileContentHash(content_hash),
                path: golem_common::model::component::AgentFilePath::from_abs_str(&format!(
                    "/{path}"
                ))
                .expect("generated path should be valid"),
                permissions,
                size,
            }
        })
        .boxed()
}

fn arb_agent_file_permissions()
-> BoxedStrategy<golem_common::model::component::AgentFilePermissions> {
    prop_oneof![
        Just(golem_common::model::component::AgentFilePermissions::ReadOnly),
        Just(golem_common::model::component::AgentFilePermissions::ReadWrite),
    ]
    .boxed()
}

fn arb_polymorphic_card() -> BoxedStrategy<golem_common::model::card::PolymorphicCard> {
    (
        arb_uuid(),
        proptest::collection::vec(arb_uuid(), 1..3),
        proptest::bool::ANY,
        arb_datetime(),
        proptest::option::of(arb_datetime()),
    )
        .prop_map(
            |(uuid, parent_uuids, system_card, created_at, expires_at)| {
                golem_common::model::card::PolymorphicCard {
                    card_id: CardId(uuid),
                    parent_ids: parent_uuids.into_iter().map(CardId).collect(),
                    lower_negative: Vec::new(),
                    lower_positive: Vec::new(),
                    upper_negative: Vec::new(),
                    upper_positive: Vec::new(),
                    system_card,
                    created_at,
                    expires_at,
                }
            },
        )
        .boxed()
}

fn arb_static_config_field() -> BoxedStrategy<crate::model::config::StaticConfigFieldView> {
    (
        arb_agent_type_name(),
        proptest::option::of("[a-z]{0,12}"),
        any::<bool>(),
    )
        .prop_map(|(agent, fill, selected)| {
            use crate::model::config::{StaticConfigFieldView, StaticConfigSource};
            use golem_common::schema::config::ConfigOrigin;
            let origin = ConfigOrigin {
                file: "golem.yaml".into(),
                path: vec!["config".into(), "local".into(), "label".into()],
                layer: "environment".into(),
                package: selected.then(|| {
                    golem_common::model::component_metadata::ConfigPackageOrigin {
                        source: "utilities.golem".into(),
                        package_digest: "sha256:package-content".into(),
                    }
                }),
            };
            StaticConfigFieldView {
                component: golem_common::model::component::ComponentName("app:main".into()),
                agent_type: agent,
                path: vec!["settings".into(), "label".into()],
                schema: golem_common::schema::SchemaGraph::anonymous(
                    golem_common::schema::SchemaType::option(
                        golem_common::schema::SchemaType::string(),
                    ),
                ),
                fill: serde_json::to_value(fill).unwrap().into(),
                sources: vec![StaticConfigSource {
                    path: vec![],
                    origin: origin.clone(),
                }],
                catalog_origin: selected.then_some(origin),
            }
        })
        .boxed()
}

fn arb_config_list_result() -> OutputDocumentStrategy {
    proptest::collection::vec(arb_static_config_field(), 0..4)
        .prop_map(|fields| {
            to_structured_output_value(crate::model::config::ConfigListView { fields }).unwrap()
        })
        .boxed()
}

fn arb_config_get_result() -> OutputDocumentStrategy {
    arb_static_config_field()
        .prop_map(|field| {
            to_structured_output_value(crate::model::config::ConfigGetView { field }).unwrap()
        })
        .boxed()
}

fn arb_deploy_plan_result() -> OutputDocumentStrategy {
    (
        any::<bool>(),
        proptest::collection::btree_map(
            "[a-z][a-z0-9:-]{0,24}",
            (0u64..1_000_000_000, 0u64..1_000_000_000),
            0..5,
        ),
        proptest::option::of("v[0-9]{1,3}\\.[0-9]{1,3}\\.[0-9]{1,3}(-dirty)?"),
    )
        .prop_map(|(include_environment_setup, sizes, deployment_version)| {
            let deployment_diff = empty_deployment_diff();
            let environment_setup =
                include_environment_setup.then(crate::model::deploy::EnvironmentSetupPlan::default);
            let upload_sizes = UploadSizes::from(
                sizes
                    .into_iter()
                    .map(|(name, (wasm_bytes, file_bytes))| {
                        (
                            name,
                            ComponentUploadSize {
                                wasm_bytes,
                                file_bytes,
                            },
                        )
                    })
                    .collect::<BTreeMap<_, _>>(),
            );
            to_structured_output_value_masked(
                DeployPlanView {
                    deployment_diff: &deployment_diff,
                    tool_publications: &Default::default(),
                    environment_setup: environment_setup.as_ref(),
                    upload_sizes: &upload_sizes,
                    deployment_version: deployment_version.as_deref(),
                },
                MaskingConfig::hide_secrets(),
            )
            .expect("generated deploy plan should serialize")
        })
        .boxed()
}

fn arb_deployment_diff_result() -> OutputDocumentStrategy {
    arb_deployment_diff()
        .prop_map(|diff| {
            to_structured_output_value_masked(diff, MaskingConfig::hide_secrets())
                .expect("generated deployment diff should serialize")
        })
        .boxed()
}

fn arb_deployment_diff() -> BoxedStrategy<golem_common::model::diff::DeploymentDiff> {
    (
            arb_small_string(),
            arb_small_string(),
            arb_small_string(),
            arb_small_string(),
            arb_hash(),
            arb_hash(),
            arb_hash(),
            arb_hash(),
            arb_hash(),
            arb_hash(),
            arb_installed_plugin(),
        )
            .prop_map(|(component_key, http_key, mcp_key, remote_tool_key, current_component_hash, new_component_hash, current_file_hash, new_file_hash, current_mcp_hash, new_mcp_hash, plugin)| {
                use golem_common::model::diff::Diffable;

                let mut current = golem_common::model::diff::Deployment::default();
                let mut new = golem_common::model::diff::Deployment::default();

                let current_component = golem_common::model::diff::Component {
                    component_config: golem_common::model::diff::ComponentConfig {
                        env: BTreeMap::from_iter([("BASELINE".to_string(), "old".to_string())]),
                        ..Default::default()
                    }
                    .into(),
                    wasm_hash: current_component_hash,
                    package_metadata: None,
                    oplog_processor_config: None,
                    agent_types: BTreeMap::from_iter([(
                        "agent".to_string(),
                        golem_common::model::diff::HashOf::form_value(sample_agent_type_schema(
                            golem_common::model::agent::AgentTypeName("agent".to_string()),
                        )),
                    )]),
                    agent_type_provision_configs: BTreeMap::from_iter([(
                        "agent".to_string(),
                        golem_common::model::diff::HashOf::form_value(
                            golem_common::model::diff::AgentTypeProvisionConfig {
                                env: BTreeMap::from_iter([("A".to_string(), "old".to_string())]),
                                config: BTreeMap::from_iter([(
                                    "path".to_string(),
                                    golem_common::base_model::json::NormalizedJsonValue(json!("old")),
                                )]),
                                files_by_path: BTreeMap::from_iter([(
                                    "/config.json".to_string(),
                                    golem_common::model::diff::HashOf::form_value(
                                        golem_common::model::diff::AgentFile {
                                            hash: current_file_hash,
                                            permissions: golem_common::model::component::AgentFilePermissions::ReadOnly,
                                        },
                                    ),
                                )]),
                                plugins_by_installation_name: BTreeMap::new(),
                                initial_permissions: golem_common::model::diff::AgentTypeInitialPermission {
                                    lower_negative: Vec::new(),
                                    lower_positive: Vec::new(),
                                    upper_negative: Vec::new(),
                                    upper_positive: Vec::new()
                                }
                            },
                        ),
                    )]),
                    tool_deployment_configs: BTreeMap::new(),
                    tool_middleware_deployment_configs: BTreeMap::new(),
                };

                let new_component = golem_common::model::diff::Component {
                    component_config: golem_common::model::diff::ComponentConfig {
                        env: BTreeMap::from_iter([("BASELINE".to_string(), "new".to_string())]),
                        ..Default::default()
                    }
                    .into(),
                    wasm_hash: new_component_hash,
                    package_metadata: Some(golem_common::model::component::ComponentPackageMetadata {
                        source: "./fixture.tar".into(),
                        package_digest: format!("sha256:{}", "12".repeat(32)),
                        layer_digest: format!("sha256:{}", "34".repeat(32)),
                        tool_guest_names: BTreeMap::new(),
                    }),
                    oplog_processor_config: None,
                    agent_types: BTreeMap::from_iter([
                        (
                            "agent".to_string(),
                            golem_common::model::diff::HashOf::form_value(
                                golem_common::schema::agent::AgentTypeSchema {
                                    description: "changed".to_string(),
                                    ..sample_agent_type_schema(
                                        golem_common::model::agent::AgentTypeName("agent".to_string()),
                                    )
                                },
                            ),
                        ),
                        (
                            "added".to_string(),
                            golem_common::model::diff::HashOf::form_value(sample_agent_type_schema(
                                golem_common::model::agent::AgentTypeName("added".to_string()),
                            )),
                        ),
                    ]),
                    agent_type_provision_configs: BTreeMap::from_iter([(
                        "agent".to_string(),
                        golem_common::model::diff::HashOf::form_value(
                            golem_common::model::diff::AgentTypeProvisionConfig {
                                env: BTreeMap::from_iter([("A".to_string(), "new".to_string())]),
                                config: BTreeMap::from_iter([(
                                    "path".to_string(),
                                    golem_common::base_model::json::NormalizedJsonValue(json!("new")),
                                )]),
                                files_by_path: BTreeMap::from_iter([(
                                    "/config.json".to_string(),
                                    golem_common::model::diff::HashOf::form_value(
                                        golem_common::model::diff::AgentFile {
                                            hash: new_file_hash,
                                            permissions: golem_common::model::component::AgentFilePermissions::ReadWrite,
                                        },
                                    ),
                                )]),
                                plugins_by_installation_name: BTreeMap::new(),
                                initial_permissions: golem_common::model::diff::AgentTypeInitialPermission {
                                    lower_negative: Vec::new(),
                                    lower_positive: Vec::new(),
                                    upper_negative: Vec::new(),
                                    upper_positive: Vec::new()
                                }
                            },
                        ),
                    )]),
                    tool_deployment_configs: BTreeMap::new(),
                    tool_middleware_deployment_configs: BTreeMap::new(),
                };

                current.components.insert(
                    component_key.clone(),
                    golem_common::model::diff::HashOf::form_value(current_component),
                );
                new.components.insert(
                    component_key,
                    golem_common::model::diff::HashOf::form_value(new_component),
                );

                new.http_api_deployments.insert(
                    http_key.clone(),
                    golem_common::model::diff::HashOf::form_value(
                        golem_common::model::diff::HttpApiDeployment {
                            tools: BTreeMap::from([("ledger".into(), golem_common::model::diff::HttpApiDeploymentToolOptions {
                                security_scheme: Some("login".into()),
                                include: Some(vec!["ledger.post".into()]),
                                exclude: None,
                                routes: Some(BTreeMap::new()),
                            })]),
                            scheme: golem_common::model::http_api_deployment::HttpApiDeploymentScheme::Https,
                            webhooks_prefix: "new-webhooks".to_string(),
                            openapi_endpoint_prefix: "new-openapi".to_string(),
                            agents: BTreeMap::from_iter([(
                                "agent".to_string(),
                                golem_common::model::diff::HttpApiDeploymentAgentOptions {
                                    security_scheme: Some("new-scheme".to_string()),
                                    test_session_header: Some("x-test".to_string()),
                                },
                            )]),
                        },
                    ),
                );
                current.http_api_deployments.insert(
                    http_key,
                    golem_common::model::diff::HashOf::form_value(
                        golem_common::model::diff::HttpApiDeployment {
                            tools: BTreeMap::from([("ledger".into(), golem_common::model::diff::HttpApiDeploymentToolOptions {
                                security_scheme: None,
                                include: None,
                                exclude: Some(vec!["ledger.close".into()]),
                                routes: None,
                            })]),
                            scheme: golem_common::model::http_api_deployment::HttpApiDeploymentScheme::Http,
                            webhooks_prefix: "old-webhooks".to_string(),
                            openapi_endpoint_prefix: "old-openapi".to_string(),
                            agents: BTreeMap::from_iter([(
                                "agent".to_string(),
                                golem_common::model::diff::HttpApiDeploymentAgentOptions {
                                    security_scheme: Some("old-scheme".to_string()),
                                    test_session_header: None,
                                },
                            )]),
                        },
                    ),
                );

                current.mcp_deployments.insert(
                    mcp_key.clone(),
                    golem_common::model::diff::HashOf::form_value(
                        golem_common::model::diff::McpDeployment {
                            tools: BTreeMap::from_iter([
                                ("removed".to_string(), golem_common::model::diff::McpDeploymentToolOptions::default()),
                                ("changed".to_string(), golem_common::model::diff::McpDeploymentToolOptions {
                                    include: Some(vec!["old".to_string()]),
                                    ..Default::default()
                                }),
                            ]),
                            agents: BTreeMap::from_iter([(
                                "agent".to_string(),
                                golem_common::model::diff::McpDeploymentAgentOptions {
                                    security_scheme: Some(current_mcp_hash.to_string()),
                                },
                            )]),
                        },
                    ),
                );
                new.mcp_deployments.insert(
                    mcp_key,
                    golem_common::model::diff::HashOf::form_value(
                        golem_common::model::diff::McpDeployment {
                            tools: BTreeMap::from_iter([
                                ("added".to_string(), golem_common::model::diff::McpDeploymentToolOptions::default()),
                                ("changed".to_string(), golem_common::model::diff::McpDeploymentToolOptions {
                                    security_scheme: Some("scheme".to_string()),
                                    exclude: Some(vec!["new".to_string()]),
                                    ..Default::default()
                                }),
                            ]),
                            agents: BTreeMap::from_iter([(
                                "agent".to_string(),
                                golem_common::model::diff::McpDeploymentAgentOptions {
                                    security_scheme: Some(new_mcp_hash.to_string()),
                                },
                            )]),
                        },
                    ),
                );

                let release_id = golem_common::model::tool_release::ToolReleaseId::new();
                let owner_account_id = golem_common::model::account::AccountId::new();
                let binding = golem_common::model::tool::ToolBindingInput {
                    version: Some("1.0.0".into()),
                    account: Some(golem_common::model::account::AccountEmail::new("Shared-Owner@Example.COM")),
                    parameters: golem_common::model::json::NormalizedJsonValue::new(json!({
                        "limit": 5
                    })),
                    config_keys_readable: Default::default(),
                    secret_keys_readable: golem_common::model::tool::SecretKeyScope::All,
                    secret_keys_revealable: golem_common::model::tool::SecretKeyScope::Keys(
                        BTreeSet::new(),
                    ),
                    filesystem_access: golem_common::model::tool::ToolFilesystemAccess::Allowed,
                        middleware: Some(vec![
                            golem_common::model::tool_middleware::ToolMiddlewareInstallation {
                                name: "audit".try_into().expect("valid middleware name"),
                                version: Some("1.0.0".to_string()),
                                parameters:
                                    golem_common::model::json::NormalizedJsonValue::new(json!({
                                        "level": "full"
                                    })),
                                account: Some(
                                    golem_common::model::account::AccountEmail::new(
                                        "middleware@example.com",
                                    ),
                                ),
                                secret_keys_readable: Some(
                                    golem_common::model::tool::SecretKeyScope::All,
                                ),
                                secret_keys_revealable: Some(
                                    golem_common::model::tool::SecretKeyScope::Keys(
                                        BTreeSet::new(),
                                    ),
                                ),
                                filesystem_access:
                                    golem_common::model::tool::ToolFilesystemAccess::Denied,
                            },
                        ]),
                        middleware_merge_mode: Some(
                            golem_common::model::tool_middleware::ToolMiddlewareMergeMode::Replace,
                        ),
                    };
                current.remote_tools.insert(
                    remote_tool_key.clone(),
                    golem_common::model::diff::HashOf::form_value(
                        golem_common::model::diff::RemoteToolDeployment {
                            tool: "guest-source".try_into().unwrap(),
                            release_id,
                            version: "1.0.0".to_string(),
                            source_digest: current_component_hash,
                            owner_account_id,
                            owner_account_email: golem_common::model::account::AccountEmail::new(
                                "publisher@example.com",
                            ),
                            metadata_version: "0.1.0".to_string(),
                            metadata_digest: current_file_hash,
                            provision: (&golem_common::model::tool::ToolProvisionConfig::default()).into(),
                            binding: binding.clone(),
                            initial_permissions: Default::default(),
                            components: BTreeSet::from([golem_common::model::component::ComponentName("current-caller".into())]),
                            agents: BTreeSet::new(),
                        },
                    ),
                );
                new.remote_tools.insert(
                    remote_tool_key,
                    golem_common::model::diff::HashOf::form_value(
                        golem_common::model::diff::RemoteToolDeployment {
                            tool: "guest-source".try_into().unwrap(),
                            release_id,
                            version: "1.1.0".to_string(),
                            source_digest: new_component_hash,
                            owner_account_id,
                            owner_account_email: golem_common::model::account::AccountEmail::new(
                                "publisher@example.com",
                            ),
                            metadata_version: "0.1.0".to_string(),
                            metadata_digest: new_file_hash,
                            provision: (&golem_common::model::tool::ToolProvisionConfig {
                                plugins: vec![plugin],
                                ..Default::default()
                            }).into(),
                            binding: golem_common::model::tool::ToolBindingInput {
                                version: Some("1.1.0".into()),
                                parameters: golem_common::model::json::NormalizedJsonValue::new(json!({"limit": 9, "index": "new"})),
                                ..binding
                            },
                            initial_permissions: golem_common::model::component::AgentTypeInitialPermissions::from_patterns(
                                vec![golem_common::model::card::parse_polymorphic_permission("filesystem(?agent) @ * : read : /docs/**").unwrap()], vec![], vec![], vec![],
                            ),
                            components: BTreeSet::from([golem_common::model::component::ComponentName("new-caller".into())]),
                            agents: BTreeSet::from([golem_common::model::agent::AgentTypeName("SearchAgent".into())]),
                        },
                    ),
                );
                current.published_tools.insert("old-tool".to_string());
                new.published_tools.insert("new-tool".to_string());

                golem_common::model::diff::Deployment::diff(&new, &current)
                    .expect("generated deployments should diff")
                    .expect("generated deployments should differ")
            })
            .boxed()
}

fn arb_environment_setup_plan_result() -> OutputDocumentStrategy {
    arb_environment_setup_plan()
        .prop_map(|output| {
            to_structured_output_value(crate::model::deploy::EnvironmentSetupPlanView(&output))
                .expect("generated environment setup plan should serialize")
        })
        .boxed()
}

fn arb_environment_tool_grant_plan_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(
            (
                prop_oneof![
                    Just(crate::model::deploy::EnvironmentToolGrantPlanAction::Create),
                    Just(crate::model::deploy::EnvironmentToolGrantPlanAction::UpdateReference),
                    Just(crate::model::deploy::EnvironmentToolGrantPlanAction::Delete),
                    Just(crate::model::deploy::EnvironmentToolGrantPlanAction::RetainProtected),
                    Just(crate::model::deploy::EnvironmentToolGrantPlanAction::RetainAdministratorManaged),
                ],
                proptest::option::of(arb_uuid()),
                proptest::option::of(arb_small_string()),
                proptest::option::of(arb_small_string()),
                proptest::option::of(arb_small_string()),
                proptest::option::of(arb_uuid()),
            )
                .prop_map(|(action, release_id, account, name, version, grant_id)| {
                    crate::model::deploy::EnvironmentToolGrantPlanEntry {
                        action,
                        release_id: release_id
                            .map(golem_common::model::tool_release::ToolReleaseId),
                        account,
                        name,
                        version,
                        grant_id: grant_id.map(
                            golem_common::model::environment_tool_grant::EnvironmentToolGrantId,
                        ),
                    }
                }),
            0..5,
        )
        .prop_map(|entries| crate::model::deploy::EnvironmentToolGrantPlanView { entries }),
    )
}

fn arb_environment_setup_plan() -> BoxedStrategy<crate::model::deploy::EnvironmentSetupPlan> {
    (
        arb_small_string(),
        arb_api_predicate(),
        arb_api_retry_policy(),
        arb_resource_limit(),
        arb_enforcement_action(),
    )
        .prop_map(|(name, predicate, policy, limit, enforcement_action)| {
            let secret_path = golem_common::model::agent_secret::AgentSecretPath(vec![
                name.clone(),
                "token".to_string(),
            ]);
            let retry_policy_default =
                golem_common::model::deployment::DeploymentRetryPolicyDefault {
                    name: name.clone(),
                    priority: 1,
                    predicate: predicate.clone(),
                    policy: policy.clone(),
                };
            let resource_default = golem_common::model::quota::ResourceDefinitionCreation {
                name: golem_common::model::quota::ResourceName(name.clone()),
                limit: limit.clone(),
                enforcement_action,
                unit: "request".to_string(),
                units: "requests".to_string(),
            };

            crate::model::deploy::EnvironmentSetupPlan {
                display: crate::model::deploy::EnvironmentSetupDisplay {
                    to_be_applied: crate::model::deploy::EnvironmentSetupDetailedSection {
                        secret_values: BTreeMap::from_iter([(
                            name.clone(),
                            crate::model::deploy::EnvironmentSetupSecretValueDisplay {
                                secret_type: "Str".to_string(),
                                value: json!("generated-secret"),
                            },
                        )]),
                        retry_policies: BTreeMap::from_iter([(
                            name.clone(),
                            crate::model::deploy::EnvironmentSetupRetryPolicyDisplay {
                                priority: retry_policy_default.priority,
                                predicate: serde_json::to_value(&predicate)
                                    .expect("generated predicate should serialize"),
                                policy: serde_json::to_value(&policy)
                                    .expect("generated policy should serialize"),
                            },
                        )]),
                        resources: BTreeMap::from_iter([(
                            name.clone(),
                            crate::model::deploy::EnvironmentSetupResourceDisplay {
                                limit: serde_json::to_value(&limit)
                                    .expect("generated limit should serialize"),
                                enforcement_action: format!("{enforcement_action:?}"),
                                unit: "request".to_string(),
                                units: "requests".to_string(),
                            },
                        )]),
                    },
                    skipped_already_exists: crate::model::deploy::EnvironmentSetupKeysOnlySection {
                        secret_values: BTreeSet::from_iter([format!("{name}-existing")]),
                        retry_policies: BTreeSet::from_iter([format!("{name}-retry")]),
                        resources: BTreeSet::from_iter([format!("{name}-resource")]),
                    },
                },
                agent_secret_defaults: vec![
                    golem_common::model::deployment::DeploymentAgentSecretDefault {
                        path: secret_path.clone(),
                        secret_value: json!("generated-secret"),
                    },
                ],
                replaceable_agent_secret_defaults: vec![
                    golem_common::model::deployment::DeploymentAgentSecretDefault {
                        path: secret_path,
                        secret_value: json!("existing-secret"),
                    },
                ],
                retry_policy_defaults: vec![retry_policy_default],
                resource_defaults: vec![resource_default],
            }
        })
        .boxed()
}

fn arb_deployment_create_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            arb_small_string(),
            arb_small_string(),
            arb_current_deployment(),
        )
            .prop_map(|(application_name, environment_name, deployment)| {
                crate::model::deploy::DeploymentNewView {
                    application_name: golem_common::model::application::ApplicationName(
                        application_name,
                    ),
                    environment_name: golem_common::model::environment::EnvironmentName(
                        environment_name,
                    ),
                    deployment,
                }
            }),
    )
}

fn arb_deployment_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_deployment(), 0..5)
            .prop_map(|deployments| crate::model::deploy::DeploymentListView { deployments }),
    )
}

fn arb_environment_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_environment_with_details(), 0..5).prop_map(|environments| {
            crate::model::environment::EnvironmentListView { environments }
        }),
    )
}

fn arb_environment_sync_deployment_options_result() -> OutputDocumentStrategy {
    serialized_output(any::<bool>().prop_map(|updated| {
        crate::model::environment::EnvironmentSyncDeploymentOptionsResult { updated }
    }))
}

fn arb_environment_tool_grant_view()
-> BoxedStrategy<crate::model::environment::EnvironmentToolGrantView> {
    (
        arb_uuid(),
        arb_uuid(),
        arb_small_string(),
        arb_small_string(),
        arb_small_string(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(|(id, release_id, tool_name, tool_version, owner, protected, automatic, deleted)| {
            crate::model::environment::EnvironmentToolGrantView {
                grant_id: golem_common::base_model::environment_tool_grant::EnvironmentToolGrantId(id),
                release_id: golem_common::base_model::tool_release::ToolReleaseId(release_id),
                tool_name,
                tool_version,
                owner,
                protected,
                automatic,
                lifecycle: if deleted {
                    golem_common::base_model::environment_tool_grant::EnvironmentToolGrantLifecycle::Deleted
                } else {
                    golem_common::base_model::environment_tool_grant::EnvironmentToolGrantLifecycle::Active
                },
            }
        })
        .boxed()
}

fn arb_environment_tool_grant_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_environment_tool_grant_view(), 0..5)
            .prop_map(|grants| crate::model::environment::EnvironmentToolGrantListView { grants }),
    )
}

fn arb_environment_tool_grant_create_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_environment_tool_grant_view()
            .prop_map(|grant| crate::model::environment::EnvironmentToolGrantCreateView { grant }),
    )
}

fn arb_environment_tool_grant_get_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_environment_tool_grant_view()
            .prop_map(|grant| crate::model::environment::EnvironmentToolGrantGetView { grant }),
    )
}

fn arb_environment_tool_grant_delete_result() -> OutputDocumentStrategy {
    serialized_output(arb_uuid().prop_map(|id| {
        crate::model::environment::EnvironmentToolGrantDeleteView {
            grant_id: golem_common::base_model::environment_tool_grant::EnvironmentToolGrantId(id),
        }
    }))
}

fn arb_environment_tool_grant_restore_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_environment_tool_grant_view()
            .prop_map(|grant| crate::model::environment::EnvironmentToolGrantRestoreView { grant }),
    )
}

fn sample_tool_release() -> golem_common::model::tool_release::ToolRelease {
    use golem_common::model::tool_release::{ToolReleaseLifecycle, ToolReleaseOrigin};
    use golem_common::schema::tool::{
        CommandBody, CommandNode, CommandTree, Doc, Globals, Positionals, StreamSpec, Tool,
    };

    let stream = || StreamSpec {
        doc: Doc::default(),
        mime: vec!["application/octet-stream".to_string()],
        required: false,
    };
    let body = |stdout: bool, stderr: bool| CommandBody {
        prompt_hint: match (stdout, stderr) {
            (true, false) => Some("Search the documentation index".to_string()),
            (false, true) => Some(String::new()),
            _ => None,
        },
        positionals: Positionals {
            fixed: Vec::new(),
            tail: None,
        },
        options: Vec::new(),
        flags: Vec::new(),
        constraints: Vec::new(),
        stdin: None,
        stdout: stdout.then(stream),
        stderr: stderr.then(stream),
        result: None,
        errors: Vec::new(),
        annotations: None,
    };

    let owner_account_id = golem_common::model::account::AccountId::new();
    golem_common::model::tool_release::ToolRelease {
        id: golem_common::model::tool_release::ToolReleaseId::new(),
        owner_account_id,
        name: golem_common::model::tool::ToolName::try_from("search").unwrap(),
        version: "1.0.0".to_string(),
        source: golem_common::model::tool::ToolSource::Component {
            component_id: golem_common::model::component::ComponentId::new(),
            component_revision: golem_common::model::component::ComponentRevision::INITIAL,
            component_name: golem_common::model::component::ComponentName("tools".to_string()),
        },
        definition: Tool {
            version: "1.0.0".to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree {
                nodes: [
                    ("neither", false, false),
                    ("stdout", true, false),
                    ("stderr", false, true),
                    ("both", true, true),
                ]
                .into_iter()
                .map(|(name, stdout, stderr)| CommandNode {
                    name: name.to_string(),
                    aliases: Vec::new(),
                    doc: Doc::default(),
                    http: None,
                    globals: Globals::default(),
                    subcommands: Vec::new(),
                    body: Some(body(stdout, stderr)),
                })
                .collect(),
            },
            schema: golem_common::schema::SchemaGraph::empty(),
        },
        metadata_version: "0.1.0".to_string(),
        metadata_digest: golem_common::model::diff::Hash::new(blake3::hash(b"metadata")),
        immutable: true,
        lifecycle: ToolReleaseLifecycle::Published,
        origin: ToolReleaseOrigin::Ordinary,
        system_availability: None,
        created_at: fixed_datetime(),
        created_by: owner_account_id,
        state_changed_at: fixed_datetime(),
        state_changed_by: owner_account_id,
    }
}

fn sample_deployed_tool() -> golem_common::model::tool::DeployedRegisteredTool {
    let release = sample_tool_release();
    golem_common::model::tool::DeployedRegisteredTool {
        type_id: golem_common::model::type_id::TypeId::try_from(1_u32).unwrap(),
        name: golem_common::model::tool::ToolName::try_from("deployed-alias").unwrap(),
        declaration_revision: golem_common::model::tool::ToolDeclarationRevision::INITIAL,
        deployment_revision: golem_common::model::deployment::DeploymentRevision::INITIAL,
        release_id: Some(release.id),
        definition: release.definition,
        source: release.source,
        owner_account_id: release.owner_account_id,
        owner_account_email: golem_common::model::account::AccountEmail::new(
            "owner@example.com".to_string(),
        ),
        metadata_version: release.metadata_version,
        metadata_digest: release.metadata_digest,
    }
}

fn arb_deployed_tool_result() -> OutputDocumentStrategy {
    serialized_output(Just(crate::model::tool_deployment::DeployedToolView {
        tool: sample_deployed_tool(),
    }))
}

fn arb_deployed_tool_list_result() -> OutputDocumentStrategy {
    serialized_output(Just(crate::model::tool_deployment::DeployedToolListView {
        tools: vec![sample_deployed_tool()],
    }))
}

fn arb_tool_release_result() -> OutputDocumentStrategy {
    serialized_output(Just(crate::model::tool_release::ToolReleaseView {
        release: sample_tool_release(),
    }))
}

fn arb_tool_release_list_result() -> OutputDocumentStrategy {
    serialized_output(Just(crate::model::tool_release::ToolReleaseListView {
        releases: vec![sample_tool_release()],
    }))
}

fn sample_tool_middleware_release()
-> golem_common::model::tool_middleware_release::ToolMiddlewareRelease {
    serde_json::from_value(json!({
        "id": uuid::Uuid::new_v4(), "ownerAccountId": uuid::Uuid::new_v4(),
        "name": "audit", "version": "1.0.0",
        "source": { "kind": "component", "componentId": uuid::Uuid::new_v4(), "componentRevision": 0, "componentName": "middleware" },
        "definition": { "name": "audit", "version": "1.0.0", "aliases": [], "doc": { "summary": "", "description": "", "examples": [] }, "scope": { "kind": "universal" }, "skip_on_cache_hit": false, "parameter_schema": golem_common::schema::SchemaGraph::empty() },
        "metadataVersion": "0.1.0", "metadataDigest": blake3::hash(b"middleware").to_hex().to_string(),
        "immutable": true, "lifecycle": "published", "origin": "ordinary",
        "createdAt": fixed_datetime(), "createdBy": uuid::Uuid::new_v4(),
        "stateChangedAt": fixed_datetime(), "stateChangedBy": uuid::Uuid::new_v4()
    })).unwrap()
}

fn sample_deployed_tool_middleware()
-> golem_common::model::tool_middleware::RegisteredToolMiddleware {
    let release = sample_tool_middleware_release();
    serde_json::from_value(json!({
        "deploymentRevision": 0, "releaseId": release.id, "definition": release.definition,
        "provision": { "config": {}, "env": {}, "plugins": [], "files": [] },
        "source": release.source, "ownerAccountId": release.owner_account_id,
        "ownerAccountEmail": "owner@example.com", "metadataVersion": release.metadata_version,
        "metadataDigest": release.metadata_digest
    }))
    .unwrap()
}

fn sample_environment_tool_middleware_grant_view()
-> crate::model::tool_middleware::EnvironmentToolMiddlewareGrantView {
    use golem_common::model::environment_tool_middleware_grant::{
        EnvironmentToolMiddlewareGrantId, EnvironmentToolMiddlewareGrantLifecycle,
    };
    crate::model::tool_middleware::EnvironmentToolMiddlewareGrantView {
        grant_id: EnvironmentToolMiddlewareGrantId::new(),
        release_id: golem_common::model::tool_middleware_release::ToolMiddlewareReleaseId::new(),
        middleware_name: "audit".into(),
        middleware_version: "1.0.0".into(),
        owner: "owner@example.com".into(),
        protected: false,
        automatic: true,
        lifecycle: EnvironmentToolMiddlewareGrantLifecycle::Active,
    }
}

fn arb_deployed_tool_middleware_result() -> OutputDocumentStrategy {
    serialized_output(Just(
        crate::model::tool_middleware::DeployedToolMiddlewareView {
            middleware: sample_deployed_tool_middleware(),
        },
    ))
}
fn arb_deployed_tool_middleware_list_result() -> OutputDocumentStrategy {
    serialized_output(Just(
        crate::model::tool_middleware::DeployedToolMiddlewareListView {
            middlewares: vec![sample_deployed_tool_middleware()],
        },
    ))
}
fn arb_tool_middleware_release_result() -> OutputDocumentStrategy {
    serialized_output(Just(
        crate::model::tool_middleware::ToolMiddlewareReleaseView {
            release: sample_tool_middleware_release(),
        },
    ))
}
fn arb_tool_middleware_release_list_result() -> OutputDocumentStrategy {
    serialized_output(Just(
        crate::model::tool_middleware::ToolMiddlewareReleaseListView {
            releases: vec![sample_tool_middleware_release()],
        },
    ))
}
fn arb_environment_tool_middleware_grant_create_result() -> OutputDocumentStrategy {
    serialized_output(Just(
        crate::model::tool_middleware::EnvironmentToolMiddlewareGrantCreateView {
            grant: sample_environment_tool_middleware_grant_view(),
        },
    ))
}
fn arb_environment_tool_middleware_grant_get_result() -> OutputDocumentStrategy {
    serialized_output(Just(
        crate::model::tool_middleware::EnvironmentToolMiddlewareGrantGetView {
            grant: sample_environment_tool_middleware_grant_view(),
        },
    ))
}
fn arb_environment_tool_middleware_grant_list_result() -> OutputDocumentStrategy {
    serialized_output(Just(
        crate::model::tool_middleware::EnvironmentToolMiddlewareGrantListView {
            grants: vec![sample_environment_tool_middleware_grant_view()],
        },
    ))
}
fn arb_environment_tool_middleware_grant_delete_result() -> OutputDocumentStrategy {
    serialized_output(Just(crate::model::tool_middleware::EnvironmentToolMiddlewareGrantDeleteView { grant_id: golem_common::model::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrantId::new() }))
}
fn arb_environment_tool_middleware_grant_restore_result() -> OutputDocumentStrategy {
    serialized_output(Just(
        crate::model::tool_middleware::EnvironmentToolMiddlewareGrantRestoreView {
            grant: sample_environment_tool_middleware_grant_view(),
        },
    ))
}

fn arb_environment_with_details()
-> BoxedStrategy<golem_common::model::environment::EnvironmentWithDetails> {
    (
        arb_environment_summary(),
        arb_application_summary(),
        arb_account_summary(),
    )
        .prop_map(|(environment, application, account)| {
            golem_common::model::environment::EnvironmentWithDetails {
                environment,
                application,
                account,
            }
        })
        .boxed()
}

fn arb_environment_summary() -> BoxedStrategy<golem_common::model::environment::EnvironmentSummary>
{
    (
        arb_uuid(),
        arb_small_u64(),
        Just("generated-env".to_string()),
        any::<u32>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        proptest::option::of(arb_environment_current_deployment()),
    )
        .prop_map(
            |(
                id,
                revision,
                name,
                diff_model_version,
                compatibility_check,
                version_check,
                security_overrides,
                current_deployment,
            )| {
                golem_common::model::environment::EnvironmentSummary {
                    id: golem_common::model::environment::EnvironmentId(id),
                    revision: golem_common::model::environment::EnvironmentRevision::new(revision)
                        .expect("generated revision should be valid"),
                    name: golem_common::model::environment::EnvironmentName(name),
                    diff_model_version,
                    compatibility_check,
                    tool_compatibility_mode: Default::default(),
                    version_check,
                    security_overrides,
                    current_deployment,
                }
            },
        )
        .boxed()
}

fn arb_environment_current_deployment()
-> BoxedStrategy<golem_common::model::environment::EnvironmentCurrentDeploymentView> {
    (
        arb_small_u64(),
        arb_small_u64(),
        arb_small_string(),
        arb_hash(),
    )
        .prop_map(
            |(revision, deployment_revision, deployment_version, deployment_hash)| {
                golem_common::model::environment::EnvironmentCurrentDeploymentView {
                    revision: golem_common::model::deployment::CurrentDeploymentRevision::new(
                        revision,
                    )
                    .expect("generated revision should be valid"),
                    deployment_revision: golem_common::model::deployment::DeploymentRevision::new(
                        deployment_revision,
                    )
                    .expect("generated revision should be valid"),
                    deployment_version: golem_common::model::deployment::DeploymentVersion(
                        deployment_version,
                    ),
                    deployment_hash,
                }
            },
        )
        .boxed()
}

fn arb_application_summary() -> BoxedStrategy<golem_common::model::application::ApplicationSummary>
{
    (arb_uuid(), arb_small_string())
        .prop_map(
            |(id, name)| golem_common::model::application::ApplicationSummary {
                id: golem_common::model::application::ApplicationId(id),
                name: golem_common::model::application::ApplicationName(name),
            },
        )
        .boxed()
}

fn arb_account_summary() -> BoxedStrategy<golem_common::model::account::AccountSummary> {
    (arb_uuid(), arb_small_string(), arb_small_string())
        .prop_map(
            |(id, name, email)| golem_common::model::account::AccountSummary {
                id: golem_common::model::account::AccountId(id),
                name,
                email: golem_common::model::account::AccountEmail::new(email),
            },
        )
        .boxed()
}

fn arb_deployment() -> BoxedStrategy<golem_common::model::deployment::Deployment> {
    (arb_uuid(), arb_small_u64(), arb_small_string(), arb_hash())
        .prop_map(|(environment_id, revision, version, deployment_hash)| {
            golem_common::model::deployment::Deployment {
                environment_id: golem_common::model::environment::EnvironmentId(environment_id),
                revision: golem_common::model::deployment::DeploymentRevision::new(revision)
                    .expect("generated revision should be valid"),
                version: golem_common::model::deployment::DeploymentVersion(version),
                deployment_hash,
            }
        })
        .boxed()
}

fn arb_current_deployment() -> BoxedStrategy<golem_common::model::deployment::CurrentDeployment> {
    (
        arb_uuid(),
        arb_small_u64(),
        arb_small_string(),
        arb_hash(),
        arb_small_u64(),
        proptest::collection::vec(
            prop_oneof![
                (
                    arb_uuid(),
                    arb_small_string(),
                    arb_small_string(),
                    arb_http_method(),
                    arb_small_string(),
                )
                    .prop_map(|(component_id, agent_type, method_name, http_method, path)| {
                        golem_common::model::deployment::DeployValidationWarning::HttpApiReadOnlyMethodBoundToNonGetVerb(
                            golem_common::model::deployment::HttpApiReadOnlyMethodBoundToNonGetVerb {
                                component_id: golem_common::model::component::ComponentId(component_id),
                                agent_type: golem_common::model::agent::AgentTypeName(agent_type),
                                method_name,
                                http_method,
                                path,
                            },
                        )
                    }),
                (
                    proptest::option::of(any::<u32>()),
                    proptest::option::of(arb_small_string()),
                    arb_small_string(),
                )
                    .prop_map(|(import_index, upstream_tool_name, reason)| {
                        golem_common::model::deployment::DeployValidationWarning::McpImportDiscovery(
                            golem_common::model::deployment::McpImportDiscovery {
                                import_index,
                                upstream_tool_name,
                                reason,
                            },
                        )
                    }),
                (arb_small_string(), arb_small_string(), arb_small_string()).prop_map(
                    |(agent_type, path, reason)| {
                        golem_common::model::deployment::DeployValidationWarning::IncompatibleConstructorChange(
                            golem_common::model::deployment::IncompatibleConstructorChange {
                                agent_type: golem_common::model::agent::AgentTypeName(agent_type),
                                path,
                                reason,
                            },
                        )
                    }
                ),
            ],
            0..4,
        ),
    )
        .prop_map(
            |(
                environment_id,
                revision,
                version,
                deployment_hash,
                current_revision,
                validation_warnings,
            )| {
                golem_common::model::deployment::CurrentDeployment {
                    environment_id: golem_common::model::environment::EnvironmentId(environment_id),
                    revision: golem_common::model::deployment::DeploymentRevision::new(revision)
                        .expect("generated revision should be valid"),
                    version: golem_common::model::deployment::DeploymentVersion(version),
                    deployment_hash,
                    current_revision:
                        golem_common::model::deployment::CurrentDeploymentRevision::new(
                            current_revision,
                        )
                        .expect("generated revision should be valid"),
                    validation_warnings,
                }
            },
        )
        .boxed()
}

fn arb_plugin_unregister_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            any::<bool>(),
            arb_uuid(),
            arb_small_string(),
            arb_small_string(),
        )
            .prop_map(|(unregistered, plugin_id, name, version)| {
                crate::model::plugin::PluginUnregisterView {
                    unregistered,
                    plugin_id,
                    name,
                    version,
                }
            }),
    )
}

fn arb_plugin_get_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_plugin_registration().prop_map(crate::model::plugin::PluginRegistrationGetView),
    )
}

fn arb_plugin_register_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_plugin_registration().prop_map(crate::model::plugin::PluginRegistrationRegisterView),
    )
}

fn arb_plugin_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_plugin_list_entry(), 0..5)
            .prop_map(|plugins| crate::model::plugin::PluginListView { plugins }),
    )
}

fn arb_plugin_list_entry() -> BoxedStrategy<crate::model::plugin::PluginListEntry> {
    (arb_plugin_registration(), arb_plugin_source())
        .prop_map(|(plugin, source)| crate::model::plugin::PluginListEntry { plugin, source })
        .boxed()
}

fn arb_plugin_source() -> BoxedStrategy<crate::model::plugin::PluginSource> {
    prop_oneof![
        Just(crate::model::plugin::PluginSource::Own),
        Just(crate::model::plugin::PluginSource::Builtin),
        Just(crate::model::plugin::PluginSource::Shared),
    ]
    .boxed()
}

fn arb_plugin_registration()
-> BoxedStrategy<golem_common::model::plugin_registration::PluginRegistrationDto> {
    (
        arb_uuid(),
        arb_uuid(),
        arb_small_string(),
        arb_small_string(),
        arb_small_string(),
        Just(golem_common::model::base64::Base64(vec![0])),
        arb_small_string(),
        arb_uuid(),
        arb_small_u64(),
    )
        .prop_map(
            |(
                id,
                account_id,
                name,
                version,
                description,
                icon,
                homepage,
                component_id,
                component_revision,
            )| {
                golem_common::model::plugin_registration::PluginRegistrationDto {
                    id: golem_common::model::plugin_registration::PluginRegistrationId(id),
                    account_id: golem_common::model::account::AccountId(account_id),
                    name,
                    version,
                    description,
                    icon,
                    homepage,
                    spec: golem_common::model::plugin_registration::PluginSpecDto::OplogProcessor(
                        golem_common::model::plugin_registration::OplogProcessorPluginSpec {
                            component_id: golem_common::model::component::ComponentId(component_id),
                            component_revision:
                                golem_common::model::component::ComponentRevision::new(
                                    component_revision,
                                )
                                .expect("generated revision should be valid"),
                        },
                    ),
                }
            },
        )
        .boxed()
}

fn arb_profile_create_result() -> OutputDocumentStrategy {
    serialized_output((any::<bool>(), arb_small_string(), any::<bool>()).prop_map(
        |(created, profile, set_active)| crate::model::cli_config::profile::ProfileCreateResult {
            created,
            profile: crate::config::ProfileName(profile),
            set_active,
        },
    ))
}

fn arb_profile_get_result() -> OutputDocumentStrategy {
    serialized_output(arb_profile_view())
}

fn arb_profile_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_profile_view(), 0..5)
            .prop_map(|profiles| crate::model::cli_config::profile::ProfileListView { profiles }),
    )
}

fn arb_profile_view() -> BoxedStrategy<crate::model::cli_config::ProfileView> {
    (
        any::<bool>(),
        arb_small_string(),
        proptest::option::of(arb_url_string()),
        proptest::option::of(arb_url_string()),
        any::<bool>(),
        proptest::option::of(any::<bool>()),
        arb_format(),
    )
        .prop_map(
            |(is_active, name, url, worker_url, allow_insecure, authenticated, default_format)| {
                crate::model::cli_config::ProfileView {
                    is_active,
                    name: crate::config::ProfileName(name),
                    url: url.map(|url| url.parse().expect("generated URL should parse")),
                    worker_url: worker_url
                        .map(|url| url.parse().expect("generated URL should parse")),
                    allow_insecure,
                    authenticated,
                    config: crate::config::ProfileConfig { default_format },
                }
            },
        )
        .boxed()
}

fn arb_profile_switch_result() -> OutputDocumentStrategy {
    serialized_output(
        (any::<bool>(), arb_small_string()).prop_map(|(switched, profile)| {
            crate::model::cli_config::profile::ProfileSwitchResult {
                switched,
                profile: crate::config::ProfileName(profile),
            }
        }),
    )
}

fn arb_profile_delete_result() -> OutputDocumentStrategy {
    serialized_output(
        (any::<bool>(), arb_small_string()).prop_map(|(deleted, profile)| {
            crate::model::cli_config::profile::ProfileDeleteView {
                deleted,
                profile: crate::config::ProfileName(profile),
            }
        }),
    )
}

fn arb_profile_config_set_format_result() -> OutputDocumentStrategy {
    serialized_output((any::<bool>(), arb_small_string(), arb_format()).prop_map(
        |(updated, profile, format)| {
            crate::model::cli_config::profile::ProfileConfigSetFormatResult {
                updated,
                profile: crate::config::ProfileName(profile),
                format,
            }
        },
    ))
}

fn arb_resource_create_result() -> OutputDocumentStrategy {
    serialized_output(
        (arb_created_or_updated(), arb_resource_definition()).prop_map(
            |(action, resource_definition)| {
                crate::model::resource_definition::ResourceDefinitionCreateView {
                    action,
                    resource_definition,
                }
            },
        ),
    )
}

fn arb_resource_delete_result() -> OutputDocumentStrategy {
    serialized_output(arb_resource_definition().prop_map(|resource| {
        crate::model::resource_definition::ResourceDefinitionDeleteView::from(resource)
    }))
}

fn arb_resource_get_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_resource_definition()
            .prop_map(crate::model::resource_definition::ResourceDefinitionGetView),
    )
}

fn arb_resource_update_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_resource_definition()
            .prop_map(crate::model::resource_definition::ResourceDefinitionUpdateView),
    )
}

fn arb_resource_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_resource_definition(), 0..5).prop_map(|resources| {
            crate::model::resource_definition::ResourceDefinitionListView { resources }
        }),
    )
}

fn arb_resource_definition() -> BoxedStrategy<golem_common::model::quota::ResourceDefinition> {
    (
        arb_uuid(),
        arb_small_u64(),
        arb_uuid(),
        arb_small_string(),
        arb_resource_limit(),
        arb_enforcement_action(),
        arb_small_string(),
        arb_small_string(),
    )
        .prop_map(
            |(id, revision, environment_id, name, limit, enforcement_action, unit, units)| {
                golem_common::model::quota::ResourceDefinition {
                    id: golem_common::model::quota::ResourceDefinitionId(id),
                    revision: golem_common::model::quota::ResourceDefinitionRevision::new(revision)
                        .expect("generated revision should be valid"),
                    environment_id: golem_common::model::environment::EnvironmentId(environment_id),
                    name: golem_common::model::quota::ResourceName(name),
                    limit,
                    enforcement_action,
                    unit,
                    units,
                }
            },
        )
        .boxed()
}

fn arb_resource_limit() -> BoxedStrategy<golem_common::model::quota::ResourceLimit> {
    prop_oneof![
        (arb_small_u64(), arb_time_period(), arb_small_u64()).prop_map(|(value, period, max)| {
            golem_common::model::quota::ResourceLimit::Rate(
                golem_common::model::quota::ResourceRateLimit { value, period, max },
            )
        }),
        arb_small_u64().prop_map(|value| {
            golem_common::model::quota::ResourceLimit::Capacity(
                golem_common::model::quota::ResourceCapacityLimit { value },
            )
        }),
        arb_small_u64().prop_map(|value| {
            golem_common::model::quota::ResourceLimit::Concurrency(
                golem_common::model::quota::ResourceConcurrencyLimit { value },
            )
        }),
    ]
    .boxed()
}

fn arb_enforcement_action() -> BoxedStrategy<golem_common::model::quota::EnforcementAction> {
    prop_oneof![
        Just(golem_common::model::quota::EnforcementAction::Reject),
        Just(golem_common::model::quota::EnforcementAction::Throttle),
        Just(golem_common::model::quota::EnforcementAction::Terminate),
    ]
    .boxed()
}

fn arb_time_period() -> BoxedStrategy<golem_common::model::quota::TimePeriod> {
    prop_oneof![
        Just(golem_common::model::quota::TimePeriod::Second),
        Just(golem_common::model::quota::TimePeriod::Minute),
        Just(golem_common::model::quota::TimePeriod::Hour),
        Just(golem_common::model::quota::TimePeriod::Day),
        Just(golem_common::model::quota::TimePeriod::Month),
        Just(golem_common::model::quota::TimePeriod::Year)
    ]
    .boxed()
}

fn arb_api_predicate_value()
-> BoxedStrategy<golem_common::base_model::retry_policy::ApiPredicateValue> {
    prop_oneof![
        arb_small_string().prop_map(|value| {
            golem_common::base_model::retry_policy::ApiPredicateValue::Text(
                golem_common::base_model::retry_policy::ApiTextValue { value },
            )
        }),
        any::<i64>().prop_map(|value| {
            golem_common::base_model::retry_policy::ApiPredicateValue::Integer(
                golem_common::base_model::retry_policy::ApiIntegerValue { value },
            )
        }),
        any::<bool>().prop_map(|value| {
            golem_common::base_model::retry_policy::ApiPredicateValue::Boolean(
                golem_common::base_model::retry_policy::ApiBooleanValue { value },
            )
        }),
    ]
    .boxed()
}

fn arb_api_predicate() -> BoxedStrategy<golem_common::base_model::retry_policy::ApiPredicate> {
    arb_api_predicate_with_depth(2)
}

fn arb_api_predicate_with_depth(
    depth: u32,
) -> BoxedStrategy<golem_common::base_model::retry_policy::ApiPredicate> {
    let leaf = prop_oneof![
        (arb_small_string(), arb_api_predicate_value()).prop_map(|(property, value)| {
            golem_common::base_model::retry_policy::ApiPredicate::PropEq(
                golem_common::base_model::retry_policy::ApiPropertyComparison { property, value },
            )
        }),
        (arb_small_string(), arb_api_predicate_value()).prop_map(|(property, value)| {
            golem_common::base_model::retry_policy::ApiPredicate::PropNeq(
                golem_common::base_model::retry_policy::ApiPropertyComparison { property, value },
            )
        }),
        (arb_small_string(), arb_api_predicate_value()).prop_map(|(property, value)| {
            golem_common::base_model::retry_policy::ApiPredicate::PropGt(
                golem_common::base_model::retry_policy::ApiPropertyComparison { property, value },
            )
        }),
        (arb_small_string(), arb_api_predicate_value()).prop_map(|(property, value)| {
            golem_common::base_model::retry_policy::ApiPredicate::PropGte(
                golem_common::base_model::retry_policy::ApiPropertyComparison { property, value },
            )
        }),
        (arb_small_string(), arb_api_predicate_value()).prop_map(|(property, value)| {
            golem_common::base_model::retry_policy::ApiPredicate::PropLt(
                golem_common::base_model::retry_policy::ApiPropertyComparison { property, value },
            )
        }),
        (arb_small_string(), arb_api_predicate_value()).prop_map(|(property, value)| {
            golem_common::base_model::retry_policy::ApiPredicate::PropLte(
                golem_common::base_model::retry_policy::ApiPropertyComparison { property, value },
            )
        }),
        arb_small_string().prop_map(|property| {
            golem_common::base_model::retry_policy::ApiPredicate::PropExists(
                golem_common::base_model::retry_policy::ApiPropertyExistence { property },
            )
        }),
        (
            arb_small_string(),
            proptest::collection::vec(arb_api_predicate_value(), 0..4),
        )
            .prop_map(|(property, values)| {
                golem_common::base_model::retry_policy::ApiPredicate::PropIn(
                    golem_common::base_model::retry_policy::ApiPropertySetCheck {
                        property,
                        values,
                    },
                )
            }),
        (arb_small_string(), arb_small_string()).prop_map(|(property, pattern)| {
            golem_common::base_model::retry_policy::ApiPredicate::PropMatches(
                golem_common::base_model::retry_policy::ApiPropertyPattern { property, pattern },
            )
        }),
        (arb_small_string(), arb_small_string()).prop_map(|(property, prefix)| {
            golem_common::base_model::retry_policy::ApiPredicate::PropStartsWith(
                golem_common::base_model::retry_policy::ApiPropertyPrefix { property, prefix },
            )
        }),
        (arb_small_string(), arb_small_string()).prop_map(|(property, substring)| {
            golem_common::base_model::retry_policy::ApiPredicate::PropContains(
                golem_common::base_model::retry_policy::ApiPropertySubstring {
                    property,
                    substring,
                },
            )
        }),
        Just(golem_common::base_model::retry_policy::ApiPredicate::True(
            golem_common::base_model::retry_policy::ApiPredicateTrue {},
        )),
        Just(golem_common::base_model::retry_policy::ApiPredicate::False(
            golem_common::base_model::retry_policy::ApiPredicateFalse {},
        )),
    ]
    .boxed();

    if depth == 0 {
        return leaf;
    }

    let inner = arb_api_predicate_with_depth(depth - 1);
    prop_oneof![
        leaf,
        (inner.clone(), inner.clone()).prop_map(|(left, right)| {
            golem_common::base_model::retry_policy::ApiPredicate::And(
                golem_common::base_model::retry_policy::ApiPredicatePair {
                    left: Box::new(left),
                    right: Box::new(right),
                },
            )
        }),
        (inner.clone(), inner.clone()).prop_map(|(left, right)| {
            golem_common::base_model::retry_policy::ApiPredicate::Or(
                golem_common::base_model::retry_policy::ApiPredicatePair {
                    left: Box::new(left),
                    right: Box::new(right),
                },
            )
        }),
        inner.prop_map(|predicate| {
            golem_common::base_model::retry_policy::ApiPredicate::Not(
                golem_common::base_model::retry_policy::ApiPredicateNot {
                    predicate: Box::new(predicate),
                },
            )
        }),
    ]
    .boxed()
}

fn arb_api_retry_policy() -> BoxedStrategy<golem_common::base_model::retry_policy::ApiRetryPolicy> {
    arb_api_retry_policy_with_depth(2)
}

fn arb_api_retry_policy_with_depth(
    depth: u32,
) -> BoxedStrategy<golem_common::base_model::retry_policy::ApiRetryPolicy> {
    let leaf = prop_oneof![
        arb_small_u64().prop_map(|delay_ms| {
            golem_common::base_model::retry_policy::ApiRetryPolicy::Periodic(
                golem_common::base_model::retry_policy::ApiPeriodicPolicy { delay_ms },
            )
        }),
        (arb_small_u64(), 0.0f64..10.0).prop_map(|(base_delay_ms, factor)| {
            golem_common::base_model::retry_policy::ApiRetryPolicy::Exponential(
                golem_common::base_model::retry_policy::ApiExponentialPolicy {
                    base_delay_ms,
                    factor,
                },
            )
        }),
        (arb_small_u64(), arb_small_u64()).prop_map(|(first_ms, second_ms)| {
            golem_common::base_model::retry_policy::ApiRetryPolicy::Fibonacci(
                golem_common::base_model::retry_policy::ApiFibonacciPolicy {
                    first_ms,
                    second_ms,
                },
            )
        }),
        Just(
            golem_common::base_model::retry_policy::ApiRetryPolicy::Immediate(
                golem_common::base_model::retry_policy::ApiImmediatePolicy {},
            )
        ),
        Just(
            golem_common::base_model::retry_policy::ApiRetryPolicy::Never(
                golem_common::base_model::retry_policy::ApiNeverPolicy {},
            )
        ),
    ]
    .boxed();

    if depth == 0 {
        return leaf;
    }

    let inner = arb_api_retry_policy_with_depth(depth - 1);
    prop_oneof![
        leaf,
        (any::<u32>(), inner.clone()).prop_map(|(max_retries, inner)| {
            golem_common::base_model::retry_policy::ApiRetryPolicy::CountBox(
                golem_common::base_model::retry_policy::ApiCountBoxPolicy {
                    max_retries,
                    inner: Box::new(inner),
                },
            )
        }),
        (arb_small_u64(), inner.clone()).prop_map(|(limit_ms, inner)| {
            golem_common::base_model::retry_policy::ApiRetryPolicy::TimeBox(
                golem_common::base_model::retry_policy::ApiTimeBoxPolicy {
                    limit_ms,
                    inner: Box::new(inner),
                },
            )
        }),
        (arb_small_u64(), arb_small_u64(), inner.clone()).prop_map(
            |(min_delay_ms, max_delay_ms, inner)| {
                golem_common::base_model::retry_policy::ApiRetryPolicy::Clamp(
                    golem_common::base_model::retry_policy::ApiClampPolicy {
                        min_delay_ms,
                        max_delay_ms,
                        inner: Box::new(inner),
                    },
                )
            },
        ),
        (arb_small_u64(), inner.clone()).prop_map(|(delay_ms, inner)| {
            golem_common::base_model::retry_policy::ApiRetryPolicy::AddDelay(
                golem_common::base_model::retry_policy::ApiAddDelayPolicy {
                    delay_ms,
                    inner: Box::new(inner),
                },
            )
        }),
        (0.0f64..1.0, inner.clone()).prop_map(|(factor, inner)| {
            golem_common::base_model::retry_policy::ApiRetryPolicy::Jitter(
                golem_common::base_model::retry_policy::ApiJitterPolicy {
                    factor,
                    inner: Box::new(inner),
                },
            )
        }),
        (arb_api_predicate(), inner.clone()).prop_map(|(predicate, inner)| {
            golem_common::base_model::retry_policy::ApiRetryPolicy::FilteredOn(
                golem_common::base_model::retry_policy::ApiFilteredOnPolicy {
                    predicate,
                    inner: Box::new(inner),
                },
            )
        }),
        (inner.clone(), inner.clone()).prop_map(|(first, second)| {
            golem_common::base_model::retry_policy::ApiRetryPolicy::AndThen(
                golem_common::base_model::retry_policy::ApiRetryPolicyPair {
                    first: Box::new(first),
                    second: Box::new(second),
                },
            )
        },),
        (inner.clone(), inner.clone()).prop_map(|(first, second)| {
            golem_common::base_model::retry_policy::ApiRetryPolicy::Union(
                golem_common::base_model::retry_policy::ApiRetryPolicyPair {
                    first: Box::new(first),
                    second: Box::new(second),
                },
            )
        }),
        (inner.clone(), inner.clone()).prop_map(|(first, second)| {
            golem_common::base_model::retry_policy::ApiRetryPolicy::Intersect(
                golem_common::base_model::retry_policy::ApiRetryPolicyPair {
                    first: Box::new(first),
                    second: Box::new(second),
                },
            )
        }),
    ]
    .boxed()
}

fn arb_mcp_import_authorize_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            any::<u64>(),
            any::<Option<u64>>(),
            prop::option::of("[a-z][a-z0-9_-]{0,20}"),
        )
            .prop_map(|(authorization_id, deployment_revision, import)| {
                crate::model::mcp::McpImportAuthorizeView(
                    crate::model::mcp::McpImportAuthorization {
                        authorization_url: format!(
                            "https://provider.example/authorize?id={authorization_id}"
                        ),
                        deployment_revision,
                        import,
                    },
                )
            }),
    )
}

fn arb_mcp_import_oauth_status() -> impl Strategy<Value = crate::model::mcp::McpImportOAuthStatus> {
    (
        any::<u128>(),
        any::<Option<u64>>(),
        prop::option::of("[a-z][a-z0-9_-]{0,20}"),
        any::<String>(),
        any::<String>(),
    )
        .prop_map(
            |(environment_id, deployment_revision, import, security_scheme, status)| {
                crate::model::mcp::McpImportOAuthStatus {
                    environment_id: uuid::Uuid::from_u128(environment_id),
                    deployment_revision,
                    import,
                    security_scheme,
                    status,
                }
            },
        )
}

fn arb_mcp_import_complete_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_mcp_import_oauth_status().prop_map(crate::model::mcp::McpImportCompleteView),
    )
}

fn arb_mcp_import_disconnect_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_mcp_import_oauth_status().prop_map(crate::model::mcp::McpImportDisconnectView),
    )
}

fn arb_mcp_import_status_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_mcp_import_oauth_status().prop_map(crate::model::mcp::McpImportStatusView),
    )
}

fn arb_mcp_import_tools_result() -> OutputDocumentStrategy {
    serialized_output(
        (
            any::<u128>(),
            any::<u64>(),
            prop::option::of("[a-z][a-z0-9_-]{0,20}"),
            any::<String>(),
            prop::collection::vec((any::<String>(), any::<String>()), 0..3),
            prop::collection::vec((any::<String>(), any::<String>()), 0..3),
        )
            .prop_map(
                |(
                    environment_id,
                    deployment_revision,
                    import,
                    protocol_version,
                    tools,
                    diagnostics,
                )| {
                    crate::model::mcp::McpImportToolsView(crate::model::mcp::McpImportTools {
                        environment_id: uuid::Uuid::from_u128(environment_id),
                        deployment_revision,
                        import,
                        protocol_version,
                        tools: tools
                            .into_iter()
                            .map(
                                |(upstream_name, digest)| golem_client::model::McpImportedTool {
                                    upstream_name,
                                    digest,
                                    definition: sample_tool_release().definition,
                                },
                            )
                            .collect(),
                        diagnostics: diagnostics
                            .into_iter()
                            .map(|(upstream_name, reason)| {
                                golem_client::model::McpImportDiagnostic {
                                    upstream_name,
                                    reason,
                                }
                            })
                            .collect(),
                    })
                },
            ),
    )
}

fn arb_retry_policy_create_result() -> OutputDocumentStrategy {
    serialized_output((arb_created_or_updated(), arb_retry_policy()).prop_map(
        |(action, retry_policy)| crate::model::retry_policy::RetryPolicyCreateView {
            action,
            retry_policy,
        },
    ))
}

fn arb_retry_policy_delete_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_retry_policy().prop_map(crate::model::retry_policy::RetryPolicyDeleteView::from),
    )
}

fn arb_retry_policy_get_result() -> OutputDocumentStrategy {
    serialized_output(arb_retry_policy().prop_map(crate::model::retry_policy::RetryPolicyGetView))
}

fn arb_retry_policy_update_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_retry_policy().prop_map(crate::model::retry_policy::RetryPolicyUpdateView),
    )
}

fn arb_retry_policy_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_retry_policy(), 0..5).prop_map(|retry_policies| {
            crate::model::retry_policy::RetryPolicyListView { retry_policies }
        }),
    )
}

fn arb_volume() -> impl Strategy<Value = golem_common::base_model::volume::Volume> {
    use golem_common::base_model::agent_secret::AgentSecretPath;
    use golem_common::base_model::volume::{
        Volume, VolumeAuthPath, VolumeConfig, VolumeId, VolumeKind, VolumeRevision,
    };
    (arb_uuid(), arb_uuid(), arb_small_u64(), any::<bool>()).prop_map(
        |(id, environment_id, revision, custom)| Volume {
            id: VolumeId(id),
            environment_id: golem_common::model::environment::EnvironmentId(environment_id),
            name: "corpus".to_owned(),
            revision: VolumeRevision::new(revision).unwrap(),
            config: VolumeConfig {
                kind: VolumeKind::S3,
                endpoint: custom.then(|| "https://store.example".to_owned()),
                bucket: "customer-corpus".to_owned(),
                prefix: "reports/".to_owned(),
                region: "us-west-2".to_owned(),
                auth: VolumeAuthPath(AgentSecretPath(vec!["aws".into(), "corpus-reader".into()])),
            },
        },
    )
}

fn arb_volume_entry_result() -> OutputDocumentStrategy {
    serialized_output(arb_volume().prop_map(crate::model::volume::VolumeEntryView))
}

fn arb_volume_list_result() -> OutputDocumentStrategy {
    serialized_output(
        proptest::collection::vec(arb_volume(), 0..4)
            .prop_map(|volumes| crate::model::volume::VolumeListView { volumes }),
    )
}

fn arb_volume_delete_result() -> OutputDocumentStrategy {
    serialized_output(
        arb_small_string().prop_map(|name| crate::model::volume::VolumeDeleteView { name }),
    )
}

fn arb_retry_policy() -> BoxedStrategy<golem_common::model::retry_policy::RetryPolicyDto> {
    (
        arb_uuid(),
        arb_uuid(),
        arb_small_string(),
        arb_small_u64(),
        any::<u32>(),
        arb_api_predicate(),
        arb_api_retry_policy(),
    )
        .prop_map(
            |(id, environment_id, name, revision, priority, predicate, policy)| {
                golem_common::model::retry_policy::RetryPolicyDto {
                    id: golem_common::model::retry_policy::RetryPolicyId(id),
                    environment_id: golem_common::model::environment::EnvironmentId(environment_id),
                    name,
                    revision: golem_common::model::retry_policy::RetryPolicyRevision::new(revision)
                        .expect("generated revision should be valid"),
                    priority,
                    predicate: golem_common::model::UntypedJsonBody(
                        serde_json::to_value(predicate)
                            .expect("generated predicate should serialize"),
                    ),
                    policy: golem_common::model::UntypedJsonBody(
                        serde_json::to_value(policy)
                            .expect("generated retry policy should serialize"),
                    ),
                }
            },
        )
        .boxed()
}

fn arb_secret_create_result() -> OutputDocumentStrategy {
    use crate::model::create_action::CreateAction;

    (
        arb_secret(),
        prop_oneof![
            Just(CreateAction::Created),
            Just(CreateAction::Updated),
            Just(CreateAction::Replaced),
        ],
    )
        .prop_map(|(secret, action)| {
            to_structured_output_value_masked(
                crate::model::secret::SecretCreateView {
                    action,
                    secret: secret.into(),
                },
                MaskingConfig::hide_secrets(),
            )
            .expect("generated secret create should serialize")
        })
        .boxed()
}

fn arb_secret_delete_result() -> OutputDocumentStrategy {
    arb_secret()
        .prop_map(|secret| {
            to_structured_output_value_masked(
                crate::model::secret::SecretDeleteView::from(
                    crate::model::secret::SecretView::from(secret),
                ),
                MaskingConfig::hide_secrets(),
            )
            .expect("generated secret delete should serialize")
        })
        .boxed()
}

fn arb_secret_get_result() -> OutputDocumentStrategy {
    arb_secret()
        .prop_map(|secret| {
            to_structured_output_value_masked(
                crate::model::secret::SecretGetView(secret.into()),
                MaskingConfig::hide_secrets(),
            )
            .expect("generated secret get should serialize")
        })
        .boxed()
}

fn arb_secret_update_result() -> OutputDocumentStrategy {
    arb_secret()
        .prop_map(|secret| {
            to_structured_output_value_masked(
                crate::model::secret::SecretUpdateView(secret.into()),
                MaskingConfig::hide_secrets(),
            )
            .expect("generated secret update should serialize")
        })
        .boxed()
}

fn arb_secret_list_result() -> OutputDocumentStrategy {
    proptest::collection::vec(arb_secret(), 0..5)
        .prop_map(|secrets| {
            to_structured_output_value_masked(
                crate::model::secret::SecretListView {
                    secrets: secrets.into_iter().map(Into::into).collect(),
                    environment_name: "generated-environment".to_string(),
                    show_ids: false,
                },
                MaskingConfig::hide_secrets(),
            )
            .expect("generated secret list should serialize")
        })
        .boxed()
}

fn arb_secret() -> BoxedStrategy<golem_client::model::AgentSecretDto> {
    (
        arb_uuid(),
        arb_uuid(),
        proptest::collection::vec(arb_small_string(), 1..4),
        arb_small_u64(),
        arb_secret_type_and_value(),
        proptest::collection::vec(arb_small_string(), 0..4),
    )
        .prop_map(
            |(id, environment_id, path, revision, (secret_type, secret_value), destinations)| {
                golem_client::model::AgentSecretDto {
                    id: golem_common::model::agent_secret::AgentSecretId(id),
                    environment_id: golem_common::model::environment::EnvironmentId(environment_id),
                    path: golem_common::model::agent_secret::CanonicalAgentSecretPath(path),
                    revision: golem_common::model::agent_secret::AgentSecretRevision::new(revision)
                        .expect("generated revision should be valid"),
                    secret_type,
                    has_value: secret_value.is_some(),
                    destinations,
                }
            },
        )
        .boxed()
}

fn arb_secret_type_and_value() -> BoxedStrategy<(
    golem_common::schema::SchemaGraph,
    Option<golem_common::schema::SchemaValue>,
)> {
    prop_oneof![
        proptest::option::of(
            arb_small_string().prop_map(golem_common::schema::SchemaValue::String)
        )
        .prop_map(|value| {
            (
                golem_common::schema::SchemaGraph::anonymous(
                    golem_common::schema::SchemaType::string(),
                ),
                value,
            )
        }),
        proptest::option::of(any::<bool>().prop_map(golem_common::schema::SchemaValue::Bool))
            .prop_map(|value| {
                (
                    golem_common::schema::SchemaGraph::anonymous(
                        golem_common::schema::SchemaType::bool(),
                    ),
                    value,
                )
            }),
        proptest::option::of(arb_small_u64().prop_map(golem_common::schema::SchemaValue::U64))
            .prop_map(|value| {
                (
                    golem_common::schema::SchemaGraph::anonymous(
                        golem_common::schema::SchemaType::u64(),
                    ),
                    value,
                )
            }),
        proptest::option::of(
            proptest::collection::vec(arb_small_u64(), 0..3).prop_map(|values| {
                golem_common::schema::SchemaValue::List {
                    elements: values
                        .into_iter()
                        .map(golem_common::schema::SchemaValue::U64)
                        .collect(),
                }
            })
        )
        .prop_map(|value| {
            (
                golem_common::schema::SchemaGraph::anonymous(
                    golem_common::schema::SchemaType::list(golem_common::schema::SchemaType::u64()),
                ),
                value,
            )
        }),
        proptest::option::of(proptest::option::of(arb_small_string()).prop_map(|value| {
            golem_common::schema::SchemaValue::Option {
                inner: value
                    .map(|value| Box::new(golem_common::schema::SchemaValue::String(value))),
            }
        }))
        .prop_map(|value| {
            (
                golem_common::schema::SchemaGraph::anonymous(
                    golem_common::schema::SchemaType::option(
                        golem_common::schema::SchemaType::string(),
                    ),
                ),
                value,
            )
        }),
    ]
    .boxed()
}

fn arb_json_value(depth: u32) -> OutputDocumentStrategy {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(|value| json!(value)),
        arb_small_string().prop_map(Value::String),
    ];

    if depth == 0 {
        return leaf.boxed();
    }

    let inner = arb_json_value(depth - 1);
    prop_oneof![
        leaf,
        proptest::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
        proptest::collection::btree_map(arb_small_string(), inner, 0..4)
            .prop_map(|map| Value::Object(map.into_iter().collect())),
    ]
    .boxed()
}

fn arb_format_string() -> BoxedStrategy<&'static str> {
    prop_oneof![
        Just("json"),
        Just("pretty-json"),
        Just("yaml"),
        Just("pretty-yaml"),
        Just("text"),
        Just("toon")
    ]
    .boxed()
}

fn arb_format() -> BoxedStrategy<crate::model::format::Format> {
    prop_oneof![
        Just(crate::model::format::Format::Json),
        Just(crate::model::format::Format::PrettyJson),
        Just(crate::model::format::Format::Yaml),
        Just(crate::model::format::Format::PrettyYaml),
        Just(crate::model::format::Format::Text),
        Just(crate::model::format::Format::Toon),
    ]
    .boxed()
}

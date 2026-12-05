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

use crate::command::account::{AccountLimitsSubcommand, AccountSubcommand, AccountUsageSubcommand};
use crate::command::shared_args::PostDeployArgs;
use crate::command::worker::AgentSubcommand;
use crate::command::{
    GolemCliCommand, GolemCliSubcommand, builtin_exec_subcommands, help_target_to_subcommand_names,
    parse_agent_stream_ping_interval,
};
use crate::error::ShowClapHelpTarget;
use crate::model::agent::AgentUpdateMode;
use crate::model::format::Format;
use clap::builder::StyledStr;
use clap::{Command, CommandFactory, Parser};
use itertools::Itertools;
use std::collections::{BTreeMap, BTreeSet};
use strum::IntoEnumIterator;
use test_r::test;

#[test]
fn generate_bridge_parses_repeated_rust_configuration_options() {
    let command = GolemCliCommand::try_parse_from([
        "golem",
        "generate-bridge",
        "--language",
        "rust",
        "--derive-rule",
        "^Order=serde::Serialize",
        "--derive-rule",
        "Result$=Eq,Hash",
        "--rust-dependency",
        "serde_with = { version = \"3\", features = [\"macros\"] }",
        "--rust-dependency",
        "local = { path = \"../local\", package = \"actual\" }",
    ])
    .unwrap();
    let GolemCliSubcommand::GenerateBridge {
        derive_rule,
        rust_dependency,
        ..
    } = command.subcommand
    else {
        panic!("expected generate-bridge command");
    };
    assert_eq!(derive_rule.len(), 2);
    assert_eq!(rust_dependency.len(), 2);
}

#[test]
fn agent_stream_ping_interval_rejects_zero_duration() {
    // A syntactically valid ISO-8601 zero would panic `tokio::time::interval`; it must
    // surface as a configuration error instead of crashing streaming.
    assert!(parse_agent_stream_ping_interval("PT0S").is_err());
    assert!(parse_agent_stream_ping_interval("PT0H0M0S").is_err());

    let parsed = parse_agent_stream_ping_interval("PT2S").expect("PT2S is a valid interval");
    assert_eq!(parsed, std::time::Duration::from_secs(2));

    assert!(parse_agent_stream_ping_interval("not-a-duration").is_err());
}

#[test]
fn format_flag_accepts_the_names_profile_config_accepts() {
    for (name, expected) in [
        ("pretty", Format::PrettyJson),
        ("pretty-json", Format::PrettyJson),
        ("pretty-yaml", Format::PrettyYaml),
        ("toon", Format::Toon),
    ] {
        let command = GolemCliCommand::try_parse_from(["golem", "--format", name, "build"])
            .unwrap_or_else(|error| panic!("--format {name}: {error}"));
        assert_eq!(
            command.global_flags.format,
            Some(expected),
            "--format {name}"
        );
        let config: Format = serde_json::from_value(serde_json::json!(name)).unwrap();
        assert_eq!(config, expected, "profile default format {name}");
    }
    assert!(
        GolemCliCommand::try_parse_from(["golem", "--format", "pretty-text", "build"]).is_err()
    );
    assert!(parse_oplog(&["--format", "jsonl"]).is_err());
    assert!(serde_json::from_value::<Format>(serde_json::json!("jsonl")).is_err());
}

#[test]
fn command_debug_assert() {
    GolemCliCommand::command().debug_assert();
}

fn parse_oplog(extra: &[&str]) -> Result<GolemCliCommand, clap::Error> {
    GolemCliCommand::try_parse_from(
        ["golem", "agent", "oplog", "A(\"x\")"]
            .into_iter()
            .chain(extra.iter().copied()),
    )
}

fn oplog_export_args(command: GolemCliCommand) -> crate::command::shared_args::OplogExportArgs {
    match command.subcommand {
        GolemCliSubcommand::Agent {
            subcommand: crate::command::worker::AgentSubcommand::Oplog { export, .. },
        } => export,
        _ => panic!("expected agent oplog"),
    }
}

#[test]
fn oplog_query_combines_with_a_range_and_the_file_export_excludes_the_other_outputs() {
    assert!(parse_oplog(&["--query", "error", "--from", "3", "--to", "9"]).is_ok());
    assert!(parse_oplog(&["--to", "9", "--format", "json", "--output", "f.jsonl"]).is_ok());
    assert!(parse_oplog(&["--output-mode", "grouped", "--output", "f.json"]).is_ok());
    assert!(parse_oplog(&["--output-mode", "records"]).is_ok());
    [
        vec!["--output", "f.jsonl", "--page"],
        vec!["--output", "f.jsonl", "--html", "f.html"],
        vec!["--output", "f.jsonl", "--serve"],
        vec!["--output", "f.jsonl", "--obfuscate"],
        vec!["--output", "f.jsonl", "--omit-payloads"],
        vec!["--output-mode", "grouped", "--page"],
        vec!["--to", "9", "--obfuscate"],
        vec!["--to", "9", "--html", "f.html"],
        vec!["--to", "9", "--serve"],
    ]
    .into_iter()
    .for_each(|conflicting| {
        assert_eq!(
            parse_oplog(&conflicting).unwrap_err().kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "{conflicting:?}"
        )
    });
}

#[test]
fn oplog_keep_flags_and_max_entry_bytes_require_obfuscate() {
    for flag in [
        vec!["--keep-scalars"],
        vec!["--keep-shape"],
        vec!["--keep-error-text"],
        vec!["--max-entry-bytes", "10"],
    ] {
        let error = parse_oplog(&flag).unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument,
            "{flag:?}"
        );
        let with_obfuscate: Vec<&str> = flag.iter().copied().chain(["--obfuscate"]).collect();
        assert!(parse_oplog(&with_obfuscate).is_ok(), "{flag:?}");
    }
    let plain = oplog_export_args(parse_oplog(&[]).unwrap());
    assert!(!plain.obfuscate);
    let export = oplog_export_args(parse_oplog(&["--obfuscate"]).unwrap());
    assert!(export.obfuscate);
    assert_eq!(export.max_entry_bytes, 16_777_216);
    assert!(!export.keep_scalars && !export.keep_shape && !export.keep_error_text);
}

#[test]
fn oplog_omit_payloads_and_page_conflict_with_obfuscate() {
    for flag in ["--omit-payloads", "--page"] {
        let error = parse_oplog(&[flag, "--obfuscate"]).unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "{flag}"
        );
        assert!(parse_oplog(&[flag]).is_ok(), "{flag}");
    }
}

#[test]
fn oplog_show_claims_conflicts_only_with_obfuscate() {
    // An obfuscated export never shows claims.
    let error = parse_oplog(&["--show-claims", "--obfuscate"]).unwrap_err();
    assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    // Every other output of the oplog takes the flag: the text and structured output, one
    // page, a search, the HTML export and the live viewer.
    for allowed in [
        vec!["--show-claims"],
        vec!["--show-claims", "--page"],
        vec!["--show-claims", "--query", "error"],
        vec!["--show-claims", "--html", "report.html"],
        vec!["--show-claims", "--serve"],
    ] {
        assert!(parse_oplog(&allowed).is_ok(), "{allowed:?}");
    }
}

#[test]
fn invocation_get_accepts_claims_but_not_obfuscation() {
    let args = [
        "golem",
        "invocation",
        "get",
        "report.00000000-0000-0000-0000-000000000001",
        "--show-claims",
    ];
    assert!(GolemCliCommand::try_parse_from(args).is_ok());
    let error =
        GolemCliCommand::try_parse_from(args.into_iter().chain(["--obfuscate"])).unwrap_err();
    assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
}

#[test]
fn oplog_obfuscate_parses_with_from_query_html_serve() {
    for extra in [
        vec!["--from", "5"],
        vec!["--query", "error"],
        vec!["--from", "5", "--query", "error"],
        vec!["--html", "report.html", "--open"],
        vec!["--serve", "--port", "0", "--no-open"],
        vec![
            "--keep-scalars",
            "--keep-shape",
            "--keep-error-text",
            "--max-entry-bytes",
            "400000",
        ],
    ] {
        let args: Vec<&str> = extra.iter().copied().chain(["--obfuscate"]).collect();
        let export = oplog_export_args(parse_oplog(&args).unwrap_or_else(|e| {
            panic!("{args:?}: {e}");
        }));
        assert!(export.obfuscate);
    }
    assert!(parse_oplog(&["--obfuscate", "--html", "a.html", "--serve"]).is_err());
}

#[test]
fn tool_commands_follow_deployment_release_and_grant_hierarchy() {
    for args in [
        vec!["golem", "tool", "list"],
        vec!["golem", "tool", "get", "grep"],
        vec!["golem", "tool", "release", "list"],
        vec![
            "golem",
            "tool",
            "grant",
            "create",
            "--release-id",
            "00000000-0000-0000-0000-000000000001",
        ],
        vec!["golem", "tool", "grant", "list"],
        vec![
            "golem",
            "tool",
            "grant",
            "get",
            "00000000-0000-0000-0000-000000000001",
        ],
        vec![
            "golem",
            "tool",
            "grant",
            "delete",
            "00000000-0000-0000-0000-000000000001",
        ],
        vec![
            "golem",
            "tool",
            "grant",
            "restore",
            "00000000-0000-0000-0000-000000000001",
        ],
    ] {
        assert!(
            GolemCliCommand::try_parse_from(args.clone()).is_ok(),
            "failed to parse {args:?}"
        );
    }

    assert!(GolemCliCommand::try_parse_from(["golem", "environment", "tool", "list"]).is_err());
}

#[test]
fn tool_invoke_enforces_live_io_argument_ownership() {
    let base = [
        "golem",
        "tool",
        "invoke",
        "--component",
        "example:component",
        "native",
    ];
    for suffix in [
        &["--trigger", "--stdin", "-"][..],
        &["--trigger", "--stdout"][..],
        &["--trigger", "--stderr"][..],
        &["--lookup"][..],
        &["--output", "result.bin"][..],
        &["--stderr-output", "errors.bin"][..],
    ] {
        assert!(
            GolemCliCommand::try_parse_from(base.into_iter().chain(suffix.iter().copied()))
                .is_err(),
            "unexpectedly accepted {suffix:?}"
        );
    }
    assert!(
        GolemCliCommand::try_parse_from(base.into_iter().chain([
            "--stdin",
            "-",
            "--stdout",
            "--output",
            "result.bin",
            "--stderr",
            "--stderr-output",
            "errors.bin"
        ]))
        .is_ok()
    );
}

#[test]
fn secret_value_options_are_mutually_exclusive() {
    let create = ["golem", "secret", "create", "apiKey", "--type", "String"];
    let update = ["golem", "secret", "update", "apiKey"];
    for (base, options) in [
        (&create[..], ["--value=x", "--value-stdin", "--no-value"]),
        (&update[..], ["--value=x", "--value-stdin", "--unset"]),
    ] {
        assert!(
            GolemCliCommand::try_parse_from(base.iter().copied()).is_ok(),
            "unexpectedly rejected {base:?} without a value option"
        );
        for option in options {
            assert!(
                GolemCliCommand::try_parse_from(base.iter().copied().chain([option])).is_ok(),
                "unexpectedly rejected {base:?} with {option}"
            );
        }
        for (i, first) in options.iter().enumerate() {
            for second in &options[i + 1..] {
                assert!(
                    GolemCliCommand::try_parse_from(base.iter().copied().chain([*first, *second]))
                        .is_err(),
                    "unexpectedly accepted {base:?} with {first} and {second}"
                );
            }
        }
    }
}

#[test]
fn secret_create_replace_on_type_change_requires_update_existing() {
    let base = ["golem", "secret", "create", "apiKey", "--type", "String"];
    assert!(
        GolemCliCommand::try_parse_from(base.into_iter().chain(["--replace-on-type-change"]))
            .is_err()
    );
    assert!(
        GolemCliCommand::try_parse_from(
            base.into_iter()
                .chain(["--update-existing", "--replace-on-type-change"])
        )
        .is_ok()
    );
}

#[test]
fn tool_invoke_passes_tool_options_after_separator_unchanged() {
    let parsed = GolemCliCommand::try_parse_from([
        "golem",
        "tool",
        "invoke",
        "--component",
        "example:component",
        "--stdout",
        "native",
        "--",
        "query",
        "--stdout",
        "--help",
        "-vv",
        "--",
        "-file",
    ])
    .unwrap();
    let GolemCliSubcommand::Tool {
        subcommand: crate::command::tool::ToolSubcommand::Invoke(args),
    } = parsed.subcommand
    else {
        panic!()
    };
    assert!(args.stdout);
    assert_eq!(
        args.tool_args,
        ["query", "--stdout", "--help", "-vv", "--", "-file"]
    );
    assert!(
        GolemCliCommand::try_parse_from([
            "golem",
            "tool",
            "invoke",
            "--component",
            "example:component",
            "native",
            "query",
        ])
        .is_err()
    );
}

#[test]
fn all_commands_and_args_has_doc() {
    fn collect_docs(
        path: &mut Vec<String>,
        doc_by_cmd_path: &mut BTreeMap<String, Option<StyledStr>>,
        command: &Command,
    ) {
        path.push(command.get_name().to_string());
        let key = path.iter().join(" ");

        doc_by_cmd_path.insert(key.clone(), command.get_about().cloned());

        for arg in command.get_arguments() {
            doc_by_cmd_path.insert(
                if arg.is_positional() {
                    format!("{} |{}|", key, arg.get_id().to_string().to_uppercase())
                } else {
                    format!("{} --{}", key, arg.get_id())
                },
                arg.get_help().cloned(),
            );
        }

        for subcommand in command.get_subcommands() {
            collect_docs(path, doc_by_cmd_path, subcommand);
        }

        path.pop();
    }

    let mut path = vec![];
    let mut doc_by_cmd_path = BTreeMap::new();
    collect_docs(&mut path, &mut doc_by_cmd_path, &GolemCliCommand::command());

    let elems_without_about = doc_by_cmd_path
        .into_iter()
        .filter_map(|(path, about)| about.is_none().then_some(path))
        .collect::<Vec<_>>();

    assert!(
        elems_without_about.is_empty(),
        "\n{}",
        elems_without_about.join("\n")
    );
}

#[test]
fn invalid_arg_matchers_are_using_valid_commands_and_args_names() {
    fn collect_positional_args(
        path: &mut Vec<String>,
        positional_args_by_cmd: &mut BTreeMap<String, BTreeSet<String>>,
        command: &Command,
    ) {
        path.push(command.get_name().to_string());
        let key = path.iter().join(" ");

        positional_args_by_cmd.insert(
            key,
            command
                .get_arguments()
                .filter(|arg| arg.is_positional())
                .map(|arg| arg.get_id().to_string())
                .collect(),
        );

        for subcommand in command.get_subcommands() {
            collect_positional_args(path, positional_args_by_cmd, subcommand);
        }

        path.pop();
    }

    let mut path = vec![];
    let mut positional_args_by_cmd = BTreeMap::new();

    collect_positional_args(
        &mut path,
        &mut positional_args_by_cmd,
        &GolemCliCommand::command(),
    );

    let bad_matchers = GolemCliCommand::invalid_arg_matchers()
        .into_iter()
        .filter_map(|matcher| {
            let cmd_path = format!("golem-cli {}", matcher.subcommands.iter().join(" "));

            let Some(args) = positional_args_by_cmd.get(&cmd_path) else {
                return Some(("command not found".to_string(), matcher));
            };

            let missing_arg = [matcher.missing_positional_arg];

            let bad_args = matcher
                .found_positional_args
                .iter()
                .chain(&missing_arg)
                .filter(|&&arg| !args.contains(arg))
                .collect::<Vec<_>>();

            if !bad_args.is_empty() {
                return Some((
                    format!("args not found: {}", bad_args.into_iter().join(", ")),
                    matcher,
                ));
            }

            None
        })
        .collect::<Vec<_>>();

    assert!(
        bad_matchers.is_empty(),
        "\n{}",
        bad_matchers
            .into_iter()
            .map(|(error, matcher)| format!("error: {error}\nmatcher: {matcher:?}\n"))
            .join("\n")
    )
}

#[test]
fn no_overlapping_flags() {
    fn collect_flags(
        path: &mut Vec<String>,
        flags_by_cmd_path: &mut BTreeMap<String, Vec<String>>,
        global_flags: &mut Vec<String>,
        command: &Command,
    ) {
        path.push(command.get_name().to_string());
        let key = path.iter().join(" ");

        let mut cmd_flag_names = Vec::<String>::new();
        for arg in command.get_arguments() {
            let mut arg_flag_names = Vec::<String>::new();
            if arg.is_positional() {
                continue;
            }

            arg_flag_names.extend(
                arg.get_long_and_visible_aliases()
                    .into_iter()
                    .flatten()
                    .map(|s| s.to_string()),
            );
            arg_flag_names.extend(
                arg.get_short_and_visible_aliases()
                    .into_iter()
                    .flatten()
                    .map(|s| s.to_string()),
            );

            if arg.is_global_set() {
                global_flags.extend(arg_flag_names);
            } else {
                cmd_flag_names.extend(arg_flag_names);
            }
        }

        flags_by_cmd_path.insert(key, cmd_flag_names);

        for subcommand in command.get_subcommands() {
            collect_flags(path, flags_by_cmd_path, global_flags, subcommand);
        }

        path.pop();
    }

    let mut path = vec![];
    let mut flags_by_cmd_path = BTreeMap::<String, Vec<String>>::new();
    let mut global_flags = Vec::<String>::new();
    collect_flags(
        &mut path,
        &mut flags_by_cmd_path,
        &mut global_flags,
        &GolemCliCommand::command(),
    );

    let commands_with_conflicting_flags = flags_by_cmd_path
        .into_iter()
        .map(|(path, flags)| {
            (
                path,
                flags
                    .into_iter()
                    .chain(global_flags.iter().cloned())
                    .counts()
                    .into_iter()
                    .filter(|(_, count)| *count > 1)
                    .collect::<Vec<_>>(),
            )
        })
        .filter(|(_, flags)| !flags.is_empty())
        .collect::<Vec<_>>();

    assert!(
        commands_with_conflicting_flags.is_empty(),
        "\n{}",
        commands_with_conflicting_flags
            .iter()
            .map(|e| format!("{e:?}"))
            .join("\n")
    );
}

#[test]
#[allow(clippy::print_stdout)]
fn builtin_app_subcommands_no_panic() {
    println!("{:?}", builtin_exec_subcommands())
}

#[test]
fn update_agents_accepts_auto_as_update_mode_alias() {
    use crate::model::agent::AgentUpdateMode;
    use clap::Parser;

    let result =
        GolemCliCommand::try_parse_from(["golem", "update-agents", "--update-mode", "auto"]);
    assert!(
        result.is_ok(),
        "Failed to parse --update-mode auto: {:?}",
        result.err()
    );
    let cmd = result.unwrap();
    match cmd.subcommand {
        GolemCliSubcommand::UpdateAgents { update_mode, .. } => {
            assert_eq!(update_mode, AgentUpdateMode::Automatic);
        }
        _ => panic!("Expected UpdateAgents subcommand"),
    }
}

#[test]
fn update_agents_accepts_automatic_as_update_mode() {
    use crate::model::agent::AgentUpdateMode;
    use clap::Parser;

    let result =
        GolemCliCommand::try_parse_from(["golem", "update-agents", "--update-mode", "automatic"]);
    assert!(
        result.is_ok(),
        "Failed to parse --update-mode automatic: {:?}",
        result.err()
    );
    let cmd = result.unwrap();
    match cmd.subcommand {
        GolemCliSubcommand::UpdateAgents { update_mode, .. } => {
            assert_eq!(update_mode, AgentUpdateMode::Automatic);
        }
        _ => panic!("Expected UpdateAgents subcommand"),
    }
}

#[test]
fn account_usage_show_parses_period_and_account_id() {
    let account_id = "00000000-0000-0000-0000-000000000001";
    let command = GolemCliCommand::try_parse_from([
        "golem",
        "account",
        "usage",
        "show",
        "--period",
        "2026-07",
        "--account-id",
        account_id,
    ])
    .unwrap();

    match command.subcommand {
        GolemCliSubcommand::Account {
            subcommand:
                AccountSubcommand::Usage {
                    subcommand:
                        AccountUsageSubcommand::Show {
                            account: selected_account_id,
                            period,
                        },
                },
        } => {
            assert_eq!(
                selected_account_id.account_id.unwrap().to_string(),
                account_id
            );
            assert_eq!(period.unwrap().to_string(), "2026-07");
        }
        _ => panic!("Expected account usage show command"),
    }
}

#[test]
fn account_usage_history_parses_default_and_last() {
    let default_command =
        GolemCliCommand::try_parse_from(["golem", "account", "usage", "history"]).unwrap();
    let last_command =
        GolemCliCommand::try_parse_from(["golem", "account", "usage", "history", "--last", "3"])
            .unwrap();

    match default_command.subcommand {
        GolemCliSubcommand::Account {
            subcommand:
                AccountSubcommand::Usage {
                    subcommand: AccountUsageSubcommand::History { last, .. },
                },
        } => assert_eq!(last, 6),
        _ => panic!("Expected account usage history command"),
    }

    match last_command.subcommand {
        GolemCliSubcommand::Account {
            subcommand:
                AccountSubcommand::Usage {
                    subcommand: AccountUsageSubcommand::History { last, .. },
                },
        } => assert_eq!(last, 3),
        _ => panic!("Expected account usage history command"),
    }
}

#[test]
fn account_limits_show_set_and_unset_parse() {
    let show_command =
        GolemCliCommand::try_parse_from(["golem", "account", "limits", "show"]).unwrap();
    let set_command = GolemCliCommand::try_parse_from([
        "golem",
        "account",
        "limits",
        "set",
        "--max-storage-per-agent",
        "1048576",
    ])
    .unwrap();
    let unset_command = GolemCliCommand::try_parse_from([
        "golem",
        "account",
        "limits",
        "unset",
        "--max-storage-per-agent",
    ])
    .unwrap();
    let memory_command = GolemCliCommand::try_parse_from([
        "golem",
        "account",
        "limits",
        "set",
        "--max-memory-per-agent",
        "2097152",
    ])
    .unwrap();
    let multiple_limits = GolemCliCommand::try_parse_from([
        "golem",
        "account",
        "limits",
        "set",
        "--max-storage-per-agent",
        "1048576",
        "--max-memory-per-agent",
        "2097152",
    ]);
    let missing_limit = GolemCliCommand::try_parse_from(["golem", "account", "limits", "set"]);
    let multiple_unset_limits = GolemCliCommand::try_parse_from([
        "golem",
        "account",
        "limits",
        "unset",
        "--max-storage-per-agent",
        "--max-memory-per-agent",
    ]);

    assert!(matches!(
        show_command.subcommand,
        GolemCliSubcommand::Account {
            subcommand: AccountSubcommand::Limits {
                subcommand: AccountLimitsSubcommand::Show { .. },
            },
        }
    ));
    assert!(matches!(
        set_command.subcommand,
        GolemCliSubcommand::Account {
            subcommand: AccountSubcommand::Limits {
                subcommand: AccountLimitsSubcommand::Set {
                    max_storage_per_agent: Some(1_048_576),
                    ..
                },
            },
        }
    ));
    assert!(matches!(
        unset_command.subcommand,
        GolemCliSubcommand::Account {
            subcommand: AccountSubcommand::Limits {
                subcommand: AccountLimitsSubcommand::Unset { .. },
            },
        }
    ));
    assert!(matches!(
        memory_command.subcommand,
        GolemCliSubcommand::Account {
            subcommand: AccountSubcommand::Limits {
                subcommand: AccountLimitsSubcommand::Set {
                    max_storage_per_agent: None,
                    max_memory_per_agent: Some(2_097_152),
                    ..
                },
            },
        }
    ));
    assert!(multiple_limits.is_err());
    assert!(missing_limit.is_err());
    assert!(multiple_unset_limits.is_err());
}

#[test]
fn account_usage_show_rejects_invalid_period() {
    assert!(
        GolemCliCommand::try_parse_from([
            "golem", "account", "usage", "show", "--period", "2026-13",
        ])
        .is_err()
    );
}

#[test]
fn shipped_account_limit_examples_use_supported_arguments() {
    for text in [
        crate::command_examples::ACCOUNT_LIMITS_SET,
        crate::command_examples::ACCOUNT_LIMITS_UNSET,
        include_str!("../../../../docs/src/content/next/cli/account-usage.mdx"),
    ] {
        for line in text.lines().map(str::trim).filter(|line| {
            line.starts_with("golem-cli account limits ")
                || line.starts_with("golem account limits ")
        }) {
            GolemCliCommand::try_parse_from(line.split_whitespace())
                .unwrap_or_else(|error| panic!("invalid shipped example {line:?}: {error}"));
        }
    }
}

#[test]
fn account_limits_set_rejects_invalid_storage_size() {
    assert!(
        GolemCliCommand::try_parse_from([
            "golem",
            "account",
            "limits",
            "set",
            "--max-storage-per-agent",
            "not-a-size",
        ])
        .is_err()
    );
}

#[test]
fn account_scopes_accept_email_or_id_and_reject_both() {
    let account_id = "00000000-0000-0000-0000-000000000001";
    let commands: &[&[&str]] = &[
        &["account", "get"],
        &["account", "update", "new-name"],
        &["account", "delete"],
        &["account", "usage", "show"],
        &["account", "usage", "history"],
        &["account", "limits", "show"],
        &[
            "account",
            "limits",
            "set",
            "--max-storage-per-agent",
            "1024",
        ],
        &["account", "limits", "unset", "--max-storage-per-agent"],
        &["account", "permission-share", "list"],
        &["account", "permission-share", "get-by-name", "share"],
        &[
            "account",
            "permission-share",
            "new",
            "target@example.com",
            "share",
        ],
        &["plugin", "list"],
        &["plugin", "register", "-"],
        &["card", "list"],
    ];

    for command in commands {
        let base = std::iter::once("golem").chain(command.iter().copied());
        assert!(
            GolemCliCommand::try_parse_from(base.clone().chain(["--account", "owner@example.com"]))
                .is_ok(),
            "email scope failed for {command:?}"
        );
        assert!(
            GolemCliCommand::try_parse_from(base.clone().chain(["--account-id", account_id]))
                .is_ok(),
            "ID scope failed for {command:?}"
        );
        assert!(
            GolemCliCommand::try_parse_from(base.chain([
                "--account",
                "owner@example.com",
                "--account-id",
                account_id
            ]))
            .is_err(),
            "conflicting scope accepted for {command:?}"
        );
    }
}

#[test]
fn plugin_identity_forms_are_complete_and_exclusive() {
    let id = "8fd5e4a2-9cab-4f8e-9d3a-1c2e4f567890";
    for action in ["get", "unregister"] {
        assert!(
            GolemCliCommand::try_parse_from(["golem", "plugin", action, "name", "1.0.0"]).is_ok()
        );
        assert!(GolemCliCommand::try_parse_from(["golem", "plugin", action, "--id", id]).is_ok());
        assert!(GolemCliCommand::try_parse_from(["golem", "plugin", action, "name"]).is_err());
        assert!(GolemCliCommand::try_parse_from(["golem", "plugin", action, id]).is_err());
        assert!(
            GolemCliCommand::try_parse_from([
                "golem", "plugin", action, "name", "1.0.0", "--id", id
            ])
            .is_err()
        );
        assert!(
            GolemCliCommand::try_parse_from([
                "golem",
                "plugin",
                action,
                "--id",
                id,
                "--account",
                "owner@example.com"
            ])
            .is_err()
        );
    }
}

#[test]
fn card_agent_conflicts_with_account_scope_and_include_filters() {
    assert!(
        GolemCliCommand::try_parse_from(["golem", "card", "list", "--agent", "shopping-cart/123"])
            .is_ok()
    );
    for conflicting in [
        "--account",
        "--account-id",
        "--include-root",
        "--include-permission-shares",
        "--include-environment-defaults",
        "--include-agent-initials",
    ] {
        let mut args = vec![
            "golem",
            "card",
            "list",
            "--agent",
            "shopping-cart/123",
            conflicting,
        ];
        if conflicting == "--account" {
            args.push("owner@example.com");
        } else if conflicting == "--account-id" {
            args.push("00000000-0000-0000-0000-000000000001");
        }
        assert!(
            GolemCliCommand::try_parse_from(args).is_err(),
            "accepted --agent with {conflicting}"
        );
    }
}

#[test]
fn help_targets_to_subcommands_uses_valid_subcommands() {
    for target in ShowClapHelpTarget::iter() {
        let command = GolemCliCommand::command();
        let mut command = &command;
        let subcommands = help_target_to_subcommand_names(target);
        for subcommand in &subcommands {
            match command.find_subcommand(subcommand) {
                Some(subcommand) => command = subcommand,
                None => {
                    panic!("Invalid help target: {target}, {subcommands:?}, {subcommand}");
                }
            }
        }
    }
}

fn post_deploy_args(
    update_agents: Option<AgentUpdateMode>,
    redeploy_agents: bool,
    reset: bool,
) -> PostDeployArgs {
    PostDeployArgs {
        update_agents,
        redeploy_agents,
        reset,
    }
}

#[test]
fn post_deploy_args_cli_update_mode_overrides_env_reset() {
    let cli_args = post_deploy_args(Some(AgentUpdateMode::Manual), false, false);
    let env_args = post_deploy_args(None, false, true);

    assert_eq!(
        cli_args.update_agents_mode(&env_args),
        Some(AgentUpdateMode::Manual)
    );
    assert!(!cli_args.delete_agents(&env_args));
    assert!(!cli_args.redeploy_agents(&env_args));
    assert!(!cli_args.allow_incompatible_changes(&env_args));
}

#[test]
fn post_deploy_args_env_reset_enables_delete_and_incompatible_changes() {
    let cli_args = PostDeployArgs::none();
    let env_args = post_deploy_args(None, false, true);

    assert_eq!(cli_args.update_agents_mode(&env_args), None);
    assert!(cli_args.delete_agents(&env_args));
    assert!(cli_args.allow_incompatible_changes(&env_args));
    assert!(!cli_args.redeploy_agents(&env_args));
}

#[test]
fn post_deploy_args_env_redeploy_does_not_delete_agents() {
    let cli_args = PostDeployArgs::none();
    let env_args = post_deploy_args(None, true, false);

    assert_eq!(cli_args.update_agents_mode(&env_args), None);
    assert!(cli_args.redeploy_agents(&env_args));
    assert!(!cli_args.delete_agents(&env_args));
    assert!(!cli_args.allow_incompatible_changes(&env_args));
}

fn agent_subcommand<'a>(args: impl IntoIterator<Item = &'a str>) -> AgentSubcommand {
    let command = GolemCliCommand::try_parse_from(["golem", "agent"].into_iter().chain(args))
        .unwrap_or_else(|error| panic!("{error}"));
    let GolemCliSubcommand::Agent { subcommand } = command.subcommand else {
        panic!("expected an agent command");
    };
    subcommand
}

#[test]
fn agent_create_parses_keyed_idempotency_key_env_and_config() {
    let AgentSubcommand::Create {
        agent_id,
        keyed,
        idempotency_key,
        env,
        config,
    } = agent_subcommand([
        "create",
        r#"CounterAgent("c1")"#,
        "--keyed",
        "-i",
        "create-1",
        "-e",
        "FOO=bar",
        "--env",
        "EQ=a=b",
        "-c",
        "limits.max=10",
        "--config",
        r#"name="x""#,
    ])
    else {
        panic!("expected agent create");
    };
    assert_eq!(agent_id.agent_id.0, r#"CounterAgent("c1")"#);
    assert!(keyed);
    assert_eq!(idempotency_key.unwrap().value, "create-1");
    assert_eq!(
        env,
        vec![
            ("FOO".to_string(), "bar".to_string()),
            ("EQ".to_string(), "a=b".to_string())
        ]
    );
    assert_eq!(
        config
            .iter()
            .map(|entry| (entry.path.join("."), entry.value.0.clone()))
            .collect::<Vec<_>>(),
        vec![
            ("limits.max".to_string(), serde_json::json!(10)),
            ("name".to_string(), serde_json::json!("x")),
        ]
    );

    let AgentSubcommand::Create {
        keyed,
        idempotency_key,
        env,
        config,
        ..
    } = agent_subcommand(["create", r#"CounterAgent("c1")"#])
    else {
        panic!("expected agent create");
    };
    assert!(!keyed);
    assert!(idempotency_key.is_none());
    assert!(env.is_empty());
    assert!(config.is_empty());

    let AgentSubcommand::Create {
        idempotency_key, ..
    } = agent_subcommand(["create", r#"CounterAgent("c1")"#, "--idempotency-key", "k"])
    else {
        panic!("expected agent create");
    };
    assert_eq!(idempotency_key.unwrap().value, "k");

    for invalid in [
        vec!["create"],
        vec!["create", r#"CounterAgent("c1")"#, "-e", "NO_EQUALS"],
        vec!["create", r#"CounterAgent("c1")"#, "-c", "path=not json"],
        vec!["new", r#"CounterAgent("c1")"#],
    ] {
        assert!(
            GolemCliCommand::try_parse_from(["golem", "agent"].into_iter().chain(invalid.clone()))
                .is_err(),
            "{invalid:?} must not parse"
        );
    }
}

#[test]
fn agent_upsert_takes_only_an_address() {
    let AgentSubcommand::Upsert { agent_id } =
        agent_subcommand(["upsert", r#"CounterAgent("c1")"#])
    else {
        panic!("expected agent upsert");
    };
    assert_eq!(agent_id.agent_id.0, r#"CounterAgent("c1")"#);

    for invalid in [
        vec!["upsert"],
        vec!["upsert", r#"CounterAgent("c1")"#, "--keyed"],
        vec!["upsert", r#"CounterAgent("c1")"#, "-e", "FOO=bar"],
        vec!["upsert", r#"CounterAgent("c1")"#, "-c", "a=1"],
        vec!["upsert", r#"CounterAgent("c1")"#, "-i", "k"],
    ] {
        assert!(
            GolemCliCommand::try_parse_from(["golem", "agent"].into_iter().chain(invalid.clone()))
                .is_err(),
            "{invalid:?} must not parse"
        );
    }
}

#[test]
fn agent_invoke_parses_the_expected_fingerprint() {
    let fingerprint = "0f8e2c3a-41d5-4b7e-9c2a-6d1e5f4a3b2c";
    let AgentSubcommand::Invoke {
        agent_id,
        function_name,
        expected_fingerprint,
        ..
    } = agent_subcommand([
        "invoke",
        "CounterAgent[00000007-0000-8000-8000-00000000002a]",
        "increment",
        "--expected-fingerprint",
        fingerprint,
    ])
    else {
        panic!("expected agent invoke");
    };
    assert_eq!(
        agent_id.agent_id.0,
        "CounterAgent[00000007-0000-8000-8000-00000000002a]"
    );
    assert_eq!(function_name, "increment");
    assert_eq!(
        expected_fingerprint,
        Some(uuid::Uuid::parse_str(fingerprint).unwrap())
    );

    let AgentSubcommand::Invoke {
        expected_fingerprint,
        ..
    } = agent_subcommand(["invoke", r#"CounterAgent("c1")"#, "increment"])
    else {
        panic!("expected agent invoke");
    };
    assert_eq!(expected_fingerprint, None);

    assert!(
        GolemCliCommand::try_parse_from([
            "golem",
            "agent",
            "invoke",
            r#"CounterAgent("c1")"#,
            "increment",
            "--expected-fingerprint",
            "not-a-uuid",
        ])
        .is_err()
    );
}

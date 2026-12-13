use crate::app::{
    CLOSED_OUTPUT_EXIT, ClosedStream, TestContext, check_component_metadata, cmd,
    copy_placeholder_wasm, extracted_component_metadata_path_hash, extracted_metadata_json, flag,
    pattern, placeholder_component_wasm, seed_extracted_metadata, seed_extraction_marker,
    seed_full_extracted_metadata,
};
use crate::{Tracing, workspace_path};

use golem_cli::fs;
use golem_cli::model::language::GuestLanguage;
use golem_cli::sdk_overrides::sdk_overrides;
use golem_cli::versions;
use golem_common::model::agent::extraction::ExtractedComponentMetadata;
use golem_common::schema::SchemaType;
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::tool::{
    CommandBody, CommandTree, Doc, Formatter, Globals, Positional, Positionals,
    ResultSpec as ToolResultSpec, Tool,
};
use indoc::{formatdoc, indoc};
use serde_json::Value as JsonValue;
use std::path::Path;
use std::time::Duration;
use strum::IntoEnumIterator;
use test_r::{inherit_test_dep, test, timeout};
use toml_edit::{DocumentMut, value};

inherit_test_dep!(Tracing);

#[test]
#[timeout("2m")]
async fn local_server_lease_renewals_without_otlp_do_not_warn(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let server_log = ctx.cwd_path_join("lease-renewals-server.log");
    ctx.server_log = Some(server_log.clone());
    ctx.add_env_var(
        "GOLEM_LOG_FILTER",
        "info,golem_shard_manager::sharding::shard_management=debug",
    );
    ctx.start_server().await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(75);
    loop {
        let logs = fs::read_to_string(&server_log).unwrap();
        assert!(
            !logs.contains("can not set parent trace_id to span"),
            "{logs}"
        );
        assert!(!logs.contains("LayerNotFound"), "{logs}");
        if logs.matches("Renewing shard lease").count() >= 3 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "did not observe three lease renewals: {logs}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn write_extracted_agent_types(
    path: impl AsRef<Path>,
    json: impl AsRef<str>,
) -> anyhow::Result<()> {
    fs::write_str(path, extracted_metadata_json(json.as_ref()))
}

#[test]
async fn app_help_in_empty_folder(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let outputs = ctx.cli(cmd::NO_ARGS).await;
    assert!(!outputs.success());
    assert!(outputs.stderr_contains(pattern::HELP_USAGE));
    assert!(!outputs.stderr_contains(pattern::HELP_APPLICATION_COMPONENTS));
    assert!(!outputs.stderr_contains(pattern::HELP_APPLICATION_CUSTOM_COMMANDS));
}

#[test]
#[timeout("2m")]
async fn local_server_exports_tokio_runtime_metrics_once(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let server_log = ctx.cwd_path_join("runtime-metrics-server.log");
    ctx.server_log = Some(server_log.clone());
    ctx.add_env_var("GOLEM_LOG_FILTER", "info");
    ctx.start_server().await;

    let metrics_url = format!("http://localhost:{}/metrics", ctx.router_port());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let metrics = reqwest::get(&metrics_url)
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        if metrics.lines().any(|line| {
            line.strip_prefix("tokio_workers_count ")
                .and_then(|value| value.parse::<f64>().ok())
                .is_some_and(|value| value > 0.0)
        }) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "local server metrics did not contain tokio_workers_count"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert!(
        !fs::read_to_string(server_log)
            .unwrap()
            .contains("Failed to install tokio runtime metrics recorder")
    );
}

enum Closed {
    Stdout,
    Stderr,
}

async fn exit_code_with_closed(
    ctx: &TestContext,
    closed: Closed,
    args: &[&str],
) -> (Option<i32>, String) {
    let outputs = match closed {
        Closed::Stdout => ctx.cli_with_broken_stdout(args.iter().copied()).await,
        Closed::Stderr => ctx.cli_with_broken_stderr(args.iter().copied()).await,
    };
    (outputs.exit_code(), outputs.stderr_text())
}

async fn assert_the_server_keeps_running_without_a_reader(closed: ClosedStream) {
    let mut ctx = TestContext::new();
    ctx.server_closed_stream = Some(closed);
    ctx.start_server().await;

    tokio::time::sleep(Duration::from_secs(5)).await;
    let server = ctx.server_process.as_mut().unwrap();
    assert!(
        server.try_wait().unwrap().is_none(),
        "the server ended after the reader of one of its outputs had gone"
    );
}

/// Runs a shell pipeline in a pseudo-terminal that is in canonical mode with echo, and asserts
/// that its first command ends with the exit code of SIGPIPE and that `stty -a` shows a terminal
/// in canonical mode with echo afterwards. When `wait_for` is given, the file is created once
/// the text has appeared on the terminal.
#[cfg(unix)]
async fn assert_terminal_is_usable_after_closed_stdout(
    ctx: &TestContext,
    pipeline: String,
    wait_for: Option<(&'static str, std::path::PathBuf)>,
) {
    let working_dir = ctx.working_dir.clone();
    let (exit, output) = tokio::task::spawn_blocking(move || {
        let script =
            format!("stty icanon echo; {pipeline}; echo \"EXIT=${{PIPESTATUS[0]}}\"; stty -a");
        let mut command = std::process::Command::new("bash");
        command
            .current_dir(working_dir)
            .env("TERM", "xterm-256color")
            .args(["-c", &script]);
        use expectrl::Expect;
        let mut session = expectrl::Session::spawn(command).expect("failed to spawn bash");
        session.set_expect_timeout(Some(Duration::from_secs(60)));
        if let Some((text, file)) = wait_for {
            session
                .expect(text)
                .unwrap_or_else(|error| panic!("'{text}' did not appear: {error}"));
            std::fs::write(file, "").unwrap();
        }
        let exit = session
            .expect(expectrl::Regex("EXIT=[0-9]+"))
            .expect("the CLI did not end")
            .as_bytes()
            .to_vec();
        let rest = session.expect(expectrl::Eof).expect("no end of output");
        (
            String::from_utf8_lossy(&exit).to_string(),
            String::from_utf8_lossy(rest.as_bytes()).to_string(),
        )
    })
    .await
    .unwrap();

    println!("{exit}\n{output}");
    assert!(exit.ends_with("EXIT=141"), "{exit}");
    let flags: Vec<&str> = output.split_whitespace().collect();
    assert!(
        flags.contains(&"icanon"),
        "the terminal is not in canonical mode after the CLI ended"
    );
    assert!(
        flags.contains(&"echo"),
        "the terminal does not echo after the CLI ended"
    );
}

/// The CLI waits at an interactive prompt, with the terminal in raw mode, when the reader of its
/// stdout leaves.
#[cfg(unix)]
#[test]
#[timeout("2m")]
async fn the_terminal_settings_come_back_when_the_reader_of_stdout_leaves_during_a_prompt(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let golem_cli = ctx.golem_cli_path.display();
    let config_dir = ctx.config_dir.path().display();
    let leave = ctx.cwd_path_join("reader-leaves");

    // The reader of stdout stays until the prompt has appeared.
    let pipeline = format!(
        "'{golem_cli}' --config-dir '{config_dir}' profile new \
         | {{ while [ ! -e '{leave}' ]; do sleep 0.2; done; }}",
        leave = leave.display()
    );
    assert_terminal_is_usable_after_closed_stdout(
        &ctx,
        pipeline,
        Some(("create a new profile interactively", leave)),
    )
    .await;
}

/// The reader of stdout takes the terminal before the CLI starts, as a pager does: it sets raw
/// mode, and it puts the terminal back before it leaves. The CLI opens no prompt, so the terminal
/// must stay as the reader left it.
#[cfg(unix)]
#[test]
#[timeout("2m")]
async fn the_terminal_settings_stay_as_the_reader_of_stdout_left_them(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let golem_cli = ctx.golem_cli_path.display();
    let config_dir = ctx.config_dir.path().display();
    let raw_mode_set = ctx.cwd_path_join("raw-mode-set");

    // The CLI starts once the terminal is in raw mode. The reader takes the first byte of the
    // output, so the CLI runs when the reader puts the terminal back and leaves. The rest of the
    // output does not fit into the pipe, so the CLI ends at a failed write.
    let pipeline = format!(
        "{{ while [ ! -e '{raw_mode_set}' ]; do sleep 0.1; done; \
            '{golem_cli}' --config-dir '{config_dir}' completion bash; }} \
         | {{ stty raw -echo < /dev/tty; touch '{raw_mode_set}'; head -c 1 > /dev/null; \
              stty sane < /dev/tty; }}",
        raw_mode_set = raw_mode_set.display()
    );
    assert_terminal_is_usable_after_closed_stdout(&ctx, pipeline, None).await;
}

#[test]
#[timeout("2m")]
async fn the_server_keeps_running_when_the_reader_of_its_stdout_has_gone(_tracing: &Tracing) {
    assert_the_server_keeps_running_without_a_reader(ClosedStream::Stdout).await;
}

#[test]
#[timeout("2m")]
async fn the_server_keeps_running_when_the_reader_of_its_stderr_has_gone(_tracing: &Tracing) {
    assert_the_server_keeps_running_without_a_reader(ClosedStream::Stderr).await;
}

#[test]
async fn a_verbose_command_ends_with_the_exit_code_of_sigpipe_when_the_reader_of_stderr_has_gone(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    // The command writes only to stdout, but its diagnostics go to stderr.
    let (code, stderr) =
        exit_code_with_closed(&ctx, Closed::Stderr, &["-vvv", cmd::COMPLETION, "bash"]).await;
    assert_eq!(code, Some(CLOSED_OUTPUT_EXIT), "{stderr}");
}

#[test]
async fn a_command_whose_stdout_has_no_reader_ends_with_the_exit_code_of_sigpipe(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();

    // The reader is gone before the command starts: the watch or the first write to stdout ends it.
    // `build` prints its failure line, and `new` its missing input, to stdout in text format.
    for args in [
        &[cmd::BUILD][..],
        &[flag::YES, cmd::NEW][..],
        &["--help"][..],
        &[cmd::COMPLETION, "bash"][..],
    ] {
        let (code, stderr) = exit_code_with_closed(&ctx, Closed::Stdout, args).await;
        assert_eq!(
            code,
            Some(CLOSED_OUTPUT_EXIT),
            "{args:?} with a closed stdout: {stderr}"
        );
        assert!(!stderr.contains("panicked"));
        assert!(!stderr.contains("Broken pipe"));
    }
}

#[test]
async fn a_command_that_writes_to_a_closed_stderr_ends_with_the_exit_code_of_sigpipe(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();

    // `build` prints the hint about the missing manifest to stderr.
    for args in [
        &["--no-such-flag", cmd::NEW][..],
        &[flag::YES, cmd::NEW][..],
        &[cmd::BUILD][..],
    ] {
        let (code, _) = exit_code_with_closed(&ctx, Closed::Stderr, args).await;
        assert_eq!(
            code,
            Some(CLOSED_OUTPUT_EXIT),
            "{args:?} with a closed stderr"
        );
    }
}

#[test]
async fn a_command_that_does_not_write_to_the_closed_stream_keeps_its_own_exit_code(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();

    // A usage error of clap goes to stderr only, and a command line that does not parse starts no
    // watch of stdout.
    let (code, _) =
        exit_code_with_closed(&ctx, Closed::Stdout, &["--no-such-flag", cmd::NEW]).await;
    assert_eq!(code, Some(2), "a usage error with a closed stdout");

    // The completion script goes to stdout only.
    let (code, _) = exit_code_with_closed(&ctx, Closed::Stderr, &[cmd::COMPLETION, "bash"]).await;
    assert_eq!(code, Some(0), "completion with a closed stderr");
}

/// Missing `app new` input in non-interactive mode is a usage error: like clap, the error and the
/// command help go to stderr with exit code 2.
#[test]
async fn app_new_without_input_in_non_interactive_mode_shows_help_on_stderr(_tracing: &Tracing) {
    let ctx = TestContext::new();

    let outputs = ctx.cli([flag::YES, cmd::NEW]).await;
    assert_eq!(outputs.exit_code(), Some(2));
    assert!(outputs.stderr_contains("APPLICATION_PATH must be specified"));
    assert!(outputs.stderr_contains(pattern::HELP_USAGE));
    assert!(outputs.stderr_contains("Available languages"));
    assert!(!outputs.stdout_contains("APPLICATION_PATH must be specified"));
    assert!(!outputs.stdout_contains(pattern::HELP_USAGE));
    assert!(!outputs.stdout_contains("Available languages"));

    let outputs = ctx.cli([flag::YES, cmd::NEW, "test-app-no-template"]).await;
    assert_eq!(outputs.exit_code(), Some(2));
    assert!(outputs.stderr_contains("at least one template must be specified"));
    assert!(outputs.stderr_contains(pattern::HELP_USAGE));
    assert!(!outputs.stdout_contains(pattern::HELP_USAGE));

    // With structured output formats stdout stays clean
    let outputs = ctx.cli([flag::YES, flag::FORMAT, "json", cmd::NEW]).await;
    assert_eq!(outputs.exit_code(), Some(2));
    assert!(outputs.stderr_contains(pattern::HELP_USAGE));
    assert_eq!(outputs.stdout().count(), 0);
}

/// `profile new` without a name starts an interactive wizard; in non-interactive mode that is a
/// usage error reported like clap does, with or without `--yes`. The same goes for
/// `--auth static` without a token.
#[test]
async fn profile_new_without_input_in_non_interactive_mode_shows_help_on_stderr(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();

    for args in [
        vec![cmd::PROFILE, cmd::NEW],
        vec![flag::YES, cmd::PROFILE, cmd::NEW],
    ] {
        let outputs = ctx.cli(args).await;
        assert_eq!(outputs.exit_code(), Some(2));
        assert!(outputs.stderr_contains("NAME must be specified"));
        assert!(outputs.stderr_contains(pattern::HELP_USAGE));
        assert!(!outputs.stdout_contains(pattern::HELP_USAGE));
    }

    let outputs = ctx
        .cli([cmd::PROFILE, cmd::NEW, "my-profile", "--auth", "static"])
        .await;
    assert_eq!(outputs.exit_code(), Some(2));
    assert!(outputs.stderr_contains("--auth static requires --static-token"));
    assert!(outputs.stderr_contains(pattern::HELP_USAGE));

    // Creating and then re-creating the same profile is refused
    let outputs = ctx
        .cli([
            cmd::PROFILE,
            cmd::NEW,
            "my-profile",
            "--auth",
            "static",
            "--static-token",
            "token",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let outputs = ctx
        .cli([
            cmd::PROFILE,
            cmd::NEW,
            "my-profile",
            "--auth",
            "static",
            "--static-token",
            "token",
        ])
        .await;
    assert!(!outputs.success());
    assert!(outputs.stdout_contains("already exists"));
}

#[test]
async fn app_help_does_not_apply_manifest_upgrade(_tracing: &Tracing) {
    let app_name = "test-app-help-no-upgrade";

    let mut ctx = TestContext::new();
    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    let manifest_path = ctx.cwd_path_join("golem.yaml");
    let old_manifest = indoc! {"
        manifestVersion: 1.5.0

        app: test-app-help-no-upgrade

        environments:
          local:
            server: local

        components:
          test-app-help-no-upgrade:ts-main:
            templates: ts
    "};
    fs::write_str(&manifest_path, old_manifest).unwrap();

    // Help runs (without --yes, in a non-interactive shell) must not plan or
    // apply manifest upgrades, while still showing application help
    let outputs = ctx.cli(cmd::NO_ARGS).await;
    assert!(!outputs.success());
    assert!(outputs.stderr_contains(pattern::HELP_USAGE));
    assert!(outputs.stderr_contains(pattern::HELP_APPLICATION_COMPONENTS));
    assert!(!outputs.stderr_contains("Planned automatic application manifest upgrade"));
    assert!(!outputs.stderr_contains("This action requires confirmation"));
    assert!(!outputs.stdout_contains("Planned automatic application manifest upgrade"));

    assert_eq!(fs::read_to_string(&manifest_path).unwrap(), old_manifest);
}

#[test]
async fn app_new_with_many_components_and_then_help_in_app_folder(_tracing: &Tracing) {
    let app_name = "test-app-name";

    let mut ctx = TestContext::new();
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            app_name,
            flag::TEMPLATE,
            "ts",
            flag::TEMPLATE,
            "rust",
        ])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "ts",
            flag::COMPONENT_NAME,
            "app:typescript",
        ])
        .await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:rust",
        ])
        .await;
    assert!(outputs.success_or_dump());

    let outputs = ctx.cli(cmd::NO_ARGS).await;
    assert!(!outputs.success());
    assert!(outputs.stderr_contains(pattern::HELP_USAGE));
    assert!(outputs.stderr_contains(pattern::HELP_APPLICATION_COMPONENTS));
    assert!(outputs.stderr_contains("app:rust"));
    assert!(outputs.stderr_contains("app:typescript"));
    assert!(outputs.stderr_contains(pattern::HELP_APPLICATION_CUSTOM_COMMANDS));
    assert!(outputs.stderr_contains("npm-install"));
}

#[test]
async fn app_new_with_failing_template_plan_leaves_single_component_app_unchanged(
    _tracing: &Tracing,
) {
    let app_name = "test-app-failing-plan";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    // An edited skill file cannot be merged with the template's, so the template plan for a
    // second component fails after the layout upgrade is planned.
    let skill = ctx.cwd_path_join(".agents/skills/golem-new-project/SKILL.md");
    let edited = format!("{}\nedited\n", fs::read_to_string(&skill).unwrap());
    fs::write_str(&skill, edited).unwrap();

    let before = snapshot_dir(ctx.cwd_path());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "ts",
            flag::COMPONENT_NAME,
            &format!("{app_name}:ts-second"),
        ])
        .await;
    assert!(!outputs.success());
    assert!(outputs.stdout_contains("Already existing non-mergeable files"));

    assert_eq!(snapshot_dir(ctx.cwd_path()), before);
}

#[test]
async fn app_new_with_overlapping_layout_upgrades_leaves_app_unchanged(_tracing: &Tracing) {
    let app_name = "test-app-two-flat";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    // Two components in the flat layout: promoting both would move the same root files.
    let manifest_path = ctx.cwd_path_join("golem.yaml");
    let mut manifest: JsonValue =
        serde_yaml::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest["components"][format!("{app_name}:ts-other")] =
        serde_json::json!({ "dir": "", "templates": "ts" });
    fs::write_str(&manifest_path, serde_yaml::to_string(&manifest).unwrap()).unwrap();

    let before = snapshot_dir(ctx.cwd_path());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "ts",
            flag::COMPONENT_NAME,
            &format!("{app_name}:ts-third"),
        ])
        .await;
    assert!(!outputs.success());
    assert!(outputs.stdout_contains("Overlapping move paths in plan"));

    assert_eq!(snapshot_dir(ctx.cwd_path()), before);
}

#[test]
async fn app_new_with_missing_layout_upgrade_source_leaves_app_unchanged(_tracing: &Tracing) {
    let app_name = "test-app-missing-source";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    // The layout upgrade moves `src` first and `tsconfig.json` after it, so a missing
    // `tsconfig.json` must fail the validation before `src` moves.
    std::fs::remove_file(ctx.cwd_path_join("tsconfig.json")).unwrap();

    let before = snapshot_dir(ctx.cwd_path());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "ts",
            flag::COMPONENT_NAME,
            &format!("{app_name}:ts-second"),
        ])
        .await;
    assert!(!outputs.success());
    assert!(outputs.stdout_contains("Source path does not exist"));

    assert_eq!(snapshot_dir(ctx.cwd_path()), before);
}

#[test]
async fn app_new_adds_template_to_component_without_dir_in_manifest(_tracing: &Tracing) {
    let app_name = "test-app-no-dir";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    let manifest_path = ctx.cwd_path_join("golem.yaml");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    assert!(manifest.contains("    dir: \"\"\n"));
    fs::write_str(&manifest_path, manifest.replace("    dir: \"\"\n", "")).unwrap();

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "ts/json"])
        .await;
    assert!(outputs.success_or_dump());

    assert!(ctx.cwd_path_join("src/task-agent.ts").is_file());
    assert!(!ctx.cwd_path_join(",").exists());
}

#[test]
async fn app_new_adds_template_to_component_of_included_manifest(_tracing: &Tracing) {
    let app_name = "test-app-included";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    // Move the component into `sub/`, declared by an included manifest without a `dir`.
    std::fs::create_dir_all(ctx.cwd_path_join("sub")).unwrap();
    std::fs::rename(ctx.cwd_path_join("src"), ctx.cwd_path_join("sub/src")).unwrap();
    std::fs::rename(
        ctx.cwd_path_join("tsconfig.json"),
        ctx.cwd_path_join("sub/tsconfig.json"),
    )
    .unwrap();
    let component_entry = format!("  {app_name}:ts-main:\n    templates: ts\n");
    fs::write_str(
        ctx.cwd_path_join("sub/golem.yaml"),
        format!("manifestVersion: 1.6.0\ncomponents:\n{component_entry}"),
    )
    .unwrap();
    let manifest_path = ctx.cwd_path_join("golem.yaml");
    let root_component_entry =
        format!("components:\n  {app_name}:ts-main:\n    dir: \"\"\n    templates: ts\n");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    assert!(manifest.contains(&root_component_entry));
    fs::write_str(
        &manifest_path,
        manifest.replace(&root_component_entry, "includes:\n  - sub/golem.yaml\n"),
    )
    .unwrap();

    for _ in 0..2 {
        let outputs = ctx
            .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "ts/json"])
            .await;
        assert!(outputs.success_or_dump());
    }

    assert!(ctx.cwd_path_join("sub/src/task-agent.ts").is_file());
    assert!(!ctx.cwd_path_join("src").exists());
    assert!(
        !fs::read_to_string(&manifest_path)
            .unwrap()
            .contains(&format!("{app_name}:ts-main"))
    );
    assert!(
        fs::read_to_string(ctx.cwd_path_join("sub/golem.yaml"))
            .unwrap()
            .contains(&format!("{app_name}:ts-main"))
    );
}

#[test]
async fn app_new_adds_template_to_scala_component_of_included_manifest(_tracing: &Tracing) {
    let app_name = "test-app-scala-included";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "scala"])
        .await;
    assert!(outputs.success_or_dump());

    // Move the component into `sub/`, declared by an included manifest without a `dir`. The
    // component sbt file stays at the application root, points to `sub` and has a custom
    // dependency.
    let component_sbt_name = "test_app_scala_included_scala_main.sbt";
    let component_sbt = ctx.cwd_path_join(component_sbt_name);
    let custom_dependency =
        "libraryDependencies += \"org.example\" % \"custom-library\" % \"1.0\",";
    let sbt = fs::read_to_string(&component_sbt).unwrap();
    assert!(sbt.contains(".in(file(\"\"))"), "{sbt}");
    fs::write_str(
        &component_sbt,
        sbt.replace(".in(file(\"\"))", ".in(file(\"sub\"))")
            .replace(
                "    name := ",
                &format!("    {custom_dependency}\n    name := "),
            ),
    )
    .unwrap();
    std::fs::create_dir_all(ctx.cwd_path_join("sub")).unwrap();
    std::fs::rename(ctx.cwd_path_join("src"), ctx.cwd_path_join("sub/src")).unwrap();
    let component_entry = format!("  {app_name}:scala-main:\n    templates: scala\n");
    fs::write_str(
        ctx.cwd_path_join("sub/golem.yaml"),
        format!("manifestVersion: 1.6.0\ncomponents:\n{component_entry}"),
    )
    .unwrap();
    let manifest_path = ctx.cwd_path_join("golem.yaml");
    let root_component_entry =
        format!("components:\n  {app_name}:scala-main:\n    dir: \"\"\n    templates: scala\n");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    assert!(manifest.contains(&root_component_entry));
    fs::write_str(
        &manifest_path,
        manifest.replace(&root_component_entry, "includes:\n  - sub/golem.yaml\n"),
    )
    .unwrap();

    for _ in 0..2 {
        let outputs = ctx
            .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "scala/json"])
            .await;
        assert!(outputs.success_or_dump());
    }

    assert!(!ctx.cwd_path_join("sub").join(component_sbt_name).exists());
    let sbt = fs::read_to_string(&component_sbt).unwrap();
    assert!(sbt.contains(custom_dependency), "{sbt}");
    assert!(sbt.contains(".in(file(\"sub\"))"), "{sbt}");
    assert!(ctx.cwd_path_join("sub/src/main/scala").is_dir());
    assert!(!ctx.cwd_path_join("src").exists());
    assert!(
        !fs::read_to_string(&manifest_path)
            .unwrap()
            .contains(&format!("{app_name}:scala-main"))
    );
    assert!(
        fs::read_to_string(ctx.cwd_path_join("sub/golem.yaml"))
            .unwrap()
            .contains(&format!("{app_name}:scala-main"))
    );
}

#[test]
async fn app_new_keeps_customized_scala_build_files_when_upgrading_layout(_tracing: &Tracing) {
    let app_name = "test-app-scala-merge";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "scala"])
        .await;
    assert!(outputs.success_or_dump());

    let component_sbt = std::fs::read_dir(ctx.cwd_path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension().is_some_and(|ext| ext == "sbt")
                && path.file_name().is_some_and(|name| name != "build.sbt")
        })
        .expect("component sbt file");

    let append = |path: &Path, line: &str| {
        let contents = format!("{}{line}\n", fs::read_to_string(path).unwrap());
        fs::write_str(path, contents).unwrap();
    };
    append(&component_sbt, "// customized component");
    let build_sbt = ctx.cwd_path_join("build.sbt");
    let multiline_scala_version = fs::read_to_string(&build_sbt).unwrap().replace(
        "ThisBuild / scalaVersion := ",
        "ThisBuild / scalaVersion :=\n  ",
    );
    fs::write_str(&build_sbt, multiline_scala_version).unwrap();
    append(&build_sbt, "ThisBuild / organization := \"customized\"");
    append(
        &ctx.cwd_path_join("project/plugins.sbt"),
        "addSbtPlugin(\"org.scalameta\" % \"sbt-scalafmt\" % \"2.5.2\")",
    );

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "scala",
            flag::COMPONENT_NAME,
            &format!("{app_name}:scala-second"),
        ])
        .await;
    assert!(outputs.success_or_dump());

    let component_sbt = fs::read_to_string(&component_sbt).unwrap();
    assert!(component_sbt.contains("// customized component"));
    assert!(component_sbt.contains(".in(file(\"scala-main\"))"));
    let build_sbt = fs::read_to_string(&build_sbt).unwrap();
    assert!(build_sbt.contains("ThisBuild / organization := \"customized\""));
    assert_eq!(build_sbt.matches("scalaVersion").count(), 1, "{build_sbt}");
    assert!(
        build_sbt.starts_with("ThisBuild / scalaVersion := \""),
        "{build_sbt}"
    );
    assert_eq!(build_sbt.lines().count(), 2, "{build_sbt}");
    assert!(
        fs::read_to_string(ctx.cwd_path_join("project/plugins.sbt"))
            .unwrap()
            .contains("sbt-scalafmt")
    );
    assert!(ctx.cwd_path_join("scala-main/src").is_dir());
    assert!(!ctx.cwd_path_join("src").exists());
}

#[test]
async fn app_new_with_unrecognized_scala_setting_leaves_app_unchanged(_tracing: &Tracing) {
    let app_name = "test-app-scala-unrecognized";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "scala"])
        .await;
    assert!(outputs.success_or_dump());

    // The merge cannot replace a template-owned setting in a form that it does not recognize.
    fs::write_str(
        ctx.cwd_path_join("build.sbt"),
        "inThisBuild(Seq(scalaVersion := \"3.3.0\"))\n",
    )
    .unwrap();

    let before = snapshot_dir(ctx.cwd_path());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "scala",
            flag::COMPONENT_NAME,
            &format!("{app_name}:scala-second"),
        ])
        .await;
    assert!(!outputs.success());
    assert!(outputs.stdout_contains("cannot merge `scalaVersion`"));

    assert_eq!(snapshot_dir(ctx.cwd_path()), before);
}

fn snapshot_dir(root: &Path) -> std::collections::BTreeMap<String, Option<Vec<u8>>> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|entry| entry.file_name() != "golem-temp")
        .map(|entry| {
            let entry = entry.unwrap();
            let rel_path = entry
                .path()
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .to_string();
            let contents = entry
                .file_type()
                .is_file()
                .then(|| std::fs::read(entry.path()).unwrap());
            (rel_path, contents)
        })
        .collect()
}

#[test]
async fn custom_rust_component_build_waits_for_guest_bridge_sdks(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let producer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:producer", &producer_final_wasm);
    let producer_extracted_component_metadata = format!(
        "golem-temp/extracted-component-metadata/app:producer-{producer_final_wasm_hash}.json"
    );
    fs::write_str(
        ctx.cwd_path_join(&producer_extracted_component_metadata),
        extracted_metadata_json(
            &fs::read_to_string(
                crate::crate_path().join(
                    "test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json",
                ),
            )
            .unwrap(),
        ),
    )
    .unwrap();
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: custom-rust-guest-bridge-order

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn moonbit_component_build_waits_for_independently_buildable_agent_provider(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer/producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");
    let guest_bridge_manifest =
        ctx.cwd_path_join("golem-temp/bridge-sdk/moonbit/internal/bar-agent-guest-client/moon.mod");
    let guest_bridge_dir = guest_bridge_manifest.parent().unwrap();

    let producer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:producer", &producer_final_wasm);
    let producer_extracted_component_metadata =
        format!("app:producer-{producer_final_wasm_hash}.json");
    fs::write_str(
        ctx.cwd_path_join("producer-agent-types.json"),
        extracted_metadata_json(
            &fs::read_to_string(
                crate::crate_path().join(
                    "test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json",
                ),
            )
            .unwrap(),
        ),
    )
    .unwrap();
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::create_dir_all(ctx.cwd_path_join("golem-temp/extracted-component-metadata")).unwrap();
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("producer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("moon.mod"),
        "name = \"moonbit-guest-bridge-order\"\nversion = \"0.0.1\"\npreferred_target = \"wasm\"\nimport {\n  \"bar-agent-guest-client@0.0.1\",\n}\n",
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("moon.work"),
        format!(
            "members = {}\n",
            serde_json::to_string(&[".", guest_bridge_dir.to_str().unwrap()]).unwrap()
        ),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("producer/moon.mod"),
        indoc! {r#"
            name = "moonbit-guest-bridge-provider"
            version = "0.0.1"
            preferred_target = "wasm"
        "#},
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("producer/moon.pkg"),
        "pkgtype(kind: \"executable\")\n",
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("producer/main.mbt"), "fn main {}\n").unwrap();
    fs::write_str(
        ctx.cwd_path_join("producer/moon.work"),
        "members = [\".\"]\n",
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/moon.pkg"),
        "pkgtype(kind: \"executable\")\n",
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/main.mbt"), "fn main {}\n").unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: moonbit-agent-guest-bridge-order

            environments:
              local:
                server: local

            components:
              app:producer:
                templates: moonbit
                dir: producer
                buildMergeMode: replace
                componentWasm: producer.wasm
                outputWasm: producer-final.wasm
                build:
                  - command: moon build --target wasm
                  - command: cp -p {producer_wasm} producer.wasm
                  - command: cp -p {producer_wasm} producer-final.wasm
                  - command: cp ../producer-agent-types.json ../golem-temp/extracted-component-metadata/{producer_extracted_component_metadata}

              app:consumer:
                templates: moonbit
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: moon build --target wasm
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    assert!(!guest_bridge_manifest.exists());

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(guest_bridge_manifest.exists());
}

#[test]
#[timeout("2m")]
async fn moonbit_artifact_follows_effective_workspace(_tracing: &Tracing) {
    for (workspace, disabled, package) in [
        (true, false, "nested/component"),
        (true, true, "nested/component"),
        (false, false, "nested/component"),
        (true, false, "."),
    ] {
        let mut ctx = TestContext::new();
        ctx.add_env_var("MOON_WORK", if disabled { "off" } else { "" });
        fs::write_str(
            ctx.cwd_path_join("moon.mod"),
            "name = \"sample/actual-module\" // project name\nversion = \"0.0.1\"\n",
        )
        .unwrap();
        if workspace {
            fs::write_str(
                ctx.cwd_path_join("moon.work"),
                "members = [\".\", \"dep\"]\n",
            )
            .unwrap();
            fs::create_dir_all(ctx.cwd_path_join("dep")).unwrap();
            fs::write_str(
                ctx.cwd_path_join("dep/moon.mod"),
                "name = \"sample/dependency\"\nversion = \"0.0.1\"\n",
            )
            .unwrap();
        }
        let package_dir = ctx.cwd_path_join(package);
        fs::create_dir_all(&package_dir).unwrap();
        fs::write_str(
            package_dir.join("moon.pkg"),
            "pkgtype(kind: \"foreign_library\")\n",
        )
        .unwrap();
        fs::write_str(
            package_dir.join("value.mbt"),
            "pub fn answer() -> Int { 137 }\n",
        )
        .unwrap();
        fs::write_str(ctx.cwd_path_join("golem.yaml"), formatdoc! {r#"
            manifestVersion: {version}
            app: artifact-staging
            environments:
              local:
                server: local
            components:
              different:component:
                dir: "{package}"
                componentWasm: unused.wasm
                customCommands:
                  debug-artifact:
                    - command: moon build --output-json --target wasm --target-dir "{root}/_build" "{component}"
                      dir: "{root}"
                      moonbitArtifact: "{root}/staged/debug.wasm"
                  release-artifact:
                    - command: moon build --output-json --target wasm --release --target-dir "{root}/_build" "{component}"
                      dir: "{root}"
                      moonbitArtifact: "{root}/staged/release.wasm"
        "#, version = versions::sdk::MANIFEST, root = fs::path_to_unix_str(&ctx.cwd_path_join("")).unwrap(), component = fs::path_to_unix_str(&package_dir).unwrap()}).unwrap();
        for profile in ["debug", "release"] {
            let command = format!("{profile}-artifact");
            let output = ctx.cli(["exec", &command]).await;
            assert!(output.success_or_dump());
            let prefix = if workspace && !disabled {
                "sample/actual-module/"
            } else {
                ""
            };
            let suffix = if package == "." {
                "actual-module.wasm"
            } else {
                "nested/component/component.wasm"
            };
            let source = ctx.cwd_path_join(format!("_build/wasm/{profile}/build/{prefix}{suffix}"));
            let staged = ctx.cwd_path_join(format!("staged/{profile}.wasm"));
            let expected = std::fs::read(source).unwrap();
            assert!(expected.starts_with(b"\0asm"));
            assert_eq!(std::fs::read(&staged).unwrap(), expected);
            let modified = std::fs::metadata(&staged).unwrap().modified().unwrap();
            let output = ctx.cli(["exec", &command]).await;
            assert!(output.success_or_dump());
            assert_eq!(
                std::fs::metadata(&staged).unwrap().modified().unwrap(),
                modified
            );
            std::fs::remove_file(&staged).unwrap();
            let output = ctx.cli(["exec", &command]).await;
            assert!(output.success_or_dump());
            assert_eq!(std::fs::read(&staged).unwrap(), expected);
        }
    }
}

#[cfg(unix)]
#[test]
async fn moonbit_artifact_rejects_invalid_builds(_tracing: &Tracing) {
    for scenario in ["missing", "multiple", "malformed", "failed", "success"] {
        let ctx = TestContext::new();
        fs::write_str(ctx.cwd_path_join("reported.wasm"), "new artifact").unwrap();
        fs::write_str(ctx.cwd_path_join("staged.wasm"), "stale artifact").unwrap();
        let artifact = serde_json::json!({"$message_type": "artifact", "path": ctx.cwd_path_join("reported.wasm")}).to_string();
        let messages = match scenario {
            "missing" => String::new(),
            "multiple" => format!("{artifact}\n{artifact}\n"),
            "malformed" => "not json\n".to_string(),
            _ => format!("{artifact}\n"),
        };
        fs::write_str(ctx.cwd_path_join("messages.jsonl"), messages).unwrap();
        fs::write_str(
            ctx.cwd_path_join("build.sh"),
            format!(
                "cat messages.jsonl\nexit {}\n",
                if scenario == "failed" { 7 } else { 0 }
            ),
        )
        .unwrap();
        fs::write_str(
            ctx.cwd_path_join("golem.yaml"),
            formatdoc! {r#"
            manifestVersion: {version}
            app: artifact-validation
            environments:
              local:
                server: local
            customCommands:
              verify:
                - command: sh build.sh
                  moonbitArtifact: staged.wasm
                - command: touch consumed
        "#, version = versions::sdk::MANIFEST},
        )
        .unwrap();
        let output = ctx.cli(["exec", "verify"]).await;
        assert_eq!(
            output.success(),
            scenario == "success",
            "scenario: {scenario}"
        );
        assert_eq!(
            ctx.cwd_path_join("consumed").exists(),
            scenario == "success"
        );
        assert_eq!(
            std::fs::read_to_string(ctx.cwd_path_join("staged.wasm")).unwrap(),
            if scenario == "success" {
                "new artifact"
            } else {
                "stale artifact"
            }
        );
    }
}

#[cfg(unix)]
#[test]
async fn moon_dependency_preparation_is_cached_per_module_root(_tracing: &Tracing) {
    use std::os::unix::fs::PermissionsExt;

    let mut ctx = TestContext::new();
    let fake_bin = ctx.cwd_path_join("fake-bin");
    let fake_moon = fake_bin.join("moon");
    fs::create_dir_all(&fake_bin).unwrap();
    fs::write_str(
        &fake_moon,
        indoc! {r#"
            #!/bin/sh
            set -eu
            case "${1:-}" in
              update)
                test ! -f registry-index
                : > registry-index
                ;;
              tree)
                test -f registry-index
                test ! -f preparation-forbidden
                mkdir -p .mooncakes
                : > .mooncakes/prepared
                ;;
              build)
                test -f .mooncakes/prepared
                : > "build-ran${2:-}"
                ;;
              *)
                exit 2
                ;;
            esac
        "#},
    )
    .unwrap();
    std::fs::set_permissions(&fake_moon, std::fs::Permissions::from_mode(0o755)).unwrap();
    ctx.add_env_var(
        "PATH",
        format!(
            "{}:{}",
            fake_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        ),
    );

    let moon_mod = indoc! {r#"
        name = "identical-module"
        version = "0.0.1"
        preferred_target = "wasm"
    "#};
    for module in ["a", "b"] {
        fs::create_dir_all(ctx.cwd_path_join(module)).unwrap();
        fs::write_str(ctx.cwd_path_join(format!("{module}/moon.mod")), moon_mod).unwrap();
    }
    fs::create_dir_all(ctx.cwd_path_join("b/.mooncakes")).unwrap();
    fs::write_str(ctx.cwd_path_join("b/registry-index"), "cached index").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: moon-dependency-preparation-cache

            environments:
              local:
                server: local

            components:
              app:a:
                dir: a
                componentWasm: component.wasm
                customCommands:
                  verify-module-preparation:
                    - command: moon build
                  verify-cached-preparation:
                    - command: moon build --release

              app:b:
                dir: b
                componentWasm: component.wasm
                customCommands:
                  verify-module-preparation:
                    - command: moon build
                  verify-cached-preparation:
                    - command: moon build --release
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli(["exec", "verify-module-preparation"]).await;
    assert!(outputs.success_or_dump());
    assert!(ctx.cwd_path_join("a/.mooncakes/prepared").exists());
    assert!(ctx.cwd_path_join("b/.mooncakes/prepared").exists());

    for module in ["a", "b"] {
        fs::write_str(
            ctx.cwd_path_join(format!("{module}/preparation-forbidden")),
            "",
        )
        .unwrap();
    }
    let outputs = ctx.cli(["exec", "verify-cached-preparation"]).await;
    assert!(outputs.success_or_dump());
    for module in ["a", "b"] {
        assert!(
            ctx.cwd_path_join(format!("{module}/build-ran--release"))
                .exists()
        );
    }
}

#[cfg(unix)]
#[test]
async fn moon_dependency_preparation_uses_physical_ancestor_for_parent_dir(_tracing: &Tracing) {
    use std::os::unix::fs::PermissionsExt;

    let mut ctx = TestContext::new();
    let fake_bin = ctx.cwd_path_join("fake-bin");
    let fake_moon = fake_bin.join("moon");
    fs::create_dir_all(&fake_bin).unwrap();
    fs::write_str(
        &fake_moon,
        indoc! {r#"
            #!/bin/sh
            set -eu
            case "${1:-}" in
              update)
                : > registry-index
                ;;
              tree)
                test -f registry-index
                mkdir -p .mooncakes
                : > .mooncakes/prepared
                ;;
              build)
                test -f ../.mooncakes/prepared
                ;;
              *)
                exit 2
                ;;
            esac
        "#},
    )
    .unwrap();
    std::fs::set_permissions(&fake_moon, std::fs::Permissions::from_mode(0o755)).unwrap();
    ctx.add_env_var(
        "PATH",
        format!(
            "{}:{}",
            fake_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        ),
    );

    let moon_mod = indoc! {r#"
        name = "module"
        version = "0.0.1"
        preferred_target = "wasm"
    "#};
    fs::write_str(ctx.cwd_path_join("moon.mod"), moon_mod).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("component/nested")).unwrap();
    fs::write_str(ctx.cwd_path_join("component/nested/moon.mod"), moon_mod).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: moon-dependency-preparation-parent-dir

            environments:
              local:
                server: local

            components:
              app:component:
                dir: component
                componentWasm: component.wasm
                customCommands:
                  verify-module-preparation:
                    - command: moon build
                      dir: nested/..
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli(["exec", "verify-module-preparation"]).await;
    assert!(outputs.success_or_dump());
    assert!(ctx.cwd_path_join(".mooncakes/prepared").exists());
    assert!(
        !ctx.cwd_path_join("component/nested/.mooncakes/prepared")
            .exists()
    );
}

#[test]
async fn custom_scala_component_build_waits_for_agent_and_tool_guest_bridge_sdks(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let agent_types: JsonValue = serde_json::from_str(
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let metadata = ExtractedComponentMetadata {
        agent_types: serde_json::from_value(agent_types).unwrap(),
        tools: vec![echo_tool()],
        tool_middlewares: Vec::new(),
    };

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_full_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &serde_json::to_string(&metadata).unwrap(),
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: custom-scala-guest-bridge-order

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: scala
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                  tools:
                    - app:producer/echo
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/scala/internal/bar-agent-guest-client/build.sbt
                  - command: test -f ../golem-temp/bridge-sdk/scala/internal/bar-agent-guest-client/project/plugins.sbt
                  - command: test -f ../golem-temp/bridge-sdk/scala/internal/echo-tool-guest-client/build.sbt
                  - command: test -f ../golem-temp/bridge-sdk/scala/internal/echo-tool-guest-client/project/plugins.sbt
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              scala:
                internal:
                  agents: BarAgent
                  tools: echo
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/scala/internal/bar-agent-guest-client/build.sbt")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/scala/internal/echo-tool-guest-client/build.sbt")
            .exists()
    );
}

#[test]
async fn custom_typescript_component_build_waits_for_agent_and_tool_guest_bridge_sdks(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let agent_types: JsonValue = serde_json::from_str(
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let metadata = ExtractedComponentMetadata {
        agent_types: serde_json::from_value(agent_types).unwrap(),
        tools: vec![echo_tool()],
        tool_middlewares: Vec::new(),
    };

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_full_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &serde_json::to_string(&metadata).unwrap(),
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: custom-typescript-guest-bridge-order

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: ts
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                  tools:
                    - app:producer/echo
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/ts/internal/bar-agent-guest-client/package.json
                  - command: test -f ../golem-temp/bridge-sdk/ts/internal/bar-agent-guest-client/bar-agent-guest-client.ts
                  - command: test -f ../golem-temp/bridge-sdk/ts/internal/echo-tool-guest-client/package.json
                  - command: test -f ../golem-temp/bridge-sdk/ts/internal/echo-tool-guest-client/echo-tool-guest-client.ts
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              ts:
                internal:
                  agents: BarAgent
                  tools: echo
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join(
            "golem-temp/bridge-sdk/ts/internal/bar-agent-guest-client/bar-agent-guest-client.ts"
        )
        .exists()
    );
    assert!(
        ctx.cwd_path_join(
            "golem-temp/bridge-sdk/ts/internal/echo-tool-guest-client/echo-tool-guest-client.ts"
        )
        .exists()
    );
}

fn echo_tool() -> Tool {
    let doc = |summary: &str| Doc {
        summary: summary.to_string(),
        description: String::new(),
        examples: vec![],
    };
    Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        commands: CommandTree {
            nodes: vec![golem_common::schema::tool::CommandNode {
                name: "echo".to_string(),
                aliases: vec![],
                doc: doc("echo"),
                globals: Globals::default(),
                subcommands: vec![],
                body: Some(CommandBody {
                    positionals: Positionals {
                        fixed: vec![Positional {
                            name: "message".to_string(),
                            doc: doc("message"),
                            value_name: None,
                            type_: SchemaType::string(),
                            default: None,
                            required: true,
                            accepts_stdio: false,
                        }],
                        tail: None,
                    },
                    options: vec![],
                    flags: vec![],
                    constraints: vec![],
                    stdin: None,
                    stdout: None,
                    stderr: None,
                    result: Some(ToolResultSpec {
                        type_: SchemaType::string(),
                        doc: doc("result"),
                        formatters: vec![Formatter {
                            name: "json".to_string(),
                            doc: doc("json"),
                        }],
                        default_formatter: "json".to_string(),
                    }),
                    errors: vec![],
                    annotations: None,
                }),
            }],
        },
        schema: SchemaGraph::empty(),
    }
}

#[test]
#[timeout("2m")]
async fn tool_publication_only_plan_qualifies_stage_comparison(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    ctx.start_server().await;

    let component_wasm =
        workspace_path().join("sdks/ts/packages/golem-ts-sdk/wasm/agent_guest.wasm");
    let final_wasm = ctx.cwd_path_join("tools-final.wasm");
    let manifest = formatdoc! {r#"
        manifestVersion: {MANIFEST_VERSION}

        app: tool-publication-only-plan

        environments:
          local:
            server: local

        components:
          app:tools:
            componentWasm: {component_wasm}
            outputWasm: tools-final.wasm

        tools:
          echo:
            component: app:tools
    "#, MANIFEST_VERSION = versions::sdk::MANIFEST, component_wasm = component_wasm.display()};
    let manifest_path = ctx.cwd_path_join("golem.yaml");
    fs::write_str(&manifest_path, &manifest).unwrap();

    let build = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "add-metadata"])
        .await;
    assert!(build.success_or_dump());
    let metadata = ExtractedComponentMetadata {
        agent_types: Vec::new(),
        tools: vec![echo_tool()],
        tool_middlewares: Vec::new(),
    };
    seed_full_extracted_metadata(
        &ctx,
        "app:tools",
        &final_wasm,
        &serde_json::to_string(&metadata).unwrap(),
    );
    seed_extraction_marker(&ctx, "app:tools");

    let initial_deploy = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(initial_deploy.success_or_dump());

    let publication_manifest = manifest.replace(
        "components:\n",
        "toolReleases:\n  local:\n    echo: {}\n\ncomponents:\n",
    );
    fs::write_str(&manifest_path, publication_manifest).unwrap();

    let plan = ctx.cli([cmd::DEPLOY, "--plan"]).await;
    assert!(plan.success_or_dump());
    assert!(
        plan.stdout_contains(
            "staging area with current deployment (tool publications excluded): SAME"
        ) || plan.stderr_contains(
            "staging area with current deployment (tool publications excluded): SAME"
        )
    );
    assert!(
        plan.stdout_contains("Tool publication plan:")
            || plan.stderr_contains("Tool publication plan:")
    );
    assert!(
        plan.stdout_contains("publish echo@1.0.0") || plan.stderr_contains("publish echo@1.0.0")
    );
}

#[test]
async fn dependency_and_explicit_guest_bridge_default_output_dedupe(_tracing: &Tracing) {
    dependency_and_explicit_guest_bridge_default_output_dedupe_with_matcher("BarAgent").await;
}

#[test]
async fn dependency_and_explicit_guest_bridge_default_output_dedupe_with_wildcard_matcher(
    _tracing: &Tracing,
) {
    dependency_and_explicit_guest_bridge_default_output_dedupe_with_matcher("\"*\"").await;
}

#[test]
async fn dependency_and_explicit_guest_bridge_default_output_dedupe_with_component_matcher(
    _tracing: &Tracing,
) {
    dependency_and_explicit_guest_bridge_default_output_dedupe_with_matcher("\"app:producer\"")
        .await;
}

async fn dependency_and_explicit_guest_bridge_default_output_dedupe_with_matcher(matcher: &str) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: default-output-explicit-and-dependency-guest-bridge

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                internal:
                  agents: {matcher}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn dependency_guest_bridge_coexists_with_default_external_bridge_output(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-and-external-default-output-bridge

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                external:
                  agents: "*"
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/bar-agent-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn dependency_guest_bridge_coexists_with_external_bridge_using_same_output_dir_base(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-and-external-shared-output-bridge

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                external:
                  agents: "*"
                  outputDir: golem-temp/bridge-sdk/rust/internal
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn manifest_guest_component_matcher_generates_for_selected_component_without_dependencies(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: explicit-guest-component-matcher-without-dependencies

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

            bridge:
              rust:
                internal:
                  agents: app:producer
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn explicit_guest_component_matcher_with_missing_wasm_is_not_silently_skipped_in_build_plan(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: explicit-guest-missing-component-matcher-with-dependency-build-plan

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:missing:
                componentWasm: missing.wasm
                outputWasm: missing-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm

            bridge:
              rust:
                internal:
                  agents: app:missing
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD, flag::STEP, "gen-bridge"]).await;
    assert!(!outputs.success());
    assert!(
        !ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn explicit_guest_wildcard_matcher_with_missing_wasm_is_not_silently_skipped_in_build_plan(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: explicit-guest-missing-wildcard-matcher

            environments:
              local:
                server: local

            components:
              app:missing:
                componentWasm: missing.wasm
                outputWasm: missing-final.wasm

            bridge:
              rust:
                internal:
                  agents: "*"
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD, flag::STEP, "gen-bridge"]).await;
    assert!(!outputs.success());
}

#[test]
async fn dependency_guest_bridge_enabled_for_rust_consumer(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn dependency_guest_bridge_generates_for_rust_manifest_dependency(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-mixed-language-without-build-dependency

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn build_step_only_with_typed_dependency_does_not_require_final_wasm_metadata(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let component_wasm = placeholder_component_wasm(&ctx);
    let component_wasm = component_wasm.to_str().unwrap();

    fs::create_dir_all(ctx.cwd_path_join("provider")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: build-step-only-typed-dependency

            environments:
              local:
                server: local

            components:
              app:provider:
                dir: provider
                componentWasm: provider.wasm
                outputWasm: provider-final.wasm
                build:
                  - command: cp -p {component_wasm} provider.wasm

              app:consumer:
                dir: consumer
                dependencies:
                  agents:
                    - app:provider/BarAgent
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cp -p {component_wasm} consumer.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD, flag::STEP, "build"]).await;
    assert!(outputs.success_or_dump());
    assert!(ctx.cwd_path_join("provider/provider.wasm").exists());
    assert!(ctx.cwd_path_join("consumer/consumer.wasm").exists());
}

#[test]
async fn selected_build_step_only_with_typed_dependency_does_not_require_final_wasm_metadata(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let component_wasm = placeholder_component_wasm(&ctx);
    let component_wasm = component_wasm.to_str().unwrap();

    fs::create_dir_all(ctx.cwd_path_join("provider")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-build-step-only-typed-dependency

            environments:
              local:
                server: local

            components:
              app:provider:
                dir: provider
                componentWasm: provider.wasm
                outputWasm: provider-final.wasm
                build:
                  - command: cp -p {component_wasm} provider.wasm

              app:consumer:
                dir: consumer
                dependencies:
                  agents:
                    - app:provider/BarAgent
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cp -p {component_wasm} consumer.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, "app:consumer", flag::STEP, "build"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(ctx.cwd_path_join("consumer/consumer.wasm").exists());
}

#[test]
async fn gen_bridge_step_without_dependencies_does_not_extract_component_metadata(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();

    fs::create_dir_all(ctx.cwd_path_join("component")).unwrap();
    fs::write_str(ctx.cwd_path_join("component/final.wasm"), "not wasm").unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: gen-bridge-no-dependencies

            environments:
              local:
                server: local

            components:
              app:component:
                dir: component
                componentWasm: component.wasm
                outputWasm: final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD, flag::STEP, "gen-bridge"]).await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn dependency_guest_bridge_generates_for_rust_producer_used_by_rust_consumer(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_rust.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-rust-producer

            environments:
              local:
                server: local

            components:
              app:producer:
                templates: rust
                buildMergeMode: replace
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn selected_dependency_guest_bridge_builds_unbuilt_provider_before_consumer(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer/producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    fs::create_dir_all(ctx.cwd_path_join("producer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("golem-temp/extracted-component-metadata")).unwrap();
    let producer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:producer", &producer_final_wasm);
    let producer_extracted_component_metadata =
        format!("app:producer-{producer_final_wasm_hash}.json");
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        ctx.cwd_path_join("producer-agent-types.json"),
        producer_agent_types,
    )
    .unwrap();
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-rust-guest-bridge-unbuilt-provider

            environments:
              local:
                server: local

            components:
              app:producer:
                dir: producer
                buildMergeMode: replace
                componentWasm: producer.wasm
                outputWasm: producer-final.wasm
                build:
                  - command: cp -p {producer_wasm} producer.wasm
                  - command: cp -p {producer_wasm} producer-final.wasm
                  - command: cp ../producer-agent-types.json ../golem-temp/extracted-component-metadata/{producer_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
#[timeout("900s")]
async fn selected_dependency_guest_bridge_reextracts_rebuilt_provider_metadata(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "stale-metadata-repro";

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            app_name,
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:producer",
        ])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd(app_name);

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:consumer",
        ])
        .await;
    assert!(outputs.success_or_dump());

    let consumer_agent = ctx.cwd_path_join("app-consumer/src/counter_agent.rs");
    let consumer_source = fs::read_to_string(&consumer_agent)
        .unwrap()
        .replace("pub trait CounterAgent", "pub trait ConsumerAgent")
        .replace(
            "impl CounterAgent for CounterImpl",
            "impl ConsumerAgent for CounterImpl",
        );
    fs::write_str(&consumer_agent, consumer_source).unwrap();

    write_stale_metadata_reproducer_manifest(&ctx, false);

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());

    let producer_agent = ctx.cwd_path_join("app-producer/src/counter_agent.rs");
    let producer_source = fs::read_to_string(&producer_agent)
        .unwrap()
        .replace("pub trait CounterAgent", "pub trait RenamedAgent")
        .replace(
            "impl CounterAgent for CounterImpl",
            "impl RenamedAgent for CounterImpl",
        );
    fs::write_str(&producer_agent, producer_source).unwrap();

    let consumer_agent = ctx.cwd_path_join("app-consumer/src/counter_agent.rs");
    let consumer_source = fs::read_to_string(&consumer_agent)
        .unwrap()
        .replace(
            "use golem_rust::{agent_definition, agent_implementation, endpoint};",
            indoc! {r#"
                use golem_rust::{agent_definition, agent_implementation, endpoint};
                use renamed_agent_guest_client::RenamedAgent;
            "#}
            .trim_end(),
        )
        .replace(
            "    fn increment(&mut self) -> u32 {",
            "    fn increment(&mut self) -> u32 {\n        let _ = std::mem::size_of::<RenamedAgent>();",
        );
    assert!(consumer_source.contains("renamed_agent_guest_client::RenamedAgent"));
    assert!(consumer_source.contains("std::mem::size_of::<RenamedAgent>()"));
    fs::write_str(&consumer_agent, consumer_source).unwrap();

    let consumer_cargo_toml_path = ctx.cwd_path_join("app-consumer/Cargo.toml");
    let consumer_cargo_toml = fs::read_to_string(&consumer_cargo_toml_path).unwrap();
    fs::write_str(
        &consumer_cargo_toml_path,
        consumer_cargo_toml.replace(
            "[dependencies]",
            indoc! {r#"
                [dependencies]
                renamed-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/renamed-agent-guest-client" }
            "#}
            .trim_end(),
        ),
    )
    .unwrap();

    write_stale_metadata_reproducer_manifest(&ctx, true);
    remove_extracted_component_metadata(&ctx, "app:producer");

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:producer",
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(
        outputs.success_or_dump(),
        "producer metadata after failed rebuild: {}",
        extracted_component_metadata_for(&ctx, "app:producer")
            .unwrap_or_else(|| "<missing>".to_string())
    );
}

fn write_stale_metadata_reproducer_manifest(ctx: &TestContext, consumer_depends_on_renamed: bool) {
    let consumer_dependencies = if consumer_depends_on_renamed {
        "    dependencies:\n      agents:\n        - app:producer/RenamedAgent\n"
    } else {
        ""
    };

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-stale-provider-metadata

            environments:
              local:
                server: local

            components:
              app:producer:
                dir: app-producer
                templates: rust
                buildMergeMode: replace
                componentWasm: producer.wasm
                outputWasm: producer-final.wasm
                build:
                  - command: env CARGO_TARGET_DIR=target cargo build --target wasm32-wasip2
                  - command: cp target/wasm32-wasip2/debug/app_producer.wasm producer.wasm
                  - command: cp target/wasm32-wasip2/debug/app_producer.wasm producer-final.wasm

              app:consumer:
                dir: app-consumer
                templates: rust
            {consumer_dependencies}    buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: env CARGO_TARGET_DIR=target cargo build --target wasm32-wasip2
                  - command: cp target/wasm32-wasip2/debug/app_consumer.wasm consumer.wasm
                  - command: cp target/wasm32-wasip2/debug/app_consumer.wasm consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();
}

fn remove_extracted_component_metadata(ctx: &TestContext, component_name: &str) {
    let dir = ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .file_name()
                .and_then(|file_name| file_name.to_str())
                .is_some_and(|file_name| file_name.starts_with(component_name))
            {
                fs::remove(path).unwrap();
            }
        }
    }
}

fn extracted_component_metadata_for(ctx: &TestContext, component_name: &str) -> Option<String> {
    let dir = ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|file_name| file_name.to_str())
                .is_some_and(|file_name| file_name.starts_with(component_name))
        })
        .and_then(|path| fs::read_to_string(path).ok())
}

#[test]
#[timeout("900s")]
async fn selected_dependency_guest_bridge_reextracts_rebuilt_old_provider_when_agent_moves(
    _tracing: &Tracing,
) {
    let mut ctx = TestContext::new();
    let app_name = "moved-agent-provider-repro";

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            app_name,
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:a",
        ])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd(app_name);

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:z",
        ])
        .await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:consumer",
        ])
        .await;
    assert!(outputs.success_or_dump());

    rename_rust_agent_type(&ctx, "app-a", "CounterAgent", "AlphaAgent");
    rename_rust_agent_type(&ctx, "app-consumer", "CounterAgent", "ConsumerAgent");
    write_moved_agent_reproducer_manifest(&ctx, "app:z");

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());

    rename_rust_agent_type(&ctx, "app-a", "AlphaAgent", "CounterAgent");
    rename_rust_agent_type(&ctx, "app-z", "CounterAgent", "ZedAgent");
    remove_extracted_component_metadata(&ctx, "app:z");
    write_moved_agent_reproducer_manifest(&ctx, "app:a");

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:a",
            "app:z",
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(
        outputs.success_or_dump(),
        "app:z metadata after failed rebuild: {}",
        extracted_component_metadata_for(&ctx, "app:z").unwrap_or_else(|| "<missing>".to_string())
    );
    assert!(
        ctx.cwd_path_join(
            "golem-temp/bridge-sdk/rust/internal/counter-agent-guest-client/Cargo.toml"
        )
        .exists()
    );
}

fn rename_rust_agent_type(ctx: &TestContext, component_dir: &str, from: &str, to: &str) {
    let agent = ctx.cwd_path_join(format!("{component_dir}/src/counter_agent.rs"));
    let source = fs::read_to_string(&agent)
        .unwrap()
        .replace(&format!("pub trait {from}"), &format!("pub trait {to}"))
        .replace(
            &format!("impl {from} for CounterImpl"),
            &format!("impl {to} for CounterImpl"),
        );
    fs::write_str(&agent, source).unwrap();
}

fn write_moved_agent_reproducer_manifest(ctx: &TestContext, provider_component_name: &str) {
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-moved-agent-provider

            environments:
              local:
                server: local

            components:
              app:a:
                dir: app-a
                templates: rust
                buildMergeMode: replace
                componentWasm: a.wasm
                outputWasm: a-final.wasm
                build:
                  - command: env CARGO_TARGET_DIR=target cargo build --target wasm32-wasip2
                  - command: cp target/wasm32-wasip2/debug/app_a.wasm a.wasm
                  - command: cp target/wasm32-wasip2/debug/app_a.wasm a-final.wasm

              app:z:
                dir: app-z
                templates: rust
                buildMergeMode: replace
                componentWasm: z.wasm
                outputWasm: z-final.wasm
                build:
                  - command: env CARGO_TARGET_DIR=target cargo build --target wasm32-wasip2
                  - command: cp target/wasm32-wasip2/debug/app_z.wasm z.wasm
                  - command: cp target/wasm32-wasip2/debug/app_z.wasm z-final.wasm

              app:consumer:
                dir: app-consumer
                templates: rust
                dependencies:
                  agents:
                    - {provider_component_name}/CounterAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: env CARGO_TARGET_DIR=target cargo build --target wasm32-wasip2
                  - command: cp target/wasm32-wasip2/debug/app_consumer.wasm consumer.wasm
                  - command: cp target/wasm32-wasip2/debug/app_consumer.wasm consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();
}

#[test]
async fn selected_dependency_guest_bridge_does_not_build_unrelated_component_when_provider_is_known(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:producer", &producer_final_wasm);
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir
            .join(format!("app:producer-{producer_final_wasm_hash}.json")),
        producer_agent_types,
    )
    .unwrap();
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("unrelated")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-rust-guest-bridge-known-provider

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

              app:unrelated:
                dir: unrelated
                componentWasm: unrelated.wasm
                outputWasm: unrelated-final.wasm
                build:
                  - command: "false"
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn selected_dependency_guest_bridge_does_not_build_unrelated_unknown_component_when_provider_is_selected(
    _tracing: &Tracing,
) {
    let mut ctx = TestContext::new();
    let app_name = "selected-provider-with-unrelated-unknown";

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            app_name,
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:producer",
        ])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd(app_name);

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:consumer",
        ])
        .await;
    assert!(outputs.success_or_dump());

    rename_rust_agent_type(&ctx, "app-consumer", "CounterAgent", "ConsumerAgent");

    fs::create_dir_all(ctx.cwd_path_join("unrelated")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-rust-guest-bridge-selected-provider

            environments:
              local:
                server: local

            components:
              app:producer:
                dir: app-producer
                templates: rust
                buildMergeMode: replace
                componentWasm: producer.wasm
                outputWasm: producer-final.wasm
                build:
                  - command: env CARGO_TARGET_DIR=target cargo build --target wasm32-wasip2
                  - command: cp target/wasm32-wasip2/debug/app_producer.wasm producer.wasm
                  - command: cp target/wasm32-wasip2/debug/app_producer.wasm producer-final.wasm

              app:consumer:
                templates: rust
                dir: app-consumer
                dependencies:
                  agents:
                    - app:producer/CounterAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/counter-agent-guest-client/Cargo.toml
                  - command: env CARGO_TARGET_DIR=target cargo build --target wasm32-wasip2
                  - command: cp target/wasm32-wasip2/debug/app_consumer.wasm consumer.wasm
                  - command: cp target/wasm32-wasip2/debug/app_consumer.wasm consumer-final.wasm

              app:unrelated:
                dir: unrelated
                componentWasm: unrelated.wasm
                outputWasm: unrelated-final.wasm
                build:
                  - command: touch ../unrelated-built
                  - command: "false"
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:producer",
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(!ctx.cwd_path_join("unrelated-built").exists());
}

#[test]
async fn selected_unresolved_dependency_does_not_build_unrelated_component_with_known_metadata(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let unrelated_final_wasm = ctx.cwd_path_join("unrelated/unrelated-final.wasm");

    fs::create_dir_all(ctx.cwd_path_join("unrelated")).unwrap();
    copy_placeholder_wasm(producer_wasm, &unrelated_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let unrelated_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:unrelated", &unrelated_final_wasm);
    write_extracted_agent_types(
        extracted_component_metadata_dir
            .join(format!("app:unrelated-{unrelated_final_wasm_hash}.json")),
        "[]",
    )
    .unwrap();

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-unresolved-dependency-known-unrelated-metadata

            environments:
              local:
                server: local

            components:
              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:missing/MissingAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer.wasm

              app:unrelated:
                dir: unrelated
                componentWasm: unrelated.wasm
                outputWasm: unrelated-final.wasm
                build:
                  - command: touch ../unrelated-built
                  - command: "false"
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(!outputs.success());
    assert!(!ctx.cwd_path_join("unrelated-built").exists());
}

#[test]
async fn selected_dependency_guest_bridge_resolves_transitive_provider_dependencies(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let base_final_wasm = ctx.cwd_path_join("base-final.wasm");
    let middle_final_wasm = ctx.cwd_path_join("middle/middle-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &base_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let middle_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:base-{base_final_wasm_hash}.json")),
        base_agent_types,
    )
    .unwrap();
    let middle_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:middle", &middle_final_wasm);
    let middle_extracted_component_metadata = format!("app:middle-{middle_final_wasm_hash}.json");
    write_extracted_agent_types(
        ctx.cwd_path_join("middle-agent-types.json"),
        middle_agent_types,
    )
    .unwrap();
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    for component_name in ["app:base", "app:middle", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("middle")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-explicit-provider-dependencies

            environments:
              local:
                server: local

            components:
              app:base:
                componentWasm: {producer_wasm}
                outputWasm: base-final.wasm

              app:middle:
                templates: rust
                dir: middle
                dependencies:
                  agents:
                    - app:base/BarAgent
                buildMergeMode: replace
                componentWasm: middle.wasm
                outputWasm: middle-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} middle.wasm
                  - command: cp -p {producer_wasm} middle-final.wasm
                  - command: cp ../middle-agent-types.json ../golem-temp/extracted-component-metadata/{middle_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:middle/FooAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn dependency_guest_bridge_gen_bridge_step_includes_selected_dependencies(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_rust.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-gen-bridge-step

            environments:
              local:
                server: local

            components:
              app:producer:
                templates: rust
                buildMergeMode: replace
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, "app:consumer", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn dependency_guest_bridge_includes_producers_that_also_consume_guest_bridge(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let base_final_wasm = ctx.cwd_path_join("base-final.wasm");
    let middle_final_wasm = ctx.cwd_path_join("middle/middle-final.wasm");

    copy_placeholder_wasm(producer_wasm, &base_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:base-{base_final_wasm_hash}.json")),
        &base_agent_types,
    )
    .unwrap();

    let middle_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:middle", &middle_final_wasm);
    let middle_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let middle_extracted_component_metadata =
        format!("golem-temp/extracted-component-metadata/app:middle-{middle_final_wasm_hash}.json");
    write_extracted_agent_types(
        ctx.cwd_path_join(&middle_extracted_component_metadata),
        &middle_agent_types,
    )
    .unwrap();
    for component_name in ["app:base", "app:middle"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("middle")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-transitive-producer

            environments:
              local:
                server: local

            components:
              app:base:
                componentWasm: {producer_wasm}
                outputWasm: base-final.wasm

              app:middle:
                dir: middle
                dependencies:
                  agents:
                    - app:base/BarAgent
                componentWasm: middle.wasm
                outputWasm: middle-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} middle.wasm
                  - command: cp -p {producer_wasm} middle-final.wasm
                  - command: touch ../{middle_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:base/BarAgent
                    - app:middle/FooAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn dependency_guest_bridge_uses_manifest_dependencies_for_rust_consumers(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let base_final_wasm = ctx.cwd_path_join("base-final.wasm");
    let middle_final_wasm = ctx.cwd_path_join("middle/middle-final.wasm");

    copy_placeholder_wasm(producer_wasm, &base_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:base-{base_final_wasm_hash}.json")),
        &base_agent_types,
    )
    .unwrap();

    let middle_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:middle", &middle_final_wasm);
    let middle_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let middle_extracted_component_metadata =
        format!("golem-temp/extracted-component-metadata/app:middle-{middle_final_wasm_hash}.json");
    write_extracted_agent_types(
        ctx.cwd_path_join(&middle_extracted_component_metadata),
        &middle_agent_types,
    )
    .unwrap();
    for component_name in ["app:base", "app:middle"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("middle/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("middle/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "middle"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("middle/src/lib.rs"), "").unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            foo-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-rust-consumer

            environments:
              local:
                server: local

            components:
              app:base:
                componentWasm: {producer_wasm}
                outputWasm: base-final.wasm

              app:middle:
                templates: rust
                dir: middle
                dependencies:
                  agents:
                    - app:base/BarAgent
                buildMergeMode: replace
                componentWasm: middle.wasm
                outputWasm: middle-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} middle.wasm
                  - command: cp -p {producer_wasm} middle-final.wasm
                  - command: touch ../{middle_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:middle/FooAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} consumer.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn selected_dependency_guest_bridge_uses_transitive_manifest_dependencies(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let base_final_wasm = ctx.cwd_path_join("base-final.wasm");
    let middle_final_wasm = ctx.cwd_path_join("middle/middle-final.wasm");

    copy_placeholder_wasm(producer_wasm, &base_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:base-{base_final_wasm_hash}.json")),
        &base_agent_types,
    )
    .unwrap();

    let middle_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:middle", &middle_final_wasm);
    let middle_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let middle_extracted_component_metadata =
        format!("golem-temp/extracted-component-metadata/app:middle-{middle_final_wasm_hash}.json");
    write_extracted_agent_types(
        ctx.cwd_path_join(&middle_extracted_component_metadata),
        &middle_agent_types,
    )
    .unwrap();
    for component_name in ["app:base", "app:middle"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("middle/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("middle/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "middle"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("middle/src/lib.rs"), "").unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            foo-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-rust-guest-bridge-transitive-cargo

            environments:
              local:
                server: local

            components:
              app:base:
                componentWasm: {producer_wasm}
                outputWasm: base-final.wasm

              app:middle:
                templates: rust
                dir: middle
                dependencies:
                  agents:
                    - app:base/BarAgent
                buildMergeMode: replace
                componentWasm: middle.wasm
                outputWasm: middle-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} middle.wasm
                  - command: cp -p {producer_wasm} middle-final.wasm
                  - command: touch ../{middle_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:middle/FooAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} consumer.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn selected_dependency_guest_bridge_only_generates_for_rust_dependency_paths(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let rust_producer_final_wasm = ctx.cwd_path_join("rust-producer-final.wasm");
    let ts_producer_final_wasm = ctx.cwd_path_join("ts-producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &rust_producer_final_wasm);
    copy_placeholder_wasm(producer_wasm, &ts_producer_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let rust_producer_final_wasm_hash = extracted_component_metadata_path_hash(
        &ctx,
        "app:rust-producer",
        &rust_producer_final_wasm,
    );
    let rust_producer_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!(
            "app:rust-producer-{rust_producer_final_wasm_hash}.json"
        )),
        &rust_producer_agent_types,
    )
    .unwrap();

    let ts_producer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:ts-producer", &ts_producer_final_wasm);
    let ts_producer_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!(
            "app:ts-producer-{ts_producer_final_wasm_hash}.json"
        )),
        &ts_producer_agent_types,
    )
    .unwrap();
    for component_name in [
        "app:rust-producer",
        "app:ts-producer",
        "app:rust-consumer",
        "app:ts-consumer",
    ] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("rust-consumer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("ts-consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    let rust_consumer_final_wasm = ctx.cwd_path_join("rust-consumer/rust-consumer-final.wasm");
    let rust_consumer_final_wasm_hash = extracted_component_metadata_path_hash(
        &ctx,
        "app:rust-consumer",
        &rust_consumer_final_wasm,
    );
    let rust_consumer_extracted_component_metadata =
        format!("app:rust-consumer-{rust_consumer_final_wasm_hash}.json");
    let ts_consumer_final_wasm = ctx.cwd_path_join("ts-consumer/ts-consumer-final.wasm");
    let ts_consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:ts-consumer", &ts_consumer_final_wasm);
    let ts_consumer_extracted_component_metadata =
        format!("app:ts-consumer-{ts_consumer_final_wasm_hash}.json");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-rust-guest-bridge-disjoint-dependencies

            environments:
              local:
                server: local

            components:
              app:rust-producer:
                componentWasm: {producer_wasm}
                outputWasm: rust-producer-final.wasm

              app:ts-producer:
                componentWasm: {producer_wasm}
                outputWasm: ts-producer-final.wasm

              app:rust-consumer:
                templates: rust
                dir: rust-consumer
                dependencies:
                  agents:
                    - app:rust-producer/BarAgent
                buildMergeMode: replace
                componentWasm: rust-consumer.wasm
                outputWasm: rust-consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} rust-consumer.wasm
                  - command: cp -p {producer_wasm} rust-consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{rust_consumer_extracted_component_metadata}

              app:ts-consumer:
                templates: ts
                dir: ts-consumer
                dependencies:
                  agents:
                    - app:ts-producer/FooAgent
                buildMergeMode: replace
                componentWasm: ts-consumer.wasm
                outputWasm: ts-consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} ts-consumer.wasm
                  - command: cp -p {producer_wasm} ts-consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{ts_consumer_extracted_component_metadata}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:rust-consumer",
            "app:ts-consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        !ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn selected_typed_dependency_guest_bridge_does_not_build_unselected_components(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let producer_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("unselected")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("unselected/unselected-final.wasm"),
        "not wasm",
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-typed-dependency-does-not-build-unselected

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

              app:unselected:
                dir: unselected
                buildMergeMode: replace
                componentWasm: unselected.wasm
                outputWasm: unselected-final.wasm
                build:
                  - command: "false"
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn selected_typed_dependency_guest_bridge_discovers_prebuilt_provider_metadata(
    _tracing: &Tracing,
) {
    let app_name = "selected-typed-dependency-discovers-prebuilt-provider";
    let mut ctx = TestContext::new();

    fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:provider",
        ])
        .await;
    assert!(outputs.success_or_dump());

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: app

            environments:
              local:
                server: local

            components:
              app:provider:
                dir: ""
                templates: rust
                buildMergeMode: replace
                componentWasm: provider.wasm
                outputWasm: provider-final.wasm
                build:
                  - command: cargo build --target wasm32-wasip2 --target-dir target
                  - command: cp target/wasm32-wasip2/debug/app_provider.wasm provider.wasm
                  - command: cp target/wasm32-wasip2/debug/app_provider.wasm provider-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, "app:provider", flag::STEP, "build"])
        .await;
    assert!(outputs.success_or_dump());

    let _ = std::fs::remove_dir_all(ctx.cwd_path_join("golem-temp/extracted-component-metadata"));

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"
        "#},
    )
    .unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: app

            environments:
              local:
                server: local

            components:
              app:provider:
                dir: ""
                templates: rust
                componentWasm: provider.wasm
                outputWasm: provider-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:provider/CounterAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/counter-agent-guest-client/Cargo.toml
                  - command: cp ../provider-final.wasm consumer.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn selected_typed_dependency_guest_bridge_includes_provider_dependencies(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let component_wasm = placeholder_component_wasm(&ctx);
    let component_wasm = component_wasm.to_str().unwrap();
    let seed_final_wasm = ctx.cwd_path_join("seed-final.wasm");
    let middle_final_wasm = ctx.cwd_path_join("middle/middle-final.wasm");

    copy_placeholder_wasm(component_wasm, &seed_final_wasm);
    fs::create_dir_all(ctx.cwd_path_join("middle")).unwrap();
    copy_placeholder_wasm(component_wasm, &middle_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();

    let seed_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:seed", &seed_final_wasm);
    let seed_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:seed-{seed_final_wasm_hash}.json")),
        &seed_agent_types,
    )
    .unwrap();

    let middle_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:middle", &middle_final_wasm);
    let middle_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let middle_extracted_component_metadata = format!("app:middle-{middle_final_wasm_hash}.json");
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(&middle_extracted_component_metadata),
        &middle_agent_types,
    )
    .unwrap();
    for component_name in ["app:seed", "app:middle", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    write_extracted_agent_types(
        ctx.cwd_path_join("middle-agent-types.json"),
        &middle_agent_types,
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-typed-dependency-provider-dependencies

            environments:
              local:
                server: local

            components:
              app:seed:
                componentWasm: {component_wasm}
                outputWasm: seed-final.wasm

              app:middle:
                templates: rust
                dir: middle
                dependencies:
                  agents:
                    - app:seed/FooAgent
                buildMergeMode: replace
                componentWasm: middle.wasm
                outputWasm: middle-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml
                  - command: cp -p {component_wasm} middle.wasm
                  - command: cp -p {component_wasm} middle-final.wasm
                  - command: cp ../middle-agent-types.json ../golem-temp/extracted-component-metadata/{middle_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:middle/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {component_wasm} consumer.wasm
                  - command: cp -p {component_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn selected_explicit_guest_bridge_uses_transitive_manifest_dependencies(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let base_final_wasm = ctx.cwd_path_join("base-final.wasm");
    let middle_final_wasm = ctx.cwd_path_join("middle/middle-final.wasm");

    copy_placeholder_wasm(producer_wasm, &base_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:base-{base_final_wasm_hash}.json")),
        &base_agent_types,
    )
    .unwrap();
    let middle_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:middle", &middle_final_wasm);
    let middle_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:middle-{middle_final_wasm_hash}.json")),
        &middle_agent_types,
    )
    .unwrap();
    let middle_extracted_component_metadata = format!("app:middle-{middle_final_wasm_hash}.json");
    write_extracted_agent_types(
        ctx.cwd_path_join("middle-agent-types.json"),
        middle_agent_types,
    )
    .unwrap();
    for component_name in ["app:base", "app:middle"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("middle/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("middle/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "middle"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("middle/src/lib.rs"), "").unwrap();
    fs::write_str(ctx.cwd_path_join("middle/package.json"), "{}\n").unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-explicit-rust-guest-bridge-transitive

            environments:
              local:
                server: local

            components:
              app:base:
                componentWasm: {producer_wasm}
                outputWasm: base-final.wasm

              app:middle:
                templates: rust
                dir: middle
                dependencies:
                  agents:
                    - app:base/BarAgent
                buildMergeMode: replace
                componentWasm: middle.wasm
                outputWasm: middle-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} middle.wasm
                  - command: cp -p {producer_wasm} middle-final.wasm
                  - command: cp ../middle-agent-types.json ../golem-temp/extracted-component-metadata/{middle_extracted_component_metadata}

              app:consumer:
                dir: consumer
                dependencies:
                  agents:
                    - app:middle/FooAgent
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer.wasm

            bridge:
              rust:
                internal:
                  agents: app:base
                  outputDir: golem-temp/bridge-sdk/rust/internal
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn selected_explicit_guest_bridge_ignores_matcher_outside_effective_dependencies(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-explicit-rust-guest-bridge-unrelated

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer.wasm

            bridge:
              rust:
                internal:
                  agents: app:producer
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        !ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn selected_dependency_guest_bridge_does_not_expand_explicit_guest_bridge_scope(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let provider_final_wasm = ctx.cwd_path_join("provider/provider-final.wasm");
    let unrelated_final_wasm = ctx.cwd_path_join("unrelated/unrelated-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    fs::create_dir_all(ctx.cwd_path_join("provider")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("unrelated")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("golem-temp/extracted-component-metadata")).unwrap();

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();
    let provider_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let unrelated_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();

    let provider_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:provider", &provider_final_wasm);
    let provider_extracted_component_metadata =
        format!("app:provider-{provider_final_wasm_hash}.json");
    let unrelated_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:unrelated", &unrelated_final_wasm);
    let unrelated_extracted_component_metadata =
        format!("app:unrelated-{unrelated_final_wasm_hash}.json");
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");

    write_extracted_agent_types(
        ctx.cwd_path_join("provider-agent-types.json"),
        provider_agent_types,
    )
    .unwrap();
    write_extracted_agent_types(
        ctx.cwd_path_join("unrelated-agent-types.json"),
        unrelated_agent_types,
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    for component_name in ["app:provider", "app:unrelated", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-explicit-provider-scope

            environments:
              local:
                server: local

            components:
              app:provider:
                dir: provider
                buildMergeMode: replace
                componentWasm: provider.wasm
                outputWasm: provider-final.wasm
                build:
                  - command: cp -p {producer_wasm} provider.wasm
                  - command: cp -p {producer_wasm} provider-final.wasm
                  - command: cp ../provider-agent-types.json ../golem-temp/extracted-component-metadata/{provider_extracted_component_metadata}

              app:unrelated:
                dir: unrelated
                buildMergeMode: replace
                componentWasm: unrelated.wasm
                outputWasm: unrelated-final.wasm
                build:
                  - command: cp -p {producer_wasm} unrelated.wasm
                  - command: cp -p {producer_wasm} unrelated-final.wasm
                  - command: cp ../unrelated-agent-types.json ../golem-temp/extracted-component-metadata/{unrelated_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:provider/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                internal:
                  agents: app:unrelated
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        !ctx.cwd_path_join("bridge/rust-guest/foo-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn selected_dependency_provider_agent_type_does_not_satisfy_explicit_guest_matcher(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let provider_final_wasm = ctx.cwd_path_join("provider/provider-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    fs::create_dir_all(ctx.cwd_path_join("provider")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("golem-temp/extracted-component-metadata")).unwrap();

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let provider_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();

    let provider_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:provider", &provider_final_wasm);
    let provider_extracted_component_metadata =
        format!("app:provider-{provider_final_wasm_hash}.json");
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");

    write_extracted_agent_types(
        ctx.cwd_path_join("provider-agent-types.json"),
        provider_agent_types,
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    for component_name in ["app:provider", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-agent-type-explicit-scope

            environments:
              local:
                server: local

            components:
              app:provider:
                dir: provider
                buildMergeMode: replace
                componentWasm: provider.wasm
                outputWasm: provider-final.wasm
                build:
                  - command: cp -p {producer_wasm} provider.wasm
                  - command: cp -p {producer_wasm} provider-final.wasm
                  - command: cp ../provider-agent-types.json ../golem-temp/extracted-component-metadata/{provider_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:provider/FooAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                internal:
                  agents: FooAgent
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(!outputs.success_or_dump());
}

#[test]
async fn dependency_guest_bridge_does_not_infer_rust_guest_target_from_cargo_files(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/package.json"), "{}\n").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-no-cargo-inference

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: ts
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        !ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn dependency_guest_bridge_ignores_unselected_manifest_guest_targets(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();

    fs::create_dir_all(ctx.cwd_path_join("prebuilt/bar-agent-guest-client")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("prebuilt/bar-agent-guest-client/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "bar-agent-guest-client"
            version = "0.1.0"
            edition = "2021"
        "#},
    )
    .unwrap();

    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../prebuilt/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-unselected-target

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../prebuilt/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm

            bridge:
              rust:
                internal:
                  agents: app:producer
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, "app:consumer", flag::STEP, "build"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn dependency_guest_bridge_external_bridge_does_not_block_prebuilt_guest_client_build(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();

    copy_placeholder_wasm(producer_wasm, ctx.cwd_path_join("producer-final.wasm"));

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("prebuilt/bar-agent-guest-client")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("prebuilt/bar-agent-guest-client/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "bar-agent-guest-client"
            version = "0.1.0"
            edition = "2021"
        "#},
    )
    .unwrap();

    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../prebuilt/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: external-bridge-with-prebuilt-guest-client

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../prebuilt/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm

            bridge:
              rust:
                external:
                  agents: app:producer
                  outputDir: bridge/external
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn dependency_guest_bridge_builds_rust_consumers_after_post_build_guest_clients(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let seed_final_wasm = ctx.cwd_path_join("seed-final.wasm");
    let base_final_wasm = ctx.cwd_path_join("base/base-final.wasm");

    copy_placeholder_wasm(producer_wasm, &seed_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let seed_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:seed", &seed_final_wasm);
    let seed_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:seed-{seed_final_wasm_hash}.json")),
        &seed_agent_types,
    )
    .unwrap();

    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let base_extracted_component_metadata =
        format!("golem-temp/extracted-component-metadata/app:base-{base_final_wasm_hash}.json");
    write_extracted_agent_types(
        ctx.cwd_path_join(&base_extracted_component_metadata),
        &base_agent_types,
    )
    .unwrap();
    for component_name in ["app:seed", "app:base"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("base/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("base/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "base"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("base/src/lib.rs"), "").unwrap();
    fs::create_dir_all(ctx.cwd_path_join("middle/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("middle/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "middle"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            foo-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("middle/src/lib.rs"), "").unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            foo-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-rust-post-build-consumer

            environments:
              local:
                server: local

            components:
              app:seed:
                componentWasm: {producer_wasm}
                outputWasm: seed-final.wasm

              app:base:
                templates: rust
                dir: base
                dependencies:
                  agents:
                    - app:seed/BarAgent
                buildMergeMode: replace
                componentWasm: base.wasm
                outputWasm: base-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} base.wasm
                  - command: cp -p {producer_wasm} base-final.wasm
                  - command: touch ../{base_extracted_component_metadata}

              app:middle:
                templates: rust
                dir: middle
                dependencies:
                  agents:
                    - app:base/FooAgent
                buildMergeMode: replace
                componentWasm: middle.wasm
                outputWasm: middle-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} middle.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:base/FooAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} consumer.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn dependency_guest_bridge_waits_for_unseeded_producer_consumers(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let seed_final_wasm = ctx.cwd_path_join("seed-final.wasm");
    let base_final_wasm = ctx.cwd_path_join("base/base-final.wasm");

    copy_placeholder_wasm(producer_wasm, &seed_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let seed_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:seed", &seed_final_wasm);
    let seed_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:seed-{seed_final_wasm_hash}.json")),
        &seed_agent_types,
    )
    .unwrap();

    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        ctx.cwd_path_join("base-agent-types.json"),
        &base_agent_types,
    )
    .unwrap();
    let base_extracted_component_metadata =
        format!("golem-temp/extracted-component-metadata/app:base-{base_final_wasm_hash}.json");
    for component_name in ["app:seed", "app:base"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("base/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("base/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "base"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("base/src/lib.rs"), "").unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            foo-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-unseeded-producer-consumer

            environments:
              local:
                server: local

            components:
              app:seed:
                componentWasm: {producer_wasm}
                outputWasm: seed-final.wasm

              app:base:
                templates: rust
                dir: base
                dependencies:
                  agents:
                    - app:seed/BarAgent
                buildMergeMode: replace
                componentWasm: base.wasm
                outputWasm: base-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} base.wasm
                  - command: cp -p {producer_wasm} base-final.wasm
                  - command: cp ../base-agent-types.json ../{base_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:base/FooAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} consumer.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn dependency_guest_bridge_counts_explicit_pre_build_clients_when_scheduling_producer_consumers(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let seed_final_wasm = ctx.cwd_path_join("seed-final.wasm");
    let base_final_wasm = ctx.cwd_path_join("base/base-final.wasm");

    copy_placeholder_wasm(producer_wasm, &seed_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let seed_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:seed", &seed_final_wasm);
    let seed_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:seed-{seed_final_wasm_hash}.json")),
        &seed_agent_types,
    )
    .unwrap();

    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        ctx.cwd_path_join("base-agent-types.json"),
        &base_agent_types,
    )
    .unwrap();
    let base_extracted_component_metadata =
        format!("golem-temp/extracted-component-metadata/app:base-{base_final_wasm_hash}.json");
    for component_name in ["app:seed", "app:base"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("base/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("base/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "base"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("base/src/lib.rs"), "").unwrap();
    fs::write_str(ctx.cwd_path_join("base/package.json"), "{}\n").unwrap();

    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            foo-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-explicit-pre-build-producer-consumer

            environments:
              local:
                server: local

            components:
              app:seed:
                componentWasm: {producer_wasm}
                outputWasm: seed-final.wasm

              app:base:
                templates: rust
                dir: base
                dependencies:
                  agents:
                    - app:seed/BarAgent
                buildMergeMode: replace
                componentWasm: base.wasm
                outputWasm: base-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} base.wasm
                  - command: cp -p {producer_wasm} base-final.wasm
                  - command: cp ../base-agent-types.json ../{base_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:base/FooAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} consumer.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: golem-temp/bridge-sdk/rust/internal
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn custom_build_env_guest_bridge_path_waits_for_guest_bridge_sdks(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let producer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:producer", &producer_final_wasm);
    let producer_extracted_component_metadata = format!(
        "golem-temp/extracted-component-metadata/app:producer-{producer_final_wasm_hash}.json"
    );
    write_extracted_agent_types(
        ctx.cwd_path_join(&producer_extracted_component_metadata),
        fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    )
    .unwrap();
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: custom-env-guest-bridge-order

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: sh -c 'test -f "$SDK_PATH"'
                    env:
                      SDK_PATH: ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn dependency_guest_bridge_shell_command_literal_guest_bridge_path_waits_for_guest_bridge_sdks(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: shell-literal-guest-bridge-order

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: sh -c 'test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml'
                  - command: cp -p {producer_wasm} consumer.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn dependency_guest_bridge_build_targets_do_not_make_component_require_guest_bridge(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer/producer-final.wasm");

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let producer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:producer", &producer_final_wasm);
    let producer_extracted_component_metadata = format!(
        "golem-temp/extracted-component-metadata/app:producer-{producer_final_wasm_hash}.json"
    );
    write_extracted_agent_types(
        ctx.cwd_path_join(&producer_extracted_component_metadata),
        fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    )
    .unwrap();
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("producer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: build-target-is-not-guest-bridge-input

            environments:
              local:
                server: local

            components:
              app:producer:
                dir: producer
                componentWasm: producer.wasm
                outputWasm: producer-final.wasm
                build:
                  - command: cp -p {producer_wasm} producer.wasm
                    targets:
                      - ../bridge/rust-guest/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} producer-final.wasm
                  - command: touch ../{producer_extracted_component_metadata}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        !ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn rust_cargo_path_guest_bridge_dependency_waits_for_guest_bridge_sdks(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-cargo-path-guest-bridge-dependency

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                    sources:
                      - Cargo.toml
                      - src
                    targets:
                      - consumer.wasm
                  - command: cp -p {producer_wasm} consumer.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn rust_manifest_path_cargo_guest_bridge_dependency_waits_for_guest_bridge_sdks(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("src/lib.rs"), "").unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer-component"
            version = "0.1.0"
            edition = "2021"
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-manifest-path-guest-bridge-dependency

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --manifest-path ../Cargo.toml --format-version=1
                    sources:
                      - ../Cargo.toml
                      - src
                    targets:
                      - consumer.wasm
                  - command: cp -p {producer_wasm} consumer.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn rust_target_specific_cargo_path_guest_bridge_dependency_waits_for_guest_bridge_sdks(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [target.wasm32-wasip2.dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-target-specific-cargo-path-guest-bridge-dependency

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                    sources:
                      - Cargo.toml
                      - src
                    targets:
                      - consumer.wasm
                  - command: cp -p {producer_wasm} consumer.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn rust_workspace_cargo_path_guest_bridge_dependency_waits_for_guest_bridge_sdks(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = ["consumer"]
            resolver = "2"

            [workspace.dependencies]
            bar = { package = "bar-agent-guest-client", path = "golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar = { workspace = true }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-workspace-cargo-path-guest-bridge-dependency

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                    sources:
                      - Cargo.toml
                      - src
                    targets:
                      - consumer.wasm
                  - command: cp -p {producer_wasm} consumer.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn rust_workspace_multiline_guest_bridge_dependency_waits_for_guest_bridge_sdks(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = ["consumer"]
            resolver = "2"

            [workspace.dependencies]
            bar = {
                package = "bar-agent-guest-client",
                path = "golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client",
            }
        "#},
    )
    .unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar = { workspace = true }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-workspace-multiline-guest-bridge-dependency

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                    sources:
                      - Cargo.toml
                      - src
                    targets:
                      - consumer.wasm
                  - command: cp -p {producer_wasm} consumer.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn rust_workspace_multiline_dependency_use_waits_for_guest_bridge_sdks(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = ["consumer"]
            resolver = "2"

            [workspace.dependencies]
            bar = { package = "bar-agent-guest-client", path = "golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar = {
                workspace = true,
            }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-workspace-multiline-dependency-use

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                    sources:
                      - Cargo.toml
                      - src
                    targets:
                      - consumer.wasm
                  - command: cp -p {producer_wasm} consumer.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn rust_workspace_dependency_name_prefix_does_not_make_guest_bridge_consumer(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer/producer-final.wasm");

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let producer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:producer", &producer_final_wasm);
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = ["producer"]
            resolver = "2"

            [workspace.dependencies]
            bar = { package = "bar-agent-guest-client", path = "golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
            barista = "0.0.1"
        "#},
    )
    .unwrap();
    fs::create_dir_all(ctx.cwd_path_join("producer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("producer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "producer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            barista = { workspace = true }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("producer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-workspace-dependency-prefix

            environments:
              local:
                server: local

            components:
              app:producer:
                dir: producer
                templates: rust
                buildMergeMode: replace
                componentWasm: producer-final.wasm
                outputWasm: producer-final.wasm
                build:
                  - command: cp -p {producer_wasm} producer-final.wasm
                  - command: touch ../golem-temp/extracted-component-metadata/app:producer-{producer_final_wasm_hash}.json

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn rust_no_build_producer_generates_guest_bridge_before_consumer_build(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);
    fs::write_str(
        ctx.cwd_path_join("Cargo.toml"),
        indoc! {r#"
            [package]
            name = "prebuilt-rust-producer"
            version = "0.0.1"
            edition = "2021"
        "#},
    )
    .unwrap();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-no-build-producer-guest-bridge-order

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn custom_unknown_language_build_producer_generates_guest_bridge(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_dir = ctx.cwd_path_join("producer");
    let producer_final_wasm = producer_dir.join("producer-final.wasm");

    fs::create_dir_all(&producer_dir).unwrap();
    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: custom-unknown-language-guest-bridge-source

            environments:
              local:
                server: local

            components:
              app:producer:
                dir: producer
                componentWasm: producer.wasm
                outputWasm: producer-final.wasm
                build:
                  - command: cp -p {producer_wasm} producer.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn custom_unknown_language_build_consumer_waits_for_custom_guest_bridge_output_dir(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: custom-unknown-language-custom-guest-output-dir

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: sdk
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("sdk/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn rust_guest_bridge_choreography_allows_metadata_before_later_builds(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let component_wasm = placeholder_component_wasm(&ctx);
    let component_wasm = component_wasm.to_str().unwrap();

    fs::create_dir_all(ctx.cwd_path_join("a")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("b")).unwrap();
    fs::write_str(ctx.cwd_path_join("a/package.json"), "{}").unwrap();
    fs::write_str(ctx.cwd_path_join("b/package.json"), "{}").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-guest-step-order

            environments:
              local:
                server: local

            components:
              app:a:
                dir: a
                componentWasm: a.wasm
                outputWasm: a-final.wasm
                build:
                  - command: cp -p {component_wasm} a.wasm

              app:b:
                dir: b
                componentWasm: b.wasm
                outputWasm: b-final.wasm
                build:
                  - command: test -f ../a/a-final.wasm
                  - command: cp -p {component_wasm} b.wasm

            bridge:
              rust:
                internal:
                  agents: app:a
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "add-metadata"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn rust_template_no_build_producer_generates_guest_bridge_before_consumer_build(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-template-no-build-producer-guest-bridge-order

            environments:
              local:
                server: local

            components:
              app:producer:
                templates: rust
                buildMergeMode: replace
                build: []
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn rust_build_that_does_not_use_guest_bridge_can_generate_own_guest_bridge(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-self-guest-bridge-after-build

            environments:
              local:
                server: local

            components:
              app:producer:
                templates: rust
                buildMergeMode: replace
                componentWasm: producer-final.wasm
                outputWasm: producer-final.wasm
                build:
                  - command: cp -p {producer_wasm} producer-final.wasm
                  - command: touch -t 200001010000 producer-final.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn rust_dev_dependency_on_guest_bridge_does_not_make_build_a_guest_bridge_consumer(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("Cargo.toml"),
        indoc! {r#"
            [package]
            name = "producer"
            version = "0.1.0"
            edition = "2021"

            [dev-dependencies]
            bar-agent-guest-client = { path = "golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-dev-dependency-is-not-build-input

            environments:
              local:
                server: local

            components:
              app:producer:
                templates: rust
                buildMergeMode: replace
                componentWasm: producer-final.wasm
                outputWasm: producer-final.wasm
                build:
                  - command: cp -p {producer_wasm} producer-final.wasm
                  - command: touch -t 200001010000 producer-final.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn guest_and_external_bridge_output_dir_overlap_is_rejected(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: overlapping-bridge-output-dirs

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

            bridge:
              rust:
                external:
                  agents: BarAgent
                  outputDir: bridge
                internal:
                  agents: BarAgent
                  outputDir: bridge/bar-agent-client
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD, flag::STEP, "gen-bridge"]).await;
    assert!(!outputs.success_or_dump());
    assert!(
        !ctx.cwd_path_join("bridge/bar-agent-client/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn guest_bridge_output_dir_overlap_with_default_external_dir_is_rejected_before_generation(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );

    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let consumer_extracted_component_metadata = format!(
        "golem-temp/extracted-component-metadata/app:consumer-{consumer_final_wasm_hash}.json"
    );
    write_extracted_agent_types(
        ctx.cwd_path_join(&consumer_extracted_component_metadata),
        &consumer_agent_types,
    )
    .unwrap();
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: default-external-overlaps-guest-output-dir

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/bar-agent-client/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch ../{consumer_extracted_component_metadata}

            bridge:
              rust:
                external:
                  agents: BarAgent
                internal:
                  agents: BarAgent
                  outputDir: golem-temp/bridge-sdk/rust/bar-agent-client
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(!outputs.success_or_dump());
    assert!(
        !ctx.cwd_path_join(
            "golem-temp/bridge-sdk/rust/bar-agent-client/bar-agent-guest-client/Cargo.toml"
        )
        .exists()
    );
}

#[test]
async fn guest_and_external_bridge_same_output_dir_base_generates_sibling_sdks(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: shared-bridge-output-dir-base

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

            bridge:
              rust:
                external:
                  agents: BarAgent
                  outputDir: bridge
                internal:
                  agents: BarAgent
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/bar-agent-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("bridge/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn component_matcher_guest_and_external_same_output_dir_base_generates_sibling_sdks(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: shared-bridge-output-dir-base-component-matcher

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

            bridge:
              rust:
                external:
                  agents: app:producer
                  outputDir: bridge
                internal:
                  agents: app:producer
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/bar-agent-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("bridge/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn component_matcher_same_output_dir_base_with_guest_consumer_generates_sibling_sdks(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: shared-bridge-output-dir-base-component-matcher-with-consumer

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer-final.wasm

            bridge:
              rust:
                external:
                  agents: app:producer
                  outputDir: bridge
                internal:
                  agents: app:producer
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/bar-agent-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("bridge/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn post_build_guest_bridge_scan_rejects_duplicate_agent_output_dir(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let bar_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(&ctx, "app:producer", &producer_final_wasm, &bar_agent_types);

    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata = format!(
        "golem-temp/extracted-component-metadata/app:consumer-{consumer_final_wasm_hash}.json"
    );
    write_extracted_agent_types(
        ctx.cwd_path_join(&consumer_extracted_component_metadata),
        &bar_agent_types,
    )
    .unwrap();
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: duplicate-post-build-guest-agent
            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../bridge/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch ../{consumer_extracted_component_metadata}

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(!outputs.success_or_dump());
}

#[test]
async fn post_build_guest_bridge_scan_rejects_newly_built_duplicate_agent_output_dir(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let bar_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(&ctx, "app:producer", &producer_final_wasm, &bar_agent_types);
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: newly-built-duplicate-post-build-guest-agent
            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f ../bridge/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(!outputs.success_or_dump());
}

#[test]
async fn agent_name_bridge_matcher_rejects_agent_defined_by_two_components(_tracing: &Tracing) {
    for bridge_mode in ["external", "internal"] {
        let ctx = TestContext::new();
        let placeholder_wasm = placeholder_component_wasm(&ctx);
        let extracted_agent_types = fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap();
        let bar_agent_types = serde_json::to_string(
            &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
                .unwrap()
                .into_iter()
                .filter(|agent_type| agent_type["type_name"] == "BarAgent")
                .collect::<Vec<_>>(),
        )
        .unwrap();
        fs::create_dir_all(ctx.cwd_path_join("golem-temp/extracted-component-metadata")).unwrap();
        for component in ["consumer", "producer"] {
            let component_name = format!("app:{component}");
            let final_wasm = ctx.cwd_path_join(format!("{component}-final.wasm"));
            copy_placeholder_wasm(&placeholder_wasm, &final_wasm);
            seed_extracted_metadata(&ctx, &component_name, &final_wasm, &bar_agent_types);
            seed_extraction_marker(&ctx, &component_name);
        }

        fs::write_str(
            ctx.cwd_path_join("golem.yaml"),
            formatdoc! {r#"
                manifestVersion: {MANIFEST_VERSION}

                app: duplicate-agent-name-matcher

                environments:
                  local:
                    server: local

                components:
                  app:consumer:
                    componentWasm: {placeholder_wasm}
                    outputWasm: consumer-final.wasm

                  app:producer:
                    componentWasm: {placeholder_wasm}
                    outputWasm: producer-final.wasm

                bridge:
                  rust:
                    {bridge_mode}:
                      agents: BarAgent
                      outputDir: bridge
            "#,
                MANIFEST_VERSION = versions::sdk::MANIFEST,
                placeholder_wasm = placeholder_wasm.display(),
            },
        )
        .unwrap();

        let outputs = ctx
            .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
            .await;
        assert!(!outputs.success_or_dump(), "bridge mode: {bridge_mode}");
        assert!(
            outputs.stdout_contains(
                "BarAgent is defined by multiple components: app:consumer, app:producer"
            ),
            "bridge mode: {bridge_mode}"
        );
    }
}

#[test]
async fn unselected_external_bridge_output_dir_does_not_block_selected_guest_bridge(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: unselected-external-bridge-output-dir

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                componentWasm: {producer_wasm}
                outputWasm: consumer-final.wasm

            bridge:
              rust:
                external:
                  agents: app:consumer
                  outputDir: bridge/bar-agent-guest-client
                internal:
                  agents: BarAgent
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:producer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn external_bridge_missing_agent_matcher_is_rejected_with_guest_build_plan(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: missing-external-bridge-agent-matcher

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

            bridge:
              rust:
                external:
                  agents: MissingAgent
                  outputDir: bridge/external
                internal:
                  agents: BarAgent
                  outputDir: bridge/guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(!outputs.success_or_dump());
}

#[test]
async fn unselected_guest_component_matcher_does_not_create_selected_build_cycle(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();

    fs::create_dir_all(ctx.cwd_path_join("selected")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: unselected-guest-component-matcher

            environments:
              local:
                server: local

            components:
              app:selected:
                dir: selected
                componentWasm: selected.wasm
                outputWasm: selected-final.wasm
                build:
                  - command: echo guest-client is not needed for this selected build
                  - command: cp -p {producer_wasm} selected.wasm

              app:unselected:
                componentWasm: {producer_wasm}
                outputWasm: unselected-final.wasm

            bridge:
              rust:
                internal:
                  agents: app:unselected
                  outputDir: bridge/guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:selected",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn guest_and_repl_bridge_output_dir_overlap_is_rejected_before_generation(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: overlapping-repl-bridge-output-dirs

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: golem-temp/repl/rust/bridge-sdk/bar-agent-client
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            flag::STEP,
            "gen-bridge",
            "--repl-bridge-sdk-target",
            "rust",
        ])
        .await;
    assert!(!outputs.success_or_dump());
    assert!(
        !ctx.cwd_path_join(
            "golem-temp/repl/rust/bridge-sdk/bar-agent-client/bar-agent-guest-client/Cargo.toml"
        )
        .exists()
    );
}

#[test]
async fn guest_and_repl_bridge_output_dir_overlap_with_different_agent_is_rejected_before_generation(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let repl_source_final_wasm = ctx.cwd_path_join("repl-source-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);
    copy_placeholder_wasm(producer_wasm, &repl_source_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    let repl_source_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:repl-source", &repl_source_final_wasm);
    let repl_source_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!(
            "app:repl-source-{repl_source_final_wasm_hash}.json"
        )),
        &repl_source_agent_types,
    )
    .unwrap();
    for component_name in ["app:producer", "app:repl-source"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: overlapping-repl-bridge-output-dirs-different-agent

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:repl-source:
                componentWasm: {producer_wasm}
                outputWasm: repl-source-final.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: golem-temp/repl/rust/bridge-sdk/foo-agent-client
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            flag::STEP,
            "gen-bridge",
            "--repl-bridge-sdk-target",
            "rust",
        ])
        .await;
    assert!(!outputs.success_or_dump());
    assert!(
        !ctx.cwd_path_join(
            "golem-temp/repl/rust/bridge-sdk/foo-agent-client/bar-agent-guest-client/Cargo.toml"
        )
        .exists()
    );
}

#[test]
async fn guest_and_build_produced_repl_bridge_output_dir_overlap_with_different_agent_is_rejected_before_generation(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let consumer_extracted_component_metadata = format!(
        "golem-temp/extracted-component-metadata/app:consumer-{consumer_final_wasm_hash}.json"
    );
    write_extracted_agent_types(
        ctx.cwd_path_join(&consumer_extracted_component_metadata),
        &consumer_agent_types,
    )
    .unwrap();
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: overlapping-build-produced-repl-bridge-output-dirs-different-agent

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f golem-temp/repl/rust/bridge-sdk/foo-agent-client/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch {consumer_extracted_component_metadata}

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: golem-temp/repl/rust/bridge-sdk/foo-agent-client
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
            "--repl-bridge-sdk-target",
            "rust",
        ])
        .await;
    assert!(!outputs.success_or_dump());
    assert!(
        !ctx.cwd_path_join(
            "golem-temp/repl/rust/bridge-sdk/foo-agent-client/bar-agent-guest-client/Cargo.toml"
        )
        .exists()
    );
}

#[test]
async fn guest_and_rust_consumer_external_bridge_output_dir_overlap_is_rejected_before_generation(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);
    copy_placeholder_wasm(producer_wasm, &consumer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    let consumer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:consumer",
        &consumer_final_wasm,
        &consumer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");
    seed_extraction_marker(&ctx, "app:consumer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: overlapping-bridge-output-dirs-rust-consumer

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f bridge/bar-agent-client/bar-agent-guest-client/Cargo.toml

            bridge:
              rust:
                external:
                  agents: app:consumer
                  outputDir: bridge/bar-agent-client/bar-agent-guest-client
                internal:
                  agents: BarAgent
                  outputDir: bridge/bar-agent-client
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(!outputs.success_or_dump());
    assert!(
        !ctx.cwd_path_join("bridge/bar-agent-client/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn guest_and_build_produced_external_bridge_output_dir_overlap_is_rejected_before_generation(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let consumer_extracted_component_metadata = format!(
        "golem-temp/extracted-component-metadata/app:consumer-{consumer_final_wasm_hash}.json"
    );
    write_extracted_agent_types(
        ctx.cwd_path_join(&consumer_extracted_component_metadata),
        &consumer_agent_types,
    )
    .unwrap();
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: overlapping-build-produced-bridge-output-dirs

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: {producer_wasm}
                outputWasm: producer-final.wasm

              app:consumer:
                templates: rust
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: test -f bridge/bar-agent-client/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch {consumer_extracted_component_metadata}

            bridge:
              rust:
                external:
                  agents: app:consumer
                  outputDir: bridge/bar-agent-client/bar-agent-guest-client
                internal:
                  agents: BarAgent
                  outputDir: bridge/bar-agent-client
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(!outputs.success_or_dump());
    assert!(
        !ctx.cwd_path_join("bridge/bar-agent-client/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn rust_guest_bridge_matcher_without_non_rust_component_is_rejected(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    copy_placeholder_wasm(producer_wasm, ctx.cwd_path_join("producer-final.wasm"));

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-guest-unmatched-agent

            environments:
              local:
                server: local

            components:
              app:producer:
                templates: rust
                buildMergeMode: replace
                componentWasm: producer.wasm
                outputWasm: producer-final.wasm
                build:
                  - command: "true"

            bridge:
              rust:
                internal:
                  agents: MissingAgent
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD, flag::STEP, "gen-bridge"]).await;
    assert!(!outputs.success_or_dump());
}

#[test]
async fn rust_guest_bridge_component_matcher_without_non_rust_component_is_rejected(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    copy_placeholder_wasm(producer_wasm, ctx.cwd_path_join("producer-final.wasm"));

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-guest-unmatched-component

            environments:
              local:
                server: local

            components:
              app:producer:
                templates: rust
                buildMergeMode: replace
                componentWasm: producer.wasm
                outputWasm: producer-final.wasm
                build:
                  - command: "true"

            bridge:
              rust:
                internal:
                  agents: app:producer
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD, flag::STEP, "gen-bridge"]).await;
    assert!(!outputs.success_or_dump());
}

#[test]
async fn app_build_with_rust_component(_tracing: &Tracing) {
    let app_name = "test-app-name";

    let mut ctx = TestContext::new();
    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    // First build
    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("Compiling test_app_name_rust_main v0.0.1"));

    check_component_metadata(
        &ctx.working_dir
            .join("golem-temp/agents/test_app_name_rust_main_debug.wasm"),
        "test-app-name:rust-main".to_string(),
        None,
    );

    // Rebuild - 1
    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stdout_contains("Compiling test_app_name_rust_main v0.0.1"));

    // Rebuild - 2
    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stdout_contains("Compiling test_app_name_rust_main v0.0.1"));

    // Rebuild - 3 - force, but cargo is smart to skip actual compile
    let outputs = ctx.cli([cmd::BUILD, flag::FORCE_BUILD]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("Finished `dev` profile"));

    // Rebuild - 4
    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stdout_contains("Compiling test_app_name_rust_main v0.0.1"));

    // Clean
    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    // Rebuild - 5
    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stdout_contains("Compiling test_app_name_rust_main v0.0.1"));
}

#[test]
async fn build_check(_tracing: &Tracing) {
    let app_name = "test-app-check-step";

    let mut ctx = TestContext::new();
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            app_name,
            flag::TEMPLATE,
            "ts",
            flag::TEMPLATE,
            "rust",
        ])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    // Phase 1: baseline check on a freshly generated mixed TS+Rust app.
    let outputs = ctx.cli([cmd::BUILD, flag::STEP, "check"]).await;
    assert!(outputs.success_or_dump());

    let ts_component_dir = Path::new("ts-main");
    let rust_component_dir = Path::new("rust-main");

    let package_json_path = ctx.cwd_path_join("package.json");
    let mut package_json: JsonValue =
        serde_json::from_str(fs::read_to_string(&package_json_path).unwrap().as_str()).unwrap();

    package_json["dependencies"]["@golemcloud/golem-ts-sdk"] =
        JsonValue::String("0.0.1".to_string());
    fs::write_str(
        &package_json_path,
        serde_json::to_string_pretty(&package_json).unwrap(),
    )
    .unwrap();

    let tsconfig_path = ctx.cwd_path_join(ts_component_dir.join("tsconfig.json"));
    let mut tsconfig: JsonValue =
        serde_json::from_str(fs::read_to_string(&tsconfig_path).unwrap().as_str()).unwrap();

    tsconfig["compilerOptions"]["moduleResolution"] = JsonValue::String("node".to_string());
    fs::write_str(
        &tsconfig_path,
        serde_json::to_string_pretty(&tsconfig).unwrap(),
    )
    .unwrap();

    let cargo_toml_path = ctx.cwd_path_join(rust_component_dir.join("Cargo.toml"));
    let mut cargo_toml: DocumentMut = fs::read_to_string(&cargo_toml_path)
        .unwrap()
        .parse()
        .unwrap();
    cargo_toml["dependencies"]["golem-rust"] = value("999.0.0");
    fs::write_str(&cargo_toml_path, cargo_toml.to_string()).unwrap();

    // Phase 2: intentionally break versions/settings and verify build check can auto-fix them.
    let outputs = ctx.cli([flag::YES, cmd::BUILD, flag::STEP, "check"]).await;
    assert!(outputs.success_or_dump());
    assert!(
        outputs.stdout_contains("Planned required changes for dependencies and configurations")
    );
    assert!(outputs.stdout_contains("Applying dependency and configuration updates"));

    fs::write_str(
        &package_json_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "name": "app",
            // The TypeScript agents import `zod`; the build check treats zod as an
            // optional dependency (only validated when present), so keep it here —
            // wiping it would leave the restored app unable to resolve the import.
            "dependencies": { "zod": versions::ts_dep::ZOD },
            "devDependencies": {}
        }))
        .unwrap(),
    )
    .unwrap();

    let mut cargo_toml: DocumentMut = fs::read_to_string(&cargo_toml_path)
        .unwrap()
        .parse()
        .unwrap();
    cargo_toml["dependencies"] = toml_edit::Item::Table(toml_edit::Table::default());
    // The check does not infer a component's export role, so retain the SDK defaults and agent feature.
    cargo_toml["dependencies"]["golem-rust"] = sdk_overrides()
        .unwrap()
        .golem_rust_dependency()
        .as_toml_item(&["default", "export_golem_agentic"])
        .unwrap();
    fs::write_str(&cargo_toml_path, cargo_toml.to_string()).unwrap();

    // Phase 3: remove other dependencies and verify check restores everything needed.
    let outputs = ctx.cli([flag::YES, cmd::BUILD, flag::STEP, "check"]).await;
    assert!(outputs.success_or_dump());
    assert!(
        outputs.stdout_contains("Planned required changes for dependencies and configurations")
    );
    assert!(outputs.stdout_contains("Applying dependency and configuration updates"));

    // Phase 4: full build should succeed after all auto-applied fixes.
    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn build_check_does_not_require_typed_dependency_provider_metadata(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let component_wasm = placeholder_component_wasm(&ctx);
    let component_wasm = component_wasm.to_str().unwrap();

    fs::create_dir_all(ctx.cwd_path_join("provider/src")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    for component_dir in ["provider", "consumer"] {
        fs::write_str(
            ctx.cwd_path_join(format!("{component_dir}/Cargo.toml")),
            formatdoc! {r#"
                [package]
                name = "{component_dir}"
                version = "0.1.0"
                edition = "2021"

                [lib]
                crate-type = ["cdylib"]
                path = "src/lib.rs"
            "#},
        )
        .unwrap();
        fs::write_str(ctx.cwd_path_join(format!("{component_dir}/src/lib.rs")), "").unwrap();
    }

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: check-typed-dependency-provider

            environments:
              local:
                server: local

            components:
              app:provider:
                templates: rust
                dir: provider
                buildMergeMode: replace
                componentWasm: provider.wasm
                outputWasm: provider-final.wasm
                build:
                  - command: cp -p {component_wasm} provider.wasm
                  - command: cp -p {component_wasm} provider-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:provider/BarAgent
                buildMergeMode: replace
                componentWasm: consumer.wasm
                outputWasm: consumer-final.wasm
                build:
                  - command: cp -p {component_wasm} consumer.wasm
                  - command: cp -p {component_wasm} consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([flag::YES, cmd::BUILD, flag::STEP, "check"]).await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn app_new_language_hints(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let outputs = ctx.cli([flag::YES, cmd::NEW, "dummy-app-name"]).await;
    assert!(!outputs.success());
    // Missing template is a usage error, so the help (with the languages) goes to stderr
    assert!(outputs.stderr_contains("Available languages:"));

    let languages_without_templates = GuestLanguage::iter()
        .filter(|language| !outputs.stderr_contains(format!("- {language}")))
        .collect::<Vec<_>>();

    assert!(
        languages_without_templates.is_empty(),
        "{:?}",
        languages_without_templates
    );
}

#[test]
async fn app_new_unpacks_embedded_bootstrap_skills(_tracing: &Tracing) {
    for (app_name, language) in [
        ("test-app-embedded-skills-ts", "ts"),
        ("test-app-embedded-skills-effect", "effect"),
        ("test-app-embedded-skills-rust", "rust"),
        ("test-app-embedded-skills-scala", "scala"),
    ] {
        let mut ctx = TestContext::new();
        let outputs = ctx
            .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, language])
            .await;
        assert!(outputs.success_or_dump(), "language={language}");

        ctx.cd(app_name);

        assert!(
            ctx.cwd_path_join(".agents/skills/golem-new-project/SKILL.md")
                .exists(),
            "missing embedded bootstrap skill for {language}",
        );

        if language == "ts" {
            assert!(
                ctx.cwd_path_join(".agents/skills/golem-add-npm-package/SKILL.md")
                    .exists(),
                "missing TypeScript npm-package skill",
            );
            assert!(
                !ctx.cwd_path_join(".agents/skills/golem-add-npm-package-effect/SKILL.md",)
                    .exists(),
                "Effect npm-package skill leaked into TypeScript template",
            );
        } else if language == "effect" {
            assert!(
                ctx.cwd_path_join(".agents/skills/golem-add-npm-package-effect/SKILL.md",)
                    .exists(),
                "missing Effect npm-package skill",
            );
            assert!(
                !ctx.cwd_path_join(".agents/skills/golem-add-npm-package/SKILL.md")
                    .exists(),
                "TypeScript npm-package skill leaked into Effect template",
            );
        }

        let claude_link = ctx.cwd_path_join(".claude");
        assert!(
            claude_link.is_symlink(),
            "missing .claude symlink for {language}",
        );
    }
}

#[test]
async fn completion(_tracing: &Tracing) {
    let ctx = TestContext::new();

    let outputs = ctx.cli([cmd::COMPLETION, "bash"]).await;
    assert!(outputs.success(), "bash");

    let outputs = ctx.cli([cmd::COMPLETION, "elvish"]).await;
    assert!(outputs.success(), "elvish");

    let outputs = ctx.cli([cmd::COMPLETION, "fish"]).await;
    assert!(outputs.success(), "fish");

    let outputs = ctx.cli([cmd::COMPLETION, "powershell"]).await;
    assert!(outputs.success(), "powershell");

    let outputs = ctx.cli([cmd::COMPLETION, "zsh"]).await;
    assert!(outputs.success(), "zsh");
}

#[test]
async fn ts_repl_interactive(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "test-app-repl-interactive";

    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("sample-agent.ts")),
        indoc! {
            r#"
            import { z } from 'zod';
            import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

            export const SampleAgent = defineAgent({
                name: 'SampleAgent',
                id: {
                    name: z.string(),
                    region: z.string(),
                    mode: z.enum(['fast', 'safe']),
                    complex: z.object({ a: z.number(), b: z.string() }).optional(),
                },
                methods: {
                    sampleMethod: method({
                        input: {},
                        returns: z.number(),
                        promptHint: 'Run sample method',
                        description: 'Runs the sample method and returns the new value',
                    }),
                },
            });

            export const SampleAgentImpl = SampleAgent.implement({
                init: ({ id }) => ({
                    name: id.name,
                    region: id.region,
                    mode: id.mode,
                    complex: id.complex ?? { a: 0, b: 'default' },
                    value: 0,
                }),
                methods: {
                    sampleMethod() {
                        this.value += 1;
                        return this.value;
                    },
                },
            });
            "#
        },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("main.ts")),
        indoc! {
            r#"
            import './counter-agent.js';
            import './sample-agent.js';
            "#
        },
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    ctx.cli_interactive_repl_test(
        [
            cmd::REPL,
            flag::LANGUAGE,
            "ts",
            flag::YES,
            "--disable-stream",
        ],
        move |session| {
            let agent_type_info_regex = indoc! {
                r#"(?sx)
            Available\s+agent\s+client\s+types:
            .*
            (
                SampleAgent\.get\(
                    name:\s*string,\s*
                    region:\s*string,\s*
                    mode:\s*"fast"\s*\|\s*"safe",\s*
                    complex\?:\s*.*
                \)
                .*
                CounterAgent\.get\(name:\s*string\)
            |
                CounterAgent\.get\(name:\s*string\)
                .*
                SampleAgent\.get\(
                    name:\s*string,\s*
                    region:\s*string,\s*
                    mode:\s*"fast"\s*\|\s*"safe",\s*
                    complex\?:\s*.*
                \)
            )
            .*"#
            };

            let methods_regex = indoc! {
                r#"(?sx)
            (
                sampleMethod:\s*\(\)\s*=>\s*number
                .*
                increment:\s*\(\)\s*=>\s*number
            |
                increment:\s*\(\)\s*=>\s*number
                .*
                sampleMethod:\s*\(\)\s*=>\s*number
            )"#
            };

            session.set_expect_timeout(Some(Duration::from_secs(300)));
            session.expect_str("golem-ts-repl[test-app-repl-interactive][local]>")?;
            session.send_line_and_expect_regex(".agent-type-info", agent_type_info_regex)?;
            session.expect_regex(methods_regex)?;

            session.set_expect_timeout(Some(Duration::from_secs(10)));

            // Hints on "enter"
            {
                session.send_line_wait_eval_expect_str("Counter", "CounterAgent")?;
                session.send_line_wait_eval_expect_regex("CounterAgent.", "get .* getPhantom ")?;
                session.send_line_wait_eval_expect_regex(
                    "CounterAgent.get",
                    "\\(method\\) CounterAgent\\.get\\(name: string\\): Promise<.*CounterAgent>",
                )?;
                session.send_line_wait_eval_expect_str("CounterAgent.get(", "\"?\"")?;
                session.send_line_wait_eval_expect_regex(
                    "CounterAgent.get(\"xyz\")",
                    "awaiting Promise<.*CounterAgent>",
                )?;

                session.send_line_wait_eval_expect_str(
                    "(await CounterAgent.get(\"xyz\")).",
                    "increment",
                )?;

                session.send_line_wait_eval_expect_str(
                    "CounterAgent.get(\"xyz\").then(c => c.",
                    "increment",
                )?;

                session.send_line_wait_eval_expect_str("Sample", "SampleAgent")?;

                session.send_line_wait_eval_expect_regex(
                    "(await SampleAgent.get(\"xyz\", \"eu\", \"fast\", { a: 1, b: \"x\" })).",
                    "sampleMethod",
                )?;

                session.send_line_wait_eval_expect_regex(
                    "SampleAgent.get(\"xyz\", \"eu\", \"fast\", { a: 1, b: \"x\" }).then(c => c.",
                    "sampleMethod",
                )?;
            }

            // Hints on "tab"
            {
                session.send_tab_wait_completion_expect_str("Counter", "Agent")?;
                session.kill_line()?;

                session.send_tab_list_wait_completion_expect_regex(
                    "CounterAgent.",
                    "get .* getPhantom ",
                )?;
                session.kill_line()?;

                session.send_tab_wait_completion_expect_str("CounterAgent.g", "et")?;
                session.kill_line()?;

                session.send_tab_list_wait_completion_expect_regex(
                    "CounterAgent.get",
                    "get .* getPhantom",
                )?;
                session.kill_line()?;

                session.send_tab_wait_completion_expect_str("CounterAgent.get(", "\"?\"")?;
                session.kill_line()?;

                session.send_tab_list_wait_completion_expect_regex(
                    "(await CounterAgent.get(\"xyz\")).",
                    "increment",
                )?;
                session.kill_line()?;

                session.send_tab_list_wait_completion_expect_regex(
                    "CounterAgent.get(\"xyz\").then(x => x.",
                    "increment",
                )?;
                session.kill_line()?;

                session.send_tab_wait_completion_expect_str("Sample", "Agent")?;
                session.kill_line()?;

                session.send_tab_list_wait_completion_expect_regex(
                    "(await SampleAgent.get(\"xyz\", \"eu\", \"fast\", { a: 1, b: \"x\" })).",
                    "sampleMethod",
                )?;
                session.kill_line()?;

                session.send_tab_list_wait_completion_expect_regex(
                    "SampleAgent.get(\"xyz\", \"eu\", \"fast\", { a: 1, b: \"x\" }).then(x => x.",
                    "sampleMethod",
                )?;
                session.kill_line()?;
            }

            Ok(())
        },
    )
    .await;
}

#[test]
#[timeout("5 minutes")]
async fn ts_repl_foreground_cli_terminal_control(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "test-ts-repl-foreground-cli";

    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    ctx.cli_interactive_repl_test(
        [cmd::REPL, flag::LANGUAGE, "ts", "--disable-stream"],
        move |session| {
            session.set_expect_timeout(Some(Duration::from_secs(300)));
            session.expect_regex(r"golem-ts-repl\[[^\]]+\]\[[^\]]+\]>")?;

            session.set_expect_timeout(Some(Duration::from_secs(120)));
            session.send_line_and_expect_str(
                r#"await CounterAgent.get("x").then(_ => "AGENT_CREATED_1")"#,
                "AGENT_CREATED_1",
            )?;
            session.expect_regex(r"golem-ts-repl\[[^\]]+\]\[[^\]]+\]>")?;

            session.send_line_and_expect_regex(
                ".deploy --reset",
                r"Deleting [0-9]+ agents\(s\), do you want to continue",
            )?;
            session.send_line("y")?;
            session.expect_str("Reloading TypeScript REPL")?;
            session.expect_regex(r"golem-ts-repl\[[^\]]+\]\[[^\]]+\]>")?;

            session.send_line_and_expect_str(
                r#"await CounterAgent.get("x").then(_ => "AGENT_CREATED_2")"#,
                "AGENT_CREATED_2",
            )?;
            session.expect_regex(r"golem-ts-repl\[[^\]]+\]\[[^\]]+\]>")?;

            session.send_line_and_expect_regex(
                ".deploy --reset",
                r"Deleting [0-9]+ agents\(s\), do you want to continue",
            )?;
            session.send_ctrl_c()?;
            session.expect_str("Operation was interrupted by the user")?;
            session.expect_regex(r"golem-ts-repl\[[^\]]+\]\[[^\]]+\]>")?;

            session
                .send_line_and_expect_regex(".agent-list --refresh", r"CounterA|Agent|Component")?;
            std::thread::sleep(Duration::from_secs(2));
            session.send_ctrl_c()?;
            session.expect_regex(r"golem-ts-repl\[[^\]]+\]\[[^\]]+\]>")?;

            session.send_line(".exit")?;
            session.expect_eof()?;

            Ok(())
        },
    )
    .await;
}

#[test]
async fn basic_ifs_deploy(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "test-app-name";

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-name

            environments:
              local:
                server: local
                componentPresets: debug
              cloud:
                server: cloud
                componentPresets: release

            components:
              test-app-name:rust-main:
                templates: rust
                presets:
                  debug:
                    files:
                    - sourcePath: Cargo.toml
                      targetPath: /Cargo.toml
                      permissions: read-only
                    - sourcePath: src/lib.rs
                      targetPath: /src/lib.rs
                      permissions: read-write

        ", MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    ctx.start_server().await;

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains_ordered([
        "+components:",
        "+  test-app-name:rust-main:",
        "+    agents:",
        "+      CounterAgent:",
        "+        files:",
        "+          /Cargo.toml:",
        "+            permissions: readonly",
        "+            hash:",
        "+          /src/lib.rs:",
        "+            permissions: read-write",
        "+            hash:",
        "Planning",
        "- create component test-app-name:rust-main",
    ]));

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-name

            environments:
              local:
                server: local
                componentPresets: debug
              cloud:
                server: cloud
                componentPresets: release

            components:
              test-app-name:rust-main:
                templates: rust
                presets:
                  debug:
                    files:
                    - sourcePath: Cargo.toml
                      targetPath: /Cargo2.toml
                      permissions: read-only
                    - sourcePath: src/lib.rs
                      targetPath: /src/lib.rs
                      permissions: read-only

        ", MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains_ordered([
        "  Planning ",
        "      Component changes:",
        "        - update component test-app-name:rust-main, changes:",
        "          - provision configs",
        "            - update agent type CounterAgent:",
        "              - files",
        "                - remove /Cargo.toml",
        "                - add /Cargo2.toml",
        "                - update /src/lib.rs (permissions)",
    ]));

    assert!(outputs.stdout_contains_ordered([
        "  Diffing ",
        "      @@ -8,13 +8,13 @@",
        "               mode: Durable",
        "               snapshotting:",
        "                 type: Disabled",
        "               files:",
        "      -          /Cargo.toml:",
        "      +          /Cargo2.toml:",
        "                   permissions: readonly",
        "                   hash:",
        "                 /src/lib.rs:",
        "      -            permissions: read-write",
        "      +            permissions: readonly",
        "                   hash:",
    ]));

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("Deployment: no changes required [UP-TO-DATE]"));
}

#[test]
async fn deploy_reset_allows_incompatible_config_and_secret_changes(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "test-app-reset-incompatible";

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);
    ctx.start_server().await;

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("counter-agent.ts")),
        indoc! {
            r#"
            import { z } from 'zod';
            import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

            export const CounterAgent = defineAgent({
                name: 'CounterAgent',
                id: { name: z.string() },
                config: {
                    value: z.number(),
                },
                methods: {
                    increment: method({
                        input: {},
                        returns: z.number(),
                        promptHint: 'Increase the count by the configured amount',
                        description: 'Increases the count and returns the new value',
                    }),
                },
            });

            export const CounterAgentImpl = CounterAgent.implement({
                init: () => ({ count: 0 }),
                methods: {
                    increment() {
                        this.count += this.config.value;
                        return this.count;
                    },
                },
            });
            "#
        },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {
            r#"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-reset-incompatible

            environments:
              local:
                server: local

            components:
              test-app-reset-incompatible:ts-main:
                templates: ts

            agents:
              CounterAgent:
                config:
                  value: 1
            "#,
            MANIFEST_VERSION = versions::sdk::MANIFEST
        },
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("counter-agent.ts")),
        indoc! {
            r#"
            import { z } from 'zod';
            import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

            export const CounterAgent = defineAgent({
                name: 'CounterAgent',
                id: { name: z.string() },
                config: {
                    value: z.boolean(),
                },
                methods: {
                    increment: method({
                        input: {},
                        returns: z.number(),
                        promptHint: 'Increase the count based on the configured boolean',
                        description: 'Increases the count and returns the new value',
                    }),
                },
            });

            export const CounterAgentImpl = CounterAgent.implement({
                init: () => ({ count: 0 }),
                methods: {
                    increment() {
                        this.count += this.config.value ? 1 : 0;
                        return this.count;
                    },
                },
            });
            "#
        },
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(!outputs.success_or_dump());
    assert!(outputs.stdout_contains("Old config value for agent CounterAgent at config key value is no longer valid due to an updated agent."));

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES, flag::RESET]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("Reset fallback"));

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {
            r#"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-reset-incompatible

            environments:
              local:
                server: local

            components:
              test-app-reset-incompatible:ts-main:
                templates: ts

            agents:
              CounterAgent:
                config:
                  value: true
            secretDefaults:
              local:
                secret: first
                apiKey: stable
            "#,
            MANIFEST_VERSION = versions::sdk::MANIFEST
        },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("counter-agent.ts")),
        indoc! {
            r#"
            import { z } from 'zod';
            import { defineAgent, method, s } from '@golemcloud/golem-ts-sdk';

            export const CounterAgent = defineAgent({
                name: 'CounterAgent',
                id: { name: z.string() },
                config: {
                    value: z.boolean(),
                    secret: s.secret(z.string()),
                    apiKey: s.secret(z.string()),
                },
                methods: {
                    increment: method({
                        input: {},
                        returns: z.number(),
                        promptHint: 'Increase the count using the configured secret',
                        description: 'Increases the count and returns the new value',
                    }),
                },
            });

            export const CounterAgentImpl = CounterAgent.implement({
                init: () => ({ count: 0 }),
                methods: {
                    increment() {
                        this.count += this.config.value ? this.config.secret.get().length : 0;
                        return this.count;
                    },
                },
            });
            "#
        },
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    // apiKey keeps its compatible type and value, so its default must not be resolved,
    // not even when the incompatible secret gets replaced.
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {
            r#"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-reset-incompatible

            environments:
              local:
                server: local

            components:
              test-app-reset-incompatible:ts-main:
                templates: ts

            agents:
              CounterAgent:
                config:
                  value: true
            secretDefaults:
              local:
                secret: 42
                apiKey: "{{{{ GOLEM_TEST_RESET_UNSET_API_KEY }}}}"
            "#,
            MANIFEST_VERSION = versions::sdk::MANIFEST
        },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("counter-agent.ts")),
        indoc! {
            r#"
            import { z } from 'zod';
            import { defineAgent, method, s } from '@golemcloud/golem-ts-sdk';

            export const CounterAgent = defineAgent({
                name: 'CounterAgent',
                id: { name: z.string() },
                config: {
                    value: z.boolean(),
                    secret: s.secret(z.number()),
                    apiKey: s.secret(z.string()),
                },
                methods: {
                    increment: method({
                        input: {},
                        returns: z.number(),
                        promptHint: 'Increase the count using the configured numeric secret',
                        description: 'Increases the count and returns the new value',
                    }),
                },
            });

            export const CounterAgentImpl = CounterAgent.implement({
                init: () => ({ count: 0 }),
                methods: {
                    increment() {
                        this.count += this.config.value ? this.config.secret.get() : 0;
                        return this.count;
                    },
                },
            });
            "#
        },
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(!outputs.success_or_dump());
    assert!(outputs.stdout_contains("AGENT_SECRET_NOT_COMPATIBLE: Agent secret at path secret is not compatible with existing secret in the environment."));

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES, flag::RESET]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("Reset fallback"));
}

#[test]
async fn component_level_ifs_with_multiple_agents_deploys(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "test-app-component-level-ifs";

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("counter-agent.ts")),
        indoc! {
            r#"
            import { z } from 'zod';
            import { defineAgent, method } from '@golemcloud/golem-ts-sdk';
            import { readFileSync } from 'node:fs';

            export const CounterAgent = defineAgent({
                name: 'CounterAgent',
                id: { name: z.string() },
                methods: {
                    increment: method({ input: {}, returns: z.number() }),
                    readFile: method({ input: { path: z.string() }, returns: z.string() }),
                },
            });

            export const CounterAgentImpl = CounterAgent.implement({
                init: () => ({}),
                methods: {
                    increment() {
                        return 1;
                    },
                    readFile({ path }) {
                        return readFileSync(path, 'utf8');
                    },
                },
            });
            "#
        },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("sample-agent.ts")),
        indoc! {
            r#"
            import { z } from 'zod';
            import { defineAgent, method } from '@golemcloud/golem-ts-sdk';
            import { readFileSync } from 'node:fs';

            export const SampleAgent = defineAgent({
                name: 'SampleAgent',
                id: { name: z.string() },
                methods: {
                    sampleMethod: method({ input: {}, returns: z.number() }),
                    readFile: method({ input: { path: z.string() }, returns: z.string() }),
                },
            });

            export const SampleAgentImpl = SampleAgent.implement({
                init: () => ({}),
                methods: {
                    sampleMethod() {
                        return 1;
                    },
                    readFile({ path }) {
                        return readFileSync(path, 'utf8');
                    },
                },
            });
            "#
        },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("main.ts")),
        indoc! {
            r#"
            export const SHARED_IFS_MARKER = 'ifs-multi-agent-marker';
            import './counter-agent.js';
            import './sample-agent.js';
            "#
        },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-component-level-ifs

            environments:
              local:
                server: local
                componentPresets: debug

            components:
              test-app-component-level-ifs:ts-main:
                templates: ts
                presets:
                  debug:
                    files:
                    - sourcePath: src/main.ts
                      targetPath: /main.ts
                      permissions: read-only
        ", MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    ctx.start_server().await;

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stderr_contains("Found duplicated IFS targets"));
    assert!(outputs.stdout_contains("CounterAgent:"));
    assert!(outputs.stdout_contains("SampleAgent:"));
    assert!(outputs.stdout_contains("/main.ts:"));

    let counter_read_main = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "CounterAgent(\"counter-1\")",
            "readFile",
            "\"/main.ts\"",
        ])
        .await;
    assert!(counter_read_main.success_or_dump());
    assert!(counter_read_main.stdout_contains("SHARED_IFS_MARKER"));
    assert!(counter_read_main.stdout_contains("ifs-multi-agent-marker"));

    let sample_read_main = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "SampleAgent(\"sample-1\")",
            "readFile",
            "\"/main.ts\"",
        ])
        .await;
    assert!(sample_read_main.success_or_dump());
    assert!(sample_read_main.stdout_contains("SHARED_IFS_MARKER"));
    assert!(sample_read_main.stdout_contains("ifs-multi-agent-marker"));

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-component-level-ifs

            environments:
              local:
                server: local

            components:
              test-app-component-level-ifs:ts-main:
                templates: ts

            agents:
              CounterAgent:
                files:
                - sourcePath: src/main.ts
                  targetPath: /counter-main.ts
                  permissions: read-only
              SampleAgent:
                files:
                - sourcePath: src/main.ts
                  targetPath: /sample-main.ts
                  permissions: read-only
        ", MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stderr_contains("Found duplicated IFS targets"));
    assert!(outputs.stdout_contains("/counter-main.ts:"));
    assert!(outputs.stdout_contains("/sample-main.ts:"));

    let counter_read_agent_target = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "CounterAgent(\"counter-2\")",
            "readFile",
            "\"/counter-main.ts\"",
        ])
        .await;
    assert!(counter_read_agent_target.success_or_dump());
    assert!(counter_read_agent_target.stdout_contains("SHARED_IFS_MARKER"));
    assert!(counter_read_agent_target.stdout_contains("ifs-multi-agent-marker"));

    let sample_read_agent_target = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "SampleAgent(\"sample-2\")",
            "readFile",
            "\"/sample-main.ts\"",
        ])
        .await;
    assert!(sample_read_agent_target.success_or_dump());
    assert!(sample_read_agent_target.stdout_contains("SHARED_IFS_MARKER"));
    assert!(sample_read_agent_target.stdout_contains("ifs-multi-agent-marker"));

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-component-level-ifs

            environments:
              local:
                server: local

            components:
              test-app-component-level-ifs:ts-main:
                templates: ts

            agents:
              CounterAgent:
                files:
                - sourcePath: src/main.ts
                  targetPath: /shared.ts
                  permissions: read-only
              SampleAgent:
                files:
                - sourcePath: src/sample-agent.ts
                  targetPath: /shared.ts
                  permissions: read-only
        ", MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stderr_contains("Found duplicated IFS targets"));
    assert!(outputs.stdout_contains("/shared.ts:"));

    let counter_read_shared = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "CounterAgent(\"counter-3\")",
            "readFile",
            "\"/shared.ts\"",
        ])
        .await;
    assert!(counter_read_shared.success_or_dump());
    assert!(counter_read_shared.stdout_contains("SHARED_IFS_MARKER"));

    let sample_read_shared = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "SampleAgent(\"sample-3\")",
            "readFile",
            "\"/shared.ts\"",
        ])
        .await;
    assert!(sample_read_shared.success_or_dump());
    assert!(sample_read_shared.stdout_contains("export const SampleAgent = defineAgent"));
}

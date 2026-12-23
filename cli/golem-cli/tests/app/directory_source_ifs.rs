use crate::Tracing;
use crate::app::{TestContext, cmd, flag};

use golem_cli::fs;
use golem_cli::versions;
use indoc::{formatdoc, indoc};
use std::path::Path;
use test_r::{inherit_test_dep, test};

inherit_test_dep!(Tracing);

async fn planned_upload_sizes(ctx: &TestContext) -> serde_json::Value {
    let output = ctx.cli([cmd::DEPLOY, "--plan", flag::FORMAT, "json"]).await;
    assert!(output.success_or_dump());
    output
        .stdout_json::<serde_json::Value>()
        .into_iter()
        .find(|document| document["$type"] == "deploy.plan")
        .expect("expected deploy.plan")["uploadSizes"]
        .clone()
}

#[test]
async fn directory_source_ifs_deploys_and_updates_for_ts_agent_workspace(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "test-app-directory-source-ifs";

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    std::fs::remove_file(ctx.cwd_path_join(Path::new("src").join("counter-agent.ts"))).unwrap();

    fs::create_dir_all(ctx.cwd_path_join(Path::new("scratch").join("workspace"))).unwrap();
    fs::write_str(
        ctx.cwd_path_join(Path::new("scratch").join("workspace").join(".keep")),
        "seed\n",
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join(Path::new("scratch").join("workspace").join("nested.txt")),
        "nested seed\n",
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join(Path::new("scratch").join("workspace").join("removed.txt")),
        "removed seed\n",
    )
    .unwrap();
    fs::create_dir_all(ctx.cwd_path_join(Path::new("scratch").join("component"))).unwrap();
    fs::write_str(
        ctx.cwd_path_join(Path::new("scratch").join("component").join("nested.txt")),
        "component seed\n",
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("ifs-probe-agent.ts")),
        indoc! {
            r#"
            import { z } from 'zod';
            import { defineAgent, method } from '@golemcloud/golem-ts-sdk';
            import * as fs from 'node:fs';

            export const IfsProbeAgent = defineAgent({
                name: 'IfsProbeAgent',
                id: { name: z.string() },
                methods: {
                    probe: method({ input: {}, returns: z.string() }),
                },
            });

            export const IfsProbeAgentImpl = IfsProbeAgent.implement({
                init: () => ({}),
                methods: {
                    probe() {
                        fs.mkdirSync('/workspace/generated', { recursive: true });
                        fs.writeFileSync('/workspace/generated/output.txt', 'generated', 'utf8');

                        return JSON.stringify({
                            keep: fs.readFileSync('/workspace/.keep', 'utf8'),
                            nested: fs.readFileSync('/workspace/nested.txt', 'utf8'),
                            added: fs.existsSync('/workspace/added.txt') ? fs.readFileSync('/workspace/added.txt', 'utf8') : null,
                            removedExists: fs.existsSync('/workspace/removed.txt'),
                            generated: fs.readFileSync('/workspace/generated/output.txt', 'utf8'),
                        });
                    },
                },
            });

            export const SecondIfsProbeAgent = defineAgent({
                name: 'SecondIfsProbeAgent',
                id: { name: z.string() },
                methods: {
                    probe: method({ input: {}, returns: z.string() }),
                },
            });

            export const SecondIfsProbeAgentImpl = SecondIfsProbeAgent.implement({
                init: () => ({}),
                methods: {
                    probe() {
                        fs.mkdirSync('/workspace/generated', { recursive: true });
                        fs.writeFileSync('/workspace/generated/second-output.txt', 'second-generated', 'utf8');

                        return JSON.stringify({
                            keep: fs.readFileSync('/workspace/.keep', 'utf8'),
                            nested: fs.readFileSync('/workspace/nested.txt', 'utf8'),
                            added: fs.existsSync('/workspace/added.txt') ? fs.readFileSync('/workspace/added.txt', 'utf8') : null,
                            removedExists: fs.existsSync('/workspace/removed.txt'),
                            generated: fs.readFileSync('/workspace/generated/second-output.txt', 'utf8'),
                        });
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
            import './ifs-probe-agent.js';
            "#
        },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-directory-source-ifs
            includes: [nested/agents.yaml]

            environments:
              local:
                server: local
                tools:
                  defaults: []

            components:
              test-app-directory-source-ifs:ts-main:
                templates: ts
                files:
                - sourcePath: ./scratch/component
                  targetPath: /component-workspace
                  permissions: read-only
        ", MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();
    fs::create_dir_all(ctx.cwd_path_join("nested")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("nested/agents.yaml"),
        formatdoc! {"
        manifestVersion: {MANIFEST_VERSION}
        agents:
          IfsProbeAgent:
            files:
            - sourcePath: ../scratch/workspace/.keep
              targetPath: /workspace/.keep
              permissions: read-write
            - sourcePath: same.txt
              targetPath: /declaring.txt
            presets:
              app-env:local:
                files:
                - sourcePath: environment.txt
                  targetPath: /environment.txt
    ", MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("nested/same.txt"),
        "agent declaration bytes\n",
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("nested/environment.txt"),
        "environment declaration bytes\n",
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("same.txt"),
        "wrong component-directory bytes\n",
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("environment.txt"),
        "wrong environment-directory bytes\n",
    )
    .unwrap();

    ctx.start_server().await;

    let sizes = planned_upload_sizes(&ctx).await;
    let wasm_bytes = sizes["components"]["test-app-directory-source-ifs:ts-main"]["wasmBytes"]
        .as_u64()
        .unwrap();
    assert!(wasm_bytes > 0);
    let file_bytes = "component seed\n".len()
        + "seed\n".len()
        + "agent declaration bytes\n".len()
        + "environment declaration bytes\n".len();
    assert_eq!(
        sizes["components"]["test-app-directory-source-ifs:ts-main"]["fileBytes"],
        file_bytes
    );
    assert_eq!(sizes["totalBytes"], wasm_bytes + file_bytes as u64);

    for (probe, remove_decoys) in [("with-decoys", false), ("without-decoys", true)] {
        if remove_decoys {
            std::fs::remove_file(ctx.cwd_path_join("same.txt")).unwrap();
            std::fs::remove_file(ctx.cwd_path_join("environment.txt")).unwrap();
        }
        let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
        assert!(outputs.success_or_dump());
        if !remove_decoys {
            assert!(outputs.stdout_contains("/component-workspace/nested.txt:"));
            assert!(outputs.stdout_contains("/workspace/.keep:"));
            assert!(
                outputs
                    .stdout_contains(format!("Wasm {wasm_bytes} bytes, Files {file_bytes} bytes"))
            );
            assert!(
                outputs.stdout_contains(format!("Total: {} bytes", wasm_bytes + file_bytes as u64))
            );
        }
        let agent = format!("IfsProbeAgent(\"{probe}\")");
        assert!(
            ctx.cli([flag::YES, cmd::AGENT, cmd::CREATE, &agent, "--keyed"])
                .await
                .success_or_dump()
        );
        for (path, bytes) in [
            ("/component-workspace/nested.txt", "component seed\n"),
            ("/workspace/.keep", "seed\n"),
            ("/declaring.txt", "agent declaration bytes\n"),
            ("/environment.txt", "environment declaration bytes\n"),
        ] {
            let download = tempfile::tempdir().unwrap();
            let destination = download.path().join("contents");
            let output = ctx
                .cli([
                    cmd::AGENT,
                    "file-contents",
                    &agent,
                    path,
                    "--output",
                    destination.to_str().unwrap(),
                ])
                .await;
            assert!(output.success_or_dump());
            assert_eq!(
                fs::read(&destination).unwrap(),
                bytes.as_bytes(),
                "{probe}: {path}"
            );
        }
    }

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-directory-source-ifs

            environments:
              local:
                server: local
                tools:
                  defaults: []

            components:
              test-app-directory-source-ifs:ts-main:
                templates: ts

            agents:
              IfsProbeAgent:
                files:
                - sourcePath: ./scratch/workspace
                  targetPath: /workspace
                  permissions: read-write
        ", MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("/workspace/nested.txt:"));

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "IfsProbeAgent(\"directory-source\")",
            "probe",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("keep"));
    assert!(outputs.stdout_contains("seed"));
    assert!(outputs.stdout_contains("nested"));
    assert!(outputs.stdout_contains("nested seed"));
    assert!(outputs.stdout_contains("generated"));

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            "files",
            "IfsProbeAgent(\"directory-source\")",
            "/workspace",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains_row_with_cells(&[".keep", "file", "rw"]));
    assert!(outputs.stdout_contains_row_with_cells(&["nested.txt", "file", "rw"]));
    assert!(outputs.stdout_contains_row_with_cells(&["generated", "directory"]));

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-directory-source-ifs

            environments:
              local:
                server: local
                tools:
                  defaults: []

            components:
              test-app-directory-source-ifs:ts-main:
                templates: ts

            agents:
              IfsProbeAgent:
                files:
                - sourcePath: ./scratch/workspace
                  targetPath: /workspace
                  permissions: read-write
              SecondIfsProbeAgent:
                files:
                - sourcePath: ./scratch/workspace
                  targetPath: /workspace
                  permissions: read-write
        ", MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("SecondIfsProbeAgent"));
    assert!(outputs.stdout_contains("/workspace/.keep:"));
    assert!(outputs.stdout_contains("/workspace/nested.txt:"));

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "SecondIfsProbeAgent(\"directory-source\")",
            "probe",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("keep"));
    assert!(outputs.stdout_contains("seed"));
    assert!(outputs.stdout_contains("nested"));
    assert!(outputs.stdout_contains("nested seed"));
    assert!(outputs.stdout_contains("second-generated"));

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            "files",
            "SecondIfsProbeAgent(\"directory-source\")",
            "/workspace",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains_row_with_cells(&[".keep", "file", "rw"]));
    assert!(outputs.stdout_contains_row_with_cells(&["nested.txt", "file", "rw"]));
    assert!(outputs.stdout_contains_row_with_cells(&["generated", "directory"]));

    fs::write_str(
        ctx.cwd_path_join(Path::new("scratch").join("workspace").join("nested.txt")),
        "updated nested seed\n",
    )
    .unwrap();

    let sizes = planned_upload_sizes(&ctx).await;
    assert_eq!(
        sizes["components"]["test-app-directory-source-ifs:ts-main"],
        serde_json::json!({"wasmBytes": 0, "fileBytes": 20})
    );
    assert_eq!(sizes["totalBytes"], 20);
    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    for agent in ["IfsProbeAgent", "SecondIfsProbeAgent"] {
        let outputs = ctx
            .cli([
                flag::YES,
                cmd::AGENT,
                cmd::INVOKE,
                &format!("{agent}(\"updated-content\")"),
                "probe",
            ])
            .await;
        assert!(outputs.success_or_dump());
        assert!(outputs.stdout_contains("updated nested seed"));
        assert!(outputs.stdout_contains("removedExists"));
        assert!(outputs.stdout_contains("true"));
    }

    fs::write_str(
        ctx.cwd_path_join(Path::new("scratch").join("workspace").join("added.txt")),
        "added seed\n",
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "IfsProbeAgent(\"added-file\")",
            "probe",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("added seed"));

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            "files",
            "IfsProbeAgent(\"added-file\")",
            "/workspace",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains_row_with_cells(&["added.txt", "file", "rw"]));

    std::fs::remove_file(
        ctx.cwd_path_join(Path::new("scratch").join("workspace").join("removed.txt")),
    )
    .unwrap();

    let sizes = planned_upload_sizes(&ctx).await;
    assert_eq!(sizes["components"], serde_json::json!({}));
    assert_eq!(sizes["totalBytes"], 0);
    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "IfsProbeAgent(\"removed-file\")",
            "probe",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("removedExists"));
    assert!(outputs.stdout_contains("false"));

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            "files",
            "IfsProbeAgent(\"removed-file\")",
            "/workspace",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stdout_contains("removed.txt"));

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-directory-source-ifs

            environments:
              local:
                server: local
                tools:
                  defaults: []

            components:
              test-app-directory-source-ifs:ts-main:
                templates: ts

            agents:
              IfsProbeAgent:
                files:
                - sourcePath: ./scratch/workspace
                  targetPath: /workspace
                  permissions: read-only
              SecondIfsProbeAgent:
                files:
                - sourcePath: ./scratch/workspace
                  targetPath: /workspace
                  permissions: read-write
        ", MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let sizes = planned_upload_sizes(&ctx).await;
    assert_eq!(sizes["components"], serde_json::json!({}));
    assert_eq!(sizes["totalBytes"], 0);
    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::CREATE,
            "IfsProbeAgent(\"readonly-directory\")",
            "--keyed",
        ])
        .await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            "files",
            "IfsProbeAgent(\"readonly-directory\")",
            "/workspace",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains_row_with_cells(&[".keep", "file", "ro"]));
    assert!(outputs.stdout_contains_row_with_cells(&["nested.txt", "file", "ro"]));
    assert!(outputs.stdout_contains_row_with_cells(&["added.txt", "file", "ro"]));
}

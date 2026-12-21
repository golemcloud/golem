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

use golem_cli::model::app::ApplicationSourceMode;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use test_r::test;

struct WorkingDirectoryGuard {
    original: PathBuf,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

impl WorkingDirectoryGuard {
    async fn acquire() -> Self {
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let lock = LOCK.lock().await;
        Self {
            original: std::env::current_dir().unwrap(),
            _lock: lock,
        }
    }
}

impl Drop for WorkingDirectoryGuard {
    fn drop(&mut self) {
        std::env::set_current_dir(&self.original).unwrap();
    }
}

fn cli_command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_golem-cli"))
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    if !root.exists() {
        return files;
    }
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let entry = entry.unwrap();
        let relative = entry.path().strip_prefix(root).unwrap().to_path_buf();
        let content = if entry.file_type().is_symlink() {
            std::fs::read_link(entry.path())
                .unwrap()
                .to_string_lossy()
                .as_bytes()
                .to_vec()
        } else if entry.file_type().is_file() {
            std::fs::read(entry.path()).unwrap()
        } else {
            Vec::new()
        };
        files.insert(relative, content);
    }
    // Operation ownership leaves a stable lock, not a build output.
    let lock_paths: Vec<_> = files
        .keys()
        .filter(|path| path.ends_with("golem-temp/operation.lock"))
        .cloned()
        .collect();
    for lock_path in lock_paths {
        files.remove(&lock_path);
        let directory = lock_path.parent().unwrap();
        if !files
            .keys()
            .any(|path| path.starts_with(directory) && path != directory)
        {
            files.remove(directory);
        }
    }
    files
}

#[cfg(target_os = "linux")]
#[test]
fn cold_go_toolchain_check_is_read_only_and_build_prepares_it() {
    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("golem.yaml"),
        "manifestVersion: 2.0.0\napp: cold-go\ncomponentTemplates:\n  local-go:\n    guestLanguage: go\nenvironments:\n  local:\n    server: local\ncomponents:\n  app:main:\n    templates: local-go\n    componentWasm: component.wasm\n    build:\n      - command: go version\n      - command: node build.cjs\n").unwrap();
    std::fs::write(
        project.path().join("build.cjs"),
        "require('node:fs').copyFileSync('seed.wasm', 'component.wasm');",
    )
    .unwrap();
    let seed = wat::parse_str(include_str!(
        "../../../test-components/size-analysis/retention.wat"
    ))
    .unwrap();
    std::fs::write(project.path().join("seed.wasm"), &seed).unwrap();
    let command = || {
        let mut command = cli_command();
        command
            .current_dir(project.path())
            .env_remove("GOLEM_GO_TOOLCHAIN")
            .env("XDG_CACHE_HOME", cache.path())
            .env("GOLEM_WASM_RPC_OFFLINE", "false")
            .arg("--config-dir")
            .arg(config.path());
        command
    };
    let before = snapshot(project.path());
    for yes in [false, true] {
        for offline in [false, true] {
            for _ in 0..2 {
                let mut command = command();
                if yes {
                    command.arg("--yes");
                }
                command.args(["build", "--step", "check"]);
                if offline {
                    command.env("GOLEM_WASM_RPC_OFFLINE", "true");
                }
                let output = command.output().unwrap();
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(output.status.success(), !offline, "{text}");
                if offline {
                    assert!(text.contains("offline mode is enabled"), "{text}");
                }
                assert_eq!(snapshot(project.path()), before, "{text}");
                assert_eq!(
                    snapshot(cache.path()),
                    BTreeMap::from([(PathBuf::new(), Vec::new())]),
                    "check must not install a toolchain: {text}"
                );
            }
        }
    }
    let refused = command()
        .env("GOLEM_WASM_RPC_OFFLINE", "true")
        .args(["--yes", "build", "--step", "build"])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(!refused.status.success(), "{text}");
    assert!(text.contains("offline mode is enabled"), "{text}");
    assert_eq!(snapshot(project.path()), before, "{text}");
    assert_eq!(
        snapshot(cache.path()),
        BTreeMap::from([(PathBuf::new(), Vec::new())])
    );

    for offline in [false, true] {
        let mut command = command();
        command.args(["--yes", "build", "--step", "build"]);
        if offline {
            command.env("GOLEM_WASM_RPC_OFFLINE", "true");
        }
        let output = command.output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{text}");
        let release = golem_cli::versions::go_toolchain::TAG
            .split('-')
            .next()
            .unwrap();
        assert!(text.contains(&format!("go version {release}")), "{text}");
        assert_eq!(
            std::fs::read(project.path().join("component.wasm")).unwrap(),
            seed
        );
        assert_eq!(text.contains("Installing"), !offline, "{text}");
    }
}

#[test]
fn build_check_upgrades_manifests_only_after_confirmation() {
    for version in ["1.5.0", "1.6.0"] {
        let project = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("golem.yaml"),
            format!("manifestVersion: {version}\napp: check-upgrade\nincludes: [included.yaml]\nenvironments:\n  local:\n    default: true\n    server: local\ncomponents:\n  app:main:\n    componentWasm: component.wasm\n    outputWasm: staged.wasm\n")).unwrap();
        std::fs::write(
            project.path().join("included.yaml"),
            "componentTemplates:\n  shared:\n    outputWasm: inherited.wasm\n",
        )
        .unwrap();
        let artifact = wat::parse_str("(component)").unwrap();
        std::fs::write(project.path().join("component.wasm"), &artifact).unwrap();
        let before = snapshot(project.path());
        let command = || {
            let mut command = cli_command();
            command
                .current_dir(project.path())
                .arg("--config-dir")
                .arg(config.path());
            command
        };
        let unconfirmed = command()
            .args(["build", "--step", "check"])
            .output()
            .unwrap();
        assert!(!unconfirmed.status.success());
        assert!(
            String::from_utf8_lossy(&unconfirmed.stderr)
                .contains("This action requires confirmation")
        );
        assert_eq!(snapshot(project.path()), before);

        let output = command()
            .args(["--yes", "build", "--step", "check"])
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{text}");
        assert!(text.contains("Applying"), "{text}");
        assert!(!text.contains("checked host build stages"), "{text}");
        for path in ["golem.yaml", "included.yaml"] {
            let source = std::fs::read_to_string(project.path().join(path)).unwrap();
            let manifest: serde_yaml::Value = serde_yaml::from_str(&source).unwrap();
            assert_eq!(manifest["manifestVersion"], "2.0.0");
            assert!(!source.contains("outputWasm"));
        }
        assert_eq!(
            std::fs::read(project.path().join("component.wasm")).unwrap(),
            artifact
        );
        assert!(!project.path().join("staged.wasm").exists());
        assert!(!project.path().join("inherited.wasm").exists());

        let migrated = snapshot(project.path());
        let repeated = command()
            .args(["build", "--step", "check"])
            .output()
            .unwrap();
        assert!(
            repeated.status.success(),
            "{}",
            String::from_utf8_lossy(&repeated.stderr)
        );
        assert_eq!(snapshot(project.path()), migrated);
        assert!(!String::from_utf8_lossy(&repeated.stderr).contains("Applying"));

        let build = cli_command()
            .current_dir(project.path())
            .arg("--config-dir")
            .arg(config.path())
            .args(["--yes", "build", "--step", "build"])
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "ordinary confirmed builds still upgrade: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let manifest = std::fs::read_to_string(project.path().join("golem.yaml")).unwrap();
        assert!(manifest.contains("manifestVersion: 2.0.0"));
        assert!(!manifest.contains("outputWasm"));
        assert_eq!(
            std::fs::read(project.path().join("component.wasm")).unwrap(),
            artifact
        );
    }
}

#[test]
fn authorized_preparation_is_persisted_before_a_failing_build_recipe() {
    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("golem.yaml"),
        "manifestVersion: 1.6.0\napp: preparation-boundary\nenvironments:\n  local:\n    server: local\ncomponents:\n  app:main:\n    componentWasm: component.wasm\n    outputWasm: obsolete.wasm\n    build:\n      - command: node inspect-prepared.cjs\n").unwrap();
    std::fs::write(
        project.path().join("inspect-prepared.cjs"),
        r#"
const fs = require('node:fs');
const manifest = fs.readFileSync('golem.yaml', 'utf8');
if (!manifest.includes('manifestVersion: 2.0.0') || manifest.includes('outputWasm')) {
    throw new Error('recipe received unprepared project files');
}
fs.writeFileSync('observed.yaml', manifest);
throw new Error('expected failure after preparation');
"#,
    )
    .unwrap();
    let output = cli_command()
        .current_dir(project.path())
        .arg("--config-dir")
        .arg(config.path())
        .args(["--yes", "build", "--step", "build"])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("expected failure after preparation"),
        "{text}"
    );
    let persisted = std::fs::read(project.path().join("golem.yaml")).unwrap();
    assert_eq!(
        std::fs::read(project.path().join("observed.yaml")).unwrap(),
        persisted
    );
    assert!(
        String::from_utf8(persisted)
            .unwrap()
            .contains("manifestVersion: 2.0.0")
    );
    assert!(!project.path().join("component.wasm").exists());
}

#[test]
fn checks_prepare_stale_commons_once_even_when_requirements_fail() {
    use golem_cli::app::build::task_result_marker::TaskResult;
    use golem_cli::app::template::AppTemplateRepo;
    use golem_cli::model::app::Application;
    use golem_cli::model::language::GuestLanguage;
    use golem_common::base_model::application::ApplicationName;

    let template = AppTemplateRepo::get(false)
        .unwrap()
        .common_on_demand_template(GuestLanguage::Rust)
        .unwrap()
        .as_ref()
        .unwrap();
    for yes in [false, true] {
        for (invalid, step) in [(false, "check"), (true, "check"), (true, "build")] {
            let project = tempfile::tempdir().unwrap();
            let config = tempfile::tempdir().unwrap();
            let command = if invalid {
                "\"unterminated"
            } else {
                "cargo build --target wasm32-wasip2"
            };
            std::fs::write(project.path().join("golem.yaml"), format!(
                "manifestVersion: 2.0.0\napp: stale-common\nenvironments:\n  local:\n    server: local\ncomponents:\n  app:main:\n    templates: rust\n    presets:\n      debug:\n        build:\n          - command: '{command}'\n"
            )).unwrap();
            std::fs::write(
                project.path().join("Cargo.toml"),
                "[package]\nname = \"stale-common\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
            )
            .unwrap();
            let target = project
                .path()
                .join(Application::on_demand_common_dir_for_language(
                    GuestLanguage::Rust,
                ));
            template
                .generate(
                    &ApplicationName("stale-common".into()),
                    project.path(),
                    &target,
                )
                .unwrap();
            let marker_path = std::fs::read_dir(target.join(".golem-task-results"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let mut marker: TaskResult =
                serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
            marker.cli_version = format!("{}-stale", marker.cli_version);
            std::fs::write(&marker_path, serde_json::to_vec(&marker).unwrap()).unwrap();
            let mut prepared = None;
            for attempt in 0..2 {
                let mut command = cli_command();
                command
                    .current_dir(project.path())
                    .arg("--config-dir")
                    .arg(config.path());
                if yes {
                    command.arg("--yes");
                }
                let output = command.args(["build", "--step", step]).output().unwrap();
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(output.status.success(), !invalid, "{text}");
                if invalid {
                    assert!(text.contains("Unclassifiable build command"), "{text}");
                }
                let after = snapshot(project.path());
                if attempt == 0 {
                    let refreshed: TaskResult =
                        serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
                    assert_ne!(refreshed.cli_version, marker.cli_version);
                    prepared = Some(after);
                } else {
                    assert_eq!(
                        Some(after),
                        prepared,
                        "warm preparation must preserve the marker"
                    );
                }
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn build_checks_required_tooling_once_before_running_any_recipe() {
    use std::os::unix::fs::PermissionsExt;

    let node = golem_cli::process::which("node").unwrap();
    for fail in [false, true] {
        let project = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        let root = project.path();
        let probes = tools.path().join("probes");
        for (program, script) in [
            (
                "node",
                format!(
                    "#!/bin/sh\nif [ \"$1\" = --version ]; then echo node >> \"$GC03_PROBES\"; echo v24.11.1; else exec '{}' \"$@\"; fi\n",
                    node.display()
                ),
            ),
            (
                "npm",
                format!(
                    "#!/bin/sh\nif [ \"$1\" = --version ]; then echo npm >> \"$GC03_PROBES\"; {}; else mkdir -p node_modules; fi\n",
                    if fail { "exit 1" } else { "echo 11.6.2" }
                ),
            ),
        ] {
            let path = tools.path().join(program);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(root.join("golem.yaml"), "manifestVersion: 2.0.0\napp: one-tool-check\nenvironments:\n  local: {server: local}\ncomponentTemplates:\n  typescript:\n    guestLanguage: ts\ncomponents:\n  app:a:\n    templates: typescript\n    componentWasm: a.wasm\n    build:\n      - command: node build.cjs a\n  app:b:\n    templates: typescript\n    componentWasm: b.wasm\n    build:\n      - command: node build.cjs b\n").unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"tool-check","version":"0.0.0","private":true}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{"compilerOptions":{"moduleResolution":"bundler"}}"#,
        )
        .unwrap();
        std::fs::write(root.join("build.cjs"), "const fs = require('node:fs'); const name = process.argv[2]; fs.appendFileSync('trace', name + '\\n'); fs.copyFileSync('seed.wasm', name + '.wasm');").unwrap();
        let seed = wat::parse_str("(component)").unwrap();
        std::fs::write(root.join("seed.wasm"), &seed).unwrap();
        let before = snapshot(root);
        let mut paths = vec![tools.path().to_path_buf()];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let output = cli_command()
            .current_dir(root)
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("GC03_PROBES", &probes)
            .arg("--config-dir")
            .arg(config.path())
            .args(["--yes", "build", "--step", "check", "--step", "build"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), !fail, "{text}");
        assert_eq!(std::fs::read_to_string(probes).unwrap(), "node\nnpm\n");
        if fail {
            assert_eq!(snapshot(root), before, "{text}");
        } else {
            assert_eq!(
                std::fs::read_to_string(root.join("trace")).unwrap(),
                "a\nb\n"
            );
            for name in ["a", "b"] {
                assert_eq!(
                    std::fs::read(root.join(format!("{name}.wasm"))).unwrap(),
                    seed
                );
            }
        }
    }
}

#[test]
fn ordinary_command_programs_are_resolved_when_their_command_runs() {
    for missing_later_program in [false, true] {
        let project = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let helper = format!("build-helper{}", std::env::consts::EXE_SUFFIX);
        let final_command = if missing_later_program {
            "      - command: gc03-program-that-does-not-exist\n"
        } else {
            ""
        };
        std::fs::write(project.path().join("golem.yaml"), format!(
            "manifestVersion: 2.0.0\napp: generated-program\nenvironments:\n  local:\n    server: local\ncomponents:\n  app:main:\n    componentWasm: component.wasm\n    build:\n      - command: node -e \"require('node:fs').copyFileSync(process.execPath, '{helper}')\"\n      - command: ./{helper} -e \"require('node:fs').writeFileSync('component.wasm', 'built by helper')\"\n{final_command}"
        )).unwrap();
        let before = snapshot(project.path());
        let command = || {
            let mut command = cli_command();
            command
                .current_dir(project.path())
                .arg("--config-dir")
                .arg(config.path())
                .args(["--yes", "build", "--step"]);
            command
        };
        let checked = command().arg("check").output().unwrap();
        assert!(
            checked.status.success(),
            "{}{}",
            String::from_utf8_lossy(&checked.stdout),
            String::from_utf8_lossy(&checked.stderr)
        );
        assert_eq!(snapshot(project.path()), before);
        assert!(!project.path().join(&helper).exists());

        let built = command().arg("build").output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&built.stdout),
            String::from_utf8_lossy(&built.stderr)
        );
        assert_eq!(built.status.success(), !missing_later_program, "{text}");
        assert_eq!(
            std::fs::read(project.path().join("component.wasm")).unwrap(),
            b"built by helper"
        );
        if missing_later_program {
            assert!(text.contains("gc03-program-that-does-not-exist"), "{text}");
        }
    }
}

#[test]
fn unclassifiable_commands_fail_before_repairs_or_recipe_execution() {
    for version in ["1.6.0", "2.0.0"] {
        for command in ["", "\"unterminated"] {
            for steps in [
                vec!["--step", "check"],
                vec!["--step", "build"],
                vec!["--step", "check", "--step", "build"],
                vec![],
            ] {
                let project = tempfile::tempdir().unwrap();
                let config = tempfile::tempdir().unwrap();
                let old_output = if version == "1.6.0" {
                    "    outputWasm: obsolete.wasm\n"
                } else {
                    ""
                };
                std::fs::write(project.path().join("golem.yaml"), format!(
                    "manifestVersion: {version}\napp: preflight\nenvironments:\n  local:\n    server: local\ncomponents:\n  app:main:\n    componentWasm: component.wasm\n{old_output}    build:\n      - command: node -e 'throw new Error(\"must not execute\")'\n        mkdirs: [must-not-exist]\n      - command: '{command}'\n"
                )).unwrap();
                let before = snapshot(project.path());
                let output = cli_command()
                    .current_dir(project.path())
                    .arg("--config-dir")
                    .arg(config.path())
                    .args(["--yes", "build"])
                    .args(&steps)
                    .output()
                    .unwrap();
                let stderr = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(!output.status.success(), "{version} {steps:?}: {stderr}");
                let mut after = snapshot(project.path());
                let mut expected = before;
                if version == "1.6.0" {
                    let migrated = after.remove(Path::new("golem.yaml")).unwrap();
                    let migrated = String::from_utf8(migrated).unwrap();
                    let manifest: serde_yaml::Value = serde_yaml::from_str(&migrated).unwrap();
                    assert_eq!(manifest["manifestVersion"], "2.0.0");
                    assert!(!migrated.contains("outputWasm"));
                    expected.remove(Path::new("golem.yaml"));
                }
                assert_eq!(after, expected, "{version} {steps:?}: {stderr}");
                assert!(stderr.contains("Unclassifiable"), "{stderr}");
            }
        }
    }
}

#[test]
fn current_manifest_checks_show_repairs_without_writing_or_creating_symlinks() {
    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("golem.yaml"),
        "# $schema: https://schema.golem.cloud/app/golem/1.6.0/golem.schema.json\nmanifestVersion: 2.0.0\napp: current-check\nenvironments:\n  local:\n    server: local\ncomponents:\n  app:main:\n    componentWasm: component.wasm\n").unwrap();
    std::fs::create_dir_all(project.path().join(".agents/skills")).unwrap();
    std::fs::write(project.path().join("component.wasm"), b"prebuilt artifact").unwrap();
    let before = snapshot(project.path());
    for yes in [false, true] {
        let mut command = cli_command();
        command
            .current_dir(project.path())
            .arg("--config-dir")
            .arg(config.path());
        if yes {
            command.arg("--yes");
        }
        let output = command
            .args(["build", "--step", "check", "--step", "check"])
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{text}");
        assert!(text.contains("not applied by check"), "{text}");
        assert_eq!(snapshot(project.path()), before, "{text}");
    }
}

#[test]
fn unclassifiable_template_commands_fail_after_common_preparation_without_running_recipes() {
    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("golem.yaml"),
        "manifestVersion: 2.0.0\napp: template-preflight\nenvironments:\n  local:\n    server: local\ncomponents:\n  app:main:\n    templates: rust\n    presets:\n      debug:\n        build:\n          - command: '\"unterminated'\n").unwrap();
    let before = snapshot(project.path());
    let output = cli_command()
        .current_dir(project.path())
        .arg("--config-dir")
        .arg(config.path())
        .args(["--yes", "build", "--step", "check"])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "{text}");
    assert!(text.contains("Unclassifiable build command"), "{text}");
    assert!(
        project
            .path()
            .join("golem-temp/common/rust/golem.yaml")
            .is_file(),
        "{text}"
    );
    assert_eq!(
        std::fs::read(project.path().join("golem.yaml")).unwrap(),
        before[Path::new("golem.yaml")]
    );
    assert!(!project.path().join("component.wasm").exists());
}

#[test]
fn template_checks_prepare_commons_without_applying_dependency_repairs() {
    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("golem.yaml"),
        "manifestVersion: 2.0.0\napp: template-check\nenvironments:\n  local:\n    server: local\ncomponents:\n  app:main:\n    templates: rust\n").unwrap();
    std::fs::write(
        project.path().join("Cargo.toml"),
        "[package]\nname = \"template-check\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    let before = snapshot(project.path());
    let output = cli_command()
        .current_dir(project.path())
        .arg("--config-dir")
        .arg(config.path())
        .args(["--yes", "build", "--step", "check"])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    assert!(text.contains("not applied by check"), "{text}");
    assert!(
        project
            .path()
            .join("golem-temp/common/rust/golem.yaml")
            .is_file(),
        "{text}"
    );
    for name in ["golem.yaml", "Cargo.toml"] {
        assert_eq!(
            std::fs::read(project.path().join(name)).unwrap(),
            before[Path::new(name)]
        );
    }
    let prepared = snapshot(project.path());
    let output = cli_command()
        .current_dir(project.path())
        .arg("--config-dir")
        .arg(config.path())
        .args(["--yes", "build", "--step", "check"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(snapshot(project.path()), prepared);
}

#[test]
fn bridge_only_build_without_requests_ignores_unused_programs_and_artifacts() {
    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("golem.yaml"),
        "manifestVersion: 2.0.0\napp: bridge-only\nenvironments:\n  local:\n    server: local\ncomponents:\n  app:main:\n    componentWasm: component.wasm\n    build:\n      - command: gc03-program-that-does-not-exist\n").unwrap();
    let seed = wat::parse_str(include_str!(
        "../../../test-components/size-analysis/retention.wat"
    ))
    .unwrap();
    std::fs::write(project.path().join("component.wasm"), seed).unwrap();
    for present in [true, false] {
        if !present {
            std::fs::remove_file(project.path().join("component.wasm")).unwrap();
        }
        let expected = snapshot(project.path());
        let output = cli_command()
            .current_dir(project.path())
            .arg("--config-dir")
            .arg(config.path())
            .args(["--yes", "build", "--step", "gen-bridge"])
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{text}");
        assert_eq!(snapshot(project.path()), expected, "{text}");
    }
}

#[test]
fn bridge_only_build_rejects_missing_middleware_before_metadata_writes() {
    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let mut manifest = serde_json::json!({
        "manifestVersion": "2.0.0", "app": "middleware-admission",
        "componentTemplates": {"local-rust": {"guestLanguage": "rust"}},
        "environments": {"local": {"server": "local"}},
        "components": {
            "app:consumer": {
                "templates": "local-rust", "componentWasm": "consumer.wasm",
                "dependencies": {"tools": ["app:provider/tool-x"]}
            },
            "app:provider": {"componentWasm": "provider.wasm"},
            "app:middleware": {"componentWasm": "missing-middleware.wasm"}
        },
        "tools": {
            "tool-x": {"middleware": [{"name": "layer-x"}]},
            "middleware": {"layer-x": {"component": "app:middleware"}}
        }
    });
    let seed = wat::parse_str(include_str!(
        "../../../test-components/size-analysis/retention.wat"
    ))
    .unwrap();
    for name in ["consumer", "provider"] {
        std::fs::write(project.path().join(format!("{name}.wasm")), &seed).unwrap();
    }
    for has_recipe in [false, true] {
        if has_recipe {
            manifest["components"]["app:middleware"]["build"] =
                serde_json::json!([{ "command": "node build.cjs" }]);
        }
        std::fs::write(
            project.path().join("golem.yaml"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let before = snapshot(project.path());
        let output = cli_command()
            .current_dir(project.path())
            .arg("--config-dir")
            .arg(config.path())
            .args(["--yes", "build", "--step", "gen-bridge"])
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.status.success(), "{text}");
        assert!(text.contains("Build requires existing file"), "{text}");
        assert!(text.contains("missing-middleware.wasm"), "{text}");
        assert!(text.contains("component 'app:middleware'"), "{text}");
        assert!(
            text.contains(if has_recipe {
                "selected steps exclude building it"
            } else {
                "component has no build commands"
            }),
            "{text}"
        );
        assert_eq!(snapshot(project.path()), before, "{text}");
    }
}

#[test]
#[test_r::timeout("45s")]
async fn application_sections_release_after_migration_build_failure_and_success() {
    use clap::Parser;
    use golem_cli::command::GolemCliCommand;
    use golem_cli::command_handler::Handlers;
    use golem_cli::context::Context;
    use golem_cli::model::app::{AppBuildStep, ApplicationComponentSelectMode, BuildConfig};
    use std::sync::Arc;

    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let _working_directory = WorkingDirectoryGuard::acquire().await;
    let root = project.path();
    let manifest = root.join("golem.yaml");
    std::fs::write(&manifest,
        "manifestVersion: 1.5.0\napp: scoped-lock\nenvironments:\n  local: {server: local}\ncomponents:\n  app:main:\n    componentWasm: component.wasm\n    build:\n      - command: node build.cjs\n"
    ).unwrap();
    let seed = wat::parse_str("(component)").unwrap();
    std::fs::write(root.join("seed.wasm"), &seed).unwrap();
    std::fs::write(
        root.join("build.cjs"),
        "throw new Error('intentional failure');",
    )
    .unwrap();
    let flags = GolemCliCommand::try_parse_from([
        "golem-cli",
        "--config-dir",
        config.path().to_str().unwrap(),
        "--app-manifest-path",
        manifest.to_str().unwrap(),
        "--yes",
        "build",
    ])
    .unwrap()
    .global_flags;
    let source = ApplicationSourceMode::ByRootManifest(flags.app_manifest_path.clone().unwrap());
    let ctx = Arc::new(Context::new(flags, None, source).await.unwrap());
    let lock_path = root.join("golem-temp/operation.lock");
    let assert_released = || {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        file.try_lock()
            .expect("A retained Context must not keep an application section locked");
    };
    assert!(
        std::fs::read_to_string(&manifest)
            .unwrap()
            .contains("manifestVersion: 2.0.0")
    );
    assert_released();

    let handler = ctx.app_handler();
    let build_config = BuildConfig::new().with_steps_filter([AppBuildStep::Build].into());
    let history = root.join("golem-temp/build-sizes.json");
    let error = handler
        .build(
            &build_config.clone().with_size_report(true),
            vec![],
            &ApplicationComponentSelectMode::All,
        )
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("Command failed with exit code: 1"),
        "{error:#}"
    );
    assert!(!history.exists());
    assert_released();

    std::fs::write(
        root.join("build.cjs"),
        "require('node:fs').copyFileSync('seed.wasm', 'component.wasm');",
    )
    .unwrap();
    std::fs::write(
        &manifest,
        std::fs::read_to_string(&manifest)
            .unwrap()
            .replace("build.cjs", "not-in-the-loaded-snapshot.cjs")
            .replace("app: scoped-lock", "app: edited-after-loading")
            .replace("server: local", "server: cloud"),
    )
    .unwrap();
    let result = handler
        .build(&build_config, vec![], &ApplicationComponentSelectMode::All)
        .await
        .unwrap();
    assert!(result.components.is_empty());
    assert!(!history.exists());
    {
        let app = ctx.app_context_lock().await;
        assert_eq!(
            app.some_or_err()
                .unwrap()
                .application()
                .application_name()
                .0,
            "scoped-lock"
        );
    }
    assert_released();
    for include_gzip in [false, true] {
        let result = handler
            .build(
                &build_config.clone().with_size_report(include_gzip),
                vec![],
                &ApplicationComponentSelectMode::All,
            )
            .await
            .unwrap();
        assert_eq!(result.components.len(), 1);
        assert_eq!(result.components[0].component_name.as_str(), "app:main");
        assert_eq!(result.components[0].raw_bytes, seed.len() as u64);
        assert_eq!(
            result.components[0].gzip_bytes,
            include_gzip.then(|| golem_size_analysis::gzip::gzip_size(&seed))
        );
        assert!(history.exists());
        assert_eq!(std::fs::read(root.join("component.wasm")).unwrap(), seed);
        assert!(
            std::fs::read_to_string(&manifest)
                .unwrap()
                .contains("manifestVersion: 2.0.0")
        );
        assert_released();
    }
    handler
        .clean(vec![], &ApplicationComponentSelectMode::All)
        .await
        .unwrap();
    assert!(!root.join("component.wasm").exists());
    assert_released();
}

#[test]
#[test_r::timeout("15s")]
async fn adding_templates_rejects_contention_and_succeeds_after_release() {
    use clap::Parser;
    use golem_cli::command::GolemCliCommand;
    use golem_cli::command_handler::Handlers;
    use golem_cli::context::Context;
    use golem_common::model::component::ComponentName;
    use std::sync::Arc;

    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let _working_directory = WorkingDirectoryGuard::acquire().await;
    let root = project.path();
    let manifest = root.join("golem.yaml");
    let original =
        "manifestVersion: 2.0.0\napp: before-wait\nenvironments:\n  local:\n    server: local\n";
    std::fs::write(&manifest, original).unwrap();
    let flags = GolemCliCommand::try_parse_from([
        "golem-cli",
        "--config-dir",
        config.path().to_str().unwrap(),
        "--app-manifest-path",
        manifest.to_str().unwrap(),
        "--yes",
        "new",
        ".",
    ])
    .unwrap()
    .global_flags;
    let source = ApplicationSourceMode::ByRootManifest(flags.app_manifest_path.clone().unwrap());
    let ctx = Arc::new(Context::new(flags, None, source).await.unwrap());
    std::fs::create_dir_all(root.join("golem-temp")).unwrap();
    let lock_path = root.join("golem-temp/operation.lock");
    let held = std::fs::File::create(&lock_path).unwrap();
    held.try_lock().unwrap();
    let before = snapshot(root);
    let handler = ctx.app_handler();
    let error = handler
        .cmd_new(
            Some(root.to_path_buf()),
            None,
            Some(ComponentName("probe:added".into())),
            vec!["rust".parse().unwrap()],
        )
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("operation lock"));
    assert_eq!(snapshot(root), before);
    drop(held);
    handler
        .cmd_new(
            Some(root.to_path_buf()),
            None,
            Some(ComponentName("probe:added".into())),
            vec!["rust".parse().unwrap()],
        )
        .await
        .unwrap();

    let updated: serde_yaml::Value =
        serde_yaml::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    assert_eq!(updated["app"].as_str(), Some("before-wait"));
    assert_eq!(
        updated["httpApi"]["deployments"]["local"][0]["subdomain"].as_str(),
        Some("before-wait")
    );
    assert!(updated["components"]["probe:added"].is_mapping());
    assert!(root.join("src/lib.rs").is_file());
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
        .unwrap();
    held.try_lock().unwrap();
    let before = snapshot(root);
    let sibling = tempfile::tempdir().unwrap();
    for (target, allowed) in [
        (root.join("nested"), false),
        (sibling.path().join("new-app"), true),
    ] {
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            handler.cmd_new(
                Some(target.clone()),
                None,
                Some(ComponentName("probe:added".into())),
                vec!["rust".parse().unwrap()],
            ),
        )
        .await
        .expect("Creating another app must not wait on the loaded app's lock");
        assert_eq!(result.is_ok(), allowed, "{result:?}");
        assert_eq!(target.join("golem.yaml").is_file(), allowed);
        assert_eq!(snapshot(root), before);
    }
    drop(held);
    handler
        .cmd_new(
            Some(root.to_path_buf()),
            None,
            Some(ComponentName("probe:second".into())),
            vec!["rust".parse().unwrap()],
        )
        .await
        .unwrap();
    let updated: serde_yaml::Value =
        serde_yaml::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    assert!(updated["components"]["probe:added"].is_mapping());
    assert!(updated["components"]["probe:second"].is_mapping());
}

#[test]
#[test_r::timeout("20s")]
async fn template_target_dispatch_preserves_manifests_and_rejects_nesting() {
    use golem_cli::app::build::task_result_marker::TaskResult;
    use golem_cli::app::template::AppTemplateRepo;
    use golem_cli::model::app::Application;
    use golem_cli::model::language::GuestLanguage;
    use golem_common::model::application::ApplicationName;

    for (manifest_name, stale_common) in [
        ("golem.yaml", false),
        ("app.yaml", false),
        ("golem.yaml", true),
        ("app.yaml", true),
    ] {
        let project = tempfile::tempdir().unwrap();
        let sibling = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let root = project.path();
        let manifest = root.join(manifest_name);
        std::fs::write(&manifest,
            "manifestVersion: 2.0.0\napp: target-ownership\nenvironments:\n  local:\n    server: local\ncomponents:\n  app:main:\n    templates: rust\n"
        ).unwrap();
        if stale_common {
            let target = root.join(Application::on_demand_common_dir_for_language(
                GuestLanguage::Rust,
            ));
            AppTemplateRepo::get(false)
                .unwrap()
                .common_on_demand_template(GuestLanguage::Rust)
                .unwrap()
                .as_ref()
                .unwrap()
                .generate(&ApplicationName("target-ownership".into()), root, &target)
                .unwrap();
            let marker_path = std::fs::read_dir(target.join(".golem-task-results"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let mut marker: TaskResult =
                serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
            marker.cli_version = format!("{}-stale", marker.cli_version);
            std::fs::write(&marker_path, serde_json::to_vec(&marker).unwrap()).unwrap();
        }
        let before = std::fs::read(&manifest).unwrap();
        let cases = vec![
            (
                Some(root.join("nested")),
                false,
                Some("Cannot create a new application inside"),
            ),
            (
                Some(root.join("nested")),
                true,
                Some("Cannot create a new application inside"),
            ),
            (Some(sibling.path().join("new-app")), false, None),
            (
                Some(root.to_path_buf()),
                true,
                Some("Target directory is already an existing application"),
            ),
            (None, true, Some("APPLICATION_PATH must be specified")),
        ];
        for (target, qualified_environment, expected_error) in cases {
            let mut command = cli_command();
            command
                .current_dir(root)
                .arg("--config-dir")
                .arg(config.path())
                .arg("--app-manifest-path")
                .arg(&manifest)
                .arg("--yes");
            if qualified_environment {
                command.args(["-E", "otherapp/prod"]);
            }
            command.arg("new");
            if let Some(target) = &target {
                command.arg(target);
            }
            command.args(["--template", "rust", "--component-name", "probe:added"]);
            let mut command = tokio::process::Command::from(command);
            command.kill_on_drop(true);
            let output = tokio::time::timeout(std::time::Duration::from_secs(3), command.output())
                .await
                .expect("Template target selection must finish without running a build")
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(output.status.success(), expected_error.is_none(), "{text}");
            if let Some(error) = expected_error {
                assert!(text.contains(error), "{text}");
            } else {
                assert!(target.unwrap().join("golem.yaml").is_file());
            }
            assert_eq!(std::fs::read(&manifest).unwrap(), before);
            assert!(!root.join("nested").exists());
        }
    }
}

#[test]
#[test_r::timeout("20s")]
async fn explicitly_selected_nested_template_targets_are_rejected_without_writes() {
    for manifest_name in ["golem.yaml", "app.yaml"] {
        let project = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let root = project.path();
        let nested = root.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let original = "manifestVersion: 2.0.0\napp: nested-target\nenvironments:\n  local:\n    server: local\n";
        std::fs::write(root.join("golem.yaml"), original).unwrap();
        let selected = nested.join(manifest_name);
        std::fs::write(&selected, original).unwrap();
        std::fs::create_dir(root.join("golem-temp")).unwrap();
        let held = std::fs::File::create(root.join("golem-temp/operation.lock")).unwrap();
        held.try_lock().unwrap();
        let before = snapshot(root);
        let mut command = cli_command();
        command
            .current_dir(&nested)
            .arg("--config-dir")
            .arg(config.path())
            .arg("--app-manifest-path")
            .arg(selected)
            .args([
                "--yes",
                "new",
                ".",
                "--template",
                "rust",
                "--component-name",
                "probe:added",
            ]);
        let mut command = tokio::process::Command::from(command);
        command.kill_on_drop(true);
        let output = tokio::time::timeout(std::time::Duration::from_secs(3), command.output())
            .await
            .expect("A nested target must be rejected without waiting on its enclosing root's lock")
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.status.success(), "{text}");
        assert!(
            text.contains("Cannot create a new application inside"),
            "{text}"
        );
        assert_eq!(snapshot(root), before);
    }
}

#[test]
#[test_r::timeout("15s")]
async fn manifest_loading_locks_only_pending_writes() {
    use clap::Parser;
    use golem_cli::command::GolemCliCommand;
    use golem_cli::context::Context;
    use golem_cli::model::app::Application;

    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let _working_directory = WorkingDirectoryGuard::acquire().await;
    let root = project.path();
    let manifest = root.join("golem.yaml");
    std::fs::write(&manifest,
        "manifestVersion: 2.0.0\napp: preparation-lock\nenvironments:\n  local: {server: local}\ncomponents:\n  app:main:\n    templates: rust\n"
    ).unwrap();
    let flags = GolemCliCommand::try_parse_from([
        "golem-cli",
        "--config-dir",
        config.path().to_str().unwrap(),
        "--app-manifest-path",
        manifest.to_str().unwrap(),
        "--yes",
        "build",
    ])
    .unwrap()
    .global_flags;
    let source = ApplicationSourceMode::ByRootManifest(flags.app_manifest_path.clone().unwrap());
    Context::new(flags.clone(), None, source.clone())
        .await
        .unwrap();
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join("golem-temp/operation.lock"))
        .unwrap();
    held.try_lock().unwrap();
    let before = snapshot(root);
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        Context::new(flags.clone(), None, source.clone()),
    )
    .await
    .expect("Warm manifest loading must not acquire the operation lock")
    .unwrap();
    assert_eq!(snapshot(root), before);

    std::fs::remove_dir_all(root.join(Application::on_demand_common_dir())).unwrap();
    let before = snapshot(root);
    let error = Context::new(flags.clone(), None, source.clone())
        .await
        .err()
        .expect("Common generation requires ownership");
    assert!(format!("{error:#}").contains("operation lock"));
    assert_eq!(snapshot(root), before);
    drop(held);
    Context::new(flags, None, source).await.unwrap();
    assert!(root.join(Application::on_demand_common_dir()).is_dir());
}

#[cfg(unix)]
#[test]
fn application_writes_reject_a_linked_temporary_directory() {
    let project = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("golem.yaml"),
        "manifestVersion: 2.0.0\napp: linked-temp\nenvironments:\n  local: {server: local}\n",
    )
    .unwrap();
    std::fs::write(destination.path().join("keep"), "unchanged").unwrap();
    std::os::unix::fs::symlink(destination.path(), project.path().join("golem-temp")).unwrap();
    let before = snapshot(destination.path());
    let output = cli_command()
        .current_dir(project.path())
        .arg("--config-dir")
        .arg(config.path())
        .arg("--yes")
        .arg("clean")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success());
    assert!(text.contains("must not be a symlink"), "{text}");
    assert_eq!(snapshot(destination.path()), before);
}

#[test]
#[test_r::timeout("15s")]
async fn reload_rejects_a_changed_root_before_preparing_commons() {
    use clap::Parser;
    use golem_cli::command::GolemCliCommand;
    use golem_cli::context::Context;

    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let _working_directory = WorkingDirectoryGuard::acquire().await;
    let child = project.path().join("child");
    std::fs::create_dir(&child).unwrap();
    let manifest = project.path().join("golem.yaml");
    std::fs::write(child.join("golem.yaml"),
        "manifestVersion: 2.0.0\napp: child\nenvironments:\n  local: {server: local}\ncomponents:\n  app:main:\n    templates: rust\n"
    ).unwrap();

    for version in ["2.0.0", "1.5.0"] {
        std::fs::write(
            &manifest,
            "manifestVersion: 2.0.0\napp: parent\nenvironments:\n  local: {server: local}\n",
        )
        .unwrap();
        std::env::set_current_dir(&child).unwrap();
        let flags = GolemCliCommand::try_parse_from([
            "golem-cli",
            "--config-dir",
            config.path().to_str().unwrap(),
            "--yes",
            "new",
            ".",
        ])
        .unwrap()
        .global_flags;
        let source = ApplicationSourceMode::Automatic;
        let ctx = Context::new(flags, None, source).await.unwrap();
        std::fs::create_dir_all(project.path().join("golem-temp")).unwrap();
        let held = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(project.path().join("golem-temp/operation.lock"))
            .unwrap();
        held.try_lock().unwrap();
        std::fs::remove_file(&manifest).unwrap();
        std::fs::write(
            child.join("golem.yaml"),
            format!("manifestVersion: {version}\napp: child\nenvironments:\n  local: {{server: local}}\ncomponents:\n  app:main:\n    templates: rust\n"),
        ).unwrap();
        let before = snapshot(project.path());
        let result = ctx.reload_application().await;
        assert_eq!(snapshot(project.path()), before);
        let error = result.expect_err("Reload must reject a different application root");
        assert!(
            format!("{error:#}").contains("Application root changed"),
            "{error:#}"
        );
    }
}

#[test]
#[test_r::timeout("15s")]
async fn adding_templates_rejects_a_new_enclosing_application_before_writes() {
    use clap::Parser;
    use golem_cli::command::GolemCliCommand;
    use golem_cli::command_handler::Handlers;
    use golem_cli::context::Context;
    use golem_common::model::component::ComponentName;
    use std::sync::Arc;

    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let _working_directory = WorkingDirectoryGuard::acquire().await;
    let root = project.path();
    let nested = root.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let original =
        "manifestVersion: 2.0.0\napp: original-inner\nenvironments:\n  local:\n    server: local\n";
    std::fs::write(nested.join("golem.yaml"), original).unwrap();
    std::env::set_current_dir(&nested).unwrap();
    let flags = GolemCliCommand::try_parse_from([
        "golem-cli",
        "--config-dir",
        config.path().to_str().unwrap(),
        "--yes",
        "new",
        ".",
    ])
    .unwrap()
    .global_flags;
    let source = ApplicationSourceMode::Automatic;
    let ctx = Arc::new(Context::new(flags, None, source).await.unwrap());
    std::fs::create_dir_all(nested.join("golem-temp")).unwrap();
    let lock_path = nested.join("golem-temp/operation.lock");
    let held = std::fs::File::create(&lock_path).unwrap();
    held.try_lock().unwrap();
    let handler = ctx.app_handler();
    let adding = handler.cmd_new(
        Some(nested.clone()),
        None,
        Some(ComponentName("probe:added".into())),
        vec!["rust".parse().unwrap()],
    );
    std::fs::write(
        root.join("golem.yaml"),
        original.replace("original-inner", "late-outer"),
    )
    .unwrap();
    let before = snapshot(root);
    drop(held);
    assert!(adding.await.is_err());
    assert_eq!(snapshot(root), before);
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
        .unwrap();
    held.try_lock().unwrap();
}

#[test]
fn existing_template_target_is_rejected_without_loading_an_unrelated_application() {
    let project = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("golem.yaml"),
        "manifestVersion: 2.0.0\napp: invalid-context\nenvironments:\n  local: {server: local}\ncomponents:\n  invalid-component-name:\n    componentWasm: missing.wasm\n"
    ).unwrap();
    std::fs::write(
        target.path().join("golem.yaml"),
        "manifestVersion: 2.0.0\napp: existing-target\nenvironments:\n  local: {server: local}\n",
    )
    .unwrap();
    let before = snapshot(target.path());
    let source_before = snapshot(project.path());
    let output = cli_command()
        .current_dir(project.path())
        .arg("--config-dir")
        .arg(config.path())
        .args(["--yes", "new"])
        .arg(target.path())
        .args(["--template", "rust", "--component-name", "probe:added"])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("Target directory is already an existing application"),
        "{text}"
    );
    assert!(!text.contains("Invalid component name"), "{text}");
    assert_eq!(snapshot(target.path()), before);
    assert_eq!(snapshot(project.path()), source_before);
}

#[test]
fn component_directory_clean_preserves_siblings_and_common_outputs() {
    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let root = project.path();
    for dir in ["left", "right", "golem-temp"] {
        std::fs::create_dir(root.join(dir)).unwrap();
    }
    std::fs::write(root.join("golem.yaml"),
        "manifestVersion: 2.0.0\napp: scoped-clean\nenvironments:\n  local: {server: local}\nclean: [common.bin]\ncomponents:\n  app:left:\n    dir: left\n    componentWasm: component.wasm\n  app:right:\n    dir: right\n    componentWasm: component.wasm\n"
    ).unwrap();
    for path in [
        "left/component.wasm",
        "right/component.wasm",
        "common.bin",
        "golem-temp/keep.txt",
    ] {
        std::fs::write(root.join(path), "keep unless selected").unwrap();
    }
    for dir in [root.join("left"), root.to_path_buf()] {
        let output = cli_command()
            .current_dir(&dir)
            .arg("--config-dir")
            .arg(config.path())
            .args(["--yes", "clean"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!root.join("left/component.wasm").exists());
        for path in ["right/component.wasm", "common.bin", "golem-temp/keep.txt"] {
            assert_eq!(root.join(path).exists(), dir != root, "{path}");
        }
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.join("golem-temp/operation.lock"))
            .unwrap();
        lock.try_lock().unwrap();
    }

    std::fs::write(root.join("golem.yaml"),
        "manifestVersion: 2.0.0\napp: scoped-clean\nenvironments:\n  local: {server: local}\nclean: [common.bin]\ncomponents:\n  app:left:\n    dir: left\n    componentWasm: component.wasm\n"
    ).unwrap();
    for (dir, args) in [
        (root.to_path_buf(), vec!["clean", "app:left"]),
        (root.join("left"), vec!["clean"]),
        (root.to_path_buf(), vec!["clean"]),
    ] {
        for path in ["left/component.wasm", "common.bin", "golem-temp/keep.txt"] {
            std::fs::write(root.join(path), "keep unless selected").unwrap();
        }
        let full_cleanup = dir == root && args.len() == 1;
        let output = cli_command()
            .current_dir(dir)
            .arg("--config-dir")
            .arg(config.path())
            .arg("--yes")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!root.join("left/component.wasm").exists());
        for path in ["common.bin", "golem-temp/keep.txt"] {
            assert_eq!(root.join(path).exists(), !full_cleanup, "{path}");
        }
    }
}

#[test]
#[test_r::timeout("10s")]
async fn deploy_rejects_contention_before_contacting_the_server() {
    use clap::Parser;
    use golem_cli::command::GolemCliCommand;
    use golem_cli::command::shared_args::PostDeployArgs;
    use golem_cli::command_handler::Handlers;
    use golem_cli::context::Context;
    use golem_cli::model::deploy::DeployConfig;
    use std::sync::Arc;

    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let _working_directory = WorkingDirectoryGuard::acquire().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let manifest = project.path().join("golem.yaml");
    std::fs::write(&manifest, format!(
        "manifestVersion: 2.0.0\napp: deploy-lock\nenvironments:\n  local:\n    server:\n      url: http://{}\n      auth: {{staticToken: test}}\ncomponents:\n  app:main:\n    componentWasm: component.wasm\n", listener.local_addr().unwrap()
    )).unwrap();
    std::fs::write(
        project.path().join("component.wasm"),
        wat::parse_str("(component)").unwrap(),
    )
    .unwrap();
    let flags = GolemCliCommand::try_parse_from([
        "golem-cli",
        "--config-dir",
        config.path().to_str().unwrap(),
        "--app-manifest-path",
        manifest.to_str().unwrap(),
        "--yes",
        "deploy",
    ])
    .unwrap()
    .global_flags;
    let source = ApplicationSourceMode::ByRootManifest(flags.app_manifest_path.clone().unwrap());
    let ctx = Arc::new(Context::new(flags, None, source).await.unwrap());
    std::fs::create_dir_all(project.path().join("golem-temp")).unwrap();
    let held = std::fs::File::create(project.path().join("golem-temp/operation.lock")).unwrap();
    held.try_lock().unwrap();
    let handler = ctx.app_handler();
    let deploy = handler.deploy(DeployConfig {
        plan: false,
        stage: false,
        approve_staging_steps: false,
        full_diff: false,
        force_build: None,
        post_deploy_args: PostDeployArgs::none(),
        repl_bridge_sdk_target: None,
        skip_build: true,
    });
    let error = tokio::time::timeout(std::time::Duration::from_secs(2), deploy)
        .await
        .expect("Contended deployment must fail immediately")
        .err()
        .expect("The held lock must stop deployment");
    assert!(format!("{error:#}").contains("operation lock"), "{error:#}");
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}

#[test]
fn incremental_external_build_repairs_stale_and_missing_outputs_after_switching_commands() {
    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let root = project.path();
    std::fs::write(
        root.join("seed.wasm"),
        wat::parse_str(include_str!(
            "../../../test-components/size-analysis/retention.wat"
        ))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        root.join("build.cjs"),
        r#"
        const fs = require('node:fs');
        const value = process.argv[2];
        if (fs.existsSync('interrupt')) {
            fs.unlinkSync('interrupt');
            for (const path of ['component.wasm', 'product.txt', 'required/result.txt']) {
                fs.writeFileSync(path, 'interrupted');
            }
            fs.appendFileSync('trace', 'X');
            process.kill(process.ppid, 'SIGKILL');
            process.exit(0);
        }
        fs.copyFileSync('seed.wasm', 'component.wasm');
        fs.writeFileSync('product.txt', value);
        fs.mkdirSync('required', {recursive:true});
        fs.writeFileSync('required/result.txt', value);
        fs.appendFileSync('trace', value);
    "#,
    )
    .unwrap();
    let set_time = |path: &Path, seconds| {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(seconds),
            )
            .unwrap();
    };
    for name in ["seed.wasm", "build.cjs"] {
        set_time(&root.join(name), 10);
    }
    let recipe = |variant: &str| {
        serde_json::json!([{
            "command": format!("node build.cjs {variant}"),
            "sources": ["seed.wasm", "build.cjs", "optional/**/*.txt"],
            "targets": ["component.wasm", "product.txt", "required/*.txt"]
        }])
    };
    std::fs::write(
        root.join("golem.yaml"),
        serde_json::to_vec(&serde_json::json!({
            "manifestVersion": "2.0.0", "app": "incremental-outputs",
            "environments": {"local": {"server": "local"}},
            "components": {"app:main": {
                "componentWasm": "component.wasm", "build": recipe("A"),
                "presets": {
                    "a": {"buildMergeMode": "replace", "build": recipe("A")},
                    "b": {"buildMergeMode": "replace", "build": recipe("B")}
                }
            }}
        }))
        .unwrap(),
    )
    .unwrap();
    let history = root.join("golem-temp/build-sizes.json");
    let presets_with_history = std::cell::RefCell::new(std::collections::BTreeSet::new());
    let build = |variant: &str| {
        let had_history = presets_with_history.borrow().contains(variant);
        let output = cli_command()
            .current_dir(root)
            .arg("--config-dir")
            .arg(config.path())
            .args(["-P", &variant.to_lowercase()])
            .args([
                "--yes",
                "build",
                "--step",
                "build",
                "--format",
                "json",
                "--gzip-size",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let result: golem_cli::model::app::BuildResult =
            serde_json::from_slice(&output.stdout).unwrap();
        let bytes = std::fs::read(root.join("seed.wasm")).unwrap();
        assert_eq!(result.components.len(), 1);
        assert_eq!(result.components[0].component_name.as_str(), "app:main");
        assert_eq!(result.components[0].raw_bytes, bytes.len() as u64);
        assert_eq!(
            result.components[0].gzip_bytes,
            Some(golem_size_analysis::gzip::gzip_size(&bytes))
        );
        assert_eq!(result.components[0].delta_bytes, had_history.then_some(0));
        presets_with_history.borrow_mut().insert(variant.to_owned());
        assert_eq!(
            std::fs::read(root.join("component.wasm")).unwrap(),
            std::fs::read(root.join("seed.wasm")).unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(root.join("product.txt")).unwrap(),
            variant
        );
        assert_eq!(
            std::fs::read_to_string(root.join("required/result.txt")).unwrap(),
            variant
        );
    };
    for (variant, trace) in [
        ("A", "A"),
        ("A", "A"),
        ("B", "AB"),
        ("A", "ABA"),
        ("A", "ABA"),
    ] {
        build(variant);
        assert_eq!(std::fs::read_to_string(root.join("trace")).unwrap(), trace);
    }
    std::fs::write(root.join("product.txt"), "stale").unwrap();
    set_time(&root.join("product.txt"), 1);
    set_time(&root.join("component.wasm"), 30);
    set_time(&root.join("required/result.txt"), 30);
    build("A");
    assert_eq!(std::fs::read_to_string(root.join("trace")).unwrap(), "ABAA");
    for (missing, trace) in [("product.txt", "ABAAA"), ("required/result.txt", "ABAAAA")] {
        std::fs::remove_file(root.join(missing)).unwrap();
        build("A");
        assert_eq!(std::fs::read_to_string(root.join("trace")).unwrap(), trace);
        build("A");
        assert_eq!(std::fs::read_to_string(root.join("trace")).unwrap(), trace);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;

        let previous_history = std::fs::read(&history).unwrap();
        std::fs::write(root.join("interrupt"), b"").unwrap();
        let interrupted = cli_command()
            .current_dir(root)
            .arg("--config-dir")
            .arg(config.path())
            .args(["--yes", "build", "--step", "build", "--force-build"])
            .output()
            .unwrap();
        assert_eq!(
            interrupted.status.signal(),
            Some(9),
            "{}",
            String::from_utf8_lossy(&interrupted.stderr)
        );
        assert_eq!(std::fs::read(&history).unwrap(), previous_history);
        assert_eq!(
            std::fs::read(root.join("component.wasm")).unwrap(),
            b"interrupted"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("trace")).unwrap(),
            "ABAAAAX"
        );
        build("A");
        assert_eq!(
            std::fs::read_to_string(root.join("trace")).unwrap(),
            "ABAAAAXA"
        );
        build("A");
        assert_eq!(
            std::fs::read_to_string(root.join("trace")).unwrap(),
            "ABAAAAXA"
        );
    }
    let previous_history = std::fs::read(&history).unwrap();
    let previous_trace = std::fs::read(root.join("trace")).unwrap();
    let checked = cli_command()
        .current_dir(root)
        .arg("--config-dir")
        .arg(config.path())
        .args(["--yes", "build", "--step", "check", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    let result: golem_cli::model::app::BuildResult =
        serde_json::from_slice(&checked.stdout).unwrap();
    assert!(result.components.is_empty());
    assert_eq!(std::fs::read(&history).unwrap(), previous_history);
    assert_eq!(std::fs::read(root.join("trace")).unwrap(), previous_trace);
}

#[test]
fn lock_addition_and_removal_invalidate_all_selected_node_commands_without_check_effects() {
    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let root = project.path();
    std::fs::write(
        root.join("seed.wasm"),
        wat::parse_str(include_str!(
            "../../../test-components/size-analysis/retention.wat"
        ))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"lock-presence","version":"1.0.0","private":true}"#,
    )
    .unwrap();
    std::fs::write(
        root.join(".npmrc"),
        "package-lock=false\noffline=true\naudit=false\nfund=false\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("node_modules")).unwrap();
    std::fs::write(
        root.join("build.cjs"),
        r#"
        const fs = require('node:fs');
        const step = process.argv[2];
        if (step === 'B') fs.copyFileSync('seed.wasm', 'component.wasm');
        else fs.writeFileSync('check.txt', 'checked');
        fs.appendFileSync('trace', step);
    "#,
    )
    .unwrap();
    std::fs::write(root.join("golem.yaml"),
        "manifestVersion: 2.0.0\napp: lock-presence\nenvironments:\n  local: {server: local}\ncomponents:\n  app:main:\n    componentWasm: component.wasm\n    build:\n      - command: node build.cjs C\n        sources: [build.cjs, seed.wasm, package.json]\n        targets: [check.txt]\n      - command: node build.cjs B\n        sources: [build.cjs, seed.wasm, package.json]\n        targets: [component.wasm]\n"
    ).unwrap();
    let run = |args: &[&str]| {
        let output = cli_command()
            .current_dir(root)
            .arg("--config-dir")
            .arg(config.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };
    for (phase, present) in [false, true, false].into_iter().enumerate() {
        if present {
            std::fs::write(root.join("package-lock.json"), r#"{"name":"lock-presence","version":"1.0.0","lockfileVersion":3,"packages":{"":{"name":"lock-presence","version":"1.0.0"}}}"#).unwrap();
        } else if root.join("package-lock.json").exists() {
            std::fs::remove_file(root.join("package-lock.json")).unwrap();
        }
        let before = snapshot(root);
        run(&["--yes", "build", "--step", "check"]);
        assert_eq!(snapshot(root), before);
        for _ in 0..2 {
            run(&["--yes", "build", "--step", "build"]);
            assert_eq!(
                std::fs::read_to_string(root.join("trace")).unwrap(),
                "CB".repeat(phase + 1)
            );
            assert_eq!(
                std::fs::read_to_string(root.join("check.txt")).unwrap(),
                "checked"
            );
            assert_eq!(
                std::fs::read(root.join("component.wasm")).unwrap(),
                std::fs::read(root.join("seed.wasm")).unwrap()
            );
        }
    }
    std::fs::remove_dir_all(root.join("node_modules")).unwrap();
    run(&["clean"]);
    assert!(!root.join("node_modules").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("trace")).unwrap(),
        "CBCBCB"
    );
}

#[test]
#[test_r::timeout("60s")]
async fn custom_orchestration_releases_its_section_but_declared_writes_keep_it() {
    use clap::Parser;
    use golem_cli::command::GolemCliCommand;
    use golem_cli::command_handler::Handlers;
    use golem_cli::context::Context;
    use std::sync::Arc;

    for (declared_writes, component_command) in
        [(false, false), (true, false), (false, true), (true, true)]
    {
        let project = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let root = project.path();
        let mut manifest = serde_json::json!({
            "manifestVersion": "2.0.0", "app": "custom-sections",
            "environments": {"local": {"server": "local"}},
            "components": {"app:main": {"componentWasm": "component.wasm",
                "build": [{"command": "node build.cjs"}]}},
            "customCommands": {"orchestrate": [{"command": "node orchestrate.cjs",
                "targets": if declared_writes {vec!["trace"]} else {vec![]}}]}
        });
        if component_command {
            manifest["components"]["app:main"]["customCommands"] = manifest
                .as_object_mut()
                .unwrap()
                .remove("customCommands")
                .unwrap();
        }
        std::fs::write(
            root.join("golem.yaml"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.join("seed.wasm"),
            wat::parse_str(include_str!(
                "../../../test-components/size-analysis/retention.wat"
            ))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(root.join("build.cjs"),
            "const fs = require('node:fs'); fs.copyFileSync('seed.wasm', 'component.wasm'); fs.appendFileSync('trace', 'B');"
        ).unwrap();
        std::fs::write(root.join("orchestrate.cjs"), format!(r#"
const {{spawnSync}} = require('node:child_process');
for (let i = 0; i < 2; i++) {{
    const result = spawnSync({}, ['--config-dir', {}, '--yes', 'build', '--step', 'build'], {{encoding: 'utf8'}});
    if (result.status !== 0) throw new Error(result.stderr + result.stdout);
}}
"#, serde_json::to_string(env!("CARGO_BIN_EXE_golem-cli")).unwrap(),
            serde_json::to_string(config.path()).unwrap())).unwrap();
        let output = cli_command()
            .current_dir(root)
            .arg("--config-dir")
            .arg(config.path())
            .args(["--yes", "exec", "orchestrate"])
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if declared_writes {
            assert!(!output.status.success(), "{text}");
            assert!(text.contains("operation lock"), "{text}");
            assert!(!root.join("trace").exists());
            assert!(!root.join("component.wasm").exists());
        } else {
            assert!(output.status.success(), "{text}");
            assert_eq!(std::fs::read_to_string(root.join("trace")).unwrap(), "BB");
            assert_eq!(
                std::fs::read(root.join("component.wasm")).unwrap(),
                std::fs::read(root.join("seed.wasm")).unwrap()
            );
        }

        let flags = GolemCliCommand::try_parse_from([
            "golem-cli",
            "--config-dir",
            config.path().to_str().unwrap(),
            "--app-manifest-path",
            root.join("golem.yaml").to_str().unwrap(),
            "--yes",
            "exec",
            "orchestrate",
        ])
        .unwrap()
        .global_flags;
        let _working_directory = WorkingDirectoryGuard::acquire().await;
        let source =
            ApplicationSourceMode::ByRootManifest(flags.app_manifest_path.clone().unwrap());
        let ctx = Arc::new(Context::new(flags, None, source).await.unwrap());
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.join("golem-temp/operation.lock"))
            .unwrap();
        held.try_lock().unwrap();
        let before = snapshot(root);
        ctx.cancellation().token().cancel();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            ctx.app_handler()
                .cmd_custom_command(vec!["orchestrate".to_string()]),
        )
        .await
        .expect("Custom command lock acquisition must use the command's cancellation");
        assert!(format!("{:#}", result.unwrap_err()).contains("Operation cancelled"));
        assert_eq!(snapshot(root), before);
    }
}

#[test]
fn npm_preparation_records_its_lock_but_not_later_recipe_input_changes() {
    for changes_manifest in [false, true] {
        let project = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let root = project.path();
        std::fs::write(root.join("golem.yaml"),
            "manifestVersion: 2.0.0\napp: npm-final-inputs\nenvironments:\n  local: {server: local}\ncomponents:\n  app:main:\n    componentWasm: component.wasm\n    build:\n      - command: node build.cjs\n        sources: [build.cjs, seed.wasm]\n        targets: [component.wasm]\n      - command: node consumer.cjs\n"
        ).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"npm-final-inputs","version":"1.0.0","private":true}"#,
        )
        .unwrap();
        std::fs::write(
            root.join(".npmrc"),
            "offline=true\naudit=false\nfund=false\n",
        )
        .unwrap();
        std::fs::write(
            root.join("build.cjs"),
            format!(
                r#"
const fs = require('node:fs');
if ({changes_manifest} && !fs.existsSync('trace')) {{
    const pkg = JSON.parse(fs.readFileSync('package.json'));
    pkg.version = '2.0.0';
    fs.writeFileSync('package.json', JSON.stringify(pkg));
}}
fs.copyFileSync('seed.wasm', 'component.wasm');
fs.appendFileSync('trace', 'X');
"#
            ),
        )
        .unwrap();
        std::fs::write(root.join("consumer.cjs"),
            "const fs = require('node:fs'); fs.writeFileSync('prepared-version', JSON.parse(fs.readFileSync('package-lock.json')).version);"
        ).unwrap();
        let seed = wat::parse_str(include_str!(
            "../../../test-components/size-analysis/retention.wat"
        ))
        .unwrap();
        std::fs::write(root.join("seed.wasm"), &seed).unwrap();
        for iteration in 0..3 {
            let result = cli_command()
                .current_dir(root)
                .arg("--config-dir")
                .arg(config.path())
                .args(["--yes", "build", "--step", "build"])
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(root.join("package-lock.json").is_file());
            assert_eq!(
                std::fs::read_to_string(root.join("prepared-version")).unwrap(),
                if changes_manifest { "2.0.0" } else { "1.0.0" }
            );
            assert_eq!(std::fs::read(root.join("component.wasm")).unwrap(), seed);
            assert_eq!(
                std::fs::read_to_string(root.join("trace")).unwrap(),
                if changes_manifest && iteration > 0 {
                    "XX"
                } else {
                    "X"
                }
            );
        }
    }
}

#[test]
fn npm_configuration_changes_match_clean_dependency_preparation() {
    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let root = project.path();
    std::fs::write(root.join("golem.yaml"),
        "manifestVersion: 2.0.0\napp: npm-configuration\nenvironments:\n  local: {server: local}\ncomponents:\n  app:main:\n    componentWasm: component.wasm\n    build:\n      - command: node build.cjs\n        sources: [build.cjs, seed.wasm]\n        targets: [component.wasm, dependency.txt]\n"
    ).unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"npm-configuration","version":"1.0.0","private":true,"devDependencies":{"local-dev":"file:./local-dev"}}"#,
    )
    .unwrap();
    std::fs::create_dir(root.join("local-dev")).unwrap();
    std::fs::write(
        root.join("local-dev/package.json"),
        r#"{"name":"local-dev","version":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::write(root.join("build.cjs"),
        "const fs = require('node:fs'); fs.copyFileSync('seed.wasm', 'component.wasm'); fs.writeFileSync('dependency.txt', String(fs.existsSync('node_modules/local-dev/package.json'))); fs.appendFileSync('trace', 'X');"
    ).unwrap();
    let seed = wat::parse_str(include_str!(
        "../../../test-components/size-analysis/retention.wat"
    ))
    .unwrap();
    std::fs::write(root.join("seed.wasm"), &seed).unwrap();
    let build = || {
        let result = cli_command()
            .current_dir(root)
            .arg("--config-dir")
            .arg(config.path())
            .args(["--yes", "build", "--step", "build"])
            .env("NPM_CONFIG_OFFLINE", "true")
            .env("NPM_CONFIG_AUDIT", "false")
            .env("NPM_CONFIG_FUND", "false")
            .env("NPM_CONFIG_USERCONFIG", root.join("no-user-npmrc"))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    let mut expected_runs = 0;
    for (npmrc, expected_dependency) in [
        (None, "true"),
        (Some(""), "true"),
        (Some("omit=dev\n"), "false"),
        (Some("include=dev\n"), "true"),
        (Some("omit=dev\n"), "false"),
        (None, "true"),
    ] {
        match npmrc {
            Some(contents) => std::fs::write(root.join(".npmrc"), contents).unwrap(),
            None if root.join(".npmrc").exists() => {
                std::fs::remove_file(root.join(".npmrc")).unwrap();
            }
            None => {}
        }
        build();
        expected_runs += 1;
        let warm = std::fs::read_to_string(root.join("dependency.txt")).unwrap();
        assert_eq!(warm, expected_dependency, "configuration {npmrc:?}");
        assert_eq!(std::fs::read(root.join("component.wasm")).unwrap(), seed);
        assert_eq!(
            std::fs::read_to_string(root.join("trace")).unwrap(),
            "X".repeat(expected_runs),
            "configuration {npmrc:?} must invalidate the command"
        );
        build();
        assert_eq!(
            std::fs::read_to_string(root.join("trace")).unwrap(),
            "X".repeat(expected_runs),
            "unchanged configuration {npmrc:?} must keep the command up to date"
        );
        std::fs::remove_dir_all(root.join("node_modules")).unwrap();
        std::fs::remove_file(root.join("component.wasm")).unwrap();
        build();
        expected_runs += 1;
        assert_eq!(
            std::fs::read_to_string(root.join("dependency.txt")).unwrap(),
            warm,
            "warm and clean dependency preparation must agree for {npmrc:?}"
        );
    }
}

#[test]
async fn command_requirements_keep_preparations_scoped_to_each_command() {
    use clap::Parser;
    use golem_cli::app::build::plan::{BuildOperation, BuildRequirement, CommonDependencies};
    use golem_cli::app::build::{BuildExecution, inspect_build_requirements};
    use golem_cli::app::context::BuildContext;
    use golem_cli::command::GolemCliCommand;
    use golem_cli::context::Context;
    use golem_cli::model::app::{AppBuildStep, ApplicationComponentSelectMode, BuildConfig};

    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let _working_directory = WorkingDirectoryGuard::acquire().await;
    let root = project.path();
    let manifest = root.join("golem.yaml");
    std::fs::create_dir(root.join("nested")).unwrap();
    std::fs::write(
        &manifest,
        r#"
manifestVersion: 2.0.0
app: command-requirements
environments:
  local: {server: local}
components:
  app:main:
    componentWasm: component.wasm
    build:
      - command: node first.cjs
      - command: moon build
        dir: nested
      - command: ordinary-build-tool
"#,
    )
    .unwrap();
    let flags = GolemCliCommand::try_parse_from([
        "golem-cli",
        "--config-dir",
        config.path().to_str().unwrap(),
        "--app-manifest-path",
        manifest.to_str().unwrap(),
        "build",
    ])
    .unwrap()
    .global_flags;
    let context = Context::new(flags, None, ApplicationSourceMode::ByRootManifest(manifest))
        .await
        .unwrap();
    context
        .app_context_lock_mut()
        .await
        .unwrap()
        .some_or_err_mut()
        .unwrap()
        .select_components(&ApplicationComponentSelectMode::All)
        .unwrap();
    let application = context.app_context_lock().await;
    let config = BuildConfig::new().with_steps_filter([AppBuildStep::Build].into());
    let execution = BuildExecution::default();
    let build = BuildContext::new(application.some_or_err().unwrap(), &config, &execution);
    let before = snapshot(root);
    let plan = inspect_build_requirements(&build).await.unwrap();
    let stage = plan.stage(&"app:main".parse().unwrap()).unwrap();
    let npm = stage
        .actions
        .iter()
        .find(|action| {
            matches!(
                &action.operation,
                BuildOperation::Dependencies(CommonDependencies::Npm(_))
            )
        })
        .unwrap();
    assert_eq!(
        npm.inputs,
        ["package.json", "package-lock.json", ".npmrc"].map(|input| root.join(input))
    );
    let commands = stage
        .actions
        .iter()
        .filter_map(|action| {
            let BuildOperation::Command(_) = &action.operation else {
                return None;
            };
            Some(
                action
                    .requirements
                    .iter()
                    .filter_map(|requirement| match requirement {
                        BuildRequirement::Preparation { preparation } => Some(preparation.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        commands,
        vec![
            vec![CommonDependencies::Npm(root.to_path_buf())],
            vec![
                CommonDependencies::Moon(root.to_path_buf()),
                CommonDependencies::Moon(root.join("nested"))
            ],
            vec![],
        ]
    );
    assert_eq!(snapshot(root), before);
}

#[test]
fn directory_recreation_reselects_moon_dependency_preparation() {
    for ancestor_module in [false, true] {
        let project = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let root = project.path();
        std::fs::create_dir(root.join("nested")).unwrap();
        std::fs::write(root.join("nested/moon.mod"), "name = \"example/nested\"\n").unwrap();
        if ancestor_module {
            std::fs::write(root.join("moon.mod"), "name = \"example/root\"\n").unwrap();
        }
        std::fs::write(root.join("golem.yaml"), format!(
            "manifestVersion: 2.0.0\napp: recreated-module\nenvironments:\n  local: {{server: local}}\ncomponents:\n  app:main:\n    componentWasm: component.wasm\n    build:\n      - command: moon version\n        dir: nested\n        rmdirs: ['{directory}']\n        mkdirs: ['{directory}']\n",
            directory = root.join("nested").display(),
        )
        ).unwrap();
        let seed = wat::parse_str(include_str!(
            "../../../test-components/size-analysis/retention.wat"
        ))
        .unwrap();
        std::fs::write(root.join("component.wasm"), seed).unwrap();
        let result = cli_command()
            .current_dir(root)
            .arg("--config-dir")
            .arg(config.path())
            .args(["--yes", "build", "--step", "build"])
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(result.status.success(), "{ancestor_module}: {text}");
        assert!(!root.join("nested/moon.mod").exists());
        assert_eq!(
            text.contains("moon tree --package --target wasm"),
            ancestor_module,
            "{text}"
        );
    }
}

#[test]
fn serial_recipes_share_preparation_and_ignore_manifest_insertion_order() {
    for (reverse, fail) in [(false, false), (true, false), (false, true)] {
        let project = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let mut components = String::new();
        for name in if reverse { ["b", "a"] } else { ["a", "b"] } {
            std::fs::create_dir(project.path().join(name)).unwrap();
            components.push_str(&format!(
                "  app:{name}:\n    dir: {name}\n    componentWasm: component.wasm\n    build:\n      - command: node record.cjs {name} first\n        dir: ..\n        env:\n          PLAN_DUMP_PRIVATE: not-for-plan-output\n      - command: node record.cjs {name} second\n        dir: ..\n"
            ));
        }
        std::fs::write(project.path().join("golem.yaml"), format!(
            "manifestVersion: 2.0.0\napp: serial-recipes\nenvironments:\n  local:\n    server: local\ncomponents:\n{components}"
        )).unwrap();
        std::fs::write(project.path().join("package.json"),
            r#"{"name":"serial-recipes","version":"0.0.0","private":true,"scripts":{"postinstall":"node record.cjs prepare","record":"node record.cjs"}}"#
        ).unwrap();
        std::fs::write(
            project.path().join(".npmrc"),
            "audit=false\nfund=false\noffline=true\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("record.cjs"),
            r#"
const fs = require('node:fs');
const [name, step] = process.argv.slice(2);
fs.appendFileSync('trace', step ? `${name}:${step}\n` : `${name}\n`);
if (name === 'prepare') fs.mkdirSync('node_modules', {recursive: true});
if (name === 'a' && fs.existsSync('fail')) throw new Error('expected producer failure');
if (step === 'second') fs.copyFileSync('seed.wasm', `${name}/component.wasm`);
"#,
        )
        .unwrap();
        let seed = wat::parse_str(include_str!(
            "../../../test-components/size-analysis/retention.wat"
        ))
        .unwrap();
        std::fs::write(project.path().join("seed.wasm"), &seed).unwrap();
        if fail {
            std::fs::write(project.path().join("fail"), "").unwrap();
        }
        let before = snapshot(project.path());
        let check = cli_command()
            .current_dir(project.path())
            .arg("--config-dir")
            .arg(config.path())
            .args(["--yes", "build", "--step", "check"])
            .output()
            .unwrap();
        assert!(
            check.status.success(),
            "{}",
            String::from_utf8_lossy(&check.stderr)
        );
        assert_eq!(snapshot(project.path()), before);
        let check_text = format!(
            "{}{}",
            String::from_utf8_lossy(&check.stdout),
            String::from_utf8_lossy(&check.stderr)
        );
        assert!(!check_text.contains("checked host build stages"));
        assert!(!check_text.contains("not-for-plan-output"), "{check_text}");
        assert!(!check_text.contains("Executing external command"));
        if !reverse && !fail {
            let debug = cli_command()
                .current_dir(project.path())
                .env("GOLEM_LOG_FILTER", "golem_cli::app::build=debug")
                .arg("--config-dir")
                .arg(config.path())
                .args(["--yes", "build", "--step", "check"])
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&debug.stdout),
                String::from_utf8_lossy(&debug.stderr)
            );
            assert!(debug.status.success(), "{text}");
            assert!(text.contains("Checked build stage"), "{text}");
            assert!(text.contains("Checked build action"), "{text}");
            assert!(text.contains("selection_rules"), "{text}");
            assert!(!text.contains("not-for-plan-output"), "{text}");
            assert_eq!(snapshot(project.path()), before);
        }
        let output = cli_command()
            .current_dir(project.path())
            .arg("--config-dir")
            .arg(config.path())
            .args(["--yes", "build", "--step", "build"])
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.success(), !fail, "{text}");
        assert_eq!(
            std::fs::read_to_string(project.path().join("trace")).unwrap(),
            if fail {
                "prepare\na:first\n"
            } else {
                "prepare\na:first\na:second\nb:first\nb:second\n"
            },
            "{text}"
        );
        if fail {
            assert!(text.contains("expected producer failure"), "{text}");
            assert!(!project.path().join("a/component.wasm").exists());
            assert!(!project.path().join("b/component.wasm").exists());
        } else {
            for name in ["a", "b"] {
                assert_eq!(
                    std::fs::read(project.path().join(format!("{name}/component.wasm"))).unwrap(),
                    seed
                );
            }
            assert!(!text.contains("checked host build stages"), "{text}");
            let manifest = project.path().join("golem.yaml");
            let mut value: serde_yaml::Value =
                serde_yaml::from_str(&std::fs::read_to_string(&manifest).unwrap()).unwrap();
            value["components"]["app:b"]["dependencies"] =
                serde_yaml::from_str("agents: ['app:a/Producer']").unwrap();
            std::fs::write(&manifest, serde_yaml::to_string(&value).unwrap()).unwrap();
            for steps in [
                vec!["--step", "build"],
                vec!["--step", "check", "--step", "build"],
            ] {
                std::fs::write(project.path().join("trace"), "").unwrap();
                let result = cli_command()
                    .current_dir(project.path())
                    .arg("--config-dir")
                    .arg(config.path())
                    .args(["--yes", "build", "app:b"])
                    .args(steps)
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "{}",
                    String::from_utf8_lossy(&result.stderr)
                );
                assert_eq!(
                    std::fs::read_to_string(project.path().join("trace")).unwrap(),
                    "b:first\nb:second\n"
                );
            }
        }
    }
}

#[test]
fn cold_middleware_bootstrap_uses_real_discovery_and_rejects_late_duplicates() {
    let seeds = tempfile::tempdir().unwrap();
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("test-data/build-plan/middleware-bootstrap");
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../sdks/rust/golem-rust")
        .canonicalize()
        .unwrap();
    std::fs::create_dir(seeds.path().join("src")).unwrap();
    std::fs::copy(fixture.join("src/lib.rs"), seeds.path().join("src/lib.rs")).unwrap();
    let manifest = std::fs::read_to_string(fixture.join("Cargo.toml")).unwrap();
    std::fs::write(
        seeds.path().join("Cargo.toml"),
        manifest.replace("__GOLEM_RUST_PATH__", sdk.to_str().unwrap()),
    )
    .unwrap();
    for (name, features) in [
        ("r-x", "provider,x"),
        ("r-y", "provider,y"),
        ("r", "provider"),
        ("x", "x"),
        ("y", "y"),
        ("alias-x", "alias-x"),
        ("empty", ""),
    ] {
        let output = Command::new("cargo")
            .current_dir(seeds.path())
            .args(["build", "--target", "wasm32-wasip2", "--features", features])
            .env("CARGO_BUILD_JOBS", "2")
            .env("CARGO_INCREMENTAL", "0")
            .env("CARGO_TARGET_DIR", seeds.path().join("target"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "seed {name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        std::fs::copy(
            seeds
                .path()
                .join("target/wasm32-wasip2/debug/middleware_bootstrap.wasm"),
            seeds.path().join(format!("{name}.wasm")),
        )
        .unwrap();
    }

    let mut generated_apis = Vec::new();
    for (r, p, q, scope, expected, trace) in [
        ("r-x", "empty", "y", None, "ok", "r\nq\np\n"),
        ("r-y", "x", "empty", None, "ok", "r\np\nq\n"),
        (
            "r-x",
            "x",
            "y",
            None,
            "defined by multiple components",
            "r\nq\np\n",
        ),
        (
            "r-x",
            "alias-x",
            "y",
            None,
            "defined by multiple components",
            "r\nq\np\n",
        ),
        (
            "r",
            "x",
            "y",
            None,
            "unresolved build dependency cycle",
            "r\n",
        ),
        (
            "r",
            "empty",
            "empty",
            Some("app:r"),
            "was not discovered",
            "r\n",
        ),
        (
            "r-x",
            "empty",
            "y",
            Some("app:r"),
            "was not discovered",
            "r\n",
        ),
        (
            "failed-r",
            "empty",
            "y",
            None,
            "expected producer failure",
            "r\n",
        ),
    ] {
        let project = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.path().join("inputs")).unwrap();
        for (name, seed) in [("r", r), ("p", p), ("q", q)] {
            std::fs::create_dir(project.path().join(name)).unwrap();
            let seed = if seed == "failed-r" { "r-x" } else { seed };
            std::fs::copy(
                seeds.path().join(format!("{seed}.wasm")),
                project.path().join(format!("inputs/{name}.wasm")),
            )
            .unwrap();
        }
        if r == "failed-r" {
            std::fs::write(project.path().join("fail"), "").unwrap();
            std::fs::copy(
                project.path().join("inputs/r.wasm"),
                project.path().join("r/component.wasm"),
            )
            .unwrap();
        }
        std::fs::write(
            project.path().join("build.cjs"),
            r#"
const fs = require('node:fs');
const [name, dependency] = process.argv.slice(2);
if (dependency) {
    const root = `../golem-temp/bridge-sdk/rust/internal/${dependency}-tool-guest-client`;
    if (!fs.existsSync(`${root}/Cargo.toml`)) throw new Error(`bridge not ready for ${name}`);
}
fs.appendFileSync('../trace', `${name}\n`);
if (name === 'r' && fs.existsSync('../fail')) throw new Error('expected producer failure');
fs.copyFileSync(`../inputs/${name}.wasm`, 'component.wasm');
"#,
        )
        .unwrap();
        let declaration = scope
            .map(|scope| serde_json::json!({"component": scope}))
            .unwrap_or_else(|| serde_json::json!({}));
        let mut manifest = serde_json::json!({
            "manifestVersion": "2.0.0", "app": "cold-bootstrap",
            "environments": {"local": {"server": "local"}},
            "components": {},
            "tools": {
                "tool-x": {"component": "app:r", "filesystemAccess": "allowed", "middleware": [{"name": "layer-x", "filesystemAccess": "allowed"}]},
                "tool-y": {"component": "app:r", "filesystemAccess": "allowed", "middleware": [{"name": "layer-y", "filesystemAccess": "allowed"}]},
                "middleware": {"layer-x": declaration, "layer-y": declaration}
            }
        });
        for (name, dependency) in [("r", None), ("p", Some("tool-y")), ("q", Some("tool-x"))] {
            let mut component = serde_json::json!({
                "dir": name, "templates": "rust", "buildMergeMode": "replace", "componentWasm": "component.wasm",
                "build": [{"command": format!("node ../build.cjs {name} {}", dependency.unwrap_or_default())}]
            });
            if let Some(dependency) = dependency {
                component["dependencies"] =
                    serde_json::json!({"tools": [format!("app:r/{dependency}")]});
            }
            manifest["components"][format!("app:{name}")] = component;
        }
        std::fs::write(
            project.path().join("golem.yaml"),
            serde_yaml::to_string(&manifest).unwrap(),
        )
        .unwrap();
        assert!(
            !project
                .path()
                .join("golem-temp/extracted-component-metadata")
                .exists()
        );
        let output = cli_command()
            .current_dir(project.path())
            .arg("--config-dir")
            .arg(config.path())
            .args(["--yes", "build", "--step", "build", "--step", "gen-bridge"])
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            output.status.success(),
            expected == "ok",
            "{r}/{p}/{q} {scope:?}: {text}\nDiscovered metadata: {:?}",
            snapshot(
                &project
                    .path()
                    .join("golem-temp/extracted-component-metadata")
            )
            .into_iter()
            .filter(|(path, _)| path
                .extension()
                .is_some_and(|extension| extension == "json"))
            .map(|(path, bytes)| (path, String::from_utf8_lossy(&bytes).into_owned()))
            .collect::<Vec<_>>()
        );
        if expected != "ok" {
            assert!(text.contains(expected), "{r}/{p}/{q} {scope:?}: {text}");
        }
        assert_eq!(
            std::fs::read_to_string(project.path().join("trace")).unwrap(),
            trace,
            "{text}"
        );
        for name in trace.lines() {
            assert_eq!(
                std::fs::read(project.path().join(format!("{name}/component.wasm"))).unwrap(),
                std::fs::read(project.path().join(format!("inputs/{name}.wasm"))).unwrap()
            );
        }
        if r == "failed-r" {
            assert!(!project.path().join("p/component.wasm").exists());
            assert!(!project.path().join("q/component.wasm").exists());
            assert!(!project.path().join("golem-temp/bridge-sdk").exists());
            assert!(
                !project
                    .path()
                    .join("golem-temp/extracted-component-metadata")
                    .exists()
            );
        }
        if expected == "ok" {
            generated_apis.push(["tool-x", "tool-y"].map(|name| {
                std::fs::read(project.path().join(format!(
                    "golem-temp/bridge-sdk/rust/internal/{name}-tool-guest-client/src/lib.rs"
                )))
                .unwrap()
            }));
        }
    }
    assert_eq!(
        generated_apis[0], generated_apis[1],
        "transparent middleware placement must not change the generated APIs"
    );
}

#[test]
fn check_rejects_duplicate_manifest_sources_without_filename_precedence_or_writes() {
    for included in ["a.yaml", "z.yaml"] {
        for (fragment, duplicate) in [
            ("app: shadow\n", true),
            ("environments:\n  local:\n    server: cloud\n", true),
            ("environments:\n  remote:\n    server: cloud\n", false),
        ] {
            let project = tempfile::tempdir().unwrap();
            let config = tempfile::tempdir().unwrap();
            std::fs::write(project.path().join("golem.yaml"), format!(
                "manifestVersion: {}\napp: primary\nincludes: [{included}]\nenvironments:\n  local:\n    server: local\ncomponents:\n  app:main:\n    componentWasm: seed.wasm\n",
                golem_cli::versions::sdk::MANIFEST
            )).unwrap();
            std::fs::write(
                project.path().join(included),
                format!(
                    "manifestVersion: {}\n{fragment}",
                    golem_cli::versions::sdk::MANIFEST
                ),
            )
            .unwrap();
            std::fs::write(
                project.path().join("seed.wasm"),
                wat::parse_str("(component)").unwrap(),
            )
            .unwrap();
            let before = snapshot(project.path());
            let output = cli_command()
                .current_dir(project.path())
                .arg("--config-dir")
                .arg(config.path())
                .args(["--yes", "build", "--step", "check"])
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(output.status.success(), !duplicate, "{fragment}: {text}");
            if duplicate {
                for expected in ["multiple sources", "golem.yaml", included] {
                    assert!(text.contains(expected), "{text}");
                }
            }
            assert_eq!(snapshot(project.path()), before, "{text}");
        }
    }
}

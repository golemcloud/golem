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

use crate::app::build::check::DependencyFixStep;
use crate::app::context::BuildContext;
use crate::app::edit;
use crate::fs;
use crate::model::language::GuestLanguage;
use crate::sdk_overrides::{GO_CORE_MODULE, GO_SDK_MODULE, SdkOverrides};
use crate::versions;
use anyhow::{Context, anyhow, bail};
use sha2::{Digest, Sha256};
use std::path::Path;

/// Reconcile each Go component's `go.mod` SDK dependency with the active SDK
/// overrides — mirrors the Rust `Cargo.toml` and TS `package.json` fix steps, so
/// a committed Go app picks up `GOLEM_GO_PATH`/`GOLEM_GO_VERSION` on build rather
/// than only at `golem new`.
///
/// Simpler than Rust: Go has no workspace concept, so each component is a
/// standalone module edited independently. `go.mod` sits exactly at the
/// component dir: `module/` in a single-component application, the
/// component's own directory in a multi-component one.
pub(super) fn plan_go_mod_fix_steps(
    ctx: &BuildContext<'_>,
    overrides: &SdkOverrides,
) -> anyhow::Result<Vec<DependencyFixStep>> {
    let version = overrides.go_sdk_dep();
    let replace_path = overrides.go_sdk_path.as_deref();
    // The guest SDK depends on the shared core module, and a `replace` in a
    // dependency's go.mod is ignored — so a component resolving the SDK from a
    // checkout has to point at core itself too. The path is derived rather
    // than configured, so one override still points a whole build at a
    // checkout.
    let core_replace_path = overrides.go_core_path_override();

    let mut steps = Vec::new();
    for component_name in ctx.application_context().selected_component_names() {
        let component = ctx.application().component(component_name);
        if component.guest_language() != Some(GuestLanguage::Go) {
            continue;
        }

        let go_mod_path = component.component_dir().join("go.mod");
        if !go_mod_path.exists() {
            continue;
        }

        let original = fs::read_to_string(&go_mod_path)?;
        let new = edit::go_mod::reconcile_sdk_dependency(
            &original,
            GO_SDK_MODULE,
            &version,
            replace_path,
        );
        // `go mod tidy` adds the core `require` on the next build, since the
        // SDK pulls it in; what it cannot infer is where a checkout lives.
        let new = edit::go_mod::reconcile_sdk_dependency(
            &new,
            GO_CORE_MODULE,
            &version,
            core_replace_path.as_deref(),
        );
        // The bindings' async runtime comes from Golem's fork; the SDK requires
        // the upstream module, so only the replace is needed here.
        let new = edit::go_mod::reconcile_replace(
            &new,
            versions::go_dep::GO_PKG_MODULE,
            Some(versions::go_dep::GO_PKG_FORK),
        );

        // A trailing-whitespace-only difference is not a semantic dependency
        // change — the reconciler always normalizes to a single trailing
        // newline, but a freshly generated go.mod can carry a trailing blank
        // line (e.g. an empty replace placeholder in version mode). Skipping it
        // avoids a spurious go.mod-change confirmation on the first build.
        if new.trim_end() != original.trim_end() {
            steps.push(DependencyFixStep {
                path: go_mod_path,
                current: original,
                new,
            });
        }
    }

    Ok(steps)
}

/// Refuses a Go SDK checkout whose generated bindings do not match its WIT or generator.
///
/// The bindings in `internal/wit` are not tracked by Git. Without this check, bindings left
/// from an older WIT or generator can still compile and give a component a wrong memory
/// layout. `dev-tools/go-bindgen` writes the record in `internal/wit/.wit-inputs` as the last
/// step of a generation. Its `wit/` lines must equal the current `wit/` files; every other line
/// names a generator source or generated file, relative to the SDK, whose hash must still match.
pub(super) fn check_go_sdk_bindings(sdk_path: &Path) -> anyhow::Result<()> {
    const HINT: &str = "Run `cargo make generate-sdk-go-bindings` in the Golem repository";
    if !sdk_path.join("wit").is_dir() {
        bail!(
            "{} is not a Go SDK checkout: it has no wit directory",
            sdk_path.display()
        );
    }
    let record_path = sdk_path.join("internal/wit/.wit-inputs");
    let recorded = match std::fs::read_to_string(&record_path) {
        Ok(recorded) => recorded,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => bail!(
            "The Go SDK at {} has no generated WIT bindings\nHint: {HINT}",
            sdk_path.display()
        ),
        Err(err) => {
            return Err(anyhow!(err).context(format!("reading {}", record_path.display())));
        }
    };
    let mut files = Vec::new();
    collect_wit(sdk_path, "wit", &mut files)?;
    let mut has_bindings = false;
    for line in recorded.lines() {
        let path = line.split_once("  ").map_or(line, |(_, path)| path);
        has_bindings |= path.starts_with("internal/wit/");
        if !path.starts_with("wit/") {
            // Omitting a missing file makes the comparison fail even when its hash is for
            // empty contents, as can occur with generated assembly files.
            if let Ok(contents) = std::fs::read(sdk_path.join(path)) {
                files.push((path.to_string(), contents));
            }
        }
    }
    files.sort();
    let current: String = files
        .into_iter()
        .map(|(path, contents)| format!("{:x}  {path}\n", Sha256::digest(contents)))
        .collect();
    if !has_bindings || current != recorded {
        bail!(
            "The generated WIT bindings of the Go SDK at {} are stale\nHint: {HINT}",
            sdk_path.display()
        );
    }
    Ok(())
}

/// Adds every `.wit` file at or below `path` under `base`, following symbolic links, keyed by
/// its `/`-separated path relative to `base`. `dev-tools/go-bindgen` walks `wit/` the same way.
fn collect_wit(base: &Path, path: &str, files: &mut Vec<(String, Vec<u8>)>) -> anyhow::Result<()> {
    let full = base.join(path);
    let read_error = || format!("reading {}", full.display());
    if !std::fs::metadata(&full).with_context(read_error)?.is_dir() {
        files.push((
            path.to_string(),
            std::fs::read(&full).with_context(read_error)?,
        ));
        return Ok(());
    }
    for entry in std::fs::read_dir(&full).with_context(read_error)? {
        let name = entry.with_context(read_error)?.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| anyhow!("non-UTF-8 path in {}", full.display()))?;
        let child = format!("{path}/{name}");
        if name.ends_with(".wit") || std::fs::metadata(base.join(&child))?.is_dir() {
            collect_wit(base, &child, files)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn go_sdk_bindings_check_refuses_missing_and_stale_bindings() {
        let root = tempfile::tempdir().unwrap();
        let write = |path: &str, contents: &str| {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        };
        let sdk = root.path().join("sdks/go/golem");
        let check = || check_go_sdk_bindings(&sdk).map_err(|err| err.to_string());

        let not_sdk = check().unwrap_err();
        assert!(not_sdk.contains("not a Go SDK checkout"), "{not_sdk}");

        write("sdks/go/golem/wit/main.wit", "m");
        write("sdks/go/golem/wit/deps/b/x.wit", "x");
        write("sdks/go/golem/wit/deps.toml", "ignored");
        for path in [
            "dev-tools/Cargo.lock",
            "dev-tools/go-bindgen/Cargo.lock",
            "dev-tools/go-bindgen/Cargo.toml",
            "dev-tools/go-bindgen/src/main.rs",
            "dev-tools/go-bindgen-fixup/Cargo.toml",
            "dev-tools/go-bindgen-fixup/src/lib.rs",
        ] {
            write(path, "g");
        }
        let missing = check().unwrap_err();
        assert!(missing.contains("no generated WIT bindings"), "{missing}");

        // The record that dev-tools/go-bindgen writes for this tree.
        let g = "cd0aa9856147b6c5b4ff2b7dfee5da20aa38253099ef1b4a64aced233c9afe29";
        write(
            "sdks/go/golem/internal/wit/.wit-inputs",
            &format!(
                "{g}  ../../../dev-tools/Cargo.lock\n\
                 {g}  ../../../dev-tools/go-bindgen-fixup/Cargo.toml\n\
                 {g}  ../../../dev-tools/go-bindgen-fixup/src/lib.rs\n\
                 {g}  ../../../dev-tools/go-bindgen/Cargo.lock\n\
                 {g}  ../../../dev-tools/go-bindgen/Cargo.toml\n\
                 {g}  ../../../dev-tools/go-bindgen/src/main.rs\n\
                 e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  internal/wit/package/empty.s\n\
                 {g}  internal/wit/package/wit_bindings.go\n\
                 2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881  wit/deps/b/x.wit\n\
                 62c66a7a5dd70c3146618063c344e531e6d4b59e379808443ce962b3abd63c5a  wit/main.wit\n"
            ),
        );
        let stamp_only = check().unwrap_err();
        assert!(stamp_only.contains("are stale"), "{stamp_only}");
        write("sdks/go/golem/internal/wit/package/wit_bindings.go", "g");
        write("sdks/go/golem/internal/wit/package/empty.s", "");
        check().unwrap();

        let stale = |change: &dyn Fn()| {
            change();
            let error = check().unwrap_err();
            assert!(error.contains("are stale"), "{error}");
        };
        stale(&|| {
            write(
                "sdks/go/golem/internal/wit/package/wit_bindings.go",
                "changed",
            )
        });
        write("sdks/go/golem/internal/wit/package/wit_bindings.go", "g");
        stale(&|| std::fs::remove_file(sdk.join("internal/wit/package/wit_bindings.go")).unwrap());
        write("sdks/go/golem/internal/wit/package/wit_bindings.go", "g");
        stale(&|| std::fs::remove_file(sdk.join("internal/wit/package/empty.s")).unwrap());
        write("sdks/go/golem/internal/wit/package/empty.s", "");
        check().unwrap();
        stale(&|| write("sdks/go/golem/wit/deps/b/y.wit", "y"));
        std::fs::remove_file(sdk.join("wit/deps/b/y.wit")).unwrap();
        check().unwrap();
        stale(&|| write("dev-tools/go-bindgen-fixup/src/lib.rs", "changed"));
        write("dev-tools/go-bindgen-fixup/src/lib.rs", "g");
        stale(&|| {
            std::fs::remove_file(root.path().join("dev-tools/go-bindgen/Cargo.lock")).unwrap()
        });
        write("dev-tools/go-bindgen/Cargo.lock", "g");
        check().unwrap();
        stale(&|| write("sdks/go/golem/wit/main.wit", "changed"));
    }
}

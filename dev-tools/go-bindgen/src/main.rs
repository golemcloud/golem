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

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::{env, fs};
use wit_bindgen_core::{Files, wit_parser::Resolve};

const USAGE: &str = "usage: go-bindgen <wit> <output> | go-bindgen stamp <sdk> <output> | go-bindgen check <sdk> <output>";

fn main() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [command, sdk, output] if command == "stamp" => fs::write(
            Path::new(output).join(".wit-inputs"),
            binding_inputs(Path::new(sdk), Path::new(output))?,
        )
        .context("writing the binding inputs record"),
        // Stale bindings are an expected status for the generation task, not an error:
        // exit 1 without anyhow's "Error:" prefix so a successful regeneration is not misleading.
        [command, sdk, output] if command == "check" => {
            let recorded = fs::read_to_string(Path::new(output).join(".wit-inputs")).ok();
            let has_bindings = recorded
                .as_ref()
                .is_some_and(|record| record.lines().any(|line| line.contains("  internal/wit/")));
            if !has_bindings || recorded != Some(binding_inputs(Path::new(sdk), Path::new(output))?)
            {
                eprintln!(
                    "The bindings in {} are missing or stale",
                    Path::new(output).display()
                );
                std::process::exit(1);
            }
            Ok(())
        }
        [wit, output] => generate(Path::new(wit), Path::new(output)),
        _ => bail!(USAGE),
    }
}

fn generate(wit: &Path, output: &Path) -> Result<()> {
    let mut resolve = Resolve {
        all_features: true,
        ..Default::default()
    };
    let (package, _) = resolve.push_path(wit)?;
    let sdk_package = resolve.packages[package].name.namespace == "golem"
        && resolve.packages[package].name.name == "agent-guest";
    let world = resolve.select_world(&[package], sdk_package.then_some("bindings"))?;
    let mut files = Files::default();
    let generate_world = |resolve: &mut Resolve, world, files: &mut Files| {
        wit_bindgen_go::Opts {
            pkg_name: Some("github.com/golemcloud/golem/sdks/go/golem/internal/wit".into()),
            export_pkg_name: Some(
                "github.com/golemcloud/golem/sdks/go/golem/internal/exports".into(),
            ),
            format: wit_bindgen_go::Format::False,
            outline_memory: true,
            cancellable_imports: vec![
                "golem:agent/host@2.0.0#[method]wasm-rpc.invoke-and-await".into(),
            ],
            ..Default::default()
        }
        .build()
        .generate(resolve, world, files)
    };
    generate_world(&mut resolve, world, &mut files)?;

    const GLUE: &str = "wit_exports/wit_exports.go";
    if sdk_package {
        // The Go linker retains every wasmexport in a linked package, even if the
        // component's world does not export its interface.
        files.remove(GLUE);
        for (world_name, glue_path) in [
            ("golem:agent-guest/agent-guest", GLUE),
            (
                "golem:agent-guest/oplog-processor-guest",
                "wit_processor_exports/wit_exports.go",
            ),
        ] {
            let world = resolve.select_world(&[package], Some(world_name))?;
            let mut bindings = Files::default();
            generate_world(&mut resolve, world, &mut bindings)?;
            files.push(
                glue_path,
                &bindings.remove(GLUE).context("missing world export glue")?,
            );
        }
    }

    // Generate successfully before replacing the old bindings.
    if output.exists() {
        fs::remove_dir_all(output)?;
    }
    for (name, contents) in files.iter() {
        let path = output.join(name);
        fs::create_dir_all(path.parent().context("generated file has no parent")?)?;
        fs::write(path, contents)?;
    }
    Ok(())
}

/// The generator sources, relative to the SDK module directory (`sdks/go/golem`), with the
/// file name suffix that selects files under a directory.
const GENERATOR_INPUTS: [(&str, &str); 6] = [
    ("../../../dev-tools/Cargo.lock", ""),
    ("../../../dev-tools/go-bindgen/Cargo.lock", ""),
    ("../../../dev-tools/go-bindgen/Cargo.toml", ""),
    ("../../../dev-tools/go-bindgen/src", ".rs"),
    ("../../../dev-tools/go-bindgen-fixup/Cargo.toml", ""),
    ("../../../dev-tools/go-bindgen-fixup/src", ".rs"),
];

/// Records the SHA-256 of the WIT, generator sources, and generated files in `sha256sum`
/// format, sorted by SDK-relative path. Outputs always use `internal/wit/` paths so a
/// generation into another directory produces the same record. The record itself is excluded.
/// golem-cli recomputes the `wit/` lines and checks the other listed files.
fn binding_inputs(sdk: &Path, output: &Path) -> Result<String> {
    let mut files = Vec::new();
    for (path, suffix) in [("wit", ".wit")].into_iter().chain(GENERATOR_INPUTS) {
        collect(sdk, path, suffix, &mut files)?;
    }
    let mut generated = Vec::new();
    collect(output, ".", "", &mut generated)?;
    files.extend(generated.into_iter().filter_map(|(path, contents)| {
        let path = path.strip_prefix("./")?;
        (path != ".wit-inputs").then(|| (format!("internal/wit/{path}"), contents))
    }));
    files.sort();
    Ok(files
        .into_iter()
        .map(|(path, contents)| format!("{:x}  {path}\n", Sha256::digest(contents)))
        .collect())
}

/// Adds the file at `path` under `base`, or, for a directory, every file below it whose name
/// ends with `suffix`. Symbolic links are followed, as the WIT parser follows them.
fn collect(
    base: &Path,
    path: &str,
    suffix: &str,
    files: &mut Vec<(String, Vec<u8>)>,
) -> Result<()> {
    let full = base.join(path);
    if !fs::metadata(&full)
        .with_context(|| format!("reading {}", full.display()))?
        .is_dir()
    {
        let contents = fs::read(&full).with_context(|| format!("reading {}", full.display()))?;
        files.push((path.to_string(), contents));
        return Ok(());
    }
    for entry in fs::read_dir(&full).with_context(|| format!("reading {}", full.display()))? {
        let name = entry?.file_name();
        let name = name
            .to_str()
            .with_context(|| format!("non-UTF-8 path in {}", full.display()))?;
        let child = format!("{path}/{name}");
        if name.ends_with(suffix) || fs::metadata(base.join(&child))?.is_dir() {
            collect(base, &child, suffix, files)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generator_runtime_matches_guest_module() {
        let runtime = wit_bindgen_go::remote_pkg_version();
        let go_mod = include_str!("../../../sdks/go/golem/go.mod");
        assert!(
            go_mod.lines().any(|line| line
                .split_whitespace()
                .take(2)
                .eq(runtime.split_whitespace())),
            "the guest module must require the generator runtime: {runtime}"
        );
        let fork = go_mod
            .lines()
            .find_map(|line| line.strip_prefix("replace go.bytecodealliance.org/pkg => "))
            .unwrap();
        let versions = include_str!("../../../cli/golem-cli/src/versions.rs")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(versions.contains(&format!("pub const GO_PKG_FORK: &str = \"{fork}\";")));
    }

    // golem-cli's stale-binding check expects the same record for the same tree.
    #[test]
    fn binding_inputs_lists_sorted_wit_and_generator_hashes() {
        let root = env::temp_dir().join(format!("golem-go-bindgen-inputs-{}", std::process::id()));
        let sdk = root.join("sdks/go/golem");
        for (path, contents) in [
            ("sdks/go/golem/wit/main.wit", "m"),
            ("sdks/go/golem/wit/deps/b/x.wit", "x"),
            ("sdks/go/golem/wit/deps.toml", "ignored"),
            ("output/package/wit_bindings.go", "g"),
            ("output/package/empty.s", "x"),
            ("output/.wit-inputs", "ignored"),
            ("dev-tools/Cargo.lock", "g"),
            ("dev-tools/go-bindgen/Cargo.lock", "g"),
            ("dev-tools/go-bindgen/Cargo.toml", "g"),
            ("dev-tools/go-bindgen/src/main.rs", "g"),
            ("dev-tools/go-bindgen/src/notes.txt", "ignored"),
            ("dev-tools/go-bindgen-fixup/Cargo.toml", "g"),
            ("dev-tools/go-bindgen-fixup/src/lib.rs", "g"),
            ("dev-tools/dir-mirror/src/main.rs", "ignored"),
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        let g = "cd0aa9856147b6c5b4ff2b7dfee5da20aa38253099ef1b4a64aced233c9afe29";
        assert_eq!(
            binding_inputs(&sdk, &root.join("output")).unwrap(),
            format!(
                "{g}  ../../../dev-tools/Cargo.lock\n\
                 {g}  ../../../dev-tools/go-bindgen-fixup/Cargo.toml\n\
                 {g}  ../../../dev-tools/go-bindgen-fixup/src/lib.rs\n\
                 {g}  ../../../dev-tools/go-bindgen/Cargo.lock\n\
                 {g}  ../../../dev-tools/go-bindgen/Cargo.toml\n\
                 {g}  ../../../dev-tools/go-bindgen/src/main.rs\n\
                 2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881  internal/wit/package/empty.s\n\
                 {g}  internal/wit/package/wit_bindings.go\n\
                 2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881  wit/deps/b/x.wit\n\
                 62c66a7a5dd70c3146618063c344e531e6d4b59e379808443ce962b3abd63c5a  wit/main.wit\n"
            )
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn regenerates_bindings_without_touching_exports() {
        let root = env::temp_dir().join(format!("golem-go-bindgen-{}", std::process::id()));
        let wit = root.join("wit-src");
        let output = root.join("wit");
        let exports = root.join("exports");
        fs::create_dir_all(&exports).unwrap();
        fs::create_dir_all(&wit).unwrap();
        fs::write(exports.join("exports.go"), "hand-written exports").unwrap();
        fs::write(
            wit.join("test.wit"),
            "package golem:agent@2.0.0; interface host { record item { label: string, value: u32 } resource wasm-rpc { invoke-and-await: async func(values: list<item>) -> list<item>; other: async func(); } } interface api { use host.{item}; echo: func(values: list<item>) -> list<item>; } world test { import host; export api; }",
        )
        .unwrap();
        generate(&wit, &output).unwrap();
        let binding = output.join("golem_agent_host/wit_bindings.go");
        let before = fs::read(&binding).unwrap();
        let text = String::from_utf8_lossy(&before);
        assert!(text.contains("//go:noinline"));
        assert!(text.contains("InvokeAndAwaitWithContext("));
        assert!(text.contains("witAsync.SubtaskWaitContext("));
        assert!(!text.contains("OtherWithContext("));
        let glue = fs::read_to_string(output.join("wit_exports/wit_exports.go")).unwrap();
        assert!(glue.contains("github.com/golemcloud/golem/sdks/go/golem/internal/wit"));
        assert!(glue.contains("github.com/golemcloud/golem/sdks/go/golem/internal/exports"));
        fs::write(output.join("stale.go"), "removed interface").unwrap();
        generate(&wit, &output).unwrap();
        assert_eq!(fs::read(&binding).unwrap(), before);
        assert!(!output.join("stale.go").exists());
        assert!(!output.join("export_golem_agent_api").exists());
        assert_eq!(
            fs::read_to_string(exports.join("exports.go")).unwrap(),
            "hand-written exports"
        );
        fs::remove_dir_all(root).unwrap();
    }
}

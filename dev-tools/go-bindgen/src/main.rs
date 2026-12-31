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

    let files = files
        .iter()
        .map(|(name, contents)| {
            let contents = if name.ends_with(".go") {
                adapt_runtime(std::str::from_utf8(contents)?)?.into_bytes()
            } else {
                contents.to_vec()
            };
            Ok((name.to_owned(), contents))
        })
        .collect::<Result<Vec<_>>>()?;
    // Generate successfully before replacing the old bindings.
    if output.exists() {
        fs::remove_dir_all(output)?;
    }
    for (name, contents) in &files {
        let path = output.join(name);
        fs::create_dir_all(path.parent().context("generated file has no parent")?)?;
        fs::write(path, contents)?;
    }
    Ok(())
}

fn adapt_runtime(source: &str) -> Result<String> {
    let mut source = source
        .replace(
            "\"go.bytecodealliance.org/pkg/wit/async\"",
            "\"github.com/golemcloud/golem/sdks/go/golem/internal/witasync\"",
        )
        .replace(
            "\"go.bytecodealliance.org/pkg/wit/types\"",
            "\"github.com/golemcloud/golem/sdks/go/golem/internal/wittypes\"",
        );
    let marker = "func (self *ToolRpc) InvokeAndAwait(";
    if !source.contains("[async-lower][method]tool-rpc.invoke-and-await") {
        if source.contains(marker) {
            bail!("native tool invocation import changed");
        }
        return Ok(source);
    }
    if source.matches(marker).count() != 1 {
        bail!("native tool invocation binding signature changed");
    }
    let start = source.find(marker).unwrap();
    let remaining = &source[start..];
    let end = remaining
        .find("\n//go:wasmimport ")
        .unwrap_or(remaining.len())
        .min(remaining.find("\nfunc ").unwrap_or(remaining.len()));
    let end = source[..start + end].trim_end().len();
    let original = &source[start..end];
    let (signature, body) = original
        .split_once('{')
        .context("native tool binding has no body")?;
    let result = "witTypes.Result[witTypes.Option[golem_core_types.SchemaValueTree], golem_core_types.RpcError]";
    if !signature.trim_end().ends_with(result)
        || !signature.contains("commandPath []string, input golem_core_types.TypedSchemaValue, stdin witTypes.Option[*ToolStdin], stdout witTypes.Option[*ToolOutput], stderr witTypes.Option[*ToolOutput]")
    {
        bail!("native tool binding parameters or result changed");
    }
    let wait = body
        .lines()
        .filter(|line| line.trim().starts_with("witAsync.SubtaskWait("))
        .collect::<Vec<_>>();
    if wait.len() != 1 || !wait[0].contains("wasm_import_method_tool_rpc_invoke_and_await(") {
        bail!("native tool binding wait changed");
    }
    let call = wait[0]
        .trim()
        .strip_prefix("witAsync.SubtaskWait(")
        .unwrap()
        .strip_suffix(')')
        .context("native wait call changed")?;
    let capture = capture_tool_arguments(&source)?;
    let mut body = body.replace(wait[0], &format!("if !witAsync.SubtaskWaitCancelable({call}, cancellation).Returned(func() {{ for _, release := range releaseUnstarted {{ release() }} }}) {{ var zero {result}; return zero, false }}"));
    let returns = body
        .lines()
        .filter(|line| line.trim().starts_with("return "))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if returns.len() != 1 {
        bail!("native tool binding result lifting changed");
    }
    body = body.replace(&returns[0], &format!("{}, true", returns[0]));
    let cancellable = signature
        .replacen(
            marker,
            "func (self *ToolRpc) InvokeAndAwaitCancelable(cancellation *witAsync.Cancellation, ",
            1,
        )
        .replacen(result, &format!("({result}, bool)"), 1);
    let wrapper = format!(
        "{signature}{{ result, _ := self.InvokeAndAwaitCancelable(nil, commandPath, input, stdin, stdout, stderr); return result }}\n\n"
    );
    source.replace_range(
        start..end,
        &format!("{wrapper}{cancellable}{{\n{capture}\n{body}"),
    );
    Ok(source)
}

/// Capture only the owned handles, before canonical lowering empties their
/// wrappers. The Go allocator and pinner retain the lowered lists until return.
/// Only StartCancelled leaves these handles in the caller's ownership.
fn capture_tool_arguments(source: &str) -> Result<String> {
    let resource_cases = [
        ("SecretValue", "Secret"),
        ("QuotaTokenHandle", "QuotaToken"),
        ("PermissionCardHandle", "PermissionCard"),
        ("StreamValue", "SchemaValueStream"),
    ];
    // The pinned generator outlines this switch in one lowering helper. A new
    // owned schema node must extend cleanup, not silently leak on cancellation.
    let lower = source
        .split("\nfunc ")
        .find(|function| {
            function.starts_with("wasm_lower_")
                && function.contains("case golem_core_types.SchemaValueNodeSecretValue:")
        })
        .context("native tool schema value lowering changed")?;
    if lower.matches(".TakeHandle()").count() != resource_cases.len()
        || resource_cases.iter().any(|(case, _)| {
            !lower.contains(&format!("case golem_core_types.SchemaValueNode{case}:"))
        })
    {
        bail!("native tool owned schema nodes changed");
    }
    let mut capture = String::from(
        "releaseUnstarted := make([]func(), 0)\nfor _, node := range input.Value.ValueNodes {\nswitch node.Tag() {\n",
    );
    for (case, resource) in resource_cases {
        capture.push_str(&format!(
            "case golem_core_types.SchemaValueNode{case}:\nhandle := node.{case}().Handle()\nreleaseUnstarted = append(releaseUnstarted, func() {{ golem_core_types.{resource}FromOwnHandle(handle).Drop() }})\n"
        ));
    }
    capture.push_str("}\n}\n");
    for (parameter, resource) in [
        ("stdin", "ToolStdin"),
        ("stdout", "ToolOutput"),
        ("stderr", "ToolOutput"),
    ] {
        capture.push_str(&format!(
            "if {parameter}.IsSome() {{\nhandle := {parameter}.Some().Handle()\nreleaseUnstarted = append(releaseUnstarted, func() {{ {resource}FromOwnHandle(handle).Drop() }})\n}}\n"
        ));
    }
    Ok(capture)
}

/// The generator sources, relative to the SDK module directory (`sdks/go/golem`), with the
/// file name suffix that selects files under a directory.
const GENERATOR_INPUTS: [(&str, &str); 8] = [
    ("../../../dev-tools/Cargo.lock", ""),
    ("../../../dev-tools/go-bindgen/Cargo.lock", ""),
    ("../../../dev-tools/go-bindgen/Cargo.toml", ""),
    ("../../../dev-tools/go-bindgen/src", ".rs"),
    ("../../../dev-tools/go-bindgen-fixup/Cargo.toml", ""),
    ("../../../dev-tools/go-bindgen-fixup/src", ".rs"),
    ("internal/witasync", ".go"),
    ("internal/wittypes", ".go"),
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
    fn native_tool_binding_preserves_lowering_and_rejects_drift() {
        let source = "//go:wasmimport golem:tool/host [async-lower][method]tool-rpc.invoke-and-await\nfunc raw()\nfunc (self *ToolRpc) InvokeAndAwait(commandPath []string, input golem_core_types.TypedSchemaValue, stdin witTypes.Option[*ToolStdin], stdout witTypes.Option[*ToolOutput], stderr witTypes.Option[*ToolOutput]) witTypes.Result[witTypes.Option[golem_core_types.SchemaValueTree], golem_core_types.RpcError] {\npinner := &runtime.Pinner{}\ndefer pinner.Unpin()\nfor _, value := range commandPath {\nlower(value)\n}\nwitAsync.SubtaskWait(uint32(wasm_import_method_tool_rpc_invoke_and_await(params, returnArea)))\nresult := lift(returnArea)\nreturn result\n}\n//go:wasmimport next next\nfunc next()\n";
        let source = format!(
            "{source}\nfunc wasm_lower_schema_node() {{\ncase golem_core_types.SchemaValueNodeSecretValue: secret.TakeHandle()\ncase golem_core_types.SchemaValueNodeQuotaTokenHandle: token.TakeHandle()\ncase golem_core_types.SchemaValueNodePermissionCardHandle: card.TakeHandle()\ncase golem_core_types.SchemaValueNodeStreamValue: stream.TakeHandle()\n}}\n"
        );
        let adapted = adapt_runtime(&source).unwrap();
        assert!(adapted.contains("lower(value)\n}"));
        assert!(adapted.contains("defer pinner.Unpin()"));
        assert!(adapted.contains("SubtaskWaitCancelable(uint32(wasm_import_method_tool_rpc_invoke_and_await(params, returnArea)), cancellation)"));
        assert!(adapted.contains("return result, true"));
        assert!(adapted.contains("cancellation).Returned(func() { for _, release := range releaseUnstarted { release() } })"));
        assert!(adapted.find("releaseUnstarted :=").unwrap() < adapted.find("pinner :=").unwrap());
        let final_import = source.replace("//go:wasmimport next next\nfunc next()\n", "");
        let final_import = adapt_runtime(&final_import).unwrap();
        assert!(final_import.contains("return result, true"));
        assert_eq!(
            final_import
                .matches("func wasm_lower_schema_node()")
                .count(),
            1
        );
        for resource in [
            "Secret",
            "QuotaToken",
            "PermissionCard",
            "SchemaValueStream",
            "ToolStdin",
            "ToolOutput",
        ] {
            assert!(adapted.contains(&format!("{resource}FromOwnHandle(handle).Drop()")));
        }
        assert!(
            adapt_runtime(&source.replace("stdout witTypes.Option[*ToolOutput]", "stdout int32"))
                .is_err()
        );
        assert!(adapt_runtime(&source.replace("witAsync.SubtaskWait(", "otherWait(")).is_err());
        assert!(adapt_runtime(&source.replace("stream.TakeHandle()", "stream.Handle()")).is_err());
        assert!(
            adapt_runtime(&source.replace(
                "stream.TakeHandle()",
                "stream.TakeHandle(); another.TakeHandle()"
            ))
            .is_err()
        );
    }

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
            ("sdks/go/golem/internal/witasync/cancellation.go", "g"),
            ("sdks/go/golem/internal/wittypes/stream.go", "g"),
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
                 {g}  internal/witasync/cancellation.go\n\
                 {g}  internal/wittypes/stream.go\n\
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

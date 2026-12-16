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

pub mod sdk {
    pub const RUST: &str = "3.0.2";
    pub const TS: &str = "2.0.2";
    pub const EFFECT_GOLEM: &str = "2.0.2";
    pub const SCALA: &str = "2.0.2";
    pub const MOONBIT: &str = "0.6.2";
    pub const GO: &str = "0.1.2";
    pub const MANIFEST: &str = "2.0.0";

    #[macro_export]
    macro_rules! manifest_schema_version {
        () => {
            "2.0.0-dev.1"
        };
    }
}

pub mod build_tool {
    pub const RUSTUP_MIN: &str = "1.27.1";
    pub const RUSTC_MIN: &str = "1.94.0";
    pub const CARGO_MIN: &str = "1.94.0";
    pub const NODE_MIN: &str = "24.11.0";
    pub const NPM_MIN: &str = "11.6.2";
    pub const MOON_MIN: &str = "0.1.20261126";
    pub const JAVA_MIN: &str = "17.0.0";
    pub const WASM_TOOLS_MIN: &str = "1.227.1";
    pub const GO_MIN: &str = "1.27.1";
}

// The Go toolchain the CLI builds Go components with.
//
// Go components need a Go runtime patched with `runtime.wasiOnIdle` (async
// components deadlock without it) and `runtime.wasiIdleWait` (Go timers fire
// while a component waits on the host, with the async runtime fork below) and,
// for durable replay, without the goroutine scheduling-latency sampler, whose
// clock reads depend on execution history, and with goroutine-local host
// context and runtime domains, which `durability.Run` needs. Golem maintains that toolchain as a fork of Go and releases the
// bootstrap trees componentize-go expects; the CLI installs the pinned release
// into componentize-go's own toolchain directory and puts it on PATH for every
// Go command, so builds never depend on which Go the developer has installed.
//
// Bump TAG to adopt a new release; the CLI replaces an installed toolchain
// whose recorded tag differs. A bump also replaces ARCHIVES: the CLI verifies a
// downloaded archive against these hashes before it unpacks it.
pub mod go_toolchain {
    pub const REPO: &str = "golemcloud/go";
    pub const TAG: &str = "go1.27.1-golem.6";

    /// The bootstrap archive the release publishes for each platform, as Go's
    /// os and arch, with its sha256 (the release's `.sha256` assets).
    pub const ARCHIVES: &[(&str, &str, &str)] = &[
        (
            "linux",
            "amd64",
            "c179447b00aa0a444ac811e710d734de3b09f7302aac6ebffe8c15a0a1d5c338",
        ),
        (
            "linux",
            "arm64",
            "e9f2cfeab35c7388863dbf94e66f387e9f2953702ef987c4ff650d6baeeb748b",
        ),
        (
            "darwin",
            "amd64",
            "21de094ce4d0bf3f5f0cd50ef1d6c12cd0c8243596da046ea83c416b8eb69fae",
        ),
        (
            "darwin",
            "arm64",
            "2fcd5d593968a4d91ac7a6ba571559cb30183d2b8297982014f92468cae16d53",
        ),
        (
            "windows",
            "amd64",
            "9b494024acc44f171281124a2a35aa9fadc4e3be0aac6c09f4a842542a1d614c",
        ),
    ];
}

// The preview1 component adapter Go components are built with.
//
// componentize-go embeds wasmtime's upstream adapter, which never requests
// `mutate-directory` on a directory the guest opens itself. Golem's agent
// filesystem enforces that flag, so Go code that creates or removes entries
// through such a directory (`os.Root`, for one) fails with a read-only error.
// Golem publishes a patched adapter as a release asset of its wasmtime fork,
// and the CLI passes it to componentize-go with `--adapt`. A bump changes TAG
// and SHA256 together.
pub mod go_adapter {
    pub const REPO: &str = "golemcloud/wasmtime";
    pub const TAG: &str = "golem-adapter-v50.0.1-1";
    pub const ASSET: &str = "wasi_snapshot_preview1.reactor.wasm";
    pub const SHA256: &str = "4a2476a873ef97e990b74d8ab712af559030077f160d10ac84c17e268d9943d6";
}

// Keep this aligned with the Go component template's `tool` directive.
//
// componentize-go must be pinned to a concrete version, never `latest`: below
// v0.4.0 the Go wrapper resolves its Rust binary from a *canary* channel and
// silently ignores the pin.
pub mod go_dep {
    pub const COMPONENTIZE_GO: &str = "v0.4.3";

    // The async runtime the Go bindings run on. Golem's fork resumes a task when
    // a Go timer is due (it pairs with the toolchain fork above); every Go
    // component replaces the upstream module with it, since a `replace` in the
    // SDK's own go.mod does not reach the components that depend on it.
    pub const GO_PKG_MODULE: &str = "go.bytecodealliance.org/pkg";
    pub const GO_PKG_FORK: &str = "github.com/golemcloud/go-pkg v0.2.3-golem.2";
}

pub mod effect_dep {
    pub const EFFECT: &str = env!("GOLEM_EFFECT_VERSION");
}

// Keep this aligned with the TS component template
pub mod ts_dep {
    pub const ROLLUP_PLUGIN_NODE_RESOLVE: &str = "^16.0.1";
    pub const ROLLUP_PLUGIN_TYPESCRIPT: &str = "^12.1.4";
    pub const ROLLUP_PLUGIN_COMMONJS: &str = "^28.0.6";
    pub const ROLLUP_PLUGIN_JSON: &str = "^6.1.0";
    pub const TYPES_NODE: &str = "^24.3.1";
    pub const ROLLUP: &str = "^4.50.1";
    pub const TSLIB: &str = "^2.8.1";
    pub const TYPESCRIPT: &str = "^5.9.2";
    pub const ZOD: &str = "^4.4.3";
    pub const VALIBOT: &str = "^1.0.0";
    pub const ARKTYPE: &str = "^2.1.0";
}

// Keep this aligned with the Rust component template
pub mod rust_dep {
    pub const LOG: &str = "0.4.29";
    pub const SERDE: &str = "1";
    pub const SERDE_JSON: &str = "1";
    pub const WIT_BINDGEN_GIT: &str = env!("GOLEM_RUST_WIT_BINDGEN_GIT");
    pub const WIT_BINDGEN_REV: &str = env!("GOLEM_RUST_WIT_BINDGEN_REV");
    pub const WIT_BINDGEN_VERSION: &str = env!("GOLEM_RUST_WIT_BINDGEN_VERSION");
}

pub mod scala_dep {
    pub const SCALA_VERSION: &str = "3.8.2";
    pub const SCALAJS_PLUGIN_VERSION: &str = "1.22.0";
    pub const SBT_VERSION: &str = "1.12.0";
    /// zio-blocks (schema/JSON) library used by the generated Scala bridge
    /// client runtime for JSON parsing and rendering.
    pub const ZIO_BLOCKS_VERSION: &str = "0.0.51";
}

pub mod moonbit_dep {
    pub const ASYNC_VERSION: &str = "0.22.11";
}

pub mod ai {
    pub const VERSION: &str = "v0.5.5";
    pub const SUFFIX: &str = ".wasm";
}

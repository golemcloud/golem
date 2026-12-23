// Each Go component is its own module, with go.mod in the component directory:
// componentize-go discovers the SDK's WIT by scanning the module and its
// dependencies for componentize-go.toml, which only resolves from the module root.
module tool-streaming-go-caller

go 1.27.1

require (
	github.com/apparentlymart/go-userdirs v0.0.0-20200915174352-b0c018a67c13 // indirect
	github.com/bytecodealliance/componentize-go v0.4.3 // indirect
	github.com/gofrs/flock v0.13.0 // indirect
	github.com/golemcloud/golem/sdks/go/core v0.1.2 // indirect
	go.bytecodealliance.org/pkg v0.2.3 // indirect
	golang.org/x/sys v0.37.0 // indirect
)

// componentize-go is pinned per-app through this directive rather than installed
// globally, so `go tool componentize-go` always runs the pinned version.
tool github.com/bytecodealliance/componentize-go

// Relative paths to the in-repo modules, like the Rust test components, so a
// plain `go build` in a checkout resolves. The CLI's build-check step rewrites
// them to GOLEM_GO_PATH when it is set.
//
// The SDK depends on core, and a `replace` in a dependency's go.mod is ignored,
// so this module has to name core itself.
replace github.com/golemcloud/golem/sdks/go/golem => /home/user/workspace/repo/sdks/go/golem

replace github.com/golemcloud/golem/sdks/go/core => /home/user/workspace/repo/sdks/go/core

// Golem's fork of the bindings' async runtime, as in every Go component.
replace go.bytecodealliance.org/pkg => github.com/golemcloud/go-pkg v0.2.4-0.20261223152726-6bb1781006cf

require (
	github.com/golemcloud/golem/sdks/go/golem v0.0.0
	golem.local/bridge/matrix-core-tool-guest-client v0.0.0
	golem.local/bridge/stdin-probe-tool-guest-client v0.0.0
)

replace golem.local/bridge/matrix-core-tool-guest-client => ../golem-temp/bridge-sdk/go/internal/matrix-core-tool-guest-client

replace golem.local/bridge/stdin-probe-tool-guest-client => ../golem-temp/bridge-sdk/go/internal/stdin-probe-tool-guest-client

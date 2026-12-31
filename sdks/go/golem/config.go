// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

package golem

import (
	"fmt"
	"reflect"
	"slices"
	"strings"

	"github.com/golemcloud/golem/sdks/go/core/values"
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	common "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_agent_common"
	host "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_agent_host"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	secrets "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_secrets_types"
	"github.com/golemcloud/golem/sdks/go/golem/internal/witschema"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// Config and secrets.
//
// Config is attached to an agent as a single struct type and read only from
// within that agent's own execution — its methods and its constructor — for that
// agent's config type. It is instance-bound; there are no free-floating,
// read-from-anywhere descriptors.
//
// Declare the config struct and attach it to the agent with
// [DefineConfiguredAgent]; the config type Cfg rides on the returned [AgentDefinition], so
// there is no separate config handle:
//
//	type ShopConfig struct {
//	    Greeting string
//	    APIKey   golem.Secret[string]
//	}
//	var Shop = golem.DefineConfiguredAgent[ShopID, ShopConfig](spec)
//
// and read it from inside a method via [Context.Config] (or, in the constructor,
// [InitContext.Config]):
//
//	cfg := ctx.Config(Shop)        // ctx is the running agent's *Context[S]
//	_ = cfg.Greeting                // static field — resolved by the selected owner revision
//	_ = cfg.APIKey.MustGet()        // secret field — re-reads the host each call (live)
//
// The first Config call materializes static fields and retains them on the
// running instance. Later calls return that same configuration.
// A [Secret] field is a lazy handle whose [Secret.Get] re-reads the host on every
// call, so a rotated secret is observed when the application reads it.
//
// Config paths, record fields and Enum/Variant cases use heck-style
// lowerCamelCase: APIKey becomes apiKey, XML2HTTP becomes xml2http, and
// UserIDs becomes userIDs. Colliding projected names are rejected. Ordinary
// method schemas, map keys and string data keep their own names and values.
// A struct field is one record value;
// golemConfig:"nested" instead groups declarations under a multi-segment path.
// A [Secret]-typed field declares a secret, not static data.
//
// The golemDefault tag declares a literal canonical JSON default:
//
//	type Settings struct {
//	    MaxChars uint32 `golemDefault:"19"`
//	    Label *string `golemDefault:"null"`
//	}
//
// Defaults are validated against the field's schema and published in metadata.
// The host completes missing static settings below deployment and creation
// values. An explicit null, false, zero or empty value is not missing. Defaults
// never run in the SDK and cannot supply secrets or other host-managed handles.
// An omitted tag differs from golemDefault:"null" on an optional field.
// The guest reads the host's resolved values through get-config-value and never
// falls back locally. An unset required field is an error; use a pointer or
// [Option] to permit absence.
//
// The wire type-name distinction between a plain value and a secret is the schema
// node: a secret's value type is secret(inner). A secret read returns an opaque
// handle that must be revealed through golem:secrets/reveal.

// configDecl is one registered config/secret key on an agent. For a secret, typ
// is Secret[T] so the schema graph carries a secret(inner) node; for local
// config it is the value type directly.
type configDecl struct {
	source      common.AgentConfigSource
	path        []string
	typ         reflect.Type
	restrict    *engine.Restriction
	defaultJSON witTypes.Option[string]
}

// NoConfig is the empty config type used by an agent that declares no config. It
// has no fields, so it flattens to zero config declarations; config-less agents
// created with [DefineAgent] never need to name it.
type NoConfig struct{}

func configKind(source common.AgentConfigSource) string {
	if source == common.AgentConfigSourceSecret {
		return "secret"
	}
	return "config"
}

// recordConfigOn validates a single declaration against an already-resolved
// entry and records it. Shared by every declaration path (the flattened config
// struct).
func recordConfigOn(d *definitions, e *agentEntry, agentName string, source common.AgentConfigSource, path []string, typ reflect.Type) {
	kind := configKind(source)
	if len(path) == 0 {
		d.RecordErr(agentName, "", "%s: declared with an empty path", kind)
		return
	}
	for _, seg := range path {
		if seg == "" {
			d.RecordErr(agentName, "", "%s %v: path has an empty segment", kind, path)
			return
		}
	}
	for _, cd := range e.configs {
		if pathsEqual(cd.path, path) {
			d.RecordErr(agentName, "", "config path %v declared more than once", path)
			return
		}
	}
	e.configs = append(e.configs, configDecl{source: source, path: clonePath(path), typ: typ})
}

// ---------------------------------------------------------------------------
// struct/record flattening: an agent's whole config surface is one Go struct.
// configLeaves flattens it into per-key declarations, and materializeConfig
// reads it back into a struct value.
// ---------------------------------------------------------------------------

// configLeaf is one flattened config key discovered in a struct: its source,
// wire path, Go type, and the field-index path to set it during materialize.
type configLeaf struct {
	source common.AgentConfigSource
	path   []string
	typ    reflect.Type
	index  []int
	// tag is the field's golem restriction tag, if it has one.
	tag         string
	defaultJSON witTypes.Option[string]
}

var secretishType = reflect.TypeOf((*secretish)(nil)).Elem()

// isSecretType reports whether t is a golem.Secret[...] (the only type that
// implements the unexported secret interface), which flattens as a secret leaf.
func isSecretType(t reflect.Type) bool { return t.Implements(secretishType) }

// configLeaves describes the config fields. A golemConfig:"nested" field groups
// declarations under its path; every other field is one schema value.
func configLeaves(d *definitions, cfgType reflect.Type) ([]configLeaf, error) {
	if cfgType.Kind() != reflect.Struct {
		return nil, fmt.Errorf("config type must be a struct, got %s", cfgType)
	}
	var leaves []configLeaf
	var walk func(prefix []string, idx []int, t reflect.Type) error
	walk = func(prefix []string, idx []int, t reflect.Type) error {
		names := map[string]string{}
		for i := 0; i < t.NumField(); i++ {
			f := t.Field(i)
			if !f.IsExported() {
				continue
			}
			name := engine.ConfigName(f.Name)
			path := append(clonePath(prefix), name)
			if first, ok := names[name]; ok {
				return fmt.Errorf("config %v: fields %s and %s have the same config name %q", path, first, f.Name, name)
			}
			names[name] = f.Name
			index := append(append([]int(nil), idx...), i)
			lf := configLeaf{source: common.AgentConfigSourceLocal, path: path, typ: f.Type, index: index, tag: f.Tag.Get("golem")}
			if value, ok := f.Tag.Lookup("golemDefault"); ok {
				lf.defaultJSON = witTypes.Some(value)
			}
			switch grouping := f.Tag.Get("golemConfig"); grouping {
			case "nested":
				if f.Type.Kind() != reflect.Struct || isSecretType(f.Type) {
					return fmt.Errorf("config %v: nested config must be a struct", path)
				}
				graph := d.GraphForType(f.Type)
				body := graph.TypeNodes[graph.Root].Body
				if body.Tag() == types.SchemaTypeBodyRefType {
					body = graph.TypeNodes[graph.Defs[body.RefType()].Body].Body
				}
				if body.Tag() != types.SchemaTypeBodyRecordType {
					return fmt.Errorf("config %v: nested config must have a record schema", path)
				}
				if lf.defaultJSON.IsSome() || lf.tag != "" {
					return fmt.Errorf("config %v: declare defaults and restrictions on the nested fields", path)
				}
				before := len(leaves)
				if err := walk(path, index, f.Type); err != nil {
					return err
				}
				if len(leaves) == before {
					return fmt.Errorf("config %v: nested config must declare at least one field", path)
				}
				continue
			case "":
			default:
				return fmt.Errorf("config %v: unknown golemConfig tag %q", path, grouping)
			}
			if isSecretType(f.Type) {
				lf.source = common.AgentConfigSourceSecret
				if lf.defaultJSON.IsSome() {
					return fmt.Errorf("config %v: Secret fields cannot declare code defaults", path)
				}
			} else if err := validateConfigValueTags(d, f.Type, path, map[reflect.Type]bool{}); err != nil {
				return err
			}
			leaves = append(leaves, lf)
		}
		return nil
	}
	err := walk(nil, nil, cfgType)
	return leaves, err
}

func validateConfigValueTags(d *definitions, typ reflect.Type, path []string, seen map[reflect.Type]bool) error {
	if seen[typ] || isSecretType(typ) {
		return nil
	}
	seen[typ] = true
	walk := func(child reflect.Type) error { return validateConfigValueTags(d, child, path, seen) }
	switch typ.Kind() {
	case reflect.Pointer, reflect.Array, reflect.Slice:
		return walk(typ.Elem())
	case reflect.Map:
		if err := walk(typ.Key()); err != nil {
			return err
		}
		return walk(typ.Elem())
	case reflect.Interface:
		if variant, ok := d.Variants[typ]; ok {
			for _, c := range variant.Cases {
				if err := walk(c.Typ); err != nil {
					return err
				}
			}
		}
		if union, ok := d.Unions[typ]; ok {
			for _, branch := range union.Branches {
				if err := walk(branch.Typ); err != nil {
					return err
				}
			}
		}
	case reflect.Struct:
		zero := reflect.Zero(typ).Interface()
		if elem, ok := values.OptionElem(zero); ok {
			return walk(elem)
		}
		if okType, errType, ok := values.ResultElems(zero); ok {
			if err := walk(okType); err != nil {
				return err
			}
			return walk(errType)
		}
		if elems, ok := values.TupleElems(zero); ok {
			for _, elem := range elems {
				if err := walk(elem); err != nil {
					return err
				}
			}
			return nil
		}
		for i := 0; i < typ.NumField(); i++ {
			field := typ.Field(i)
			if !field.IsExported() {
				continue
			}
			childPath := append(clonePath(path), field.Name)
			for _, tag := range []string{"golemConfig", "golemDefault"} {
				if _, ok := field.Tag.Lookup(tag); ok {
					return fmt.Errorf("config %s: %s inside a whole value is not supported; use a whole-record default or golemConfig:\"nested\" on the containing declaration", strings.Join(childPath, "."), tag)
				}
			}
			if err := validateConfigValueTags(d, field.Type, childPath, seen); err != nil {
				return err
			}
		}
	}
	return nil
}

// flattenConfigStruct records every leaf of a config struct on the entry. The
// empty [NoConfig] struct yields no leaves and records nothing.
func flattenConfigStruct(d *definitions, e *agentEntry, agentName string, cfgType reflect.Type) {
	leaves, err := configLeaves(d, cfgType)
	if err != nil {
		d.RecordErr(agentName, "", "config: %v", err)
		return
	}
	for _, lf := range leaves {
		recordConfigOn(d, e, agentName, lf.source, lf.path, lf.typ)
		if len(e.configs) == 0 || !pathsEqual(e.configs[len(e.configs)-1].path, lf.path) {
			continue
		}
		r, err := configRestriction(d, lf)
		if err != nil {
			d.RecordErr(agentName, "", "%v", err)
			continue
		}
		e.configs[len(e.configs)-1].restrict = r
		e.configs[len(e.configs)-1].defaultJSON = lf.defaultJSON
	}
}

func configRestriction(d *definitions, lf configLeaf) (*engine.Restriction, error) {
	if lf.tag == "" {
		return nil, nil
	}
	r, err := engine.ParseRestrictionTag(lf.tag)
	if err == nil {
		err = d.CheckRestriction(d.Compile(lf.typ), r)
	}
	if err != nil {
		return nil, fmt.Errorf("config %v: %w", lf.path, err)
	}
	return r, nil
}

// ---------------------------------------------------------------------------
// runtime reads — the host calls are wasm-only; the graph build and decode are
// pure and covered by native tests.
// ---------------------------------------------------------------------------

// Config returns the running agent's config, typed by def — the agent's
// [AgentDefinition], whose Cfg gives the config type. It is a method on the
// running method's *[Context] so that config can only be read from inside a
// running method, not from arbitrary code.
//
//	cfg := ctx.Config(shopagent.Agent)
//
// Static fields are materialized once and retained on the running instance.
// Secret fields are lazy handles whose [Secret.Get] reads the host each time.
// A read failure has no in-band recovery, so it panics rather than returning an
// error; the panic traps the component, as in Rust.
//
// def must be the running agent's own definition: another agent's config is not
// this worker's, and reading it is a programming error, so it panics.
func (c *Context[S]) Config[Id any, Cfg any](def *AgentDefinition[Id, Cfg]) Cfg {
	// def fixes Cfg; the receiver is the compile-time "inside a running method"
	// gate. The config itself is materialized from the process-global active
	// instance.
	if err := checkConfigDefinition(active, def.name); err != nil {
		panic(err)
	}
	return materializeAgentConfig[Cfg]()
}

// checkConfigDefinition rejects reading the config through another agent's
// definition. Pure.
func checkConfigDefinition(running *instance, name string) error {
	if running == nil || running.def == nil || running.def.name == name {
		return nil
	}
	return fmt.Errorf("golem: ctx.Config(%s) inside agent %s: pass the running agent's own definition", name, running.def.name)
}

// Config reads the agent's config from within its constructor. It behaves like
// [Context.Config] and populates the same per-instance cache the methods reuse.
func (c *InitContext[Id, S, Cfg]) Config() Cfg {
	return materializeAgentConfig[Cfg]()
}

func cachedAgentConfig[Cfg any]() (Cfg, bool) {
	if active != nil && active.config != nil {
		return active.config.(Cfg), true
	}
	var zero Cfg
	return zero, false
}

// materializeAgentConfig retains static values and lazy secret handles on the
// running instance. Secret.Get still reads the current secret each time.
func materializeAgentConfig[Cfg any]() Cfg {
	if cfg, ok := cachedAgentConfig[Cfg](); ok {
		return cfg
	}
	cfg, err := materializeConfig[Cfg](defs, func(lf configLeaf) (reflect.Value, error) {
		return readConfigLeaf(defs, lf)
	})
	if err != nil {
		panic(err)
	}
	if active != nil {
		active.config = cfg
	}
	return cfg
}

// materializeConfig assembles a Cfg value by reading each declared leaf through
// readLeaf; [Context.Config] / [InitContext.Config] supply the host-backed reader.
func materializeConfig[Cfg any](d *definitions, readLeaf func(lf configLeaf) (reflect.Value, error)) (Cfg, error) {
	var zero Cfg
	cfgType := reflect.TypeFor[Cfg]()
	leaves, err := configLeaves(d, cfgType)
	if err != nil {
		return zero, err
	}
	out := reflect.New(cfgType).Elem()
	for _, lf := range leaves {
		v, err := readLeaf(lf)
		if err != nil {
			return zero, err
		}
		out.FieldByIndex(lf.index).Set(v)
	}
	return out.Interface().(Cfg), nil
}

// readConfigLeaf reads one leaf from the host: a local value is decoded directly;
// a secret is fetched, revealed, and rebuilt as a Secret[T].
func readConfigLeaf(d *definitions, lf configLeaf) (reflect.Value, error) {
	if lf.source == common.AgentConfigSourceSecret {
		return readSecretLeaf(lf)
	}
	res := host.GetConfigValue(lf.path, d.ConfigGraphForType(lf.typ))
	if res.IsErr() {
		return reflect.Value{}, configValueErrorToGo(lf.path, res.Err())
	}
	tree := res.Ok()
	dst := reflect.New(lf.typ).Elem()
	dec := engine.Decoder{Nodes: tree.ValueNodes}
	if err := d.Compile(lf.typ).Decode(&dec, dst, tree.Root); err != nil {
		return reflect.Value{}, fmt.Errorf("golem/config %v: %w", lf.path, err)
	}
	return dst, nil
}

// readSecretLeaf builds the Secret[T] handle for a config secret leaf. It does
// NOT touch the host here: the handle re-reads the current value lazily on each
// [Secret.Get], so a rotated secret is observed. The bind is done by reflection
// because the inner T is not statically known at this point. The host call lives
// in the Secret's closure, reached only from a user's [Secret.Get].
func readSecretLeaf(lf configLeaf) (reflect.Value, error) {
	ptr := reflect.New(lf.typ) // *Secret[T]
	ptr.Interface().(secretBinder).secretBindPath(clonePath(lf.path))
	return ptr.Elem(), nil
}

// buildConfigDecls derives the agent-type config metadata, compiling each key's
// value type into the shared graph g (so ValueType is an index into the agent's
// schema). An uncompilable type lands in g.invalids and is attributed by
// discover, exactly like a method parameter.
func (d *definitions) buildConfigDecls(g *engine.GraphBuilder, cds []configDecl) []common.AgentConfigDeclaration {
	if len(cds) == 0 {
		return nil
	}
	out := make([]common.AgentConfigDeclaration, 0, len(cds))
	for _, cd := range cds {
		out = append(out, common.AgentConfigDeclaration{
			Source:    cd.source,
			Path:      cd.path,
			ValueType: g.ConfigNode(d.Compile(cd.typ), cd.restrict),
		})
	}
	return out
}

// prepareConfigMetadata validates static data and decodes source defaults through the
// owning schema. It never supplies a runtime value: the host resolves defaults.
func (d *definitions) prepareConfigMetadata(graph types.SchemaGraph, decls []common.AgentConfigDeclaration, sources []configDecl) error {
	if len(decls) == 0 {
		return nil
	}
	for _, source := range sources {
		if err := validateConfigValueTags(d, source.typ, source.path, map[reflect.Type]bool{}); err != nil {
			return err
		}
	}
	converted, err := witschema.GraphToCore(graph)
	if err != nil {
		return err
	}
	for i := range decls {
		decl := &decls[i]
		ref, err := converted.Ref(decl.ValueType)
		if err != nil {
			return err
		}
		if decl.Source == common.AgentConfigSourceLocal && ref.ContainsHandle() {
			return fmt.Errorf("config %v: static data cannot contain Secret or other host-managed handles", decl.Path)
		}
		if sources[i].defaultJSON.IsSome() {
			if decl.Source != common.AgentConfigSourceLocal {
				return fmt.Errorf("config %v: only static data can declare code defaults", decl.Path)
			}
			value, err := ref.PackJSONBytes([]byte(sources[i].defaultJSON.Some()))
			if err != nil {
				return fmt.Errorf("config %v: invalid code default: %w", decl.Path, err)
			}
			tree, err := witschema.ValueToWit(value)
			if err != nil {
				return fmt.Errorf("config %v: invalid code default: %w", decl.Path, err)
			}
			decl.DefaultValue = witTypes.Some(tree)
		}
	}
	return nil
}

// decodeConfigValue decodes a config value tree into T through T's codec. Pure.
func decodeConfigValue[T any](d *definitions, path []string, tree types.SchemaValueTree) (T, error) {
	var zero T
	typ := reflect.TypeFor[T]()
	dst := reflect.New(typ).Elem()
	dec := engine.Decoder{Nodes: tree.ValueNodes}
	if err := d.Compile(typ).Decode(&dec, dst, tree.Root); err != nil {
		return zero, fmt.Errorf("golem/config %v: %w", path, err)
	}
	return dst.Interface().(T), nil
}

// extractSecretHandle pulls the secret handle out of a get-config-value result.
// Pure — the value tree carries the handle at its root as a secret value node.
func extractSecretHandle(path []string, tree types.SchemaValueTree) (*types.Secret, error) {
	if tree.Root < 0 || int(tree.Root) >= len(tree.ValueNodes) {
		return nil, fmt.Errorf("golem/secret %v: empty config value tree", path)
	}
	node := tree.ValueNodes[tree.Root]
	if node.Tag() != types.SchemaValueNodeSecretValue {
		return nil, fmt.Errorf("golem/secret %v: expected a secret value, got node tag %d", path, node.Tag())
	}
	return node.SecretValue(), nil
}

// configValueErrorToGo maps a host config-value error onto a Go error, keeping
// the case distinguishable rather than flattening it to a bare string.
func configValueErrorToGo(path []string, e host.ConfigValueError) error {
	switch e.Tag() {
	case host.ConfigValueErrorPermissionDenied:
		return fmt.Errorf("golem/config %v: permission denied", path)
	default:
		return fmt.Errorf("golem/config %v: config value error (tag %d)", path, e.Tag())
	}
}

// secretErrorToGo maps a host secret-error onto a Go error, keeping the case
// distinguishable rather than flattening it to a bare string.
func secretErrorToGo(path []string, e secrets.SecretError) error {
	prefix := secretErrorPrefix(path)
	switch e.Tag() {
	case secrets.SecretErrorEgressAuth:
		return fmt.Errorf("%s: %s", prefix, egressAuthErrorName(e.EgressAuth()))
	case secrets.SecretErrorUnavailable:
		return fmt.Errorf("%s: unavailable: %s", prefix, e.Unavailable())
	case secrets.SecretErrorInternal:
		return fmt.Errorf("%s: internal error: %s", prefix, e.Internal())
	default:
		return fmt.Errorf("%s: secret error (tag %d)", prefix, e.Tag())
	}
}

// secretErrorPrefix starts a secret's error text. It names the path of a config
// secret; a received secret has none.
func secretErrorPrefix(path []string) string {
	if len(path) == 0 {
		return "golem/secret"
	}
	return fmt.Sprintf("golem/secret %v", path)
}

// egressAuthErrorNames are the WIT case names of egress-auth-error, by tag.
var egressAuthErrorNames = [...]string{
	secrets.EgressAuthErrorUnsupportedInvocation: "unsupported-invocation",
	secrets.EgressAuthErrorUnsupportedOwner:      "unsupported-owner",
	secrets.EgressAuthErrorInvalidHandle:         "invalid-handle",
	secrets.EgressAuthErrorHoldDenied:            "hold-denied",
	secrets.EgressAuthErrorNetworkDenied:         "network-denied",
	secrets.EgressAuthErrorUnavailable:           "unavailable",
	secrets.EgressAuthErrorDestinationRejected:   "destination-rejected",
	secrets.EgressAuthErrorStandInUnavailable:    "stand-in-unavailable",
	secrets.EgressAuthErrorCanonical:             "egress refused",
}

func egressAuthErrorName(e secrets.EgressAuthError) string {
	if int(e.Tag()) < len(egressAuthErrorNames) {
		return egressAuthErrorNames[e.Tag()]
	}
	return fmt.Sprintf("egress error (tag %d)", e.Tag())
}

// ---------------------------------------------------------------------------
// config-on-RPC: a caller can override a callee's local config values when it
// creates the callee. The values are encoded here (pure) and threaded into the
// create options of wasm-rpc.create by Create.
// ---------------------------------------------------------------------------

// configOverrideFn produces the config overrides for one WithConfig option,
// deferred so the values are encoded against the definition set at
// client-creation time.
type configOverrideFn func(d *definitions) ([]common.TypedAgentConfigValue, error)

// WithConfig supplies the new agent's local config values to Create (the
// agent-config of its create options), overriding what the platform would
// otherwise provision:
//
//	client, err := shop.Agent.Create(shop.ID{Name: "eu"}, golem.Keyed(), shop.Agent.WithConfig(shop.Config{Greeting: "Hi"}))
//
// value replaces every local value: each local field of Cfg, its zero value
// included, is sent as an override and validated against the target's
// declarations. To override some values and keep the rest, use
// [WithConfigEntries]. Secret fields are provisioned by the platform, not by a
// caller, so they are skipped.
func (a *AgentDefinition[Id, Cfg]) WithConfig(value Cfg) CreateOpt { return withConfig(value) }

// WithConfig supplies the new agent's local config values to Create, as
// [AgentDefinition.WithConfig] does for a local agent.
func (a *FullAgentClient[Id, Cfg]) WithConfig(value Cfg) CreateOpt { return withConfig(value) }

func withConfig[Cfg any](value Cfg) CreateOpt {
	return func(o *createOpts) {
		o.configs = append(o.configs, func(d *definitions) ([]common.TypedAgentConfigValue, error) {
			return encodeConfigOverrides(d, value)
		})
	}
}

// ConfigEntry is one typed local config value of a client's target, for
// [WithConfigEntries]. Make one with [ConfigEntryOf].
type ConfigEntry struct {
	path   []string
	encode func(d *definitions) (types.TypedSchemaValue, error)
}

// ConfigEntryOf is the config value at path, typed as T.
func ConfigEntryOf[T any](path []string, value T) ConfigEntry {
	return ConfigEntry{path: slices.Clone(path), encode: func(d *definitions) (types.TypedSchemaValue, error) {
		return encodeReflectValue(d, reflect.ValueOf(value))
	}}
}

// WithConfigEntries supplies some of the new agent's local config values to
// Create, each at its own path; the rest keep their provisioned
// values. Generated clients build these from their typed configuration
// structs, whose fields need not follow [AgentDefinition.WithConfig]'s field-name paths.
func WithConfigEntries(entries ...ConfigEntry) CreateOpt {
	return func(o *createOpts) {
		o.configs = append(o.configs, func(d *definitions) ([]common.TypedAgentConfigValue, error) {
			out := make([]common.TypedAgentConfigValue, 0, len(entries))
			for _, entry := range entries {
				tv, err := entry.encode(d)
				if err != nil {
					return nil, fmt.Errorf("config override %v: %w", entry.path, err)
				}
				out = append(out, common.TypedAgentConfigValue{Path: clonePath(entry.path), Value: tv})
			}
			return out, nil
		})
	}
}

// encodeConfigOverrides encodes each local leaf of a config value into a typed
// override. Secret leaves are platform-provisioned, so they are skipped rather
// than sent. Pure.
func encodeConfigOverrides[Cfg any](d *definitions, value Cfg) ([]common.TypedAgentConfigValue, error) {
	leaves, err := configLeaves(d, reflect.TypeFor[Cfg]())
	if err != nil {
		return nil, err
	}
	root := reflect.ValueOf(value)
	var out []common.TypedAgentConfigValue
	for _, lf := range leaves {
		if lf.source == common.AgentConfigSourceSecret {
			continue
		}
		tv, err := encodeReflectValue(d, root.FieldByIndex(lf.index))
		if err != nil {
			return nil, fmt.Errorf("config override %v: %w", lf.path, err)
		}
		out = append(out, common.TypedAgentConfigValue{Path: clonePath(lf.path), Value: tv})
	}
	return out, nil
}

// buildAgentConfig encodes and validates the config overrides of a Create
// against the target agent's declarations. Pure — the encode and the
// declared-key check are both native-testable; Create supplies the live
// definition set.
func buildAgentConfig(d *definitions, e *agentEntry, overrides []configOverrideFn) ([]common.TypedAgentConfigValue, error) {
	if len(overrides) == 0 {
		return nil, nil
	}
	var out []common.TypedAgentConfigValue
	for _, fn := range overrides {
		tvs, err := fn(d)
		if err != nil {
			return nil, err
		}
		for _, tv := range tvs {
			// A client declared without its target's configuration leaves
			// the check to the target.
			if (!e.remote || len(e.configs) > 0) && !configDeclared(e, tv.Path) {
				return nil, fmt.Errorf("config override %v is not a declared config key on the agent", tv.Path)
			}
			out = append(out, tv)
		}
	}
	return out, nil
}

func configDeclared(e *agentEntry, path []string) bool {
	for _, cd := range e.configs {
		if pathsEqual(cd.path, path) {
			return true
		}
	}
	return false
}

// encodeReflectValue encodes a Go value (as a reflect.Value) into a typed schema
// value (graph + value tree) for the wire. Pure.
func encodeReflectValue(d *definitions, v reflect.Value) (tv types.TypedSchemaValue, err error) {
	defer func() {
		if r := recover(); r != nil {
			err = fmt.Errorf("encoding config value: %v", r)
		}
	}()
	typ := v.Type()
	return types.TypedSchemaValue{
		Graph: d.ConfigGraphForType(typ),
		Value: engine.EncodeWith(d.Compile(typ), v),
	}, nil
}

func pathsEqual(a, b []string) bool {
	if len(a) != len(b) {
		return false
	}
	for i := range a {
		if a[i] != b[i] {
			return false
		}
	}
	return true
}

func clonePath(p []string) []string { return append([]string(nil), p...) }

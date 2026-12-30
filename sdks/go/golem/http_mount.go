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
	"github.com/golemcloud/golem/sdks/go/core/values"
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	"reflect"
	"slices"
	"sort"
	"strings"
	"time"
	"unicode"

	common "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_agent_common"
	coreHTTP "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_http"
	toolCommon "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_tool_common"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// HTTP mounting is metadata only. The guest publishes an agent-level mount and
// per-method endpoints; the platform compiles those into routes and, when a
// request arrives, derives the agent id from the mount path variables and the
// method arguments from the endpoint's path/query/header bindings (and body),
// then calls the ordinary initialize/invoke exports. The guest never handles a
// raw HTTP request — there is no incoming-handler to implement here.
//
// Route strings are not checked at compile time, so every binding rule is
// validated at registration and reported at discovery rather than surfacing as a
// runtime surprise.

// Mount declares that an agent's methods are reachable over HTTP under a common
// path prefix. Set it on [Spec.HTTP].
//
// Without AgentID, the prefix's {var} segments bind every constructor (Id)
// field. With AgentID, only the ID selects the instance; constructor fields
// are not URL bindings. Segments may also be literals or the system tokens
// {agent-type} / {agent-version}; a catch-all {*rest} belongs to an endpoint,
// not to the mount.
type Mount struct {
	// Path is the mount prefix, e.g. "/counters/{name}". Required.
	Path string
	// Auth requires authentication on every endpoint (an endpoint may override).
	Auth bool
	// CORS is the list of allowed-origin patterns; empty means none.
	CORS []string
	// PhantomAgent provisions a fresh instance per request instead of routing to
	// a persistent one.
	PhantomAgent bool
	// AgentID selects an existing agent by its required ID in a path capture or
	// query parameter. The zero value selects by constructor fields instead.
	AgentID AgentIDBinding
	// CreateRoute declares an exact POST path for creating an agent. It is a
	// full path, not a mount suffix, and requires AgentID. Only literals and
	// {agent-type} / {agent-version} are allowed. Empty means no create route.
	CreateRoute string
	// WebhookSuffix is an optional, literal-only path suffix advertised for
	// webhooks.
	WebhookSuffix string
	// ExposeFiles serves files from the agent's own filesystem under the mount,
	// in order. Only a durable, non-phantom agent selected by AgentID or by
	// fully captured constructor fields may expose files.
	ExposeFiles []FileMapping
	// FileResponseHeaders are added to every response ExposeFiles serves.
	FileResponseHeaders []FileResponseHeader
}

// AgentIDBinding names where a request carries the required agent ID. Build
// one with [AgentIDPath] or [AgentIDQuery].
type AgentIDBinding struct {
	source agentIDSource
	name   string
}

type agentIDSource uint8

const (
	agentIDNone agentIDSource = iota
	agentIDPath
	agentIDQuery
)

// AgentIDPath selects the agent by the required mount path capture {name}.
func AgentIDPath(name string) AgentIDBinding {
	return AgentIDBinding{source: agentIDPath, name: name}
}

// AgentIDQuery selects the agent by the required query parameter name.
func AgentIDQuery(name string) AgentIDBinding {
	return AgentIDBinding{source: agentIDQuery, name: name}
}

func (s AgentIDBinding) declared() bool { return s.source != agentIDNone }

// Endpoint is one HTTP route for a method: a verb plus a path suffix (appended
// to the agent's mount prefix) and how request data binds to the method's input
// fields. Build one with a verb constructor ([GET], [POST], …) and configure it
// with [EndpointOpt]s; a method may have several via [HTTP].
type Endpoint struct {
	method    string
	path      string
	headers   []wireBind // wire header name -> input field
	query     []wireBind // wire query name -> input field (in addition to inline ?k={f})
	auth      *bool      // nil = inherit the mount; non-nil = override
	authCount int        // how many times EndpointAuth was applied (>1 is a misuse)
	cors      []string

	streams         *StreamRoute // nil = Durable Streams defaults
	streamsCount    int          // how many times DurableStreams was applied (>1 is a misuse)
	mode            RouteMode
	prefix          bool
	routeID         *string
	responseHeaders []FileResponseHeader
}

// wireBind maps a wire name (a header or query-parameter name) to the input
// field it fills.
type wireBind struct{ wire, field string }

// EndpointOpt configures an [Endpoint].
type EndpointOpt func(*Endpoint)

func newEndpoint(method, path string, opts []EndpointOpt) Endpoint {
	e := Endpoint{method: method, path: path}
	for _, o := range opts {
		o(&e)
	}
	return e
}

// Prefix declares a tool command-group suffix without publishing an endpoint.
func Prefix(path string) Endpoint { return Endpoint{path: path, prefix: true} }

// RouteID sets an explicit tool route identity, independent of its command path.
func RouteID(id string) EndpointOpt { return func(e *Endpoint) { e.routeID = &id } }

// ResponseHeaders adds response headers to a typed tool endpoint.
func ResponseHeaders(headers ...FileResponseHeader) EndpointOpt {
	return func(e *Endpoint) { e.responseHeaders = append(e.responseHeaders, headers...) }
}

// ToolDeclaration compiles neutral HTTP metadata for the tool authoring package.
// The canonical descriptor validator checks binding scope and input shapes.
func (ep Endpoint) ToolDeclaration() (toolCommon.CommandHttp, error) {
	if ep.auth != nil || len(ep.cors) != 0 {
		return toolCommon.CommandHttp{}, fmt.Errorf("tool HTTP admission and CORS belong to the export")
	}
	pp, errs := parsePath(ep.path, !ep.prefix)
	if len(errs) != 0 {
		return toolCommon.CommandHttp{}, fmt.Errorf("tool HTTP path: %s", strings.Join(errs, "; "))
	}
	path := make([]coreHTTP.PathSegment, 0, len(pp.segs))
	for _, segment := range witSegments(pp.segs) {
		if segment.Tag() != common.PathSegmentSegment {
			return toolCommon.CommandHttp{}, fmt.Errorf("tool paths cannot use agent system variables")
		}
		path = append(path, segment.Segment())
	}
	if ep.prefix {
		return toolCommon.MakeCommandHttpPrefix(toolCommon.ToolHttpPrefix{PathSuffix: path}), nil
	}
	method := witMethod(ep.method)
	endpoint := toolCommon.ToolHttpEndpoint{HttpMethod: method.Method(), PathSuffix: path}
	if ep.routeID != nil {
		endpoint.RouteId = witTypes.Some(*ep.routeID)
	}
	for _, q := range append(pp.query, ep.query...) {
		endpoint.QueryVars = append(endpoint.QueryVars, coreHTTP.QueryVariable{QueryParamName: q.wire, VariableName: q.field})
	}
	for _, h := range ep.headers {
		endpoint.HeaderVars = append(endpoint.HeaderVars, coreHTTP.HeaderVariable{HeaderName: h.wire, VariableName: h.field})
	}
	for _, h := range ep.responseHeaders {
		endpoint.ResponseHeaders = append(endpoint.ResponseHeaders, coreHTTP.FileResponseHeader{Name: h.Name, Value: h.Value})
	}
	switch ep.mode {
	case "":
	case RoutePlain:
		endpoint.Mode = witTypes.Some(coreHTTP.HttpRouteModePlain)
	case RouteDurableStreams:
		endpoint.Mode = witTypes.Some(coreHTTP.HttpRouteModeDurableStreams)
	case RouteSSE:
		endpoint.Mode = witTypes.Some(coreHTTP.HttpRouteModeSse)
	case RouteWebSocket:
		endpoint.Mode = witTypes.Some(coreHTTP.HttpRouteModeWebSocket)
	default:
		return toolCommon.CommandHttp{}, fmt.Errorf("unknown HTTP route mode %q", ep.mode)
	}
	if ep.streamsCount > 1 {
		return toolCommon.CommandHttp{}, fmt.Errorf("DurableStreams set more than once")
	}
	if route := ep.streams; route != nil {
		options := coreHTTP.DurableStreamRouteOptions{}
		for _, slot := range route.Slots {
			var source coreHTTP.DurableStreamSlotSource
			switch {
			case slot.Input != "" && slot.Output == "" && !slot.Result:
				source = coreHTTP.MakeDurableStreamSlotSourceInput(slot.Input)
			case slot.Output != "" && slot.Input == "" && !slot.Result:
				source = coreHTTP.MakeDurableStreamSlotSourceOutput(slot.Output)
			case slot.Result && slot.Input == "" && slot.Output == "":
				source = coreHTTP.MakeDurableStreamSlotSourceOutput("$result")
			default:
				return toolCommon.CommandHttp{}, fmt.Errorf("stream slot must select exactly one source")
			}
			options.Slots = append(options.Slots, coreHTTP.DurableStreamSlotOptions{Source: source, Name: someHTTPString(slot.Name), ContentType: someHTTPString(slot.ContentType)})
		}
		load := coreHTTP.DurableStreamRouteLoadOptions{}
		if route.MaxReadersPerStream != 0 {
			load.MaxConcurrentReadersPerStream = witTypes.Some(route.MaxReadersPerStream)
		}
		if route.MaxAppendsPerSecond != 0 {
			load.MaxAppendRequestsPerSecondPerStream = witTypes.Some(route.MaxAppendsPerSecond)
		}
		if route.MaxReadersPerStream != 0 || route.MaxAppendsPerSecond != 0 {
			options.Load = witTypes.Some(load)
		}
		endpoint.DurableStreams = witTypes.Some(options)
	}
	return toolCommon.MakeCommandHttpEndpoint(endpoint), nil
}

func someHTTPString(value string) witTypes.Option[string] {
	if value == "" {
		return witTypes.None[string]()
	}
	return witTypes.Some(value)
}

// ToolDeclaration compiles a path-only mount for the tool authoring package.
func (mount Mount) ToolDeclaration() (toolCommon.ToolHttpMount, error) {
	if mount.Auth || len(mount.CORS) != 0 || mount.PhantomAgent || mount.AgentID.declared() || mount.CreateRoute != "" || mount.WebhookSuffix != "" || len(mount.ExposeFiles) != 0 || len(mount.FileResponseHeaders) != 0 {
		return toolCommon.ToolHttpMount{}, fmt.Errorf("tool mounts declare only a path; admission belongs to the export")
	}
	decl, err := Prefix(mount.Path).ToolDeclaration()
	if err != nil {
		return toolCommon.ToolHttpMount{}, err
	}
	return toolCommon.ToolHttpMount{PathPrefix: decl.Prefix().PathSuffix}, nil
}

// ToolHTTPDeclaration compiles a single HTTP option for a tool command group.
func ToolHTTPDeclaration(opts ...MethodOpt) (toolCommon.CommandHttp, error) {
	var options methodOpts
	for _, opt := range opts {
		opt(&options)
	}
	if options.hintCount != 0 {
		return toolCommon.CommandHttp{}, fmt.Errorf("a tool command group cannot declare PromptHint; use CommandSpec.PromptHint on its body")
	}
	if len(options.endpoints) != 1 {
		return toolCommon.CommandHttp{}, fmt.Errorf("a tool command declares exactly one endpoint or prefix")
	}
	return options.endpoints[0].ToolDeclaration()
}

// GET builds a GET endpoint; like the other verb constructors below it names an
// HTTP method plus a path suffix. GET, HEAD and DELETE read remaining input
// fields from the query string; other verbs read them from the body.
func GET(path string, opts ...EndpointOpt) Endpoint { return newEndpoint("GET", path, opts) }

// HEAD builds a HEAD endpoint, bodyless like GET.
func HEAD(path string, opts ...EndpointOpt) Endpoint { return newEndpoint("HEAD", path, opts) }

// POST builds a POST endpoint.
func POST(path string, opts ...EndpointOpt) Endpoint { return newEndpoint("POST", path, opts) }

// PUT builds a PUT endpoint.
func PUT(path string, opts ...EndpointOpt) Endpoint { return newEndpoint("PUT", path, opts) }

// DELETE builds a DELETE endpoint.
func DELETE(path string, opts ...EndpointOpt) Endpoint { return newEndpoint("DELETE", path, opts) }

// CONNECT builds a CONNECT endpoint.
func CONNECT(path string, opts ...EndpointOpt) Endpoint { return newEndpoint("CONNECT", path, opts) }

// OPTIONS builds an OPTIONS endpoint.
func OPTIONS(path string, opts ...EndpointOpt) Endpoint { return newEndpoint("OPTIONS", path, opts) }

// TRACE builds a TRACE endpoint.
func TRACE(path string, opts ...EndpointOpt) Endpoint { return newEndpoint("TRACE", path, opts) }

// PATCH builds a PATCH endpoint.
func PATCH(path string, opts ...EndpointOpt) Endpoint { return newEndpoint("PATCH", path, opts) }

// Custom builds an endpoint with a non-standard HTTP verb.
func Custom(verb, path string, opts ...EndpointOpt) Endpoint { return newEndpoint(verb, path, opts) }

// Header binds an incoming request header to an input field. wire is the header
// name on the wire (e.g. "X-Tenant"); field is the method input field it fills.
func Header(wire, field string) EndpointOpt {
	return func(e *Endpoint) { e.headers = append(e.headers, wireBind{wire, field}) }
}

// Query binds a query parameter to an input field, for when the parameter name
// differs from the field name (inline "?name={field}" in the path is equivalent
// when they match).
func Query(wire, field string) EndpointOpt {
	return func(e *Endpoint) { e.query = append(e.query, wireBind{wire, field}) }
}

// EndpointAuth overrides the mount's auth requirement for this endpoint. Setting
// it more than once on one endpoint is a definition error, not a silent
// overwrite.
func EndpointAuth(required bool) EndpointOpt {
	return func(e *Endpoint) { e.auth = &required; e.authCount++ }
}

// EndpointCORS sets allowed-origin patterns for this endpoint.
func EndpointCORS(patterns ...string) EndpointOpt {
	return func(e *Endpoint) { e.cors = append(e.cors, patterns...) }
}

// ---------------------------------------------------------------------------
// Path parsing (pure)
// ---------------------------------------------------------------------------

type segKind int

const (
	literalSeg segKind = iota
	varSeg
	restSeg
	sysSeg
)

type pathSeg struct {
	kind  segKind
	value string // literal text, variable name, or system-token name
}

type parsedPath struct {
	segs  []pathSeg
	query []wireBind
}

// parsePath parses a path string into segments (and, when allowQuery, an inline
// query string). It returns every problem it finds rather than stopping at the
// first, so a bad route surfaces all its issues at once.
func parsePath(path string, allowQuery bool) (parsedPath, []string) {
	var out parsedPath
	var errs []string
	if path == "" {
		return out, []string{"path must not be empty"}
	}

	rawPath := path
	if i := strings.IndexByte(path, '?'); i >= 0 {
		rawPath = path[:i]
		if !allowQuery {
			errs = append(errs, "query parameters are not allowed in a mount or webhook path")
		} else {
			out.query, errs = parseQuery(path[i+1:], errs)
		}
	}

	if !strings.HasPrefix(rawPath, "/") {
		return out, append(errs, "path must start with '/'")
	}
	body := rawPath[1:]
	if body == "" {
		return out, errs // just "/": no segments
	}

	for _, p := range strings.Split(body, "/") {
		seg, serrs := parseSegment(p)
		errs = append(errs, serrs...)
		if seg != nil {
			out.segs = append(out.segs, *seg)
		}
	}
	for i, s := range out.segs {
		if s.kind == restSeg && i != len(out.segs)-1 {
			errs = append(errs, fmt.Sprintf("catch-all {*%s} must be the last path segment", s.value))
		}
	}
	return out, errs
}

func parseSegment(p string) (*pathSeg, []string) {
	switch {
	case p == "":
		return nil, []string{"empty path segment (check for '//' or a trailing '/')"}
	case strings.ContainsAny(p, " \t"):
		return nil, []string{fmt.Sprintf("path segment %q must not contain whitespace", p)}
	case !strings.ContainsAny(p, "{}"):
		return &pathSeg{kind: literalSeg, value: p}, nil
	}
	if !strings.HasPrefix(p, "{") || !strings.HasSuffix(p, "}") ||
		strings.Count(p, "{") != 1 || strings.Count(p, "}") != 1 {
		return nil, []string{fmt.Sprintf("path segment %q must be either a literal or a whole-segment {variable}", p)}
	}
	inner := p[1 : len(p)-1]
	switch {
	case inner == "":
		return nil, []string{"empty {} variable"}
	case inner == "agent-type" || inner == "agent-version":
		return &pathSeg{kind: sysSeg, value: inner}, nil
	case strings.HasPrefix(inner, "*"):
		name := inner[1:]
		if e := validVarName(name); e != "" {
			return nil, []string{"catch-all " + e}
		}
		return &pathSeg{kind: restSeg, value: name}, nil
	default:
		if e := validVarName(inner); e != "" {
			return nil, []string{e}
		}
		return &pathSeg{kind: varSeg, value: inner}, nil
	}
}

func parseQuery(qs string, errs []string) ([]wireBind, []string) {
	var out []wireBind
	if qs == "" {
		return out, append(errs, "empty query string after '?'")
	}
	for _, pair := range strings.Split(qs, "&") {
		eq := strings.IndexByte(pair, '=')
		if eq < 0 {
			errs = append(errs, fmt.Sprintf("query %q must be of the form name={field}", pair))
			continue
		}
		wire, val := pair[:eq], pair[eq+1:]
		if wire == "" {
			errs = append(errs, fmt.Sprintf("query %q has an empty parameter name", pair))
			continue
		}
		if !strings.HasPrefix(val, "{") || !strings.HasSuffix(val, "}") {
			errs = append(errs, fmt.Sprintf("query parameter %q value must be a {field} reference", wire))
			continue
		}
		field := val[1 : len(val)-1]
		if e := validVarName(field); e != "" {
			errs = append(errs, e)
			continue
		}
		out = append(out, wireBind{wire: wire, field: field})
	}
	return out, errs
}

func validVarName(n string) string {
	if n == "" {
		return "variable name must not be empty"
	}
	for _, r := range n {
		if r != '_' && !unicode.IsLetter(r) && !unicode.IsDigit(r) {
			return fmt.Sprintf("variable name %q has an invalid character %q", n, string(r))
		}
	}
	return ""
}

func isBodyless(verb string) bool {
	switch strings.ToUpper(verb) {
	case "GET", "HEAD", "DELETE":
		return true
	}
	return false
}

// bindableKind reports whether a field of this kind can be filled from a URL
// path/query/header value — only scalars are string-decodable.
func bindableKind(k reflect.Kind) bool {
	switch k {
	case reflect.String, reflect.Bool,
		reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64,
		reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64,
		reflect.Float32, reflect.Float64:
		return true
	}
	return false
}

func queryBindableType(t reflect.Type) bool {
	switch t {
	case reflect.TypeFor[values.Text](), reflect.TypeFor[values.Binary](),
		reflect.TypeFor[values.URL](), reflect.TypeFor[values.Path](), reflect.TypeFor[values.UUID](),
		reflect.TypeFor[time.Duration]():
		return false
	}
	if t.Kind() == reflect.Pointer {
		return queryBindableType(t.Elem())
	}
	if elem, ok := values.OptionElem(reflect.Zero(t).Interface()); ok {
		return queryBindableType(elem)
	}
	switch t.Kind() {
	case reflect.Slice:
		return bindableKind(t.Elem().Kind()) && queryBindableType(t.Elem())
	case reflect.Map:
		return bindableKind(t.Key().Kind()) && queryBindableType(t.Key()) &&
			bindableKind(t.Elem().Kind()) && queryBindableType(t.Elem())
	default:
		return bindableKind(t.Kind())
	}
}

// ---------------------------------------------------------------------------
// Validate + compile to WIT
// ---------------------------------------------------------------------------

// buildHTTP validates an agent's mount and endpoints and compiles them to the
// WIT metadata reported at discovery. Every problem is returned as an attributed
// definition error rather than panicking; the compiled records are still
// returned so a well-formed part of a partly-broken component still publishes
// (discovery gates on the errors, so nothing invalid actually deploys).
func buildHTTP(e *agentEntry) (witTypes.Option[common.HttpMountDetails], map[string][]common.HttpEndpointDetails, []engine.DefError) {
	var errs []engine.DefError
	rec := func(method, format string, args ...any) {
		errs = append(errs, engine.DefError{Agent: e.name, Method: method, Detail: fmt.Sprintf(format, args...)})
	}

	if e.mount == nil {
		for _, name := range e.order {
			if len(e.methods[name].endpoints) > 0 {
				rec(name, "declares HTTP endpoint(s) but the agent has no HTTP mount; set Spec.HTTP")
			}
		}
		return witTypes.None[common.HttpMountDetails](), nil, errs
	}

	mp, perrs := parsePath(e.mount.Path, false)
	for _, pe := range perrs {
		rec("", "HTTP mount path %q: %s", e.mount.Path, pe)
	}
	if e.router != nil {
		mount, endpoints := buildRouterHTTP(e, mp, rec)
		return mount, endpoints, errs
	}

	idNames := fieldNameSet(e.idFields)
	selector, serrs := compileAgentIDBinding(e, mp)
	for _, se := range serrs {
		rec("", "%s", se)
	}
	pathSelector := ""
	if e.mount.AgentID.source == agentIDPath {
		pathSelector = e.mount.AgentID.name
	}
	mountVars := map[string]bool{}
	for _, s := range mp.segs {
		if s.kind == restSeg {
			rec("", "HTTP mount path cannot contain the catch-all {*%s}; put it in an endpoint path", s.value)
			continue
		}
		if s.kind == varSeg && s.value == pathSelector {
			continue
		}
		if s.kind == varSeg {
			if e.mount.AgentID.declared() {
				rec("", "HTTP mount AgentID cannot be combined with constructor or other path binding {%s}", s.value)
				continue
			}
			mountVars[s.value] = true
			if !idNames[s.value] {
				rec("", "HTTP mount path variable {%s} is not a constructor (Id) field", s.value)
			}
		}
	}
	for _, f := range e.idFields {
		if !e.mount.AgentID.declared() && !mountVars[f.Name] {
			rec("", "HTTP mount path does not bind Id field %q; every constructor field must appear as a {var}", f.Name)
		}
	}

	createRoute := witTypes.None[[]common.PathSegment]()
	if e.mount.CreateRoute != "" {
		if !e.mount.AgentID.declared() {
			rec("", "HTTP CreateRoute requires AgentID")
		}
		cp, cerrs := parsePath(e.mount.CreateRoute, false)
		for _, ce := range cerrs {
			rec("", "HTTP create route %q: %s", e.mount.CreateRoute, ce)
		}
		for _, s := range cp.segs {
			if s.kind != literalSeg && s.kind != sysSeg {
				rec("", "HTTP create route allows only literal and system segments, got {%s}", s.value)
			}
		}
		createRoute = witTypes.Some(witSegments(cp.segs))
	}

	webhook := []common.PathSegment{}
	if e.mount.WebhookSuffix != "" {
		wp, werrs := parsePath(e.mount.WebhookSuffix, false)
		for _, we := range werrs {
			rec("", "HTTP webhook suffix %q: %s", e.mount.WebhookSuffix, we)
		}
		for _, s := range wp.segs {
			if s.kind != literalSeg {
				rec("", "HTTP webhook suffix must contain only literal segments, got {%s}", s.value)
			}
		}
		webhook = witSegments(wp.segs)
	}

	files, ferrs := compileFileMappings(e.mount.ExposeFiles)
	for _, fe := range ferrs {
		rec("", "ExposeFiles %s", fe)
	}
	fileHeaders, herrs := compileFileResponseHeaders(e.mount.FileResponseHeaders, len(e.mount.ExposeFiles) > 0)
	for _, he := range herrs {
		rec("", "%s", he)
	}
	if len(e.mount.ExposeFiles) > 0 {
		for _, oe := range validateFileOwner(e, mp) {
			rec("", "%s", oe)
		}
	}

	mount := common.HttpMountDetails{
		PathPrefix:     witSegments(mp.segs),
		AuthDetails:    witTypes.Some(common.AuthDetails{Required: e.mount.Auth}),
		PhantomAgent:   e.mount.PhantomAgent,
		AgentIdBinding: selector,
		CreateRoute:    createRoute,
		CorsOptions:    common.CorsOptions{AllowedPatterns: e.mount.CORS},
		WebhookSuffix:  webhook,

		StaticBindings:        []coreHTTP.FileMapping{},
		FilesystemBindings:    files,
		FileResponseHeaders:   fileHeaders,
		OpenapiProviderMethod: witTypes.None[string](),
	}

	endpoints := map[string][]common.HttpEndpointDetails{}
	for _, name := range e.order {
		m := e.methods[name]
		inNames := fieldNameSet(m.inFields)
		inTypes := fieldTypeMap(m.inFields)
		slots := methodStreamSlots(m.inFields, m.outType)
		for _, ep := range m.endpoints {
			det, eerrs := validateAndCompileEndpoint(ep, inNames, inTypes, mountVars, slots)
			for _, ee := range eerrs {
				rec(name, "%s", ee)
			}
			if conflict := agentIDBindingConflict(e.mount.AgentID, det, inNames, slots); conflict != "" {
				rec(name, "%s %q: %s", ep.method, ep.path, conflict)
			}
			endpoints[name] = append(endpoints[name], det)
		}
	}

	return witTypes.Some(mount), endpoints, errs
}

// compileAgentIDBinding validates exclusive, durable ID selection.
func compileAgentIDBinding(e *agentEntry, mp parsedPath) (witTypes.Option[common.AgentIdBinding], []string) {
	sel := e.mount.AgentID
	if !sel.declared() {
		return witTypes.None[common.AgentIdBinding](), nil
	}
	var errs []string
	if sel.name == "" {
		errs = append(errs, "AgentID binding must have a nonempty name")
	}
	if e.mode != common.AgentModeDurable {
		errs = append(errs, "AgentID binding requires a durable agent")
	}
	if e.mount.PhantomAgent {
		errs = append(errs, "AgentID binding cannot be combined with PhantomAgent")
	}
	details := common.AgentIdBindingDetails{Name: sel.name}
	if sel.source == agentIDQuery {
		return witTypes.Some(common.MakeAgentIdBindingQuery(details)), errs
	}
	captures := 0
	for _, s := range mp.segs {
		if s.kind == varSeg && s.value == sel.name {
			captures++
		}
	}
	if captures != 1 {
		errs = append(errs, fmt.Sprintf("AgentID path binding {%s} must name exactly one mount capture", sel.name))
	}
	return witTypes.Some(common.MakeAgentIdBindingPath(details)), errs
}

// agentIDBindingConflict reports an endpoint binding or Durable Streams control
// that uses the ID binding's name, including implicit query inputs.
func agentIDBindingConflict(sel AgentIDBinding, det common.HttpEndpointDetails, inNames map[string]bool, slots streamSlots) string {
	if !sel.declared() {
		return ""
	}
	if sel.source == agentIDPath {
		for _, seg := range det.PathSuffix {
			if seg.Tag() != common.PathSegmentSegment {
				continue
			}
			shared := seg.Segment()
			if (shared.Tag() == coreHTTP.PathSegmentPathVariable && shared.PathVariable().VariableName == sel.name) ||
				(shared.Tag() == coreHTTP.PathSegmentRemainingPathVariable && shared.RemainingPathVariable().VariableName == sel.name) {
				return fmt.Sprintf("path variable {%s} is the mount's AgentID binding", sel.name)
			}
		}
		return ""
	}
	for _, q := range det.QueryVars {
		if q.QueryParamName == sel.name {
			return fmt.Sprintf("query parameter %q is the mount's AgentID binding", sel.name)
		}
	}
	_, stream := slots.inputs[sel.name]
	if isBodyless(verbName(det.HttpMethod)) && inNames[sel.name] && !stream {
		bound := false
		for _, h := range det.HeaderVars {
			bound = bound || h.VariableName == sel.name
		}
		for _, q := range det.QueryVars {
			bound = bound || q.VariableName == sel.name
		}
		for _, s := range det.PathSuffix {
			if s.Tag() == common.PathSegmentSegment {
				p := s.Segment()
				bound = bound || (p.Tag() == coreHTTP.PathSegmentPathVariable && p.PathVariable().VariableName == sel.name) ||
					(p.Tag() == coreHTTP.PathSegmentRemainingPathVariable && p.RemainingPathVariable().VariableName == sel.name)
			}
		}
		if !bound {
			return fmt.Sprintf("implicit query input %q is the mount's AgentID binding", sel.name)
		}
	}
	durableStreams := det.Mode.IsSome() && det.Mode.Some() == coreHTTP.HttpRouteModeDurableStreams ||
		det.Mode.IsNone() && (slots.any() || det.DurableStreams.IsSome())
	if durableStreams && slices.Contains([]string{"offset", "cursor", "live"}, sel.name) {
		return fmt.Sprintf("AgentID binding %q collides with a Durable Streams control parameter", sel.name)
	}
	return ""
}

func validateAndCompileEndpoint(ep Endpoint, inNames map[string]bool, inTypes map[string]reflect.Type, mountVars map[string]bool, slots streamSlots) (common.HttpEndpointDetails, []string) {
	var errs []string
	if ep.prefix || ep.routeID != nil || len(ep.responseHeaders) != 0 {
		errs = append(errs, "prefix, RouteID and ResponseHeaders are tool HTTP declarations")
	}
	if ep.authCount > 1 {
		errs = append(errs, fmt.Sprintf("%s %q: EndpointAuth set %d times (an endpoint has one auth setting)", ep.method, ep.path, ep.authCount))
	}
	pp, perrs := parsePath(ep.path, true)
	for _, pe := range perrs {
		errs = append(errs, fmt.Sprintf("%s %q: %s", ep.method, ep.path, pe))
	}

	bound := map[string]int{}
	bind := func(field, where string) {
		if !inNames[field] && !mountVars[field] {
			errs = append(errs, fmt.Sprintf("%s variable {%s} is not an input field of the method (nor a mount variable)", where, field))
			return
		}
		if inNames[field] {
			if typ, ok := inTypes[field]; ok && ((where == "query" && !queryBindableType(typ)) || (where != "query" && !bindableKind(typ.Kind()))) {
				errs = append(errs, fmt.Sprintf("%s cannot bind input field %q (kind %s); only scalar fields or query collections decode from a URL", where, field, typ.Kind()))
			}
		}
		bound[field]++
	}

	for _, s := range pp.segs {
		if s.kind == varSeg || s.kind == restSeg {
			bind(s.value, "path")
		}
	}
	queryWire := map[string]bool{}
	addQuery := func(qs []wireBind) {
		for _, q := range qs {
			if queryWire[q.wire] {
				errs = append(errs, fmt.Sprintf("duplicate query parameter %q", q.wire))
			}
			queryWire[q.wire] = true
			bind(q.field, "query")
		}
	}
	addQuery(pp.query)
	addQuery(ep.query)

	headerWire := map[string]bool{}
	for _, h := range ep.headers {
		lw := strings.ToLower(h.wire)
		if headerWire[lw] {
			errs = append(errs, fmt.Sprintf("duplicate header %q", h.wire))
		}
		headerWire[lw] = true
		bind(h.field, "header")
	}

	for _, f := range sortedKeys(bound) {
		if bound[f] > 1 {
			errs = append(errs, fmt.Sprintf("input field %q is bound %d times; bind it from exactly one of path/query/header", f, bound[f]))
		}
	}

	streams, serrs := compileStreamRoute(ep, slots, bound)
	errs = append(errs, serrs...)

	if isBodyless(ep.method) {
		for _, f := range sortedKeys(inNames) {
			if _, stream := slots.inputs[f]; stream {
				continue
			}
			if bound[f] == 0 {
				if !queryBindableType(inTypes[f]) {
					errs = append(errs, fmt.Sprintf("%s cannot bind implicit query input %q; records and rich payloads require a body method", ep.method, f))
				}
				if queryWire[f] {
					errs = append(errs, fmt.Sprintf("implicit query input %q conflicts with an explicit query binding", f))
				}
			}
		}
	}

	queryVars := make([]coreHTTP.QueryVariable, 0, len(pp.query)+len(ep.query))
	for _, q := range pp.query {
		queryVars = append(queryVars, coreHTTP.QueryVariable{QueryParamName: q.wire, VariableName: q.field})
	}
	for _, q := range ep.query {
		queryVars = append(queryVars, coreHTTP.QueryVariable{QueryParamName: q.wire, VariableName: q.field})
	}
	headerVars := make([]coreHTTP.HeaderVariable, 0, len(ep.headers))
	for _, h := range ep.headers {
		headerVars = append(headerVars, coreHTTP.HeaderVariable{HeaderName: h.wire, VariableName: h.field})
	}
	auth := witTypes.None[common.AuthDetails]()
	if ep.auth != nil {
		auth = witTypes.Some(common.AuthDetails{Required: *ep.auth})
	}

	mode := witTypes.None[coreHTTP.HttpRouteMode]()
	switch ep.mode {
	case "":
	case RouteDurableStreams:
		mode = witTypes.Some(coreHTTP.HttpRouteModeDurableStreams)
	case RoutePlain:
		mode = witTypes.Some(coreHTTP.HttpRouteModePlain)
	case RouteSSE:
		mode = witTypes.Some(coreHTTP.HttpRouteModeSse)
	case RouteWebSocket:
		mode = witTypes.Some(coreHTTP.HttpRouteModeWebSocket)
	default:
		errs = append(errs, fmt.Sprintf("unknown HTTP route mode %q", ep.mode))
	}
	det := common.HttpEndpointDetails{
		HttpMethod:  witMethod(ep.method),
		PathSuffix:  witSegments(pp.segs),
		HeaderVars:  headerVars,
		QueryVars:   queryVars,
		AuthDetails: auth,
		CorsOptions: common.CorsOptions{AllowedPatterns: ep.cors},

		DurableStreams: streams,
		Mode:           mode,
	}
	return det, errs
}

func witSegments(segs []pathSeg) []common.PathSegment {
	out := make([]common.PathSegment, 0, len(segs))
	for _, s := range segs {
		switch s.kind {
		case literalSeg:
			out = append(out, common.MakePathSegmentSegment(coreHTTP.MakePathSegmentLiteral(s.value)))
		case varSeg:
			out = append(out, common.MakePathSegmentSegment(coreHTTP.MakePathSegmentPathVariable(coreHTTP.PathVariable{VariableName: s.value})))
		case restSeg:
			out = append(out, common.MakePathSegmentSegment(coreHTTP.MakePathSegmentRemainingPathVariable(coreHTTP.PathVariable{VariableName: s.value})))
		case sysSeg:
			sv := common.SystemVariableAgentType
			if s.value == "agent-version" {
				sv = common.SystemVariableAgentVersion
			}
			out = append(out, common.MakePathSegmentSystemVariable(sv))
		}
	}
	return out
}

func witMethod(verb string) common.HttpMethod {
	var method coreHTTP.HttpMethod
	switch strings.ToUpper(verb) {
	case "GET":
		method = coreHTTP.MakeHttpMethodGet()
	case "HEAD":
		method = coreHTTP.MakeHttpMethodHead()
	case "POST":
		method = coreHTTP.MakeHttpMethodPost()
	case "PUT":
		method = coreHTTP.MakeHttpMethodPut()
	case "DELETE":
		method = coreHTTP.MakeHttpMethodDelete()
	case "CONNECT":
		method = coreHTTP.MakeHttpMethodConnect()
	case "OPTIONS":
		method = coreHTTP.MakeHttpMethodOptions()
	case "TRACE":
		method = coreHTTP.MakeHttpMethodTrace()
	case "PATCH":
		method = coreHTTP.MakeHttpMethodPatch()
	default:
		method = coreHTTP.MakeHttpMethodCustom(verb)
	}
	return common.MakeHttpMethodMethod(method)
}

// routeKey renders a verb plus the full path (mount prefix ++ endpoint suffix)
// into a normalized string for collision detection. Variable names are erased,
// because the gateway matches on position — so GET /a/{x} and GET /a/{y} are the
// same route and must not both be declared.
func routeKey(method common.HttpMethod, prefix, suffix []common.PathSegment) string {
	var b strings.Builder
	b.WriteString(verbName(method))
	for _, group := range [][]common.PathSegment{prefix, suffix} {
		for _, s := range group {
			b.WriteByte('/')
			switch s.Tag() {
			case common.PathSegmentSegment:
				shared := s.Segment()
				switch shared.Tag() {
				case coreHTTP.PathSegmentLiteral:
					b.WriteString(shared.Literal())
				case coreHTTP.PathSegmentPathVariable:
					b.WriteString("{}")
				case coreHTTP.PathSegmentRemainingPathVariable:
					b.WriteString("{*}")
				}
			case common.PathSegmentSystemVariable:
				if s.SystemVariable() == common.SystemVariableAgentVersion {
					b.WriteString("{agent-version}")
				} else {
					b.WriteString("{agent-type}")
				}
			}
		}
	}
	return b.String()
}

func verbName(m common.HttpMethod) string {
	if m.Tag() == common.HttpMethodAny {
		return "*"
	}
	method := m.Method()
	switch method.Tag() {
	case coreHTTP.HttpMethodGet:
		return "GET"
	case coreHTTP.HttpMethodHead:
		return "HEAD"
	case coreHTTP.HttpMethodPost:
		return "POST"
	case coreHTTP.HttpMethodPut:
		return "PUT"
	case coreHTTP.HttpMethodDelete:
		return "DELETE"
	case coreHTTP.HttpMethodConnect:
		return "CONNECT"
	case coreHTTP.HttpMethodOptions:
		return "OPTIONS"
	case coreHTTP.HttpMethodTrace:
		return "TRACE"
	case coreHTTP.HttpMethodPatch:
		return "PATCH"
	default:
		return method.Custom()
	}
}

func fieldNameSet(fs []engine.Field) map[string]bool {
	m := make(map[string]bool, len(fs))
	for _, f := range fs {
		m[f.Name] = true
	}
	return m
}

func fieldTypeMap(fs []engine.Field) map[string]reflect.Type {
	m := make(map[string]reflect.Type, len(fs))
	for _, f := range fs {
		m[f.Name] = f.Typ
	}
	return m
}

func sortedKeys[V any](m map[string]V) []string {
	out := make([]string, 0, len(m))
	for k := range m {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}

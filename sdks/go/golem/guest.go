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
	"context"
	"errors"
	"fmt"
	"reflect"

	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	guestExports "github.com/golemcloud/golem/sdks/go/golem/internal/exports/export_golem_agent_guest"
	loadExports "github.com/golemcloud/golem/sdks/go/golem/internal/exports/export_golem_api_load_snapshot"
	saveExports "github.com/golemcloud/golem/sdks/go/golem/internal/exports/export_golem_api_save_snapshot"
	common "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_agent_common"
	apihost "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_api_host"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// Stages a dispatch can panic in, so a recovered panic can be attributed to the
// agent's code or to the SDK itself.
const (
	stageDecode  = "decoding input"
	stageHandler = "agent method"
	stageEncode  = "encoding output"
)

// panicError is an agent method's panic, attributed to the stage it occurred
// in.
type panicError struct {
	Method string
	Stage  string
	Value  any
}

// Internal reports whether the panic came from SDK machinery (marshaling)
// rather than from the agent's handler — i.e. whether it is our bug. An
// [engine.EncodeError] is the agent supplying an unencodable value, so it is not
// internal even though it surfaces in the encode stage.
func (e *panicError) Internal() bool {
	if _, ok := e.Value.(*engine.EncodeError); ok {
		return false
	}
	return e.Stage != stageHandler
}

func (e *panicError) Error() string {
	if ee, ok := e.Value.(*engine.EncodeError); ok {
		return fmt.Sprintf("agent method %q returned a value that cannot be encoded: %s", e.Method, ee.Error())
	}
	if e.Internal() {
		return fmt.Sprintf("INTERNAL SDK ERROR while %s for method %q: %v", e.Stage, e.Method, e.Value)
	}
	return fmt.Sprintf("agent method %q panicked: %v", e.Method, e.Value)
}

// Unwrap exposes the recovered value when it is itself an error, so a wrapped
// cause (e.g. a RemoteCallError from a nested call, or an engine.EncodeError) stays
// reachable via errors.As/Is.
func (e *panicError) Unwrap() error {
	if err, ok := e.Value.(error); ok {
		return err
	}
	return nil
}

// decodeError marks failures that really are the caller's bad input, so they can
// be reported as invalid-input rather than a generic failure.
type decodeError struct{ msg string }

func (e *decodeError) Error() string { return e.msg }

// customError builds agent-error's custom-error case carrying a string payload:
// the right bucket for failures that are neither bad input nor an unknown
// method (a panic is not "invalid input").
func customError(msg string) types.AgentError {
	return types.MakeAgentErrorCustomError(types.TypedSchemaValue{
		Graph: types.SchemaGraph{
			TypeNodes: []types.SchemaTypeNode{{Body: types.MakeSchemaTypeBodyStringType()}},
			Root:      0,
		},
		Value: types.SchemaValueTree{
			ValueNodes: []types.SchemaValueNode{types.MakeSchemaValueNodeStringValue(msg)},
			Root:       0,
		},
	})
}

// toAgentError maps an SDK or handler error onto the right agent-error case.
func toAgentError(err error) types.AgentError {
	if errors.Is(err, context.Canceled) {
		return types.MakeAgentErrorCancelled()
	}
	var de *decodeError
	if errors.As(err, &de) {
		return types.MakeAgentErrorInvalidInput(de.Error())
	}
	return customError(err.Error())
}

// initializeAgent builds the worker's single agent instance from its type name
// and constructor parameters, running the constructor. It backs the host's
// `initialize` call for a new agent.
func initializeAgent(agentType string, input types.SchemaValueTree, caller *InvocationContext) (result witTypes.Result[witTypes.Unit, types.AgentError]) {
	defer func() {
		if r := recover(); r != nil {
			if err, ok := r.(error); ok && errors.Is(err, context.Canceled) {
				active = nil
				result = witTypes.Err[witTypes.Unit](toAgentError(err))
			} else {
				panic(r)
			}
		}
	}()
	inst, idVal, res := beginAgent(agentType, input)
	if inst == nil {
		return res
	}
	inst.state = inst.def.newState(idVal, caller)
	return res
}

// restoreAgent brings the agent back on a fresh instance from a snapshot. It
// does not run the constructor: see [restoreState].
func restoreAgent(agentType string, input types.SchemaValueTree, caller *InvocationContext, snap savedState) error {
	inst, idVal, res := beginAgent(agentType, input)
	if inst == nil {
		return agentErrorToGo(res.Err())
	}
	state, err := restoreState(inst.def, idVal, caller, snap)
	if err != nil {
		active = nil
		return err
	}
	inst.state = state
	return nil
}

// beginAgent checks the agent type, decodes its id and publishes the instance,
// still without state. It is published first so a constructor or a restore hook
// that reads config populates the same per-worker config cache the methods use;
// neither sees the not-yet-built state, so the nil state is unobservable. A nil
// instance means failure, reported in the result.
//
// The constructor input's cards are this component's: the ones the decode did
// not take go back to the host however the call ends.
func beginAgent(agentType string, input types.SchemaValueTree) (*instance, reflect.Value, witTypes.Result[witTypes.Unit, types.AgentError]) {
	defer engine.ReleaseCardsIn(input.ValueNodes, releaseCard)
	fail := func(e types.AgentError) (*instance, reflect.Value, witTypes.Result[witTypes.Unit, types.AgentError]) {
		return nil, reflect.Value{}, witTypes.Err[witTypes.Unit](e)
	}
	// Route structured logging (slog, and via it the standard log package)
	// through the host logging channel so it carries a real level + context.
	// Build-tag-gated to the wasm target so native `go test` never links the
	// host call (see loginstall_*.go).
	installDefaultLogger()
	if _, ds := defs.discover(); agentDefErrors(ds, agentType) != "" {
		return fail(customError("agent definition errors:\n" + agentDefErrors(ds, agentType)))
	}
	e := defs.agents[agentType]
	if e == nil {
		return fail(types.MakeAgentErrorInvalidType("unknown agent type: " + agentType))
	}
	if active != nil {
		return fail(customError("agent already initialized"))
	}
	idVal := reflect.New(e.idType).Elem()
	if err := decodeParams(input, e.idFields, idVal); err != nil {
		return fail(types.MakeAgentErrorInvalidInput(err.Error()))
	}
	inst := &instance{def: e}
	active = inst
	return inst, idVal, witTypes.Ok[witTypes.Unit, types.AgentError](witTypes.Unit{})
}

func init() {
	guestExports.Exports.Initialize = func(agentType string, input types.SchemaValueTree) witTypes.Result[witTypes.Unit, types.AgentError] {
		caller, end := newInvocationContext()
		defer end(false)
		return initializeAgent(agentType, input, caller)
	}

	guestExports.Exports.Invoke = func(methodName string, input types.SchemaValueTree) witTypes.Result[witTypes.Option[types.SchemaValueTree], types.AgentError] {
		// The input's cards are this component's: the ones the decode did not
		// take go back to the host however the invocation ends.
		defer engine.ReleaseCardsIn(input.ValueNodes, releaseCard)
		fail := func(e types.AgentError) witTypes.Result[witTypes.Option[types.SchemaValueTree], types.AgentError] {
			return witTypes.Err[witTypes.Option[types.SchemaValueTree]](e)
		}
		if active == nil {
			return fail(types.MakeAgentErrorInvalidMethod("agent not initialized"))
		}
		m := active.def.methods[methodName]
		if m == nil {
			return fail(types.MakeAgentErrorInvalidMethod("unknown method: " + methodName))
		}
		// The caller is read only when the handler asks for it: the read allocates, and an
		// allocation can start a garbage collection whose clock reads the oplog records.
		caller, end := newInvocationContext()
		defer end(false)
		out, err := m.invoke(active, caller, input)
		end(err == nil && out != nil && engine.HoldsStream(out.ValueNodes))
		if err != nil {
			return fail(toAgentError(err))
		}
		if out == nil {
			return witTypes.Ok[witTypes.Option[types.SchemaValueTree], types.AgentError](
				witTypes.None[types.SchemaValueTree]())
		}
		return witTypes.Ok[witTypes.Option[types.SchemaValueTree], types.AgentError](
			witTypes.Some(*out))
	}

	// GetDefinition has no error channel in the WIT. It is only valid after a
	// successful initialize, and initialize refuses an agent with definition
	// errors — so by the time this runs the type is already validated.
	guestExports.Exports.GetDefinition = func() common.AgentType {
		types, _ := defs.discover()
		want := ""
		if active != nil {
			want = active.def.name
		} else if len(defs.order) > 0 {
			want = defs.order[0]
		}
		for _, at := range types {
			if at.TypeName == want {
				return at
			}
		}
		return common.AgentType{}
	}

	guestExports.Exports.DiscoverAgentTypes = func() witTypes.Result[[]common.AgentType, types.AgentError] {
		agentTypes, ds := defs.discover()
		if len(ds) > 0 {
			return witTypes.Err[[]common.AgentType](customError(engine.AllErrors(ds)))
		}
		return witTypes.Ok[[]common.AgentType, types.AgentError](agentTypes)
	}

	// save/load-snapshot serialize and restore the running instance's state.
	// Successful saves return ok; existing save failures still trap.
	saveExports.Exports.Save = func() witTypes.Result[apihost.Snapshot, string] {
		if active == nil {
			panic(fmt.Errorf("golem: save-snapshot before initialize"))
		}
		if reason := noSnapshotHooks(active); reason != "" {
			return witTypes.Err[apihost.Snapshot](reason)
		}
		snap, err := saveState(active.state)
		if err != nil {
			panic(fmt.Errorf("golem: snapshot save failed: %w", err))
		}
		return witTypes.Ok[apihost.Snapshot, string](snap)
	}

	loadExports.Exports.Load = func(snap apihost.Snapshot, constructor types.SchemaValueTree) witTypes.Result[witTypes.Unit, string] {
		// Snapshot recovery runs on a FRESH instance: the host does not call
		// initialize first, it hands us the snapshot and expects the agent to
		// come back on its own, without its constructor running again. The
		// agent type comes from GOLEM_AGENT_TYPE, and the host passes the
		// constructor parameters that initialize received.
		if active != nil {
			return witTypes.Err[witTypes.Unit]("agent already initialized")
		}
		agentType := selfEnv(agentTypeEnvVar)
		if agentType == "" {
			return witTypes.Err[witTypes.Unit](envVarNotReadable(agentTypeEnvVar))
		}
		state, err := splitSnapshot(snap)
		if err != nil {
			return witTypes.Err[witTypes.Unit](err.Error())
		}
		caller, end := newInvocationContext()
		defer end(false)
		if err := restoreAgent(agentType, constructor, caller, state); err != nil {
			return witTypes.Err[witTypes.Unit](err.Error())
		}
		return witTypes.Ok[witTypes.Unit, string](witTypes.Unit{})
	}
}

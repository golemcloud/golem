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

//go:build !wasip1

package witschema_test

import (
	"errors"
	"reflect"
	"strings"
	"testing"

	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	"github.com/golemcloud/golem/sdks/go/golem/internal/link"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	"github.com/golemcloud/golem/sdks/go/golem/internal/witschema"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

func TestDecodeOwnedReleasesRejectedCapabilities(t *testing.T) {
	type result struct {
		First golem.Secret[string]
		Later string
	}
	for _, outcome := range []string{"malformed", "unexpected", "panic", "success"} {
		t.Run(outcome, func(t *testing.T) {
			released := witschema.RecordReleasedNodes(t)
			tree := types.SchemaValueTree{Root: 0, ValueNodes: []types.SchemaValueNode{
				types.MakeSchemaValueNodeRecordValue([]int32{1, 2}),
				types.MakeSchemaValueNodeSecretValue(new(types.Secret)),
				types.MakeSchemaValueNodeStringValue("valid"),
			}}
			if outcome == "malformed" {
				tree.ValueNodes[2] = types.MakeSchemaValueNodeBoolValue(true)
				// These later capabilities are never reached by the decoder.
				tree.ValueNodes = append(tree.ValueNodes,
					types.MakeSchemaValueNodeQuotaTokenHandle(new(types.QuotaToken)),
					types.MakeSchemaValueNodePermissionCardHandle(new(types.PermissionCard)),
					types.MakeSchemaValueNodeStreamValue(new(types.SchemaValueStream)))
			}
			codec := link.NewEngine().Compile(reflect.TypeFor[result]())
			rejected := errors.New("command declares no result")
			var delivered result
			var err error
			var panicked any
			func() {
				defer func() { panicked = recover() }()
				delivered, err = witschema.DecodeOwned(tree, func() (result, error) {
					var out result
					if outcome == "unexpected" {
						return out, rejected
					}
					dec := engine.Decoder{Nodes: tree.ValueNodes}
					if err := codec.Decode(&dec, reflect.ValueOf(&out).Elem(), tree.Root); err != nil {
						return out, err
					}
					if outcome == "panic" {
						panic(rejected)
					}
					return out, nil
				})
			}()
			switch outcome {
			case "malformed":
				if err == nil || panicked != nil {
					t.Fatalf("malformed decode: %v, panic %v", err, panicked)
				}
			case "unexpected":
				if !errors.Is(err, rejected) || panicked != nil {
					t.Fatalf("unexpected payload: %v, panic %v", err, panicked)
				}
			case "panic":
				if panicked != rejected {
					t.Fatalf("panic replaced: %v", panicked)
				}
			case "success":
				if err != nil || panicked != nil || len(*released) != 0 || delivered.Later != "valid" {
					t.Fatalf("delivered capabilities released: %v, %v, %v", *released, err, panicked)
				}
				return
			}
			want := map[uint8]int{types.SchemaValueNodeSecretValue: 1}
			if outcome == "malformed" {
				want[types.SchemaValueNodeQuotaTokenHandle] = 1
				want[types.SchemaValueNodePermissionCardHandle] = 1
				want[types.SchemaValueNodeStreamValue] = 1
			}
			counts := map[uint8]int{}
			for _, node := range *released {
				counts[node.Tag()]++
			}
			if !reflect.DeepEqual(counts, want) {
				t.Fatalf("released %v, want each capability exactly once: %v", counts, want)
			}
		})
	}
}

func TestSharedErrorsAndWrongInvocationOutputsReleaseRejectedCapabilities(t *testing.T) {
	for _, scenario := range []string{"agent-domain", "unknown-tool-error", "agent-output", "tool-output"} {
		t.Run(scenario, func(t *testing.T) {
			released := witschema.RecordReleasedNodes(t)
			tree := types.SchemaValueTree{ValueNodes: []types.SchemaValueNode{
				types.MakeSchemaValueNodeStringValue("plain root with unreachable capabilities"),
				types.MakeSchemaValueNodeSecretValue(new(types.Secret)),
				types.MakeSchemaValueNodeQuotaTokenHandle(new(types.QuotaToken)),
				types.MakeSchemaValueNodePermissionCardHandle(new(types.PermissionCard)),
				types.MakeSchemaValueNodeStreamValue(new(types.SchemaValueStream)),
			}}
			payload := types.TypedSchemaValue{Value: tree}
			var err error
			switch scenario {
			case "agent-domain":
				err = link.RemoteCallError("agent", "method", types.MakeRpcErrorRemoteAgentError(types.MakeAgentErrorCustomError(payload)))
				if !strings.Contains(err.Error(), "agent error payload cannot contain capabilities") {
					t.Fatalf("agent domain accepted a capability: %v", err)
				}
			case "unknown-tool-error":
				previous := link.ToolCallError
				link.ToolCallError = nil
				t.Cleanup(func() { link.ToolCallError = previous })
				err = link.RemoteCallError("tool", "command", types.MakeRpcErrorRemoteToolError(types.MakeToolErrorCustomError(types.CustomToolError{Name: "unknown", Payload: payload})))
				var cause *golem.ToolError
				if !errors.As(err, &cause) || cause.Kind != golem.ToolCustomError || cause.ErrorName != "unknown" {
					t.Fatalf("lost custom tool error: %v", err)
				}
				if len(*released) != 0 {
					t.Fatalf("released retained payload: %v", *released)
				}
				// An unconsumed payload still owns every capability, including
				// unreachable nodes, until its owner releases it.
				witschema.ReleaseTree(link.TypedValueWit(cause.Payload()).Value)
			case "agent-output":
				inv := golem.NewToolInvocation[golem.Unit](link.InvocationOps{
					ID: types.InvocationId{Owner: types.MakeInvocationOwnerTool("tool")},
					Await: func() witTypes.Result[types.InvocationOutput, types.RpcError] {
						return witTypes.Ok[types.InvocationOutput, types.RpcError](types.MakeInvocationOutputAgent(witTypes.Some(tree)))
					},
				}, "command", func(witTypes.Option[types.SchemaValueTree]) (golem.Unit, error) {
					t.Fatal("wrong output reached the tool decoder")
					return golem.Unit{}, nil
				}, nil)
				_, err = inv.AwaitResult()
			case "tool-output":
				inv := link.AnyInvocation(link.InvocationOps{
					ID: types.InvocationId{Owner: types.MakeInvocationOwnerAgent(types.AgentId{})},
					Await: func() witTypes.Result[types.InvocationOutput, types.RpcError] {
						return witTypes.Ok[types.InvocationOutput, types.RpcError](types.MakeInvocationOutputTool(witTypes.Some(tree)))
					},
				}, "method", func(witTypes.Option[types.SchemaValueTree]) (any, error) {
					t.Fatal("wrong output reached the agent decoder")
					return nil, nil
				}).(*golem.Invocation[any])
				_, err = inv.AwaitResult()
			}
			if err == nil || len(*released) != 4 {
				t.Fatalf("error %v, released %v: want each of four capabilities released", err, *released)
			}
			for index, node := range *released {
				if node.Tag() != tree.ValueNodes[index+1].Tag() {
					t.Fatalf("released wrong capability at %d: %d", index, node.Tag())
				}
			}
		})
	}
}

func TestAgentResultsThatDoNotFitTheMethodReleaseTheirCapabilities(t *testing.T) {
	agent := golem.DefineAgent[struct{ Name string }](golem.Spec{Name: "ResultOwner"})
	text := agent.Method[golem.Unit, string]("text")
	unit := agent.Method[golem.Unit, golem.Unit]("unit")
	previous := link.GetInvocationOps
	t.Cleanup(func() { link.GetInvocationOps = previous })
	for name, await := range map[string]func(golem.InvocationID) error{
		"undecodable": func(id golem.InvocationID) error {
			_, err := text.Invocation(id).AwaitResult()
			if err == nil {
				return errors.New("a record decoded as a string")
			}
			return nil
		},
		"unit": func(id golem.InvocationID) error {
			_, err := unit.Invocation(id).AwaitResult()
			return err
		},
	} {
		t.Run(name, func(t *testing.T) {
			released := witschema.RecordReleasedNodes(t)
			link.GetInvocationOps = func(id types.InvocationId) link.InvocationOps {
				return link.InvocationOps{ID: id, Await: func() witTypes.Result[types.InvocationOutput, types.RpcError] {
					return witTypes.Ok[types.InvocationOutput, types.RpcError](types.MakeInvocationOutputAgent(witTypes.Some(types.SchemaValueTree{
						ValueNodes: []types.SchemaValueNode{
							types.MakeSchemaValueNodeRecordValue([]int32{1, 2}),
							types.MakeSchemaValueNodeSecretValue(new(types.Secret)),
							types.MakeSchemaValueNodeStreamValue(new(types.SchemaValueStream)),
						},
					})))
				}}
			}
			if err := await(golem.InvocationID{}); err != nil {
				t.Fatal(err)
			}
			if len(*released) != 2 || (*released)[0].Tag() != types.SchemaValueNodeSecretValue || (*released)[1].Tag() != types.SchemaValueNodeStreamValue {
				t.Fatalf("released %v, want the secret and the stream once", *released)
			}
		})
	}
}

func TestBaseRemoteToolErrorPayloadOwnership(t *testing.T) {
	previous := link.ToolCallError
	link.ToolCallError = nil
	t.Cleanup(func() { link.ToolCallError = previous })
	released := witschema.RecordReleasedNodes(t)
	tree := types.SchemaValueTree{ValueNodes: []types.SchemaValueNode{
		types.MakeSchemaValueNodeRecordValue([]int32{1, 2}),
		types.MakeSchemaValueNodePermissionCardHandle(new(types.PermissionCard)),
		types.MakeSchemaValueNodeStringValue("retained"),
	}}
	err := link.RemoteCallError("agent", "method", types.MakeRpcErrorRemoteToolError(types.MakeToolErrorCustomError(types.CustomToolError{
		Name: "delegated", Payload: types.TypedSchemaValue{Value: tree},
	})))
	var cause *golem.ToolError
	if !errors.As(err, &cause) || cause.Kind != golem.ToolCustomError || cause.ErrorName != "delegated" {
		t.Fatalf("lost structured cause: %v", err)
	}
	copyOfError := *cause
	type rejected struct {
		Card  golem.PermissionCard
		Later bool
	}
	if _, decodeErr := golem.DecodeTypedValue[rejected](cause.Payload()); decodeErr == nil {
		t.Fatal("malformed payload decoded")
	}
	type accepted struct {
		Card  golem.PermissionCard
		Later string
	}
	value, decodeErr := golem.DecodeTypedValue[accepted](copyOfError.Payload())
	if decodeErr != nil || value.Later != "retained" {
		t.Fatalf("failed decode did not restore ownership: %+v, %v", value, decodeErr)
	}
	if _, decodeErr := golem.DecodeTypedValue[accepted](cause.Payload()); !errors.Is(decodeErr, golem.ErrPermissionCardTaken) {
		t.Fatalf("copied payload did not share ownership: %v", decodeErr)
	}
	witschema.ReleaseTree(link.TypedValueWit(cause.Payload()).Value)
	if len(*released) != 0 {
		t.Fatalf("released delivered card: %v", *released)
	}
	witschema.ReleaseTree(link.TypedValueWit(golem.EncodeTypedValue(value)).Value)
	if len(*released) != 1 || (*released)[0].Tag() != types.SchemaValueNodePermissionCardHandle {
		t.Fatalf("delivered card was not released exactly once by its new owner: %v", *released)
	}
}

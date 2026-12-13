package reflection

import (
	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/tool"
)

type RawActorID = RawAgentID
type DynamicActorClient = DynamicAgentClient
type ActorType = AgentType
type ActorClient = AgentClient
type Function = Tool
type FunctionClient = ToolClient
type DynamicFunctionClient = DynamicToolClient

// ActorID returns the same identity as [DynamicAgentClient.AgentID].
func (c *DynamicAgentClient) ActorID() string { return c.AgentID() }

// ActorID returns the same identity as [AgentClient.AgentID].
func (c *AgentClient) ActorID() string { return c.AgentID() }

// ActorType returns the same snapshot as [AgentClient.AgentType].
func (c *AgentClient) ActorType() ActorType { return c.AgentType() }

// ActorID is the actor spelling of [AgentType.AgentID].
func (r AgentType) ActorID(ctorArgs map[string]any, phantom golem.Option[golem.UUID]) (string, error) {
	return r.AgentID(ctorArgs, phantom)
}

// DiscoverActorTypes is the actor spelling of [DiscoverAgentTypes].
func DiscoverActorTypes() []ActorType { return DiscoverAgentTypes() }

// DiscoverActorType is the actor spelling of [DiscoverAgentType].
func DiscoverActorType(name string) (ActorType, bool) { return DiscoverAgentType(name) }

// DiscoverActorTypeByID is the actor spelling of [DiscoverAgentTypeByID].
func DiscoverActorTypeByID(actorID string) (ActorType, bool) { return DiscoverAgentTypeByID(actorID) }

// ParseRawActorID is the actor spelling of [ParseRawAgentID].
func ParseRawActorID(actorID string) (RawActorID, error) { return ParseRawAgentID(actorID) }

// BindActorID is the actor spelling of [BindAgentID].
func BindActorID(actorID string) (*DynamicActorClient, error) { return BindAgentID(actorID) }

// MakeActorID is the actor spelling of [MakeAgentID].
func MakeActorID(typeName string, constructor golem.TypedValue, phantom golem.Option[golem.UUID]) (string, error) {
	return MakeAgentID(typeName, constructor, phantom)
}

// FunctionName returns the same name as [DynamicToolClient.ToolName].
func (c *DynamicToolClient) FunctionName() string { return c.ToolName() }

// BindFunction is the function spelling of [BindTool].
func BindFunction(functionName string) *DynamicFunctionClient { return BindTool(functionName) }

// Function returns the same snapshot as [ToolClient.Tool].
func (c *ToolClient) Function() Function { return c.Tool() }

// FunctionOf is the function spelling of [ToolOf].
func FunctionOf(m tool.Metadata) Function { return ToolOf(m) }

// DiscoverFunctions is the function spelling of [DiscoverTools].
func DiscoverFunctions() []Function { return DiscoverTools() }

// DiscoverFunction is the function spelling of [DiscoverTool].
func DiscoverFunction(name string) (Function, bool) { return DiscoverTool(name) }

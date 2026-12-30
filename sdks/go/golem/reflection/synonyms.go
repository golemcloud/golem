package reflection

import (
	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/tool"
)

type DynamicActorClient = DynamicAgentClient
type ActorType = AgentType
type ActorClient = AgentClient
type Function = Tool
type FunctionClient = ToolClient
type DynamicFunctionClient = DynamicToolClient

// ActorID returns the same identity as [DynamicAgentClient.AgentID].
func (c *DynamicAgentClient) ActorID() golem.ActorID { return c.AgentID() }

// ActorID returns the same identity as [AgentClient.AgentID].
func (c *AgentClient) ActorID() (golem.ActorID, error) { return c.AgentID() }

// ActorType returns the same snapshot as [AgentClient.AgentType].
func (c *AgentClient) ActorType() ActorType { return c.AgentType() }

// DiscoverActorTypes is the actor spelling of [DiscoverAgentTypes].
func DiscoverActorTypes() []ActorType { return DiscoverAgentTypes() }

// DiscoverActorType is the actor spelling of [DiscoverAgentType].
func DiscoverActorType(name string) (ActorType, bool) { return DiscoverAgentType(name) }

// DiscoverActorTypeByID is the actor spelling of [DiscoverAgentTypeByID].
func DiscoverActorTypeByID(id golem.ActorID) (ActorType, bool) { return DiscoverAgentTypeByID(id) }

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

package oplog

type ActorInvocationStartedParameters = AgentInvocationStartedParameters
type ActorInvocationFinishedParameters = AgentInvocationFinishedParameters

const (
	ActorInvocationStarted    = AgentInvocationStarted
	ActorInvocationFinished   = AgentInvocationFinished
	PendingActorInvocation    = PendingAgentInvocation
	FunctionAttachmentRead    = ToolAttachmentRead
	FunctionAttachmentControl = ToolAttachmentControl
)

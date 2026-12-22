package golem

import (
	"iter"
	"time"
)

type ParsedActorID[Id any] = ParsedAgentID[Id]
type ActorID = AgentID
type ActorOperationErrorKind = AgentOperationErrorKind
type ActorOperationError = AgentOperationError
type ActorStatus = AgentStatus
type ActorMetadata = AgentMetadata
type GetActorsOptions = GetAgentsOptions
type ActorFilter = AgentFilter
type RevertActorTarget = RevertAgentTarget
type ActorStream[T any] = AgentStream[T]
type ActorStreamWriter[T any] = AgentStreamWriter[T]
type ActorErrorKind = AgentErrorKind
type ActorError = AgentError
type ActorDependency = AgentDependency
type ActorDefinition[Id any, Cfg any] = AgentDefinition[Id, Cfg]
type ActorImpl[Id any, S any, Cfg any] = AgentImpl[Id, S, Cfg]
type ActorPrincipal = AgentPrincipal
type ActorClientSpec = AgentClientSpec
type ActorClient[Shape any] = AgentClient[Shape]
type FullActorClient[Id any, Cfg any] = FullAgentClient[Id, Cfg]

const (
	ActorOperationPermissionDenied = AgentOperationPermissionDenied
	ActorOperationBackendError     = AgentOperationBackendError
	ActorStatusRunning             = AgentStatusRunning
	ActorStatusIdle                = AgentStatusIdle
	ActorStatusSuspended           = AgentStatusSuspended
	ActorStatusInterrupted         = AgentStatusInterrupted
	ActorStatusRetrying            = AgentStatusRetrying
	ActorStatusFailed              = AgentStatusFailed
	ActorStatusExited              = AgentStatusExited
	ActorInvalidInput              = AgentInvalidInput
	ActorInvalidMethod             = AgentInvalidMethod
	ActorInvalidType               = AgentInvalidType
	ActorInvalidActorID            = AgentInvalidAgentID
	ActorCustomError               = AgentCustomError
	RemoteActorError               = RemoteAgentError
)

// ParseActorID is the actor spelling of [ParseAgentID].
func ParseActorID[Id any](actorID string) (ParsedActorID[Id], error) {
	return ParseAgentID[Id](actorID)
}

// NewActorStream is the actor spelling of [NewAgentStream].
func NewActorStream[T any]() (*ActorStreamWriter[T], ActorStream[T]) {
	return NewAgentStream[T]()
}

// DefineActor is the actor spelling of [DefineAgent].
func DefineActor[Id any](spec Spec) *ActorDefinition[Id, NoConfig] {
	return DefineAgent[Id](spec)
}

// DefineConfiguredActor is the actor spelling of [DefineConfiguredAgent].
func DefineConfiguredActor[Id any, Cfg any](spec Spec) *ActorDefinition[Id, Cfg] {
	return DefineConfiguredAgent[Id, Cfg](spec)
}

// DefineActorClient is the actor spelling of [DefineAgentClient].
func DefineActorClient[Shape any]() *ActorClient[Shape] { return DefineAgentClient[Shape]() }

// DefineFullActorClient is the actor spelling of [DefineFullAgentClient].
func DefineFullActorClient[Id any](name string, spec ActorClientSpec) *FullActorClient[Id, NoConfig] {
	return DefineFullAgentClient[Id](name, spec)
}

// DefineConfiguredFullActorClient is the actor spelling of [DefineConfiguredFullAgentClient].
func DefineConfiguredFullActorClient[Id any, Cfg any](name string, spec ActorClientSpec) *FullActorClient[Id, Cfg] {
	return DefineConfiguredFullAgentClient[Id, Cfg](name, spec)
}

// ActorID returns the same raw identity as [Client.AgentID].
func (c Client[Id]) ActorID() string { return c.AgentID() }

// ActorID is the actor spelling of [AgentDefinition.AgentID].
func (a *AgentDefinition[Id, Cfg]) ActorID(id Id, phantom Option[UUID]) string {
	return a.AgentID(id, phantom)
}

// ActorID returns the same raw identity as [Context.AgentID].
func (c *Context[S]) ActorID() string { return c.AgentID() }

// ActorID returns the same raw identity as [InitContext.AgentID].
func (c *InitContext[Id, S, Cfg]) ActorID() string { return c.AgentID() }

// ActorID is the actor spelling of [FullAgentClient.AgentID].
func (a *FullAgentClient[Id, Cfg]) ActorID(id Id, phantom Option[UUID]) (string, error) {
	return a.AgentID(id, phantom)
}

// ActorHolder is the actor spelling of [AgentHolder].
func ActorHolder(id ActorID) Holder { return AgentHolder(id) }

// GetActorMetadata is the actor spelling of [GetAgentMetadata].
func GetActorMetadata(id ActorID) (ActorMetadata, bool) { return GetAgentMetadata(id) }

// GetActors is the actor spelling of [GetAgents].
func GetActors(componentID UUID, opts GetActorsOptions) iter.Seq2[ActorMetadata, error] {
	return GetAgents(componentID, opts)
}

// MustGetActors is the actor spelling of [MustGetAgents].
func MustGetActors(componentID UUID, opts GetActorsOptions) iter.Seq[ActorMetadata] {
	return MustGetAgents(componentID, opts)
}

// ActorNameFilter is the actor spelling of [AgentNameFilter].
func ActorNameFilter(cmp StringFilterComparator, value string) ActorFilter {
	return AgentNameFilter(cmp, value)
}

// ActorStatusFilter is the actor spelling of [AgentStatusFilter].
func ActorStatusFilter(cmp FilterComparator, value ActorStatus) ActorFilter {
	return AgentStatusFilter(cmp, value)
}

// ActorVersionFilter is the actor spelling of [AgentVersionFilter].
func ActorVersionFilter(cmp FilterComparator, revision uint64) ActorFilter {
	return AgentVersionFilter(cmp, revision)
}

// ActorCreatedAtFilter is the actor spelling of [AgentCreatedAtFilter].
func ActorCreatedAtFilter(cmp FilterComparator, t time.Time) ActorFilter {
	return AgentCreatedAtFilter(cmp, t)
}

// ActorEnvFilter is the actor spelling of [AgentEnvFilter].
func ActorEnvFilter(name string, cmp StringFilterComparator, value string) ActorFilter {
	return AgentEnvFilter(name, cmp, value)
}

// ActorConfigFilter is the actor spelling of [AgentConfigFilter].
func ActorConfigFilter(name string, cmp StringFilterComparator, value string) ActorFilter {
	return AgentConfigFilter(name, cmp, value)
}

// UpdateActor is the actor spelling of [UpdateAgent].
func UpdateActor(id ActorID, revision uint64, mode UpdateMode) error {
	return UpdateAgent(id, revision, mode)
}

// MustUpdateActor is the actor spelling of [MustUpdateAgent].
func MustUpdateActor(id ActorID, revision uint64, mode UpdateMode) {
	MustUpdateAgent(id, revision, mode)
}

// RevertActor is the actor spelling of [RevertAgent].
func RevertActor(id ActorID, target RevertActorTarget) error { return RevertAgent(id, target) }

// MustRevertActor is the actor spelling of [MustRevertAgent].
func MustRevertActor(id ActorID, target RevertActorTarget) { MustRevertAgent(id, target) }

// ForkActor is the actor spelling of [ForkAgent].
func ForkActor(source, target ActorID, cutOff uint64) error { return ForkAgent(source, target, cutOff) }

// MustForkActor is the actor spelling of [MustForkAgent].
func MustForkActor(source, target ActorID, cutOff uint64) { MustForkAgent(source, target, cutOff) }

// ResolveActorID is the actor spelling of [ResolveAgentID].
func ResolveActorID(reference, actorName string) (ActorID, bool) {
	return ResolveAgentID(reference, actorName)
}

// ResolveActorIDStrict is the actor spelling of [ResolveAgentIDStrict].
func ResolveActorIDStrict(reference, actorName string) (ActorID, bool) {
	return ResolveAgentIDStrict(reference, actorName)
}

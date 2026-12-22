// Package function provides the function authoring and invocation API.
package function

import "github.com/golemcloud/golem/sdks/go/golem/tool"

type Context = tool.Context
type OutputContext = tool.OutputContext
type CallErrorKind = tool.CallErrorKind
type CallError = tool.CallError
type Streams = tool.Streams
type Invocation[O any] = tool.Invocation[O]
type Collected[O any] = tool.Collected[O]
type Spec = tool.Spec
type Definition[T any] = tool.Definition[T]
type Client[T any] = tool.Client[T]
type Group[T any] = tool.Group[T]
type Command[T any, A any, O any] = tool.Command[T, A, O]
type OutputCommand[T any, A any, O any] = tool.OutputCommand[T, A, O]
type ErrorKind = tool.ErrorKind
type ErrorSpec = tool.ErrorSpec
type ErrorDef = tool.ErrorDef
type ErrorCase[P any, T any] = tool.ErrorCase[P, T]
type RaisedError = tool.RaisedError
type MiddlewareSpec = tool.MiddlewareSpec
type Middleware[T any, P any, W any] = tool.Middleware[T, P, W]
type MiddlewareCall = tool.MiddlewareCall
type MiddlewareContext[P any] = tool.MiddlewareContext[P]
type MiddlewareOutputContext[P any] = tool.MiddlewareOutputContext[P]
type Underlying[A any, O any] = tool.Underlying[A, O]
type UnderlyingOutput[A any, O any] = tool.UnderlyingOutput[A, O]
type UniversalMiddleware[P any] = tool.UniversalMiddleware[P]
type UniversalMiddlewareContext[P any] = tool.UniversalMiddlewareContext[P]
type Metadata = tool.Metadata
type CommandSpec = tool.CommandSpec
type GlobalsSpec = tool.GlobalsSpec
type OutputSpec = tool.OutputSpec
type PositionalArg[T any] = tool.PositionalArg[T]
type TailArg[T any] = tool.TailArg[T]
type OptionArg[T any] = tool.OptionArg[T]
type ListArg[T any] = tool.ListArg[T]
type MapArg[K comparable, V any] = tool.MapArg[K, V]
type FlagArg = tool.FlagArg
type CountFlagArg = tool.CountFlagArg
type StdinArg = tool.StdinArg
type Ref = tool.Ref
type Refs = tool.Refs
type OutputFailure = tool.OutputFailure
type OutputError = tool.OutputError
type Output = tool.Output

const (
	CallInvalidInput        = tool.CallInvalidInput
	CallConstraintViolation = tool.CallConstraintViolation
	CallDeclaredError       = tool.CallDeclaredError
	CallInvalidResult       = tool.CallInvalidResult
	CallUnknownTool         = tool.CallUnknownTool
	CallUnknownFunction     = tool.CallUnknownFunction
	CallUnknownCommand      = tool.CallUnknownCommand
	CallDenied              = tool.CallDenied
	CallCancelled           = tool.CallCancelled
	CallResourceExhausted   = tool.CallResourceExhausted
	CallProtocolError       = tool.CallProtocolError
	CallInternalError       = tool.CallInternalError
	CallConflict            = tool.CallConflict
	CallCannotCancelRunning = tool.CallCannotCancelRunning
	CallRemoteAgentError    = tool.CallRemoteAgentError
	CallReentrantCall       = tool.CallReentrantCall
	UsageError              = tool.UsageError
	RuntimeError            = tool.RuntimeError
)

var ErrResultDetached = tool.ErrResultDetached
var ErrOutputDrained = tool.ErrOutputDrained

// DefineTool forwards to [tool.DefineTool].
func DefineTool[T any](name string, spec Spec) *Definition[T] { return tool.DefineTool[T](name, spec) }

// DefineFunction forwards to [tool.DefineFunction].
func DefineFunction[T any](name string, spec Spec) *Definition[T] {
	return tool.DefineFunction[T](name, spec)
}

// DefineToolClient forwards to [tool.DefineToolClient].
func DefineToolClient[T any](name string) *Definition[T] { return tool.DefineToolClient[T](name) }

// DefineFunctionClient forwards to [tool.DefineFunctionClient].
func DefineFunctionClient[T any](name string) *Definition[T] {
	return tool.DefineFunctionClient[T](name)
}

// DefineToolError forwards to [tool.DefineToolError].
func DefineToolError[P any, T any](t *Definition[T], name string, spec ErrorSpec) *ErrorCase[P, T] {
	return tool.DefineToolError[P](t, name, spec)
}

// DefineFunctionError forwards to [tool.DefineFunctionError].
func DefineFunctionError[P any, T any](t *Definition[T], name string, spec ErrorSpec) *ErrorCase[P, T] {
	return tool.DefineFunctionError[P](t, name, spec)
}

// DefineUniversalToolMiddleware forwards to [tool.DefineUniversalToolMiddleware].
func DefineUniversalToolMiddleware[P any](name string, spec MiddlewareSpec) *UniversalMiddleware[P] {
	return tool.DefineUniversalToolMiddleware[P](name, spec)
}

// DefineUniversalFunctionMiddleware forwards to [tool.DefineUniversalFunctionMiddleware].
func DefineUniversalFunctionMiddleware[P any](name string, spec MiddlewareSpec) *UniversalMiddleware[P] {
	return tool.DefineUniversalFunctionMiddleware[P](name, spec)
}

// InvalidInput forwards to [tool.InvalidInput].
func InvalidInput(format string, args ...any) error { return tool.InvalidInput(format, args...) }

// ConstraintViolation forwards to [tool.ConstraintViolation].
func ConstraintViolation(format string, args ...any) error {
	return tool.ConstraintViolation(format, args...)
}

// OutputCancelled forwards to [tool.OutputCancelled].
func OutputCancelled() OutputFailure { return tool.OutputCancelled() }

// OutputAbandoned forwards to [tool.OutputAbandoned].
func OutputAbandoned() OutputFailure { return tool.OutputAbandoned() }

// OutputResourceExhausted forwards to [tool.OutputResourceExhausted].
func OutputResourceExhausted() OutputFailure { return tool.OutputResourceExhausted() }

// OutputFailed forwards to [tool.OutputFailed].
func OutputFailed(reason string) OutputFailure { return tool.OutputFailed(reason) }

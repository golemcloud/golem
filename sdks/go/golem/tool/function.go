package tool

const CallUnknownFunction = CallUnknownTool

// DefineFunction is the function spelling of [DefineTool].
func DefineFunction[T any](name string, spec Spec) *Definition[T] {
	return DefineTool[T](name, spec)
}

// DefineFunctionClient is the function spelling of [DefineToolClient].
func DefineFunctionClient[T any](name string) *Definition[T] {
	return DefineToolClient[T](name)
}

// DefineFunctionError is the function spelling of [DefineToolError].
func DefineFunctionError[P any, T any](t *Definition[T], name string, spec ErrorSpec) *ErrorCase[P, T] {
	return DefineToolError[P](t, name, spec)
}

// DefineUniversalFunctionMiddleware is the function spelling of [DefineUniversalToolMiddleware].
func DefineUniversalFunctionMiddleware[P any](name string, spec MiddlewareSpec) *UniversalMiddleware[P] {
	return DefineUniversalToolMiddleware[P](name, spec)
}

// Function returns the same invocation name as [Context.Tool].
func (c *Context) Function() string { return c.Tool() }

// FunctionName returns the same invocation name as [MiddlewareContext.ToolName].
func (c *MiddlewareContext[P]) FunctionName() string { return c.ToolName() }

// FunctionName returns the same invocation name as [UniversalMiddlewareContext.ToolName].
func (c *UniversalMiddlewareContext[P]) FunctionName() string { return c.ToolName() }

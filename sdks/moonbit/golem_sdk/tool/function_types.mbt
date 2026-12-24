///|
pub type CollectedFunctionInvocation[T, E] = CollectedToolInvocation[T, E]

///|
pub type RemoteFunctionError = RemoteToolError

///|
pub type FunctionClient = ToolClient

///|
pub type FunctionError[E] = ToolError[E]

///|
pub type FunctionInvocation[E] = ToolInvocation[E]

///|
pub type TypedFunctionInvocation[T, E] = TypedToolInvocation[T, E]

///|
pub using @toolCore {
  type NoFunctionError,
  type FunctionBuildError,
  type FunctionDef,
  type FunctionLiteral,
  type FunctionStreamError,
  type WireFunctionType,
  trait FunctionErrorSchema,
}

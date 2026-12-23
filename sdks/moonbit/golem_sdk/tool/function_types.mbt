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
  type NoToolError as NoFunctionError,
  type ToolBuildError as FunctionBuildError,
  type ToolDef as FunctionDef,
  type ToolLiteral as FunctionLiteral,
  type ToolStreamError as FunctionStreamError,
  type WireToolType as WireFunctionType,
  trait ToolErrorSchema as FunctionErrorSchema,
}

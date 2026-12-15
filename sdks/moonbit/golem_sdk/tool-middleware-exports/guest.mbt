///|
/// Enumerate every middleware definition exported by this component.
#alias(discover_function_middlewares)
pub fn discover_tool_middlewares() -> Result[
  Array[@common.ToolMiddleware],
  @types.ToolError,
] {
  Ok(@toolMiddleware.discover_tool_middlewares())
}

///|
/// Look up one middleware definition by canonical name.
#alias(get_function_middleware)
pub fn get_tool_middleware(
  name : String,
) -> Result[@common.ToolMiddleware, @types.ToolError] {
  @toolMiddleware.get_registered_tool_middleware(name)
}

///|
/// Invoke one middleware layer around its runtime-bound next inner layer.
#alias(invoke_function_middleware)
pub async fn invoke_tool_middleware(
  middleware_name : String,
  tool_name : String,
  tool_metadata : @common.Tool,
  parameters : @types.TypedSchemaValue,
  command_path : Array[String],
  input : @types.TypedSchemaValue,
  stdin : @async-core.Stream[
    Result[FixedArray[Byte], @streams.ByteStreamFailure],
  ]?,
  stdout : @streams.ToolOutputWriter?,
  stderr : @streams.ToolOutputWriter?,
  principal : @common0.Principal,
  wrapped : @underlying.UnderlyingTool,
  background_group : @async-core.TaskGroup[Unit],
) -> Result[@common.InvocationResult, @types.ToolError] {
  let underlying = @toolMiddleware.UnderlyingTool::from_wit(
    wrapped, background_group,
  )
  @toolMiddleware.invoke_registered_tool_middleware_wire(
    middleware_name, tool_name, tool_metadata, parameters, command_path, input, stdin,
    stdout, stderr, principal, underlying,
  )
}

///|
fn canonical_middleware_name(name : String) -> String {
  match name {
    "@function.InvocationContext"
    | "@actors.InvocationContext"
    | "@agents.InvocationContext"
    | "@caller.InvocationContext" => "@tool.InvocationContext"
    "@function.NoFunctionError"
    | "@function.NoToolError"
    | "@tool.NoFunctionError" => "@tool.NoToolError"
    "@functionMiddleware.MiddlewareStdin" => "@toolMiddleware.MiddlewareStdin"
    "@functionMiddleware.FunctionOutputStreams"
    | "@functionMiddleware.ToolOutputStreams"
    | "@toolMiddleware.FunctionOutputStreams" =>
      "@toolMiddleware.ToolOutputStreams"
    "@functionMiddleware.RawInvocationResult" =>
      "@toolMiddleware.RawInvocationResult"
    "@functionMiddleware.RawTypedSchemaValue" =>
      "@toolMiddleware.RawTypedSchemaValue"
    "@functionMiddleware.RawFunctionInvocation"
    | "@functionMiddleware.RawToolInvocation"
    | "@toolMiddleware.RawFunctionInvocation" =>
      "@toolMiddleware.RawToolInvocation"
    "@functionMiddleware.UnderlyingFunction"
    | "@functionMiddleware.UnderlyingTool"
    | "@toolMiddleware.UnderlyingFunction" => "@toolMiddleware.UnderlyingTool"
    "@functionMiddleware.FunctionInvokeError"
    | "@functionMiddleware.ToolInvokeError"
    | "@toolMiddleware.FunctionInvokeError" => "@toolMiddleware.ToolInvokeError"
    _ => name
  }
}

///|
fn canonical_middleware_type(ty : ParamType) -> ParamType {
  match ty {
    Simple(name) => Simple(canonical_middleware_name(name))
    Optional(inner) => Optional(canonical_middleware_type(inner))
    List(inner) => List(canonical_middleware_type(inner))
    ResultType(ok, err) =>
      ResultType(canonical_middleware_type(ok), canonical_middleware_type(err))
    Tuple(items) => Tuple(items.map(canonical_middleware_type))
    MultimodalType(inner) => MultimodalType(canonical_middleware_type(inner))
    Parameterized(name, args) =>
      Parameterized(
        canonical_middleware_name(name),
        args.map(canonical_middleware_type),
      )
  }
}

///|
test "middleware source gate enables registration and exports for both derive spellings" {
  let signatures : Array[@lib.FnSignature] = [
    {
      gen_name: "wasmExportInvokeToolMiddleware",
      user_name: "wasmExportInvokeToolMiddleware",
      params: ["Int"],
      return_type: "Int",
    },
  ]
  for monomorphic in ["function_middleware", "tool_middleware"] {
    for
      universal in [
        "universal_function_middleware", "universal_tool_middleware",
      ] {
      let monomorphic_source =
        $|#derive.function("echo")
        $|struct Echo {}
        $|pub fn Echo::echo(value : String) -> String { ... }
        $|#derive.\{monomorphic}("policy", presented="Echo")
        $|struct Policy {}
        $|pub async fn Policy::echo(underlying : EchoUnderlying, value : String) -> Result[String, @functionMiddleware.FunctionInvokeError[@function.NoFunctionError]] { ... }
      let universal_source =
        $|#derive.\{universal}("audit")
        $|pub async fn audit(invocation : @functionMiddleware.RawFunctionInvocation, underlying : @functionMiddleware.UnderlyingFunction) -> Result[@functionMiddleware.RawInvocationResult, @functionMiddleware.FunctionInvokeError[@functionMiddleware.RawTypedSchemaValue]] { ... }
      for
        sources in [
          [monomorphic_source],
          [universal_source],
          [monomorphic_source, universal_source],
        ] {
        let files = sources.map(source => ("middleware.mbt", source))
        let detected = @lib.has_middleware_annotations(files)
        assert_true(detected)
        let middlewares = if detected {
          @lib.parse_tool_middlewares(files)
        } else {
          []
        }
        assert_eq(middlewares.length(), sources.length())
        let tools = @lib.parse_tools(files)
        let registration = @formatter.impls_to_string(
          @lib.generate_tool_middleware_registration(middlewares, tools),
        )
        assert_true(
          registration.contains("@toolMiddleware.register_tool_middleware"),
        )
        assert_eq(
          registration.contains("Policy::echo"),
          sources.contains(monomorphic_source),
        )
        assert_eq(
          registration.contains("audit(invocation, underlying)"),
          sources.contains(universal_source),
        )
        let has_middlewares = !middlewares.is_empty()
        let (hooks, _) = @lib.generate_export_hooks(
          false,
          !tools.is_empty(),
          has_middlewares,
        )
        assert_true(
          @formatter.impls_to_string(hooks).contains(
            "@middlewareExports.invoke_tool_middleware",
          ),
        )
        let reexports = @formatter.impls_to_string(
          @lib.generate_component_reexports(
            signatures,
            false,
            !tools.is_empty(),
            has_middlewares,
          ),
        )
        assert_true(
          reexports.contains("@gen.wasmExportInvokeToolMiddleware(p0)"),
        )
        assert_false(reexports.contains("@minimalExports.invoke(p0)"))
      }
    }
  }
}

///|
test "middleware source gate ignores comments strings and unrelated derives" {
  let source =
    #|// #derive.function_middleware("comment")
    #|#derive.function("echo")
    #|struct Echo {}
    #|let annotation = "#derive.universal_function_middleware(\"string\")"
  assert_false(@lib.has_middleware_annotations([("echo.mbt", source)]))
}

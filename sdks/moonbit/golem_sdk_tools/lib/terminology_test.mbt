///|
test "actor annotations preserve mode snapshotting invocation context and one registration" {
  let source =
    #|#derive.actor("ephemeral", snapshotting="disabled")
    #|#derive.agent("ephemeral")
    #|struct Counter {}
    #|pub fn Counter::new(ctx : @function.InvocationContext) -> Counter { ... }
    #|pub fn Counter::read(self : Self, ctx : @actors.InvocationContext) -> Int { ... }
  let actors : Array[@lib.ActorInfo] = @lib.parse_actors([("actor.mbt", source)])
  assert_eq(actors.length(), 1)
  assert_true(actors[0].mode is @lib.ActorMode::Ephemeral)
  assert_true(
    @lib.is_invocation_context_type(actors[0].constructor_params[0].1),
  )
  assert_true(@lib.is_invocation_context_type(actors[0].methods[0].params[0].1))
  let old = @lib.parse_agents([
    ("actor.mbt", source.replace(old="#derive.actor", new="#derive.agent")),
  ])
  assert_eq(Repr(actors).to_string(), Repr(old).to_string())
  assert_eq(
    Repr(@lib.generate_actor_registration(actors)).to_string(),
    Repr(@lib.generate_agent_registration(old)).to_string(),
  )
}

///|
test "function aliases reach root command argument invocation context and output paths" {
  let source =
    #|#derive.function("search", function_alias="find", tool_alias="lookup")
    #|struct Search {}
    #|#derive.command(function_alias="execute")
    #|#derive.arg("query", scope="option", function_alias="text")
    #|pub fn Search::run(
    #|  query : String,
    #|  ctx : @function.InvocationContext,
    #|  output : @function.ProviderOutput,
    #|) -> String { ... }
  let functions : Array[@lib.FunctionInfo] = @lib.parse_functions([
    ("function.mbt", source),
  ]) catch {
    @lib.ToolParseError(message) => fail(message)
  }
  assert_eq(functions.length(), 1)
  assert_eq(functions[0].aliases, ["find", "lookup"])
  assert_eq(functions[0].commands[0].aliases, ["execute"])
  assert_eq(functions[0].commands[0].args[0].aliases, ["text"])
  let old_source = source
    .replace(old="#derive.function", new="#derive.tool")
    .replace(old="function_alias", new="tool_alias")
    .replace(old="@function.", new="@tool.")
  let old = @lib.parse_tools([("function.mbt", old_source)])
  assert_eq(Repr(functions).to_string(), Repr(old).to_string())
  assert_eq(
    Repr(@lib.generate_function_registration(functions)).to_string(),
    Repr(@lib.generate_tool_registration(old)).to_string(),
  )
}

///|
test "mixed function middleware types use the existing projection and universal paths" {
  let source =
    #|#derive.function("presented")
    #|struct Presented {}
    #|pub fn Presented::run(input : @asyncCore.Stream[Byte], ctx : @function.InvocationContext) -> Unit { ... }
    #|#derive.function_middleware("policy", presented="Presented", function_alias="safe", skip_on_cache_hit=true)
    #|struct Policy {}
    #|pub async fn Policy::run(underlying : PresentedUnderlying, input : @functionMiddleware.MiddlewareStdin, ctx : @tool.InvocationContext) -> Result[Unit, @functionMiddleware.FunctionInvokeError[@function.NoFunctionError]] { ... }
    #|#derive.universal_function_middleware("universal", function_alias="any", skip_on_cache_hit=true)
    #|pub async fn universal(invocation : @functionMiddleware.RawFunctionInvocation, underlying : @toolMiddleware.UnderlyingFunction) -> Result[@functionMiddleware.RawInvocationResult, @functionMiddleware.FunctionInvokeError[@functionMiddleware.RawTypedSchemaValue]] { ... }
  let middlewares : Array[@lib.FunctionMiddlewareInfo] = @lib.parse_function_middlewares([
      ("middleware.mbt", source),
    ],
  ) catch {
    @lib.ToolMiddlewareParseError(message) => fail(message)
  }
  assert_eq(middlewares.length(), 2)
  assert_true(
    middlewares.any(middleware => {
      middleware.name == "policy" &&
      middleware.aliases == ["safe"] &&
      middleware.skip_on_cache_hit
    }),
  )
  assert_true(
    middlewares.any(middleware => {
      middleware.name == "universal" &&
      middleware.aliases == ["any"] &&
      middleware.skip_on_cache_hit
    }),
  )
  let functions = @lib.parse_functions([("middleware.mbt", source)])
  ignore(@lib.generate_function_middleware_registration(middlewares, functions))
}

///|
test "synonymous function annotations cannot register twice" {
  let source =
    #|#derive.tool("search")
    #|#derive.function("search")
    #|struct Search {}
  try @lib.parse_functions([("duplicate.mbt", source)]) catch {
    @lib.ToolParseError(message) => assert_true(message.contains("Duplicate"))
  } noraise {
    _ => fail("expected duplicate annotation rejection")
  }
}

///|
test "generated actor identity aliases do not reallocate user methods" {
  let source =
    #|#derive.actor
    #|struct Counter {}
    #|pub fn Counter::new() -> Counter { ... }
    #|pub fn Counter::actor_id(self : Self) -> String { ... }
    #|pub fn Counter::actor_id_2(self : Self) -> String { ... }
  let actors = @lib.parse_actors([("actor.mbt", source)])
  let output = @formatter.impls_to_string(@lib.generate_client_code(actors))
  assert_true(output.contains("CounterClient::agent_id("))
  assert_true(output.contains("CounterClient::actor_id_3("))
  assert_true(output.contains("CounterClient::actor_id("))
  assert_true(output.contains("CounterClient::actor_id_2("))
  assert_true(output.contains("self.agent_id()"))
}

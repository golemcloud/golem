///|
test "accepted tool clients retain typed errors and reconstruct host handles" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|pub fn Runner::run(value : String) -> Result[String, RunError] { Ok(value) }
    #|#derive.golem_schema
    #|enum RunError {
    #|  #derive.error(kind="runtime-error")
    #|  Broken(String)
    #|}
  let code = @formatter.impls_to_string(
    @lib.generate_tool_client_code(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(code.contains("async fn RunnerClient::trigger_run"))
  assert_true(code.contains("async fn RunnerClient::schedule_run"))
  assert_true(code.contains("fn RunnerClient::get_run_invocation"))
  assert_true(
    code.contains("@rpc.Invocation[Result[String, @tool.ToolError[RunError]]]"),
  )
  let compact = code.replace_all(old="\n", new="").replace_all(old=" ", new="")
  assert_true(compact.contains("self.client.trigger_wire"))
  assert_true(
    compact.contains("self.client.schedule_wire(__golem_scheduled_at"),
  )
  assert_true(compact.contains("@tool.get_invocation(id"))
  assert_true(compact.contains("Some(Ok(Broken(__golem_payload)))"))
  assert_false(code.contains("async_invoke_and_await"))
}

///|
test "tool scheduling keeps an authored scheduled_at argument distinct from its deadline" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|pub fn Runner::run(scheduled_at : String) -> String { scheduled_at }
  let code = @formatter.impls_to_string(
    @lib.generate_tool_client_code(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(code.contains("__golem_scheduled_at : @systemClock.Instant"))
  assert_true(code.contains("scheduled_at : String"))
  let compact = code.replace_all(old="\n", new="").replace_all(old=" ", new="")
  assert_true(compact.contains("schedule_wire(__golem_scheduled_at,"))
  assert_true(compact.contains("__golem_values.push(scheduled_at)"))
}

///|
test "tool scheduling omits stdin while required outputs retain accepted methods" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|pub fn Runner::required(input : @asyncCore.Stream[Byte]) -> Unit { () }
    #|pub fn Runner::optional(input : @asyncCore.Stream[Byte]?) -> Unit { () }
    #|pub fn Runner::output(input : @schema.AgentStream[String], output : @tool.ProviderOutput) -> Unit { () }
    #|#derive.arg("diagnostics", channel="stderr")
    #|pub fn Runner::error_output(diagnostics : @tool.ProviderOutput) -> String { "done" }
    #|#derive.arg("diagnostics", channel="stderr")
    #|pub fn Runner::both(output : @tool.ProviderOutput, diagnostics : @tool.ProviderOutput) -> String { "done" }
    #|pub fn Runner::input_output(input : @asyncCore.Stream[Byte], output : @tool.ProviderOutput) -> String { "done" }
  let code = @formatter.impls_to_string(
    @lib.generate_tool_client_code(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(code.contains("::trigger_required"))
  assert_false(code.contains("::schedule_required"))
  assert_true(code.contains("::schedule_optional"))
  for name in ["output", "error_output", "both"] {
    assert_true(code.contains("::trigger_" + name))
    assert_true(code.contains("::schedule_" + name))
    assert_true(code.contains("::get_" + name + "_invocation"))
  }
  assert_true(code.contains("::trigger_input_output"))
  assert_false(code.contains("::schedule_input_output"))
  let compact = code.replace_all(old="\n", new="").replace_all(old=" ", new="")
  assert_true(
    compact.contains(
      "::trigger_input_output(self:RunnerClient,input:@asyncCore.Stream[Byte],)",
    ),
    msg=compact,
  )
  assert_true(compact.contains("Some(input),"))
  assert_true(code.contains("@tool.decode_wire_result_value"))
  assert_true(code.contains("pub async fn RunnerClient::output"))
  assert_true(code.contains("@schema.into_wire_record_async"))
  assert_false(code.contains("@schema.into_wire_record("))
}

///|
test "accepted tool method names cannot shadow authored commands" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|pub fn Runner::run() -> Unit { () }
    #|pub fn Runner::trigger_run() -> Unit { () }
  try
    @lib.generate_tool_client_code(@lib.parse_tools([("runner.mbt", source)]))
  catch {
    @lib.ToolEmitError(message) => assert_true(message.contains("trigger_run"))
    error => fail("unexpected code generation error: \{repr(error)}")
  } noraise {
    _ => fail("expected generated method collision")
  }
}

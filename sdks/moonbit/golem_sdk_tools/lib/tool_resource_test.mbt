///|
test "resource metadata is optional and selects existing distinct outputs" {
  let source =
    #|#derive.tool
    #|struct Reports {}
    #|enum ReportError {
    #|  #derive.error(kind="runtime-error")
    #|  ReportMissing
    #|  #derive.error(kind="runtime-error")
    #|  Other
    #|}
    #|pub fn Reports::ordinary() -> String { "" }
    #|#derive.resource(payload="stdout", not_found="report-missing")
    #|pub fn Reports::download(stdout : @tool.ProviderOutput) -> Result[String, ReportError] { ... }
    #|#derive.resource(payload="result", not_found="other")
    #|pub fn Reports::structured(stdout : @tool.ProviderOutput) -> Result[String, ReportError] { ... }
    #|#derive.resource(payload="result")
    #|pub fn Reports::status() -> String { "" }
    #|#derive.arg("diagnostics", channel="stderr")
    #|#derive.resource(payload="stderr")
    #|pub fn Reports::diagnostic(diagnostics : @tool.ProviderOutput) -> String { "" }
  let tools = @lib.parse_tools([("reports.mbt", source)])
  let commands = tools[0].commands
  assert_eq(commands[0].resource_read, None)
  assert_eq(
    commands[1].resource_read,
    Some({ payload: "stdout", not_found: Some("report-missing"), }),
  )
  assert_eq(
    commands[2].resource_read,
    Some({ payload: "result", not_found: Some("other"), }),
  )
  assert_eq(
    commands[3].resource_read,
    Some({ payload: "result", not_found: None, }),
  )
  assert_eq(commands[1].read_only, None)
  assert_eq(commands[1].errors.length(), 2)
  assert_eq(
    commands[4].resource_read,
    Some({ payload: "stderr", not_found: None, }),
  )
  let emitted = @formatter.impls_to_string(
    @lib.generate_tool_registration(tools),
  )
  assert_true(emitted.contains("resource_read: None"))
  assert_true(emitted.contains("@tool.ResourcePayload::Stream(\"stdout\")"))
  assert_true(emitted.contains("@tool.ResourcePayload::Stream(\"stderr\")"))
  assert_true(emitted.contains("@tool.ResourcePayload::Result"))
  assert_true(emitted.contains("not_found: Some(\"report-missing\")"))
  let without_resource = source
    .split("#derive.resource(payload=\"stdout\", not_found=\"report-missing\")")
    .join("")
    .split("#derive.resource(payload=\"result\", not_found=\"other\")")
    .join("")
    .split("#derive.resource(payload=\"result\")")
    .join("")
    .split("#derive.resource(payload=\"stderr\")")
    .join("")
  let ordinary = @lib.parse_tools([("reports.mbt", without_resource)])
  assert_eq(
    @formatter.impls_to_string(@lib.generate_tool_client_code(tools)),
    @formatter.impls_to_string(@lib.generate_tool_client_code(ordinary)),
  )
}

///|
test "resource rejects missing outputs errors and malformed or misplaced declarations" {
  for
    declaration in [
      "#derive.resource(payload=\"stdout\")\npub fn Reports::read() -> String { \"\" }",
      "#derive.resource(payload=\"result\")\npub fn Reports::read() -> Unit { () }",
      "#derive.resource(payload=\"stderr\")\npub fn Reports::read() -> String { \"\" }",
      "#derive.resource(payload=\"result\", not_found=\"missing\")\npub fn Reports::read() -> String { \"\" }",
      "#derive.resource(not_found=\"missing\")\npub fn Reports::read() -> String { \"\" }",
      "#derive.resource(payload=\"result\", unknown=\"x\")\npub fn Reports::read() -> String { \"\" }",
      "#derive.resource(payload=\"result\", payload=\"result\")\npub fn Reports::read() -> String { \"\" }",
      "#derive.resource(payload=\"result\")\n#derive.resource(payload=\"result\")\npub fn Reports::read() -> String { \"\" }",
      "#derive.resource(payload=\"result\")\nfn Reports::read() -> String { \"\" }",
      "#derive.resource(payload=\"result\")\nstruct Other {}", "#derive.arg(\"out\", channel=\"stderr\")\n#derive.resource(payload=\"stdout\")\npub fn Reports::read(out : @tool.ProviderOutput) -> String { \"\" }",
    ] {
    let source = "#derive.tool\nstruct Reports {}\n" + declaration
    try @lib.parse_tools([("invalid.mbt", source)]) catch {
      @lib.ToolParseError(_) => ()
    } noraise {
      _ => fail("expected rejection: " + declaration)
    }
  }
}

///|
test "resource metadata cannot annotate a subtree mount without a body" {
  let source =
    #|#derive.tool
    #|struct Parent {}
    #|#derive.command(subtree="Child")
    #|#derive.resource(payload="stdout")
    #|pub fn Parent::child(stdout : @tool.ProviderOutput) -> Unit { () }
    #|#derive.tool
    #|struct Child {}
    #|pub fn Child::run() -> Unit { () }
  try @lib.parse_tools([("subtree.mbt", source)]) catch {
    @lib.ToolParseError(message) =>
      assert_true(message.contains("without a body"))
  } noraise {
    _ => fail("expected subtree rejection")
  }
}

///|
test "tool prompt hints preserve present empty absent and escaped text" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.prompt_hint("Use \"narrow\" scope.\nKeep spaces. ")
    #|pub fn Runner::runner() -> Unit { () }
    #|#derive.prompt_hint("")
    #|pub fn Runner::empty() -> Unit { () }
    #|pub fn Runner::absent() -> Unit { () }
  let tools = @lib.parse_tools([("hints.mbt", source)])
  assert_eq(
    tools[0].commands[0].prompt_hint,
    Some("Use \\\"narrow\\\" scope.\\nKeep spaces. "),
  )
  assert_eq(tools[0].commands[1].prompt_hint, Some(""))
  assert_eq(tools[0].commands[2].prompt_hint, None)
  let emitted = @formatter.impls_to_string(
    @lib.generate_tool_registration(tools),
  )
  assert_true(emitted.contains("prompt_hint: Some(\"\")"))
  assert_true(emitted.contains("prompt_hint: None"))
  assert_true(emitted.contains("Keep spaces. "))
}

///|
test "tool subtree declarations reject prompt hints including empty hints" {
  for hint in ["hint", ""] {
    let source =
      $|#derive.tool
      $|struct Parent {}
      $|#derive.command(subtree="Child")
      $|#derive.prompt_hint("\{hint}")
      $|pub fn Parent::child() -> Unit { () }
      $|#derive.tool
      $|struct Child {}
      $|pub fn Child::run() -> Unit { () }
    let tools = @lib.parse_tools([("subtree.mbt", source)])
    try @lib.generate_tool_registration(tools) catch {
      error => assert_true(repr(error).contains("prompt_hint"))
    } noraise {
      _ => fail("expected bodyless subtree prompt hint rejection")
    }
  }
}

///|
test "bodyless tool groups reject hints on the tool struct" {
  let source =
    #|#derive.tool
    #|#derive.prompt_hint("group hint")
    #|struct Runner {}
    #|pub fn Runner::run() -> Unit { () }
  try @lib.parse_tools([("group.mbt", source)]) catch {
    error => assert_true(repr(error).contains("prompt_hint"))
  } noraise {
    _ => fail("expected tool struct hint rejection")
  }
}

///|
test "env annotations reject explicit and inferred positional and tail arguments" {
  for
    declaration in [
      "#derive.arg(\"value\", env=\"VALUE\")\npub fn Runner::run(value : String) -> Unit { () }",
      "#derive.arg(\"value\", scope=\"positional\", env=\"VALUE\")\npub fn Runner::run(value : String) -> Unit { () }",
      "#derive.arg(\"value\", env=\"VALUE\")\npub fn Runner::run(value : Array[String]) -> Unit { () }",
      "#derive.arg(\"value\", scope=\"tail\", env=\"VALUE\")\npub fn Runner::run(value : Array[String]) -> Unit { () }",
    ] {
    let source = "#derive.tool\nstruct Runner {}\n" + declaration
    let tools = @lib.parse_tools([("invalid_env.mbt", source)])
    try @lib.generate_tool_registration(tools) catch {
      error => assert_true(repr(error).contains("env"))
    } noraise {
      _ => fail("expected positional env rejection")
    }
  }
}

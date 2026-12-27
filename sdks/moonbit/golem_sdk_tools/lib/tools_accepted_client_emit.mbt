///|
fn validate_tool_client_method_names(
  tool : ToolInfo,
) -> Unit raise ToolEmitError {
  let names : Map[String, String] = {
    "new": "client",
    "new_for": "client",
    "drop": "client",
  }
  for command in tool.commands {
    let generated = [command.source_name]
    if command.subtree is None {
      generated.push("trigger_" + command.source_name)
      generated.push("get_" + command.source_name + "_invocation")
      if input_stream_source(command) is None ||
        has_optional_input_stream(command) {
        generated.push("schedule_" + command.source_name)
      }
    }
    for name in generated {
      if names.get(name) is Some(previous) {
        emit_fail(
          "Generated tool client method '" +
          name +
          "' collides between '" +
          previous +
          "' and '" +
          command.source_name +
          "'",
        )
      }
      names[name] = command.source_name
    }
  }
}

///|
fn emit_accepted_tool_client_methods(
  buf : StringBuilder,
  receiver : String,
  command : ToolCommandInfo,
  args : Array[ProjectedToolArg],
  path : Array[String],
  fields : Array[ProjectedToolArg],
  captured : Array[ProjectedToolArg],
  has_prefix : Bool,
) -> Unit {
  let error = command.error_type.map(emit_type).unwrap_or("@tool.NoToolError")
  let success = command.success_type.map(emit_type).unwrap_or("Unit")
  let handle = "@rpc.Invocation[Result[" +
    success +
    ", @tool.ToolError[" +
    error +
    "]]]"
  let decode_error = emit_wire_client_error_decoder(command)
  let mut deadline = "__golem_scheduled_at"
  while args.any(arg => arg.source == deadline) {
    deadline += "_"
  }
  let decode = if is_unit(command.success_type) {
    "@tool.decode_wire_result_empty"
  } else {
    "@tool.decode_wire_result_value"
  }
  let expected = "__golem_" + receiver + "_" + command.source_name + "_result"
  let declared = match command.success_type {
    Some(success_type) if !is_unit(command.success_type) =>
      "Some(@schema.wire_schema((@schema.type_tag() : @schema.TypeTag[" +
      emit_type(success_type) +
      "])))"
    _ => "None"
  }
  buf.write_string(
    "///|\nlet " +
    expected +
    " : @rpc.ToolResultDecoder = @rpc.ToolResultDecoder::new(() => " +
    declared +
    ")\n\n",
  )
  buf.write_string(
    "///|\npub fn " +
    receiver +
    "::get_" +
    command.source_name +
    "_invocation(_self : " +
    receiver +
    ", id : @rpc.InvocationId) -> " +
    handle +
    " { @tool.get_invocation(id, " +
    decode_error +
    ", " +
    decode +
    ", expected=Some(" +
    expected +
    ")) }\n\n",
  )
  for scheduled in [false, true] {
    if scheduled &&
      input_stream_source(command) is Some(_) &&
      !has_optional_input_stream(command) {
      continue
    }
    let parameters = args.filter(arg => {
      !(scheduled && arg.placement is Hidden(InputStream))
    })
    let signature = parameters
      .map(arg => {
        arg.source +
        " : " +
        emit_type(
          arg.type_.unwrap_or(
            Parameterized("@asyncCore.Stream", [Simple("Byte")]),
          ),
        )
      })
      .join(", ")
    let prefix = if scheduled { "schedule_" } else { "trigger_" }
    buf.write_string(
      "///|\npub async fn " +
      receiver +
      "::" +
      prefix +
      command.source_name +
      "(self : " +
      receiver +
      (if scheduled { ", " + deadline + " : @systemClock.Instant" } else { "" }) +
      (if signature.is_empty() { "" } else { ", " + signature }) +
      ") -> Result[" +
      handle +
      ", @tool.ToolError[" +
      error +
      "]] {\n",
    )
    emit_client_wire_input(
      buf,
      fields,
      captured,
      has_prefix,
      true,
      if scheduled {
        None
      } else {
        input_stream_source(command)
      },
      has_optional_input_stream(command),
    )
    let stdin = if scheduled {
      ""
    } else {
      ", " +
      input_stream_source(command)
      .map(source => {
        if has_optional_input_stream(command) {
          source
        } else {
          "Some(" + source + ")"
        }
      })
      .unwrap_or("None")
    }
    buf.write_string(
      "  self.client." +
      (if scheduled {
        "schedule_wire(" + deadline + ", "
      } else {
        "trigger_wire("
      }) +
      emit_strings(path) +
      ", __golem_input" +
      stdin +
      ", " +
      decode_error +
      ", " +
      decode +
      ", expected=Some(" +
      expected +
      "))\n}\n\n",
    )
  }
}

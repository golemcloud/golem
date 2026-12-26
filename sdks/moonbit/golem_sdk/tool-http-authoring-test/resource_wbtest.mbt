///|
test "generated resource metadata preserves existing outputs errors and default annotations" {
  let tools = [
    __golem_tool_def_Resources().to_tool(),
    __golem_tool_wire_Resources(),
  ]
  for tool in tools {
    let bodies = tool.commands.nodes[1:].map(node => node.body.unwrap())
    assert_eq(bodies[0].resource_read, None)
    assert_true(
      bodies[1].resource_read
      is Some(
        {
          payload: @tool.ResourcePayload::Stream("stdout"),
          not_found: Some("report-missing"),
        },
      ),
    )
    assert_true(
      bodies[2].resource_read
      is Some(
        {
          payload: @tool.ResourcePayload::Result,
          not_found: Some("unavailable"),
        },
      ),
    )
    assert_true(
      bodies[3].resource_read
      is Some({ payload: @tool.ResourcePayload::Result, not_found: None, }),
    )
    assert_true(bodies[1].stdout is Some(_))
    assert_true(bodies[1].result is Some(_))
    assert_eq(bodies[1].errors.map(e => e.name), [
      "report-missing", "unavailable",
    ])
    assert_false(bodies[1].annotations.unwrap().read_only)
    let rebuilt = @tool.ToolDef::from_wire(tool).to_tool()
    assert_eq(
      rebuilt.commands.nodes.map(node => {
        node.body.map(body => body.resource_read)
      }),
      tool.commands.nodes.map(node => node.body.map(body => body.resource_read)),
    )
  }
}

///|
test "dynamic resource authoring rejects invalid references without creating channels" {
  let base = __golem_tool_def_Resources()
  let node = base.commands[2]
  let body = node.body.unwrap()
  let stderr_selection = Some(@tool.ResourceReadSpec::{
    payload: @tool.ResourcePayload::Stream("stderr"),
    not_found: None,
  })
  let stderr_tool : @tool.ToolDef = {
    ..base,
    commands: [
      {
        ..node,
        body: Some({
          ..body,
          stderr: body.stdout,
          resource_read: stderr_selection,
        }),
      },
    ],
  }
  assert_eq(
    stderr_tool.to_tool().commands.nodes[0].body.unwrap().resource_read,
    stderr_selection,
  )
  for
    (payload, not_found, result, stdout) in [
      (@tool.ResourcePayload::Stream("stdout"), None, body.result, None),
      (@tool.ResourcePayload::Result, None, None, body.stdout),
      (@tool.ResourcePayload::Stream("stderr"), None, body.result, body.stdout),
      (@tool.ResourcePayload::Result, Some("unknown"), body.result, body.stdout),
    ] {
    let resource_read = Some(@tool.ResourceReadSpec::{ payload, not_found, })
    let changed : @tool.ToolDef = {
      ..base,
      commands: [
        { ..node, body: Some({ ..body, resource_read, result, stdout, }), },
      ],
    }
    try changed.to_tool() catch {
      @tool.ToolBuildError::InvalidCommandTree(_) => ()
      error => fail("unexpected error: " + repr(error))
    } noraise {
      _ => fail("expected invalid resource reference")
    }
  }
  let ambiguous : @tool.ToolDef = {
    ..base,
    commands: [
      {
        ..node,
        body: Some({
          ..body,
          resource_read: Some({
            payload: @tool.ResourcePayload::Result,
            not_found: Some("report-missing"),
          }),
          errors: [body.errors[0], body.errors[0]],
        }),
      },
    ],
  }
  try ambiguous.to_tool() catch {
    @tool.ToolBuildError::InvalidCommandTree(_) => ()
    error => fail("unexpected error: " + repr(error))
  } noraise {
    _ => fail("expected ambiguous resource error reference")
  }
}

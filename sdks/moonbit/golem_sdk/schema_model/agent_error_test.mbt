///|
test "agent error schemas reject nested capabilities" {
  for
    body in [
      SchemaTypeBody::Secret({ inner: schema_type(String), category: None, }),
      SchemaTypeBody::QuotaToken({ resource_name: None, }),
      SchemaTypeBody::PermissionCard({ polymorphic: false, }),
      SchemaTypeBody::Future(None),
      SchemaTypeBody::Stream(None),
    ] {
    let graph = schema_graph_to_wit({
      root: schema_type(Option(schema_type(body))),
      defs: [],
    })
    assert_false(agent_error_schema_is_capability_free(graph))
    let unused = schema_graph_to_wit({
      root: schema_type(String),
      defs: [{ id: "unused", name: None, body: schema_type(body), }],
    })
    assert_false(agent_error_schema_is_capability_free(unused))
  }
  let payload : @types.TypedSchemaValue = {
    graph: schema_graph_to_wit({ root: schema_type(String), defs: [], }),
    value: { root: 0, value_nodes: [@types.StringValue("safe")], },
  }
  assert_true(agent_error_payload_is_capability_free(payload))
  for
    node in [
      @types.SecretValue(@types.Secret(910)),
      @types.QuotaTokenHandle(@types.QuotaToken(911)),
      @types.PermissionCardHandle(@types.PermissionCard(912)),
      @types.StreamValue(@types.SchemaValueStream(913)),
    ] {
    assert_false(
      agent_error_payload_is_capability_free({
        ..payload,
        value: { root: 0, value_nodes: [node], },
      }),
    )
  }
}

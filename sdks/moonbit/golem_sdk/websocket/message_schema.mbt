// The schema of a WebSocket message, `variant { text(string), binary(binary) }`
// marked with a role. It matches `golem_schema::schema::websocket_message` on
// the host. On a `webSocket` route, each item of a stream of `Message` is one
// text or binary message of the connection when this is the only item stream in
// its direction. With several, each message is the JSON envelope
// `{"stream": name, "item": value}`.

///|
let message_role : @types.Role = @types.Other("web-socket-message")

///|
fn message_metadata() -> @types.MetadataEnvelope {
  { ..@model.empty_metadata(), role: Some(message_role), }
}

///|
fn message_shape_error(value : @model.SchemaValue) -> @schema.FromSchemaError {
  let what = "WebSocket message"
  @schema.FromSchemaError::shape_mismatch(what, @schema.value_kind(value), what)
}

///|
pub impl @schema.IntoSchema for Message with fn type_id() {
  "golem.websocket.Message"
}

///|
pub impl @schema.IntoSchema for Message with fn register_in(_builder) {
  @model.schema_type(
    Variant([
      @model.variant_case("text", payload=@model.schema_type(String)),
      @model.variant_case(
        "binary",
        payload=@model.schema_type(
          Binary({ mime_types: None, min_bytes: None, max_bytes: None, }),
        ),
      ),
    ]),
    metadata=message_metadata(),
  )
}

///|
pub impl @schema.IntoSchema for Message with fn to_value(self) {
  match self {
    Text(text) =>
      @model.SchemaValue::Variant(0, Some(@model.SchemaValue::String(text)))
    Binary(bytes) =>
      @model.SchemaValue::Variant(
        1,
        Some(@model.SchemaValue::Binary(bytes.to_fixedarray(), None)),
      )
  }
}

///|
pub impl @schema.FromSchema for Message with fn from_value(value) {
  match value {
    Variant(0, Some(String(text))) => Text(text)
    Variant(1, Some(Binary(bytes, _))) => Binary(Bytes::from_array(bytes))
    _ => raise message_shape_error(value)
  }
}

///|
pub impl @schema.WireSchema for Message with fn append_wire_type(encoder) {
  let text = encoder.push(@types.StringType)
  let binary = encoder.push(
    @types.BinaryType({ mime_types: None, min_bytes: None, max_bytes: None, }),
  )
  encoder.push_with_metadata(
    @types.VariantType([
      { name: "text", payload: Some(text), metadata: @model.empty_metadata(), },
      {
        name: "binary",
        payload: Some(binary),
        metadata: @model.empty_metadata(),
      },
    ]),
    message_metadata(),
  )
}

///|
pub impl @schema.IntoWire for Message with fn append_wire(self, encoder) {
  let (index, payload) = match self {
    Text(text) => {
      guard @model.is_unicode_text(text) else {
        raise @schema.WireError::Invalid(
          "WebSocket text message contains an unpaired surrogate",
        )
      }
      (0U, @types.StringValue(text))
    }
    Binary(bytes) =>
      (
        1U,
        @types.BinaryValue({ bytes: bytes.to_fixedarray(), mime_type: None, }),
      )
  }
  let payload = encoder.push(payload)
  encoder.push(@types.VariantValue({ case: index, payload: Some(payload), }))
}

///|
pub impl @schema.FromWire for Message with fn read_wire(reader, index) {
  let mismatch = @schema.WireError::Invalid("expected a WebSocket message")
  guard @schema.wire_node(reader, index)
    is @types.VariantValue({ case, payload: Some(payload), }) else {
    raise mismatch
  }
  match (case, @schema.wire_node(reader, payload)) {
    (0, @types.StringValue(text)) => Text(text)
    (1, @types.BinaryValue({ bytes, .. })) => Binary(Bytes::from_array(bytes))
    _ => raise mismatch
  }
}

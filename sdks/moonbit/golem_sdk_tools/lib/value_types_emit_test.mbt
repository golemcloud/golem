///|
fn value_case(name : String) -> ValueCase {
  { source_name: name, name, }
}

///|
test "generate impls for simple struct" {
  let types : Array[ValueTypeInfo] = [
    {
      name: "TodoItem",
      inline: false,
      kind: Record([("title", Simple("String")), ("completed", Simple("Bool"))]),
    },
  ]
  let impls = generate_value_type_impls(types)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\npub impl @schema.IntoSchema for TodoItem with fn type_id() {\n  \"TodoItem\"\n}\n\n///|\n///\npub impl @schema.IntoSchema for TodoItem with fn register_in(b) {\n  b.register(\n    \"TodoItem\",\n    () => {\n      @model.schema_type(\n        Record(\n          [\n            @model.field(\n              \"title\",\n              @schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n              ),\n            ),\n            @model.field(\n              \"completed\",\n              @schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[Bool]),\n              ),\n            ),\n          ],\n        ),\n      )\n    },\n    Some(\"TodoItem\"),\n  )\n}\n\n///|\n///\npub impl @schema.IntoSchema for TodoItem with fn to_value(self) {\n  Record([@schema.to_value_as(self.title), @schema.to_value_as(self.completed)])\n}\n\n///|\n///\npub impl @schema.FromSchema for TodoItem with fn from_value(v) {\n  let fields = @schema.expect_record(v, \"TodoItem\")\n  let title :String = \n    @schema.from_value_as(@schema.record_field(fields, 0, \"TodoItem\"))\n  let completed :Bool = \n    @schema.from_value_as(@schema.record_field(fields, 1, \"TodoItem\"))\n  { title, completed }\n}\n\n///|\n///\npub impl @schema.IntoWire for TodoItem with fn append_wire(self, encoder) {\n  let fields = [\n    @schema.IntoWire::append_wire(self.title, encoder),\n    @schema.IntoWire::append_wire(self.completed, encoder),\n  ]\n  encoder.push(@types.SchemaValueNode::RecordValue(fields))\n}\n\n///|\n///\npub impl @schema.IntoWire for TodoItem with fn release_wire(self, releaser) {\n  @schema.IntoWire::release_wire(self.title, releaser)\n  @schema.IntoWire::release_wire(self.completed, releaser)\n}\n\n///|\n///\npub impl @schema.FromWire for TodoItem with fn read_wire(tree, index) {\n  let fields = @schema.wire_record(tree, index, 2, \"TodoItem\")\n  let title :String = @schema.FromWire::read_wire(tree, fields[0])\n  let completed :Bool = @schema.FromWire::read_wire(tree, fields[1])\n  { title, completed }\n}\n\n///|\n///\npub impl @schema.WireSchema for TodoItem with fn append_wire_type(encoder) {\n  encoder.named(\n    \"TodoItem\",\n    () => {\n      encoder.push(\n        @types.SchemaTypeBody::RecordType(\n          [\n            {\n              name: \"title\",\n              body: @schema.append_wire_type_with(\n                encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"completed\",\n              body: @schema.append_wire_type_with(\n                encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[Bool]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n          ],\n        ),\n      )\n    },\n    name=Some(\"TodoItem\"),\n  )\n}\n\n"
    ),
  )
}

///|
test "generate impls for simple enum" {
  let types : Array[ValueTypeInfo] = [
    {
      name: "Priority",
      inline: false,
      kind: SimpleEnum([
        value_case("Low"),
        value_case("Medium"),
        value_case("High"),
      ]),
    },
  ]
  let impls = generate_value_type_impls(types)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\npub impl @schema.IntoSchema for Priority with fn type_id() {\n  \"Priority\"\n}\n\n///|\n///\npub impl @schema.IntoSchema for Priority with fn register_in(b) {\n  b.register(\n    \"Priority\",\n    () => @model.schema_type(Enum([\"Low\", \"Medium\", \"High\"])),\n    Some(\"Priority\"),\n  )\n}\n\n///|\n///\npub impl @schema.IntoSchema for Priority with fn to_value(self) {\n  match self {\n    Low => Enum(0)\n    Medium => Enum(1)\n    High => Enum(2)\n  }\n}\n\n///|\n///\npub impl @schema.FromSchema for Priority with fn from_value(v) {\n  let case = @schema.expect_enum(v, \"Priority\")\n  @schema.check_case_index(case, 3, \"Priority\")\n  match case {\n    0 => Low\n    1 => Medium\n    2 => High\n    _ => {\n      let err = \n        @schema.FromSchemaError::custom(\"unreachable enum case for Priority\")\n      raise  err\n    }\n  }\n}\n\n///|\n///\npub impl @schema.IntoWire for Priority with fn append_wire(self, encoder) {\n  let case :UInt = match self {\n    Low => 0U\n    Medium => 1U\n    High => 2U\n  }\n  encoder.push(@types.SchemaValueNode::EnumValue(case))\n}\n\n///|\n///\npub impl @schema.FromWire for Priority with fn read_wire(tree, index) {\n  let case = match @schema.wire_node(tree, index) {\n    @types.SchemaValueNode::EnumValue(case) => case\n    _ => {\n      let error = @schema.WireError::Invalid(\"Priority: expected enum value\")\n      raise  error\n    }\n  }\n  match case {\n    0 => Low\n    1 => Medium\n    2 => High\n    _ => {\n      let error = @schema.WireError::Invalid(\"Priority: enum case out of range\")\n      raise  error\n    }\n  }\n}\n\n///|\n///\npub impl @schema.WireSchema for Priority with fn append_wire_type(encoder) {\n  encoder.named(\n    \"Priority\",\n    () => {\n      encoder.push(@types.SchemaTypeBody::EnumType([\"Low\", \"Medium\", \"High\"]))\n    },\n    name=Some(\"Priority\"),\n  )\n}\n\n"
    ),
  )
}

///|
test "inline simple enum emits direct authored enum schemas" {
  let types : Array[ValueTypeInfo] = [
    {
      name: "Profile",
      inline: true,
      kind: SimpleEnum([
        { source_name: "Debug", name: "debug", },
        { source_name: "Release", name: "release", },
      ]),
    },
  ]
  let output = @formatter.impls_to_string(generate_value_type_impls(types))
  assert_true(
    output.contains("@model.schema_type(Enum([\"debug\", \"release\"]))"),
  )
  assert_true(
    output.contains(
      "encoder.push(@types.SchemaTypeBody::EnumType([\"debug\", \"release\"]))",
    ),
  )
  assert_false(output.contains("b.register("))
  assert_false(output.contains("encoder.named("))
  assert_true(output.contains("Debug => Enum(0)"))
  assert_true(output.contains("Release => Enum(1)"))
}

///|
test "generate impls for variant enum" {
  let types : Array[ValueTypeInfo] = [
    {
      name: "Shape",
      inline: false,
      kind: VariantEnum([
        (value_case("Circle"), Single(Simple("Double"))),
        (
          value_case("Rectangle"),
          Multi(
            [("field0", Simple("Double")), ("field1", Simple("Double"))],
            false,
          ),
        ),
        (value_case("Point"), VariantPayload::None),
      ]),
    },
  ]
  let impls = generate_value_type_impls(types)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\npub impl @schema.IntoSchema for Shape with fn type_id() {\n  \"Shape\"\n}\n\n///|\n///\npub impl @schema.IntoSchema for Shape with fn register_in(b) {\n  b.register(\n    \"Shape\",\n    () => {\n      @model.schema_type(\n        Variant(\n          [\n            @model.variant_case(\n              \"Circle\",\n              payload=@schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[Double]),\n              ),\n            ),\n            @model.variant_case(\n              \"Rectangle\",\n              payload=@schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[(Double, Double)]),\n              ),\n            ),\n            @model.variant_case(\"Point\"),\n          ],\n        ),\n      )\n    },\n    Some(\"Shape\"),\n  )\n}\n\n///|\n///\npub impl @schema.IntoSchema for Shape with fn to_value(self) {\n  match self {\n    Circle(field0) => Variant(0, Some(@schema.to_value_as(field0)))\n    Rectangle(field0, field1) => \n      Variant(1, Some(@schema.to_value_as((field0, field1))))\n    Point => Variant(2, None)\n  }\n}\n\n///|\n///\npub impl @schema.FromSchema for Shape with fn from_value(v) {\n  let (case, payload) = @schema.expect_variant(v, \"Shape\")\n  @schema.check_case_index(case, 3, \"Shape\")\n  match case {\n    0 => {\n      let p :Double = @schema.from_value_as(\n        @schema.expect_variant_payload(payload, \"Shape.Circle\"),\n      )\n      Circle(p)\n    }\n    1 => {\n      let (field0, field1) :(Double, Double) = @schema.from_value_as(\n        @schema.expect_variant_payload(payload, \"Shape.Rectangle\"),\n      )\n      Rectangle(field0, field1)\n    }\n    2 => {\n      @schema.expect_no_variant_payload(payload, \"Shape.Point\")\n      Point\n    }\n    _ => {\n      let err = \n        @schema.FromSchemaError::custom(\"unreachable variant case for Shape\")\n      raise  err\n    }\n  }\n}\n\n///|\n///\npub impl @schema.IntoWire for Shape with fn append_wire(self, encoder) {\n  let value = match self {\n    Circle(field0) => {\n      @types.VariantValuePayload::{\n        case: 0U,\n        payload: Some(@schema.IntoWire::append_wire(field0, encoder)),\n      }\n    }\n    Rectangle(field0, field1) => {\n      @types.VariantValuePayload::{\n        case: 1U,\n        payload: Some(@schema.IntoWire::append_wire((field0, field1), encoder)),\n      }\n    }\n    Point => @types.VariantValuePayload::{ case: 2U, payload: None }\n  }\n  encoder.push(@types.SchemaValueNode::VariantValue(value))\n}\n\n///|\n///\npub impl @schema.IntoWire for Shape with fn release_wire(self, releaser) {\n  match self {\n    Circle(field0) => @schema.IntoWire::release_wire(field0, releaser)\n    Rectangle(field0, field1) => \n      @schema.IntoWire::release_wire((field0, field1), releaser)\n    Point => ()\n  }\n}\n\n///|\n///\npub impl @schema.FromWire for Shape with fn read_wire(tree, index) {\n  let value = @schema.wire_variant(tree, index, 3, \"Shape\")\n  let payload = value.payload\n  match value.case {\n    0 => \n      Circle(@schema.FromWire::read_wire(tree, @schema.wire_payload(payload)))\n    1 => {\n      let (field0, field1) :(Double, Double) = \n        @schema.FromWire::read_wire(tree, @schema.wire_payload(payload))\n      Rectangle(field0, field1)\n    }\n    2 => {\n      @schema.wire_no_payload(payload)\n      Point\n    }\n    _ => {\n      let error = @schema.WireError::Invalid(\"Shape: variant case out of range\")\n      raise  error\n    }\n  }\n}\n\n///|\n///\npub impl @schema.WireSchema for Shape with fn append_wire_type(encoder) {\n  encoder.named(\n    \"Shape\",\n    () => {\n      encoder.push(\n        @types.SchemaTypeBody::VariantType(\n          [\n            {\n              name: \"Circle\",\n              payload: Some(\n                @schema.append_wire_type_with(\n                  encoder,\n                  (@schema.TypeTag::{  } : @schema.TypeTag[Double]),\n                ),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"Rectangle\",\n              payload: Some(\n                @schema.append_wire_type_with(\n                  encoder,\n                  (@schema.TypeTag::{  } : @schema.TypeTag[(Double, Double)]),\n                ),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"Point\",\n              payload: None,\n              metadata: @schema.empty_wire_metadata(),\n            },\n          ],\n        ),\n      )\n    },\n    name=Some(\"Shape\"),\n  )\n}\n\n"
    ),
  )
}

///|
test "generated variant wire decoder validates payload presence" {
  let types : Array[ValueTypeInfo] = [
    {
      name: "Shape",
      inline: false,
      kind: VariantEnum([
        (value_case("Circle"), Single(Simple("Double"))),
        (value_case("Point"), VariantPayload::None),
      ]),
    },
  ]
  let output = @formatter.impls_to_string(generate_value_type_impls(types))
  if output.contains("value.payload.unwrap()") {
    fail(
      "generated decoding panics instead of reporting a missing payload as WireError",
    )
  }
  if !output.contains("@schema.wire_no_payload(payload)") {
    fail(
      "generated decoding accepts an unexpected payload on a payload-less case",
    )
  }
  if !output.contains("@schema.wire_payload(payload)") {
    fail("generated decoding must reject missing required variant payloads")
  }
}

///|
test "generate impls for variant enum with labelled fields" {
  let types : Array[ValueTypeInfo] = [
    {
      name: "Event",
      inline: false,
      kind: VariantEnum([
        (value_case("Created"), Single(Simple("String"))),
        (
          value_case("Updated"),
          Multi(
            [("title", Simple("String")), ("priority", Simple("Int"))],
            true,
          ),
        ),
        (value_case("Deleted"), VariantPayload::None),
      ]),
    },
  ]
  let impls = generate_value_type_impls(types)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\npub impl @schema.IntoSchema for Event with fn type_id() {\n  \"Event\"\n}\n\n///|\n///\npub impl @schema.IntoSchema for Event with fn register_in(b) {\n  b.register(\n    \"Event\",\n    () => {\n      @model.schema_type(\n        Variant(\n          [\n            @model.variant_case(\n              \"Created\",\n              payload=@schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n              ),\n            ),\n            @model.variant_case(\n              \"Updated\",\n              payload=@model.schema_type(\n                Record(\n                  [\n                    @model.field(\n                      \"title\",\n                      @schema.register_in_with(\n                        b,\n                        (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n                      ),\n                    ),\n                    @model.field(\n                      \"priority\",\n                      @schema.register_in_with(\n                        b,\n                        (@schema.TypeTag::{  } : @schema.TypeTag[Int]),\n                      ),\n                    ),\n                  ],\n                ),\n              ),\n            ),\n            @model.variant_case(\"Deleted\"),\n          ],\n        ),\n      )\n    },\n    Some(\"Event\"),\n  )\n}\n\n///|\n///\npub impl @schema.IntoSchema for Event with fn to_value(self) {\n  match self {\n    Created(field0) => Variant(0, Some(@schema.to_value_as(field0)))\n    Updated(title~, priority~) => {\n      Variant(\n        1,\n        Some(\n          Record([@schema.to_value_as(title), @schema.to_value_as(priority)]),\n        ),\n      )\n    }\n    Deleted => Variant(2, None)\n  }\n}\n\n///|\n///\npub impl @schema.FromSchema for Event with fn from_value(v) {\n  let (case, payload) = @schema.expect_variant(v, \"Event\")\n  @schema.check_case_index(case, 3, \"Event\")\n  match case {\n    0 => {\n      let p :String = @schema.from_value_as(\n        @schema.expect_variant_payload(payload, \"Event.Created\"),\n      )\n      Created(p)\n    }\n    1 => {\n      let fields = @schema.expect_record(\n        @schema.expect_variant_payload(payload, \"Event.Updated\"),\n        \"Event.Updated\",\n      )\n      let title :String = \n        @schema.from_value_as(@schema.record_field(fields, 0, \"Event.Updated\"))\n      let priority :Int = \n        @schema.from_value_as(@schema.record_field(fields, 1, \"Event.Updated\"))\n      Updated(title~, priority~)\n    }\n    2 => {\n      @schema.expect_no_variant_payload(payload, \"Event.Deleted\")\n      Deleted\n    }\n    _ => {\n      let err = \n        @schema.FromSchemaError::custom(\"unreachable variant case for Event\")\n      raise  err\n    }\n  }\n}\n\n///|\n///\npub impl @schema.IntoWire for Event with fn append_wire(self, encoder) {\n  let value = match self {\n    Created(field0) => {\n      @types.VariantValuePayload::{\n        case: 0U,\n        payload: Some(@schema.IntoWire::append_wire(field0, encoder)),\n      }\n    }\n    Updated(title~, priority~) => {\n      @types.VariantValuePayload::{\n        case: 1U,\n        payload: Some(\n          encoder.push(\n            @types.SchemaValueNode::RecordValue(\n              [\n                @schema.IntoWire::append_wire(title, encoder),\n                @schema.IntoWire::append_wire(priority, encoder),\n              ],\n            ),\n          ),\n        ),\n      }\n    }\n    Deleted => @types.VariantValuePayload::{ case: 2U, payload: None }\n  }\n  encoder.push(@types.SchemaValueNode::VariantValue(value))\n}\n\n///|\n///\npub impl @schema.IntoWire for Event with fn release_wire(self, releaser) {\n  match self {\n    Created(field0) => @schema.IntoWire::release_wire(field0, releaser)\n    Updated(title~, priority~) => \n      @schema.IntoWire::release_wire((title, priority), releaser)\n    Deleted => ()\n  }\n}\n\n///|\n///\npub impl @schema.FromWire for Event with fn read_wire(tree, index) {\n  let value = @schema.wire_variant(tree, index, 3, \"Event\")\n  let payload = value.payload\n  match value.case {\n    0 => \n      Created(@schema.FromWire::read_wire(tree, @schema.wire_payload(payload)))\n    1 => {\n      let fields = \n        @schema.wire_record(tree, @schema.wire_payload(payload), 2, \"Event\")\n      let title :String = @schema.FromWire::read_wire(tree, fields[0])\n      let priority :Int = @schema.FromWire::read_wire(tree, fields[1])\n      Updated(title~, priority~)\n    }\n    2 => {\n      @schema.wire_no_payload(payload)\n      Deleted\n    }\n    _ => {\n      let error = @schema.WireError::Invalid(\"Event: variant case out of range\")\n      raise  error\n    }\n  }\n}\n\n///|\n///\npub impl @schema.WireSchema for Event with fn append_wire_type(encoder) {\n  encoder.named(\n    \"Event\",\n    () => {\n      encoder.push(\n        @types.SchemaTypeBody::VariantType(\n          [\n            {\n              name: \"Created\",\n              payload: Some(\n                @schema.append_wire_type_with(\n                  encoder,\n                  (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n                ),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"Updated\",\n              payload: Some(\n                encoder.push(\n                  @types.RecordType(\n                    [\n                      {\n                        name: \"title\",\n                        body: @schema.append_wire_type_with(\n                          encoder,\n                          (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n                        ),\n                        metadata: @schema.empty_wire_metadata(),\n                      },\n                      {\n                        name: \"priority\",\n                        body: @schema.append_wire_type_with(\n                          encoder,\n                          (@schema.TypeTag::{  } : @schema.TypeTag[Int]),\n                        ),\n                        metadata: @schema.empty_wire_metadata(),\n                      },\n                    ],\n                  ),\n                ),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"Deleted\",\n              payload: None,\n              metadata: @schema.empty_wire_metadata(),\n            },\n          ],\n        ),\n      )\n    },\n    name=Some(\"Event\"),\n  )\n}\n\n"
    ),
  )
}

///|
test "generate impls for struct with cross-package field types" {
  let types : Array[ValueTypeInfo] = [
    {
      name: "Order",
      inline: false,
      kind: Record([
        ("id", Simple("UInt64")),
        ("status", Simple("@types.OrderStatus")),
        ("items", List(Simple("@types.Item"))),
        ("note", Optional(Simple("@types.Note"))),
      ]),
    },
  ]
  let impls = generate_value_type_impls(types)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\npub impl @schema.IntoSchema for Order with fn type_id() {\n  \"Order\"\n}\n\n///|\n///\npub impl @schema.IntoSchema for Order with fn register_in(b) {\n  b.register(\n    \"Order\",\n    () => {\n      @model.schema_type(\n        Record(\n          [\n            @model.field(\n              \"id\",\n              @schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[UInt64]),\n              ),\n            ),\n            @model.field(\n              \"status\",\n              @schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[@types.OrderStatus]),\n              ),\n            ),\n            @model.field(\n              \"items\",\n              @schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[Array[@types.Item]]),\n              ),\n            ),\n            @model.field(\n              \"note\",\n              @schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[@types.Note?]),\n              ),\n            ),\n          ],\n        ),\n      )\n    },\n    Some(\"Order\"),\n  )\n}\n\n///|\n///\npub impl @schema.IntoSchema for Order with fn to_value(self) {\n  Record(\n    [\n      @schema.to_value_as(self.id),\n      @schema.to_value_as(self.status),\n      @schema.to_value_as(self.items),\n      @schema.to_value_as(self.note),\n    ],\n  )\n}\n\n///|\n///\npub impl @schema.FromSchema for Order with fn from_value(v) {\n  let fields = @schema.expect_record(v, \"Order\")\n  let id :UInt64 = \n    @schema.from_value_as(@schema.record_field(fields, 0, \"Order\"))\n  let status :@types.OrderStatus = \n    @schema.from_value_as(@schema.record_field(fields, 1, \"Order\"))\n  let items :Array[@types.Item] = \n    @schema.from_value_as(@schema.record_field(fields, 2, \"Order\"))\n  let note :@types.Note? = \n    @schema.from_value_as(@schema.record_field(fields, 3, \"Order\"))\n  { id, status, items, note }\n}\n\n///|\n///\npub impl @schema.IntoWire for Order with fn append_wire(self, encoder) {\n  let fields = [\n    @schema.IntoWire::append_wire(self.id, encoder),\n    @schema.IntoWire::append_wire(self.status, encoder),\n    @schema.IntoWire::append_wire(self.items, encoder),\n    @schema.IntoWire::append_wire(self.note, encoder),\n  ]\n  encoder.push(@types.SchemaValueNode::RecordValue(fields))\n}\n\n///|\n///\npub impl @schema.IntoWire for Order with fn release_wire(self, releaser) {\n  @schema.IntoWire::release_wire(self.id, releaser)\n  @schema.IntoWire::release_wire(self.status, releaser)\n  @schema.IntoWire::release_wire(self.items, releaser)\n  @schema.IntoWire::release_wire(self.note, releaser)\n}\n\n///|\n///\npub impl @schema.FromWire for Order with fn read_wire(tree, index) {\n  let fields = @schema.wire_record(tree, index, 4, \"Order\")\n  let id :UInt64 = @schema.FromWire::read_wire(tree, fields[0])\n  let status :@types.OrderStatus = @schema.FromWire::read_wire(tree, fields[1])\n  let items :Array[@types.Item] = @schema.FromWire::read_wire(tree, fields[2])\n  let note :@types.Note? = @schema.FromWire::read_wire(tree, fields[3])\n  { id, status, items, note }\n}\n\n///|\n///\npub impl @schema.WireSchema for Order with fn append_wire_type(encoder) {\n  encoder.named(\n    \"Order\",\n    () => {\n      encoder.push(\n        @types.SchemaTypeBody::RecordType(\n          [\n            {\n              name: \"id\",\n              body: @schema.append_wire_type_with(\n                encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[UInt64]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"status\",\n              body: @schema.append_wire_type_with(\n                encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[@types.OrderStatus]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"items\",\n              body: @schema.append_wire_type_with(\n                encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[Array[@types.Item]]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"note\",\n              body: @schema.append_wire_type_with(\n                encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[@types.Note?]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n          ],\n        ),\n      )\n    },\n    name=Some(\"Order\"),\n  )\n}\n\n"
    ),
  )
}

///|
test "generate impls for variant enum with cross-package payload" {
  let types : Array[ValueTypeInfo] = [
    {
      name: "Event",
      inline: false,
      kind: VariantEnum([
        (value_case("Created"), Single(Simple("@types.Info"))),
        (value_case("Deleted"), VariantPayload::None),
      ]),
    },
  ]
  let impls = generate_value_type_impls(types)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\npub impl @schema.IntoSchema for Event with fn type_id() {\n  \"Event\"\n}\n\n///|\n///\npub impl @schema.IntoSchema for Event with fn register_in(b) {\n  b.register(\n    \"Event\",\n    () => {\n      @model.schema_type(\n        Variant(\n          [\n            @model.variant_case(\n              \"Created\",\n              payload=@schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[@types.Info]),\n              ),\n            ),\n            @model.variant_case(\"Deleted\"),\n          ],\n        ),\n      )\n    },\n    Some(\"Event\"),\n  )\n}\n\n///|\n///\npub impl @schema.IntoSchema for Event with fn to_value(self) {\n  match self {\n    Created(field0) => Variant(0, Some(@schema.to_value_as(field0)))\n    Deleted => Variant(1, None)\n  }\n}\n\n///|\n///\npub impl @schema.FromSchema for Event with fn from_value(v) {\n  let (case, payload) = @schema.expect_variant(v, \"Event\")\n  @schema.check_case_index(case, 2, \"Event\")\n  match case {\n    0 => {\n      let p :@types.Info = @schema.from_value_as(\n        @schema.expect_variant_payload(payload, \"Event.Created\"),\n      )\n      Created(p)\n    }\n    1 => {\n      @schema.expect_no_variant_payload(payload, \"Event.Deleted\")\n      Deleted\n    }\n    _ => {\n      let err = \n        @schema.FromSchemaError::custom(\"unreachable variant case for Event\")\n      raise  err\n    }\n  }\n}\n\n///|\n///\npub impl @schema.IntoWire for Event with fn append_wire(self, encoder) {\n  let value = match self {\n    Created(field0) => {\n      @types.VariantValuePayload::{\n        case: 0U,\n        payload: Some(@schema.IntoWire::append_wire(field0, encoder)),\n      }\n    }\n    Deleted => @types.VariantValuePayload::{ case: 1U, payload: None }\n  }\n  encoder.push(@types.SchemaValueNode::VariantValue(value))\n}\n\n///|\n///\npub impl @schema.IntoWire for Event with fn release_wire(self, releaser) {\n  match self {\n    Created(field0) => @schema.IntoWire::release_wire(field0, releaser)\n    Deleted => ()\n  }\n}\n\n///|\n///\npub impl @schema.FromWire for Event with fn read_wire(tree, index) {\n  let value = @schema.wire_variant(tree, index, 2, \"Event\")\n  let payload = value.payload\n  match value.case {\n    0 => \n      Created(@schema.FromWire::read_wire(tree, @schema.wire_payload(payload)))\n    1 => {\n      @schema.wire_no_payload(payload)\n      Deleted\n    }\n    _ => {\n      let error = @schema.WireError::Invalid(\"Event: variant case out of range\")\n      raise  error\n    }\n  }\n}\n\n///|\n///\npub impl @schema.WireSchema for Event with fn append_wire_type(encoder) {\n  encoder.named(\n    \"Event\",\n    () => {\n      encoder.push(\n        @types.SchemaTypeBody::VariantType(\n          [\n            {\n              name: \"Created\",\n              payload: Some(\n                @schema.append_wire_type_with(\n                  encoder,\n                  (@schema.TypeTag::{  } : @schema.TypeTag[@types.Info]),\n                ),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"Deleted\",\n              payload: None,\n              metadata: @schema.empty_wire_metadata(),\n            },\n          ],\n        ),\n      )\n    },\n    name=Some(\"Event\"),\n  )\n}\n\n"
    ),
  )
}

///|
test "generate impls for struct with type alias fields" {
  let types : Array[ValueTypeInfo] = [
    {
      name: "UserRecord",
      inline: false,
      kind: Record([
        ("id", Simple("UserId")),
        ("name", Simple("UserName")),
        ("tags", List(Simple("Tag"))),
      ]),
    },
  ]
  let impls = generate_value_type_impls(types)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\npub impl @schema.IntoSchema for UserRecord with fn type_id() {\n  \"UserRecord\"\n}\n\n///|\n///\npub impl @schema.IntoSchema for UserRecord with fn register_in(b) {\n  b.register(\n    \"UserRecord\",\n    () => {\n      @model.schema_type(\n        Record(\n          [\n            @model.field(\n              \"id\",\n              @schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[UserId]),\n              ),\n            ),\n            @model.field(\n              \"name\",\n              @schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[UserName]),\n              ),\n            ),\n            @model.field(\n              \"tags\",\n              @schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[Array[Tag]]),\n              ),\n            ),\n          ],\n        ),\n      )\n    },\n    Some(\"UserRecord\"),\n  )\n}\n\n///|\n///\npub impl @schema.IntoSchema for UserRecord with fn to_value(self) {\n  Record(\n    [\n      @schema.to_value_as(self.id),\n      @schema.to_value_as(self.name),\n      @schema.to_value_as(self.tags),\n    ],\n  )\n}\n\n///|\n///\npub impl @schema.FromSchema for UserRecord with fn from_value(v) {\n  let fields = @schema.expect_record(v, \"UserRecord\")\n  let id :UserId = \n    @schema.from_value_as(@schema.record_field(fields, 0, \"UserRecord\"))\n  let name :UserName = \n    @schema.from_value_as(@schema.record_field(fields, 1, \"UserRecord\"))\n  let tags :Array[Tag] = \n    @schema.from_value_as(@schema.record_field(fields, 2, \"UserRecord\"))\n  { id, name, tags }\n}\n\n///|\n///\npub impl @schema.IntoWire for UserRecord with fn append_wire(self, encoder) {\n  let fields = [\n    @schema.IntoWire::append_wire(self.id, encoder),\n    @schema.IntoWire::append_wire(self.name, encoder),\n    @schema.IntoWire::append_wire(self.tags, encoder),\n  ]\n  encoder.push(@types.SchemaValueNode::RecordValue(fields))\n}\n\n///|\n///\npub impl @schema.IntoWire for UserRecord with fn release_wire(self, releaser) {\n  @schema.IntoWire::release_wire(self.id, releaser)\n  @schema.IntoWire::release_wire(self.name, releaser)\n  @schema.IntoWire::release_wire(self.tags, releaser)\n}\n\n///|\n///\npub impl @schema.FromWire for UserRecord with fn read_wire(tree, index) {\n  let fields = @schema.wire_record(tree, index, 3, \"UserRecord\")\n  let id :UserId = @schema.FromWire::read_wire(tree, fields[0])\n  let name :UserName = @schema.FromWire::read_wire(tree, fields[1])\n  let tags :Array[Tag] = @schema.FromWire::read_wire(tree, fields[2])\n  { id, name, tags }\n}\n\n///|\n///\npub impl @schema.WireSchema for UserRecord with fn append_wire_type(encoder) {\n  encoder.named(\n    \"UserRecord\",\n    () => {\n      encoder.push(\n        @types.SchemaTypeBody::RecordType(\n          [\n            {\n              name: \"id\",\n              body: @schema.append_wire_type_with(\n                encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[UserId]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"name\",\n              body: @schema.append_wire_type_with(\n                encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[UserName]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"tags\",\n              body: @schema.append_wire_type_with(\n                encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[Array[Tag]]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n          ],\n        ),\n      )\n    },\n    name=Some(\"UserRecord\"),\n  )\n}\n\n"
    ),
  )
}

///|
test "generate multimodal impls for TextOrImage" {
  let enums : Array[MultimodalEnumInfo] = [
    {
      name: "TextOrImage",
      variants: [("Text", Simple("String")), ("Image", Simple("Bytes"))],
    },
  ]
  let impls = generate_multimodal_impls(enums)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\npub impl @multimodal.MultimodalModality for TextOrImage with fn multimodal_type_id(\n  \n) {\n  \"TextOrImage\"\n}\n\n///|\n///\npub impl @multimodal.MultimodalModality for TextOrImage with fn multimodal_cases(\n  b,\n) {\n  [\n    @model.variant_case(\n      \"Text\",\n      payload=@schema.register_in_with(\n        b,\n        (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n      ),\n    ),\n    @model.variant_case(\n      \"Image\",\n      payload=@schema.register_in_with(\n        b,\n        (@schema.TypeTag::{  } : @schema.TypeTag[Bytes]),\n      ),\n    ),\n  ]\n}\n\n///|\n///\npub impl @multimodal.MultimodalModality for TextOrImage with fn to_modality_value(\n  self,\n) {\n  match self {\n    Text(v) => (0U, @schema.to_value_as(v))\n    Image(v) => (1U, @schema.to_value_as(v))\n  }\n}\n\n///|\n///\npub impl @multimodal.MultimodalModality for TextOrImage with fn from_modality_value(\n  case,\n  payload,\n) {\n  match case {\n    0 => Text(@schema.from_value_as(payload))\n    1 => Image(@schema.from_value_as(payload))\n    other => {\n      let err = @schema.FromSchemaError::out_of_range(other, 2U, \"TextOrImage\")\n      raise  err\n    }\n  }\n}\n\n///|\n///\npub impl @schema.IntoWire for TextOrImage with fn append_wire(self, encoder) {\n  let value = match self {\n    Text(field0) => {\n      @types.VariantValuePayload::{\n        case: 0U,\n        payload: Some(@schema.IntoWire::append_wire(field0, encoder)),\n      }\n    }\n    Image(field0) => {\n      @types.VariantValuePayload::{\n        case: 1U,\n        payload: Some(@schema.IntoWire::append_wire(field0, encoder)),\n      }\n    }\n  }\n  encoder.push(@types.SchemaValueNode::VariantValue(value))\n}\n\n///|\n///\npub impl @schema.IntoWire for TextOrImage with fn release_wire(self, releaser) {\n  match self {\n    Text(field0) => @schema.IntoWire::release_wire(field0, releaser)\n    Image(field0) => @schema.IntoWire::release_wire(field0, releaser)\n  }\n}\n\n///|\n///\npub impl @schema.FromWire for TextOrImage with fn read_wire(tree, index) {\n  let value = @schema.wire_variant(tree, index, 2, \"TextOrImage\")\n  let payload = value.payload\n  match value.case {\n    0 => Text(@schema.FromWire::read_wire(tree, @schema.wire_payload(payload)))\n    1 => Image(@schema.FromWire::read_wire(tree, @schema.wire_payload(payload)))\n    _ => {\n      let error = \n        @schema.WireError::Invalid(\"TextOrImage: variant case out of range\")\n      raise  error\n    }\n  }\n}\n\n///|\n///\npub impl @schema.WireSchema for TextOrImage with fn append_wire_type(encoder) {\n  encoder.named(\n    \"TextOrImage\",\n    () => {\n      encoder.push(\n        @types.SchemaTypeBody::VariantType(\n          [\n            {\n              name: \"Text\",\n              payload: Some(\n                @schema.append_wire_type_with(\n                  encoder,\n                  (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n                ),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"Image\",\n              payload: Some(\n                @schema.append_wire_type_with(\n                  encoder,\n                  (@schema.TypeTag::{  } : @schema.TypeTag[Bytes]),\n                ),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n          ],\n        ),\n      )\n    },\n    name=Some(\"TextOrImage\"),\n  )\n}\n\n"
    ),
  )
}

///|
test "multimodal type_id uses package-qualified prefix when provided" {
  let enums : Array[MultimodalEnumInfo] = [
    {
      name: "TextOrImage",
      variants: [("Text", Simple("String")), ("Image", Simple("Bytes"))],
    },
  ]
  let impls = generate_multimodal_impls(
    enums,
    type_id_prefix="golem_moonbit_examples",
  )
  let output = @formatter.impls_to_string(impls)
  // The modality id is package-qualified; the bare name must not leak.
  assert_true(output.contains("\"golem_moonbit_examples.TextOrImage\""))
  assert_false(output.contains("multimodal_type_id() {\n  \"TextOrImage\"\n}"))
}

///|
test "generate impls for struct with compound fields" {
  let types : Array[ValueTypeInfo] = [
    {
      name: "Config",
      inline: false,
      kind: Record([
        ("name", Simple("String")),
        ("tags", List(Simple("String"))),
        ("description", Optional(Simple("String"))),
      ]),
    },
  ]
  let impls = generate_value_type_impls(types)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\npub impl @schema.IntoSchema for Config with fn type_id() {\n  \"Config\"\n}\n\n///|\n///\npub impl @schema.IntoSchema for Config with fn register_in(b) {\n  b.register(\n    \"Config\",\n    () => {\n      @model.schema_type(\n        Record(\n          [\n            @model.field(\n              \"name\",\n              @schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n              ),\n            ),\n            @model.field(\n              \"tags\",\n              @schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[Array[String]]),\n              ),\n            ),\n            @model.field(\n              \"description\",\n              @schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[String?]),\n              ),\n            ),\n          ],\n        ),\n      )\n    },\n    Some(\"Config\"),\n  )\n}\n\n///|\n///\npub impl @schema.IntoSchema for Config with fn to_value(self) {\n  Record(\n    [\n      @schema.to_value_as(self.name),\n      @schema.to_value_as(self.tags),\n      @schema.to_value_as(self.description),\n    ],\n  )\n}\n\n///|\n///\npub impl @schema.FromSchema for Config with fn from_value(v) {\n  let fields = @schema.expect_record(v, \"Config\")\n  let name :String = \n    @schema.from_value_as(@schema.record_field(fields, 0, \"Config\"))\n  let tags :Array[String] = \n    @schema.from_value_as(@schema.record_field(fields, 1, \"Config\"))\n  let description :String? = \n    @schema.from_value_as(@schema.record_field(fields, 2, \"Config\"))\n  { name, tags, description }\n}\n\n///|\n///\npub impl @schema.IntoWire for Config with fn append_wire(self, encoder) {\n  let fields = [\n    @schema.IntoWire::append_wire(self.name, encoder),\n    @schema.IntoWire::append_wire(self.tags, encoder),\n    @schema.IntoWire::append_wire(self.description, encoder),\n  ]\n  encoder.push(@types.SchemaValueNode::RecordValue(fields))\n}\n\n///|\n///\npub impl @schema.IntoWire for Config with fn release_wire(self, releaser) {\n  @schema.IntoWire::release_wire(self.name, releaser)\n  @schema.IntoWire::release_wire(self.tags, releaser)\n  @schema.IntoWire::release_wire(self.description, releaser)\n}\n\n///|\n///\npub impl @schema.FromWire for Config with fn read_wire(tree, index) {\n  let fields = @schema.wire_record(tree, index, 3, \"Config\")\n  let name :String = @schema.FromWire::read_wire(tree, fields[0])\n  let tags :Array[String] = @schema.FromWire::read_wire(tree, fields[1])\n  let description :String? = @schema.FromWire::read_wire(tree, fields[2])\n  { name, tags, description }\n}\n\n///|\n///\npub impl @schema.WireSchema for Config with fn append_wire_type(encoder) {\n  encoder.named(\n    \"Config\",\n    () => {\n      encoder.push(\n        @types.SchemaTypeBody::RecordType(\n          [\n            {\n              name: \"name\",\n              body: @schema.append_wire_type_with(\n                encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"tags\",\n              body: @schema.append_wire_type_with(\n                encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[Array[String]]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"description\",\n              body: @schema.append_wire_type_with(\n                encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[String?]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n          ],\n        ),\n      )\n    },\n    name=Some(\"Config\"),\n  )\n}\n\n"
    ),
  )
}

///|
test "type_id uses package-qualified prefix when provided" {
  let types : Array[ValueTypeInfo] = [
    {
      name: "TodoItem",
      inline: false,
      kind: Record([("title", Simple("String")), ("completed", Simple("Bool"))]),
    },
  ]
  let impls = generate_value_type_impls(
    types,
    type_id_prefix="golem_moonbit_examples",
  )
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\npub impl @schema.IntoSchema for TodoItem with fn type_id() {\n  \"golem_moonbit_examples.TodoItem\"\n}\n\n///|\n///\npub impl @schema.IntoSchema for TodoItem with fn register_in(b) {\n  b.register(\n    \"golem_moonbit_examples.TodoItem\",\n    () => {\n      @model.schema_type(\n        Record(\n          [\n            @model.field(\n              \"title\",\n              @schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n              ),\n            ),\n            @model.field(\n              \"completed\",\n              @schema.register_in_with(\n                b,\n                (@schema.TypeTag::{  } : @schema.TypeTag[Bool]),\n              ),\n            ),\n          ],\n        ),\n      )\n    },\n    Some(\"TodoItem\"),\n  )\n}\n\n///|\n///\npub impl @schema.IntoSchema for TodoItem with fn to_value(self) {\n  Record([@schema.to_value_as(self.title), @schema.to_value_as(self.completed)])\n}\n\n///|\n///\npub impl @schema.FromSchema for TodoItem with fn from_value(v) {\n  let fields = @schema.expect_record(v, \"golem_moonbit_examples.TodoItem\")\n  let title :String = @schema.from_value_as(\n    @schema.record_field(fields, 0, \"golem_moonbit_examples.TodoItem\"),\n  )\n  let completed :Bool = @schema.from_value_as(\n    @schema.record_field(fields, 1, \"golem_moonbit_examples.TodoItem\"),\n  )\n  { title, completed }\n}\n\n///|\n///\npub impl @schema.IntoWire for TodoItem with fn append_wire(self, encoder) {\n  let fields = [\n    @schema.IntoWire::append_wire(self.title, encoder),\n    @schema.IntoWire::append_wire(self.completed, encoder),\n  ]\n  encoder.push(@types.SchemaValueNode::RecordValue(fields))\n}\n\n///|\n///\npub impl @schema.IntoWire for TodoItem with fn release_wire(self, releaser) {\n  @schema.IntoWire::release_wire(self.title, releaser)\n  @schema.IntoWire::release_wire(self.completed, releaser)\n}\n\n///|\n///\npub impl @schema.FromWire for TodoItem with fn read_wire(tree, index) {\n  let fields = \n    @schema.wire_record(tree, index, 2, \"golem_moonbit_examples.TodoItem\")\n  let title :String = @schema.FromWire::read_wire(tree, fields[0])\n  let completed :Bool = @schema.FromWire::read_wire(tree, fields[1])\n  { title, completed }\n}\n\n///|\n///\npub impl @schema.WireSchema for TodoItem with fn append_wire_type(encoder) {\n  encoder.named(\n    \"golem_moonbit_examples.TodoItem\",\n    () => {\n      encoder.push(\n        @types.SchemaTypeBody::RecordType(\n          [\n            {\n              name: \"title\",\n              body: @schema.append_wire_type_with(\n                encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"completed\",\n              body: @schema.append_wire_type_with(\n                encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[Bool]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n          ],\n        ),\n      )\n    },\n    name=Some(\"TodoItem\"),\n  )\n}\n\n"
    ),
  )
}

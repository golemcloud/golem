// Phase 2b tests for graph well-formedness (`validate_graph`). One per rejection
// rule, plus the cycle-aware map-key / nullable cases, the all-errors-collected
// ordering, and a well-formed graph that passes clean.

///|
fn vstr() -> SchemaType {
  schema_type(String)
}

///|
fn def(id : String, body : SchemaType) -> SchemaTypeDef {
  { id, name: None, body, }
}

///|
fn branch(
  tag : String,
  body : SchemaType,
  discriminator : @types.DiscriminatorRule,
) -> UnionBranch {
  { tag, body, discriminator, metadata: empty_metadata(), }
}

// ============================================================
// Well-formed graphs pass
// ============================================================

///|
test "shape roles are misplaced on fields, cases and union branches" {
  for role in [@types.StandardMultimodal, @types.TaskUpdate] {
    let metadata = { ..empty_metadata(), role: Some(role), }
    for
      root in [
        schema_type(
          Record([{ name: "payload", body: schema_type(Json), metadata, }]),
        ),
        schema_type(
          Variant([
            { name: "payload", payload: Some(schema_type(Json)), metadata, },
          ]),
        ),
        schema_type(
          Union([
            {
              tag: "payload",
              body: vstr(),
              discriminator: @types.Prefix("p"),
              metadata,
            },
          ]),
        ),
      ] {
      let errors = validate_graph({ defs: [], root, })
      assert_true(errors.iter().any(e => e is MisplacedRole(_)))
    }
  }
  for name in ["standard-multimodal", "task-update"] {
    let root : SchemaType = {
      body: Json,
      metadata: { ..empty_metadata(), role: Some(@types.Other(name)), },
    }
    assert_eq(validate_graph({ defs: [], root, }).length(), 0)
  }
}

///|
fn shape_errors(graph : SchemaGraph) -> Array[String] {
  validate_graph(graph).map(e => {
    match e {
      RoleShapeMismatch(role~, reason~) => "\{role}: \{reason}"
      other => repr(other)
    }
  })
}

///|
test "shape roles accept their shape, also behind a reference, and report the first difference" {
  let multimodal = standard_multimodal_type()
  let task_update = task_update_type()
  assert_eq(shape_errors({ defs: [], root: multimodal, }), [])
  assert_eq(shape_errors({ defs: [], root: task_update, }), [])
  assert_eq(
    shape_errors({
      defs: [def("parts", multimodal)],
      root: {
        body: Ref("parts"),
        metadata: { ..empty_metadata(), role: Some(@types.StandardMultimodal), },
      },
    }),
    [],
  )
  assert_eq(
    shape_errors({
      defs: [],
      root: {
        body: Json,
        metadata: { ..empty_metadata(), role: Some(@types.TaskUpdate), },
      },
    }),
    ["task-update: the root must be a variant, found json"],
  )
  guard standard_part_type().body is Variant(cases) else { fail("part") }
  let renamed = cases.map(c => {
    if c.name == "data" {
      { ..c, name: "json", }
    } else {
      c
    }
  })
  assert_eq(
    shape_errors({
      defs: [],
      root: { ..multimodal, body: List(schema_type(Variant(renamed))), },
    }),
    [
      "standard-multimodal: the root must have the cases [text, binary, data], found [text, binary, json]",
    ],
  )
  guard task_update.body is Variant([progress, artifact]) else { fail("task") }
  guard artifact.payload is Some({ body: Record(fields), .. }) else {
    fail("artifact")
  }
  let missing_last = {
    ..task_update,
    body: Variant([
      progress,
      {
        ..artifact,
        payload: Some(schema_type(Record(fields.filter(f => f.name != "last")))),
      },
    ]),
  }
  assert_eq(shape_errors({ defs: [], root: missing_last, }), [
    "task-update: `artifact` must have the fields [id, parts, append, last], found [id, parts, append]",
  ])
  let unmarked = {
    ..task_update,
    body: Variant([
      {
        ..progress,
        payload: Some({ ..multimodal, metadata: empty_metadata(), }),
      },
      artifact,
    ]),
  }
  assert_eq(shape_errors({ defs: [], root: unmarked, }), [
    "task-update: `progress` must have role standard-multimodal, found none",
  ])
}

///|
test "well-formed record graph passes" {
  let rec = schema_type(
    Record([field("name", vstr()), field("age", schema_type(S32(None)))]),
  )
  let g : SchemaGraph = {
    defs: [def("Person", rec)],
    root: schema_type(Ref("Person")),
  }
  debug_inspect(validate_graph(g).length(), content="0")
}

///|
test "map with primitive key resolved through a ref passes" {
  let g : SchemaGraph = {
    defs: [def("Key", vstr())],
    root: schema_type(Map(schema_type(Ref("Key")), vstr())),
  }
  debug_inspect(validate_graph(g).length(), content="0")
}

// ============================================================
// Duplicate / dangling defs
// ============================================================

///|
test "duplicate type id" {
  let g : SchemaGraph = {
    defs: [def("a", vstr()), def("a", schema_type(S32(None)))],
    root: schema_type(Ref("a")),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[DuplicateTypeId("a")]
    ),
  )
}

///|
test "dangling ref" {
  let g : SchemaGraph = { defs: [], root: schema_type(Ref("missing")), }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[DanglingRef("missing")]
    ),
  )
}

// ============================================================
// Empty sums
// ============================================================

///|
test "empty variant" {
  let g : SchemaGraph = { defs: [], root: schema_type(Variant([])), }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[EmptyVariant]
    ),
  )
}

///|
test "empty enum" {
  let g : SchemaGraph = { defs: [], root: schema_type(Enum([])), }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[EmptyEnum]
    ),
  )
}

///|
test "empty flags" {
  let g : SchemaGraph = { defs: [], root: schema_type(Flags([])), }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[EmptyFlags]
    ),
  )
}

///|
test "empty union" {
  let g : SchemaGraph = { defs: [], root: schema_type(Union([])), }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[EmptyUnion]
    ),
  )
}

// ============================================================
// Duplicate names
// ============================================================

///|
test "duplicate field name" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(Record([field("x", vstr()), field("x", vstr())])),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[DuplicateFieldName("x")]
    ),
  )
}

///|
test "duplicate variant case" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(Variant([variant_case("a"), variant_case("a")])),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[DuplicateVariantCase("a")]
    ),
  )
}

///|
test "duplicate enum case" {
  let g : SchemaGraph = { defs: [], root: schema_type(Enum(["a", "a"])), }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[DuplicateEnumCase("a")]
    ),
  )
}

///|
test "duplicate flag name" {
  let g : SchemaGraph = { defs: [], root: schema_type(Flags(["f", "f"])), }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[DuplicateFlagName("f")]
    ),
  )
}

///|
test "duplicate union tag" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch("t", vstr(), @types.Prefix("a")),
        branch("t", vstr(), @types.Prefix("b")),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[DuplicateUnionTag("t")]
    ),
  )
}

// ============================================================
// Map key / fixed list
// ============================================================

///|
test "map key not primitive (structural key)" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(Map(schema_type(List(vstr())), vstr())),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[MapKeyNotPrimitive]
    ),
  )
}

///|
test "map key not primitive (self-recursive ref chain)" {
  let g : SchemaGraph = {
    defs: [def("a", schema_type(Ref("a")))],
    root: schema_type(Map(schema_type(Ref("a")), vstr())),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[MapKeyNotPrimitive]
    ),
  )
}

///|
test "fixed list zero length" {
  let g : SchemaGraph = { defs: [], root: schema_type(FixedList(vstr(), 0)), }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[FixedListZeroLength]
    ),
  )
}

// ============================================================
// Scalar restriction ranges
// ============================================================

///|
test "text length range inverted" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Text({
        languages: None,
        min_length: Some(5U),
        max_length: Some(2U),
        regex: None,
      }),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[TextLengthRangeInverted]
    ),
  )
}

///|
test "binary byte range inverted" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Binary({ mime_types: None, min_bytes: Some(5U), max_bytes: Some(2U), }),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[BinaryByteRangeInverted]
    ),
  )
}

// ============================================================
// Nullable nesting
// ============================================================

///|
test "nullable nesting option of option" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(Option(schema_type(Option(vstr())))),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[NullableNesting(inner="option<_>")]
    ),
  )
}

///|
test "nullable nesting option of ref to nullable" {
  let g : SchemaGraph = {
    defs: [def("a", schema_type(Option(vstr())))],
    root: schema_type(Option(schema_type(Ref("a")))),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[NullableNesting(inner="ref `a`")]
    ),
  )
}

///|
test "nullable nesting option of union with nullable branch" {
  // The nullable (Option) branch body is neither string- nor record-shaped, so
  // the union also reports a shape error — both are collected.
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Option(
        schema_type(
          Union([
            branch("t", schema_type(Option(vstr())), @types.FieldAbsent("x")),
          ]),
        ),
      ),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[
      #|  NullableNesting(inner="union"),
      #|  UnionFieldRuleOnNonRecordBody(tag="t"),
      #|]
    ),
  )
}

// ============================================================
// Quantity unit mismatch
// ============================================================

///|
test "quantity min unit mismatch" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Quantity({
        base_unit: "m",
        allowed_suffixes: [],
        min: Some({ mantissa: 0L, scale: 0, unit: "cm", }),
        max: None,
      }),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[QuantityMinUnitMismatch(base_unit="m", min_unit="cm")]
    ),
  )
}

// ============================================================
// Union discriminator shape checks
// ============================================================

///|
test "union string rule on non-string body" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([branch("t", schema_type(S32(None)), @types.Prefix("a"))]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[UnionStringRuleOnNonStringBody(tag="t")]
    ),
  )
}

///|
test "union field rule on non-record body" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch(
          "t",
          vstr(),
          @types.FieldEquals({ field_name: "x", literal: None, }),
        ),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[UnionFieldRuleOnNonRecordBody(tag="t")]
    ),
  )
}

///|
test "union field rule missing field" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch(
          "t",
          schema_type(Record([field("y", vstr())])),
          @types.FieldEquals({ field_name: "x", literal: None, }),
        ),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[UnionFieldRuleMissingField(tag="t", field_name="x")]
    ),
  )
}

///|
test "union field-equals literal on non-string field" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch(
          "t",
          schema_type(Record([field("x", schema_type(S32(None)))])),
          @types.FieldEquals({ field_name: "x", literal: Some("v"), }),
        ),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[UnionFieldEqualsLiteralOnNonStringField(tag="t", field_name="x")]
    ),
  )
}

///|
test "union unsatisfiable field absent" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch(
          "t",
          schema_type(Record([field("x", vstr())])),
          @types.FieldAbsent("x"),
        ),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[UnionUnsatisfiableFieldAbsent(tag="t", field_name="x")]
    ),
  )
}

///|
test "union empty regex" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(Union([branch("t", vstr(), @types.Regex(""))])),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[InvalidRegex(tag="t", regex="", message="regex must be non-empty")]
    ),
  )
}

// ============================================================
// Union pairwise ambiguity
// ============================================================

///|
test "union ambiguous discriminators (prefix overlap)" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch("a", vstr(), @types.Prefix("ab")),
        branch("b", vstr(), @types.Prefix("a")),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[
      #|  UnionAmbiguousDiscriminators(
      #|    tag_a="a",
      #|    tag_b="b",
      #|    reason="prefix `ab` and prefix `a` overlap",
      #|  ),
      #|]
    ),
  )
}

// ============================================================
// All errors collected, in discovery order
// ============================================================

///|
test "multiple errors collected in discovery order" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Record([field("x", schema_type(Ref("missing"))), field("x", vstr())]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[DanglingRef("missing"), DuplicateFieldName("x")]
    ),
  )
}

///|
fn rec1(name : String, body : SchemaType) -> SchemaType {
  schema_type(Record([field(name, body)]))
}

// ============================================================
// Pairwise discriminator ambiguity — full matrix
// ============================================================

///|
test "ambiguity: suffix overlap" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch("a", vstr(), @types.Suffix("ing")),
        branch("b", vstr(), @types.Suffix("ng")),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[
      #|  UnionAmbiguousDiscriminators(
      #|    tag_a="a",
      #|    tag_b="b",
      #|    reason="suffix `ing` and suffix `ng` overlap",
      #|  ),
      #|]
    ),
  )
}

///|
test "ambiguity: empty contains (same constructor)" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch("a", vstr(), @types.Contains("")),
        branch("b", vstr(), @types.Contains("x")),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[
      #|  UnionAmbiguousDiscriminators(
      #|    tag_a="a",
      #|    tag_b="b",
      #|    reason="contains `` and contains `x` overlap",
      #|  ),
      #|]
    ),
  )
}

///|
test "ambiguity: equal regex" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch("a", vstr(), @types.Regex("x")),
        branch("b", vstr(), @types.Regex("x")),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[
      #|  UnionAmbiguousDiscriminators(
      #|    tag_a="a",
      #|    tag_b="b",
      #|    reason="both branches share regex `x`",
      #|  ),
      #|]
    ),
  )
}

///|
test "ambiguity: field-equals same field without literal" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch(
          "a",
          rec1("k", vstr()),
          @types.FieldEquals({ field_name: "k", literal: None, }),
        ),
        branch(
          "b",
          rec1("k", vstr()),
          @types.FieldEquals({ field_name: "k", literal: None, }),
        ),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[
      #|  UnionAmbiguousDiscriminators(
      #|    tag_a="a",
      #|    tag_b="b",
      #|    reason="field-equals on `k` without literal overlaps another field-equals on the same field",
      #|  ),
      #|]
    ),
  )
}

///|
test "ambiguity: field-equals same literal" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch(
          "a",
          rec1("k", vstr()),
          @types.FieldEquals({ field_name: "k", literal: Some("v"), }),
        ),
        branch(
          "b",
          rec1("k", vstr()),
          @types.FieldEquals({ field_name: "k", literal: Some("v"), }),
        ),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[
      #|  UnionAmbiguousDiscriminators(
      #|    tag_a="a",
      #|    tag_b="b",
      #|    reason="two field-equals on `k` share literal `v`",
      #|  ),
      #|]
    ),
  )
}

///|
test "ambiguity: field-absent same field" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch("a", rec1("y", vstr()), @types.FieldAbsent("x")),
        branch("b", rec1("y", vstr()), @types.FieldAbsent("x")),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[
      #|  UnionAmbiguousDiscriminators(
      #|    tag_a="a",
      #|    tag_b="b",
      #|    reason="field-absent on `x` and `x` can match the same object",
      #|  ),
      #|]
    ),
  )
}

///|
test "ambiguity: mixed empty prefix vs suffix (fallthrough)" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch("a", vstr(), @types.Prefix("")),
        branch("b", vstr(), @types.Suffix("")),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[
      #|  UnionAmbiguousDiscriminators(
      #|    tag_a="a",
      #|    tag_b="b",
      #|    reason="prefix `` and suffix `` overlap",
      #|  ),
      #|]
    ),
  )
}

///|
test "ambiguity: mixed empty suffix vs contains (fallthrough)" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch("a", vstr(), @types.Suffix("")),
        branch("b", vstr(), @types.Contains("")),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[
      #|  UnionAmbiguousDiscriminators(
      #|    tag_a="a",
      #|    tag_b="b",
      #|    reason="suffix `` and contains `` overlap",
      #|  ),
      #|]
    ),
  )
}

///|
test "ambiguity: mixed empty contains vs regex (fallthrough)" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch("a", vstr(), @types.Contains("")),
        branch("b", vstr(), @types.Regex("x")),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[]
    ),
  )
}

///|
test "no ambiguity: distinct non-empty rules of different kinds" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch("a", vstr(), @types.Prefix("p")),
        branch(
          "b",
          rec1("k", vstr()),
          @types.FieldEquals({ field_name: "k", literal: Some("v"), }),
        ),
      ]),
    ),
  }
  debug_inspect(validate_graph(g).length(), content="0")
}

///|
fn field_equals_rule(
  field_name : String,
  literal : String?,
) -> @types.DiscriminatorRule {
  @types.FieldEquals({ field_name, literal, })
}

///|
test "union classifier integration rejects only Reject" {
  let graph_for = (left, right) => {
    (
      {
        defs: [],
        root: schema_type(
          Union([branch("a", vstr(), left), branch("b", vstr(), right)]),
        ),
      } : SchemaGraph)
  }
  assert_true(
    validate_graph(graph_for(@types.Prefix("a"), @types.Suffix("b"))).length() >
    0,
  )
  assert_eq(
    validate_graph(graph_for(@types.Prefix("a"), @types.Prefix("b"))).length(),
    0,
  )
  assert_eq(
    validate_graph(graph_for(@types.Regex("a.*"), @types.Regex(".*a"))).length(),
    0,
  )
}

///|
test "text is not a union string discriminator body" {
  let text = schema_type(
    Text({ languages: None, min_length: None, max_length: None, regex: None, }),
  )
  let body_graph : SchemaGraph = {
    defs: [],
    root: schema_type(Union([branch("t", text, @types.Prefix("a"))])),
  }
  let field_graph : SchemaGraph = {
    defs: [],
    root: schema_type(
      Union([
        branch("t", rec1("kind", text), field_equals_rule("kind", Some("a"))),
      ]),
    ),
  }
  debug_inspect(
    validate_graph(body_graph),
    content=(
      #|[UnionStringRuleOnNonStringBody(tag="t")]
    ),
  )
  debug_inspect(
    validate_graph(field_graph),
    content=(
      #|[UnionFieldEqualsLiteralOnNonStringField(tag="t", field_name="kind")]
    ),
  )
}

// ============================================================
// Resolver edge cases
// ============================================================

///|
test "map key primitive through a multi-ref chain passes" {
  let g : SchemaGraph = {
    defs: [def("a", schema_type(Ref("b"))), def("b", vstr())],
    root: schema_type(Map(schema_type(Ref("a")), vstr())),
  }
  debug_inspect(validate_graph(g).length(), content="0")
}

///|
test "dangling map key reports both not-primitive and dangling" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(Map(schema_type(Ref("missing")), vstr())),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[MapKeyNotPrimitive, DanglingRef("missing")]
    ),
  )
}

///|
test "option of cyclic non-nullable ref is well-formed (no hang, no false nullable)" {
  // `a` is a record that references itself — recursive but NOT nullable.
  let g : SchemaGraph = {
    defs: [def("a", rec1("self", schema_type(Ref("a"))))],
    root: schema_type(Option(schema_type(Ref("a")))),
  }
  debug_inspect(validate_graph(g).length(), content="0")
}

///|
test "resolved_shape through refs (string + record) is well-formed" {
  let g : SchemaGraph = {
    defs: [def("s", vstr()), def("rec", rec1("k", vstr()))],
    root: schema_type(
      Union([
        branch("a", schema_type(Ref("s")), @types.Prefix("p")),
        branch(
          "b",
          schema_type(Ref("rec")),
          @types.FieldEquals({ field_name: "k", literal: None, }),
        ),
      ]),
    ),
  }
  debug_inspect(validate_graph(g).length(), content="0")
}

// ============================================================
// Quantity max unit mismatch
// ============================================================

///|
test "quantity max unit mismatch" {
  let g : SchemaGraph = {
    defs: [],
    root: schema_type(
      Quantity({
        base_unit: "m",
        allowed_suffixes: [],
        min: None,
        max: Some({ mantissa: 0L, scale: 0, unit: "km", }),
      }),
    ),
  }
  debug_inspect(
    validate_graph(g),
    content=(
      #|[QuantityMaxUnitMismatch(base_unit="m", max_unit="km")]
    ),
  )
}

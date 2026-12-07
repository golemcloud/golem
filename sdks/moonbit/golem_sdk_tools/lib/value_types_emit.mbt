// Emission of `@schema.IntoSchema` + `@schema.FromSchema` impls for
// `#derive.golem_schema` value types (records, simple enums, variant enums),
// targeting the recursive schema model (`golem:core/types@2.0.0`).
//
// The generated code mirrors the hand-written, compiling golden in
// `golem_sdk/schema/records_test.mbt`, `@`-qualified for the user's package
// (`@schema` = `golem_sdk/schema`, `@model` = `golem_sdk/schema_model`).
//
// Like `config_emit.mbt`, code is built as a MoonBit-source string and parsed
// back into `@syntax.Impl` AST via `@parser.parse_string`, then handed to the
// formatter — far simpler and more maintainable than hand-building AST.

///|
/// Generates `IntoSchema` (`type_id`/`register_in`/`to_value`) and `FromSchema`
/// (`from_value`) impls for all parsed value types.
pub fn generate_value_type_impls(
  types : Array[ValueTypeInfo],
  type_id_prefix~ : String = "",
) -> @list.List[@syntax.Impl] {
  let buf = StringBuilder()
  for t in types {
    // Default `type_id()` is the package-qualified dotted MoonBit type name
    // (the stable identity used for Refs / def dedup / agent-graph merge). The
    // prefix is the package path with `/` -> `.`; empty in unit tests.
    let id_base = if type_id_prefix.is_empty() {
      t.name
    } else {
      type_id_prefix + "." + t.name
    }
    match t.kind {
      Record(fields) => emit_record_impls(buf, t.name, id_base, fields)
      SimpleEnum(cases) =>
        emit_simple_enum_impls(buf, t.name, id_base, cases, t.inline)
      VariantEnum(cases) => emit_variant_impls(buf, t.name, id_base, cases)
      UnionEnum(cases, rules) =>
        emit_variant_impls(buf, t.name, id_base, cases, rules~)
    }
  }
  let source = buf.to_string()
  if source.is_empty() {
    return @list.List([])
  }
  parse_generated_impls(source, "value types")
}

///|
/// Escapes a MoonBit string literal body (backslash, quote, newline).
fn escape_string_lit(s : String) -> String {
  let buf = StringBuilder()
  for ch in s {
    match ch {
      '\\' => buf.write_string("\\\\")
      '"' => buf.write_string("\\\"")
      '\n' => buf.write_string("\\n")
      '\r' => buf.write_string("\\r")
      '\t' => buf.write_string("\\t")
      _ => buf.write_char(ch)
    }
  }
  buf.to_string()
}

///|
/// Emits a `@schema.register_in_with(b, (@schema.TypeTag::{} : @schema.TypeTag[T]))`
/// expression that registers (and refers to) the schema of type `T`.
fn register_in_with_expr(type_str : String) -> String {
  "@schema.register_in_with(b, (@schema.TypeTag::{  } : @schema.TypeTag[\{type_str}]))"
}

// ============================================================
// Records
// ============================================================

///|
fn emit_record_impls(
  buf : StringBuilder,
  name : String,
  id_base : String,
  fields : Array[(String, ParamType)],
) -> Unit {
  let id = escape_string_lit(id_base)
  // type_id
  buf.write_string("///|\n")
  buf.write_string("pub impl @schema.IntoSchema for \{name} with type_id() {\n")
  buf.write_string("  \"\{id}\"\n}\n\n")
  // register_in
  buf.write_string("///|\n")
  buf.write_string(
    "pub impl @schema.IntoSchema for \{name} with register_in(b) {\n",
  )
  buf.write_string("  b.register(\n    \"\{id}\",\n")
  buf.write_string("    () => @model.schema_type(Record([\n")
  for field in fields {
    let (fname, pt) = field
    let ts = param_type_to_type_string(pt)
    buf.write_string(
      "      @model.field(\"\{escape_string_lit(fname)}\", \{register_in_with_expr(ts)}),\n",
    )
  }
  buf.write_string(
    "    ])),\n    Some(\"\{escape_string_lit(name)}\"),\n  )\n}\n\n",
  )
  // to_value
  buf.write_string("///|\n")
  buf.write_string(
    "pub impl @schema.IntoSchema for \{name} with to_value(self) {\n",
  )
  buf.write_string("  Record([\n")
  for field in fields {
    buf.write_string("    @schema.to_value_as(self.\{field.0}),\n")
  }
  buf.write_string("  ])\n}\n\n")
  // from_value
  buf.write_string("///|\n")
  buf.write_string(
    "pub impl @schema.FromSchema for \{name} with from_value(v) {\n",
  )
  buf.write_string("  let fields = @schema.expect_record(v, \"\{id}\")\n")
  for i, field in fields {
    let (fname, pt) = field
    let ts = param_type_to_type_string(pt)
    buf.write_string(
      "  let \{fname} : \{ts} = @schema.from_value_as(@schema.record_field(fields, \{i}, \"\{id}\"))\n",
    )
  }
  let field_names = fields.map(fn(f) { f.0 }).join(", ")
  let record = if fields.is_empty() {
    "\{name}::{ }"
  } else {
    "{ \{field_names} }"
  }
  buf.write_string("  \{record}\n}\n\n")
  buf.write_string("///|\n")
  buf.write_string(
    "pub impl @schema.IntoWire for \{name} with append_wire(self, encoder) {\n",
  )
  buf.write_string("  let fields = [\n")
  for field in fields {
    buf.write_string(
      "    @schema.IntoWire::append_wire(self.\{field.0}, encoder),\n",
    )
  }
  buf.write_string(
    "  ]\n  encoder.push(@types.SchemaValueNode::RecordValue(fields))\n}\n\n",
  )
  buf.write_string(
    "///|\npub impl @schema.IntoWire for \{name} with release_wire(self, releaser) {\n",
  )
  for field in fields {
    buf.write_string(
      "  @schema.IntoWire::release_wire(self.\{field.0}, releaser)\n",
    )
  }
  buf.write_string("}\n\n")
  buf.write_string("///|\n")
  buf.write_string(
    "pub impl @schema.FromWire for \{name} with read_wire(tree, index) {\n",
  )
  buf.write_string(
    "  let fields = @schema.wire_record(tree, index, \{fields.length()}, \"\{id}\")\n",
  )
  for i, field in fields {
    let (fname, pt) = field
    let ts = param_type_to_type_string(pt)
    buf.write_string(
      "  let \{fname} : \{ts} = @schema.FromWire::read_wire(tree, fields[\{i}])\n",
    )
  }
  buf.write_string("  \{record}\n}\n\n")
  buf.write_string(
    "///|\npub impl @schema.WireSchema for \{name} with append_wire_type(encoder) {\n",
  )
  buf.write_string(
    "  encoder.named(\"\{id}\", () => encoder.push(@types.SchemaTypeBody::RecordType([\n",
  )
  for field in fields {
    let (fname, pt) = field
    let ts = param_type_to_type_string(pt)
    buf.write_string(
      "    { name: \"\{escape_string_lit(fname)}\", body: @schema.append_wire_type_with(encoder, (@schema.TypeTag::{  } : @schema.TypeTag[\{ts}])), metadata: @schema.empty_wire_metadata() },\n",
    )
  }
  buf.write_string("  ])), name=Some(\"\{escape_string_lit(name)}\"))\n}\n\n")
}

// ============================================================
// Simple enums
// ============================================================

///|
fn emit_simple_enum_impls(
  buf : StringBuilder,
  name : String,
  id_base : String,
  cases : Array[ValueCase],
  inline : Bool,
) -> Unit {
  let id = escape_string_lit(id_base)
  let count = cases.length()
  // type_id
  buf.write_string("///|\n")
  buf.write_string("pub impl @schema.IntoSchema for \{name} with type_id() {\n")
  buf.write_string("  \"\{id}\"\n}\n\n")
  // register_in
  let case_lits = cases
    .map(fn(c) { "\"\{escape_string_lit(c.name)}\"" })
    .join(", ")
  buf.write_string("///|\n")
  buf.write_string(
    "pub impl @schema.IntoSchema for \{name} with register_in(b) {\n",
  )
  if inline {
    buf.write_string(
      "  ignore(b)\n  @model.schema_type(Enum([\{case_lits}]))\n}\n\n",
    )
  } else {
    buf.write_string(
      "  b.register(\"\{id}\", () => @model.schema_type(Enum([\{case_lits}])), Some(\"\{escape_string_lit(name)}\"))\n}\n\n",
    )
  }
  // to_value
  buf.write_string("///|\n")
  buf.write_string(
    "pub impl @schema.IntoSchema for \{name} with to_value(self) {\n",
  )
  buf.write_string("  match self {\n")
  for i, c in cases {
    buf.write_string("    \{c.source_name} => Enum(\{i})\n")
  }
  buf.write_string("  }\n}\n\n")
  // from_value
  buf.write_string("///|\n")
  buf.write_string(
    "pub impl @schema.FromSchema for \{name} with from_value(v) {\n",
  )
  buf.write_string("  let case = @schema.expect_enum(v, \"\{id}\")\n")
  buf.write_string("  @schema.check_case_index(case, \{count}, \"\{id}\")\n")
  buf.write_string("  match case {\n")
  for i, c in cases {
    buf.write_string("    \{i} => \{c.source_name}\n")
  }
  emit_unreachable_arm(buf, "unreachable enum case for \{id}")
  buf.write_string("  }\n}\n\n")
  buf.write_string(
    "///|\npub impl @schema.IntoWire for \{name} with append_wire(self, encoder) {\n  let case : UInt = match self {\n",
  )
  for i, c in cases {
    buf.write_string("    \{c.source_name} => \{i}U\n")
  }
  buf.write_string(
    "  }\n  encoder.push(@types.SchemaValueNode::EnumValue(case))\n}\n\n",
  )
  buf.write_string(
    "///|\npub impl @schema.FromWire for \{name} with read_wire(tree, index) {\n  let case = match @schema.wire_node(tree, index) {\n    @types.SchemaValueNode::EnumValue(case) => case\n    _ => { let error = @schema.WireError::Invalid(\"\{id}: expected enum value\"); raise error }\n  }\n  match case {\n",
  )
  for i, c in cases {
    buf.write_string("    \{i} => \{c.source_name}\n")
  }
  buf.write_string(
    "    _ => { let error = @schema.WireError::Invalid(\"\{id}: enum case out of range\"); raise error }\n  }\n}\n\n",
  )
  if inline {
    buf.write_string(
      "///|\npub impl @schema.WireSchema for \{name} with append_wire_type(encoder) {\n  encoder.push(@types.SchemaTypeBody::EnumType([\{case_lits}]))\n}\n\n",
    )
  } else {
    buf.write_string(
      "///|\npub impl @schema.WireSchema for \{name} with append_wire_type(encoder) {\n  encoder.named(\"\{id}\", () => encoder.push(@types.SchemaTypeBody::EnumType([\{case_lits}])), name=Some(\"\{escape_string_lit(name)}\"))\n}\n\n",
    )
  }
}

///|
/// Emits the unreachable `_` match arm for a `from_value` decoder. Bind-then-
/// raise (rather than `_ => raise <long-expr>`) keeps the formatter from
/// breaking `raise` onto its own line, which the MoonBit parser rejects.
fn emit_unreachable_arm(buf : StringBuilder, message : String) -> Unit {
  buf.write_string("    _ => {\n")
  buf.write_string(
    "      let err = @schema.FromSchemaError::custom(\"\{message}\")\n",
  )
  buf.write_string("      raise err\n")
  buf.write_string("    }\n")
}

// ============================================================
// Variant enums
// ============================================================

///|
/// The payload schema type-string for a variant case, or `None` for a unit
/// case. A multi-field payload (labelled or positional) is encoded as a tuple.
fn variant_payload_type_string(payload : VariantPayload) -> String? {
  match payload {
    None => Option::None
    Single(pt) => Some(param_type_to_type_string(pt))
    Multi(fields, _) => {
      let parts = fields.map(fn(f) { param_type_to_type_string(f.1) })
      Some("(" + parts.join(", ") + ")")
    }
  }
}

///|
fn emit_variant_impls(
  buf : StringBuilder,
  name : String,
  id_base : String,
  cases : Array[(ValueCase, VariantPayload)],
  rules~ : Array[(String, String, String?)] = [],
) -> Unit {
  let id = escape_string_lit(id_base)
  let count = cases.length()
  let union = !rules.is_empty()
  // type_id
  buf.write_string("///|\n")
  buf.write_string("pub impl @schema.IntoSchema for \{name} with type_id() {\n")
  buf.write_string("  \"\{id}\"\n}\n\n")
  // register_in
  buf.write_string("///|\n")
  buf.write_string(
    "pub impl @schema.IntoSchema for \{name} with register_in(b) {\n",
  )
  buf.write_string("  b.register(\n    \"\{id}\",\n")
  buf.write_string(
    if union {
      "    () => @model.schema_type(Union([\n"
    } else {
      "    () => @model.schema_type(Variant([\n"
    },
  )
  for i, case in cases {
    let (case_info, payload) = case
    let cl = escape_string_lit(case_info.name)
    let body = variant_payload_schema(payload, wire=false)
    if union {
      buf.write_string(
        "      { tag: \"\{cl}\", body: \{body.unwrap()}, discriminator: \{union_rule_expr(rules[i])}, metadata: @model.empty_metadata() },\n",
      )
    } else {
      match body {
        None => buf.write_string("      @model.variant_case(\"\{cl}\"),\n")
        Some(expr) =>
          buf.write_string(
            "      @model.variant_case(\"\{cl}\", payload=\{expr}),\n",
          )
      }
    }
  }
  buf.write_string(
    "    ])),\n    Some(\"\{escape_string_lit(name)}\"),\n  )\n}\n\n",
  )
  // to_value
  buf.write_string("///|\n")
  buf.write_string(
    "pub impl @schema.IntoSchema for \{name} with to_value(self) {\n",
  )
  buf.write_string("  match self {\n")
  for i, case in cases {
    let (case_info, payload) = case
    let cname = case_info.source_name
    match payload {
      None => buf.write_string("    \{cname} => Variant(\{i}, None)\n")
      Single(_) =>
        buf.write_string(
          if union {
            "    \{cname}(field0) => Union(\"\{escape_string_lit(case_info.name)}\", @schema.to_value_as(field0))\n"
          } else {
            "    \{cname}(field0) => Variant(\{i}, Some(@schema.to_value_as(field0)))\n"
          },
        )
      Multi(fields, labelled) => {
        let (pat, tuple) = variant_match_binding(cname, fields, labelled)
        let body = if labelled {
          "Record([" +
          fields.map(f => "@schema.to_value_as(\{f.0})").join(", ") +
          "])"
        } else {
          "@schema.to_value_as(\{tuple})"
        }
        buf.write_string(
          if union {
            "    \{pat} => Union(\"\{escape_string_lit(case_info.name)}\", \{body})\n"
          } else {
            "    \{pat} => Variant(\{i}, Some(\{body}))\n"
          },
        )
      }
    }
  }
  buf.write_string("  }\n}\n\n")
  // from_value
  buf.write_string("///|\n")
  buf.write_string(
    "pub impl @schema.FromSchema for \{name} with from_value(v) {\n",
  )
  if union {
    buf.write_string(
      "  let (case, body) = @schema.expect_union(v, \"\{id}\")\n  let payload = Some(body)\n",
    )
  } else {
    buf.write_string(
      "  let (case, payload) = @schema.expect_variant(v, \"\{id}\")\n",
    )
    buf.write_string("  @schema.check_case_index(case, \{count}, \"\{id}\")\n")
  }
  buf.write_string("  match case {\n")
  for i, case in cases {
    let (case_info, payload) = case
    let cname = case_info.source_name
    let cl = escape_string_lit(case_info.name)
    let selector = if union { "\"\{cl}\"" } else { i.to_string() }
    match payload {
      None => {
        buf.write_string("    \{selector} => {\n")
        buf.write_string(
          "      @schema.expect_no_variant_payload(payload, \"\{id}.\{cl}\")\n",
        )
        buf.write_string("      \{cname}\n    }\n")
      }
      Single(pt) => {
        let ts = param_type_to_type_string(pt)
        buf.write_string("    \{selector} => {\n")
        buf.write_string(
          "      let p : \{ts} = @schema.from_value_as(@schema.expect_variant_payload(payload, \"\{id}.\{cl}\"))\n",
        )
        buf.write_string("      \{cname}(p)\n    }\n")
      }
      Multi(fields, labelled) => {
        let parts = fields.map(fn(f) { param_type_to_type_string(f.1) })
        let tuple_ty = "(" + parts.join(", ") + ")"
        let locals = fields.map(fn(f) { f.0 }).join(", ")
        let ctor = variant_ctor_call(cname, fields, labelled)
        buf.write_string("    \{selector} => {\n")
        if labelled {
          buf.write_string(
            "      let fields = @schema.expect_record(@schema.expect_variant_payload(payload, \"\{id}.\{cl}\"), \"\{id}.\{cl}\")\n",
          )
          for j, f in fields {
            buf.write_string(
              "      let \{f.0} : \{param_type_to_type_string(f.1)} = @schema.from_value_as(@schema.record_field(fields, \{j}, \"\{id}.\{cl}\"))\n",
            )
          }
        } else {
          buf.write_string(
            "      let (\{locals}) : \{tuple_ty} = @schema.from_value_as(@schema.expect_variant_payload(payload, \"\{id}.\{cl}\"))\n",
          )
        }
        buf.write_string("      \{ctor}\n    }\n")
      }
    }
  }
  emit_unreachable_arm(buf, "unreachable variant case for \{id}")
  buf.write_string("  }\n}\n\n")
  emit_wire_variant_impls(buf, name, id, cases, rules~)
}

///|
fn emit_wire_variant_impls(
  buf : StringBuilder,
  name : String,
  id : String,
  cases : Array[(ValueCase, VariantPayload)],
  rules~ : Array[(String, String, String?)] = [],
) -> Unit {
  let count = cases.length()
  let union = !rules.is_empty()
  buf.write_string(
    "///|\npub impl @schema.IntoWire for \{name} with append_wire(self, encoder) {\n  let value = match self {\n",
  )
  for i, case in cases {
    let (case_info, payload) = case
    let cname = case_info.source_name
    match payload {
      None =>
        buf.write_string(
          "    \{cname} => @types.VariantValuePayload::{ case: \{i}U, payload: None }\n",
        )
      Single(_) =>
        buf.write_string(
          if union {
            "    \{cname}(field0) => @types.UnionValuePayload::{ tag: \"\{escape_string_lit(case_info.name)}\", body: @schema.IntoWire::append_wire(field0, encoder) }\n"
          } else {
            "    \{cname}(field0) => @types.VariantValuePayload::{ case: \{i}U, payload: Some(@schema.IntoWire::append_wire(field0, encoder)) }\n"
          },
        )
      Multi(fields, labelled) => {
        let (pat, tuple) = variant_match_binding(cname, fields, labelled)
        let body = if labelled {
          "encoder.push(@types.SchemaValueNode::RecordValue([" +
          fields
          .map(f => "@schema.IntoWire::append_wire(\{f.0}, encoder)")
          .join(", ") +
          "]))"
        } else {
          "@schema.IntoWire::append_wire(\{tuple}, encoder)"
        }
        buf.write_string(
          if union {
            "    \{pat} => @types.UnionValuePayload::{ tag: \"\{escape_string_lit(case_info.name)}\", body: \{body} }\n"
          } else {
            "    \{pat} => @types.VariantValuePayload::{ case: \{i}U, payload: Some(\{body}) }\n"
          },
        )
      }
    }
  }
  buf.write_string(
    if union {
      "  }\n  encoder.push(@types.SchemaValueNode::UnionValue(value))\n}\n\n"
    } else {
      "  }\n  encoder.push(@types.SchemaValueNode::VariantValue(value))\n}\n\n"
    },
  )
  buf.write_string(
    "///|\npub impl @schema.IntoWire for \{name} with release_wire(self, releaser) {\n  match self {\n",
  )
  for case in cases {
    let (case_info, payload) = case
    let cname = case_info.source_name
    match payload {
      None => buf.write_string("    \{cname} => ()\n")
      Single(_) =>
        buf.write_string(
          "    \{cname}(field0) => @schema.IntoWire::release_wire(field0, releaser)\n",
        )
      Multi(fields, labelled) => {
        let (pat, tuple) = variant_match_binding(cname, fields, labelled)
        buf.write_string(
          "    \{pat} => @schema.IntoWire::release_wire(\{tuple}, releaser)\n",
        )
      }
    }
  }
  buf.write_string("  }\n}\n\n")
  buf.write_string(
    "///|\npub impl @schema.FromWire for \{name} with read_wire(tree, index) {\n",
  )
  if union {
    buf.write_string(
      "  let value = @schema.wire_union(tree, index)\n  let payload = Some(value.body)\n  match value.tag {\n",
    )
  } else {
    buf.write_string(
      "  let value = @schema.wire_variant(tree, index, \{count}, \"\{id}\")\n  let payload = value.payload\n  match value.case {\n",
    )
  }
  for i, case in cases {
    let (case_info, payload) = case
    let cname = case_info.source_name
    let selector = if union {
      "\"\{escape_string_lit(case_info.name)}\""
    } else {
      i.to_string()
    }
    match payload {
      None =>
        buf.write_string(
          "    \{selector} => { @schema.wire_no_payload(payload); \{cname} }\n",
        )
      Single(_) =>
        buf.write_string(
          "    \{selector} => \{cname}(@schema.FromWire::read_wire(tree, @schema.wire_payload(payload)))\n",
        )
      Multi(fields, labelled) => {
        let ts = "(" +
          fields.map(fn(f) { param_type_to_type_string(f.1) }).join(", ") +
          ")"
        let locals = fields.map(fn(f) { f.0 }).join(", ")
        let ctor = variant_ctor_call(cname, fields, labelled)
        buf.write_string("    \{selector} => {\n")
        if labelled {
          buf.write_string(
            "      let fields = @schema.wire_record(tree, @schema.wire_payload(payload), \{fields.length()}, \"\{id}\")\n",
          )
          for j, f in fields {
            buf.write_string(
              "      let \{f.0} : \{param_type_to_type_string(f.1)} = @schema.FromWire::read_wire(tree, fields[\{j}])\n",
            )
          }
        } else {
          buf.write_string(
            "      let (\{locals}) : \{ts} = @schema.FromWire::read_wire(tree, @schema.wire_payload(payload))\n",
          )
        }
        buf.write_string("      \{ctor}\n    }\n")
      }
    }
  }
  buf.write_string(
    "    _ => { let error = @schema.WireError::Invalid(\"\{id}: variant case out of range\"); raise error }\n  }\n}\n\n",
  )
  let opener = if union { "UnionType({ branches: [" } else { "VariantType([" }
  buf.write_string(
    "///|\npub impl @schema.WireSchema for \{name} with append_wire_type(encoder) {\n  encoder.named(\"\{id}\", () => encoder.push(@types.SchemaTypeBody::\{opener}\n",
  )
  for i, case in cases {
    let (case_info, payload) = case
    match variant_payload_schema(payload, wire=true) {
      None =>
        buf.write_string(
          "    { name: \"\{escape_string_lit(case_info.name)}\", payload: None, metadata: @schema.empty_wire_metadata() },\n",
        )
      Some(expr) =>
        buf.write_string(
          if union {
            "    { tag: \"\{escape_string_lit(case_info.name)}\", body: \{expr}, discriminator: \{union_rule_expr(rules[i])}, metadata: @schema.empty_wire_metadata() },\n"
          } else {
            "    { name: \"\{escape_string_lit(case_info.name)}\", payload: Some(\{expr}), metadata: @schema.empty_wire_metadata() },\n"
          },
        )
    }
  }
  let closer = if union { "] }" } else { "]" }
  buf.write_string(
    "  \{closer})), name=Some(\"\{escape_string_lit(name)}\"))\n}\n\n",
  )
}

///|
fn union_rule_expr(rule : (String, String, String?)) -> String {
  let (kind, value, literal) = rule
  let value = "\"\{escape_string_lit(value)}\""
  let body = match kind {
    "prefix" => "Prefix(\{value})"
    "suffix" => "Suffix(\{value})"
    "contains" => "Contains(\{value})"
    "regex" => "Regex(\{value})"
    "field_absent" => "FieldAbsent(\{value})"
    _ => {
      let literal = match literal {
        Some(s) => "Some(\"\{escape_string_lit(s)}\")"
        None => "None"
      }
      "FieldEquals({ field_name: \{value}, literal: \{literal} })"
    }
  }
  "@types.DiscriminatorRule::" + body
}

///|
fn variant_payload_schema(payload : VariantPayload, wire~ : Bool) -> String? {
  match payload {
    Multi(fields, true) => {
      let fields = fields
        .map(f => {
          let ts = param_type_to_type_string(f.1)
          if wire {
            "{ name: \"\{escape_string_lit(f.0)}\", body: @schema.append_wire_type_with(encoder, (@schema.TypeTag::{ } : @schema.TypeTag[\{ts}])), metadata: @schema.empty_wire_metadata() }"
          } else {
            "@model.field(\"\{escape_string_lit(f.0)}\", \{register_in_with_expr(ts)})"
          }
        })
        .join(", ")
      Some(
        if wire {
          "encoder.push(@types.RecordType([\{fields}]))"
        } else {
          "@model.schema_type(Record([\{fields}]))"
        },
      )
    }
    other =>
      variant_payload_type_string(other).map(ts => {
        if wire {
          "@schema.append_wire_type_with(encoder, (@schema.TypeTag::{ } : @schema.TypeTag[\{ts}]))"
        } else {
          register_in_with_expr(ts)
        }
      })
  }
}

///|
/// Builds the match pattern + tuple expression for a multi-field variant case in
/// `to_value`. Labelled fields use punned patterns (`X(a~, b~)`); positional
/// fields bind by name (`X(field0, field1)`). Both produce the same tuple value.
fn variant_match_binding(
  cname : String,
  fields : Array[(String, ParamType)],
  labelled : Bool,
) -> (String, String) {
  let names = fields.map(fn(f) { f.0 })
  let tuple = "(" + names.join(", ") + ")"
  let pat = if labelled {
    let bindings = names.map(fn(n) { "\{n}~" }).join(", ")
    "\{cname}(\{bindings})"
  } else {
    "\{cname}(" + names.join(", ") + ")"
  }
  (pat, tuple)
}

///|
/// Builds the constructor call for a multi-field variant case in `from_value`.
fn variant_ctor_call(
  cname : String,
  fields : Array[(String, ParamType)],
  labelled : Bool,
) -> String {
  let names = fields.map(fn(f) { f.0 })
  if labelled {
    let bindings = names.map(fn(n) { "\{n}~" }).join(", ")
    "\{cname}(\{bindings})"
  } else {
    "\{cname}(" + names.join(", ") + ")"
  }
}

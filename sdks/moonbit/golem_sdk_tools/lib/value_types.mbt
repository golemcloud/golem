///|
/// Represents the payload of an enum variant: no payload, single type, or multiple named fields.
#derive(Debug, Eq)
pub(all) enum VariantPayload {
  None
  Single(ParamType)
  Multi(Array[(String, ParamType)], Bool)
}

///|
/// A MoonBit enum constructor and its independently authored schema case name.
#derive(Debug, Eq)
pub(all) struct ValueCase {
  source_name : String
  name : String
}

///|
/// Discriminates between the three supported custom type shapes: record, simple enum, and variant enum.
#derive(Debug, Eq)
pub(all) enum ValueTypeKind {
  Record(Array[(String, ParamType)])
  SimpleEnum(Array[ValueCase])
  VariantEnum(Array[(ValueCase, VariantPayload)])
  UnionEnum(
    Array[(ValueCase, VariantPayload)],
    Array[(String, String, String?)],
  )
}

///|
/// Parsed information about a custom data type annotated with `#derive.golem_schema`.
#derive(Debug, Eq)
pub(all) struct ValueTypeInfo {
  name : String
  kind : ValueTypeKind
  inline : Bool
}

///|
/// Parsed information about a multimodal enum annotated with `#derive.multimodal`.
#derive(Debug)
pub(all) struct MultimodalEnumInfo {
  name : String
  variants : Array[(String, ParamType)]
}

///|
/// Parses `#derive.multimodal` annotated enum types from source files.
pub fn parse_multimodal_enums(
  files : Array[(String, String)],
) -> Array[MultimodalEnumInfo] raise AgentParseError {
  let results : Array[MultimodalEnumInfo] = []
  for pair in files {
    let (_filename, content) = pair
    let (impls, _reports) = @parser.parse_string(content)
    let impl_arr = impls.to_array()
    for impl_ in impl_arr {
      match impl_ {
        TopTypeDef(type_decl) => {
          let mut is_multimodal = false
          let attr_arr = type_decl.attrs.to_array()
          for attr in attr_arr {
            if attr.raw == "#derive.multimodal" {
              is_multimodal = true
            }
          }
          if is_multimodal {
            let name = type_decl.tycon
            match type_decl.components {
              Variant(constrs) => {
                let variants : Array[(String, ParamType)] = []
                let constr_arr = constrs.to_array()
                for constr in constr_arr {
                  let case_name = constr.name.name
                  match constr.args {
                    Some(params) => {
                      let param_arr = params.to_array()
                      if param_arr.length() == 1 {
                        let pt = syntax_type_to_param_type(param_arr[0].ty)
                        variants.push((case_name, pt))
                      } else {
                        raise AgentParseError(
                          "Multimodal enum variant '\{case_name}' must have exactly one payload type",
                        )
                      }
                    }
                    None =>
                      raise AgentParseError(
                        "Multimodal enum variant '\{case_name}' must have a payload type",
                      )
                  }
                }
                results.push({ name, variants, })
              }
              _ =>
                raise AgentParseError(
                  "#derive.multimodal can only be applied to enum types, but '\{name}' is not an enum",
                )
            }
          }
        }
        _ => ()
      }
    }
  }
  results
}

///|
/// Parses `#derive.golem_schema` annotated types from source files.
pub fn parse_value_types(
  files : Array[(String, String)],
) -> Array[ValueTypeInfo] raise AgentParseError {
  let results : Array[ValueTypeInfo] = []
  for pair in files {
    let (_filename, content) = pair
    let (impls, _reports) = @parser.parse_string(content)
    let impl_arr = impls.to_array()
    for impl_ in impl_arr {
      match impl_ {
        TopTypeDef(type_decl) => {
          let mut is_schema = false
          let inline = Ref(false)
          let selected_kind : Ref[String?] = Ref(None)
          let attr_arr = type_decl.attrs.to_array()
          for attr in attr_arr {
            match derive_props(attr, "golem_schema") {
              Some(props) => {
                is_schema = true
                for prop in props {
                  match prop {
                    @attribute.Prop::Labeled("inline", Bool(value)) =>
                      inline.val = value
                    @attribute.Prop::Labeled("kind", String(value)) if selected_kind.val
                      is None => selected_kind.val = Some(value)
                    _ =>
                      raise AgentParseError(
                        "Malformed or unknown #derive.golem_schema property on '\{type_decl.tycon}'",
                      )
                  }
                }
              }
              None => ()
            }
          }
          if is_schema {
            let name = type_decl.tycon
            let kind = parse_type_desc(
              name,
              type_decl.components,
              selected_kind.val,
            )
            if inline.val && kind is Record(_) {
              raise AgentParseError(
                "#derive.golem_schema(inline=true) is only supported on enums",
              )
            }
            if inline.val && (kind is VariantEnum(_) || kind is UnionEnum(_, _)) {
              raise AgentParseError(
                "#derive.golem_schema(inline=true) is only supported on unit-case enums",
              )
            }
            validate_no_multimodal_in_value_kind(name, kind)
            validate_no_live_value_in_value_kind(name, kind)
            results.push({ name, kind, inline: inline.val, })
          }
        }
        _ => ()
      }
    }
  }
  results
}

///|
/// Parses a type description AST node into a `ValueTypeKind` (record, simple enum, or variant enum).
fn parse_type_desc(
  name : String,
  desc : @syntax.TypeDesc,
  selected_kind : String?,
) -> ValueTypeKind raise AgentParseError {
  match desc {
    Record(fields~) => {
      if selected_kind is Some(_) {
        raise AgentParseError("The schema kind can only be selected on an enum")
      }
      let result : Array[(String, ParamType)] = []
      let field_arr = fields.to_array()
      for field in field_arr {
        let field_name = field.name.label
        let field_type = syntax_type_to_param_type(field.ty)
        result.push((field_name, field_type))
      }
      Record(result)
    }
    Variant(constrs) => {
      let cases : Array[(ValueCase, VariantPayload)] = []
      let rules : Array[(String, String, String?)] = []
      let constr_arr = constrs.to_array()
      for constr in constr_arr {
        let source_name = constr.name.name
        let case_name : Ref[String?] = Ref(None)
        for attr in constr.attrs {
          match derive_props(attr, "case") {
            Some(props) => {
              if case_name.val is Some(_) {
                raise AgentParseError(
                  "Duplicate #derive.case on enum case '\{source_name}'",
                )
              }
              for prop in props {
                match prop_string(prop) {
                  Some((None | Some("name"), value)) =>
                    if case_name.val is None {
                      case_name.val = Some(value)
                    } else {
                      raise AgentParseError(
                        "Duplicate schema case name on enum case '\{source_name}'",
                      )
                    }
                  _ =>
                    raise AgentParseError(
                      "Malformed or unknown #derive.case property on enum case '\{source_name}'",
                    )
                }
              }
            }
            None => ()
          }
        }
        let payload = parse_constr_payload(source_name, constr.args)
        let rule : Ref[(String, String, String?)?] = Ref(None)
        for attr in constr.attrs {
          if derive_props(attr, "union_case") is Some(props) {
            let literal : Ref[String?] = Ref(None)
            let selection : Ref[(String, String)?] = Ref(None)
            for prop in props {
              match prop_string(prop) {
                Some((Some("literal"), value)) if literal.val is None =>
                  literal.val = Some(value)
                Some((Some(key), value)) if selection.val is None &&
                  [
                    "prefix", "suffix", "contains", "regex", "field_equals", "field_absent",
                  ].contains(key) => selection.val = Some((key, value))
                _ =>
                  raise AgentParseError(
                    "Malformed #derive.union_case on '\{source_name}'",
                  )
              }
            }
            guard selection.val is Some((key, value)) && rule.val is None else {
              raise AgentParseError(
                "Each Union case requires exactly one discriminator rule",
              )
            }
            if literal.val is Some(_) && key != "field_equals" {
              raise AgentParseError("literal requires field_equals")
            }
            rule.val = Some((key, value, literal.val))
          }
        }
        if selected_kind == Some("union") {
          guard rule.val is Some(value) && !(payload is VariantPayload::None) else {
            raise AgentParseError(
              "Each Union case requires a body and #derive.union_case",
            )
          }
          rules.push(value)
        } else if rule.val is Some(_) {
          raise AgentParseError("#derive.union_case requires kind=\"union\"")
        }
        cases.push(
          (
            { source_name, name: case_name.val.unwrap_or(source_name), },
            payload,
          ),
        )
      }
      let mut all_unit = true
      for pair in cases {
        match pair.1 {
          None => ()
          _ => {
            all_unit = false
            break
          }
        }
      }
      if selected_kind == Some("union") {
        return UnionEnum(cases, rules)
      }
      if selected_kind is Some(kind) && kind != "enum" && kind != "variant" {
        raise AgentParseError("Unknown schema kind '\{kind}'")
      }
      if selected_kind == Some("enum") && !all_unit {
        raise AgentParseError("An explicit Enum cannot have payloads")
      }
      if all_unit && selected_kind != Some("variant") {
        let names : Array[ValueCase] = []
        for pair in cases {
          names.push(pair.0)
        }
        SimpleEnum(names)
      } else {
        VariantEnum(cases)
      }
    }
    _ =>
      raise AgentParseError(
        "Unsupported type description for '\{name}': expected struct or enum",
      )
  }
}

///|
/// Parses a constructor's parameters into a `VariantPayload` (none, single, or multi-field).
fn parse_constr_payload(
  _case_name : String,
  args : @list.List[@syntax.ConstrParam]?,
) -> VariantPayload raise AgentParseError {
  match args {
    None => VariantPayload::None
    Some(params) => {
      let items : Array[(String, ParamType)] = []
      let param_arr = params.to_array()
      let mut any_labelled = false
      for idx, param in param_arr {
        let param_type = syntax_type_to_param_type(param.ty)
        let field_name = match param.label {
          Some(label) => {
            any_labelled = true
            label.name
          }
          None => "field\{idx}"
        }
        items.push((field_name, param_type))
      }
      if items.length() == 0 {
        VariantPayload::None
      } else if items.length() == 1 && !any_labelled {
        Single(items[0].1)
      } else {
        Multi(items, any_labelled)
      }
    }
  }
}

///|
/// Checks whether a `ParamType` contains a `Multimodal` type at any nesting level.
fn param_type_contains_multimodal(pt : ParamType) -> Bool {
  match pt {
    MultimodalType(_) => true
    Simple(_) => false
    Optional(inner) => param_type_contains_multimodal(inner)
    List(inner) => param_type_contains_multimodal(inner)
    ResultType(ok, err) =>
      param_type_contains_multimodal(ok) || param_type_contains_multimodal(err)
    Tuple(elems) => elems.iter().any(param_type_contains_multimodal)
    Parameterized(_, params) =>
      params.iter().any(param_type_contains_multimodal)
  }
}

///|
/// Rejects `Multimodal` types inside `#derive.golem_schema` payloads. Multimodal
/// is only valid as a direct agent method parameter or return type, matching the
/// Rust/TS SDKs (which forbid multimodal in derived value-type payloads).
fn validate_no_multimodal_in_value_kind(
  name : String,
  kind : ValueTypeKind,
) -> Unit raise AgentParseError {
  let check = fn(field : String, pt : ParamType) -> Unit raise AgentParseError {
    if param_type_contains_multimodal(pt) {
      raise AgentParseError(
        "Multimodal type is not allowed in field '\{field}' of #derive.golem_schema type '\{name}'; multimodal is only supported as a direct agent method parameter or return type",
      )
    }
  }
  match kind {
    Record(fields) =>
      for f in fields {
        check(f.0, f.1)
      }
    SimpleEnum(_) => ()
    VariantEnum(cases) | UnionEnum(cases, _) =>
      for c in cases {
        match c.1 {
          None => ()
          Single(pt) => check(c.0.name, pt)
          Multi(items, _) =>
            for it in items {
              check("\{c.0.name}.\{it.0}", it.1)
            }
        }
      }
  }
}

///|
/// Rejects a `Principal`, `Caller` or `TokenProvenance` inside a
/// `#derive.golem_schema` payload: these are live values, never data.
fn validate_no_live_value_in_value_kind(
  name : String,
  kind : ValueTypeKind,
) -> Unit raise AgentParseError {
  let check = fn(field : String, pt : ParamType) -> Unit raise AgentParseError {
    if contains_live_value_type(pt) {
      raise AgentParseError(
        "Field '\{field}' of #derive.golem_schema type '\{name}': \{live_value_message}",
      )
    }
  }
  match kind {
    Record(fields) =>
      for f in fields {
        check(f.0, f.1)
      }
    SimpleEnum(_) => ()
    VariantEnum(cases) | UnionEnum(cases, _) =>
      for c in cases {
        match c.1 {
          None => ()
          Single(pt) => check(c.0.name, pt)
          Multi(items, _) =>
            for it in items {
              check("\{c.0.name}.\{it.0}", it.1)
            }
        }
      }
  }
}

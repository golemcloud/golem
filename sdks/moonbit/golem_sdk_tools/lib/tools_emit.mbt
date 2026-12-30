///|
#derive(Debug, Eq)
pub suberror ToolEmitError {
  ToolEmitError(String)
}

///|
fn[A, B] Option::flat_map(self : A?, f : (A) -> B?) -> B? {
  match self {
    Some(value) => f(value)
    None => None
  }
}

///|
fn[T] Array::concat(self : Array[T], other : Array[T]) -> Array[T] {
  let result = self.copy()
  for value in other {
    result.push(value)
  }
  result
}

///|
priv enum ToolArgPlacement {
  GlobalOption
  GlobalFlag
  Positional
  Tail
  Option
  Flag
  Hidden(ToolHiddenType)
}

///|
#derive(Eq)
priv enum ToolArgSurface {
  SurfacePositional
  SurfaceTail
  SurfaceOptionScalar
  SurfaceOptionRepeated
  SurfaceBoolFlag
  SurfaceCountFlag
  SurfaceStream
  SurfaceInvocationContext
}

///|
priv struct ProjectedToolArg {
  source : String
  canonical : String
  aliases : Array[String]
  type_ : ParamType?
  value_type : ParamType?
  placement : ToolArgPlacement
  call_suffix : String
  info : ToolArgInfo?
  required : Bool
}

///|
priv struct InheritedArgSurfaces {
  names : Array[String]
  shorts : Array[Char]
}

///|
fn argument_identity_names(
  canonical : String,
  aliases : Array[String],
) -> Array[String] {
  [canonical].concat(aliases)
}

///|
fn projected_arg_identity_names(arg : ProjectedToolArg) -> Array[String] {
  if arg.placement is Hidden(_) {
    []
  } else {
    argument_identity_names(arg.canonical, arg.aliases)
  }
}

///|
fn projected_arg_short(arg : ProjectedToolArg) -> Char? {
  if arg.placement is Hidden(_) {
    None
  } else {
    arg.info.flat_map(info => info.short)
  }
}

///|
fn emit_fail(message : String) -> Unit raise ToolEmitError {
  raise ToolEmitError(message)
}

///|
fn emit_opt_string(value : String?) -> String {
  match value {
    Some(value) => "Some(\"" + escape_string_lit(value) + "\")"
    None => "None"
  }
}

///|
fn emit_strings(values : Array[String]) -> String {
  "[" +
  values.map(value => "\"" + escape_string_lit(value) + "\"").join(", ") +
  "]"
}

///|
fn emit_examples(values : Array[ToolExample]) -> String {
  "[" +
  values
  .map(example => {
    "{ title: \"" +
    escape_string_lit(example.title.unwrap_or("")) +
    "\", body: \"" +
    escape_string_lit(example.body) +
    "\" }"
  })
  .join(", ") +
  "]"
}

///|
fn emit_doc(description : String, examples : Array[ToolExample]) -> String {
  let lines = description
    .split("\n")
    .map(line => line.trim().to_owned())
    .to_array()
  let mut first = -1
  for i, line in lines {
    if first < 0 && !line.is_empty() {
      first = i
    }
  }
  let summary = if first < 0 { "" } else { lines[first] }
  let rest : Array[String] = []
  if first >= 0 {
    for i in (first + 1)..<lines.length() {
      rest.push(lines[i])
    }
  }
  "{ summary: \"" +
  escape_string_lit(summary) +
  "\", description: \"" +
  escape_string_lit(rest.join("\n").trim().to_owned()) +
  "\", examples: " +
  emit_examples(examples) +
  " }"
}

///|
fn emit_doc_fields(
  summary : String?,
  description : String?,
  examples : Array[ToolExample],
) -> String {
  "{ summary: \"" +
  escape_string_lit(summary.unwrap_or("")) +
  "\", description: \"" +
  escape_string_lit(description.unwrap_or("")) +
  "\", examples: " +
  emit_examples(examples) +
  " }"
}

///|
fn emit_type(pt : ParamType) -> String {
  param_type_to_type_string(pt)
}

///|
fn unwrap_optional(pt : ParamType) -> (ParamType, Bool) {
  match pt {
    Optional(inner) => (inner, true)
    other => (other, false)
  }
}

///|
fn list_item(pt : ParamType) -> ParamType? {
  match pt {
    List(inner) => Some(inner)
    _ => None
  }
}

///|
fn is_map(pt : ParamType) -> Bool {
  match pt {
    Parameterized("Map", _) | Parameterized("@map.Map", _) => true
    _ => false
  }
}

///|
fn arg_info(command : ToolCommandInfo, source : String) -> ToolArgInfo? {
  command.args.iter().find_first(arg => arg.source_param == source)
}

///|
fn has_refinements(arg : ToolArgInfo) -> String? {
  if arg.regex is Some(_) {
    return Some("regex")
  }
  if arg.min_length is Some(_) {
    return Some("min_length")
  }
  if arg.max_length is Some(_) {
    return Some("max_length")
  }
  if arg.kind == Some("file") ||
    arg.kind == Some("dir") ||
    arg.kind == Some("any") {
    return Some("kind")
  }
  if arg.direction is Some(_) {
    return Some("direction")
  }
  if arg.mimes.length() > 0 {
    return Some("mime")
  }
  if arg.extensions.length() > 0 {
    return Some("extension")
  }
  if arg.schemes.length() > 0 {
    return Some("scheme")
  }
  if arg.bounds is Some(_) {
    return Some("bounds")
  }
  if arg.unit is Some(_) {
    return Some("unit")
  }
  None
}

///|
fn emit_char_lit(ch : Char) -> String {
  "'\\u{" + ch.to_int().to_string(radix=16) + "}'"
}

///|
fn parse_u32_metadata(value : String) -> UInt32? {
  if value.is_empty() || value.length() > 10 {
    return None
  }
  let mut parsed : UInt64 = 0
  for ch in value {
    if ch < '0' || ch > '9' {
      return None
    }
    parsed = parsed * 10 + (ch.to_int() - '0'.to_int()).to_uint64()
    if parsed > 4294967295UL {
      return None
    }
  }
  Some(parsed.to_uint())
}

///|
fn structural_attr_allowed(surface : ToolArgSurface, attr : String) -> Bool {
  match (surface, attr) {
    (SurfacePositional, "required" | "default" | "accepts_stdio" | "value_name") =>
      true
    (SurfaceTail, "separator" | "verbatim" | "accepts_stdio" | "value_name") =>
      true
    (
      SurfaceOptionScalar,
      "short"
      | "alias"
      | "env"
      | "required"
      | "optional_scalar"
      | "default"
      | "value_name",
    ) => true
    (
      SurfaceOptionRepeated,
      "short"
      | "alias"
      | "env"
      | "required"
      | "repeatable"
      | "delim"
      | "default"
      | "value_name",
    ) => true
    (SurfaceBoolFlag, "short" | "alias" | "env" | "negatable" | "default") =>
      true
    (SurfaceCountFlag, "short" | "alias" | "env") => true
    (SurfaceStream | SurfaceInvocationContext, _) => false
    _ => false
  }
}

///|
fn validate_structural_attr(
  present : Bool,
  attr : String,
  surface : ToolArgSurface,
  source : String,
) -> Unit raise ToolEmitError {
  if present && !structural_attr_allowed(surface, attr) {
    emit_fail(
      "Argument '" +
      source +
      "' structural attribute '" +
      attr +
      "' is not valid on this surface",
    )
  }
}

///|
fn validate_structural_attrs(
  info : ToolArgInfo?,
  surface : ToolArgSurface,
  source : String,
) -> Unit raise ToolEmitError {
  guard info is Some(info) else { return }
  validate_structural_attr(info.short is Some(_), "short", surface, source)
  validate_structural_attr(info.aliases.length() > 0, "alias", surface, source)
  validate_structural_attr(info.env is Some(_), "env", surface, source)
  validate_structural_attr(
    info.required is Some(_),
    "required",
    surface,
    source,
  )
  validate_structural_attr(
    info.negatable is Some(_),
    "negatable",
    surface,
    source,
  )
  validate_structural_attr(
    info.optional_scalar is Some(_),
    "optional_scalar",
    surface,
    source,
  )
  validate_structural_attr(
    info.repeatable is Some(_),
    "repeatable",
    surface,
    source,
  )
  validate_structural_attr(info.delim is Some(_), "delim", surface, source)
  validate_structural_attr(
    info.defaults.length() > 0,
    "default",
    surface,
    source,
  )
  validate_structural_attr(
    info.separator is Some(_),
    "separator",
    surface,
    source,
  )
  validate_structural_attr(
    info.verbatim is Some(_),
    "verbatim",
    surface,
    source,
  )
  validate_structural_attr(
    info.accepts_stdio is Some(_),
    "accepts_stdio",
    surface,
    source,
  )
  validate_structural_attr(
    info.value_name is Some(_),
    "value_name",
    surface,
    source,
  )
}

///|
fn validate_hidden_attrs(
  info : ToolArgInfo?,
  hidden : ToolHiddenType,
  source : String,
) -> Unit raise ToolEmitError {
  let surface = if hidden == InvocationContext {
    SurfaceInvocationContext
  } else {
    SurfaceStream
  }
  validate_structural_attrs(info, surface, source)
  guard info is Some(info) else { return }
  if hidden == InvocationContext {
    emit_fail(
      "InvocationContext parameter '" +
      source +
      "' does not accept #derive.arg metadata",
    )
  }
  if info.name is Some(_) ||
    info.scope is Some(_) ||
    info.kind is Some(_) ||
    info.regex is Some(_) ||
    info.min_length is Some(_) ||
    info.max_length is Some(_) ||
    info.direction is Some(_) ||
    info.schemes.length() > 0 ||
    info.min is Some(_) ||
    info.max is Some(_) ||
    info.bounds is Some(_) ||
    info.unit is Some(_) {
    emit_fail(
      "Stream parameter '" +
      source +
      "' accepts only documentation and MIME metadata",
    )
  }
}

///|
fn require_u32_metadata(
  value : String,
  attr : String,
  source : String,
) -> UInt32 raise ToolEmitError {
  match parse_u32_metadata(value) {
    Some(value) => value
    None => {
      emit_fail("Argument '" + source + "' " + attr + " must be a u32 literal")
      abort("")
    }
  }
}

///|
fn validate_u32_range(
  minimum : String?,
  maximum : String?,
  min_attr : String,
  max_attr : String,
  source : String,
) -> Unit raise ToolEmitError {
  let parsed_min = minimum.map(value => {
    require_u32_metadata(value, min_attr, source)
  })
  let parsed_max = maximum.map(value => {
    require_u32_metadata(value, max_attr, source)
  })
  if parsed_min is Some(minimum) &&
    parsed_max is Some(maximum) &&
    minimum > maximum {
    emit_fail(
      "Argument '" + source + "' " + min_attr + " cannot exceed " + max_attr,
    )
  }
}

///|
fn project_command(
  command : ToolCommandInfo,
  force_globals : Bool,
) -> Array[ProjectedToolArg] raise ToolEmitError {
  let projected : Array[ProjectedToolArg] = []
  let names : Map[String, String] = Map([])
  if force_globals && command.prompt_hint is Some(_) {
    emit_fail("prompt_hint is not allowed on a subtree command without a body")
  }
  let mut optional_positional = false
  let mut saw_tail = false
  if is_unit(command.success_type) && command.result is Some(_) {
    emit_fail(
      "Tool command '" +
      command.source_name +
      "' cannot declare result formatting for a unit success type",
    )
  }
  for param_index, pair in command.params {
    let (source, parameter) = pair
    if source.has_prefix("__golem_") {
      emit_fail(
        "Tool command '" +
        command.source_name +
        "' parameter '" +
        source +
        "' uses the reserved __golem_ generator prefix",
      )
    }
    match parameter {
      Hidden(hidden)
      | LabelledHidden(hidden)
      | OptionalHidden(hidden)
      | LabelledOptionalHidden(hidden) => {
        let info = arg_info(command, source)
        validate_hidden_attrs(info, hidden, source)
        let optional = parameter is OptionalHidden(_) ||
          parameter is LabelledOptionalHidden(_)
        let hidden_type = match hidden {
          InputStream => Parameterized("@asyncCore.Stream", [Simple("Byte")])
          OutputStream | ErrorStream => Simple("@tool.ProviderOutput")
          InvocationContext => Simple("@tool.InvocationContext")
        }
        projected.push({
          source,
          canonical: source,
          aliases: [],
          type_: if optional {
            Some(Optional(hidden_type))
          } else {
            None
          },
          value_type: None,
          placement: Hidden(hidden),
          call_suffix: if parameter is LabelledHidden(_) ||
            parameter is LabelledOptionalHidden(_) {
            "~"
          } else {
            ""
          },
          info,
          required: !optional,
        })
      }
      Public(original)
      | LabelledPublic(original)
      | QuestionOptionalPublic(original) => {
        let info = arg_info(command, source)
        if info is Some(info) && info.bounds is Some(bounds) {
          let parts = bounds.split(",").to_array()
          if parts.length() != 2 || (parts[0].is_empty() && parts[1].is_empty()) {
            emit_fail(
              "Argument '" + source + "' bounds must use min,max encoding",
            )
          }
        }
        if info is Some(info) && info.defaults.length() > 0 {
          let (default_base, _) = unwrap_optional(original)
          if !is_map(default_base) &&
            list_item(default_base) is None &&
            info.kind != Some("flag") &&
            info.defaults.length() != 1 {
            emit_fail(
              "Scalar default for '" + source + "' requires exactly one value",
            )
          }
          if is_map(default_base) {
            for authored in info.defaults {
              if authored.find("=") is None {
                emit_fail("Map default for '" + source + "' must use key=value")
              }
            }
          }
        }
        let (base, optional) = unwrap_optional(original)
        let canonical = match info {
          Some(i) => i.name.unwrap_or(moonbit_name_to_kebab_case(source))
          None => moonbit_name_to_kebab_case(source)
        }
        let aliases = match info {
          Some(i) => i.aliases
          None => []
        }
        let scope = info.flat_map(i => i.scope)
        let kind = info.flat_map(i => i.kind)
        let bool_flag = base == Simple("Bool") &&
          scope != Some("positional") &&
          scope != Some("option") &&
          scope != Some("tail")
        let count_flag = kind == Some("count-flag")
        if count_flag && !(base is Simple("UInt" | "UInt32")) {
          emit_fail(
            "count-flag argument '" + source + "' must have type UInt32",
          )
        }
        let explicit_flag = kind == Some("flag") || scope == Some("flag")
        if explicit_flag && base != Simple("Bool") {
          emit_fail("flag argument '" + source + "' must have type Bool")
        }
        let is_last_public = !command.params[param_index + 1:].any(p => {
          p.1 is Public(_) ||
          p.1 is LabelledPublic(_) ||
          p.1 is QuestionOptionalPublic(_)
        })
        let inferred_tail = !force_globals &&
          list_item(base) is Some(_) &&
          is_last_public &&
          scope is None &&
          kind is None
        let placement = if force_globals || scope == Some("global") {
          if bool_flag || count_flag || explicit_flag {
            GlobalFlag
          } else {
            GlobalOption
          }
        } else if explicit_flag || count_flag || bool_flag {
          Flag
        } else if scope == Some("tail") || inferred_tail {
          Tail
        } else if scope == Some("option") ||
          list_item(base) is Some(_) ||
          is_map(base) {
          Option
        } else {
          Positional
        }
        let surface = match placement {
          Positional => SurfacePositional
          Tail => SurfaceTail
          Option | GlobalOption =>
            if list_item(base) is Some(_) || is_map(base) {
              SurfaceOptionRepeated
            } else {
              SurfaceOptionScalar
            }
          Flag | GlobalFlag =>
            if count_flag {
              SurfaceCountFlag
            } else {
              SurfaceBoolFlag
            }
          Hidden(_) => abort("public parameter projected as hidden")
        }
        validate_structural_attrs(info, surface, source)
        if info is Some(info) {
          validate_u32_range(
            info.min_length,
            info.max_length,
            "min_length",
            "max_length",
            source,
          )
          if placement is Tail {
            validate_u32_range(info.min, info.max, "min", "max", source)
          }
          if surface == SurfaceBoolFlag && info.defaults.length() > 0 {
            if info.defaults.length() != 1 ||
              (info.defaults[0] != "true" && info.defaults[0] != "false") {
              emit_fail(
                "Boolean flag '" +
                source +
                "' default must be exactly true or false",
              )
            }
          }
          if (
              info.repeatable == Some("delimited") ||
              info.repeatable == Some("either")
            ) &&
            info.delim is None {
            emit_fail(
              "Argument '" +
              source +
              "' with repeatable='" +
              info.repeatable.unwrap() +
              "' requires delim",
            )
          }
          if info.delim is Some(_) &&
            info.repeatable != Some("delimited") &&
            info.repeatable != Some("either") {
            emit_fail(
              "Argument '" +
              source +
              "' declares delim without repeatable='delimited' or repeatable='either'",
            )
          }
        }
        if placement is Tail && optional {
          emit_fail("tail argument '" + source + "' cannot be optional")
        }
        if placement is Tail &&
          info.flat_map(i => i.verbatim) == Some(true) &&
          info.flat_map(i => i.separator) is None {
          emit_fail(
            "verbatim tail argument '" + source + "' requires a separator",
          )
        }
        if placement is Positional && saw_tail {
          emit_fail(
            "fixed positional argument '" +
            source +
            "' cannot follow a tail positional",
          )
        }
        if placement is Tail {
          saw_tail = true
        }
        if (placement is Flag || placement is GlobalFlag) && optional {
          emit_fail("flag argument '" + source + "' cannot be optional")
        }
        if info is Some(info) && (placement is Flag || placement is GlobalFlag) {
          if has_refinements(info) is Some(refinement) {
            emit_fail(
              "Argument '" +
              source +
              "' refinement '" +
              refinement +
              "' is not valid on a flag",
            )
          }
          if info.min is Some(_) {
            emit_fail("Argument '" + source + "' min is not valid on a flag")
          }
          if info.max is Some(_) && !count_flag {
            emit_fail(
              "Argument '" + source + "' max is only valid on a count-flag",
            )
          }
          if count_flag &&
            info.max is Some(max) &&
            parse_u32_metadata(max) is None {
            emit_fail(
              "Argument '" + source + "' count-flag max must be a u32 literal",
            )
          }
        }
        if info is Some(info) && is_map(base) {
          if has_refinements(info) is Some(refinement) {
            emit_fail(
              "Argument '" +
              source +
              "' refinement '" +
              refinement +
              "' is not valid on a map option",
            )
          }
          if info.min is Some(_) || info.max is Some(_) {
            emit_fail(
              "Argument '" +
              source +
              "' numeric refinements are not valid on a map option",
            )
          }
        }
        for name in argument_identity_names(canonical, aliases) {
          if names.get(name) is Some(previous) {
            emit_fail(
              "Duplicate tool argument surface name '" +
              name +
              "' on '" +
              previous +
              "' and '" +
              source +
              "'",
            )
          }
          names[name] = source
        }
        let required_by_default = placement is Positional
        let required = !optional &&
          info.flat_map(i => i.required).unwrap_or(required_by_default)
        if placement is Positional {
          if optional_positional && required {
            emit_fail(
              "required positional argument '" +
              source +
              "' follows an optional positional",
            )
          }
          if !required {
            optional_positional = true
          }
        }
        let value_type = if placement is Tail {
          list_item(base)
        } else {
          Some(base)
        }
        projected.push({
          source,
          canonical,
          aliases,
          type_: Some(original),
          value_type,
          placement,
          call_suffix: match parameter {
            LabelledPublic(_) => "~"
            QuestionOptionalPublic(_) => "?"
            _ => ""
          },
          info,
          required,
        })
      }
    }
  }
  if projected.filter(arg => arg.placement is Tail).length() > 1 {
    emit_fail(
      "Tool command '" +
      command.source_name +
      "' has more than one tail positional",
    )
  }
  projected
}

///|
fn root_global_args(
  tool : ToolInfo,
  plans : Array[Array[ProjectedToolArg]],
) -> Array[ProjectedToolArg] raise ToolEmitError {
  let result : Array[ProjectedToolArg] = []
  for index, command in tool.commands {
    for arg in plans[index] {
      if arg.info.flat_map(info => info.scope) == Some("root-global") {
        if command.subtree is None {
          emit_fail(
            "root-global argument '" +
            arg.source +
            "' must belong to a subtree command",
          )
        }
        if result.any(existing => {
            projected_arg_identity_names(existing).any(name => {
              projected_arg_identity_names(arg).contains(name)
            })
          }) {
          emit_fail("Duplicate namespace-root global '" + arg.canonical + "'")
        }
        result.push(arg)
      }
    }
  }
  result
}

///|
fn graph(pt : ParamType, wire~ : Bool = false) -> String {
  (if wire {
    "@tool.wire_tool_type(__golem_schema, "
  } else {
    "@schema.into_schema_graph("
  }) +
  "(@schema.TypeTag::{ } : @schema.TypeTag[" +
  emit_type(pt) +
  "]))"
}

///|
fn refined_graph(arg : ProjectedToolArg, wire~ : Bool = false) -> String {
  let mut result = graph(arg.value_type.unwrap(), wire~)
  let prefix = if wire { "@tool.wire_refine_" } else { "@tool.refine_" }
  guard arg.info is Some(info) else { return result }
  if info.regex is Some(_) ||
    info.min_length is Some(_) ||
    info.max_length is Some(_) {
    result = prefix +
      "text(" +
      result +
      ", " +
      emit_opt_string(info.regex) +
      ", " +
      info.min_length
      .map(v => "Some(" + parse_u32_metadata(v).unwrap().to_string() + "U)")
      .unwrap_or("None") +
      ", " +
      info.max_length
      .map(v => "Some(" + parse_u32_metadata(v).unwrap().to_string() + "U)")
      .unwrap_or("None") +
      ")"
  }
  if info.direction is Some(_) ||
    info.mimes.length() > 0 ||
    info.extensions.length() > 0 ||
    info.kind == Some("file") ||
    info.kind == Some("dir") {
    let direction = info.direction
      .map(v => {
        let case_name = if v == "inout" { "IN_OUT" } else { v.to_upper() }
        "Some(@types.PathDirection::" + case_name + ")"
      })
      .unwrap_or("None")
    let kind = match info.kind {
      Some("file") => "Some(@types.PathKind::FILE)"
      Some("dir") => "Some(@types.PathKind::DIRECTORY)"
      _ => "None"
    }
    result = prefix +
      "path(" +
      result +
      ", " +
      direction +
      ", " +
      kind +
      ", " +
      (if info.mimes.length() > 0 {
        "Some(" + emit_strings(info.mimes) + ")"
      } else {
        "None"
      }) +
      ", extensions=" +
      (if info.extensions.length() > 0 {
        "Some(" + emit_strings(info.extensions) + ")"
      } else {
        "None"
      }) +
      ")"
  }
  if info.schemes.length() > 0 {
    result = prefix +
      "url(" +
      result +
      ", Some(" +
      emit_strings(info.schemes) +
      "))"
  }
  let mut minimum = info.min
  let mut maximum = info.max
  if info.bounds is Some(bounds) {
    let parts = bounds.split(",").to_array()
    if !parts[0].is_empty() {
      minimum = Some(parts[0].to_owned())
    }
    if !parts[1].is_empty() {
      maximum = Some(parts[1].to_owned())
    }
  }
  if minimum is Some(_) || maximum is Some(_) || info.unit is Some(_) {
    result = prefix +
      "numeric(" +
      result +
      ", " +
      emit_opt_string(minimum) +
      ", " +
      emit_opt_string(maximum) +
      ", " +
      emit_opt_string(info.unit) +
      ")"
  }
  result
}

///|
fn emit_default(arg : ProjectedToolArg, wire~ : Bool = false) -> String {
  guard arg.info is Some(info) && info.defaults.length() > 0 else {
    return "None"
  }
  let base = arg.value_type.unwrap()
  let literal = if is_map(base) {
    let entries : Array[String] = []
    for authored in info.defaults {
      match authored.find("=") {
        Some(i) if i > 0 =>
          entries.push(
            "(\"" +
            escape_string_lit(authored[:i].to_owned()) +
            "\", \"" +
            escape_string_lit(authored[i + 1:].to_owned()) +
            "\")",
          )
        _ => abort("map default validated while projecting")
      }
    }
    "@tool.ToolLiteral::Map([" + entries.join(", ") + "])"
  } else if list_item(base) is Some(_) {
    "@tool.ToolLiteral::List(" + emit_strings(info.defaults) + ")"
  } else {
    if info.defaults.length() != 1 {
      abort("scalar default validated while projecting")
    }
    "@tool.ToolLiteral::Scalar(\"" + escape_string_lit(info.defaults[0]) + "\")"
  }
  (if wire {
    "Some(@tool.wire_tool_literal("
  } else {
    "Some(@tool.literal_to_schema_value("
  }) +
  refined_graph(arg, wire~) +
  ", " +
  literal +
  "))"
}

///|
fn emit_repetition(info : ToolArgInfo?) -> String {
  match info.flat_map(i => i.repeatable) {
    Some("delimited") =>
      "@toolCommon.Repetition::Delimited(" +
      emit_char_lit(info.flat_map(i => i.delim).unwrap_or(',')) +
      ")"
    Some("either") =>
      "@toolCommon.Repetition::Either(" +
      emit_char_lit(info.flat_map(i => i.delim).unwrap_or(',')) +
      ")"
    _ => "@toolCommon.Repetition::Repeated"
  }
}

///|
fn emit_short(info : ToolArgInfo?) -> String {
  match info.flat_map(i => i.short) {
    Some(short) => "Some(" + emit_char_lit(short) + ")"
    None => "None"
  }
}

///|
fn emit_arg_doc(arg : ProjectedToolArg) -> String {
  match arg.info {
    Some(info) => emit_doc_fields(info.doc, info.description, [])
    None => emit_doc("", [])
  }
}

///|
fn emit_option(arg : ProjectedToolArg, wire~ : Bool = false) -> String {
  let base = arg.value_type.unwrap()
  let prefix = if wire {
    "@toolCommon.OptionShape::"
  } else {
    "@tool.OptionShapeDef::"
  }
  let schema = arg => {
    let value = refined_graph(arg, wire~)
    if wire {
      "(" + value + ").index"
    } else {
      value
    }
  }
  let shape = if is_map(base) {
    prefix +
    "RepeatableMap({ repetition: " +
    emit_repetition(arg.info) +
    ", map_type: " +
    schema(arg) +
    ", duplicate_key_policy: @toolCommon.DuplicateKeyPolicy::REJECT })"
  } else if list_item(base) is Some(item) {
    prefix +
    "RepeatableList({ repetition: " +
    emit_repetition(arg.info) +
    ", item_type: " +
    schema({ ..arg, value_type: Some(item), }) +
    " })"
  } else if arg.info.flat_map(i => i.optional_scalar) == Some(true) {
    prefix + "OptionalScalar(" + schema(arg) + ")"
  } else {
    prefix + "Scalar(" + schema(arg) + ")"
  }
  let default = if arg.info.map(i => i.defaults.is_empty()).unwrap_or(true) &&
    (is_map(base) || list_item(base) is Some(_)) {
    let literal = if is_map(base) {
      "@tool.ToolLiteral::Map([])"
    } else {
      "@tool.ToolLiteral::List([])"
    }
    (if wire {
      "Some(@tool.wire_tool_literal("
    } else {
      "Some(@tool.literal_to_schema_value("
    }) +
    refined_graph(arg, wire~) +
    ", " +
    literal +
    "))"
  } else {
    emit_default(arg, wire~)
  }
  "{ long: \"" +
  escape_string_lit(arg.canonical) +
  "\", short: " +
  emit_short(arg.info) +
  ", aliases: " +
  emit_strings(arg.aliases) +
  ", doc: " +
  emit_arg_doc(arg) +
  ", value_name: " +
  emit_opt_string(arg.info.flat_map(i => i.value_name)) +
  ", shape: " +
  shape +
  ", default: " +
  default +
  ", required: " +
  arg.required.to_string() +
  ", env_var: " +
  emit_opt_string(arg.info.flat_map(i => i.env)) +
  " }"
}

///|
fn emit_flag(arg : ProjectedToolArg) -> String {
  let count = arg.info.flat_map(i => i.kind) == Some("count-flag")
  let shape = if count {
    let maximum = match arg.info.flat_map(i => i.max) {
      Some(v) => "Some(" + parse_u32_metadata(v).unwrap().to_string() + "U)"
      None => "None"
    }
    "@toolCommon.FlagShape::CountFlag(" + maximum + ")"
  } else {
    let default = arg.info
      .map(i => i.defaults.contains("true"))
      .unwrap_or(false)
    "@toolCommon.FlagShape::BoolFlag({ default: " +
    default.to_string() +
    ", negatable: " +
    arg.info.flat_map(i => i.negatable).unwrap_or(false).to_string() +
    " })"
  }
  "{ long: \"" +
  escape_string_lit(arg.canonical) +
  "\", short: " +
  emit_short(arg.info) +
  ", aliases: " +
  emit_strings(arg.aliases) +
  ", doc: " +
  emit_arg_doc(arg) +
  ", shape: " +
  shape +
  ", env_var: " +
  emit_opt_string(arg.info.flat_map(i => i.env)) +
  " }"
}

///|
fn emit_positional(arg : ProjectedToolArg, wire~ : Bool = false) -> String {
  let schema = refined_graph(arg, wire~)
  "{ name: \"" +
  escape_string_lit(arg.canonical) +
  "\", doc: " +
  emit_arg_doc(arg) +
  ", value_name: " +
  emit_opt_string(arg.info.flat_map(i => i.value_name)) +
  ", type_: " +
  (if wire { "(" + schema + ").index" } else { schema }) +
  ", default: " +
  emit_default(arg, wire~) +
  ", required: " +
  arg.required.to_string() +
  ", accepts_stdio: " +
  arg.info.flat_map(i => i.accepts_stdio).unwrap_or(false).to_string() +
  " }"
}

///|
fn emit_tail(arg : ProjectedToolArg, wire~ : Bool = false) -> String {
  let maximum = match arg.info.flat_map(i => i.max) {
    Some(v) => "Some(" + parse_u32_metadata(v).unwrap().to_string() + "U)"
    None => "None"
  }
  let item_arg = match arg.info {
    Some(info) => { ..arg, info: Some({ ..info, min: None, max: None, }), }
    None => arg
  }
  let schema = refined_graph(item_arg, wire~)
  "Some({ name: \"" +
  escape_string_lit(arg.canonical) +
  "\", doc: " +
  emit_arg_doc(arg) +
  ", value_name: " +
  emit_opt_string(arg.info.flat_map(i => i.value_name)) +
  ", item_type: " +
  (if wire { "(" + schema + ").index" } else { schema }) +
  ", min: " +
  arg.info
  .flat_map(i => i.min)
  .map(v => parse_u32_metadata(v).unwrap().to_string())
  .unwrap_or("0") +
  "U, max: " +
  maximum +
  ", separator: " +
  emit_opt_string(arg.info.flat_map(i => i.separator)) +
  ", verbatim: " +
  arg.info.flat_map(i => i.verbatim).unwrap_or(false).to_string() +
  ", accepts_stdio: " +
  arg.info.flat_map(i => i.accepts_stdio).unwrap_or(false).to_string() +
  " })"
}

///|
fn emit_present_ref(name : String) -> String {
  "@tool.RefDef::Present(\"" + escape_string_lit(name) + "\")"
}

///|
fn emit_value_is_ref(authored : String) -> String {
  let separator = authored.find("=").unwrap()
  let name = authored[:separator].to_owned()
  let value = authored[separator + 1:].to_owned()
  "@tool.RefDef::ValueIs({ name: \"" +
  escape_string_lit(name) +
  "\", value: @tool.ValueIsLiteralDef::Deferred(@tool.ToolLiteral::Scalar(\"" +
  escape_string_lit(value) +
  "\")) })"
}

///|
fn emit_refs(present : Array[String], value_is : Array[String]) -> String {
  let refs = present.map(emit_present_ref)
  for authored in value_is {
    refs.push(emit_value_is_ref(authored))
  }
  "[" + refs.join(", ") + "]"
}

///|
fn emit_constraints(command : ToolCommandInfo) -> String {
  let values : Array[String] = []
  for c in command.constraints {
    match c.kind {
      "requires_all" =>
        values.push(
          "@tool.ConstraintDef::RequiresAll(" +
          emit_refs(c.refs, c.value_is) +
          ")",
        )
      "requires_any" =>
        values.push(
          "@tool.ConstraintDef::RequiresAny(" +
          emit_refs(c.refs, c.value_is) +
          ")",
        )
      "all_or_none" =>
        values.push(
          "@tool.ConstraintDef::AllOrNone(" +
          emit_refs(c.refs, c.value_is) +
          ")",
        )
      "mutex_groups" =>
        values.push(
          "@tool.ConstraintDef::MutexGroups([" +
          c.refs
          .map(r => "{ refs: [" + emit_present_ref(r) + "] }")
          .concat(
            c.value_is.map(r => "{ refs: [" + emit_value_is_ref(r) + "] }"),
          )
          .join(", ") +
          "])",
        )
      "implies" =>
        values.push(
          "@tool.ConstraintDef::Implies({ lhs_quant: @toolCommon.Quantifier::" +
          (if c.lhs_quant == Some("any") { "ANY" } else { "ALL" }) +
          ", lhs: " +
          emit_refs(c.lhs, c.lhs_value_is) +
          ", rhs_quant: @toolCommon.Quantifier::" +
          (if c.rhs_quant == Some("any") { "ANY" } else { "ALL" }) +
          ", rhs: " +
          emit_refs(c.rhs, c.rhs_value_is) +
          " })",
        )
      "forbids" =>
        values.push(
          "@tool.ConstraintDef::Forbids({ lhs_quant: @toolCommon.Quantifier::" +
          (if c.lhs_quant == Some("any") { "ANY" } else { "ALL" }) +
          ", lhs: " +
          emit_refs(c.lhs, c.lhs_value_is) +
          ", rhs: " +
          emit_refs(c.rhs, c.rhs_value_is) +
          " })",
        )
      _ => ()
    }
  }
  "[" + values.join(", ") + "]"
}

///|
fn is_unit(pt : ParamType?) -> Bool {
  pt is None || pt == Some(Simple("Unit"))
}

///|
fn emit_result(command : ToolCommandInfo, wire~ : Bool = false) -> String {
  if is_unit(command.success_type) {
    return "None"
  }
  let formatters = match command.result {
    Some(r) =>
      "[" +
      r.formatters
      .map(formatter => {
        let formatter_doc = r.formatter_docs
          .iter()
          .find_first(pair => pair.0 == formatter)
          .map(pair => pair.1)
          .unwrap_or("")
        "{ name: \"" +
        escape_string_lit(formatter) +
        "\", doc: " +
        emit_doc(formatter_doc, []) +
        " }"
      })
      .join(", ") +
      "]"
    None => "[{ name: \"default\", doc: " + emit_doc("", []) + " }]"
  }
  let default = command.result
    .map(r => r.defaults.get(0).unwrap_or(r.formatters[0]))
    .unwrap_or("default")
  let schema = graph(command.success_type.unwrap(), wire~)
  let result_doc = match command.result {
    Some(result) if result.doc is Some(_) || result.description is Some(_) =>
      emit_doc_fields(result.doc, result.description, command.examples)
    _ => emit_doc(command.description, command.examples)
  }
  "Some({ type_: " +
  (if wire { "(" + schema + ").index" } else { schema }) +
  ", doc: " +
  result_doc +
  ", formatters: " +
  formatters +
  ", default_formatter: \"" +
  escape_string_lit(default) +
  "\" })"
}

///|
fn emit_error_cases(
  errors : Array[ToolErrorCaseInfo],
  wire~ : Bool = false,
) -> String {
  "[" +
  errors
  .map(error => {
    let exit = error.exit_code.unwrap_or(
      if error.kind.has_prefix("usage") {
        "2"
      } else {
        "1"
      },
    )
    let payload = match error.payload {
      VariantPayload::None => "None"
      Single(pt) =>
        "Some(" + graph(pt, wire~) + (if wire { ".index)" } else { ")" })
      Multi(fields, _) => {
        let field_schemas = fields.map(field => {
          let field_graph = graph(field.1, wire~)
          if wire {
            "{ name: \"" +
            escape_string_lit(field.0) +
            "\", body: (" +
            field_graph +
            ").index, metadata: @schema.empty_wire_metadata() }"
          } else {
            "@model.field(\"" +
            escape_string_lit(field.0) +
            "\", (" +
            field_graph +
            ").root)"
          }
        })
        if wire {
          "Some(__golem_schema.push(@types.SchemaTypeBody::RecordType([" +
          field_schemas.join(", ") +
          "])))"
        } else {
          let graphs = fields.map(field => graph(field.1)).join(", ")
          "Some(@model.SchemaGraph::{ defs: @model.merge_graph_defs([" +
          graphs +
          "]), root: @model.schema_type(@model.SchemaTypeBody::Record([" +
          field_schemas.join(", ") +
          "])) })"
        }
      }
    }
    "{ name: \"" +
    escape_string_lit(moonbit_name_to_kebab_case(error.name)) +
    "\", doc: " +
    emit_doc(error.description, error.examples) +
    ", kind: @toolCommon.ErrorKind::" +
    (if error.kind.has_prefix("usage") {
      "USAGE_ERROR"
    } else {
      "RUNTIME_ERROR"
    }) +
    ", exit_code: " +
    exit +
    ", payload: " +
    payload +
    " }"
  })
  .join(", ") +
  "]"
}

///|
fn emit_errors(command : ToolCommandInfo) -> String {
  match command.error_type {
    Some(error_type) =>
      "(match " +
      emit_type(error_type) +
      "::error_cases() { Ok(__golem_errors) => __golem_errors\nErr(__golem_error) => raise __golem_error })"
    None => "[]"
  }
}

///|
fn emit_stream(command : ToolCommandInfo, hidden : ToolHiddenType) -> String {
  for pair in command.params {
    if pair.1 == Hidden(hidden) ||
      pair.1 == LabelledHidden(hidden) ||
      pair.1 == OptionalHidden(hidden) ||
      pair.1 == LabelledOptionalHidden(hidden) {
      let info = arg_info(command, pair.0)
      return "Some({ doc: " +
        (match info {
          Some(value) => emit_doc_fields(value.doc, value.description, [])
          None => emit_doc("", [])
        }) +
        ", mime: " +
        emit_strings(info.map(i => i.mimes).unwrap_or([])) +
        ", required: " +
        (pair.1 == Hidden(hidden) || pair.1 == LabelledHidden(hidden)).to_string() +
        " })"
    }
  }
  "None"
}

///|
fn emit_body(
  command : ToolCommandInfo,
  args : Array[ProjectedToolArg],
  wire_fields? : Array[ProjectedToolArg],
) -> String {
  let wire = wire_fields is Some(_)
  let fixed = args
    .filter(a => a.placement is Positional)
    .map(a => emit_positional(a, wire~))
  let tail = args
    .iter()
    .find_first(a => a.placement is Tail)
    .map(a => emit_tail(a, wire~))
    .unwrap_or("None")
  let options = args
    .filter(a => a.placement is Option)
    .map(a => emit_option(a, wire~))
  let flags = args.filter(a => a.placement is Flag).map(emit_flag)
  let annotations = "Some({ read_only: " +
    command.read_only.unwrap_or(false).to_string() +
    ", destructive: " +
    command.destructive.unwrap_or(true).to_string() +
    ", idempotent: " +
    command.idempotent.unwrap_or(false).to_string() +
    ", open_world: " +
    command.open_world.unwrap_or(true).to_string() +
    ", cache_ttl_nanos: " +
    (match command.cache_ttl_nanos {
      Some(nanos) => "Some(" + nanos.to_string() + "UL)"
      None => "None"
    }) +
    " })"
  "Some({ positionals: { fixed: [" +
  fixed.join(", ") +
  "], tail: " +
  tail +
  " }, options: [" +
  options.join(", ") +
  "], flags: [" +
  flags.join(", ") +
  "], constraints: " +
  (match wire_fields {
    Some(fields) => emit_wire_constraints(command, fields)
    None => emit_constraints(command)
  }) +
  ", stdin: " +
  emit_stream(command, InputStream) +
  ", stdout: " +
  emit_stream(command, OutputStream) +
  ", stderr: " +
  emit_stream(command, ErrorStream) +
  ", result: " +
  emit_result(command, wire~) +
  ", resource_read: " +
  (match command.resource_read {
    None => "None"
    Some(resource) =>
      "Some({ payload: " +
      (if resource.payload == "result" {
        "@tool.ResourcePayload::Result"
      } else {
        "@tool.ResourcePayload::Stream(\"" +
        escape_string_lit(resource.payload) +
        "\")"
      }) +
      ", not_found: " +
      emit_opt_string(resource.not_found) +
      " })"
  }) +
  ", errors: " +
  (if wire {
    emit_error_cases(command.errors, wire=true)
  } else {
    emit_errors(command)
  }) +
  ", annotations: " +
  annotations +
  ", prompt_hint: " +
  // Attribute string values retain their source escapes.
  command.prompt_hint.map(hint => "Some(\"" + hint + "\")").unwrap_or("None") +
  " })"
}

///|
fn descriptor_symbol_prefix(symbol_scope : String) -> String {
  if symbol_scope.is_empty() {
    "__golem_tool_"
  } else {
    "__golem_" + symbol_scope + "_tool_"
  }
}

///|
fn descriptor_name(tool : ToolInfo, symbol_scope : String) -> String {
  descriptor_symbol_prefix(symbol_scope) + "def_" + tool.source_name
}

///|
fn raw_descriptor_name(tool : ToolInfo, symbol_scope : String) -> String {
  descriptor_symbol_prefix(symbol_scope) + "def_raw_" + tool.source_name
}

///|
fn prepared_descriptor_name(tool : ToolInfo, symbol_scope : String) -> String {
  descriptor_symbol_prefix(symbol_scope) + "def_prepare_" + tool.source_name
}

///|
fn descriptor_helper_name(symbol_scope : String, suffix : String) -> String {
  descriptor_symbol_prefix(symbol_scope) + suffix
}

///|
fn subtree_target_name(target : String) -> String {
  let normalized = target.replace(old="::", new=".")
  let mut result = normalized
  for part in normalized.split(".") {
    result = part.to_owned()
  }
  result
}

///|
fn resolve_subtree_tool(
  tools : Array[ToolInfo],
  target : String,
) -> ToolInfo raise ToolEmitError {
  let source_name = subtree_target_name(target)
  let matches = tools.filter(tool => tool.source_name == source_name)
  if matches.length() == 0 {
    emit_fail("Subtree target '" + target + "' was not found")
  }
  if matches.length() > 1 {
    emit_fail("Subtree target '" + target + "' is ambiguous")
  }
  matches[0]
}

///|
fn validate_subtree_visit(
  tools : Array[ToolInfo],
  tool : ToolInfo,
  stack : Array[String],
  complete : Map[String, Unit],
) -> Unit raise ToolEmitError {
  if complete.contains(tool.source_name) {
    return
  }
  if stack.contains(tool.source_name) {
    emit_fail(
      "Tool subtree cycle: " + stack.concat([tool.source_name]).join(" -> "),
    )
  }
  let child_stack = stack.concat([tool.source_name])
  for command in tool.commands {
    if command.subtree is Some(target) {
      validate_subtree_visit(
        tools,
        resolve_subtree_tool(tools, target),
        child_stack,
        complete,
      )
    }
  }
  complete[tool.source_name] = ()
}

///|
fn validate_subtree_cycles(tools : Array[ToolInfo]) -> Unit raise ToolEmitError {
  let complete : Map[String, Unit] = Map([])
  for tool in tools {
    validate_subtree_visit(tools, tool, [], complete)
  }
}

///|
fn validate_sibling_commands(
  tools : Array[ToolInfo],
  tool : ToolInfo,
) -> Unit raise ToolEmitError {
  let surfaces : Map[String, String] = Map([])
  for index, command in tool.commands {
    if Some(index) == tool.root_command {
      continue
    }
    let command_surfaces = match command.subtree {
      Some(target) =>
        subtree_dispatch_names(command, resolve_subtree_tool(tools, target))
      None => [command.name].concat(command.aliases)
    }
    for surface in command_surfaces {
      match surfaces.get(surface) {
        Some(previous) =>
          emit_fail(
            "Duplicate sibling command surface '" +
            surface +
            "' on '" +
            previous +
            "' and '" +
            command.source_name +
            "'",
          )
        None => surfaces[surface] = command.source_name
      }
    }
  }
}

///|
fn projected_identity_names(args : Array[ProjectedToolArg]) -> Array[String] {
  let names : Array[String] = []
  for arg in args {
    for name in projected_arg_identity_names(arg) {
      names.push(name)
    }
  }
  names
}

///|
fn inherited_canonical_name(
  arg : ProjectedToolArg,
  inherited : Array[ProjectedToolArg],
) -> String {
  let identities = projected_arg_identity_names(arg)
  for inherited_arg in inherited {
    if projected_arg_identity_names(inherited_arg).any(name => {
        identities.contains(name)
      }) {
      return inherited_arg.canonical
    }
  }
  arg.canonical
}

///|
fn validate_inherited_arg_surfaces(
  command : ToolCommandInfo,
  args : Array[ProjectedToolArg],
  inherited : InheritedArgSurfaces,
) -> Unit raise ToolEmitError {
  let effective_shorts = inherited.shorts.copy()
  for arg in args {
    let identities = projected_arg_identity_names(arg)
    if identities.any(name => inherited.names.contains(name)) {
      continue
    }
    if projected_arg_short(arg) is Some(short) {
      if effective_shorts.contains(short) {
        emit_fail(
          "Argument short form '" +
          short.to_string() +
          "' on command '" +
          command.source_name +
          "' conflicts with another effective argument",
        )
      }
      effective_shorts.push(short)
    }
  }
}

///|
fn extend_inherited_global_surfaces(
  inherited : InheritedArgSurfaces,
  args : Array[ProjectedToolArg],
) -> InheritedArgSurfaces {
  let result : InheritedArgSurfaces = {
    names: inherited.names.copy(),
    shorts: inherited.shorts.copy(),
  }
  for arg in args {
    if arg.placement is GlobalOption || arg.placement is GlobalFlag {
      let identities = projected_arg_identity_names(arg)
      if !identities.any(name => result.names.contains(name)) {
        for name in identities {
          result.names.push(name)
        }
        if projected_arg_short(arg) is Some(short) &&
          !result.shorts.contains(short) {
          result.shorts.push(short)
        }
      }
    }
  }
  result
}

///|
fn validate_tool_inherited_surfaces(
  tools : Array[ToolInfo],
  tool : ToolInfo,
  inherited : InheritedArgSurfaces,
) -> Unit raise ToolEmitError {
  let plans : Array[Array[ProjectedToolArg]] = []
  for command in tool.commands {
    plans.push(project_command(command, command.subtree is Some(_)))
  }
  let root = tool.root_command
  let root_args = root.map(index => plans[index]).unwrap_or([])
  if root is Some(index) {
    validate_inherited_arg_surfaces(tool.commands[index], root_args, inherited)
    validate_constraint_refs(tool.commands[index], root_args, inherited.names)
  }
  let inherited_here = extend_inherited_global_surfaces(inherited, root_args)
  for index, command in tool.commands {
    if Some(index) == root {
      continue
    }
    validate_inherited_arg_surfaces(command, plans[index], inherited_here)
    validate_constraint_refs(command, plans[index], inherited_here.names)
    if command.subtree is Some(target) {
      validate_tool_inherited_surfaces(
        tools,
        resolve_subtree_tool(tools, target),
        extend_inherited_global_surfaces(inherited_here, plans[index]),
      )
    }
  }
}

///|
fn validate_inherited_surfaces(
  tools : Array[ToolInfo],
) -> Unit raise ToolEmitError {
  let subtree_sources = subtree_tool_sources(tools)
  for tool in tools {
    if !subtree_sources.contains(tool.source_name) {
      validate_tool_inherited_surfaces(tools, tool, { names: [], shorts: [], })
    }
  }
}

///|
fn value_is_name(authored : String) -> String {
  let separator = authored.find("=").unwrap()
  authored[:separator].to_owned()
}

///|
fn constraint_ref_names(constraint : ToolConstraintInfo) -> Array[String] {
  let names = constraint.refs.concat(constraint.lhs).concat(constraint.rhs)
  for
    authored in constraint.value_is
    .concat(constraint.lhs_value_is)
    .concat(constraint.rhs_value_is) {
    names.push(value_is_name(authored))
  }
  names
}

///|
fn validate_constraint_refs(
  command : ToolCommandInfo,
  args : Array[ProjectedToolArg],
  inherited_names : Array[String],
) -> Unit raise ToolEmitError {
  let names = projected_identity_names(args).concat(inherited_names)
  for constraint in command.constraints {
    for name in constraint_ref_names(constraint) {
      if !names.contains(name) {
        emit_fail(
          "Constraint reference '" +
          name +
          "' on command '" +
          command.source_name +
          "' does not resolve to a declared argument",
        )
      }
    }
  }
}

///|
fn emit_globals(args : Array[ProjectedToolArg]) -> String {
  let options = args
    .filter(arg => arg.placement is GlobalOption)
    .map(arg => emit_option(arg))
  let flags = args.filter(arg => arg.placement is GlobalFlag).map(emit_flag)
  "{ options: [" + options.join(", ") + "], flags: [" + flags.join(", ") + "] }"
}

///|
fn emit_descriptor_plumbing(buf : StringBuilder, symbol_scope : String) -> Unit {
  let source =
    #|///|
    #|fn[T] __golem_tool_concat_array(left : Array[T], right : Array[T]) -> Array[T] {
    #|  let result = left.copy()
    #|  for value in right {
    #|    result.push(value)
    #|  }
    #|  result
    #|}
    #|
    #|///|
    #|fn __golem_tool_concat_globals(
    #|  left : @tool.GlobalsDef,
    #|  right : @tool.GlobalsDef,
    #|) -> @tool.GlobalsDef {
    #|  {
    #|    options: __golem_tool_concat_array(left.options, right.options),
    #|    flags: __golem_tool_concat_array(left.flags, right.flags),
    #|  }
    #|}
    #|
    #|///|
    #|fn __golem_tool_rebase_node(
    #|  node : @tool.CommandNodeDef,
    #|  offset : Int,
    #|) -> @tool.CommandNodeDef {
    #|  {
    #|    name: node.name,
    #|    aliases: node.aliases,
    #|    doc: node.doc,
    #|    globals: node.globals,
    #|    subcommands: node.subcommands.map(index => index + offset),
    #|    body: node.body,
    #|    http: node.http,
    #|  }
    #|}
    #|
    #|///|
    #|fn __golem_tool_extract_prepared(def : @tool.ToolDef) -> @tool.ToolDef {
    #|  {
    #|    version: def.version,
    #|    requires_filesystem: def.requires_filesystem,
    #|    http_mount: def.http_mount,
    #|    commands: def.commands[1:].map(node => {
    #|      __golem_tool_rebase_node(node, -1)
    #|    }),
    #|  }
    #|}
    #|
    #|///|
    #|fn __golem_tool_append_prepared(
    #|  def : @tool.ToolDef,
    #|  child : @tool.ToolDef,
    #|) -> @tool.ToolDef {
    #|  let offset = def.commands.length()
    #|  let commands = def.commands.copy()
    #|  let root = commands[0]
    #|  commands[0] = {
    #|    name: root.name,
    #|    aliases: root.aliases,
    #|    doc: root.doc,
    #|    globals: root.globals,
    #|    subcommands: __golem_tool_concat_array(root.subcommands, [offset]),
    #|    body: root.body,
    #|    http: root.http,
    #|  }
    #|  for node in child.commands {
    #|    commands.push(__golem_tool_rebase_node(node, offset))
    #|  }
    #|  { version: def.version, requires_filesystem: def.requires_filesystem, http_mount: def.http_mount, commands }
    #|}
    #|
    #|
  if symbol_scope.is_empty() {
    buf.write_string(source)
  } else {
    buf.write_string(
      source.replace_all(
        old="__golem_tool_",
        new=descriptor_symbol_prefix(symbol_scope),
      ),
    )
  }
}

///|
fn emit_descriptor(
  buf : StringBuilder,
  tool : ToolInfo,
  tools : Array[ToolInfo],
  symbol_scope : String,
  include_invoker : Bool,
) -> Unit raise ToolEmitError {
  let plans : Array[Array[ProjectedToolArg]] = []
  for command in tool.commands {
    plans.push(project_command(command, command.subtree is Some(_)))
  }
  buf.write_string(
    "///|\nfn " +
    raw_descriptor_name(tool, symbol_scope) +
    "() -> @tool.ToolDef {\n  try {\n    let def : @tool.ToolDef = { version: \"" +
    escape_string_lit(tool.version.unwrap_or("0.0.0")) +
    "\", requires_filesystem: " +
    tool.requires_filesystem.to_string() +
    ", http_mount: " +
    tool_mount_str(tool.http_mount) +
    ", commands: [\n",
  )
  let root = tool.root_command
  let root_args = root
    .map(i => plans[i])
    .unwrap_or([])
    .concat(root_global_args(tool, plans))
  let globals_options = root_args
    .filter(a => a.placement is GlobalOption)
    .map(arg => emit_option(arg))
  let globals_flags = root_args
    .filter(a => a.placement is GlobalFlag)
    .map(emit_flag)
  let leaves : Array[Int32] = []
  for i in 0..<tool.commands.length() {
    if Some(i) != root && tool.commands[i].subtree is None {
      leaves.push(i)
    }
  }
  let emitted_leaf_indices : Array[String] = []
  for i in 0..<leaves.length() {
    emitted_leaf_indices.push((i + 1).to_string())
  }
  let root_body = root
    .map(i => emit_body(tool.commands[i], plans[i]))
    .unwrap_or("None")
  let root_aliases = root
    .map(i => emit_strings(tool.commands[i].aliases))
    .unwrap_or(emit_strings(tool.aliases))
  buf.write_string(
    "    { name: \"" +
    escape_string_lit(tool.name) +
    "\", aliases: " +
    root_aliases +
    ", doc: " +
    emit_doc(tool.description, tool.examples) +
    ", globals: { options: [" +
    globals_options.join(", ") +
    "], flags: [" +
    globals_flags.join(", ") +
    "] }, subcommands: [" +
    emitted_leaf_indices.join(", ") +
    "], body: " +
    root_body +
    ", http: " +
    tool_http_str(root.map(i => tool.commands[i].http).flatten()) +
    " },\n",
  )
  for i in leaves {
    let command = tool.commands[i]
    buf.write_string(
      "    { name: \"" +
      escape_string_lit(command.name) +
      "\", aliases: " +
      emit_strings(command.aliases) +
      ", doc: " +
      emit_doc(command.description, command.examples) +
      ", globals: " +
      emit_globals(plans[i]) +
      ", subcommands: [], body: " +
      emit_body(command, plans[i]) +
      ", http: " +
      tool_http_str(command.http) +
      " },\n",
    )
  }
  let has_subtrees = tool.commands.any(command => command.subtree is Some(_))
  buf.write_string(
    "  ] }\n    def\n  } catch { error => abort(\"invalid generated raw tool definition: \" + repr(error)) }\n}\n\n///|\nfn " +
    prepared_descriptor_name(tool, symbol_scope) +
    "(strict_ancestors : @tool.GlobalsDef, parent_globals : @tool.GlobalsDef, override_name : String?, override_doc : @toolCommon.Doc?, override_aliases : Array[String]?, override_http : @toolCommon.CommandHttp?) -> @tool.ToolDef {\n  try {\n    let carrier : @tool.ToolDef = { version: \"" +
    escape_string_lit(tool.version.unwrap_or("0.0.0")) +
    "\", requires_filesystem: " +
    tool.requires_filesystem.to_string() +
    ", http_mount: " +
    tool_mount_str(tool.http_mount) +
    ", commands: [{ name: \"__golem_ancestry\", aliases: [], doc: { summary: \"\", description: \"\", examples: [] }, globals: strict_ancestors, subcommands: [], body: None, http: None }] }\n    let prepared = " +
    descriptor_helper_name(symbol_scope, "extract_prepared") +
    "(carrier.graft_subtree(" +
    raw_descriptor_name(tool, symbol_scope) +
    "(), \"" +
    escape_string_lit(tool.name) +
    "\", parent_globals, override_name, override_doc, override_aliases, override_http?))\n",
  )
  if has_subtrees {
    buf.write_string(
      "    let descendant_ancestors = " +
      descriptor_helper_name(symbol_scope, "concat_globals") +
      "(strict_ancestors, prepared.commands[0].globals)\n",
    )
  }
  buf.write_string("    let def = prepared\n")
  for i, command in tool.commands {
    if command.subtree is Some(target) {
      let child = resolve_subtree_tool(tools, target)
      let override_name = if command.explicit_name {
        "Some(\"" + escape_string_lit(command.name) + "\")"
      } else {
        "None"
      }
      let override_doc = if command.description.is_empty() {
        "None"
      } else {
        "Some(" + emit_doc(command.description, command.examples) + ")"
      }
      let override_aliases = if command.aliases.is_empty() {
        "None"
      } else {
        "Some(" + emit_strings(command.aliases) + ")"
      }
      buf.write_string(
        "    let child = " +
        prepared_descriptor_name(child, symbol_scope) +
        "(descendant_ancestors, " +
        emit_globals(plans[i]) +
        ", " +
        override_name +
        ", " +
        override_doc +
        ", " +
        override_aliases +
        ", " +
        tool_http_str(command.http) +
        ")\n    let def = " +
        descriptor_helper_name(symbol_scope, "append_prepared") +
        "(def, child)\n",
      )
    }
  }
  buf.write_string(
    "    def\n  } catch { error => abort(\"invalid generated prepared tool definition: \" + repr(error)) }\n}\n\n///|\nfn " +
    descriptor_name(tool, symbol_scope) +
    "() -> @tool.ToolDef {\n  try {\n    " +
    prepared_descriptor_name(tool, symbol_scope) +
    "({ options: [], flags: [] }, { options: [], flags: [] }, None, None, None, None).normalize_inherited_globals()\n  } catch { error => abort(\"invalid generated tool definition: \" + repr(error)) }\n}\n\n",
  )
  if include_invoker {
    emit_invoker(buf, tool, tools, plans, leaves, symbol_scope)
  }
}

///|
fn output_stream_source(command : ToolCommandInfo) -> String? {
  for pair in command.params {
    if pair.1 == Hidden(OutputStream) ||
      pair.1 == LabelledHidden(OutputStream) ||
      pair.1 == OptionalHidden(OutputStream) ||
      pair.1 == LabelledOptionalHidden(OutputStream) {
      return Some(pair.0)
    }
  }
  None
}

///|
fn error_stream_source(command : ToolCommandInfo) -> String? {
  for pair in command.params {
    if pair.1 == Hidden(ErrorStream) ||
      pair.1 == LabelledHidden(ErrorStream) ||
      pair.1 == OptionalHidden(ErrorStream) ||
      pair.1 == LabelledOptionalHidden(ErrorStream) {
      return Some(pair.0)
    }
  }
  None
}

///|
fn input_stream_source(command : ToolCommandInfo) -> String? {
  for pair in command.params {
    if pair.1 == Hidden(InputStream) ||
      pair.1 == LabelledHidden(InputStream) ||
      pair.1 == OptionalHidden(InputStream) ||
      pair.1 == LabelledOptionalHidden(InputStream) {
      return Some(pair.0)
    }
  }
  None
}

///|
fn has_optional_input_stream(command : ToolCommandInfo) -> Bool {
  command.params.any(pair => {
    pair.1 == OptionalHidden(InputStream) ||
    pair.1 == LabelledOptionalHidden(InputStream)
  })
}

///|
fn emit_invocation_value(command : ToolCommandInfo, value : String) -> String {
  ignore(command)
  "Ok(@tool.invocation_result_wire(" +
  value +
  ") catch { @types.ToolError::InvalidResult(message) => return Err(@types.ToolError::InvalidResult(message))\nerror => raise error })"
}

///|
fn emit_empty_invocation(command : ToolCommandInfo) -> String {
  ignore(command)
  "Ok(@tool.invocation_result_empty())"
}

///|
fn error_payload_binding_name(index : Int32) -> String {
  "__golem_error_payload_" + index.to_string()
}

///|
fn error_payload_binding_names(
  fields : Array[(String, ParamType)],
) -> Array[String] {
  let names : Array[String] = []
  for index, _ in fields {
    names.push(error_payload_binding_name(index))
  }
  names
}

///|
fn error_payload_bindings(error : ToolErrorCaseInfo) -> String {
  guard error.payload is Multi(fields, _) else { return "" }
  let bindings : Array[String] = []
  for index, field in fields {
    let binding = error_payload_binding_name(index)
    bindings.push(
      if error.payload_field_labels.get(index) == Some(true) {
        field.0 + "=" + binding
      } else {
        binding
      },
    )
  }
  bindings.join(", ")
}

///|
fn emit_custom_error(command : ToolCommandInfo, error_value : String) -> String {
  let cases = command.errors.map(error => {
    let (pattern, payload) = match error.payload {
      VariantPayload::None => (error.name, "@tool.encode_wire_result(())")
      Single(_) => {
        let binding = error.payload_label.unwrap_or("__golem_payload")
        (
          error.name +
          "(" +
          binding +
          (if error.payload_label is Some(_) { "~" } else { "" }) +
          ")",
          "@tool.encode_wire_result(" + binding + ")",
        )
      }
      Multi(fields, _) => {
        let bindings = error_payload_bindings(error)
        let schema_fields = fields.map(field => {
          "{ name: \"" +
          escape_string_lit(field.0) +
          "\", body: @schema.append_wire_type_with(__golem_error_schema, (@schema.TypeTag::{  } : @schema.TypeTag[" +
          emit_type(field.1) +
          "])), metadata: @schema.empty_wire_metadata() }"
        })
        let values = error_payload_binding_names(fields).join(", ")
        (
          error.name + "(" + bindings + ")",
          "{ let __golem_error_schema = @schema.WireTypeEncoder::new(); let __golem_error_root = __golem_error_schema.push(@types.SchemaTypeBody::RecordType([" +
          schema_fields.join(", ") +
          "])); @types.TypedSchemaValue::{ graph: { type_nodes: __golem_error_schema.nodes, defs: __golem_error_schema.defs, root: __golem_error_root }, value: @schema.into_wire_payload_record_async([" +
          values +
          "]) } }",
        )
      }
    }
    pattern +
    " => { let payload = " +
    payload +
    " catch { @types.ToolError::InvalidResult(message) => return Err(@types.ToolError::InvalidResult(message))\nerror => raise error }\nErr(@types.ToolError::CustomError({ name: \"" +
    escape_string_lit(moonbit_name_to_kebab_case(error.name)) +
    "\", payload })) }"
  })
  "match " + error_value + " {\n" + cases.join("\n") + "\n}"
}

///|
fn emit_raised_error_capture(command : ToolCommandInfo) -> String {
  command.errors
  .map(error => {
    match error.payload {
      VariantPayload::None => error.name + " => Err(" + error.name + ")"
      Single(_) => {
        let binding = error.payload_label.unwrap_or("payload")
        let suffix = if error.payload_label is Some(_) { "~" } else { "" }
        error.name +
        "(" +
        binding +
        suffix +
        ") => Err(" +
        error.name +
        "(" +
        binding +
        suffix +
        "))"
      }
      Multi(_, _) => {
        let bindings = error_payload_bindings(error)
        error.name +
        "(" +
        bindings +
        ") => Err(" +
        error.name +
        "(" +
        bindings +
        "))"
      }
    }
  })
  .join("\n")
}

///|
fn emit_success_call(command : ToolCommandInfo, call : String) -> String {
  if command.error_type is Some(_) {
    if command.error_via_result {
      "match " +
      call +
      " { Ok(__golem_value) => " +
      (if is_unit(command.success_type) {
        emit_empty_invocation(command)
      } else {
        emit_invocation_value(command, "__golem_value")
      }) +
      "\nErr(error) => " +
      emit_custom_error(command, "error") +
      " }"
    } else {
      "let __golem_outcome = try { Ok(" +
      call +
      ") } catch { " +
      emit_raised_error_capture(command) +
      " }\nmatch __golem_outcome { Ok(__golem_value) => " +
      (if is_unit(command.success_type) {
        emit_empty_invocation(command)
      } else {
        emit_invocation_value(command, "__golem_value")
      }) +
      "\nErr(error) => " +
      emit_custom_error(command, "error") +
      " }"
    }
  } else if is_unit(command.success_type) {
    "let _ = " + call + "; " + emit_empty_invocation(command)
  } else {
    "let __golem_value = " +
    call +
    "; " +
    emit_invocation_value(command, "__golem_value")
  }
}

///|
fn subtree_dispatch_names(
  command : ToolCommandInfo,
  child : ToolInfo,
) -> Array[String] {
  let aliases = if command.aliases.is_empty() {
    child.root_command.map(index => child.commands[index].aliases).unwrap_or([])
  } else {
    command.aliases
  }
  [command.name].concat(aliases)
}

///|
fn direct_input_args(
  args : Array[ProjectedToolArg],
  inherited : Array[ProjectedToolArg],
) -> Array[ProjectedToolArg] {
  let inherited_names = projected_identity_names(inherited)
  let own = without_captured_args(args, inherited_names)
  let fields = inherited.copy()
  for arg in own {
    if arg.placement is GlobalOption {
      fields.push(arg)
    }
  }
  for arg in own {
    if arg.placement is GlobalFlag {
      fields.push(arg)
    }
  }
  for arg in own {
    if arg.placement is Positional {
      fields.push(arg)
    }
  }
  for arg in own {
    if arg.placement is Tail {
      fields.push(arg)
    }
  }
  for arg in own {
    if arg.placement is Option {
      fields.push(arg)
    }
  }
  for arg in own {
    if arg.placement is Flag {
      fields.push(arg)
    }
  }
  fields
}

///|
fn direct_field_index(
  arg : ProjectedToolArg,
  fields : Array[ProjectedToolArg],
) -> Int32 {
  let identities = projected_arg_identity_names(arg)
  for index, field in fields {
    if projected_arg_identity_names(field).any(name => identities.contains(name)) {
      return index
    }
  }
  abort("projected tool argument is absent from its direct wire record")
}

///|
fn direct_input_expr(type_ : ParamType, index : String, text : Bool) -> String {
  if !text {
    return "@schema.FromWire::read_wire(__golem_reader, " + index + ")"
  }
  match type_ {
    Simple("String") =>
      "match @schema.wire_node(__golem_reader, " +
      index +
      ") { @types.SchemaValueNode::TextValue(value) => value.text; _ => raise @schema.WireError::Invalid(\"expected text value\") }"
    Optional(inner) =>
      "match @schema.wire_node(__golem_reader, " +
      index +
      ") { @types.SchemaValueNode::OptionValue(None) => None; @types.SchemaValueNode::OptionValue(Some(__golem_child)) => Some(" +
      direct_input_expr(inner, "__golem_child", true) +
      "); _ => raise @schema.WireError::Invalid(\"expected option value\") }"
    List(inner) =>
      "match @schema.wire_node(__golem_reader, " +
      index +
      ") { @types.SchemaValueNode::ListValue(children) => children.map(__golem_child => { " +
      direct_input_expr(inner, "__golem_child", true) +
      " }); _ => raise @schema.WireError::Invalid(\"expected list value\") }"
    _ => "@schema.FromWire::read_wire(__golem_reader, " + index + ")"
  }
}

///|
fn emit_invoker(
  buf : StringBuilder,
  tool : ToolInfo,
  tools : Array[ToolInfo],
  plans : Array[Array[ProjectedToolArg]],
  leaves : Array[Int32],
  symbol_scope : String,
) -> Unit raise ToolEmitError {
  ignore(symbol_scope)
  emit_context_invoker(
    buf,
    tool,
    tools,
    plans,
    leaves,
    "__golem_tool_invoke_" + tool.source_name,
    [],
  )
}

///|
fn emit_context_invoker(
  buf : StringBuilder,
  tool : ToolInfo,
  tools : Array[ToolInfo],
  plans : Array[Array[ProjectedToolArg]],
  leaves : Array[Int32],
  name : String,
  ancestor_globals : Array[ProjectedToolArg],
) -> Unit raise ToolEmitError {
  let own_globals = tool.root_command
    .map(index => {
      plans[index]
      .filter(arg => arg.placement is GlobalOption)
      .concat(plans[index].filter(arg => arg.placement is GlobalFlag))
    })
    .unwrap_or([])
    .concat(root_global_args(tool, plans))
  let root_globals = ancestor_globals.concat(
    without_captured_args(
      own_globals,
      projected_identity_names(ancestor_globals),
    ),
  )
  buf.write_string(
    "///|\n#warnings(\"-alert_wit_bindgen\")\nasync fn " +
    name +
    "(__golem_command_path : Array[String], __golem_input : @types.TypedSchemaValue, __golem_stdin : @asyncCore.Stream[Byte]?, __golem_stdout : @tool.ProviderOutput?, __golem_stderr : @tool.ProviderOutput?, __golem_context : @tool.InvocationContext) -> Result[@toolCommon.InvocationResult, @types.ToolError] {\n",
  )
  for index, command in tool.commands {
    if command.subtree is Some(target) {
      let child = resolve_subtree_tool(tools, target)
      let names = subtree_dispatch_names(command, child)
      buf.write_string(
        "  if __golem_command_path.length() > 0 && " +
        emit_strings(names) +
        ".contains(__golem_command_path[0]) {\n    return " +
        name +
        "_subtree_" +
        index.to_string() +
        "(__golem_command_path[1:].to_owned(), __golem_input, __golem_stdin, __golem_stdout, __golem_stderr, __golem_context)\n  }\n",
      )
    }
  }
  let commands : Array[(Int32, Int32)] = []
  if tool.root_command is Some(root) {
    commands.push((0, root))
  }
  for out_index, command_index in leaves {
    commands.push((out_index + 1, command_index))
  }
  for pair in commands {
    let command = tool.commands[pair.1]
    let args = plans[pair.1]
    let inherited = if Some(pair.1) == tool.root_command {
      ancestor_globals
    } else {
      root_globals
    }
    let command_context = "tool " + tool.name + " command " + command.name
    let path_condition = if Some(pair.1) == tool.root_command {
      "__golem_command_path.length() == 0"
    } else {
      "__golem_command_path.length() == 1 && " +
      emit_strings([command.name].concat(command.aliases)) +
      ".contains(__golem_command_path[0])"
    }
    let fields = direct_input_args(args, inherited)
    let required_attachments = args.filter(arg => {
      arg.required &&
      (
        arg.placement is Hidden(InputStream) ||
        arg.placement is Hidden(OutputStream) ||
        arg.placement is Hidden(ErrorStream)
      )
    })
    let preflight = StringBuilder()
    for arg in required_attachments {
      let (variable, description) = if arg.placement is Hidden(InputStream) {
        ("__golem_stdin", "stdin")
      } else if arg.placement is Hidden(ErrorStream) {
        ("__golem_stderr", "stderr")
      } else {
        ("__golem_stdout", "stdout")
      }
      preflight.write_string(
        "    if " +
        variable +
        " is None { return @tool.reject_wire_invocation(__golem_input, __golem_stdin, @types.ToolError::InvalidInput(\"required " +
        description +
        " stream is missing\")) }\n",
      )
    }
    buf.write_string(
      "  if " +
      path_condition +
      " {\n" +
      preflight.to_string() +
      "    let __golem_reader = @schema.WireReader::new(__golem_input.value)\n    let __golem_fields = @schema.wire_record(__golem_reader, __golem_input.value.root, " +
      fields.length().to_string() +
      ", \"" +
      escape_string_lit(command_context) +
      "\") catch { __golem_error => {\n      __golem_reader.abort()\n      return @tool.reject_undecoded_invocation(__golem_stdin, @types.ToolError::InvalidInput(\"" +
      escape_string_lit(command_context) +
      ": \" + repr(__golem_error)))\n    } }\n",
    )
    if input_stream_source(command) is None {
      buf.write_string(
        "    if __golem_stdin is Some(_) {\n      __golem_reader.abort()\n      return @tool.reject_undecoded_invocation(__golem_stdin, @types.ToolError::InvalidInput(\"command does not accept a stdin stream\"))\n    }\n",
      )
    }
    if output_stream_source(command) is None {
      buf.write_string(
        "    if __golem_stdout is Some(_) {\n      __golem_reader.abort()\n      return @tool.reject_undecoded_invocation(__golem_stdin, @types.ToolError::InvalidInput(\"command does not accept a stdout stream\"))\n    }\n",
      )
    }
    if error_stream_source(command) is None {
      buf.write_string(
        "    if __golem_stderr is Some(_) {\n      __golem_reader.abort()\n      return @tool.reject_undecoded_invocation(__golem_stdin, @types.ToolError::InvalidInput(\"command does not accept a stderr stream\"))\n    }\n",
      )
    }
    let used_fields : Array[Int32] = []
    for arg in args {
      match arg.placement {
        Hidden(_) => ()
        _ => {
          let field_index = direct_field_index(arg, fields)
          used_fields.push(field_index)
          let text = fields[field_index].info
            .map(info => {
              info.regex is Some(_) ||
              info.min_length is Some(_) ||
              info.max_length is Some(_)
            })
            .unwrap_or(false)
          buf.write_string(
            "    let " +
            arg.source +
            " : " +
            emit_type(arg.type_.unwrap()) +
            " = (" +
            direct_input_expr(
              arg.type_.unwrap(),
              "__golem_fields[" + field_index.to_string() + "]",
              text,
            ) +
            ") catch { __golem_error => {\n      __golem_reader.abort()\n      return @tool.reject_undecoded_invocation(__golem_stdin, @types.ToolError::InvalidInput(\"" +
            escape_string_lit(command_context) +
            ": failed decoding `" +
            escape_string_lit(inherited_canonical_name(arg, inherited)) +
            "`: \" + repr(__golem_error)))\n    } }\n",
          )
        }
      }
    }
    let unused_fields : Array[String] = []
    for index, field in fields {
      if !used_fields.contains(index) {
        let variable = "__golem_unused_" + index.to_string()
        unused_fields.push(variable)
        let text = field.info
          .map(info => {
            info.regex is Some(_) ||
            info.min_length is Some(_) ||
            info.max_length is Some(_)
          })
          .unwrap_or(false)
        buf.write_string(
          "    let " +
          variable +
          " : " +
          emit_type(field.type_.unwrap()) +
          " = (" +
          direct_input_expr(
            field.type_.unwrap(),
            "__golem_fields[" + index.to_string() + "]",
            text,
          ) +
          ") catch { error => { __golem_reader.abort(); return @tool.reject_undecoded_invocation(__golem_stdin, @types.ToolError::InvalidInput(repr(error))) } }\n",
        )
      }
    }
    buf.write_string(
      "    __golem_reader.finish() catch { __golem_error => {\n      return @tool.reject_undecoded_invocation(__golem_stdin, @types.ToolError::InvalidInput(\"" +
      escape_string_lit(command_context) +
      ": \" + repr(__golem_error)))\n    } }\n",
    )
    for variable in unused_fields {
      buf.write_string("    @schema.release_wire(" + variable + ")\n")
    }
    for arg in args {
      match arg.placement {
        Hidden(InputStream) =>
          if arg.required {
            buf.write_string(
              "    let " +
              arg.source +
              " = match __golem_stdin {\n      Some(__golem_stream) => __golem_stream\n      None => return @tool.reject_undecoded_invocation(__golem_stdin, @types.ToolError::InvalidInput(\"required stdin stream is missing\"))\n    }\n",
            )
          } else {
            buf.write_string("    let " + arg.source + " = __golem_stdin\n")
          }
        Hidden(OutputStream) =>
          if arg.required {
            buf.write_string(
              "    let " +
              arg.source +
              " = match __golem_stdout {\n      Some(__golem_output) => __golem_output\n      None => return @tool.reject_undecoded_invocation(__golem_stdin, @types.ToolError::InvalidInput(\"required stdout stream is missing\"))\n    }\n",
            )
          } else {
            buf.write_string("    let " + arg.source + " = __golem_stdout\n")
          }
        Hidden(ErrorStream) =>
          if arg.required {
            buf.write_string(
              "    let " +
              arg.source +
              " = match __golem_stderr {\n      Some(__golem_output) => __golem_output\n      None => return @tool.reject_undecoded_invocation(__golem_stdin, @types.ToolError::InvalidInput(\"required stderr stream is missing\"))\n    }\n",
            )
          } else {
            buf.write_string("    let " + arg.source + " = __golem_stderr\n")
          }
        _ => ()
      }
    }
    let invocation = tool.source_name +
      "::" +
      command.source_name +
      "(" +
      ({
        let emitted_call_args : Array[String] = []
        for arg in args {
          let value = if arg.placement is Hidden(InvocationContext) {
            "__golem_context"
          } else {
            arg.source
          }
          emitted_call_args.push(value + arg.call_suffix)
        }
        emitted_call_args.join(", ")
      }) +
      ")"
    buf.write_string(
      "    return { " + emit_success_call(command, invocation) + " }\n  }\n",
    )
  }
  buf.write_string(
    "  @tool.reject_wire_invocation(__golem_input, __golem_stdin, @types.ToolError::InvalidCommandPath(__golem_command_path))\n}\n\n",
  )
  for index, command in tool.commands {
    if command.subtree is Some(target) {
      let child = resolve_subtree_tool(tools, target)
      let child_plans = child.commands.map(command => {
        project_command(command, command.subtree is Some(_))
      })
      let child_leaves : Array[Int32] = []
      for i, child_command in child.commands {
        if Some(i) != child.root_command && child_command.subtree is None {
          child_leaves.push(i)
        }
      }
      let graft_globals = plans[index]
        .filter(arg => arg.placement is GlobalOption)
        .concat(plans[index].filter(arg => arg.placement is GlobalFlag))
      let inherited = root_globals.concat(
        without_captured_args(
          graft_globals,
          projected_identity_names(root_globals),
        ),
      )
      emit_context_invoker(
        buf,
        child,
        tools,
        child_plans,
        child_leaves,
        name + "_subtree_" + index.to_string(),
        inherited,
      )
    }
  }
}

///|
fn emit_tool_error_schema(
  buf : StringBuilder,
  error_type : ParamType,
  errors : Array[ToolErrorCaseInfo],
) -> Unit {
  let type_name = emit_type(error_type)
  buf.write_string(
    "///|\n#warnings(\"-unused_try\")\npub impl @tool.ToolErrorSchema for " +
    type_name +
    " with error_cases() {\n  try {\n    Ok(" +
    emit_error_cases(errors) +
    ")\n  } catch {\n    __golem_error => Err(@tool.ToolBuildError::schema_model(__golem_error.to_string()))\n  }\n}\n\n",
  )
  buf.write_string(
    "///|\npub impl @tool.ToolErrorSchema for " +
    type_name +
    " with to_error_payload_value(self) {\n  match self {\n",
  )
  for error in errors {
    let (pattern, payload) = match error.payload {
      VariantPayload::None =>
        (error.name, "@schema.try_into_typed_schema_value(())")
      Single(_) => {
        let binding = error.payload_label.unwrap_or("__golem_payload")
        (
          error.name +
          "(" +
          binding +
          (if error.payload_label is Some(_) { "~" } else { "" }) +
          ")",
          "@schema.try_into_typed_schema_value(" + binding + ")",
        )
      }
      Multi(fields, _) => {
        let bindings = error_payload_bindings(error)
        let graphs = fields.map(field => {
          "@schema.into_schema_graph((@schema.TypeTag::{  } : @schema.TypeTag[" +
          emit_type(field.1) +
          "]))"
        })
        let schema_fields : Array[String] = []
        for index, field in fields {
          schema_fields.push(
            "@model.field(\"" +
            escape_string_lit(field.0) +
            "\", (" +
            graphs[index] +
            ").root)",
          )
        }
        let values = error_payload_binding_names(fields).map(name => {
          "@schema.to_value_as(" + name + ")"
        })
        (
          error.name + "(" + bindings + ")",
          "@model.TypedSchemaValue::{ graph: { defs: @model.merge_graph_defs([" +
          graphs.join(", ") +
          "]), root: @model.schema_type(@model.SchemaTypeBody::Record([" +
          schema_fields.join(", ") +
          "])) }, value: @model.SchemaValue::Record([" +
          values.join(", ") +
          "]) }",
        )
      }
    }
    buf.write_string(
      "    " +
      pattern +
      " => try { Ok((\"" +
      escape_string_lit(moonbit_name_to_kebab_case(error.name)) +
      "\", " +
      payload +
      ")) } catch { __golem_error => Err(__golem_error.to_string()) }\n",
    )
  }
  buf.write_string("  }\n}\n\n")
  buf.write_string(
    "///|\npub impl @tool.ToolErrorSchema for " +
    type_name +
    " with from_error_payload_value(__golem_name, __golem_value) {\n  match __golem_name {\n",
  )
  for error in errors {
    let wire_name = escape_string_lit(moonbit_name_to_kebab_case(error.name))
    match error.payload {
      VariantPayload::None | Single(_) => {
        let payload_type = match error.payload {
          VariantPayload::None => "Unit"
          Single(pt) => emit_type(pt)
          Multi(_, _) => abort("unreachable")
        }
        let error_value = match error.payload {
          VariantPayload::None => error.name
          Single(_) =>
            error.name +
            "(" +
            error.payload_label.map(label => label + "=").unwrap_or("") +
            "__golem_payload)"
          Multi(_, _) => abort("unreachable")
        }
        buf.write_string(
          "    \"" +
          wire_name +
          "\" => {\n      let __golem_decoded : " +
          payload_type +
          "? = try { Some(@schema.from_value_as(__golem_value.value)) } catch { _ => None }\n      if __golem_decoded is Some(__golem_payload) { return Ok(" +
          error_value +
          ") }\n      Err(\"remote tool error payload is malformed for case `" +
          wire_name +
          "`\")\n    }\n",
        )
      }
      Multi(fields, _) => {
        let decode_lines = StringBuilder()
        for index, field in fields {
          decode_lines.write_string(
            "      let " +
            error_payload_binding_name(index) +
            " : " +
            emit_type(field.1) +
            " = @schema.from_value_as(@schema.record_field(__golem_fields, " +
            index.to_string() +
            ", \"" +
            wire_name +
            "\"))\n",
          )
        }
        let args = error_payload_bindings(error)
        buf.write_string(
          "    \"" +
          wire_name +
          "\" => try {\n      let __golem_fields = @schema.expect_record(__golem_value.value, \"" +
          wire_name +
          "\")\n" +
          decode_lines.to_string() +
          "      Ok(" +
          error.name +
          "(" +
          args +
          "))\n    } catch { _ => Err(\"remote tool error payload is malformed for case `" +
          wire_name +
          "`\") }\n",
        )
      }
    }
  }
  buf.write_string(
    "    _ => Err(\"unknown remote tool error case `\" + __golem_name + \"`\")\n  }\n}\n\n",
  )
  buf.write_string(
    "///|\nextend " +
    type_name +
    " with @tool.ToolErrorSchema::{error_cases, to_error_payload_value}\n\n",
  )
}

///|
fn emit_tool_error_schemas(
  buf : StringBuilder,
  tools : Array[ToolInfo],
) -> Unit {
  let emitted : Map[String, Unit] = Map([])
  for tool in tools {
    for command in tool.commands {
      if command.error_type is Some(error_type) {
        let type_name = emit_type(error_type)
        if !emitted.contains(type_name) {
          emitted[type_name] = ()
          emit_tool_error_schema(buf, error_type, command.errors)
        }
      }
    }
  }
}

///|
fn subtree_tool_sources(
  tools : Array[ToolInfo],
) -> Map[String, Unit] raise ToolEmitError {
  let sources : Map[String, Unit] = Map([])
  for tool in tools {
    for command in tool.commands {
      if command.subtree is Some(target) {
        sources[resolve_subtree_tool(tools, target).source_name] = ()
      }
    }
  }
  sources
}

///|
#alias(generate_function_registration)
pub fn generate_tool_registration(
  tools : Array[ToolInfo],
) -> @list.List[@syntax.Impl] raise ToolEmitError {
  let buf = StringBuilder()
  emit_tool_descriptor_support(buf, tools, "", true, true)
  let subtree_sources = subtree_tool_sources(tools)
  for tool in tools {
    if !subtree_sources.contains(tool.source_name) {
      emit_wire_tool_descriptor(buf, tool, tools)
    }
  }
  if tools.length() > 0 {
    buf.write_string("///|\nfn init {\n  try {\n")
    for tool in tools {
      if subtree_sources.contains(tool.source_name) {
        continue
      }
      buf.write_string(
        "    @tool.register_wire_tool_invoker(" +
        "__golem_tool_wire_" +
        tool.source_name +
        "(), __golem_tool_invoke_" +
        tool.source_name +
        ")\n",
      )
    }
    buf.write_string(
      "  } catch { error => abort(\"failed to register generated tools: \" + repr(error)) }\n}\n",
    )
  }
  parse_generated_impls(buf.to_string(), "tool registration")
}

///|
fn emit_tool_descriptor_support(
  buf : StringBuilder,
  tools : Array[ToolInfo],
  symbol_scope : String,
  include_invokers : Bool,
  include_error_schemas : Bool,
) -> Unit raise ToolEmitError {
  validate_subtree_cycles(tools)
  validate_inherited_surfaces(tools)
  for tool in tools {
    validate_sibling_commands(tools, tool)
  }
  if include_error_schemas {
    emit_tool_error_schemas(buf, tools)
  }
  if tools.length() > 0 {
    emit_descriptor_plumbing(buf, symbol_scope)
  }
  for tool in tools {
    emit_descriptor(buf, tool, tools, symbol_scope, include_invokers)
  }
}

///|
fn client_args(
  own : Array[ProjectedToolArg],
  inherited : Array[ProjectedToolArg],
) -> Array[ProjectedToolArg] {
  let result : Array[ProjectedToolArg] = []
  let inherited_identities : Map[String, Unit] = Map([])
  for arg in inherited {
    for name in projected_arg_identity_names(arg) {
      inherited_identities[name] = ()
    }
    if !(arg.placement is Hidden(_)) {
      result.push(arg)
    }
  }
  for arg in own {
    if !projected_arg_identity_names(arg).any(name => {
        inherited_identities.contains(name)
      }) &&
      !(arg.placement is Hidden(InvocationContext | OutputStream | ErrorStream)) {
      result.push(arg)
    }
  }
  result
}

///|
fn without_captured_args(
  args : Array[ProjectedToolArg],
  captured : Array[String],
) -> Array[ProjectedToolArg] {
  args.filter(arg => {
    !projected_arg_identity_names(arg).any(name => captured.contains(name))
  })
}

///|
fn wrapper_name(root : ToolInfo, path : Array[String]) -> String {
  root.client_pascal_case() + path.map(wire_to_pascal_case).join("") + "Client"
}

///|
fn register_client_type_name(
  generated : Map[String, Array[String]],
  identifier : String,
  path : Array[String],
) -> Unit raise ToolEmitError {
  match generated.get(identifier) {
    Some(previous) if previous != path =>
      emit_fail(
        "Generated tool client type '" +
        identifier +
        "' collides for command paths '" +
        previous.join("/") +
        "' and '" +
        path.join("/") +
        "'; use a different name= override to disambiguate them",
      )
    _ => generated[identifier] = path
  }
}

///|
fn validate_client_scope_type_names(
  root : ToolInfo,
  current : ToolInfo,
  tools : Array[ToolInfo],
  path : Array[String],
  generated : Map[String, Array[String]],
) -> Unit raise ToolEmitError {
  for index, command in current.commands {
    if Some(index) == current.root_command {
      continue
    }
    if command.subtree is Some(target) {
      let command_path = path.concat([command.name])
      register_client_type_name(
        generated,
        wrapper_name(root, command_path),
        [root.name].concat(command_path),
      )
      validate_client_scope_type_names(
        root,
        resolve_subtree_tool(tools, target),
        tools,
        command_path,
        generated,
      )
    }
  }
}

///|
fn validate_client_type_names(
  tools : Array[ToolInfo],
  subtree_sources : Map[String, Unit],
) -> Unit raise ToolEmitError {
  let generated : Map[String, Array[String]] = Map([])
  for tool in tools {
    if subtree_sources.contains(tool.source_name) {
      continue
    }
    register_client_type_name(generated, tool.client_pascal_case() + "Client", [
      tool.name,
    ])
    validate_client_scope_type_names(tool, tool, tools, [], generated)
  }
}

///|
fn emit_tool_client_method(
  buf : StringBuilder,
  receiver : String,
  command : ToolCommandInfo,
  args : Array[ProjectedToolArg],
  path : Array[String],
  fields : Array[ProjectedToolArg],
  captured : Array[ProjectedToolArg],
  has_prefix : Bool,
) -> Unit {
  emit_accepted_tool_client_methods(
    buf, receiver, command, args, path, fields, captured, has_prefix,
  )
  let signature = args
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
  let error = command.error_type.map(emit_type).unwrap_or("@tool.NoToolError")
  let success = command.success_type.map(emit_type).unwrap_or("Unit")
  let has_stdout = output_stream_source(command) is Some(_)
  let has_stderr = error_stream_source(command) is Some(_)
  let has_output = has_stdout || has_stderr
  let client_success = if has_output {
    "@tool.TypedToolInvocation[" + success + ", " + error + "]"
  } else {
    success
  }
  buf.write_string(
    "///|\npub async fn " +
    receiver +
    "::" +
    command.source_name +
    "(self : " +
    receiver +
    (if signature.is_empty() { "" } else { ", " + signature }) +
    ") -> Result[" +
    client_success +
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
    input_stream_source(command),
    has_optional_input_stream(command),
  )
  let mut stdin = "None"
  for arg in args {
    match arg.placement {
      Hidden(InputStream) =>
        stdin = if arg.required {
          "Some(" + arg.source + ")"
        } else {
          arg.source
        }
      _ => ()
    }
  }
  let decode_error = emit_wire_client_error_decoder(command)
  if has_output {
    let decode_result = if is_unit(command.success_type) {
      "@tool.decode_wire_result_empty"
    } else {
      "@tool.decode_wire_result_value"
    }
    buf.write_string(
      "  match self.client.start(" +
      emit_strings(path) +
      ", __golem_input, " +
      stdin +
      ", " +
      has_stdout.to_string() +
      ", " +
      has_stderr.to_string() +
      ", " +
      decode_error +
      ") {\n    Err(__golem_error) => Err(__golem_error)\n    Ok(__golem_invocation) => @tool.typed_invocation(__golem_invocation, " +
      has_stdout.to_string() +
      ", " +
      has_stderr.to_string() +
      ", " +
      decode_result +
      ")\n  }\n}\n\n",
    )
    return
  }
  buf.write_string(
    "  match self.client.invoke_and_await_wire(" +
    emit_strings(path) +
    ", __golem_input, " +
    stdin +
    ", " +
    decode_error +
    ") {\n    Err(__golem_error) => Err(__golem_error)\n    Ok(__golem_result) => @tool." +
    (if is_unit(command.success_type) {
      "decode_wire_result_empty"
    } else {
      "decode_wire_result_value"
    }) +
    "(__golem_result) }\n}\n\n",
  )
}

///|
fn emit_subtree_navigation(
  buf : StringBuilder,
  receiver : String,
  child_receiver : String,
  command : ToolCommandInfo,
  args : Array[ProjectedToolArg],
  fields : Array[ProjectedToolArg],
  has_prefix : Bool,
) -> Unit {
  let signature = args
    .map(arg => arg.source + " : " + emit_type(arg.type_.unwrap()))
    .join(", ")
  buf.write_string(
    "///|\npub fn " +
    receiver +
    "::" +
    command.source_name +
    "(self : " +
    receiver +
    (if signature.is_empty() { "" } else { ", " + signature }) +
    ") -> " +
    child_receiver +
    " {\n  let __golem_prefix : Array[&@schema.IntoWire] = " +
    (if has_prefix { "self.prefix.copy()" } else { "[]" }) +
    "\n",
  )
  for arg in fields {
    buf.write_string("  __golem_prefix.push(" + arg.source + ")\n")
  }
  buf.write_string("  { client: self.client, prefix: __golem_prefix }\n}\n\n")
}

///|
fn emit_client_scope(
  buf : StringBuilder,
  root : ToolInfo,
  current : ToolInfo,
  tools : Array[ToolInfo],
  receiver : String,
  path : Array[String],
  captured : Array[ProjectedToolArg],
  has_prefix : Bool,
) -> Unit raise ToolEmitError {
  validate_tool_client_method_names(current)
  let captured_names = projected_identity_names(captured)
  let plans : Array[Array[ProjectedToolArg]] = []
  for command in current.commands {
    plans.push(project_command(command, command.subtree is Some(_)))
  }
  let root_globals = current.root_command
    .map(index => {
      without_captured_args(
        plans[index]
        .filter(arg => arg.placement is GlobalOption)
        .concat(plans[index].filter(arg => arg.placement is GlobalFlag)),
        captured_names,
      )
    })
    .unwrap_or([])
    .concat(
      without_captured_args(root_global_args(current, plans), captured_names),
    )
  if current.root_command is Some(index) {
    let args = without_captured_args(
      client_args(plans[index], []),
      captured_names,
    )
    emit_tool_client_method(
      buf,
      receiver,
      current.commands[index],
      args,
      path,
      direct_input_args(plans[index], captured),
      captured,
      has_prefix,
    )
  }
  for index, command in current.commands {
    if Some(index) != current.root_command {
      let inherited_args = client_args(plans[index], root_globals)
      let args = without_captured_args(inherited_args, captured_names)
      let fields = direct_input_args(
        plans[index],
        captured.concat(root_globals),
      )
      let command_path = path.concat([command.name])
      match command.subtree {
        Some(target) => {
          let child = resolve_subtree_tool(tools, target)
          let child_receiver = wrapper_name(root, command_path)
          buf.write_string(
            "///|\npub(all) struct " +
            child_receiver +
            " { client : @tool.ToolClient; prefix : Array[&@schema.IntoWire] }\n\n///|\npub fn " +
            child_receiver +
            "::drop(self : " +
            child_receiver +
            ") -> Unit { self.client.drop() }\n\n",
          )
          emit_subtree_navigation(
            buf,
            receiver,
            child_receiver,
            command,
            args,
            without_captured_args(fields, captured_names),
            has_prefix,
          )
          emit_client_scope(
            buf, root, child, tools, child_receiver, command_path, fields, true,
          )
        }
        None =>
          emit_tool_client_method(
            buf, receiver, command, args, command_path, fields, captured, has_prefix,
          )
      }
    }
  }
}

///|
#alias(generate_function_client_code)
pub fn generate_tool_client_code(
  tools : Array[ToolInfo],
) -> @list.List[@syntax.Impl] raise ToolEmitError {
  validate_subtree_cycles(tools)
  validate_inherited_surfaces(tools)
  for tool in tools {
    validate_sibling_commands(tools, tool)
  }
  let subtree_sources = subtree_tool_sources(tools)
  validate_client_type_names(tools, subtree_sources)
  let buf = StringBuilder()
  for tool in tools {
    if subtree_sources.contains(tool.source_name) {
      continue
    }
    let client = tool.client_pascal_case() + "Client"
    buf.write_string(
      "///|\npub(all) struct " +
      client +
      " { client : @tool.ToolClient }\n\n///|\npub fn " +
      client +
      "::new() -> " +
      client +
      " { { client: @tool.ToolClient::new(\"" +
      escape_string_lit(tool.name) +
      "\") } }\n\n///|\npub fn " +
      client +
      "::new_for(name : String) -> " +
      client +
      " { { client: @tool.ToolClient::new(name) } }\n\n///|\npub fn " +
      client +
      "::drop(self : " +
      client +
      ") -> Unit { self.client.drop() }\n\n",
    )
    emit_client_scope(buf, tool, tool, tools, client, [], [], false)
  }
  parse_generated_impls(buf.to_string(), "tool clients")
}

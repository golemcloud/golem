///|
/// Parsed information about a config struct annotated with `#derive.config`.
#derive(Debug, Eq)
pub(all) struct ConfigTypeInfo {
  name : String
  package_path : String
  fields : Array[(String, ParamType)]
  field_metadata : Map[String, (String, String?)]
}

///|
/// Parses `#derive.config` annotated struct types from source files.
/// The `package` parameter is the relative path of the package within the project.
pub fn parse_config_types(
  files : Array[(String, String)],
  package_path~ : String = "",
) -> Array[ConfigTypeInfo] raise AgentParseError {
  let results : Array[ConfigTypeInfo] = []
  for pair in files {
    let (_filename, content) = pair
    let (impls, _reports) = @parser.parse_string(content)
    let impl_arr = impls.to_array()
    for impl_ in impl_arr {
      match impl_ {
        TopTypeDef(type_decl) => {
          let mut is_config = false
          let attr_arr = type_decl.attrs.to_array()
          for attr in attr_arr {
            match derive_props(attr, "config") {
              Some([]) => is_config = true
              Some(_) =>
                raise AgentParseError(
                  "#derive.config properties belong on fields, not on '\{type_decl.tycon}'",
                )
              None =>
                if attr.raw.has_prefix("#derive.config(") {
                  raise AgentParseError(
                    "Malformed #derive.config on '\{type_decl.tycon}'",
                  )
                }
            }
          }
          if is_config {
            let name = type_decl.tycon
            if !type_decl.params.is_empty() {
              raise AgentParseError(
                "#derive.config does not support generic types, but '\{name}' has type parameters",
              )
            }
            match type_decl.components {
              Record(fields~) => {
                let result : Array[(String, ParamType)] = []
                let field_metadata : Map[String, (String, String?)] = {}
                let names : Map[String, Unit] = {}
                let field_arr = fields.to_array()
                for field in field_arr {
                  let field_name = field.name.label
                  let field_type = syntax_type_to_param_type(field.ty)
                  let canonical_name = Ref(config_field_name(field_name))
                  let default_value : Ref[String?] = Ref(None)
                  let seen : Map[String, Unit] = {}
                  for attr in field.attrs {
                    match derive_props(attr, "config") {
                      Some([]) =>
                        raise AgentParseError(
                          "Expected config name or default on '\{name}.\{field_name}'",
                        )
                      Some(props) =>
                        for prop in props {
                          match prop_string(prop) {
                            Some((Some(key), raw_value)) if key == "name" ||
                              key == "default" => {
                              if seen.contains(key) {
                                raise AgentParseError(
                                  "Duplicate config \{key} on '\{name}.\{field_name}'",
                                )
                              }
                              seen[key] = ()
                              // Parser string tokens retain escape sequences. Decode the
                              // literal, not the JSON data it contains, before emitting it.
                              let decoded = @json.parse("\"" + raw_value + "\"") catch {
                                _ =>
                                  raise AgentParseError(
                                    "Config \{key} on '\{name}.\{field_name}' requires a JSON-compatible string literal",
                                  )
                              }
                              let value = match decoded {
                                String(value) => value
                                _ =>
                                  abort(
                                    "JSON string literal did not decode to a string",
                                  )
                              }
                              if key == "name" {
                                canonical_name.val = value
                              } else {
                                // Only literal JSON data is portable. Never evaluate a callback.
                                let _ = @json.parse(value) catch {
                                  _ =>
                                    raise AgentParseError(
                                      "Invalid canonical JSON default on '\{name}.\{field_name}'",
                                    )
                                }
                                default_value.val = Some(value)
                              }
                            }
                            _ =>
                              raise AgentParseError(
                                "Expected #derive.config(name=\"...\", default=\"canonical JSON\") on '\{name}.\{field_name}'; defaults must be literal JSON strings",
                              )
                          }
                        }
                      None =>
                        if attr.raw.has_prefix("#derive.config(") {
                          raise AgentParseError(
                            "Malformed #derive.config on '\{name}.\{field_name}'; defaults must be literal JSON strings",
                          )
                        }
                    }
                  }
                  if canonical_name.val.is_empty() ||
                    canonical_name.val.has_prefix("$") ||
                    canonical_name.val.contains(".") ||
                    canonical_name.val.contains("\"") ||
                    canonical_name.val.contains("\\") {
                    raise AgentParseError(
                      "Invalid config field name '\{canonical_name.val}' on '\{name}.\{field_name}'",
                    )
                  }
                  if names.contains(canonical_name.val) {
                    raise AgentParseError(
                      "Duplicate canonical config field '\{canonical_name.val}' on '\{name}'",
                    )
                  }
                  names[canonical_name.val] = ()
                  if is_secret_type(field_type) && default_value.val is Some(_) {
                    raise AgentParseError(
                      "Secret field '\{name}.\{field_name}' cannot have a static default",
                    )
                  }
                  field_metadata[field_name] = (
                    canonical_name.val,
                    default_value.val,
                  )
                  result.push((field_name, field_type))
                }
                results.push({
                  name,
                  package_path,
                  fields: result,
                  field_metadata,
                })
              }
              _ =>
                raise AgentParseError(
                  "#derive.config can only be applied to struct types, but '\{name}' is not a struct",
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
/// Validates that config types referenced by agents exist and are valid.
/// `agent_package` is the relative path of the package containing the agents.
pub fn validate_config_types(
  agents : Array[AgentInfo],
  config_types : Array[ConfigTypeInfo],
  agent_package~ : String = "",
) -> Unit raise AgentParseError {
  // Build a lookup keyed by bare name, but store all config types with that name
  // to detect ambiguity. Also build a qualified lookup for cross-package refs.
  let by_bare_name : Map[String, Array[ConfigTypeInfo]] = Map([])
  let by_qualified : Map[String, ConfigTypeInfo] = Map([])
  for ct in config_types {
    match by_bare_name.get(ct.name) {
      Some(arr) => arr.push(ct)
      None => by_bare_name[ct.name] = [ct]
    }
    // Qualified key: "@pkg_alias.TypeName" — use last segment of package path
    if ct.package_path.length() > 0 {
      let pkg_alias = last_path_segment(ct.package_path)
      by_qualified["@\{pkg_alias}.\{ct.name}"] = ct
    }
  }
  for agent in agents {
    match agent.config_type {
      Some(type_name) => {
        let found = if decode_qualified(type_name) is Some(_) {
          // Qualified reference like "@models.MyConfig"
          by_qualified.get(type_name) is Some(_)
        } else {
          // Bare name — match against same package or unambiguous global
          match by_bare_name.get(type_name) {
            Some(candidates) =>
              candidates.iter().any(fn(ct) { ct.package_path == agent_package })
            None => false
          }
        }
        if !found {
          raise AgentParseError(
            "Agent '\{agent.name}' references config type '\{type_name}' which is not annotated with #derive.config",
          )
        }
      }
      None => ()
    }
  }
  // Cross-package nested config references are not supported: override types,
  // walkers, and `ConfigField` impls are all generated with bare type names into
  // each package, so a nested config field must live in the same package as its
  // owner. Reject qualified references to config types in other packages early
  // (rather than silently treating them as opaque leaves, which would mis-encode
  // the override paths).
  reject_cross_package_config_refs(config_types)
  let config_type_names : Map[String, ConfigTypeInfo] = Map([])
  for ct in config_types {
    config_type_names[ct.name] = ct
  }
  for ct in config_types {
    for (field_name, pt) in ct.fields {
      if pt is Simple(name) &&
        config_type_names.contains(name) &&
        ct.field_metadata.get(field_name) is Some((_, Some(_))) {
        raise AgentParseError(
          "Nested #derive.config field '\{ct.name}.\{field_name}' cannot have a default; put defaults on its leaves or use a #derive.golem_schema data record",
        )
      }
    }
    validate_no_config_cycles(ct.name, ct, config_type_names, [])
  }
}

///|
/// Manifest field names use lowerCamelCase; catalog paths are never recased.
// Keep casing aligned with golem_sdk/schema/config.mbt. The native generator
// cannot import that SDK package's Wasm host bindings.
fn config_field_name(name : String) -> String {
  let buf = StringBuilder()
  let chars : Array[Char] = []
  fn emit(start : Int32, end : Int32) {
    let mut lower_start = start
    if !buf.is_empty() {
      buf.write_string(@unicode.to_uppercase(chars[start]))
      lower_start += 1
    }
    for i in lower_start..<end {
      // heck lowercases a terminal sigma even without a preceding cased letter.
      if chars[i] == 'Σ' && i == end - 1 {
        buf.write_char('ς')
      } else {
        buf.write_string(@unicode.to_lowercase(chars[i]))
      }
    }
  }
  fn flush() {
    let mut start = 0
    let mut mode = 0
    for i, ch in chars {
      if chars.get(i + 1) is Some(next) {
        let next_mode = if @unicode.is_lowercase(ch) {
          1
        } else if @unicode.is_uppercase(ch) {
          2
        } else {
          mode
        }
        if next_mode == 1 && @unicode.is_uppercase(next) {
          emit(start, i + 1)
          start = i + 1
          mode = 0
        } else if mode == 2 &&
          @unicode.is_uppercase(ch) &&
          @unicode.is_lowercase(next) {
          emit(start, i)
          start = i
          mode = 0
        } else {
          mode = next_mode
        }
      } else {
        emit(start, i + 1)
      }
    }
    chars.clear()
  }
  for ch in name {
    if @unicode.is_alphabetic(ch) ||
      @unicode.general_category(ch).group() == @unicode.GeneralCategoryGroup::N {
      chars.push(ch)
    } else {
      flush()
    }
  }
  flush()
  buf.to_string()
}

///|
/// Rejects fields that reference a `#derive.config` type defined in another
/// package via a qualified name (e.g. `@models.DbConfig`). Cross-package config
/// nesting is unsupported (see `validate_config_types`).
fn reject_cross_package_config_refs(
  config_types : Array[ConfigTypeInfo],
) -> Unit raise AgentParseError {
  let by_qualified : Map[String, ConfigTypeInfo] = Map([])
  for ct in config_types {
    if ct.package_path.length() > 0 {
      let package_alias = last_path_segment(ct.package_path)
      by_qualified["@\{package_alias}.\{ct.name}"] = ct
    }
  }
  if by_qualified.is_empty() {
    return
  }
  for ct in config_types {
    for field in ct.fields {
      let (field_name, pt) = field
      check_no_cross_package_config_ref(ct, field_name, pt, by_qualified)
    }
  }
}

///|
fn check_no_cross_package_config_ref(
  owner : ConfigTypeInfo,
  field_name : String,
  pt : ParamType,
  by_qualified : Map[String, ConfigTypeInfo],
) -> Unit raise AgentParseError {
  match pt {
    Simple(name) =>
      match by_qualified.get(name) {
        Some(resolved) =>
          if resolved.package_path != owner.package_path {
            raise AgentParseError(
              "Config type '\{owner.name}' field '\{field_name}' references #derive.config type '\{name}' in another package; cross-package nested config is not supported — move the nested config into the same package as '\{owner.name}'",
            )
          }
        None => ()
      }
    Optional(inner) =>
      check_no_cross_package_config_ref(owner, field_name, inner, by_qualified)
    List(inner) =>
      check_no_cross_package_config_ref(owner, field_name, inner, by_qualified)
    ResultType(ok, err) => {
      check_no_cross_package_config_ref(owner, field_name, ok, by_qualified)
      check_no_cross_package_config_ref(owner, field_name, err, by_qualified)
    }
    Tuple(elems) =>
      for e in elems {
        check_no_cross_package_config_ref(owner, field_name, e, by_qualified)
      }
    Parameterized(_, params) =>
      for p in params {
        check_no_cross_package_config_ref(owner, field_name, p, by_qualified)
      }
    _ => ()
  }
}

///|
/// Returns true if `ct` contributes at least one **overridable** leaf — i.e. a
/// non-`Secret` field, recursing through nested `#derive.config` fields. A
/// struct whose only fields are secrets (directly or through nested all-secret
/// config structs) has no overridable leaves, so it must NOT get an `*Override`
/// type / walker / client `_with_config` variant (otherwise the generated code
/// would reference an override type that is never emitted).
pub fn config_has_overridable_fields(
  ct : ConfigTypeInfo,
  by_name : Map[String, ConfigTypeInfo],
) -> Bool {
  for field in ct.fields {
    let (_, pt) = field
    if is_secret_type(pt) {
      continue
    }
    match pt {
      Simple(name) =>
        match by_name.get(name) {
          // Nested config: overridable only if the nested struct is.
          Some(nested) =>
            if config_has_overridable_fields(nested, by_name) {
              return true
            }
          // Plain leaf type.
          None => return true
        }
      // Any container / compound leaf is overridable.
      _ => return true
    }
  }
  false
}

///|
/// Extracts the last path segment from a package relative path.
/// E.g., "models/types" -> "types", "models" -> "models", "" -> "".
fn last_path_segment(path : String) -> String {
  match path.rev_find("/") {
    Some(idx) => path.unsafe_substring(start=idx + 1, end=path.length())
    None => path
  }
}

///|
fn validate_no_config_cycles(
  root_name : String,
  current : ConfigTypeInfo,
  all_types : Map[String, ConfigTypeInfo],
  visited : Array[String],
) -> Unit raise AgentParseError {
  for field in current.fields {
    let (field_name, pt) = field
    match pt {
      Simple(name) =>
        if name == root_name {
          raise AgentParseError(
            "Config type '\{root_name}' has a cycle through field '\{field_name}'",
          )
        } else {
          match all_types.get(name) {
            Some(nested_ct) => {
              if visited.contains(name) {
                raise AgentParseError(
                  "Config type '\{root_name}' has a cycle through '\{name}'",
                )
              }
              let new_visited = visited.copy()
              new_visited.push(name)
              validate_no_config_cycles(
                root_name, nested_ct, all_types, new_visited,
              )
            }
            None => ()
          }
        }
      _ => validate_no_nested_config_in_container(field_name, pt, all_types)
    }
  }
}

///|
fn validate_no_nested_config_in_container(
  field_name : String,
  pt : ParamType,
  all_types : Map[String, ConfigTypeInfo],
) -> Unit raise AgentParseError {
  match pt {
    Simple(name) => if all_types.get(name) is Some(_) { () }
    Optional(inner) =>
      reject_nested_config("Option", field_name, inner, all_types)
    List(inner) => reject_nested_config("Array", field_name, inner, all_types)
    ResultType(ok, err) => {
      reject_nested_config("Result", field_name, ok, all_types)
      reject_nested_config("Result", field_name, err, all_types)
    }
    Tuple(elems) =>
      for elem in elems {
        reject_nested_config("Tuple", field_name, elem, all_types)
      }
    Parameterized(name, params) =>
      if is_secret_type(pt) {
        match unwrap_secret_type(pt) {
          Some(Simple(inner_name)) =>
            if all_types.get(inner_name) is Some(_) {
              raise AgentParseError(
                "Secret[\{inner_name}] in field '\{field_name}' — Secret cannot wrap a #derive.config type",
              )
            }
          Some(other) =>
            reject_nested_config("Secret", field_name, other, all_types)
          _ => ()
        }
      } else {
        for p in params {
          reject_nested_config(name, field_name, p, all_types)
        }
      }
    _ => ()
  }
}

///|
fn reject_nested_config(
  container : String,
  field_name : String,
  inner : ParamType,
  all_types : Map[String, ConfigTypeInfo],
) -> Unit raise AgentParseError {
  // `Secret[T]` is only meaningful as a *direct* field of a `#derive.config`
  // struct (the SDK provides `ConfigField for Secret[T]`, not `IntoSchema`).
  // Reject it inside any container to avoid confusing downstream trait errors.
  if is_secret_type(inner) {
    raise AgentParseError(
      "Secret in field '\{field_name}' — Secret[T] cannot be nested inside \{container}; use it only as a direct #derive.config field",
    )
  }
  match inner {
    Simple(name) =>
      if all_types.get(name) is Some(_) {
        raise AgentParseError(
          "\{container}[\{name}] in field '\{field_name}' — #derive.config types cannot be nested inside \{container}",
        )
      }
    Optional(inner2) =>
      reject_nested_config(container, field_name, inner2, all_types)
    List(inner2) =>
      reject_nested_config(container, field_name, inner2, all_types)
    ResultType(ok, err) => {
      reject_nested_config(container, field_name, ok, all_types)
      reject_nested_config(container, field_name, err, all_types)
    }
    Tuple(elems) =>
      for elem in elems {
        reject_nested_config(container, field_name, elem, all_types)
      }
    Parameterized(_, params) =>
      for p in params {
        reject_nested_config(container, field_name, p, all_types)
      }
    _ => ()
  }
}

///|
/// Represents a parsed parameter/return type from agent source code.
#derive(Debug, Eq)
pub(all) enum ParamType {
  Simple(String)
  Optional(ParamType)
  List(ParamType)
  ResultType(ParamType, ParamType)
  Tuple(Array[ParamType])
  MultimodalType(ParamType)
  Parameterized(String, Array[ParamType])
}

///|
/// Encodes a qualified (cross-package) type name into the `Simple` string format.
pub fn encode_qualified(pkg : String, id : String) -> ParamType {
  Simple("@\{pkg}.\{id}")
}

///|
/// Tries to decode a `Simple` name as a qualified type.
/// Returns `Some((pkg, id))` for names like `"@pkg.Type"`, `None` otherwise.
pub fn decode_qualified(name : String) -> (String, String)? {
  if name.has_prefix("@") {
    match name.find(".") {
      Some(dot) => {
        let pkg = name.unsafe_substring(start=1, end=dot)
        let id = name.unsafe_substring(start=dot + 1, end=name.length())
        if pkg.length() > 0 && id.length() > 0 {
          Some((pkg, id))
        } else {
          None
        }
      }
      None => None
    }
  } else {
    None
  }
}

///|
#derive(Debug, Eq)
pub(all) enum HttpMethodMatcher {
  Concrete(String)
  Any
}

///|
/// HTTP endpoint information parsed from `#derive.endpoint` annotations on methods.
#derive(Debug, Eq)
pub(all) struct HttpEndpointInfo {
  http_method : HttpMethodMatcher
  path : String
  headers : Array[(String, String)]
  auth : Bool?
  cors : Array[String]
  durable_streams : DurableStreamRouteInfo?
  mode : String?
}

///|
#derive(Debug, Eq)
pub(all) enum DurableStreamSlotSourceInfo {
  Input(String)
  Output(String)
}

///|
#derive(Debug, Eq)
pub(all) struct DurableStreamSlotInfo {
  source : DurableStreamSlotSourceInfo
  name : String?
  content_type : String?
}

///|
#derive(Debug, Eq)
pub(all) struct DurableStreamRouteInfo {
  slots : Array[DurableStreamSlotInfo]
  max_concurrent_readers_per_stream : UInt32?
  max_append_requests_per_second_per_stream : UInt32?
}

///|
/// HTTP mount information parsed from `#derive.mount` annotations on agent structs.
#derive(Debug, Eq)
pub(all) struct HttpMountInfo {
  path : String
  auth : Bool?
  phantom : Bool
  agent_id_binding : AgentIdBindingInfo?
  create_route : String?
  cors : Array[String]
  webhook_suffix : String?
  router : Bool
  static_bindings : Array[HttpFileMapping]
  filesystem_bindings : Array[HttpFileMapping]
  file_response_headers : Array[(String, String)]
  openapi_provider_method : String?
}

///|
#derive(Debug, Eq)
pub(all) enum AgentIdBindingInfo {
  Path(String)
  Query(String)
}

///|
/// Cache policy parsed from a `#derive.read_only` annotation.
#derive(Debug, Eq)
pub(all) enum ReadOnlyCachePolicy {
  NoCache
  UntilWrite
  Ttl(UInt64)
}

///|
/// Read-only configuration parsed from a `#derive.read_only` annotation.
#derive(Debug, Eq)
pub(all) struct ReadOnlyInfo {
  cache_policy : ReadOnlyCachePolicy
}

///|
/// Parsed information about a public agent method.
#derive(Debug)
pub(all) struct MethodInfo {
  name : String
  description : String
  prompt_hint : String?
  params : Array[(String, ParamType)]
  return_type : ParamType?
  http_endpoint : HttpEndpointInfo?
  read_only : ReadOnlyInfo?
}

///|
/// Agent execution mode: durable (default) or ephemeral.
#derive(Debug, Eq)
pub(all) enum AgentMode {
  Durable
  Ephemeral
}

///|
/// Snapshotting configuration parsed from `#derive.agent` attributes.
#derive(Debug, Eq)
pub(all) enum AgentSnapshotting {
  Disabled
  Default
  Periodic(UInt64)
  EveryNInvocation(UInt32)
}

///|
/// What a periodic snapshot of an agent holds, parsed from the `snapshot_kind`
/// prop of `#derive.agent`. Without the prop, an agent with enabled snapshotting
/// takes `Application` when it implements `Snapshottable` or
/// `MultipartSnapshottable`, and `RuntimeImage` otherwise.
#derive(Debug, Eq)
pub(all) enum AgentSnapshotKind {
  Application
  RuntimeImage
}

///|
/// Complete parsed information about an agent, including its constructor, methods, and mode.
#derive(Debug)
pub(all) struct AgentInfo {
  name : String
  description : String
  mode : AgentMode
  serial : Bool
  snapshotting : AgentSnapshotting
  snapshot_kind : AgentSnapshotKind?
  constructor_params : Array[(String, ParamType)]
  constructor_description : String
  constructor_prompt_hint : String?
  methods : Array[MethodInfo]
  has_init : Bool
  has_snapshottable : Bool
  has_multipart_snapshottable : Bool
  has_json_derives : Bool
  fields : Array[(String, Bool)]
  http_mount : HttpMountInfo?
  config_type : String?
  a2a : A2aInfo?
}

///|
/// Error raised when agent source parsing fails.
#derive(Debug)
pub suberror AgentParseError {
  AgentParseError(String)
}

///|
/// Converts a MoonBit syntax AST type to the SDK's `ParamType` representation.
pub fn syntax_type_to_param_type(
  ty : @syntax.Type,
) -> ParamType raise AgentParseError {
  match ty {
    Option(ty~, ..) => Optional(syntax_type_to_param_type(ty))
    Tuple(tys~, ..) => {
      let elems : Array[ParamType] = []
      tys.each(fn(t) {
        let pt = syntax_type_to_param_type(t) catch { _ => Simple("Unknown") }
        elems.push(pt)
      })
      Tuple(elems)
    }
    Name(constr_id~, tys~, ..) =>
      match constr_id.id {
        Ident(name~) =>
          if name == "Array" {
            match tys {
              More(inner, ..) => List(syntax_type_to_param_type(inner))
              Empty =>
                raise AgentParseError("Array type requires a type parameter")
            }
          } else if name == "Result" {
            match tys {
              More(ok, tail~) =>
                match tail {
                  More(err, tail=rest) =>
                    if rest.is_empty() {
                      ResultType(
                        syntax_type_to_param_type(ok),
                        syntax_type_to_param_type(err),
                      )
                    } else {
                      raise AgentParseError(
                        "Result type requires exactly two type parameters",
                      )
                    }
                  Empty =>
                    raise AgentParseError(
                      "Result type requires exactly two type parameters",
                    )
                }
              Empty =>
                raise AgentParseError(
                  "Result type requires exactly two type parameters",
                )
            }
          } else if tys.is_empty() {
            Simple(name)
          } else {
            let params : Array[ParamType] = []
            tys.each(fn(t) {
              let pt = syntax_type_to_param_type(t) catch {
                _ => Simple("Unknown")
              }
              params.push(pt)
            })
            Parameterized(name, params)
          }
        Dot(pkg~, id~) =>
          if pkg == "multimodal" && id == "Multimodal" {
            match tys {
              More(inner, ..) =>
                MultimodalType(syntax_type_to_param_type(inner))
              Empty =>
                raise AgentParseError(
                  "Multimodal type requires a type parameter",
                )
            }
          } else if tys.is_empty() {
            encode_qualified(pkg, id)
          } else {
            let params : Array[ParamType] = []
            tys.each(fn(t) {
              let pt = syntax_type_to_param_type(t) catch {
                _ => Simple("Unknown")
              }
              params.push(pt)
            })
            Parameterized("@\{pkg}.\{id}", params)
          }
      }
    _ => raise AgentParseError("Unsupported type syntax")
  }
}

///|
/// Extracts the content of a doc comment as a trimmed string.
fn extract_doc_string(doc : @syntax.DocString) -> String {
  let sb = StringBuilder()
  let mut first = true
  doc.content.each(fn(line) {
    if first {
      first = false
    } else {
      sb.write_char('\n')
    }
    sb.write_string(line)
  })
  sb.to_string().trim().to_owned()
}

///|
/// Extracts the agent mode (durable or ephemeral) from `#derive.agent` attributes.
fn extract_agent_mode(attrs : @list.List[@attribute.Attribute]) -> AgentMode {
  let mut result = Durable
  attrs.each(fn(attr) {
    match attr.parsed {
      Some(Apply({ qual: Some("derive"), name: "agent" | "actor", }, props)) =>
        props.each(fn(prop) {
          match prop {
            Expr(String(s)) =>
              if s == "ephemeral" {
                result = Ephemeral
              } else if s == "durable" {
                result = Durable
              }
            _ => ()
          }
        })
      _ => ()
    }
  })
  result
}

///|
/// Extracts the serial admission flag from `#derive.agent` attributes.
fn extract_agent_serial(
  attrs : @list.List[@attribute.Attribute],
) -> Bool raise AgentParseError {
  let mut serial = false
  for attr in attrs {
    if attr.parsed
      is Some(Apply({ qual: Some("derive"), name: "agent" | "actor", }, props)) {
      for prop in props {
        match prop {
          Expr(Ident({ name: "serial", qual: None, })) => serial = true
          Labeled("serial", Bool(value)) => serial = value
          Labeled("serial", _) =>
            raise AgentParseError("The serial option must be a Bool")
          _ => ()
        }
      }
    }
  }
  serial
}

///|
/// Extracts the snapshotting configuration from `#derive.agent` attributes.
/// Recognized labeled prop: `snapshotting="disabled"`, `snapshotting="default"`,
/// `snapshotting="periodic(N)"`, `snapshotting="every_n(N)"`.
fn extract_agent_snapshotting(
  attrs : @list.List[@attribute.Attribute],
) -> AgentSnapshotting raise AgentParseError {
  let mut result = Disabled
  attrs.each(fn(attr) {
    match attr.parsed {
      Some(Apply({ qual: Some("derive"), name: "agent" | "actor", }, props)) =>
        props.each(fn(prop) {
          match prop {
            Labeled("snapshotting", String(s)) =>
              result = parse_snapshotting_value(s)
            _ => ()
          }
        })
      _ => ()
    }
  })
  result
}

///|
let max_uint64 : UInt64 = 18446744073709551615

///|
/// Extracts the snapshot kind from `#derive.agent` attributes.
/// Recognized labeled prop: `snapshot_kind="application"` or
/// `snapshot_kind="runtime-image"`.
fn extract_agent_snapshot_kind(
  attrs : @list.List[@attribute.Attribute],
) -> AgentSnapshotKind? raise AgentParseError {
  let mut result : AgentSnapshotKind? = None
  for attr in attrs {
    match attr.parsed {
      Some(Apply({ qual: Some("derive"), name: "agent", }, props)) =>
        for prop in props {
          match prop {
            Labeled("snapshot_kind", String("application")) =>
              result = Some(Application)
            Labeled("snapshot_kind", String("runtime-image")) =>
              result = Some(RuntimeImage)
            Labeled("snapshot_kind", String(s)) =>
              raise AgentParseError(
                "Unknown snapshot_kind value '\{s}'. Expected: application or runtime-image",
              )
            Labeled("snapshot_kind", _) =>
              raise AgentParseError(
                "snapshot_kind must be a string: \"application\" or \"runtime-image\"",
              )
            _ => ()
          }
        }
      _ => ()
    }
  }
  result
}

///|
/// Parses a snapshotting value string like "disabled", "default",
/// "periodic(100)", "periodic(10 minutes)", "every_n(5)".
fn parse_snapshotting_value(
  s : String,
) -> AgentSnapshotting raise AgentParseError {
  if s == "disabled" {
    Disabled
  } else if s == "default" {
    Default
  } else if s.has_prefix("periodic(") && s.has_suffix(")") {
    let inner = s.unsafe_substring(
      start="periodic(".length(),
      end=s.length() - 1,
    )
    let seconds = parse_duration_seconds(inner) catch {
      e => raise AgentParseError(@debug.to_string(e))
    }
    if seconds > max_uint64 / 1_000_000_000 {
      raise AgentParseError(
        "Invalid periodic snapshot interval '\{inner}': too long in nanoseconds",
      )
    }
    Periodic(seconds)
  } else if s.has_prefix("every_n(") && s.has_suffix(")") {
    let num_str = s.unsafe_substring(
      start="every_n(".length(),
      end=s.length() - 1,
    )
    match parse_uint(num_str) {
      Some(n) => EveryNInvocation(n)
      None =>
        raise AgentParseError(
          "Invalid every_n snapshotting value: '\{num_str}' is not a valid unsigned integer",
        )
    }
  } else {
    raise AgentParseError(
      "Unknown snapshotting value '\{s}'. Expected: disabled, default, periodic(<duration>), or every_n(N)",
    )
  }
}

///|
/// Parses a human-readable duration string into seconds (UInt64).
///
/// Supported formats:
/// - Plain number: `"100"` → 100 seconds
/// - Single unit: `"10 minutes"` → 600 seconds
/// - Multiple units: `"1 hour 30 minutes"` → 5400 seconds
///
/// Supported units (singular and plural):
/// `s`, `sec`, `secs`, `second`, `seconds`,
/// `m`, `min`, `mins`, `minute`, `minutes`,
/// `h`, `hr`, `hrs`, `hour`, `hours`,
/// `d`, `day`, `days`.
pub fn parse_duration_seconds(s : String) -> UInt64 raise AgentParseError {
  let trimmed = s.trim().to_owned()
  // Try plain number first
  match parse_uint64(trimmed) {
    Some(n) => return n
    None => ()
  }
  // Parse as "<number> <unit> [<number> <unit> ...]"
  let tokens = split_whitespace(trimmed)
  if tokens.length() == 0 {
    raise AgentParseError("Empty duration string")
  }
  if tokens.length() % 2 != 0 {
    raise AgentParseError(
      "Invalid duration '\{trimmed}': expected '<number> <unit>' pairs (e.g. '10 minutes', '1 hour 30 seconds')",
    )
  }
  let mut total : UInt64 = 0
  let mut i = 0
  while i < tokens.length() {
    let num_str = tokens[i]
    let unit_str = tokens[i + 1]
    let num = match parse_uint64(num_str) {
      Some(n) => n
      None =>
        raise AgentParseError(
          "Invalid duration: '\{num_str}' is not a valid number",
        )
    }
    let multiplier = duration_unit_to_seconds(unit_str) catch {
      e => raise AgentParseError(@debug.to_string(e))
    }
    if num > (max_uint64 - total) / multiplier {
      raise AgentParseError("Invalid duration '\{trimmed}': too long")
    }
    total = total + num * multiplier
    i = i + 2
  }
  total
}

///|
/// Returns the number of seconds for a given time unit string.
fn duration_unit_to_seconds(unit : String) -> UInt64 raise AgentParseError {
  if unit == "s" ||
    unit == "sec" ||
    unit == "secs" ||
    unit == "second" ||
    unit == "seconds" {
    1UL
  } else if unit == "m" ||
    unit == "min" ||
    unit == "mins" ||
    unit == "minute" ||
    unit == "minutes" {
    60UL
  } else if unit == "h" ||
    unit == "hr" ||
    unit == "hrs" ||
    unit == "hour" ||
    unit == "hours" {
    3600UL
  } else if unit == "d" || unit == "day" || unit == "days" {
    86400UL
  } else {
    raise AgentParseError(
      "Unknown duration unit '\{unit}'. Expected: s/sec/second(s), m/min/minute(s), h/hr/hour(s), d/day(s)",
    )
  }
}

///|
/// Splits a string by whitespace into non-empty tokens.
fn split_whitespace(s : String) -> Array[String] {
  let tokens : Array[String] = []
  let buf = StringBuilder()
  for ch in s {
    if ch == ' ' || ch == '\t' {
      if buf.to_string().length() > 0 {
        tokens.push(buf.to_string())
        buf.reset()
      }
    } else {
      buf.write_char(ch)
    }
  }
  if buf.to_string().length() > 0 {
    tokens.push(buf.to_string())
  }
  tokens
}

///|
/// Parses a decimal string as a UInt64. Returns None if the string is empty or contains
/// non-digits, or if the number does not fit.
fn parse_uint64(s : String) -> UInt64? {
  if s.length() == 0 {
    return None
  }
  let mut result : UInt64 = 0
  for ch in s {
    if ch >= '0' && ch <= '9' {
      let digit = (ch.to_int() - '0'.to_int()).to_uint64()
      if result > (max_uint64 - digit) / 10 {
        return None
      }
      result = result * 10 + digit
    } else {
      return None
    }
  }
  Some(result)
}

///|
/// Parses a decimal string as a UInt. Returns None if the string is empty or contains non-digits.
fn parse_uint(s : String) -> UInt32? {
  if s.length() == 0 {
    return None
  }
  let mut result : UInt32 = 0
  for ch in s {
    if ch >= '0' && ch <= '9' {
      result = result * 10 + (ch.to_int() - '0'.to_int()).reinterpret_as_uint()
    } else {
      return None
    }
  }
  Some(result)
}

///|
/// Extracts the read-only configuration from a `#derive.read_only` attribute, if present.
///
/// Supported forms:
/// - `#derive.read_only`                                — defaults to `UntilWrite`
/// - `#derive.read_only(cache="no_cache")`             — `NoCache`
/// - `#derive.read_only(cache="no-cache")`             — `NoCache`
/// - `#derive.read_only(cache="until_write")`          — `UntilWrite`
/// - `#derive.read_only(cache="until-write")`          — `UntilWrite`
/// - `#derive.read_only(cache="ttl", ttl=<nanos>)`     — `Ttl(nanos)`
///
fn extract_read_only(attrs : @list.List[@attribute.Attribute]) -> ReadOnlyInfo? {
  let mut result : ReadOnlyInfo? = None
  attrs.each(fn(attr) {
    match attr.parsed {
      Some(Ident({ qual: Some("derive"), name: "read_only", })) =>
        result = Some({ cache_policy: UntilWrite, })
      Some(Apply({ qual: Some("derive"), name: "read_only", }, props)) => {
        let mut explicit_cache : ReadOnlyCachePolicy? = None
        let mut explicit_ttl : UInt64? = None
        props.each(fn(prop) {
          match prop {
            Labeled("cache", String(s)) =>
              if s == "no_cache" || s == "no-cache" {
                explicit_cache = Some(NoCache)
              } else if s == "until_write" || s == "until-write" {
                explicit_cache = Some(UntilWrite)
              } else if s == "ttl" {
                explicit_cache = Some(Ttl(0))
              } else {
                abort(
                  "invalid cache value '\{s}'. Valid values are: no_cache, until_write, ttl",
                )
              }
            Labeled("ttl", _) => ()
            _ => ()
          }
        })
        // Second pass to read ttl integer (we accept Labeled("ttl", String) or Labeled("ttl", ...))
        props.each(fn(prop) {
          match prop {
            Labeled("ttl", String(s)) =>
              match parse_uint64_str(s) {
                Some(n) => explicit_ttl = Some(n)
                None =>
                  abort(
                    "invalid ttl value '\{s}': must be a positive integer (nanoseconds)",
                  )
              }
            _ => ()
          }
        })
        let policy = match (explicit_cache, explicit_ttl) {
          (Some(NoCache), None) => NoCache
          (Some(UntilWrite), None) => UntilWrite
          (Some(Ttl(_)), Some(n)) => Ttl(n)
          (Some(Ttl(_)), None) =>
            abort(
              "cache = \"ttl\" requires a ttl = \"<nanoseconds>\" parameter",
            )
          (Some(other), Some(_)) => {
            let _ = other
            abort("ttl parameter is only valid with cache = \"ttl\"")
          }
          (None, Some(n)) => Ttl(n)
          (None, None) => UntilWrite
        }
        result = Some({ cache_policy: policy, })
      }
      _ => ()
    }
  })
  result
}

///|
/// Parses a string into a UInt64 value. Returns None on failure or overflow.
fn parse_uint64_str(s : String) -> UInt64? {
  if s.length() == 0 {
    return None
  }
  let mut result : UInt64 = 0
  for ch in s.iter() {
    if ch >= '0' && ch <= '9' {
      let digit = (ch.to_int() - '0'.to_int()).to_uint64()
      if result > (0xFFFFFFFFFFFFFFFFUL - digit) / 10 {
        return None
      }
      result = result * 10 + digit
    } else {
      return None
    }
  }
  Some(result)
}

///|
/// Extracts the prompt hint string from a `#derive.prompt_hint` attribute, if present.
fn extract_prompt_hint(attrs : @list.List[@attribute.Attribute]) -> String? {
  let mut result : String? = None
  attrs.each(fn(attr) {
    match attr.parsed {
      Some(Apply({ qual: Some("derive"), name: "prompt_hint", }, props)) =>
        props.each(fn(prop) {
          match prop {
            Expr(String(s)) => result = Some(s)
            _ => ()
          }
        })
      _ => ()
    }
  })
  result
}

///|
/// Returns true if the parameter type is a `Multimodal[T]`.
pub fn is_multimodal_type(pt : ParamType) -> Bool {
  match pt {
    MultimodalType(_) => true
    _ => false
  }
}

///|
/// Returns true if the parameter type is the injected `InvocationContext`: the SDK supplies it,
/// so it is not part of the input schema and no caller supplies it.
pub fn is_invocation_context_type(pt : ParamType) -> Bool {
  match pt {
    Simple(name) =>
      name == "InvocationContext" ||
      name == "@agents.InvocationContext" ||
      name == "@actors.InvocationContext" ||
      name == "@caller.InvocationContext" ||
      name == "@tool.InvocationContext" ||
      name == "@function.InvocationContext"
    _ => false
  }
}

///|
/// The message of every refusal of a live value in a signature or a value type.
pub let live_value_message : String = "Principal and Caller cannot appear in a method, constructor or tool signature, or inside a value type. Read the caller with ctx.caller() (@agents.InvocationContext), and store ctx.caller().original.principal_ref() as a PrincipalRef."

///|
/// Returns true if the type is, or contains, a `Principal`, a `Caller` or a `TokenProvenance`
/// (bare, or qualified with `@common.`, `@agentCommon.`, `@actorCommon.`, `@tool.`, `@function.`, `@agents.`, `@actors.` or `@caller.`).
pub fn contains_live_value_type(pt : ParamType) -> Bool {
  match pt {
    Simple(name) => {
      let bare = match name.rev_find(".") {
        Some(i) => name.unsafe_substring(start=i + 1, end=name.length())
        None => name
      }
      (
        bare == "Principal" ||
        bare == "Caller" ||
        bare == "TokenProvenance" ||
        bare == "UserPrincipal" ||
        bare == "AccountPrincipal" ||
        bare == "AgentPrincipal" ||
        bare == "ToolPrincipal"
      ) &&
      (
        name == bare ||
        name.has_prefix("@common.") ||
        name.has_prefix("@agentCommon.") ||
        name.has_prefix("@actorCommon.") ||
        name.has_prefix("@tool.") ||
        name.has_prefix("@function.") ||
        name.has_prefix("@agents.") ||
        name.has_prefix("@actors.") ||
        name.has_prefix("@caller.")
      )
    }
    Optional(inner) | List(inner) | MultimodalType(inner) =>
      contains_live_value_type(inner)
    ResultType(ok, err) =>
      contains_live_value_type(ok) || contains_live_value_type(err)
    Tuple(items) | Parameterized(_, items) =>
      items.iter().any(contains_live_value_type)
  }
}

///|
/// Filters out `InvocationContext` and `Config[T]` parameters from a parameter list.
pub fn visible_params(
  params : Array[(String, ParamType)],
) -> Array[(String, ParamType)] {
  params.filter(fn(p) {
    !is_invocation_context_type(p.1) && !is_config_type(p.1)
  })
}

///|
/// Returns true if the parameter type is `Config[T]` or `@config.Config[T]`.
pub fn is_config_type(pt : ParamType) -> Bool {
  match pt {
    Parameterized(name, params) =>
      (name == "Config" || name == "@config.Config") && params.length() == 1
    _ => false
  }
}

///|
/// Extracts the inner type T from a `Config[T]` parameter type.
pub fn unwrap_config_type(pt : ParamType) -> ParamType? {
  match pt {
    Parameterized(name, params) =>
      if (name == "Config" || name == "@config.Config") && params.length() == 1 {
        Some(params[0])
      } else {
        None
      }
    _ => None
  }
}

///|
/// Returns true if the parameter type is `Secret[T]` or `@config.Secret[T]`.
pub fn is_secret_type(pt : ParamType) -> Bool {
  match pt {
    Parameterized(name, params) =>
      (name == "Secret" || name == "@config.Secret") && params.length() == 1
    _ => false
  }
}

///|
/// Extracts the inner type T from a `Secret[T]` parameter type.
pub fn unwrap_secret_type(pt : ParamType) -> ParamType? {
  match pt {
    Parameterized(name, params) =>
      if (name == "Secret" || name == "@config.Secret") && params.length() == 1 {
        Some(params[0])
      } else {
        None
      }
    _ => None
  }
}

///|
/// Finds the Config[T] parameter in a constructor's parameter list, if any.
/// Returns the parameter name, the inner config type name, and its index.
pub fn find_config_param(
  params : Array[(String, ParamType)],
) -> (String, String, Int32)? {
  for i, p in params {
    match unwrap_config_type(p.1) {
      Some(Simple(name)) => return Some((p.0, name, i))
      Some(_) => ()
      None => ()
    }
  }
  None
}

///|
/// Returns the index of the first `InvocationContext` parameter, if any.
pub fn find_invocation_context_index(
  params : Array[(String, ParamType)],
) -> Int32? {
  for i, p in params {
    if is_invocation_context_type(p.1) {
      return Some(i)
    }
  }
  None
}

///|
/// Validates that a `Multimodal` type is not nested inside another container type.
fn validate_no_nested_multimodal(
  param_name : String,
  pt : ParamType,
) -> Unit raise AgentParseError {
  match pt {
    Simple(_) | MultimodalType(_) => ()
    Parameterized(_, params) =>
      for p in params {
        validate_no_multimodal_inside("Parameterized", param_name, p)
      }
    Optional(inner) =>
      validate_no_multimodal_inside("Option", param_name, inner)
    List(inner) => validate_no_multimodal_inside("Array", param_name, inner)
    ResultType(ok, err) => {
      validate_no_multimodal_inside("Result", param_name, ok)
      validate_no_multimodal_inside("Result", param_name, err)
    }
    Tuple(elems) =>
      for elem in elems {
        validate_no_multimodal_inside("Tuple", param_name, elem)
      }
  }
}

///|
/// Recursively checks that no `Multimodal` type appears inside a wrapper type.
fn validate_no_multimodal_inside(
  wrapper : String,
  param_name : String,
  pt : ParamType,
) -> Unit raise AgentParseError {
  match pt {
    MultimodalType(_) =>
      raise AgentParseError(
        "Multimodal cannot be nested inside \{wrapper} for parameter '\{param_name}'; it must be a direct parameter or return type",
      )
    Simple(_) => ()
    Parameterized(_, params) =>
      for p in params {
        validate_no_multimodal_inside(wrapper, param_name, p)
      }
    Optional(inner) => validate_no_multimodal_inside(wrapper, param_name, inner)
    List(inner) => validate_no_multimodal_inside(wrapper, param_name, inner)
    ResultType(ok, err) => {
      validate_no_multimodal_inside(wrapper, param_name, ok)
      validate_no_multimodal_inside(wrapper, param_name, err)
    }
    Tuple(elems) =>
      for elem in elems {
        validate_no_multimodal_inside(wrapper, param_name, elem)
      }
  }
}

///|
/// Extracts the mount path from a `#derive.mount("path")` attribute.
fn extract_mount_path(attrs : @list.List[@attribute.Attribute]) -> String? {
  let mut result : String? = None
  attrs.each(fn(attr) {
    match attr.parsed {
      Some(Apply({ qual: Some("derive"), name: "mount", }, props)) =>
        props.each(fn(prop) {
          match prop {
            Expr(String(s)) => result = Some(s)
            _ => ()
          }
        })
      _ => ()
    }
  })
  result
}

///|
/// Extracts the mount auth flag from a `#derive.mount_auth(true/false)` attribute.
fn extract_mount_auth(attrs : @list.List[@attribute.Attribute]) -> Bool? {
  let mut result : Bool? = None
  attrs.each(fn(attr) {
    match attr.parsed {
      Some(Apply({ qual: Some("derive"), name: "mount_auth", }, props)) =>
        props.each(fn(prop) {
          match prop {
            Expr(Bool(b)) => result = Some(b)
            _ => ()
          }
        })
      _ => ()
    }
  })
  result
}

///|
/// Extracts CORS origins from a `#derive.mount_cors("o1", "o2")` attribute.
fn extract_mount_cors(
  attrs : @list.List[@attribute.Attribute],
) -> Array[String] {
  let result : Array[String] = []
  attrs.each(fn(attr) {
    match attr.parsed {
      Some(Apply({ qual: Some("derive"), name: "mount_cors", }, props)) =>
        props.each(fn(prop) {
          match prop {
            Expr(String(s)) => result.push(s)
            _ => ()
          }
        })
      _ => ()
    }
  })
  result
}

///|
/// Extracts the webhook suffix from a `#derive.mount_webhook("path")` attribute.
fn extract_mount_webhook(attrs : @list.List[@attribute.Attribute]) -> String? {
  let mut result : String? = None
  attrs.each(fn(attr) {
    match attr.parsed {
      Some(Apply({ qual: Some("derive"), name: "mount_webhook", }, props)) =>
        props.each(fn(prop) {
          match prop {
            Expr(String(s)) => result = Some(s)
            _ => ()
          }
        })
      _ => ()
    }
  })
  result
}

///|
/// Extracts the phantom flag from a `#derive.mount_phantom(true/false)` attribute. Default: false.
fn extract_mount_phantom(attrs : @list.List[@attribute.Attribute]) -> Bool {
  let mut result = false
  attrs.each(fn(attr) {
    match attr.parsed {
      Some(Apply({ qual: Some("derive"), name: "mount_phantom", }, props)) =>
        props.each(fn(prop) {
          match prop {
            Expr(Bool(b)) => result = b
            _ => ()
          }
        })
      _ => ()
    }
  })
  result
}

///|
fn extract_mount_agent_id(
  attrs : @list.List[@attribute.Attribute],
) -> AgentIdBindingInfo? raise AgentParseError {
  let mut result : AgentIdBindingInfo? = None
  for attr in attrs {
    if attr.raw == "#derive.mount_agent_id" ||
      attr.raw.has_prefix("#derive.mount_agent_id(") {
      if result is Some(_) {
        http_fail("duplicate mount_agent_id declaration")
      }
      match attr.parsed {
        Some(Apply({ qual: Some("derive"), name: "mount_agent_id", }, props)) => {
          let mut source : (String, String)? = None
          for prop in props {
            match prop {
              Labeled(key, String(name)) if key == "path" || key == "query" => {
                if source is Some(_) || name.is_empty() {
                  http_fail("declare exactly one nonempty agent ID source")
                }
                source = Some((key, name))
              }
              _ =>
                http_fail(
                  "mount_agent_id requires exactly one path/query = string",
                )
            }
          }
          result = match source {
            Some(("path", name)) => Some(Path(name))
            Some((_, name)) => Some(Query(name))
            None => {
              http_fail("declare exactly one agent ID source")
              None
            }
          }
        }
        _ => http_fail("invalid mount_agent_id declaration")
      }
    }
  }
  result
}

///|
fn extract_mount_create(
  attrs : @list.List[@attribute.Attribute],
) -> String? raise AgentParseError {
  let mut result : String? = None
  for attr in attrs {
    if attr.raw == "#derive.mount_create" ||
      attr.raw.has_prefix("#derive.mount_create(") {
      if result is Some(_) {
        http_fail("duplicate mount_create declaration")
      }
      match attr.parsed {
        Some(Apply({ qual: Some("derive"), name: "mount_create", }, props)) =>
          match props.to_array() {
            [Expr(String(path))] => result = Some(path)
            _ => http_fail("mount_create requires one full path string")
          }
        _ => http_fail("invalid mount_create declaration")
      }
    }
  }
  result
}

///|
let http_methods : Array[String] = [
  "get", "post", "put", "delete", "patch", "head", "options", "trace", "connect",
]

///|
fn parse_derive_properties(
  raw : String,
  annotation : String,
) -> Map[String, String] raise AgentParseError {
  let prefix = "#derive." + annotation + "("
  guard raw.has_prefix(prefix) && raw.has_suffix(")") else {
    raise AgentParseError("Malformed #derive.\{annotation} attribute")
  }
  let body = raw.unsafe_substring(start=prefix.length(), end=raw.length() - 1)
  let result : Map[String, String] = Map([])
  let parts : Array[String] = []
  let mut buf = ""
  let mut quoted = false
  let mut escaped = false
  for ch in body {
    if quoted && escaped {
      escaped = false
    } else if quoted && ch == '\\' {
      escaped = true
    } else if ch == '"' {
      quoted = !quoted
    }
    if ch == ',' && !quoted {
      parts.push(buf.trim().to_owned())
      buf = ""
    } else {
      buf = buf + ch.to_string()
    }
  }
  if quoted {
    raise AgentParseError(
      "Malformed #derive.\{annotation} attribute: unterminated string",
    )
  }
  if buf != "" {
    parts.push(buf.trim().to_owned())
  }
  for part in parts {
    guard part.find("=") is Some(eq) else {
      raise AgentParseError("Malformed #derive.\{annotation} property")
    }
    let key = part.unsafe_substring(start=0, end=eq).trim().to_owned()
    let value = part
      .unsafe_substring(start=eq + 1, end=part.length())
      .trim()
      .to_owned()
    if key == "" || value == "" || result.contains(key) {
      raise AgentParseError(
        "Malformed or duplicate #derive.\{annotation} property '\{key}'",
      )
    }
    result[key] = value
  }
  result
}

///|
fn quoted_value(
  value : String,
  annotation : String,
  key : String,
) -> String raise AgentParseError {
  guard value.length() >= 2 && value.has_prefix("\"") && value.has_suffix("\"") else {
    raise AgentParseError(
      "#derive.\{annotation} property '\{key}' must be a string",
    )
  }
  let raw = value.unsafe_substring(start=1, end=value.length() - 1)
  let result = StringBuilder()
  let mut escaped = false
  for ch in raw {
    if escaped {
      match ch {
        '"' => result.write_char('"')
        '\\' => result.write_char('\\')
        'n' => result.write_char('\n')
        'r' => result.write_char('\r')
        't' => result.write_char('\t')
        _ =>
          raise AgentParseError(
            "#derive.\{annotation} property '\{key}' contains an unsupported string escape",
          )
      }
      escaped = false
    } else if ch == '\\' {
      escaped = true
    } else {
      result.write_char(ch)
    }
  }
  if escaped {
    raise AgentParseError(
      "#derive.\{annotation} property '\{key}' contains an unterminated string escape",
    )
  }
  result.to_string()
}

///|
fn uint_value(
  value : String,
  annotation : String,
  key : String,
) -> UInt32 raise AgentParseError {
  let value = quoted_value(value, annotation, key)
  if value.is_empty() {
    raise AgentParseError(
      "#derive.\{annotation} property '\{key}' must be an unsigned integer",
    )
  }
  let mut result = 0UL
  for ch in value {
    if ch < '0' || ch > '9' {
      raise AgentParseError(
        "#derive.\{annotation} property '\{key}' must be an unsigned integer",
      )
    }
    let digit = (ch.to_int() - '0'.to_int()).to_uint64()
    if result > (4294967295UL - digit) / 10UL {
      raise AgentParseError(
        "#derive.\{annotation} property '\{key}' exceeds the maximum unsigned integer",
      )
    }
    result = result * 10UL + digit
  }
  result.to_uint()
}

///|
fn extract_durable_streams(
  attrs : @list.List[@attribute.Attribute],
) -> DurableStreamRouteInfo? raise AgentParseError {
  let slots : Array[DurableStreamSlotInfo] = []
  let mut route_seen = false
  let mut max_readers : UInt32? = None
  let mut max_appends : UInt32? = None
  attrs.each(attr => {
    if attr.raw.has_prefix("#derive.durable_stream_slot") {
      let props = parse_derive_properties(attr.raw, "durable_stream_slot")
      for key, _ in props {
        if key != "input" &&
          key != "output" &&
          key != "name" &&
          key != "content_type" {
          raise AgentParseError(
            "Unknown #derive.durable_stream_slot property '\{key}'",
          )
        }
      }
      let input = props.get("input")
      let output = props.get("output")
      let source = match (input, output) {
        (Some(v), None) =>
          Input(quoted_value(v, "durable_stream_slot", "input"))
        (None, Some(v)) =>
          Output(quoted_value(v, "durable_stream_slot", "output"))
        _ =>
          raise AgentParseError(
            "#derive.durable_stream_slot requires exactly one of input or output",
          )
      }
      for slot in slots {
        if slot.source == source {
          raise AgentParseError("Duplicate #derive.durable_stream_slot source")
        }
      }
      slots.push({
        source,
        name: props
        .get("name")
        .map(v => quoted_value(v, "durable_stream_slot", "name")),
        content_type: props
        .get("content_type")
        .map(v => quoted_value(v, "durable_stream_slot", "content_type")),
      })
    } else if attr.raw.has_prefix("#derive.durable_streams") {
      if route_seen {
        raise AgentParseError("Duplicate #derive.durable_streams attribute")
      }
      route_seen = true
      let props = parse_derive_properties(attr.raw, "durable_streams")
      for key, value in props {
        match key {
          "max_concurrent_readers_per_stream" =>
            max_readers = Some(uint_value(value, "durable_streams", key))
          "max_append_requests_per_second_per_stream" =>
            max_appends = Some(uint_value(value, "durable_streams", key))
          _ =>
            raise AgentParseError(
              "Unknown #derive.durable_streams property '\{key}'",
            )
        }
      }
    }
  })
  if slots.is_empty() && !route_seen {
    None
  } else {
    Some({
      slots,
      max_concurrent_readers_per_stream: max_readers,
      max_append_requests_per_second_per_stream: max_appends,
    })
  }
}

///|
/// Extracts the HTTP endpoint from a `#derive.endpoint(get="/path")` attribute.
fn extract_endpoint(
  attrs : @list.List[@attribute.Attribute],
) -> HttpEndpointInfo? raise AgentParseError {
  let mut result : HttpEndpointInfo? = None
  attrs.each(attr => {
    match attr.parsed {
      Some(Apply({ qual: Some("derive"), name: "endpoint", }, props)) => {
        if result is Some(_) {
          raise AgentParseError(
            "Method must have exactly one #derive.endpoint attribute",
          )
        }
        let found : Array[(String, String)] = []
        let mut mode : String? = None
        props.each(fn(prop) {
          match prop {
            Labeled("mode", String(value)) => {
              if mode is Some(_) {
                raise AgentParseError("Duplicate endpoint mode")
              }
              if value != "durableStreams" &&
                value != "plain" &&
                value != "sse" &&
                value != "webSocket" {
                raise AgentParseError("Unknown HTTP route mode '\{value}'")
              }
              mode = Some(value)
            }
            Labeled(label, String(path)) =>
              if http_methods.contains(label) {
                found.push((label, path))
              }
            _ => ()
          }
        })
        if found.length() > 1 {
          raise AgentParseError(
            "Multiple HTTP methods in #derive.endpoint: found " +
            found.length().to_string(),
          )
        } else if found.length() == 0 {
          raise AgentParseError(
            "#derive.endpoint requires exactly one HTTP method (e.g. get=\"/path\")",
          )
        } else {
          let (http_method, path) = found[0]
          result = Some({
            http_method: Concrete(http_method),
            path,
            headers: [],
            auth: None,
            cors: [],
            durable_streams: None,
            mode,
          })
        }
      }
      _ => ()
    }
  })
  result
}

///|
/// Extracts endpoint headers from `#derive.endpoint_header("Header-Name", "param")` attributes.
fn extract_endpoint_headers(
  attrs : @list.List[@attribute.Attribute],
) -> Array[(String, String)] {
  let result : Array[(String, String)] = []
  attrs.each(fn(attr) {
    match attr.parsed {
      Some(Apply({ qual: Some("derive"), name: "endpoint_header", }, props)) => {
        let strings : Array[String] = []
        props.each(fn(prop) {
          match prop {
            Expr(String(s)) => strings.push(s)
            _ => ()
          }
        })
        if strings.length() >= 2 {
          result.push((strings[0], strings[1]))
        }
      }
      _ => ()
    }
  })
  result
}

///|
/// Extracts the endpoint auth flag from a `#derive.endpoint_auth(true/false)` attribute.
fn extract_endpoint_auth(attrs : @list.List[@attribute.Attribute]) -> Bool? {
  let mut result : Bool? = None
  attrs.each(fn(attr) {
    match attr.parsed {
      Some(Apply({ qual: Some("derive"), name: "endpoint_auth", }, props)) =>
        props.each(fn(prop) {
          match prop {
            Expr(Bool(b)) => result = Some(b)
            _ => ()
          }
        })
      _ => ()
    }
  })
  result
}

///|
/// Extracts CORS origins from a `#derive.endpoint_cors("o1", "o2")` attribute.
fn extract_endpoint_cors(
  attrs : @list.List[@attribute.Attribute],
) -> Array[String] {
  let result : Array[String] = []
  attrs.each(fn(attr) {
    match attr.parsed {
      Some(Apply({ qual: Some("derive"), name: "endpoint_cors", }, props)) =>
        props.each(fn(prop) {
          match prop {
            Expr(String(s)) => result.push(s)
            _ => ()
          }
        })
      _ => ()
    }
  })
  result
}

///|
/// Builds a composite `HttpEndpointInfo` from individual endpoint attributes.
fn build_endpoint_info(
  attrs : @list.List[@attribute.Attribute],
) -> HttpEndpointInfo? raise AgentParseError {
  let endpoint = extract_endpoint(attrs)
  let durable_streams = extract_durable_streams(attrs)
  if has_http_annotation(attrs, "http_handler") {
    if endpoint is Some(_) ||
      attrs.any(a => a.raw.has_prefix("#derive.endpoint")) {
      raise AgentParseError(
        "M01: HTTP handlers cannot have endpoint bindings or policy overrides",
      )
    }
    return Some({
      http_method: Any,
      path: "/",
      headers: [],
      auth: None,
      cors: [],
      durable_streams: None,
      mode: None,
    })
  }
  match endpoint {
    Some(ep) => {
      let headers = extract_endpoint_headers(attrs)
      let auth = extract_endpoint_auth(attrs)
      let cors = extract_endpoint_cors(attrs)
      Some({ ..ep, headers, auth, cors, durable_streams, })
    }
    None => {
      if durable_streams is Some(_) {
        raise AgentParseError(
          "Durable stream attributes require exactly one #derive.endpoint",
        )
      }
      None
    }
  }
}

///|
/// Extracts method parameter names and types from a function declaration AST.
fn extract_method_params(
  fun_decl : @syntax.FunDecl,
) -> Array[(String, ParamType)] {
  let params : Array[(String, ParamType)] = []
  match fun_decl.decl_params {
    Some(ps) =>
      ps.each(fn(p) {
        match p {
          Positional(binder~, ty=Some(ty)) | Labelled(binder~, ty=Some(ty)) => {
            let param_name = binder.name
            let param_type = syntax_type_to_param_type(ty) catch {
              _ => Simple("Unknown")
            }
            params.push((param_name, param_type))
          }
          _ => ()
        }
      })
    None => ()
  }
  params
}

///|
/// Extracts the return type from a function declaration, returning `None` for `Unit`.
fn extract_return_type(
  fun_decl : @syntax.FunDecl,
) -> ParamType? raise AgentParseError {
  match fun_decl.return_type {
    Some(ty) => {
      let pt = syntax_type_to_param_type(ty)
      if pt == Simple("Unit") {
        None
      } else {
        Some(pt)
      }
    }
    None => None
  }
}

///|
/// Validates the static snapshot restoration factory for an agent.
fn validate_snapshot_loader(
  fun_decl : @syntax.FunDecl,
  agent_name : String,
  multipart~ : Bool = false,
) -> Unit raise AgentParseError {
  let loader = if multipart {
    "async \{agent_name}::load_snapshot_parts(@agents.MultipartSnapshot"
  } else {
    "\{agent_name}::load_snapshot(Bytes"
  }
  let expected_signature = "\{loader}, @agents.SnapshotRestoreContext) -> Result[\{agent_name}, String]"
  let invalid_signature = fn() raise AgentParseError {
    raise AgentParseError(
      "Snapshot loader must have signature '\{expected_signature}'",
    )
  }
  if !(fun_decl.vis is Pub(..)) ||
    (fun_decl.is_async is Some(_)) != multipart ||
    !fun_decl.quantifiers.is_empty() ||
    (!multipart && !(fun_decl.error_type is @syntax.ErrorType::NoErrorType)) {
    invalid_signature()
  }
  let params : Array[ParamType] = []
  for param in fun_decl.decl_params.unwrap_or(@list.List([])) {
    match param {
      Positional(binder~, ty=Some(ty)) if binder.name != "self" => {
        let parsed = syntax_type_to_param_type(ty) catch {
          _ => {
            invalid_signature()
            abort("")
          }
        }
        params.push(parsed)
      }
      _ => invalid_signature()
    }
  }
  guard params.length() == 2 &&
    params[0] ==
    Simple(if multipart { "@agents.MultipartSnapshot" } else { "Bytes" }) &&
    params[1] == Simple("@agents.SnapshotRestoreContext") else {
    invalid_signature()
  }
  let return_type = extract_return_type(fun_decl)
  let has_expected_return = match return_type {
    Some(ResultType(Simple(ok), Simple(err))) =>
      (ok == agent_name || ok == "Self") && err == "String"
    _ => false
  }
  if !has_expected_return {
    invalid_signature()
  }
}

///|
/// Parses agent definitions from source files. Finds `#derive.agent` structs,
/// their constructors, and public methods.
#alias(parse_actors)
pub fn parse_agents(
  files : Array[(String, String)],
) -> Array[AgentInfo] raise AgentParseError {
  let agent_names : Map[String, String] = Map([])
  let agent_modes : Map[String, AgentMode] = Map([])
  let agent_serial : Map[String, Bool] = Map([])
  let agent_snapshotting : Map[String, AgentSnapshotting] = Map([])
  let agent_snapshot_kinds : Map[String, AgentSnapshotKind] = Map([])
  let agent_a2a : Map[String, A2aInfo] = Map([])
  let agent_constructors : Map[
    String,
    (Array[(String, ParamType)], String, String?),
  ] = Map([])
  let agent_methods : Map[String, Array[MethodInfo]] = Map([])
  let agent_snapshot_savers : Map[String, Bool] = Map([])
  let agent_snapshot_loaders : Map[String, Bool] = Map([])
  let agent_multipart_savers : Map[String, Bool] = Map([])
  let agent_multipart_loaders : Map[String, Bool] = Map([])
  let agent_json_derives : Map[String, Bool] = Map([])
  let agent_fields : Map[String, Array[(String, Bool)]] = Map([])
  let agent_mounts : Map[String, HttpMountInfo?] = Map([])
  let agent_providers : Map[String, String] = Map([])
  let mut has_init = false
  // Parse all files first, then run passes over all AST nodes
  // to avoid file-ordering dependencies
  let all_impls : Array[@syntax.Impl] = []
  for pair in files {
    let (filename, content) = pair
    let (impls, reports) = @parser.parse_string(content)
    if !reports.is_empty() {
      raise AgentParseError(
        "Invalid source in \{filename}: " +
        reports.map(r => r.to_string()).join("; "),
      )
    }
    impls.each(fn(impl_) { all_impls.push(impl_) })
  }
  // First pass: find #derive.agent annotated structs
  all_impls.each(impl_ => {
    match impl_ {
      TopTypeDef(type_decl) => {
        let router = has_http_annotation(type_decl.attrs, "http_router")
        let mut is_agent = false
        type_decl.attrs.each(fn(attr) {
          if derive_props(attr, "agent") is Some(_) {
            is_agent = true
          }
        })
        if router && is_agent {
          raise AgentParseError(
            "M01: #derive.http_router cannot be combined with #derive.agent",
          )
        }
        if is_agent || router {
          let name = type_decl.tycon
          if agent_names.contains(name) {
            raise AgentParseError("Duplicate agent type '\{name}'")
          }
          let description = extract_doc_string(type_decl.doc)
          let desc = if description == "" { name } else { description }
          let mode = if router {
            Ephemeral
          } else {
            extract_agent_mode(type_decl.attrs)
          }
          let snapshotting = extract_agent_snapshotting(type_decl.attrs)
          agent_names[name] = desc
          agent_modes[name] = mode
          agent_serial[name] = extract_agent_serial(type_decl.attrs)
          agent_snapshotting[name] = snapshotting
          if extract_agent_snapshot_kind(type_decl.attrs) is Some(kind) {
            if snapshotting is Disabled {
              raise AgentParseError(
                "Agent '\{name}' declares snapshot_kind, which needs enabled snapshotting; declare a snapshotting trigger too",
              )
            }
            agent_snapshot_kinds[name] = kind
          }
          if router {
            if type_decl.attrs.iter().any(a => a.raw.has_prefix("#derive.a2a")) {
              raise AgentParseError(
                "#derive.a2a cannot be used on an #derive.http_router",
              )
            }
          } else {
            match extract_a2a(type_decl.attrs) {
              Some(a2a) => agent_a2a[name] = a2a
              None => ()
            }
          }
          agent_methods[name] = []
          // Check for derive(ToJson) and derive(FromJson)
          let mut has_to_json = false
          let mut has_from_json = false
          type_decl.deriving.each(fn(d) {
            match d.type_name.name {
              Ident(name~) =>
                if name == "ToJson" {
                  has_to_json = true
                } else if name == "FromJson" {
                  has_from_json = true
                }
              Dot(id~, ..) =>
                if id == "FromJson" {
                  has_from_json = true
                } else if id == "ToJson" {
                  has_to_json = true
                }
            }
          })
          // `#derive(ToJson, @json.FromJson)` stays an attribute in the AST.
          type_decl.attrs.each(fn(attr) {
            if attr.parsed
              is Some(Apply({ qual: None, name: "derive", }, props)) {
              props.each(fn(prop) {
                if prop is Expr(Ident({ name, .. })) {
                  if name == "ToJson" {
                    has_to_json = true
                  } else if name == "FromJson" {
                    has_from_json = true
                  }
                }
              })
            }
          })
          agent_json_derives[name] = has_to_json && has_from_json
          // Extract struct field names and mutability
          let field_info : Array[(String, Bool)] = []
          match type_decl.components {
            Record(fields~) =>
              fields.each(fn(field) {
                field_info.push((field.name.label, field.mut_))
              })
            _ => ()
          }
          agent_fields[name] = field_info
          // Extract HTTP mount info
          let mount_path = extract_mount_path(type_decl.attrs)
          validate_http_type_annotations(type_decl.attrs, router, mount_path)
          let mount_info = match mount_path {
            Some(path) =>
              Some({
                path,
                auth: extract_mount_auth(type_decl.attrs),
                phantom: extract_mount_phantom(type_decl.attrs),
                agent_id_binding: extract_mount_agent_id(type_decl.attrs),
                create_route: extract_mount_create(type_decl.attrs),
                cors: extract_mount_cors(type_decl.attrs),
                webhook_suffix: extract_mount_webhook(type_decl.attrs),
                router,
                static_bindings: extract_file_mappings(
                  type_decl.attrs,
                  "static_file",
                ),
                filesystem_bindings: extract_file_mappings(
                  type_decl.attrs,
                  "expose_files",
                ),
                file_response_headers: extract_file_response_headers(
                  type_decl.attrs,
                ),
                openapi_provider_method: None,
              })
            None => None
          }
          agent_mounts[name] = mount_info
        }
      }
      _ => ()
    }
  })
  // Second pass: find constructors, snapshot loaders, public methods, and fn init
  all_impls.each(impl_ => {
    match impl_ {
      TopFuncDef(fun_decl~, ..) => {
        for role in ["http_handler", "openapi_provider"] {
          if has_http_annotation(fun_decl.attrs, role) {
            let declarations = fun_decl.attrs
              .filter(a => a.raw == "#derive.\{role}")
              .length()
            if declarations != 1 ||
              fun_decl.attrs
              .filter(a => a.raw.has_prefix("#derive.\{role}("))
              .length() !=
              0 {
              http_fail(
                "M01: role annotations must occur once without arguments",
              )
            }
            let owner = match fun_decl.type_name {
              Some({ name: Ident(name~), .. }) => agent_mounts.get(name)
              _ => None
            }
            if !(owner is Some(Some({ router: true, .. }))) ||
              !(fun_decl.vis is Pub(..)) ||
              fun_decl.name.name == "new" ||
              fun_decl.name.name == "load_snapshot" {
              http_fail(
                "M01: HTTP roles require public instance methods on an HTTP router",
              )
            }
            let params = extract_method_params(fun_decl)
            if params.is_empty() || params[0].1 != Simple("Self") {
              http_fail(
                "M01: HTTP roles require public instance methods on an HTTP router",
              )
            }
          }
        }
        // Check for fn init
        if fun_decl.type_name is None && fun_decl.name.name == "init" {
          has_init = true
        }
        match fun_decl.type_name {
          Some({ name: Ident(name~), .. }) =>
            if agent_names.contains(name) {
              if fun_decl.name.name == "new" {
                // Constructor
                let params = extract_method_params(fun_decl)
                let doc = extract_doc_string(fun_decl.doc)
                let desc = if doc == "" { "Creates a new \{name}" } else { doc }
                let hint = extract_prompt_hint(fun_decl.attrs)
                agent_constructors[name] = (params, desc, hint)
              } else if fun_decl.name.name == "load_snapshot" {
                validate_snapshot_loader(fun_decl, name)
                agent_snapshot_loaders[name] = true
              } else if fun_decl.name.name == "load_snapshot_parts" {
                validate_snapshot_loader(fun_decl, name, multipart=true)
                agent_multipart_loaders[name] = true
              } else if fun_decl.name.name == "save_snapshot_parts" {
                raise AgentParseError(
                  "Multipart save_snapshot_parts must implement @agents.MultipartSnapshottable",
                )
              } else if fun_decl.vis is Pub(..) {
                // Public method — check if first param is Self
                let mut is_method = false
                match fun_decl.decl_params {
                  Some(ps) => {
                    let mut first = true
                    ps.each(fn(p) {
                      if first {
                        first = false
                        match p {
                          Positional(ty=Some(Name(constr_id~, ..)), ..) =>
                            match constr_id.id {
                              Ident(name~) =>
                                if name == "Self" {
                                  is_method = true
                                }
                              _ => ()
                            }
                          _ => ()
                        }
                      }
                    })
                  }
                  None => ()
                }
                if is_method {
                  // Extract params (skip self)
                  let all_params = extract_method_params(fun_decl)
                  // Remove the first param (self : Self)
                  let params : Array[(String, ParamType)] = []
                  for i in 1..<all_params.length() {
                    params.push(all_params[i])
                  }
                  let return_type = extract_return_type(fun_decl) catch {
                    _ => None
                  }
                  let doc = extract_doc_string(fun_decl.doc)
                  let method_name = fun_decl.name.name
                  let desc = if doc == "" { method_name } else { doc }
                  let hint = extract_prompt_hint(fun_decl.attrs)
                  for attr in fun_decl.attrs {
                    match attr.parsed {
                      Some(
                        Apply(
                          { qual: Some("derive"), name: "endpoint", },
                          props,
                        ),
                      ) =>
                        for prop in props {
                          match prop {
                            Labeled("prefix" | "route_id", _) =>
                              raise AgentParseError(
                                "Tool-only endpoint option on agent method '\{method_name}'",
                              )
                            _ => ()
                          }
                        }
                      Some(
                        Apply(
                          {
                            qual: Some("derive"),
                            name: "endpoint_response_header",
                          },
                          _,
                        ),
                      ) =>
                        raise AgentParseError(
                          "Tool-only endpoint option on agent method '\{method_name}'",
                        )
                      _ => ()
                    }
                  }
                  let endpoint = build_endpoint_info(fun_decl.attrs)
                  if has_http_annotation(fun_decl.attrs, "openapi_provider") {
                    if agent_providers.contains(name) {
                      raise AgentParseError(
                        "M01: multiple OpenAPI providers on '\{name}'",
                      )
                    }
                    agent_providers[name] = method_name
                  }
                  let read_only = extract_read_only(fun_decl.attrs)
                  match agent_methods.get(name) {
                    Some(methods) =>
                      methods.push({
                        name: method_name,
                        description: desc,
                        prompt_hint: hint,
                        params,
                        return_type,
                        http_endpoint: endpoint,
                        read_only,
                      })
                    None => ()
                  }
                }
              }
            }
          _ => ()
        }
      }
      _ => ()
    }
  })
  // Third pass: detect instance-based snapshot savers
  all_impls.each(fn(impl_) {
    match impl_ {
      TopImpl(trait_~, self_ty~, ..) => {
        let is_snapshottable = match trait_.name {
          Ident(name~) => name == "Snapshottable"
          Dot(pkg~, id~) => id == "Snapshottable" && pkg == "agents"
        }
        let is_multipart = match trait_.name {
          Ident(name~) => name == "MultipartSnapshottable"
          Dot(pkg~, id~) => id == "MultipartSnapshottable" && pkg == "agents"
        }
        if is_snapshottable || is_multipart {
          match self_ty {
            Some(Name(constr_id~, ..)) =>
              match constr_id.id {
                Ident(name~) =>
                  if agent_names.contains(name) {
                    if is_multipart {
                      agent_multipart_savers[name] = true
                    } else {
                      agent_snapshot_savers[name] = true
                    }
                  }
                _ => ()
              }
            _ => ()
          }
        }
      }
      _ => ()
    }
  })
  // Validate
  let agents : Array[AgentInfo] = []
  for name, description in agent_names {
    let has_snapshot_saver = agent_snapshot_savers.get(name).unwrap_or(false)
    let has_snapshot_loader = agent_snapshot_loaders.get(name).unwrap_or(false)
    let has_multipart = agent_multipart_savers.get(name).unwrap_or(false)
    let has_multipart_loader = agent_multipart_loaders
      .get(name)
      .unwrap_or(false)
    if has_multipart != has_multipart_loader {
      raise AgentParseError(
        "Agent '\{name}' must define both @agents.MultipartSnapshottable and static async load_snapshot_parts",
      )
    }
    if has_multipart && (has_snapshot_saver || has_snapshot_loader) {
      raise AgentParseError(
        "Agent '\{name}' cannot combine byte and multipart snapshot hooks",
      )
    }
    if has_snapshot_saver != has_snapshot_loader {
      raise AgentParseError(
        "Agent '\{name}' must define both an @agents.Snapshottable save_snapshot implementation and a static load_snapshot factory",
      )
    }
    let snapshotting = agent_snapshotting.get(name).unwrap_or(Disabled)
    let router = agent_mounts.get(name).unwrap_or(None)
      is Some({ router: true, .. })
    if agent_modes.get(name) is Some(Ephemeral) &&
      !(snapshotting is Disabled) &&
      !router {
      raise AgentParseError(
        "Agent '\{name}' is ephemeral and declares snapshotting, but ephemeral agents take no snapshots. Remove the snapshotting option or make the agent durable.",
      )
    }
    let has_json_derives = agent_json_derives.get(name).unwrap_or(false)
    // Without a declared kind, Snapshottable and multipart hooks are custom code and
    // select application snapshots; derived ToJson/FromJson state takes runtime images.
    let snapshot_kind = match agent_snapshot_kinds.get(name) {
      Some(kind) => Some(kind)
      None if snapshotting is Disabled => None
      None if has_snapshot_saver || has_multipart => Some(Application)
      None => Some(RuntimeImage)
    }
    // Runtime image snapshots call no snapshot hook, so they need none.
    if !(snapshotting is Disabled) &&
      !(snapshot_kind is Some(RuntimeImage)) &&
      !has_json_derives &&
      !has_snapshot_saver &&
      !has_multipart {
      raise AgentParseError(
        "Agent '\{name}' has enabled snapshotting but must derive both ToJson and FromJson or define both an @agents.Snapshottable save_snapshot implementation and a static load_snapshot factory",
      )
    }
    match agent_constructors.get(name) {
      Some((params, ctor_desc, ctor_hint)) => {
        let config_type = match find_config_param(params) {
          Some((_, inner_name, _)) => Some(inner_name)
          None => None
        }
        agents.push({
          name,
          description,
          mode: agent_modes.get(name).unwrap_or(Durable),
          serial: agent_serial.get(name).unwrap_or(false),
          snapshotting,
          snapshot_kind,
          constructor_params: params,
          constructor_description: ctor_desc,
          constructor_prompt_hint: ctor_hint,
          methods: agent_methods.get(name).unwrap_or([]),
          has_init,
          has_snapshottable: has_snapshot_saver,
          has_multipart_snapshottable: has_multipart,
          has_json_derives,
          fields: agent_fields.get(name).unwrap_or([]),
          http_mount: agent_mounts
          .get(name)
          .unwrap_or(None)
          .map(m => { ..m, openapi_provider_method: agent_providers.get(name), }),
          config_type,
          a2a: agent_a2a.get(name),
        })
      }
      None => raise AgentParseError("Agent '\{name}' has no ::new constructor")
    }
  }
  // Validate multimodal nesting
  for agent in agents {
    validate_a2a(agent)
    // Validate constructor params. A multimodal parameter may be mixed with
    // other parameters (matching the Rust/TS SDKs); only nesting is rejected.
    for param in agent.constructor_params {
      let (pname, pt) = param
      validate_no_nested_multimodal(pname, pt)
    }
    // Validate methods
    for meth in agent.methods {
      for param in meth.params {
        let (pname, pt) = param
        validate_no_nested_multimodal(pname, pt)
      }
      match meth.return_type {
        Some(rt) => validate_no_nested_multimodal("return", rt)
        None => ()
      }
      // Validate no Config params in methods
      for p in meth.params {
        if is_config_type(p.1) {
          raise AgentParseError(
            "Config[T] parameter '\{p.0}' in method '\{meth.name}' of agent '\{agent.name}' is not allowed — Config[T] is only supported in constructors",
          )
        }
      }
      // Validate at most one InvocationContext param per method
      let context_count = meth.params
        .filter(fn(p) { is_invocation_context_type(p.1) })
        .length()
      if context_count > 1 {
        raise AgentParseError(
          "Method '\{meth.name}' of agent '\{agent.name}' has \{context_count} InvocationContext parameters; at most one is allowed",
        )
      }
      // A Principal, Caller or TokenProvenance is a live value, never method data.
      for p in meth.params {
        if contains_live_value_type(p.1) {
          raise AgentParseError(
            "Parameter '\{p.0}' of method '\{meth.name}' of agent '\{agent.name}': \{live_value_message}",
          )
        }
      }
      match meth.return_type {
        Some(rt) if contains_live_value_type(rt) =>
          raise AgentParseError(
            "Return type of method '\{meth.name}' of agent '\{agent.name}': \{live_value_message}",
          )
        _ => ()
      }
      // Validate ephemeral + read-only combination
      if meth.read_only is Some(_) && agent.mode is Ephemeral {
        raise AgentParseError(
          "Method '\{meth.name}' of ephemeral agent '\{agent.name}' is marked as read-only. read-only methods have no effect on ephemeral agents (no shared state to read). Remove the #derive.read_only attribute or make the agent durable.",
        )
      }
    }
    // Validate at most one InvocationContext param per constructor
    let ctor_context_count = agent.constructor_params
      .filter(fn(p) { is_invocation_context_type(p.1) })
      .length()
    if ctor_context_count > 1 {
      raise AgentParseError(
        "Constructor of agent '\{agent.name}' has \{ctor_context_count} InvocationContext parameters; at most one is allowed",
      )
    }
    for p in agent.constructor_params {
      if contains_live_value_type(p.1) {
        raise AgentParseError(
          "Constructor parameter '\{p.0}' of agent '\{agent.name}': \{live_value_message}",
        )
      }
    }
    // Validate at most one Config[T] param per constructor
    let config_params = agent.constructor_params.filter(fn(p) {
      is_config_type(p.1)
    })
    if config_params.length() > 1 {
      raise AgentParseError(
        "Constructor of agent '\{agent.name}' has \{config_params.length()} Config parameters; at most one is allowed",
      )
    }
    // Validate Config[T] inner type must be a Simple name
    for p in config_params {
      match unwrap_config_type(p.1) {
        Some(Simple(_)) => ()
        Some(other) =>
          raise AgentParseError(
            "Config parameter '\{p.0}' of agent '\{agent.name}' must use a simple type name, got \{@debug.to_string(other)}",
          )
        None => ()
      }
    }
  }
  let value_types = Map::from_array(
    parse_value_types(files).map(value_type => (value_type.name, value_type)),
  )
  validate_http_routes(agents, value_types~)
  agents
}

///|
/// A skill parsed from `skill(...)` inside `#derive.a2a(...)`.
#derive(Debug, Eq)
pub(all) struct A2aSkillInfo {
  id : String
  name : String
  description : String?
  tags : Array[String]
  examples : Array[String]
}

///|
/// The A2A handler declaration parsed from `#derive.a2a(...)` on an agent struct:
///
/// ```text
/// #derive.a2a(
///   handler="on_message",
///   accepts("text/plain"),
///   produces("text/plain"),
///   skill(id="order-help", name="Order help", description="...", tags("orders"), examples("...")),
/// )
/// ```
#derive(Debug, Eq)
pub(all) struct A2aInfo {
  handler : String
  accepts : Array[String]
  produces : Array[String]
  skills : Array[A2aSkillInfo]
}

///|
fn a2a_strings(
  props : @list.List[@attribute.Prop],
  what : String,
) -> Array[String] raise AgentParseError {
  let out : Array[String] = []
  for prop in props.to_array() {
    match prop {
      Expr(String(s)) => out.push(s)
      _ =>
        raise AgentParseError(
          "#derive.a2a \{what}(...) takes only string literals",
        )
    }
  }
  out
}

///|
fn a2a_skill(
  props : @list.List[@attribute.Prop],
) -> A2aSkillInfo raise AgentParseError {
  let mut id : String? = None
  let mut name : String? = None
  let mut description : String? = None
  let tags : Array[String] = []
  let examples : Array[String] = []
  for prop in props.to_array() {
    match prop {
      Labeled("id", String(s)) => id = Some(s)
      Labeled("name", String(s)) => name = Some(s)
      Labeled("description", String(s)) => description = Some(s)
      Expr(Apply({ qual: None, name: "tags", }, values)) =>
        tags.append(a2a_strings(values, "tags"))
      Expr(Apply({ qual: None, name: "examples", }, values)) =>
        examples.append(a2a_strings(values, "examples"))
      _ =>
        raise AgentParseError(
          "#derive.a2a skill(...) takes id=, name=, description=, tags(...) and examples(...)",
        )
    }
  }
  guard id is Some(id) && name is Some(name) else {
    raise AgentParseError("#derive.a2a skill(...) requires id= and name=")
  }
  { id, name, description, tags, examples, }
}

///|
/// Extracts the A2A handler declaration from a `#derive.a2a(...)` attribute.
fn extract_a2a(
  attrs : @list.List[@attribute.Attribute],
) -> A2aInfo? raise AgentParseError {
  let mut result : A2aInfo? = None
  for attr in attrs.to_array() {
    guard attr.raw == "#derive.a2a" || attr.raw.has_prefix("#derive.a2a(") else {
      continue
    }
    guard attr.parsed
      is Some(Apply({ qual: Some("derive"), name: "a2a", }, props)) else {
      raise AgentParseError(
        "#derive.a2a is malformed; write #derive.a2a(handler=\"method\", ...)",
      )
    }
    if result is Some(_) {
      raise AgentParseError("An agent can have only one #derive.a2a attribute")
    }
    let mut handler : String? = None
    let accepts : Array[String] = []
    let produces : Array[String] = []
    let skills : Array[A2aSkillInfo] = []
    for prop in props.to_array() {
      match prop {
        Labeled("handler", String(s)) | Expr(String(s)) => {
          if handler is Some(_) {
            raise AgentParseError("#derive.a2a takes one handler=")
          }
          handler = Some(s)
        }
        Expr(Apply({ qual: None, name: "accepts", }, values)) =>
          accepts.append(a2a_strings(values, "accepts"))
        Expr(Apply({ qual: None, name: "produces", }, values)) =>
          produces.append(a2a_strings(values, "produces"))
        Expr(Apply({ qual: None, name: "skill", }, values)) =>
          skills.push(a2a_skill(values))
        _ =>
          raise AgentParseError(
            "#derive.a2a takes handler=, accepts(...), produces(...) and skill(...)",
          )
      }
    }
    guard handler is Some(handler) && handler != "" else {
      raise AgentParseError("#derive.a2a requires a nonempty handler=")
    }
    result = Some({ handler, accepts, produces, skills, })
  }
  result
}

///|
/// Checks what the code generator sees of an A2A handler: the method exists and
/// takes one `@multimodal.Standard` parameter. The host checks the rest of the
/// handler's shape when the component is deployed.
fn validate_a2a(agent : AgentInfo) -> Unit raise AgentParseError {
  guard agent.a2a is Some(a2a) else { return }
  guard agent.methods.iter().find_first(m => m.name == a2a.handler)
    is Some(method) else {
    raise AgentParseError(
      "Agent '\{agent.name}' declares A2A handler '\{a2a.handler}', but it has no method with that name",
    )
  }
  match visible_params(method.params) {
    [(_, Simple("@multimodal.Standard"))] => ()
    _ =>
      raise AgentParseError(
        "Agent '\{agent.name}' A2A handler '\{a2a.handler}' must take exactly one @multimodal.Standard parameter",
      )
  }
}

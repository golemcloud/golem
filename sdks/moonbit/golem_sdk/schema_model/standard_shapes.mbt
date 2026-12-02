// The single MoonBit definition of the standard multimodal value and the task
// update. The shapes match `golem_schema::schema::multimodal` on the host.

///|
fn role_metadata_of(role : @types.Role) -> @types.MetadataEnvelope {
  { ..empty_metadata(), role: Some(role), }
}

///|
fn standard_part_record(first : NamedFieldType) -> SchemaType {
  schema_type(
    Record([
      first,
      field("media-type", schema_type(Option(schema_type(String)))),
      field("filename", schema_type(Option(schema_type(String)))),
      field(
        "metadata",
        schema_type(
          Option(schema_type(Map(schema_type(String), schema_type(Json)))),
        ),
      ),
    ]),
  )
}

///|
/// One part of the standard multimodal value:
/// `variant { text(..), binary(..), data(..) }`.
pub fn standard_part_type() -> SchemaType {
  schema_type(
    Variant([
      variant_case(
        "text",
        payload=standard_part_record(field("text", schema_type(String))),
      ),
      variant_case(
        "binary",
        payload=standard_part_record(
          field(
            "content",
            schema_type(
              Variant([
                variant_case(
                  "inline",
                  payload=schema_type(
                    Binary({
                      mime_types: None,
                      min_bytes: None,
                      max_bytes: None,
                    }),
                  ),
                ),
                variant_case(
                  "url",
                  payload=schema_type(
                    Url({ allowed_schemes: None, allowed_hosts: None, }),
                  ),
                ),
              ]),
            ),
          ),
        ),
      ),
      variant_case(
        "data",
        payload=standard_part_record(field("data", schema_type(Json))),
      ),
    ]),
  )
}

///|
/// The standard multimodal value: a `list<part>` with the
/// `standard-multimodal` role.
pub fn standard_multimodal_type() -> SchemaType {
  schema_type(
    List(standard_part_type()),
    metadata=role_metadata_of(@types.StandardMultimodal),
  )
}

///|
/// The task update, with the `task-update` role:
/// `variant { progress(parts), artifact({ id, parts, append, last }) }`.
pub fn task_update_type() -> SchemaType {
  schema_type(
    Variant([
      variant_case("progress", payload=standard_multimodal_type()),
      variant_case(
        "artifact",
        payload=schema_type(
          Record([
            field("id", schema_type(String)),
            field("parts", standard_multimodal_type()),
            field("append", schema_type(Bool)),
            field("last", schema_type(Bool)),
          ]),
        ),
      ),
    ]),
    metadata=role_metadata_of(@types.TaskUpdate),
  )
}

///|
/// The name of a shape role, or `None` for any other role.
fn shape_role_name(role : @types.Role?) -> String? {
  match role {
    Some(@types.StandardMultimodal) => Some("standard-multimodal")
    Some(@types.TaskUpdate) => Some("task-update")
    _ => None
  }
}

///|
/// Check that a type with the `standard-multimodal` or `task-update` role has
/// that role's shape. Returns the first difference, or `None` for a match or
/// any other role. Case and field names, their order and payload structure
/// must match; metadata other than the role and the restrictions of `binary`
/// and `url` are not compared.
pub fn check_role_shape(graph : SchemaGraph, ty : SchemaType) -> String? {
  let expected = match ty.metadata.role {
    Some(@types.StandardMultimodal) => standard_multimodal_type()
    Some(@types.TaskUpdate) => task_update_type()
    _ => return None
  }
  compare_shape(graph, expected, ty, [])
}

///|
fn resolve_shape_ref(graph : SchemaGraph, ty : SchemaType) -> SchemaType? {
  let visited : Map[String, Unit] = Map([])
  for current = ty {
    match current.body {
      Ref(id) => {
        if visited.contains(id) {
          break None
        }
        visited[id] = ()
        match lookup_def(graph, id) {
          Some(body) => continue body
          None => break None
        }
      }
      _ => break Some(current)
    }
  }
}

///|
fn shape_kind_name(body : SchemaTypeBody) -> String {
  match body {
    Record(_) => "a record"
    Variant(_) => "a variant"
    List(_) => "a list"
    Option(_) => "an option"
    Map(_, _) => "a map"
    String => "a string"
    Bool => "a bool"
    Json => "json"
    Binary(_) => "binary"
    Url(_) => "a url"
    _ => "another type"
  }
}

///|
fn shape_role_label(role : @types.Role?) -> String {
  match shape_role_name(role) {
    Some(name) => name
    None => if role is None { "none" } else { "another role" }
  }
}

///|
fn compare_shape(
  graph : SchemaGraph,
  expected : SchemaType,
  actual : SchemaType,
  path : Array[String],
) -> String? {
  let at = if path.is_empty() { "the root" } else { "`\{path.join(".")}`" }
  guard resolve_shape_ref(graph, actual) is Some(resolved) else {
    return Some("\{at} is an unresolvable reference")
  }
  let actual_role = match actual.metadata.role {
    Some(_) as role => role
    None => resolved.metadata.role
  }
  // The root carries the role being checked, so only nested roles are compared.
  if !path.is_empty() && expected.metadata.role != actual_role {
    return Some(
      "\{at} must have role \{shape_role_label(expected.metadata.role)}, found \{shape_role_label(actual_role)}",
    )
  }
  fn nested(name : String) -> Array[String] {
    let next = path.copy()
    next.push(name)
    next
  }

  match (expected.body, resolved.body) {
    (Record(e), Record(a)) => {
      let e_names = e.map(f => f.name)
      let a_names = a.map(f => f.name)
      if e_names != a_names {
        return Some(
          "\{at} must have the fields [\{e_names.join(", ")}], found [\{a_names.join(", ")}]",
        )
      }
      for i in 0..<e.length() {
        match compare_shape(graph, e[i].body, a[i].body, nested(e[i].name)) {
          Some(_) as difference => return difference
          None => ()
        }
      }
      None
    }
    (Variant(e), Variant(a)) => {
      let e_names = e.map(c => c.name)
      let a_names = a.map(c => c.name)
      if e_names != a_names {
        return Some(
          "\{at} must have the cases [\{e_names.join(", ")}], found [\{a_names.join(", ")}]",
        )
      }
      for i in 0..<e.length() {
        let case_path = nested(e[i].name)
        match (e[i].payload, a[i].payload) {
          (Some(ep), Some(ap)) =>
            match compare_shape(graph, ep, ap, case_path) {
              Some(_) as difference => return difference
              None => ()
            }
          (None, None) => ()
          _ => return Some("`\{case_path.join(".")}` has a different payload")
        }
      }
      None
    }
    (List(e), List(a)) | (Option(e), Option(a)) =>
      compare_shape(graph, e, a, path)
    (Map(ek, ev), Map(ak, av)) =>
      match compare_shape(graph, ek, ak, path) {
        Some(_) as difference => difference
        None => compare_shape(graph, ev, av, path)
      }
    (String, String)
    | (Bool, Bool)
    | (Json, Json)
    | (Binary(_), Binary(_))
    | (Url(_), Url(_)) => None
    (e, a) =>
      Some("\{at} must be \{shape_kind_name(e)}, found \{shape_kind_name(a)}")
  }
}

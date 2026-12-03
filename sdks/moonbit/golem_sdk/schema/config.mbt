///|
// Keep casing aligned with golem_sdk_tools/lib/config_types.mbt. The native
// generator cannot import this SDK's Wasm host bindings.
fn canonical_config_name(name : String) -> String {
  let buffer = StringBuilder()
  let chars : Array[Char] = []
  fn emit(start : Int32, end : Int32) {
    let mut lower_start = start
    if !buffer.is_empty() {
      buffer.write_string(@unicode.to_uppercase(chars[start]))
      lower_start += 1
    }
    for i in lower_start..<end {
      // heck lowercases a terminal sigma even without a preceding cased letter.
      if chars[i] == 'Σ' && i == end - 1 {
        buffer.write_char('ς')
      } else {
        buffer.write_string(@unicode.to_lowercase(chars[i]))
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
  buffer.to_string()
}

///|
fn config_names(names : Array[String]) -> Array[String] raise WireError {
  let seen : Map[String, Unit] = Map([])
  names.map(original => {
    let name = canonical_config_name(original)
    if name.is_empty() || name.has_prefix("$") || seen.contains(name) {
      raise WireError::Invalid(
        "invalid or duplicate canonical config name: " + name,
      )
    }
    seen[name] = ()
    name
  })
}

///|
// Project only config graphs. Positional codecs and ordinary method schemas
// retain their native fields; discriminator literals and catalog paths are data.
pub fn canonical_config_graph(
  graph : @types.SchemaGraph,
) -> @types.SchemaGraph raise WireError {
  let nodes = graph.type_nodes.mapi((index, node) => {
    let body = match node.body {
      @types.RecordType(fields) => {
        let names = config_names(fields.map(field => field.name))
        @types.RecordType(
          fields.mapi((i, field) => {
            ..field,
            name: names[i],
            metadata: config_metadata(graph, field.body, field.metadata),
          }),
        )
      }
      @types.EnumType(cases) => @types.EnumType(config_names(cases))
      @types.VariantType(cases) => {
        let names = config_names(cases.map(case => case.name))
        @types.VariantType(
          cases.mapi((i, case) => {
            ..case,
            name: names[i],
            metadata: match case.payload {
              Some(payload) => config_metadata(graph, payload, case.metadata)
              None => config_metadata(graph, index, case.metadata)
            },
          }),
        )
      }
      @types.UnionType(spec) =>
        @types.UnionType({
          branches: spec.branches.map(branch => {
            let discriminator = match branch.discriminator {
              @types.FieldEquals(field) =>
                @types.FieldEquals({
                  ..field,
                  field_name: canonical_config_name(field.field_name),
                })
              @types.FieldAbsent(name) =>
                @types.FieldAbsent(canonical_config_name(name))
              other => other
            }
            {
              ..branch,
              discriminator,
              metadata: config_metadata(graph, branch.body, branch.metadata),
            }
          }),
        })
      other => other
    }
    @types.SchemaTypeNode::{
      body,
      metadata: config_metadata(graph, index, node.metadata),
    }
  })
  // A recursive type reused by a method must not share the projected definition.
  let defs = if nodes == graph.type_nodes {
    graph.defs
  } else {
    graph.defs.map(def => { ..def, id: def.id + "/config", })
  }
  { ..graph, type_nodes: nodes, defs, }
}

///|
fn config_metadata(
  graph : @types.SchemaGraph,
  index : Int32,
  metadata : @types.MetadataEnvelope,
) -> @types.MetadataEnvelope raise WireError {
  if metadata.examples.is_empty() {
    metadata
  } else {
    {
      ..metadata,
      examples: metadata.examples.map(text => {
        let json = @json.parse(text) catch {
          error =>
            raise WireError::Invalid("invalid config example: " + repr(error))
        }
        config_example(graph, index, json).stringify()
      }),
    }
  }
}

///|
// Walk the source schema, not object keys in isolation: map keys, strings,
// union tags and discriminator literals are data rather than field names.
fn config_example(
  graph : @types.SchemaGraph,
  index : Int32,
  json : Json,
) -> Json raise WireError {
  match (graph.type_nodes[index].body, json) {
    (@types.RefType(def), _) =>
      config_example(graph, graph.defs[def].body, json)
    (@types.RecordType(fields), Object(values)) => {
      let projected : Map[String, Json] = Map([])
      for name, value in values {
        match fields.iter().find_first(field => field.name == name) {
          Some(field) =>
            projected[canonical_config_name(name)] = config_example(
              graph,
              field.body,
              value,
            )
          None => projected[name] = value
        }
      }
      Json::object(projected)
    }
    (@types.EnumType(cases), String(name)) =>
      if cases.contains(name) {
        Json::string(canonical_config_name(name))
      } else {
        json
      }
    (@types.VariantType(cases), String(name)) =>
      if cases.any(case => case.name == name && case.payload is None) {
        Json::string(canonical_config_name(name))
      } else {
        json
      }
    (@types.VariantType(cases), Object(values)) => {
      let projected : Map[String, Json] = Map([])
      for name, value in values {
        match cases.iter().find_first(case => case.name == name) {
          Some({ payload: Some(payload), .. }) =>
            projected[canonical_config_name(name)] = config_example(
              graph, payload, value,
            )
          _ => projected[name] = value
        }
      }
      Json::object(projected)
    }
    (@types.OptionType(item), _) =>
      if json is Null {
        json
      } else {
        config_example(graph, item, json)
      }
    (@types.TupleType(items), Array(values)) =>
      Json::array(
        values.mapi((i, value) => {
          match items.get(i) {
            Some(item) => config_example(graph, item, value)
            None => value
          }
        }),
      )
    (@types.ListType(item), Array(values)) =>
      Json::array(values.map(value => config_example(graph, item, value)))
    (@types.FixedListType(spec), Array(values)) =>
      Json::array(
        values.map(value => config_example(graph, spec.element, value)),
      )
    (@types.MapType(spec), Array(entries)) =>
      Json::array(
        entries.map(entry => {
          match entry {
            Array([key, value]) =>
              Json::array([
                config_example(graph, spec.key, key),
                config_example(graph, spec.value, value),
              ])
            _ => entry
          }
        }),
      )
    (@types.ResultType(spec), Object(values)) => {
      let projected : Map[String, Json] = Map([])
      for name, value in values {
        let body = match name {
          "ok" => spec.ok
          "err" => spec.err
          _ => None
        }
        projected[name] = match body {
          Some(body) => config_example(graph, body, value)
          None => value
        }
      }
      Json::object(projected)
    }
    (@types.UnionType(spec), Object(values)) => {
      let branches = spec.branches.filter(branch => {
        match branch.discriminator {
          @types.FieldEquals(field) =>
            match values.get(field.field_name) {
              Some(String(value)) =>
                field.literal.map(literal => literal == value).unwrap_or(true)
              Some(_) => field.literal is None
              None => false
            }
          @types.FieldAbsent(name) => !values.contains(name)
          _ => false
        }
      })
      if branches.length() == 1 {
        config_example(graph, branches[0].body, json)
      } else {
        json
      }
    }
    _ => json
  }
}

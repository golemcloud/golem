// The standard multimodal value and the task update. Their schema types are
// `@model.standard_multimodal_type()` and `@model.task_update_type()`; every
// mapping below is driven by them, so the wire form matches the host and the
// other SDKs.

///|
/// Optional fields every standard part carries. `metadata` keeps an absent map
/// apart from an empty one.
#derive(Debug, Eq)
pub(all) struct PartAnnotations {
  media_type : String?
  filename : String?
  metadata : Map[String, Json]?
}

///|
pub fn PartAnnotations::new(
  media_type? : String,
  filename? : String,
  metadata? : Map[String, Json],
) -> PartAnnotations {
  { media_type, filename, metadata, }
}

///|
/// The content of a binary part: inline bytes or a URL reference.
#derive(Debug, Eq)
pub(all) enum BinaryContent {
  Inline(Bytes)
  Url(String)
}

///|
/// One part of the standard multimodal value.
#derive(Debug, Eq)
pub(all) enum Part {
  Text(text~ : String, annotations~ : PartAnnotations)
  Binary(content~ : BinaryContent, annotations~ : PartAnnotations)
  Data(data~ : Json, annotations~ : PartAnnotations)
}

///|
/// A text part.
pub fn Part::text(
  text : String,
  media_type? : String,
  filename? : String,
  metadata? : Map[String, Json],
) -> Part {
  Text(text~, annotations={ media_type, filename, metadata, })
}

///|
/// An inline binary part with its media type.
pub fn Part::binary(
  bytes : Bytes,
  media_type : String,
  filename? : String,
  metadata? : Map[String, Json],
) -> Part {
  Binary(content=Inline(bytes), annotations={
    media_type: Some(media_type),
    filename,
    metadata,
  })
}

///|
/// A binary part that refers to its content by URL.
pub fn Part::url(
  url : String,
  media_type? : String,
  filename? : String,
  metadata? : Map[String, Json],
) -> Part {
  Binary(content=Url(url), annotations={ media_type, filename, metadata, })
}

///|
/// A JSON data part.
pub fn Part::data(
  data : Json,
  media_type? : String,
  filename? : String,
  metadata? : Map[String, Json],
) -> Part {
  Data(data~, annotations={ media_type, filename, metadata, })
}

///|
/// The standard multimodal value: text, binary and JSON data parts. It is the
/// value that A2A, MCP and the other Golem protocols share, and the only input
/// an A2A handler accepts. Its schema is a list of parts with the
/// `standard-multimodal` role.
#derive(Debug, Eq)
pub(all) struct Standard {
  parts : Array[Part]
}

///|
pub fn Standard::new(parts : Array[Part]) -> Standard {
  { parts, }
}

///|
/// A progress or artifact update that an A2A handler streams. Its schema is
/// `variant { progress(parts), artifact({ id, parts, append, last }) }` with
/// the `task-update` role.
#derive(Debug, Eq)
pub(all) enum TaskUpdate {
  Progress(Standard)
  Artifact(id~ : String, parts~ : Standard, append~ : Bool, last~ : Bool)
}

///|
pub fn TaskUpdate::progress(parts : Array[Part]) -> TaskUpdate {
  Progress({ parts, })
}

///|
/// An artifact update; `append` and `last` default to `false`.
pub fn TaskUpdate::artifact(
  id : String,
  parts : Array[Part],
  append~ : Bool = false,
  last~ : Bool = false,
) -> TaskUpdate {
  Artifact(id~, parts={ parts, }, append~, last~)
}

// ============================================================
// MoonBit value <-> SchemaValue
// ============================================================

///|
fn optional_string_value(value : String?) -> @model.SchemaValue {
  @model.SchemaValue::Option(
    match value {
      Some(v) => Some(@model.SchemaValue::String(v))
      None => None
    },
  )
}

///|
fn part_value(
  index : UInt32,
  first : @model.SchemaValue,
  annotations : PartAnnotations,
) -> @model.SchemaValue {
  let metadata = match annotations.metadata {
    Some(entries) => {
      let out : Array[@model.SchemaMapEntry] = []
      for key, value in entries {
        out.push({
          key: @model.SchemaValue::String(key),
          value: @model.SchemaValue::Json(value.stringify()),
        })
      }
      @model.SchemaValue::Option(Some(@model.SchemaValue::Map(out)))
    }
    None => @model.SchemaValue::Option(None)
  }
  @model.SchemaValue::Variant(
    index,
    Some(
      @model.SchemaValue::Record([
        first,
        optional_string_value(annotations.media_type),
        optional_string_value(annotations.filename),
        metadata,
      ]),
    ),
  )
}

///|
fn standard_to_value(value : Standard) -> @model.SchemaValue {
  let parts : Array[@model.SchemaValue] = []
  for part in value.parts {
    parts.push(
      match part {
        Text(text~, annotations~) =>
          part_value(0, @model.SchemaValue::String(text), annotations)
        Binary(content~, annotations~) => {
          let content_value = match content {
            Inline(bytes) =>
              @model.SchemaValue::Variant(
                0,
                Some(@model.SchemaValue::Binary(bytes.to_fixedarray(), None)),
              )
            Url(url) =>
              @model.SchemaValue::Variant(1, Some(@model.SchemaValue::Url(url)))
          }
          part_value(1, content_value, annotations)
        }
        Data(data~, annotations~) =>
          part_value(2, @model.SchemaValue::Json(data.stringify()), annotations)
      },
    )
  }
  @model.SchemaValue::List(parts)
}

///|
fn task_update_to_value(value : TaskUpdate) -> @model.SchemaValue {
  match value {
    Progress(parts) =>
      @model.SchemaValue::Variant(0, Some(standard_to_value(parts)))
    Artifact(id~, parts~, append~, last~) =>
      @model.SchemaValue::Variant(
        1,
        Some(
          @model.SchemaValue::Record([
            @model.SchemaValue::String(id),
            standard_to_value(parts),
            @model.SchemaValue::Bool(append),
            @model.SchemaValue::Bool(last),
          ]),
        ),
      )
  }
}

///|
fn shape_error(
  what : String,
  value : @model.SchemaValue,
) -> @schema.FromSchemaError {
  @schema.FromSchemaError::shape_mismatch(what, @schema.value_kind(value), what)
}

///|
fn optional_string_from(
  value : @model.SchemaValue,
) -> String? raise @schema.FromSchemaError {
  match value {
    @model.SchemaValue::Option(None) => None
    @model.SchemaValue::Option(Some(@model.SchemaValue::String(v))) => Some(v)
    other => raise shape_error("optional string", other)
  }
}

///|
fn annotations_from(
  media_type : @model.SchemaValue,
  filename : @model.SchemaValue,
  metadata : @model.SchemaValue,
) -> PartAnnotations raise @schema.FromSchemaError {
  let metadata = match metadata {
    @model.SchemaValue::Option(None) => None
    @model.SchemaValue::Option(Some(@model.SchemaValue::Map(entries))) => {
      let out : Map[String, Json] = Map([])
      for entry in entries {
        match (entry.key, entry.value) {
          (@model.SchemaValue::String(key), @model.SchemaValue::Json(text)) =>
            out[key] = @schema.parse_json_value(text)
          _ => raise @schema.FromSchemaError::custom("invalid metadata entry")
        }
      }
      Some(out)
    }
    other => raise shape_error("optional metadata map", other)
  }
  {
    media_type: optional_string_from(media_type),
    filename: optional_string_from(filename),
    metadata,
  }
}

///|
fn part_from_value(
  value : @model.SchemaValue,
) -> Part raise @schema.FromSchemaError {
  guard value
    is @model.SchemaValue::Variant(
      index,
      Some(@model.SchemaValue::Record([first, media_type, filename, metadata])),
    ) else {
    raise shape_error("standard multimodal part", value)
  }
  let annotations = annotations_from(media_type, filename, metadata)
  match (index, first) {
    (0, @model.SchemaValue::String(text)) => Text(text~, annotations~)
    (
      1,
      @model.SchemaValue::Variant(0, Some(@model.SchemaValue::Binary(bytes, _))),
    ) => Binary(content=Inline(Bytes::from_array(bytes[:])), annotations~)
    (1, @model.SchemaValue::Variant(1, Some(@model.SchemaValue::Url(url)))) =>
      Binary(content=Url(url), annotations~)
    (2, @model.SchemaValue::Json(text)) =>
      Data(data=@schema.parse_json_value(text), annotations~)
    _ => raise shape_error("standard multimodal part", value)
  }
}

///|
fn standard_from_value(
  value : @model.SchemaValue,
) -> Standard raise @schema.FromSchemaError {
  guard value is @model.SchemaValue::List(items) else {
    raise shape_error("standard multimodal list", value)
  }
  let parts : Array[Part] = []
  for item in items {
    parts.push(part_from_value(item))
  }
  { parts, }
}

///|
fn task_update_from_value(
  value : @model.SchemaValue,
) -> TaskUpdate raise @schema.FromSchemaError {
  match value {
    @model.SchemaValue::Variant(0, Some(parts)) =>
      Progress(standard_from_value(parts))
    @model.SchemaValue::Variant(
      1,
      Some(
        @model.SchemaValue::Record(
          [
            @model.SchemaValue::String(id),
            parts,
            @model.SchemaValue::Bool(append),
            @model.SchemaValue::Bool(last),
          ],
        ),
      ),
    ) => Artifact(id~, parts=standard_from_value(parts), append~, last~)
    other => raise shape_error("task update", other)
  }
}

// ============================================================
// SchemaValue <-> wire nodes, driven by the shape type
// ============================================================

///|
fn append_shape_type(
  encoder : @schema.WireTypeEncoder,
  ty : @model.SchemaType,
) -> Int32 {
  let body : @types.SchemaTypeBody = match ty.body {
    Record(fields) => {
      let out : Array[@types.NamedFieldType] = []
      for f in fields {
        out.push({
          name: f.name,
          body: append_shape_type(encoder, f.body),
          metadata: f.metadata,
        })
      }
      @types.RecordType(out)
    }
    Variant(cases) => {
      let out : Array[@types.VariantCaseType] = []
      for c in cases {
        let payload = match c.payload {
          Some(p) => Some(append_shape_type(encoder, p))
          None => None
        }
        out.push({ name: c.name, payload, metadata: c.metadata, })
      }
      @types.VariantType(out)
    }
    List(element) => @types.ListType(append_shape_type(encoder, element))
    Option(element) => @types.OptionType(append_shape_type(encoder, element))
    Map(key, value) => {
      let key = append_shape_type(encoder, key)
      let value = append_shape_type(encoder, value)
      @types.MapType({ key, value, })
    }
    String => @types.StringType
    Json => @types.JsonType
    Bool => @types.BoolType
    Binary(restrictions) => @types.BinaryType(restrictions)
    Url(restrictions) => @types.UrlType(restrictions)
    _ => abort("unexpected type in a standard multimodal shape")
  }
  encoder.push_with_metadata(body, ty.metadata)
}

///|
fn checked_text(value : String) -> String raise @schema.WireError {
  guard @model.is_unicode_text(value) else {
    raise @schema.WireError::Invalid(
      "standard multimodal text contains an unpaired surrogate",
    )
  }
  value
}

///|
fn append_shape_value(
  encoder : @schema.WireEncoder,
  value : @model.SchemaValue,
) -> Int32 raise @schema.WireError {
  let node : @types.SchemaValueNode = match value {
    Record(fields) => {
      let out : Array[Int32] = []
      for f in fields {
        out.push(append_shape_value(encoder, f))
      }
      @types.RecordValue(out)
    }
    Variant(index, payload) => {
      let payload = match payload {
        Some(p) => Some(append_shape_value(encoder, p))
        None => None
      }
      @types.VariantValue({ case: index, payload, })
    }
    List(items) => {
      let out : Array[Int32] = []
      for item in items {
        out.push(append_shape_value(encoder, item))
      }
      @types.ListValue(out)
    }
    Option(inner) =>
      @types.OptionValue(
        match inner {
          Some(v) => Some(append_shape_value(encoder, v))
          None => None
        },
      )
    Map(entries) => {
      let out : Array[@types.MapEntry] = []
      for entry in entries {
        let key = append_shape_value(encoder, entry.key)
        let value = append_shape_value(encoder, entry.value)
        out.push({ key, value, })
      }
      @types.MapValue(out)
    }
    String(text) => @types.StringValue(checked_text(text))
    Json(text) => @types.JsonValue(text)
    Bool(flag) => @types.BoolValue(flag)
    Url(url) => @types.UrlValue(checked_text(url))
    Binary(bytes, mime_type) => @types.BinaryValue({ bytes, mime_type, })
    _ =>
      raise @schema.WireError::Invalid(
        "unexpected value in a standard multimodal shape",
      )
  }
  encoder.push(node)
}

///|
fn read_shape_value(
  reader : @schema.WireReader,
  index : Int32,
  ty : @model.SchemaType,
) -> @model.SchemaValue raise @schema.WireError {
  let mismatch = @schema.WireError::Invalid(
    "standard multimodal: value does not match its shape",
  )
  match (ty.body, @schema.wire_node(reader, index)) {
    (Record(fields), @types.RecordValue(children)) if children.length() ==
      fields.length() => {
      let out : Array[@model.SchemaValue] = []
      for i in 0..<fields.length() {
        out.push(read_shape_value(reader, children[i], fields[i].body))
      }
      @model.SchemaValue::Record(out)
    }
    (Variant(cases), @types.VariantValue({ case, payload, })) if case.reinterpret_as_int() <
      cases.length() =>
      match (cases[case.reinterpret_as_int()].payload, payload) {
        (Some(payload_type), Some(child)) =>
          @model.SchemaValue::Variant(
            case,
            Some(read_shape_value(reader, child, payload_type)),
          )
        (None, None) => @model.SchemaValue::Variant(case, None)
        _ => raise mismatch
      }
    (List(element), @types.ListValue(children)) => {
      let out : Array[@model.SchemaValue] = []
      for child in children {
        out.push(read_shape_value(reader, child, element))
      }
      @model.SchemaValue::List(out)
    }
    (Option(element), @types.OptionValue(child)) =>
      @model.SchemaValue::Option(
        match child {
          Some(child) => Some(read_shape_value(reader, child, element))
          None => None
        },
      )
    (Map(key_type, value_type), @types.MapValue(entries)) => {
      let out : Array[@model.SchemaMapEntry] = []
      for entry in entries {
        let key = read_shape_value(reader, entry.key, key_type)
        let value = read_shape_value(reader, entry.value, value_type)
        out.push({ key, value, })
      }
      @model.SchemaValue::Map(out)
    }
    (String, @types.StringValue(text)) => @model.SchemaValue::String(text)
    (Json, @types.JsonValue(text)) => @model.SchemaValue::Json(text)
    (Bool, @types.BoolValue(flag)) => @model.SchemaValue::Bool(flag)
    (Url(_), @types.UrlValue(url)) => @model.SchemaValue::Url(url)
    (Binary(_), @types.BinaryValue({ bytes, mime_type, })) =>
      @model.SchemaValue::Binary(bytes, mime_type)
    _ => raise mismatch
  }
}

///|
fn[T] decode_shape(
  reader : @schema.WireReader,
  index : Int32,
  ty : @model.SchemaType,
  decode : (@model.SchemaValue) -> T raise @schema.FromSchemaError,
) -> T raise @schema.WireError {
  let value = read_shape_value(reader, index, ty)
  decode(value) catch {
    error => raise @schema.WireError::Invalid(repr(error))
  }
}

// ============================================================
// Trait implementations
// ============================================================

///|
pub impl @schema.IntoSchema for Standard with fn type_id() {
  "golem.multimodal.Standard"
}

///|
pub impl @schema.IntoSchema for Standard with fn register_in(_builder) {
  @model.standard_multimodal_type()
}

///|
pub impl @schema.IntoSchema for Standard with fn to_value(self) {
  standard_to_value(self)
}

///|
pub impl @schema.FromSchema for Standard with fn from_value(value) {
  standard_from_value(value)
}

///|
pub impl @schema.WireSchema for Standard with fn append_wire_type(encoder) {
  append_shape_type(encoder, @model.standard_multimodal_type())
}

///|
pub impl @schema.IntoWire for Standard with fn append_wire(self, encoder) {
  append_shape_value(encoder, standard_to_value(self))
}

///|
pub impl @schema.FromWire for Standard with fn read_wire(reader, index) {
  decode_shape(
    reader,
    index,
    @model.standard_multimodal_type(),
    standard_from_value,
  )
}

///|
pub impl @schema.IntoSchema for TaskUpdate with fn type_id() {
  "golem.multimodal.TaskUpdate"
}

///|
pub impl @schema.IntoSchema for TaskUpdate with fn register_in(_builder) {
  @model.task_update_type()
}

///|
pub impl @schema.IntoSchema for TaskUpdate with fn to_value(self) {
  task_update_to_value(self)
}

///|
pub impl @schema.FromSchema for TaskUpdate with fn from_value(value) {
  task_update_from_value(value)
}

///|
pub impl @schema.WireSchema for TaskUpdate with fn append_wire_type(encoder) {
  append_shape_type(encoder, @model.task_update_type())
}

///|
pub impl @schema.IntoWire for TaskUpdate with fn append_wire(self, encoder) {
  append_shape_value(encoder, task_update_to_value(self))
}

///|
pub impl @schema.FromWire for TaskUpdate with fn read_wire(reader, index) {
  decode_shape(reader, index, @model.task_update_type(), task_update_from_value)
}

///|
/// The annotations of a part.
pub fn Part::annotations(self : Part) -> PartAnnotations {
  match self {
    Text(annotations~, ..)
    | Binary(annotations~, ..)
    | Data(annotations~, ..) => annotations
  }
}

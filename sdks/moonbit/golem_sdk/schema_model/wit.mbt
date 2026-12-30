// Codecs between the recursive in-memory schema model (model.mbt) and the flat
// `golem:core/types@2.0.0` WIT carriers (`schema-graph`, `schema-value-tree`,
// `typed-schema-value`).
//
// Flattening assigns a `type-node` / `value-node` index to every node and
// records definitions in their given first-seen / commit order (the same order
// `SchemaBuilder` and `merge_agent_graphs` produce — never re-sorted, matching
// the Rust `golem-schema` encoder). `Ref` bodies flatten to
// `ref-type(def-index)`, where the def index is the definition's position in
// that order. Unflattening walks indices back into the recursive form, guarding
// against out-of-range and cyclic indices.
//
// This file is the ONLY place in the SDK that touches the generated flat WIT
// value/type carriers (`@types.Schema*`).

// ============================================================
// Value invariants (shared by encode + decode boundaries)
// ============================================================
//
// The recursive model is `pub(all)`, so out-of-range narrow integers and
// invalid datetimes are constructible in memory. These checks enforce the WIT
// contract at the encode boundary (raising `EncodeError`) and reject malformed
// inbound carriers at the decode boundary (raising `DecodeError`), mirroring the
// Rust `golem-schema` typed model (`i8`/`i16`/`u16` + validated datetimes).

///|
fn datetime_valid(dt : @types.Datetime) -> Bool {
  dt.nanoseconds < 1_000_000_000U
}

///|
/// Reports whether every surrogate code unit in `s` is part of a pair, so the
/// UTF-16 string is valid Unicode text.
pub fn is_unicode_text(s : String) -> Bool {
  let len = s.length()
  let mut i = 0
  while i < len {
    let unit = s[i]
    if unit.is_leading_surrogate() {
      guard i + 1 < len && s[i + 1].is_trailing_surrogate() else {
        return false
      }
      i += 2
    } else if unit.is_trailing_surrogate() {
      return false
    } else {
      i += 1
    }
  }
  true
}

///|
/// Reports whether `c` is a Unicode scalar value.
pub fn is_unicode_scalar(c : Char) -> Bool {
  c.to_int() is (0..<=0xD7FF) || c.to_int() is (0xE000..<=0x10FFFF)
}

///|
fn check_unicode_text(s : String, what : String) -> Unit raise SchemaModelError {
  guard is_unicode_text(s) else {
    raise EncodeError("\{what} contains an unpaired surrogate")
  }
}

///|
fn check_unicode_leaf(value : SchemaValue) -> Unit raise SchemaModelError {
  match value {
    Char(c) =>
      if !is_unicode_scalar(c) {
        raise EncodeError(
          "char value is not a Unicode scalar value: \{c.to_int()}",
        )
      }
    String(s) => check_unicode_text(s, "string value")
    Text(text, language) => {
      check_unicode_text(text, "text value")
      if language is Some(language) {
        check_unicode_text(language, "text language")
      }
    }
    Binary(_, Some(mime_type)) => check_unicode_text(mime_type, "mime type")
    Path(s) => check_unicode_text(s, "path value")
    Url(s) => check_unicode_text(s, "url value")
    Quantity(q) => check_unicode_text(q.unit, "quantity unit")
    Union(tag, _) => check_unicode_text(tag, "union tag")
    _ => ()
  }
}

///|
fn s8_in_range(i : Int32) -> Bool {
  i >= -128 && i <= 127
}

///|
fn s16_in_range(i : Int32) -> Bool {
  i >= -32768 && i <= 32767
}

///|
fn u16_in_range(u : UInt32) -> Bool {
  u <= 65535
}

///|
fn canonicalize_numeric_bound(
  bound : @types.NumericBound,
) -> @types.NumericBound {
  match bound {
    @types.FloatBits(bits) =>
      // IEEE-754 f64 has exactly two zero bit patterns; canonicalize -0.0 to +0.0.
      if bits == 0UL || bits == 9_223_372_036_854_775_808UL {
        @types.FloatBits(0UL)
      } else {
        bound
      }
    _ => bound
  }
}

///|
fn normalize_numeric_restrictions(
  restrictions : @types.NumericRestrictions?,
) -> @types.NumericRestrictions? {
  match restrictions {
    None => None
    Some(r) => {
      let unit = match r.unit {
        Some("") => None
        other => other
      }
      let normalized : @types.NumericRestrictions = {
        min: r.min.map(canonicalize_numeric_bound),
        max: r.max.map(canonicalize_numeric_bound),
        unit,
      }
      if normalized.min is None &&
        normalized.max is None &&
        normalized.unit is None {
        None
      } else {
        Some(normalized)
      }
    }
  }
}

// ============================================================
// Schema type / graph — encode (recursive -> flat)
// ============================================================

///|
/// Incremental encoder for a single flat `@types.SchemaGraph` that holds
/// several independent root types in one shared `type_nodes` pool. Mirrors the
/// Rust `golem-schema` `GraphEncoder`.
///
/// Seed the encoder with the agent's merged named definitions, then call
/// `encode_type` once per inline root (constructor / method / config),
/// collecting the returned `type-node-index` values, and finally `finish` to
/// obtain the graph with a placeholder root. The graph's own `root` is a
/// structurally-required placeholder (an empty record); agent-layer carriers
/// never consult it — the real roots are the returned indices.
///
/// Do NOT encode each agent root via `schema_graph_to_wit` and reuse those
/// indices: per-graph node indices are only valid within a single encoding.
pub struct GraphEncoder {
  type_nodes : Array[@types.SchemaTypeNode]
  def_index_by_id : Map[String, Int32]
  wit_defs : Array[@types.SchemaTypeDef]
}

///|
/// Create an encoder seeded with `defs`. Definitions keep their given order
/// (first-seen / commit order — never sorted): `def-index` values follow that
/// order and are reserved up front so `ref-type` resolves both forward and
/// backward references, and then each body is encoded into the shared pool.
pub fn GraphEncoder::new(
  defs : Array[SchemaTypeDef],
) -> GraphEncoder raise SchemaModelError {
  let def_index_by_id : Map[String, Int32] = Map([])
  for i, def in defs {
    if def_index_by_id.contains(def.id) {
      raise EncodeError("duplicate def id '\{def.id}' in schema graph")
    }
    def_index_by_id[def.id] = i
  }
  let enc : GraphEncoder = { type_nodes: [], def_index_by_id, wit_defs: [], }
  // Encode each def body into the shared pool. All def indices are already
  // registered, so a `Ref` to any def (forward or back) resolves correctly.
  let bodies : Array[Int32] = []
  for def in defs {
    bodies.push(enc.encode_type(def.body))
  }
  for i, def in defs {
    enc.wit_defs.push({ id: def.id, name: def.name, body: bodies[i], })
  }
  enc
}

///|
/// Flatten one (possibly recursive) schema type into the shared pool and return
/// its `type-node-index`.
pub fn GraphEncoder::encode_type(
  self : GraphEncoder,
  st : SchemaType,
) -> Int32 raise SchemaModelError {
  let body = self.encode_body(st.body)
  self.type_nodes.push({ body, metadata: st.metadata, })
  self.type_nodes.length() - 1
}

///|
fn GraphEncoder::encode_opt(
  self : GraphEncoder,
  o : SchemaType?,
) -> Int32? raise SchemaModelError {
  match o {
    Some(t) => Some(self.encode_type(t))
    None => None
  }
}

///|
fn GraphEncoder::encode_body(
  self : GraphEncoder,
  body : SchemaTypeBody,
) -> @types.SchemaTypeBody raise SchemaModelError {
  match body {
    Ref(id) =>
      match self.def_index_by_id.get(id) {
        Some(di) => @types.RefType(di)
        None =>
          raise EncodeError("schema graph references unknown type id '\{id}'")
      }
    Bool => @types.BoolType
    S8(r) => @types.S8Type(normalize_numeric_restrictions(r))
    S16(r) => @types.S16Type(normalize_numeric_restrictions(r))
    S32(r) => @types.S32Type(normalize_numeric_restrictions(r))
    S64(r) => @types.S64Type(normalize_numeric_restrictions(r))
    U8(r) => @types.U8Type(normalize_numeric_restrictions(r))
    U16(r) => @types.U16Type(normalize_numeric_restrictions(r))
    U32(r) => @types.U32Type(normalize_numeric_restrictions(r))
    U64(r) => @types.U64Type(normalize_numeric_restrictions(r))
    F32(r) => @types.F32Type(normalize_numeric_restrictions(r))
    F64(r) => @types.F64Type(normalize_numeric_restrictions(r))
    Char => @types.CharType
    String => @types.StringType
    Record(fields) =>
      @types.RecordType(
        fields.map(f => {
          (
            {
              name: f.name,
              body: self.encode_type(f.body),
              metadata: f.metadata,
            } : @types.NamedFieldType)
        }),
      )
    Variant(cases) =>
      @types.VariantType(
        cases.map(c => {
          (
            {
              name: c.name,
              payload: self.encode_opt(c.payload),
              metadata: c.metadata,
            } : @types.VariantCaseType)
        }),
      )
    Enum(cases) => @types.EnumType(cases)
    Flags(names) => @types.FlagsType(names)
    Tuple(elements) => @types.TupleType(elements.map(e => self.encode_type(e)))
    List(element) => @types.ListType(self.encode_type(element))
    FixedList(element, length) =>
      @types.FixedListType({ element: self.encode_type(element), length, })
    Map(key, value) =>
      @types.MapType({
        key: self.encode_type(key),
        value: self.encode_type(value),
      })
    Option(element) => @types.OptionType(self.encode_type(element))
    Result(ok, err) =>
      @types.ResultType({ ok: self.encode_opt(ok), err: self.encode_opt(err), })
    Text(restrictions) => @types.TextType(restrictions)
    Binary(restrictions) => @types.BinaryType(restrictions)
    Path(spec) => @types.PathType(spec)
    Url(restrictions) => @types.UrlType(restrictions)
    Uuid => @types.UuidType
    Json => @types.JsonType
    Datetime => @types.DatetimeType
    Duration => @types.DurationType
    Quantity(spec) => @types.QuantityType(spec)
    Union(branches) =>
      @types.UnionType({
        branches: branches.map(br => {
          (
            {
              tag: br.tag,
              body: self.encode_type(br.body),
              discriminator: br.discriminator,
              metadata: br.metadata,
            } : @types.UnionBranch)
        }),
      })
    Secret(spec) =>
      @types.SecretType({
        inner: self.encode_type(spec.inner),
        category: spec.category,
      })
    QuotaToken(spec) => @types.QuotaTokenType(spec)
    PermissionCard(spec) => @types.PermissionCardType(spec)
    Future(element) => @types.FutureType(self.encode_opt(element))
    Stream(element) => @types.StreamType(self.encode_opt(element))
  }
}

///|
/// Encode `root` as the graph root and return the finished flat graph.
pub fn GraphEncoder::encode_graph_root(
  self : GraphEncoder,
  root : SchemaType,
) -> @types.SchemaGraph raise SchemaModelError {
  let root_idx = self.encode_type(root)
  { type_nodes: self.type_nodes, defs: self.wit_defs, root: root_idx, }
}

///|
/// Finish the graph with a placeholder empty-record root. Use after collecting
/// the real root indices via `encode_type`.
pub fn GraphEncoder::finish(
  self : GraphEncoder,
) -> @types.SchemaGraph raise SchemaModelError {
  let root = self.encode_type(schema_type(Record([])))
  { type_nodes: self.type_nodes, defs: self.wit_defs, root, }
}

///|
/// Encode a complete recursive `SchemaGraph` into its flat carrier.
pub fn schema_graph_to_wit(
  graph : SchemaGraph,
) -> @types.SchemaGraph raise SchemaModelError {
  GraphEncoder::new(graph.defs).encode_graph_root(graph.root)
}

///|
/// A flat agent-layer graph: one shared `@types.SchemaGraph` (with a sentinel
/// placeholder root) plus the `type-node-index` of every real root, in input
/// order. The agent layer installs these indices into `NamedField.schema`,
/// `OutputSchema::Single`, config decls, etc.
pub(all) struct EncodedAgentGraph {
  graph : @types.SchemaGraph
  root_indices : Array[Int32]
}

///|
/// Encode a `MergedAgentGraph` into one shared flat graph: all roots share the
/// same `type_nodes` / `defs` pool, so the returned indices are valid against
/// `graph`. (Encoding each root with `schema_graph_to_wit` separately would
/// produce indices that are only valid within their own graph — never do that
/// for agent-layer carriers.)
#alias(encode_merged_actor_graph)
pub fn encode_merged_agent_graph(
  merged : MergedAgentGraph,
) -> EncodedAgentGraph raise SchemaModelError {
  let enc = GraphEncoder::new(merged.defs)
  let root_indices = merged.roots.map(r => enc.encode_type(r))
  { graph: enc.finish(), root_indices, }
}

// ============================================================
// Schema type / graph — decode (flat -> recursive)
// ============================================================

///|
/// Incremental decoder for a flat `@types.SchemaGraph`. Use it directly for
/// multi-root agent-layer carriers: build it once, `decode_defs` once, then
/// `decode_type_at` for each stored root `type-node-index`. Mirrors the Rust
/// `golem-schema` `GraphDecoder`.
pub struct GraphDecoder {
  nodes : Array[@types.SchemaTypeNode]
  wit_defs : Array[@types.SchemaTypeDef]
  // Cycle guard: `true` = node currently on the DFS path. Legitimate recursion
  // travels through `ref-type` (resolved without recursing here), so only a
  // structural back-edge in raw type-node indices is reported as a cycle.
  on_path : Array[Bool]
  decoded : Array[SchemaType?]
}

///|
/// Create a decoder, rejecting duplicate def ids up front (before any body is
/// decoded), matching the Rust decoder's error precedence.
pub fn GraphDecoder::new(
  wit : @types.SchemaGraph,
) -> GraphDecoder raise SchemaModelError {
  let seen : Map[String, Unit] = Map([])
  for d in wit.defs {
    if seen.contains(d.id) {
      raise DecodeError("duplicate def id '\{d.id}' in schema graph")
    }
    seen[d.id] = ()
  }
  {
    nodes: wit.type_nodes,
    wit_defs: wit.defs,
    on_path: Array::make(wit.type_nodes.length(), false),
    decoded: Array::make(wit.type_nodes.length(), None),
  }
}

///|
/// Decode all named definitions, preserving their order.
pub fn GraphDecoder::decode_defs(
  self : GraphDecoder,
) -> Array[SchemaTypeDef] raise SchemaModelError {
  let defs : Array[SchemaTypeDef] = []
  for d in self.wit_defs {
    defs.push({ id: d.id, name: d.name, body: self.type_at(d.body), })
  }
  defs
}

///|
/// Decode a single root type by its `type-node-index`.
pub fn GraphDecoder::decode_type_at(
  self : GraphDecoder,
  idx : Int32,
) -> SchemaType raise SchemaModelError {
  self.type_at(idx)
}

///|
fn GraphDecoder::def_id(
  self : GraphDecoder,
  di : Int32,
) -> String raise SchemaModelError {
  if di < 0 || di >= self.wit_defs.length() {
    raise DecodeError(
      "def index out of range: \{di} (defs: \{self.wit_defs.length()})",
    )
  }
  self.wit_defs[di].id
}

///|
fn GraphDecoder::type_at(
  self : GraphDecoder,
  idx : Int32,
) -> SchemaType raise SchemaModelError {
  if idx < 0 || idx >= self.nodes.length() {
    raise DecodeError(
      "type node index out of range: \{idx} (nodes: \{self.nodes.length()})",
    )
  }
  if self.decoded[idx] is Some(value) {
    return value
  }
  if self.on_path[idx] {
    raise DecodeError("cyclic type node reference at index \{idx}")
  }
  self.on_path[idx] = true
  let node = self.nodes[idx]
  let result : SchemaType = {
    body: self.body_of(node.body),
    metadata: node.metadata,
  }
  self.on_path[idx] = false
  self.decoded[idx] = Some(result)
  result
}

///|
fn GraphDecoder::decode_opt(
  self : GraphDecoder,
  o : Int32?,
) -> SchemaType? raise SchemaModelError {
  match o {
    Some(i) => Some(self.type_at(i))
    None => None
  }
}

///|
fn GraphDecoder::body_of(
  self : GraphDecoder,
  body : @types.SchemaTypeBody,
) -> SchemaTypeBody raise SchemaModelError {
  match body {
    @types.RefType(di) => Ref(self.def_id(di))
    @types.BoolType => Bool
    @types.S8Type(r) => S8(normalize_numeric_restrictions(r))
    @types.S16Type(r) => S16(normalize_numeric_restrictions(r))
    @types.S32Type(r) => S32(normalize_numeric_restrictions(r))
    @types.S64Type(r) => S64(normalize_numeric_restrictions(r))
    @types.U8Type(r) => U8(normalize_numeric_restrictions(r))
    @types.U16Type(r) => U16(normalize_numeric_restrictions(r))
    @types.U32Type(r) => U32(normalize_numeric_restrictions(r))
    @types.U64Type(r) => U64(normalize_numeric_restrictions(r))
    @types.F32Type(r) => F32(normalize_numeric_restrictions(r))
    @types.F64Type(r) => F64(normalize_numeric_restrictions(r))
    @types.CharType => Char
    @types.StringType => String
    @types.RecordType(fields) =>
      Record(
        fields.map(f => {
          (
            { name: f.name, body: self.type_at(f.body), metadata: f.metadata, } :
            NamedFieldType)
        }),
      )
    @types.VariantType(cases) =>
      Variant(
        cases.map(c => {
          (
            {
              name: c.name,
              payload: self.decode_opt(c.payload),
              metadata: c.metadata,
            } : VariantCaseType)
        }),
      )
    @types.EnumType(cases) => Enum(cases)
    @types.FlagsType(names) => Flags(names)
    @types.TupleType(elements) => Tuple(elements.map(i => self.type_at(i)))
    @types.ListType(element) => List(self.type_at(element))
    @types.FixedListType(spec) =>
      FixedList(self.type_at(spec.element), spec.length)
    @types.MapType(spec) =>
      Map(self.type_at(spec.key), self.type_at(spec.value))
    @types.OptionType(element) => Option(self.type_at(element))
    @types.ResultType(spec) =>
      Result(self.decode_opt(spec.ok), self.decode_opt(spec.err))
    @types.TextType(restrictions) => Text(restrictions)
    @types.BinaryType(restrictions) => Binary(restrictions)
    @types.PathType(spec) => Path(spec)
    @types.UrlType(restrictions) => Url(restrictions)
    @types.UuidType => Uuid
    @types.JsonType => Json
    @types.DatetimeType => Datetime
    @types.DurationType => Duration
    @types.QuantityType(spec) => Quantity(spec)
    @types.UnionType(spec) =>
      Union(
        spec.branches.map(br => {
          (
            {
              tag: br.tag,
              body: self.type_at(br.body),
              discriminator: br.discriminator,
              metadata: br.metadata,
            } : UnionBranch)
        }),
      )
    @types.SecretType(spec) =>
      Secret({ inner: self.type_at(spec.inner), category: spec.category, })
    @types.QuotaTokenType(spec) => QuotaToken(spec)
    @types.PermissionCardType(spec) => PermissionCard(spec)
    @types.FutureType(element) => Future(self.decode_opt(element))
    @types.StreamType(element) => Stream(self.decode_opt(element))
  }
}

///|
/// Decode a flat `@types.SchemaGraph` into the recursive `SchemaGraph`,
/// preserving definition order.
pub fn schema_graph_from_wit(
  wit : @types.SchemaGraph,
) -> SchemaGraph raise SchemaModelError {
  let dec = GraphDecoder::new(wit)
  let defs = dec.decode_defs()
  let root = dec.decode_type_at(wit.root)
  { defs, root, }
}

///|
/// Decode a descriptor's definitions and type nodes once so every selected root
/// shares the same immutable schema snapshot.
#derive(Debug, Eq)
pub(all) struct DecodedSchemaGraph {
  graph : SchemaGraph
  roots : Array[SchemaType]
}

///|
pub extend DecodedSchemaGraph with Debug::{to_repr}

///|
pub extend DecodedSchemaGraph with Eq::{equal, not_equal}

///|
pub fn schema_graph_roots_from_wit(
  wit : @types.SchemaGraph,
) -> DecodedSchemaGraph raise SchemaModelError {
  let dec = GraphDecoder::new(wit)
  let defs = dec.decode_defs()
  let roots : Array[SchemaType] = []
  for index in 0..<wit.type_nodes.length() {
    roots.push(dec.decode_type_at(index))
  }
  guard roots.get(wit.root) is Some(root) else {
    raise DecodeError(
      "type node index out of range: \{wit.root} (nodes: \{roots.length()})",
    )
  }
  { graph: { defs, root, }, roots, }
}

// ============================================================
// Schema value — encode (recursive -> flat)
// ============================================================

///|
priv struct ValueEncoder {
  value_nodes : Array[@types.SchemaValueNode]
}

///|
fn ValueEncoder::new() -> ValueEncoder {
  { value_nodes: [], }
}

///|
fn ValueEncoder::emit(
  self : ValueEncoder,
  v : SchemaValue,
) -> Int32 raise SchemaModelError {
  self.value_nodes.push(self.emit_node(v))
  self.value_nodes.length() - 1
}

///|
fn ValueEncoder::emit_opt(
  self : ValueEncoder,
  o : SchemaValue?,
) -> Int32? raise SchemaModelError {
  match o {
    Some(v) => Some(self.emit(v))
    None => None
  }
}

///|
fn ValueEncoder::emit_node(
  self : ValueEncoder,
  v : SchemaValue,
) -> @types.SchemaValueNode raise SchemaModelError {
  match v {
    Bool(b) => @types.BoolValue(b)
    S8(i) => {
      guard s8_in_range(i) else {
        raise EncodeError("s8 value out of range: \{i}")
      }
      @types.S8Value(i)
    }
    S16(i) => {
      guard s16_in_range(i) else {
        raise EncodeError("s16 value out of range: \{i}")
      }
      @types.S16Value(i)
    }
    S32(i) => @types.S32Value(i)
    S64(i) => @types.S64Value(i)
    U8(b) => @types.U8Value(b)
    U16(u) => {
      guard u16_in_range(u) else {
        raise EncodeError("u16 value out of range: \{u}")
      }
      @types.U16Value(u)
    }
    U32(u) => @types.U32Value(u)
    U64(u) => @types.U64Value(u)
    F32(f) => @types.F32Value(f)
    F64(d) => @types.F64Value(d)
    Char(c) => @types.CharValue(c)
    String(s) => @types.StringValue(s)
    Record(fields) => @types.RecordValue(fields.map(f => self.emit(f)))
    Variant(case_, payload) =>
      @types.VariantValue({ case: case_, payload: self.emit_opt(payload), })
    Enum(case_) => @types.EnumValue(case_)
    Flags(flags) => @types.FlagsValue(flags)
    Tuple(elements) => @types.TupleValue(elements.map(e => self.emit(e)))
    List(elements) => @types.ListValue(elements.map(e => self.emit(e)))
    FixedList(elements) =>
      @types.FixedListValue(elements.map(e => self.emit(e)))
    Map(entries) =>
      @types.MapValue(
        entries.map(e => {
          (
            { key: self.emit(e.key), value: self.emit(e.value), } :
            @types.MapEntry)
        }),
      )
    Option(o) => @types.OptionValue(self.emit_opt(o))
    ResultOk(o) => @types.ResultValue(@types.OkValue(self.emit_opt(o)))
    ResultErr(o) => @types.ResultValue(@types.ErrValue(self.emit_opt(o)))
    Text(text, language) => @types.TextValue({ text, language, })
    Binary(bytes, mime_type) => @types.BinaryValue({ bytes, mime_type, })
    Path(s) => @types.PathValue(s)
    Url(s) => @types.UrlValue(s)
    Uuid(uuid) => @types.UuidValue(uuid)
    Json(text) => @types.JsonValue(text)
    Datetime(dt) => {
      guard datetime_valid(dt) else {
        raise EncodeError(
          "invalid datetime value: nanoseconds must be < 1_000_000_000, got \{dt.nanoseconds}",
        )
      }
      @types.DatetimeValue(dt)
    }
    Duration(ns) => @types.DurationValue({ nanoseconds: ns, })
    Quantity(q) => @types.QuantityValueNode(q)
    Union(tag, body) => @types.UnionValue({ tag, body: self.emit(body), })
    Secret(handle) =>
      // Move the owned `secret` resource out of the opaque handle exactly once.
      match handle.take() {
        Some(raw) => @types.SecretValue(raw)
        None =>
          raise EncodeError(
            "secret handle was already transferred; an owned secret can only be sent once",
          )
      }
    QuotaToken(handle) =>
      // Move the owned `quota-token` resource out of the opaque handle exactly
      // once. `schema_value_to_wit` preflights that every handle is present and
      // unique, so this take always succeeds for a well-formed value tree.
      match handle.take() {
        Some(raw) => @types.QuotaTokenHandle(raw)
        None =>
          raise EncodeError(
            "quota-token handle was already transferred; an owned quota-token can only be sent once",
          )
      }
    Stream(handle) =>
      match handle.take() {
        Some(Wrapped(raw)) => @types.StreamValue(raw)
        Some(Native(reader, outcome)) => {
          handle.cell = Some(Native(reader, outcome))
          raise EncodeError(
            "native schema value stream was not prepared for transfer",
          )
        }
        None =>
          raise EncodeError(
            "schema-value-stream handle was already transferred; an owned stream can only be sent once",
          )
      }
    PermissionCard(handle) =>
      // Move the owned `permission-card` resource out exactly once after the
      // full value tree has passed the affine-handle preflight.
      match @card.take(handle) {
        Some(raw) => @types.PermissionCardHandle(raw)
        None =>
          raise EncodeError(
            "permission-card handle was already transferred; an owned permission-card can only be sent once",
          )
      }
  }
}

///|
/// Encode a recursive `SchemaValue` into its flat `@types.SchemaValueTree`.
///
/// Any owned capability handle in `value` is moved into the wire tree as an
/// opaque handle node (first encode wins); after this the originating handle is
/// empty. A full validation preflight runs first so that *every* encode-time
/// error — an aliased or already-transferred capability, or an out-of-range
/// narrow integer / invalid datetime elsewhere in the tree — is raised *before*
/// any handle is moved, keeping a failed encode from destroying a still-valid
/// capability.
pub fn schema_value_to_wit(
  value : SchemaValue,
) -> @types.SchemaValueTree raise SchemaModelError {
  preflight_value(value)
  // Only the asynchronous encode can wrap a native stream. Reject one before
  // the encode moves any capability out of the value.
  reject_native_streams(value)
  let enc = ValueEncoder::new()
  let root = enc.emit(value)
  { value_nodes: enc.value_nodes, root, }
}

///|
fn reject_native_streams(value : SchemaValue) -> Unit raise SchemaModelError {
  match value {
    Stream(handle) =>
      if handle.cell is Some(Native(_, _)) {
        raise EncodeError(
          "native schema value stream was not prepared for transfer",
        )
      }
    Record(xs) | Tuple(xs) | List(xs) | FixedList(xs) =>
      for x in xs {
        reject_native_streams(x)
      }
    Variant(_, x) | Option(x) | ResultOk(x) | ResultErr(x) =>
      match x {
        Some(x) => reject_native_streams(x)
        None => ()
      }
    Map(xs) =>
      for x in xs {
        reject_native_streams(x.key)
        reject_native_streams(x.value)
      }
    Union(_, x) => reject_native_streams(x)
    _ => ()
  }
}

///|
/// Validate every encode-time invariant of `value` before `schema_value_to_wit`
/// moves any owned capability handle, so a rejected value tree never destroys a
/// still-valid handle. This enforces the same narrow-integer and datetime ranges
/// `emit_node` does, plus that every capability is still present and that no
/// owned handle — compared by its underlying resource identity, not just holder
/// identity — appears more than once in the tree.
fn preflight_value(value : SchemaValue) -> Unit raise SchemaModelError {
  let seen_secrets : Map[Int32, Bool] = Map([])
  let seen_quota_tokens : Map[Int32, Bool] = Map([])
  let seen_permission_cards : Map[Int32, Bool] = Map([])
  preflight_streams(value, [], Map([]))
  preflight_walk(value, seen_secrets, seen_quota_tokens, seen_permission_cards)
}

///|
fn preflight_streams(
  value : SchemaValue,
  seen : Array[GuestSchemaValueStreamHandle],
  wrapped : Map[Int32, Bool],
) -> Unit raise SchemaModelError {
  match value {
    Stream(handle) => {
      guard handle.is_present() else {
        raise EncodeError(
          "schema-value-stream handle was already transferred; an owned stream can only be sent once",
        )
      }
      let duplicate = match handle.wrapped() {
        Some(@types.SchemaValueStream::SchemaValueStream(raw)) => {
          let duplicate = wrapped.contains(raw)
          wrapped[raw] = true
          duplicate
        }
        None => {
          let duplicate = seen.any(previous => previous.same_endpoint(handle))
          seen.push(handle)
          duplicate
        }
      }
      if duplicate {
        raise EncodeError(
          "the same schema-value-stream endpoint appeared more than once in one value tree",
        )
      }
    }
    Record(xs) | Tuple(xs) | List(xs) | FixedList(xs) =>
      for x in xs {
        preflight_streams(x, seen, wrapped)
      }
    Variant(_, x) | Option(x) | ResultOk(x) | ResultErr(x) =>
      match x {
        Some(x) => preflight_streams(x, seen, wrapped)
        None => ()
      }
    Map(xs) =>
      for x in xs {
        preflight_streams(x.key, seen, wrapped)
        preflight_streams(x.value, seen, wrapped)
      }
    Union(_, x) => preflight_streams(x, seen, wrapped)
    _ => ()
  }
}

///|
pub async fn schema_value_to_wit_async(
  value : SchemaValue,
) -> @types.SchemaValueTree {
  preflight_value(value)
  prepare_outgoing_streams(value)
  schema_value_to_wit(value)
}

///|
async fn prepare_outgoing_streams(value : SchemaValue) -> Unit {
  match value {
    Stream(handle) => handle.prepare_outgoing()
    Record(xs) | Tuple(xs) | List(xs) | FixedList(xs) =>
      for x in xs {
        prepare_outgoing_streams(x)
      }
    Variant(_, x) | Option(x) | ResultOk(x) | ResultErr(x) =>
      match x {
        Some(x) => prepare_outgoing_streams(x)
        None => ()
      }
    Map(xs) =>
      for x in xs {
        prepare_outgoing_streams(x.key)
        prepare_outgoing_streams(x.value)
      }
    Union(_, x) => prepare_outgoing_streams(x)
    _ => ()
  }
}

///|
fn preflight_walk(
  value : SchemaValue,
  seen_secrets : Map[Int32, Bool],
  seen_quota_tokens : Map[Int32, Bool],
  seen_permission_cards : Map[Int32, Bool],
) -> Unit raise SchemaModelError {
  check_unicode_leaf(value)
  match value {
    S8(i) =>
      if !s8_in_range(i) {
        raise EncodeError("s8 value out of range: \{i}")
      }
    S16(i) =>
      if !s16_in_range(i) {
        raise EncodeError("s16 value out of range: \{i}")
      }
    U16(u) =>
      if !u16_in_range(u) {
        raise EncodeError("u16 value out of range: \{u}")
      }
    Datetime(dt) =>
      if !datetime_valid(dt) {
        raise EncodeError(
          "invalid datetime value: nanoseconds must be < 1_000_000_000, got \{dt.nanoseconds}",
        )
      }
    Secret(handle) => {
      let raw = match handle.with_handle(r => r) {
        Some(raw) => raw
        None =>
          raise EncodeError(
            "secret handle was already transferred; an owned secret can only be sent once",
          )
      }
      let @types.Secret::Secret(identity) = raw
      if seen_secrets.contains(identity) {
        raise EncodeError(
          "the same secret handle appeared more than once in one value tree",
        )
      }
      seen_secrets[identity] = true
    }
    QuotaToken(handle) => {
      // Peek (without consuming) the underlying owned resource so two distinct
      // holders wrapping the same raw `quota-token` are also rejected, not only
      // the same holder used twice.
      guard handle.can_transfer() else {
        raise EncodeError(
          "quota-token handle is borrowed or already transferred",
        )
      }
      let raw = match handle.with_handle(r => r) {
        Some(raw) => raw
        None =>
          raise EncodeError(
            "quota-token handle was already transferred; an owned quota-token can only be sent once",
          )
      }
      let @types.QuotaToken::QuotaToken(identity) = raw
      if seen_quota_tokens.contains(identity) {
        raise EncodeError(
          "the same quota-token handle appeared more than once in one value tree",
        )
      }
      seen_quota_tokens[identity] = true
    }
    Stream(handle) =>
      if !handle.is_present() {
        raise EncodeError(
          "schema-value-stream handle was already transferred; an owned stream can only be sent once",
        )
      }
    PermissionCard(handle) => {
      let raw = match @card.borrow(handle) {
        Some(raw) => raw
        None =>
          raise EncodeError(
            "permission-card handle was already transferred; an owned permission-card can only be sent once",
          )
      }
      let @types.PermissionCard::PermissionCard(identity) = raw
      if seen_permission_cards.contains(identity) {
        raise EncodeError(
          "the same permission-card handle appeared more than once in one value tree",
        )
      }
      seen_permission_cards[identity] = true
    }
    Record(fields) =>
      for f in fields {
        preflight_walk(
          f, seen_secrets, seen_quota_tokens, seen_permission_cards,
        )
      }
    Variant(_, payload) =>
      match payload {
        Some(p) =>
          preflight_walk(
            p, seen_secrets, seen_quota_tokens, seen_permission_cards,
          )
        None => ()
      }
    Tuple(elements) =>
      for e in elements {
        preflight_walk(
          e, seen_secrets, seen_quota_tokens, seen_permission_cards,
        )
      }
    List(elements) =>
      for e in elements {
        preflight_walk(
          e, seen_secrets, seen_quota_tokens, seen_permission_cards,
        )
      }
    FixedList(elements) =>
      for e in elements {
        preflight_walk(
          e, seen_secrets, seen_quota_tokens, seen_permission_cards,
        )
      }
    Map(entries) =>
      for e in entries {
        preflight_walk(
          e.key,
          seen_secrets,
          seen_quota_tokens,
          seen_permission_cards,
        )
        preflight_walk(
          e.value,
          seen_secrets,
          seen_quota_tokens,
          seen_permission_cards,
        )
      }
    Option(o) =>
      match o {
        Some(x) =>
          preflight_walk(
            x, seen_secrets, seen_quota_tokens, seen_permission_cards,
          )
        None => ()
      }
    ResultOk(o) =>
      match o {
        Some(x) =>
          preflight_walk(
            x, seen_secrets, seen_quota_tokens, seen_permission_cards,
          )
        None => ()
      }
    ResultErr(o) =>
      match o {
        Some(x) =>
          preflight_walk(
            x, seen_secrets, seen_quota_tokens, seen_permission_cards,
          )
        None => ()
      }
    Union(_, body) =>
      preflight_walk(
        body, seen_secrets, seen_quota_tokens, seen_permission_cards,
      )
    _ => ()
  }
}

// ============================================================
// Schema value — decode (flat -> recursive)
// ============================================================

///|
priv struct ValuePreflight {
  nodes : Array[@types.SchemaValueNode]
  on_path : Array[Bool]
  referenced_handles : Array[Bool]
  seen_secrets : Array[@types.Secret]
  seen_quota_tokens : Array[@types.QuotaToken]
  seen_streams : Array[@types.SchemaValueStream]
  seen_permission_cards : Array[@types.PermissionCard]
}

///|
fn ValuePreflight::new(nodes : Array[@types.SchemaValueNode]) -> ValuePreflight {
  {
    nodes,
    on_path: Array::make(nodes.length(), false),
    referenced_handles: Array::make(nodes.length(), false),
    seen_secrets: [],
    seen_quota_tokens: [],
    seen_streams: [],
    seen_permission_cards: [],
  }
}

///|
fn ValuePreflight::visit_idx(
  self : ValuePreflight,
  idx : Int32,
) -> Unit raise SchemaModelError {
  if idx < 0 || idx >= self.nodes.length() {
    raise DecodeError(
      "value node index out of range: \{idx} (nodes: \{self.nodes.length()})",
    )
  }
  if self.on_path[idx] {
    raise DecodeError("cyclic value node reference at index \{idx}")
  }
  self.on_path[idx] = true
  self.visit_node(idx, self.nodes[idx])
  self.on_path[idx] = false
}

///|
fn[R : Eq] ValuePreflight::claim_handle(
  self : ValuePreflight,
  idx : Int32,
  raw : R,
  seen : Array[R],
  name : String,
) -> Unit raise SchemaModelError {
  if self.referenced_handles[idx] {
    raise DecodeError(
      "\{name} handle node referenced more than once at index \{idx}",
    )
  }
  if seen.contains(raw) {
    raise DecodeError(
      "the same owned \{name} resource appeared in more than one handle node",
    )
  }
  self.referenced_handles[idx] = true
  seen.push(raw)
}

///|
fn ValuePreflight::visit_opt(
  self : ValuePreflight,
  idx : Int32?,
) -> Unit raise SchemaModelError {
  match idx {
    Some(idx) => self.visit_idx(idx)
    None => ()
  }
}

///|
fn ValuePreflight::visit_node(
  self : ValuePreflight,
  idx : Int32,
  node : @types.SchemaValueNode,
) -> Unit raise SchemaModelError {
  match node {
    @types.S8Value(value) =>
      if !s8_in_range(value) {
        raise DecodeError("s8 value out of range: \{value}")
      }
    @types.S16Value(value) =>
      if !s16_in_range(value) {
        raise DecodeError("s16 value out of range: \{value}")
      }
    @types.U16Value(value) =>
      if !u16_in_range(value) {
        raise DecodeError("u16 value out of range: \{value}")
      }
    @types.DatetimeValue(value) =>
      if !datetime_valid(value) {
        raise DecodeError(
          "invalid datetime value: nanoseconds must be < 1_000_000_000, got \{value.nanoseconds}",
        )
      }
    @types.RecordValue(indices)
    | @types.TupleValue(indices)
    | @types.ListValue(indices)
    | @types.FixedListValue(indices) =>
      for idx in indices {
        self.visit_idx(idx)
      }
    @types.VariantValue(value) => self.visit_opt(value.payload)
    @types.MapValue(entries) =>
      for entry in entries {
        self.visit_idx(entry.key)
        self.visit_idx(entry.value)
      }
    @types.OptionValue(value) => self.visit_opt(value)
    @types.ResultValue(value) =>
      match value {
        @types.OkValue(value) | @types.ErrValue(value) => self.visit_opt(value)
      }
    @types.UnionValue(value) => self.visit_idx(value.body)
    @types.SecretValue(raw) =>
      self.claim_handle(idx, raw, self.seen_secrets, "secret")
    @types.QuotaTokenHandle(raw) =>
      self.claim_handle(idx, raw, self.seen_quota_tokens, "quota-token")
    @types.StreamValue(raw) =>
      self.claim_handle(idx, raw, self.seen_streams, "schema-value-stream")
    @types.PermissionCardHandle(raw) => {
      // Lift only a handle that no card holds, so that a tree built by user
      // code cannot alias a card.
      if @card.is_held(raw) {
        raise DecodeError(
          "permission-card handle at index \{idx} is already held by another card",
        )
      }
      self.claim_handle(idx, raw, self.seen_permission_cards, "permission-card")
    }
    _ => ()
  }
}

///|
fn ValuePreflight::first_unreferenced_handle(self : ValuePreflight) -> Int32? {
  for i in 0..<self.nodes.length() {
    match self.nodes[i] {
      @types.SecretValue(_)
      | @types.QuotaTokenHandle(_)
      | @types.StreamValue(_)
      | @types.PermissionCardHandle(_) =>
        if !self.referenced_handles[i] {
          return Some(i)
        }
      _ => ()
    }
  }
  None
}

///|
priv struct ValueDecoder {
  nodes : Array[@types.SchemaValueNode]
  on_path : Array[Bool]
  // An owned capability handle node may be lifted into the value tree at most
  // once; track which handle nodes have already been claimed so a malformed
  // tree that references the same handle node twice cannot wrap one owned
  // resource in two handles.
  lifted_secrets : Array[Bool]
  lifted_quota_tokens : Array[Bool]
  lifted_streams : Array[Bool]
  lifted_permission_cards : Array[Bool]
  // Underlying owned resources already lifted, so a malformed tree that carries
  // the same raw resource in two *different* handle nodes is also rejected.
  lifted_secret_raws : Array[@types.Secret]
  lifted_quota_token_raws : Array[@types.QuotaToken]
  lifted_stream_raws : Array[@types.SchemaValueStream]
  lifted_permission_card_raws : Array[@types.PermissionCard]
}

///|
fn ValueDecoder::new(nodes : Array[@types.SchemaValueNode]) -> ValueDecoder {
  {
    nodes,
    on_path: Array::make(nodes.length(), false),
    lifted_secrets: Array::make(nodes.length(), false),
    lifted_quota_tokens: Array::make(nodes.length(), false),
    lifted_streams: Array::make(nodes.length(), false),
    lifted_permission_cards: Array::make(nodes.length(), false),
    lifted_secret_raws: [],
    lifted_quota_token_raws: [],
    lifted_stream_raws: [],
    lifted_permission_card_raws: [],
  }
}

///|
fn drop_unique_resources(
  nodes : Array[@types.SchemaValueNode],
  drops : SchemaValueResourceDrops,
) -> Unit {
  let dropped_secrets : Array[@types.Secret] = []
  let dropped_quota_tokens : Array[@types.QuotaToken] = []
  let dropped_streams : Array[@types.SchemaValueStream] = []
  let dropped_permission_cards : Array[@types.PermissionCard] = []
  for node in nodes {
    match node {
      @types.SecretValue(raw) =>
        if !dropped_secrets.contains(raw) {
          dropped_secrets.push(raw)
          (drops.drop_secret)(raw)
        }
      @types.QuotaTokenHandle(raw) =>
        if !dropped_quota_tokens.contains(raw) {
          dropped_quota_tokens.push(raw)
          (drops.drop_quota_token)(raw)
        }
      @types.StreamValue(raw) =>
        if !dropped_streams.contains(raw) {
          dropped_streams.push(raw)
          (drops.drop_stream)(raw)
        }
      @types.PermissionCardHandle(raw) =>
        if !dropped_permission_cards.contains(raw) {
          dropped_permission_cards.push(raw)
          @card.drop_unless_held(raw)
        }
      _ => ()
    }
  }
}

///|
fn ValueDecoder::decode_opt(
  self : ValueDecoder,
  o : Int32?,
) -> SchemaValue? raise SchemaModelError {
  match o {
    Some(i) => Some(self.from_idx(i))
    None => None
  }
}

///|
fn ValueDecoder::from_idx(
  self : ValueDecoder,
  idx : Int32,
) -> SchemaValue raise SchemaModelError {
  if idx < 0 || idx >= self.nodes.length() {
    raise DecodeError(
      "value node index out of range: \{idx} (nodes: \{self.nodes.length()})",
    )
  }
  if self.on_path[idx] {
    raise DecodeError("cyclic value node reference at index \{idx}")
  }
  self.on_path[idx] = true
  let result = self.from_node(idx, self.nodes[idx])
  self.on_path[idx] = false
  result
}

///|
fn ValueDecoder::from_node(
  self : ValueDecoder,
  idx : Int32,
  n : @types.SchemaValueNode,
) -> SchemaValue raise SchemaModelError {
  match n {
    @types.BoolValue(b) => Bool(b)
    @types.S8Value(i) => {
      guard s8_in_range(i) else {
        raise DecodeError("s8 value out of range: \{i}")
      }
      S8(i)
    }
    @types.S16Value(i) => {
      guard s16_in_range(i) else {
        raise DecodeError("s16 value out of range: \{i}")
      }
      S16(i)
    }
    @types.S32Value(i) => S32(i)
    @types.S64Value(i) => S64(i)
    @types.U8Value(b) => U8(b)
    @types.U16Value(u) => {
      guard u16_in_range(u) else {
        raise DecodeError("u16 value out of range: \{u}")
      }
      U16(u)
    }
    @types.U32Value(u) => U32(u)
    @types.U64Value(u) => U64(u)
    @types.F32Value(f) => F32(f)
    @types.F64Value(d) => F64(d)
    @types.CharValue(c) => Char(c)
    @types.StringValue(s) => String(s)
    @types.RecordValue(fields) => Record(fields.map(i => self.from_idx(i)))
    @types.VariantValue(vp) => Variant(vp.case, self.decode_opt(vp.payload))
    @types.EnumValue(case_) => Enum(case_)
    @types.FlagsValue(flags) => Flags(flags)
    @types.TupleValue(elements) => Tuple(elements.map(i => self.from_idx(i)))
    @types.ListValue(elements) => List(elements.map(i => self.from_idx(i)))
    @types.FixedListValue(elements) =>
      FixedList(elements.map(i => self.from_idx(i)))
    @types.MapValue(entries) =>
      Map(
        entries.map(e => {
          (
            { key: self.from_idx(e.key), value: self.from_idx(e.value), } :
            SchemaMapEntry)
        }),
      )
    @types.OptionValue(o) => Option(self.decode_opt(o))
    @types.ResultValue(rp) =>
      match rp {
        @types.OkValue(o) => ResultOk(self.decode_opt(o))
        @types.ErrValue(o) => ResultErr(self.decode_opt(o))
      }
    @types.TextValue(tp) => Text(tp.text, tp.language)
    @types.BinaryValue(bp) => Binary(bp.bytes, bp.mime_type)
    @types.PathValue(s) => Path(s)
    @types.UrlValue(s) => Url(s)
    @types.UuidValue(uuid) => Uuid(uuid)
    @types.JsonValue(text) => Json(text)
    @types.DatetimeValue(dt) => {
      guard datetime_valid(dt) else {
        raise DecodeError(
          "invalid datetime value: nanoseconds must be < 1_000_000_000, got \{dt.nanoseconds}",
        )
      }
      Datetime(dt)
    }
    @types.DurationValue(dp) => Duration(dp.nanoseconds)
    @types.QuantityValueNode(q) => Quantity(q)
    @types.UnionValue(up) => Union(up.tag, self.from_idx(up.body))
    @types.SecretValue(raw) => {
      // Lift the owned `secret` resource into an opaque take-once holder.
      guard !self.lifted_secrets[idx] else {
        raise DecodeError(
          "secret handle node referenced more than once at index \{idx}; an owned secret can only be lifted once",
        )
      }
      for r in self.lifted_secret_raws {
        if r == raw {
          raise DecodeError(
            "the same owned secret resource appeared in more than one handle node",
          )
        }
      }
      self.lifted_secrets[idx] = true
      self.lifted_secret_raws.push(raw)
      Secret(GuestSecretHandle::new(raw))
    }
    @types.QuotaTokenHandle(raw) => {
      // Lift the owned `quota-token` resource into an opaque take-once holder.
      // Track the originating node index as lifted so a malformed tree that
      // references the same handle node twice cannot wrap one owned resource in
      // two holders (the underlying `@types.QuotaToken` is a copyable value
      // wrapper, so affine ownership is enforced here, not by the language).
      guard !self.lifted_quota_tokens[idx] else {
        raise DecodeError(
          "quota-token handle node referenced more than once at index \{idx}; an owned quota-token can only be lifted once",
        )
      }
      // Also reject the same underlying owned resource appearing in two distinct
      // handle nodes, which would otherwise wrap one resource in two holders.
      for r in self.lifted_quota_token_raws {
        if r == raw {
          raise DecodeError(
            "the same owned quota-token resource appeared in more than one handle node",
          )
        }
      }
      self.lifted_quota_tokens[idx] = true
      self.lifted_quota_token_raws.push(raw)
      QuotaToken(GuestQuotaTokenHandle::new(raw))
    }
    @types.StreamValue(raw) => {
      guard !self.lifted_streams[idx] else {
        raise DecodeError(
          "schema-value-stream handle node referenced more than once at index \{idx}",
        )
      }
      for previous in self.lifted_stream_raws {
        if previous == raw {
          raise DecodeError(
            "the same owned schema-value-stream resource appeared in more than one handle node",
          )
        }
      }
      self.lifted_streams[idx] = true
      self.lifted_stream_raws.push(raw)
      Stream(GuestSchemaValueStreamHandle::from_wrapped(raw))
    }
    @types.PermissionCardHandle(raw) => {
      // The generated resource wrapper is copyable, so enforce affine
      // ownership when lifting it into the recursive schema value.
      guard !self.lifted_permission_cards[idx] else {
        raise DecodeError(
          "permission-card handle node referenced more than once at index \{idx}; an owned permission-card can only be lifted once",
        )
      }
      for card in self.lifted_permission_card_raws {
        if card == raw {
          raise DecodeError(
            "the same owned permission-card resource appeared in more than one handle node",
          )
        }
      }
      self.lifted_permission_cards[idx] = true
      self.lifted_permission_card_raws.push(raw)
      // The preflight rejected handles that a card holds.
      PermissionCard(@card.adopt(raw))
    }
  }
}

///|
/// Decode a flat `@types.SchemaValueTree` into the recursive `SchemaValue`.
///
/// Owned capability handle nodes are lifted into opaque take-once holders as the
/// tree is walked: each handle node may be referenced at most once (a second
/// reference is rejected), and a valid tree must reference every handle node
/// exactly once from the root. After a successful decode any handle node left
/// unreferenced was unreachable and the tree is rejected as malformed.
/// Resource drop callbacks are mandatory because rejecting a tree retains no
/// owner for any capability resources carried by it.
pub fn schema_value_from_wit(
  wit : @types.SchemaValueTree,
  drops : SchemaValueResourceDrops,
) -> SchemaValue raise SchemaModelError {
  let preflight = ValuePreflight::new(wit.value_nodes)
  let _ : Unit = {
    errdefer drop_unique_resources(wit.value_nodes, drops)
    preflight.visit_idx(wit.root)
  }
  match preflight.first_unreferenced_handle() {
    Some(idx) => {
      drop_unique_resources(wit.value_nodes, drops)
      raise DecodeError(
        "capability handle node at index \{idx} is not referenced from the root",
      )
    }
    None => {
      let decoder = ValueDecoder::new(wit.value_nodes)
      decoder.from_idx(wit.root)
    }
  }
}

// ============================================================
// Typed schema value
// ============================================================

///|
/// Encode a recursive `TypedSchemaValue` into its flat carrier.
pub fn typed_schema_value_to_wit(
  tv : TypedSchemaValue,
) -> @types.TypedSchemaValue raise SchemaModelError {
  {
    graph: schema_graph_to_wit(tv.graph),
    value: schema_value_to_wit(tv.value),
  }
}

///|
/// Asynchronously encode a recursive `TypedSchemaValue`, wrapping any native
/// streams nested in its value tree before transferring their handles.
pub async fn typed_schema_value_to_wit_async(
  tv : TypedSchemaValue,
) -> @types.TypedSchemaValue {
  {
    graph: schema_graph_to_wit(tv.graph),
    value: schema_value_to_wit_async(tv.value),
  }
}

///|
/// Decode a flat `@types.TypedSchemaValue` into the recursive form.
pub fn typed_schema_value_from_wit(
  wit : @types.TypedSchemaValue,
  drops : SchemaValueResourceDrops,
) -> TypedSchemaValue raise SchemaModelError {
  let graph = {
    errdefer drop_unique_resources(wit.value.value_nodes, drops)
    schema_graph_from_wit(wit.graph)
  }
  { graph, value: schema_value_from_wit(wit.value, drops), }
}

///|
#derive.golem_schema
pub(all) struct GateAgentId {
  uuid : @schema.Uuid
}

///|
#derive.golem_schema
pub(all) struct Gate {
  agent_id : GateAgentId
  fingerprint : @schema.Uuid
  oplog_idx : UInt64
}

///|
fn Gate::from_host(id : @types.PromiseId) -> Gate {
  {
    agent_id: { uuid: @schema.Uuid::from_wit(id.agent_id.uuid), },
    fingerprint: @schema.Uuid::from_wit(id.fingerprint),
    oplog_idx: id.oplog_idx,
  }
}

///|
fn Gate::to_host(self : Gate) -> @types.PromiseId {
  {
    agent_id: { uuid: self.agent_id.uuid.to_wit(), },
    fingerprint: self.fingerprint.to_wit(),
    oplog_idx: self.oplog_idx,
  }
}

///|
#derive.golem_schema
pub(all) struct NestedStreamItem {
  label : String
  values : @schema.AgentStream[UInt32]
}

///|
#derive.golem_schema
pub(all) struct StreamReport {
  first_chunk_nanos : UInt64
  total_nanos : UInt64
  chunks_read : UInt32
}

///|
#derive.agent
struct StreamingRpcTarget {
  name : String
  mut scalar : UInt64
}

///|
fn StreamingRpcTarget::new(name : String) -> Self {
  { name, scalar: 0, }
}

///|
fn output(
  length : UInt32,
  domain : UInt32,
  gate : Gate?,
) -> @schema.AgentStream[UInt32] {
  @schema.AgentStream::produce(async fn(writer) {
    let prefix = (length / 4).max(1).min(8).min(length)
    for index in 0..<length.to_int() {
      if index.to_uint() == prefix && gate is Some(gate) {
        ignore(@api.await_promise(gate.to_host()))
      }
      if writer.write_one(domain + index.to_uint() * 3) is PeerDropped { break }
    }
  })
}

///|
pub fn StreamingRpcTarget::benchmark_output(
  _self : Self,
  length : UInt32,
  domain : UInt32,
) -> @schema.AgentStream[UInt32] {
  output(length, domain, None)
}

///|
pub fn StreamingRpcTarget::benchmark_gated_output(
  _self : Self,
  length : UInt32,
  domain : UInt32,
  gate : Gate,
) -> @schema.AgentStream[UInt32] {
  output(length, domain, Some(gate))
}

///|
pub fn StreamingRpcTarget::benchmark_gated_siblings(
  _self : Self,
  length : UInt32,
  left_gate : Gate,
  right_gate : Gate,
) -> (@schema.AgentStream[UInt32], @schema.AgentStream[UInt32]) {
  (
    output(length, 1000, Some(left_gate)),
    output(length + 3, 100000, Some(right_gate)),
  )
}

///|
pub fn StreamingRpcTarget::benchmark_gated_nested_siblings(
  self : Self,
  length : UInt32,
  left_gate : Gate,
  right_gate : Gate,
) -> (
  @schema.AgentStream[NestedStreamItem],
  @schema.AgentStream[NestedStreamItem],
) {
  let (left, right) = self.benchmark_gated_siblings(
    length, left_gate, right_gate,
  )
  (
    @schema.AgentStream::produce(async fn(writer) {
      ignore(writer.write_one({ label: "left", values: left, }))
    }),
    @schema.AgentStream::produce(async fn(writer) {
      ignore(writer.write_one({ label: "right", values: right, }))
    }),
  )
}

///|
pub fn StreamingRpcTarget::produce_binary_chunks(
  _self : Self,
  chunk_count : UInt32,
  chunk_size : UInt32,
) -> @schema.AgentStream[Bytes] {
  @schema.AgentStream::produce(async fn(writer) {
    for index in 0..<chunk_count.to_int() {
      if (
        writer.write_one(
          Bytes::make(chunk_size.to_int(), (index % 251).to_byte()),
        )
      ) is PeerDropped { break }
    }
  })
}

///|
pub fn StreamingRpcTarget::create_output_gate(_self : Self) -> Gate {
  Gate::from_host(@api.create_promise())
}

///|
pub fn StreamingRpcTarget::ping(_self : Self) -> UInt64 {
  42
}

///|
pub fn StreamingRpcTarget::increment(self : Self) -> UInt64 {
  self.scalar += 1
  self.scalar
}

///|
#derive.agent
struct StreamingRpcCaller {
  name : String
}

///|
fn StreamingRpcCaller::new(name : String) -> Self {
  { name, }
}

///|
pub async fn StreamingRpcCaller::call_stream_free(self : Self) -> UInt64 {
  let client = StreamingRpcTargetClient::upsert(self.name)
  defer client.drop()
  client.increment()
}

///|
pub async fn StreamingRpcCaller::benchmark_producer(
  self : Self,
  chunk_count : UInt32,
  chunk_size : UInt32,
) -> StreamReport {
  guard chunk_count > 0 else { abort("chunk count must be positive") }
  let started = @clock.now()
  let client = StreamingRpcTargetClient::upsert(self.name)
  defer client.drop()
  let stream = client.produce_binary_chunks(chunk_count, chunk_size)
  defer stream.drop()
  let mut count = 0U
  let mut first = 0UL
  for ;; {
    match stream.read() {
      Some(Ok(bytes)) => {
        if count == 0 {
          first = @clock.now() - started
        }
        guard bytes.length() == chunk_size.to_int() else {
          abort("incorrect chunk size")
        }
        for byte in bytes {
          guard byte == (count % 251).to_byte() else {
            abort("incorrect chunk content")
          }
        }
        count += 1
      }
      Some(Err(error)) => raise error
      None => break
    }
  }
  guard count == chunk_count else { abort("incorrect chunk count") }
  {
    first_chunk_nanos: first,
    total_nanos: @clock.now() - started,
    chunks_read: count,
  }
}

///|
/// The canonical input of the provider's `produce` command: an anonymous
/// record with its kebab-case field names. The host rejects any other schema.
fn produce_input(
  chunk_count : UInt32,
  chunk_size : UInt32,
) -> @model.TypedSchemaValue {
  fn u32_field(name : String) -> @model.NamedFieldType {
    {
      name,
      body: { body: U32(None), metadata: @model.empty_metadata() },
      metadata: @model.empty_metadata(),
    }
  }
  {
    graph: {
      defs: [],
      root: {
        body: Record([u32_field("chunk-count"), u32_field("chunk-size")]),
        metadata: @model.empty_metadata(),
      },
    },
    value: Record([U32(chunk_count), U32(chunk_size)]),
  }
}

///|
#derive.golem_schema
pub(all) struct ToolSummary {
  chunks_read : UInt32
  bytes_read : UInt64
  output_closed : Bool
}

///|
#derive.agent
struct ToolStreamingCaller { name : String }

///|
fn ToolStreamingCaller::new(name : String) -> Self { { name, } }

///|
pub async fn ToolStreamingCaller::benchmark_producer(
  _self : Self,
  chunk_count : UInt32,
  chunk_size : UInt32,
) -> StreamReport {
  guard chunk_count > 0 && chunk_size > 0 else { abort("chunk dimensions must be positive") }
  let started = @clock.now()
  let client = @tool.ToolClient::new("streaming")
  defer client.drop()
  let invocation : @tool.ToolInvocation[@tool.NoToolError] = match client.start(
    ["produce"], @model.typed_schema_value_to_wit(produce_input(chunk_count, chunk_size)),
    None, true, false, fn(_, _) { None },
  ) { Ok(value) => value; Err(_) => abort("tool start failed") }
  defer invocation.cancel()
  let stdout = invocation.stdout.unwrap()
  let mut bytes = 0UL
  let mut first = 0UL
  for ;; {
    match stdout.read(65536) {
      None => break
      Some(chunk) => {
        if bytes == 0 && !chunk.is_empty() { first = @clock.now() - started }
        for byte in chunk {
          guard byte == ((bytes / chunk_size.to_uint64()) % 251).to_byte() else { abort("incorrect tool byte") }
          bytes += 1
        }
      }
    }
  }
  let result = match invocation.get() { Ok(value) => value; Err(_) => abort("tool result failed") }
  let decoded : Result[ToolSummary, @tool.ToolError[@tool.NoToolError]] = @tool.decode_wire_result_value(result)
  let summary = match decoded {
    Ok(value) => value
    Err(_) => abort("incorrect tool summary shape")
  }
  guard bytes == chunk_count.to_uint64() * chunk_size.to_uint64() &&
    summary.chunks_read == chunk_count && summary.bytes_read == bytes && !summary.output_closed else { abort("incorrect tool summary") }
  { first_chunk_nanos: first, total_nanos: @clock.now() - started, chunks_read: chunk_count, }
}

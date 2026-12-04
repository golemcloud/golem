///|
/// The two possible origins of a recursive schema value stream. A received WIT
/// resource remains wrapped until the boundary unwraps it; a native reader is
/// retained verbatim until the boundary wraps it.
priv enum SchemaValueStreamEndpoint {
  Wrapped(@types.SchemaValueStream)
  Native(
    @async-core.Stream[@types.SchemaValueTree],
    @async-core.Future[Result[Unit, @types.StreamError]?],
  )
}

///|
/// Affine, take-once holder for a recursive schema value stream endpoint.
pub(all) struct GuestSchemaValueStreamHandle {
  priv mut cell : SchemaValueStreamEndpoint?
}

///|
pub fn GuestSchemaValueStreamHandle::from_wrapped(
  value : @types.SchemaValueStream,
) -> GuestSchemaValueStreamHandle {
  { cell: Some(Wrapped(value)), }
}

///|
pub fn GuestSchemaValueStreamHandle::from_native(
  reader : @async-core.Stream[@types.SchemaValueTree],
  outcome~ : @async-core.Future[Result[Unit, @types.StreamError]],
) -> GuestSchemaValueStreamHandle {
  let completion = @async-core.Future::from(
    async fn() { Some(outcome.get()) },
    on_unstarted_drop=() => outcome.drop_sync(),
  )
  { cell: Some(Native(reader, completion)), }
}

///|
pub fn GuestSchemaValueStreamHandle::is_present(
  self : GuestSchemaValueStreamHandle,
) -> Bool {
  self.cell is Some(_)
}

///|
pub fn GuestSchemaValueStreamHandle::same_endpoint(
  self : GuestSchemaValueStreamHandle,
  other : GuestSchemaValueStreamHandle,
) -> Bool {
  match (self.cell, other.cell) {
    (Some(Wrapped(left)), Some(Wrapped(right))) => left == right
    (Some(Native(left, _)), Some(Native(right, _))) =>
      physical_equal(left, right)
    _ => false
  }
}

///|
fn GuestSchemaValueStreamHandle::take(
  self : GuestSchemaValueStreamHandle,
) -> SchemaValueStreamEndpoint? {
  let value = self.cell
  self.cell = None
  value
}

///|
pub fn GuestSchemaValueStreamHandle::release(
  self : GuestSchemaValueStreamHandle,
  drop_wrapped : (@types.SchemaValueStream) -> Unit,
  drop_native : (@async-core.Stream[@types.SchemaValueTree]) -> Unit,
) -> Unit {
  match self.take() {
    Some(Wrapped(value)) => drop_wrapped(value)
    Some(Native(reader, outcome)) => {
      drop_native(reader)
      outcome.drop_sync()
    }
    None => ()
  }
}

///|
pub async fn GuestSchemaValueStreamHandle::prepare_outgoing(
  self : GuestSchemaValueStreamHandle,
) -> Unit {
  match self.take() {
    None =>
      raise EncodeError(
        "schema-value-stream handle was already transferred; an owned stream can only be sent once",
      )
    Some(Wrapped(value)) => self.cell = Some(Wrapped(value))
    Some(Native(reader, outcome)) => {
      let wrapped = @types.SchemaValueStream::wrap(reader, outcome) catch {
        e => raise EncodeError("failed wrapping schema value stream: \{e}")
      }
      self.cell = Some(Wrapped(wrapped))
    }
  }
}

///|
pub fn GuestSchemaValueStreamHandle::wrapped(
  self : GuestSchemaValueStreamHandle,
) -> @types.SchemaValueStream? {
  match self.cell {
    Some(Wrapped(raw)) => Some(raw)
    _ => None
  }
}

///|
pub fn GuestSchemaValueStreamHandle::take_wrapped(
  self : GuestSchemaValueStreamHandle,
) -> @types.SchemaValueStream? {
  match self.cell {
    Some(Wrapped(raw)) => {
      self.cell = None
      Some(raw)
    }
    _ => None
  }
}

///|
pub async fn GuestSchemaValueStreamHandle::read_native(
  self : GuestSchemaValueStreamHandle,
) -> FixedArray[@types.SchemaValueTree]? {
  let (reader, outcome) = match self.take() {
    None =>
      raise SchemaValueStreamReadError::Ownership(
        "schema-value-stream handle was already transferred; an owned stream can only be received once",
      )
    Some(Native(reader, outcome)) => (reader, outcome)
    Some(Wrapped(value)) => {
      let (reader, outcome) = @types.SchemaValueStream::unwrap(value) catch {
        e =>
          raise SchemaValueStreamReadError::Transport(
            "failed unwrapping schema value stream: \{repr(e)}",
          )
      }
      (
        reader,
        @async-core.Future::from(async fn() { Some(outcome.get()) }, on_unstarted_drop=() => {
          outcome.drop_sync()
        }),
      )
    }
  }
  let result = {
    errdefer {
      self.cell = Some(Native(reader, outcome))
    }
    reader.read(1) catch {
      e =>
        raise SchemaValueStreamReadError::Transport(
          "failed reading schema value stream: \{repr(e)}",
        )
    }
  }
  self.cell = Some(Native(reader, outcome))
  if result is None {
    match outcome.get() {
      Some(Ok(_)) => ()
      Some(Err(error)) => raise SchemaValueStreamReadError::Outcome(error)
      None =>
        raise SchemaValueStreamReadError::Outcome(@types.StreamError::Abandoned)
    }
  }
  result
}

///|
impl Eq for GuestSchemaValueStreamHandle with fn equal(self, other) {
  physical_equal(self, other)
}

///|
impl Debug for GuestSchemaValueStreamHandle with fn to_repr(self) {
  Repr::literal(
    if self.is_present() {
      "GuestSchemaValueStreamHandle(present)"
    } else {
      "GuestSchemaValueStreamHandle(consumed)"
    },
  )
}

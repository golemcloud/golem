///|
/// The constructor calls of `ImageProbe` in this instance. A runtime image holds it with the rest
/// of the memory, so a restore from an image does not reset it.
let image_probe_constructor_calls : Ref[Int32] = { val: 0, }

///|
/// The `load_snapshot` calls of `ImageProbe` in this instance.
let image_probe_load_calls : Ref[Int32] = { val: 0, }

///|
/// A counter that leaves the snapshot policy to the server. Its custom hooks would select
/// application snapshots, so it declares the runtime image kind.
#derive.agent(snapshotting="default", snapshot_kind="runtime-image")
struct ImageProbe {
  mut value : UInt64
}

///|
fn ImageProbe::new(name : String) -> ImageProbe {
  ignore(name)
  image_probe_constructor_calls.val += 1
  { value: 0, }
}

///|
/// Adds one to the counter and returns the new value.
pub fn ImageProbe::increment(self : Self) -> UInt64 {
  self.value += 1
  self.value
}

///|
/// The counter, and the constructor and `load_snapshot` calls in this instance, as JSON.
pub fn ImageProbe::status(self : Self) -> String {
  let constructor_calls = image_probe_constructor_calls.val
  let load_calls = image_probe_load_calls.val
  "{\"value\":\{self.value},\"constructorCallsNow\":\{constructor_calls},\"loadCallsNow\":\{load_calls}}"
}

///|
impl @agents.Snapshottable for ImageProbe with fn save_snapshot(self) {
  Bytes::makei(8, i => (self.value >> (8 * i)).to_byte())
}

///|
pub fn ImageProbe::load_snapshot(
  bytes : Bytes,
  _context : @agents.SnapshotRestoreContext,
) -> Result[ImageProbe, String] {
  image_probe_load_calls.val += 1
  if bytes.length() != 8 {
    return Err("invalid snapshot size: \{bytes.length()}")
  }
  let mut value : UInt64 = 0
  for i in 0..<8 {
    value = value | (bytes[i].to_uint64() << (8 * i))
  }
  Ok({ value, })
}

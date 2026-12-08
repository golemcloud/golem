///|
#derive.agent
struct MoonBitReplayAgent {
  state : RecoveryState
}

///|
fn MoonBitReplayAgent::new(name : String) -> MoonBitReplayAgent {
  ignore(name)
  { state: RecoveryState::new(), }
}

///|
pub fn MoonBitReplayAgent::seed(
  self : Self,
  size : UInt32,
) -> Result[Unit, String] {
  self.state.seed(size)
}

///|
pub fn MoonBitReplayAgent::advance(self : Self) -> UInt32 {
  self.state.advance()
}

///|
pub fn MoonBitReplayAgent::probe(self : Self) -> UInt32 {
  self.state.turn
}

///|
pub fn MoonBitReplayAgent::checksum(self : Self) -> Result[UInt32, String] {
  Ok(checksum_bytes(self.state.bytes, self.state.turn))
}

///|
pub fn MoonBitReplayAgent::deployment_marker(_self : Self) -> String {
  for entry in @environment.get_environment() {
    let (key, value) = entry
    if key == "BENCHMARK_DEPLOYMENT_MARKER" {
      return value
    }
  }
  ""
}

///|
#derive.agent(snapshotting="every_n(10)")
struct MoonBitSnapshotAgent {
  state : RecoveryState
}

///|
fn MoonBitSnapshotAgent::new(name : String) -> MoonBitSnapshotAgent {
  ignore(name)
  { state: RecoveryState::new(), }
}

///|
pub fn MoonBitSnapshotAgent::seed(
  self : Self,
  size : UInt32,
) -> Result[Unit, String] {
  self.state.seed(size)
}

///|
pub fn MoonBitSnapshotAgent::advance(self : Self) -> UInt32 {
  self.state.advance()
}

///|
pub fn MoonBitSnapshotAgent::probe(self : Self) -> UInt32 {
  self.state.turn
}

///|
pub fn MoonBitSnapshotAgent::checksum(self : Self) -> Result[UInt32, String] {
  Ok(checksum_bytes(self.state.bytes, self.state.turn))
}

///|
impl @agents.Snapshottable for MoonBitSnapshotAgent with fn save_snapshot(self) {
  self.state.save()
}

///|
pub fn MoonBitSnapshotAgent::load_snapshot(
  bytes : Bytes,
  context : @agents.SnapshotRestoreContext,
) -> Result[MoonBitSnapshotAgent, String] {
  let name : String = context.identity(0) catch {
    _ =>
      return Err("Missing or invalid recovery agent name in snapshot context")
  }
  ignore(name)
  RecoveryState::load(bytes).map(state => { state, })
}

///|
#derive.agent(snapshotting="every_n(10)")
struct MoonBitFilesystemSnapshotAgent {
  state : RecoveryState
}

///|
fn MoonBitFilesystemSnapshotAgent::new(
  name : String,
) -> MoonBitFilesystemSnapshotAgent {
  ignore(name)
  { state: RecoveryState::new(), }
}

///|
fn recovery_root() -> @fs.Descriptor? {
  let mut root = None
  for entry in @fs.get_directories() {
    let (descriptor, path) = entry
    if path == "/" && root is None {
      root = Some(descriptor)
    } else {
      descriptor.drop()
    }
  }
  root
}

///|
pub async fn MoonBitFilesystemSnapshotAgent::seed(
  self : Self,
  size : UInt32,
) -> Result[Unit, String] {
  guard size <= 0x7fffffffU else {
    return Err("Recovery payload exceeds the array size limit")
  }
  guard recovery_root() is Some(root) else {
    return Err("Recovery filesystem root is not preopened")
  }
  defer root.drop()
  match
    @fs.write_bytes(root, STATE_FILE, seed_bytes(size.reinterpret_as_int())) {
    Ok(_) => {
      self.state.turn = 0
      Ok(())
    }
    Err(error) => Err("Writing recovery file failed: \{Repr(error)}")
  }
}

///|
pub fn MoonBitFilesystemSnapshotAgent::advance(self : Self) -> UInt32 {
  self.state.advance()
}

///|
pub fn MoonBitFilesystemSnapshotAgent::probe(self : Self) -> UInt32 {
  self.state.turn
}

///|
pub async fn MoonBitFilesystemSnapshotAgent::checksum(
  self : Self,
) -> Result[UInt32, String] {
  guard recovery_root() is Some(root) else {
    return Err("Recovery filesystem root is not preopened")
  }
  defer root.drop()
  match @fs.read_bytes(root, STATE_FILE) {
    Ok(bytes) => Ok(checksum_bytes(Bytes::from_array(bytes), self.state.turn))
    Err(error) => Err("Reading recovery file failed: \{Repr(error)}")
  }
}

///|
impl @agents.Snapshottable for MoonBitFilesystemSnapshotAgent with fn save_snapshot(
  self,
) {
  self.state.save()
}

///|
pub fn MoonBitFilesystemSnapshotAgent::load_snapshot(
  bytes : Bytes,
  context : @agents.SnapshotRestoreContext,
) -> Result[MoonBitFilesystemSnapshotAgent, String] {
  let name : String = context.identity(0) catch {
    _ =>
      return Err("Missing or invalid recovery agent name in snapshot context")
  }
  ignore(name)
  RecoveryState::load(bytes).map(state => { state, })
}

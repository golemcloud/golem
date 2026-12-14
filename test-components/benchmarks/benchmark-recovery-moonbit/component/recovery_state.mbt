///|
const STATE_FILE = "/recovery-state.bin"

///|
priv struct RecoveryState {
  mut turn : UInt32
  mut bytes : Bytes
}

///|
fn RecoveryState::new() -> RecoveryState {
  { turn: 0, bytes: b"", }
}

///|
fn seed_bytes(size : Int32) -> FixedArray[Byte] {
  let mut word = 0x6d2b79f5U
  FixedArray::makei(size, _ => {
    word = word ^ (word << 13)
    word = word ^ (word >> 17)
    word = word ^ (word << 5)
    word.to_byte()
  })
}

///|
fn RecoveryState::seed(self : Self, size : UInt32) -> Result[Unit, String] {
  guard size <= 0x7fffffffU else {
    return Err("Recovery payload exceeds the array size limit")
  }
  self.bytes = Bytes::from_array(seed_bytes(size.reinterpret_as_int()))
  self.turn = 0
  Ok(())
}

///|
fn RecoveryState::advance(self : Self) -> UInt32 {
  self.turn += 1
  self.turn
}

///|
fn checksum_bytes(bytes : Bytes, turn : UInt32) -> UInt32 {
  let mut hash = 0x811c9dc5U
  for b in bytes {
    hash = (hash ^ b.to_uint()) * 0x01000193U
  }
  for i in 0..<4 {
    hash = (hash ^ ((turn >> (8 * i)) & 0xffU)) * 0x01000193U
  }
  hash
}

///|
fn RecoveryState::save(self : Self) -> Bytes {
  // The platform snapshots the filesystem separately.
  Bytes::from_array(
    FixedArray::makei(4 + self.bytes.length(), i => {
      if i < 4 {
        (self.turn >> (8 * i)).to_byte()
      } else {
        self.bytes[i - 4]
      }
    }),
  )
}

///|
fn RecoveryState::load(snapshot : Bytes) -> Result[RecoveryState, String] {
  guard snapshot.length() >= 4 else {
    return Err("Missing recovery turn in snapshot")
  }
  let mut turn = 0U
  for i in 0..<4 {
    turn = turn | (snapshot[i].to_uint() << (8 * i))
  }
  Ok({ turn, bytes: snapshot[4:].to_owned(), })
}

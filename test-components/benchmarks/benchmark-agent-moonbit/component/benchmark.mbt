///|
fn cpu_intensive(length : Double) -> UInt32 {
  let n = length.to_int()
  let a : Array[Array[UInt32]] = Array::makei(n, _ => Array::make(n, 1))
  let b : Array[Array[UInt32]] = Array::makei(n, _ => Array::make(n, 2))
  let c : Array[Array[UInt32]] = Array::makei(n, _ => Array::make(n, 0))
  for i in 0..<n {
    for j in 0..<n {
      let mut sum = 0U
      for k in 0..<n {
        sum += a[i][k] * b[k][j]
      }
      c[i][j] = sum
    }
  }
  let mut result = 0U
  for i in 0..<n {
    for j in 0..<n {
      result = result ^ c[i][j]
    }
  }
  result
}

///|
async fn oplog_heavy(length : UInt32, commit : Bool) -> UInt32 {
  let mut result = 0U
  for _ in 0..<length.to_int() {
    let bytes = @random.get_random_bytes(4)
    let value = bytes[0].to_uint() |
      (bytes[1].to_uint() << 8) |
      (bytes[2].to_uint() << 16) |
      (bytes[3].to_uint() << 24)
    result = result ^ value
    if commit {
      @api.oplog_commit(1)
    }
  }
  result
}

///|
#derive.agent
#derive.mount("/moonbit/{name}")
struct MoonBitBenchmarkAgent {
  name : String
}

///|
fn MoonBitBenchmarkAgent::new(name : String) -> MoonBitBenchmarkAgent {
  { name, }
}

///|
#derive.endpoint(post="/echo/{message}")
pub fn MoonBitBenchmarkAgent::echo(_self : Self, message : String) -> String {
  message
}

///|
#derive.endpoint(post="/large-input")
pub fn MoonBitBenchmarkAgent::large_input(
  _self : Self,
  input : Array[Byte],
) -> UInt32 {
  input.length().to_uint()
}

///|
#derive.endpoint(post="/cpu-intensive")
pub fn MoonBitBenchmarkAgent::cpu_intensive(
  _self : Self,
  length : Double,
) -> UInt32 {
  cpu_intensive(length)
}

///|
pub async fn MoonBitBenchmarkAgent::oplog_heavy(
  _self : Self,
  length : UInt32,
  commit : Bool,
) -> UInt32 {
  oplog_heavy(length, commit)
}

///|
pub async fn MoonBitBenchmarkAgent::sleep(
  _self : Self,
  millis : UInt64,
) -> Bool {
  @clock.wait_for(millis * 1000000)
  true
}

///|
#derive.agent("ephemeral")
struct MoonBitEphemeralBenchmarkAgent {
  name : String
}

///|
fn MoonBitEphemeralBenchmarkAgent::new(
  name : String,
) -> MoonBitEphemeralBenchmarkAgent {
  { name, }
}

///|
pub async fn MoonBitEphemeralBenchmarkAgent::oplog_heavy(
  _self : Self,
  length : UInt32,
  commit : Bool,
) -> UInt32 {
  oplog_heavy(length, commit)
}

///|
#derive.agent
struct MoonBitRpcBenchmarkAgent {
  name : String
}

///|
fn MoonBitRpcBenchmarkAgent::new(name : String) -> MoonBitRpcBenchmarkAgent {
  { name, }
}

///|
pub async fn MoonBitRpcBenchmarkAgent::echo(
  self : Self,
  message : String,
) -> String {
  let client = MoonBitBenchmarkAgentClient::upsert(self.name)
  defer client.drop()
  client.echo(message)
}

///|
pub async fn MoonBitRpcBenchmarkAgent::large_input(
  self : Self,
  input : Array[Byte],
) -> UInt32 {
  let client = MoonBitBenchmarkAgentClient::upsert(self.name)
  defer client.drop()
  client.large_input(input)
}

///|
pub async fn MoonBitRpcBenchmarkAgent::cpu_intensive(
  self : Self,
  length : Double,
) -> UInt32 {
  let client = MoonBitBenchmarkAgentClient::upsert(self.name)
  defer client.drop()
  client.cpu_intensive(length)
}

///|
pub async fn MoonBitRpcBenchmarkAgent::oplog_heavy(
  self : Self,
  length : UInt32,
  commit : Bool,
) -> UInt32 {
  let client = MoonBitBenchmarkAgentClient::upsert(self.name)
  defer client.drop()
  client.oplog_heavy(length, commit)
}

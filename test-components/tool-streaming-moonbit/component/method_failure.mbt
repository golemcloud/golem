///|
#derive.agent
struct MoonBitMethodFailure {
  mut count : Int64
}

///|
fn MoonBitMethodFailure::new(
  name : String,
) -> MoonBitMethodFailure raise @types.AgentError {
  if name == "fail-constructor" {
    raise @types.AgentError::InvalidInput("constructor gave up")
  }
  { count: 0L, }
}

///|
pub fn MoonBitMethodFailure::fail(self : Self) -> Int64 raise @types.AgentError {
  self.count += 7L
  raise @types.AgentError::InvalidInput("method gave up")
}

///|
pub fn MoonBitMethodFailure::value(self : Self) -> Int64 {
  self.count
}

///|
pub fn MoonBitMethodFailure::increment(self : Self) -> Int64 {
  self.count += 1L
  self.count
}

///|
pub fn MoonBitMethodFailure::declared_error(
  self : Self,
) -> Result[Int64, String] {
  ignore(self)
  Err("declared error")
}

///|
/// An agent whose invocation waits for timers with state in local variables, for the tests of
/// runtime images that are taken while invocations run.
#derive.agent(snapshotting="default", snapshot_kind="runtime-image")
struct InFlightWalker {
  results : Array[String]
  heap : FixedArray[UInt64]
}

///|
/// Words that do not compress, so that an image is too large to be stored in the oplog itself.
fn walker_heap() -> FixedArray[UInt64] {
  let mut word = 0x9E3779B97F4A7C15UL
  FixedArray::makei(1 << 15, fn(_) {
    word = word ^ (word << 13)
    word = word ^ (word >> 7)
    word = word ^ (word << 17)
    word
  })
}

///|
fn InFlightWalker::new(name : String) -> InFlightWalker {
  ignore(name)
  { results: [], heap: walker_heap() }
}

///|
/// Waits `count` times and adds the number of each step to a running sum.
async fn walker_steps(
  name : String,
  millis : UInt64,
  count : Int,
  log : Array[String],
) -> Unit {
  let mut sum = 0
  for step in 1..<=count {
    @monotonicClock.wait_for(millis * 1_000_000UL)
    sum += step
    log.push("\{name}-\{step}:\{sum}")
  }
}

///|
/// Two workers at once, whose timers have different lengths.
pub async fn InFlightWalker::walk(self : Self, tag : String) -> String {
  let log : Array[String] = []
  @asyncCore.with_task_group(async fn(group) {
    group.spawn_bg(async fn() { walker_steps("\{tag}-slow", 1000UL, 3, log) })
    group.spawn_bg(async fn() { walker_steps("\{tag}-quick", 700UL, 4, log) })
  })
  if self.heap != walker_heap() {
    log.push("heap-changed")
  }
  let result = log.join(" ")
  self.results.push(result)
  result
}

///|
/// The results of `walk` so far.
pub fn InFlightWalker::finished(self : Self) -> Array[String] {
  self.results
}

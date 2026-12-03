///|
/// The declared errors of the A2A handler. `rejected` is the case that
/// completes an A2A task as rejected.
#derive.golem_schema
pub(all) enum HandlerError {
  #derive.case("rejected")
  Rejected(String)
  #derive.case("unavailable")
  Unavailable(String)
}

///|
/// An A2A handler that echoes its message with the count of the messages it
/// handled so far.
#derive.agent
#derive.a2a(handler="on_message", accepts("text/plain"), produces("text/plain", "application/json"), skill(id="echo", name="Echo", tags("test"), examples("hello")))
struct MoonBitA2aHandler {
  name : String
  mut handled : UInt32
}

///|
fn MoonBitA2aHandler::new(name : String) -> MoonBitA2aHandler {
  { name, handled: 0, }
}

///|
/// Echoes the message with a count of the messages handled so far. A message
/// whose first part is the text `reject` is rejected.
pub fn MoonBitA2aHandler::on_message(
  self : Self,
  message : @multimodal.Standard,
) -> Result[@multimodal.Standard, HandlerError] {
  if message.parts.get(0) is Some(Text(text~, ..)) && text == "reject" {
    return Err(Rejected("rejected by the handler"))
  }
  self.handled = self.handled + 1
  let parts = message.parts.copy()
  parts.push(
    @multimodal.Part::data({ "handled": Json::number(self.handled.to_double()) }),
  )
  Ok(@multimodal.Standard::new(parts))
}

///|
/// Streams `count` progress updates and then the last part of artifact
/// `result`.
pub fn MoonBitA2aHandler::updates(
  self : Self,
  count : UInt32,
  delay_ms : UInt64,
) -> @schema.AgentStream[@multimodal.TaskUpdate] {
  ignore(self.name)
  @schema.AgentStream::produce(async fn(writer) {
    for i = 0U; i < count; i = i + 1U {
      if delay_ms != 0 {
        @monotonicClock.wait_for(delay_ms * 1000000)
      }
      let update = @multimodal.TaskUpdate::progress([
        @multimodal.Part::text("step-\{i}"),
      ])
      if writer.write_one(update) is @schema.PeerDropped {
        return
      }
    }
    let last = @multimodal.TaskUpdate::artifact(
      "result",
      [
        @multimodal.Part::text("done"),
        @multimodal.Part::binary(b"\x01\x02\x03", "image/png"),
      ],
      append=true,
      last=true,
    )
    let _ = writer.write_one(last)
  })
}

///|
pub fn MoonBitA2aHandler::handled(self : Self) -> UInt32 {
  self.handled
}

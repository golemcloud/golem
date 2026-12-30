///|
fn check_round_trip(
  name : String,
  issuer : String,
  subject : String,
  text : String,
) -> Unit raise {
  let reference = PrincipalRef::new(issuer, subject)
  if reference.to_string() != text {
    fail("\{name}: printed \{reference.to_string()}, want \{text}")
  }
  let parsed = PrincipalRef::parse(text) catch {
    PrincipalRefParseError(message) => fail("\{name}: \{message}")
  }
  if !parsed.equals(reference) {
    fail("\{name}: parsed a different reference")
  }
}

///|
fn check_rejected(name : String, text : String) -> Unit raise {
  let _ = PrincipalRef::parse(text) catch { _ => return }
  fail("\{name}: parsed")
}

///|
fn pair(subject : String) -> @common.PrincipalRef {
  { issuer: "https://login.example", subject, }
}

///|
fn wit_user(subject : String, claims : String) -> @common.Principal {
  User({
    pair: pair(subject),
    claims,
    authenticated_at: { seconds: 1700000000L, nanoseconds: 5U, },
  })
}

///|
test "references compare byte for byte" {
  let base = PrincipalRef::new("https://login.example/", "Subject-1")
  assert_true(
    base.equals(PrincipalRef::new("https://login.example/", "Subject-1")),
  )
  assert_false(
    base.equals(PrincipalRef::new("https://login.example", "Subject-1")),
  )
  assert_false(
    base.equals(PrincipalRef::new("https://login.example/", "subject-1")),
  )
  assert_false(
    base.equals(PrincipalRef::new("https://login.example/", "Subject-1 ")),
  )
}

///|
test "a caller reads both roles and prints without claims" {
  let caller = Caller::from_wit({
    original: wit_user("u-1", "{\"role\":\"admin\",\"note\":\"secret\"}"),
    immediate: Tool({
      pair: pair("tool:4/report"),
      environment_id: { uuid: { high_bits: 4UL, low_bits: 7UL, }, },
      tool_name: "report",
    }),
    tokens: [
      {
        id: { high_bits: 9UL, low_bits: 7UL, },
        maker: Some(pair("account:1")),
      },
    ],
  })
  assert_eq(caller.original.kind(), PrincipalKind::User)
  assert_eq(caller.immediate.kind(), PrincipalKind::Tool)
  assert_eq(caller.tokens.length(), 1)
  assert_eq(
    caller.original.to_string(),
    "user (\"https://login.example\",\"u-1\")",
  )
  assert_false(caller.original.to_string().contains("secret"))
  assert_eq(Caller::anonymous().original.to_string(), "anonymous")
}

///|
test "principal equality is identity and anonymous equals nothing" {
  let a = Principal::from_wit(wit_user("u-1", "{}"))
  let same = Principal::from_wit(wit_user("u-1", "{\"iat\":2}"))
  let other = Principal::from_wit(wit_user("u-2", "{}"))
  let nobody = Principal::from_wit(Anonymous)
  assert_true(a.equals(same))
  assert_false(a.equals(other))
  assert_true(a.equals_ref(PrincipalRef::new("https://login.example", "u-1")))
  assert_false(nobody.equals(nobody))
  assert_false(nobody.equals(a))
  assert_false(a.equals(nobody))
}

///|
test "an invocation context keeps the caller it was made with" {
  let context = InvocationContext::from_caller(Caller::anonymous())
  assert_eq(context.caller().original.kind(), PrincipalKind::Anonymous)
  assert_eq(
    InvocationContext::anonymous().caller().immediate.kind(),
    PrincipalKind::Anonymous,
  )
}

///|
test "a context read during its call keeps that caller after the call ends" {
  let reads : Ref[Int32] = { val: 0, }
  let owns : Ref[Bool] = { val: true, }
  let context : InvocationContext = {
    cached: None,
    ended: false,
    cancel_signal: { requested: false, },
    owns_component_task: Some(() => owns.val),
    read: () => {
      reads.val += 1
      Caller::anonymous()
    },
  }
  assert_eq(reads.val, 0)
  match context.caller_or_ended() {
    Ok(caller) => assert_eq(caller.original.kind(), PrincipalKind::Anonymous)
    Err(message) => fail(message)
  }
  owns.val = false
  context.end()
  match context.caller_or_ended() {
    Ok(caller) => assert_eq(caller.original.kind(), PrincipalKind::Anonymous)
    Err(message) => fail(message)
  }
  assert_eq(reads.val, 1)
}

///|
test "a context first read after its call ended refuses" {
  let reads : Ref[Int32] = { val: 0, }
  let context : InvocationContext = {
    cached: None,
    ended: false,
    cancel_signal: { requested: false, },
    owns_component_task: Some(() => true),
    read: () => {
      reads.val += 1
      Caller::anonymous()
    },
  }
  context.end()
  match context.caller_or_ended() {
    Ok(_) => fail("a first read after the call ended must refuse")
    Err(message) => assert_eq(message, invocation_context_ended)
  }
  assert_eq(reads.val, 0)
}

///|
test "a call that returned a stream reads the caller at its end, for the producer" {
  let reads : Ref[Int32] = { val: 0, }
  let context : InvocationContext = {
    cached: None,
    ended: false,
    cancel_signal: { requested: false, },
    owns_component_task: Some(() => true),
    read: () => {
      reads.val += 1
      Caller::anonymous()
    },
  }
  context.end(returned_stream=true)
  assert_eq(reads.val, 1)
  match context.caller_or_ended() {
    Ok(caller) => assert_eq(caller.original.kind(), PrincipalKind::Anonymous)
    Err(message) => fail(message)
  }
  assert_eq(reads.val, 1)
}

///|
test "owned background work can spawn a child after task return" {
  let (wake, release) = @async_core.Future::new()
  let events : Array[String] = []
  let mut callback = @async_core.with_waitableset(async fn() {
    @async_core.with_task_group(async fn(_group) {
      let context = {
        ..InvocationContext::current(),
        cached: Some(Caller::anonymous()),
      }
      context.spawn(async fn() {
        wake.get()
        context.spawn(async fn() { events.push("child") })
        events.push("parent")
      })
      context.end()
      events.push("result")
      @async_core.task_returned()
    })
  })
  for _ in 0..<20 {
    if events == ["result"] || callback == 0 {
      break
    }
    callback = @async_core.cb(0, 0, 0)
  }
  assert_eq(events, ["result"])
  assert_true(callback != 0)
  ignore(release.complete(()))
  for _ in 0..<20 {
    if callback == 0 {
      break
    }
    callback = @async_core.cb(0, 0, 0)
  }
  assert_eq(callback, 0)
  assert_eq(events, ["result", "parent", "child"])
}

///|
test "a retired context refuses spawn from another component task without reading the caller" {
  let reads : Ref[Int32] = { val: 0, }
  let context : Ref[InvocationContext?] = { val: None, }
  let mut callback = @async_core.with_waitableset(async fn() {
    @async_core.with_task_group(async fn(_group) {
      let ctx = InvocationContext::current()
      context.val = Some({
        ..ctx,
        read: () => {
          reads.val += 1
          Caller::anonymous()
        },
      })
      @async_core.task_returned()
    })
  })
  for _ in 0..<20 {
    if callback == 0 {
      break
    }
    callback = @async_core.cb(0, 0, 0)
  }
  assert_eq(callback, 0)
  let ctx = context.val.unwrap()
  callback = @async_core.with_waitableset(async fn() {
    @async_core.with_task_group(async fn(_group) {
      let other = {
        ..InvocationContext::current(),
        cached: Some(Caller::anonymous()),
      }
      other.spawn(async fn() {  })
      match ctx.caller_or_ended() {
        Err(message) =>
          assert_eq(
            message, "caller read requires this InvocationContext's component task",
          )
        Ok(_) => fail("a foreign task accepted a first caller read")
      }
      try ctx.spawn(async fn() { fail("retired work must not run") }) catch {
        SpawnError(_) => ()
      } noraise {
        _ => fail("another component task accepted the retired context")
      }
      @async_core.task_returned()
    })
  })
  for _ in 0..<20 {
    if callback == 0 {
      break
    }
    callback = @async_core.cb(0, 0, 0)
  }
  assert_eq(callback, 0)
  assert_eq(reads.val, 0)
}

///|
test "panic an owned callback error after task return is visible" {
  let (wake, release) = @async_core.Future::new()
  let mut callback = @async_core.with_waitableset(async fn() {
    @async_core.with_task_group(async fn(_group) {
      let context = {
        ..InvocationContext::current(),
        cached: Some(Caller::anonymous()),
      }
      context.spawn(async fn() {
        wake.get()
        fail("background failure")
      })
      context.end()
      @async_core.task_returned()
    })
  })
  ignore(release.complete(()))
  for _ in 0..<20 {
    if callback == 0 {
      break
    }
    callback = @async_core.cb(0, 0, 0)
  }
}

///|
test "a result holds a stream only when it has a stream node" {
  let plain : @types.SchemaValueTree = {
    value_nodes: [StringValue("x")],
    root: 0,
  }
  assert_false(holds_stream(plain))
}

///|
test "a context made from a caller never refuses" {
  let context = InvocationContext::anonymous()
  context.end()
  assert_eq(context.caller().original.kind(), PrincipalKind::Anonymous)
}

///|
#derive(ToJson, FromJson)
priv struct CreatorState {
  creator : PrincipalRef
  approvers : Array[PrincipalRef]
}

///|
test "a default snapshot saves and restores a PrincipalRef held in state" {
  let creator = PrincipalRef::new("https://login.example/", "Subject-1")
  let approver = PrincipalRef::new("https://other.example/", "Subject-2")
  let saved = ToJson::to_json(CreatorState::{ creator, approvers: [approver], }).stringify()
  assert_eq(
    saved, "{\"creator\":{\"issuer\":\"https://login.example/\",\"subject\":\"Subject-1\"},\"approvers\":[{\"issuer\":\"https://other.example/\",\"subject\":\"Subject-2\"}]}",
  )
  let restored : CreatorState = @json.from_json(@json.parse(saved))
  assert_true(restored.creator.equals(creator))
  assert_false(
    restored.creator.equals(
      PrincipalRef::new("https://login.example", "Subject-1"),
    ),
  )
  assert_false(
    restored.creator.equals(
      PrincipalRef::new("https://login.example/", "subject-1"),
    ),
  )
  assert_true(restored.approvers[0].equals(approver))
}

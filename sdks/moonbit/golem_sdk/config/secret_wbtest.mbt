///|
extern "wasm" fn reset_resource_drop_counts() = "golem:test" "reset-resource-drop-counts"

///|
extern "wasm" fn resource_drop_count(kind : Int32) -> Int32 = "golem:test" "resource-drop-count"

///|
test "opaque secret capability is borrowed and dropped without reveal" {
  reset_resource_drop_counts()
  let mut seen = 0
  @test_support.run_async(async fn() {
    seen = with_owned_handle(@types.Secret::Secret(77), fn(handle) {
      let @types.Secret::Secret(raw) = handle
      assert_eq(resource_drop_count(0), 0)
      raw
    })
  })
  assert_eq(seen, 77)
  assert_eq(resource_drop_count(0), 1)
}

///|
test "each signature form of a received secret reaches the host" {
  let key = @model.GuestSecretHandle::new(@types.Secret::Secret(77))
  let message = b"The quick brown fox jumps over the lazy dog"
  let sha256 = b"\xf7\xbc\x83\xf4\x30\x53\x84\x24\xb1\x32\x98\xe6\xaa\x6f\xb1\x43\xef\x4d\x59\xa1\x49\x46\x17\x59\x97\x47\x9d\xbc\x2d\x1a\x3c\xd8"
  let results : Array[Bool] = []
  @test_support.run_async(async fn() {
    for
      signature in [
        MacSignature::Hex(
          "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8",
        ),
        MacSignature::Base64("97yD9DBThCSxMpjmqm+xQ+9NWaFJRhdZl0edvC0aPNg="),
        MacSignature::Raw(sha256),
      ] {
      results.push(verify_mac(key, HMAC_SHA256, message, signature))
      results.push(verify_mac(key, HMAC_SHA1, message, signature))
    }
    results.push(
      verify_mac(
        key,
        HMAC_SHA1,
        message,
        Hex("de7c9b85b8b78aa6bc8a7a36f70a90701c9db4d9"),
      ),
    )
  })
  assert_eq(results, [true, false, true, false, true, false, true])
  assert_true(key.is_present())
}

///|
test "a refused or transferred key raises instead of returning a verdict" {
  let refused = @model.GuestSecretHandle::new(@types.Secret::Secret(78))
  let transferred = @model.GuestSecretHandle::new(@types.Secret::Secret(77))
  ignore(transferred.take())
  let errors : Array[String] = []
  @test_support.run_async(async fn() {
    for key in [refused, transferred] {
      let valid = verify_mac(key, HMAC_SHA256, b"", Raw(b"")) catch {
        error => {
          errors.push(repr(error))
          continue
        }
      }
      errors.push("returned \{valid}")
    }
  })
  assert_eq(errors, [
    "InvalidInput(\"secret verify-mac failed: EgressAuth(HoldDenied)\")", "InvalidInput(\"secret handle has already been transferred and can no longer verify a signature\")",
  ])
}

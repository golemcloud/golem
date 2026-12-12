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

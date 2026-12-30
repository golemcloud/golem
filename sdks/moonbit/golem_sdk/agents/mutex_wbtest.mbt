///|
test "Mutex stays held across an await" {
  @test_support.run_async(async fn() {
    let mutex = Mutex()
    let order : Array[String] = []
    let (entered, enter) = @async-core.Future::new()
    let (release, release_lock) = @async-core.Future::new()
    let (attempted, attempt) = @async-core.Future::new()
    @async-core.with_task_group(async fn(group) {
      group.spawn_bg(async fn() {
        mutex.acquire()
        defer mutex.release()
        order.push("A enters")
        ignore(enter.complete(()))
        release.get()
        order.push("A exits")
      })
      entered.get()
      group.spawn_bg(async fn() {
        ignore(attempt.complete(()))
        mutex.acquire()
        defer mutex.release()
        order.push("B enters")
        order.push("B exits")
      })
      attempted.get()
      assert_false(mutex.try_acquire())
      assert_eq(order, ["A enters"])
      ignore(release_lock.complete(()))
    })
    assert_eq(order, ["A enters", "A exits", "B enters", "B exits"])
  })
}

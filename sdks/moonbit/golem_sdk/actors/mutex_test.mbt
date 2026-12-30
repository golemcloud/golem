///|
test "actor and agent facades expose the same Mutex" {
  let mutex : @agents.Mutex = @actors.Mutex()
  assert_true(mutex.try_acquire())
  assert_false(mutex.try_acquire())
  mutex.release()
  assert_true(mutex.try_acquire())
  mutex.release()
}

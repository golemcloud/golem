///|
pub let handler : Ref[
  (async (@async-core.TaskGroup[Unit]) -> Result[@host.Snapshot, String])?,
] = Ref(None)

///|
pub async fn save(
  background_group : @async-core.TaskGroup[Unit],
) -> Result[@host.Snapshot, String] {
  match handler.val {
    Some(save) => save(background_group)
    None => Ok({ payload: [], mime_type: "application/octet-stream", })
  }
}

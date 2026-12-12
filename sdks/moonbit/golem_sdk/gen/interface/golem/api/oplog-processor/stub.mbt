///|
pub(all) struct Handlers {
  describe_installation_config : () -> InstallationConfigSchema
  process : async (
    AccountInfo,
    @types.AgentId,
    @host.AgentMetadata,
    UInt64,
    Array[@oplog.OplogEntry],
  ) -> Result[Unit, String]
}

///|
pub let handlers : Ref[Handlers?] = Ref(None)

///|
pub fn describe_installation_config() -> InstallationConfigSchema {
  match handlers.val {
    Some(h) => (h.describe_installation_config)()
    None => abort("oplog processor not registered")
  }
}

///|
#warnings("-result_error_return")
pub async fn process(
  account_info : AccountInfo,
  agent_id : @types.AgentId,
  metadata : @host.AgentMetadata,
  first_entry_index : UInt64,
  entries : Array[@oplog.OplogEntry],
  _background_group : @async-core.TaskGroup[Unit],
) -> Result[Unit, String] {
  match handlers.val {
    Some(h) =>
      (h.process)(account_info, agent_id, metadata, first_entry_index, entries)
    None => Err("oplog processor not registered")
  }
}

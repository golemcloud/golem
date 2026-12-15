///|
pub using @host {type AgentMetadata}

///|
pub using @oplog {type OplogEntry}

///|
/// The batch and source metadata captured by the host for one delivery.
pub struct Batch {
  account_id : @schema.Uuid
  agent_id : @schema.AgentId
  metadata : AgentMetadata
  first_entry_index : UInt64
  entries : Array[OplogEntry]
}

///|
/// Register the component's processor in `fn init`. The config tag describes
/// installation fields; read their values with `@config.load_config` inside
/// `process`, where the host selects the installation for this delivery.
pub fn[T : @config.WireConfigField] register(
  config : @schema.TypeTag[T],
  process : async (Batch) -> Result[Unit, String],
) -> Unit {
  guard @guest.handlers.val is None else {
    abort("oplog processor already registered")
  }
  @guest.handlers.val = Some({
    describe_installation_config: () => {
      installation_config_schema(config) catch {
        error => abort(repr(error))
      }
    },
    process: async fn(account, agent_id, metadata, first_entry_index, entries) {
      process({
        account_id: @schema.Uuid::from_wit(account.account_id.uuid),
        agent_id: @schema.AgentId::from_wit(agent_id),
        metadata,
        first_entry_index,
        entries,
      }) catch {
        error => Err(repr(error))
      }
    },
  })
}

///|
fn[T : @config.WireConfigField] installation_config_schema(
  tag : @schema.TypeTag[T],
) -> @guest.InstallationConfigSchema raise @common.AgentError {
  let encoder = @schema.WireTypeEncoder::new()
  let declarations = @config.append_wire_entries_with(encoder, tag, [])
  let fields : Array[@guest.InstallationConfigField] = []
  for field in declarations {
    guard field.source is @common.AgentConfigSource::LOCAL else {
      raise @common.AgentError::InvalidInput(
        "oplog processor installation config must be static: " +
        field.path.join("."),
      )
    }
    fields.push({
      path: field.path,
      value_type: field.value_type,
      default_value: field.default_value,
    })
  }
  let root = encoder.push(@types.RecordType([]))
  { schema: { type_nodes: encoder.nodes, defs: encoder.defs, root, }, fields, }
}

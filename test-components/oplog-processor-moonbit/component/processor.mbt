///|
#derive.config
priv struct ProcessorConfig {
  #derive.config(name="callback-url")
  callback_url : String
  #derive.config(default="{\"batchLimit\":10,\"labels\":[\"moonbit-default\"]}")
  settings : Settings
}

///|
#derive.golem_schema
#derive(ToJson)
struct Settings {
  batch_limit : UInt32
  labels : Array[String]
}

///|
fn init {
  let config : @schema.TypeTag[ProcessorConfig] = @schema.type_tag()
  @processor.register(config, process)
}

///|
async fn process(batch : @processor.Batch) -> Result[Unit, String] {
  let config : @config.Config[ProcessorConfig] = @config.load_config(
    @schema.type_tag(),
  )
  let invocations : Array[Json] = []
  for entry in batch.entries {
    if entry is AgentInvocationFinished({ method_name: Some(name), .. }) {
      invocations.push({ "fn_name": @json.ToJson::to_json(name) })
    }
  }
  let payload : Json = {
    "source_worker_id": @json.ToJson::to_json(batch.agent_id.to_string()),
    "account_id": @json.ToJson::to_json(batch.account_id.to_string()),
    "first_entry_index": @json.ToJson::to_json(batch.first_entry_index),
    "entry_count": @json.ToJson::to_json(batch.entries.length()),
    "invocations": @json.ToJson::to_json(invocations),
    "settings": @json.ToJson::to_json(config.value.settings),
  }
  post_callback(config.value.callback_url, payload)
}

///|
async fn post_callback(url : String, payload : Json) -> Result[Unit, String] {
  guard url is [.. "http://", .. address] &&
    address.split_once("/") is Some((authority, path)) else {
    return Err("expected an http callback URL with a path")
  }
  let headers = @http.Fields::fields()
  let media_type = b"application/json"
  let media_type = FixedArray::makei(media_type.length(), i => media_type[i])
  if headers.set("content-type", [media_type]) is Err(_) {
    headers.drop()
    return Err("invalid callback headers")
  }
  let bytes = @utf8.encode(payload.stringify())
  let body = @asyncCore.Stream::produce(async fn(sink) {
    ignore(sink.write_all_bytes(bytes[:]))
  })
  let (request, transmitted) = @http.Request::new(
    headers,
    Some(body),
    @asyncCore.Future::ready(Ok(None)),
    None,
  )
  guard request.set_method(@http.Method::Post) is Ok(_) &&
    request.set_scheme(Some(@http.Scheme::Http)) is Ok(_) &&
    request.set_authority(Some(authority.to_owned())) is Ok(_) &&
    request.set_path_with_query(Some("/" + path.to_owned())) is Ok(_) else {
    request.drop()
    transmitted.drop()
    return Err("invalid callback request")
  }
  match @http.send(request) {
    Ok(response) => {
      let status = response.get_status_code()
      response.drop()
      guard status >= 200U && status < 300U else {
        transmitted.drop()
        return Err("callback returned \{status}")
      }
      match transmitted.get() {
        Ok(_) => Ok(())
        Err(error) => Err("callback body failed: " + repr(error))
      }
    }
    Err(error) => {
      transmitted.drop()
      Err("callback failed: " + repr(error))
    }
  }
}

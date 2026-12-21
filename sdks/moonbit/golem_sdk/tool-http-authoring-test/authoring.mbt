///|
#derive.tool("report")
#derive.mount("/reports")
#warnings("-struct_never_constructed")
struct Report {}

///|
#derive.endpoint(post="/generate")
#derive.prompt_hint("Generate a \"report\".\nUse a narrow scope. ")
pub fn Report::generate() -> Unit {
  ()
}

///|
#derive.endpoint(get="/status/{id}")
pub fn Report::status(id : String) -> String {
  id
}

///|
#derive.command(subtree="Administration")
#derive.endpoint(prefix="/admin")
pub fn Report::admin() -> Unit {
  ()
}

///|
#derive.tool("administration")
#derive.mount("/discarded")
#warnings("-struct_never_constructed")
struct Administration {}

///|
#derive.endpoint(prefix="/own")
#derive.prompt_hint("")
pub fn Administration::administration() -> Unit {
  ()
}

///|
#derive.endpoint(delete="/purge/{id}")
#derive.prompt_hint("Purge only the selected record.")
pub fn Administration::purge(id : String) -> String {
  id
}

///|
#derive.tool("retained")
#derive.mount("/retained")
#warnings("-struct_never_constructed")
struct Retained {}

///|
#derive.command(subtree="Administration")
pub fn Retained::administration() -> Unit {
  ()
}

///|
#derive.tool("http-options")
#derive.mount("/options")
#warnings("-struct_never_constructed")
struct HttpOptions {}

///|
#derive.endpoint(post="/run?format={format}", mode="durableStreams", route_id="custom")
#derive.endpoint_header("X-Token", "token")
#derive.endpoint_response_header("X-Result", "ready")
#derive.durable_stream_slot(input="stdin", name="upload", content_type="text/plain")
#derive.durable_stream_slot(output="stdout", name="download", content_type="text/csv")
#derive.durable_streams(max_concurrent_readers_per_stream="7", max_append_requests_per_second_per_stream="11")
pub fn HttpOptions::run(format : String, token : String) -> String {
  format + token
}

///|
#derive.tool("env-hints")
#warnings("-struct_never_constructed")
struct EnvHints {}

///|
#derive.prompt_hint("Root hint")
#derive.arg("global_option", scope="global", env="GLOBAL_OPTION")
#derive.arg("global_flag", scope="global", env="GLOBAL_FLAG")
pub fn EnvHints::env_hints(global_option : String, global_flag : Bool) -> Unit {
  ignore(global_option)
  ignore(global_flag)
}

///|
#derive.arg("scalar", scope="option", env="SCALAR")
#derive.arg("repeated", scope="option", env="REPEATED")
#derive.arg("mapping", scope="option", env="MAPPING")
#derive.arg("flag", env="FLAG")
#derive.arg("count", kind="count-flag", env="COUNT")
pub fn EnvHints::run(
  scalar : String?,
  repeated : Array[String],
  mapping : Map[String, String],
  flag : Bool,
  count : UInt32,
) -> Unit {
  ignore(scalar)
  ignore(repeated)
  ignore(mapping)
  ignore(flag)
  ignore(count)
}

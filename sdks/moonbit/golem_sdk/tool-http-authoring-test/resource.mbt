///|
#derive.tool("resources")
#warnings("-struct_never_constructed")
struct Resources {}

///|
enum ResourceError {
  #derive.error(kind="runtime-error")
  ReportMissing
  #derive.error(kind="runtime-error")
  Unavailable
}

///|
pub fn Resources::ordinary() -> String {
  "ordinary"
}

///|
#derive.resource(payload="stdout", not_found="report-missing")
pub fn Resources::download(
  stdout : @tool.ProviderOutput,
) -> Result[String, ResourceError] {
  ignore(stdout)
  Ok("downloaded")
}

///|
#derive.resource(payload="result", not_found="unavailable")
pub fn Resources::structured(
  stdout : @tool.ProviderOutput,
) -> Result[String, ResourceError] {
  ignore(stdout)
  Ok("structured")
}

///|
#derive.resource(payload="result")
pub fn Resources::status() -> String {
  "ready"
}

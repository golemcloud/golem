///|
#derive.config
pub(all) struct MacVerifierConfig {
  secret : @config.Secret[String]
}

///|
/// Checks webhook signatures with a configured key.
#derive.agent
struct MacVerifierAgent {
  config : @config.Config[MacVerifierConfig]
}

///|
fn MacVerifierAgent::new(
  _name : String,
  config : @config.Config[MacVerifierConfig],
) -> MacVerifierAgent {
  { config, }
}

///|
/// Checks the hexadecimal HMAC-SHA256 signature of `message` with the configured
/// key.
pub async fn MacVerifierAgent::verify(
  self : Self,
  message : String,
  signature : String,
) -> Bool {
  self.config.value.secret.verify_mac(
    HMAC_SHA256,
    @utf8.encode(message),
    Hex(signature),
  )
}

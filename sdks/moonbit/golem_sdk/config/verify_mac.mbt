///|
/// The algorithm of a message authentication code.
pub using @verify-mac {type MacAlgorithm}

///|
/// A signature as the sender encoded it.
#derive(Debug, Eq)
pub(all) enum MacSignature {
  /// Hexadecimal text, in upper or lower case.
  Hex(String)
  /// Standard base64 text with padding.
  Base64(String)
  /// The raw MAC bytes.
  Raw(Bytes)
}

///|
/// Checks the signature of `message` with the current value of this secret,
/// without exposing the key to the agent.
///
/// Returns `false` for a signature that does not match, does not decode, or has
/// another length. The agent needs `hold` on the secret, and does not need
/// `reveal`.
pub async fn[T : @schema.WireSchema] Secret::verify_mac(
  self : Secret[T],
  algorithm : MacAlgorithm,
  message : Bytes,
  signature : MacSignature,
) -> Bool {
  self.with_handle(async fn(handle) {
    verify_mac_with(handle, algorithm, message, signature)
  })
}

///|
/// Checks the signature of `message` with the current value of a received
/// secret, as `Secret::verify_mac` does. The handle stays with the caller, who
/// must not transfer it before the call returns.
pub async fn verify_mac(
  key : @model.GuestSecretHandle,
  algorithm : MacAlgorithm,
  message : Bytes,
  signature : MacSignature,
) -> Bool {
  match key.with_handle(handle => handle) {
    Some(handle) => verify_mac_with(handle, algorithm, message, signature)
    None =>
      raise @types.AgentError::InvalidInput(
        "secret handle has already been transferred and can no longer verify a signature",
      )
  }
}

///|
async fn verify_mac_with(
  key : @types.Secret,
  algorithm : MacAlgorithm,
  message : Bytes,
  signature : MacSignature,
) -> Bool {
  let (bytes, encoding) = match signature {
    Hex(text) => (@utf8.encode(text), Some(@verify-mac.SignatureEncoding::HEX))
    Base64(text) =>
      (@utf8.encode(text), Some(@verify-mac.SignatureEncoding::BASE64))
    Raw(bytes) => (bytes, None)
  }
  match
    @verify-mac.verify_mac(
      key,
      algorithm,
      message.to_fixedarray(),
      bytes.to_fixedarray(),
      encoding,
    ) {
    Ok(valid) => valid
    Err(error) =>
      raise @types.AgentError::InvalidInput(
        "secret verify-mac failed: \{Repr(error)}",
      )
  }
}

/**
 * Verifies message authentication codes, such as webhook signatures, without
 * exposing the key to the guest.
 */
declare module 'golem:secrets/verify-mac@0.1.0' {
  import * as golemCore200Types from 'golem:core/types@2.0.0';
  import * as golemSecrets010Types from 'golem:secrets/types@0.1.0';
  /**
   * Requires hold permission, and uses the current revision of the key. A
   * string key is used as its UTF-8 bytes, and a binary or `list<u8>` key as
   * its raw bytes. A key that is empty or has another type is `unavailable`.
   * Without an encoding, `signature` is the raw MAC. The result is `false`
   * when the signature does not match, does not decode, or does not have the
   * exact length of the MAC. The computed MAC is never returned.
   * @throws SecretError
   */
  export function verifyMac(key: Secret, algorithm: MacAlgorithm, message: Uint8Array, signature: Uint8Array, encoding: SignatureEncoding | undefined): Promise<boolean>;
  export type SecretError = golemSecrets010Types.SecretError;
  export type Secret = golemCore200Types.Secret;
  export type MacAlgorithm = "hmac-sha1" | "hmac-sha256";
  export type SignatureEncoding = "hex" | "base64";
  export type Result<T, E> = { tag: 'ok', val: T } | { tag: 'err', val: E };
}

/**
 * Creates an opaque stand-in without exposing secret material to the guest.
 */
declare module 'golem:secrets/disguise@0.1.0' {
  import * as golemCore200Types from 'golem:core/types@2.0.0';
  import * as golemSecrets010Types from 'golem:secrets/types@0.1.0';
  /**
   * Requires hold permission. The same secret and holder reuse one stand-in,
   * including after recovery. A stand-in carries no authority: each egress
   * operation checks the holder's current permission again.
   * @throws SecretError
   */
  export function disguise(s: Secret): Promise<string>;
  export type SecretError = golemSecrets010Types.SecretError;
  export type Secret = golemCore200Types.Secret;
  export type Result<T, E> = { tag: 'ok', val: T } | { tag: 'err', val: E };
}

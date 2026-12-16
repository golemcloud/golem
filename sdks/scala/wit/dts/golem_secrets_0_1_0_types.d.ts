/**
 * The secret resource, plus the metadata records other interfaces
 * reference. Components that only need to *receive and pass*
 * secrets — most tools, audit middleware, MCP-import bridges —
 * import only this interface.
 */
declare module 'golem:secrets/types@0.1.0' {
  import * as golemCore200Types from 'golem:core/types@2.0.0';
  import * as wasiClocks030SystemClock from 'wasi:clocks/system-clock@0.3.0';
  /**
   * Stable opaque identifier. Equal identifiers name the same secret identity,
   * even after rotation; they do not imply equal material or revision.
   * Safe to log, oplog, and emit in traces.
   */
  export function id(s: Secret): SecretId;
  /**
   * Immutable metadata captured at resolve-time. Includes the config-key
   * path and resolution timestamp, but no selected revision or plaintext.
   */
  export function metadata(s: Secret): SecretMetadata;
  export type Datetime = wasiClocks030SystemClock.Instant;
  export type Secret = golemCore200Types.Secret;
  /**
   * The opaque handle to a sensitive value is defined in
   * `golem:core/types` so it can travel inside a `schema-value-tree` as an
   * unforgeable owned handle. This interface exposes only safe metadata
   * operations over that handle.
   * Resource handles are scoped to a component instance's
   * resource table. When a secret is passed across a component
   * boundary (e.g., agent → tool via `tool-rpc.invoke`'s
   * `value-tree`), the runtime issues a fresh handle in the
   * receiving instance's table that points at the same
   * host-side state. The wire form carries only the
   * `secret-id`, never plaintext.
   * Stable, opaque identifier scoped to the deployment.
   */
  export type SecretId = {
    bytes: Uint8Array;
  };
  /**
   * A secret-store-assigned, monotonic version identifier. The
   * secret-store backend defines the ordering and the format;
   * the type-tree treats it as opaque.
   */
  export type SecretVersion = {
    bytes: Uint8Array;
  };
  export type SecretMetadata = {
    /**
     * Config-key path the secret resolved from, when applicable.
     * `none` for secrets returned in tool-result position.
     */
    configKey?: string[];
    /**
     * `none` for current-revision handles. Each reveal or new stream
     * selects its own revision without changing the handle's metadata.
     */
    version?: SecretVersion;
    /** Time of resolution. */
    resolvedAt: Datetime;
    /**
     * The semantic category declared on the secret's schema type, when
     * known. Mirrors `secret-spec.category` in `golem:core/types`.
     */
    category?: string;
  };
  /**
   * The canonical kinds of authenticated egress refusal. WASI HTTP carries
   * these in `internal-error(some("golem-egress-auth: <kind>: <message>"))`.
   * The kind uses the exact spelling below. The message is nonempty and
   * contains only fixed text and bounded, value-free context.
   */
  export type EgressAuthKind = "destination" | "hold" | "network" | "deleted-revision" | "consent-pending" | "body-too-large" | "token-endpoint";
  /**
   * Bounded, value-free causes of a refused secret egress operation.
   */
  export type EgressAuthError =
  {
    tag: 'unsupported-invocation'
  } |
  {
    tag: 'unsupported-owner'
  } |
  {
    tag: 'invalid-handle'
  } |
  {
    tag: 'hold-denied'
  } |
  {
    tag: 'network-denied'
  } |
  {
    tag: 'unavailable'
  } |
  {
    tag: 'destination-rejected'
  } |
  {
    tag: 'stand-in-unavailable'
  } |
  {
    tag: 'canonical'
    val: EgressAuthKind
  };
  /**
   * Errors common to operations on secrets.
   */
  export type SecretError =
  /** Secret egress failed without exposing a value or a stand-in. */
  {
    tag: 'egress-auth'
    val: EgressAuthError
  } |
  /**
   * The secret was bound but its current resolution failed
   * (e.g., the secret-store entry was deleted between binding
   * and reveal, or the network to the store is partitioned).
   */
  {
    tag: 'unavailable'
    val: string
  } |
  /**
   * Internal runtime error (carries an opaque message; never
   * includes plaintext).
   */
  {
    tag: 'internal'
    val: string
  };
}

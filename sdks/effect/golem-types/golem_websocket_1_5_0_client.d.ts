declare module 'golem:websocket/client@1.5.0' {
  import * as golemSecrets010Types from 'golem:secrets/types@0.1.0';
  export class WebsocketConnection {
    /**
     * Connect to a WebSocket server at the given URL (ws:// or wss://)
     * Optional headers for auth, subprotocols, etc.
     * @throws Error
     */
    static connect(url: string, headers: [string, string][] | undefined, reconstructionPolicy: ReconstructionPolicy | undefined): Promise<WebsocketConnection>;
    /**
     * Send a message (text or binary)
     * @throws Error
     */
    send(message: Message): Promise<void>;
    /**
     * Receive the next message (blocks until available)
     * @throws Error
     */
    receive(): Promise<Message>;
    /**
     * Receive the next message with a timeout in milliseconds.
     * Returns none if the timeout expires before a message arrives.
     * @throws Error
     */
    receiveWithTimeout(timeoutMs: bigint): Promise<Message | undefined>;
    /**
     * Send a close frame with optional code and reason. A reconstructed handle
     * using report-connection-loss returns session-lost without reconnecting.
     * Dropping the resource releases it locally without opening a connection.
     * @throws Error
     */
    close(code: number | undefined, reason: string | undefined): Promise<void>;
  }
  export type EgressAuthKind = golemSecrets010Types.EgressAuthKind;
  export type ReconstructionPolicy = "reconnect-automatically" | "report-connection-loss";
  export type CloseInfo = {
    code: number;
    reason: string;
  };
  export type Error =
  {
    tag: 'connection-failure'
    val: string
  } |
  {
    tag: 'send-failure'
    val: string
  } |
  {
    tag: 'receive-failure'
    val: string
  } |
  {
    tag: 'protocol-error'
    val: string
  } |
  {
    tag: 'closed'
    val: CloseInfo | undefined
  } |
  {
    tag: 'other'
    val: string
  } |
  /**
   * The physical session did not survive runtime reconstruction.
   * An earlier send may still have reached the remote server.
   */
  {
    tag: 'session-lost'
  } |
  /** Authenticated egress was refused without exposing secret material. */
  {
    tag: 'egress-auth'
    val: EgressAuthKind
  };
  /**
   * A WebSocket message — text or binary
   */
  export type Message =
  {
    tag: 'text'
    val: string
  } |
  {
    tag: 'binary'
    val: Uint8Array
  };
  export type Result<T, E> = { tag: 'ok', val: T } | { tag: 'err', val: E };
}

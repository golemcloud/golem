// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

// Package websocket is a Go wrapper over Golem's durable WebSocket client
// (golem:websocket). Connect to a URL, then Send/Receive text or binary frames.
//
// Operations return an error (a receive timeout is reported as ok=false, not an
// error), because a caller can act on a dropped or refused connection. The connection is durable — sends/receives are journaled and replayed
// — and because they are remote side effects, using it inside a read-only method
// traps.
//
// Connect and the send operations have a Must variant that panics on error,
// failing the invocation.
package websocket

import (
	"fmt"
	"time"

	secrets "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_secrets_types"
	client "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_websocket_client"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// ── Messages ──────────────────────────────────────────────────────────────────

// Message is a WebSocket frame — either text or binary. Build one with
// [TextMessage] or [BinaryMessage].
type Message struct {
	binary bool
	text   string
	data   []byte
}

// TextMessage builds a text frame.
func TextMessage(s string) Message { return Message{text: s} }

// BinaryMessage builds a binary frame.
func BinaryMessage(b []byte) Message { return Message{binary: true, data: b} }

// IsText reports whether the message is a text frame.
func (m Message) IsText() bool { return !m.binary }

// IsBinary reports whether the message is a binary frame.
func (m Message) IsBinary() bool { return m.binary }

// Text returns the text payload (empty for a binary frame).
func (m Message) Text() string { return m.text }

// Bytes returns the binary payload (nil for a text frame).
func (m Message) Bytes() []byte { return m.data }

func (m Message) toWit() client.Message {
	if m.binary {
		return client.MakeMessageBinary(m.data)
	}
	return client.MakeMessageText(m.text)
}

func messageFromWit(m client.Message) Message {
	if m.Tag() == client.MessageBinary {
		return Message{binary: true, data: m.Binary()}
	}
	return Message{text: m.Text()}
}

// ── Errors ────────────────────────────────────────────────────────────────────

// ErrorKind classifies a [Error].
type ErrorKind uint8

const (
	// ConnectionFailure means the connection could not be established or was lost.
	ConnectionFailure ErrorKind = iota
	// SendFailure means a message could not be sent.
	SendFailure
	// ReceiveFailure means a message could not be received.
	ReceiveFailure
	// ProtocolError means the peer violated the WebSocket protocol.
	ProtocolError
	// Closed means the peer closed the connection; CloseCode/CloseReason may carry
	// the close frame.
	Closed
	// Other is any error the host did not classify.
	Other
	// SessionLost means the session did not survive runtime reconstruction of a
	// connection opened with [ReportConnectionLoss]. An earlier send may still
	// have reached the peer.
	SessionLost
	// EgressAuth means authenticated egress was refused.
	EgressAuth
)

// EgressAuthKind is the value-free reason authenticated egress was refused.
type EgressAuthKind uint8

const (
	EgressAuthDestination     EgressAuthKind = EgressAuthKind(secrets.EgressAuthKindDestination)
	EgressAuthHold            EgressAuthKind = EgressAuthKind(secrets.EgressAuthKindHold)
	EgressAuthNetwork         EgressAuthKind = EgressAuthKind(secrets.EgressAuthKindNetwork)
	EgressAuthDeletedRevision EgressAuthKind = EgressAuthKind(secrets.EgressAuthKindDeletedRevision)
	EgressAuthConsentPending  EgressAuthKind = EgressAuthKind(secrets.EgressAuthKindConsentPending)
	EgressAuthBodyTooLarge    EgressAuthKind = EgressAuthKind(secrets.EgressAuthKindBodyTooLarge)
	EgressAuthTokenEndpoint   EgressAuthKind = EgressAuthKind(secrets.EgressAuthKindTokenEndpoint)
)

// Error is a WebSocket host error.
type Error struct {
	Kind        ErrorKind
	Message     string
	CloseCode   uint16
	CloseReason string
	// EgressAuthKind is meaningful only when Kind is EgressAuth.
	EgressAuthKind EgressAuthKind
}

func (e *Error) Error() string { return "golem/websocket: " + e.Message }

// IsClosed reports whether the error is a peer close.
func (e *Error) IsClosed() bool { return e.Kind == Closed }

func wsError(e client.Error) error {
	switch e.Tag() {
	case client.ErrorConnectionFailure:
		return &Error{Kind: ConnectionFailure, Message: e.ConnectionFailure()}
	case client.ErrorSendFailure:
		return &Error{Kind: SendFailure, Message: e.SendFailure()}
	case client.ErrorReceiveFailure:
		return &Error{Kind: ReceiveFailure, Message: e.ReceiveFailure()}
	case client.ErrorProtocolError:
		return &Error{Kind: ProtocolError, Message: e.ProtocolError()}
	case client.ErrorClosed:
		er := &Error{Kind: Closed, Message: "connection closed"}
		if ci := e.Closed(); ci.IsSome() {
			info := ci.Some()
			er.CloseCode = info.Code
			er.CloseReason = info.Reason
			er.Message = fmt.Sprintf("connection closed: code %d %q", info.Code, info.Reason)
		}
		return er
	case client.ErrorOther:
		return &Error{Kind: Other, Message: e.Other()}
	case client.ErrorSessionLost:
		return &Error{Kind: SessionLost, Message: "session lost"}
	case client.ErrorEgressAuth:
		return &Error{Kind: EgressAuth, Message: "authenticated egress refused", EgressAuthKind: EgressAuthKind(e.EgressAuth())}
	default:
		panic(fmt.Sprintf("golem/websocket: unhandled error case %d", e.Tag()))
	}
}

// ── Connection ────────────────────────────────────────────────────────────────

// ConnectOpt configures a [Connect] call.
type ConnectOpt func(*connectOpts)

type connectOpts struct {
	headers []witTypes.Tuple2[string, string]
	policy  witTypes.Option[client.ReconstructionPolicy]
}

// ReconstructionPolicy decides what a connection does after runtime
// reconstruction (suspension, restart or crash), when its physical session is gone.
type ReconstructionPolicy uint8

const (
	// ReconnectAutomatically opens a replacement connection on the first live
	// access. Choose it only when the peer accepts a new session in place of the
	// lost one.
	ReconnectAutomatically ReconstructionPolicy = ReconstructionPolicy(client.ReconstructionPolicyReconnectAutomatically)
	// ReportConnectionLoss makes the first live access return a [SessionLost]
	// error, and the connection stays lost. It is the host default, used when
	// [Connect] gets no [WithReconstructionPolicy] option.
	ReportConnectionLoss ReconstructionPolicy = ReconstructionPolicy(client.ReconstructionPolicyReportConnectionLoss)
)

// WithReconstructionPolicy sets the [ReconstructionPolicy] of the connection.
func WithReconstructionPolicy(p ReconstructionPolicy) ConnectOpt {
	return func(o *connectOpts) { o.policy = witTypes.Some(client.ReconstructionPolicy(p)) }
}

// WithHeader adds a request header to the connection handshake.
func WithHeader(key, value string) ConnectOpt {
	return func(o *connectOpts) {
		o.headers = append(o.headers, witTypes.Tuple2[string, string]{F0: key, F1: value})
	}
}

// Conn is an open WebSocket connection.
type Conn struct{ raw *client.WebsocketConnection }

// Connect opens a WebSocket connection to url.
func Connect(url string, opts ...ConnectOpt) (*Conn, error) {
	var o connectOpts
	for _, f := range opts {
		f(&o)
	}
	headers := witTypes.None[[]witTypes.Tuple2[string, string]]()
	if len(o.headers) > 0 {
		headers = witTypes.Some(o.headers)
	}
	r := client.WebsocketConnectionConnect(url, headers, o.policy)
	if r.IsErr() {
		return nil, wsError(r.Err())
	}
	return &Conn{raw: r.Ok()}, nil
}

// MustConnect is [Connect] that panics on error.
func MustConnect(url string, opts ...ConnectOpt) *Conn {
	c, err := Connect(url, opts...)
	if err != nil {
		panic(err)
	}
	return c
}

// Send sends a frame.
func (c *Conn) Send(m Message) error {
	if r := c.raw.Send(m.toWit()); r.IsErr() {
		return wsError(r.Err())
	}
	return nil
}

// SendText sends a text frame.
func (c *Conn) SendText(s string) error { return c.Send(TextMessage(s)) }

// SendBinary sends a binary frame.
func (c *Conn) SendBinary(b []byte) error { return c.Send(BinaryMessage(b)) }

// MustSend is [Conn.Send] that panics on error.
func (c *Conn) MustSend(m Message) {
	if err := c.Send(m); err != nil {
		panic(err)
	}
}

// MustSendText is [Conn.SendText] that panics on error.
func (c *Conn) MustSendText(s string) { c.MustSend(TextMessage(s)) }

// MustSendBinary is [Conn.SendBinary] that panics on error.
func (c *Conn) MustSendBinary(b []byte) { c.MustSend(BinaryMessage(b)) }

// Receive blocks until a frame arrives (durably suspending the invocation).
func (c *Conn) Receive() (Message, error) {
	r := c.raw.Receive()
	if r.IsErr() {
		return Message{}, wsError(r.Err())
	}
	return messageFromWit(r.Ok()), nil
}

// ReceiveWithTimeout waits up to d for a frame. ok is false (nil error) if the
// wait times out. A d of zero or less does not wait.
func (c *Conn) ReceiveWithTimeout(d time.Duration) (msg Message, ok bool, err error) {
	r := c.raw.ReceiveWithTimeout(timeoutMillis(d))
	if r.IsErr() {
		return Message{}, false, wsError(r.Err())
	}
	opt := r.Ok()
	if opt.IsNone() {
		return Message{}, false, nil
	}
	return messageFromWit(opt.Some()), true, nil
}

// Close sends a close frame without a code or reason, and releases the
// connection's host resource; do not use the connection after it.
//
//	defer conn.Close()
func (c *Conn) Close() error {
	return c.close(witTypes.None[uint16](), witTypes.None[string]())
}

// CloseWith sends a close frame with the given code and reason (an empty reason
// is sent as none), and releases the connection's host resource.
func (c *Conn) CloseWith(code uint16, reason string) error {
	r := witTypes.None[string]()
	if reason != "" {
		r = witTypes.Some(reason)
	}
	return c.close(witTypes.Some(code), r)
}

func (c *Conn) close(code witTypes.Option[uint16], reason witTypes.Option[string]) error {
	if c.raw == nil {
		return nil
	}
	defer func() {
		c.raw.Drop()
		c.raw = nil
	}()
	if r := c.raw.Close(code, reason); r.IsErr() {
		return wsError(r.Err())
	}
	return nil
}

// timeoutMillis is d in whole milliseconds, with zero or less meaning no wait
// rather than a negative count wrapping to an endless one.
func timeoutMillis(d time.Duration) uint64 {
	if d <= 0 {
		return 0
	}
	return uint64(d.Milliseconds())
}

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

package values

// WebSocketMessage is a WebSocket message: either text or binary. Build one
// with [TextMessage] or [BinaryMessage]. The zero value is an empty text
// message.
type WebSocketMessage struct {
	binary bool
	text   string
	data   []byte
}

// TextMessage builds a text message.
func TextMessage(s string) WebSocketMessage { return WebSocketMessage{text: s} }

// BinaryMessage builds a binary message.
func BinaryMessage(b []byte) WebSocketMessage { return WebSocketMessage{binary: true, data: b} }

// IsText reports whether the message is a text message.
func (m WebSocketMessage) IsText() bool { return !m.binary }

// IsBinary reports whether the message is a binary message.
func (m WebSocketMessage) IsBinary() bool { return m.binary }

// Text returns the text payload (empty for a binary message).
func (m WebSocketMessage) Text() string { return m.text }

// Bytes returns the binary payload (nil for a text message).
func (m WebSocketMessage) Bytes() []byte { return m.data }

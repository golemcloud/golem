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

import "encoding/json"

// The standard multimodal value and the task update.
//
// Multimodal is the value that A2A, MCP and the other Golem protocols share,
// and the only input an A2A handler accepts. Its parts are text, binary data
// (inline, or referred to by URL) and JSON data, each with an optional media
// type, file name and metadata.

// PartAnnotations holds the optional fields every part carries. An empty
// MediaType or Filename is absent; a nil Metadata is absent, and an empty
// non-nil one is present and empty.
type PartAnnotations struct {
	MediaType string
	Filename  string
	Metadata  map[string]json.RawMessage
}

// Part is one part of a [Multimodal] value: a [TextPart], a [BinaryPart] or a
// [DataPart].
type Part interface {
	isPart()
	// Annotations returns the part's optional fields.
	Annotations() PartAnnotations
}

// TextPart is a text part.
type TextPart struct {
	Text string
	PartAnnotations
}

// BinaryPart is binary data carried inline, or referred to by URL. A non-empty
// URL is the reference; otherwise Data is the content.
type BinaryPart struct {
	Data []byte
	URL  string
	PartAnnotations
}

// DataPart is a JSON data part.
type DataPart struct {
	Data json.RawMessage
	PartAnnotations
}

func (TextPart) isPart()   {}
func (BinaryPart) isPart() {}
func (DataPart) isPart()   {}

// Annotations returns the annotations themselves; every part embeds them.
func (a PartAnnotations) Annotations() PartAnnotations { return a }

// Multimodal is the standard multimodal value: a list of parts.
type Multimodal []Part

// TaskUpdate is a progress or artifact update that an A2A handler streams: a
// [ProgressUpdate] or an [ArtifactUpdate].
type TaskUpdate interface{ isTaskUpdate() }

// ProgressUpdate reports the progress of a task.
type ProgressUpdate struct{ Parts Multimodal }

// ArtifactUpdate adds parts to the artifact ID. Append adds them to the parts
// sent before; Last marks the artifact's final update.
type ArtifactUpdate struct {
	ID     string
	Parts  Multimodal
	Append bool
	Last   bool
}

func (ProgressUpdate) isTaskUpdate() {}
func (ArtifactUpdate) isTaskUpdate() {}

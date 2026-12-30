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

package golem

import (
	"fmt"
	"strings"

	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
)

// ToolErrorKind classifies a [ToolError] by the host's tool-error cases.
type ToolErrorKind uint8

const (
	// ToolInvalidToolName means no tool of that name is reachable.
	ToolInvalidToolName ToolErrorKind = iota
	// ToolInvalidCommandPath means the command path does not exist.
	ToolInvalidCommandPath
	// ToolInvalidInput means the tool rejected the input.
	ToolInvalidInput
	// ToolConstraintViolation means the input broke a command constraint.
	ToolConstraintViolation
	// ToolInvalidResult means the result does not match its declared schema.
	ToolInvalidResult
	// ToolCancelled means the tool stopped because its invocation was cancelled.
	ToolCancelled
	// ToolCustomError means the tool returned a declared error case.
	ToolCustomError
)

// ToolError preserves a remote tool failure when the optional tool package is
// not imported. Importing that package supplies its richer CallError instead.
type ToolError struct {
	Kind        ToolErrorKind
	Message     string
	CommandPath []string
	ErrorName   string
	payload     TypedValue
}

func (e *ToolError) Error() string {
	switch e.Kind {
	case ToolInvalidToolName:
		return "invalid tool name: " + e.Message
	case ToolInvalidCommandPath:
		return "invalid command path: " + strings.Join(e.CommandPath, ".")
	case ToolInvalidInput:
		return "invalid input: " + e.Message
	case ToolConstraintViolation:
		return "constraint violation: " + e.Message
	case ToolInvalidResult:
		return "invalid result: " + e.Message
	case ToolCancelled:
		return "cancelled"
	case ToolCustomError:
		return "custom error: " + e.ErrorName
	default:
		return e.Message
	}
}

// Payload returns the custom error's owned typed payload. Read it with JSON or
// [DecodeTypedValue]. A successful decode moves permission cards out of the
// payload, including copies of it; a failed decode leaves them in place.
func (e *ToolError) Payload() TypedValue { return e.payload }

func toolErrorToGo(e types.ToolError) *ToolError {
	out := &ToolError{}
	switch e.Tag() {
	case types.ToolErrorInvalidToolName:
		out.Kind, out.Message = ToolInvalidToolName, e.InvalidToolName()
	case types.ToolErrorInvalidCommandPath:
		out.Kind, out.CommandPath = ToolInvalidCommandPath, e.InvalidCommandPath()
	case types.ToolErrorInvalidInput:
		out.Kind, out.Message = ToolInvalidInput, e.InvalidInput()
	case types.ToolErrorConstraintViolation:
		out.Kind, out.Message = ToolConstraintViolation, e.ConstraintViolation()
	case types.ToolErrorInvalidResult:
		out.Kind, out.Message = ToolInvalidResult, e.InvalidResult()
	case types.ToolErrorCancelled:
		out.Kind = ToolCancelled
	case types.ToolErrorCustomError:
		custom := e.CustomError()
		out.Kind, out.ErrorName, out.payload = ToolCustomError, custom.Name, TypedValue{wit: custom.Payload}
	default:
		panic(fmt.Sprintf("golem: unhandled tool-error case %d", e.Tag()))
	}
	return out
}

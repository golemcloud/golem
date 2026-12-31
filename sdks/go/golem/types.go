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
	"errors"
	"fmt"
	"reflect"

	"github.com/golemcloud/golem/sdks/go/core/values"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
)

// The Go vocabulary for schema values.
//
// The types themselves live in the shared core module, so an agent and an
// external client generated from the same schema get the same Go types and a
// program can hold one domain package for both sides. These are aliases, not
// wrappers: golem.Option[T] *is* values.Option[T].
//
// Go has no alias for a function, so the constructors forward instead. They are
// one line each and exist only so golem.Some reads the way golem.Option does.

// Option is an explicit optional value. See [values.Option].
type Option[T any] = values.Option[T]

// Some returns an Option holding v.
func Some[T any](v T) Option[T] { return values.Some(v) }

// None returns an empty Option.
func None[T any]() Option[T] { return values.None[T]() }

// Result is a value that is either a success or a typed failure. See
// [values.Result].
type Result[Ok any, Err any] = values.Result[Ok, Err]

// ResultError wraps a typed Result error so it satisfies Go's error interface.
type ResultError[E any] = values.ResultError[E]

// Ok returns a successful Result. Both type parameters are explicit because
// neither can be inferred from the argument alone:
//
//	golem.Ok[Money, string](m)
func Ok[O any, E any](v O) Result[O, E] { return values.Ok[O, E](v) }

// Err returns a failed Result.
func Err[O any, E any](e E) Result[O, E] { return values.Err[O, E](e) }

// Char is a single Unicode code point, lowering to the WIT char type.
type Char = values.Char

// URL is a string constrained to a URL, lowering to the WIT url type.
type URL = values.URL

// Text is human-language prose, lowering to the WIT text type.
type Text = values.Text

// Binary is an opaque byte payload, lowering to the WIT binary type.
type Binary = values.Binary

// Path is a filesystem path exchanged with the host, lowering to the WIT path
// type.
type Path = values.Path

// QuantityUnit describes the unit constraints of a [Quantity]. See
// [values.QuantityUnit].
type QuantityUnit = values.QuantityUnit

// Quantity is a fixed-point measurement carrying its unit, lowering to the WIT
// quantity type. See [values.Quantity].
type Quantity[U QuantityUnit] = values.Quantity[U]

// Unstructured and multimodal content; see the core values package.
type (
	Languages                       = values.Languages
	AnyLanguage                     = values.AnyLanguage
	UnstructuredText[L Languages]   = values.UnstructuredText[L]
	MimeTypes                       = values.MimeTypes
	AnyMimeType                     = values.AnyMimeType
	UnstructuredBinary[M MimeTypes] = values.UnstructuredBinary[M]
	Modality                        = values.Modality
	TextModality                    = values.TextModality
	BinaryModality                  = values.BinaryModality
	MultimodalOf[T any]             = values.MultimodalOf[T]
)

// The standard multimodal value and the task update of an A2A handler; see
// the core values package.
type (
	Multimodal      = values.Multimodal
	Part            = values.Part
	PartAnnotations = values.PartAnnotations
	TextPart        = values.TextPart
	BinaryPart      = values.BinaryPart
	DataPart        = values.DataPart
	TaskUpdate      = values.TaskUpdate
	ProgressUpdate  = values.ProgressUpdate
	ArtifactUpdate  = values.ArtifactUpdate
)

// WebSocketMessage is a text or binary WebSocket message; see the core values
// package. On a webSocket route, each item of a stream of it is one message of
// the connection when it is the only item stream in its direction. With several,
// each message is the JSON envelope {"stream": name, "item": value}.
type WebSocketMessage = values.WebSocketMessage

// Secret is a handle to a secret, obtained from the agent's config ([Context.Config] /
// [InitContext.Config]) or received as a field of a method's input or output.
// It lowers to the WIT secret type. [Secret.Get] reads the plaintext from the
// host — for a config secret, the CURRENT value on each call, so a rotated value
// is observed; the payload stays redacted in logs. A Secret cannot be
// constructed from a plaintext.
//
// Sending a Secret to another agent hands it a secret handle: a config secret
// can be sent again, while a received one moves, and the copy that was sent is
// unusable afterwards ([ErrSecretMoved]).
type Secret[T any] struct {
	// read fetches the plaintext from the host, and take hands a secret handle
	// on. Config materialization (secretBindPath) or decoding installs them; a
	// zero-value Secret has neither.
	read   func() (T, error)
	take   func() (*types.Secret, func(), error)
	borrow func() (*types.Secret, func(), error)
	// path names a config secret in errors; a received secret has none.
	path []string
}

// ErrSecretMoved reports a received secret used after it was handed on.
var ErrSecretMoved = errors.New("golem: the secret was moved to another agent")

// ErrSecretBorrowed reports a transfer while a host call borrows the secret.
var ErrSecretBorrowed = errors.New("golem: the secret has a pending host call")

// Get reads the secret's current plaintext from the host and returns it.
// Because it re-reads on every call, a rotated secret is observed rather than a
// stale snapshot. A secret that is unavailable, whose version is gone, or that
// was moved ([ErrSecretMoved]) is returned as an error. Must be called inside an
// invocation (it calls the host).
func (s Secret[T]) Get() (T, error) {
	if s.read == nil {
		// Only reachable for a zero-value Secret — one never obtained from config
		// (e.g. `var s Secret[string]`). That is a programming mistake, not an
		// operational state; Go cannot forbid the zero value of an exported struct,
		// so this guard turns the otherwise-cryptic nil-closure panic into a clear
		// message.
		panic(fmt.Errorf("golem: Secret has no source; obtain it from the agent's config"))
	}
	return s.read()
}

// MustGet is [Secret.Get] that panics if the read fails.
func (s Secret[T]) MustGet() T {
	v, err := s.Get()
	if err != nil {
		panic(err)
	}
	return v
}

// String keeps secrets out of logs and error messages formatted with %v or %s.
func (s Secret[T]) String() string { return "golem.Secret(redacted)" }

// GoString does the same for %#v.
func (s Secret[T]) GoString() string { return "golem.Secret(redacted)" }

// secretish identifies a Secret[T] by its inner type — used for config-leaf
// detection ([isSecretType]) and for building the secret(inner) schema node.
type secretish interface{ secretElem() reflect.Type }

// secretBinder installs the live-read closure during config materialization. It
// is driven by reflection ([readSecretLeaf]) because the inner T is not
// statically known there.
type secretBinder interface{ secretBindPath(path []string) }

// secretTaker and secretAdopter move a secret handle across the codec, which
// does not know the inner type.
type secretTaker interface {
	secretTake() (*types.Secret, func(), error)
}

type secretAdopter interface{ secretAdopt(h *types.Secret) }

func (s Secret[T]) secretElem() reflect.Type { return reflect.TypeFor[T]() }

func (s Secret[T]) secretTake() (*types.Secret, func(), error) {
	if s.take == nil {
		return nil, nil, fmt.Errorf("golem: Secret has no source; obtain it from the agent's config")
	}
	return s.take()
}

// ---------------------------------------------------------------------------
// (value, error) bridges
// ---------------------------------------------------------------------------

// Must adapts an ordinary Go (value, error) call into the panic-as-failure
// model: it returns the value, or panics if err is non-nil. Go's multi-value
// passing lets a call be dropped straight in:
//
//	n := golem.Must(strconv.Atoi(ctx.State.raw))
//
// Use it for failures that should abort the invocation. For an expected outcome
// the caller should inspect, produce a [Result] instead (see [ResultOf]).
func Must[T any](v T, err error) T {
	if err != nil {
		panic(err)
	}
	return v
}

// ResultOf turns a Go (value, error) pair into a Result value, so a fallible
// call can be surfaced to the caller as data rather than aborting:
//
//	return golem.ResultOf(strconv.Atoi(s))   // Result[int, string]
//
// The error becomes the Err arm as its message string (Go's error is an
// interface with no wire schema; the string is what crosses the boundary).
func ResultOf[T any](v T, err error) Result[T, string] {
	if err != nil {
		return Err[T, string](err.Error())
	}
	return Ok[T, string](v)
}

// Must2 is Must for the common (value, extra, error) shape — e.g. Go API
// clients that return (result, *http.Response, error). It returns the first two
// values, or panics if err is non-nil:
//
//	repo, _ := golem.Must2(gh.Repositories.Get(ctx, "owner", "name"))
func Must2[A any, B any](a A, b B, err error) (A, B) {
	if err != nil {
		panic(err)
	}
	return a, b
}

// Must0 is Must for a call that returns only an error: it panics if err is
// non-nil and otherwise does nothing. Use it to abort the invocation on a
// fallible, side-effecting call that yields no value:
//
//	golem.Must0(bucket.Set(key, value))
func Must0(err error) {
	if err != nil {
		panic(err)
	}
}

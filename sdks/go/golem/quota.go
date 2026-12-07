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
	"math"
	"reflect"
	"sync"
	"time"

	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// Quota.
//
// A QuotaToken claims a share of a quota-limited resource (an LLM API's
// tokens, say) for this agent. Acquire one per resource, usually in the
// constructor, then reserve before each use and commit what was actually used:
//
//	tok := golem.NewQuotaToken("llm-tokens", 10_000)
//	r, err := tok.Reserve(500)
//	if err != nil { … } // only when the resource rejects instead of throttling
//	n := callModel()
//	r.Commit(n)
//
// When the resource throttles, Reserve waits (the agent may suspend) instead of
// failing. A token is affine: passing one to another agent — as a method
// argument or result — moves it, and this copy is unusable afterwards.

// ErrQuotaTokenMoved reports a quota token used after it was handed on.
var ErrQuotaTokenMoved = errors.New("golem: the quota token was moved to another agent")

// ErrQuotaTokenBorrowed reports an attempted transfer while a host call uses the token.
var ErrQuotaTokenBorrowed = errors.New("golem: the quota token has a pending host call")

// QuotaToken is a claim on a quota-limited resource. Copies share the claim.
type QuotaToken struct{ st *quotaTokenState }

type quotaTokenState struct {
	mu      sync.Mutex
	h       *types.QuotaToken
	borrows uint64
}

//nolint:unused // called from quota_wasm.go
func (t QuotaToken) borrow() (*types.QuotaToken, func()) {
	if t.st == nil {
		panic(ErrQuotaTokenMoved)
	}
	t.st.mu.Lock()
	defer t.st.mu.Unlock()
	if t.st.h == nil {
		panic(ErrQuotaTokenMoved)
	}
	t.st.borrows++
	return t.st.h, func() {
		t.st.mu.Lock()
		defer t.st.mu.Unlock()
		t.st.borrows--
	}
}

func (t QuotaToken) take() (*types.QuotaToken, error) {
	if t.st == nil {
		return nil, ErrQuotaTokenMoved
	}
	t.st.mu.Lock()
	defer t.st.mu.Unlock()
	if t.st.h == nil {
		return nil, ErrQuotaTokenMoved
	}
	if t.st.borrows != 0 {
		return nil, ErrQuotaTokenBorrowed
	}
	h := t.st.h
	t.st.h = nil
	return h, nil
}

// FailedReservation reports that the resource rejected a reservation.
type FailedReservation struct {
	// EstimatedWait is how long until the amount may be available, when the
	// resource knows.
	EstimatedWait Option[time.Duration]
}

func (e *FailedReservation) Error() string {
	if wait, ok := e.EstimatedWait.Get(); ok {
		return fmt.Sprintf("golem: quota reservation failed; retry in about %s", wait)
	}
	return "golem: quota reservation failed"
}

// Reservation is an amount reserved from a token, settled with Commit.
type Reservation struct {
	commit func(used uint64)
	done   bool
}

// Commit settles the reservation with the amount actually used, which may be
// less than or more than reserved. Committing twice does nothing.
func (r *Reservation) Commit(used uint64) {
	if r.done {
		return
	}
	r.done = true
	r.commit(used)
}

// WithReservation reserves amount, runs use and commits what it reports as
// used. The error is a [*FailedReservation] when the resource rejects the
// reservation.
func WithReservation[T any](t QuotaToken, amount uint64, use func(*Reservation) (used uint64, value T)) (T, error) {
	r, err := t.Reserve(amount)
	if err != nil {
		var zero T
		return zero, err
	}
	used, value := use(r)
	r.Commit(used)
	return value, nil
}

// quotaish recognises QuotaToken in the deriver.
type quotaish interface{ quotaToken() QuotaToken }

func (t QuotaToken) quotaToken() QuotaToken { return t }

// compileQuotaToken lowers QuotaToken to the WIT quota-token type. Encoding
// moves the token; decoding adopts the received one.
func compileQuotaToken(c *engine.Codec) {
	c.Body = func(*engine.GraphBuilder) types.SchemaTypeBody {
		return types.MakeSchemaTypeBodyQuotaTokenType(types.QuotaTokenSpec{ResourceName: witTypes.None[string]()})
	}
	c.Encode = func(b *engine.ValBuilder, v reflect.Value) int32 {
		t := v.Interface().(QuotaToken)
		h, err := t.take()
		if err != nil {
			panic(&engine.EncodeError{Msg: err.Error()})
		}
		b.Moved(func() {
			t.st.mu.Lock()
			defer t.st.mu.Unlock()
			t.st.h = h
		})
		return b.Push(types.MakeSchemaValueNodeQuotaTokenHandle(h))
	}
	c.Decode = func(d *engine.Decoder, dst reflect.Value, idx int32) error {
		n, err := d.Node(idx)
		if err != nil {
			return err
		}
		if n.Tag() != types.SchemaValueNodeQuotaTokenHandle {
			return fmt.Errorf("cannot decode value node (tag %d) into %s", n.Tag(), c.Typ)
		}
		dst.Set(reflect.ValueOf(QuotaToken{st: &quotaTokenState{h: n.QuotaTokenHandle()}}))
		return nil
	}
}

// durationFromNanos converts the host's nanosecond count, saturating at the
// largest Duration instead of wrapping to a negative one.
func durationFromNanos(n uint64) time.Duration {
	if n > math.MaxInt64 {
		return math.MaxInt64
	}
	return time.Duration(n)
}

// NewQuotaToken acquires a token for resourceName, declaring how much of it the
// agent expects to use; the runtime shares the resource among tokens in
// proportion to their expected use.
func NewQuotaToken(resourceName string, expectedUse uint64) QuotaToken {
	return hostNewQuotaToken(resourceName, expectedUse)
}

// Reserve reserves amount before using it. When the resource throttles, it
// waits until the amount is available; when the resource rejects instead, the
// error is a [*FailedReservation].
func (t QuotaToken) Reserve(amount uint64) (*Reservation, error) { return t.hostReserve(amount) }

// Split carves a child token off this one, with part of its expected use, for
// handing to another agent.
func (t QuotaToken) Split(childExpectedUse uint64) QuotaToken { return t.hostSplit(childExpectedUse) }

// Merge folds other, a token for the same resource, back into this one; other
// is unusable afterwards.
func (t QuotaToken) Merge(other QuotaToken) { t.hostMerge(other) }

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
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	"math"
	"reflect"
	"testing"
	"time"

	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
)

type BudgetIn struct {
	Name  string
	Token QuotaToken
}

// TestAQuotaTokenMovesWhenSent — a token travels as the quota-token type, and
// sending it moves it: the sender's copy is unusable, the receiver's adopts it.
func TestAQuotaTokenMovesWhenSent(t *testing.T) {
	h := &types.QuotaToken{}
	in := BudgetIn{Name: "llm", Token: QuotaToken{st: &quotaTokenState{h: h}}}
	sender := in.Token

	func() {
		defer func() {
			if recover() == nil {
				t.Error("the same quota token was sent twice")
			}
		}()
		EncodeTypedValue(struct{ First, Second QuotaToken }{sender, sender})
	}()
	if sender.st.h != h {
		t.Fatal("a failed encode consumed the quota token")
	}

	got := roundTrip(t, in)
	if got.Name != "llm" || got.Token.st == nil || got.Token.st.h != h {
		t.Fatalf("the receiver got %+v", got)
	}
	func() {
		defer func() {
			if r := recover(); !errors.Is(asError(r), ErrQuotaTokenMoved) {
				t.Errorf("using a moved token gave %v", r)
			}
		}()
		_, release := sender.borrow()
		release()
	}()

	c := defs.Compile(reflect.TypeFor[QuotaToken]())
	g := engine.GraphBuilder{E: defs.Engine}
	root := g.Node(c)
	if body := g.Build().TypeNodes[root].Body; body.Tag() != types.SchemaTypeBodyQuotaTokenType || body.QuotaTokenType().ResourceName.IsSome() {
		t.Errorf("a token is typed as tag %d", body.Tag())
	}
}

func TestQuotaTokenCannotMoveUntilAllHostCallsReturn(t *testing.T) {
	h := &types.QuotaToken{}
	token := QuotaToken{st: &quotaTokenState{h: h}}
	_, first := token.borrow()
	_, second := token.borrow()
	if _, err := token.take(); !errors.Is(err, ErrQuotaTokenBorrowed) {
		t.Fatalf("transfer during two host calls gave %v", err)
	}
	second()
	if _, err := token.take(); !errors.Is(err, ErrQuotaTokenBorrowed) {
		t.Fatalf("transfer during the remaining host call gave %v", err)
	}
	first()
	got := roundTrip(t, token)
	if got.st.h != h {
		t.Fatal("transfer after host completion lost the token")
	}
}

func TestFailedReservationSaysWhenToRetry(t *testing.T) {
	err := error(&FailedReservation{EstimatedWait: Some(2 * time.Second)})
	if err.Error() != "golem: quota reservation failed; retry in about 2s" {
		t.Errorf("message %q", err)
	}
	if (&FailedReservation{EstimatedWait: None[time.Duration]()}).Error() != "golem: quota reservation failed" {
		t.Error("message without an estimate")
	}
}

func asError(r any) error {
	err, _ := r.(error)
	return err
}

// A wait beyond the largest Duration saturates instead of turning negative.
func TestEstimatedWaitSaturates(t *testing.T) {
	if got := durationFromNanos(1 << 63); got != math.MaxInt64 {
		t.Fatalf("got %v", got)
	}
	if got := durationFromNanos(5); got != 5 {
		t.Fatalf("got %v", got)
	}
}

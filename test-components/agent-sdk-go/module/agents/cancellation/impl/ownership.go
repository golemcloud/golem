package impl

import (
	"agent-sdk-go/agents/cancellation"
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/golemcloud/golem/sdks/go/golem"
)

func inputResources() cancellation.ResourceInput {
	card, ok := golem.Wallet()[0].Template()
	if !ok {
		panic("initial wallet has no template")
	}
	return cancellation.ResourceInput{Card: card, First: golem.StreamOf[uint32](7, 19), Second: golem.StreamOf[uint32](37)}
}

func requireMoved(card golem.PolymorphicPermissionCard) {
	defer func() {
		err, ok := recover().(error)
		if !ok || !errors.Is(err, golem.ErrPermissionCardMoved) {
			panic("consumed input card was restored")
		}
	}()
	card.ID()
}

type cancelOnCheck struct {
	context.Context
	cancel     context.CancelFunc
	checks, at int
}

func (c *cancelOnCheck) Err() error {
	c.checks++
	if c.checks == c.at {
		c.cancel()
	}
	return c.Context.Err()
}

func init() {
	implementation.Handle(cancellation.Ownership, func(owner *golem.Context[state], _ golem.Unit) string {
		target := cancellation.Agent.Upsert(cancellation.ID{Name: "resource-target"})
		for _, at := range []int{1, 2, 3, 0} {
			input := inputResources()
			before := input.Card.ID()
			ctx, cancel := context.WithCancel(owner)
			controlled := &cancelOnCheck{Context: ctx, cancel: cancel, at: at}
			if at == 0 {
				input.Second.Close()
				input.Second = input.First
			}
			_, err := cancellation.Resources.Call(controlled, target, input)
			cancel()
			if err == nil || (at != 0 && !errors.Is(err, context.Canceled)) {
				panic(fmt.Sprintf("unconsumed input result: %v", err))
			}
			if input.Card.ID() != before {
				panic("failed encode lost the card")
			}
			if at == 0 {
				input.Second = golem.StreamOf[uint32](37)
			}
			if cancellation.Resources.MustCall(owner, target, input) != "resources-consumed" {
				panic("resource retry failed")
			}
		}
		return "ownership-preserved"
	})
	implementation.Handle(cancellation.InputCancellation, func(owner *golem.Context[state], in cancellation.InputCancellationInput) string {
		input := inputResources()
		input.Wait = true
		target := cancellation.Agent.Upsert(cancellation.ID{Name: in.Target})
		var ctx context.Context = owner
		if in.Local {
			var cancel context.CancelFunc
			ctx, cancel = context.WithTimeout(owner, 2*time.Second)
			defer cancel()
		}
		_, err := cancellation.Resources.Call(ctx, target, input)
		if in.Local {
			if !errors.Is(err, context.DeadlineExceeded) {
				panic(fmt.Sprintf("local cancellation: %v", err))
			}
		} else {
			var remote *golem.RemoteCallError
			if !errors.As(err, &remote) || remote.Kind != golem.RemoteCancelled {
				panic(fmt.Sprintf("remote cancellation: %v", err))
			}
		}
		requireMoved(input.Card)
		func() {
			defer func() {
				failure := recover()
				if fmt.Sprint(failure) != "golem: stream was already transferred" {
					panic(fmt.Sprintf("consumed stream ownership: %v", failure))
				}
			}()
			input.First.Next()
		}()
		return "consumed-input-stayed-moved"
	})
}

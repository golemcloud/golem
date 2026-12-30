package impl

import (
	"agent-sdk-go/agents/cancellation"
	"context"
	"errors"
	"fmt"
	"slices"
	"time"

	"github.com/golemcloud/golem/sdks/go/core/schema"
	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/durability"
	"github.com/golemcloud/golem/sdks/go/golem/logging"
	"github.com/golemcloud/golem/sdks/go/golem/reflection"
)

type state struct{}

var implementation = cancellation.Agent.Implement(func(cancellation.ID) *state { return &state{} })

func scoped[T any](name string, body func() T) T {
	return durability.Run(durability.Spec{Interface: "go-cancellation", Function: name, Type: durability.WriteRemote}, golem.Unit{}, body)
}

func init() {
	implementation.Handle(cancellation.Background, func(ctx *golem.Context[state], in cancellation.TargetInput) int64 {
		promise := golem.NewPromise[string]()
		entered := make(chan struct{})
		go func() {
			close(entered)
			_, err := promise.AwaitContext(ctx)
			if !errors.Is(err, context.Canceled) {
				panic("child received the wrong cancellation")
			}
			logging.Log(logging.Info, "child-cancelled", in.Target)
		}()
		<-entered
		return int64(promise.ID().OplogIndex)
	})
	implementation.Handle(cancellation.ChildPanic, func(*golem.Context[state], golem.Unit) string {
		go func() { panic("unhandled child panic") }()
		<-make(chan struct{})
		return "unreachable"
	})
	implementation.Handle(cancellation.Normal, func(ctx *golem.Context[state], _ golem.Unit) string {
		scoped("normal", func() golem.Unit { return golem.Unit{} })
		if ctx.Err() != nil {
			panic("inner scope cancelled the invocation")
		}
		return "normal"
	})
	implementation.Handle(cancellation.Wait, func(ctx *golem.Context[state], in cancellation.WaitInput) string {
		scoped("outer", func() golem.Unit {
			return scoped("inner", func() golem.Unit { <-ctx.Done(); return golem.Unit{} })
		})
		switch in.Outcome {
		case "completed":
			return "caught"
		case "failed":
			panic(errors.New("unrelated cancellation fixture failure"))
		default:
			panic(fmt.Errorf("wrapped invocation cancellation: %w", ctx.Err()))
		}
	})
	implementation.Handle(cancellation.Unrequested, func(*golem.Context[state], golem.Unit) string {
		panic(fmt.Errorf("unrequested cancellation: %w", context.Canceled))
	})
	implementation.Handle(cancellation.Call, func(owner *golem.Context[state], in cancellation.CallInput) string {
		target := cancellation.Agent.Upsert(cancellation.ID{Name: in.Target})
		ctx, cancel := context.WithTimeout(owner, 2*time.Second)
		defer cancel()
		return scoped("caller", func() string {
			var err error
			switch in.Kind {
			case "typed":
				_, err = cancellation.Wait.Call(ctx, target, cancellation.WaitInput{Outcome: "completed"})
			case "reflected":
				agent, found := reflection.DiscoverAgentTypeByID(target.MustAgentID())
				if !found {
					panic("cancellation target was not discovered")
				}
				client := golem.Must(agent.GetByID(target.MustAgentID()))
				_, _, err = client.Call(ctx, "wait", map[string]any{"outcome": "completed"})
			case "dynamic":
				client := golem.Must(reflection.GetByID(target.MustAgentID()))
				_, _, err = client.Call(ctx, "wait", schema.RecordValue{Fields: []schema.SchemaValue{schema.StringValue{Value: "completed"}}})
			default:
				panic("unknown client kind")
			}
			if errors.Is(err, context.DeadlineExceeded) {
				return "dropped-await"
			}
			panic(fmt.Sprintf("unexpected awaited result: %v", err))
		})
	})
	implementation.Handle(cancellation.Produce, func(ctx *golem.Context[state], _ golem.Unit) golem.AgentStream[uint32] {
		target := cancellation.Agent.Upsert(cancellation.ID{Name: "producer-hold"})
		return golem.ProduceStream(func(writer *golem.AgentStreamWriter[uint32]) error {
			if err := writer.Write(31); err != nil {
				return err
			}
			_, err := cancellation.Wait.Call(ctx, target, cancellation.WaitInput{Outcome: "completed"})
			return err
		})
	})
	implementation.Handle(cancellation.Read, func(ctx *golem.Context[state], in cancellation.TargetInput) string {
		stream := cancellation.Produce.MustCall(ctx, cancellation.Agent.Upsert(cancellation.ID{Name: in.Target}), golem.Unit{})
		first := golem.Must(stream.Next())
		_, err := stream.Next()
		if err == nil {
			panic("producer did not stop on cancellation")
		}
		return fmt.Sprintf("%d|failed", first)
	})
	implementation.Handle(cancellation.Resources, func(ctx *golem.Context[state], in cancellation.ResourceInput) string {
		in.Card.Release()
		first, second := golem.Must(in.First.Collect()), golem.Must(in.Second.Collect())
		if !slices.Equal(first, []uint32{7, 19}) || !slices.Equal(second, []uint32{37}) {
			panic(fmt.Sprintf("restored streams: %v / %v", first, second))
		}
		if in.Wait {
			<-ctx.Done()
			panic(ctx.Err())
		}
		return "resources-consumed"
	})
}

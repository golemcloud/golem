package tool

import (
	"io"
	"reflect"
	"strings"
	"time"

	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/internal/link"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

var admitToolCall = admitToolCallHost

func accepted[O any](ce *commandEntry, target string, ops link.InvocationOps) *golem.Invocation[O] {
	return golem.NewToolInvocation(ops, strings.Join(ce.node.path, "."), func(result witTypes.Option[types.TypedSchemaValue]) (O, error) {
		var zero O
		out, err := ce.finish(target, toolCall{wait: func() (witTypes.Option[types.TypedSchemaValue], *types.ToolRpcError) { return result, nil }})
		if err != nil {
			return zero, err
		}
		return out.Interface().(O), nil
	}, func(e types.ToolRpcError) error { return toolCallErrorFromWit(target, ce.node.path, e) })
}

func admit[O any](ce *commandEntry, target string, fill func(reflect.Value), at *time.Time) (*golem.Invocation[O], error) {
	input, stdin, restore, err := ce.prepare(target, fill)
	if err != nil {
		return nil, err
	}
	if at != nil && stdin != nil {
		restore()
		return nil, ce.callError(target, CallInvalidInput, "scheduled tools cannot carry stdin")
	}
	ops, err := admitToolCall(target, ce.node.path, input, stdin, at)
	if err != nil {
		restore()
		return nil, err
	}
	return accepted[O](ce, target, ops), nil
}

// Trigger durably accepts independent tool work and returns its invocation.
func (c *Command[T, A, O]) Trigger(fill func(*A)) (*golem.Invocation[O], error) {
	return admit[O](c.ce, c.ce.targetName(c.target), fillArgs(fill), nil)
}

// Schedule accepts tool work to start no earlier than at.
func (c *Command[T, A, O]) Schedule(at time.Time, fill func(*A)) (*golem.Invocation[O], error) {
	return admit[O](c.ce, c.ce.targetName(c.target), fillArgs(fill), &at)
}

// Invocation reconstructs a typed handle without resubmitting the command.
func (c *Command[T, A, O]) Invocation(id golem.InvocationID) *golem.Invocation[O] {
	return accepted[O](c.ce, c.ce.targetName(c.target), golem.InvocationOpsForID(id))
}

// MustTrigger is Trigger that panics on failure.
func (c *Command[T, A, O]) MustTrigger(fill func(*A)) *golem.Invocation[O] {
	return golem.Must(c.Trigger(fill))
}

// MustSchedule is Schedule that panics on failure.
func (c *Command[T, A, O]) MustSchedule(at time.Time, fill func(*A)) *golem.Invocation[O] {
	return golem.Must(c.Schedule(at, fill))
}

// Trigger accepts independent work; the host discards declared output bytes.
func (c *OutputCommand[T, A, O]) Trigger(fill func(*A)) (*golem.Invocation[O], error) {
	return admit[O](c.ce, c.ce.targetName(c.target), fillArgs(fill), nil)
}

// Schedule accepts independent work; the host discards declared output bytes.
func (c *OutputCommand[T, A, O]) Schedule(at time.Time, fill func(*A)) (*golem.Invocation[O], error) {
	return admit[O](c.ce, c.ce.targetName(c.target), fillArgs(fill), &at)
}

// Invocation reconstructs a typed handle without resubmitting the command.
func (c *OutputCommand[T, A, O]) Invocation(id golem.InvocationID) *golem.Invocation[O] {
	return accepted[O](c.ce, c.ce.targetName(c.target), golem.InvocationOpsForID(id))
}

// MustTrigger is Trigger that panics on failure.
func (c *OutputCommand[T, A, O]) MustTrigger(fill func(*A)) *golem.Invocation[O] {
	return golem.Must(c.Trigger(fill))
}

// MustSchedule is Schedule that panics on failure.
func (c *OutputCommand[T, A, O]) MustSchedule(at time.Time, fill func(*A)) *golem.Invocation[O] {
	return golem.Must(c.Schedule(at, fill))
}

func init() {
	link.AdmitToolCall = func(name string, path []string, input types.TypedSchemaValue, stdin io.Reader, at *time.Time) (link.InvocationOps, error) {
		return admitToolCall(name, path, input, stdin, at)
	}
	link.ToolCallError = func(name string, path []string, e types.ToolRpcError) error {
		return toolCallErrorFromWit(name, path, e)
	}
}

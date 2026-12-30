package durablestreams

import "github.com/golemcloud/golem/sdks/go/golem"

// ActorStream is the actor spelling of [Reader.AgentStream].
func (r *Reader[T]) ActorStream() golem.ActorStream[T] { return r.AgentStream() }

package wittypes

import upstream "go.bytecodealliance.org/pkg/wit/types"

type Unit = upstream.Unit
type Option[T any] = upstream.Option[T]
type Result[T, E any] = upstream.Result[T, E]
type Tuple1[A any] = upstream.Tuple1[A]
type Tuple2[A, B any] = upstream.Tuple2[A, B]
type Tuple3[A, B, C any] = upstream.Tuple3[A, B, C]
type Tuple4[A, B, C, D any] = upstream.Tuple4[A, B, C, D]
type Tuple6[A, B, C, D, E, F any] = upstream.Tuple6[A, B, C, D, E, F]
type Tuple8[A, B, C, D, E, F, G, H any] = upstream.Tuple8[A, B, C, D, E, F, G, H]

const (
	OptionNone = upstream.OptionNone
	OptionSome = upstream.OptionSome
	ResultOk   = upstream.ResultOk
	ResultErr  = upstream.ResultErr
)

func None[T any]() Option[T]         { return upstream.None[T]() }
func Some[T any](v T) Option[T]      { return upstream.Some(v) }
func Ok[T, E any](v T) Result[T, E]  { return upstream.Ok[T, E](v) }
func Err[T, E any](v E) Result[T, E] { return upstream.Err[T, E](v) }

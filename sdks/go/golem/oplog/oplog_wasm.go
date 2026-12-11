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

//go:build wasip1

package oplog

import (
	"encoding/binary"
	"fmt"
	"iter"

	"github.com/golemcloud/golem/sdks/go/golem"
	oplogwit "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_api_oplog"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
)

func hostGet(id golem.AgentID, start uint64) iter.Seq2[AttributedEntry, error] {
	return func(yield func(AttributedEntry, error) bool) {
		r := oplogwit.MakeGetOplog(agentIDToWit(id), start)
		defer r.Drop()
		for {
			res := r.GetNext()
			if res.IsErr() {
				yield(AttributedEntry{}, readErrorFromWit(res.Err()))
				return
			}
			page := res.Ok()
			if page.IsNone() {
				return
			}
			for _, e := range page.Some() {
				if !yield(e, nil) {
					return
				}
			}
		}
	}
}

func hostSearch(id golem.AgentID, text string) iter.Seq2[SearchHit, error] {
	return func(yield func(SearchHit, error) bool) {
		r := oplogwit.MakeSearchOplog(agentIDToWit(id), text)
		defer r.Drop()
		for {
			res := r.GetNext()
			if res.IsErr() {
				yield(SearchHit{}, readErrorFromWit(res.Err()))
				return
			}
			page := res.Ok()
			if page.IsNone() {
				return
			}
			for _, h := range page.Some() {
				if !yield(SearchHit{Index: h.F0, Attribution: h.F1.Attribution, Entry: h.F1.Entry}, nil) {
					return
				}
			}
		}
	}
}

func agentIDToWit(id golem.AgentID) types.AgentId {
	u := id.UUID()
	return types.AgentId{Uuid: types.Uuid{
		HighBits: binary.BigEndian.Uint64(u[0:8]),
		LowBits:  binary.BigEndian.Uint64(u[8:16]),
	}}
}

func readErrorFromWit(e oplogwit.OplogReadError) error {
	switch e.Tag() {
	case oplogwit.OplogReadErrorPermissionDenied:
		return &golem.AgentOperationError{Kind: golem.AgentOperationPermissionDenied}
	case oplogwit.OplogReadErrorAgentNotFound:
		return &golem.AgentOperationError{Kind: golem.AgentOperationAgentNotFound}
	case oplogwit.OplogReadErrorInternalError:
		return &golem.AgentOperationError{Kind: golem.AgentOperationBackendError, Message: e.InternalError()}
	default:
		panic(fmt.Sprintf("golem/oplog: unhandled oplog-read-error case %d", e.Tag()))
	}
}

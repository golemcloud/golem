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
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"reflect"

	host "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_api_host"
)

// Snapshotting: the host can ask the guest to serialize the running agent's
// state (save-snapshot) and later restore it (load-snapshot) — both are guest
// exports, wired in guest.go.
//
// Three modes, chosen per instance:
//   - if the state implements [MultipartSnapshotter], its JSON state and named
//     parts are framed as multipart/mixed;
//   - if the state implements [Snapshotter], its Save/Load bytes are used verbatim
//     (opaque payload);
//   - otherwise the state's exported fields are JSON-encoded. Unexported fields
//     are invisible to reflection, so a state with private fields must implement
//     Snapshotter to be captured — see [Snapshotter].
const (
	snapshotRawMIME  = "application/octet-stream"
	snapshotJSONMIME = "application/json"
)

// A 2.0 snapshot carries nothing but the agent's state: the caller of an
// invocation comes from the host, never from saved state. A JSON snapshot is
// {"version":2,"state":…}; a raw one is a version byte (3) then the
// Snapshotter's bytes. A snapshot written by a 1.6 SDK still loads: it is
// {"version":1,"principal":…,"state":…} or a raw version byte (2), the
// principal's length as a big-endian uint32, the principal, then the
// Snapshotter's bytes. Its principal is checked as before and dropped. A raw
// snapshot of version 1 (state only) was never written by this SDK, and is
// refused.
const (
	snapshotJSONVersion       = 2
	snapshotLegacyJSONVersion = 1
	snapshotRawVersion        = 3
	snapshotLegacyRawVersion  = 2
)

type jsonSnapshot struct {
	Version   int             `json:"version"`
	Principal json.RawMessage `json:"principal,omitempty"`
	State     json.RawMessage `json:"state"`
}

// saveState serializes an agent instance's state into a host snapshot.
func saveState(state any) (host.Snapshot, error) {
	if mp, ok := state.(MultipartSnapshotter); ok {
		parts, err := mp.SaveParts()
		if err != nil {
			return host.Snapshot{}, err
		}
		payload, mime, err := encodeMultipart(parts)
		if err != nil {
			return host.Snapshot{}, err
		}
		return host.Snapshot{Payload: payload, MimeType: mime}, nil
	}
	if sn, ok := state.(Snapshotter); ok {
		payload, err := sn.Save()
		if err != nil {
			return host.Snapshot{}, err
		}
		out := make([]byte, 0, 1+len(payload))
		out = append(out, snapshotRawVersion)
		out = append(out, payload...)
		return host.Snapshot{Payload: out, MimeType: snapshotRawMIME}, nil
	}
	s, err := json.Marshal(state)
	if err != nil {
		return host.Snapshot{}, err
	}
	payload, err := json.Marshal(jsonSnapshot{Version: snapshotJSONVersion, State: s})
	if err != nil {
		return host.Snapshot{}, err
	}
	return host.Snapshot{Payload: payload, MimeType: snapshotJSONMIME}, nil
}

// snapshotPolicy is the snapshot policy of the agent type with its kind
// resolved: a kind that the definition does not declare comes from the state
// type (see [SnapshotKindFromState]).
func (e *agentEntry) snapshotPolicy() SnapshotPolicy {
	p := e.snapshot
	if p.trigger != snapDisabled && p.kind == SnapshotKindFromState {
		if e.customSnapshot {
			p.kind = SnapshotApplication
		} else {
			p.kind = SnapshotRuntimeImage
		}
	}
	return p
}

// noSnapshotHooks explains why an instance declines to save a snapshot: its
// agent type has runtime image snapshots and its state implements neither
// [Snapshotter] nor [MultipartSnapshotter]. It is empty when the instance saves.
func noSnapshotHooks(inst *instance) string {
	if inst.def.snapshotPolicy().kind != SnapshotRuntimeImage {
		return ""
	}
	switch inst.state.(type) {
	case Snapshotter, MultipartSnapshotter:
		return ""
	}
	return fmt.Sprintf("golem: agent type %q has no snapshot hooks, so it can only have runtime image snapshots", inst.def.name)
}

// savedState is the state a snapshot carries: the payload [loadState]
// reads, or the decoded parts of a multipart snapshot.
type savedState struct {
	Payload   []byte
	multipart *MultipartSnapshot
}

// splitSnapshot reads the state out of a snapshot, in the 2.0 form or in a
// 1.6 form (whose principal it checks and drops).
func splitSnapshot(snap host.Snapshot) (savedState, error) {
	if _, ok := extractBoundary(snap.MimeType); ok {
		parts, err := decodeMultipart(snap.Payload, snap.MimeType)
		if err != nil {
			return savedState{}, err
		}
		return savedState{multipart: &parts}, nil
	}
	if snap.MimeType == snapshotJSONMIME {
		var js jsonSnapshot
		if err := json.Unmarshal(snap.Payload, &js); err != nil {
			return savedState{}, fmt.Errorf("golem: decoding the snapshot: %w", err)
		}
		switch js.Version {
		case snapshotJSONVersion:
		case snapshotLegacyJSONVersion:
			if err := validateLegacyPrincipal(js.Principal); err != nil {
				return savedState{}, err
			}
		default:
			return savedState{}, fmt.Errorf("golem: unsupported JSON snapshot version %d", js.Version)
		}
		return savedState{Payload: js.State}, nil
	}
	b := snap.Payload
	if len(b) >= 1 && b[0] == snapshotRawVersion {
		return savedState{Payload: b[1:]}, nil
	}
	if len(b) < 5 || b[0] != snapshotLegacyRawVersion {
		return savedState{}, errors.New("golem: not a snapshot this SDK wrote")
	}
	n := binary.BigEndian.Uint32(b[1:5])
	if uint64(len(b)-5) < uint64(n) {
		return savedState{}, errors.New("golem: snapshot too short for its principal")
	}
	if err := validateLegacyPrincipal(b[5 : 5+n]); err != nil {
		return savedState{}, err
	}
	return savedState{Payload: b[5+n:]}, nil
}

// restoreState rebuilds an agent's state from a snapshot without running its
// constructor, as the other SDKs do: whatever the constructor did — a call to
// another agent, an HTTP request — is already in the history the snapshot
// replaces, and must not happen again. The state starts from its zero value,
// the snapshot is loaded into it, and the [AgentImpl.OnRestore] hook, if any,
// rebuilds what the snapshot does not carry.
func restoreState(e *agentEntry, idVal reflect.Value, caller *InvocationContext, snap savedState) (any, error) {
	state := e.zeroState()
	if err := loadState(state, snap); err != nil {
		return nil, err
	}
	if e.restore != nil {
		if err := e.restore(state, idVal, caller); err != nil {
			return nil, fmt.Errorf("restoring %s: %w", e.name, err)
		}
	}
	return state, nil
}

// loadState restores an agent instance's state from a host snapshot. state must
// be the same shape saveState produced the snapshot from (a pointer to the state
// struct), so the decode writes back through it.
func loadState(state any, snap savedState) error {
	mp, isMultipart := state.(MultipartSnapshotter)
	switch {
	case isMultipart && snap.multipart != nil:
		return mp.LoadParts(*snap.multipart)
	case isMultipart:
		return errors.New("golem: the state loads a multipart snapshot, and this one is not")
	case snap.multipart != nil:
		return errors.New("golem: a multipart snapshot needs a state that implements MultipartSnapshotter")
	}
	if sn, ok := state.(Snapshotter); ok {
		return sn.Load(snap.Payload)
	}
	return json.Unmarshal(snap.Payload, state)
}

package main

import (
	"encoding/binary"
	"errors"
	"os"

	"github.com/golemcloud/golem/sdks/go/golem"
)

const stateFile = "/recovery-state.bin"

type recoveryState struct {
	turn  uint32
	bytes []byte
}

func (s *recoveryState) seed(size uint32, fileBacked bool) error {
	word := uint32(0x6d2b79f5)
	bytes := make([]byte, size)
	for i := range bytes {
		word ^= word << 13
		word ^= word >> 17
		word ^= word << 5
		bytes[i] = byte(word)
	}
	if fileBacked {
		if err := os.WriteFile(stateFile, bytes, 0666); err != nil {
			return err
		}
	} else {
		s.bytes = bytes
	}
	s.turn = 0
	return nil
}

func (s *recoveryState) checksum(fileBacked bool) (uint32, error) {
	bytes := s.bytes
	if fileBacked {
		var err error
		bytes, err = os.ReadFile(stateFile)
		if err != nil {
			return 0, err
		}
	}
	hash := uint32(0x811c9dc5)
	for _, b := range bytes {
		hash = (hash ^ uint32(b)) * 0x01000193
	}
	for shift := 0; shift < 32; shift += 8 {
		hash = (hash ^ uint32(byte(s.turn>>shift))) * 0x01000193
	}
	return hash, nil
}

func (s *recoveryState) Save() ([]byte, error) {
	// The platform snapshots the filesystem separately.
	return append(binary.LittleEndian.AppendUint32(make([]byte, 0, 4+len(s.bytes)), s.turn), s.bytes...), nil
}

func (s *recoveryState) Load(snapshot []byte) error {
	if len(snapshot) < 4 {
		return errors.New("missing recovery turn in snapshot")
	}
	s.turn = binary.LittleEndian.Uint32(snapshot)
	s.bytes = snapshot[4:]
	return nil
}

type replayID struct{ Name string }
type snapshotID struct{ Name string }
type filesystemSnapshotID struct{ Name string }
type seedInput struct{ Size uint32 }

func register[ID any](agent *golem.AgentDefinition[ID, golem.NoConfig], fileBacked bool) *golem.AgentImpl[ID, recoveryState, golem.NoConfig] {
	seed := agent.Method[seedInput, golem.Result[golem.Unit, string]]("seed")
	advance := agent.Method[golem.Unit, uint32]("advance")
	probe := agent.Method[golem.Unit, uint32]("probe")
	checksum := agent.Method[golem.Unit, golem.Result[uint32, string]]("checksum")
	impl := agent.Implement(func(ID) *recoveryState { return &recoveryState{} })
	impl.Handle(seed, func(ctx *golem.Context[recoveryState], in seedInput) golem.Result[golem.Unit, string] {
		if err := ctx.State.seed(in.Size, fileBacked); err != nil {
			return golem.Err[golem.Unit, string](err.Error())
		}
		return golem.Ok[golem.Unit, string](golem.Unit{})
	})
	impl.Handle(advance, func(ctx *golem.Context[recoveryState], _ golem.Unit) uint32 {
		ctx.State.turn++
		return ctx.State.turn
	})
	impl.Handle(probe, func(ctx *golem.Context[recoveryState], _ golem.Unit) uint32 { return ctx.State.turn })
	impl.Handle(checksum, func(ctx *golem.Context[recoveryState], _ golem.Unit) golem.Result[uint32, string] {
		value, err := ctx.State.checksum(fileBacked)
		if err != nil {
			return golem.Err[uint32, string](err.Error())
		}
		return golem.Ok[uint32, string](value)
	})
	return impl
}

func init() {
	replay := golem.DefineAgent[replayID](golem.Spec{Name: "GoReplayAgent", Snapshot: golem.SnapshotDisabled})
	impl := register(replay, false)
	marker := replay.Method[golem.Unit, string]("deployment_marker")
	impl.Handle(marker, func(_ *golem.Context[recoveryState], _ golem.Unit) string {
		return os.Getenv("BENCHMARK_DEPLOYMENT_MARKER")
	})
	register(golem.DefineAgent[snapshotID](golem.Spec{Name: "GoSnapshotAgent", Snapshot: golem.SnapshotEveryN(10)}), false)
	register(golem.DefineAgent[filesystemSnapshotID](golem.Spec{Name: "GoFilesystemSnapshotAgent", Snapshot: golem.SnapshotEveryN(10)}), true)
}

func main() {}

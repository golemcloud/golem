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

//go:build !wasip1

package golem

import (
	"context"
	"os"

	common "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_agent_common"
)

// Off the wasm target there is no host; binding the generated calls here would
// drag their //go:wasmimport declarations into a native link that has no bodies
// for them. Tests install a fake.
var hostOps agentHost = noHost{}

// selfEnv off the wasm target reads the process environment; tests may
// replace it.
var selfEnv = os.Getenv

// currentCaller off the wasm target is anonymous; tests may replace it.
var currentCaller = func() common.Caller {
	return common.Caller{Original: common.MakePrincipalAnonymous(), Immediate: common.MakePrincipalAnonymous()}
}

func cancellationContext() context.Context { return context.Background() }

type noHost struct{ agentHost }

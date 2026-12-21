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

package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"net/http"

	"github.com/golemcloud/golem/sdks/go/golem"
)

type processorConfig struct {
	CallbackURL string
	Settings    settings `golemDefault:"{\"batchLimit\":7,\"labels\":[\"go-default\"]}"`
	Label       *string
}

type settings struct {
	BatchLimit uint32   `json:"batch_limit"`
	Labels     []string `json:"labels"`
}

type invocation struct {
	OplogIndex uint64 `json:"oplog_index"`
	MethodName string `json:"fn_name"`
}

type batchCallback struct {
	SourceAgentID   string       `json:"source_worker_id"`
	AccountID       string       `json:"account_id"`
	FirstEntryIndex uint64       `json:"first_entry_index"`
	EntryCount      int          `json:"entry_count"`
	Invocations     []invocation `json:"invocations"`
	Settings        settings     `json:"settings"`
	Label           *string      `json:"label"`
}

func process(ctx golem.OplogProcessorContext[processorConfig]) error {
	config, err := ctx.Config()
	if err != nil {
		return fmt.Errorf("read processor config: %w", err)
	}
	invocations := []invocation{}
	for i, entry := range ctx.Entries {
		if entry.Tag() != golem.OplogProcessorEntryAgentInvocationFinished {
			continue
		}
		if name := entry.AgentInvocationFinished().MethodName; name.IsSome() {
			invocations = append(invocations, invocation{ctx.FirstEntryIndex + uint64(i), name.Some()})
		}
	}
	body, err := json.Marshal(batchCallback{
		SourceAgentID:   ctx.AgentID.String(),
		AccountID:       ctx.AccountID.String(),
		FirstEntryIndex: ctx.FirstEntryIndex,
		EntryCount:      len(ctx.Entries),
		Invocations:     invocations,
		Settings:        config.Settings,
		Label:           config.Label,
	})
	if err != nil {
		return err
	}
	response, err := http.Post(config.CallbackURL, "application/json", bytes.NewReader(body))
	if err != nil {
		return err
	}
	defer response.Body.Close()
	if response.StatusCode < 200 || response.StatusCode >= 300 {
		return fmt.Errorf("oplog callback returned %s", response.Status)
	}
	return nil
}

func init() { golem.RegisterOplogProcessor(process) }

func main() {}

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

package export_golem_api_oplog_processor

import (
	wit "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_api_oplog_processor"
	witTypes "go.bytecodealliance.org/pkg/wit/types"
)

var Exports struct {
	DescribeInstallationConfig func() wit.InstallationConfigSchema
	Process                    func(wit.AccountInfo, wit.AgentId, wit.AgentMetadata, wit.OplogIndex, []wit.OplogEntry) witTypes.Result[witTypes.Unit, string]
}

func DescribeInstallationConfig() wit.InstallationConfigSchema {
	if Exports.DescribeInstallationConfig == nil {
		panic("golem: oplog processor not registered")
	}
	return Exports.DescribeInstallationConfig()
}

func Process(account wit.AccountInfo, id wit.AgentId, metadata wit.AgentMetadata, first wit.OplogIndex, entries []wit.OplogEntry) witTypes.Result[witTypes.Unit, string] {
	if Exports.Process == nil {
		panic("golem: oplog processor not registered")
	}
	return Exports.Process(account, id, metadata, first, entries)
}

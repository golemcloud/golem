// Package main is the barrel for the agent-sdk-go test component: it blank-imports
// each agent's IMPLEMENTATION package so their registration runs on import, and
// blank-imports the SDK so its runtime is linked. Agents live under agents/<name>/
// (definition = package <name>, implementation = the impl subpackage).
package main

import (
	_ "agent-sdk-go/agents/blobs/impl"
	_ "agent-sdk-go/agents/cancellation/impl"
	_ "agent-sdk-go/agents/cards/impl"
	_ "agent-sdk-go/agents/cdconc/impl"
	_ "agent-sdk-go/agents/clock/impl"
	_ "agent-sdk-go/agents/configecho/impl"
	_ "agent-sdk-go/agents/counter/impl"
	_ "agent-sdk-go/agents/customdur/impl"
	_ "agent-sdk-go/agents/divergence/impl"
	_ "agent-sdk-go/agents/httpcall/impl"
	_ "agent-sdk-go/agents/jsonsnap/impl"
	_ "agent-sdk-go/agents/kvstore/impl"
	_ "agent-sdk-go/agents/ledger/impl"
	_ "agent-sdk-go/agents/logger/impl"
	_ "agent-sdk-go/agents/macverifier/impl"
	_ "agent-sdk-go/agents/mysqlstore/impl"
	_ "agent-sdk-go/agents/pgstore/impl"
	_ "agent-sdk-go/agents/promises/impl"
	_ "agent-sdk-go/agents/richtypes/impl"
	_ "agent-sdk-go/agents/rpccaller/impl"
	_ "agent-sdk-go/agents/saga/impl"
	_ "agent-sdk-go/agents/scheduler/impl"
	_ "agent-sdk-go/agents/snapstate/impl"
	_ "agent-sdk-go/agents/staticdefaults/impl"
	_ "agent-sdk-go/agents/wsecho/impl"

	_ "github.com/golemcloud/golem/sdks/go/golem"
)

func main() {}

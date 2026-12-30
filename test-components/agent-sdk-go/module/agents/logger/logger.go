// Package logs is the DEFINITION of the agent exercising the SDK's logging:
// slog and the standard log package reach the host logging channel with their
// levels. Behaviour lives in logs/impl.
package logger

import "github.com/golemcloud/golem/sdks/go/golem"

type Id struct{ Name string }

type EmitIn struct{ Tag string }

var Agent = golem.DefineAgent[Id](golem.Spec{
	Name: "LogAgent", Description: "Exercises the Go SDK logging", Mode: golem.Durable,
	Serial: true,
})

var Emit = Agent.Method[EmitIn, golem.Unit]("emit", golem.Description("Log one record per level"))

var Park = Agent.Method[Id, string]("park")
var Wake = Agent.Method[golem.Unit, []string]("wake")
var Who = Agent.Method[golem.Unit, string]("who")
var ParkTimer = Agent.Method[golem.Unit, golem.Unit]("park-timer")
var WaitTimer = Agent.Method[golem.Unit, bool]("wait-timer")
var StartTimerCallback = Agent.Method[golem.Unit, golem.Unit]("start-timer-callback")
var WaitTimerCallback = Agent.Method[golem.Unit, []string]("wait-timer-callback")
var WaitPackageTimer = Agent.Method[golem.Unit, bool]("wait-package-timer")
var ParkWithoutAck = Agent.Method[golem.Unit, golem.Unit]("park-without-ack")
var WakeWithoutAck = Agent.Method[golem.Unit, golem.Unit]("wake-without-ack")
var CreateStopGate = Agent.Method[golem.Unit, int64]("create-stop-gate")
var StopTimerWithoutResult = Agent.Method[golem.Unit, golem.Unit]("stop-timer-without-result")
var ParkTimerStopper = Agent.Method[golem.Unit, golem.Unit]("park-timer-stopper")
var WaitStoppedTimer = Agent.Method[golem.Unit, golem.Unit]("wait-stopped-timer")

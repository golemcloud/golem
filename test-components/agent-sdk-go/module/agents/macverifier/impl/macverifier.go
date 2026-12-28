// Package impl is the IMPLEMENTATION of the signature-checking agent. Importing
// it registers the agent.
package impl

import (
	"agent-sdk-go/agents/macverifier"

	"github.com/golemcloud/golem/sdks/go/golem"
)

type state struct{}

var agent = macverifier.Agent.Implement(func(macverifier.Id) *state { return &state{} })

func init() {
	agent.Handle(macverifier.Verify, func(ctx *golem.Context[state], in macverifier.VerifyInput) bool {
		secret := ctx.Config(macverifier.Agent).Secret
		return secret.MustVerifyMac(golem.HmacSHA256, []byte(in.Message), golem.HexSignature(in.Signature))
	})
}

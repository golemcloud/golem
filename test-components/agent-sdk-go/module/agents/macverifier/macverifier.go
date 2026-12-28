// Package macverifier is the DEFINITION of the signature-checking agent. The
// behaviour lives in macverifier/impl.
package macverifier

import "github.com/golemcloud/golem/sdks/go/golem"

type Id struct{ Name string }

type Config struct{ Secret golem.Secret[string] }

type VerifyInput struct {
	Message   string
	Signature string
}

var Agent = golem.DefineConfiguredAgent[Id, Config](golem.Spec{
	Name: "MacVerifierAgent", Description: "Checks webhook signatures", Mode: golem.Durable,
})

var Verify = Agent.Method[VerifyInput, bool]("verify",
	golem.Description("Checks the hexadecimal HMAC-SHA256 signature of the message with the configured key"))

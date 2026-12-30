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
	"fmt"

	verifymac "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_secrets_verify_mac"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// MacAlgorithm is the algorithm of a message authentication code.
type MacAlgorithm uint8

const (
	HmacSHA1 MacAlgorithm = iota
	HmacSHA256
)

type macEncoding uint8

const (
	macRaw macEncoding = iota
	macHex
	macBase64
)

// MacSignature is a signature as the sender encoded it. Build one with
// [HexSignature], [Base64Signature] or [RawSignature].
type MacSignature struct {
	bytes    []byte
	encoding macEncoding
}

// HexSignature is a signature in hexadecimal text, in upper or lower case.
func HexSignature(text string) MacSignature {
	return MacSignature{bytes: []byte(text), encoding: macHex}
}

// Base64Signature is a signature in standard base64 text with padding.
func Base64Signature(text string) MacSignature {
	return MacSignature{bytes: []byte(text), encoding: macBase64}
}

// RawSignature is a signature given as the MAC bytes themselves.
func RawSignature(mac []byte) MacSignature { return MacSignature{bytes: mac} }

// macToHost gives the host's names for an algorithm and a signature's encoding.
// A raw signature has no encoding.
func macToHost(algorithm MacAlgorithm, signature MacSignature) (verifymac.MacAlgorithm, witTypes.Option[verifymac.SignatureEncoding], error) {
	encoding := witTypes.None[verifymac.SignatureEncoding]()
	switch signature.encoding {
	case macHex:
		encoding = witTypes.Some(verifymac.SignatureEncodingHex)
	case macBase64:
		encoding = witTypes.Some(verifymac.SignatureEncodingBase64)
	}
	switch algorithm {
	case HmacSHA1:
		return verifymac.MacAlgorithmHmacSha1, encoding, nil
	case HmacSHA256:
		return verifymac.MacAlgorithmHmacSha256, encoding, nil
	default:
		return 0, encoding, fmt.Errorf("golem: unknown MacAlgorithm %d", algorithm)
	}
}

// VerifyMac checks the signature of message with the secret's current value,
// without exposing the key to the agent. It returns false for a signature that
// does not match, does not decode, or has another length. The agent needs hold
// on the secret, and does not need reveal; a refused or unusable key is an
// error. Must be called inside an invocation (it calls the host).
func (s Secret[T]) VerifyMac(algorithm MacAlgorithm, message []byte, signature MacSignature) (bool, error) {
	if s.borrow == nil {
		panic(fmt.Errorf("golem: Secret has no source; obtain it from the agent's config"))
	}
	key, release, err := s.borrow()
	if err != nil {
		return false, err
	}
	defer release()
	return verifyMacHost(s.path, key, algorithm, message, signature)
}

// MustVerifyMac is [Secret.VerifyMac] that panics if the check could not run.
func (s Secret[T]) MustVerifyMac(algorithm MacAlgorithm, message []byte, signature MacSignature) bool {
	return Must(s.VerifyMac(algorithm, message, signature))
}

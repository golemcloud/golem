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
	"errors"
	"reflect"
	"testing"

	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	verifymac "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_secrets_verify_mac"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// TestSecretVerifyMac — VerifyMac lends the handle to the host for one call,
// passes the signature with its encoding and the path for errors, and never
// reads the plaintext.
func TestSecretVerifyMac(t *testing.T) {
	original := verifyMacHost
	t.Cleanup(func() { verifyMacHost = original })

	borrows := 0
	path := []string{"api", "key"}
	secret := Secret[string]{
		path: path,
		read: func() (string, error) {
			t.Fatal("VerifyMac must not reveal the key")
			return "", nil
		},
		borrow: func() (*types.Secret, func(), error) {
			borrows++
			return nil, func() { borrows-- }, nil
		},
	}
	denied := errors.New("hold denied")
	for _, c := range []struct {
		signature MacSignature
		want      MacSignature
		valid     bool
		err       error
	}{
		{HexSignature("0aFF"), MacSignature{[]byte("0aFF"), macHex}, true, nil},
		{Base64Signature("Cv8="), MacSignature{[]byte("Cv8="), macBase64}, false, nil},
		{RawSignature([]byte{10, 255}), MacSignature{[]byte{10, 255}, macRaw}, false, denied},
	} {
		verifyMacHost = func(gotPath []string, _ *types.Secret, algorithm MacAlgorithm, message []byte, signature MacSignature) (bool, error) {
			if borrows != 1 {
				t.Errorf("the host call ran with %d borrows, want 1", borrows)
			}
			if !reflect.DeepEqual(gotPath, path) {
				t.Errorf("host got path %v, want %v", gotPath, path)
			}
			if algorithm != HmacSHA1 || string(message) != "payload" || !reflect.DeepEqual(signature, c.want) {
				t.Errorf("host got %v %q %v, want signature %v", algorithm, message, signature, c.want)
			}
			return c.valid, c.err
		}
		valid, err := secret.VerifyMac(HmacSHA1, []byte("payload"), c.signature)
		if valid != c.valid || !errors.Is(err, c.err) {
			t.Errorf("VerifyMac = %v, %v; want %v, %v", valid, err, c.valid, c.err)
		}
		if borrows != 0 {
			t.Errorf("the handle is still borrowed after the call")
		}
	}

	moved := Secret[string]{borrow: func() (*types.Secret, func(), error) { return nil, nil, ErrSecretMoved }}
	if _, err := moved.VerifyMac(HmacSHA256, nil, RawSignature(nil)); !errors.Is(err, ErrSecretMoved) {
		t.Errorf("a moved secret gave %v", err)
	}
}

func TestMacToHost(t *testing.T) {
	for _, c := range []struct {
		algorithm     MacAlgorithm
		signature     MacSignature
		wantAlgorithm verifymac.MacAlgorithm
		wantEncoding  witTypes.Option[verifymac.SignatureEncoding]
	}{
		{HmacSHA1, Base64Signature("Cg=="), verifymac.MacAlgorithmHmacSha1, witTypes.Some(verifymac.SignatureEncodingBase64)},
		{HmacSHA256, HexSignature("0a"), verifymac.MacAlgorithmHmacSha256, witTypes.Some(verifymac.SignatureEncodingHex)},
		{HmacSHA256, RawSignature([]byte{10}), verifymac.MacAlgorithmHmacSha256, witTypes.None[verifymac.SignatureEncoding]()},
	} {
		algorithm, encoding, err := macToHost(c.algorithm, c.signature)
		if err != nil || algorithm != c.wantAlgorithm || !reflect.DeepEqual(encoding, c.wantEncoding) {
			t.Errorf("macToHost(%v, %v) = %v, %v, %v; want %v, %v", c.algorithm, c.signature, algorithm, encoding, err, c.wantAlgorithm, c.wantEncoding)
		}
	}
	if _, _, err := macToHost(HmacSHA256+1, RawSignature(nil)); err == nil {
		t.Error("an unknown algorithm must be an error")
	}
}

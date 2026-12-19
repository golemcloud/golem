package golem

import "testing"

func TestStandaloneInvocationIDRoundTrips(t *testing.T) {
	for _, name := range []string{"search", "a.b/c:+% ?", "λ"} {
		id := InvocationID{ToolName: name, UUID: testInvocationUUID}
		parsed, err := ParseInvocationID(id.String())
		if err != nil || parsed != id {
			t.Fatalf("text roundtrip %v, %v", parsed, err)
		}
		if got := invocationIDFromWit(invocationIDToWit(id)); got != id {
			t.Fatalf("host roundtrip %v", got)
		}
	}
	for _, text := range []string{"tool:", "tool:.00000000-0000-0000-0000-000000000000", "tool:%xx.00000000-0000-0000-0000-000000000000", "tool:search.no-uuid"} {
		if _, err := ParseInvocationID(text); err == nil {
			t.Fatalf("accepted %q", text)
		}
	}
}

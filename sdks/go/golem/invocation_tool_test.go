package golem

import "testing"

func TestStandaloneInvocationIDRoundTrips(t *testing.T) {
	for _, name := range []string{"a", "search", "git-client", "tool2", "a-2b"} {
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
	for _, name := range []string{"Grep", "git_client", "2tool", "tool-", "tool--x", "λ", "a.b", "a/b", "a b", "%47rep", "grep%0A"} {
		text := "tool:" + name + "." + testInvocationUUID.String()
		if _, err := ParseInvocationID(text); err == nil {
			t.Errorf("accepted %q", text)
		}
	}
	parsed, err := ParseInvocationID("tool:%67rep." + testInvocationUUID.String())
	if err != nil || parsed.ToolName != "grep" || parsed.UUID != testInvocationUUID {
		t.Fatalf("escaped owner: %v, %v", parsed, err)
	}
}

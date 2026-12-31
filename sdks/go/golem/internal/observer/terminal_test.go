package observer

import "testing"

func TestDetachDoesNotRewriteDeliveredResult(t *testing.T) {
	drops := 0
	o := Observer[int, int]{GetRaw: func() int { return 17 }, Decode: func(v int) (int, error) { return v, nil }, Drop: func() { drops++ }}
	if v, err := o.Get(); v != 17 || err != nil {
		t.Fatalf("first result %d, %v", v, err)
	}
	o.Detach()
	if v, err := o.Get(); v != 17 || err != nil || drops != 1 {
		t.Fatalf("terminal result %d, %v, drops %d", v, err, drops)
	}
}

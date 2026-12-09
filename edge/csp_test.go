// CSP hash port from Outer (stack spec §4.5): the shim's hash joins the
// enforced policy so the injection never trips the page's own CSP.
package edge

import (
	"net/http"
	"testing"
)

func cspHeaders(values ...string) http.Header {
	h := http.Header{}
	for _, v := range values {
		h.Add("Content-Security-Policy", v)
	}
	return h
}

// The effective script directive wins in order script-src-elem,
// script-src, default-src; policies without any of them stay untouched,
// and report-only policies are never touched.
func TestAppendShimCSPHash(t *testing.T) {
	const hash = "sha256-abc123"
	cases := []struct {
		name   string
		in     []string
		report string
		want   []string
	}{
		{
			name: "no csp stays absent",
			in:   nil,
			want: nil,
		},
		{
			name: "script-src wins",
			in:   []string{"script-src 'self'"},
			want: []string{"script-src 'self' 'sha256-abc123'"},
		},
		{
			name: "default-src fallback",
			in:   []string{"default-src 'self'"},
			want: []string{"default-src 'self' 'sha256-abc123'"},
		},
		{
			name: "elem beats src",
			in:   []string{"script-src-elem 'self'; script-src 'none'"},
			want: []string{"script-src-elem 'self' 'sha256-abc123';  script-src 'none'"},
		},
		{
			name: "src beats default",
			in:   []string{"script-src 'self'; default-src 'none'"},
			want: []string{"script-src 'self' 'sha256-abc123';  default-src 'none'"},
		},
		{
			name: "no script directive untouched",
			in:   []string{"img-src 'self'"},
			want: []string{"img-src 'self'"},
		},
		{
			name: "directive names match case-insensitively",
			in:   []string{"Script-Src 'self'"},
			want: []string{"Script-Src 'self' 'sha256-abc123'"},
		},
		{
			name: "multiple policies each updated",
			in:   []string{"script-src 'self'", "default-src 'none'"},
			want: []string{"script-src 'self' 'sha256-abc123'", "default-src 'none' 'sha256-abc123'"},
		},
	}
	for _, tc := range cases {
		h := cspHeaders(tc.in...)
		if tc.report != "" {
			h.Set("Content-Security-Policy-Report-Only", tc.report)
		}
		appendShimCSPHash(h, hash)
		got := h.Values("Content-Security-Policy")
		if len(got) != len(tc.want) {
			t.Fatalf("%s: policies %q, want %q", tc.name, got, tc.want)
		}
		for i := range got {
			if got[i] != tc.want[i] {
				t.Fatalf("%s: policy %q, want %q", tc.name, got[i], tc.want[i])
			}
		}
		if tc.report != "" {
			if got := h.Get("Content-Security-Policy-Report-Only"); got != tc.report {
				t.Fatalf("%s: report-only changed to %q", tc.name, got)
			}
		}
	}
}

// Report-only policies never block, so the shim hash leaves them alone.
func TestAppendShimCSPHashLeavesReportOnly(t *testing.T) {
	h := http.Header{}
	h.Set("Content-Security-Policy-Report-Only", "script-src 'self'")
	appendShimCSPHash(h, "sha256-abc123")
	if got := h.Get("Content-Security-Policy-Report-Only"); got != "script-src 'self'" {
		t.Fatalf("report-only changed to %q", got)
	}
	if got := h.Get("Content-Security-Policy"); got != "" {
		t.Fatalf("enforced policy appeared from nothing: %q", got)
	}
}

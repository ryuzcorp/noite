// Look admission widening, the signed payload flag, and the buffering
// recorder writer: recorder bytes/markers are pinned byte-for-byte
// against Outer's look path (http/proxy.rs LOOK_RECORDER_JS,
// LOOK_SKIP_CSP, LOOK_SKIP_OVERSIZE), and admission is pinned per
// state (active/sleeping/held consume; suspended/expired and the
// challenge dispatch never do).
package edge

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

const lookTestPage = "<html><head><title>T</title></head><body>hi</body></html>"

func lookTestRoute(state, raw string) Route {
	route := tenantRoute()
	route.State = state
	if raw != "" {
		route.LookTokens = []LookToken{{Hash: hashLookToken(raw), Expires: time.Now().Unix() + 60}}
	}
	return route
}

// TestLookRecorderJSPinned pins the recorder script bytes, the data
// element and the skip markers copied from Outer: if Outer's recorder
// changes, this test is the drift alarm on the Noite side.
func TestLookRecorderJSPinned(t *testing.T) {
	sum := sha256.Sum256([]byte(lookRecorderJS))
	if got := hex.EncodeToString(sum[:]); got != "764dc1614d364b1424c3c6989b23f4444d52be68ec35aa66953de23d42249b9c" {
		t.Fatalf("lookRecorderJS sha256 = %s, want the Outer-pinned digest (recorder bytes drifted)", got)
	}
	wantSnippet := "<script>" + lookRecorderJS + "</script><script type=\"application/json\" id=\"__outer_look\">{\"console\":[],\"failed\":[]}</script>"
	if got := string(lookSnippet()); got != wantSnippet {
		t.Fatalf("lookSnippet drifted:\n got %q\nwant %q", got, wantSnippet)
	}
	if lookSkipCSP != "<!--__outer_look:csp-->" || lookSkipOversize != "<!--__outer_look:oversize-->" {
		t.Fatalf("skip markers drifted: %q %q", lookSkipCSP, lookSkipOversize)
	}
	if maxLookHTMLBytes != 2*1024*1024 {
		t.Fatalf("maxLookHTMLBytes = %d, want Outer's 2 MiB", maxLookHTMLBytes)
	}
}

func TestInjectLookSnippetPositions(t *testing.T) {
	snippet := string(lookSnippet())
	cases := []struct{ name, html, wantPrefix string }{
		{"head", "<html><head><title>T</title></head>", "<html><head>" + snippet},
		{"head attrs upper", "<HTML><HEAD lang=\"en\">x", "<HTML><HEAD lang=\"en\">" + snippet},
		{"header not head", "<header>x</header>", snippet + "<header>x</header>"},
		{"no head", "<body>hi</body>", snippet + "<body>hi</body>"},
		{"empty", "", snippet},
	}
	for _, tc := range cases {
		if got := string(injectLookSnippet([]byte(tc.html))); !strings.HasPrefix(got, tc.wantPrefix) {
			t.Fatalf("%s: injected = %q, want prefix %q", tc.name, got, tc.wantPrefix)
		}
	}
}

func TestCSPBlocksInlineScript(t *testing.T) {
	cases := []struct {
		name   string
		header http.Header
		want   bool
	}{
		{"none", http.Header{}, false},
		{"script-src self", http.Header{"Content-Security-Policy": {"script-src 'self'"}}, true},
		{"script-src unsafe-inline", http.Header{"Content-Security-Policy": {"script-src 'self' 'unsafe-inline'"}}, false},
		{"elem wins over src", http.Header{"Content-Security-Policy": {"script-src 'unsafe-inline'; script-src-elem 'self'"}}, true},
		{"src wins over default", http.Header{"Content-Security-Policy": {"default-src 'unsafe-inline'; script-src 'self'"}}, true},
		{"default unsafe-inline", http.Header{"Content-Security-Policy": {"default-src 'unsafe-inline'"}}, false},
		{"no script directive", http.Header{"Content-Security-Policy": {"img-src 'self'"}}, false},
		{"report-only ignored", http.Header{"Content-Security-Policy-Report-Only": {"script-src 'self'"}}, false},
		{"one blocking policy", http.Header{"Content-Security-Policy": {"script-src 'unsafe-inline'", "script-src 'self'"}}, true},
	}
	for _, tc := range cases {
		if got := cspBlocksInlineScript(tc.header); got != tc.want {
			t.Fatalf("%s: blocks = %v, want %v", tc.name, got, tc.want)
		}
	}
}

func runLookWriter(status int, header http.Header, chunks ...[]byte) *httptest.ResponseRecorder {
	rec := httptest.NewRecorder()
	for k, vs := range header {
		for _, v := range vs {
			rec.Header().Add(k, v)
		}
	}
	w := &lookWriter{ResponseWriter: rec}
	w.WriteHeader(status)
	for _, chunk := range chunks {
		if _, err := w.Write(chunk); err != nil {
			// test helper: surface through the recorder
			rec.Header().Set("X-Look-Write-Error", err.Error())
		}
	}
	w.finish()
	return rec
}

func htmlHeader() http.Header {
	return http.Header{
		"Content-Type":            {"text/html; charset=utf-8"},
		"ETag":                    {`"v1"`},
		"Last-Modified":           {"Mon, 07 Dec 2026 00:00:00 GMT"},
		"Content-Length":          {strconv.Itoa(len(lookTestPage))},
		"Cache-Control":           {"public, max-age=60"},
		"X-Custom":                {"kept"},
		"Content-Security-Policy": {"script-src 'unsafe-inline'"},
	}
}

func TestLookWriterInjectsRecorder(t *testing.T) {
	rec := runLookWriter(http.StatusOK, htmlHeader(), []byte(lookTestPage[:20]), []byte(lookTestPage[20:]))
	body := rec.Body.String()
	if rec.Code != http.StatusOK {
		t.Fatalf("status %d", rec.Code)
	}
	if !strings.Contains(body, "id=\"__outer_look\"") {
		t.Fatalf("recorder missing: %q", body)
	}
	if !strings.Contains(body, "<head><script>") {
		t.Fatalf("recorder not first in head: %q", body)
	}
	if got := rec.Header().Get("Content-Length"); got != strconv.Itoa(len(body)) {
		t.Fatalf("content-length %q, want %d", got, len(body))
	}
	if got := rec.Header().Get("Cache-Control"); got != "no-store, private" {
		t.Fatalf("cache-control %q, want no-store, private", got)
	}
	if got := rec.Header().Get("ETag"); got != "" {
		t.Fatalf("stale etag kept: %q", got)
	}
	if got := rec.Header().Get("Last-Modified"); got != "" {
		t.Fatalf("stale last-modified kept: %q", got)
	}
	if got := rec.Header().Get("X-Custom"); got != "kept" {
		t.Fatalf("custom header lost: %q", got)
	}
}

func TestLookWriterCSPBlockMarker(t *testing.T) {
	h := htmlHeader()
	h.Set("Content-Security-Policy", "script-src 'self'")
	rec := runLookWriter(http.StatusOK, h, []byte(lookTestPage))
	body := rec.Body.String()
	if !strings.HasPrefix(body, "<!--__outer_look:csp-->") {
		t.Fatalf("csp marker not first: %q", body)
	}
	if strings.Contains(body, "id=\"__outer_look\"") {
		t.Fatalf("recorder injected under blocking CSP: %q", body)
	}
	if got := rec.Header().Get("Content-Length"); got != strconv.Itoa(len(body)) {
		t.Fatalf("content-length %q, want %d", got, len(body))
	}
	if got := rec.Header().Get("ETag"); got != "" {
		t.Fatalf("stale etag kept: %q", got)
	}
}

// Non-HTML, encoded, bodyless and upgrade responses pass through with
// headers and validators intact: only plain HTML identity bodies are
// ever edited.
func TestLookWriterPassthroughs(t *testing.T) {
	t.Run("non-html", func(t *testing.T) {
		h := http.Header{"Content-Type": {"application/json"}, "ETag": {`"v1"`}, "Content-Length": {"7"}}
		rec := runLookWriter(http.StatusOK, h, []byte(`{"a":1}`))
		if rec.Body.String() != `{"a":1}` || strings.Contains(rec.Body.String(), "__outer_look") {
			t.Fatalf("non-html changed: %q", rec.Body.String())
		}
		if rec.Header().Get("ETag") != `"v1"` || rec.Header().Get("Content-Length") != "7" {
			t.Fatalf("non-html headers changed: %v", rec.Header())
		}
	})
	t.Run("encoded html", func(t *testing.T) {
		h := htmlHeader()
		h.Set("Content-Encoding", "gzip")
		rec := runLookWriter(http.StatusOK, h, []byte("opaque-not-really-gzip"))
		if rec.Body.String() != "opaque-not-really-gzip" {
			t.Fatalf("encoded body changed: %q", rec.Body.String())
		}
		if rec.Header().Get("Content-Encoding") != "gzip" || rec.Header().Get("ETag") != `"v1"` {
			t.Fatalf("encoded headers changed: %v", rec.Header())
		}
	})
	t.Run("identity encoding edits", func(t *testing.T) {
		h := htmlHeader()
		h.Set("Content-Encoding", "identity")
		rec := runLookWriter(http.StatusOK, h, []byte(lookTestPage))
		if !strings.Contains(rec.Body.String(), "id=\"__outer_look\"") {
			t.Fatalf("identity html not injected: %q", rec.Body.String())
		}
	})
	for _, status := range []int{http.StatusSwitchingProtocols, http.StatusNoContent, http.StatusNotModified, http.StatusPartialContent} {
		status := status
		t.Run("bodyless "+strconv.Itoa(status), func(t *testing.T) {
			rec := runLookWriter(status, htmlHeader(), []byte(lookTestPage))
			if rec.Code != status {
				t.Fatalf("status %d, want %d", rec.Code, status)
			}
			if strings.Contains(rec.Body.String(), "__outer_look") {
				t.Fatalf("status %d gained a recorder", status)
			}
			if rec.Header().Get("ETag") != `"v1"` {
				t.Fatalf("status %d validators stripped on passthrough", status)
			}
		})
	}
}

func TestLookWriterOversizeDeclared(t *testing.T) {
	body := "<html><head></head><body>" + strings.Repeat("a", maxLookHTMLBytes) + "</body></html>"
	h := htmlHeader()
	h.Set("Content-Length", strconv.Itoa(len(body)))
	rec := runLookWriter(http.StatusOK, h, []byte(body))
	got := rec.Body.Bytes()
	if !bytes.HasPrefix(got, []byte(lookSkipOversize)) {
		t.Fatalf("oversize marker not first (%d bytes)", len(got))
	}
	if bytes.Contains(got, []byte("id=\"__outer_look\"")) {
		t.Fatal("recorder injected into oversize page")
	}
	wantLen := len(body) + len(lookSkipOversize)
	if rec.Header().Get("Content-Length") != strconv.Itoa(wantLen) || len(got) != wantLen {
		t.Fatalf("declared oversize length = %q (body %d), want %d", rec.Header().Get("Content-Length"), len(got), wantLen)
	}
	if !bytes.HasSuffix(got, []byte("</body></html>")) {
		t.Fatal("oversize tail changed")
	}
	if rec.Header().Get("ETag") != "" {
		t.Fatal("stale etag kept on streamed oversize")
	}
}

func TestLookWriterOversizeDiscovered(t *testing.T) {
	chunk1 := append([]byte("<html><head></head><body>"), bytes.Repeat([]byte("a"), 1500*1024)...)
	chunk2 := bytes.Repeat([]byte("b"), 600*1024)
	h := htmlHeader()
	h.Del("Content-Length")
	rec := runLookWriter(http.StatusOK, h, chunk1, chunk2)
	got := rec.Body.Bytes()
	want := append(append([]byte(lookSkipOversize), chunk1...), chunk2...)
	if !bytes.Equal(got, want) {
		t.Fatalf("discovered oversize = marker + %d page bytes, want exact stream (got %d, want %d)", len(got)-len(lookSkipOversize), len(got), len(want))
	}
	if rec.Header().Get("Content-Length") != "" {
		t.Fatalf("chunked oversize kept a length: %q", rec.Header().Get("Content-Length"))
	}
	if bytes.Contains(got, []byte("id=\"__outer_look\"")) {
		t.Fatal("recorder injected into oversize page")
	}
}

func TestLookWriterExactlyAtLimitInjects(t *testing.T) {
	prefix := "<html><head></head><body>"
	suffix := "</body></html>"
	body := prefix + strings.Repeat("a", maxLookHTMLBytes-len(prefix)-len(suffix)) + suffix
	if len(body) != maxLookHTMLBytes {
		t.Fatalf("fixture %d bytes", len(body))
	}
	h := htmlHeader()
	h.Del("Content-Length")
	rec := runLookWriter(http.StatusOK, h, []byte(body))
	if !strings.Contains(rec.Body.String(), "id=\"__outer_look\"") {
		t.Fatal("page at exactly 2 MiB was not buffered+injected")
	}
	if rec.Header().Get("Content-Length") != strconv.Itoa(rec.Body.Len()) {
		t.Fatalf("content-length %q, want %d", rec.Header().Get("Content-Length"), rec.Body.Len())
	}
}

func TestLookWriterFlushSemantics(t *testing.T) {
	// Passthrough flushes reach the client immediately.
	rec := httptest.NewRecorder()
	w := &lookWriter{ResponseWriter: rec}
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write([]byte("{}"))
	w.Flush()
	if !rec.Flushed {
		t.Fatal("passthrough flush held")
	}
	// Buffered HTML holds its flush (committing a partial page would
	// lose the injection); finish still delivers the injected page.
	rec = httptest.NewRecorder()
	for k, vs := range htmlHeader() {
		for _, v := range vs {
			rec.Header().Add(k, v)
		}
	}
	w = &lookWriter{ResponseWriter: rec}
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write([]byte(lookTestPage))
	w.Flush()
	if rec.Flushed {
		t.Fatal("buffered flush committed a partial page")
	}
	w.finish()
	if !strings.Contains(rec.Body.String(), "id=\"__outer_look\"") {
		t.Fatalf("held page not injected at finish: %q", rec.Body.String())
	}
}

// An active request presenting a valid token: fleet reached, recorder
// injected, identity forced, conditionals dropped, credential stripped
// from both carriers, validators gone. A replay serves the plain page.
func TestLookActiveAdmitsRecorderAndStrips(t *testing.T) {
	raw := "look-active-recorder-raw-1"
	testHandler(t, stateTable(lookTestRoute("active", raw)))
	var seenAE, seenINM, seenIMS, seenHeader, seenQuery, seenKept string
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		seenAE = r.Header.Get("Accept-Encoding")
		seenINM = r.Header.Get("If-None-Match")
		seenIMS = r.Header.Get("If-Modified-Since")
		seenHeader = r.Header.Get("X-Noite-Look")
		seenQuery = r.URL.Query().Get("noite_look")
		seenKept = r.URL.Query().Get("x")
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		w.Header().Set("ETag", `"v1"`)
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(lookTestPage))
		return nil
	})
	headers := map[string]string{
		"X-Noite-Look":      raw,
		"Accept-Encoding":   "gzip",
		"If-None-Match":     `"v1"`,
		"If-Modified-Since": "Mon, 07 Dec 2026 00:00:00 GMT",
	}
	w, called := serveWithNext("app.noite.localhost", "/page?x=1&noite_look="+raw, headers, next)
	if !called || w.Code != http.StatusOK {
		t.Fatalf("admitted: called=%v status=%d", called, w.Code)
	}
	if !strings.Contains(w.Body.String(), "id=\"__outer_look\"") {
		t.Fatalf("recorder missing: %q", w.Body.String())
	}
	if got := w.Header().Get("Content-Length"); got != strconv.Itoa(w.Body.Len()) {
		t.Fatalf("content-length %q, want %d", got, w.Body.Len())
	}
	if got := w.Header().Get("ETag"); got != "" {
		t.Fatalf("stale etag kept: %q", got)
	}
	if seenAE != "identity" {
		t.Fatalf("fleet saw Accept-Encoding %q, want identity", seenAE)
	}
	if seenINM != "" || seenIMS != "" {
		t.Fatalf("conditionals reached fleet: inm=%q ims=%q", seenINM, seenIMS)
	}
	if seenHeader != "" || seenQuery != "" {
		t.Fatalf("credential reached fleet: header=%q query=%q", seenHeader, seenQuery)
	}
	if seenKept != "1" {
		t.Fatalf("app param lost: %q", seenKept)
	}
	if got := w.Header().Get("Referrer-Policy"); got != "no-referrer" {
		t.Fatalf("referrer-policy %q, want no-referrer", got)
	}
	// Replay: active still serves, but nothing is admitted any more.
	w, called = serveWithNext("app.noite.localhost", "/page?x=1&noite_look="+raw, headers, next)
	if !called || w.Code != http.StatusOK {
		t.Fatalf("replay: called=%v status=%d, want plain fleet 200", called, w.Code)
	}
	if strings.Contains(w.Body.String(), "__outer_look") {
		t.Fatalf("replay gained a recorder: %q", w.Body.String())
	}
	if seenAE != "gzip" || seenINM != `"v1"` {
		t.Fatalf("replay reshaped request: ae=%q inm=%q", seenAE, seenINM)
	}
}

// Sleeping admits like active and still wakes (the wake var is set
// after admission, before the fleet).
func TestLookSleepingAdmitsAndWakes(t *testing.T) {
	raw := "look-sleeping-raw-1"
	route := lookTestRoute("sleeping", raw)
	route.Asleep = true
	testHandler(t, stateTable(route))
	var wake string
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		wake, _ = caddyhttp.GetVar(r.Context(), VarWake).(string)
		w.Header().Set("Content-Type", "text/html")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(lookTestPage))
		return nil
	})
	w, called := serveWithNext("app.noite.localhost", "/", map[string]string{"X-Noite-Look": raw}, next)
	if !called || w.Code != http.StatusOK {
		t.Fatalf("sleeping admit: called=%v status=%d", called, w.Code)
	}
	if wake != "1" {
		t.Fatalf("wake var %q, want 1", wake)
	}
	if !strings.Contains(w.Body.String(), "id=\"__outer_look\"") {
		t.Fatalf("recorder missing on sleeping admit: %q", w.Body.String())
	}
}

// Suspended and expired never admit — and never consume: the same
// token still admits once the route serves again.
func TestLookSuspendedExpiredNeverAdmitNorConsume(t *testing.T) {
	for _, tc := range []struct {
		state  string
		status int
	}{
		{StateSuspended, 451},
		{StateExpired, http.StatusGone},
	} {
		raw := "look-never-" + tc.state + "-raw"
		testHandler(t, stateTable(lookTestRoute(tc.state, raw)))
		w, called := serveRequest("app.noite.localhost", "/?noite_look="+raw, nil)
		if called || w.Code != tc.status {
			t.Fatalf("%s valid token: called=%v status=%d, want page %d", tc.state, called, w.Code, tc.status)
		}
		// Reinstall as active with the same token hash: unconsumed.
		testHandler(t, stateTable(lookTestRoute("active", raw)))
		w, called = serveRequest("app.noite.localhost", "/?noite_look="+raw, nil)
		if !called || w.Code != http.StatusOK || !strings.Contains(w.Body.String(), "id=\"__outer_look\"") {
			t.Fatalf("%s token was consumed by the page: called=%v status=%d body=%q", tc.state, called, w.Code, w.Body.String())
		}
	}
}

// Only appShape routes consume: a proxy route presenting a token
// serves plainly (token unconsumed, no recorder).
func TestLookNonAppShapeNeverConsumes(t *testing.T) {
	raw := "look-nonappshape-raw"
	route := Route{
		Kind:       KindAPI,
		Upstream:   "127.0.0.1:20011",
		LookTokens: []LookToken{{Hash: hashLookToken(raw), Expires: time.Now().Unix() + 60}},
	}
	testHandler(t, stateTable(route))
	w, called := serveRequest("app.noite.localhost", "/", map[string]string{"X-Noite-Look": raw})
	if !called || strings.Contains(w.Body.String(), "__outer_look") {
		t.Fatalf("api route: called=%v body=%q, want plain serve", called, w.Body.String())
	}
	testHandler(t, stateTable(lookTestRoute("active", raw)))
	w, called = serveRequest("app.noite.localhost", "/", map[string]string{"X-Noite-Look": raw})
	if !called || !strings.Contains(w.Body.String(), "id=\"__outer_look\"") {
		t.Fatalf("token consumed by api route: called=%v body=%q", called, w.Body.String())
	}
}

// An admitted upgrade request passes through: no identity forcing, no
// recorder, but the credential is still stripped before the fleet.
func TestLookUpgradePassthrough(t *testing.T) {
	raw := "look-upgrade-raw"
	testHandler(t, stateTable(lookTestRoute("active", raw)))
	var seenAE, seenHeader string
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		seenAE = r.Header.Get("Accept-Encoding")
		seenHeader = r.Header.Get("X-Noite-Look")
		w.Header().Set("Content-Type", "text/html")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(lookTestPage))
		return nil
	})
	headers := map[string]string{
		"X-Noite-Look":    raw,
		"Upgrade":         "websocket",
		"Connection":      "Upgrade",
		"Accept-Encoding": "gzip",
	}
	w, called := serveWithNext("app.noite.localhost", "/socket?noite_look="+raw, headers, next)
	if !called || strings.Contains(w.Body.String(), "__outer_look") {
		t.Fatalf("upgrade: called=%v body=%q, want plain passthrough", called, w.Body.String())
	}
	if seenAE != "gzip" {
		t.Fatalf("upgrade Accept-Encoding reshaped: %q", seenAE)
	}
	if seenHeader != "" {
		t.Fatalf("credential reached fleet on upgrade: %q", seenHeader)
	}
}

// HEAD is never buffered or injected.
func TestLookHeadPassthrough(t *testing.T) {
	raw := "look-head-raw"
	testHandler(t, stateTable(lookTestRoute("active", raw)))
	r := httptest.NewRequest(http.MethodHead, "http://app.noite.localhost/", nil)
	r = r.WithContext(context.WithValue(r.Context(), caddyhttp.VarsCtxKey, map[string]any{}))
	r.Header.Set("X-Noite-Look", raw)
	rec := httptest.NewRecorder()
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		w.Header().Set("Content-Type", "text/html")
		w.Header().Set("Content-Length", strconv.Itoa(len(lookTestPage)))
		w.WriteHeader(http.StatusOK)
		return nil
	})
	if err := (&EdgeRoutes{}).ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Body.Len() != 0 || strings.Contains(rec.Body.String(), "__outer_look") {
		t.Fatalf("HEAD gained a body/recorder: %q", rec.Body.String())
	}
	if rec.Header().Get("Content-Length") != strconv.Itoa(len(lookTestPage)) {
		t.Fatalf("HEAD length changed: %q", rec.Header().Get("Content-Length"))
	}
}

func lookAuthzRoute(state, raw string) func(*Route) {
	return func(route *Route) {
		route.State = state
		if raw != "" {
			route.LookTokens = []LookToken{{Hash: hashLookToken(raw), Expires: time.Now().Unix() + 60}}
		}
	}
}

func lookHTMLNext(seen *map[string]string) caddyhttp.Handler {
	return caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		if seen != nil {
			*seen = map[string]string{
				"ae":     r.Header.Get("Accept-Encoding"),
				"inm":    r.Header.Get("If-None-Match"),
				"header": r.Header.Get("X-Noite-Look"),
				"query":  r.URL.RawQuery,
				"lookq":  r.URL.Query().Get("noite_look"),
			}
		}
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(lookTestPage))
		return nil
	})
}

// The signed payload carries look:true only after consumption:
// absent for plain and invalid requests, present for the admitting
// one, absent again on replay. The credential and a reshaped
// Accept-Encoding never reach the hook (query) or stay unforced at
// the fleet for unadmitted requests.
func TestLookPayloadOnlyAfterConsumption(t *testing.T) {
	raw := "look-payload-raw"
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
	handler := authzTable(t, h, KindTenant, "proj-1", lookAuthzRoute("active", raw))
	var seen map[string]string
	next := lookHTMLNext(&seen)
	serve := func(r *http.Request) *httptest.ResponseRecorder {
		rec := httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, r, next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		return rec
	}

	// Plain request: no look key on the wire at all.
	rec := serve(authzRequest(http.MethodGet, "myapp.example", "/page?a=1"))
	if rec.Code != http.StatusOK || strings.Contains(rec.Body.String(), "__outer_look") {
		t.Fatalf("plain: status=%d body=%q", rec.Code, rec.Body.String())
	}
	c := h.capture(t)
	if c.body.Look || strings.Contains(string(c.raw), "\"look\"") {
		t.Fatalf("plain request carried look: %s", c.raw)
	}
	if seen["ae"] != "" {
		t.Fatalf("plain Accept-Encoding reshaped: %q", seen["ae"])
	}

	// Invalid token: hook still consulted, look absent, credential
	// stripped from the signed query and from the fleet, and the
	// fleet request is not reshaped.
	r := authzRequest(http.MethodGet, "myapp.example", "/page?a=1&noite_look=wrong")
	r.Header.Set("X-Noite-Look", "wrong")
	r.Header.Set("Accept-Encoding", "gzip")
	r.Header.Set("If-None-Match", `"v1"`)
	rec = serve(r)
	if rec.Code != http.StatusOK || strings.Contains(rec.Body.String(), "__outer_look") {
		t.Fatalf("invalid: status=%d body=%q", rec.Code, rec.Body.String())
	}
	c = h.capture(t)
	if c.body.Look || strings.Contains(string(c.raw), "\"look\":") {
		t.Fatalf("invalid token asserted look: %s", c.raw)
	}
	if c.body.Query != "a=1" || strings.Contains(string(c.raw), "wrong") {
		t.Fatalf("hook saw credential/query = %q raw=%s", c.body.Query, c.raw)
	}
	if seen["ae"] != "gzip" || seen["inm"] != `"v1"` || seen["header"] != "" || seen["lookq"] != "" {
		t.Fatalf("invalid token fleet view = %+v", seen)
	}

	// Valid token: look:true signed, identity forced at the fleet,
	// recorder injected, credential gone from hook and fleet.
	r = authzRequest(http.MethodGet, "myapp.example", "/page?a=1&noite_look="+raw)
	r.Header.Set("X-Noite-Look", raw)
	r.Header.Set("Accept-Encoding", "gzip")
	r.Header.Set("If-None-Match", `"v1"`)
	rec = serve(r)
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), "id=\"__outer_look\"") {
		t.Fatalf("valid: status=%d body=%q", rec.Code, rec.Body.String())
	}
	c = h.capture(t)
	if !c.body.Look || !strings.Contains(string(c.raw), "\"look\":true") {
		t.Fatalf("valid token without signed look: %s", c.raw)
	}
	if c.body.Query != "a=1" || strings.Contains(string(c.raw), raw) {
		t.Fatalf("hook saw credential: query=%q raw=%s", c.body.Query, c.raw)
	}
	if seen["ae"] != "identity" || seen["inm"] != "" || seen["header"] != "" || seen["lookq"] != "" {
		t.Fatalf("valid token fleet view = %+v", seen)
	}
	if got := rec.Header().Get("Cache-Control"); got != "no-store, private" {
		t.Fatalf("valid look cache-control = %q", got)
	}

	// Replay: look absent again, plain page.
	r = authzRequest(http.MethodGet, "myapp.example", "/page?a=1")
	r.Header.Set("X-Noite-Look", raw)
	rec = serve(r)
	if rec.Code != http.StatusOK || strings.Contains(rec.Body.String(), "__outer_look") {
		t.Fatalf("replay: status=%d body=%q", rec.Code, rec.Body.String())
	}
	c = h.capture(t)
	if c.body.Look || strings.Contains(string(c.raw), "\"look\":") {
		t.Fatalf("replay asserted look: %s", c.raw)
	}
}

// Held + valid token: the payload flag is set (state page bypassed,
// hook still decides and still sees no credential).
func TestLookPayloadHeld(t *testing.T) {
	raw := "look-payload-held-raw"
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
	handler := authzTable(t, h, KindTenant, "proj-1", lookAuthzRoute(StateHeld, raw))
	r := authzRequest(http.MethodGet, "myapp.example", "/page?noite_look="+raw+"&a=1")
	r.Header.Set("X-Noite-Look", raw)
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, lookHTMLNext(nil)); err != nil {
		t.Fatalf("serve: %v", err)
	}
	c := h.capture(t)
	if !c.body.Look || c.body.Query != "a=1" || strings.Contains(string(c.raw), raw) {
		t.Fatalf("held look identity = %+v raw=%s", c.body, c.raw)
	}
	if !strings.Contains(rec.Body.String(), "id=\"__outer_look\"") {
		t.Fatalf("held look recorder missing: %q", rec.Body.String())
	}
}

// The challenge dispatch consumes nothing and asserts nothing: the
// hook sees no look flag and no credential there, and the same token
// still admits the next ordinary request.
func TestLookChallengePathConsumesNothing(t *testing.T) {
	raw := "look-challenge-raw"
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
	handler := authzTable(t, h, KindTenant, "proj-1", lookAuthzRoute("active", raw))
	next, called := servingNext("app")

	r := authzRequest(http.MethodGet, "myapp.example", "/.noite/auth?noite_look="+raw)
	r.Header.Set("X-Noite-Look", raw)
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve challenge: %v", err)
	}
	if rec.Code != http.StatusNoContent || called.Load() {
		t.Fatalf("challenge: status=%d fleet=%v", rec.Code, called.Load())
	}
	c := h.capture(t)
	if c.body.Look || strings.Contains(string(c.raw), "\"look\":") || strings.Contains(string(c.raw), raw) {
		t.Fatalf("challenge asserted/saw look: %s", c.raw)
	}
	if c.body.Query != "" {
		t.Fatalf("challenge query carried credential: %q", c.body.Query)
	}

	// The same token still admits an ordinary request.
	r = authzRequest(http.MethodGet, "myapp.example", "/page")
	r.Header.Set("X-Noite-Look", raw)
	rec = httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, lookHTMLNext(nil)); err != nil {
		t.Fatalf("serve ordinary: %v", err)
	}
	c = h.capture(t)
	if !c.body.Look {
		t.Fatalf("ordinary after challenge lost look: %s", c.raw)
	}
	if !strings.Contains(rec.Body.String(), "id=\"__outer_look\"") {
		t.Fatalf("ordinary after challenge not recorded: %q", rec.Body.String())
	}
}

// On a held route the challenge path is not an admission either: the
// state page answers before the hook, and the token survives for an
// ordinary request.
func TestLookHeldChallengeGetsStatePage(t *testing.T) {
	raw := "look-held-challenge-raw"
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
	handler := authzTable(t, h, KindTenant, "proj-1", lookAuthzRoute(StateHeld, raw))
	next, called := servingNext("app")
	r := authzRequest(http.MethodGet, "myapp.example", "/.noite/auth")
	r.Header.Set("X-Noite-Look", raw)
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if called.Load() || h.calls.Load() != 0 || rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("held challenge: status=%d fleet=%v hook=%d, want held page", rec.Code, called.Load(), h.calls.Load())
	}
	// Ordinary request with the same token still admits.
	r = authzRequest(http.MethodGet, "myapp.example", "/page")
	r.Header.Set("X-Noite-Look", raw)
	rec = httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, lookHTMLNext(nil)); err != nil {
		t.Fatalf("serve ordinary: %v", err)
	}
	if c := h.capture(t); !c.body.Look {
		t.Fatalf("token consumed by held challenge page: %s", c.raw)
	}
}

// Suspended with a valid token never reaches the hook at all.
func TestLookSuspendedNeverReachesHook(t *testing.T) {
	raw := "look-suspended-hook-raw"
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
	handler := authzTable(t, h, KindTenant, "proj-1", lookAuthzRoute(StateSuspended, raw))
	next, called := servingNext("app")
	r := authzRequest(http.MethodGet, "myapp.example", "/page")
	r.Header.Set("X-Noite-Look", raw)
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if called.Load() || h.calls.Load() != 0 || rec.Code != 451 {
		t.Fatalf("suspended: status=%d fleet=%v hook=%d", rec.Code, called.Load(), h.calls.Load())
	}
}

// Isolated route: the cookie shim and the recorder compose — both
// scripts land in the page, the shim's CSP hash is allowlisted, and
// the length is fixed for the doubly-injected body. Under a blocking
// CSP the shim still runs (hash allowlisted) while the recorder is
// replaced by its marker.
func TestLookRecorderWithCookieIsolation(t *testing.T) {
	cspPolicy := "script-src 'self' 'unsafe-inline'"
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		w.Header().Set("Content-Security-Policy", cspPolicy)
		w.Header().Add("Set-Cookie", "foo=bar; Domain=app.noite.localhost")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(lookTestPage))
		return nil
	})
	route := lookTestRoute("active", "look-isolate-raw")
	route.Isolate = true
	testHandler(t, stateTable(route))
	w, called := serveWithNext("app.noite.localhost", "/", map[string]string{"X-Noite-Look": "look-isolate-raw"}, next)
	if !called || w.Code != http.StatusOK {
		t.Fatalf("isolated admit: called=%v status=%d", called, w.Code)
	}
	body := w.Body.String()
	if !strings.Contains(body, "id=\"__outer_look\"") {
		t.Fatalf("recorder missing on isolated page: %q", body)
	}
	if !strings.Contains(body, "__Host-n.") {
		t.Fatalf("cookie shim missing on isolated page: %q", body)
	}
	wantHash := "'" + shimCSPHash("__Host-n.") + "'"
	if got := w.Header().Get("Content-Security-Policy"); !strings.Contains(got, wantHash) {
		t.Fatalf("CSP %q missing shim hash %s", got, wantHash)
	}
	if got := w.Header().Get("Content-Length"); got != strconv.Itoa(len(body)) {
		t.Fatalf("content-length %q, want %d", got, len(body))
	}
	if got := w.Header().Get("Set-Cookie"); !strings.HasPrefix(got, "__Host-n.foo=bar") {
		t.Fatalf("set-cookie %q, want host-locked rewrite", got)
	}

	// Blocking CSP: shim still injected (hash allowlisted), recorder
	// replaced by its marker, length still exact.
	cspPolicy = "script-src 'self'"
	route = lookTestRoute("active", "look-isolate-csp-raw")
	route.Isolate = true
	testHandler(t, stateTable(route))
	w, called = serveWithNext("app.noite.localhost", "/", map[string]string{"X-Noite-Look": "look-isolate-csp-raw"}, next)
	if !called || w.Code != http.StatusOK {
		t.Fatalf("isolated csp: called=%v status=%d", called, w.Code)
	}
	body = w.Body.String()
	if !strings.HasPrefix(body, "<!--__outer_look:csp-->") {
		t.Fatalf("csp marker not first on isolated page: %q", body)
	}
	if strings.Contains(body, "id=\"__outer_look\"") {
		t.Fatalf("recorder injected under blocking CSP on isolated page: %q", body)
	}
	if !strings.Contains(body, "__Host-n.") {
		t.Fatalf("cookie shim missing under blocking CSP: %q", body)
	}
	if got := w.Header().Get("Content-Length"); got != strconv.Itoa(len(body)) {
		t.Fatalf("csp content-length %q, want %d", got, len(body))
	}
}

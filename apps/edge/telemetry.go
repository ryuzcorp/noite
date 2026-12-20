// Browser telemetry at the edge (stack spec §4.5), ported from Outer's
// http/proxy.rs telemetry path: the injected c.js tag, its CSP
// treatment, the script serve, and the /_outer/b beacon hand-back to the
// runner's loopback intake.
//
// Order of operations lives in ServeHTTP: the script and the beacon are
// answered after the non-active state page but before limits, hook
// dispatch for ordinary pages, wake and the fleet — so neither ever
// wakes an app or spends a budget. The beacon (flag on) reuses the one
// signed hook authorization by path; on allow it is handed back to the
// runner with edge-overwritten identity headers. Injection wraps the
// downstream writer only after that hook has allowed, and only for
// eligible GET HTML navigations that are not look-admitted.
package edge

import (
	"bytes"
	"crypto/sha256"
	_ "embed"
	"encoding/hex"
	"io"
	"net/http"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"
)

// The telemetry script, byte-for-byte Outer's crates/outer/src/http/
// c_js.js (embedded there via include_str!), vendored here as c_js.txt
// so repo JS linting does not grade Outer's minified bytes; the served
// Content-Type stays JavaScript. Pinned by TestTelemetryScriptPinned:
// if Outer's script changes, this copy and its hash must change with
// it in the same slice.
//
//go:embed c_js.txt
var cJSScript []byte

// cJSHash is sha256(c_js.txt) hex, first 12 chars — the cache-busting
// `v` value in the injected tag, exactly Outer's C_JS_HASH.
var cJSHash = func() string {
	sum := sha256.Sum256(cJSScript)
	return hex.EncodeToString(sum[:])[:12]
}()

// cJSTag is the injected script element (Outer's C_JS_TAG bytes).
var cJSTag = []byte(`<script src="/_outer/c.js?v=` + cJSHash + `" defer></script>`)

// Paths the edge answers itself on appShape routes. Exact match on the
// escaped path, like the challenge and report dispatches.
const (
	cJSPath    = "/_outer/c.js"
	beaconPath = "/_outer/b"
	// Trusted identity headers the edge stamps on the runner hand-back.
	beaconProjectHeader = "X-Noite-Beacon-Project"
	beaconEnvHeader     = "X-Noite-Beacon-Env"
)

// maxTelemetryScan bounds the head scan for tag injection, Outer's
// COOKIE_SHIM_SCAN_CAP: a page whose head starts deeper streams through
// untouched rather than buffering without bound.
const maxTelemetryScan = 16 * 1024

// maxBeaconBytes is the beacon body cap, enforced here before hand-back
// and again by the runner intake (Outer's BEACON_MAX_BYTES).
const maxBeaconBytes = 16 * 1024

// serveCJS answers GET /_outer/c.js from the embedded bytes: immutable
// caching (the bytes change only with the binary, and the tag pins the
// hash), any flag state — a page tagged before an opt-out still fetches
// its script, which then posts beacons the opted-out route drops. Every
// other method is refused; the script never reaches the fleet, the hook
// or a budget.
func serveCJS(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		w.Header().Set("Allow", http.MethodGet)
		w.Header().Set("Cache-Control", "no-store")
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	h := w.Header()
	h.Set("Content-Type", "application/javascript; charset=utf-8")
	h.Set("Cache-Control", "public, max-age=31536000, immutable")
	h.Set("Content-Length", strconv.Itoa(len(cJSScript)))
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write(cJSScript)
}

// acceptsHTML reports whether the request is a page navigation: its
// Accept names text/html with a non-zero quality. Wildcards and a
// missing header do not count. Ported from Outer's badge::accepts_html,
// which gates the telemetry tag identically there.
func acceptsHTML(r *http.Request) bool {
	accept := r.Header.Get("Accept")
	if accept == "" {
		return false
	}
	for _, part := range strings.Split(accept, ",") {
		params := strings.Split(part, ";")
		media := strings.TrimSpace(params[0])
		refused := false
		for _, param := range params[1:] {
			param = strings.TrimSpace(param)
			if v, ok := strings.CutPrefix(param, "q="); ok {
				if q, err := strconv.ParseFloat(strings.TrimSpace(v), 32); err == nil && q <= 0 {
					refused = true
				}
			}
		}
		if strings.EqualFold(media, "text/html") && !refused {
			return true
		}
	}
	return false
}

// telemetryEligible reports whether this request's response may carry
// the telemetry tag: the route opted in (validated fleet/env only), a
// GET page navigation that is not a protocol upgrade, and not a
// look-admitted render (the recorder owns that page; Outer suppresses
// the tag there too). The caller installs the writer only post
// hook-allow, so a gated page never gets the tag.
func telemetryEligible(route Route, r *http.Request, lookAdmitted bool) bool {
	return route.BrowserTelemetry && !lookAdmitted &&
		r.Method == http.MethodGet && acceptsHTML(r) && !isUpgradeRequest(r)
}

// tokenCoversExternalScript reports whether one CSP source token already
// allows an external script load: quoted 'self', a nonce or a hash
// source, or any bare host/scheme/wildcard source. 'unsafe-inline'
// alone gates inline scripts, never src loads, so it does not cover.
// Ported from Outer's token_covers_external_script.
func tokenCoversExternalScript(token string) bool {
	if strings.HasPrefix(token, "'") {
		lower := strings.ToLower(token)
		return lower == "'self'" ||
			strings.HasPrefix(lower, "'nonce-") ||
			strings.HasPrefix(lower, "'sha256-") ||
			strings.HasPrefix(lower, "'sha384-") ||
			strings.HasPrefix(lower, "'sha512-")
	}
	return true
}

// cspWinningTokens returns the tokens of the winning script directive
// of one policy: the first of script-src-elem, script-src, default-src
// present. ok is false when the policy names none of them.
func cspWinningTokens(policy string) (tokens []string, name string, ok bool) {
	for _, want := range []string{"script-src-elem", "script-src", "default-src"} {
		for _, directive := range strings.Split(policy, ";") {
			fields := strings.Fields(directive)
			if len(fields) > 0 && strings.EqualFold(fields[0], want) {
				return fields[1:], fields[0], true
			}
		}
	}
	return nil, "", false
}

// cspAllowsTelemetryTag reports whether every enforced policy on the
// response lets the tag land: every policy must be valid UTF-8 (a
// non-UTF-8 policy is left byte-alone, so the tag stays out rather than
// risk dropping the header) and no winning directive may carry
// 'strict-dynamic' (our tag has no nonce, so it could never run under
// one). Ported from Outer's csp_allows_telemetry_tag.
func cspAllowsTelemetryTag(h http.Header) bool {
	for _, policy := range h.Values("Content-Security-Policy") {
		if !utf8.ValidString(policy) {
			return false
		}
		if tokens, _, ok := cspWinningTokens(policy); ok {
			for _, token := range tokens {
				if strings.EqualFold(token, "'strict-dynamic'") {
					return false
				}
			}
		}
	}
	return true
}

// allowSelfInPolicy appends 'self' to the winning script directive of
// one enforced policy, or mints `script-src 'self'` when the winner is
// default-src (appending there would loosen every other directive) or
// when no script directive exists. A policy that already covers an
// external script stays byte-identical. Ported from Outer's
// allow_self_in_policy.
func allowSelfInPolicy(policy string) string {
	type directive struct {
		name   string
		tokens []string
	}
	var dirs []directive
	for _, dir := range strings.Split(policy, ";") {
		fields := strings.Fields(dir)
		if len(fields) == 0 {
			dirs = append(dirs, directive{})
			continue
		}
		dirs = append(dirs, directive{fields[0], fields[1:]})
	}
	winner := -1
	for _, want := range []string{"script-src-elem", "script-src", "default-src"} {
		for i, d := range dirs {
			if strings.EqualFold(d.name, want) {
				winner = i
				break
			}
		}
		if winner >= 0 {
			break
		}
	}
	join := func() string {
		parts := make([]string, len(dirs))
		for i, d := range dirs {
			if len(d.tokens) == 0 {
				parts[i] = d.name
			} else {
				parts[i] = d.name + " " + strings.Join(d.tokens, " ")
			}
		}
		return strings.Join(parts, "; ")
	}
	if winner >= 0 {
		for _, token := range dirs[winner].tokens {
			if tokenCoversExternalScript(token) {
				return policy
			}
		}
		if strings.EqualFold(dirs[winner].name, "default-src") {
			dirs = append(dirs, directive{"script-src", []string{"'self'"}})
			return join()
		}
		dirs[winner].tokens = append(dirs[winner].tokens, "'self'")
		return join()
	}
	dirs = append(dirs, directive{"script-src", []string{"'self'"}})
	return join()
}

// allowSelfForTelemetry extends every enforced CSP on an injected
// response. Report-only policies never block and stay alone. The
// transform runs before the downstream writer commits headers, so on
// isolate routes it lands before the cookie shim appends its own hash
// token (which would otherwise read as already covering).
func allowSelfForTelemetry(h http.Header) {
	policies := h.Values("Content-Security-Policy")
	if len(policies) == 0 {
		return
	}
	for _, policy := range policies {
		if !utf8.ValidString(policy) {
			return
		}
	}
	h.Del("Content-Security-Policy")
	for _, policy := range policies {
		h.Add("Content-Security-Policy", allowSelfInPolicy(policy))
	}
}

// injectTelemetryTag inserts the tag as the first child of <head>, or
// prepends it when the page has none. Mirrors Outer's
// inject_telemetry_tag over the existing head finder.
func injectTelemetryTag(html []byte) []byte {
	out := make([]byte, 0, len(html)+len(cJSTag))
	if pos := findHeadInsert(html); pos >= 0 {
		out = append(out, html[:pos]...)
		out = append(out, cJSTag...)
		out = append(out, html[pos:]...)
		return out
	}
	out = append(out, cJSTag...)
	out = append(out, html...)
	return out
}

type telemetryMode uint8

const (
	telemetryPass   telemetryMode = iota // headers committed, bytes stream
	telemetryBuffer                      // holding a bounded head prefix
	telemetryStream                      // committed after the prefix decision
)

// telemetryWriter buffers a bounded prefix of an eligible HTML response
// to place the telemetry tag, streaming everything after the decision
// point. Passthrough is byte- and header-identical for non-HTML,
// encoded, bodyless and CSP-blocked responses. It wraps the whole
// downstream chain (outside cookie/noindex/authz writers): its
// WriteHeader hold delays the cookie shim's CSP-hash append until after
// the telemetry 'self' transform, and its finish() runs before the
// cookie writer's so the shim still lands as the first head child.
type telemetryWriter struct {
	http.ResponseWriter
	status   int
	sawWrite bool
	mode     telemetryMode
	body     bytes.Buffer
}

func (w *telemetryWriter) WriteHeader(status int) {
	if w.sawWrite {
		return
	}
	w.sawWrite = true
	w.status = status
	h := w.ResponseWriter.Header()
	if status == http.StatusSwitchingProtocols || bodylessStatus(status) ||
		!wrapCookies(h) || responseEncoded(h) || !cspAllowsTelemetryTag(h) {
		w.mode = telemetryPass
		w.ResponseWriter.WriteHeader(status)
		return
	}
	w.mode = telemetryBuffer
}

// commitInjected transforms the headers for a tagged body and commits
// them downstream.
func (w *telemetryWriter) commitInjected() {
	h := w.ResponseWriter.Header()
	allowSelfForTelemetry(h)
	h.Del("ETag")
	h.Del("Last-Modified")
	h.Del("Content-Length")
	w.ResponseWriter.WriteHeader(w.status)
}

// commitWhole finishes a buffered whole page: tag in, exact length set
// (a downstream cookie writer re-fixes the length after its own shim).
func (w *telemetryWriter) commitWhole(page []byte) {
	h := w.ResponseWriter.Header()
	allowSelfForTelemetry(h)
	h.Del("ETag")
	h.Del("Last-Modified")
	h.Set("Content-Length", strconv.Itoa(len(page)))
	w.ResponseWriter.WriteHeader(w.status)
	_, _ = w.ResponseWriter.Write(page)
	w.mode = telemetryStream
}

func (w *telemetryWriter) Write(p []byte) (int, error) {
	if !w.sawWrite {
		w.WriteHeader(http.StatusOK)
	}
	switch w.mode {
	case telemetryBuffer:
		_, _ = w.body.Write(p)
		if findHeadInsert(w.body.Bytes()) >= 0 {
			// A declared length already satisfied means the whole page
			// is buffered: hold for finish() so it commits with an
			// exact Content-Length (Outer's whole-page framing). Any
			// other case streams from here.
			if declared, ok := declaredLength(w.ResponseWriter.Header()); ok && w.body.Len() == declared {
				return len(p), nil
			}
			page := injectTelemetryTag(w.body.Bytes())
			w.body.Reset()
			w.commitInjected()
			w.mode = telemetryStream
			if _, err := w.ResponseWriter.Write(page); err != nil {
				return 0, err
			}
		} else if w.body.Len() > maxTelemetryScan {
			w.ResponseWriter.WriteHeader(w.status)
			w.mode = telemetryStream
			if _, err := w.ResponseWriter.Write(w.body.Bytes()); err != nil {
				w.body.Reset()
				return 0, err
			}
			w.body.Reset()
		}
		return len(p), nil
	default:
		return w.ResponseWriter.Write(p)
	}
}

// finish commits a still-buffered page (the whole body fit the scan):
// the tag lands after <head> or prepended, validators stripped and the
// length fixed. A page that already streamed changed mode and this is
// a no-op.
func (w *telemetryWriter) finish() {
	if !w.sawWrite || w.mode != telemetryBuffer {
		return
	}
	page := injectTelemetryTag(w.body.Bytes())
	w.body.Reset()
	w.commitWhole(page)
}

// Flush commits the buffered prefix decision ('self' transform and
// injection when the head is already in hand, untouched otherwise) and
// forwards the flush. An empty buffer holds the flush like the look
// writer: there is nothing to commit yet.
func (w *telemetryWriter) Flush() {
	if !w.sawWrite {
		w.WriteHeader(http.StatusOK)
	}
	if w.mode == telemetryBuffer && w.body.Len() > 0 {
		if findHeadInsert(w.body.Bytes()) >= 0 {
			page := injectTelemetryTag(w.body.Bytes())
			w.body.Reset()
			w.commitInjected()
			_, _ = w.ResponseWriter.Write(page)
		} else {
			w.ResponseWriter.WriteHeader(w.status)
			_, _ = w.ResponseWriter.Write(w.body.Bytes())
			w.body.Reset()
		}
		w.mode = telemetryStream
	}
	if f, ok := w.ResponseWriter.(http.Flusher); ok {
		f.Flush()
	}
}

// Unwrap exposes the underlying writer to http.ResponseController.
func (w *telemetryWriter) Unwrap() http.ResponseWriter { return w.ResponseWriter }

// beaconClient hands allowed beacons to the runner intake over
// loopback: no proxy, no redirects to follow, keep-alives off (one
// visitor event per connection, like the hook transport).
var beaconClient = &http.Client{
	Timeout: 10 * time.Second,
	Transport: &http.Transport{
		Proxy:             nil,
		DisableKeepAlives: true,
	},
}

// serveBeacon answers POST /_outer/b on an appShape route. Dispatched
// after the non-active state page (those serve the page, nothing is
// recorded) and before the fleet: an opted-out route drops to 204
// without hook or backend spend; otherwise the signed hook decides with
// an explicit beacon claim — deny and failure mirror
// the ordinary hook answers — and an allow hands the beacon to the
// runner intake. It never spends an edge budget and never wakes.
func serveBeacon(w http.ResponseWriter, r *http.Request, route Route, authz *authzRuntime, lookAdmitted bool, apiUpstream, edgeSecret string) {
	h := w.Header()
	if !route.BrowserTelemetry {
		h.Set("Cache-Control", "no-store")
		w.WriteHeader(http.StatusNoContent)
		return
	}
	if authz != nil {
		if route.ProjectID == "" {
			failAuthzClosed(w)
			return
		}
		// Commit to the non-forwarding dispatch in the signed body. A
		// path alone can also name an app route on an older edge.
		out, err := authz.authorize(r.Context(), r, route, nil, authzClaims{look: lookAdmitted, beacon: true})
		if err != nil {
			failAuthzClosed(w)
			return
		}
		if !out.allow {
			writeAuthzOutcome(w, out)
			return
		}
	}
	if route.ProjectID == "" || !validUpstream(apiUpstream) {
		h.Set("Cache-Control", "no-store")
		http.Error(w, "beacon unavailable", http.StatusServiceUnavailable)
		return
	}
	body, err := io.ReadAll(io.LimitReader(r.Body, maxBeaconBytes+1))
	if err != nil {
		h.Set("Cache-Control", "no-store")
		http.Error(w, "beacon unavailable", http.StatusServiceUnavailable)
		return
	}
	if len(body) > maxBeaconBytes {
		h.Set("Cache-Control", "no-store")
		http.Error(w, "beacon too large", http.StatusRequestEntityTooLarge)
		return
	}
	outReq, err := http.NewRequestWithContext(r.Context(), http.MethodPost,
		"http://"+apiUpstream+"/v1/edge/beacon", bytes.NewReader(body))
	if err != nil {
		h.Set("Cache-Control", "no-store")
		http.Error(w, "beacon unavailable", http.StatusServiceUnavailable)
		return
	}
	// Preserve the visitor's Host and headers (Origin, Sec-Fetch-Site,
	// User-Agent, Cookie drive the intake's same-host proof and drops),
	// then overwrite the trusted identity: a visitor copy of any of
	// these is never forwarded.
	outReq.Header = r.Header.Clone()
	for _, name := range []string{
		"Connection", "Keep-Alive", "Proxy-Authenticate", "Proxy-Authorization",
		"Te", "Trailer", "Transfer-Encoding", "Upgrade", "X-Noite-Look",
	} {
		outReq.Header.Del(name)
	}
	outReq.Host = r.Host
	outReq.Header.Set(beaconProjectHeader, route.ProjectID)
	if route.EnvironmentID != "" {
		outReq.Header.Set(beaconEnvHeader, route.EnvironmentID)
	} else {
		outReq.Header.Del(beaconEnvHeader)
	}
	outReq.Header.Set(edgeSecretHeader, edgeSecret)
	if ip := clientIP(r); ip != "" {
		outReq.Header.Set("X-Noite-Client-Ip", ip)
	} else {
		outReq.Header.Del("X-Noite-Client-Ip")
	}
	outReq.ContentLength = int64(len(body))

	resp, err := beaconClient.Do(outReq)
	if err != nil {
		h.Set("Cache-Control", "no-store")
		http.Error(w, "beacon unavailable", http.StatusServiceUnavailable)
		return
	}
	defer resp.Body.Close()
	for name, values := range resp.Header {
		for _, value := range values {
			h.Add(name, value)
		}
	}
	w.WriteHeader(resp.StatusCode)
	_, _ = io.Copy(w, io.LimitReader(resp.Body, 64*1024))
}

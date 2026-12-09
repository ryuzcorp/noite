// External edge-authorization hook (stack spec §4.4/§4.5, hosted tenancy).
//
// A hosted instance's edge can be configured (operator env, carried to this
// module in the pushed route table) to ask a loopback product service —
// Outer — whether one validated app request may proceed. The hook knows no
// product policy: it answers allow, refusal, or a redirect/challenge, and
// the edge enforces the answer before any wake or fleet forwarding.
//
// Trust boundary:
//   - The endpoint is a literal loopback URL (`http://127.0.0.1:<port>/…`):
//     no DNS, no https, no userinfo, no redirects, no env proxy.
//   - The request is HMAC-SHA256 signed with an operator secret separate
//     from every platform token. The body carries only edge-minted identity
//     (project id from the validated route, host, surface, method/path/query,
//     Caddy-attested client IP, and only the operator-reserved auth cookies).
//     No client header — Authorization, Cookie jars, Forwarded,
//     X-Forwarded-*, identity headers — is copied into it.
//   - Only 204 allows. A small closed status set is passed back with a
//     bounded body and an allowlisted header set; anything else fails closed
//     with 503 and never exposes the hook's body.
//   - Hook-owned and authorized app responses are private, no-store.
package edge

import (
	"bytes"
	"context"
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
	"time"

	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

const (
	// maxAuthzResponse bounds the hook answer body the edge buffers.
	maxAuthzResponse = 8 * 1024
	// maxAuthzForm bounds a challenge form the edge forwards.
	maxAuthzForm = 8 * 1024
	// authzHeaderVersion identifies the wire contract.
	authzHeaderVersion = "1"
)

// Authz is the wire config the runner renders into the table (mirrors
// `EdgeAuthWire` in apps/runner/src/host/edge_table.rs). It is operator
// config, never tenant env or a log line.
type Authz struct {
	URL           string   `json:"url"`
	Secret        string   `json:"secret"`
	TimeoutMS     int      `json:"timeout_ms,omitempty"`
	Cookies       []string `json:"cookies,omitempty"`
	ChallengePath string   `json:"challenge_path,omitempty"`
}

// authzPayload is the signed request body. Field order is the pinned v1
// contract; JSON object order is not semantically meaningful, but tests
// pin the wire fields so Outer cannot silently drift.
type authzPayload struct {
	Version   int               `json:"version"`
	RequestID string            `json:"request_id"`
	ProjectID string            `json:"project_id"`
	Host      string            `json:"host"`
	Surface   string            `json:"surface"`
	Method    string            `json:"method"`
	Path      string            `json:"path"`
	Query     string            `json:"query"`
	ClientIP  string            `json:"client_ip"`
	Cookies   map[string]string `json:"cookies,omitempty"`
	Form      string            `json:"form,omitempty"`
}

// authzRuntime is the compiled hook: a literal loopback URL, the signing
// key, the reserved cookie set and a client that never follows redirects
// and never consults proxy environment variables.
type authzRuntime struct {
	url       *url.URL
	secret    string
	timeout   time.Duration
	cookies   map[string]bool
	challenge string
	client    *http.Client
}

// authzOutcome is one hook answer that may be forwarded to the visitor.
type authzOutcome struct {
	allow  bool
	status int
	header http.Header
	body   []byte
}

// compileAuthz validates and builds the runtime for table t. A malformed
// hook config refuses the whole table, so an old table keeps serving
// rather than arming a hook that cannot be trusted.
func (t *Table) compileAuthz() error {
	t.auth = nil
	if t.Authz == nil {
		return nil
	}
	a := t.Authz
	u, err := url.Parse(a.URL)
	if err != nil {
		return fmt.Errorf("edge: authz URL is not a loopback URL")
	}
	literal := u.Hostname() == "127.0.0.1" || u.Hostname() == "::1"
	if u.Scheme != "http" || !literal || u.Port() == "" || u.User != nil ||
		u.RawQuery != "" || u.Fragment != "" || !strings.HasPrefix(u.Path, "/") {
		return fmt.Errorf("edge: authz URL must be http://127.0.0.1:<port>/<path> or http://[::1]:<port>/<path>")
	}
	if strings.TrimSpace(a.Secret) == "" {
		return fmt.Errorf("edge: authz secret is required")
	}
	timeout := time.Duration(a.TimeoutMS) * time.Millisecond
	if a.TimeoutMS == 0 {
		timeout = 2 * time.Second
	}
	if timeout < 100*time.Millisecond || timeout > 10*time.Second {
		return fmt.Errorf("edge: authz timeout must be 100-10000 ms")
	}
	cookies := make(map[string]bool, len(a.Cookies))
	for _, name := range a.Cookies {
		if !validAuthzCookie(name) {
			return fmt.Errorf("edge: authz cookie names must be `__Host-` tokens")
		}
		if cookies[name] {
			return fmt.Errorf("edge: authz cookie names must be unique")
		}
		cookies[name] = true
	}
	if a.ChallengePath != "" {
		if !validChallengePath(a.ChallengePath) {
			return fmt.Errorf("edge: authz challenge path is not canonical")
		}
		prefix := t.StatePrefix
		if prefix == "" {
			prefix = "/.noite"
		}
		if a.ChallengePath != prefix && !strings.HasPrefix(a.ChallengePath, prefix+"/") {
			return fmt.Errorf("edge: authz challenge path must sit under the state prefix")
		}
	}
	t.auth = &authzRuntime{
		url:       u,
		secret:    a.Secret,
		timeout:   timeout,
		cookies:   cookies,
		challenge: a.ChallengePath,
		client: &http.Client{
			Timeout: timeout,
			// Never follow: a redirect is a decision, not an instruction.
			CheckRedirect: func(*http.Request, []*http.Request) error {
				return http.ErrUseLastResponse
			},
			Transport: &http.Transport{
				// nil means no proxy from the environment: the endpoint is
				// a literal loopback address and must stay one.
				Proxy:              nil,
				DisableKeepAlives:  true,
				DisableCompression: true,
			},
		},
	}
	return nil
}

// validAuthzCookie admits a host-locked cookie token. `__Host-` is
// required so the browser can never deliver the value to a sibling host.
func validAuthzCookie(name string) bool {
	if rest, ok := strings.CutPrefix(name, hostPrefix); !ok || rest == "" {
		return false
	}
	for i := range len(name) {
		c := name[i]
		if c <= ' ' || c >= 0x7f || c == ';' || c == ',' || c == '=' || c == '"' || c == '\\' {
			return false
		}
	}
	return true
}

// validChallengePath accepts one canonical, percent-free path: exact
// matching only, so no prefix, dot segment, encoded separator or query can
// widen what the hook owns.
func validChallengePath(path string) bool {
	if !strings.HasPrefix(path, "/") || path == "/" || strings.Contains(path, "//") {
		return false
	}
	if strings.ContainsAny(path, "?#%\\") {
		return false
	}
	for _, r := range path {
		if r < 0x20 || r == 0x7f {
			return false
		}
	}
	for _, seg := range strings.Split(path, "/") {
		if seg == "." || seg == ".." {
			return false
		}
	}
	return true
}

// appShape reports whether the route is a tenant app or a hosted preview —
// the routes the external hook can authorize.
func (m Mode) appShape() bool {
	return m.shape == ShapeFleet || m.shape == ShapeEnv || m.shape == ShapeParked
}

// authzEnabled reports whether the table arms the hook.
func (t *Table) authzEnabled() bool { return t != nil && t.auth != nil }

// isChallenge reports whether a request path is the configured
// hook-owned challenge path (exact match, never a prefix).
func (a *authzRuntime) isChallenge(path string) bool {
	return a != nil && a.challenge != "" && path == a.challenge
}

// reservedSet returns the configured cookie names (nil-safe: native routes
// have no hook).
func (a *authzRuntime) reservedSet() map[string]bool {
	if a == nil {
		return nil
	}
	return a.cookies
}

// authorize asks the hook about one request. form is sent only for a
// challenge POST; every ordinary app check sends no body at all.
func (a *authzRuntime) authorize(ctx context.Context, r *http.Request, route Route, form []byte) (authzOutcome, error) {
	ip := clientIP(r)
	if ip == "" {
		return authzOutcome{}, errors.New("edge: authz has no attested client ip")
	}
	requestID, err := newRequestID()
	if err != nil {
		return authzOutcome{}, err
	}
	payload := authzPayload{
		Version:   1,
		RequestID: requestID,
		ProjectID: route.ProjectID,
		Host:      normalizeHost(r.Host),
		Surface:   "live",
		Method:    r.Method,
		Path:      r.URL.EscapedPath(),
		Query:     r.URL.RawQuery,
		ClientIP:  ip,
		Cookies:   reservedRequestCookies(r.Header.Get("Cookie"), a.cookies),
	}
	if route.Kind == KindEnv || route.Kind == KindEnvPark {
		payload.Surface = "preview"
	}
	if form != nil {
		payload.Form = base64.StdEncoding.EncodeToString(form)
	}
	body, err := json.Marshal(payload)
	if err != nil {
		return authzOutcome{}, err
	}
	timestamp := fmt.Sprintf("%d", time.Now().Unix())
	sig := signAuthz(a.secret, timestamp, body)

	req, err := http.NewRequestWithContext(ctx, http.MethodPost, a.url.String(), bytes.NewReader(body))
	if err != nil {
		return authzOutcome{}, err
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("User-Agent", "noite-edge-auth/1")
	req.Header.Set("X-Noite-Edge-Auth", authzHeaderVersion)
	req.Header.Set("X-Noite-Edge-Auth-Timestamp", timestamp)
	req.Header.Set("X-Noite-Edge-Auth-Signature", "sha256="+sig)

	resp, err := a.client.Do(req)
	if err != nil {
		return authzOutcome{}, err
	}
	defer resp.Body.Close()
	answer, err := io.ReadAll(io.LimitReader(resp.Body, maxAuthzResponse+1))
	if err != nil {
		return authzOutcome{}, err
	}
	if len(answer) > maxAuthzResponse {
		return authzOutcome{}, errors.New("edge: authz response too large")
	}
	switch resp.StatusCode {
	case http.StatusNoContent:
		return authzOutcome{allow: true}, nil
	case http.StatusMovedPermanently, http.StatusFound, http.StatusSeeOther,
		http.StatusTemporaryRedirect, http.StatusPermanentRedirect,
		http.StatusUnauthorized, http.StatusForbidden, http.StatusNotFound,
		http.StatusTooManyRequests, http.StatusUnavailableForLegalReasons:
		return authzOutcome{
			status: resp.StatusCode,
			header: sanitizeAuthzHeaders(resp.Header, a.cookies),
			body:   answer,
		}, nil
	default:
		// Missing or invalid decision: fail closed, never forward the
		// hook's status or body.
		return authzOutcome{}, errors.New("edge: authz decision is not allow/control")
	}
}

// signAuthz is `sha256=<hex HMAC_SHA256(secret, timestamp + "." + body)>`.
func signAuthz(secret, timestamp string, body []byte) string {
	mac := hmac.New(sha256.New, []byte(secret))
	mac.Write([]byte(timestamp))
	mac.Write([]byte("."))
	mac.Write(body)
	return hex.EncodeToString(mac.Sum(nil))
}

// newRequestID mints a fresh dedupe key for the hook. A failure is a
// request failure: an identity without its nonce is not sent.
func newRequestID() (string, error) {
	var raw [16]byte
	if _, err := rand.Read(raw[:]); err != nil {
		return "", fmt.Errorf("edge: no request id: %w", err)
	}
	return hex.EncodeToString(raw[:]), nil
}

// clientIP is the address Caddy attested after trusted_proxies. Empty is
// a configuration failure and fails the request closed via the hook's
// refusal (the field is still signed, never guessed from headers).
func clientIP(r *http.Request) string {
	ip, _ := caddyhttp.GetVar(r.Context(), caddyhttp.ClientIPVarKey).(string)
	return ip
}

// reservedRequestCookies extracts only the configured reserved names from
// a request Cookie header. The app's own cookies never reach the hook.
func reservedRequestCookies(merged string, reserved map[string]bool) map[string]string {
	if merged == "" || len(reserved) == 0 {
		return nil
	}
	out := map[string]string{}
	for _, pair := range strings.Split(merged, ";") {
		pair = strings.TrimSpace(pair)
		if pair == "" {
			continue
		}
		name, value, ok := strings.Cut(pair, "=")
		if !ok {
			continue
		}
		name = strings.TrimSpace(name)
		if reserved[name] {
			if _, seen := out[name]; !seen {
				out[name] = value
			}
		}
	}
	if len(out) == 0 {
		return nil
	}
	return out
}

// sanitizeAuthzHeaders applies the response-header allowlist: a rooted
// same-origin relative Location, only reserved Set-Cookie names (host
// locked), and a plain text/html Content-Type. Everything else is dropped.
func sanitizeAuthzHeaders(h http.Header, reserved map[string]bool) http.Header {
	out := http.Header{}
	if loc := h.Get("Location"); safeAuthzLocation(loc) {
		out.Set("Location", loc)
	}
	for _, cookie := range h.Values("Set-Cookie") {
		if cleaned := sanitizeAuthzCookie(cookie, reserved); cleaned != "" {
			out.Add("Set-Cookie", cleaned)
		}
	}
	if ct := h.Get("Content-Type"); allowedAuthzContentType(ct) {
		out.Set("Content-Type", ct)
	}
	return out
}

// safeAuthzLocation keeps only a rooted relative path: no scheme/host, no
// protocol-relative `//`, no backslash, controls, or encoded separators
// that a browser would decode into either.
func safeAuthzLocation(loc string) bool {
	if loc == "" || !strings.HasPrefix(loc, "/") || strings.HasPrefix(loc, "//") {
		return false
	}
	lower := strings.ToLower(loc)
	if strings.Contains(lower, "%2f") || strings.Contains(lower, "%5c") ||
		strings.Contains(lower, "%00") || strings.Contains(lower, "%2e") {
		return false
	}
	for _, r := range loc {
		if r < 0x20 || r == 0x7f || r == '\\' {
			return false
		}
	}
	for _, seg := range strings.Split(loc, "/") {
		if seg == "." || seg == ".." {
			return false
		}
	}
	return true
}

// allowedAuthzContentType admits only the two harmless text types.
func allowedAuthzContentType(ct string) bool {
	base := strings.TrimSpace(strings.ToLower(strings.SplitN(ct, ";", 2)[0]))
	return base == "text/plain" || base == "text/html"
}

// sanitizeAuthzCookie forwards one hook Set-Cookie only when its name is a
// configured `__Host-` reservation, dropping Domain and forcing Path=/
// and Secure so the value cannot leak to a sibling host.
func sanitizeAuthzCookie(value string, reserved map[string]bool) string {
	attrs := splitAttrs(value)
	if len(attrs) == 0 {
		return ""
	}
	head := trimWS(attrs[0])
	name, val, ok := strings.Cut(head, "=")
	if !ok {
		return ""
	}
	name, val = trimWS(name), trimWS(val)
	if !reserved[name] {
		return ""
	}
	var out strings.Builder
	out.WriteString(name)
	out.WriteByte('=')
	out.WriteString(val)
	out.WriteString("; Path=/; Secure")
	for _, attr := range attrs[1:] {
		kept := trimWS(attr)
		if kept == "" {
			continue
		}
		lower := strings.ToLower(attrName(kept))
		if lower == "domain" || lower == "path" || lower == "secure" {
			continue
		}
		if isKeptAttr(kept) {
			out.WriteString("; ")
			out.WriteString(kept)
		}
	}
	return out.String()
}

// writeAuthzOutcome serves a refusal/control answer with bounded body and
// no shared caching.
func writeAuthzOutcome(w http.ResponseWriter, out authzOutcome) {
	h := w.Header()
	for name, values := range out.header {
		for _, value := range values {
			h.Add(name, value)
		}
	}
	h.Set("Cache-Control", "no-store")
	h.Set("Vary", "Cookie")
	w.WriteHeader(out.status)
	if len(out.body) > 0 {
		_, _ = w.Write(out.body)
	}
}

// failAuthzClosed answers 503 with no detail from the hook and no cache.
func failAuthzClosed(w http.ResponseWriter) {
	w.Header().Set("Cache-Control", "no-store")
	w.Header().Set("Vary", "Cookie")
	http.Error(w, "authorization unavailable", http.StatusServiceUnavailable)
}

// authzWriter forces private, no-store on an authorized app response and
// drops every Set-Cookie for a reserved auth name, even on custom domains.
type authzWriter struct {
	http.ResponseWriter
	reserved map[string]bool
	wrote    bool
}

func (w *authzWriter) WriteHeader(status int) {
	if w.wrote {
		return
	}
	w.wrote = true
	h := w.ResponseWriter.Header()
	h.Set("Cache-Control", "private, no-store")
	dropReservedSetCookies(h, w.reserved)
	w.ResponseWriter.WriteHeader(status)
}

func (w *authzWriter) Write(p []byte) (int, error) {
	if !w.wrote {
		w.WriteHeader(http.StatusOK)
	}
	return w.ResponseWriter.Write(p)
}

// Flush forwards the flush.
func (w *authzWriter) Flush() {
	if !w.wrote {
		w.WriteHeader(http.StatusOK)
	}
	if f, ok := w.ResponseWriter.(http.Flusher); ok {
		f.Flush()
	}
}

// dropReservedSetCookies removes every hook-reserved name from a response.
func dropReservedSetCookies(h http.Header, reserved map[string]bool) {
	if len(reserved) == 0 {
		return
	}
	values := h.Values("Set-Cookie")
	if len(values) == 0 {
		return
	}
	h.Del("Set-Cookie")
	for _, value := range values {
		head := value
		if i := strings.IndexByte(head, ';'); i >= 0 {
			head = head[:i]
		}
		name, _, ok := strings.Cut(trimWS(head), "=")
		if ok && reserved[trimWS(name)] {
			continue
		}
		h.Add("Set-Cookie", value)
	}
}

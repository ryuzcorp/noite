// External edge-authorization hook (stack spec §4.4/§4.5, hosted tenancy).
//
// A hosted instance's edge can be configured (operator env, carried to this
// module in the pushed route table) to ask a loopback product service —
// Outer — whether one validated app request may proceed. The hook knows no
// product policy: it answers allow, refusal, or a redirect/challenge, and
// the edge enforces the answer before any wake or fleet forwarding.
//
// Trust boundary:
//   - The endpoint is an absolute Unix-socket path in a parent directory
//     with no group/other access. There is no TCP form, no fallback, no
//     redirect following and no environment proxy.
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
	"net"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

const (
	// maxAuthzResponse bounds the hook answer body the edge buffers.
	maxAuthzResponse = 8 * 1024
	// maxAuthzForm bounds a challenge form the edge forwards.
	maxAuthzForm = 8 * 1024
	// maxReportForm bounds an abuse-report POST body the edge forwards. It
	// is larger than a challenge form but still leaves the base64 payload
	// under maxAuthzRequest.
	maxReportForm = 16 * 1024
	// maxReportRetryAfter bounds a report 429's Retry-After to Outer's
	// one-hour report window.
	maxReportRetryAfter = 3600
	// maxAuthzRequest matches the authority's 32 KiB request cap: a larger
	// identity fails closed here instead of becoming an unsigned 413.
	maxAuthzRequest = 32 * 1024
	// authzHeaderVersion identifies the wire contract.
	authzHeaderVersion = "2"
	// authzResource is the one HTTP resource on the Unix socket.
	authzResource = "/v1/edge-auth"
	// authzResponseSignature authenticates the hook's answer.
	authzResponseSignature = "X-Noite-Edge-Auth-Response-Signature"
)

// Authz is the wire config the runner renders into the table (mirrors
// `EdgeAuthWire` in apps/runner/src/host/edge_table.rs). It is operator
// config, never tenant env or a log line.
type Authz struct {
	// Socket is an absolute path to the operator's Unix socket. There is no
	// TCP fallback: a missing/unsafe socket fails closed.
	Socket        string   `json:"socket"`
	Secret        string   `json:"secret"`
	TimeoutMS     int      `json:"timeout_ms,omitempty"`
	Cookies       []string `json:"cookies,omitempty"`
	ChallengePath string   `json:"challenge_path,omitempty"`
	// ReportPath is the optional canonical operator path whose GET/POST is
	// carried to the authority as an abuse report. Empty disables report
	// routing and leaves the table (and ordinary behavior) unchanged.
	ReportPath string `json:"report_path,omitempty"`
	// OwnerUID is the configured trusted owner of the socket parent (0 =
	// unset: root or this process only).
	OwnerUID uint32 `json:"owner_uid,omitempty"`
}

// authzPayload is the signed request body. Field order is the pinned v2
// contract; JSON object order is not semantically meaningful, but tests
// pin the wire fields so Outer cannot silently drift.
type authzPayload struct {
	Version     int               `json:"version"`
	RequestID   string            `json:"request_id"`
	ProjectID   string            `json:"project_id"`
	Host        string            `json:"host"`
	Surface     string            `json:"surface"`
	Method      string            `json:"method"`
	Path        string            `json:"path"`
	EscapedPath string            `json:"escaped_path"`
	Query       string            `json:"query"`
	ClientIP    string            `json:"client_ip"`
	Cookies     map[string]string `json:"cookies,omitempty"`
	Form        string            `json:"form,omitempty"`
	// Look is true only when this request consumed a valid one-time
	// look token at the edge (see admitLookToken). Omitted otherwise,
	// so plain requests keep the exact v2 wire shape. The hook may use
	// it to bypass its PIN gate only — never age, moderation, host,
	// generation, ingress or fence checks (Outer-side policy).
	Look bool `json:"look,omitempty"`
}

// authzRuntime is the compiled hook: the Unix socket, the signing key, the
// reserved cookie set and a client that never follows redirects and never
// consults proxy environment variables.
type authzRuntime struct {
	socket     string
	secret     string
	timeout    time.Duration
	cookies    map[string]bool
	challenge  string
	reportPath string
	ownerUID   uint32
	client     *http.Client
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
	socket := a.Socket
	if !validAuthzSocket(socket) {
		return fmt.Errorf("edge: authz socket must be an absolute, clean path")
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
	prefix := strings.TrimRight(t.StatePrefix, "/")
	if prefix == "" {
		prefix = "/.noite"
	}
	if a.ChallengePath != "" {
		if !validChallengePath(a.ChallengePath) {
			return fmt.Errorf("edge: authz challenge path is not canonical")
		}
		if a.ChallengePath != prefix && !strings.HasPrefix(a.ChallengePath, prefix+"/") {
			return fmt.Errorf("edge: authz challenge path must sit under the state prefix")
		}
	}
	if a.ReportPath != "" {
		// The report is a strict subpath of the reserved prefix: exact
		// match only, so no prefix, encoded alias or dot segment widens it,
		// and it can never collide with the challenge.
		if !validChallengePath(a.ReportPath) {
			return fmt.Errorf("edge: authz report path is not canonical")
		}
		if !strings.HasPrefix(a.ReportPath, prefix+"/") {
			return fmt.Errorf("edge: authz report path must sit under the state prefix")
		}
		if a.ChallengePath != "" && a.ReportPath == a.ChallengePath {
			return fmt.Errorf("edge: authz report path must differ from the challenge path")
		}
	}
	sock := socket
	ownerUID := a.OwnerUID
	transport := &http.Transport{
		// No proxy, and the only dialable address is the configured Unix
		// socket: neither TCP nor the environment can substitute one.
		Proxy:             nil,
		DisableKeepAlives: true,
		DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
			if err := checkAuthzSocket(sock, ownerUID); err != nil {
				return nil, err
			}
			var d net.Dialer
			return d.DialContext(ctx, "unix", sock)
		},
	}
	t.auth = &authzRuntime{
		socket:     socket,
		secret:     a.Secret,
		timeout:    timeout,
		cookies:    cookies,
		challenge:  a.ChallengePath,
		reportPath: a.ReportPath,
		ownerUID:   ownerUID,
		client: &http.Client{
			Timeout: timeout,
			// Never follow: a redirect is a decision, not an instruction.
			CheckRedirect: func(*http.Request, []*http.Request) error {
				return http.ErrUseLastResponse
			},
			Transport: transport,
		},
	}
	return nil
}

// validAuthzSocket admits only an absolute, already-clean path: no `..`,
// no NUL, no relative form.
func validAuthzSocket(path string) bool {
	if path == "" || !filepath.IsAbs(path) || strings.ContainsRune(path, 0) {
		return false
	}
	return filepath.Clean(path) == path
}

// checkAuthzSocketParent enforces the protected mount: a real directory
// owned by root or this process, with no group/other permission bits, so a
// fleet or build uid can neither traverse it nor replace the socket.
func checkAuthzSocketParent(socket string, configured uint32) error {
	parent := filepath.Dir(socket)
	info, err := os.Lstat(parent)
	if err != nil || !info.IsDir() || info.Mode()&os.ModeSymlink != 0 {
		return fmt.Errorf("edge: authz socket parent must be a real directory")
	}
	if info.Mode().Perm()&0o077 != 0 {
		return fmt.Errorf("edge: authz socket parent must not be group/other accessible")
	}
	if !trustedParentOwner(info, configured) {
		return fmt.Errorf("edge: authz socket parent owner is not trusted")
	}
	return nil
}

// trustedParentOwner accepts only root, this process's effective uid, or
// the operator-pinned owner uid (the co-located authority's user). A fleet
// or build uid is never trusted unless the operator pins it explicitly,
// which the docs forbid.
func trustedParentOwner(info os.FileInfo, configured uint32) bool {
	st, ok := info.Sys().(*syscall.Stat_t)
	if !ok {
		return false
	}
	return trustedOwner(st.Uid, uint32(os.Geteuid()), configured)
}

// trustedOwner is the policy, split out for tests.
func trustedOwner(owner, euid, configured uint32) bool {
	if owner == 0 || owner == euid {
		return true
	}
	return configured != 0 && owner == configured
}

// checkAuthzSocket runs before every dial: the socket must be a real Unix
// socket (never a symlink or a regular file) and its parent must still be
// protected. A missing socket fails the request closed.
func checkAuthzSocket(socket string, configured uint32) error {
	if err := checkAuthzSocketParent(socket, configured); err != nil {
		return err
	}
	info, err := os.Lstat(socket)
	if err != nil {
		return err
	}
	if info.Mode()&os.ModeSocket == 0 {
		return fmt.Errorf("edge: authz endpoint is not a Unix socket")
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
	// Only pchar/unreserved ASCII: a path that would percent-encode cannot
	// be compared against r.URL.EscapedPath() and is refused instead.
	for _, r := range path {
		if !(r >= 'a' && r <= 'z' || r >= 'A' && r <= 'Z' || r >= '0' && r <= '9' ||
			strings.ContainsRune("-._~!$&'()*+,;=:@/", r)) {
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

// isReport reports whether a request path is the configured operator
// report path (exact match, never a prefix).
func (a *authzRuntime) isReport(path string) bool {
	return a != nil && a.reportPath != "" && path == a.reportPath
}

// reservedSet returns the configured cookie names (nil-safe: native routes
// have no hook).
func (a *authzRuntime) reservedSet() map[string]bool {
	if a == nil {
		return nil
	}
	return a.cookies
}

// hookAnswer is one response from the authority after its signature was
// verified. Callers only interpret the status.
type hookAnswer struct {
	status int
	header http.Header
	body   []byte
}

// call sends the signed v2 identity for one request and returns the
// verified answer. Both authorization and report dispatch ride this one
// transport: same resource, headers, payload and response HMAC.
func (a *authzRuntime) call(ctx context.Context, r *http.Request, route Route, form []byte) (hookAnswer, error) {
	return a.callLook(ctx, r, route, form, false)
}

// callLook is call with the consumed-look-token flag: look is true only
// after admitLookToken consumed a valid token for this exact request,
// so the signed payload's optional `look:true` can never be asserted
// by anything but the edge's own consumption.
func (a *authzRuntime) callLook(ctx context.Context, r *http.Request, route Route, form []byte, look bool) (hookAnswer, error) {
	ip := clientIP(r)
	if ip == "" {
		return hookAnswer{}, errors.New("edge: authz has no attested client ip")
	}
	requestID, err := newRequestID()
	if err != nil {
		return hookAnswer{}, err
	}
	payload := authzPayload{
		Version:     2,
		RequestID:   requestID,
		ProjectID:   route.ProjectID,
		Host:        normalizeHost(r.Host),
		Surface:     "live",
		Method:      r.Method,
		Path:        r.URL.Path,
		EscapedPath: r.URL.EscapedPath(),
		Query:       r.URL.RawQuery,
		ClientIP:    ip,
		Cookies:     reservedRequestCookies(r.Header.Get("Cookie"), a.cookies),
		Look:        look,
	}
	if route.Kind == KindEnv || route.Kind == KindEnvPark {
		payload.Surface = "preview"
	}
	if form != nil {
		payload.Form = base64.StdEncoding.EncodeToString(form)
	}
	// The look flag rides only when set (omitempty above); nothing else
	// about the payload changes for a look request.
	body, err := json.Marshal(payload)
	if err != nil {
		return hookAnswer{}, err
	}
	if len(body) > maxAuthzRequest {
		return hookAnswer{}, errors.New("edge: authz request too large")
	}
	timestamp := fmt.Sprintf("%d", time.Now().Unix())
	sig := signAuthz(a.secret, timestamp, body)

	req, err := http.NewRequestWithContext(ctx, http.MethodPost, "http://unix"+authzResource, bytes.NewReader(body))
	if err != nil {
		return hookAnswer{}, err
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("User-Agent", "noite-edge-auth/2")
	req.Header.Set("X-Noite-Edge-Auth", authzHeaderVersion)
	req.Header.Set("X-Noite-Edge-Auth-Timestamp", timestamp)
	req.Header.Set("X-Noite-Edge-Auth-Signature", "sha256="+sig)

	resp, err := a.client.Do(req)
	if err != nil {
		return hookAnswer{}, err
	}
	defer resp.Body.Close()
	answer, err := io.ReadAll(io.LimitReader(resp.Body, maxAuthzResponse+1))
	if err != nil {
		return hookAnswer{}, err
	}
	if len(answer) > maxAuthzResponse {
		return hookAnswer{}, errors.New("edge: authz response too large")
	}
	if !verifyAuthzResponse(a.secret, requestID, resp.StatusCode, resp.Header, answer) {
		return hookAnswer{}, errors.New("edge: authz response signature missing or invalid")
	}
	return hookAnswer{status: resp.StatusCode, header: resp.Header, body: answer}, nil
}

// authorize asks the hook about one request. form is sent only for a
// challenge POST; every ordinary app check sends no body at all.
func (a *authzRuntime) authorize(ctx context.Context, r *http.Request, route Route, form []byte) (authzOutcome, error) {
	return a.authorizeLook(ctx, r, route, form, false)
}

// authorizeLook is authorize with the consumed-look-token flag: the
// ordinary app check passes lookAdmitted, the hook-owned challenge
// dispatch never does (a challenge request consumes no token).
func (a *authzRuntime) authorizeLook(ctx context.Context, r *http.Request, route Route, form []byte, look bool) (authzOutcome, error) {
	answer, err := a.callLook(ctx, r, route, form, look)
	if err != nil {
		return authzOutcome{}, err
	}
	switch answer.status {
	case http.StatusNoContent:
		return authzOutcome{allow: true}, nil
	case http.StatusMovedPermanently, http.StatusFound, http.StatusSeeOther,
		http.StatusTemporaryRedirect, http.StatusPermanentRedirect,
		http.StatusUnauthorized, http.StatusForbidden, http.StatusNotFound,
		http.StatusTooManyRequests, http.StatusUnavailableForLegalReasons:
		return authzOutcome{
			status: answer.status,
			header: sanitizeAuthzHeaders(answer.header, a.cookies),
			body:   answer.body,
		}, nil
	default:
		// Missing or invalid decision: fail closed, never forward the
		// hook's status or body.
		return authzOutcome{}, errors.New("edge: authz decision is not allow/control")
	}
}

// report carries one abuse-report GET/POST to the authority and accepts
// only the signed report statuses. It never allows, redirects or mints a
// cookie: no other status can become a report answer.
func (a *authzRuntime) report(ctx context.Context, r *http.Request, route Route, form []byte) (authzOutcome, error) {
	answer, err := a.call(ctx, r, route, form)
	if err != nil {
		return authzOutcome{}, err
	}
	switch answer.status {
	case http.StatusOK, http.StatusBadRequest, http.StatusNotFound,
		http.StatusRequestEntityTooLarge, http.StatusTooManyRequests:
		return authzOutcome{
			status: answer.status,
			header: sanitizeReportHeaders(answer.header, answer.status),
			body:   answer.body,
		}, nil
	default:
		return authzOutcome{}, errors.New("edge: report decision is not a report status")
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

// authzResponseMaterial is the exact bytes Outer signs: the response
// domain, request id, status, Location, every Set-Cookie in order and the
// raw body, newline separated.
func authzResponseMaterial(requestID string, status int, header http.Header, body []byte) []byte {
	var b bytes.Buffer
	b.WriteString("response\n")
	b.WriteString(requestID)
	b.WriteByte('\n')
	b.WriteString(strconv.Itoa(status))
	b.WriteByte('\n')
	b.WriteString(header.Get("Location"))
	b.WriteByte('\n')
	b.WriteString(strings.Join(header.Values("Set-Cookie"), "\n"))
	b.WriteByte('\n')
	b.Write(body)
	return b.Bytes()
}

// verifyAuthzResponse checks the hook's HMAC over material before any
// status, header or body is trusted.
func verifyAuthzResponse(secret, requestID string, status int, header http.Header, body []byte) bool {
	claimed, ok := strings.CutPrefix(header.Get(authzResponseSignature), "sha256=")
	if !ok {
		return false
	}
	decoded, err := hex.DecodeString(claimed)
	if err != nil {
		return false
	}
	mac := hmac.New(sha256.New, []byte(secret))
	mac.Write(authzResponseMaterial(requestID, status, header, body))
	return hmac.Equal(decoded, mac.Sum(nil))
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
		strings.Contains(lower, "%00") || strings.Contains(lower, "%2e") ||
		strings.Contains(lower, "%0d") || strings.Contains(lower, "%0a") {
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
	httpOnly := false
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
		if lower == "httponly" {
			httpOnly = true
		}
		if isKeptAttr(attrName(kept)) {
			out.WriteString("; ")
			out.WriteString(kept)
		}
	}
	if !httpOnly {
		out.WriteString("; HttpOnly")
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

// sanitizeReportHeaders keeps only a harmless text content type and, on a
// report 429, one bounded strict Retry-After: never Location, cookies or
// any other header.
func sanitizeReportHeaders(h http.Header, status int) http.Header {
	out := http.Header{}
	if ct := h.Get("Content-Type"); allowedAuthzContentType(ct) {
		out.Set("Content-Type", ct)
	}
	if status == http.StatusTooManyRequests {
		if delay := reportRetryAfter(h); delay != "" {
			out.Set("Retry-After", delay)
		}
	}
	return out
}

// reportRetryAfter keeps one strict positive decimal delay within the
// report window. Duplicate values, malformed digits and overflow are
// dropped; a valid value is re-emitted canonically.
func reportRetryAfter(h http.Header) string {
	values := h.Values("Retry-After")
	if len(values) != 1 {
		return ""
	}
	raw := values[0]
	if raw == "" || strings.TrimSpace(raw) != raw {
		return ""
	}
	n := 0
	for i := range len(raw) {
		c := raw[i]
		if c < '0' || c > '9' {
			return ""
		}
		n = n*10 + int(c-'0')
		if n > maxReportRetryAfter {
			return ""
		}
	}
	if n <= 0 {
		return ""
	}
	return strconv.Itoa(n)
}

// writeReportOutcome serves a report answer: bounded body, no cookies, no
// redirect, always unindexable and never shared-cached.
func writeReportOutcome(w http.ResponseWriter, out authzOutcome) {
	h := w.Header()
	for name, values := range out.header {
		for _, value := range values {
			h.Add(name, value)
		}
	}
	h.Set("Cache-Control", "no-store")
	h.Set("X-Robots-Tag", noindexValue)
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

// Unwrap exposes the underlying writer so http.ResponseController can reach
// its Hijacker (protocol upgrades) and deadline setters.
func (w *authzWriter) Unwrap() http.ResponseWriter { return w.ResponseWriter }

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

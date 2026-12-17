// Void ISR cache semantics for the edge: policy shapes, route-pattern and
// path-TTL resolution, request bypass rules, response admission rules,
// Pages-protocol JSON handling and @void/isr-compatible cache keys.
//
// Ported from Void's platform dispatch and @void/isr (MIT, void 1.17.1 at
// c2e9ad3): platform/packages/dispatch/src/isr.ts and the ISR sections of
// index.ts, packages/isr/src/core.ts and packages/isr/src/index.ts. See
// docs/SPEC.md "Void ISR edge cache".
package edge

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/url"
	"regexp"
	"sort"
	"strings"
	"sync"
)

// Shared-cache policy markers (core.ts SHARED_CACHE_POLICY_VERSION=4 and
// PAGES_JSON_CACHE_REVISION=1 joined as "4.1").
const (
	sharedCachePolicyHeader   = "x-void-shared-cache-policy"
	sharedCachePolicyVersion  = "4"
	pagesJSONPolicyVersion    = "4.1"
	pagesProtocolVersion      = "2"
	pagesBuildHeader          = "X-VoidPages-Build"
	pagesHeader               = "X-VoidPages"
	pagesVersionHeader        = "X-VoidPages-Version"
	pagesPageDataHeader       = "x-void-page-data"
	isrCacheHeader            = "x-isr-cache"
	isrRevalidateHeader       = "x-revalidate"
	isrStaleEvictGraceSeconds = 86_400
)

// ISRPolicy is one route's ISR configuration, resolved by the runner from the
// serving deployment's manifest at table-push time.
type ISRPolicy struct {
	DeploymentID    string              `json:"deployment_id"`
	SSR             bool                `json:"ssr,omitempty"`
	ManifestType    string              `json:"type,omitempty"`
	Revalidate      *uint64             `json:"revalidate,omitempty"`
	RevalidatePaths []ISRPatternTTL     `json:"revalidate_paths,omitempty"`
	Pages           []ISRPage           `json:"pages,omitempty"`
	PathRevalidate  []ISRPatternTTL     `json:"path_revalidate,omitempty"`
	QueryAllowlist  []ISRAllowlistEntry `json:"query_allowlist,omitempty"`
}

// ISRPage is one entry of the manifest's ordered page table. A nil Revalidate
// is inherit-eligible (resolved against PathRevalidate); a baked 0 is an
// explicit opt-out.
type ISRPage struct {
	Pattern    string  `json:"pattern"`
	Revalidate *uint64 `json:"revalidate,omitempty"`
}

// ISRPatternTTL is one ordered pattern -> seconds entry.
type ISRPatternTTL struct {
	Pattern string `json:"pattern"`
	TTL     uint64 `json:"ttl"`
}

// ISRAllowlistEntry maps a literal path pattern to the query parameter names
// retained in an ISR variant key.
type ISRAllowlistEntry struct {
	Pattern string   `json:"pattern"`
	Params  []string `json:"params"`
}

func (p *ISRPolicy) validate(host string) error {
	if p == nil {
		return nil
	}
	if p.DeploymentID == "" {
		return fmt.Errorf("host %q: isr needs a deployment_id", host)
	}
	if len(p.DeploymentID) > 256 || strings.ContainsAny(p.DeploymentID, " \t\r\n") {
		return fmt.Errorf("host %q: isr deployment_id is invalid", host)
	}
	if len(p.ManifestType) > 64 || strings.ContainsAny(p.ManifestType, " \t\r\n") {
		return fmt.Errorf("host %q: isr type is invalid", host)
	}
	if len(p.Pages) > 5000 {
		return fmt.Errorf("host %q: isr has too many pages (%d)", host, len(p.Pages))
	}
	if len(p.PathRevalidate) > 5000 || len(p.RevalidatePaths) > 5000 || len(p.QueryAllowlist) > 5000 {
		return fmt.Errorf("host %q: isr policy exceeds the entry limit", host)
	}
	for i, page := range p.Pages {
		if page.Pattern == "" {
			return fmt.Errorf("host %q: isr pages[%d] has an empty pattern", host, i)
		}
	}
	for i, entry := range p.RevalidatePaths {
		if entry.Pattern == "" {
			return fmt.Errorf("host %q: isr revalidate_paths[%d] has an empty pattern", host, i)
		}
	}
	for i, entry := range p.PathRevalidate {
		if entry.Pattern == "" {
			return fmt.Errorf("host %q: isr path_revalidate[%d] has an empty pattern", host, i)
		}
	}
	for i, entry := range p.QueryAllowlist {
		if entry.Pattern == "" {
			return fmt.Errorf("host %q: isr query_allowlist[%d] has an empty pattern", host, i)
		}
		for _, name := range entry.Params {
			if name == "" {
				return fmt.Errorf("host %q: isr query_allowlist[%d] has an empty param", host, i)
			}
		}
	}
	return nil
}

func isrPolicyEqual(a, b *ISRPolicy) bool {
	if a == nil || b == nil {
		return a == nil && b == nil
	}
	if a.DeploymentID != b.DeploymentID || a.SSR != b.SSR || a.ManifestType != b.ManifestType {
		return false
	}
	if (a.Revalidate == nil) != (b.Revalidate == nil) {
		return false
	}
	if a.Revalidate != nil && *a.Revalidate != *b.Revalidate {
		return false
	}
	if len(a.RevalidatePaths) != len(b.RevalidatePaths) || len(a.Pages) != len(b.Pages) ||
		len(a.PathRevalidate) != len(b.PathRevalidate) || len(a.QueryAllowlist) != len(b.QueryAllowlist) {
		return false
	}
	for i := range a.RevalidatePaths {
		if a.RevalidatePaths[i] != b.RevalidatePaths[i] {
			return false
		}
	}
	for i := range a.Pages {
		if a.Pages[i].Pattern != b.Pages[i].Pattern {
			return false
		}
		if (a.Pages[i].Revalidate == nil) != (b.Pages[i].Revalidate == nil) {
			return false
		}
		if a.Pages[i].Revalidate != nil && *a.Pages[i].Revalidate != *b.Pages[i].Revalidate {
			return false
		}
	}
	for i := range a.PathRevalidate {
		if a.PathRevalidate[i] != b.PathRevalidate[i] {
			return false
		}
	}
	for i := range a.QueryAllowlist {
		if a.QueryAllowlist[i].Pattern != b.QueryAllowlist[i].Pattern ||
			len(a.QueryAllowlist[i].Params) != len(b.QueryAllowlist[i].Params) {
			return false
		}
		for j := range a.QueryAllowlist[i].Params {
			if a.QueryAllowlist[i].Params[j] != b.QueryAllowlist[i].Params[j] {
				return false
			}
		}
	}
	return true
}

// --- Route-pattern matching (Void @void/edge pattern.ts) ---

// compilePatternRegex translates either Void segment patterns
// (`matchSegmentPattern`) or literal star patterns (`matchLiteralPattern`)
// into an anchored RE2 expression. Tokens are escaped or fixed character
// classes, never raw pattern text.
func compileSegmentPattern(pattern string) *regexp.Regexp {
	var b strings.Builder
	b.WriteString("^")
	segments := strings.Split(pattern, "/")
	for k, segment := range segments {
		if k > 0 {
			b.WriteString("/")
		}
		prefix, _, suffix, bracketed := bracketSegment(segment)
		if segment != "" && segment[0] == ':' {
			bracketed = false
		}
		switch {
		case bracketed:
			writeStarTokens(&b, prefix)
			b.WriteString(segClass)
			writeStarTokens(&b, suffix)
		case len(segment) == 0 || segment[0] != ':' || len(segment) < 2:
			writeStarTokens(&b, segment)
		case len(segment) > 5 && strings.HasSuffix(segment, "{.+}") && !strings.ContainsAny(segment[1:len(segment)-4], "{}"):
			b.WriteString(plusClass)
		default:
			b.WriteString(segClass)
		}
	}
	b.WriteString("$")
	re, err := regexp.Compile(b.String())
	if err != nil {
		// A pattern that cannot compile never matches; policy validation
		// builds the same regexes and rejects deployments before this.
		return regexp.MustCompile(`a^`)
	}
	return re
}

func compileLiteralPattern(pattern string) *regexp.Regexp {
	var b strings.Builder
	b.WriteString("^")
	writeStarTokens(&b, pattern)
	b.WriteString("$")
	re, err := regexp.Compile(b.String())
	if err != nil {
		return regexp.MustCompile(`a^`)
	}
	return re
}

const (
	anyClass  = `[^\n\r\x{2028}\x{2029}]*`
	plusClass = `[^\n\r\x{2028}\x{2029}]+`
	segClass  = `[^/\n\r\x{2028}\x{2029}]+`
)

func writeStarTokens(b *strings.Builder, text string) {
	parts := strings.Split(text, "*")
	for k, part := range parts {
		if k > 0 {
			b.WriteString(anyClass)
		}
		if part != "" {
			b.WriteString(regexp.QuoteMeta(part))
		}
	}
}

// bracketSegment mirrors pattern.ts's BRACKET_SEGMENT:
// `^([^[\]/]*)\[(?!\.\.\.)[^[\]/]+\]([^[\]/]*)$` (the negative lookahead is
// checked by hand because RE2 has no lookahead).
func bracketSegment(segment string) (prefix, inside, suffix string, ok bool) {
	open := -1
	for i := range len(segment) {
		switch segment[i] {
		case '[':
			if open != -1 {
				return "", "", "", false
			}
			open = i
		case ']':
			// A ']' before the opening '[' disqualifies the segment.
			if open == -1 {
				return "", "", "", false
			}
		}
	}
	if open < 0 {
		return "", "", "", false
	}
	closeIdx := strings.IndexByte(segment[open+1:], ']')
	if closeIdx < 0 {
		return "", "", "", false
	}
	closeIdx += open + 1
	inside = segment[open+1 : closeIdx]
	suffix = segment[closeIdx+1:]
	if inside == "" || strings.HasPrefix(inside, "...") ||
		strings.ContainsAny(inside, "[]/") || strings.ContainsAny(suffix, "[]") {
		return "", "", "", false
	}
	prefix = segment[:open]
	if strings.ContainsAny(prefix, "[]") {
		return "", "", "", false
	}
	return prefix, inside, suffix, true
}

var (
	segmentRegexCache sync.Map
	literalRegexCache sync.Map
)

func cachedRegex(cache *sync.Map, pattern string, compile func(string) *regexp.Regexp) *regexp.Regexp {
	if re, ok := cache.Load(pattern); ok {
		return re.(*regexp.Regexp)
	}
	re := compile(pattern)
	actual, _ := cache.LoadOrStore(pattern, re)
	return actual.(*regexp.Regexp)
}

// matchSegmentPattern reports whether pathname matches a Void `routing.revalidate`
// or page pattern (params bind one segment or, with `{.+}`, cross `/`).
func matchSegmentPattern(pattern, pathname string) bool {
	return cachedRegex(&segmentRegexCache, pattern, compileSegmentPattern).MatchString(pathname)
}

// matchLiteralPattern matches like pattern.ts's matchLiteralPattern: only `*`
// is special and it crosses `/`.
func matchLiteralPattern(pattern, pathname string) bool {
	return cachedRegex(&literalRegexCache, pattern, compileLiteralPattern).MatchString(pathname)
}

func isBroadCatchAll(pattern string) bool {
	return strings.Contains(pattern, "*") || strings.Contains(pattern, "{.+}")
}

func isLiteralPattern(pattern string) bool {
	return !strings.ContainsAny(pattern, ":{*[")
}

func pathHasExtension(pathname string) bool {
	last := pathname
	if i := strings.LastIndexByte(pathname, '/'); i >= 0 {
		last = pathname[i+1:]
	}
	return strings.Contains(last, ".")
}

func isAPIPath(pathname string) bool {
	return pathname == "/api" || strings.HasPrefix(pathname, "/api/")
}

// --- TTL resolution (core.ts) ---

func (p *ISRPolicy) hasRevalidateConfig() bool {
	if p == nil {
		return false
	}
	if p.Revalidate != nil {
		return true
	}
	return len(p.RevalidatePaths) > 0 || len(p.Pages) > 0
}

func resolvePathTTLEntries(entries []ISRPatternTTL, pathname string) int {
	for _, entry := range entries {
		if matchSegmentPattern(entry.Pattern, pathname) {
			return int(entry.TTL)
		}
	}
	return 0
}

// resolvePathTTL is core.ts resolvePathTtl for the manifest's `revalidate`.
func (p *ISRPolicy) resolvePathTTL(pathname string) int {
	if p == nil {
		return 0
	}
	if p.Revalidate != nil {
		return int(*p.Revalidate)
	}
	return resolvePathTTLEntries(p.RevalidatePaths, pathname)
}

// matchedPageTTL is isr.ts matchedPageTtl for a page that already matched.
func (p *ISRPolicy) matchedPageTTL(page ISRPage, pathname string) int {
	if page.Revalidate == nil {
		return resolvePathTTLEntries(p.PathRevalidate, pathname)
	}
	if *page.Revalidate > 0 {
		return int(*page.Revalidate)
	}
	return 0
}

// resolvePageTTL is core.ts resolvePageTtl: first matching page is
// authoritative; pages absent/empty falls back to the flattened revalidate.
func (p *ISRPolicy) resolvePageTTL(pathname string) int {
	if p == nil {
		return 0
	}
	if len(p.Pages) > 0 {
		for _, page := range p.Pages {
			if matchSegmentPattern(page.Pattern, pathname) {
				return p.matchedPageTTL(page, pathname)
			}
		}
	}
	return p.resolvePathTTL(pathname)
}

func (p *ISRPolicy) isDottedPathEligible(pathname string) bool {
	if p == nil {
		return false
	}
	if len(p.Pages) > 0 {
		for _, page := range p.Pages {
			if matchSegmentPattern(page.Pattern, pathname) {
				return p.matchedPageTTL(page, pathname) > 0 && !isBroadCatchAll(page.Pattern)
			}
		}
	}
	if p.Revalidate == nil {
		for _, entry := range p.RevalidatePaths {
			if matchSegmentPattern(entry.Pattern, pathname) {
				return entry.TTL > 0 && !isBroadCatchAll(entry.Pattern)
			}
		}
	}
	return false
}

// matchesLiteralPage reports whether target is the winning exact literal page
// with a positive effective TTL.
func (p *ISRPolicy) matchesLiteralPage(target string) bool {
	if p == nil {
		return false
	}
	for _, page := range p.Pages {
		if matchSegmentPattern(page.Pattern, target) {
			return isLiteralPattern(page.Pattern) && p.matchedPageTTL(page, target) > 0
		}
	}
	return false
}

// isIsrEligiblePath is dispatch isIsrEligiblePath: never `/api`, extensionless
// paths always, dotted paths only when a non-catch-all page declares them.
func (p *ISRPolicy) isIsrEligiblePath(pathname string) bool {
	if isAPIPath(pathname) {
		return false
	}
	if !pathHasExtension(pathname) {
		return true
	}
	return p.isDottedPathEligible(pathname)
}

// --- Request eligibility and bypass rules ---

// hasHeaderFold reports whether the header is present, even if its first
// value is empty (Void uses Headers.has for bypass checks; an empty first
// Authorization line plus a real second one must still bypass).
func hasHeaderFold(h map[string][]string, name string) bool {
	lower := strings.ToLower(name)
	for k := range h {
		if strings.ToLower(k) == lower {
			return true
		}
	}
	return false
}

// hasHeaderPresent is hasHeaderFold for callers that think of presence as a
// security boundary (Void-Access-Project identity headers).
func hasHeaderPresent(h map[string][]string, name string) bool {
	return hasHeaderFold(h, name)
}

func headerValue(h map[string][]string, name string) string {
	lower := strings.ToLower(name)
	for k, values := range h {
		if strings.ToLower(k) == lower && len(values) > 0 {
			return values[0]
		}
	}
	return ""
}

func hasVoidAccessIdentityHeader(h map[string][]string) bool {
	for name := range h {
		if strings.HasPrefix(strings.ToLower(name), "void-access-") {
			return true
		}
	}
	return false
}

func negotiatesLiveOnlyMediaType(accept string) bool {
	if accept == "" {
		return false
	}
	for _, part := range strings.Split(accept, ",") {
		base := part
		if i := strings.IndexByte(base, ';'); i >= 0 {
			base = base[:i]
		}
		switch strings.ToLower(strings.TrimSpace(base)) {
		case "text/event-stream", "text/markdown":
			return true
		}
	}
	return false
}

func shouldBypassIsrHeaders(h map[string][]string) bool {
	if hasHeaderFold(h, "Cookie") || hasHeaderFold(h, "Authorization") ||
		hasHeaderFold(h, "Cf-Access-Jwt-Assertion") || hasVoidAccessIdentityHeader(h) {
		return true
	}
	return negotiatesLiveOnlyMediaType(headerValue(h, "Accept"))
}

func isFrameworkDocumentRequest(method, pathname string, h map[string][]string) bool {
	if method != "GET" || hasHeaderFold(h, pagesHeader) {
		return false
	}
	if strings.HasPrefix(pathname, "/__void/") {
		return false
	}
	acceptsHTML := false
	for _, part := range strings.Split(headerValue(h, "Accept"), ",") {
		base := part
		if i := strings.IndexByte(base, ';'); i >= 0 {
			base = base[:i]
		}
		if strings.ToLower(strings.TrimSpace(base)) == "text/html" {
			acceptsHTML = true
			break
		}
	}
	if !acceptsHTML {
		return false
	}
	if mode := strings.ToLower(headerValue(h, "Sec-Fetch-Mode")); mode != "" && mode != "navigate" {
		return false
	}
	if dest := strings.ToLower(headerValue(h, "Sec-Fetch-Dest")); dest != "" && dest != "document" {
		return false
	}
	if hasHeaderFold(h, "rsc") || hasHeaderFold(h, "x-nextjs-data") {
		return false
	}
	return true
}

// --- Response admission rules (core.ts) ---

func usesCspNonce(h map[string][]string) bool {
	nonceRE := regexp.MustCompile(`(?i)(?:^|[\s;,])'nonce-`)
	for _, name := range []string{"Content-Security-Policy", "Content-Security-Policy-Report-Only"} {
		for _, value := range headerValues(h, name) {
			if nonceRE.MatchString(value) {
				return true
			}
		}
	}
	return false
}

func headerValues(h map[string][]string, name string) []string {
	lower := strings.ToLower(name)
	var out []string
	for k, values := range h {
		if strings.ToLower(k) == lower {
			out = append(out, values...)
		}
	}
	return out
}

func hasSharedCacheOptOut(h map[string][]string) bool {
	pagesAnswer := headerValue(h, pagesHeader) == "true"
	for _, vary := range headerValues(h, "Vary") {
		for _, part := range strings.Split(vary, ",") {
			name := strings.ToLower(strings.TrimSpace(part))
			if name == "" || name == "x-voidpages" || name == "x-voidpages-version" {
				continue
			}
			if pagesAnswer && name == "purpose" {
				continue
			}
			return true
		}
	}
	if hasHeaderFold(h, "Set-Cookie") {
		return true
	}
	for _, cacheControl := range headerValues(h, "Cache-Control") {
		for _, part := range strings.Split(cacheControl, ",") {
			directive := part
			if i := strings.IndexByte(directive, '='); i >= 0 {
				directive = directive[:i]
			}
			switch strings.ToLower(strings.TrimSpace(directive)) {
			case "private", "no-store", "no-cache":
				return true
			}
		}
	}
	return false
}

func isSharedCacheable(status int, headers map[string][]string) bool {
	return status == 200 && !hasSharedCacheOptOut(headers) && !usesCspNonce(headers)
}

func isEventStreamHeaders(h map[string][]string) bool {
	ct := headerValue(h, "Content-Type")
	if i := strings.IndexByte(ct, ';'); i >= 0 {
		ct = ct[:i]
	}
	return strings.ToLower(strings.TrimSpace(ct)) == "text/event-stream"
}

func isHtmlHeaders(h map[string][]string) bool {
	ct := headerValue(h, "Content-Type")
	if i := strings.IndexByte(ct, ';'); i >= 0 {
		ct = ct[:i]
	}
	return strings.ToLower(strings.TrimSpace(ct)) == "text/html"
}

// resolveRevalidateTtl mirrors JS Number.parseInt(header, 10): an absent,
// invalid or negative header falls back to the route TTL, and `0` opts out.
func resolveRevalidateTtl(header string, fallback int) int {
	if header == "" {
		return fallback
	}
	trimmed := strings.TrimLeft(header, " \t\r\n")
	sign := 1
	i := 0
	if i < len(trimmed) && (trimmed[i] == '+' || trimmed[i] == '-') {
		if trimmed[i] == '-' {
			sign = -1
		}
		i++
	}
	start := i
	for i < len(trimmed) && trimmed[i] >= '0' && trimmed[i] <= '9' {
		i++
	}
	if i == start {
		return fallback
	}
	n := 0
	for _, c := range trimmed[start:i] {
		n = n*10 + int(c-'0')
		if n > 1<<31 {
			n = 1 << 31
			break
		}
	}
	n *= sign
	if n < 0 {
		return fallback
	}
	return n
}

// --- Pages protocol helpers ---

// normalizePageDataForJsonCache validates page data before storing the JSON
// variant; documents that asked how they were requested embed props for the
// document only and must not answer client navigations.
func normalizePageDataForJsonCache(raw string) string {
	var parsed any
	if err := json.Unmarshal([]byte(raw), &parsed); err != nil {
		return ""
	}
	if parsed == nil {
		return ""
	}
	if obj, ok := parsed.(map[string]any); ok {
		if v, present := obj["deferred"]; present && v != nil {
			return ""
		}
		if v, present := obj["deferredKeys"]; present && v != nil {
			return ""
		}
		if v, present := obj["documentProps"]; present && v == true {
			return ""
		}
	}
	return raw
}

var pageDataScriptRE = regexp.MustCompile(`(?is)<script\b[^>]*\bid=(["'])__VOID_PAGE_DATA__(["'])[^>]*>([\s\S]*?)</script>`)

// extractPageDataFromHtml extracts and validates the embedded Void Pages data.
func extractPageDataFromHtml(html string) string {
	return extractPageDataFromBytes([]byte(html))
}

// extractPageDataFromBytes is extractPageDataFromHtml without copying the
// whole HTML body to a string first.
func extractPageDataFromBytes(html []byte) string {
	m := pageDataScriptRE.FindSubmatch(html)
	if m == nil {
		return ""
	}
	if len(m[1]) != 1 || len(m[2]) != 1 || m[1][0] != m[2][0] {
		return ""
	}
	return normalizePageDataForJsonCache(string(m[3]))
}

func pagesPayloadFitsBuild(cachedBuild, requestBuild string, hasRequest bool) bool {
	if !hasRequest {
		return true
	}
	return cachedBuild == requestBuild
}

func isStaleBuildReload(reqHeaders map[string][]string, status int, resHeaders map[string][]string) bool {
	if !hasHeaderFold(reqHeaders, pagesHeader) || hasHeaderFold(resHeaders, pagesHeader) {
		return false
	}
	ct := headerValue(resHeaders, "Content-Type")
	if i := strings.IndexByte(ct, ';'); i >= 0 {
		ct = ct[:i]
	}
	if strings.TrimSpace(ct) != "text/plain" {
		return false
	}
	sent := headerValue(reqHeaders, pagesBuildHeader)
	answered := headerValue(resHeaders, pagesBuildHeader)
	return sent != "" && answered != "" && sent != answered
}

// --- Query allowlist and variant keys ---

func allowlistForPath(entries []ISRAllowlistEntry, pathname string) map[string]bool {
	for _, entry := range entries {
		if matchLiteralPattern(entry.Pattern, pathname) {
			out := make(map[string]bool, len(entry.Params))
			for _, p := range entry.Params {
				out[p] = true
			}
			return out
		}
	}
	return map[string]bool{}
}

// hasUnlistedQueryParams mirrors core.ts: true when the request carries a
// query parameter the cache key leaves out.
func hasUnlistedQueryParams(rawQuery string, pathname string, entries []ISRAllowlistEntry) bool {
	if rawQuery == "" {
		return false
	}
	allowed := allowlistForPath(entries, pathname)
	for _, pair := range strings.Split(rawQuery, "&") {
		if pair == "" {
			continue
		}
		key := pair
		if i := strings.IndexByte(key, '='); i >= 0 {
			key = key[:i]
		}
		decoded, err := url.QueryUnescape(key)
		if err != nil {
			decoded = key
		}
		if !allowed[decoded] {
			return true
		}
	}
	return false
}

// buildVariantOriginalURL mirrors core.ts buildVariantOriginalUrl: retains
// only allowlisted params, keys sorted, values in request order, encoded like
// URLSearchParams. Returns the request URL with the filtered query.
func buildVariantOriginalURL(scheme, host, pathname, rawQuery string, entries []ISRAllowlistEntry) string {
	base := scheme + "://" + host + pathname
	if rawQuery == "" {
		return base
	}
	allowed := allowlistForPath(entries, pathname)
	if len(allowed) == 0 {
		return base
	}
	type kv struct{ k, v string }
	var kept []kv
	keys := map[string]bool{}
	order := []string{}
	for _, pair := range strings.Split(rawQuery, "&") {
		if pair == "" {
			continue
		}
		k := pair
		v := ""
		if i := strings.IndexByte(pair, '='); i >= 0 {
			k, v = pair[:i], pair[i+1:]
		}
		dk, err := url.QueryUnescape(k)
		if err != nil {
			dk = k
		}
		dv, err := url.QueryUnescape(v)
		if err != nil {
			dv = v
		}
		if !allowed[dk] {
			continue
		}
		if !keys[dk] {
			keys[dk] = true
			order = append(order, dk)
		}
		kept = append(kept, kv{dk, dv})
	}
	if len(kept) == 0 {
		return base
	}
	sort.Strings(order)
	parts := make([]string, 0, len(kept))
	for _, key := range order {
		for _, item := range kept {
			if item.k == key {
				parts = append(parts, url.QueryEscape(item.k)+"="+url.QueryEscape(item.v))
			}
		}
	}
	if len(parts) == 0 {
		return base
	}
	return base + "?" + strings.Join(parts, "&")
}

// --- @void/isr key helpers ---

func normalizeIsrPath(pathname string) string {
	if pathname == "/" {
		return "__index__"
	}
	normalized := strings.TrimPrefix(pathname, "/")
	if strings.HasSuffix(normalized, "/") {
		normalized = normalized[:len(normalized)-1]
	}
	return normalized
}

func denormalizeIsrPath(normalized string) string {
	if normalized == "__index__" {
		return "/"
	}
	return "/" + normalized
}

func canonicalIsrPathname(pathname string) string {
	return denormalizeIsrPath(normalizeIsrPath(pathname))
}

const fnvOffsetBasis uint64 = 0xcbf29ce484222325
const fnvPrime uint64 = 0x100000001b3

func hashOriginalURL(originalURL string) string {
	h := fnvOffsetBasis
	for _, b := range []byte(originalURL) {
		h ^= uint64(b)
		h *= fnvPrime
	}
	return fmt.Sprintf("%016x", h)
}

func isrCachePrefix(projectID, deploymentID string) string {
	return projectID + "/isr/v3/" + deploymentID + "/"
}

// isrCacheKey ports @void/isr index.ts: `<project>/isr/v3/<D>/<host>/<path>`
// with optional `#rw=<fnv1a(originalUrl)>`.
func isrCacheKey(projectID, deploymentID, host, pathname, originalURL string) string {
	base := isrCachePrefix(projectID, deploymentID) + host + "/" + normalizeIsrPath(pathname)
	if originalURL == "" {
		return base
	}
	return base + "#rw=" + hashOriginalURL(originalURL)
}

func isrEntryKey(projectID, deploymentID, host, pathname, originalURL, kind string) string {
	return isrCacheKey(projectID, deploymentID, host, pathname, originalURL) + "|" + kind
}

// routeFingerprint captures the edge response transforms an ISR entry was
// rendered under, so a table change (noindex, telemetry, isolation, cookie
// prefix) invalidates entries without a redeploy.
func routeFingerprint(route Route, cookiePrefix string) string {
	h := sha256.New()
	fmt.Fprintf(h, "%t|%t|%t|%t|%s", route.Isolate, route.NoIndex, route.BrowserTelemetry, route.VoidAccess, cookiePrefix)
	return hex.EncodeToString(h.Sum(nil))[:16]
}

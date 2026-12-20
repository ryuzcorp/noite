// Cross-app cookie isolation on shared base domains (stack spec §4.5).
//
// Every app serves under one registrable base domain, so without platform
// help one app could set a `Domain=<base>` cookie that every other app
// receives. The edge rewrites app cookies into host-locked `__Host-`
// cookies on the way out and maps them back on the way in, and injects a
// client shim doing the same mapping for the app's own JavaScript. Custom
// domains are their own sites and stay untouched (the runner never sets
// Isolate on those routes).
//
// Server rules (both directions are pure functions, tested below):
//
//   - Response: `foo` becomes `<prefix>foo`; a name already starting
//     `__Host-` passes through unchanged (browsers already scope it to the
//     setting host); `Domain` is dropped, `Path=/` and `Secure` are forced,
//     and only `Max-Age`/`Expires`/`HttpOnly`/`SameSite`/`Partitioned`
//     survive alongside them. A name colliding with a platform cookie is
//     dropped.
//   - Request: only `<prefix>` and `__Host-` cookies reach the app —
//     `<prefix>foo` maps back to `foo`, the app's own `__Host-x` passes
//     as-is, platform cookies stay stripped, everything else (including any
//     `Domain`-tossed cookie, which can never carry a `__Host-` name) is
//     dropped.
//
// Client rules (best effort): the shim wraps `Document.prototype.cookie`
// and `window.cookieStore` with the same mapping, so the victim app's JS
// never sees a tossed cookie and the app's own JS cookies stay host-locked
// and keep round-tripping to the server.
package edge

import (
	"bytes"
	"crypto/sha256"
	"encoding/base64"
	"net/http"
	"strings"
)

// hostPrefix is what browsers already scope to the setting host: an app
// cookie carrying it passes the response rewrite unchanged.
const hostPrefix = "__Host-"

// platformCookie is the runner's session cookie, which may appear on tenant
// hosts. An app response that sets it is dropped; an app request carrying it
// never reaches the app.
const platformCookie = "__Host-noite_session"

// Preview-gate cookie names: `__Host-noite_preview` on every TLS host and the
// unprefixed dev name on the plain-http localhost base. A sibling app must
// never be able to set, receive, or shadow either one.
const (
	hostPreviewCookie   = "__Host-noite_preview"
	legacyPreviewCookie = "__noite_preview"
)

// isPreviewCookie reports one of the preview-gate cookie names (any casing).
func isPreviewCookie(name string) bool {
	return strings.EqualFold(name, hostPreviewCookie) ||
		strings.EqualFold(name, legacyPreviewCookie)
}

// isPlatformCookie reports a platform-cookie collision (any casing).
func isPlatformCookie(name string) bool {
	return strings.EqualFold(name, platformCookie) || isPreviewCookie(name)
}

// trimWS trims the only whitespace a cookie pair can carry.
func trimWS(s string) string {
	return strings.Trim(s, " \t")
}

// splitAttrs splits a Set-Cookie value on `;`, ignoring `;` inside a
// double-quoted value.
func splitAttrs(v string) []string {
	var parts []string
	var quoted bool
	start := 0
	for i := range len(v) {
		switch v[i] {
		case '"':
			quoted = !quoted
		case ';':
			if !quoted {
				parts = append(parts, v[start:i])
				start = i + 1
			}
		}
	}
	return append(parts, v[start:])
}

// attrName is the attribute half before the first `=`, trimmed.
func attrName(attr string) string {
	if i := strings.IndexByte(attr, '='); i >= 0 {
		return trimWS(attr[:i])
	}
	return trimWS(attr)
}

// isKeptAttr reports the attributes the rewrite keeps alongside the
// forced Path/Secure (case-insensitive, per RFC 6265 §5.2).
func isKeptAttr(name string) bool {
	switch strings.ToLower(name) {
	case "max-age", "expires", "httponly", "samesite", "partitioned":
		return true
	}
	return false
}

// rewriteSetCookie maps one upstream Set-Cookie value into its host-locked
// form, or "" when the app must not set it at all (empty, nameless, or a
// platform-cookie collision).
func rewriteSetCookie(value, prefix string) string {
	return rewriteSetCookieWithReserved(value, prefix, nil)
}

// rewriteSetCookieWithReserved is rewriteSetCookie plus the external hook's
// reserved auth names, which an app may never set on any route.
func rewriteSetCookieWithReserved(value, prefix string, reserved map[string]bool) string {
	attrs := splitAttrs(value)
	if len(attrs) == 0 {
		return ""
	}
	head := trimWS(attrs[0])
	name, val := head, ""
	if i := strings.IndexByte(head, '='); i >= 0 {
		name, val = trimWS(head[:i]), head[i+1:]
	}
	if name == "" || isPlatformCookie(name) || reserved[name] {
		return ""
	}
	if strings.HasPrefix(name, hostPrefix) {
		return value
	}
	var out strings.Builder
	out.WriteString(prefix)
	out.WriteString(name)
	out.WriteByte('=')
	out.WriteString(val)
	out.WriteString("; Path=/; Secure")
	for _, attr := range attrs[1:] {
		kept := trimWS(attr)
		if kept == "" {
			continue
		}
		name := attrName(kept)
		lower := strings.ToLower(name)
		if lower == "domain" || lower == "path" || lower == "secure" {
			continue
		}
		if isKeptAttr(name) {
			out.WriteString("; ")
			out.WriteString(kept)
		}
	}
	return out.String()
}

// rewriteSetCookieHeaders rewrites every Set-Cookie on a shared-domain
// upstream response in place: each value maps through rewriteSetCookie,
// drops vanish, survivors keep their separate headers.
func rewriteSetCookieHeaders(h http.Header, prefix string, reserved map[string]bool) {
	values := h.Values("Set-Cookie")
	if len(values) == 0 {
		return
	}
	h.Del("Set-Cookie")
	for _, v := range values {
		if rewritten := rewriteSetCookieWithReserved(v, prefix, reserved); rewritten != "" {
			h.Add("Set-Cookie", rewritten)
		}
	}
}

// isolateRequestCookies maps one already-merged Cookie value (platform
// cookies already stripped by the caller dropping them here too) to what
// the app sees on a shared-domain host: `<prefix>foo` back to `foo`, the
// app's own `__Host-x` as-is, everything else dropped. "" when nothing
// survives (so no empty Cookie header is sent).
func isolateRequestCookies(merged, prefix string) string {
	return isolateRequestCookiesWithReserved(merged, prefix, nil, false)
}

func isolateRequestCookiesWithReserved(merged, prefix string, reserved map[string]bool, keepPreview bool) string {
	var kept []string
	for _, pair := range strings.Split(merged, ";") {
		trimmed := strings.Trim(pair, " \t")
		if trimmed == "" {
			continue
		}
		name := trimmed
		if i := strings.IndexByte(trimmed, '='); i >= 0 {
			name = trimmed[:i]
		}
		name = strings.Trim(name, " \t")
		if name == "" || reserved[name] {
			continue
		}
		// A gated isolated route keeps the preview-gate cookies on the
		// request so Caddy's forward_auth @is_gated can read them; the
		// static config strips them before the tenant fleet. Every other
		// platform cookie, and both preview cookies when not gated, stay
		// barred like any other platform name.
		if isPreviewCookie(name) {
			if keepPreview {
				kept = append(kept, trimmed)
			}
			continue
		}
		if isPlatformCookie(name) {
			continue
		}
		if rest, ok := strings.CutPrefix(name, prefix); ok {
			kept = append(kept, rest+trimmed[len(name):])
		} else if strings.HasPrefix(name, hostPrefix) {
			kept = append(kept, trimmed)
		}
		// Anything else is a foreign tossed cookie: dropped.
	}
	return strings.Join(kept, "; ")
}

// stripCookieNames removes the hook's reserved auth names from a Request
// Cookie header on a non-isolated (custom-domain) route, leaving every other
// cookie byte-identical. "" means no Cookie header is sent.
func stripCookieNames(merged string, reserved map[string]bool) string {
	if merged == "" || len(reserved) == 0 {
		return merged
	}
	var kept []string
	for _, pair := range strings.Split(merged, ";") {
		trimmed := trimWS(pair)
		if trimmed == "" {
			continue
		}
		name := trimmed
		if i := strings.IndexByte(trimmed, '='); i >= 0 {
			name = trimWS(trimmed[:i])
		}
		if reserved[name] {
			continue
		}
		kept = append(kept, trimmed)
	}
	return strings.Join(kept, "; ")
}

// cookieShimJS is the client shim with its prefix (P) and platform cookie
// (SID) substituted per instance. Same mapping the server applies: tossed
// cookies stay invisible to the app's JS and the app's own JS cookies keep
// round-tripping host-locked.
func cookieShimJS(prefix string) string {
	js := shimTemplate
	js = strings.ReplaceAll(js, "__Host-o.", prefix)
	js = strings.ReplaceAll(js, "__Host-outer_sid", platformCookie)
	// Noite reserves a single platform cookie; the template's second and
	// third names collapse onto it, so any casing of it stays barred.
	js = strings.ReplaceAll(js, "__Host-outer-access", platformCookie)
	js = strings.ReplaceAll(js, "__Host-outer-age", platformCookie)
	return js
}

// cookieShimSnippet is the injected head element: the shim script,
// nothing else.
func cookieShimSnippet(prefix string) []byte {
	var out []byte
	out = append(out, []byte("<script>")...)
	out = append(out, []byte(cookieShimJS(prefix))...)
	out = append(out, []byte("</script>")...)
	return out
}

// findHeadInsert is the insertion point for the shim: just past the
// closing `>` of the first `<head ...>` (case-insensitive, attributes
// allowed, never matching `<header>`), or -1 when there is none.
func findHeadInsert(html []byte) int {
	if len(html) < 6 {
		return -1
	}
	for i := 0; i+5 < len(html); i++ {
		if html[i] != '<' {
			continue
		}
		lower := bytes.ToLower(html[i+1 : i+5])
		if !bytes.Equal(lower, []byte("head")) {
			continue
		}
		switch html[i+5] {
		case '>', ' ', '\t', '\n', '\r', '/':
		default:
			continue
		}
		if rel := bytes.IndexByte(html[i:], '>'); rel >= 0 {
			return i + rel + 1
		}
		return -1
	}
	return -1
}

// injectCookieShim inserts the shim as the first child of `<head>`, or
// prepends it when the page has no head element: either way it runs before
// any app script.
func injectCookieShim(html []byte, prefix string) []byte {
	snippet := cookieShimSnippet(prefix)
	out := make([]byte, 0, len(html)+len(snippet))
	if pos := findHeadInsert(html); pos >= 0 {
		out = append(out, html[:pos]...)
		out = append(out, snippet...)
		out = append(out, html[pos:]...)
	} else {
		out = append(out, snippet...)
		out = append(out, html...)
	}
	return out
}

// shimTemplate is Outer's client shim (cookies.rs COOKIE_SHIM_JS), with
// `__Host-o.` standing for the instance prefix and the three platform
// names collapsing onto Noite's single platform cookie. Kept verbatim
// otherwise so the mapping the server applies and the one the page sees
// cannot drift apart.
const shimTemplate = `!function(){var P="__Host-o.",H="__Host-",SID="__Host-outer_sid",ACC="__Host-outer-access",AGE="__Host-outer-age";function plat(n){return n===SID||n===ACC||n===AGE}function pubOf(n){if(plat(n))return null;if(n.indexOf(P)===0)return n.slice(P.length);if(n.indexOf(H)===0)return n;return null}function storedOf(n){n=String(n);return n.indexOf(H)===0?n:P+n}function storedName(n){n=String(n);if(plat(n))return null;return storedOf(n)}function splitPair(p){var i=p.indexOf("=");return i<0?[p,""]:[p.slice(0,i),p.slice(i+1)]}try{var d=Object.getOwnPropertyDescriptor(Document.prototype,"cookie");if(d&&typeof d.get=="function"&&typeof d.set=="function"){Object.defineProperty(Document.prototype,"cookie",{configurable:true,enumerable:d.enumerable,get:function(){var raw="";try{raw=d.get.call(this)}catch(e){return ""}if(!raw)return raw;var out=[];var parts=raw.split(";");for(var i=0;i<parts.length;i++){var kv=splitPair(parts[i]);var nm=kv[0].trim();if(!nm)continue;var pub_=pubOf(nm);if(pub_===null)continue;out.push(pub_+"="+kv[1])}return out.join("; ")},set:function(v){v=String(v);var parts=v.split(";");var head=parts.shift();var kv=splitPair(head);var nm=kv[0].trim();if(!nm)return;var rest="";for(var i=0;i<parts.length;i++){if(/^\s*domain\s*=/i.test(parts[i]))continue;rest+=";"+parts[i]}try{d.set.call(this,storedOf(nm)+"="+kv[1]+"; Path=/; Secure"+rest)}catch(e){}}});}}catch(e){}try{var cs=window.cookieStore;if(cs&&typeof cs.get=="function"&&typeof cs.set=="function"&&typeof cs.delete=="function"&&typeof cs.getAll=="function"){var _get=cs.get.bind(cs),_getAll=cs.getAll.bind(cs),_set=cs.set.bind(cs),_del=cs.delete.bind(cs);function mapItem(c){if(!c||typeof c.name!="string")return null;var m=pubOf(c.name);if(m===null)return null;var o={};for(var k in c)o[k]=c[k];o.name=m;return o}function mapList(l){var out=[];for(var i=0;i<l.length;i++){var m=mapItem(l[i]);if(m!==null)out.push(m)}return out}cs.get=function(n){if(n==null)return _get().then(mapList);var s=storedName(n);if(s===null)return Promise.resolve(null);return _get(s).then(function(c){return mapItem(c)})};cs.getAll=function(n){if(n==null)return _getAll().then(mapList);if(typeof n==="string"){var s=storedName(n);if(s===null)return Promise.resolve([]);return _getAll(s).then(mapList)}return _getAll(n).then(mapList)};cs.set=function(a,b){if(typeof a==="string"){var s=storedName(a);if(s===null)return Promise.resolve();return _set({name:s,value:b,path:"/",secure:true})}var o={};for(var k in a)o[k]=a[k];var s2=storedName(o.name);if(s2===null)return Promise.resolve();o.name=s2;delete o.domain;o.path="/";o.secure=true;return _set(o,b)};cs.delete=function(a){if(typeof a==="string"){var s=storedName(a);if(s===null)return Promise.resolve();return _del({name:s,path:"/"})}var o={};for(var k in a)o[k]=a[k];var s2=storedName(o.name);if(s2===null)return Promise.resolve();o.name=s2;o.path="/";return _del(o)};}}catch(e){}}();`

// shimCSPHash allowlists exactly the injected shim script: the base64
// SHA-256 of the substituted script bytes, so the hash and the served
// script cannot drift apart. Ported from Outer's shim_csp_hash.
func shimCSPHash(prefix string) string {
	sum := sha256.Sum256([]byte(cookieShimJS(prefix)))
	return "sha256-" + base64.StdEncoding.EncodeToString(sum[:])
}

// appendShimCSPHash appends the shim's hash to the effective script
// directive of every enforced content-security-policy on a shim-injected
// response: the first of `script-src-elem`, `script-src`, `default-src`
// wins. Policies without any of them already allow inline scripts and stay
// untouched, and nothing else is weakened. Report-only policies never
// block, so they are left alone. Ported from Outer's
// append_shim_csp_hash.
func appendShimCSPHash(h http.Header, hash string) {
	policies := h.Values("Content-Security-Policy")
	if len(policies) == 0 {
		return
	}
	h.Del("Content-Security-Policy")
	for _, policy := range policies {
		h.Add("Content-Security-Policy", appendHashToPolicy(policy, hash))
	}
}

// appendHashToPolicy appends `'sha256-…'` to the effective script
// directive of one CSP policy string (see appendShimCSPHash); unchanged
// when no script or default directive is present.
func appendHashToPolicy(policy, hash string) string {
	elem, src, def := -1, -1, -1
	dirs := strings.Split(policy, ";")
	for i, d := range dirs {
		name := ""
		if f := strings.Fields(d); len(f) > 0 {
			name = f[0]
		}
		switch strings.ToLower(name) {
		case "script-src-elem":
			if elem < 0 {
				elem = i
			}
		case "script-src":
			if src < 0 {
				src = i
			}
		case "default-src":
			if def < 0 {
				def = i
			}
		}
	}
	active := elem
	if active < 0 {
		active = src
	}
	if active < 0 {
		active = def
	}
	if active < 0 {
		return policy
	}
	dirs[active] = strings.TrimRight(dirs[active], " \t\r\n") + " '" + hash + "'"
	return strings.Join(dirs, "; ")
}

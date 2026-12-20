// Console recorder for admitted look requests, ported from Outer's
// `look_response` (crates/outer/src/http/proxy.rs): when a validated
// one-time look token admits a GET, the response is buffered (bounded),
// the recorder script is injected as the first child of <head> (or
// prepended when the page has none), and Content-Length is fixed.
// Non-HTML, still-encoded, HEAD-adjacent bodyless and upgrade responses
// pass through untouched; oversize HTML streams with a skip marker
// prepended; a CSP that blocks inline scripts skips the recorder with
// its own marker. Without a consumed token none of this runs and the
// response is byte-for-byte what the app sent.
package edge

import (
	"bytes"
	"net/http"
	"strconv"
	"strings"
)

// maxLookHTMLBytes bounds the buffered recorder path: HTML at most this
// large is buffered whole; anything larger streams with the oversize
// marker. Mirrors Outer's MAX_LOOK_HTML_BYTES (browser.rs).
const maxLookHTMLBytes = 2 * 1024 * 1024

// Skip markers (HTML comments, so no CSP can block them) tell the look
// caller why an admitted page carries no recorder. Byte-identical to
// Outer's LOOK_SKIP_CSP / LOOK_SKIP_OVERSIZE.
const (
	lookSkipCSP      = "<!--__outer_look:csp-->"
	lookSkipOversize = "<!--__outer_look:oversize-->"
)

// lookRecorderJS is the page-side recorder, copied byte-for-byte from
// Outer's LOOK_RECORDER_JS (http/proxy.rs): no external src, no
// dependencies; mirrors console errors/warnings, unhandled rejections,
// resource failures and failed fetch/XHR into the #__outer_look data
// element, capping each list at 50 entries of 500 chars and escaping
// `<` as `‹` in the JSON so a logged `</script>` cannot
// truncate the element. Pinned by TestLookRecorderJSPinned.
const lookRecorderJS = `!function(){if(window.__outerLook)return;window.__outerLook=1;var N=null,C=[],F=[];function T(s){s=String(s);return s.length>500?s.slice(0,500):s}function S(){try{var I="__outer_look";N=document.getElementById(I);if(!N){N=document.createElement("script");N.type="application/json";N.id=I;(document.body||document.documentElement).appendChild(N)}N.textContent=JSON.stringify({console:C,failed:F}).replace(/</g,"\\u003c")}catch(e){}}function c(l,m,s){if(C.length>=50)return;var o={level:l,message:T(m)};if(s)o.source=T(s);C.push(o);S()}function f(u,st,er){if(F.length>=50)return;var o={url:T(u||"(unknown)")};if(st)o.status=st;else o.error=T(er||"failed");F.push(o);S()}window.addEventListener("error",function(e){var t=e.target;if(t&&t!==window){f(t.src||t.href||"",0,"load failed");return}c("error",e.message||"script error",e.filename)},true);window.addEventListener("unhandledrejection",function(e){var r=e.reason,m=r&&r.stack?String(r.stack).split("\n")[0]:(r&&r.message?r.message:String(r));c("error","unhandled rejection: "+m)});["error","warn"].forEach(function(k){try{var o=console[k];console[k]=function(){try{c(k,Array.prototype.map.call(arguments,function(a){try{return typeof a==="string"?a:JSON.stringify(a)}catch(_){return String(a)}}).join(" "))}catch(_){}return o.apply(console,arguments)}}catch(_){}});if(window.fetch){var of=window.fetch;window.fetch=function(u,o){var s=typeof u==="string"?u:(u&&u.url)||"";return of(u,o).then(function(r){if(!r.ok)f(s,r.status,"failed");return r},function(e){f(s,0,"fetch failed");throw e})}}if(window.XMLHttpRequest){try{var op=XMLHttpRequest.prototype.open,sd=XMLHttpRequest.prototype.send;XMLHttpRequest.prototype.open=function(m,u){this._olu=u;return op.apply(this,arguments)};XMLHttpRequest.prototype.send=function(b){var x=this;try{x.addEventListener("loadend",function(){try{var s=x.status;if((s<200||s>=300||s===0)&&x._olu!==undefined)f(x._olu,s,"request failed")}catch(_){}})}catch(_){}return sd.call(this,b)}}catch(_){}}S()}();`

// lookSnippet is the injected head: the recorder plus the data element
// it mirrors into.
func lookSnippet() []byte {
	out := make([]byte, 0, len(lookRecorderJS)+128)
	out = append(out, []byte("<script>")...)
	out = append(out, []byte(lookRecorderJS)...)
	out = append(out, []byte("</script><script type=\"application/json\" id=\"__outer_look\">{\"console\":[],\"failed\":[]}</script>")...)
	return out
}

// injectLookSnippet inserts the recorder as the first child of <head>
// (case-insensitive, attributes allowed, never matching <header>), or
// prepends it when the page has no head element.
func injectLookSnippet(html []byte) []byte {
	snippet := lookSnippet()
	out := make([]byte, 0, len(html)+len(snippet))
	if pos := findHeadInsert(html); pos >= 0 {
		out = append(out, html[:pos]...)
		out = append(out, snippet...)
		out = append(out, html[pos:]...)
		return out
	}
	out = append(out, snippet...)
	out = append(out, html...)
	return out
}

// cspBlocksInlineScript reports whether any enforced policy on the
// response would block the recorder's inline script, in which case
// injection is skipped. The first of script-src-elem, script-src,
// default-src wins; without 'unsafe-inline' the script cannot run (no
// nonce or hash covers a proxy-injected script), so Outer records a
// csp-blocked skip instead. Report-only policies never block and are
// not consulted. Mirrors Outer's csp_blocks_inline.
func cspBlocksInlineScript(h http.Header) bool {
	for _, policy := range h.Values("Content-Security-Policy") {
		if cspPolicyBlocksInline(policy) {
			return true
		}
	}
	return false
}

func cspPolicyBlocksInline(policy string) bool {
	var scriptSrc, scriptElem, defaultSrc string
	var hasSrc, hasElem, hasDef bool
	for _, directive := range strings.Split(policy, ";") {
		fields := strings.Fields(directive)
		if len(fields) == 0 {
			continue
		}
		switch strings.ToLower(fields[0]) {
		case "script-src-elem":
			scriptElem, hasElem = directive, true
		case "script-src":
			scriptSrc, hasSrc = directive, true
		case "default-src":
			defaultSrc, hasDef = directive, true
		}
	}
	active, ok := "", false
	switch {
	case hasElem:
		active, ok = scriptElem, true
	case hasSrc:
		active, ok = scriptSrc, true
	case hasDef:
		active, ok = defaultSrc, true
	}
	if !ok {
		return false
	}
	for _, token := range strings.Fields(active)[1:] {
		if token == "'unsafe-inline'" {
			return false
		}
	}
	return true
}

// responseEncoded reports whether the body arrived still encoded, in
// which case its bytes are opaque and must never be edited. Mirrors
// Outer's encoded check in look_response.
func responseEncoded(h http.Header) bool {
	enc := h.Get("Content-Encoding")
	return enc != "" && !strings.EqualFold(strings.TrimSpace(enc), "identity")
}

// bodylessStatus reports statuses that carry no editable document:
// informational responses, no-content, reset, not-modified and partial
// content (a range slice must never gain injected bytes). Mirrors the
// bodyless set Outer's badge/telemetry paths pass through.
func bodylessStatus(status int) bool {
	switch {
	case status >= 100 && status < 200:
		return true
	case status == http.StatusNoContent || status == http.StatusResetContent ||
		status == http.StatusNotModified || status == http.StatusPartialContent:
		return true
	}
	return false
}

// isUpgradeRequest reports whether the request asks for a protocol
// upgrade: the recorder never buffers an upgraded stream.
func isUpgradeRequest(r *http.Request) bool {
	if r.Header.Get("Upgrade") != "" {
		return true
	}
	for _, part := range strings.Split(r.Header.Get("Connection"), ",") {
		if strings.EqualFold(strings.TrimSpace(part), "upgrade") {
			return true
		}
	}
	return false
}

type lookMode uint8

const (
	lookModePass         lookMode = iota // headers committed, bytes stream through
	lookModeBuffer                       // buffering toward injection
	lookModeStream                       // oversize: marker emitted, bytes stream
	lookModeStreamMarker                 // oversize declared: committed, marker pending first write
)

// lookWriter is the buffering recorder writer for one admitted GET.
// Only admitted, non-upgrade GET responses are wrapped (the caller
// decides); this writer then passes through anything it must not edit
// (non-HTML, encoded, bodyless, 101) and buffers plain HTML up to
// maxLookHTMLBytes before injecting (or marking). finish must be
// called once the downstream handler returns, mirroring cookieWriter.
type lookWriter struct {
	http.ResponseWriter
	status   int
	sawWrite bool
	mode     lookMode
	body     bytes.Buffer
}

func (w *lookWriter) WriteHeader(status int) {
	if w.sawWrite {
		return
	}
	w.sawWrite = true
	w.status = status
	h := w.ResponseWriter.Header()
	// Encoded bytes are opaque, non-HTML is not a document the recorder
	// can run in, bodyless statuses have nothing to inject into, and a
	// 101 upgrade must handshake untouched: all stream through with
	// only the downstream chain's own header handling applied.
	if status == http.StatusSwitchingProtocols || bodylessStatus(status) ||
		!wrapCookies(h) || responseEncoded(h) {
		w.mode = lookModePass
		w.ResponseWriter.WriteHeader(status)
		return
	}
	// Plain HTML from here: the body will change under the upstream
	// validators, so this path never serves them — at commit time the
	// finish/stream paths strip ETag/Last-Modified, force
	// no-store/private (the look render must never be stored), and fix
	// Content-Length.
	if declared, ok := declaredLength(h); ok && declared > maxLookHTMLBytes {
		// Oversize on paper: never buffer. Stream with the marker in
		// front and a corrected length (Outer's declared-oversize
		// path); the marker goes out before the first body byte.
		alterLookHeaders(h)
		h.Set("Content-Length", strconv.Itoa(declared+len(lookSkipOversize)))
		w.mode = lookModeStreamMarker
		w.ResponseWriter.WriteHeader(status)
		return
	}
	w.mode = lookModeBuffer
}

func (w *lookWriter) Write(p []byte) (int, error) {
	if !w.sawWrite {
		w.WriteHeader(http.StatusOK)
	}
	switch w.mode {
	case lookModePass, lookModeStream:
		return w.ResponseWriter.Write(p)
	case lookModeStreamMarker:
		if _, err := w.ResponseWriter.Write([]byte(lookSkipOversize)); err != nil {
			return 0, err
		}
		w.mode = lookModeStream
		return w.ResponseWriter.Write(p)
	default: // lookModeBuffer
		_, _ = w.body.Write(p)
		if w.body.Len() > maxLookHTMLBytes {
			// Overflow discovered mid-read: marker, what was read,
			// then the rest streams. Length framing goes, exactly
			// as Outer's mid-read oversize path.
			h := w.ResponseWriter.Header()
			h.Del("Content-Length")
			alterLookHeaders(h)
			w.ResponseWriter.WriteHeader(w.status)
			if _, err := w.ResponseWriter.Write([]byte(lookSkipOversize)); err != nil {
				w.body.Reset()
				w.mode = lookModeStream
				return 0, err
			}
			_, err := w.ResponseWriter.Write(w.body.Bytes())
			w.body.Reset()
			w.mode = lookModeStream
			if err != nil {
				return 0, err
			}
		}
		return len(p), nil
	}
}

// finish commits a buffered page: recorder injection (or the CSP skip
// marker) with a fixed length, mirroring Outer's rebuild of the
// buffered look response. A declared-oversize stream whose body never
// arrived still owes the marker.
func (w *lookWriter) finish() {
	if !w.sawWrite {
		return
	}
	switch w.mode {
	case lookModeBuffer:
		var page []byte
		h := w.ResponseWriter.Header()
		if cspBlocksInlineScript(h) {
			page = append([]byte(lookSkipCSP), w.body.Bytes()...)
		} else {
			page = injectLookSnippet(w.body.Bytes())
		}
		alterLookHeaders(h)
		h.Del("Content-Length")
		h.Set("Content-Length", strconv.Itoa(len(page)))
		w.ResponseWriter.WriteHeader(w.status)
		_, _ = w.ResponseWriter.Write(page)
		w.mode = lookModeStream
	case lookModeStreamMarker:
		_, _ = w.ResponseWriter.Write([]byte(lookSkipOversize))
		w.mode = lookModeStream
	}
}

// Flush forwards a flush once headers are committed (passthrough and
// oversize streams). While buffering, a flush is held: committing a
// partial page would lose the injection, and the buffered bytes still
// land at finish or at the oversize switch.
func (w *lookWriter) Flush() {
	if !w.sawWrite {
		w.WriteHeader(http.StatusOK)
	}
	switch w.mode {
	case lookModeBuffer:
		return
	case lookModeStreamMarker:
		if _, err := w.ResponseWriter.Write([]byte(lookSkipOversize)); err == nil {
			w.mode = lookModeStream
		}
	}
	if f, ok := w.ResponseWriter.(http.Flusher); ok {
		f.Flush()
	}
}

// Unwrap exposes the underlying writer so http.ResponseController can
// reach its Hijacker (protocol upgrades) and deadline setters.
func (w *lookWriter) Unwrap() http.ResponseWriter { return w.ResponseWriter }

// alterLookHeaders applies the rewritten-page header handling: the
// body changed under any upstream validators, so they go, and the
// recorder page (with its per-request log element) must never be
// stored or shared-cached.
func alterLookHeaders(h http.Header) {
	h.Del("ETag")
	h.Del("Last-Modified")
	h.Set("Cache-Control", "no-store, private")
}

// declaredLength reads the upstream Content-Length, if any.
func declaredLength(h http.Header) (int, bool) {
	v := strings.TrimSpace(h.Get("Content-Length"))
	if v == "" {
		return 0, false
	}
	n, err := strconv.Atoi(v)
	if err != nil || n < 0 {
		return 0, false
	}
	return n, true
}

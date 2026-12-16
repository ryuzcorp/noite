package edge

import (
	"net/http"
	"strings"
)

// Platform-owned Void access headers. The dispatch (Noite's edge) deletes
// every client-sent copy on every request and re-sets the trusted ones only
// after it verifies the visitor's Noite ID session.
const (
	voidAccessHeaderPrefix     = "void-access-"
	voidAccessProjectHeader    = "Void-Access-Project"
	accessProjectInputHeader   = "X-Noite-Project"
	accessAssertionHeader      = "Cf-Access-Jwt-Assertion"
	accessAssertionPlaceholder = "void-stripped"
	accessTokenHeader          = "Cf-Access-Token"
	accessCookieName           = "CF_Authorization"
)

// stripVoidAccessHeaders removes every client-controlled copy of the Void
// platform identity headers and neutralizes Cloudflare Access artifacts
// before the request can reach a hook or a Worker. It runs on every app
// request (public and protected alike): a Worker must never trust identity
// a client sent.
func stripVoidAccessHeaders(r *http.Request) {
	for name := range r.Header {
		if strings.HasPrefix(strings.ToLower(name), voidAccessHeaderPrefix) {
			r.Header.Del(name)
		}
	}
	// The runner trusts this header only because the edge sets it from the
	// route table; a client copy must never survive.
	r.Header.Del(accessProjectInputHeader)
	if len(r.Header.Values(accessAssertionHeader)) > 0 {
		r.Header.Set(accessAssertionHeader, accessAssertionPlaceholder)
	}
	r.Header.Del(accessTokenHeader)
	if merged := r.Header.Get("Cookie"); merged != "" {
		stripped := stripCookieNames(merged, map[string]bool{accessCookieName: true})
		if stripped != "" {
			r.Header.Set("Cookie", stripped)
		} else {
			r.Header.Del("Cookie")
		}
	}
}

// identityCacheWriter forces responses to identity-bearing requests
// (requests that reached the Worker with a dispatch-verified
// Void-Access-Project header) to stay out of shared caches. The Worker's
// own Cache-Control and CDN cache headers cannot override this decision,
// and Vary: Cookie keeps caches from collapsing different visitors either.
type identityCacheWriter struct {
	http.ResponseWriter
	req     *http.Request
	written bool
}

func (w *identityCacheWriter) WriteHeader(status int) {
	if w.written {
		return
	}
	// Informational responses pass through like net/http: only the final
	// status counts as the header write and gets the shared-cache overrides.
	if status >= 100 && status <= 199 {
		w.ResponseWriter.WriteHeader(status)
		return
	}
	w.written = true
	if w.req != nil && w.req.Header.Get(voidAccessProjectHeader) != "" {
		h := w.ResponseWriter.Header()
		h.Set("Cache-Control", "private, no-store")
		h.Del("CDN-Cache-Control")
		h.Del("Cloudflare-CDN-Cache-Control")
		h.Del("Surrogate-Control")
		h.Add("Vary", "Cookie")
	}
	w.ResponseWriter.WriteHeader(status)
}

func (w *identityCacheWriter) Write(p []byte) (int, error) {
	if !w.written {
		w.WriteHeader(http.StatusOK)
	}
	return w.ResponseWriter.Write(p)
}

// Flush forwards flushes to the underlying writer (streaming responses).
func (w *identityCacheWriter) Flush() {
	if !w.written {
		w.WriteHeader(http.StatusOK)
	}
	if f, ok := w.ResponseWriter.(http.Flusher); ok {
		f.Flush()
	}
}

// Unwrap exposes the underlying writer to http.ResponseController so
// WebSocket upgrades and streaming responses keep working.
func (w *identityCacheWriter) Unwrap() http.ResponseWriter { return w.ResponseWriter }

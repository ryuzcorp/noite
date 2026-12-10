// Request-path helpers for the edge-state primitives (stack spec §4.5):
// the monthly cap check and the isolating response writer.
package edge

import (
	"bytes"
	"net/http"
	"strconv"
	"strings"
)

// monthlyAllowed reports whether one more request fits the route's monthly
// cap: the served total (the install-time baseline plus what this edge
// counted since — see Counter.SetBaseline). A zero cap is off.
func monthlyAllowed(route Route, c *Counter) bool {
	if route.MonthlyCap == 0 {
		return true
	}
	if route.AppZone == "" || route.MonthWindow == "" {
		return true
	}
	return c.MonthTotal(route.AppZone, route.MonthWindow) < route.MonthlyCap
}

// cookieWriter rewrites Set-Cookie into host-locked names, enforces the
// route's noindex over whatever the app sent, and injects the cookie shim
// into plain HTML pages. Compressed responses (any Content-Encoding)
// stream through untouched — injecting bytes into gzip/br bodies corrupts
// them — so only their headers are rewritten at WriteHeader time.
type cookieWriter struct {
	http.ResponseWriter
	prefix   string
	noindex  bool
	reserved map[string]bool
	status   int
	sawWrite bool
	buffer   bool
	// streamed is set once an early flush committed the injected prefix with
	// the app's Content-Length removed. Everything after that point passes
	// straight through: re-buffering would drop it, and injecting again would
	// duplicate the shim.
	streamed bool
	body     bytes.Buffer
}

// noindexWriter enforces the route's noindex on a non-isolated route,
// where nothing else about the response may change: it sets X-Robots-Tag
// after the upstream headers land and streams the body through.
type noindexWriter struct {
	http.ResponseWriter
	wrote bool
}

func (w *noindexWriter) WriteHeader(status int) {
	if w.wrote {
		return
	}
	w.wrote = true
	w.ResponseWriter.Header().Set("X-Robots-Tag", noindexValue)
	w.ResponseWriter.WriteHeader(status)
}

func (w *noindexWriter) Write(p []byte) (int, error) {
	if !w.wrote {
		w.WriteHeader(http.StatusOK)
	}
	return w.ResponseWriter.Write(p)
}

// Flush forwards the flush to the underlying writer.
// Unwrap exposes the underlying writer to http.ResponseController.
func (w *noindexWriter) Unwrap() http.ResponseWriter { return w.ResponseWriter }

func (w *noindexWriter) Flush() {
	if !w.wrote {
		w.WriteHeader(http.StatusOK)
	}
	if f, ok := w.ResponseWriter.(http.Flusher); ok {
		f.Flush()
	}
}

// wrapCookies answers whether the writer must buffer: an HTML content type.
func wrapCookies(h http.Header) bool {
	ct := h.Get("Content-Type")
	if i := strings.IndexByte(ct, ';'); i >= 0 {
		ct = ct[:i]
	}
	return strings.TrimSpace(strings.ToLower(ct)) == "text/html"
}

func (w *cookieWriter) WriteHeader(status int) {
	if w.sawWrite {
		return
	}
	w.sawWrite = true
	w.status = status
	h := w.ResponseWriter.Header()
	rewriteSetCookieHeaders(h, w.prefix, w.reserved)
	// Any Content-Encoding means the body is opaque bytes: buffering it
	// for the shim would corrupt the page, so it streams through with
	// only the header rewrites above.
	w.buffer = wrapCookies(h) && h.Get("Content-Encoding") == ""
	if w.buffer {
		// The shim changes the body length, so the app's Content-Length is
		// never the served length. Drop it before any flush can commit it;
		// finish() sets the injected length when it writes the whole page.
		h.Del("Content-Length")
		appendShimCSPHash(h, shimCSPHash(w.prefix))
	}
	if w.noindex {
		h.Set("X-Robots-Tag", noindexValue)
	}
	if !w.buffer {
		w.ResponseWriter.WriteHeader(status)
	}
}

func (w *cookieWriter) Write(p []byte) (int, error) {
	if !w.sawWrite {
		w.WriteHeader(http.StatusOK)
	}
	if !w.buffer || w.streamed {
		return w.ResponseWriter.Write(p)
	}
	return w.body.Write(p)
}

// Unwrap exposes the underlying writer to http.ResponseController (protocol
// upgrades, deadlines) without exposing the buffering.
func (w *cookieWriter) Unwrap() http.ResponseWriter { return w.ResponseWriter }

// Flush forwards the flush: a buffered HTML page flushes what it holds,
// a streamed response flushes the underlying writer.
func (w *cookieWriter) Flush() {
	if !w.sawWrite {
		w.WriteHeader(http.StatusOK)
	}
	if !w.buffer || w.streamed {
		if f, ok := w.ResponseWriter.(http.Flusher); ok {
			f.Flush()
		}
		return
	}
	if w.body.Len() > 0 {
		chunk := append([]byte(nil), w.body.Bytes()...)
		w.body.Reset()
		w.ResponseWriter.WriteHeader(w.status)
		w.status = 0
		w.streamed = true
		_, _ = w.ResponseWriter.Write(injectCookieShim(chunk, w.prefix))
		if f, ok := w.ResponseWriter.(http.Flusher); ok {
			f.Flush()
		}
	}
}

// finish injects the shim into a buffered page and writes it, fixing the
// length the injection changed.
func (w *cookieWriter) finish() {
	if !w.sawWrite {
		return
	}
	if !w.buffer || w.streamed {
		return
	}
	if w.status == 0 {
		return
	}
	status := w.status
	w.status = 0
	body := injectCookieShim(w.body.Bytes(), w.prefix)
	h := w.ResponseWriter.Header()
	h.Del("Content-Length")
	h.Set("Content-Length", strconv.Itoa(len(body)))
	w.ResponseWriter.WriteHeader(status)
	_, _ = w.ResponseWriter.Write(body)
}

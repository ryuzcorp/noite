package edge

import (
	"bytes"
	"io"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"testing"
)

// Caddy flushes after every proxied write (`flush_interval -1`), so a
// buffered HTML page can be flushed before its body is complete. The
// writer must inject the shim exactly once, keep every later write, and
// never commit the app's Content-Length, which the injected body cannot
// match. Regression: the first partial flush used to commit that length
// and net/http rejected the injected body, so the visitor got no bytes.
func TestBufferedHTMLSurvivesEarlyFlush(t *testing.T) {
	head := "<!doctype html><html><head><title>flush</title></head><body>"
	tail := strings.Repeat("a", 200) + "TAIL</body></html>"
	page := head + tail
	full := injectCookieShim([]byte(page), "__Host-n.")
	shim := cookieShimJS("__Host-n.")

	cases := []struct {
		name    string
		write   func(*cookieWriter)
		chunked bool
	}{
		{
			name: "early flush between head and body",
			write: func(w *cookieWriter) {
				_, _ = w.Write([]byte(head))
				w.Flush()
				_, _ = w.Write([]byte(tail))
			},
			chunked: true,
		},
		{
			name: "flush before the first body byte",
			write: func(w *cookieWriter) {
				w.Flush()
				_, _ = w.Write([]byte(page))
			},
		},
		{
			name: "repeated flush after streaming started",
			write: func(w *cookieWriter) {
				_, _ = w.Write([]byte(head))
				w.Flush()
				w.Flush()
				_, _ = w.Write([]byte(tail))
				w.Flush()
			},
			chunked: true,
		},
		{
			name: "single write then flush",
			write: func(w *cookieWriter) {
				_, _ = w.Write([]byte(page))
				w.Flush()
			},
			chunked: true,
		},
		{
			name: "no explicit flush",
			write: func(w *cookieWriter) {
				_, _ = w.Write([]byte(page))
			},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			srv := httptest.NewServer(http.HandlerFunc(func(rw http.ResponseWriter, r *http.Request) {
				w := &cookieWriter{ResponseWriter: rw, prefix: "__Host-n."}
				w.Header().Set("Content-Type", "text/html; charset=utf-8")
				// What an app or upstream relay advertises for its own body;
				// the injected page is longer, so this must never be served.
				w.Header().Set("Content-Length", strconv.Itoa(len(page)))
				w.Header().Add("Set-Cookie", "sid=abc; Domain=app.noite.localhost")
				w.WriteHeader(http.StatusOK)
				tc.write(w)
				w.finish()
			}))
			defer srv.Close()

			res := getUncompressed(t, srv.URL)
			defer res.Body.Close()
			got, err := io.ReadAll(res.Body)
			if err != nil {
				t.Fatalf("reading the page: %v (received %d bytes)", err, len(got))
			}
			if res.StatusCode != http.StatusOK {
				t.Fatalf("status %d", res.StatusCode)
			}
			if !bytes.Equal(got, full) {
				t.Fatalf("page changed: got %d bytes, want %d", len(got), len(full))
			}
			if n := bytes.Count(got, []byte(shim)); n != 1 {
				t.Fatalf("shim injected %d times, want exactly 1", n)
			}
			if !bytes.Contains(got, []byte("TAIL</body></html>")) {
				t.Fatal("late body bytes were dropped")
			}
			if ct := res.Header.Get("Content-Type"); ct != "text/html; charset=utf-8" {
				t.Fatalf("Content-Type %q", ct)
			}
			if cookie := res.Header.Get("Set-Cookie"); !strings.HasPrefix(cookie, "__Host-n.sid=abc") {
				t.Fatalf("Set-Cookie %q, want the host-locked rewrite", cookie)
			}
			if tc.chunked {
				if res.ContentLength != -1 || res.Header.Get("Content-Length") != "" {
					t.Fatalf("early flush must stream: ContentLength=%d header=%q", res.ContentLength, res.Header.Get("Content-Length"))
				}
			} else if res.ContentLength != int64(len(full)) || res.Header.Get("Content-Length") != strconv.Itoa(len(full)) {
				t.Fatalf("buffered write must declare the injected length: ContentLength=%d header=%q want %d", res.ContentLength, res.Header.Get("Content-Length"), len(full))
			}
		})
	}
}

// A non-HTML body is not buffered and never carries a shim: its length and
// bytes pass through unchanged even when flushed mid-body.
func TestNonHTMLBodyPassesThroughOnFlush(t *testing.T) {
	page := strings.Repeat("plain text ", 100)
	srv := httptest.NewServer(http.HandlerFunc(func(rw http.ResponseWriter, r *http.Request) {
		w := &cookieWriter{ResponseWriter: rw, prefix: "__Host-n."}
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
		w.Header().Set("Content-Length", strconv.Itoa(len(page)))
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(page[:50]))
		w.Flush()
		_, _ = w.Write([]byte(page[50:]))
		w.finish()
	}))
	defer srv.Close()

	res := getUncompressed(t, srv.URL)
	defer res.Body.Close()
	got, err := io.ReadAll(res.Body)
	if err != nil {
		t.Fatalf("reading text/plain: %v", err)
	}
	if string(got) != page {
		t.Fatalf("text/plain body changed: got %d bytes, want %d", len(got), len(page))
	}
	if res.ContentLength != int64(len(page)) || res.Header.Get("Content-Length") != strconv.Itoa(len(page)) {
		t.Fatalf("text/plain length changed: ContentLength=%d header=%q", res.ContentLength, res.Header.Get("Content-Length"))
	}
	if bytes.Contains(got, []byte("__Host-")) {
		t.Fatal("shim injected into a non-HTML body")
	}
}

// An empty HTML page still gets exactly one shim, declared with its real
// length, whether or not the writer was flushed before any body byte.
func TestEmptyHTMLBodyServesOneShim(t *testing.T) {
	shim := injectCookieShim(nil, "__Host-n.")
	srv := httptest.NewServer(http.HandlerFunc(func(rw http.ResponseWriter, r *http.Request) {
		w := &cookieWriter{ResponseWriter: rw, prefix: "__Host-n."}
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		w.WriteHeader(http.StatusOK)
		w.Flush()
		w.finish()
	}))
	defer srv.Close()

	res := getUncompressed(t, srv.URL)
	defer res.Body.Close()
	got, err := io.ReadAll(res.Body)
	if err != nil {
		t.Fatalf("reading the empty page: %v", err)
	}
	if !bytes.Equal(got, shim) {
		t.Fatalf("empty HTML body: got %d bytes, want the %d-byte shim", len(got), len(shim))
	}
	if n := bytes.Count(got, []byte(cookieShimJS("__Host-n."))); n != 1 {
		t.Fatalf("shim injected %d times, want exactly 1", n)
	}
	if res.ContentLength != int64(len(shim)) {
		t.Fatalf("empty HTML ContentLength=%d, want %d", res.ContentLength, len(shim))
	}
}

// Compressed HTML streams untouched: the shim must never be injected into
// gzip/br bytes, and an early flush keeps the body and its length.
func TestCompressedHTMLSurvivesEarlyFlush(t *testing.T) {
	raw := []byte("<html><head><title>t</title></head><body>compressed app</body></html>")
	srv := httptest.NewServer(http.HandlerFunc(func(rw http.ResponseWriter, r *http.Request) {
		w := &cookieWriter{ResponseWriter: rw, prefix: "__Host-n."}
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		w.Header().Set("Content-Encoding", "br")
		w.Header().Set("Content-Length", strconv.Itoa(len(raw)))
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write(raw[:20])
		w.Flush()
		_, _ = w.Write(raw[20:])
		w.finish()
	}))
	defer srv.Close()

	res := getUncompressed(t, srv.URL)
	defer res.Body.Close()
	got, err := io.ReadAll(res.Body)
	if err != nil {
		t.Fatalf("reading compressed HTML: %v", err)
	}
	if !bytes.Equal(got, raw) {
		t.Fatalf("compressed HTML changed: got %d bytes, want %d identical", len(got), len(raw))
	}
	if res.ContentLength != int64(len(raw)) {
		t.Fatalf("compressed HTML ContentLength=%d, want %d", res.ContentLength, len(raw))
	}
	if bytes.Contains(got, []byte("<script>")) {
		t.Fatal("shim injected into a compressed body")
	}
}

// getUncompressed keeps the client from decoding or re-encoding the test
// bodies: the writer's bytes are what this package serves.
func getUncompressed(t *testing.T, url string) *http.Response {
	t.Helper()
	client := &http.Client{Transport: &http.Transport{DisableCompression: true}}
	res, err := client.Get(url)
	if err != nil {
		t.Fatalf("get: %v", err)
	}
	return res
}

// cookieTestSink records what the cookie writer commits to the underlying
// ResponseWriter, so tests can assert streaming happens before finish().
type cookieTestSink struct {
	header   http.Header
	status   int
	body     bytes.Buffer
	writes   int
	flushes  int
	maxWrite int
}

func newCookieTestSink() *cookieTestSink {
	return &cookieTestSink{header: make(http.Header)}
}

func (s *cookieTestSink) Header() http.Header    { return s.header }
func (s *cookieTestSink) WriteHeader(status int) { s.status = status }
func (s *cookieTestSink) Write(p []byte) (int, error) {
	s.writes++
	if len(p) > s.maxWrite {
		s.maxWrite = len(p)
	}
	return s.body.Write(p)
}
func (s *cookieTestSink) Flush() { s.flushes++ }

// Flushing a buffered prefix must release the buffer's backing array: a
// long-lived streamed response should not retain up to maxCookieShimBuffer.
func TestCookieShimFlushReleasesBodyBuffer(t *testing.T) {
	sink := newCookieTestSink()
	w := &cookieWriter{ResponseWriter: sink, prefix: "__Host-n."}
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	w.WriteHeader(http.StatusOK)

	if _, err := w.Write(bytes.Repeat([]byte("a"), 64*1024)); err != nil {
		t.Fatalf("buffering headless prefix: %v", err)
	}
	if w.body.Cap() < 64*1024 {
		t.Fatalf("body capacity = %d, want grown to hold the prefix", w.body.Cap())
	}
	w.Flush()
	if w.body.Cap() != 0 {
		t.Fatalf("body capacity after flush = %d, want backing array released", w.body.Cap())
	}
}

// A <head> found in the first chunk commits the injected prefix immediately:
// the page does not wait for finish() and the rest passes straight through.
func TestCookieShimInjectsAtHeadBeforeFinish(t *testing.T) {
	sink := newCookieTestSink()
	w := &cookieWriter{ResponseWriter: sink, prefix: "__Host-n."}
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	w.WriteHeader(http.StatusOK)

	head := []byte("<!doctype html><html><head><title>early</title></head><body>")
	if _, err := w.Write(head); err != nil {
		t.Fatalf("writing head chunk: %v", err)
	}
	wantPrefix := injectCookieShim(head, "__Host-n.")
	if sink.status != http.StatusOK {
		t.Fatalf("underlying status = %d, want 200 before finish", sink.status)
	}
	if sink.writes != 1 {
		t.Fatalf("underlying writes = %d, want the injected prefix committed before finish", sink.writes)
	}
	if got := sink.body.Bytes(); !bytes.Equal(got, wantPrefix) {
		t.Fatalf("committed prefix = %d bytes, want %d bytes with shim at head", len(got), len(wantPrefix))
	}
	if w.body.Len() != 0 || !w.streamed {
		t.Fatalf("writer still buffering after head: body=%d streamed=%v", w.body.Len(), w.streamed)
	}
	if sink.flushes == 0 {
		t.Fatal("early head prefix was not flushed")
	}

	tail := []byte("tail</body></html>")
	if _, err := w.Write(tail); err != nil {
		t.Fatalf("writing tail: %v", err)
	}
	w.finish()
	want := append(append([]byte(nil), wantPrefix...), tail...)
	if got := sink.body.Bytes(); !bytes.Equal(got, want) {
		t.Fatalf("served page = %d bytes, want %d bytes", len(got), len(want))
	}
	if n := bytes.Count(sink.body.Bytes(), []byte(cookieShimJS("__Host-n."))); n != 1 {
		t.Fatalf("shim injected %d times, want 1", n)
	}
}

// A large HTML body without <head> must not be buffered whole: once the
// prefix cap is crossed the shim is prepended, the prefix is flushed and
// every later byte streams directly.
func TestCookieShimHeadlessLargeBodyStreamsBounded(t *testing.T) {
	const chunkSize = 16 * 1024
	chunk := bytes.Repeat([]byte("a"), chunkSize)
	chunks := 20 // 320 KiB > maxCookieShimBuffer
	full := bytes.Repeat(chunk, chunks)
	shimLen := len(cookieShimSnippet("__Host-n."))

	t.Run("chunked", func(t *testing.T) {
		sink := newCookieTestSink()
		w := &cookieWriter{ResponseWriter: sink, prefix: "__Host-n."}
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		w.WriteHeader(http.StatusOK)

		crossedAt := -1
		for i := range chunks {
			if _, err := w.Write(chunk); err != nil {
				t.Fatalf("chunk %d: %v", i, err)
			}
			if crossedAt < 0 && sink.writes > 0 {
				crossedAt = i
				if (i+1)*chunkSize <= maxCookieShimBuffer {
					t.Fatalf("flushed at %d bytes, before crossing cap %d", (i+1)*chunkSize, maxCookieShimBuffer)
				}
				if sink.body.Len() > maxCookieShimBuffer+chunkSize+shimLen {
					t.Fatalf("flushed %d bytes, want bounded near cap", sink.body.Len())
				}
				if w.body.Len() != 0 {
					t.Fatalf("writer still holds %d bytes after crossing cap", w.body.Len())
				}
				if sink.flushes == 0 {
					t.Fatal("headless prefix was not flushed")
				}
			}
		}
		if crossedAt < 0 {
			t.Fatal("large headless body was never streamed before finish")
		}
		if w.body.Len() != 0 || !w.streamed {
			t.Fatalf("writer still buffering after streaming: body=%d streamed=%v", w.body.Len(), w.streamed)
		}
		w.finish()
		want := injectCookieShim(full, "__Host-n.")
		if got := sink.body.Bytes(); !bytes.Equal(got, want) {
			t.Fatalf("served body = %d bytes, want %d bytes (shim prepended once)", len(got), len(want))
		}
		if sink.header.Get("Content-Length") != "" {
			t.Fatalf("streamed response declared Content-Length %q", sink.header.Get("Content-Length"))
		}
	})

	t.Run("single large write", func(t *testing.T) {
		sink := newCookieTestSink()
		w := &cookieWriter{ResponseWriter: sink, prefix: "__Host-n."}
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		w.WriteHeader(http.StatusOK)

		if _, err := w.Write(full); err != nil {
			t.Fatalf("writing body: %v", err)
		}
		if sink.writes == 0 {
			t.Fatal("large headless body was not streamed before finish")
		}
		if sink.maxWrite > maxCookieShimBuffer+1+shimLen {
			t.Fatalf("single buffered write = %d bytes, want bounded near cap", sink.maxWrite)
		}
		if w.body.Len() != 0 {
			t.Fatalf("writer still holds %d bytes after crossing cap", w.body.Len())
		}
		w.finish()
		want := injectCookieShim(full, "__Host-n.")
		if got := sink.body.Bytes(); !bytes.Equal(got, want) {
			t.Fatalf("served body = %d bytes, want %d bytes (shim prepended once)", len(got), len(want))
		}
		if sink.header.Get("Content-Length") != "" {
			t.Fatalf("streamed response declared Content-Length %q", sink.header.Get("Content-Length"))
		}
	})
}

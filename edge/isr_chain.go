// Response writer chain shared by the normal proxy path and ISR cache hits:
// builds the same wrapper stack the request path used before ISR existed so a
// cached raw worker response is transformed (cookie isolation shim, telemetry
// tag, noindex, authz private headers) exactly like a live render.
package edge

import (
	"net/http"

	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

type edgeResponseChain struct {
	head   http.ResponseWriter
	finish func()
}

func newEdgeResponseChain(w http.ResponseWriter, r *http.Request, route Route, cookiePrefix string, authz *authzRuntime, hookActive, recorder, telemetry bool) *edgeResponseChain {
	var out http.ResponseWriter = w
	if route.VoidAccess {
		out = &identityCacheWriter{ResponseWriter: out, req: r}
	}
	var lw *lookWriter
	if recorder {
		lw = &lookWriter{ResponseWriter: out}
		out = lw
	}
	if hookActive {
		out = &authzWriter{ResponseWriter: out, reserved: authz.reservedSet()}
	}
	finishLook := func() {
		if lw != nil {
			lw.finish()
		}
	}
	if route.Isolate {
		cw := &cookieWriter{
			ResponseWriter: out,
			prefix:         cookiePrefix,
			noindex:        route.NoIndex,
			reserved:       authz.reservedSet(),
		}
		head := http.ResponseWriter(cw)
		var tw *telemetryWriter
		if telemetry {
			tw = &telemetryWriter{ResponseWriter: cw}
			head = tw
		}
		return &edgeResponseChain{
			head: head,
			finish: func() {
				if tw != nil {
					tw.finish()
				}
				cw.finish()
				finishLook()
			},
		}
	}
	if route.NoIndex {
		nw := &noindexWriter{ResponseWriter: out}
		head := http.ResponseWriter(nw)
		var tw *telemetryWriter
		if telemetry {
			tw = &telemetryWriter{ResponseWriter: nw}
			head = tw
		}
		return &edgeResponseChain{
			head: head,
			finish: func() {
				if tw != nil {
					tw.finish()
				}
				finishLook()
			},
		}
	}
	if telemetry {
		tw := &telemetryWriter{ResponseWriter: out}
		return &edgeResponseChain{
			head: tw,
			finish: func() {
				tw.finish()
				finishLook()
			},
		}
	}
	return &edgeResponseChain{head: out, finish: finishLook}
}

// serveAssetSkewed wraps the call to next with the hashed-asset fallback
// writer at the bottom of the response chain (below the cookie/noindex/
// telemetry/look/authz writers): next writes into the asset writer, which
// retries fleet 404/HTML-shell asset misses against the runner, and finish()
// runs after next returned. ISR uses the same helper with its capture writer
// as w so a fallback response is visible to (and never stored by) ISR; cache
// hits return before next and never invoke this.
func serveAssetSkewed(w http.ResponseWriter, next caddyhttp.Handler, r *http.Request, route Route, table *Table) error {
	wrapped := wrapAssetSkew(w, r, route, table.RunnerUpstream, table.EdgeInternalSecret)
	err := next.ServeHTTP(wrapped, r)
	if a, ok := wrapped.(*assetSkewWriter); ok {
		a.finish()
	}
	return err
}

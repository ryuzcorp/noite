// Response writer chain shared by the normal proxy path and ISR cache hits:
// builds the same wrapper stack the request path used before ISR existed so a
// cached raw worker response is transformed (cookie isolation shim, telemetry
// tag, noindex, authz private headers) exactly like a live render.
package edge

import "net/http"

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

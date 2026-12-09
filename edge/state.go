// Project edge state and indexing policy (stack spec §4.5).
//
// A route carrying a non-active State never reaches the fleet: the edge
// answers an instance-branded page itself. The reserved StatePrefix path
// is answered by the edge on every route — an app can never serve it —
// with the state page on non-active routes and 404 on active ones.
package edge

import (
	"fmt"
	"net/http"
	"strings"
)

// Non-active project states. "active" (and the absent "") serve normally;
// "sleeping" parks through the wake-on-request hop (the runner also sets
// Asleep on those routes, so no page is needed here).
const (
	StateHeld      = "held"
	StateSuspended = "suspended"
	StateExpired   = "expired"
)

// stateStatus is the page status per non-active state: held is retryable,
// suspended is a policy refusal, expired is gone.
func stateStatus(state string) int {
	switch state {
	case StateHeld:
		return http.StatusServiceUnavailable
	case StateSuspended:
		return 451
	case StateExpired:
		return http.StatusGone
	default:
		return http.StatusServiceUnavailable
	}
}

// stateTitle is the brand line of the page. The instance brands pages
// through copy Outer sets per project; the edge only names the state, so
// no project content ever flows through the table.
func stateTitle(state string) string {
	switch state {
	case StateHeld:
		return "On hold"
	case StateSuspended:
		return "Suspended"
	case StateExpired:
		return "Expired"
	default:
		return "Unavailable"
	}
}

// statePage renders the instance-branded state page. Plain HTML with no
// app content, no cookies, no store access: it answers before any fleet,
// gate or wake hop runs.
func statePage(state string) (int, string) {
	status := stateStatus(state)
	title := stateTitle(state)
	body := fmt.Sprintf(`<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>%s</title><main style="font-family:system-ui;max-width:32rem;margin:4rem auto;padding:0 1rem"><h1>%s</h1><p>This app is currently %s. Try again later.</p></main>`, title, title, strings.ToLower(title))
	if state == StateHeld {
		body = fmt.Sprintf(`<!doctype html><meta charset="utf-8"><meta http-equiv="refresh" content="30"><meta name="viewport" content="width=device-width,initial-scale=1"><title>%s</title><main style="font-family:system-ui;max-width:32rem;margin:4rem auto;padding:0 1rem"><h1>%s</h1><p>This app is currently on hold. The page retries by itself.</p></main>`, title, title)
	}
	return status, body
}

// nonActive reports whether state answers a page instead of proxying.
// "active" and "" serve; "sleeping" wakes (handled by the Asleep flag).
func nonActive(state string) bool {
	return state == StateHeld || state == StateSuspended || state == StateExpired
}

// validState admits the wire values a table may carry, including the
// runner's explicit "active" and "sleeping".
func validState(state string) bool {
	switch state {
	case "", "active", "sleeping", StateHeld, StateSuspended, StateExpired:
		return true
	}
	return false
}

// reserved reports whether path sits under the table's reserved prefix:
// the prefix itself or anything below it. The root "/" is never a prefix
// (the runner refuses it at boot), so "/" here never swallows a site.
func reserved(prefix, path string) bool {
	if prefix == "" || prefix == "/" {
		return false
	}
	return path == prefix || strings.HasPrefix(path, prefix+"/")
}

// robotsDeny is the whole answer to /robots.txt on a noindex route.
const robotsDeny = "User-agent: *\nDisallow: /\n"

// noindexHeaders marks a response unindexable (and /robots.txt denies the
// crawl outright, overriding whatever the app serves).
const noindexValue = "noindex, nofollow"

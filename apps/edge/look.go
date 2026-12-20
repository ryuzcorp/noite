// One-time access tokens for project looks (stack spec §4.5).
//
// A project can still be shown to one visitor: the runner mints a
// token (at most 60 s, single use, project-scoped) and the edge admits
// the single request presenting it — past the state page on a held
// project, and on active or sleeping projects where the admission
// signs the hook payload's look flag and arms the console recorder —
// preferably as the `X-Noite-Look` header, or as
// `?noite_look=<raw>` in the query. Suspended and expired projects
// never admit. The table carries only SHA-256 hashes; the raw token
// lives in the mint response alone. Consumption is an in-memory
// first-presentation-wins mark, reported to the runner through
// `/edge/counts` so the next push drops the hash from the table
// (durable single use). The mark lives in edge memory:
// an edge restart inside the ≤ 60 s TTL window forgets consumed marks, so
// one replay past the restart is possible, still bounded by the expiry.
package edge

import (
	"crypto/sha256"
	"crypto/subtle"
	"encoding/hex"
	"net/http"
)

const (
	// lookHeader is the preferred carrier of the raw one-time token.
	lookHeader = "X-Noite-Look"
	// lookQuery is the query parameter carrying the raw one-time token.
	lookQuery = "noite_look"
	// maxLookTokens bounds one route's table: mints are short-lived, so
	// more than this pending at once is a runner bug, not a queue.
	maxLookTokens = 16
	// shaHexLen is a hex-encoded SHA-256.
	shaHexLen = 64
)

func isHex(s string) bool {
	for i := range s {
		c := s[i]
		if c >= '0' && c <= '9' || c >= 'a' && c <= 'f' {
			continue
		}
		return false
	}
	return true
}

// hashLookToken hashes a presented raw token the way the runner stored it.
func hashLookToken(raw string) string {
	sum := sha256.Sum256([]byte(raw))
	return hex.EncodeToString(sum[:])
}

// admitLookToken consumes one one-time token for route when the request
// presents it: the first presentation wins and a replay (or an unknown or
// expired token) is refused. now is unix seconds.
func (s *sharedState) admitLookToken(route Route, r *http.Request, now int64) bool {
	if len(route.LookTokens) == 0 {
		return false
	}
	raw := r.Header.Get(lookHeader)
	if raw == "" {
		raw = r.URL.Query().Get(lookQuery)
	}
	if raw == "" {
		return false
	}
	want := hashLookToken(raw)
	var hit string
	var expires int64
	for _, tok := range route.LookTokens {
		if tok.Expires <= now {
			continue
		}
		if len(tok.Hash) == shaHexLen && subtle.ConstantTimeCompare([]byte(tok.Hash), []byte(want)) == 1 {
			hit = tok.Hash
			expires = tok.Expires
		}
	}
	if hit == "" {
		return false
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.consumed == nil {
		s.consumed = map[string]int64{}
	}
	if _, ok := s.consumed[hit]; ok {
		return false
	}
	s.consumed[hit] = expires
	return true
}

// lookAdmissibleState reports whether a route state may consume a
// look token at all: active (absent or explicit), sleeping (wakes on
// request) and held admit one look request; suspended and expired
// never do, and presenting a token there does not consume it. Shape
// and path eligibility live in ServeHTTP: only appShape routes, never
// the hook-owned challenge path or the reserved prefix, consume.
func lookAdmissibleState(state string) bool {
	switch state {
	case "", "active", "sleeping", StateHeld:
		return true
	}
	return false
}

// consumedSnapshot lists the token hashes consumed since the last prune,
// for `/edge/counts` (the runner marks them used so the next push drops
// them from the table).
func (s *sharedState) consumedSnapshot() []string {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := make([]string, 0, len(s.consumed))
	for h := range s.consumed {
		out = append(out, h)
	}
	return out
}

// pruneConsumedLocked drops consumed marks the table no longer carries
// (the runner persisted them) and ones past expiry. Callers hold mu.
func (s *sharedState) pruneConsumedLocked(t *Table, now int64) {
	live := map[string]int64{}
	for _, r := range t.Exact {
		for _, tok := range r.LookTokens {
			live[tok.Hash] = tok.Expires
		}
	}
	for _, w := range t.Wildcards {
		for _, tok := range w.Route.LookTokens {
			live[tok.Hash] = tok.Expires
		}
	}
	for h, exp := range s.consumed {
		if _, ok := live[h]; !ok || exp <= now {
			delete(s.consumed, h)
		}
	}
}

// stripLookCredential removes the look credential from a request about to
// be proxied: the header is always dropped, and the query param is cut
// while every other param survives. The app never sees the token.
func stripLookCredential(r *http.Request) {
	r.Header.Del(lookHeader)
	if q := r.URL.Query(); q.Has(lookQuery) {
		q.Del(lookQuery)
		r.URL.RawQuery = q.Encode()
	}
}

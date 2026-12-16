package edge

import (
	"bytes"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

func TestStripVoidAccessHeaders(t *testing.T) {
	r := httptest.NewRequest(http.MethodGet, "http://app.example/", nil)
	r.Header.Set("Void-Access-Email", "forged@example.com")
	r.Header.Set("Void-Access-Project", "other-project")
	r.Header.Set("X-Noite-Project", "forged-project")
	r.Header.Set("void-access-sub", "forged-sub")
	r.Header.Set("Void-Access-Anything-Ese", "x")
	r.Header.Set("Cf-Access-Jwt-Assertion", "forged.jwt.token")
	r.Header.Set("Cf-Access-Token", "forged-token")
	r.Header.Set("Cookie", "theme=dark; CF_Authorization=cf-token; other=1")

	stripVoidAccessHeaders(r)

	for name := range r.Header {
		switch name {
		case "Void-Access-Email", "Void-Access-Project", "Void-Access-Sub", "Void-Access-Anything-Ese", "X-Noite-Project", "Cf-Access-Token":
			t.Fatalf("header %s survived the strip", name)
		}
	}
	if got := r.Header.Get("Cf-Access-Jwt-Assertion"); got != accessAssertionPlaceholder {
		t.Fatalf("Cf-Access-Jwt-Assertion = %q, want %q", got, accessAssertionPlaceholder)
	}
	cookie := r.Header.Get("Cookie")
	if cookie != "theme=dark; other=1" {
		t.Fatalf("cookie = %q, CF_Authorization must be removed and app cookies kept", cookie)
	}

	// No client Cf-Access-Jwt-Assertion means none is invented.
	bare := httptest.NewRequest(http.MethodGet, "http://app.example/", nil)
	stripVoidAccessHeaders(bare)
	if bare.Header.Get("Cf-Access-Jwt-Assertion") != "" {
		t.Fatal("placeholder invented without a client header")
	}
}

type statusRecorder struct {
	header   http.Header
	statuses []int
	body     bytes.Buffer
}

func (s *statusRecorder) Header() http.Header {
	if s.header == nil {
		s.header = make(http.Header)
	}
	return s.header
}

func (s *statusRecorder) WriteHeader(status int) {
	s.statuses = append(s.statuses, status)
}

func (s *statusRecorder) Write(p []byte) (int, error) {
	return s.body.Write(p)
}

func TestIdentityCacheWriterPasses1xxAndOverridesFinalStatus(t *testing.T) {
	r := httptest.NewRequest(http.MethodGet, "http://app.example/", nil)
	r.Header.Set("Void-Access-Project", "proj-1")
	rec := &statusRecorder{}
	w := &identityCacheWriter{ResponseWriter: rec, req: r}
	w.Header().Set("Cache-Control", "public, max-age=3600")
	w.Header().Set("CDN-Cache-Control", "max-age=3600")
	w.WriteHeader(http.StatusEarlyHints)
	if w.written {
		t.Fatal("1xx marked the response final")
	}
	// A Worker header set after the interim response must also be stripped
	// when the final status is written.
	rec.Header().Set("CDN-Cache-Control", "max-age=999")
	rec.Header().Set("Surrogate-Control", "max-age=999")
	w.WriteHeader(http.StatusFound)
	w.WriteHeader(http.StatusTeapot)
	if len(rec.statuses) != 2 || rec.statuses[0] != 103 || rec.statuses[1] != 302 {
		t.Fatalf("statuses = %v, want [103 302]", rec.statuses)
	}
	if got := rec.Header().Get("Cache-Control"); got != "private, no-store" {
		t.Fatalf("Cache-Control = %q", got)
	}
	for _, name := range []string{"CDN-Cache-Control", "Surrogate-Control"} {
		if got := rec.Header().Get(name); got != "" {
			t.Fatalf("%s survived final write: %q", name, got)
		}
	}
	if got := rec.Header().Get("Vary"); got != "Cookie" {
		t.Fatalf("Vary = %q, want Cookie", got)
	}
}

func TestIdentityCacheWriterOverridesSharedCacheHeaders(t *testing.T) {
	r := httptest.NewRequest(http.MethodGet, "http://app.example/", nil)
	r.Header.Set("Void-Access-Project", "proj-1")
	rec := httptest.NewRecorder()
	rec.Header().Set("Cache-Control", "public, max-age=3600")
	rec.Header().Set("CDN-Cache-Control", "max-age=3600")
	rec.Header().Set("Cloudflare-CDN-Cache-Control", "max-age=3600")
	rec.Header().Set("Surrogate-Control", "max-age=3600")
	w := &identityCacheWriter{ResponseWriter: rec, req: r}
	w.Header().Set("Content-Type", "text/plain")
	w.WriteHeader(http.StatusOK)
	if got := rec.Header().Get("Cache-Control"); got != "private, no-store" {
		t.Fatalf("Cache-Control = %q", got)
	}
	for _, name := range []string{"CDN-Cache-Control", "Cloudflare-CDN-Cache-Control", "Surrogate-Control"} {
		if rec.Header().Get(name) != "" {
			t.Fatalf("%s survived", name)
		}
	}
	if got := rec.Header().Get("Vary"); got != "Cookie" {
		t.Fatalf("Vary = %q, want Cookie", got)
	}

	// A public request keeps the Worker's caching headers.
	plainReq := httptest.NewRequest(http.MethodGet, "http://app.example/", nil)
	plainRec := httptest.NewRecorder()
	plainRec.Header().Set("Cache-Control", "public, max-age=60")
	w = &identityCacheWriter{ResponseWriter: plainRec, req: plainReq}
	w.WriteHeader(http.StatusOK)
	if got := plainRec.Header().Get("Cache-Control"); got != "public, max-age=60" {
		t.Fatalf("public response cache headers changed: %q", got)
	}
}

func TestVoidAccessRouteValidation(t *testing.T) {
	base := Route{Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011"}
	ok := base
	ok.VoidAccess = true
	if err := ok.validate(); err != nil {
		t.Fatalf("tenant route with void_access: %v", err)
	}
	noProject := ok
	noProject.ProjectID = ""
	if err := noProject.validate(); err == nil {
		t.Fatal("void_access without project_id must be refused")
	}
	for _, kind := range []string{KindAPI, KindGit, KindFallback} {
		bad := base
		bad.Kind = kind
		bad.VoidAccess = true
		if err := bad.validate(); err == nil {
			t.Fatalf("kind %s must refuse void_access", kind)
		}
	}
	for _, kind := range []string{KindEnv, KindEnvPark} {
		env := base
		env.Kind = kind
		env.VoidAccess = true
		if err := env.validate(); err != nil {
			t.Fatalf("preview kind %s must accept void_access: %v", kind, err)
		}
	}
	deny := Route{Kind: KindDeny, VoidAccess: true}
	if err := deny.validate(); err == nil {
		t.Fatal("deny route must refuse void_access")
	}
}

func TestEdgeRoutesStripsNoiteProjectHeaderOnEveryRoute(t *testing.T) {
	up := "127.0.0.1:20011"
	table := &Table{
		Generation: 1,
		Exact: map[string]Route{
			"api.example": {Kind: KindAPI, Upstream: up},
			// The identity host is served by the API route shape as well.
			"id.example":  {Kind: KindAPI, Upstream: up},
			"git.example": {Kind: KindGit, Upstream: up, Rewrite: "/v1/git{uri}"},
		},
		Wildcards: []Wildcard{
			{Suffix: ".example", Route: Route{Kind: KindFallback, Upstream: up}},
		},
	}
	h := testHandler(t, table)
	for _, host := range []string{"api.example", "id.example", "git.example", "fallback.example"} {
		t.Run(host, func(t *testing.T) {
			var seen string
			next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
				seen = r.Header.Get(accessProjectInputHeader)
				w.WriteHeader(http.StatusOK)
				return nil
			})
			r := requestWithVars(host)
			r.Header.Set(accessProjectInputHeader, "forged-project")
			rec := httptest.NewRecorder()
			if err := h.ServeHTTP(rec, r, next); err != nil {
				t.Fatalf("ServeHTTP: %v", err)
			}
			if rec.Code != http.StatusOK {
				t.Fatalf("status = %d, want 200", rec.Code)
			}
			if seen != "" {
				t.Fatalf("X-Noite-Project reached the platform route as %q", seen)
			}
		})
	}
}

func TestEdgeRoutesStripsForgedIdentityOnPublicAndProtectedRoutes(t *testing.T) {
	for _, protected := range []bool{false, true} {
		name := "public"
		if protected {
			name = "protected"
		}
		t.Run(name, func(t *testing.T) {
			route := Route{
				Kind:       KindTenant,
				ProjectID:  "proj-1",
				Upstream:   "127.0.0.1:20011",
				VoidAccess: protected,
			}
			table := &Table{
				Generation: 1,
				Exact:      map[string]Route{"app.example": route},
			}
			h := testHandler(t, table)
			var seen http.Header
			var final http.Header
			var inheritedCF string
			next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
				seen = r.Header.Clone()
				if protected {
					// Caddy forward_auth copies the runner's verified headers
					// onto the same request before the Worker sees it.
					r.Header.Set(voidAccessProjectHeader, "proj-1")
					r.Header.Set("Void-Access-Email", "ada@example.com")
					r.Header.Set("Void-Access-Name", "Ada%20Lovelace")
					r.Header.Set("Void-Access-Sub", "user-1")
					r.Header.Set("Void-Access-Audience", "proj-1")
					if got, _ := caddyhttp.GetVar(r.Context(), VarVoidAccess).(string); got != "1" {
						t.Errorf("edge_void_access = %q, want 1", got)
					}
				} else if got, _ := caddyhttp.GetVar(r.Context(), VarVoidAccess).(string); got != "" {
					t.Errorf("edge_void_access = %q on public route", got)
				}
				final = r.Header.Clone()
				inheritedCF = r.Header.Get(accessAssertionHeader)
				w.Header().Set("Cache-Control", "public, max-age=600")
				w.WriteHeader(http.StatusOK)
				return nil
			})
			r := requestWithVars("app.example")
			r.Header.Set("Void-Access-Email", "forged@example.com")
			r.Header.Set("Void-Access-Project", "forged-project")
			r.Header.Set("Void-Access-Name", "Forged")
			r.Header.Set("X-Noite-Project", "forged-project")
			r.Header.Set("Cf-Access-Jwt-Assertion", "forged.jwt")
			rec := httptest.NewRecorder()
			if err := h.ServeHTTP(rec, r, next); err != nil {
				t.Fatalf("ServeHTTP: %v", err)
			}
			if seen.Get("Void-Access-Email") != "" || seen.Get("Void-Access-Project") != "" || seen.Get("Void-Access-Name") != "" || seen.Get("X-Noite-Project") != "" {
				t.Fatalf("forged identity or project header reached the Worker: %v", seen)
			}
			if got, _ := caddyhttp.GetVar(r.Context(), VarProject).(string); got != "proj-1" {
				t.Errorf("edge_project = %q, want proj-1", got)
			}
			if inheritedCF != accessAssertionPlaceholder {
				t.Fatalf("Cf-Access-Jwt-Assertion reached the Worker as %q", inheritedCF)
			}
			if protected {
				if final.Get("Void-Access-Email") != "ada@example.com" {
					t.Fatalf("verified identity not passed: %v", final)
				}
				if rec.Header().Get("Cache-Control") != "private, no-store" {
					t.Fatalf("protected response Cache-Control = %q", rec.Header().Get("Cache-Control"))
				}
			} else if rec.Header().Get("Cache-Control") != "public, max-age=600" {
				t.Fatalf("public response cache headers changed: %q", rec.Header().Get("Cache-Control"))
			}
		})
	}
}

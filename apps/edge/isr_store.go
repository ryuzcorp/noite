// Bounded in-memory ISR edge store with LRU eviction by entry count and byte
// size. Entries are deployment-scoped through their key; a process-wide store
// serves every route on the edge node. Each project has a fair-share quota of
// the node budget so one tenant cannot evict another tenant's entries.
package edge

import (
	"container/list"
	"net/http"
	"sync"
	"time"
)

const (
	defaultISRMaxEntries         = 2048
	defaultISRMaxBytes           = 64 << 20
	defaultISRMaxEntry           = 1 << 20 // 1 MiB per entry
	defaultISRFairShareProjects  = 8
	defaultISRMaxVariantsPerPath = 200
)

type isrStoreLimits struct {
	maxEntries         int
	maxBytes           int64
	maxEntry           int64
	maxProjectEntries  int
	maxProjectBytes    int64
	maxVariantsPerPath int
}

func defaultISRLimits() isrStoreLimits {
	return isrStoreLimits{
		maxEntries:         defaultISRMaxEntries,
		maxBytes:           defaultISRMaxBytes,
		maxEntry:           defaultISRMaxEntry,
		maxProjectEntries:  defaultISRMaxEntries / defaultISRFairShareProjects,
		maxProjectBytes:    defaultISRMaxBytes / defaultISRFairShareProjects,
		maxVariantsPerPath: defaultISRMaxVariantsPerPath,
	}
}

type isrEntry struct {
	key            string
	projectID      string
	deploymentID   string
	host           string
	normalizedPath string
	variantURL     string
	kind           string // "html" | "json"
	status         int
	headers        http.Header
	body           []byte
	createdAt      time.Time
	ttl            int // seconds
	fingerprint    string
	bytes          int64
}

func (e *isrEntry) headerValue(name string) string {
	return e.headers.Get(name)
}

func (e *isrEntry) stale(now time.Time) bool {
	return now.Sub(e.createdAt) > time.Duration(e.ttl)*time.Second
}

func (e *isrEntry) size() int64 {
	n := int64(len(e.body))
	for k, values := range e.headers {
		n += int64(len(k) + 16)
		for _, value := range values {
			n += int64(len(value))
		}
	}
	n += int64(len(e.key) + len(e.projectID) + len(e.deploymentID) + len(e.host) + len(e.normalizedPath) + len(e.variantURL) + len(e.fingerprint))
	return n
}

type isrCache struct {
	mu           sync.Mutex
	limits       isrStoreLimits
	entries      map[string]*list.Element
	order        *list.List
	bytes        int64
	projectBytes map[string]int64
	projectCount map[string]int
	refreshing   map[string]bool
	// epoch invalidates in-flight background refreshes and miss-path stores
	// for one project on purge, so a render that started before a purge cannot
	// repopulate cleared entries (and one project's purge cannot cancel
	// another project's refreshes).
	epochs map[string]uint64
	now    func() time.Time
	// refreshDone is a test hook called after a background refresh finishes.
	refreshDone func(key string)
}

func newISRCache(limits isrStoreLimits) *isrCache {
	if limits.maxEntries <= 0 {
		limits.maxEntries = defaultISRMaxEntries
	}
	if limits.maxBytes <= 0 {
		limits.maxBytes = defaultISRMaxBytes
	}
	if limits.maxEntry <= 0 {
		limits.maxEntry = defaultISRMaxEntry
	}
	if limits.maxProjectEntries <= 0 {
		limits.maxProjectEntries = limits.maxEntries / defaultISRFairShareProjects
		if limits.maxProjectEntries < 1 {
			limits.maxProjectEntries = limits.maxEntries
		}
	}
	if limits.maxProjectBytes <= 0 {
		limits.maxProjectBytes = limits.maxBytes / defaultISRFairShareProjects
		if limits.maxProjectBytes < 1 {
			limits.maxProjectBytes = limits.maxBytes
		}
	}
	if limits.maxVariantsPerPath <= 0 {
		limits.maxVariantsPerPath = defaultISRMaxVariantsPerPath
	}
	return &isrCache{
		limits:       limits,
		entries:      map[string]*list.Element{},
		order:        list.New(),
		projectBytes: map[string]int64{},
		projectCount: map[string]int{},
		refreshing:   map[string]bool{},
		epochs:       map[string]uint64{},
		now:          time.Now,
	}
}

func (c *isrCache) nowTime() time.Time {
	if c.now != nil {
		return c.now()
	}
	return time.Now()
}

// get returns the entry and moves it to the LRU front. It does not apply TTL:
// callers interpret freshness and stale grace (see isrStaleEvictGraceSeconds).
func (c *isrCache) get(key string) *isrEntry {
	c.mu.Lock()
	defer c.mu.Unlock()
	el, ok := c.entries[key]
	if !ok {
		return nil
	}
	c.order.MoveToFront(el)
	return el.Value.(*isrEntry)
}

func (c *isrCache) removeElementLocked(el *list.Element) {
	entry := el.Value.(*isrEntry)
	c.order.Remove(el)
	delete(c.entries, entry.key)
	c.bytes -= entry.bytes
	c.projectBytes[entry.projectID] -= entry.bytes
	if c.projectBytes[entry.projectID] <= 0 {
		delete(c.projectBytes, entry.projectID)
	}
	c.projectCount[entry.projectID]--
	if c.projectCount[entry.projectID] <= 0 {
		delete(c.projectCount, entry.projectID)
	}
}

func (c *isrCache) wouldExceedVariantCapLocked(entry *isrEntry) bool {
	if entry.variantURL == "" {
		return false
	}
	seen := make(map[string]bool)
	for _, el := range c.entries {
		other := el.Value.(*isrEntry)
		if other.projectID != entry.projectID || other.deploymentID != entry.deploymentID ||
			other.host != entry.host || other.normalizedPath != entry.normalizedPath ||
			other.variantURL == "" {
			continue
		}
		if other.variantURL == entry.variantURL {
			return false
		}
		seen[other.variantURL] = true
	}
	return len(seen) >= c.limits.maxVariantsPerPath
}

func (c *isrCache) evictProjectOverQuotaLocked(projectID string) {
	for c.projectCount[projectID] > c.limits.maxProjectEntries ||
		c.projectBytes[projectID] > c.limits.maxProjectBytes {
		var victim *list.Element
		for el := c.order.Back(); el != nil; el = el.Prev() {
			if el.Value.(*isrEntry).projectID == projectID {
				victim = el
				break
			}
		}
		if victim == nil {
			return
		}
		c.removeElementLocked(victim)
	}
}

func (c *isrCache) put(entry *isrEntry) {
	if entry == nil || entry.key == "" {
		return
	}
	if entry.headers == nil {
		entry.headers = make(http.Header)
	}
	entry.bytes = entry.size()
	if entry.bytes > c.limits.maxEntry || entry.bytes > c.limits.maxProjectBytes || entry.bytes > c.limits.maxBytes {
		// Too big to keep; drop any old copy so the store never serves stale
		// content over a render that no longer fits.
		c.delete(entry.key)
		return
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	el, exists := c.entries[entry.key]
	if !exists && c.wouldExceedVariantCapLocked(entry) {
		// Variant cap reached for this path: refuse the new variant rather
		// than evicting other variants (a random query cannot flush them).
		return
	}
	if exists {
		old := el.Value.(*isrEntry)
		c.bytes -= old.bytes
		c.projectBytes[old.projectID] -= old.bytes
		c.projectCount[old.projectID]--
		el.Value = entry
		c.order.MoveToFront(el)
	} else {
		el = c.order.PushFront(entry)
		c.entries[entry.key] = el
	}
	c.bytes += entry.bytes
	c.projectBytes[entry.projectID] += entry.bytes
	c.projectCount[entry.projectID]++
	c.evictProjectOverQuotaLocked(entry.projectID)
	for len(c.entries) > c.limits.maxEntries || c.bytes > c.limits.maxBytes {
		back := c.order.Back()
		if back == nil {
			break
		}
		c.removeElementLocked(back)
	}
}

func (c *isrCache) delete(key string) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if el, ok := c.entries[key]; ok {
		c.removeElementLocked(el)
	}
}

func (c *isrCache) len() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	return len(c.entries)
}

func (c *isrCache) byteCount() int64 {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.bytes
}

// beginRefresh marks a single background refresh per key; returns false while
// one is already in flight.
func (c *isrCache) beginRefresh(key string) bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.refreshing[key] {
		return false
	}
	c.refreshing[key] = true
	return true
}

func (c *isrCache) endRefresh(key string) {
	c.mu.Lock()
	delete(c.refreshing, key)
	done := c.refreshDone
	c.mu.Unlock()
	if done != nil {
		done(key)
	}
}

func (c *isrCache) epochNow(projectID string) uint64 {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.epochs[projectID]
}

// purge deletes every entry for projectID. With all false, only entries whose
// normalized path is in paths (raw or normalized) are removed. It returns the
// number of deleted entries.
func (c *isrCache) purge(projectID string, all bool, paths []string) int {
	wanted := make(map[string]bool, len(paths))
	for _, p := range paths {
		if p == "" {
			continue
		}
		if p == "__index__" {
			wanted[p] = true
		} else {
			wanted[normalizeIsrPath(p)] = true
		}
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	c.epochs[projectID]++
	removed := 0
	for _, el := range c.entries {
		entry := el.Value.(*isrEntry)
		if entry.projectID != projectID {
			continue
		}
		if !all && !wanted[entry.normalizedPath] {
			continue
		}
		c.removeElementLocked(el)
		removed++
	}
	return removed
}

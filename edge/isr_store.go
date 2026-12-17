// Bounded in-memory ISR edge store with LRU eviction by entry count and byte
// size. Entries are deployment-scoped through their key; a process-wide store
// serves every route on the edge node.
package edge

import (
	"container/list"
	"net/http"
	"sync"
	"time"
)

const (
	defaultISRMaxEntries = 2048
	defaultISRMaxBytes   = 64 << 20
	defaultISRMaxEntry   = 8 << 20
)

type isrStoreLimits struct {
	maxEntries int
	maxBytes   int64
	maxEntry   int64
}

func defaultISRLimits() isrStoreLimits {
	return isrStoreLimits{
		maxEntries: defaultISRMaxEntries,
		maxBytes:   defaultISRMaxBytes,
		maxEntry:   defaultISRMaxEntry,
	}
}

type isrEntry struct {
	key            string
	projectID      string
	deploymentID   string
	host           string
	normalizedPath string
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
	n += int64(len(e.key) + len(e.projectID) + len(e.deploymentID) + len(e.host) + len(e.normalizedPath) + len(e.fingerprint))
	return n
}

type isrCache struct {
	mu         sync.Mutex
	limits     isrStoreLimits
	entries    map[string]*list.Element
	order      *list.List
	bytes      int64
	refreshing map[string]bool
	// epoch invalidates in-flight background refreshes on purge so a refresh
	// that started before a purge cannot repopulate the cleared entry.
	epoch uint64
	now   func() time.Time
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
	return &isrCache{
		limits:     limits,
		entries:    map[string]*list.Element{},
		order:      list.New(),
		refreshing: map[string]bool{},
		now:        time.Now,
	}
}

func (c *isrCache) nowTime() time.Time {
	if c.now != nil {
		return c.now()
	}
	return time.Now()
}

// get returns the entry and moves it to the LRU front. Entries past their
// retention ceiling are never returned by get itself; callers interpret TTL.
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

func (c *isrCache) put(entry *isrEntry) {
	if entry == nil || entry.key == "" {
		return
	}
	if entry.headers == nil {
		entry.headers = make(http.Header)
	}
	entry.bytes = entry.size()
	if entry.bytes > c.limits.maxEntry || entry.bytes > c.limits.maxBytes {
		// Too big to keep; drop any old copy so the store never serves stale
		// content over a render that no longer fits.
		c.delete(entry.key)
		return
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if el, ok := c.entries[entry.key]; ok {
		old := el.Value.(*isrEntry)
		c.bytes -= old.bytes
		el.Value = entry
		c.order.MoveToFront(el)
	} else {
		el := c.order.PushFront(entry)
		c.entries[entry.key] = el
	}
	c.bytes += entry.bytes
	for len(c.entries) > c.limits.maxEntries || c.bytes > c.limits.maxBytes {
		back := c.order.Back()
		if back == nil {
			break
		}
		evicted := back.Value.(*isrEntry)
		c.order.Remove(back)
		delete(c.entries, evicted.key)
		c.bytes -= evicted.bytes
	}
}

func (c *isrCache) delete(key string) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if el, ok := c.entries[key]; ok {
		evicted := el.Value.(*isrEntry)
		c.order.Remove(el)
		delete(c.entries, key)
		c.bytes -= evicted.bytes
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

func (c *isrCache) epochNow() uint64 {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.epoch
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
	c.epoch++
	removed := 0
	for key, el := range c.entries {
		entry := el.Value.(*isrEntry)
		if entry.projectID != projectID {
			continue
		}
		if !all && !wanted[entry.normalizedPath] {
			continue
		}
		c.order.Remove(el)
		delete(c.entries, key)
		c.bytes -= entry.bytes
		removed++
	}
	return removed
}

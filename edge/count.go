// Exact per-minute and monthly request accounting (stack spec §4.5).
//
// Every admitted request records one stamp against its app zone. The
// sliding per-minute log doubles as the enforcement source (the monthly
// cap refuses past the budget) and as the counts the runner persists into
// `edge_minute` for the usage feed. Only admitted requests count: a 429
// spends no budget and leaves no stamp, so a throttled key cannot extend
// its own window.
package edge

import (
	"sort"
	"sync"
	"time"
)

// Counter holds exact per-zone request stamps. Zones are the app-zone
// names the table shares across a project's hosts; keys are minutes, not
// identities, so memory is bounded by zones × live minutes.
//
// The runner persists the served month total as the next table's baseline
// (`Route.MonthUsed`), so the enforced total is the baseline plus only
// what this edge counted since that table installed. The install records
// an offset per zone (the in-memory count at that moment); without it a
// baseline-raising push would double-count (baseline + full in-memory
// total) and a restarted edge would under-count.
type Counter struct {
	mu sync.Mutex
	// zone -> minute (unix, truncated) -> count.
	minutes map[string]map[int64]uint64
	// zone -> month window ("2006-01") -> count, since this process started
	// counting (a restart zeroes it; the baseline carries the persisted part).
	months map[string]map[string]uint64
	// zone -> the baseline the live table carried at install, with the
	// in-memory count then. The enforced total is baseline + (now - at).
	base map[string]baseEntry
	now  func() time.Time
}

// baseEntry is one zone's install-time offset: the table's baseline for
// window, and the in-memory month count when that table installed.
type baseEntry struct {
	window   string
	baseline uint64
	at       uint64
}

// NewCounter returns a Counter using now for time (inject a fake clock in
// tests; production passes time.Now).
func NewCounter(now func() time.Time) *Counter {
	if now == nil {
		now = time.Now
	}
	return &Counter{
		minutes: map[string]map[int64]uint64{},
		months:  map[string]map[string]uint64{},
		base:    map[string]baseEntry{},
		now:     now,
	}
}

// Record counts one admitted request against zone.
func (c *Counter) Record(zone string) {
	if zone == "" {
		return
	}
	now := c.now()
	minute := now.Truncate(time.Minute).Unix()
	month := now.Format("2006-01")
	c.mu.Lock()
	defer c.mu.Unlock()
	m, ok := c.minutes[zone]
	if !ok {
		m = map[int64]uint64{}
		c.minutes[zone] = m
	}
	m[minute]++
	mm, ok := c.months[zone]
	if !ok {
		mm = map[string]uint64{}
		c.months[zone] = mm
	}
	mm[month]++
}

// SetBaseline records the install-time offset for zone: the table carried
// baseline for window, and the edge had counted raw then. The enforced
// total from here is baseline plus only what the edge counts afterwards,
// so a baseline-raising push (the runner persisted what this edge counted)
// continues the same budget instead of double-counting it. Called on every
// table install, including a restarted edge loading its file (raw is zero
// there, so the total is exactly the baseline). A stale push carrying an
// older baseline never lowers enforcement: the greater baseline wins.
func (c *Counter) SetBaseline(zone, window string, baseline uint64) {
	if zone == "" {
		return
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	raw := c.months[zone][window]
	if e, ok := c.base[zone]; ok && e.window == window && e.baseline > baseline {
		baseline = e.baseline
	}
	c.base[zone] = baseEntry{window: window, baseline: baseline, at: raw}
}

// EffectiveTotal reports the served total for zone in window: the
// install-time baseline plus what this edge counted since. Before any
// install names the zone it is the raw in-memory count.
func (c *Counter) EffectiveTotal(zone, window string) uint64 {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.effectiveLocked(zone, window)
}

func (c *Counter) effectiveLocked(zone, window string) uint64 {
	raw := c.months[zone][window]
	e, ok := c.base[zone]
	if !ok || e.window != window {
		return raw
	}
	return e.baseline + (raw - e.at)
}

// MonthTotal reports the served month count for zone in window (the
// install-time baseline plus this edge's counts since). It is what the
// runner persists as the next baseline and what the monthly cap enforces.
func (c *Counter) MonthTotal(zone, window string) uint64 {
	return c.EffectiveTotal(zone, window)
}

// Snapshot copies the per-minute buckets and the served month totals for
// the admin endpoint. Callers must not mutate the result.
func (c *Counter) Snapshot() (map[string]map[int64]uint64, map[string]map[string]uint64) {
	c.mu.Lock()
	defer c.mu.Unlock()
	minutes := make(map[string]map[int64]uint64, len(c.minutes))
	for zone, m := range c.minutes {
		cp := make(map[int64]uint64, len(m))
		for minute, n := range m {
			cp[minute] = n
		}
		minutes[zone] = cp
	}
	months := make(map[string]map[string]uint64, len(c.months))
	for zone, m := range c.months {
		for window := range m {
			if months[zone] == nil {
				months[zone] = map[string]uint64{}
			}
			months[zone][window] = c.effectiveLocked(zone, window)
		}
	}
	return minutes, months
}

// MinuteCounts snapshots zone's per-minute counts (unix minutes).
func (c *Counter) MinuteCounts(zone string) map[int64]uint64 {
	c.mu.Lock()
	defer c.mu.Unlock()
	out := map[int64]uint64{}
	for m, n := range c.minutes[zone] {
		out[m] = n
	}
	return out
}

// Zones returns the live zone names, for tests and the admin endpoint.
func (c *Counter) Zones() []string {
	c.mu.Lock()
	defer c.mu.Unlock()
	out := make([]string, 0, len(c.minutes))
	for z := range c.minutes {
		out = append(out, z)
	}
	sort.Strings(out)
	return out
}

// Prune drops zones the table no longer references and minutes older than
// keep. Month buckets stay: a cap decision within the month needs them,
// and a zone holds at most one bucket per month it served. Baselines of
// dropped zones go too: a re-added zone installs a fresh offset against
// the raw count that stayed, so its total continues instead of jumping.
func (c *Counter) Prune(keep map[string]bool, keepMinutes time.Duration) {
	cutoff := c.now().Add(-keepMinutes).Truncate(time.Minute).Unix()
	c.mu.Lock()
	defer c.mu.Unlock()
	for zone, m := range c.minutes {
		if !keep[zone] {
			delete(c.minutes, zone)
			delete(c.base, zone)
			continue
		}
		for minute := range m {
			if minute < cutoff {
				delete(m, minute)
			}
		}
	}
}

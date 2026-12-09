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
type Counter struct {
	mu sync.Mutex
	// zone -> minute (unix, truncated) -> count.
	minutes map[string]map[int64]uint64
	// zone -> month window ("2006-01") -> count.
	months map[string]map[string]uint64
	now    func() time.Time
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

// MonthTotal reports the in-memory count for zone in window.
func (c *Counter) MonthTotal(zone, window string) uint64 {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.months[zone][window]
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
// and a zone holds at most one bucket per month it served.
func (c *Counter) Prune(keep map[string]bool, keepMinutes time.Duration) {
	cutoff := c.now().Add(-keepMinutes).Truncate(time.Minute).Unix()
	c.mu.Lock()
	defer c.mu.Unlock()
	for zone, m := range c.minutes {
		if !keep[zone] {
			delete(c.minutes, zone)
			continue
		}
		for minute := range m {
			if minute < cutoff {
				delete(m, minute)
			}
		}
	}
}

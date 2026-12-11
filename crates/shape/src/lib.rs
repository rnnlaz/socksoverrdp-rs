//! Pure traffic shaping (jittered chunk splitting and token-bucket pacing) with no I/O or sleep.

use std::ops::Range;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

pub const DEFAULT_RATE: u64 = 512 * 1024;
pub const DEFAULT_BURST: u64 = 64 * 1024;
pub const DEFAULT_MIN_CHUNK: usize = 512;
pub const DEFAULT_MAX_CHUNK: usize = 1400;
pub const DEFAULT_JITTER: Duration = Duration::from_millis(4);

const MIN_PACING_SLEEP: Duration = Duration::from_millis(1);

/// Shaping parameters shared by both ends of the virtual channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShapeConfig {
    /// Sustained bytes per second; `0` disables pacing.
    pub rate: u64,
    /// Bytes a fresh stream may send before the rate cap applies.
    pub burst: u64,
    /// Smallest chunk used when splitting a payload.
    pub min_chunk: usize,
    /// Largest chunk used when splitting a payload; `0` keeps each write whole.
    pub max_chunk: usize,
    /// Longest random pause added after each paced chunk.
    pub jitter: Duration,
}

impl Default for ShapeConfig {
    fn default() -> Self {
        Self {
            rate: DEFAULT_RATE,
            burst: DEFAULT_BURST,
            min_chunk: DEFAULT_MIN_CHUNK,
            max_chunk: DEFAULT_MAX_CHUNK,
            jitter: DEFAULT_JITTER,
        }
    }
}

impl ShapeConfig {
    pub fn disabled() -> Self {
        Self {
            rate: 0,
            burst: 0,
            min_chunk: 0,
            max_chunk: 0,
            jitter: Duration::ZERO,
        }
    }

    /// Clamps chunk sizes so no split range ever exceeds `max_allowed` (must be >= 1).
    pub fn cap_chunk(mut self, max_allowed: usize) -> Self {
        let cap = max_allowed.max(1);
        if self.max_chunk == 0 {
            self.min_chunk = cap;
            self.max_chunk = cap;
        } else if self.max_chunk > cap {
            self.max_chunk = cap;
            self.min_chunk = self.min_chunk.clamp(1, cap);
        }
        self
    }
}

/// Computes jittered chunk ranges and pacing delays without blocking the caller.
#[derive(Debug)]
pub struct Shaper {
    config: ShapeConfig,
    bucket: Bucket,
    rng_state: u64,
}

impl Default for Shaper {
    fn default() -> Self {
        Self::new(ShapeConfig::default())
    }
}

impl Shaper {
    pub fn new(config: ShapeConfig) -> Self {
        Self::with_seed(config, generate_seed())
    }

    pub fn with_seed(mut config: ShapeConfig, seed: u64) -> Self {
        config.min_chunk = if config.max_chunk == 0 {
            0
        } else {
            config.min_chunk.clamp(1, config.max_chunk)
        };

        Self {
            bucket: Bucket::new(&config),
            rng_state: seed,
            config,
        }
    }

    pub fn config(&self) -> ShapeConfig {
        self.config
    }

    /// Returns contiguous ranges covering `len` bytes with jittered chunk sizes.
    pub fn split(&mut self, len: usize) -> Vec<Range<usize>> {
        let mut ranges = Vec::new();
        let mut offset = 0;
        while offset < len {
            let chunk = self.next_len(len - offset);
            ranges.push(offset..offset + chunk);
            offset += chunk;
        }
        ranges
    }

    /// Reserves `bytes` at `now` and returns the total delay (pacing + jitter) the caller
    /// should wait before sending the chunk.
    pub fn reserve(&mut self, bytes: usize, now: Instant) -> Duration {
        let pacing = self.bucket.take(bytes, now);
        let effective_pacing = if pacing >= MIN_PACING_SLEEP {
            pacing
        } else {
            Duration::ZERO
        };
        effective_pacing.saturating_add(self.next_jitter())
    }

    fn next_len(&mut self, remaining: usize) -> usize {
        let (min, max) = (self.config.min_chunk, self.config.max_chunk);
        if max == 0 || remaining <= min {
            return remaining;
        }
        min + (self.next_random() as usize % (max - min + 1)).min(remaining - min)
    }

    fn next_jitter(&mut self) -> Duration {
        let max_ms = u64::try_from(self.config.jitter.as_millis()).unwrap_or(u64::MAX);
        if max_ms == 0 {
            return Duration::ZERO;
        }
        let delay_ms = match max_ms.checked_add(1) {
            Some(span) => self.next_random() % span,
            None => self.next_random(),
        };
        Duration::from_millis(delay_ms)
    }

    fn next_random(&mut self) -> u64 {
        splitmix64(&mut self.rng_state)
    }
}

/// Token bucket whose `tokens` may go negative to carry sub-millisecond debt between calls.
#[derive(Debug)]
struct Bucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Option<Instant>,
}

impl Bucket {
    fn new(config: &ShapeConfig) -> Self {
        Self {
            rate: config.rate as f64,
            burst: config.burst as f64,
            tokens: config.burst as f64,
            last: None,
        }
    }

    fn take(&mut self, bytes: usize, now: Instant) -> Duration {
        if self.rate <= 0.0 {
            return Duration::ZERO;
        }

        let last = *self.last.get_or_insert(now);
        let elapsed = now.saturating_duration_since(last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
        self.last = Some(now);
        self.tokens -= bytes as f64;

        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-self.tokens / self.rate)
        }
    }
}

fn generate_seed() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as u64);
    NEXT.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed) ^ nanos
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use super::ShapeConfig;
    use super::Shaper;

    #[test]
    fn split_covers_payload_deterministically() {
        let cfg = ShapeConfig {
            min_chunk: 512,
            max_chunk: 1400,
            ..ShapeConfig::default()
        };
        let mut s1 = Shaper::with_seed(cfg, 12345);
        let mut s2 = Shaper::with_seed(cfg, 12345);

        let r1 = s1.split(4096);
        let r2 = s2.split(4096);
        assert_eq!(r1, r2);
        assert_eq!(r1.first().unwrap().start, 0);
        assert_eq!(r1.last().unwrap().end, 4096);
        for pair in r1.windows(2) {
            assert_eq!(pair[0].end, pair[1].start);
        }
    }

    #[test]
    fn cap_chunk_enforces_protocol_limit() {
        let cfg = ShapeConfig::disabled().cap_chunk(4096);
        let mut shaper = Shaper::with_seed(cfg, 1);
        assert_eq!(shaper.split(9000), vec![0..4096, 4096..8192, 8192..9000]);
    }

    #[test]
    fn reserve_paces_after_burst_and_adds_jitter() {
        let start = Instant::now();
        let cfg = ShapeConfig {
            rate: 1000,
            burst: 1000,
            jitter: Duration::ZERO,
            ..ShapeConfig::default()
        };
        let mut shaper = Shaper::with_seed(cfg, 7);

        assert_eq!(shaper.reserve(1000, start), Duration::ZERO);
        assert_eq!(shaper.reserve(500, start), Duration::from_millis(500));
        assert_eq!(
            shaper.reserve(100, start + Duration::from_millis(250)),
            Duration::from_millis(350)
        );
    }

    #[test]
    fn disabled_shaper_never_splits_or_waits() {
        let mut shaper = Shaper::with_seed(ShapeConfig::disabled(), 99);
        assert_eq!(shaper.split(8192), vec![0..8192]);
        assert_eq!(shaper.reserve(8192, Instant::now()), Duration::ZERO);
    }
}

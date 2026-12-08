// v0.4.6: per-rule, bidirectional, connection-shared rate limiting.
//
// One `RuleLimiter` covers BOTH the upload and download directions of a single
// rule, and is shared (Arc) across ALL of that rule's connections / UDP
// sessions / TCP+UDP listeners. This is deliberate: a `tcp_udp` rule must NOT
// get double the budget, and the cap is on the RULE's aggregate traffic, not
// per-connection.
//
// Implementation: a continuously-refilled token bucket per direction. The
// balance math is done in a SYNCHRONOUS `Bucket::charge()` that runs under the
// bucket lock and returns how long the caller must sleep; the SLEEP then
// happens AFTER the lock is released (RuleLimiter::charge). This is critical:
// the bucket is shared across ALL of a rule's connections, so if a throttled
// connection slept while holding the lock, every other connection of the rule
// would be frozen behind it (head-of-line blocking → jitter + unfairness).
//
// The balance is allowed to go NEGATIVE ("debt"): a chunk LARGER than the burst
// capacity is still admitted, it just incurs a proportionally longer wait to
// repay the debt. (The earlier version capped the balance and looped forever
// when `want > rate*burst`, hanging any connection whose read chunk exceeded
// one second of the configured rate — e.g. a 64 KiB read on a sub-512 kbps
// limit.) Steady-state throughput still equals the cap; short bursts up to one
// second of traffic are allowed.
//
// A rate of 0 / None means unlimited: `acquire()` is a no-op, so unlimited
// rules pay only a single branch per chunk.

use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

/// One second of burst capacity — lets a connection send a full-rate chunk
/// immediately, then throttle back to the refill rate.
const BURST_SECS: u64 = 1;

/// Cap on one wait step while an existing debt clears, so tasks wake promptly
/// instead of sleeping for long stretches behind cancelled/slow peers.
const MAX_WAIT_STEP: Duration = Duration::from_millis(250);

/// v1.3.8: a waiter in debt sleeps a random 0-20% longer than the debt needs.
/// Every waiter on a bucket computes the same wake-up time, so without this
/// they all wake together, one wins the tokens and the rest go back to sleep
/// having only fought over the lock.
const WAIT_JITTER: f64 = 0.2;

/// `wait` stretched by `frac` (0.0..1.0) of `WAIT_JITTER`.
fn jittered(wait: Duration, frac: f64) -> Duration {
    wait + wait.mul_f64(WAIT_JITTER * frac.clamp(0.0, 1.0))
}

/// A uniform-ish fraction in 0.0..1.0. `RandomState::new()` is freshly keyed
/// on every call, which is plenty for spreading wake-ups (no crate needed).
fn jitter_fraction() -> f64 {
    use std::hash::BuildHasher;
    let h = std::collections::hash_map::RandomState::new().hash_one(std::time::Instant::now());
    (h >> 11) as f64 / (1u64 << 53) as f64
}

enum ChargeOutcome {
    /// Tokens were charged and balance stayed >= 0; proceed immediately.
    Ready,
    /// Tokens were charged (from a non-negative balance into debt); sleep for
    /// this chunk's own debt and then proceed.
    ChargedWait(Duration),
    /// The bucket is already in debt from an earlier caller. Sleep without
    /// charging yet and retry — prevents unbounded multi-minute debt buildup
    /// under high concurrency and leaves zero phantom debt if the task cancels.
    WaitBeforeCharge(Duration),
}

struct Bucket {
    /// Refill rate in bytes/sec. 0 = this direction is unlimited.
    rate_bps: u64,
    /// Current token balance in bytes. The POSITIVE side is capped at
    /// rate_bps * BURST_SECS; the balance MAY go negative for a single chunk
    /// once tokens >= 0 so a chunk bigger than burst capacity is still admitted.
    tokens: f64,
    last_refill: Instant,
}

impl Bucket {
    fn new(rate_bps: u64) -> Self {
        Self {
            rate_bps,
            // Start full so the first chunk isn't artificially delayed.
            tokens: rate_bps.saturating_mul(BURST_SECS) as f64,
            last_refill: Instant::now(),
        }
    }

    fn refill(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;

        let cap = self.rate_bps.saturating_mul(BURST_SECS) as f64;
        self.tokens += elapsed * self.rate_bps as f64;
        if self.tokens > cap {
            // Only the positive (burst-credit) side is capped; debt is not.
            self.tokens = cap;
        }
    }

    /// SYNCHRONOUS: refill by elapsed wall time, then either:
    /// - wait without charging if the bucket is already in debt (so high
    ///   concurrency cannot stack unbounded debt and cancelled waiters never
    ///   leak ghost debt), or
    /// - charge `want` bytes once `tokens >= 0` (allowing a single chunk larger
    ///   than `BURST_SECS * rate_bps` to proceed after repaying its own debt).
    ///
    /// Never sleeps under the lock — the caller drops the mutex guard first.
    fn try_charge(&mut self, want: u64) -> ChargeOutcome {
        if self.rate_bps == 0 {
            return ChargeOutcome::Ready;
        }
        self.refill();

        if self.tokens < 0.0 {
            let wait = Duration::from_secs_f64((-self.tokens / self.rate_bps as f64).max(0.001))
                .min(MAX_WAIT_STEP);
            return ChargeOutcome::WaitBeforeCharge(wait);
        }

        self.tokens -= want as f64;
        if self.tokens >= 0.0 {
            ChargeOutcome::Ready
        } else {
            ChargeOutcome::ChargedWait(Duration::from_secs_f64(-self.tokens / self.rate_bps as f64))
        }
    }

    /// Non-blocking policing check (used on the single-loop UDP upload path):
    /// admits `want` bytes iff the bucket is not currently in debt; otherwise
    /// returns `false` immediately without sleeping or charging debt.
    fn try_admit(&mut self, want: u64) -> bool {
        if self.rate_bps == 0 {
            return true;
        }
        self.refill();
        if self.tokens < 0.0 {
            return false;
        }
        self.tokens -= want as f64;
        true
    }
}

/// Per-rule rate limiter. Shared across all connections of the rule.
pub struct RuleLimiter {
    upload: Mutex<Bucket>,
    download: Mutex<Bucket>,
    /// Cached so callers can short-circuit without locking when both are zero.
    unlimited: bool,
}

impl RuleLimiter {
    /// `upload_bps` / `download_bps` are bytes/sec; None / 0 means unlimited.
    pub fn new(upload_bps: Option<u64>, download_bps: Option<u64>) -> Self {
        let up = upload_bps.unwrap_or(0);
        let down = download_bps.unwrap_or(0);
        Self {
            upload: Mutex::new(Bucket::new(up)),
            download: Mutex::new(Bucket::new(down)),
            unlimited: up == 0 && down == 0,
        }
    }

    #[allow(dead_code)]
    pub fn unlimited() -> Self {
        Self::new(None, None)
    }

    #[allow(dead_code)]
    pub fn is_unlimited(&self) -> bool {
        self.unlimited
    }

    /// Charge `n` bytes against a bucket, waiting until prior debt clears so
    /// debt never stacks unboundedly across many concurrent connections.
    /// The lock is held ONLY for the synchronous `try_charge()` and is dropped
    /// BEFORE any sleep.
    async fn charge(bucket: &Mutex<Bucket>, n: u64) {
        loop {
            let outcome = { bucket.lock().await.try_charge(n) };
            match outcome {
                ChargeOutcome::Ready => return,
                ChargeOutcome::ChargedWait(w) => {
                    tokio::time::sleep(w).await;
                    return;
                }
                ChargeOutcome::WaitBeforeCharge(w) => {
                    tokio::time::sleep(jittered(w, jitter_fraction())).await;
                }
            }
        }
    }

    /// Reserve `n` upload (client→target) bytes. No-op for unlimited limiters.
    pub async fn acquire_upload(&self, n: u64) {
        if self.unlimited {
            return;
        }
        Self::charge(&self.upload, n).await;
    }

    /// Non-blocking upload admission check for datagram receive loops.
    pub async fn try_acquire_upload(&self, n: u64) -> bool {
        if self.unlimited {
            return true;
        }
        self.upload.lock().await.try_admit(n)
    }

    /// Reserve `n` download (target→client) bytes. No-op for unlimited limiters.
    pub async fn acquire_download(&self, n: u64) {
        if self.unlimited {
            return;
        }
        Self::charge(&self.download, n).await;
    }
}

/// A handle that is either a real shared limiter or "no limit" (the common
/// case for v0.4.5 rules and any rule with 0 caps). Cloned cheaply into every
/// connection / UDP session task of a rule.
#[derive(Clone)]
pub enum RateLimit {
    Unlimited,
    Limited(Arc<RuleLimiter>),
}

impl RateLimit {
    /// Build the shared limiter for a listener's (rule_id, direction) caps.
    /// `None`/0 on both sides → Unlimited (zero per-connection overhead).
    pub fn new(upload_bps: Option<u64>, download_bps: Option<u64>) -> Self {
        if upload_bps.unwrap_or(0) == 0 && download_bps.unwrap_or(0) == 0 {
            RateLimit::Unlimited
        } else {
            RateLimit::Limited(Arc::new(RuleLimiter::new(upload_bps, download_bps)))
        }
    }

    pub async fn acquire_upload(&self, n: u64) {
        if let RateLimit::Limited(l) = self {
            l.acquire_upload(n).await;
        }
    }
    pub async fn try_acquire_upload(&self, n: u64) -> bool {
        match self {
            RateLimit::Unlimited => true,
            RateLimit::Limited(l) => l.try_acquire_upload(n).await,
        }
    }
    pub async fn acquire_download(&self, n: u64) {
        if let RateLimit::Limited(l) = self {
            l.acquire_download(n).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unlimited_is_instant_noop() {
        let r = RateLimit::new(None, None);
        assert!(matches!(r, RateLimit::Unlimited));
        // Should return immediately even for a huge amount.
        let start = Instant::now();
        r.acquire_upload(u64::MAX / 2).await;
        r.acquire_download(u64::MAX / 2).await;
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn acquire_blocks_then_refills() {
        // 1000 byte/s. Requesting 1000 bytes right away consumes the initial
        // full bucket; requesting another 1000 immediately must wait ~1s.
        let r = RateLimit::new(Some(1000), Some(1000));
        r.acquire_upload(1000).await; // drains burst
        let start = Instant::now();
        r.acquire_upload(1000).await; // must refill ~1s
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(900),
            "expected ~1s wait, got {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn shared_bucket_aggregates_across_clone() {
        // Two tasks sharing one limiter must draw from the SAME bucket, so the
        // combined rate is capped, not doubled.
        let r = RateLimit::new(Some(1000), Some(0));
        // Drain the initial burst once.
        r.acquire_upload(1000).await;
        let r2 = r.clone();
        let h1 = tokio::spawn(async move { r.acquire_upload(500).await });
        let h2 = tokio::spawn(async move { r2.acquire_upload(500).await });
        let start = Instant::now();
        h1.await.unwrap();
        h2.await.unwrap();
        // Together they requested 1000 bytes at 1000 byte/s → ~1s total (the
        // two halves may serialize on the bucket lock, but the refill time is
        // bounded by the aggregate amount).
        assert!(start.elapsed() >= Duration::from_millis(900));
    }

    /// Regression: a chunk LARGER than the burst capacity (rate * BURST_SECS)
    /// must still complete, not loop forever. The old code capped the balance
    /// below `want` and spun forever, hanging the connection. Rate is high so
    /// the real wait is short (~0.5s).
    #[tokio::test]
    async fn large_chunk_over_burst_does_not_hang() {
        // 100_000 B/s, burst cap = 100_000. Ask for 150_000 (1.5× the cap).
        let r = RateLimit::new(Some(100_000), None);
        let start = Instant::now();
        r.acquire_upload(150_000).await;
        let elapsed = start.elapsed();
        // Starts with the full 100_000 burst → 50_000 debt at 100_000 B/s ≈ 0.5s.
        assert!(
            elapsed >= Duration::from_millis(400),
            "must wait to repay the debt, got {:?}",
            elapsed
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "must not hang — the wait is finite, got {:?}",
            elapsed
        );
    }

    /// Two connections sharing a rate-limited bucket both complete and the
    /// aggregate is paced to the cap (not doubled). The lock is provably NOT
    /// held during the sleep because `Bucket::charge` is synchronous and its
    /// guard is dropped before `RuleLimiter::charge` sleeps.
    #[tokio::test]
    async fn concurrent_charges_complete_and_pace_to_cap() {
        let r = RateLimit::new(Some(100_000), None);
        r.acquire_upload(100_000).await; // drain the burst
        let r2 = r.clone();
        let start = Instant::now();
        let h1 = tokio::spawn(async move { r.acquire_upload(50_000).await });
        let h2 = tokio::spawn(async move { r2.acquire_upload(50_000).await });
        h1.await.unwrap();
        h2.await.unwrap();
        // 100_000 bytes of debt at 100_000 B/s → the later charger waits ~1s;
        // both sleep concurrently, so total ≈ 1s (bounded, no deadlock).
        let elapsed = start.elapsed();
        assert!(
            (Duration::from_millis(800)..Duration::from_secs(3)).contains(&elapsed),
            "aggregate must pace to the cap, got {:?}",
            elapsed
        );
    }

    /// A waiting task cancelled before it reaches the front must NOT leave
    /// phantom debt behind for other connections sharing the same rule limiter.
    #[tokio::test]
    async fn cancelled_waiter_leaves_no_phantom_debt() {
        let r = RateLimit::new(Some(100_000), None);
        // Drain burst + create 300ms of debt (tokens = -30_000).
        r.acquire_upload(130_000).await;
        // Immediately drain again so bucket is in debt (~300ms).
        let r_holder = r.clone();
        let holder = tokio::spawn(async move { r_holder.acquire_upload(30_000).await });
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Spawn 20 waiters each wanting 100_000 bytes (would stack 20s of debt
        // under the old unbounded-debt design) and cancel them immediately.
        let mut waiters = Vec::new();
        for _ in 0..20 {
            let rc = r.clone();
            waiters.push(tokio::spawn(
                async move { rc.acquire_upload(100_000).await },
            ));
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        for w in waiters {
            w.abort();
            let _ = w.await;
        }
        holder.await.unwrap();

        // A fresh caller must finish promptly (~0.1s), NOT wait 20s for aborted waiters.
        let start = Instant::now();
        r.acquire_upload(10_000).await;
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "cancelled waiters must not leave phantom debt, took {:?}",
            start.elapsed()
        );
    }

    /// v1.3.8: the debt wait is stretched by at most 20%, never shortened.
    #[test]
    fn debt_waits_are_jittered_within_bounds() {
        let w = Duration::from_millis(200);
        assert_eq!(jittered(w, 0.0), w);
        assert_eq!(jittered(w, 1.0), Duration::from_millis(240));
        assert_eq!(jittered(w, 7.0), Duration::from_millis(240), "clamped");
        for _ in 0..1000 {
            let f = jitter_fraction();
            assert!((0.0..1.0).contains(&f), "{f}");
        }
    }

    /// Non-blocking UDP upload admission: returns immediately without sleeping,
    /// admits when non-negative, rejects while in debt, and admits after refill.
    #[tokio::test]
    async fn try_acquire_upload_never_blocks_and_polices_over_cap() {
        let r = RateLimit::new(Some(10_000), None);
        let start = Instant::now();
        // Consumes initial 10_000 burst + 2_000 debt (~200ms).
        assert!(r.try_acquire_upload(12_000).await);
        // Immediately over cap: rejected without sleeping.
        assert!(!r.try_acquire_upload(100).await);
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "try_acquire_upload must never sleep"
        );
        // After refill (~250ms), admitted again.
        tokio::time::sleep(Duration::from_millis(260)).await;
        assert!(r.try_acquire_upload(100).await);
    }
}

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

const UNKNOWN_TOTAL: u64 = u64::MAX;

pub type ProgressCallback = Arc<dyn Fn(u64, Option<u64>) + Send + Sync>;

#[derive(Default)]
struct MonotonicGuardState {
    max_bp: u64,
    max_unknown_bytes: u64,
    emitted_any: bool,
    last_emitted: Option<(u64, Option<u64>)>,
}

/// Wraps a [`ProgressCallback`] with a mutex-serialized monotonic basis-point (`0..=10_000`)
/// high-water mark so retries, WAN failovers, 403 candidate switches, and concurrent chunks
/// never emit backward progress percentages.
pub fn wrap_monotonic_progress(cb: ProgressCallback) -> ProgressCallback {
    let state = Arc::new(Mutex::new(MonotonicGuardState::default()));
    Arc::new(move |done: u64, total_opt: Option<u64>| {
        let Ok(mut g) = state.lock() else {
            return;
        };
        match total_opt {
            Some(tot) if tot > 0 => {
                let bp = ((u128::from(done) * 10_000) / u128::from(tot)).min(10_000) as u64;
                if bp < g.max_bp {
                    return;
                }
                if g.emitted_any {
                    if let Some((prev_done, Some(prev_tot))) = g.last_emitted
                        && prev_tot == tot
                        && done <= prev_done
                    {
                        return;
                    }
                    if g.last_emitted == Some((done, Some(tot))) {
                        return;
                    }
                }
                g.max_bp = bp;
                g.emitted_any = true;
                g.last_emitted = Some((done, Some(tot)));
                cb(done, Some(tot));
            }
            _ => {
                if g.max_bp > 0 && done == 0 {
                    return;
                }
                let effective_done = done.max(g.max_unknown_bytes);
                if g.emitted_any && g.last_emitted == Some((effective_done, None)) {
                    return;
                }
                g.max_unknown_bytes = effective_done;
                g.emitted_any = true;
                g.last_emitted = Some((effective_done, None));
                cb(effective_done, None);
            }
        }
    })
}

/// RAII guard for retryable chunk/stream transfer loops.
/// Bytes added via [`AttemptBytesGuard::add`] are rolled back on `Drop` unless [`AttemptBytesGuard::commit`]
/// is called after the transfer is verified complete.
pub struct AttemptBytesGuard<'a> {
    progress: &'a DownloadProgress,
    reported: u64,
    committed: bool,
}

impl<'a> AttemptBytesGuard<'a> {
    pub fn new(progress: &'a DownloadProgress) -> Self {
        Self {
            progress,
            reported: 0,
            committed: false,
        }
    }

    pub fn add(&mut self, delta: u64) {
        if delta > 0 {
            self.reported = self.reported.saturating_add(delta);
            self.progress.inc(delta);
        }
    }

    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for AttemptBytesGuard<'_> {
    fn drop(&mut self) {
        if !self.committed && self.reported > 0 {
            self.progress.rollback(self.reported);
        }
    }
}

struct DualStreamState {
    v_done: u64,
    a_done: u64,
    v_total: Option<u64>,
    a_total: Option<u64>,
    locked_total: Option<u64>,
}

/// Aggregates independent video and audio [`DownloadProgress`] handles into a single
/// combined progress bar / callback without allowing one stream's `set_total` or
/// `set_initial(0)` to overwrite the combined total or wipe the sibling stream's bytes.
pub struct DualStreamProgress {
    pub video_progress: DownloadProgress,
    pub audio_progress: DownloadProgress,
    bar: Option<ProgressBar>,
    callback: Option<ProgressCallback>,
    state: Arc<Mutex<DualStreamState>>,
}

impl DualStreamProgress {
    pub fn new(
        enabled: bool,
        video_total: Option<u64>,
        audio_total: Option<u64>,
        label: &str,
        callback: Option<ProgressCallback>,
    ) -> Self {
        let locked_total = match (video_total, audio_total) {
            (Some(v), Some(a)) => Some(v + a),
            _ => None,
        };
        let bar = if enabled {
            let b = match locked_total {
                Some(total) => {
                    ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr())
                }
                None => ProgressBar::with_draw_target(None, ProgressDrawTarget::stderr()),
            };
            let tpl = if locked_total.is_some() {
                "{prefix:.bold} [{bar:30.green/dim}] {bytes}/{total_bytes} ({bytes_per_sec}, {eta})"
            } else {
                "{spinner:.green} {prefix:.bold} {bytes} ({bytes_per_sec})"
            };
            if let Ok(style) = ProgressStyle::with_template(tpl) {
                b.set_style(style.progress_chars("##-"));
            }
            b.set_prefix(label.to_string());
            Some(b)
        } else {
            None
        };

        let guarded_cb = callback.map(wrap_monotonic_progress);
        let state = Arc::new(Mutex::new(DualStreamState {
            v_done: 0,
            a_done: 0,
            v_total: video_total,
            a_total: audio_total,
            locked_total,
        }));

        let make_child_cb = |is_video: bool| -> ProgressCallback {
            let state_c = Arc::clone(&state);
            let bar_c = bar.clone();
            let cb_c = guarded_cb.clone();
            Arc::new(move |done: u64, tot: Option<u64>| {
                let Ok(mut g) = state_c.lock() else {
                    return;
                };
                if is_video {
                    g.v_done = done;
                    if let Some(t) = tot {
                        g.v_total = Some(t);
                    }
                } else {
                    g.a_done = done;
                    if let Some(t) = tot {
                        g.a_total = Some(t);
                    }
                }
                let combined_tot = g.locked_total.or_else(|| match (g.v_total, g.a_total) {
                    (Some(v), Some(a)) => Some(v + a),
                    _ => None,
                });
                let sum = g.v_done.saturating_add(g.a_done);
                if let Some(ref b) = bar_c {
                    if let Some(ct) = combined_tot {
                        b.set_length(ct);
                    }
                    b.set_position(sum);
                }
                if let Some(ref cb) = cb_c {
                    cb(sum, combined_tot);
                }
            })
        };

        let video_progress =
            DownloadProgress::with_callback(false, video_total, "video", Some(make_child_cb(true)));
        let audio_progress = DownloadProgress::with_callback(
            false,
            audio_total,
            "audio",
            Some(make_child_cb(false)),
        );

        Self {
            video_progress,
            audio_progress,
            bar,
            callback: guarded_cb,
            state,
        }
    }

    pub fn finish(&self) {
        self.video_progress.finish();
        self.audio_progress.finish();
        if let Ok(mut g) = self.state.lock() {
            g.v_done = self.video_progress.downloaded();
            g.a_done = self.audio_progress.downloaded();
            let combined_tot = g.locked_total.or_else(|| match (g.v_total, g.a_total) {
                (Some(v), Some(a)) => Some(v + a),
                _ => None,
            });
            let sum = g.v_done.saturating_add(g.a_done);
            if let Some(ref cb) = self.callback {
                cb(sum, combined_tot);
            }
        }
        if let Some(ref b) = self.bar {
            b.finish_and_clear();
        }
    }
}

#[derive(Clone)]
pub struct DownloadProgress {
    bar: Option<ProgressBar>,
    downloaded: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    callback: Option<ProgressCallback>,
    last_cb_ms: Arc<AtomicU64>,
    started_at: Instant,
}

impl DownloadProgress {
    pub fn new(enabled: bool, total_bytes: Option<u64>, label: &str) -> Self {
        Self::with_callback(enabled, total_bytes, label, None)
    }

    pub fn with_callback(
        enabled: bool,
        total_bytes: Option<u64>,
        label: &str,
        callback: Option<ProgressCallback>,
    ) -> Self {
        let bar = if enabled {
            let b = match total_bytes {
                Some(total) => {
                    ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr())
                }
                None => ProgressBar::with_draw_target(None, ProgressDrawTarget::stderr()),
            };
            let tpl = if total_bytes.is_some() {
                "{prefix:.bold} [{bar:30.green/dim}] {bytes}/{total_bytes} ({bytes_per_sec}, {eta})"
            } else {
                "{spinner:.green} {prefix:.bold} {bytes} ({bytes_per_sec})"
            };
            if let Ok(style) = ProgressStyle::with_template(tpl) {
                b.set_style(style.progress_chars("##-"));
            }
            b.set_prefix(label.to_string());
            Some(b)
        } else {
            None
        };

        Self {
            bar,
            downloaded: Arc::new(AtomicU64::new(0)),
            total: Arc::new(AtomicU64::new(total_bytes.unwrap_or(UNKNOWN_TOTAL))),
            callback,
            last_cb_ms: Arc::new(AtomicU64::new(0)),
            started_at: Instant::now(),
        }
    }

    pub fn set_total(&self, total_bytes: u64) {
        self.total.store(total_bytes, Ordering::Relaxed);
        if let Some(ref bar) = self.bar {
            bar.set_length(total_bytes);
            let tpl = "{prefix:.bold} [{bar:30.green/dim}] {bytes}/{total_bytes} ({bytes_per_sec}, {eta})";
            if let Ok(style) = ProgressStyle::with_template(tpl) {
                bar.set_style(style.progress_chars("##-"));
            }
        }
        if let Some(ref cb) = self.callback {
            cb(self.downloaded.load(Ordering::Relaxed), Some(total_bytes));
        }
    }

    pub fn total(&self) -> Option<u64> {
        let val = self.total.load(Ordering::Relaxed);
        if val == UNKNOWN_TOTAL {
            None
        } else {
            Some(val)
        }
    }

    pub fn inc(&self, delta: u64) {
        let total = self.downloaded.fetch_add(delta, Ordering::Relaxed) + delta;
        if let Some(ref bar) = self.bar {
            bar.set_position(total);
        }
        if let Some(ref cb) = self.callback {
            let now_ms = self.started_at.elapsed().as_millis() as u64;
            let prev = self.last_cb_ms.load(Ordering::Relaxed);
            if now_ms.saturating_sub(prev) >= 200
                && self
                    .last_cb_ms
                    .compare_exchange(prev, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                cb(total, self.total());
            }
        }
    }

    pub fn downloaded(&self) -> u64 {
        self.downloaded.load(Ordering::Relaxed)
    }

    pub fn set_initial(&self, initial: u64) {
        self.downloaded.store(initial, Ordering::Relaxed);
        if let Some(ref bar) = self.bar {
            bar.set_position(initial);
        }
    }

    pub fn rollback(&self, delta: u64) {
        if delta == 0 {
            return;
        }
        let mut cur = self.downloaded.load(Ordering::Relaxed);
        let updated = loop {
            let next = cur.saturating_sub(delta);
            match self.downloaded.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break next,
                Err(actual) => cur = actual,
            }
        };
        if let Some(ref bar) = self.bar {
            bar.set_position(updated);
        }
    }

    pub fn finish(&self) {
        if let Some(ref cb) = self.callback {
            cb(self.downloaded.load(Ordering::Relaxed), self.total());
        }
        if let Some(ref bar) = self.bar {
            bar.finish_and_clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_progress_callback_emits_on_set_total_and_finish() {
        let events = Arc::new(std::sync::Mutex::new(Vec::<(u64, Option<u64>)>::new()));
        let events_c = events.clone();
        let cb: ProgressCallback = Arc::new(move |done, total| {
            if let Ok(mut g) = events_c.lock() {
                g.push((done, total));
            }
        });
        let p = DownloadProgress::with_callback(false, None, "test", Some(cb));
        p.set_total(1000);
        p.inc(500);
        p.finish();
        let captured = events.lock().unwrap();
        assert!(captured.len() >= 2);
        assert_eq!(captured[0], (0, Some(1000)));
        assert_eq!(*captured.last().unwrap(), (500, Some(1000)));
    }

    #[test]
    fn test_monotonic_callback_across_failover_and_total_change() {
        let events = Arc::new(Mutex::new(Vec::<(u64, Option<u64>)>::new()));
        let events_c = events.clone();
        let raw_cb: ProgressCallback = Arc::new(move |done, total| {
            events_c.lock().unwrap().push((done, total));
        });
        let guarded = wrap_monotonic_progress(raw_cb);

        // Fresh emission at 0% allowed
        guarded(0, Some(1_000));
        // 55% on primary stream
        guarded(550, Some(1_000));
        // Failover resets to 0 / 5_000_000 and 15% (750_000 / 5_000_000) -> must be suppressed
        guarded(0, Some(5_000_000));
        guarded(750_000, Some(5_000_000));
        // Unknown total with 0 bytes after >0% -> suppressed
        guarded(0, None);
        // 60% and 100% on fallback stream -> emitted
        guarded(3_000_000, Some(5_000_000));
        guarded(5_000_000, Some(5_000_000));

        let captured = events.lock().unwrap();
        let bps: Vec<u64> = captured
            .iter()
            .filter_map(|(d, t)| t.map(|tot| (d * 10_000) / tot))
            .collect();
        assert_eq!(bps, vec![0, 5_500, 6_000, 10_000]);
        for w in bps.windows(2) {
            assert!(w[0] <= w[1], "progress regressed: {bps:?}");
        }
    }

    #[test]
    fn test_attempt_bytes_guard_rollback_avoids_double_counting() {
        let p = DownloadProgress::new(false, Some(1000), "retry-test");
        {
            let mut g1 = AttemptBytesGuard::new(&p);
            g1.add(400);
            assert_eq!(p.downloaded(), 400);
            // Dropped without commit -> rolls back
        }
        assert_eq!(p.downloaded(), 0);

        {
            let mut g2 = AttemptBytesGuard::new(&p);
            g2.add(1000);
            g2.commit();
        }
        assert_eq!(p.downloaded(), 1000);
    }

    #[test]
    fn test_dual_stream_progress_preserves_combined_total_and_isolates_reset() {
        let events = Arc::new(Mutex::new(Vec::<(u64, Option<u64>)>::new()));
        let events_c = events.clone();
        let cb: ProgressCallback = Arc::new(move |done, total| {
            events_c.lock().unwrap().push((done, total));
        });

        let dual = DualStreamProgress::new(false, Some(800), Some(200), "dual", Some(cb));
        // Child set_total must NOT overwrite combined_total = 1000
        dual.video_progress.set_total(800);
        dual.audio_progress.set_total(200);
        dual.audio_progress.inc(200);
        dual.video_progress.inc(400);
        // Simulate ServerIgnoredRange on video resetting video_progress only
        dual.video_progress.set_initial(0);
        dual.video_progress.inc(200);
        dual.video_progress.inc(600);
        dual.finish();

        let captured = events.lock().unwrap();
        assert!(!captured.is_empty());
        for &(_, tot) in captured.iter() {
            assert_eq!(tot, Some(1000), "combined_total overwritten: {captured:?}");
        }
        let bps: Vec<u64> = captured
            .iter()
            .filter_map(|(d, t)| t.map(|tot| (d * 10_000) / tot))
            .collect();
        for w in bps.windows(2) {
            assert!(w[0] <= w[1], "dual progress regressed: {bps:?}");
        }
        assert_eq!(*captured.last().unwrap(), (1000, Some(1000)));
    }
}

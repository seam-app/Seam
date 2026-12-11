//! Run-length encoded deadlines for interleaved PCM. A splice moves the same
//! ranges in the deadline timeline as in the sample buffer.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Compare low-water marks across 300 ms windows. Wait while the queue is
/// growing or draining. Jitter around a sustained new level can reverse direction.
#[derive(Default)]
pub(crate) struct SustainedExcess {
    window: Option<(Instant, Duration)>,
    previous: Option<Duration>,
    older: Option<Duration>,
    last: Option<Instant>,
}

impl SustainedExcess {
    pub fn observe(&mut self, excess: Duration, now: Instant, threshold: Duration) -> Duration {
        if excess <= threshold
            || self.last.is_some_and(|last| {
                now.saturating_duration_since(last) > Duration::from_millis(200)
            })
        {
            *self = Self::default();
        }
        if excess <= threshold {
            return Duration::ZERO;
        }
        self.last = Some(now);
        let (start, minimum) = self.window.get_or_insert((now, excess));
        if now.saturating_duration_since(*start) < Duration::from_millis(300) {
            *minimum = (*minimum).min(excess);
            return Duration::ZERO;
        }
        let low = *minimum;
        self.window = Some((now, excess));
        let Some(previous) = self.previous.replace(low) else {
            return Duration::ZERO;
        };
        let older = self.older.replace(previous);
        let mut floor = previous.min(low);
        if previous.abs_diff(low) > Duration::from_millis(12) {
            let Some(older) = older else {
                return Duration::ZERO;
            };
            if older.cmp(&previous) == previous.cmp(&low) {
                return Duration::ZERO;
            }
            floor = floor.min(older);
        }
        *self = Self::default();
        floor.min(excess)
    }
}

#[derive(Default)]
pub(crate) struct DelayFloor {
    minimum: Option<Duration>,
    sustained: SustainedExcess,
}

impl DelayFloor {
    pub fn from_zero() -> Self {
        Self {
            minimum: Some(Duration::ZERO),
            ..Self::default()
        }
    }

    pub fn observe(&mut self, delay: Duration, now: Instant) -> Duration {
        let floor = self.minimum.get_or_insert(delay);
        *floor = (*floor).min(delay);
        *floor += self
            .sustained
            .observe(delay - *floor, now, Duration::from_millis(5));
        *floor
    }
}

#[derive(Default)]
pub(crate) struct Deadlines(VecDeque<(usize, Instant)>);

impl Deadlines {
    pub fn first_len(&self) -> usize {
        self.0.front().map_or(0, |&(n, _)| n)
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn push(&mut self, n: usize, end: Instant) {
        if n == 0 {
            return;
        }
        if let Some((len, last)) = self.0.back_mut() {
            if *last == end {
                *len += n;
                return;
            }
        }
        self.0.push_back((n, end));
    }

    pub fn earliest(&self) -> Option<Instant> {
        self.0.iter().map(|&(_, end)| end).min()
    }

    pub fn take(&mut self, mut n: usize, mut out: Option<&mut Self>) -> Option<Instant> {
        let mut earliest = None;
        while n > 0 {
            let (left, end) = self
                .0
                .front_mut()
                .expect("PCM and deadlines advance together");
            let take = n.min(*left);
            if let Some(out) = &mut out {
                out.push(take, *end);
            }
            earliest = Some(earliest.map_or(*end, |d: Instant| d.min(*end)));
            *left -= take;
            n -= take;
            if *left == 0 {
                self.0.pop_front();
            }
        }
        earliest
    }

    pub fn append(&mut self, other: &mut Self) {
        while let Some((len, end)) = other.0.pop_front() {
            self.push(len, end);
        }
    }

    pub fn expired_prefix(&self, now: Instant) -> usize {
        let mut count = 0;
        let mut expired = 0;
        for &(n, end) in &self.0 {
            count += n;
            if end <= now {
                expired = count;
            }
        }
        expired
    }

    pub fn splice(&mut self, prefix: usize, skip: usize, overlap: usize) {
        let mut result = Self::default();
        self.take(prefix, Some(&mut result));
        // A crossfade uses both windows. The earlier deadline of all samples
        // involved is conservative for this short overlap only.
        let end = self.take(skip + overlap, None).expect("nonempty splice");
        result.push(overlap, end);
        result.append(self);
        *self = result;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sustained_jitter_with_alternating_window_minima_recovers_its_low_floor() {
        let epoch = Instant::now();
        let mut sustained = SustainedExcess::default();
        for tick in 0..100 {
            let excess = Duration::from_millis(if (tick / 30) % 2 == 0 { 250 } else { 300 });
            let shift = sustained.observe(
                excess,
                epoch + Duration::from_millis(tick * 10),
                Duration::from_millis(40),
            );
            if shift != Duration::ZERO {
                assert_eq!(shift, Duration::from_millis(250));
                return;
            }
        }
        panic!("every arrival is still outside the playout budget after one second");
    }
}

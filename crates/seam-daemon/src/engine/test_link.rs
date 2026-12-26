//! Test only: a weak link in front of the inject queue.
//!
//! Engines in a test talk over loopback, where nothing is ever late. This holds what arrives
//! from the network for as long as the chosen link would, so that grants, focus messages and
//! motion reach the engine late or in bunches, each lane in the order it was sent. The two
//! lanes are independent, as TCP and UDP are: motion can overtake a grant.

use std::time::{Duration, Instant};

use super::{enqueue_inject, InjectJob};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkShape {
    /// Every message arrives this much later.
    Delayed(Duration),
    /// The `bursts` profile of `seam-cli bench` on a link that started at the given moment.
    Bursts(Instant),
    /// What the multipath prototype makes of that link when a cable runs beside the radio:
    /// motion takes the cable and is never late, while grants, focus messages and (at worst)
    /// keys still wait for the radio. Motion runs ahead of the control stream by up to 250 ms.
    MotionAhead(Instant),
}

impl LinkShape {
    fn due(self, now: Instant, udp: bool) -> Instant {
        match self {
            // UDP has no stream to wait for: it is a little ahead of TCP.
            Self::Delayed(delay) => now + delay - Duration::from_micros(if udp { 700 } else { 0 }),
            Self::Bursts(start) => {
                crate::link_profile::burst_ready(start, now) + Duration::from_millis(2)
            }
            Self::MotionAhead(_) if udp => now,
            Self::MotionAhead(start) => {
                crate::link_profile::burst_ready(start, now) + Duration::from_millis(2)
            }
        }
    }
}

pub(crate) struct InboundLink {
    shape: LinkShape,
    tcp: flume::Sender<(Instant, InjectJob)>,
    udp: flume::Sender<(Instant, InjectJob)>,
}

impl InboundLink {
    pub(super) fn spawn(shape: LinkShape, inject_tx: flume::Sender<InjectJob>) -> Self {
        let lane = |name: &str| {
            let (tx, rx) = flume::unbounded::<(Instant, InjectJob)>();
            let inject_tx = inject_tx.clone();
            std::thread::Builder::new()
                .name(name.to_string())
                .spawn(move || {
                    let mut last = Instant::now();
                    while let Ok((due, job)) = rx.recv() {
                        // Never out of order within a lane.
                        last = due.max(last);
                        let wait = last.saturating_duration_since(Instant::now());
                        if !wait.is_zero() {
                            std::thread::sleep(wait);
                        }
                        let job = match job {
                            InjectJob::Motion { from, motion, receipt, .. } => {
                                InjectJob::Motion { from, motion, receipt, at: Instant::now() }
                            }
                            other => other,
                        };
                        enqueue_inject(&inject_tx, job);
                    }
                })
                .expect("test link thread");
            tx
        };
        Self { shape, tcp: lane("seam-test-link-tcp"), udp: lane("seam-test-link-udp") }
    }

    pub(super) fn deliver(&self, udp: bool, job: InjectJob) {
        let due = self.shape.due(Instant::now(), udp);
        let _ = if udp { &self.udp } else { &self.tcp }.send((due, job));
    }
}

//! Track A cycle 3 experiment, built only as a test. TCP supplies an implicit
//! position for each non-heartbeat frame. See the latency log for the wire trial.

use seam_proto::{Button, Message, Motion, ScrollEvent};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ReliableInput {
    #[serde(with = "checkpoint")]
    motion: Motion,
    hops: u8,
    edge: Edge,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
enum Edge {
    Key(u16, bool),
    Repeat(u16),
    Button(Button, bool),
    Scroll(ScrollEvent),
}

impl ReliableInput {
    pub(crate) fn from_message(message: &Message) -> Option<Self> {
        let (epoch, seq, cum_dx, cum_dy, hops, edge) = match *message {
            Message::Key {
                epoch,
                motion_seq,
                cum_dx,
                cum_dy,
                hops,
                usage,
                down,
            } => (
                epoch,
                motion_seq,
                cum_dx,
                cum_dy,
                hops,
                Edge::Key(usage, down),
            ),
            Message::KeyRepeat {
                epoch,
                motion_seq,
                cum_dx,
                cum_dy,
                hops,
                usage,
            } => (epoch, motion_seq, cum_dx, cum_dy, hops, Edge::Repeat(usage)),
            Message::MouseButton {
                epoch,
                motion_seq,
                cum_dx,
                cum_dy,
                hops,
                button,
                down,
            } => (
                epoch,
                motion_seq,
                cum_dx,
                cum_dy,
                hops,
                Edge::Button(button, down),
            ),
            Message::Scroll {
                epoch,
                motion_seq,
                cum_dx,
                cum_dy,
                hops,
                ev,
            } => (epoch, motion_seq, cum_dx, cum_dy, hops, Edge::Scroll(ev)),
            _ => return None,
        };
        Some(Self {
            motion: Motion {
                epoch,
                seq,
                cum_dx,
                cum_dy,
            },
            hops,
            edge,
        })
    }

    pub(crate) fn message(self) -> Message {
        let Motion {
            epoch,
            seq: motion_seq,
            cum_dx,
            cum_dy,
        } = self.motion;
        let hops = self.hops;
        match self.edge {
            Edge::Key(usage, down) => Message::Key {
                epoch,
                motion_seq,
                cum_dx,
                cum_dy,
                hops,
                usage,
                down,
            },
            Edge::Repeat(usage) => Message::KeyRepeat {
                epoch,
                motion_seq,
                cum_dx,
                cum_dy,
                hops,
                usage,
            },
            Edge::Button(button, down) => Message::MouseButton {
                epoch,
                motion_seq,
                cum_dx,
                cum_dy,
                hops,
                button,
                down,
            },
            Edge::Scroll(ev) => Message::Scroll {
                epoch,
                motion_seq,
                cum_dx,
                cum_dy,
                hops,
                ev,
            },
        }
    }
}

// The common checkpoint fits exact f32 coordinates. Preserve f64 bits otherwise.
mod checkpoint {
    use super::*;
    use serde::{Deserializer, Serializer};

    #[derive(Serialize, Deserialize)]
    enum Position {
        Origin,
        Short(f32, f32),
        Full(f64, f64),
    }

    pub fn serialize<S: Serializer>(m: &Motion, s: S) -> Result<S::Ok, S::Error> {
        let (x, y) = (m.cum_dx, m.cum_dy);
        let pos = if x.to_bits() == 0 && y.to_bits() == 0 {
            Position::Origin
        } else if f64::from(x as f32).to_bits() == x.to_bits()
            && f64::from(y as f32).to_bits() == y.to_bits()
        {
            Position::Short(x as f32, y as f32)
        } else {
            Position::Full(x, y)
        };
        (m.epoch, m.seq, pos).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Motion, D::Error> {
        let (epoch, seq, pos) = Deserialize::deserialize(d)?;
        let (cum_dx, cum_dy) = match pos {
            Position::Origin => (0.0, 0.0),
            Position::Short(x, y) => (f64::from(x), f64::from(y)),
            Position::Full(x, y) => (x, y),
        };
        Ok(Motion {
            epoch,
            seq,
            cum_dx,
            cum_dy,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct InputCopy {
    id: u64,
    through: u64,
    // Distance to the previous edge of this key/button, zero if covered by through.
    back: u64,
    edge: ReliableInput,
}

#[derive(Ord, PartialOrd, Eq, PartialEq)]
enum Lane {
    Key(u16),
    Button(Button),
}

#[derive(Default)]
pub(crate) struct Dependencies {
    fence: u64,
    checkpoint: Option<(Motion, u8)>,
    last: BTreeMap<Lane, u64>,
}

impl Dependencies {
    pub fn fence(&mut self, id: u64) {
        self.fence = id;
        self.last.clear();
    }

    pub fn stamp(&mut self, id: u64, edge: ReliableInput) -> InputCopy {
        let checkpoint = (edge.motion, edge.hops);
        let lane = match edge.edge {
            Edge::Key(0xe0..=0xe7 | 0x39 | 0x47 | 0x53, _)
            | Edge::Repeat(0xe0..=0xe7 | 0x39 | 0x47 | 0x53)
            | Edge::Scroll(_) => None,
            Edge::Key(k, _) | Edge::Repeat(k) => Some(Lane::Key(k)),
            Edge::Button(b, _) => Some(Lane::Button(b)),
        };
        if self.checkpoint == Some(checkpoint) {
            if let Some(lane) = lane {
                let back = self.last.insert(lane, id).map_or(0, |prev| id - prev);
                return InputCopy {
                    id,
                    through: self.fence,
                    back,
                    edge,
                };
            }
        }
        // Both sides of a modifier, changed motion checkpoint or scroll phase are ordered.
        self.checkpoint = Some(checkpoint);
        self.fence(id);
        InputCopy {
            id,
            through: id - 1,
            back: 0,
            edge,
        }
    }
}

#[derive(Default)]
pub(crate) struct OrderedInput {
    tcp: u64,
    emitted: u128,
    pending: BTreeMap<u64, InputCopy>,
}

impl OrderedInput {
    pub fn at(tcp: u64) -> Self {
        Self {
            tcp,
            ..Self::default()
        }
    }

    fn drain(&mut self, emit: &mut impl FnMut(Message)) {
        // Dependencies only point backwards, so one ascending pass closes the whole window.
        self.pending.retain(|&id, copy| {
            let prefix = self.tcp + u64::from(self.emitted.trailing_ones());
            let prev = id - copy.back;
            if copy.through > prefix
                || (copy.back > 0
                    && prev > prefix
                    && self.emitted & (1 << (prev - self.tcp - 1)) == 0)
            {
                return true;
            }
            emit(copy.edge.message());
            self.emitted |= 1 << (id - self.tcp - 1);
            false
        });
    }

    pub fn copy(&mut self, copy: InputCopy, mut emit: impl FnMut(Message)) {
        let id = copy.id;
        if id <= self.tcp
            || id - self.tcp > 128
            || copy.through >= id
            || copy.back >= id
            || self.emitted & (1 << (id - self.tcp - 1)) != 0
        {
            return;
        }
        self.pending.entry(id).or_insert(copy);
        self.drain(&mut emit);
    }

    pub fn tcp(&mut self, id: u64, edge: Option<Message>, mut emit: impl FnMut(Message)) {
        debug_assert_eq!(id, self.tcp + 1);
        if self.emitted & 1 == 0 {
            if let Some(message) = edge {
                emit(message);
            }
        }
        self.tcp = id;
        self.emitted >>= 1;
        self.pending.remove(&id);
        self.drain(&mut emit);
    }
}

#[derive(Default)]
pub(crate) struct CopyGate {
    last_weak: Option<Instant>,
}

impl CopyGate {
    pub fn sample(
        &mut self,
        now: Instant,
        loss_pct: f64,
        jitter_ms: Option<f64>,
        rtt_us: u64,
    ) -> bool {
        if loss_pct > 0.3 || jitter_ms.is_some_and(|j| j > 4.0) || rtt_us >= 80_000 {
            self.last_weak = Some(now);
        }
        self.last_weak
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(60))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{rngs::StdRng, Rng, SeedableRng};

    fn input(edge: Edge, epoch: u64) -> ReliableInput {
        ReliableInput {
            motion: Motion {
                epoch,
                seq: 5,
                cum_dx: 7.25,
                cum_dy: -3.0,
            },
            hops: 0,
            edge,
        }
    }

    #[test]
    fn activation_has_a_clean_start_and_a_sixty_second_hold() {
        let start = Instant::now();
        let mut gate = CopyGate::default();
        assert!(!gate.sample(start, 0.3, Some(4.0), 79_999));
        for (loss, jitter, rtt) in [(0.31, None, 1), (0.0, Some(4.1), 1), (0.0, None, 80_000)] {
            assert!(gate.sample(start, loss, jitter, rtt));
            assert!(gate.sample(start + Duration::from_secs(59), 0.0, None, 1));
            assert!(!gate.sample(start + Duration::from_secs(60), 0.0, None, 1));
        }
    }

    #[test]
    fn compact_checkpoint_round_trips_without_rounding() {
        for (x, y) in [(0.0, 0.0), (-0.0, 1.25), (f64::MAX, 1.0 / 3.0)] {
            let mut edge = input(Edge::Key(4, true), u64::MAX);
            edge.motion.seq = u64::MAX;
            edge.motion.cum_dx = x;
            edge.motion.cum_dy = y;
            let copy = Dependencies::default().stamp(u64::MAX, edge);
            let encoded = postcard::to_stdvec(&copy).unwrap();
            let decoded: InputCopy = postcard::from_bytes(&encoded).unwrap();
            assert_eq!(decoded, copy);
            assert_eq!(decoded.edge.motion.cum_dx.to_bits(), x.to_bits());
        }
    }

    #[test]
    fn independent_key_passes_a_gap_but_modifier_release_waits_for_both() {
        let initial = input(Edge::Key(0xe1, true), 1);
        let mut tx = Dependencies::default();
        let mut rx = OrderedInput::at(0);
        let edges = [
            initial,
            input(Edge::Key(4, true), 1),
            input(Edge::Key(5, true), 1),
            input(Edge::Key(0xe1, false), 1),
            input(Edge::Key(5, false), 1),
        ];
        let copies: Vec<_> = edges
            .iter()
            .enumerate()
            .map(|(i, &edge)| tx.stamp(1 + i as u64, edge))
            .collect();
        let mut out = Vec::new();
        let mut emit = |msg| out.push(msg);
        for i in [4, 3, 2, 0] {
            rx.copy(copies[i], &mut emit);
        }
        assert_eq!(out, [initial.message(), edges[2].message()]);
        rx.copy(copies[1], |msg| out.push(msg));
        assert_eq!(
            out,
            [initial, edges[2], edges[1], edges[3], edges[4]].map(ReliableInput::message)
        );
        for (i, edge) in edges.into_iter().enumerate() {
            rx.tcp(i as u64 + 1, Some(edge.message()), |_| {
                panic!("duplicate TCP")
            });
        }
    }

    // Stable lane sorting within each independent run gives a TCP-only oracle.
    // A modifier, release-all, or epoch boundary fixes the end of the run on both sides.
    fn canonical(events: &[Message]) -> Vec<Message> {
        let mut result = Vec::new();
        let mut run = Vec::new();
        for msg in events {
            let lane = match *msg {
                Message::Key { usage: k, .. } | Message::KeyRepeat { usage: k, .. } if k < 0xe0 => {
                    Some(k)
                }
                Message::MouseButton { button, .. } => Some(256 + button as u16),
                _ => None,
            };
            if let Some(k) = lane {
                run.push((k, msg.clone()));
            } else {
                run.sort_by_key(|(k, _)| *k);
                result.extend(run.drain(..).map(|(_, msg)| msg));
                result.push(msg.clone());
            }
        }
        run.sort_by_key(|(k, _)| *k);
        result.extend(run.into_iter().map(|(_, msg)| msg));
        result
    }

    #[test]
    fn random_loss_reordering_and_tcp_stalls_preserve_transitions() {
        for seed in 0..96 {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut tx = Dependencies::default();
            let mut rx = OrderedInput::at(0);
            let mut reference = Vec::new();
            let mut arrivals = Vec::new();
            let mut held = [false; 9]; // six ordinary keys, shift, two buttons
            let mut epoch = 1;
            let mut tcp_due = 0;
            for id in 1..=600 {
                let slot = rng.gen_range(0..held.len());
                let event = if rng.gen_ratio(1, 45) {
                    held.fill(false);
                    epoch += 1;
                    Message::ReleaseAll
                } else {
                    let usage = if slot == 6 { 0xe1 } else { 4 + slot as u16 };
                    let edge = if slot < 6 && held[slot] && rng.gen_bool(0.4) {
                        Edge::Repeat(usage)
                    } else {
                        held[slot] = !held[slot];
                        if slot >= 7 {
                            Edge::Button(
                                if slot == 7 {
                                    Button::Left
                                } else {
                                    Button::Right
                                },
                                held[slot],
                            )
                        } else {
                            Edge::Key(usage, held[slot])
                        }
                    };
                    input(edge, epoch).message()
                };
                if let Some(edge) = ReliableInput::from_message(&event) {
                    let copy = tx.stamp(id, edge);
                    if !rng.gen_bool(0.35) {
                        arrivals.push((id + rng.gen_range(0..85), id, Some(copy)));
                        if rng.gen_bool(0.3) {
                            arrivals.push((id + rng.gen_range(0..200), id, Some(copy)));
                        }
                    }
                } else {
                    tx.fence(id);
                }
                tcp_due = tcp_due.max(
                    id + if rng.gen_ratio(1, 100) {
                        160
                    } else {
                        rng.gen_range(0..20)
                    },
                );
                arrivals.push((tcp_due, id, None));
                reference.push(event);
            }
            arrivals.sort_by_key(|&(due, id, _)| (due, id));
            let mut output = Vec::new();
            for (_, id, copy) in arrivals {
                if let Some(copy) = copy {
                    rx.copy(copy, |msg| output.push(msg));
                } else {
                    let msg = reference[id as usize - 1].clone();
                    if msg == Message::ReleaseAll {
                        output.push(msg);
                        rx.tcp(id, None, |msg| output.push(msg));
                    } else {
                        rx.tcp(id, Some(msg), |msg| output.push(msg));
                    }
                }
            }
            assert_eq!(canonical(&output), canonical(&reference), "seed {seed}");
            assert!(rx.pending.is_empty());
            assert_eq!(rx.emitted, 0);
        }
    }
}

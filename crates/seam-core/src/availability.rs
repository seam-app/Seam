use seam_proto::{FocusState, HostId, InputAvailability};
use std::collections::BTreeMap;

/// Serials belong to one authenticated connection. The sleep fence survives wake.
#[derive(Default, Clone, Debug)]
pub struct Availability {
    hosts: BTreeMap<HostId, Status>,
}

#[derive(Clone, Copy, Debug)]
struct Status {
    serial: u64,
    status: InputAvailability,
    fence: Option<u64>,
    /// Set when the host's lease ended here. Only this computer knows it, so it counts only until
    /// the host is heard again: a fence that others do not have would make this computer refuse
    /// for good what all of them accept.
    lease_fence: Option<u64>,
}

impl Status {
    fn passes(&self, epoch: u64) -> bool {
        self.fence.max(self.lease_fence).is_none_or(|cut| epoch > cut)
    }
}

impl Availability {
    pub fn report(
        &mut self,
        host: HostId,
        serial: u64,
        status: InputAvailability,
        fence: Option<u64>,
    ) -> bool {
        if self.hosts.get(&host).is_some_and(|s| serial <= s.serial) {
            return false;
        }
        let fence = fence.max(self.hosts.get(&host).and_then(|s| s.fence));
        self.hosts.insert(
            host,
            Status {
                serial,
                status,
                fence,
                lease_fence: None,
            },
        );
        true
    }

    pub fn expire(&mut self, host: HostId, epoch: u64) {
        let s = self.hosts.entry(host).or_insert(Status {
            serial: 0,
            status: InputAvailability::Unavailable,
            fence: None,
            lease_fence: None,
        });
        s.status = InputAvailability::Unavailable;
        s.lease_fence = s.lease_fence.max(Some(epoch));
    }

    pub fn forget(&mut self, host: HostId) {
        self.hosts.remove(&host);
    }

    pub fn status(&self, host: HostId) -> InputAvailability {
        self.hosts.get(&host).map(|s| s.status).unwrap_or_default()
    }

    pub fn available(&self, host: HostId) -> bool {
        self.status(host) == InputAvailability::Available
    }

    pub fn accepts(&self, f: FocusState) -> bool {
        [f.host, f.driver].into_iter().all(|h| {
            self.hosts.get(&h).is_none_or(|s| s.status == InputAvailability::Available && s.passes(f.epoch))
        })
    }

    /// Whether `f` is refused only because one of its computers is not known to be awake. Then it
    /// can become acceptable; a claim from before a sleep never does.
    pub fn may_accept_later(&self, f: FocusState) -> bool {
        [f.host, f.driver].into_iter().all(|h| self.hosts.get(&h).is_none_or(|s| s.passes(f.epoch)))
    }

    pub fn owner(&self, focus: FocusState, online: impl Iterator<Item = HostId>) -> Option<HostId> {
        online
            .filter(|&h| self.available(h))
            .min_by_key(|&h| (h != focus.driver, h != focus.host, h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_lease_took_away_comes_back_with_the_next_report() {
        let (a, b) = (HostId::from_u128(1), HostId::from_u128(2));
        let claim = FocusState { host: b, driver: a, epoch: 7 };
        let mut state = Availability::default();
        state.report(b, 1, InputAvailability::Available, None);
        // Nobody else knows that the lease ended here, so nobody else refuses the claim.
        state.expire(b, 7);
        assert!(!state.accepts(claim) && !state.may_accept_later(claim));
        assert!(state.may_accept_later(FocusState { epoch: 8, ..claim }));
        state.report(b, 2, InputAvailability::Available, None);
        assert!(state.accepts(claim));
        // A sleep that the computer itself reports counts everywhere and for good.
        state.report(b, 3, InputAvailability::Available, Some(7));
        assert!(!state.accepts(claim) && !state.may_accept_later(claim));
    }

    #[test]
    fn sleep_fences_survive_duplicate_reordered_reports_and_wake() {
        let a = HostId::from_u128(1);
        let b = HostId::from_u128(2);
        let mut state = Availability::default();
        let old = FocusState {
            host: b,
            driver: a,
            epoch: 7,
        };
        assert!(state.report(b, 11, InputAvailability::Available, Some(7)));
        assert!(!state.report(b, 10, InputAvailability::Asleep, Some(7)));
        assert!(!state.report(b, 11, InputAvailability::Asleep, Some(7)));
        assert!(state.available(b));
        assert!(!state.accepts(old));
        assert!(state.accepts(FocusState { epoch: 8, ..old }));

        let mut fresh = crate::focus::FocusSession::new(a, seam_proto::Os::Windows);
        fresh.enter_space_as_joiner();
        fresh.observe_sleep_fence(7);
        fresh.observe_sleep_fence(6);
        fresh.repair_focus(b);
        assert_eq!(fresh.focus().epoch, 8);
        assert!(state.accepts(fresh.focus()));
    }

    #[test]
    fn driver_receiver_and_third_host_elect_the_same_replacement() {
        let [a, b, c] = [3, 2, 1].map(HostId::from_u128);
        let f = FocusState {
            host: b,
            driver: a,
            epoch: 3,
        };
        for order in [[a, b], [b, a]] {
            let mut state = Availability::default();
            state.report(order[0], 1, InputAvailability::Asleep, Some(3));
            assert_eq!(state.owner(f, [c, b, a].into_iter()), Some(order[1]));
            state.report(order[1], 1, InputAvailability::Asleep, Some(3));
            assert_eq!(state.owner(f, [a, b, c].into_iter()), Some(c));
            assert_eq!(state.owner(f, [a, b].into_iter()), None);
        }
    }
}

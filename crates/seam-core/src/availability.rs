use seam_proto::{FocusState, HostId, InputAvailability};
use std::collections::BTreeMap;

/// Serials belong to one authenticated connection. The sleep fence survives wake.
#[derive(Default, Clone)]
pub struct Availability {
    hosts: BTreeMap<HostId, Status>,
}

#[derive(Clone, Copy)]
struct Status {
    serial: u64,
    status: InputAvailability,
    fence: Option<u64>,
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
            },
        );
        true
    }

    pub fn expire(&mut self, host: HostId, epoch: u64) {
        let s = self.hosts.entry(host).or_insert(Status {
            serial: 0,
            status: InputAvailability::Unavailable,
            fence: None,
        });
        s.status = InputAvailability::Unavailable;
        s.fence = s.fence.max(Some(epoch));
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
            self.hosts.get(&h).is_none_or(|s| {
                s.status == InputAvailability::Available && s.fence.is_none_or(|cut| f.epoch > cut)
            })
        })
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

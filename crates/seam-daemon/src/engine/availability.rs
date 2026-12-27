use super::*;
use seam_core::availability::Availability;

const LEASE: Duration = Duration::from_secs(7);

/// Set to restore the rule before 0.8.6: a computer that loses the link to the driver or to
/// the focus host repairs the focus even when it is neither of them.
pub(crate) const BYSTANDER_REPAIR_ENV: &str = "SEAM_BYSTANDER_REPAIRS_FOCUS";

/// `Focus` is said again with the first reports after anything changed, and with every tenth one
/// when nothing does. See [`InputStatus::says_focus`].
const FOCUS_BEATS: u32 = 5;
const FOCUS_IDLE_BEATS: u32 = 10;

pub(super) struct InputStatus {
    pub(super) hosts: Arc<Availability>,
    local: HostId,
    blocks: u8,
    serial: u64,
    fence: Option<u64>,
    last_seen: HashMap<HostId, Instant>,
    /// A lease that ended on the control thread still needs its releases
    /// on the inject thread. A new connection never inherits this work.
    expired: HashSet<HostId>,
    pending: HashSet<HostId>,
    /// Connected peers whose view of the focus has not been heard yet. Every computer sends
    /// `Focus` when a link comes up; until it is processed this computer may wrongly believe
    /// that it still holds the cursor.
    focus_unheard: HashSet<HostId>,
    /// The focus last repeated to the peers, and the reports sent since something changed.
    focus_said: Option<FocusState>,
    focus_beats: u32,
    last_tick: Option<Instant>,
    last_service_ms: u64,
    resumed: u8,
    routes_before_sleep: HashSet<HostId>,
}

impl InputStatus {
    pub(super) fn new(local: HostId, accessibility: bool) -> Self {
        let mut s = Self {
            hosts: Arc::default(),
            local,
            blocks: if accessibility {
                0
            } else {
                InputBlock::Permission as u8
            },
            serial: 0,
            fence: None,
            last_seen: HashMap::new(),
            expired: HashSet::new(),
            pending: HashSet::new(),
            focus_unheard: HashSet::new(),
            focus_said: None,
            focus_beats: 0,
            last_tick: None,
            last_service_ms: seam_platform::uptime_ms(),
            resumed: 0,
            routes_before_sleep: HashSet::new(),
        };
        s.reset_space();
        s
    }

    pub(super) fn reset_space(&mut self) {
        self.hosts = Arc::default();
        self.last_seen.clear();
        self.expired.clear();
        self.routes_before_sleep.clear();
        self.pending.clear();
        self.focus_unheard.clear();
        self.fence = None;
        let status = self.status();
        Arc::make_mut(&mut self.hosts).report(self.local, self.serial, status, None);
    }

    pub(super) fn blocked(&self) -> bool {
        self.blocks != 0
    }

    /// The `InputBlock` bits that are set, for the pointer overlay's diagnostic trail.
    pub(super) fn block_bits(&self) -> u8 {
        self.blocks
    }

    fn status(&self) -> InputAvailability {
        if self.display_asleep() {
            InputAvailability::Asleep
        } else if self.blocked() {
            InputAvailability::Unavailable
        } else {
            InputAvailability::Available
        }
    }

    pub(super) fn display_asleep(&self) -> bool {
        self.blocks & (InputBlock::System as u8 | InputBlock::Display as u8) != 0
    }

    pub(super) fn sleep_disconnect(
        &self,
        id: HostId,
        timed_out: bool,
    ) -> Option<InputAvailability> {
        let remote = self.hosts.status(id);
        (timed_out
            || remote == InputAvailability::Asleep
            || self.display_asleep()
            || self.routes_before_sleep.contains(&id))
        .then_some(remote)
    }

    /// Something happened that another computer may not have seen the same way.
    pub(super) fn focus_in_doubt(&mut self) {
        self.focus_beats = 0;
    }

    /// Whether this report also says where this computer believes the cursor is.
    ///
    /// A change of the focus is sent once, when it happens. A computer that cannot take it over
    /// in that moment (it does not know yet that the one named is awake or connected, the link
    /// breaks, a queue is full) would keep its old idea for good: nothing else ever corrects it.
    /// Saying it again does. It cannot take the cursor from anybody: the newest claim wins
    /// everywhere, and a repeated one is as old as it was. Every version understands it, because
    /// it is what every computer says when a link comes up.
    ///
    /// Not with every report for ever: with several network paths a `Focus` holds the keys
    /// behind it back until it has arrived.
    ///
    /// `Some(false)`: to everybody but the computer the claim names. A claim that is new at this
    /// report may have reached this computer a moment ago, and the grant that carries the cursor
    /// may still be on its way on another link. Overtaken, the computer it names would show its
    /// cursor before it knows where, and count the travel on its way as lost. One report later the
    /// grant has arrived, or it never will and this is what repairs it.
    fn says_focus(&mut self, focus: FocusState) -> Option<bool> {
        let fresh = self.focus_said != Some(focus);
        if fresh {
            self.focus_said = Some(focus);
            self.focus_in_doubt();
        }
        self.focus_beats = self.focus_beats.saturating_add(1);
        (focus.epoch > 0
            && self.hosts.accepts(focus)
            && (self.focus_beats <= FOCUS_BEATS || self.focus_beats.is_multiple_of(FOCUS_IDLE_BEATS)))
        .then_some(!fresh)
    }

    pub(super) fn connected(&mut self, id: HostId) {
        self.expired.remove(&id);
        self.focus_in_doubt();
        Arc::make_mut(&mut self.hosts).forget(id);
        self.pending.insert(id);
        self.focus_unheard.insert(id);
        self.last_seen.insert(id, Instant::now());
    }

    /// The peer's `Focus` message is being processed under the same `hot` lock.
    pub(super) fn focus_heard(&mut self, id: HostId) {
        self.focus_unheard.remove(&id);
    }

    /// `true` once the peer has reported its availability and its view of the focus, so that
    /// "this computer holds the cursor" is agreed with it and not a leftover from before the link.
    pub(super) fn focus_settled_with(&self, id: HostId) -> bool {
        !self.pending.contains(&id) && !self.focus_unheard.contains(&id)
    }

    fn waiting_for(&self, f: FocusState) -> bool {
        self.pending.contains(&f.host) || self.pending.contains(&f.driver)
    }

    pub(super) fn eligible(&self, host: HostId) -> bool {
        !self.pending.contains(&host) && self.hosts.available(host)
    }

    pub(super) fn message(&mut self) -> Message {
        self.serial += 1;
        Message::Availability {
            serial: self.serial,
            status: self.status(),
            fence: self.fence,
        }
    }
}

impl HotState {
    /// A local scheduler gap can outlast both OS notifications. A heartbeat
    /// from a reconnected peer must not erase this evidence before first input.
    pub(super) fn resume_after_gap(&mut self, now_ms: u64) -> Vec<FocusAction> {
        let elapsed = now_ms.saturating_sub(self.input.last_service_ms);
        self.input.last_service_ms = now_ms;
        if elapsed < LEASE.as_millis() as u64 || self.input.blocked() {
            return Vec::new();
        }
        self.input.resumed |= InputBlock::System as u8 | InputBlock::Lock as u8;
        self.resume_local_devices()
    }

    fn resume_local_devices(&mut self) -> Vec<FocusAction> {
        self.return_fix.cancel();
        let grabbed = self.session.is_grabbed();
        let mut actions = self.session.keep_input_local();
        self.session.resume_input();
        if grabbed {
            self.restore_cursor(&mut actions);
        }
        actions
    }

    pub(super) fn connect_route(&mut self, id: HostId, os: Os, sender: PeerHandle) {
        if self
            .peer_routes
            .get(&id)
            .is_some_and(|(_, cur)| cur.conn_id() >= sender.conn_id())
        {
            return;
        }
        self.peer_routes.insert(id, (os, sender));
        self.input.connected(id);
        self.filter_layout();
    }

    /// [`Self::connect_route`] from the queue the peer's messages come through. What this queue
    /// still held of the connection before is dealt with now, and may have been taken for news of
    /// this one, if the control task was here first: a report with the old connection's high
    /// serial would make every new one look old.
    pub(super) fn connect_route_in_order(&mut self, id: HostId, os: Os, sender: PeerHandle) {
        if self.peer_routes.get(&id).is_some_and(|(_, cur)| cur.conn_id() == sender.conn_id()) {
            self.input.connected(id);
            self.filter_layout();
        } else {
            self.connect_route(id, os, sender);
        }
    }

    pub(super) fn set_layout(&mut self, layout: Layout) {
        self.full_layout = layout;
        self.renumber();
        self.filter_layout();
    }

    fn filter_layout(&mut self) {
        self.effective_layout.clone_from(&self.full_layout);
        self.effective_layout.placements.retain(|p| {
            self.input.eligible(p.host)
                && (p.host == self.session.local_host() || self.peer_routes.contains_key(&p.host))
        });
    }

    fn repair(&mut self) -> Vec<FocusAction> {
        let focus = self.session.focus();
        let online = self.effective_layout.placements.iter().map(|p| p.host);
        let Some(owner) = self.input.hosts.owner(focus, online) else {
            return self.session.detach_input();
        };
        let was_grabbed = self.session.is_grabbed();
        let mut actions = self.session.repair_focus(owner);
        if was_grabbed && owner == self.session.local_host() {
            self.restore_cursor(&mut actions);
        }
        actions
    }

    fn restore_cursor(&self, actions: &mut Vec<FocusAction>) {
        let (display_id, x, y) = self.session.last_local_cursor();
        if self.local_displays.iter().any(|d| d.id == display_id) {
            actions.push(FocusAction::WarpLocal { display_id, x, y });
        }
    }

    /// Losing the link to one of the two computers of the focus says nothing about the link
    /// between them. While the other one is still connected here the focus is theirs to change:
    /// if they did lose each other, each of them repairs it and says so. Repairing from here
    /// would take a working cursor away from the user.
    fn bystander_keeps_focus(&self, focus: FocusState, lost: HostId) -> bool {
        std::env::var_os(BYSTANDER_REPAIR_ENV).is_none()
            && other_end_for_bystander(self.session.local_host(), focus, lost)
                .is_some_and(|other| self.peer_routes.contains_key(&other))
    }

    pub(super) fn lost_route(&mut self, id: HostId, timed_out: bool) -> Vec<FocusAction> {
        self.return_fix.cancel();
        self.input.last_seen.remove(&id);
        self.input.expired.remove(&id);
        self.input.routes_before_sleep.remove(&id);
        self.input.pending.remove(&id);
        self.input.focus_unheard.remove(&id);
        Arc::make_mut(&mut self.input.hosts).forget(id);
        self.deferred_focus = self
            .deferred_focus
            .filter(|f| f.host != id && f.driver != id);
        let focus = self.session.focus();
        let mut actions = if self.bystander_keeps_focus(focus, id) {
            Vec::new()
        } else if focus.host == id || focus.driver == id {
            self.repair()
        } else {
            self.session.on_peer_disconnected(id)
        };
        if timed_out && self.peer_routes.is_empty() {
            actions.extend(self.session.keep_input_local());
        }
        actions
    }

    /// Whether the cursor may be where `focus` says, as far as this computer can tell now.
    pub(super) fn can_take_over(&self, focus: FocusState) -> bool {
        self.input.hosts.accepts(focus)
            && !self.input.waiting_for(focus)
            && (focus.host == self.session.local_host() || self.peer_routes.contains_key(&focus.host))
    }

    /// A peer says where the cursor is and this computer cannot take that over now. It may be
    /// able to in a moment, when a computer's report or connection arrives: keep the newest.
    pub(super) fn defer_focus(&mut self, focus: FocusState) {
        self.session.hear_claim(focus.epoch);
        self.input.focus_in_doubt();
        if self.input.hosts.may_accept_later(focus)
            && self.session.supersedes(focus, self.session.focus())
            && self.deferred_focus.is_none_or(|prev| self.session.supersedes(focus, prev))
        {
            self.deferred_focus = Some(focus);
        }
    }

    /// The deferred focus, if what it waited for has happened.
    fn take_deferred(&mut self) -> Vec<FocusAction> {
        let Some(focus) = self.deferred_focus.filter(|f| self.can_take_over(*f)) else {
            return Vec::new();
        };
        self.deferred_focus = None;
        self.session.on_focus_message(focus, |id| self.peer_routes.contains_key(&id))
    }

    /// A computer's report, a lease or this computer's own state changed what may hold the cursor.
    fn status_changed(&mut self) -> Vec<FocusAction> {
        self.filter_layout();
        self.input.focus_in_doubt();
        self.deferred_focus = self.deferred_focus.filter(|f| self.input.hosts.may_accept_later(*f));
        // What others agreed on meanwhile comes before a repair of what this computer had.
        let mut actions = self.take_deferred();
        if !self.input.hosts.accepts(self.session.focus()) {
            actions.extend(self.repair());
        }
        actions
    }
}

/// For a computer that neither drives nor holds the cursor and has lost `lost`, one of the two
/// that do: the other one. `None` when this computer is one of the two itself, when the focus
/// is not shared between two computers, or when `lost` is neither of them.
fn other_end_for_bystander(local: HostId, focus: FocusState, lost: HostId) -> Option<HostId> {
    let other = if focus.host == lost {
        focus.driver
    } else if focus.driver == lost {
        focus.host
    } else {
        return None;
    };
    (other != lost && local != focus.host && local != focus.driver).then_some(other)
}

pub(super) fn set_block(shared: &Arc<SharedEngine>, reason: InputBlock, blocked: bool) {
    update_block(shared, reason, blocked, None);
}

pub(super) fn entry_refused(shared: &Arc<SharedEngine>, receiver: &mut ReceiverTracker, grant: FocusState) {
    update_block(shared, InputBlock::Injection, true, Some((grant, receiver)));
}

fn update_block(shared: &Arc<SharedEngine>, reason: InputBlock, blocked: bool, rejected: Option<(FocusState, &mut ReceiverTracker)>) {
    let mut hot = shared.hot.lock().expect("hot lock");
    if rejected.as_ref().is_some_and(|(grant, _)| *grant != hot.session.focus()) {
        return;
    }
    let old_status = hot.input.status();
    let was_asleep = hot.input.display_asleep();
    let bit = reason as u8;
    let resume_signal = matches!(reason, InputBlock::System | InputBlock::Lock);
    let first_wake = resume_signal && !blocked && hot.input.resumed & bit == 0;
    if blocked {
        hot.return_fix.cancel();
        shared.focus_cue.clear();
    }
    // A locked Mac with its display on still accepts Quartz input, so a peer may keep
    // driving it. Its own devices come home now: the password belongs on this screen.
    let lock_only = reason == InputBlock::Lock && hot.session.local_os() == Os::MacOs;
    if reason == InputBlock::Lock {
        hot.session.set_screen_locked(blocked);
    }
    if resume_signal {
        if blocked { hot.input.resumed &= !bit; } else { hot.input.resumed |= bit; }
    }
    if blocked && !lock_only {
        hot.input.blocks |= reason as u8;
    } else {
        hot.input.blocks &= !(reason as u8);
    }
    if !was_asleep && hot.input.display_asleep() {
        let hot = &mut *hot;
        hot.input
            .routes_before_sleep
            .extend(hot.peer_routes.keys().copied());
    }
    let refresh_displays = was_asleep && !hot.input.display_asleep();
    if hot.input.status() == old_status {
        if (first_wake || blocked && lock_only) && !hot.input.blocked() {
            let actions = hot.resume_local_devices();
            if !actions.is_empty() {
                let effects = resolve_focus_actions(&mut hot, actions);
                drop(hot);
                effects.execute(shared);
            }
        }
        return;
    }
    let local = hot.session.local_host();
    let mut actions = Vec::new();
    if old_status == InputAvailability::Available {
        shared.input_activity.store(false, Ordering::Relaxed);
        // Number 0 is "nothing heard yet": there is nothing to cut off, and a report with such a
        // fence is thrown away as a whole by every version since 0.8.0, also after the wake.
        if hot.session.focus().epoch > 0 || shared.start_opts.has_old_focus_rules() {
            hot.input.fence = Some(hot.session.focus().epoch);
        }
        let grabbed = hot.session.is_grabbed();
        actions.extend(hot.session.detach_input());
        if grabbed {
            hot.restore_cursor(&mut actions);
        }
    } else if !hot.input.blocked() {
        let _ = shared.inject_tx.try_send(InjectJob::RestoreInputs);
        hot.session.resume_input();
        for seen in hot.input.last_seen.values_mut() {
            *seen = Instant::now();
        }
    }
    let msg = hot.input.message();
    let serial = hot.input.serial;
    let fence = hot.input.fence;
    let status = hot.input.status();
    Arc::make_mut(&mut hot.input.hosts).report(local, serial, status, fence);
    for (_, peer) in hot.peer_routes.values() {
        let _ = peer.send(msg.clone());
    }
    actions.extend(hot.status_changed());
    let effects = resolve_focus_actions(&mut hot, actions);
    drop(hot);
    if let Some((_, receiver)) = rejected {
        effects.execute_on_inject_thread(shared);
        release_receiver_inputs(shared, receiver);
    } else {
        effects.execute(shared);
        if old_status == InputAvailability::Available {
            let _ = shared.inject_tx.send(InjectJob::ReleaseInputs);
        }
    }
    let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
    if refresh_displays {
        let current = shared.displays.list();
        if current != shared.state.lock().expect("state lock").local_host.displays {
            handle_displays_changed(shared);
        }
    }
}

pub(super) fn heartbeat(shared: &SharedEngine) {
    let mut hot = shared.hot.lock().expect("hot lock");
    if !hot.input.blocked() {
        drop(hot);
        restore_inputs(shared);
        hot = shared.hot.lock().expect("hot lock");
    }
    let msg = hot.input.message();
    let FocusState { host, epoch, driver } = hot.session.focus();
    let say_focus = hot.input.says_focus(FocusState { host, epoch, driver });
    let say_focus = say_focus.filter(|_| !shared.start_opts.has_old_focus_rules());
    for (id, (_, peer)) in &hot.peer_routes {
        let _ = peer.send(msg.clone());
        if say_focus.is_some_and(|to_named| to_named || *id != host) {
            let _ = peer.send(Message::Focus { host, epoch, driver });
            // Whoever believed for a moment that the cursor is somewhere else has also forgotten
            // that it is pinned here.
            if host == hot.input.local {
                jump_stay::greet(&hot, peer);
            }
        }
    }
}

pub(super) fn release_expired(shared: &Arc<SharedEngine>, receiver: &mut ReceiverTracker, peer: HostId) {
    let sender = {
        let mut hot = shared.hot.lock().expect("hot lock");
        if !hot.input.expired.remove(&peer) {
            return;
        }
        let Some((_, sender)) = hot.peer_routes.get(&peer) else { return };
        sender.clone()
    };
    // A timeout here says nothing about the other end. Finish what we
    // forwarded there on this exact link, as well as what it sent to us.
    let releases = receiver.on_peer_lease_expired(peer, sender.conn_id(), |up| {
        let _ = sender.send(up.into_message(1));
    });
    release_for_peer(shared, peer, releases, true);
}

pub(super) fn receive(
    shared: &Arc<SharedEngine>,
    receiver: &mut ReceiverTracker,
    from: HostId,
    serial: u64,
    status: InputAvailability,
    fence: Option<u64>,
) {
    let mut hot = shared.hot.lock().expect("hot lock");
    // 0.8.0 to 0.8.6-beta.1 report a fence of 0 when they were locked before hearing any `Focus`.
    let fence = fence.filter(|e| *e > 0 || shared.start_opts.has_old_focus_rules());
    if !hot.peer_routes.contains_key(&from)
        || fence.is_some_and(|e| !hot.session.is_valid_wire_epoch(e))
    {
        return;
    }
    let changed = hot.input.hosts.status(from) != status;
    if !Arc::make_mut(&mut hot.input.hosts).report(from, serial, status, fence) {
        return;
    }
    if let Some(epoch) = fence {
        hot.session.observe_sleep_fence(epoch);
    }
    if !hot.input.display_asleep() {
        hot.input.routes_before_sleep.remove(&from);
    }
    let first = hot.input.pending.remove(&from);
    hot.input.last_seen.insert(from, Instant::now());
    let expired = hot.input.expired.contains(&from);
    if !expired && !first && !changed && hot.input.hosts.accepts(hot.session.focus()) {
        return;
    }
    let actions = hot.status_changed();
    let headless = status == InputAvailability::Available
        && hot.local_displays.is_empty()
        && hot.session.is_focus();
    let effects = resolve_focus_actions(&mut hot, actions);
    drop(hot);
    if expired {
        // A renewal can already be queued when tick schedules the cleanup.
        // Complete it here before accepting input under the renewed lease.
        release_expired(shared, receiver, from);
    } else if status != InputAvailability::Available {
        let (local, relayed) = receiver.on_peer_release_or_disconnect(from);
        inject_remote_releases(shared, Some(from), &local, true);
        for (to, rel) in relayed {
            relay_tcp(shared, to, rel.into_message(1));
        }
    }
    effects.execute_on_inject_thread(shared);
    if headless {
        profiles::hand_off_headless_focus(shared);
    }
    let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
}

pub(super) fn tick(shared: &Arc<SharedEngine>) {
    let now = Instant::now();
    let mut hot = shared.hot.lock().expect("hot lock");
    hot.crossings.tick(now);
    let resumed = hot.resume_after_gap(seam_platform::uptime_ms());
    if !resumed.is_empty() {
        let effects = resolve_focus_actions(&mut hot, resumed);
        drop(hot);
        effects.execute(shared);
        hot = shared.hot.lock().expect("hot lock");
    }
    if hot
        .input
        .last_tick
        .is_some_and(|t| now.duration_since(t) < Duration::from_secs(1))
    {
        return;
    }
    hot.input.last_tick = Some(now);
    let interactive = !hot.input.blocked();
    if !hot.peer_routes.is_empty() {
        let _ = shared.inject_tx.try_send(InjectJob::Heartbeat);
    }
    let epoch = hot.session.focus().epoch;
    let expired: Vec<_> = hot
        .input
        .last_seen
        .iter()
        .filter_map(|(&host, &seen)| {
            (interactive && hot.input.hosts.available(host) && now.duration_since(seen) >= LEASE)
                .then_some(host)
        })
        .collect();
    if !expired.is_empty() {
        for &target in &expired {
            Arc::make_mut(&mut hot.input.hosts).expire(target, epoch);
            hot.input.expired.insert(target);
            hot.input.pending.remove(&target);
        }
        let mut actions = hot.status_changed();
        if hot.effective_layout.placements.iter().all(|p| p.host == hot.session.local_host()) {
            actions.extend(hot.session.keep_input_local());
        }
        let effects = resolve_focus_actions(&mut hot, actions);
        drop(hot);
        effects.execute(shared);
        for peer_id in expired {
            let _ = shared
                .inject_tx
                .send(InjectJob::PeerLeaseExpired { peer_id });
        }
        let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
    } else {
        drop(hot);
    }
    if shared.input_activity.swap(false, Ordering::Relaxed) && interactive {
        if let Ok(cap) = shared.capture.try_read() {
            cap.note_activity();
        }
    }
}

/// As if `peer` had sent no report for longer than its lease.
#[cfg(test)]
pub(super) fn end_lease(shared: &Arc<SharedEngine>, peer: HostId) {
    {
        let mut hot = shared.hot.lock().unwrap();
        hot.input.last_tick = None;
        let long_ago = Instant::now().checked_sub(LEASE + Duration::from_secs(1)).unwrap();
        if let Some(seen) = hot.input.last_seen.get_mut(&peer) {
            *seen = long_ago;
        }
    }
    tick(shared);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missed_suspend_with_a_live_or_replaced_link_keeps_the_first_input_home() {
        let local = HostId::from_u128(11);
        let peer = HostId::from_u128(12);
        let layout = Layout::new(1, local, vec![]);
        for os in [Os::MacOs, Os::Windows] {
            for replace in [false, true] {
                let mut hot = HotState {
                    return_fix: Default::default(),
                    crossings: Default::default(),
                    session: FocusSession::new(local, os),
                    local_displays: vec![],
                    full_layout: layout.clone(),
                    effective_layout: layout.clone(),
                    input: InputStatus::new(local, true),
                    peer_routes: HashMap::new(),
                    deferred_focus: None,
                    last_active_host: local,
                    shutting_down: false,
                    peer_displays: HashMap::new(),
                    jump_order: Vec::new(),
                    stay_told: seam_core::Stay::Off,
                    stay_shown: None,
                    history_peers: HashSet::new(),
                };
                hot.input.last_service_ms = 10;
                hot.session
                    .on_focus_message(FocusState::new(peer, 4), |_| true);
                assert!(hot.resume_after_gap(100).is_empty());
                assert!(hot.session.is_grabbed());
                if replace {
                    hot.input.connected(peer);
                    hot.session
                        .on_focus_message(FocusState::new(peer, 7), |_| true);
                }
                assert!(hot
                    .resume_after_gap(7100)
                    .contains(&FocusAction::SetGrab(false)));
                hot.session
                    .on_focus_message(FocusState::new(peer, 9), |_| true);
                assert!(!hot.session.is_grabbed());
                assert!(hot.resume_after_gap(7101).is_empty());
                assert_eq!(hot.session.active_host(), peer);
                assert!(!hot.session.on_local_key(4, true, |_| Some(os)).0);
            }
        }
    }

    /// The connection matrix, three computers: the user at one works on another over a whole
    /// link, the third loses one of them, repairs the focus for everybody, and the pointer
    /// stops for as long as that other link is down.
    #[test]
    fn a_bystander_leaves_the_focus_to_the_two_computers_that_share_it() {
        let [driver, host, third] = [1, 2, 3].map(HostId::from_u128);
        let shared = FocusState { host, driver, epoch: 5 };
        assert_eq!(other_end_for_bystander(third, shared, driver), Some(host));
        assert_eq!(other_end_for_bystander(third, shared, host), Some(driver));
        // The two themselves repair it: they know that their own link is gone.
        assert_eq!(other_end_for_bystander(driver, shared, host), None);
        assert_eq!(other_end_for_bystander(host, shared, driver), None);
        // A computer that holds its own cursor has no other end, and a stranger is nobody's.
        assert_eq!(other_end_for_bystander(third, FocusState::new(host, 5), host), None);
        assert_eq!(other_end_for_bystander(driver, shared, third), None);
    }

    /// The flaky `pointer_overlay` tests: a computer that has just connected still has the focus
    /// it had alone, so "I hold the cursor and have a peer" was true for a moment on the computer
    /// that was about to be grabbed, and the safety loop armed its overlay if it ran right then.
    #[test]
    fn a_peer_counts_for_the_overlay_only_after_its_report_and_its_focus() {
        let local = HostId::from_u128(41);
        let peer = HostId::from_u128(42);
        let mut input = InputStatus::new(local, true);
        assert!(input.focus_settled_with(peer), "nothing is awaited from an unknown peer");

        input.connected(peer);
        assert!(!input.focus_settled_with(peer));
        // Its availability report alone is not enough: its `Focus` follows as a second message.
        input.pending.remove(&peer);
        assert!(!input.focus_settled_with(peer));
        input.focus_heard(peer);
        assert!(input.focus_settled_with(peer));

        // The other order: `Focus` first (deferred), then the report that applies it.
        input.connected(peer);
        input.focus_heard(peer);
        assert!(!input.focus_settled_with(peer));
        input.pending.remove(&peer);
        assert!(input.focus_settled_with(peer));

        // A new link to the same peer starts over, and leaving the Space forgets everything.
        input.connected(peer);
        assert!(!input.focus_settled_with(peer));
        input.reset_space();
        assert!(input.focus_settled_with(peer));
    }

    #[test]
    fn overlay_arms_only_on_settled_focus_and_stays_armed_while_a_link_is_replaced() {
        let holding = OverlayFacts {
            shutting_down: false,
            block_bits: 0,
            holds_cursor: true,
            peers: 1,
            focus_settled: true,
        };
        assert_eq!(overlay_obstacle(holding, false), None);
        assert_eq!(overlay_obstacle(holding, true), None);

        // Just connected, the peer's focus not heard yet: not armed (this was the flash)...
        let unsettled = OverlayFacts { focus_settled: false, ..holding };
        assert_eq!(overlay_obstacle(unsettled, false), Some(("focus_unsettled", 0)));
        // ...but an armed overlay does not blink when the link to the peer is replaced.
        assert_eq!(overlay_obstacle(unsettled, true), None);

        // Every way out disarms, armed or not, and names its reason.
        for armed in [false, true] {
            let gone = OverlayFacts { peers: 0, ..holding };
            assert_eq!(overlay_obstacle(gone, armed), Some(("no_peer", 0)));
            let elsewhere = OverlayFacts { holds_cursor: false, ..holding };
            assert_eq!(overlay_obstacle(elsewhere, armed), Some(("cursor_elsewhere", 0)));
            let locked = OverlayFacts { block_bits: InputBlock::Lock as u8, ..holding };
            assert_eq!(
                overlay_obstacle(locked, armed),
                Some(("input_blocked", InputBlock::Lock as u32))
            );
            let stopping = OverlayFacts { shutting_down: true, ..locked };
            assert_eq!(overlay_obstacle(stopping, armed), Some(("shutdown", 0)));
        }
    }

    #[test]
    fn silent_timeout_and_resume_before_socket_close_retain_the_topology() {
        let local = HostId::from_u128(31);
        let peer = HostId::from_u128(32);
        let mut input = InputStatus::new(local, true);
        input.connected(peer);
        assert_eq!(input.sleep_disconnect(peer, false), None);
        assert_eq!(
            input.sleep_disconnect(peer, true),
            Some(InputAvailability::Available)
        );
        input.routes_before_sleep.insert(peer);
        assert_eq!(
            input.sleep_disconnect(peer, false),
            Some(InputAvailability::Available)
        );
        Arc::make_mut(&mut input.hosts).report(peer, 2, InputAvailability::Asleep, Some(5));
        assert_eq!(
            input.sleep_disconnect(peer, false),
            Some(InputAvailability::Asleep)
        );
    }
}

use super::*;
use seam_core::layout::{connect_layout, layout_is_reachable, snap_host_displays};
use seam_proto::{LayoutProfile, TopologyDisplay, TopologyUpdate};

const MAX_PROFILES: usize = 32;

/// A headless computer has no edge to cross. Use the usual focus grant and
/// held-input release when another online host still has a display.
pub(super) fn hand_off_headless_focus(shared: &SharedEngine) {
    let mut hot = shared.hot.lock().expect("hot lock");
    if !hot.session.is_focus()
        || hot
            .local_displays
            .iter()
            .any(|d| d.width > 0 && d.height > 0)
    {
        return;
    }
    let Some(p) = hot
        .effective_layout
        .placements
        .iter()
        .find(|p| hot.peer_routes.contains_key(&p.host))
    else {
        return;
    };
    let target = seam_core::Target {
        host: p.host,
        display_id: p.display_id,
        x: f64::from(p.w / 2),
        y: f64::from(p.h / 2),
    };
    let prev = hot.session.focus();
    let grabbed = hot.session.is_grabbed();
    let actions = hot.session.on_last_display_removed(target);
    let effects = resolve_focus_actions_traced(
        &mut hot,
        "display_removed",
        prev,
        grabbed,
        "last local display removed",
        actions,
    );
    drop(hot);
    effects.execute(shared);
}

/// Retain a usable return position even if the OS has already moved its pointer
/// before delivering the display notification.
pub(super) fn clamp_cursor(shared: &SharedEngine, displays: &[DisplayInfo]) {
    let focus = shared.hot.lock().expect("hot lock").session.focus();
    let (display, x, y) = shared.inject.cursor_pos();
    let mut hot = shared.hot.lock().expect("hot lock");
    if hot.session.focus() != focus { return; }
    let present = |id| {
        displays
            .iter()
            .any(|d| d.id == id && d.width > 0 && d.height > 0)
    };
    if present(display) {
        if !present(hot.session.last_local_cursor().0) {
            hot.session.set_last_local_cursor(display, x, y);
        }
        return;
    }
    if hot.session.at_granted_entry() && present(hot.session.last_local_cursor().0) {
        return;
    }
    let mut remaining = displays.iter().filter(|d| d.width > 0 && d.height > 0);
    let Some(primary) = remaining
        .clone()
        .find(|d| d.primary)
        .or_else(|| remaining.next())
    else {
        return;
    };
    let center = |size| (f64::from(size) / 2.0).min(f64::from(size - 1));
    let x = center(primary.width);
    let y = center(primary.height);
    hot.session.set_last_local_cursor(primary.id, x, y);
    let focused = hot.session.is_focus();
    drop(hot);
    if focused {
        let _ = shared.inject_tx.send(InjectJob::LocalWarp {
            focus,
            display_id: primary.id,
            x,
            y,
        });
    }
}

impl EngineState {
    pub(super) fn online_hosts(&self) -> Vec<&HostInfo> {
        let mut hosts = vec![&self.local_host];
        hosts.extend(self.peers.values().filter(|p| p.online || p.sleep_disconnect.is_some()).map(|p| &p.host));
        hosts.sort_by_key(|h| h.id);
        hosts
    }

    pub(super) fn topology(&self) -> Vec<TopologyDisplay> {
        signature(self.online_hosts())
    }

    fn current_profile(&self) -> LayoutProfile {
        let topology = self.topology();
        let mut layout = self.layout.clone();
        layout
            .host_locks
            .retain(|id, _| topology.iter().any(|d| d.host == *id));
        LayoutProfile {
            topology,
            last_used: layout.version,
            layout,
        }
    }

    pub(super) fn publish_topology(&self) {
        if let Some(net) = &self.net {
            let update = if self.arrangement_notice == Some(ArrangementNotice::Restored) {
                TopologyUpdate::Restored
            } else {
                TopologyUpdate::Automatic
            };
            net.broadcast(&Message::TopologyLayout {
                profile: self.current_profile(),
                update,
            });
        }
    }

    pub(super) fn send_profiles(&self, peer: &PeerHandle) {
        for profile in self.config.layout_profiles.iter().flatten() {
            let _ = peer.send(Message::TopologyLayout {
                profile: profile.clone(),
                update: TopologyUpdate::Saved,
            });
        }
    }

    pub(super) fn reset_profiles(&mut self) {
        self.config.layout_profiles = Some(Vec::new());
        self.config.pending_v3_layout = None;
        self.pending_profile = None;
        self.arrangement_notice = None;
    }

    pub(super) fn max_known_layout_version(&self) -> u64 {
        let latest_use = self
            .config
            .layout_profiles
            .as_ref()
            .and_then(|ps| ps.first())
            .map_or(0, |p| p.last_used);
        latest_use.max(self.layout.version)
    }

    pub(super) fn next_layout_version(&self, base: u64) -> u64 {
        next_wire_counter(self.max_known_layout_version().max(base), MAX_WIRE_VERSION)
    }

    pub(super) fn prune_profiles(&mut self, members: &HashSet<HostId>) {
        if self
            .config
            .pending_v3_layout
            .as_ref()
            .is_some_and(|l| l.placements.iter().any(|p| !members.contains(&p.host)))
        {
            self.config.pending_v3_layout = None;
        }
        self.config
            .layout_profiles
            .get_or_insert_default()
            .retain(|p| p.topology.iter().all(|d| members.contains(&d.host)));
    }

    pub(super) fn stage_profile(&mut self) {
        self.pending_profile = Some(self.current_profile());
        self.arrangement_notice = None;
        self.confirm_profile();
    }

    pub(super) fn confirm_profile(&mut self) {
        let Some(p) = &self.pending_profile else {
            return;
        };
        if p.topology != self.topology()
            || self.layout.version != p.layout.version
            || self.layout.updated_by != p.layout.updated_by
        {
            self.pending_profile = None;
            return;
        }
        if self
            .online_hosts()
            .iter()
            .any(|h| !host_relative_arrangement_matches(&p.layout, h))
        {
            return;
        }
        let profile = self.pending_profile.take().expect("pending profile");
        remember(
            self.config.layout_profiles.get_or_insert_default(),
            &profile,
        );
        if let Some(net) = &self.net {
            net.broadcast(&Message::TopologyLayout {
                profile,
                update: TopologyUpdate::Saved,
            });
        }
    }
}

pub(super) fn signature<'a>(hosts: impl IntoIterator<Item = &'a HostInfo>) -> Vec<TopologyDisplay> {
    let mut signature: Vec<_> = hosts
        .into_iter()
        .flat_map(|host| {
            host.displays
                .iter()
                .filter(|d| d.width > 0 && d.height > 0)
                .map(|d| TopologyDisplay {
                    host: host.id,
                    display_id: d.id,
                    width: d.width,
                    height: d.height,
                    scale_bits: d.scale.to_bits(),
                })
        })
        .collect();
    signature.sort_unstable();
    signature
}

fn valid(profile: &LayoutProfile) -> bool {
    let l = &profile.layout;
    l.version > 0
        && l.version < MAX_WIRE_VERSION
        && (l.version..MAX_WIRE_VERSION).contains(&profile.last_used)
        && !l.updated_by.is_nil()
        && profile.topology.len() == l.placements.len()
        && profile
            .topology
            .windows(2)
            .all(|w| (w[0].host, w[0].display_id) < (w[1].host, w[1].display_id))
        && validate_layout(l).is_valid()
        && layout_is_reachable(l, 0)
        && profile.topology.iter().all(|d| {
            (0.25..=16.0).contains(&f32::from_bits(d.scale_bits))
                && l.placements.iter().any(|p| {
                    (p.host, p.display_id, p.w, p.h) == (d.host, d.display_id, d.width, d.height)
                })
        })
        && l.host_locks
            .keys()
            .all(|id| profile.topology.iter().any(|d| d.host == *id))
}

fn remember(profiles: &mut Vec<LayoutProfile>, profile: &LayoutProfile) -> bool {
    let mut merged = profile.clone();
    if let Some(i) = profiles.iter().position(|p| p.topology == profile.topology) {
        if !layout_precedes(&profile.layout, &profiles[i].layout) {
            if profile.last_used <= profiles[i].last_used {
                return false;
            }
            merged.layout = profiles[i].layout.clone();
        }
        merged.last_used = merged.last_used.max(profiles[i].last_used);
        profiles.remove(i);
    }
    profiles.push(merged);
    profiles.sort_by(|a, b| {
        (
            b.last_used,
            b.layout.version,
            b.layout.updated_by,
            &b.topology,
        )
            .cmp(&(
                a.last_used,
                a.layout.version,
                a.layout.updated_by,
                &a.topology,
            ))
    });
    profiles.truncate(MAX_PROFILES);
    profiles.iter().any(|p| p.topology == profile.topology)
}

/// Keep the surviving host anchor even if the resized block temporarily overlaps
/// a neighbour. The subsequent connectivity pass chooses the nearest free edge.
pub(super) fn refresh_host(layout: &mut Layout, host: &HostInfo) {
    if !layout.placements.iter().any(|p| p.host == host.id) {
        sync_host_displays(layout, host);
        return;
    }
    let mut block = layout.clone();
    block.placements.retain(|p| p.host == host.id);
    sync_host_displays(&mut block, host);
    layout.placements.retain(|p| p.host != host.id);
    layout.placements.extend(block.placements);
}

/// Project onto the currently available displays before publishing to Arrange or crossing.
/// Preserve staged relative origins on unlocked hosts while OS readback is in flight.
pub(super) fn live_layout(
    state: &EngineState,
    mut layout: Layout,
    changed: Option<HostId>,
) -> Layout {
    let hosts = state.online_hosts();
    layout
        .placements
        .retain(|p| hosts.iter().any(|h| h.id == p.host));
    for host in hosts {
        if !host_display_set_matches(&layout, host)
            || (layout.is_host_locked(host.id) && !host_relative_arrangement_matches(&layout, host))
        {
            refresh_host(&mut layout, host);
        }
        // Mirroring and mixed-DPI inventories can contain overlapping or gapped
        // logical rectangles. Repair only the canvas when the OS owns the lock.
        if !seam_core::is_host_arrangement_valid(&layout, host.id) {
            let mut block = layout.clone();
            block.placements.retain(|p| p.host == host.id);
            block.set_host_locked(host.id, false);
            let block = snap_host_displays(&block, host.id);
            layout.placements.retain(|p| p.host != host.id);
            layout.placements.extend(block.placements);
        }
    }
    connect_layout(
        &mut layout,
        &state.layout,
        changed,
        state.config.options.corner_deadzone,
    );
    if !validate_layout(&layout).is_valid()
        || !layout_is_reachable(&layout, state.config.options.corner_deadzone)
    {
        // A repaired host block can collide with another block, or a saved
        // canvas anchor can sit at the coordinate limit. Pack the OS-valid
        // blocks from a fresh origin, preserving their internal arrangement.
        let hosts: Vec<_> = state
            .online_hosts()
            .into_iter()
            .map(|host| {
                let mut host = host.clone();
                for d in &mut host.displays {
                    if let Some(p) = layout
                        .placements
                        .iter()
                        .find(|p| (p.host, p.display_id) == (host.id, d.id))
                    {
                        (d.local_x, d.local_y) = (p.gx, p.gy);
                    }
                }
                host
            })
            .collect();
        layout.placements = auto_layout(&hosts, layout.updated_by).placements;
    }
    layout
}

/// Inventory transitions are selected locally even if no peer sends a layout.
pub(super) fn reconcile(shared: &SharedEngine, state: &mut EngineState, changed: Option<HostId>) {
    let sig = state.topology();
    import_v3(&mut state.config, &sig);
    let saved = state
        .config
        .layout_profiles
        .iter()
        .flatten()
        .find(|p| p.topology == sig);
    let restoring = saved.is_some();
    let mut next = saved.map_or_else(|| state.layout.clone(), |p| p.layout.clone());
    // A more recent explicit lock also protects the OS on an old docked setup.
    for (id, locked) in &state.layout.host_locks {
        next.set_host_locked(*id, *locked);
    }
    if next.is_host_locked(state.local_host.id) != state.config.local_lock_arrangement {
        next.set_host_locked(state.local_host.id, state.config.local_lock_arrangement);
    }
    let version = state.next_layout_version(next.version);
    if let Some(mut used) = saved.cloned() {
        used.last_used = version;
        remember(state.config.layout_profiles.get_or_insert_default(), &used);
    }
    if restoring && !state.config.local_lock_arrangement {
        if let Err(err) = apply_local_arrangement(shared, state, &next) {
            tracing::warn!(error = %err, "could not restore local display origins");
            let _ = shared.events_tx.send(EngineEvent::LayoutApplyError {
                host: state.local_host.id,
                layout_version: version,
                message: err.to_string(),
            });
            if let Some(net) = &state.net {
                net.broadcast(&Message::LayoutApplyError {
                    host: state.local_host.id,
                    layout_version: version,
                    message: err.to_string(),
                });
            }
        }
        if !host_relative_arrangement_matches(&next, &state.local_host) {
            sync_host_displays(&mut next, &state.local_host);
        }
    } else if !restoring {
        if let Some(host) = state
            .online_hosts()
            .into_iter()
            .find(|h| Some(h.id) == changed)
        {
            if !host_relative_arrangement_matches(&next, host) {
                refresh_host(&mut next, host);
            }
        }
    }
    next = live_layout(state, next, changed);
    next.version = version;
    next.updated_by = state.local_host.id;
    state.arrangement_notice = Some(if restoring {
        ArrangementNotice::Restored
    } else {
        ArrangementNotice::Automatic
    });
    state.pending_profile = None;
    state.layout = next;
    state.config.layout = Some(state.layout.clone());
    shared.hot.lock().expect("hot lock").set_layout(state.layout.clone());
}

pub(super) fn receive(shared: &SharedEngine, profile: LayoutProfile, update: TopologyUpdate) {
    if !valid(&profile) {
        return;
    }
    let snap = {
        let mut state = shared.state.lock().expect("state lock");
        let Some(space) = state
            .config
            .space
            .as_ref()
            .and_then(|s| s.space_state.as_ref())
        else {
            return;
        };
        if !profile
            .topology
            .iter()
            .all(|d| space.members.iter().any(|m| m.host_id == d.host))
        {
            return;
        }
        let anchor = state.max_known_layout_version();
        if !wire_counter_valid(profile.layout.version, anchor, MAX_WIRE_VERSION)
            || !wire_counter_valid(profile.last_used, anchor, MAX_WIRE_VERSION)
        {
            return;
        }
        let current = profile.topology == state.topology();
        if update == TopologyUpdate::Saved {
            let new_arrangement = state
                .config
                .layout_profiles
                .iter()
                .flatten()
                .find(|p| p.topology == profile.topology)
                .is_none_or(|p| layout_precedes(&profile.layout, &p.layout));
            if !remember(
                state.config.layout_profiles.get_or_insert_default(),
                &profile,
            ) {
                return;
            }
            if current && new_arrangement {
                if (profile.layout.version, profile.layout.updated_by)
                    == (state.layout.version, state.layout.updated_by)
                {
                    state.arrangement_notice = None;
                } else if state.arrangement_notice.is_some() {
                    reconcile(shared, &mut state, None);
                    state.publish_topology();
                }
            }
        } else {
            if !current || !layout_precedes(&profile.layout, &state.layout) {
                return;
            }
            // A reconnecting peer may send its automatic layout before learning
            // our saved arrangement. Reply with the restored, newer revision.
            if update == TopologyUpdate::Automatic
                && state.arrangement_notice == Some(ArrangementNotice::Restored)
                && (profile.layout.placements != state.layout.placements
                    || profile.layout.host_locks != state.current_profile().layout.host_locks)
            {
                state.layout.version = profile.layout.version;
                reconcile(shared, &mut state, None);
                state.publish_topology();
            } else {
                let mut next = profile.layout.clone();
                // Local inventory is authoritative even when a peer wins the
                // version tie while our locked or rejected OS origins differ.
                let correct_local = !host_relative_arrangement_matches(&next, &state.local_host);
                if correct_local {
                    sync_host_displays(&mut next, &state.local_host);
                }
                let mut next = live_layout(&state, next, None);
                let corrected = next.placements != profile.layout.placements;
                if corrected {
                    next.version = state.next_layout_version(next.version);
                    next.updated_by = state.local_host.id;
                }
                for (id, locked) in &state.layout.host_locks {
                    next.host_locks.entry(*id).or_insert(*locked);
                }
                if next.is_host_locked(state.local_host.id) != state.config.local_lock_arrangement {
                    next.set_host_locked(state.local_host.id, state.config.local_lock_arrangement);
                }
                state.layout = next;
                shared.hot.lock().expect("hot lock").set_layout(state.layout.clone());
                if corrected {
                    state.publish_topology();
                }
            }
        }
        snapshot_peers_and_layout(&mut state)
    };
    shared.persister.schedule(snap.0, snap.1);
    let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
}

pub(super) fn load(config: &mut Config, known_hosts: &[HostInfo]) {
    if let Some(profiles) = config.layout_profiles.take() {
        let mut cache = Vec::new();
        for p in profiles.into_iter().filter(valid) {
            remember(&mut cache, &p);
        }
        config.layout_profiles = Some(cache);
    } else {
        // Import an existing v4 arrangement once, using cached inventories of
        // its members before the startup projection drops offline placements.
        config.pending_v3_layout = config
            .layout
            .clone()
            .filter(|l| l.version > 0 && !l.updated_by.is_nil() && validate_layout(l).is_valid());
        config.layout_profiles = Some(Vec::new());
        import_v3(config, &signature(known_hosts));
    }
}

fn import_v3(config: &mut Config, topology: &[TopologyDisplay]) {
    let Some(layout) = &config.pending_v3_layout else {
        return;
    };
    if layout.placements.len() != topology.len()
        || !topology.iter().all(|d| {
            layout.placements.iter().any(|p| {
                (p.host, p.display_id, p.w, p.h) == (d.host, d.display_id, d.width, d.height)
            })
        })
    {
        return;
    }
    let mut layout = config
        .pending_v3_layout
        .take()
        .expect("matched legacy layout");
    layout
        .host_locks
        .retain(|id, _| topology.iter().any(|d| d.host == *id));
    let profile = LayoutProfile {
        topology: topology.to_vec(),
        last_used: layout.version,
        layout,
    };
    if valid(&profile) {
        remember(config.layout_profiles.get_or_insert_default(), &profile);
    }
}

pub(super) fn initialize(shared: &SharedEngine) {
    let mut state = shared.state.lock().expect("state lock");
    if state.config.space.is_some() {
        reconcile(shared, &mut state, None);
    } else {
        state.layout = live_layout(&state, state.layout.clone(), None);
        state.config.layout = Some(state.layout.clone());
        shared.hot.lock().expect("hot lock").set_layout(state.layout.clone());
    }
    let snap = state.next_config_snapshot();
    clamp_cursor(shared, &state.local_host.displays);
    shared.persister.schedule(snap.0, snap.1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_replication_is_bounded_and_independent_of_delivery_order() {
        let id = HostId::from_u128(82);
        let mut cache = Vec::new();
        for display_id in (1..=40).rev() {
            let profile = LayoutProfile {
                last_used: u64::from(display_id),
                topology: vec![TopologyDisplay {
                    host: id,
                    display_id,
                    width: 640,
                    height: 480,
                    scale_bits: 1f32.to_bits(),
                }],
                layout: Layout::new(
                    u64::from(display_id),
                    id,
                    vec![seam_proto::Placement {
                        host: id,
                        display_id,
                        gx: 0,
                        gy: 0,
                        w: 640,
                        h: 480,
                    }],
                ),
            };
            assert!(valid(&profile));
            remember(&mut cache, &profile);
        }
        assert_eq!(cache.len(), MAX_PROFILES);
        assert_eq!(cache.last().unwrap().layout.version, 9);
        let mut revised = cache.last().unwrap().clone();
        revised.layout.version = 41;
        revised.last_used = 41;
        revised.layout.placements[0].gx = -250;
        assert!(remember(&mut cache, &revised));
        assert_eq!(cache.first(), Some(&revised));
        revised.layout.version = 39;
        assert!(!remember(&mut cache, &revised));
        revised.topology[0].width += 1;
        assert!(!valid(&revised));
    }

    #[test]
    fn valid_rejects_profile_at_max_wire_version_ceiling() {
        let id = HostId::from_u128(1);
        let at_ceiling = LayoutProfile {
            last_used: MAX_WIRE_VERSION,
            topology: vec![TopologyDisplay {
                host: id,
                display_id: 1,
                width: 640,
                height: 480,
                scale_bits: 1f32.to_bits(),
            }],
            layout: Layout::new(
                MAX_WIRE_VERSION,
                id,
                vec![seam_proto::Placement {
                    host: id,
                    display_id: 1,
                    gx: 0,
                    gy: 0,
                    w: 640,
                    h: 480,
                }],
            ),
        };
        assert!(!valid(&at_ceiling));

        let mut last_used_ceiling = at_ceiling;
        last_used_ceiling.layout.version = 10;
        last_used_ceiling.last_used = MAX_WIRE_VERSION;
        assert!(!valid(&last_used_ceiling));
    }
}

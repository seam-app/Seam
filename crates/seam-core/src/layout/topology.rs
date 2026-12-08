use super::*;

// Native movement joins a host's displays. A Space edge must also have a usable
// exit coordinate on each side after the source host's corner guard is applied.
fn reachable_edge(a: &Placement, b: &Placement, deadzone: u32) -> bool {
    if !rects_share_edge_i64(p_rect(a), p_rect(b)) {
        return false;
    }
    if a.host == b.host {
        return true;
    }
    let (a0, a1, b0, b1) = if a.right() == b.left() || b.right() == a.left() {
        (a.top(), a.bottom(), b.top(), b.bottom())
    } else {
        (a.left(), a.right(), b.left(), b.right())
    };
    let lo = a0.max(b0);
    let hi = a1.min(b1) - 1;
    [(a0, a1), (b0, b1)].iter().all(|(start, end)| {
        let dz = edge_deadzone((end - start) as u32, f64::from(deadzone)) as i64;
        lo.max(start + dz) <= hi.min(end - dz)
    })
}

fn components(
    placements: &[Placement],
    deadzone: u32,
    separate: &HashSet<HostId>,
) -> Vec<Vec<Placement>> {
    let mut seen = vec![false; placements.len()];
    let mut groups = Vec::new();
    for i in 0..placements.len() {
        if seen[i] {
            continue;
        }
        seen[i] = true;
        let mut group = vec![placements[i]];
        let mut first = 0;
        while first < group.len() {
            for (j, p) in placements.iter().enumerate() {
                let from = &group[first];
                let same_block = from.host == p.host
                    || (!separate.contains(&from.host) && !separate.contains(&p.host));
                if !seen[j] && same_block && reachable_edge(from, p, deadzone) {
                    seen[j] = true;
                    group.push(*p);
                }
            }
            first += 1;
        }
        groups.push(group);
    }
    groups
}

/// Whether every display can reach every other through native or bidirectional Space edges.
pub fn layout_is_reachable(layout: &Layout, deadzone: u32) -> bool {
    components(&layout.placements, deadzone, &HashSet::new()).len() <= 1
}

fn touching_positions(
    p: &Placement,
    q: &Placement,
    x: i64,
    y: i64,
    deadzone: u32,
) -> impl Iterator<Item = (i64, i64)> {
    let min_y = i64::from(
        MIN_HOST_EDGE_OVERLAP
            .max(deadzone.saturating_add(1))
            .min(q.h)
            .min(p.h),
    );
    let min_x = i64::from(
        MIN_HOST_EDGE_OVERLAP
            .max(deadzone.saturating_add(1))
            .min(q.w)
            .min(p.w),
    );
    let cy = y.clamp(q.top() - i64::from(p.h) + min_y, q.bottom() - min_y);
    let cx = x.clamp(q.left() - i64::from(p.w) + min_x, q.right() - min_x);
    let ys = [cy, q.top(), q.bottom() - i64::from(p.h)];
    let xs = [cx, q.left(), q.right() - i64::from(p.w)];
    let sides = [q.right(), q.left() - i64::from(p.w)];
    let ends = [q.bottom(), q.top() - i64::from(p.h)];
    ys.into_iter()
        .flat_map(move |y| sides.map(|x| (x, y)))
        .chain(xs.into_iter().flat_map(move |x| ends.map(|y| (x, y))))
}

/// Join disconnected islands by rigid translation. Leave the largest unaffected
/// island stationary and prefer a vanished sibling's old slot when attaching a
/// surviving display. An already reachable layout is returned byte-for-byte.
pub fn connect_layout(
    layout: &mut Layout,
    previous: &Layout,
    changed: Option<HostId>,
    deadzone: u32,
) {
    // A resized host can overlap one neighbour while still touching another.
    // Keep that block movable until it has cleared every stationary display.
    let mut separate = HashSet::new();
    for (i, p) in layout.placements.iter().enumerate() {
        for q in &layout.placements[i + 1..] {
            if p.host != q.host && rects_overlap_i64(p_rect(p), p_rect(q)) {
                separate.insert(
                    changed
                        .filter(|h| *h == q.host || *h == p.host)
                        .unwrap_or(q.host),
                );
            }
        }
    }
    let mut islands = components(&layout.placements, deadzone, &separate);
    if islands.len() < 2 {
        return;
    }
    islands.sort_by_key(|group| {
        std::cmp::Reverse((
            group.iter().filter(|p| Some(p.host) != changed).count(),
            group.len(),
        ))
    });
    let mut fixed = islands.remove(0);
    let vanished: Vec<_> = previous
        .placements
        .iter()
        .filter(|old| {
            !layout
                .placements
                .iter()
                .any(|p| (p.host, p.display_id) == (old.host, old.display_id))
        })
        .collect();
    while !islands.is_empty() {
        let mut best = None;
        for (index, island) in islands.iter().enumerate() {
            for p in island {
                let slot = vanished
                    .iter()
                    .copied()
                    .filter(|v| v.host == p.host && rects_share_edge_i64(p_rect(v), p_rect(p)))
                    .min_by_key(|v| (v.gx, v.gy));
                let (x, y) = slot.map_or((p.left(), p.top()), |v| (v.left(), v.top()));
                for q in &fixed {
                    for (nx, ny) in touching_positions(p, q, x, y, deadzone) {
                        let dx = nx - p.left();
                        let dy = ny - p.top();
                        let score = (
                            (nx - x).pow(2) + (ny - y).pow(2),
                            dx.pow(2) + dy.pow(2),
                            index,
                            dx,
                            dy,
                        );
                        if best.is_some_and(|b| b <= score) {
                            continue;
                        }
                        let moved = |a: &Placement| Placement {
                            gx: (a.left() + dx) as i32,
                            gy: (a.top() + dy) as i32,
                            ..*a
                        };
                        if reachable_edge(&moved(p), q, deadzone)
                            && island.iter().all(|a| {
                                let a = moved(a);
                                a.left().abs() <= i64::from(MAX_CANVAS_COORD)
                                    && a.top().abs() <= i64::from(MAX_CANVAS_COORD)
                                    && fixed
                                        .iter()
                                        .all(|b| !rects_overlap_i64(p_rect(&a), p_rect(b)))
                            })
                        {
                            best = Some(score);
                        }
                    }
                }
            }
        }
        let Some((_, _, index, dx, dy)) = best else {
            break;
        };
        for mut p in islands.remove(index) {
            p.gx = (p.left() + dx) as i32;
            p.gy = (p.top() + dy) as i32;
            fixed.push(p);
        }
    }
    for p in &mut layout.placements {
        if let Some(moved) = fixed
            .iter()
            .find(|m| (p.host, p.display_id) == (m.host, m.display_id))
        {
            *p = *moved;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tile(host: u128, id: u32, gx: i32, gy: i32) -> Placement {
        Placement {
            host: HostId::from_u128(host),
            display_id: id,
            gx,
            gy,
            w: 1000,
            h: 800,
        }
    }

    #[test]
    fn bridge_departure_keeps_surviving_island_rigid_and_reachable() {
        let previous = Layout::new(
            7,
            HostId::from_u128(1),
            vec![
                tile(1, 1, 0, 0),
                tile(2, 1, 1000, 0),
                tile(3, 1, 2000, 0),
                tile(3, 2, 2000, 800),
                tile(4, 1, 3000, 800),
            ],
        );
        let mut live = previous.clone();
        live.placements.remove(1);
        assert!(!layout_is_reachable(&live, 4));
        connect_layout(&mut live, &previous, None, 4);
        assert!(validate_layout(&live).is_valid());
        assert!(layout_is_reachable(&live, 4));
        assert_eq!(live.placements[1..], previous.placements[2..]);
        let unchanged = live.clone();
        connect_layout(&mut live, &previous, None, 4);
        assert_eq!(live, unchanged);
    }

    #[test]
    fn corner_only_and_guarded_contacts_get_a_bidirectional_exit() {
        for y in [800, 799] {
            let previous = Layout::new(
                3,
                HostId::from_u128(1),
                vec![tile(1, 1, 0, 0), tile(2, 1, 1000, y)],
            );
            assert!(!layout_is_reachable(&previous, 16));
            let mut live = previous.clone();
            connect_layout(&mut live, &previous, Some(HostId::from_u128(2)), 16);
            assert!(validate_layout(&live).is_valid());
            assert!(layout_is_reachable(&live, 16));
        }
    }
}

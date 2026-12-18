use super::*;

fn screen(width: u32, height: u32, scale: f32) -> DisplayInfo {
    DisplayInfo { id: 3, name: "Test".into(), local_x: -900, local_y: -300, width, height, scale, primary: false }
}

fn parts(pixel: u32) -> (u32, u32) {
    (pixel >> 24, pixel & 0xff)
}

/// What must hold for every picture: it is inside its display, is valid premultiplied grey, and
/// its window has no visible border.
pub(crate) fn check_picture(picture: &CuePicture, screen: &DisplayInfo, pixels: &[u32], context: &str) {
    let (w, h) = screen_px(screen, scale_of(screen));
    assert!(picture.x >= 0 && picture.y >= 0, "{picture:?} {context}");
    assert!(picture.x + picture.w as i32 <= w && picture.y + picture.h as i32 <= h, "{picture:?} {context}");
    assert!(picture.w >= 1 && picture.h >= 1);
    assert_eq!(pixels.len(), picture.w as usize * picture.h as usize);
    for &p in pixels {
        let (a, g) = parts(p);
        assert!(g <= a && (p >> 8) & 0xff == g && (p >> 16) & 0xff == g, "{p:08x} {context}");
    }
    let origin = picture.origin_on(w, h).expect("its own display");
    assert!(origin.0 >= 0 && origin.1 >= 0);
    // A side of the window that is not a side of the screen must be invisible.
    let (pw, ph) = (picture.w as usize, picture.h as usize);
    let faint = |p: u32| parts(p).0 <= 3;
    for x in 0..pw {
        assert!(picture.y == 0 || faint(pixels[x]), "top {context}");
        assert!(picture.y + picture.h as i32 == h || faint(pixels[(ph - 1) * pw + x]), "bottom {context}");
    }
    for y in 0..ph {
        assert!(picture.x == 0 || faint(pixels[y * pw]), "left {context}");
        assert!(picture.x + picture.w as i32 == w || faint(pixels[y * pw + pw - 1]), "right {context}");
    }
}

#[test]
fn every_edge_at_every_scale_touches_its_edge_and_fades_inwards() {
    let mut out = Vec::new();
    for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 3.0] {
        let screen = screen(1707, 961, scale);
        let (w, h) = screen_px(&screen, scale_of(&screen));
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            for at in [0.0, 1.0, 300.0, 961.0] {
                let picture = CuePicture::arrival(&screen, CuePlace::Edge { edge, at });
                for spread in [0.62, 0.8, 1.0] {
                    picture.paint(spread, &mut out);
                    check_picture(&picture, &screen, &out, &format!("{edge:?} {at} x{scale} {spread}"));
                }
                // One pixel more or less on the real display: still on the edge.
                for (rw, rh) in [(w + 1, h + 1), (w - 1, h - 1), (w, h)] {
                    let (x, y) = picture.origin_on(rw, rh).unwrap();
                    let (far_x, far_y) = (x + picture.w as i32, y + picture.h as i32);
                    assert!(match edge {
                        Edge::Left => x == 0,
                        Edge::Right => far_x == rw,
                        Edge::Top => y == 0,
                        Edge::Bottom => far_y == rh,
                    });
                    assert!(x >= 0 && y >= 0 && far_x <= rw && far_y <= rh);
                }
                // Brightest on the rim, at the place the cursor came through.
                let (pw, ph) = (picture.w as i32, picture.h as i32);
                let along = ((at * f64::from(scale)) as i32 - if picture.w > picture.h { picture.x } else { picture.y })
                    .clamp(0, pw.max(ph) - 1);
                let px = |x: i32, y: i32| parts(out[(y * pw + x) as usize]).0;
                let (rim, inner) = match edge {
                    Edge::Left => (px(0, along), px(pw / 2, along)),
                    Edge::Right => (px(pw - 1, along), px(pw / 2, along)),
                    Edge::Top => (px(along, 0), px(along, ph / 2)),
                    Edge::Bottom => (px(along, ph - 1), px(along, ph / 2)),
                };
                assert!(rim > 200 && inner < rim / 2, "{edge:?} {at} x{scale}: {rim} {inner}");
            }
        }
    }
}

#[test]
fn the_ring_is_round_and_clear_where_the_pointer_is() {
    let mut out = Vec::new();
    for scale in [1.0, 1.5, 2.0] {
        let screen = screen(1920, 1080, scale);
        let picture = CuePicture::arrival(&screen, CuePlace::Point { x: 600.0, y: 500.0 });
        picture.paint(1.0, &mut out);
        check_picture(&picture, &screen, &out, "ring");
        let (w, mid) = (picture.w as usize, picture.h as usize / 2);
        let at = |x: usize, y: usize| out[y * w + x];
        assert!(parts(at(w / 2, mid)).0 < 12, "the middle is clear");
        let ring = (RING_RADIUS * scale) as usize;
        for p in [at(w / 2 + ring, mid), at(w / 2 - ring, mid), at(w / 2, mid + ring), at(w / 2, mid - ring)] {
            assert!(parts(p).0 > 120, "{p:08x}");
        }
    }
}

#[test]
fn a_ring_in_the_corner_is_cut_by_the_screen_not_moved() {
    let screen = screen(1920, 1080, 1.5);
    let picture = CuePicture::arrival(&screen, CuePlace::Point { x: 0.0, y: 1080.0 });
    assert_eq!((picture.x, picture.y + picture.h as i32), (0, 1620));
    assert_eq!((picture.w, picture.h), (117, 117));
    let ((ax, ay), _) = picture.growth().unwrap();
    assert!(ax.abs() < 0.01 && (ay - 1.0).abs() < 0.01);
}

fn mask(w: u32, h: u32) -> TextMask {
    TextMask { w, h, coverage: vec![255; (w * h) as usize] }
}

#[test]
fn a_message_is_centred_near_the_bottom_and_readable() {
    let mut out = Vec::new();
    for scale in [1.0, 1.25, 2.0] {
        let screen = screen(1920, 1080, scale);
        let text = mask((150.0 * scale) as u32, (18.0 * scale) as u32);
        let picture = CuePicture::notice(&screen, CueIcon::Refused, text).unwrap();
        assert!(!picture.moves());
        picture.paint(1.0, &mut out);
        check_picture(&picture, &screen, &out, "notice");
        let (w, h) = screen_px(&screen, scale_of(&screen));
        assert!((picture.x * 2 + picture.w as i32 - w).abs() <= 1);
        assert!(picture.y > h / 2);
        let middle = picture.h as usize / 2 * picture.w as usize;
        let row = &out[middle..middle + picture.w as usize];
        assert!(row.iter().any(|p| parts(*p).1 > 225), "light text");
        let left = ((PILL_SHADOW + 6.0) * f64::from(scale)) as usize;
        let (a, g) = parts(row[left]);
        assert!(a > 235 && g < 30, "dark body: {a} {g}");
    }
}

#[test]
fn a_message_that_does_not_fit_is_not_shown() {
    let small = screen(320, 200, 1.0);
    assert!(CuePicture::notice(&small, CueIcon::Refused, mask(CuePicture::max_text_px(&small), 18)).is_some());
    assert!(CuePicture::notice(&small, CueIcon::Refused, mask(CuePicture::max_text_px(&small) + 2, 18)).is_none());
    assert!(CuePicture::notice(&screen(60, 30, 1.0), CueIcon::Free, mask(5, 5)).is_none());
    let normal = screen(1920, 1080, 1.0);
    assert!(CuePicture::notice(&normal, CueIcon::Free, TextMask::default()).is_none());
    assert!(CuePicture::notice(&normal, CueIcon::Free, TextMask { w: 5, h: 5, coverage: vec![0; 3] }).is_none());
}

#[test]
fn a_display_of_another_size_is_refused() {
    let screen = screen(1920, 1080, 1.0);
    let picture = CuePicture::arrival(&screen, CuePlace::Edge { edge: Edge::Right, at: 5.0 });
    assert_eq!(picture.origin_on(1280, 720), None);
    assert_eq!(picture.origin_on(2880, 1620), None);
}

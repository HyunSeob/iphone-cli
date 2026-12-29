//! Pinch and rotate in logical points. Normalize each axis only after
//! fitting the complete motion, so circles stay round on tall screens.

use std::time::Duration;

use super::multitouch::{self, Frame, Plan, REST_FRAMES, REST_GAP};

pub const MIN_SCALE: f64 = 0.25;
pub const MAX_SCALE: f64 = 4.0;
pub const MAX_ROTATE: f64 = 180.0;

/// Room kept between a finger and the screen edge.
const MARGIN: f64 = 24.0;
/// Closest the fingers may start or end.
const MIN_SPAN: f64 = 40.0;
/// The wider of the two spans, as a share of the screen's shorter side.
const SPAN_SHARE: f64 = 0.6;
/// Establish all contacts before moving.
const HOLD: Duration = Duration::from_millis(40);
/// What to do, in logical points.
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    pub fingers: u8,
    pub screen: (f64, f64),
    pub center: (f64, f64),
    /// End span over start span: above 1 spreads the fingers, below 1 pinches.
    pub scale: f64,
    /// Degrees, positive clockwise on the screen.
    pub rotate: f64,
    /// How long the fingers move.
    pub duration: Duration,
}

#[derive(Debug, Clone)]
pub struct Pinch {
    pub motion: Plan,
    /// Adjacent finger distances at the start and end in points.
    pub span: (f64, f64),
}

/// Whether the motion asks for anything the gesture can do.
pub fn check_motion(scale: f64, rotate: f64) -> Result<(), String> {
    if !(MIN_SCALE..=MAX_SCALE).contains(&scale) {
        return Err(format!("scale must be {MIN_SCALE}..{MAX_SCALE}"));
    }
    if !(-MAX_ROTATE..=MAX_ROTATE).contains(&rotate) {
        return Err(format!("rotate must be -{MAX_ROTATE}..{MAX_ROTATE} degrees"));
    }
    if scale == 1.0 && rotate == 0.0 {
        return Err("give a direction, a scale other than 1, or a rotation".into());
    }
    Ok(())
}

fn smoothstep(t: f64) -> f64 {
    t * t * (3.0 - 2.0 * t)
}

/// The frames for `spec`, or why there is no room for them. Nothing has been
/// sent at that point. When the fingers would leave the margin the whole
/// motion is made smaller, never clamped point by point, so the ratio between
/// the two spans stays what was asked for.
pub fn plan(spec: &Spec) -> Result<Pinch, String> {
    let Spec { fingers, screen: (w, h), center: (cx, cy), scale, rotate, duration } = *spec;
    multitouch::fingers(fingers, 2)?;
    check_motion(scale, rotate)?;
    if !(w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite()) {
        return Err("the screen has no size".into());
    }
    let (left, right, top, bottom) = (cx - MARGIN, w - cx - MARGIN, cy - MARGIN, h - cy - MARGIN);
    if !(left > 0.0 && right > 0.0 && top > 0.0 && bottom > 0.0) {
        return Err(format!(
            "{cx},{cy} is too close to the edge of the {w}x{h} screen; the fingers need {MARGIN} pt of room"
        ));
    }
    let base = SPAN_SHARE * w.min(h);
    let (mut from, mut to) = if scale >= 1.0 { (base / scale, base) } else { (base, base * scale) };
    let angle = rotate.to_radians();
    let steps = (duration.as_millis() / 16).clamp(4, 240) as u32;
    let eased = |i: u32| smoothstep(i as f64 / steps as f64);
    let offset = |from: f64, to: f64, e: f64, k: u8| {
        let r = (from + (to - from) * e) / 2.0;
        // Keep the original antipodal pair exactly opposite, even on axes.
        if fingers == 2 {
            let a = angle * e;
            let r = if k == 0 { r } else { -r };
            return (r * a.cos(), r * a.sin());
        }
        let a = angle * e + std::f64::consts::TAU * k as f64 / fingers as f64;
        (r * a.cos(), r * a.sin())
    };

    let mut fit = 1.0_f64;
    for i in 0..=steps {
        for k in 0..fingers {
            let (ox, oy) = offset(from, to, eased(i), k);
            if ox.abs() > f64::EPSILON {
                let room = if ox > 0.0 { right } else { left };
                fit = fit.min(room / ox.abs());
            }
            if oy.abs() > f64::EPSILON {
                let room = if oy > 0.0 { bottom } else { top };
                fit = fit.min(room / oy.abs());
            }
        }
    }
    (from, to) = (from * fit, to * fit);
    let chord = (std::f64::consts::PI / fingers as f64).sin();
    let span = (from * chord, to * chord);
    if span.0.min(span.1) < MIN_SPAN {
        return Err(format!(
            "no room for a {scale}x pinch at {cx},{cy}: the fingers would be {:.0} pt apart, under {MIN_SPAN}",
            span.0.min(span.1)
        ));
    }

    let frame = |at: Duration, e: f64, touching: bool| {
        let contacts = (0..fingers)
            .map(|k| {
                let (ox, oy) = offset(from, to, e, k);
                let mut c = multitouch::contact(spec.screen, (cx + ox, cy + oy), k);
                c.touching = touching;
                c
            })
            .collect();
        Frame { at, contacts }
    };
    let moved_until = HOLD + duration;
    let mut frames = Vec::with_capacity(steps as usize + 2 + REST_FRAMES as usize + 1);
    frames.push(frame(Duration::ZERO, 0.0, true));
    frames.push(frame(HOLD, 0.0, true));
    for i in 1..=steps {
        frames.push(frame(HOLD + duration.mul_f64(i as f64 / steps as f64), eased(i), true));
    }
    for j in 1..=REST_FRAMES {
        frames.push(frame(moved_until + REST_GAP * j, 1.0, true));
    }
    frames.push(frame(moved_until + REST_GAP * REST_FRAMES, 1.0, false));
    Ok(Pinch { motion: Plan::new(frames), span })
}

#[cfg(test)]
mod tests {
    use super::multitouch::play;
    use super::*;
    use anyhow::anyhow;
    use idevice::core_device::hid::TouchscreenContact;

    const SCREEN: (f64, f64) = (402.0, 874.0);

    fn spec(scale: f64, rotate: f64) -> Spec {
        Spec {
            fingers: 2,
            screen: SCREEN,
            center: (SCREEN.0 / 2.0, SCREEN.1 / 2.0),
            scale,
            rotate,
            duration: Duration::from_millis(500),
        }
    }

    fn point(c: &TouchscreenContact) -> (f64, f64) {
        (c.x as f64 / 65535.0 * SCREEN.0, c.y as f64 / 65535.0 * SCREEN.1)
    }

    fn span(f: &Frame) -> f64 {
        let (a, b) = (point(&f.contacts[0]), point(&f.contacts[1]));
        (a.0 - b.0).hypot(a.1 - b.1)
    }

    fn angle(f: &Frame) -> f64 {
        let (a, b) = (point(&f.contacts[0]), point(&f.contacts[1]));
        (a.1 - b.1).atan2(a.0 - b.0).to_degrees()
    }

    fn turn(degrees: f64) -> f64 {
        (degrees + 180.0).rem_euclid(360.0) - 180.0
    }

    fn touching(plan: &Pinch) -> impl Iterator<Item = &Frame> {
        plan.motion.frames.iter().filter(|f| f.contacts[0].touching)
    }

    #[test]
    fn the_end_span_is_the_requested_scale_times_the_start_span() {
        for scale in [0.25, 0.5, 0.8, 1.5, 2.0, 4.0] {
            let plan = plan(&spec(scale, 0.0)).unwrap();
            let (first, last) = (plan.motion.frames.first().unwrap(), touching(&plan).last().unwrap());
            assert!((span(last) - scale * span(first)).abs() < 1.0, "scale {scale}");
            assert!((plan.span.1 - scale * plan.span.0).abs() < 1e-9, "scale {scale}");
        }
    }

    #[test]
    fn the_fingers_stay_centred_on_the_target_in_every_frame() {
        let target = (120.0, 300.0);
        let plan = plan(&Spec { center: target, ..spec(2.0, 60.0) }).unwrap();
        for f in &plan.motion.frames {
            let (a, b) = (point(&f.contacts[0]), point(&f.contacts[1]));
            let mid = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
            assert!((mid.0 - target.0).abs() < 0.05 && (mid.1 - target.1).abs() < 0.05, "{mid:?}");
        }
    }

    #[test]
    fn the_angle_turns_by_exactly_the_rotation() {
        for rotate in [90.0, -45.0, 150.0, 180.0, -180.0, 10.0] {
            let plan = plan(&spec(1.0, rotate)).unwrap();
            let turned = angle(touching(&plan).last().unwrap()) - angle(&plan.motion.frames[0]);
            assert!(turn(turned - rotate).abs() < 0.1, "rotate {rotate} turned {turned}");
        }
    }

    #[test]
    fn a_positive_rotation_is_clockwise_with_y_pointing_down() {
        let plan = plan(&spec(1.0, 90.0)).unwrap();
        let centre = (SCREEN.0 / 2.0, SCREEN.1 / 2.0);
        let (start, end) =
            (point(&plan.motion.frames[0].contacts[0]), point(&touching(&plan).last().unwrap().contacts[0]));
        assert!(start.0 > centre.0 && (start.1 - centre.1).abs() < 0.1, "starts right of the centre: {start:?}");
        assert!(end.1 > centre.1 && (end.0 - centre.0).abs() < 0.1, "ends below the centre: {end:?}");
    }

    #[test]
    fn a_circle_stays_round_on_a_tall_screen() {
        let plan = plan(&spec(1.0, 180.0)).unwrap();
        for f in touching(&plan) {
            assert!((span(f) - plan.span.0).abs() < 0.05, "{} vs {}", span(f), plan.span.0);
        }
    }

    #[test]
    fn the_frames_run_forward_in_time_and_end_with_a_lift_of_both_contacts() {
        let plan = plan(&spec(2.0, 0.0)).unwrap();
        assert!(plan.motion.frames.windows(2).all(|w| w[0].at <= w[1].at));
        assert_eq!(plan.motion.frames[0].at, Duration::ZERO);
        let moving = &plan.motion.frames[2..plan.motion.frames.len() - 1 - REST_FRAMES as usize];
        assert!(moving.iter().all(|f| f.at > HOLD && f.at <= HOLD + Duration::from_millis(500)));
        assert_eq!(plan.motion.frames.last().unwrap().at, HOLD + Duration::from_millis(500) + REST_GAP * REST_FRAMES);
        let (identities, flags): (Vec<u8>, Vec<bool>) =
            plan.motion.frames.last().unwrap().contacts.iter().map(|c| (c.identity, c.touching)).unzip();
        assert_eq!((identities, flags), (vec![0, 1], vec![false, false]));
        assert!(touching(&plan).all(|f| f.contacts.iter().map(|c| c.identity).collect::<Vec<_>>() == [0, 1]));
        let down = &plan.motion.frames[0].contacts;
        let lift = &plan.motion.frames.last().unwrap().contacts;
        assert_eq!(
            down.iter().map(|c| c.identity).collect::<Vec<_>>(),
            lift.iter().map(|c| c.identity).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_target_near_an_edge_shrinks_the_motion_and_keeps_every_frame_inside_the_margin() {
        let plan = plan(&Spec { center: (90.0, 437.0), ..spec(2.0, 0.0) }).unwrap();
        let (open, tight) = (self::plan(&spec(2.0, 0.0)).unwrap(), &plan);
        assert!(tight.span.1 < open.span.1);
        assert!((tight.span.1 / tight.span.0 - 2.0).abs() < 1e-9);
        for f in &plan.motion.frames {
            for c in &f.contacts {
                let (x, y) = point(c);
                assert!(x >= MARGIN - 0.05 && x <= SCREEN.0 - MARGIN + 0.05, "x {x}");
                assert!(y >= MARGIN - 0.05 && y <= SCREEN.1 - MARGIN + 0.05, "y {y}");
            }
        }
    }

    #[test]
    fn a_request_that_cannot_fit_is_an_error_before_anything_is_sent() {
        for center in [(5.0, 5.0), (400.0, 437.0), (201.0, 10.0), (30.0, 437.0)] {
            assert!(plan(&Spec { center, ..spec(4.0, 0.0) }).is_err(), "{center:?}");
        }
        assert!(plan(&Spec { center: (60.0, 437.0), ..spec(2.0, 0.0) }).is_err(), "36 pt apart is under the minimum");
        assert!(plan(&Spec { screen: (0.0, 874.0), ..spec(2.0, 0.0) }).is_err());
    }

    #[test]
    fn a_motion_outside_the_limits_or_with_nothing_to_do_is_rejected() {
        for (scale, rotate) in
            [(1.0, 0.0), (0.1, 0.0), (5.0, 0.0), (2.0, 181.0), (2.0, -200.0), (f64::NAN, 0.0), (1.0, f64::NAN)]
        {
            assert!(check_motion(scale, rotate).is_err(), "{scale} {rotate}");
            assert!(plan(&spec(scale, rotate)).is_err(), "{scale} {rotate}");
        }
        for (scale, rotate) in [(0.25, 0.0), (4.0, 0.0), (1.0, 180.0), (1.0, -180.0), (2.0, 30.0)] {
            assert!(check_motion(scale, rotate).is_ok(), "{scale} {rotate}");
        }
    }

    #[test]
    fn the_longest_gesture_is_capped_at_240_steps() {
        let plan = plan(&Spec { duration: Duration::from_secs(10), ..spec(2.0, 0.0) }).unwrap();
        assert_eq!(plan.motion.frames.len(), 240 + 2 + REST_FRAMES as usize + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_frames_go_out_in_order_and_the_pair_is_not_held_afterwards() {
        let plan = plan(&spec(2.0, 0.0)).unwrap();
        let (mut sent, mut held) = (Vec::new(), Vec::new());
        play(&plan.motion, &mut held, async |c: &[TouchscreenContact]| {
            sent.push(c.to_vec());
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(sent.len(), plan.motion.frames.len());
        assert!(held.is_empty());
        assert!(sent.last().unwrap().iter().all(|c| !c.touching));
    }

    #[tokio::test(start_paused = true)]
    async fn a_disconnect_allows_the_lift_but_no_second_pinch() {
        let plan = plan(&spec(2.0, 0.0)).unwrap();
        let (client, socket) = tokio::io::duplex(64);
        let mut client = Some(client);
        let (mut sent, mut held) = (Vec::new(), Vec::new());
        let (_, left) = crate::ipc::with_client(socket, async {
            play(&plan.motion, &mut held, async |contacts: &[TouchscreenContact]| {
                sent.push(contacts.to_vec());
                drop(client.take());
                Ok(())
            })
            .await
            .unwrap();
            assert!(held.is_empty());
            assert!(sent.last().unwrap().iter().all(|c| !c.touching));
            let next = play(&plan.motion, &mut held, async |_: &[TouchscreenContact]| panic!("unexpected press")).await;
            assert!(next.is_err());
            assert!(held.is_empty());
        })
        .await;
        assert!(left);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_on_a_frame_still_sends_the_lift_where_the_pair_was() {
        let plan = plan(&spec(2.0, 0.0)).unwrap();
        for failing in [0, 1, 5, plan.motion.frames.len() - 2] {
            let (mut sent, mut held) = (Vec::new(), Vec::new());
            let result = play(&plan.motion, &mut held, async |c: &[TouchscreenContact]| {
                sent.push(c.to_vec());
                if sent.len() == failing + 1 { Err(anyhow!("frame {failing} failed")) } else { Ok(()) }
            })
            .await;
            assert_eq!(result.unwrap_err().to_string(), format!("frame {failing} failed"));
            assert_eq!(sent.len(), failing + 2, "the failed frame, then the lift");
            let lift = sent.last().unwrap();
            assert_eq!(lift.iter().map(|c| (c.identity, c.touching)).collect::<Vec<_>>(), [(0, false), (1, false)]);
            let before = &plan.motion.frames[failing].contacts;
            assert_eq!(
                lift.iter().map(|c| (c.x, c.y)).collect::<Vec<_>>(),
                before.iter().map(|c| (c.x, c.y)).collect::<Vec<_>>()
            );
            assert!(held.is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lift_that_fails_leaves_the_pair_held_for_close_to_lift() {
        let plan = plan(&spec(2.0, 0.0)).unwrap();
        let (mut sent, mut held) = (Vec::new(), Vec::new());
        let result = play(&plan.motion, &mut held, async |c: &[TouchscreenContact]| {
            sent.push(c.to_vec());
            if c[0].touching && sent.len() < 3 { Ok(()) } else { Err(anyhow!("down")) }
        })
        .await;
        assert!(result.is_err());
        assert!(!held.is_empty(), "the lift went nowhere, so the pair is still down");
    }

    #[tokio::test(start_paused = true)]
    async fn the_frames_are_paced_by_their_times() {
        let plan = plan(&spec(2.0, 0.0)).unwrap();
        let (start, mut held) = (tokio::time::Instant::now(), Vec::new());
        let mut times = Vec::new();
        play(&plan.motion, &mut held, async |_: &[TouchscreenContact]| {
            times.push(start.elapsed());
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(times.len(), plan.motion.frames.len());
        for (ran, f) in times.iter().zip(&plan.motion.frames) {
            assert!(ran.abs_diff(f.at) <= Duration::from_millis(1), "{ran:?} vs {:?}", f.at);
        }
    }

    #[test]
    fn every_finger_rotates_and_scales_on_the_same_circle() {
        for fingers in 2..=5 {
            for (scale, rotate) in [(2.0, 75.0), (0.5, -135.0)] {
                let spec = Spec { fingers, ..spec(scale, rotate) };
                let p = plan(&spec).unwrap();
                assert_eq!(p.motion.max_fingers, fingers as usize);
                let first = &p.motion.frames[0];
                let last = p.motion.frames.last().unwrap();
                assert!((span(first) - p.span.0).abs() < 0.05);
                assert!((span(last) - p.span.1).abs() < 0.05);
                for f in &p.motion.frames {
                    assert_eq!(f.contacts.len(), fingers as usize);
                    let (x, y) = point(&f.contacts[0]);
                    let radius = (x - spec.center.0).hypot(y - spec.center.1);
                    for (k, c) in f.contacts.iter().enumerate() {
                        assert_eq!(c.identity, k as u8);
                        let (x, y) = point(c);
                        assert!(((x - spec.center.0).hypot(y - spec.center.1) - radius).abs() < 0.05);
                        let angle = (y - spec.center.1).atan2(x - spec.center.0).to_degrees();
                        let expected = 360.0 * k as f64 / fingers as f64;
                        if f == first || f == last {
                            let rotation = if f == first { 0.0 } else { rotate };
                            assert!(turn(angle - expected - rotation).abs() < 0.05);
                        }
                    }
                }
            }
        }
        for fingers in [1, 6] {
            assert!(plan(&Spec { fingers, ..spec(2.0, 0.0) }).is_err());
        }
        // Diameter 60 pt at the tight end, but the pentagon's sides are under 40.
        assert!(plan(&Spec { fingers: 5, ..spec(4.0, 0.0) }).is_err());
    }

    #[test]
    fn odd_finger_pinch_uses_directional_room_near_edges() {
        // At x=60 on a 402-wide screen, room left is 36 pt, room right is 318 pt.
        // A 3-finger triangle extends only r/2 to the left, so r up to 72 pt fits cleanly.
        let p = plan(&Spec { fingers: 3, center: (60.0, 437.0), ..spec(2.0, 0.0) }).unwrap();
        assert!(p.span.0 >= MIN_SPAN);
        for f in &p.motion.frames {
            for c in &f.contacts {
                let (x, y) = point(c);
                assert!(x >= MARGIN - 0.05 && x <= SCREEN.0 - MARGIN + 0.05, "x {x}");
                assert!(y >= MARGIN - 0.05 && y <= SCREEN.1 - MARGIN + 0.05, "y {y}");
            }
        }
        // Rotating a 5-finger pinch near an edge also stays inside margins on every frame.
        let p = plan(&Spec { fingers: 5, center: (110.0, 437.0), ..spec(1.5, 45.0) }).unwrap();
        for f in &p.motion.frames {
            for c in &f.contacts {
                let (x, y) = point(c);
                assert!(x >= MARGIN - 0.05 && x <= SCREEN.0 - MARGIN + 0.05, "x {x}");
                assert!(y >= MARGIN - 0.05 && y <= SCREEN.1 - MARGIN + 0.05, "y {y}");
            }
        }
    }
}

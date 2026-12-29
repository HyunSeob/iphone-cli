//! Plan in logical points, then play complete HID reports on a single clock.

use std::{collections::BTreeSet, time::Duration};

use anyhow::Result;
use idevice::core_device::hid::{TOUCHSCREEN_CONTACT_COUNT_MAXIMUM, TouchscreenContact};

use super::input::{Motion, before_press, normalize};

pub(crate) const MAX: u8 = TOUCHSCREEN_CONTACT_COUNT_MAXIMUM;
pub(super) const REST_FRAMES: u32 = 4;
pub(super) const REST_GAP: Duration = Duration::from_millis(30);
const TAP_HOLD: Duration = Duration::from_millis(50);
const REUSE_GAP: Duration = Duration::from_millis(16);
const LIMIT: Duration = Duration::from_secs(10);
const SPACING: f64 = 44.0;
const MARGIN: f64 = 8.0;
const MIN_SPACING: f64 = 8.0;

type Point = (f64, f64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub at: Duration,
    pub contacts: Vec<TouchscreenContact>,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub(crate) frames: Vec<Frame>,
    pub max_fingers: usize,
    pub duration: Duration,
}

impl Plan {
    pub(super) fn new(frames: Vec<Frame>) -> Self {
        let duration = frames.last().unwrap().at;
        let max_fingers = frames.iter().map(|f| f.contacts.len()).max().unwrap();
        Self { frames, max_fingers, duration }
    }
}

pub(crate) fn fingers(n: u8, min: u8) -> Result<u8, String> {
    if !(min..=MAX).contains(&n) {
        return Err(format!("fingers must be {min}..{MAX}"));
    }
    Ok(n)
}

pub(super) fn contact((w, h): Point, (x, y): Point, identity: u8) -> TouchscreenContact {
    TouchscreenContact { identity, touching: true, x: normalize(x, w), y: normalize(y, h) }
}

pub(super) fn lifted(contacts: &[TouchscreenContact]) -> Vec<TouchscreenContact> {
    contacts.iter().map(|c| TouchscreenContact { touching: false, ..*c }).collect()
}

/// Fit the whole pattern once so its shape and center never change.
fn fit((w, h): Point, centers: &[Point], offsets: &mut [Point]) -> Result<(), String> {
    let mut scale = 1.0_f64;
    for &(x, y) in centers {
        if !(MARGIN..=w - MARGIN).contains(&x) || !(MARGIN..=h - MARGIN).contains(&y) {
            return Err(format!("no room for {} fingers at {x},{y} on the {w}x{h} screen", offsets.len()));
        }
        for &(dx, dy) in offsets.iter() {
            for (pos, delta, extent) in [(x, dx, w), (y, dy, h)] {
                if delta.abs() > f64::EPSILON {
                    let room = if delta > 0.0 { extent - pos } else { pos };
                    scale = scale.min((room - MARGIN) / delta.abs());
                }
            }
        }
    }
    if scale * SPACING < MIN_SPACING {
        return Err(format!("no room for {} distinct fingers near the screen edge", offsets.len()));
    }
    for (x, y) in offsets {
        *x *= scale;
        *y *= scale;
    }
    Ok(())
}

pub(crate) fn tap(screen: Point, at: Point, n: u8, hold: Duration, double: bool) -> Result<Plan, String> {
    fingers(n, 2)?;
    let radius = SPACING / (2.0 * (std::f64::consts::PI / n as f64).sin());
    let mut offsets: Vec<_> = (0..n)
        .map(|i| {
            let angle = std::f64::consts::TAU * i as f64 / n as f64;
            (radius * angle.cos(), radius * angle.sin())
        })
        .collect();
    fit(screen, &[at], &mut offsets)?;
    let down: Vec<_> =
        offsets.iter().enumerate().map(|(i, (dx, dy))| contact(screen, (at.0 + dx, at.1 + dy), i as u8)).collect();
    let mut frames = Vec::new();
    for start in [Duration::ZERO, hold + Duration::from_millis(80)].into_iter().take(if double { 2 } else { 1 }) {
        frames.push(Frame { at: start, contacts: down.clone() });
        frames.push(Frame { at: start + hold, contacts: lifted(&down) });
    }
    Ok(Plan::new(frames))
}

pub(crate) fn swipe(
    screen: Point,
    from: Point,
    to: Point,
    n: u8,
    duration: Duration,
    motion: Motion,
) -> Result<Plan, String> {
    fingers(n, 2)?;
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let length = dx.hypot(dy);
    if !length.is_finite() || length == 0.0 {
        return Err("a multi-finger swipe needs two distinct finite points".into());
    }
    let mut offsets: Vec<_> = (0..n)
        .map(|i| {
            let distance = SPACING * (i as f64 - (n - 1) as f64 / 2.0);
            (-dy / length * distance, dx / length * distance)
        })
        .collect();
    fit(screen, &[from, to], &mut offsets)?;
    let strokes = offsets
        .into_iter()
        .map(|(x, y)| Stroke {
            points: vec![(Duration::ZERO, (from.0 + x, from.1 + y)), (duration, (to.0 + x, to.1 + y))],
            drag: motion == Motion::Place,
        })
        .collect();
    // As with a one-finger drag, the duration is movement time only.
    schedule(screen, strokes, LIMIT + REST_GAP * REST_FRAMES)
}

#[derive(Debug, Clone)]
pub(crate) struct Stroke {
    pub points: Vec<(Duration, Point)>,
    pub drag: bool,
}

/// Check the timeline before looking up any of the targets.
pub(crate) fn times(i: usize, stamps: impl Iterator<Item = Option<u64>>) -> Result<Vec<Duration>, String> {
    let mut times = Vec::new();
    for (j, ms) in stamps.enumerate() {
        let at = match ms {
            Some(ms) => Duration::from_millis(ms),
            None if j == 0 => Duration::ZERO,
            None => return Err(format!("touches[{i}].points[{j}]: ms is required")),
        };
        if at > LIMIT || times.last().is_some_and(|&prev| prev > at) {
            return Err(format!("touches[{i}].points[{j}]: ms must be non-decreasing and at most 10000"));
        }
        times.push(at);
    }
    match times.as_slice() {
        [] => Err(format!("touches[{i}].points must not be empty")),
        [at] if *at + TAP_HOLD > LIMIT => Err(format!("touches[{i}].points[0]: tap ends after 10000 ms")),
        [_, _, ..] if times.first() == times.last() => Err(format!("touches[{i}]: total duration must be positive")),
        _ => Ok(times),
    }
}

/// Reject impossible timing before opening input or reading the screen.
/// Resolved paths are checked again with any rest frames a drag needs.
pub(crate) fn check_overlap(timelines: &[(Vec<Duration>, bool)]) -> Result<(), String> {
    if timelines.len() <= MAX as usize {
        return Ok(());
    }
    let mut intervals: Vec<_> = timelines
        .iter()
        .map(|(times, _)| {
            let start = times[0];
            let end = if times.len() == 1 { start + TAP_HOLD } else { *times.last().unwrap() };
            (start, end)
        })
        .collect();
    intervals.sort_by_key(|t| t.0);
    allocate(&intervals).map(|_| ())
}

/// Assign identities in start-time order.
fn allocate(intervals: &[(Duration, Duration)]) -> Result<Vec<u8>, String> {
    let mut ids = Vec::with_capacity(intervals.len());
    // Closed intervals include the lift report. Prefer unused identities,
    // then the longest idle one. Never assign a slot still cooling down.
    let mut slots: [Option<Duration>; MAX as usize] = [None; MAX as usize];
    for group in intervals.chunk_by(|a, b| a.0 == b.0) {
        let start = group[0].0;
        let ms = start.as_millis();
        let count = slots.iter().flatten().filter(|&&lift| lift >= start).count() + group.len();
        if count > MAX as usize {
            return Err(format!("{ms} ms: {count} simultaneous contacts including lifts, maximum {MAX}"));
        }
        for &(_, lift) in group {
            let (id, last) = slots.iter_mut().enumerate().min_by_key(|(_, end)| **end).unwrap();
            if last.is_some_and(|end| start < end + REUSE_GAP) {
                return Err(format!("{ms} ms: no free contact identity, allow 16 ms after lift"));
            }
            *last = Some(lift);
            ids.push(id as u8);
        }
    }

    Ok(ids)
}

struct Path {
    stroke: Stroke,
    ease: Option<usize>,
    lift: Duration,
    identity: u8,
}

impl Path {
    fn start(&self) -> Duration {
        self.stroke.points[0].0
    }

    fn position(&self, at: Duration, ordinal: usize) -> Point {
        let points = &self.stroke.points;
        let next = points.partition_point(|(when, _)| *when <= at);
        if points[next - 1].0 == at {
            // Equal timestamps are instantaneous moves in the order supplied.
            let first = points.partition_point(|(when, _)| *when < at);
            return points[(first + ordinal).min(next - 1)].1;
        }
        let (start, a) = points[next - 1];
        let Some(&(end, b)) = points.get(next) else { return a };
        let t = (at - start).as_secs_f64() / (end - start).as_secs_f64();
        let t = if self.ease == Some(next - 1) { 1.0 - (1.0 - t).powi(3) } else { t };
        (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
    }
}

pub(crate) fn plan(screen: Point, strokes: Vec<Stroke>) -> Result<Plan, String> {
    schedule(screen, strokes, LIMIT)
}

fn schedule(screen: Point, strokes: Vec<Stroke>, limit: Duration) -> Result<Plan, String> {
    if strokes.is_empty() {
        return Err("touches must not be empty".into());
    }
    let mut paths = Vec::new();
    for (i, stroke) in strokes.into_iter().enumerate() {
        let points = &stroke.points;
        for (j, &(at, (x, y))) in points.iter().enumerate() {
            if !(0.0..=screen.0).contains(&x) || !(0.0..=screen.1).contains(&y) {
                return Err(format!(
                    "touches[{i}].points[{j}]: point {x},{y} outside the {}x{} screen",
                    screen.0, screen.1
                ));
            }
            if at > limit || (j > 0 && at < points[j - 1].0) {
                return Err(format!("touches[{i}].points[{j}]: invalid timestamp"));
            }
        }
        let Some(&(end, _)) = points.last() else { return Err(format!("touches[{i}].points must not be empty")) };
        let ease = if stroke.drag { points.windows(2).rposition(|p| p[0].1 != p[1].1) } else { None };
        let lift = if points.len() == 1 {
            end + TAP_HOLD
        } else if ease.is_some() {
            end + REST_GAP * REST_FRAMES
        } else {
            end
        };
        if end == points[0].0 && points.len() > 1 || lift > limit {
            return Err(format!(
                "touches[{i}]: duration must be positive and end by {} ms including rest",
                limit.as_millis()
            ));
        }
        paths.push(Path { stroke, ease, lift, identity: 0 });
    }
    paths.sort_by_key(Path::start);
    let intervals: Vec<_> = paths.iter().map(|p| (p.start(), p.lift)).collect();
    for (path, id) in paths.iter_mut().zip(allocate(&intervals)?) {
        path.identity = id;
    }

    // Sample on the union of all segment clocks. A report always describes
    // every finger, even those holding still while another finger moves.
    let mut clock = BTreeSet::new();
    for path in &paths {
        clock.insert((path.start(), 0usize));
        let mut ordinal = 0;
        for pair in path.stroke.points.windows(2) {
            let [(start, a), (end, b)] = [pair[0], pair[1]];
            let span = end - start;
            if a != b && !span.is_zero() {
                let steps = (span.as_millis() / 16).clamp(4, 240) as u32;
                for i in 1..steps {
                    clock.insert((start + span.mul_f64(i as f64 / steps as f64), 0));
                }
            }
            ordinal = if span.is_zero() { ordinal + 1 } else { 0 };
            clock.insert((end, ordinal));
        }
        if path.ease.is_some() {
            for i in 1..=REST_FRAMES {
                clock.insert((path.lift - REST_GAP * (REST_FRAMES - i), 0));
            }
        }
        clock.insert((path.lift, 0));
    }
    let mut pending = paths.iter().peekable();
    let mut active: Vec<&Path> = Vec::new();
    let mut frames = Vec::new();
    let mut clock = clock.into_iter().peekable();
    while let Some((at, ordinal)) = clock.next() {
        while pending.peek().is_some_and(|p| p.start() <= at) {
            active.push(pending.next().unwrap());
        }
        let mut contacts: Vec<_> =
            active.iter().map(|p| contact(screen, p.position(at, ordinal), p.identity)).collect();
        // Send the final position down before lifting a moving finger.
        let lifting = clock.peek().is_none_or(|(next, _)| *next != at) && active.iter().any(|p| p.lift == at);
        if !lifting {
            frames.push(Frame { at, contacts });
            continue;
        }
        if active.iter().any(|p| p.lift == at && p.stroke.points.len() > 1) {
            frames.push(Frame { at, contacts: contacts.clone() });
        }

        for (p, c) in active.iter().zip(&mut contacts) {
            c.touching = p.lift != at;
        }
        frames.push(Frame { at, contacts });
        active.retain(|p| p.lift != at);
    }
    Ok(Plan::new(frames))
}

/// Keep even a possibly delivered press available to close() during an
/// interrupted send. A release only clears its contact after write success.
#[cfg(test)]
pub(super) async fn play(
    plan: &Plan,
    held: &mut Vec<TouchscreenContact>,
    send: impl AsyncFnMut(&[TouchscreenContact]) -> Result<()>,
) -> Result<()> {
    play_from(plan, Duration::ZERO, held, send).await
}

/// Like [`play`], starting the frame clock at `offset` (used when the caller
/// already waited until the first frame before aiming the display).
pub(super) async fn play_from(
    plan: &Plan,
    offset: Duration,
    held: &mut Vec<TouchscreenContact>,
    mut send: impl AsyncFnMut(&[TouchscreenContact]) -> Result<()>,
) -> Result<()> {
    let start = tokio::time::Instant::now();
    let mut last_lifted: [Option<tokio::time::Instant>; MAX as usize] = [None; MAX as usize];
    let mut result = Ok(());
    for frame in &plan.frames {
        let mut due = start + frame.at.saturating_sub(offset);
        for c in &frame.contacts {
            if c.touching
                && !held.iter().any(|h| h.identity == c.identity)
                && let Some(lifted_at) = last_lifted[c.identity as usize]
            {
                due = due.max(lifted_at + REUSE_GAP);
            }
        }
        tokio::time::sleep_until(due).await;
        if frame.contacts.iter().any(|c| c.touching && !held.iter().any(|h| h.identity == c.identity))
            && let Err(e) = before_press()
        {
            result = Err(e);
            break;
        }
        held.clone_from(&frame.contacts);
        for c in held.iter_mut() {
            c.touching = true;
        }
        if let Err(e) = send(&frame.contacts).await {
            result = Err(e);
            break;
        }
        let sent_at = tokio::time::Instant::now();
        for c in &frame.contacts {
            if !c.touching {
                last_lifted[c.identity as usize] = Some(sent_at);
            }
        }
        held.clone_from(&frame.contacts);
        held.retain(|c| c.touching);
    }
    if !held.is_empty() {
        let lift = send(&lifted(held)).await;
        if lift.is_ok() {
            held.clear();
        }
        result = result.and(lift);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use idevice::core_device::hid::build_multitouch_report;
    use tokio::time::Instant;

    const SCREEN: Point = (400.0, 800.0);
    const CENTER: Point = (200.0, 400.0);

    fn ms(t: u64) -> Duration {
        Duration::from_millis(t)
    }

    fn stroke(points: &[(u64, f64)]) -> Stroke {
        Stroke { points: points.iter().map(|&(t, x)| (ms(t), (x, 400.0))).collect(), drag: false }
    }

    fn logical(c: &TouchscreenContact) -> Point {
        (c.x as f64 / 65535.0 * SCREEN.0, c.y as f64 / 65535.0 * SCREEN.1)
    }

    fn check_reports(p: &Plan) {
        assert!(p.frames.windows(2).all(|w| w[0].at <= w[1].at));
        assert_eq!(p.frames.last().unwrap().at, p.duration);
        let mut held = Vec::new();
        for frame in &p.frames {
            let cs = &frame.contacts;
            assert!(!cs.is_empty() && cs.len() <= MAX as usize);
            assert!(held.iter().all(|id| cs.iter().any(|c| c.identity == *id)));
            assert!(cs.iter().all(|c| c.touching || held.contains(&c.identity)));
            held = cs.iter().filter(|c| c.touching).map(|c| c.identity).collect();
            let bytes = build_multitouch_report(cs, Some(0)).unwrap();
            assert_eq!(bytes[1] as usize, cs.len());
        }
        assert!(held.is_empty());
    }

    #[test]
    fn simultaneous_taps_press_and_release_together() {
        for n in 2..=MAX {
            let p = plan(SCREEN, (0..n).map(|i| stroke(&[(35, 50.0 * i as f64)])).collect()).unwrap();
            check_reports(&p);
            assert_eq!(p.max_fingers, n as usize);
            assert_eq!(p.frames.len(), 2);
            assert_eq!((p.frames[0].at, p.duration), (ms(35), ms(85)));
            assert_eq!(p.frames[1].contacts, lifted(&p.frames[0].contacts));
        }
    }

    #[test]
    fn a_hold_survives_more_than_five_independent_taps_in_unsorted_input() {
        let mut strokes: Vec<_> = (1..=8).rev().map(|i| stroke(&[(i * 100, 350.0)])).collect();
        strokes.push(stroke(&[(0, 40.0), (900, 40.0)]));
        let p = plan(SCREEN, strokes).unwrap();
        check_reports(&p);
        assert_eq!((p.max_fingers, p.duration), (2, ms(900)));
        let mut ids = Vec::new();
        for f in &p.frames {
            assert_eq!(f.contacts[0].identity, 0);
            if let Some(tap) = f.contacts.get(1)
                && tap.touching
            {
                ids.push(tap.identity);
            }
        }
        assert_eq!(ids, [1, 2, 3, 4, 1, 2, 3, 4]);
    }

    #[test]
    fn concurrent_lifts_consume_slots_and_reuse_requires_sixteen_ms() {
        let mut strokes = vec![stroke(&[(0, 50.0)]); 5];
        for t in [0, 25, 50, 51, 65, 66] {
            strokes.push(stroke(&[(t, 300.0)]));
            let result = plan(SCREEN, strokes.clone());
            if t == 66 {
                check_reports(&result.unwrap());
            } else {
                let error = result.unwrap_err();
                assert!(error.contains(&format!("{t} ms")), "{error}");
                assert!(error.contains(if t <= 50 { "6 simultaneous" } else { "16 ms" }));
            }
            strokes.pop();
        }
        let p = plan(SCREEN, vec![stroke(&[(0, 20.0)]), stroke(&[(50, 200.0)])]).unwrap();
        check_reports(&p);
        let cs = &p.frames[1].contacts;
        assert_eq!(cs.len(), 2);
        assert!(!cs[0].touching && cs[1].touching && cs[0].identity != cs[1].identity);
    }

    #[test]
    fn coordinates_and_timestamps_are_checked_including_implicit_time() {
        for stamps in [
            vec![],
            vec![None, None],
            vec![Some(10), Some(9)],
            vec![None, Some(0)],
            vec![Some(9951)],
            vec![Some(u64::MAX)],
        ] {
            assert!(times(2, stamps.into_iter()).unwrap_err().contains("touches[2]"));
        }
        assert_eq!(times(1, [None, Some(50), Some(50)].into_iter()).unwrap(), [ms(0), ms(50), ms(50)]);
        assert!(plan(SCREEN, vec![]).is_err());
        for at in [(-1.0, 100.0), (0.0, 801.0), (f64::NAN, 0.0), (401.0, 1.0), (0.0, f64::INFINITY)] {
            let mut bad = stroke(&[(0, 50.0), (10, 60.0), (20, 70.0)]);
            bad.points[2].1 = at;
            assert!(plan(SCREEN, vec![stroke(&[(0, 0.0)]), bad]).unwrap_err().contains("touches[1].points[2]"));
        }
        for bad in
            [stroke(&[]), stroke(&[(0, 10.0), (0, 20.0)]), stroke(&[(5, 10.0), (4, 20.0)]), stroke(&[(9951, 0.0)])]
        {
            assert!(plan(SCREEN, vec![bad]).is_err());
        }
        let mut drag = stroke(&[(0, 0.0), (9881, 400.0)]);
        drag.drag = true;
        assert!(plan(SCREEN, vec![drag.clone()]).is_err());
        drag.points[1] = (ms(9880), SCREEN);
        assert_eq!(plan(SCREEN, vec![drag]).unwrap().duration, LIMIT);
    }

    #[test]
    fn only_the_final_moving_segment_eases_and_repeated_points_hold() {
        let mut drag = stroke(&[(0, 0.0), (160, 100.0), (320, 200.0), (500, 200.0)]);
        drag.drag = true;
        let p = plan(SCREEN, vec![drag, stroke(&[(225, 320.0)])]).unwrap();
        check_reports(&p);
        let x = |t| logical(&p.frames.iter().find(|f| f.at == ms(t)).unwrap().contacts[0]).0;
        assert!((x(80) - 50.0).abs() < 0.01);
        assert!((x(240) - 187.5).abs() < 0.01);
        assert_eq!(x(320), x(500));
        assert_eq!(p.duration, ms(620));
        for t in [530, 560, 590, 620] {
            assert_eq!(x(t), x(500));
        }
        let mut still = stroke(&[(0, 20.0), (500, 20.0)]);
        still.drag = true;
        assert_eq!(plan(SCREEN, vec![still]).unwrap().duration, ms(500));
    }

    #[test]
    fn tap_patterns_are_centered_scale_at_edges_and_obey_long_and_double_timing() {
        for n in 2..=MAX {
            let p = tap(SCREEN, CENTER, n, ms(750), false).unwrap();
            check_reports(&p);
            assert_eq!((p.max_fingers, p.duration), (n as usize, ms(750)));
            let coords: Vec<_> = p.frames[0].contacts.iter().map(logical).collect();
            let mean = coords.iter().fold((0.0, 0.0), |(x, y), (a, b)| (x + a / n as f64, y + b / n as f64));
            assert!((mean.0 - CENTER.0).hypot(mean.1 - CENTER.1) < 0.02);
            let distance = |a: Point, b: Point| (a.0 - b.0).hypot(a.1 - b.1);
            assert!((distance(coords[0], coords[1]) - SPACING).abs() < 0.02);
            let p = tap(SCREEN, (22.0, 120.0), n, ms(50), true).unwrap();
            check_reports(&p);
            assert_eq!(p.frames.iter().map(|f| f.at).collect::<Vec<_>>(), [ms(0), ms(50), ms(130), ms(180)]);
            let cs = &p.frames[0].contacts;
            assert_eq!(cs, &p.frames[2].contacts);
            assert!(distance(logical(&cs[0]), logical(&cs[1])) < SPACING);
            assert!(cs.iter().all(|c| logical(c).0 >= MARGIN - 0.01));
            assert!(tap(SCREEN, (9.0, 120.0), n, ms(50), false).is_err());
        }
    }

    #[test]
    fn parallel_swipes_fit_both_endpoints_and_follow_the_motion() {
        for n in 2..=MAX {
            for motion in [Motion::Flick, Motion::Place] {
                let p = swipe(SCREEN, (100.0, 500.0), (300.0, 300.0), n, ms(320), motion).unwrap();
                check_reports(&p);
                let place = motion == Motion::Place;
                assert_eq!(p.duration, ms(if place { 440 } else { 320 }));
                let end = &p.frames.last().unwrap().contacts;
                for (i, c) in p.frames[0].contacts.iter().enumerate() {
                    let (x, y) = logical(c);
                    assert!(((x - 100.0) - (y - 500.0)).abs() < 0.02);
                    let mid = logical(&p.frames[10].contacts[i]);
                    assert!((mid.0 - x - if place { 175.0 } else { 100.0 }).abs() < 0.02);
                    assert!((logical(&end[i]).1 - y + 200.0).abs() < 0.02);
                }
                assert_eq!(p.frames.iter().filter(|f| f.at > ms(320)).count(), if place { 5 } else { 0 });
            }
        }
        let p = swipe(SCREEN, (30.0, 600.0), (30.0, 100.0), 5, ms(250), Motion::Flick).unwrap();
        assert!((logical(&p.frames[0].contacts[0]).0 - MARGIN).abs() < 0.01);
        assert!(swipe(SCREEN, (9.0, 600.0), (9.0, 100.0), 5, ms(250), Motion::Place).is_err());
        assert!(swipe(SCREEN, CENTER, CENTER, 3, ms(250), Motion::Place).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn failed_mixed_report_lifts_old_and_new_contacts_and_keeps_them_on_cleanup_failure() {
        let p = plan(SCREEN, vec![stroke(&[(0, 50.0)]), stroke(&[(50, 250.0)])]).unwrap();
        for cleanup_fails in [false, true] {
            let mut held = Vec::new();
            let mut sent = Vec::new();
            let err = play(&p, &mut held, async |cs: &[TouchscreenContact]| {
                sent.push(cs.to_vec());
                if sent.len() == 2 {
                    anyhow::bail!("mixed");
                }
                if sent.len() == 3 && cleanup_fails {
                    anyhow::bail!("cleanup");
                }
                Ok(())
            })
            .await
            .unwrap_err();
            assert_eq!(err.to_string(), "mixed");
            assert_eq!(sent[2], lifted(&sent[1]));
            assert_eq!(held.len(), if cleanup_fails { 2 } else { 0 });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn disconnect_before_a_new_press_lifts_the_hold_without_starting_the_tap() {
        let p = plan(SCREEN, vec![stroke(&[(20, 40.0), (800, 40.0)]), stroke(&[(100, 250.0)])]).unwrap();
        let (client, socket) = tokio::io::duplex(64);
        let mut client = Some(client);
        let mut held = Vec::new();
        let mut sent = Vec::new();
        let start = Instant::now();
        let (result, left) = crate::ipc::with_client(
            socket,
            play(&p, &mut held, async |cs: &[TouchscreenContact]| {
                sent.push((start.elapsed(), cs.to_vec()));
                drop(client.take());
                Ok(())
            }),
        )
        .await;
        assert!(left && result.is_err() && held.is_empty());
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0, ms(20));
        assert_eq!(sent[1].1, lifted(&sent[0].1));
        assert_eq!(sent[1].1.len(), 1);
    }

    #[test]
    fn same_time_moves_keep_the_first_down_and_last_lift_in_order() {
        let p = plan(SCREEN, vec![stroke(&[(0, 10.0), (0, 20.0), (80, 30.0), (80, 40.0)]), stroke(&[(30, 100.0)])])
            .unwrap();
        check_reports(&p);
        let xs: Vec<_> = p
            .frames
            .iter()
            .filter(|f| f.at == ms(0) || f.at == ms(80))
            .map(|f| logical(&f.contacts[0]).0.round() as u32)
            .collect();
        assert_eq!(xs, [10, 20, 30, 40, 40]);
        let e = plan(SCREEN, vec![stroke(&[(10, 50.0)]); 8]).unwrap_err();
        assert!(e.contains("10 ms: 8 simultaneous"), "{e}");
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_during_a_send_preserves_every_possible_contact_for_close() {
        let p = tap(SCREEN, CENTER, 5, ms(50), false).unwrap();
        let mut held = Vec::new();
        let send = async |_: &[TouchscreenContact]| -> Result<()> { std::future::pending().await };
        let result = tokio::time::timeout(ms(100), play(&p, &mut held, send)).await;
        assert!(result.is_err());
        assert_eq!(held, p.frames[0].contacts);
        assert_eq!(lifted(&held), p.frames[1].contacts);
    }

    #[tokio::test(start_paused = true)]
    async fn reuse_cooldown_is_enforced_after_a_stalled_send() {
        let mut strokes: Vec<_> = (0..5).map(|i| stroke(&[(0, 40.0 + i as f64 * 60.0)])).collect();
        strokes.extend((0..5).map(|i| stroke(&[(66, 40.0 + i as f64 * 60.0)])));
        let p = plan(SCREEN, strokes).unwrap();
        let mut held = Vec::new();
        let mut times = Vec::new();
        let start = Instant::now();
        play(&p, &mut held, async |_: &[TouchscreenContact]| {
            if times.is_empty() {
                tokio::time::sleep(ms(70)).await;
            }
            times.push(start.elapsed());
            Ok(())
        })
        .await
        .unwrap();
        // Frame 0 stalled 70 ms, so frame 1 (lift, planned at 50 ms) fires at 70 ms.
        // Frame 2 (reuse, planned at 66 ms) must still wait REUSE_GAP (16 ms) after frame 1.
        assert_eq!(times.len(), 4);
        assert!(times[2] >= times[1] + REUSE_GAP, "{times:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn play_from_starts_immediately_and_preserves_relative_frame_spacing() {
        let p = plan(SCREEN, vec![stroke(&[(500, 100.0)])]).unwrap();
        let mut held = Vec::new();
        let mut times = Vec::new();
        let start = Instant::now();
        play_from(&p, ms(500), &mut held, async |_: &[TouchscreenContact]| {
            times.push(start.elapsed());
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(times, [Duration::ZERO, ms(50)]);
    }
}

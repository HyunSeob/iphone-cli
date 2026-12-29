//! The commands themselves, shared by the CLI, the MCP server, `batch` and
//! scripts. Each takes JSON arguments and returns the fields of its result.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::{
    ax::{
        attrs,
        dump::ObjKey,
        request::Action,
        tree::{BuildOptions, Element, ElementSignature, Rect, Screen},
    },
    device::{
        ax::trace,
        display::{Canvas, Space},
        input::Motion,
        multitouch, pinch,
        session::{Fresh, Gesture, Session, reuse},
    },
    fields,
    i18n::t,
    reply::{Fail, Res},
    selector::Selector,
};

/// How long after an input to ask for the new screen. Measured on iOS 27: a
/// request made while a navigation animation still runs comes back about
/// 0.4 s later than one made just after it (2026-11-10, 14 taps).
pub const AFTER_TAP: Duration = Duration::from_millis(480);
/// A drag that ends with the finger at rest only leaves a short bounce.
pub const AFTER_DRAG: Duration = Duration::from_millis(300);
pub const AFTER_LAUNCH: Duration = Duration::from_millis(600);
pub const AFTER_PASTE: Duration = Duration::from_millis(200);
/// How long a tap waits for the screen to start changing. A picker that
/// another part of the app puts up came about 1.5 s after the tap
/// (2026-11-12, 당근 '이미지 추가').
pub const CHANGE_WAIT: Duration = Duration::from_millis(2500);
/// How long after the tap a changed screen may take to hold still.
pub const SETTLE_WAIT: Duration = Duration::from_secs(5);
/// A reading up to this old is used for a tap once the phone confirms, by a
/// few quick questions, that the screen is still as read. Older ones are read
/// again in full.
const CONFIRMED_REUSE: Duration = Duration::from_secs(10);
/// How long a pasted text may take to show in its field.
const PASTE_SHOWS: Duration = Duration::from_millis(1500);
/// How long to wait for the answer to one quick question.
const ASK_WAIT: Duration = Duration::from_millis(1000);
/// An unasked dump this recently before an input means the app is one that
/// triggers them; its readings are then double-checked.
const UNASKED_MEMORY: Duration = Duration::from_secs(5);
/// The result's note for an input sent while the screen could not be read.
const UNREAD_NOTE: &str =
    "the screen could not be read; sent on the last known screen size, not verified";

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReadArgs {
    /// Only the foreground application's elements.
    pub app: bool,
    /// Include elements outside the screen.
    pub all: bool,
    /// Wait for the second pass so identifiers are present.
    pub full: bool,
    /// Attach every numbered attribute.
    pub raw: bool,
    /// Accept a cached reading up to this old instead of asking the phone.
    pub max_age_ms: Option<u64>,
    pub request_id: Option<String>,
    pub reask: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindArgs {
    pub selector: Value,
    #[serde(default)]
    pub all: bool,
}

// Serde normally maps both a missing option and an explicit null to None.
// A null selector must never disable a check or select the touch path.
fn provided_selector<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    let value = Value::deserialize(d)?;
    if value.is_null() {
        return Err(serde::de::Error::custom("expected a selector, got null"));
    }
    Ok(Some(value))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TapArgs {
    pub fingers: Option<u8>,
    /// A selector (string or object), `"x,y"`, or `{x, y}`.
    pub target: Value,
    pub long_ms: Option<u64>,
    pub double: bool,
    /// Read the screen once right after the tap instead of waiting for it to
    /// change and hold still.
    pub no_wait: bool,
    /// Require a selector on the screen returned after this tap.
    #[serde(deserialize_with = "provided_selector")]
    pub expect: Option<Value>,
    pub ax: bool,
}

impl TapArgs {
    pub(crate) fn validate(&self) -> Res<()> {
        let n = multitouch::fingers(self.fingers.unwrap_or(1), 1).map_err(Fail::invalid)?;
        if self.ax && n > 1 {
            return Err(Fail::invalid("ax cannot be combined with multiple fingers"));
        }
        if self.double && self.long_ms.is_some() {
            return Err(Fail::invalid("--double and --long cannot be combined"));
        }
        if let Some(ms) = self.long_ms && !(1..=60_000).contains(&ms) {
            return Err(Fail::invalid("--long must be 1..60000 ms"));
        }
        Ok(())
    }

    fn gesture(&self, on: Canvas, at: (f64, f64)) -> Res<Gesture> {
        let hold = Duration::from_millis(self.long_ms.unwrap_or(50));
        let n = self.fingers.unwrap_or(1);
        Ok(if n > 1 {
            let plan = multitouch::tap(on.size, at, n, hold, self.double).map_err(Fail::invalid)?;
            Gesture::MultiTouch { on, plan }
        } else if self.double {
            Gesture::DoubleTap { on, at }
        } else {
            Gesture::Tap { on, at, hold }
        })
    }

    fn expectation(&self) -> Res<Option<Selector>> {
        if self.no_wait && self.expect.is_some() {
            return Err(Fail::invalid("expect cannot be combined with no_wait"));
        }
        self.expect.as_ref().map(Selector::from_value).transpose()
            .map_err(|e| Fail::invalid(format!("invalid expect selector: {e}")))
    }
}

fn tap_hint() -> &'static str {
    t(
        "탭은 이미 보냈습니다. 자동으로 다시 누르지 말고 화면에서 결과를 확인하세요.",
        "The tap was sent. Check the result on screen before taking another action. Do not automatically retry.",
    )
}

fn ax_action_key(screen: &Screen, el: &Element) -> Res<ObjKey> {
    if !screen.in_front_app(el) || !el.on_screen || el.role == "application" {
        return Err(Fail::not_sent("ax_invalid_target", "choose a visible element of the foreground app"));
    }
    if !el.enabled {
        return Err(Fail::not_sent("disabled", "the accessibility element is disabled"));
    }
    // Keep the same visibility and overlap checks as an ordinary tap.
    tap_point(el, screen)?;
    el.key.ok_or_else(|| Fail::not_sent("ax_invalid_target", "the element has no accessibility object"))
}

/// The tree may change for unrelated reasons while the tapped tab stays
/// unselected. Only compare a tab we can still identify after the tap.
fn tab_selection(target: Option<&Element>, after: &Screen) -> Option<bool> {
    let tab = target.filter(|e| e.role == "tab" && !e.selected)?;
    let now = after.by_id(&tab.id)?;
    (now.role == "tab" && now.label == tab.label).then_some(now.selected)
}

fn tap_warning(code: &str, message: &str) -> Value {
    json!({ "code": code, "message": message, "hint": tap_hint() })
}

fn tap_result(
    mut out: crate::reply::Fields,
    target: Option<&Element>,
    after: Option<&Screen>,
    expect: Option<&Selector>,
    no_wait: bool,
) -> Res {
    let selected = after.and_then(|s| tab_selection(target, s));
    if selected == Some(true) {
        // Selection is not part of the general screen signature.
        out.insert("screen_changed".into(), json!(true));
    }
    if let Some(expected) = expect {
        let matched = after.is_some_and(|s| !expected.find_targets(s).is_empty());
        out.insert("expect_met".into(), json!(matched));
        if !matched {
            let mut fail = Fail::unknown(
                "tap_expectation_unmet",
                format!("could not confirm {} after the tap", expected.describe()),
            ).hint(tap_hint());
            fail.extra = out;
            return Err(fail);
        }
    } else if after.is_none() {
        out.insert("warning".into(), tap_warning("tap_unreadable", "no screen reading was available after the tap"));
    } else if !no_wait && !out.contains_key("app_changed") {
        if selected == Some(false) {
            out.insert("warning".into(), tap_warning("tab_not_selected", "the tapped tab is still unselected"));
        } else if out["screen_changed"] == false {
            out.insert("warning".into(), tap_warning("screen_unchanged", "no change was observed in the accessibility tree after the tap"));
        }
    }
    Ok(out)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SwipeArgs {
    pub fingers: Option<u8>,
    pub direction: Option<String>,
    pub from: Option<[f64; 2]>,
    pub to: Option<[f64; 2]>,
    pub duration_ms: Option<u64>,
    /// Slow to a stop before lifting (a drag) instead of flicking.
    pub drag: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PinchArgs {
    pub fingers: Option<u8>,
    /// `in` (scale 0.5) or `out` (scale 2); not with `scale`.
    pub direction: Option<String>,
    /// End span over start span, 0.25..4.
    pub scale: Option<f64>,
    /// Degrees, positive clockwise, -180..180.
    pub rotate: Option<f64>,
    /// Where the fingers meet: a selector, `"x,y"`, or `{x, y}`. Default: the
    /// middle of the screen.
    pub at: Value,
    pub duration_ms: Option<u64>,
}

impl PinchArgs {
    /// The `(scale, rotate)` these arguments ask for.
    fn motion(&self) -> Res<(f64, f64)> {
        let scale = match (self.direction.as_deref(), self.scale) {
            (Some(_), Some(_)) => return Err(Fail::invalid("a direction and a scale cannot be combined")),
            (Some("in"), None) => 0.5,
            (Some("out"), None) => 2.0,
            (Some(other), None) => {
                return Err(Fail::invalid(format!("unknown direction `{other}` (in, out)")));
            }
            (None, scale) => scale.unwrap_or(1.0),
        };
        let rotate = self.rotate.unwrap_or(0.0);
        pinch::check_motion(scale, rotate).map_err(Fail::invalid)?;
        Ok((scale, rotate))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultitouchArgs {
    pub touches: Vec<TouchStroke>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TouchStroke {
    pub points: Vec<TouchWaypoint>,
    #[serde(default)]
    pub drag: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TouchWaypoint {
    pub at: Value,
    pub ms: Option<u64>,
}

fn point_error(mut fail: Fail, (i, j): (usize, usize)) -> Fail {
    fail.message = format!("touches[{i}].points[{j}]: {}", fail.message);
    fail
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScrollArgs {
    pub direction: String,
    pub until: Option<Value>,
    pub max: Option<u32>,
    #[serde(deserialize_with = "provided_selector")]
    pub ax_at: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TypeArgs {
    pub text: String,
    pub clear: bool,
    pub submit: bool,
}

/// Observations before Return. Reading a value is distinct from seeing it
/// change, and neither proves that it equals the caller's intended text.
struct TypeObservation {
    before: Option<String>,
    value: Option<String>,
    changed: Option<bool>,
    warning: Option<Value>,
}

impl TypeObservation {
    fn new(args: &TypeArgs, before: Option<String>, value: Option<String>) -> Self {
        let changed = before.as_ref().zip(value.as_ref()).map(|(a, b)| a != b);
        let retry_hint = t(
            "입력이 반영되었을 수 있습니다. 자동으로 재입력하지 말고 `iph read`나 스크린샷으로 확인하세요.",
            "Input may have taken effect. Do not automatically retype; check with `iph read` or a screenshot.",
        );
        let warning = if value.is_none() {
            Some(json!({
                "code": "value_unreadable",
                "message": "the input was sent but the field's value could not be read afterwards",
                "hint": retry_hint,
            }))
        } else if args.text.is_empty() && value.as_deref() == Some("") {
            // Clearing an already empty field is an observable no-op.
            None
        } else if args.text.is_empty() {
            Some(json!({
                "code": "clear_not_observed",
                "message": "the clear input was sent but the field still shows a nonempty value",
                "hint": retry_hint,
            }))
        } else if changed == Some(false) {
            Some(json!({
                "code": "value_unchanged",
                "message": "the field's value is unchanged; the paste may not have taken effect (identical replacement, masking or app behavior can also cause this)",
                "hint": t(
                    "자동으로 재입력하지 말고 `iph read`나 스크린샷으로 확인하세요. 붙여넣기가 막혔을 수도 있습니다: 설정 → 앱 → 해당 앱 → 다른 앱에서 붙여넣기 → 허용. 값이 같다는 사실만으로 권한 거부를 확정할 수는 없습니다.",
                    "Do not automatically retype; check with `iph read` or a screenshot. Pasting may be blocked: Settings → Apps → this app → Paste from Other Apps → Allow. An unchanged value alone does not prove permission was denied.",
                ),
            }))
        } else if value.as_deref() == Some("") {
            Some(json!({
                "code": "value_empty",
                "message": "the input was sent but the field shows an empty value; the app may have cleared it",
                "hint": retry_hint,
            }))
        } else if changed.is_none() {
            Some(json!({
                "code": "value_change_unknown",
                "message": "the field's value was read afterwards, but its previous value was unavailable for comparison",
                "hint": retry_hint,
            }))
        } else {
            None
        };
        Self {
            before,
            value,
            changed,
            warning,
        }
    }

    fn can_submit(&self) -> bool {
        self.warning.is_none()
    }

    fn result(
        self,
        args: &TypeArgs,
        field: &Element,
        restored: bool,
        submitted: Option<bool>,
        screen_changed: Option<bool>,
        submit_error: Option<String>,
    ) -> Res {
        let blocked_submit = args.submit && !self.can_submit();
        let mut out = fields! {
            "sent": true,
            "verified": self.value.is_some(),
            "value_before": self.before,
            "value": self.value,
            "value_changed": self.changed,
            "field": brief(field),
            "submit_sent": submitted,
            "clipboard_restored": restored,
            "screen_changed": screen_changed,
        };
        if let Some(warning) = self.warning {
            out.insert("warning".into(), warning);
        }
        let fail = if let Some(e) = submit_error {
            Some(Fail::unknown("input_failed", e))
        } else if blocked_submit {
            Some(Fail::unknown(
                "type_not_verified",
                "the input was sent, but its effect is uncertain; Return was not sent",
            ))
        } else {
            None
        };
        if let Some(mut fail) = fail {
            fail.hint = Some(t(
                "입력은 이미 나갔습니다. 자동으로 재입력하거나 제출하지 말고 `iph read`나 스크린샷으로 먼저 확인하세요.",
                "Input has already been sent. Do not automatically retype or submit; check with `iph read` or a screenshot first.",
            ).into());
            fail.extra = out;
            Err(fail)
        } else {
            Ok(out)
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyArgs {
    pub key: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ButtonArgs {
    pub button: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchArgs {
    pub app: String,
    /// Quit the app first, so it starts from its first screen.
    #[serde(default)]
    pub restart: bool,
    /// Passed to the app's process, as after `--` in `devicectl device process launch`.
    #[serde(default)]
    pub arguments: Vec<String>,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
}

impl LaunchArgs {
    pub fn validate(&self) -> Res<()> {
        for key in self.environment.keys() {
            if key.is_empty() || key.contains('=') {
                return Err(Fail::invalid(format!(
                    "environment names must be non-empty and contain no `=`: \"{key}\""
                )));
            }
        }
        Ok(())
    }

    /// Arguments and environment only reach a process that starts now.
    pub fn has_launch_options(&self) -> bool {
        !self.arguments.is_empty() || !self.environment.is_empty()
    }

    pub fn kill_existing(&self) -> bool {
        self.restart || self.has_launch_options()
    }

    fn environment_dictionary(&self) -> Option<plist::Dictionary> {
        (!self.environment.is_empty()).then(|| {
            self.environment
                .iter()
                .map(|(k, v)| (k.clone(), plist::Value::String(v.clone())))
                .collect()
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenshotArgs {
    pub path: String,
}

pub fn parse_args<T: for<'de> Deserialize<'de>>(args: &Value) -> Res<T> {
    let v = if args.is_null() { json!({}) } else { args.clone() };
    serde_json::from_value(v).map_err(|e| Fail::invalid(e.to_string()))
}

pub fn brief(el: &Element) -> Value {
    let mut v = json!({ "id": el.id, "role": el.role });
    if let Some(l) = &el.label {
        v["label"] = json!(l);
    }
    if let Some(val) = &el.value {
        v["value"] = json!(val);
    }
    if let Some(i) = &el.identifier {
        v["identifier"] = json!(i);
    }
    if let Some(f) = &el.frame {
        v["frame"] = json!(f);
    }
    v
}

pub enum Target {
    Selector(Selector),
    Point(f64, f64),
}

/// Where to touch for one target: `at`, a point on `on`, and the element there.
struct Spot {
    at: (f64, f64),
    on: Canvas,
    element: Option<Element>,
}

impl Spot {
    fn resolve(target: &Target, screen: &Screen) -> Res<Self> {
        match target {
            Target::Selector(sel) => {
                let el = resolve_one(sel, screen)?;
                let at = tap_point(el, screen)?;
                Ok(Self { at, on: screen.canvas(screen.space_of(el)), element: Some(el.clone()) })
            }
            Target::Point(x, y) => {
                let on = screen.canvas(screen.point_space());
                let (w, h) = on.size;
                if !(0.0..=w).contains(x) || !(0.0..=h).contains(y) {
                    return Err(Fail::invalid(format!("point {x},{y} is outside the {w}x{h} screen")));
                }
                Ok(Self { at: (*x, *y), on, element: screen.element_at(*x, *y).cloned() })
            }
        }
    }
}

/// The reading failed because the phone's accessibility daemon gave none on a
/// phone not known to be locked (`Session::unread_screen`).
fn daemon_silent(read_failed: &Fail) -> bool {
    let locked = read_failed.extra.get("phone_locked").and_then(Value::as_bool) == Some(true);
    read_failed.code == "ax_timeout" && !locked
}

/// What a reading says when it was taken without knowing which display of the
/// phone is in use.
fn display_warning(why: &str) -> Value {
    json!({
        "code": "display_unknown",
        "message": format!("the display in use could not be told ({why}); the screen size may be that of the other display"),
        "hint": t(
            "폰을 접거나 펴는 중이면 잠시 뒤 `iph read`로 다시 읽으세요. 제스처는 보내기 전에 화면을 다시 확인하며, 이 읽기의 좌표는 화면을 다시 읽기 전까지 보내지 않습니다.",
            "If the phone is folding or unfolding, wait a moment and read again with `iph read`. Gestures check the display again before they are sent, and points from this reading are not sent until the screen is read again.",
        ),
    })
}

/// How long `read` keeps looking when the app in front shows nothing but
/// itself. A web view fills its elements in from its own web process and may
/// not have them yet right after it appears. (The empty 손택스 screen of
/// 2026-12-11 was not that: `--app` dropped the web process's elements by
/// pid. That a second look helps is not yet seen on a phone.)
const EMPTY_APP_WAIT: Duration = Duration::from_secs(3);
/// The pause between those readings.
const EMPTY_APP_PAUSE: Duration = Duration::from_millis(500);

/// Whether the app in front came with no element but the application itself.
/// System screens (no app name) are left alone.
fn front_app_empty(screen: &Screen) -> bool {
    let Some(front) = screen.apps.first() else {
        return false;
    };
    front.name.is_some()
        && !screen
            .elements
            .iter()
            .any(|e| e.role != "application" && screen.in_front_app(e))
}

/// What a reading says when the app in front still shows nothing but itself.
fn empty_app_warning(waited: Duration) -> Value {
    json!({
        "code": "no_elements",
        "message": if waited.is_zero() {
            "the requested first pass showed only the application element".to_owned()
        } else {
            format!("the app in front showed no elements besides itself, also after {:.1} s of reading again", waited.as_secs_f64())
        },
        "hint": t(
            "웹뷰가 아직 내용을 채우는 중이거나, 화면이 그림·canvas라 접근성 정보가 없을 수 있습니다. 잠시 뒤 `iph read`로 다시 읽고, 그래도 비면 `iph screenshot`으로 보고 좌표로 누르세요.",
            "A web view may still be filling in its content, or the screen is a picture or canvas without accessibility information. Read again with `iph read` in a moment; if it stays empty, look with `iph screenshot` and tap by point.",
        ),
    })
}

pub fn parse_target(v: &Value) -> Res<Target> {
    if let Some(obj) = v.as_object()
        && let (Some(x), Some(y)) = (
            obj.get("x").and_then(|n| n.as_f64()),
            obj.get("y").and_then(|n| n.as_f64()),
        )
            && obj.len() == 2 {
                return Ok(Target::Point(x, y));
            }
    if let Some(s) = v.as_str() {
        let parts: Vec<&str> = s.split(',').map(|p| p.trim()).collect();
        if parts.len() == 2
            && let (Ok(x), Ok(y)) = (parts[0].parse::<f64>(), parts[1].parse::<f64>()) {
                return Ok(Target::Point(x, y));
            }
    }
    Selector::from_value(v)
        .map(Target::Selector)
        .map_err(|e| Fail::invalid(e.to_string()))
}

/// The single element a selector names, or an error that lists what matched.
pub fn resolve_one<'a>(sel: &Selector, screen: &'a Screen) -> Res<&'a Element> {
    let matches = sel.find_targets(screen);
    match matches.len() {
        1 => Ok(matches[0]),
        0 => Err(Fail::not_sent(
            "not_found",
            format!("no element matches {}", sel.describe()),
        )
        .hint(t(
            "`iph read`로 현재 화면의 이름표를 확인하세요. 화면 밖에 있다면 `iph scroll down --until …`을 쓰세요.",
            "Check the labels on screen with `iph read`. If it is off screen, use `iph scroll down --until …`.",
        ))
        .with("selector", sel.describe())
        .with("screen_summary", screen.summary(12))),
        n => Err(Fail::not_sent(
            "ambiguous_selector",
            format!("{n} elements match {}", sel.describe()),
        )
        .hint(t(
            "role= 또는 within=으로 좁히거나 후보 순서대로 index=0, index=1 등을 지정하세요.",
            "Narrow with role= or within=, or use index=0 for the first candidate, index=1 for the second, and so on.",
        ))
        .with("selector", sel.describe())
        .with(
            "candidates",
            Value::Array(matches.iter().take(10).map(|e| brief(e)).collect()),
        )),
    }
}

/// A point inside the visible part of `el` that no other element covers, in
/// the space of `el`'s frame.
fn tap_point(el: &Element, screen: &Screen) -> Res<(f64, f64)> {
    let frame = el.frame.ok_or_else(|| {
        Fail::not_sent("no_frame", "the element has no position on screen").with("element", brief(el))
    })?;
    let space = screen.space_of(el);
    let (w, h) = screen.size(space);
    let bounds = Rect { x: 0.0, y: 0.0, w, h };
    let visible = frame.intersection(&bounds).ok_or_else(|| {
        Fail::not_sent("off_screen", "the element is outside the screen")
            .hint(t(
                "`iph scroll down --until …`으로 화면 안으로 가져오세요.",
                "Bring it on screen with `iph scroll down --until …`.",
            ))
            .with("element", brief(el))
    })?;
    // Frames of the system's surfaces and of apps compare on the panel.
    let frame = screen.panel_frame(el).unwrap_or(frame);
    let covered = |x: f64, y: f64| -> Option<&Element> {
        let hit = screen.element_in(space, x, y)?;
        if hit.id == el.id {
            return None;
        }
        // A child of the target (a label inside a row) is fine; an element
        // that merely overlaps it (a toolbar over a list) is not.
        let hit_frame = screen.panel_frame(hit);
        let inside = hit_frame.is_some_and(|h| {
            h.x >= frame.x - 1.0
                && h.y >= frame.y - 1.0
                && h.x + h.w <= frame.x + frame.w + 1.0
                && h.y + h.h <= frame.y + frame.h + 1.0
        });
        let encloses = hit_frame.is_some_and(|h| {
            frame.x >= h.x - 1.0
                && frame.y >= h.y - 1.0
                && frame.x + frame.w <= h.x + h.w + 1.0
                && frame.y + frame.h <= h.y + h.h + 1.0
        });
        (!inside && !encloses).then_some(hit)
    };
    let candidates = [(0.5, 0.5), (0.5, 0.25), (0.5, 0.75), (0.25, 0.5), (0.75, 0.5)];
    let mut blocker = None;
    for (fx, fy) in candidates {
        let (x, y) = (visible.x + visible.w * fx, visible.y + visible.h * fy);
        match covered(x, y) {
            None => return Ok((x, y)),
            Some(b) => blocker = blocker.or(Some(b)),
        }
    }
    Err(Fail::not_sent("covered", "another element covers the target")
        .hint(t(
            "스크롤해서 가리는 요소(도구 막대 등) 밖으로 옮긴 뒤 다시 시도하세요.",
            "Scroll so the target is clear of the covering element (a toolbar, for example) and try again.",
        ))
        .with("element", brief(el))
        .with("covered_by", blocker.map(brief).unwrap_or(Value::Null)))
}

fn nfc(s: &str) -> String {
    s.nfc().collect()
}

/// The app now in front, when it is not the one that was in front before.
fn app_changed(before: &Screen, after: &Screen) -> Option<Value> {
    let was: Vec<i64> = before.apps.iter().map(|a| a.pid).collect();
    let now = after.apps.first()?;
    (!was.contains(&now.pid)).then(|| json!({ "name": now.name, "pid": now.pid }))
}

/// Something with a dot and no spaces is a bundle id; anything else is a name.
fn is_bundle_id(app: &str) -> bool {
    app.contains('.') && !app.contains(' ')
}

/// The bundle id `app` names, looked up by name in `apps` unless it is one already.
pub(crate) fn bundle_id_in(apps: &[idevice::core_device::AppListEntry], app: &str) -> Res<String> {
    if is_bundle_id(app) {
        return Ok(app.to_string());
    }
    let want = nfc(app).to_lowercase();
    let hits: Vec<&idevice::core_device::AppListEntry> = apps
        .iter()
        .filter(|a| nfc(&a.name).to_lowercase() == want)
        .collect();
    match hits.len() {
        1 => Ok(hits[0].bundle_identifier.clone()),
        0 => Err(Fail::not_sent("app_not_found", format!("no installed app is named \"{app}\""))
            .hint(t(
                "`iph apps`로 이름과 bundle id를 확인하세요.",
                "See names and bundle ids with `iph apps`.",
            ))),
        _ => Err(Fail::not_sent(
            "ambiguous_app",
            format!("{} apps are named \"{app}\"", hits.len()),
        )
        .with(
            "candidates",
            Value::Array(hits.iter().map(|a| json!(a.bundle_identifier)).collect()),
        )),
    }
}

impl Session {
    fn build_opts(all: bool, raw: bool) -> BuildOptions {
        BuildOptions { include_offscreen: all, raw }
    }

    // A top-level read can return a ticket. Each call waits for the same
    // first pass until it arrives or this caller's waiting period ends.
    pub(crate) async fn standalone_read(&mut self, mut args: ReadArgs) -> Res {
        if let Some(key) = &args.request_id
            && let Some((id, original)) = &self.pending_read
            && key == id
        {
            args.app |= original.app;
            args.all |= original.all;
            args.full |= original.full;
            args.raw |= original.raw;
        }
        match self.cmd_read(args.clone()).await {
            Err(f) if f.code == "ax_timeout" && f.extra.get("ax_pending") == Some(&Value::Bool(true)) => {
                let Some(id) = f.extra.get("request_id").and_then(Value::as_str) else { return Err(f) };
                self.pending_read = Some((id.to_owned(), args));
                let mut out = f.extra;
                out.remove("ax_pending");
                out.insert("state".into(), json!("pending"));
                out.insert("outcome".into(), json!(crate::reply::Outcome::Pending));
                out.insert("hint".into(), json!(f.hint));
                let mut actions = vec!["check_request", "screenshot"];
                if matches!(out.get("ax_state").and_then(Value::as_str), Some("additional_only" | "unparsed")) {
                    actions.push("reask");
                }
                out.insert("suggested_actions".into(), json!(actions));
                Ok(out)
            }
            result => result,
        }
    }

    pub async fn cmd_read(&mut self, args: ReadArgs) -> Res {
        if args.request_id.is_some() && (args.reask || args.max_age_ms.is_some())
            || args.reask && args.max_age_ms.is_some()
        {
            return Err(Fail::invalid("request_id, reask and max_age_ms are mutually exclusive"));
        }
        let resume = args.request_id.as_deref().map(uuid::Uuid::parse_str).transpose()
            .map_err(|_| Fail::invalid("request_id must be a UUID"))?;
        if args.reask {
            self.retire_pending_ax();
        }
        let fresh = match args.max_age_ms {
            Some(ms) => Fresh::MaxAge(Duration::from_millis(ms)),
            None => Fresh::Force,
        };
        let full = args.full || args.raw;
        let opts = Self::build_opts(args.all, args.raw);
        let (mut seq, mut screen) = self.screen_for(fresh, full, opts, resume).await?;
        let started = Instant::now();
        while resume.is_none() && front_app_empty(&screen) {
            // A reading that does not come back within the time left, or
            // fails, leaves the one in hand as the answer. Cancelling the
            // waiter leaves an outstanding request available to later reads.
            let left = EMPTY_APP_WAIT.saturating_sub(started.elapsed() + EMPTY_APP_PAUSE);
            if left.is_zero() {
                break;
            }
            trace(|| "read: the app in front shows nothing but itself, reading again".to_string());
            tokio::time::sleep(EMPTY_APP_PAUSE).await;
            match tokio::time::timeout(left, self.screen(Fresh::Force, full, opts)).await {
                Ok(Ok(next)) => (seq, screen) = next,
                Ok(Err(e)) => {
                    trace(|| format!("read: reading again failed ({}), keeping the first", e.code));
                    break;
                }
                Err(_) => break,
            }
        }
        let still_empty = front_app_empty(&screen).then(|| if resume.is_some() { Duration::ZERO } else { started.elapsed() });
        if args.app {
            screen.retain_front_app();
        }
        Box::pin(self.fill_bundle_ids(&mut screen.apps)).await;
        let has_ids = screen.elements.iter().any(|e| e.identifier.is_some());
        let mut out = fields! {
            "screen": {"width": screen.width, "height": screen.height},
            "apps": screen.apps,
            "count": screen.elements.len(),
            "pass": if args.full || args.raw || has_ids { "full" } else { "initial" },
            "seq": seq,
            "elements": screen.elements,
        };
        if resume.is_some()
            && let Some((age, newer)) = self.ax.as_ref().and_then(|ax| ax.reply_freshness(seq))
        {
            out.insert("age_ms".into(), json!(age.as_millis() as u64));
            out.insert("superseded".into(), json!(newer));
            if newer {
                out.insert("hint".into(), json!(t("더 최근 화면이 도착했습니다. 입력 전에 다시 읽으세요.", "A newer screen arrived. Read again before acting.")));
            }
        }
        if let Some(why) = &screen.display_unknown {
            out.insert("warning".into(), display_warning(why));
        } else if let Some(waited) = still_empty {
            out.insert("warning".into(), empty_app_warning(waited));
        }
        Ok(out)
    }

    pub async fn cmd_find(&mut self, args: FindArgs) -> Res {
        let sel = Selector::from_value(&args.selector).map_err(|e| Fail::invalid(e.to_string()))?;
        let (_, screen) = self
            .screen(Fresh::Force, sel.needs_identifier(), Self::build_opts(args.all, false))
            .await?;
        let matches = sel.find(&screen);
        let mut out = fields! {
            "selector": sel.describe(),
            "count": matches.len(),
            "elements": matches.iter().map(|e| (*e).clone()).collect::<Vec<_>>(),
        };
        if sel.needs_identifier() && screen.elements.iter().all(|e| e.identifier.is_none()) {
            out.insert(
                "note".into(),
                json!("this reading came without identifiers, so id= could not match; try again"),
            );
        }
        Ok(out)
    }

    /// Read the screen after an input that began at `since`: wait `delay` for
    /// the screen to react, then ask the phone for a new dump.
    ///
    /// Some apps make the phone send dumps unasked while they change
    /// (Calculator on every key). Such a dump shows the screen as it was a
    /// moment earlier and can arrive late enough to pass for the answer; the
    /// calculator example then read "12×3" instead of "408". So with `careful`
    /// (inputs that change the screen several times), or when the phone has
    /// lately sent unasked dumps, the screen is read until two readings in a
    /// row agree.
    pub(crate) async fn observe_with(
        &mut self,
        since: Instant,
        delay: Duration,
        careful: bool,
    ) -> Option<(u64, Screen)> {
        tokio::time::sleep(delay).await;
        let mut latest = self.screen(Fresh::Force, false, BuildOptions::default()).await.ok()?;
        let lately = since.checked_sub(UNASKED_MEMORY).unwrap_or(since);
        let chatty = self.ax.as_ref().is_some_and(|a| a.unasked_since(lately));
        if !careful && !chatty {
            return Some(latest);
        }
        for _ in 0..2 {
            trace(|| "observe: reading again until two readings agree".into());
            let Ok(next) = self.screen(Fresh::Force, false, BuildOptions::default()).await else {
                break;
            };
            let same = next.1.signature() == latest.1.signature();
            latest = next;
            if same {
                break;
            }
        }
        Some(latest)
    }

    pub(crate) async fn observe(&mut self, since: Instant, delay: Duration) -> Option<(u64, Screen)> {
        self.observe_with(since, delay, false).await
    }

    /// Read the screen after an input until it has changed from `before` and
    /// then holds still, as a browser waits for a page to load. The phone
    /// sends no event when a screen comes up, so "came up" is two readings in
    /// a row that agree. A screen that does not change within `CHANGE_WAIT`,
    /// or keeps moving until `SETTLE_WAIT`, comes back as it is then.
    /// Explicit expectations own every read, including on chatty screens.
    /// A failed follow-up yields only a diagnostic summary of the prior tree.
    async fn observe_settled(
        &mut self,
        since: Instant,
        before: &[ElementSignature],
        expect: Option<&Selector>,
    ) -> Result<Option<(u64, Screen)>, Value> {
        let full = expect.is_some_and(Selector::needs_identifier);
        let first = if expect.is_some() {
            tokio::time::sleep(AFTER_TAP).await;
            let mut read = self.screen(Fresh::Force, full, BuildOptions::default()).await;
            // Replace only our own stalled first observation, never the input.
            if read.is_err() && self.ax.as_ref().and_then(|ax| ax.pending())
                .is_some_and(|p| p.at >= since) && crate::ipc::check_client().is_ok()
            {
                self.retire_pending_ax();
                read = self.screen(Fresh::Force, full, BuildOptions::default()).await;
            }
            read.ok()
        } else {
            self.observe(since, AFTER_TAP).await
        };
        let Some(mut latest) = first else { return Ok(None) };
        let ready = |s: &Screen| match expect {
            Some(selector) => !selector.find_targets(s).is_empty(),
            None => s.signature() != before,
        };
        let mut settling = ready(&latest.1);
        loop {
            let limit = if settling || expect.is_some() { SETTLE_WAIT } else { CHANGE_WAIT };
            if since.elapsed() >= limit {
                break;
            }
            trace(|| "observe: waiting for the tap result".into());
            let Ok(next) = self.screen(Fresh::Force, full, BuildOptions::default()).await else {
                if expect.is_some() {
                    return Err(latest.1.summary(12));
                }
                break;
            };
            let settled = settling && next.1.signature() == latest.1.signature()
                && (expect.is_none() || ready(&next.1));
            latest = next;
            if settled {
                break;
            }
            settling |= ready(&latest.1);
        }
        Ok(Some(latest))
    }

    /// Read the screen and find where to tap for each target. Fails without
    /// sending anything when a target is missing, ambiguous or covered.
    async fn locate(&mut self, targets: &[Target], fresh: Fresh) -> Res<(Screen, Vec<Spot>)> {
        let need_ids = targets
            .iter()
            .any(|t| matches!(t, Target::Selector(s) if s.needs_identifier()));
        let (_, screen) = self.screen(fresh, need_ids, BuildOptions::default()).await?;
        if screen.width <= 0.0 || screen.height <= 0.0 {
            return Err(Fail::not_sent("no_screen_size", "the reading has no application frame"));
        }
        let mut spots = Vec::with_capacity(targets.len());
        for (i, target) in targets.iter().enumerate() {
            crate::ipc::check_client()?;
            let spot = Spot::resolve(target, &screen).map_err(|f| {
                if targets.len() > 1 { f.with("target_index", i) } else { f }
            })?;
            spots.push(spot);
        }
        Ok((screen, spots))
    }

    /// Locate the targets on the latest reading when it is too old to reuse
    /// as it is (an agent's turn takes seconds) but the phone confirms it:
    /// every application still shows the same visible children (nothing came
    /// up or went away) and every target is still where it was. Each question
    /// takes tens of milliseconds; a full reading takes over a second. `None`
    /// sends the caller to a full reading.
    async fn locate_confirmed(&mut self, targets: &[Target]) -> Option<(Screen, Vec<Spot>)> {
        let age = self.reading_age()?;
        if age <= reuse() || age > CONFIRMED_REUSE || !targets.iter().all(|t| matches!(t, Target::Selector(_))) {
            return None;
        }
        let (_, dump, _) = self.ax.as_ref()?.latest()?;
        let located = self.locate(targets, Fresh::MaxAge(CONFIRMED_REUSE)).await.ok()?;
        let ax = self.ax.as_mut()?;
        for app in &dump.applications {
            crate::ipc::check_client().ok()?;
            let was = dump.elements.get(app).map(|raw| crate::ax::tree::children_of(raw, false))?;
            let now: Vec<ObjKey> = ax
                .ask(*app, attrs::VISIBLE_CHILDREN, ASK_WAIT)
                .await?
                .as_array()?
                .iter()
                .filter_map(ObjKey::from_ka)
                .collect();
            if now != was {
                trace(|| "locate: the screen has changed since the last reading".into());
                return None;
            }
        }
        for spot in &located.1 {
            crate::ipc::check_client().ok()?;
            let el = spot.element.as_ref()?;
            let now = ax
                .ask(el.key?, attrs::FRAME, ASK_WAIT)
                .await?
                .get("NS.rectval")
                .and_then(|v| v.as_str())
                .and_then(Rect::parse)?;
            let round = |r: &Rect| (r.x.round(), r.y.round(), r.w.round(), r.h.round());
            if el.frame.as_ref().map(round) != Some(round(&now)) {
                trace(|| "locate: a target has moved since the last reading".into());
                return None;
            }
        }
        trace(|| format!("locate: a reading {} ms old confirmed", age.as_millis()));
        Some(located)
    }

    /// Locate the targets, make sure input can be sent, and locate them again
    /// if getting ready took long enough for the screen to have moved on: a
    /// cold input session takes seconds to open, and a tap must never go to
    /// where something used to be.
    ///
    /// On a phone iph has not touched before, input comes first: the reading
    /// depends on whether the phone has more than one display, and an input
    /// session is what tells.
    async fn locate_ready(&mut self, targets: &[Target]) -> Res<(Screen, Vec<Spot>)> {
        #[cfg(test)]
        if self.simulated_gestures.is_some() {
            return self.locate(targets, Fresh::MaxAge(reuse())).await;
        }
        if self.displays_unknown() {
            self.ensure_input().await?;
        }
        let located = match self.locate_confirmed(targets).await {
            Some(l) => l,
            None => self.locate(targets, Fresh::MaxAge(reuse())).await?,
        };
        let started = std::time::Instant::now();
        self.ensure_input().await?;
        if started.elapsed() < Duration::from_millis(400) {
            return Ok(located);
        }
        self.locate(targets, Fresh::Force).await
    }

    /// Address a freshly resolved object directly, without a coordinate,
    /// display stream, or fallback touch. The object and action must use
    /// the same subscription.
    async fn perform_ax(
        &mut self,
        selector: &Selector,
        action: Action,
        expected_pid: Option<i64>,
    ) -> Res<(Screen, Element)> {
        let (_, screen) = self.screen(Fresh::Force, selector.needs_identifier(), BuildOptions::default()).await?;
        // A launch guard checked before waiting for the target can be stale.
        // Check the very same tree that supplies the action's object key.
        if let Some(pid) = expected_pid
            && screen.apps.first().map(|app| app.pid) != Some(pid)
        {
            return Err(Self::unexpected_app_error(&screen));
        }
        let el = resolve_one(selector, &screen)?;
        let key = ax_action_key(&screen, el)?;
        let element = el.clone();
        let ax = self.ax.take().ok_or_else(|| Fail::not_sent("ax_unavailable", "no accessibility connection"))?;
        self.expire_cached_screen();
        self.ax = Some(ax.perform(key, action).await?);
        Ok((screen, element))
    }

    pub async fn cmd_tap(&mut self, args: TapArgs) -> Res {
        self.tap_in_app(args, None).await
    }

    pub(crate) async fn tap_in_app(&mut self, args: TapArgs, expected_pid: Option<i64>) -> Res {
        args.validate()?;
        if let Some(targets) = args.target.as_array() {
            if args.expect.is_some() || args.ax {
                return Err(Fail::invalid("expect and ax require a single tap target"));
            }
            return self.tap_sequence(targets, &args).await;
        }
        let expect = args.expectation()?;
        let target = parse_target(&args.target)?;
        let (screen, element, at, input_began) = if args.ax {
            let Target::Selector(sel) = target else {
                return Err(Fail::invalid("ax requires an element selector, not coordinates"));
            };
            if args.long_ms.is_some() || args.double {
                return Err(Fail::invalid("ax only supports a single press"));
            }
            let (screen, element) = self.perform_ax(&sel, Action::Press, expected_pid).await?;
            (screen, Some(element), None, Instant::now())
        } else {
            let (screen, mut spots) = match self.locate_ready(std::slice::from_ref(&target)).await {
                Ok(located) => located,
                Err(read_failed) if expect.is_some() => return Err(read_failed),
                Err(read_failed) => return self.tap_unread(&target, &args, read_failed).await,
            };
            let Spot { at, on, element } = spots.remove(0);
            let gesture = args.gesture(on, at)?;
            let began = Instant::now();
            self.send_gesture(gesture).await?;
            (screen, element, Some(at), began)
        };
        let before = screen.signature();
        let observation = if args.no_wait {
            Ok(self.observe(input_began, AFTER_TAP).await)
        } else {
            self.observe_settled(input_began, &before, expect.as_ref()).await
        };
        let (after, interrupted) = match observation {
            Ok(read) => (read, None),
            Err(summary) => (None, Some(summary)),
        };
        let changed = after.as_ref().map(|(_, s)| s.signature() != before);
        let app_change = after.as_ref().and_then(|(_, s)| app_changed(&screen, s));
        if app_change.as_ref().is_some_and(|c| c["name"].is_null()) {
            // Something of the system's is over the app now.
            self.input_suspect = true;
        }

        let mut out = fields! {
            "sent": true,
            "verified": changed.is_some(),
            "screen_changed": changed.unwrap_or(false),
        };
        if let Some((x, y)) = at {
            out.insert("x".into(), json!((x * 10.0).round() / 10.0));
            out.insert("y".into(), json!((y * 10.0).round() / 10.0));
        } else {
            out.insert("input_method".into(), json!("ax"));
            out.insert("ax_accepted".into(), json!(true));
        }
        if let Some(e) = &element {
            out.insert("element".into(), brief(e));
        }
        if let Some(summary) = interrupted {
            out.insert("last_observation".into(), summary);
            out.insert("note".into(), json!("the final read failed after the tap"));
        } else if changed.is_none() {
            out.insert(
                "note".into(),
                json!("the tap was sent but no reading came back to compare"),
            );
        }
        if let Some(change) = app_change {
            out.insert("app_changed".into(), json!(true));
            out.insert("app".into(), change);
        }
        // The screen it waited for, so that no reading has to follow.
        if !args.no_wait
            && let Some((seq, screen)) = &after {
                out.insert("screen".into(), json!({"width": screen.width, "height": screen.height}));
                out.insert("apps".into(), json!(screen.apps));
                out.insert("count".into(), json!(screen.elements.len()));
                out.insert("seq".into(), json!(seq));
                out.insert("elements".into(), json!(screen.elements));
            }
        tap_result(out, element.as_ref(), after.as_ref().map(|(_, s)| s), expect.as_ref(), args.no_wait)
    }

    /// The screen as the last complete reading saw it (its size, and the
    /// display in use then), when `read_failed` is the phone's
    /// accessibility daemon giving no reading on an unlocked phone. Control
    /// Center does that while a screen recording runs, until it is closed
    /// (2026-11-12, over Wi-Fi and USB alike), and closing it takes a tap, a
    /// swipe or a button: input that needs no element then goes out on this
    /// size, unverified.
    fn unread_screen(&self, read_failed: &Fail) -> Option<Canvas> {
        if !daemon_silent(read_failed) {
            return None;
        }
        self.last_screen.clone()
    }

    /// A tap on a point while the screen cannot be read (`unread_screen`).
    /// Nothing is read afterwards either: that would only wait out another
    /// timeout.
    async fn tap_unread(&mut self, target: &Target, args: &TapArgs, read_failed: Fail) -> Res {
        let (Target::Point(x, y), Some(on)) = (target, self.unread_screen(&read_failed)) else {
            return Err(read_failed);
        };
        let (x, y) = (*x, *y);
        let (w, h) = on.size;
        if !(0.0..=w).contains(&x) || !(0.0..=h).contains(&y) {
            return Err(Fail::invalid(format!("point {x},{y} is outside the {w}x{h} screen")));
        }
        let at = (x, y);
        let gesture = args.gesture(on, at)?;
        self.send_gesture(gesture).await?;
        Ok(fields! {
            "sent": true,
            "verified": false,
            "screen_changed": false,
            "x": (x * 10.0).round() / 10.0,
            "y": (y * 10.0).round() / 10.0,
            "note": UNREAD_NOTE,
            "warning": tap_warning("tap_unreadable", UNREAD_NOTE),
        })
    }

    /// Tap several targets in a row on the screen as it is now: every target
    /// is found before the first tap goes
    /// out, nothing is re-read in between, and the screen is read once at the
    /// end. For keypads and other screens that hold still while tapped.
    async fn tap_sequence(&mut self, targets: &[Value], args: &TapArgs) -> Res {
        if targets.is_empty() {
            return Err(Fail::invalid("the tap list is empty"));
        }
        let parsed: Vec<Target> = targets.iter().map(parse_target).collect::<Res<_>>()?;
        let (screen, spots) = self.locate_ready(&parsed).await?;
        let before = screen.signature();
        let tapped: Vec<Value> = spots
            .iter()
            .map(|spot| spot.element.as_ref().map(brief).unwrap_or(Value::Null))
            .collect();
        // A later target may lack room. Plan every tap before sending the first.
        let taps = spots.into_iter().map(|spot| args.gesture(spot.on, spot.at)).collect::<Res<Vec<_>>>()?;
        let input_began = Instant::now();
        for (i, tap) in taps.into_iter().enumerate() {
            if let Err(mut fail) = self.send_gesture(tap).await {
                if i > 0 {
                    // The earlier taps of the list did go out.
                    fail.outcome = crate::reply::Outcome::Unknown;
                }
                return Err(fail
                    .hint(t(
                        "입력이 일부 나갔을 수 있습니다. 다시 보내지 말고 `iph read`로 화면을 확인하세요.",
                        "Part of the input may have gone out. Do not resend; check the screen with `iph read`.",
                    ))
                    .with("taps_sent", i));
            }
        }
        let after = self.observe_with(input_began, AFTER_TAP, true).await;
        let changed = after.as_ref().map(|(_, s)| s.signature() != before);
        let app_change = after.as_ref().and_then(|(_, s)| app_changed(&screen, s));
        let mut out = fields! {
            "sent": true,
            "verified": changed.is_some(),
            "screen_changed": changed.unwrap_or(false),
            "taps": tapped.len(),
            "elements": tapped,
        };
        if let Some(change) = app_change {
            out.insert("app_changed".into(), json!(true));
            out.insert("app".into(), change);
        }
        Ok(out)
    }

    fn swipe_gesture(
        on: Canvas,
        from: (f64, f64),
        to: (f64, f64),
        duration: Duration,
        motion: Motion,
        fingers: u8,
    ) -> Res<Gesture> {
        if fingers == 1 {
            return Ok(Gesture::Drag { on, from, to, duration, motion });
        }
        let plan = multitouch::swipe(on.size, from, to, fingers, duration, motion).map_err(Fail::invalid)?;
        Ok(Gesture::MultiTouch { on, plan })
    }

    /// Drag between two points of `space` and report whether the screen
    /// changed. `None`: points given by hand, in the space of the app in
    /// front.
    pub(crate) async fn drag_points(
        &mut self,
        from: (f64, f64),
        to: (f64, f64),
        space: Option<Space>,
        duration: Duration,
        motion: Motion,
        fingers: u8,
    ) -> Res<(bool, Option<Screen>)> {
        let (_, screen) = self
            .screen(Fresh::MaxAge(reuse()), false, BuildOptions::default())
            .await?;
        if screen.width <= 0.0 || screen.height <= 0.0 {
            return Err(Fail::not_sent("no_screen_size", "the reading has no application frame"));
        }
        let on = screen.canvas(space.unwrap_or_else(|| screen.point_space()));
        let (w, h) = on.size;
        for (x, y) in [from, to] {
            if !(0.0..=w).contains(&x) || !(0.0..=h).contains(&y) {
                return Err(Fail::invalid(format!("point {x},{y} is outside the {w}x{h} screen")));
            }
        }
        let before = screen.signature();
        let input_began = Instant::now();
        self.send_gesture(Self::swipe_gesture(on, from, to, duration, motion, fingers)?).await?;
        let mut after = self.observe(input_began, AFTER_DRAG).await.map(|(_, s)| s);
        if motion == Motion::Flick {
            // The content coasts after a flick: read until two readings agree.
            for _ in 0..3 {
                let next = self.observe(Instant::now(), Duration::from_millis(150)).await.map(|(_, s)| s);
                let still = match (&after, &next) {
                    (Some(a), Some(b)) => a.signature() == b.signature(),
                    _ => true,
                };
                after = next.or(after);
                if still {
                    break;
                }
            }
        }
        let changed = after.as_ref().is_some_and(|s| s.signature() != before);
        Ok((changed, after))
    }

    async fn screen_size(&mut self) -> Res<(f64, f64)> {
        let (_, screen) = self
            .screen(Fresh::MaxAge(reuse()), false, BuildOptions::default())
            .await?;
        Ok((screen.width, screen.height))
    }

    pub async fn cmd_swipe(&mut self, args: SwipeArgs) -> Res {
        let fingers = multitouch::fingers(args.fingers.unwrap_or(1), 1).map_err(Fail::invalid)?;
        let read = self
            .screen(Fresh::MaxAge(reuse()), false, BuildOptions::default())
            .await;
        let mut unread = None;
        let (w, h) = match &read {
            Ok((_, screen)) => (screen.width, screen.height),
            Err(read_failed) => {
                let on = self.unread_screen(read_failed).ok_or_else(|| read_failed.clone())?;
                let size = on.size;
                unread = Some(on);
                size
            }
        };
        // A direction is laid out on the screen as turned, whatever is in front.
        let space = args.direction.as_ref().map(|_| Space::Screen);
        let (from, to) = match (&args.direction, args.from, args.to) {
            (Some(dir), None, None) => {
                // The finger moves in the named direction across the middle.
                let (cx, cy) = (w / 2.0, h / 2.0);
                match dir.as_str() {
                    "up" => ((cx, h * 0.70), (cx, h * 0.30)),
                    "down" => ((cx, h * 0.30), (cx, h * 0.70)),
                    "left" => ((w * 0.80, cy), (w * 0.20, cy)),
                    "right" => ((w * 0.20, cy), (w * 0.80, cy)),
                    other => {
                        return Err(Fail::invalid(format!(
                            "unknown direction `{other}` (up, down, left, right)"
                        )));
                    }
                }
            }
            (None, Some(f), Some(t)) => ((f[0], f[1]), (t[0], t[1])),
            _ => return Err(Fail::invalid("give a direction, or both from and to")),
        };
        let duration = Duration::from_millis(args.duration_ms.unwrap_or(250).clamp(50, 10_000));
        let motion = if args.drag { Motion::Place } else { Motion::Flick };
        if let Some(on) = unread {
            // `unread_screen`: drag on the last known size, read nothing after.
            for (x, y) in [from, to] {
                if !(0.0..=w).contains(&x) || !(0.0..=h).contains(&y) {
                    return Err(Fail::invalid(format!("point {x},{y} is outside the {w}x{h} screen")));
                }
            }
            self.send_gesture(Self::swipe_gesture(on, from, to, duration, motion, fingers)?).await?;
            return Ok(fields! {
                "sent": true,
                "verified": false,
                "screen_changed": false,
                "from": [from.0, from.1],
                "to": [to.0, to.1],
                "note": UNREAD_NOTE,
            });
        }
        let (changed, after) = self.drag_points(from, to, space, duration, motion, fingers).await?;
        Ok(fields! {
            "sent": true,
            "verified": after.is_some(),
            "screen_changed": changed,
            "from": [from.0, from.1],
            "to": [to.0, to.1],
        })
    }

    /// Fingers pinching, spreading or turning around a point. Arguments
    /// that cannot make a gesture, or a point with no room for one, fail
    /// before anything is sent. `screen_changed: false` is a fair answer on a
    /// screen that does not zoom.
    pub async fn cmd_pinch(&mut self, args: PinchArgs) -> Res {
        let fingers = multitouch::fingers(args.fingers.unwrap_or(2), 2).map_err(Fail::invalid)?;
        let (scale, rotate) = args.motion()?;
        let duration = Duration::from_millis(args.duration_ms.unwrap_or(500).clamp(100, 10_000));
        let target = (!args.at.is_null()).then(|| parse_target(&args.at)).transpose()?;
        let read = match &target {
            Some(target) => self.locate_ready(std::slice::from_ref(target)).await.map(|(screen, mut spots)| {
                let spot = spots.remove(0);
                (screen, Some((spot.at, spot.on)))
            }),
            None => self
                .screen(Fresh::MaxAge(reuse()), false, BuildOptions::default())
                .await
                .map(|(_, screen)| (screen, None)),
        };
        let (on, at, before) = match &read {
            Ok((screen, _)) if screen.width <= 0.0 || screen.height <= 0.0 => {
                return Err(Fail::not_sent("no_screen_size", "the reading has no application frame"));
            }
            Ok((screen, Some((at, on)))) => (on.clone(), Some(*at), Some(screen.signature())),
            Ok((screen, None)) => (screen.canvas(Space::Screen), None, Some(screen.signature())),
            Err(read_failed) => {
                // `unread_screen`: only the middle or a point can be pinched without a reading.
                let on = self.unread_screen(read_failed).ok_or_else(|| read_failed.clone())?;
                let at = match &target {
                    None => None,
                    Some(Target::Point(x, y)) => Some((*x, *y)),
                    Some(Target::Selector(_)) => return Err(read_failed.clone()),
                };
                (on, at, None)
            }
        };
        let size = on.size;
        let center = at.unwrap_or((size.0 / 2.0, size.1 / 2.0));
        let plan = pinch::plan(&pinch::Spec { fingers, screen: size, center, scale, rotate, duration }).map_err(Fail::invalid)?;
        let span = [(plan.span.0 * 10.0).round() / 10.0, (plan.span.1 * 10.0).round() / 10.0];
        let input_began = Instant::now();
        self.send_gesture(Gesture::MultiTouch { on, plan: plan.motion }).await?;
        let out = fields! {
            "sent": true,
            "center": [(center.0 * 10.0).round() / 10.0, (center.1 * 10.0).round() / 10.0],
            "scale": scale,
            "rotate": rotate,
            "span": span,
        };
        self.observe_gesture(out, before, input_began).await
    }

    pub async fn cmd_multitouch(&mut self, args: MultitouchArgs) -> Res {
        if args.touches.is_empty() {
            return Err(Fail::invalid("touches must not be empty"));
        }
        let mut targets = Vec::new();
        let mut indices = Vec::new();
        let mut timelines = Vec::new();
        for (i, stroke) in args.touches.iter().enumerate() {
            let times = multitouch::times(i, stroke.points.iter().map(|p| p.ms)).map_err(Fail::invalid)?;
            timelines.push((times, stroke.drag));
            for (j, point) in stroke.points.iter().enumerate() {
                let target = parse_target(&point.at).map_err(|f| point_error(f, (i, j)))?;
                if let Target::Point(x, y) = target
                    && !(x.is_finite() && y.is_finite() && x >= 0.0 && y >= 0.0)
                {
                    return Err(point_error(Fail::invalid("coordinates must be finite and non-negative"), (i, j)));
                }
                indices.push((i, j));
                targets.push(target);
            }
        }
        multitouch::check_overlap(&timelines).map_err(Fail::invalid)?;
        let (on, points, before) = match self.locate_ready(&targets).await {
            Ok((screen, spots)) => {
                // A system selector and an app selector may use different
                // axes on Duo. Interpolate them in one physical space.
                let on = screen.canvas(Space::Panel);
                let points: Vec<_> = spots
                    .into_iter()
                    .map(|spot| match &on.display {
                        Some(display) => display.on_panel(spot.on.space, spot.at),
                        None => spot.at,
                    })
                    .collect();
                (on, points, Some(screen.signature()))
            }
            Err(mut f) => {
                if let Some(index) = f.extra.remove("target_index").and_then(|v| v.as_u64()) {
                    return Err(point_error(f, indices[index as usize]));
                }
                let Some(on) = self.unread_screen(&f) else {
                    return Err(if targets.len() == 1 { point_error(f, indices[0]) } else { f });
                };
                let mut points = Vec::new();
                for target in targets {
                    let Target::Point(x, y) = target else { return Err(f) };
                    points.push((x, y));
                }
                (on, points, None)
            }
        };
        let mut points = points.into_iter();
        let strokes = timelines
            .into_iter()
            .map(|(times, drag)| multitouch::Stroke { points: times.into_iter().zip(&mut points).collect(), drag })
            .collect();
        let plan = multitouch::plan(on.size, strokes).map_err(Fail::invalid)?;
        let out = fields! {
            "sent": true, "touches": args.touches.len(),
            "max_fingers": plan.max_fingers, "duration_ms": plan.duration.as_millis(),
        };
        let input_began = Instant::now();
        self.send_gesture(Gesture::MultiTouch { on, plan }).await?;
        self.observe_gesture(out, before, input_began).await
    }

    async fn observe_gesture(
        &mut self,
        mut out: crate::reply::Fields,
        before: Option<Vec<ElementSignature>>,
        input_began: Instant,
    ) -> Res {
        let Some(before) = before else {
            out.insert("verified".into(), json!(false));
            out.insert("screen_changed".into(), json!(false));
            out.insert("note".into(), json!(UNREAD_NOTE));
            return Ok(out);
        };
        let after = self.observe(input_began, AFTER_DRAG).await.map(|(_, screen)| screen);
        out.insert("verified".into(), json!(after.is_some()));
        out.insert("screen_changed".into(), json!(after.is_some_and(|s| s.signature() != before)));
        Ok(out)
    }

    /// Move the content one step. "down" shows what is further down.
    async fn scroll_step(&mut self, direction: &str) -> Res<(bool, Option<Screen>)> {
        self.scroll_step_at(direction, None).await
    }

    pub(crate) async fn scroll_step_at(&mut self, direction: &str, x: Option<f64>) -> Res<(bool, Option<Screen>)> {
        crate::ipc::check_client()?;
        let (w, h) = self.screen_size().await?;
        let cx = x.unwrap_or(w / 2.0);
        let (from, to) = match direction {
            "down" => ((cx, h * 0.68), (cx, h * 0.32)),
            "up" => ((cx, h * 0.32), (cx, h * 0.68)),
            other => {
                return Err(Fail::invalid(format!("unknown direction `{other}` (up, down)")));
            }
        };
        // A drag that slows to a stop moves the list by the finger's distance,
        // without a fling that would overshoot.
        self.drag_points(from, to, Some(Space::Screen), Duration::from_millis(500), Motion::Place, 1)
            .await
    }

    pub async fn cmd_scroll(&mut self, args: ScrollArgs) -> Res {
        self.scroll_in_app(args, None).await
    }

    pub(crate) async fn scroll_in_app(&mut self, args: ScrollArgs, expected_pid: Option<i64>) -> Res {
        if args.direction != "up" && args.direction != "down" {
            return Err(Fail::invalid("direction must be up or down"));
        }
        if let Some(at) = &args.ax_at {
            if args.until.is_some() || args.max.is_some() {
                return Err(Fail::invalid("ax_at scrolls one page and cannot be combined with until or max"));
            }
            let selector = Selector::from_value(at).map_err(|e| Fail::invalid(e.to_string()))?;
            let action = if args.direction == "down" { Action::ScrollDownByPage } else { Action::ScrollUpByPage };
            let (screen, element) = self.perform_ax(&selector, action, expected_pid).await?;
            let before = screen.signature();
            let after = self.observe(Instant::now(), AFTER_TAP).await;
            return Ok(fields! {
                "sent": true, "input_method": "ax", "ax_accepted": true,
                "element": brief(&element), "scrolls": 1,
                "verified": after.is_some(),
                "screen_changed": after.is_some_and(|(_, s)| s.signature() != before),
            });
        }
        let Some(until) = &args.until else {
            let (changed, after) = self.scroll_step(&args.direction).await?;
            return Ok(fields! {
                "sent": true,
                "verified": after.is_some(),
                "screen_changed": changed,
                "scrolls": 1,
            });
        };
        let sel = Selector::from_value(until).map_err(|e| Fail::invalid(e.to_string()))?;
        let max = args.max.unwrap_or(10).clamp(1, 100);
        let full = sel.needs_identifier();
        let mut scrolls = 0u32;
        let (_, mut screen) = self.screen(Fresh::MaxAge(reuse()), full, BuildOptions::default()).await?;
        loop {
            let matches = sel.find_targets(&screen);
            // Found means: on screen and tappable (not under a toolbar).
            if let Some(el) = matches.iter().find(|e| tap_point(e, &screen).is_ok()) {
                if matches.len() > 1 {
                    return Err(Fail::not_sent(
                        "ambiguous_selector",
                        format!("{} elements match {}", matches.len(), sel.describe()),
                    )
                    .with("candidates", Value::Array(matches.iter().map(|e| brief(e)).collect()))
                    .with("scrolls", scrolls));
                }
                return Ok(fields! {
                    "found": true,
                    "scrolls": scrolls,
                    "screen_changed": scrolls > 0,
                    "element": brief(el),
                });
            }
            if scrolls >= max {
                return Err(Fail::new(
                    crate::reply::Outcome::Done,
                    "not_found",
                    format!("{} not found after {scrolls} scrolls", sel.describe()),
                )
                .with("found", false)
                .with("scrolls", scrolls)
                .with("screen_summary", screen.summary(12)));
            }
            let (mut changed, mut after) = self.scroll_step(&args.direction).await?;
            scrolls += 1;
            if !changed {
                // One still screen can be a dropped drag; two in a row is the
                // end of the list.
                (changed, after) = self.scroll_step(&args.direction).await?;
                scrolls += 1;
            }
            if !changed {
                return Err(Fail::new(
                    crate::reply::Outcome::Done,
                    "not_found",
                    format!(
                        "{} not found; the list stopped moving after {scrolls} scrolls",
                        sel.describe()
                    ),
                )
                .with("found", false)
                .with("scrolls", scrolls)
                .with("screen_summary", screen.summary(12)));
            }
            screen = match (after, full) {
                (Some(s), false) => s,
                _ => self.screen(Fresh::MaxAge(reuse()), full, BuildOptions::default()).await?.1,
            };
        }
    }

    pub async fn cmd_key(&mut self, args: KeyArgs) -> Res {
        let (usage, modifiers) = crate::keys::parse_combo(&args.key).map_err(Fail::invalid)?;
        let (_, screen) = self
            .screen(Fresh::MaxAge(reuse()), false, BuildOptions::default())
            .await?;
        let before = Some(screen.signature());
        let input_began = Instant::now();
        self.retire_pending_ax();
        let input = self.ensure_input().await?;
        if let Err(e) = input.key(usage, &modifiers).await {
            self.drop_input();
            return Err(Fail::unknown("input_failed", format!("{e:#}")));
        }
        let changed = match before {
            Some(sig) => self.observe(input_began, AFTER_TAP).await.map(|(_, sc)| sc.signature() != sig),
            None => None,
        };
        Ok(fields! {
            "sent": true,
            "verified": changed.is_some(),
            "screen_changed": changed.unwrap_or(false),
            "key": args.key,
        })
    }

    pub async fn cmd_button(&mut self, args: ButtonArgs) -> Res {
        let (page, usage, hold) = crate::keys::button(&args.button).map_err(Fail::invalid)?;
        // A button needs no screen size; the reading is only to compare with.
        let before = match self
            .screen(Fresh::MaxAge(reuse()), false, BuildOptions::default())
            .await
        {
            Ok((_, screen)) => Some(screen.signature()),
            Err(read_failed) if daemon_silent(&read_failed) => None,
            Err(read_failed) => return Err(read_failed),
        };
        let input_began = Instant::now();
        self.send_gesture(Gesture::Button { page, usage, hold: Duration::from_millis(hold) }).await?;
        let changed = match &before {
            Some(sig) => self.observe(input_began, AFTER_LAUNCH).await.map(|(_, sc)| sc.signature() != *sig),
            None => None,
        };
        let mut out = fields! {
            "sent": true,
            "verified": changed.is_some(),
            "screen_changed": changed.unwrap_or(false),
            "button": args.button,
        };
        if before.is_none() {
            out.insert("note".into(), json!(UNREAD_NOTE));
        }
        Ok(out)
    }

    pub async fn cmd_apps(&mut self) -> Res {
        let apps = self.list_apps(true).await?;
        let list: Vec<Value> = apps
            .iter()
            .map(|a| {
                json!({
                    "bundle_id": a.bundle_identifier,
                    "name": a.name,
                    "version": a.version,
                    "first_party": a.is_first_party,
                    "removable": a.is_removable,
                })
            })
            .collect();
        Ok(fields! { "count": list.len(), "apps": list })
    }

    pub(crate) async fn resolve_bundle(&mut self, app: &str) -> Res<String> {
        let apps = if is_bundle_id(app) { Vec::new() } else { self.list_apps(false).await? };
        bundle_id_in(&apps, app)
    }

    pub async fn cmd_launch(&mut self, args: LaunchArgs) -> Res {
        args.validate()?;
        let bundle = self.resolve_bundle(&args.app).await?;
        let mut svc = self.app_service().await?;
        let arguments: Vec<&str> = args.arguments.iter().map(String::as_str).collect();
        crate::ipc::check_client()?;
        self.retire_pending_ax();
        let launch_began = Instant::now();
        // From here the launch request may have reached the phone.
        let launched = tokio::time::timeout(
            Duration::from_secs(30),
            svc.launch_application(
                bundle.as_str(),
                &arguments,
                args.kill_existing(),
                false,
                args.environment_dictionary(),
                None,
                None,
            ),
        )
        .await
        .map_err(|_| "no answer within 30 s".to_string())
        .and_then(|r| r.map_err(|e| format!("{e:?}")));
        let resp = match launched {
            Ok(r) => r,
            Err(msg) => {
                let locked = msg.to_lowercase().contains("lock");
                return Err(Fail::unknown("launch_failed", msg).hint(if locked {
                    t("폰 잠금을 풀어 주세요.", "Unlock the phone.")
                } else {
                    t(
                        "bundle id가 맞는지 `iph apps`로 확인하세요.",
                        "Check the bundle id with `iph apps`.",
                    )
                }));
            }
        };
        let pid = resp.pid as i64;
        // The app is in front when a reading lists it as an application.
        let mut foreground = false;
        let mut delay = AFTER_LAUNCH;
        for _ in 0..4 {
            if let Some((_, screen)) = self.observe(launch_began, delay).await
                && screen.apps.iter().any(|a| a.pid == pid) {
                    foreground = true;
                    break;
                }
            delay = Duration::from_millis(300);
        }
        let mut out = fields! {
            "sent": true,
            "verified": foreground,
            "foreground": foreground,
            "bundle_id": bundle,
            "pid": pid,
            "restart": args.kill_existing(),
        };
        if args.has_launch_options() {
            out.insert("restart_implied".into(), json!(!args.restart));
            out.insert("arguments".into(), json!(args.arguments));
            out.insert("environment_keys".into(), json!(args.environment.keys().collect::<Vec<_>>()));
        }
        Ok(out)
    }

    pub async fn cmd_screenshot(&mut self, args: ScreenshotArgs) -> Res {
        let png = self.screenshot_png().await?;
        let path = std::path::PathBuf::from(&args.path);
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .map_err(|e| Fail::not_sent("write_failed", format!("{}: {e}", dir.display())))?;
        }
        std::fs::write(&path, &png)
            .map_err(|e| Fail::not_sent("write_failed", format!("{}: {e}", path.display())))?;
        Ok(fields! { "path": args.path, "bytes": png.len() })
    }

    /// The text element that has the keyboard, if exactly one does.
    fn focused_field(screen: &Screen) -> Option<&Element> {
        let mut focused = screen.elements.iter().filter(|e| e.focused);
        let first = focused.next()?;
        focused.next().is_none().then_some(first)
    }

    /// What a field shows after a paste, asked of the phone directly: again
    /// every 0.1 s until it differs from before or
    /// `PASTE_SHOWS` has passed. `None` when the phone does not answer, and
    /// the caller reads the whole screen instead.
    async fn field_value(&mut self, field: &Element) -> Option<String> {
        let key = field.key?;
        let before = field.value.as_deref();
        let began = Instant::now();
        loop {
            let value = self.ax.as_mut()?.ask(key, attrs::VALUE, ASK_WAIT).await?;
            let now = crate::ax::tree::value_text(Some(&value))?;
            if Some(now.as_str()) != before || began.elapsed() >= PASTE_SHOWS {
                return Some(now);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub async fn cmd_type(&mut self, args: TypeArgs) -> Res {
        if args.text.is_empty() && !args.clear {
            return Err(Fail::invalid("nothing to type"));
        }
        if args.text.len() > 1024 * 1024 {
            return Err(Fail::invalid("text is larger than 1 MiB"));
        }
        let (_, screen) = self
            .screen(Fresh::Force, false, BuildOptions::default())
            .await?;
        let Some(field) = Self::focused_field(&screen).cloned() else {
            return Err(Fail::not_sent(
                "no_focused_field",
                "no text field has the keyboard right now",
            )
            .hint(t(
                "먼저 입력할 칸을 `iph tap`으로 눌러 키보드를 띄우세요.",
                "Tap the field first with `iph tap` so the keyboard comes up.",
            ))
            .with("screen_summary", screen.summary(12)));
        };
        trace(|| "type: focused field found".into());

        // The input session first: if it cannot be had, nothing has been
        // touched yet, the clipboard included.
        self.ensure_input().await?;
        let (adapter, port) = self.service_port(PASTEBOARD_SERVICE).await?;

        // Remember what the user had on the clipboard and, meanwhile, register
        // the temporary keyboard (no key goes out yet).
        let input = self.ensure_input().await?;
        let (saved, attached) = tokio::join!(Clipboard::save(&adapter, port), input.keyboard_attach());
        trace(|| "type: clipboard saved, keyboard attached".into());
        if let Err(e) = attached {
            // Nothing has been touched: the clipboard still holds the user's content.
            return Err(Fail::not_sent("keyboard_failed", format!("{e:#}")));
        }
        if !args.text.is_empty()
            && let Err(e) = Clipboard::set_text(&adapter, port, &args.text, false).await {
                let _ = input.keyboard_detach().await;
                self.invalidate_readings();
                return Err(Fail::not_sent("clipboard_failed", e));
            }
        trace(|| "type: clipboard set".into());

        let cmd = vec![crate::keys::MOD_COMMAND];
        let mut combos: Vec<(u64, Vec<u64>)> = Vec::new();
        if args.clear {
            combos.push((crate::keys::usage('a').unwrap(), cmd.clone()));
            combos.push((crate::keys::KEY_BACKSPACE, vec![]));
        }
        if !args.text.is_empty() {
            combos.push((crate::keys::usage('v').unwrap(), cmd.clone()));
        }
        let keys_began = Instant::now();
        let pressed = input.keyboard_press(&combos).await;
        trace(|| "type: keys sent".into());
        if let Err(e) = pressed {
            let _ = input.keyboard_detach().await;
            self.drop_input();
            self.invalidate_readings();
            let restored = saved.restore(&adapter, port, &args.text).await;
            return Err(Fail::unknown("input_failed", format!("{e:#}"))
                .hint(t(
                    "입력이 나갔을 수 있습니다. 다시 보내지 말고 `iph read`로 화면을 확인하세요.",
                    "The input may have gone out. Do not resend; check the screen with `iph read`.",
                ))
                .with("clipboard_restored", restored));
        }

        // The paste keys have gone out, so the clipboard can go back while
        // the field is read. The temporary keyboard stays attached meanwhile:
        // the screen holds still and Return can follow at once. What the field
        // shows is reported, not judged: apps format, mask, correct and clear
        // what was pasted (₩ 30,000 for 30000), so only the caller can tell
        // whether it is right, as with Playwright's fill().
        let restoring = saved.restore(&adapter, port, &args.text);
        let reading = async {
            tokio::time::sleep(AFTER_PASTE).await;
            if let Some(value) = self.field_value(&field).await {
                return Some(value);
            }
            let (_, screen) = self.observe(keys_began, Duration::ZERO).await?;
            // Focus may have moved to a permission dialog or another field.
            // Only the original field can tell us what this paste changed.
            screen.by_id(&field.id).and_then(|e| e.value.clone())
        };
        let (restored, value) = tokio::join!(restoring, reading);
        trace(|| format!("type: read back={} clipboard_restored={restored}", value.is_some()));
        let observation = TypeObservation::new(&args, field.value.clone(), value);

        let mut submitted = Some(false);
        let mut submit_error = None;
        if args.submit && observation.can_submit() {
            if let Some(input) = self.input.as_mut() {
                match input.keyboard_press(&[(crate::keys::KEY_RETURN, vec![])]).await {
                    Ok(()) => submitted = Some(true),
                    Err(e) => {
                        submitted = None;
                        submit_error = Some(format!("{e:#}"));
                    }
                }
            } else {
                submit_error = Some("the input session closed before Return could be sent".into());
            }
        }
        if let Some(input) = self.input.as_mut()
            && input.keyboard_detach().await.is_err() {
                self.drop_input();
            }
        // The on-screen keyboard comes back now; readings from before show
        // the screen without it.
        self.invalidate_readings();

        if submit_error.is_some() {
            self.drop_input();
        }
        // Compare complete readings after the temporary keyboard is gone.
        // A field read alone cannot tell whether the rest of the screen moved.
        let screen_changed = self
            .observe(keys_began, AFTER_PASTE)
            .await
            .map(|(_, after)| after.signature() != screen.signature());
        let mut result = observation.result(
            &args,
            &field,
            restored,
            submitted,
            screen_changed,
            submit_error,
        );
        if !restored && saved.unreadable() {
            let out = match &mut result {
                Ok(out) => out,
                Err(fail) => &mut fail.extra,
            };
            out.insert(
                "clipboard_note".into(),
                json!(t(
                    "폰 클립보드에 앱에서 복사한 내용이 있었는데, 그 내용은 컴퓨터에서 읽을 수 없어(읽으면 폰 클립보드가 1분쯤 멈춤) 되돌리지 못했습니다. 입력한 글은 클립보드에서 지웠습니다.",
                    "The phone's clipboard held something copied in an app, which cannot be read from here (reading it stalls the phone's clipboard for about a minute), so it could not be put back. The typed text was cleared from the clipboard.",
                )),
            );
        }
        result
    }
}

const PASTEBOARD_SERVICE: &str = "com.apple.coredevice.pasteboardservice";

/// Kinds of data the phone's clipboard service holds itself: what `iph type`
/// puts there, and plain text or a picture. An item that carries any other kind
/// (rich text, an app's own format) was copied in an app, and its bytes are
/// only promised: the service asks that app for them when someone reads them.
/// Read from here, that request never came back. Text copied in Notes stalled
/// past 8 s for every kind on offer (rtf and plain text alike), and the
/// service then answered nothing at all, writes included, for about a minute
/// (2026-11-11: `iph type` right after ⌘C in Notes failed twice with "set
/// clipboard: no answer" and lost the clipboard the third time). Such content
/// is not read.
const SERVICE_KINDS: [&str; 6] = [
    "public.utf8-plain-text",
    "public.plain-text",
    "public.text",
    "public.png",
    "public.jpeg",
    "public.tiff",
];
/// What the service's own items took to read: 75 ~ 124 ms.
const RESOLVE_WAIT: Duration = Duration::from_secs(2);

/// Whether an item with these kinds was copied in an app, so reading its
/// bytes would wait on that app.
fn app_provided(types: &[String]) -> bool {
    types.iter().any(|t| !SERVICE_KINDS.contains(&t.as_str()))
}

/// What the clipboard holds, as far as it can be read without waiting on an app.
#[derive(Debug, PartialEq)]
enum Peek {
    Empty,
    Text(String),
    Image(String, Vec<u8>),
    /// Copied in an app; left unread (see `SERVICE_KINDS`).
    AppContent,
    /// No answer, or something not understood.
    Unknown,
}

/// What the user had on the phone's clipboard before `iph type` borrowed it.
struct Clipboard {
    before: Peek,
}

impl Clipboard {
    /// Every call uses its own connection, so a late answer to one request
    /// cannot be taken for the answer to the next.
    async fn connect(
        adapter: &crate::tcp::handle::AdapterHandle,
        port: u16,
    ) -> Result<idevice::core_device::PasteboardServiceClient<Box<dyn idevice::ReadWrite>>, String> {
        use idevice::RsdService;
        let mut adapter = adapter.clone();
        let stream = tokio::time::timeout(Duration::from_secs(8), adapter.connect(port))
            .await
            .map_err(|_| "clipboard service: no answer".to_string())?
            .map_err(|e| format!("clipboard service: {e}"))?;
        idevice::core_device::PasteboardServiceClient::from_stream(Box::new(stream))
            .await
            .map_err(|e| format!("clipboard service: {e:?}"))
    }

    /// Look at the clipboard. Bytes come along only as promises, and only
    /// those the service holds itself are fetched.
    async fn peek(adapter: &crate::tcp::handle::AdapterHandle, port: u16) -> Peek {
        use idevice::core_device::{DataInclusionPolicy, PasteboardPayload};
        let general = idevice::core_device::GENERAL_PASTEBOARD;
        let Ok(mut clip) = Self::connect(adapter, port).await else {
            return Peek::Unknown;
        };
        let pulled = tokio::time::timeout(
            Duration::from_secs(8),
            clip.get_with_policy(general, DataInclusionPolicy::AllPromised),
        )
        .await;
        let Ok(Ok(snap)) = pulled else {
            return Peek::Unknown;
        };
        trace(|| {
            let kinds: Vec<String> = snap.items.iter().map(|i| i.types.join(",")).collect();
            format!("clipboard: kinds [{}]", kinds.join(" | "))
        });
        let Some(item) = snap.items.first() else {
            return Peek::Empty;
        };
        if snap.items.iter().any(|i| app_provided(&i.types)) {
            return Peek::AppContent;
        }
        // Text before a picture, in the order of `SERVICE_KINDS`.
        for kind in SERVICE_KINDS {
            let Some(entry) = item.data.iter().find(|e| e.uti == kind) else {
                continue;
            };
            let bytes = match &entry.payload {
                PasteboardPayload::Inline(b) => Some(b.clone()),
                PasteboardPayload::Promised { .. } => {
                    match tokio::time::timeout(RESOLVE_WAIT, clip.resolve(general, item.index as i64, kind)).await {
                        Ok(Ok(b)) => b,
                        Ok(Err(_)) => None,
                        // Whatever holds it up may hold up the service too.
                        Err(_) => return Peek::Unknown,
                    }
                }
                PasteboardPayload::Error(_) => None,
            };
            let Some(bytes) = bytes else { continue };
            return if ["public.png", "public.jpeg", "public.tiff"].contains(&kind) {
                Peek::Image(kind.to_string(), bytes)
            } else {
                match String::from_utf8(bytes) {
                    Ok(text) => Peek::Text(text),
                    Err(_) => continue,
                }
            };
        }
        Peek::Unknown
    }

    async fn set_text(adapter: &crate::tcp::handle::AdapterHandle, port: u16, text: &str, restoring: bool) -> Result<(), String> {
        let mut clip = Self::connect(adapter, port).await?;
        if !restoring {
            crate::ipc::check_client().map_err(|e| e.to_string())?;
        }
        let general = idevice::core_device::GENERAL_PASTEBOARD;
        match tokio::time::timeout(Duration::from_secs(8), clip.set_text(text, general)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(format!("set clipboard: {e:?}")),
            Err(_) => Err("set clipboard: no answer".into()),
        }
    }

    async fn save(adapter: &crate::tcp::handle::AdapterHandle, port: u16) -> Clipboard {
        Clipboard { before: Self::peek(adapter, port).await }
    }

    /// True when what was on the clipboard could not be read and is lost
    /// once `iph type` puts its text there.
    fn unreadable(&self) -> bool {
        matches!(self.before, Peek::AppContent | Peek::Unknown)
    }

    /// Put the old content back. True when the clipboard is known to hold
    /// what it held before.
    async fn restore(&self, adapter: &crate::tcp::handle::AdapterHandle, port: u16, typed: &str) -> bool {
        if typed.is_empty() {
            return true;
        }
        // Give the paste a moment to read the clipboard.
        tokio::time::sleep(Duration::from_millis(150)).await;
        // Only touch the clipboard if it still holds what we put there; the
        // user may have copied something else meanwhile.
        if Self::peek(adapter, port).await != Peek::Text(typed.to_string()) {
            return false;
        }
        let general = idevice::core_device::GENERAL_PASTEBOARD;
        let wrote = match &self.before {
            Peek::Text(text) => Self::set_text(adapter, port, text, true).await.is_ok(),
            Peek::Image(uti, bytes) => match Self::connect(adapter, port).await {
                Ok(mut clip) => {
                    matches!(
                        tokio::time::timeout(Duration::from_secs(8), clip.set_image(bytes, uti, general)).await,
                        Ok(Ok(()))
                    )
                }
                Err(_) => false,
            },
            // The clipboard was empty, or what was there is gone: either way
            // the typed text does not stay behind.
            Peek::Empty | Peek::AppContent | Peek::Unknown => {
                let _ = Self::set_text(adapter, port, "", true).await;
                return matches!(self.before, Peek::Empty);
            }
        };
        if !wrote {
            return false;
        }
        match (Self::peek(adapter, port).await, &self.before) {
            (Peek::Text(now), Peek::Text(old)) => &now == old,
            (Peek::Image(..), Peek::Image(..)) => true,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tap_tests {
    use super::*;
    use crate::reply::envelope;

    fn screen() -> Screen {
        serde_json::from_value(json!({
            "width": 390, "height": 844, "apps": [],
            "elements": [
                {"id": "tab", "role": "tab", "label": "Benefits"},
                {"id": "title", "role": "header", "label": "Home"},
                {"id": "ad", "role": "text", "label": "A"},
            ]
        })).unwrap()
    }

    #[test]
    fn omitted_and_explicit_single_finger_taps_and_swipes_keep_the_original_path() {
        let on = screen().canvas(Space::Screen);
        let at = (80.0, 200.0);
        for fingers in [None, Some(1)] {
            let mut args = TapArgs { fingers, ..Default::default() };
            assert!(matches!(args.gesture(on.clone(), at).unwrap(),
                Gesture::Tap { hold, .. } if hold == Duration::from_millis(50)));
            args.double = true;
            assert!(matches!(args.gesture(on.clone(), at).unwrap(), Gesture::DoubleTap { .. }));
            let swipe = Session::swipe_gesture(
                on.clone(),
                at,
                (180.0, 500.0),
                Duration::from_millis(250),
                Motion::Flick,
                fingers.unwrap_or(1),
            )
            .unwrap();
            assert!(matches!(swipe, Gesture::Drag { motion: Motion::Flick, .. }));
        }
    }

    fn result(after: Option<&Screen>, expect: Option<&str>, no_wait: bool) -> Value {
        let before = screen();
        let selector = expect.map(|s| Selector::parse(s).unwrap());
        let fields = fields! {
            "sent": true,
            "verified": after.is_some(),
            "screen_changed": after.is_some_and(|s| s.signature() != before.signature()),
        };
        envelope(tap_result(fields, before.by_id("tab"), after, selector.as_ref(), no_wait), Instant::now())
    }

    #[test]
    fn ax_requires_a_visible_enabled_object_of_the_front_app() {
        let mut s = screen();
        s.apps = serde_json::from_value(json!([{"pid": 1}])).unwrap();
        let key = ObjKey { pid: 1, object_id: 23 };
        let mut el = s.elements[0].clone();
        el.pid = 1;
        el.frame = Rect::parse("{{10, 10}, {60, 32}}");
        assert_eq!(ax_action_key(&s, &el).unwrap_err().code, "ax_invalid_target");
        el.key = Some(key);
        assert_eq!(ax_action_key(&s, &el).unwrap(), key);
        el.enabled = false;
        assert_eq!(ax_action_key(&s, &el).unwrap_err().code, "disabled");
        el.enabled = true;
        el.on_screen = false;
        assert!(ax_action_key(&s, &el).is_err());
        el.on_screen = true;
        el.pid = 2;
        assert!(ax_action_key(&s, &el).is_err());
        el.pid = 1;
        el.role = "application".into();
        assert!(ax_action_key(&s, &el).is_err());
    }

    #[tokio::test]
    async fn invalid_ax_options_never_open_an_input_session() {
        let mut session = Session::new("test".into(), Default::default());
        for args in [
            json!({"target":"10,20","ax":true}),
            json!({"target":{"x":10,"y":20},"ax":true}),
            json!({"target":"Back","ax":true,"long_ms":100}),
            json!({"target":"Back","ax":true,"double":true}),
        ] {
            let fail = session.cmd_tap(serde_json::from_value(args).unwrap()).await.unwrap_err();
            assert_eq!(fail.code, "invalid_argument");
            assert_eq!(fail.outcome, crate::reply::Outcome::NotSent);
        }
        for args in [
            json!({"direction":"down","ax_at":"List","max":2}),
            json!({"direction":"up","ax_at":"List","until":"Row"}),
        ] {
            let fail = session.cmd_scroll(serde_json::from_value(args).unwrap()).await.unwrap_err();
            assert_eq!(fail.code, "invalid_argument");
        }
    }

    #[test]
    fn unrelated_changes_do_not_confirm_a_tap() {
        let mut after = screen();
        after.elements[2].label = Some("B".into());
        let out = result(Some(&after), None, false);
        assert_eq!(out["screen_changed"], true);
        assert_eq!(out["warning"]["code"], "tab_not_selected");
        let out = result(Some(&after), Some("role=header label=Benefits"), false);
        assert_eq!(out["ok"], false);
        assert_eq!(out["outcome"], "unknown");
        assert_eq!(out["error"]["code"], "tap_expectation_unmet");
        assert_eq!(out["sent"], true);
        assert_eq!(out["verified"], true);
        assert_eq!(out["expect_met"], false);
        after.elements[1].label = Some("Benefits".into());
        let out = result(Some(&after), Some("role=header label=Benefits"), false);
        assert_eq!(out["ok"], true);
        assert_eq!(out["expect_met"], true);
    }

    #[test]
    fn selection_alone_counts_and_no_wait_skips_unchanged_warnings() {
        let mut after = screen();
        assert!(result(Some(&after), None, true).get("warning").is_none());
        after.elements[0].selected = true;
        let out = result(Some(&after), None, false);
        assert_eq!(out["screen_changed"], true);
        assert!(out.get("warning").is_none());
    }

    #[test]
    fn missing_read_and_unchanged_screen_are_distinct() {
        let out = result(None, None, false);
        assert_eq!(out["verified"], false);
        assert_eq!(out["warning"]["code"], "tap_unreadable");
        assert_eq!(result(None, Some("Home"), false)["outcome"], "unknown");
        let fields = fields! { "screen_changed": false, "verified": true, "sent": true };
        let out = tap_result(fields, None, Some(&screen()), None, false).unwrap();
        assert_eq!(out["warning"]["code"], "screen_unchanged");
    }

    #[test]
    fn only_omitted_selectors_disable_expect_or_ax_scroll() {
        assert!(parse_args::<TapArgs>(&json!({"target":"Back"})).unwrap().expect.is_none());
        assert!(parse_args::<ScrollArgs>(&json!({"direction":"up"})).unwrap().ax_at.is_none());
        let tap = parse_args::<TapArgs>(&json!({"target":"Back","expect":null})).unwrap_err();
        let scroll = parse_args::<ScrollArgs>(&json!({"direction":"down","ax_at":null})).unwrap_err();
        for fail in [tap, scroll] {
            assert_eq!(fail.code, "invalid_argument");
            assert_eq!(fail.outcome, crate::reply::Outcome::NotSent);
        }
    }

    #[test]
    fn invalid_expectations_fail_before_input() {
        let mut args = TapArgs { expect: Some(json!({})), ..Default::default() };
        assert_eq!(args.expectation().unwrap_err().outcome, crate::reply::Outcome::NotSent);
        args.expect = Some(json!({"id": "destination"}));
        assert!(args.expectation().unwrap().unwrap().needs_identifier());
        args.no_wait = true;
        assert_eq!(args.expectation().unwrap_err().outcome, crate::reply::Outcome::NotSent);
    }
}

#[cfg(test)]
mod type_tests {
    use super::*;
    use crate::reply::envelope;

    fn field(before: Option<&str>) -> Element {
        serde_json::from_value(json!({
            "id": "original", "role": "text_field", "value": before, "focused": true,
        }))
        .unwrap()
    }

    fn result(
        args: &TypeArgs,
        before: Option<&str>,
        after: Option<&str>,
        screen: Option<bool>,
    ) -> Value {
        let field = field(before);
        let observed = TypeObservation::new(args, field.value.clone(), after.map(String::from));
        let submit = args.submit && observed.can_submit();
        envelope(
            observed.result(args, &field, true, Some(submit), screen, None),
            Instant::now(),
        )
    }

    #[test]
    fn changed_values_are_observations_not_exact_text_matches() {
        for value in ["30000", "₩ 30,000", "•••••", "corrected text", " \n "] {
            let args = TypeArgs {
                text: "30000".into(),
                submit: true,
                ..Default::default()
            };
            let out = result(&args, Some(""), Some(value), Some(true));
            assert_eq!(out["ok"], true, "{out}");
            assert_eq!(out["outcome"], "done");
            assert_eq!(out["verified"], true);
            assert_eq!(out["value_before"], "");
            assert_eq!(out["value"], value);
            assert_eq!(out["value_changed"], true);
            assert_eq!(out["screen_changed"], true);
            assert_eq!(out["submit_sent"], true);
            assert!(out.get("warning").is_none());
        }
    }

    #[test]
    fn unchanged_paste_warns_without_claiming_permission_was_denied() {
        let args = TypeArgs {
            text: "테스트 문장".into(),
            ..Default::default()
        };
        for value in ["", "old text", "•••••"] {
            let out = result(&args, Some(value), Some(value), Some(false));
            assert_eq!(out["ok"], true);
            assert_eq!(out["outcome"], "done");
            assert_eq!(out["sent"], true);
            assert_eq!(out["verified"], true, "verified still means read back");
            assert_eq!(out["value_changed"], false);
            assert_eq!(out["screen_changed"], false);
            assert_eq!(out["warning"]["code"], "value_unchanged");
            assert!(
                out["warning"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("may not")
            );
            assert!(out["warning"]["hint"].as_str().is_some());
        }
        // A dialog or another part of the screen may change while the field does not.
        let out = result(&args, Some(""), Some(""), Some(true));
        assert_eq!(out["value_changed"], false);
        assert_eq!(out["screen_changed"], true);
        assert!(out.get("warning").is_some());
    }

    #[test]
    fn unreadable_and_uncomparable_values_do_not_become_empty_strings() {
        let args = TypeArgs {
            text: "hello".into(),
            ..Default::default()
        };
        let out = result(&args, Some("old"), None, None);
        assert_eq!(out["ok"], true);
        assert_eq!(out["verified"], false);
        assert!(out["value"].is_null());
        assert!(out["value_changed"].is_null());
        assert!(out["screen_changed"].is_null());
        assert_eq!(out["warning"]["code"], "value_unreadable");
        let out = result(&args, None, Some("hello"), Some(true));
        assert_eq!(out["verified"], true);
        assert!(out["value_before"].is_null());
        assert!(out["value_changed"].is_null());
        assert_eq!(out["warning"]["code"], "value_change_unknown");
        // A readable field does not imply a complete screen comparison succeeded.
        let out = result(&args, Some(""), Some("hello"), None);
        assert_eq!(out["verified"], true);
        assert!(out["screen_changed"].is_null());
    }

    #[test]
    fn submit_is_withheld_when_the_input_effect_needs_review() {
        let args = TypeArgs {
            text: "hello".into(),
            submit: true,
            ..Default::default()
        };
        for (before, after, code) in [
            (Some(""), Some(""), "value_unchanged"),
            (Some("old"), Some("old"), "value_unchanged"),
            (Some("old"), None, "value_unreadable"),
            (None, Some("hello"), "value_change_unknown"),
            (Some("old"), Some(""), "value_empty"),
        ] {
            let out = result(&args, before, after, Some(false));
            assert_eq!(out["ok"], false, "{out}");
            assert_eq!(out["outcome"], "unknown");
            assert_eq!(out["sent"], true);
            assert_eq!(out["submit_sent"], false);
            assert_eq!(out["error"]["code"], "type_not_verified");
            assert_eq!(out["warning"]["code"], code);
            assert_eq!(out["value"], json!(after));
            assert_eq!(out["clipboard_restored"], true);
        }
    }

    #[test]
    fn clear_and_identical_replacement_are_reported_separately() {
        let mut args = TypeArgs {
            clear: true,
            submit: true,
            ..Default::default()
        };
        for before in [Some(""), Some("old"), None] {
            let out = result(&args, before, Some(""), Some(false));
            assert_eq!(out["ok"], true);
            assert_eq!(out["submit_sent"], true);
            assert!(out.get("warning").is_none());
        }
        let out = result(&args, Some("old"), Some("old"), Some(false));
        assert_eq!(out["warning"]["code"], "clear_not_observed");
        assert_eq!(out["submit_sent"], false);
        // Replacing with identical text can be intentional, but it does not
        // establish whether paste worked. The caller must inspect before Return.
        args.text = "same".into();
        let out = result(&args, Some("same"), Some("same"), Some(false));
        assert_eq!(out["outcome"], "unknown");
        assert_eq!(out["warning"]["code"], "value_unchanged");
    }

    #[test]
    fn failed_return_keeps_observations_and_does_not_claim_it_was_unsent() {
        let args = TypeArgs {
            text: "hello".into(),
            submit: true,
            ..Default::default()
        };
        let field = field(Some(""));
        let observed = TypeObservation::new(&args, field.value.clone(), Some("hello".into()));
        let out = envelope(
            observed.result(
                &args,
                &field,
                false,
                None,
                None,
                Some("write failed".into()),
            ),
            Instant::now(),
        );
        assert_eq!(out["outcome"], "unknown");
        assert_eq!(out["error"]["code"], "input_failed");
        assert!(out["submit_sent"].is_null());
        assert_eq!(out["value_changed"], true);
        assert_eq!(out["clipboard_restored"], false);
    }
}

#[cfg(test)]
mod empty_app_tests {
    use super::*;
    use crate::ax::tree::AppInfo;

    fn element(pid: i64, role: &str) -> Element {
        serde_json::from_value(json!({"id": format!("{pid}{role}"), "role": role, "pid": pid})).unwrap()
    }

    fn screen(app: AppInfo, elements: Vec<Element>) -> Screen {
        Screen { width: 430.0, height: 932.0, apps: vec![app], elements, display: None, display_unknown: None }
    }

    fn app(pid: i64, name: Option<&str>) -> AppInfo {
        AppInfo { pid, name: name.map(String::from), bundle_id: None }
    }

    #[test]
    fn an_app_with_only_its_application_element_is_empty() {
        let s = screen(app(2583, Some("국세청 홈택스")), vec![element(2583, "application")]);
        assert!(front_app_empty(&s));
    }

    #[test]
    fn an_app_with_any_other_element_is_not_empty() {
        let s = screen(
            app(2583, Some("국세청 홈택스")),
            vec![element(2583, "application"), element(2583, "link")],
        );
        assert!(!front_app_empty(&s));
    }

    #[test]
    fn elements_of_another_process_do_not_count_for_the_app_in_front() {
        let s = screen(
            app(2583, Some("국세청 홈택스")),
            vec![element(2583, "application"), element(37, "button")],
        );
        assert!(front_app_empty(&s));
    }

    #[test]
    fn a_web_view_under_the_app_counts_although_its_pid_differs() {
        let mut web = element(2638, "button");
        web.app_pid = Some(2583);
        let s = screen(app(2583, Some("국세청 홈택스")), vec![element(2583, "application"), web]);
        assert!(!front_app_empty(&s));
    }

    #[test]
    fn retain_front_app_keeps_the_web_view_and_drops_other_apps() {
        let mut web = element(2638, "button");
        web.app_pid = Some(2583);
        let mut s = screen(
            app(2583, Some("국세청 홈택스")),
            vec![element(2583, "application"), web, element(37, "application"), element(37, "button")],
        );
        s.apps.push(app(37, None));
        s.retain_front_app();
        let pids: Vec<i64> = s.elements.iter().map(|e| e.pid).collect();
        assert_eq!(pids, vec![2583, 2638]);
        assert_eq!(s.apps.len(), 1);
    }

    #[test]
    fn system_screens_are_left_alone() {
        let s = screen(app(37, None), vec![element(37, "application")]);
        assert!(!front_app_empty(&s));
    }

    #[test]
    fn the_warning_says_how_long_it_looked_and_what_to_do() {
        let w = empty_app_warning(Duration::from_millis(3200));
        assert_eq!(w["code"], "no_elements");
        assert!(w["message"].as_str().unwrap().contains("3.2 s"));
        assert!(w["hint"].as_str().is_some_and(|h| !h.is_empty()));
    }
}

#[cfg(test)]
mod display_warning_tests {
    use super::*;

    #[test]
    fn a_reading_that_could_not_tell_the_display_says_why_and_what_to_do() {
        let warning = display_warning("display info: no answer within 5 s");
        assert_eq!(warning["code"], "display_unknown");
        assert!(warning["message"].as_str().unwrap().contains("no answer within 5 s"));
        assert!(warning["hint"].as_str().is_some_and(|hint| !hint.is_empty()));
    }
}

#[cfg(test)]
mod clipboard_tests {
    use super::app_provided;

    fn kinds(k: &[&str]) -> Vec<String> {
        k.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn notes_copy_is_app_content() {
        // What ⌘C in Notes put on the clipboard (2026-11-11).
        assert!(app_provided(&kinds(&[
            "public.utf8-plain-text",
            "com.apple.notes.richtext",
            "com.apple.webarchive",
            "com.apple.flat-rtfd",
            "iOS rich content paste pasteboard type",
            "public.html",
            "net.daringfireball.markdown",
            "public.rtf",
        ])));
    }

    #[test]
    fn what_iph_puts_there_is_not() {
        // `set_text` writes these three kinds.
        assert!(!app_provided(&kinds(&["public.utf8-plain-text", "public.plain-text", "public.text"])));
        assert!(!app_provided(&kinds(&["public.png"])));
    }
}

#[cfg(test)]
mod launch_tests {
    use super::LaunchArgs;
    use crate::actions::parse_args;
    use serde_json::json;

    fn parse(v: serde_json::Value) -> Result<LaunchArgs, crate::reply::Fail> {
        parse_args::<LaunchArgs>(&v)
    }

    #[test]
    fn a_plain_launch_sends_nothing_extra() {
        let a = parse(json!({"app": "x"})).unwrap();
        assert!(!a.kill_existing());
        assert!(a.environment_dictionary().is_none());
    }

    #[test]
    fn arguments_or_environment_imply_a_restart() {
        let a = parse(json!({"app": "x", "arguments": ["-k", "v"]})).unwrap();
        assert!(a.kill_existing() && !a.restart);
        let b = parse(json!({"app": "x", "environment": {"TZ": "UTC"}})).unwrap();
        assert!(b.kill_existing());
        let dict = b.environment_dictionary().unwrap();
        assert_eq!(dict.get("TZ").and_then(|v| v.as_string()), Some("UTC"));
    }

    #[test]
    fn environment_values_may_hold_an_equals_sign() {
        let a = parse(json!({"app": "x", "environment": {"K": "a=b"}})).unwrap();
        assert!(a.validate().is_ok());
    }

    #[test]
    fn environment_names_are_checked() {
        for name in ["", "A=B"] {
            let a = parse(json!({"app": "x", "environment": {name: "v"}})).unwrap();
            assert_eq!(a.validate().unwrap_err().code, "invalid_argument");
        }
    }

    #[test]
    fn a_non_string_value_is_rejected_at_the_boundary() {
        assert_eq!(parse(json!({"app": "x", "environment": {"A": 1}})).unwrap_err().code, "invalid_argument");
        assert_eq!(parse(json!({"app": "x", "environment": ["A=1"]})).unwrap_err().code, "invalid_argument");
        assert_eq!(parse(json!({"app": "x", "arguments": "-a"})).unwrap_err().code, "invalid_argument");
        assert_eq!(parse(json!({"app": "x", "arguments": [1]})).unwrap_err().code, "invalid_argument");
    }
}

#[cfg(test)]
mod pinch_tests {
    use super::*;
    use crate::{config::Config, reply::Outcome};

    fn args(v: Value) -> PinchArgs {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_direction_means_a_scale() {
        assert_eq!(args(json!({"direction": "in"})).motion().unwrap(), (0.5, 0.0));
        assert_eq!(args(json!({"direction": "out"})).motion().unwrap(), (2.0, 0.0));
        assert_eq!(args(json!({"direction": "out", "rotate": -30})).motion().unwrap(), (2.0, -30.0));
        assert_eq!(args(json!({"scale": 1.5, "rotate": 90})).motion().unwrap(), (1.5, 90.0));
        assert_eq!(args(json!({"rotate": 45})).motion().unwrap(), (1.0, 45.0));
    }

    #[test]
    fn arguments_that_cannot_make_a_gesture_are_invalid() {
        for bad in [
            json!({}),
            json!({"scale": 1}),
            json!({"direction": "out", "scale": 2}),
            json!({"direction": "sideways"}),
            json!({"scale": 0.2}),
            json!({"scale": 5}),
            json!({"rotate": 181}),
            json!({"direction": "in", "rotate": -181}),
        ] {
            let fail = args(bad.clone()).motion().unwrap_err();
            assert_eq!((fail.code.as_str(), fail.outcome), ("invalid_argument", Outcome::NotSent), "{bad}");
        }
        assert!(serde_json::from_value::<PinchArgs>(json!({"scale": 2, "zoom": 1})).is_err());
    }

    #[tokio::test]
    async fn a_bad_request_fails_before_the_phone_is_asked_for_anything() {
        let mut s = Session::new("00000000-TESTONLY-NOPHONE".into(), Config::default());
        for bad in [json!({}), json!({"direction": "in", "scale": 2}), json!({"scale": 9})] {
            let fail = s.cmd_pinch(args(bad.clone())).await.unwrap_err();
            assert_eq!((fail.code.as_str(), fail.outcome), ("invalid_argument", Outcome::NotSent), "{bad}");
        }
        let fail = s.cmd_pinch(args(json!({"direction": "in", "at": 7}))).await.unwrap_err();
        assert_eq!(fail.outcome, Outcome::NotSent);
    }
}

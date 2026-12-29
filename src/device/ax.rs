//! Subscription to the phone's accessibility tree.
//!
//! One DTX connection to `…axAuditDaemon.remoteAXService`.
//!
//! What the phone does (iOS 27.0.1, measured 2026-11-10):
//! - `clientNeedsAccessibility:` (true) asks for a dump of the whole screen.
//!   The answer comes in two passes: the first about 1.1 s after the request
//!   on a still screen (up to several seconds while something animates), the
//!   second about 0.5 s later.
//! - The 1.1 s is a quiet period that every new request restarts. Requests
//!   sent every second never get an answer. So: one request, then wait.
//! - After a navigation in Settings the phone sent nothing on its own; a
//!   fresh reading is a new request on the same connection. Some apps do make
//!   the phone send dumps unasked (Calculator on every key, Notes when the
//!   keyboard comes or goes). Those lag behind what triggered them, so one
//!   can arrive after a later request and look like its answer.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow};
use idevice::{
    dvt::{message::AuxValue, remote_server::RemoteServerClient},
    rsd::RsdHandshake,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::ax::{
    archive::Ka,
    dump::{Answer, Dump, DumpKind, ObjKey, Payload},
    request,
};
use crate::tcp::handle::AdapterHandle;

pub const SERVICE: &str = "com.apple.accessibility.axAuditDaemon.remoteAXService";
/// The phone never answers a request sooner than this (about 1.1 s typical).
pub const ANSWER_AT_LEAST: Duration = Duration::from_millis(700);
const SUBSCRIBE: &str = "clientNeedsAccessibility:";
const PUSH: &str = "processDataFromRemoteDevice:";
const ASK: &str = "processDataFromHost:";

#[derive(Default)]
pub struct AxState {
    /// Number of first-pass dumps received so far.
    pub seq: u64,
    pub initial: Option<Arc<Dump>>,
    /// When the latest first-pass dump arrived.
    pub initial_at: Option<Instant>,
    /// Arrival times of the most recent first-pass dumps.
    pub arrivals: std::collections::VecDeque<Instant>,
    /// When the last request went out, and whether its answer is still due.
    pub asked_at: Option<Instant>,
    pub answer_due: bool,
    /// Local continuation key, never sent to the device. DTX pushes do not
    /// identify the subscribe call that prompted them.
    request_id: uuid::Uuid,
    /// Keep the accepted first pass separate from unsolicited updates to
    /// the live cache. Two pushes can land before a waiter runs again.
    reply: Option<(Instant, u64, Arc<Dump>)>,
    unparsed_at_request: u64,
    // An additional pass can appear without a usable initial pass.
    // It may also belong to a previous request, so never treat it as ready.
    saw_additional: bool,
    /// When the phone last sent a first-pass dump nobody asked for.
    pub unasked_at: Option<Instant>,
    /// Payloads the parser gave up on.
    pub unparsed: u64,
    /// `seq` of the reading that `full` belongs to.
    pub full_seq: u64,
    /// First pass merged with the second pass (identifiers, hints).
    pub full: Option<Arc<Dump>>,
    /// Dumps that arrived without any element (seen during animations).
    pub empty: u64,
    /// Last empty arrival and time spent awaiting subsequent empty replies.
    empty_run: Option<(Instant, Duration)>,
    pub closed: bool,
    /// Answers to `ask`, newest last, until the asker takes them.
    pub answers: std::collections::VecDeque<(Instant, Answer)>,
}

enum Cmd {
    Subscribe,
    Ask(Vec<u8>),
    Action(Vec<u8>, oneshot::Sender<Option<bool>>),
}

/// `IPH_TRACE=1` logs every request and dump with a millisecond clock, to the
/// daemon's log.
pub fn trace(msg: impl FnOnce() -> String) {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    static START: OnceLock<Instant> = OnceLock::new();
    if *ON.get_or_init(|| std::env::var("IPH_TRACE").is_ok_and(|v| v == "1")) {
        let t = START.get_or_init(Instant::now).elapsed().as_millis();
        eprintln!("[trace {t:>8}] {}", msg());
    }
}

pub(crate) struct Pending {
    pub id: uuid::Uuid,
    pub at: Instant,
    pub state: &'static str,
    pub unparsed: u64,
}

pub struct AxSub {
    cmd: mpsc::UnboundedSender<Cmd>,
    state: Arc<Mutex<AxState>>,
    changed: watch::Receiver<u64>,
    task: tokio::task::JoinHandle<()>,
    /// When the connection's first request went out.
    pub opened: Instant,
}

impl Drop for AxSub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl AxSub {
    pub async fn open(adapter: &mut AdapterHandle, rsd: &RsdHandshake) -> Result<Self> {
        let port = rsd
            .services
            .get(SERVICE)
            .ok_or_else(|| anyhow!("the phone does not offer {SERVICE}"))?
            .port;
        let stream = adapter.connect(port).await?;
        let mut dtx = RemoteServerClient::new(stream);
        trace(|| "ax subscribe (open)".into());
        subscribe(&mut dtx).await?;
        let opened = Instant::now();

        let state = Arc::new(Mutex::new(AxState {
            asked_at: Some(opened),
            answer_due: true,
            request_id: uuid::Uuid::new_v4(),
            ..Default::default()
        }));
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Cmd>();
        let (changed_tx, changed_rx) = watch::channel(0u64);
        let task_state = state.clone();
        let task = tokio::spawn(async move {
            let mut ticks = 0u64;
            let mut action_reply = None;
            loop {
                tokio::select! {
                    cmd = cmd_rx.recv() => match cmd {
                        Some(Cmd::Subscribe) => {
                            trace(|| "ax request".into());
                            if subscribe(&mut dtx).await.is_err() {
                                break;
                            }
                        }
                        Some(Cmd::Ask(bytes)) => {
                            trace(|| "ax ask".into());
                            let sent = dtx
                                .call_method(0, Some(ASK), Some(vec![AuxValue::Array(bytes)]), false)
                                .await;
                            if sent.is_err() {
                                break;
                            }
                        }
                        Some(Cmd::Action(bytes, reply)) => {
                            if reply.is_closed() {
                                continue;
                            }
                            if action_reply.is_some() {
                                break;
                            }
                            action_reply = Some(reply);
                            if dtx.call_method(0, Some(ASK), Some(vec![AuxValue::Array(bytes)]), false).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    },
                    msg = dtx.read_message(0) => {
                        let Ok(msg) = msg else { break };
                        let is_push = matches!(&msg.data, Some(plist::Value::String(s)) if s == PUSH);
                        if !is_push {
                            continue;
                        }
                        let Some(AuxValue::Array(bytes)) =
                            msg.aux.and_then(|a| a.values.into_iter().next())
                        else {
                            continue;
                        };
                        let arrived = Instant::now();
                        debug_keep(&bytes, false);
                        let size = bytes.len();
                        // Off the async threads: a payload that takes long to
                        // unfold must not stall the tunnel and the timers.
                        let parsed = tokio::task::spawn_blocking(move || {
                            let r = Payload::parse(&bytes);
                            (r, bytes)
                        })
                        .await;
                        let dump = match parsed {
                            Ok((Ok(Payload::Dump(dump)), _)) => dump,
                            Ok((Ok(Payload::Notification(n)), _)) => {
                                trace(|| format!("ax notification {n} bytes={size}"));
                                continue;
                            }
                            Ok((Ok(Payload::ActionResult(accepted)), _)) => {
                                if let Some(reply) = action_reply.take() {
                                    let _ = reply.send(accepted);
                                }
                                continue;
                            }
                            Ok((Ok(Payload::Answer(a)), _)) => {
                                trace(|| format!("ax answer attribute={} bytes={size}", a.attribute));
                                let mut s = task_state.lock().unwrap();
                                s.answers.push_back((arrived, a));
                                while s.answers.len() > 32 {
                                    s.answers.pop_front();
                                }
                                drop(s);
                                ticks += 1;
                                let _ = changed_tx.send(ticks);
                                continue;
                            }
                            Ok((Err(e), bytes)) => {
                                debug_keep(&bytes, true);
                                eprintln!("[{}] accessibility payload of {size} bytes not understood: {e:#}", crate::clock::now_utc());
                                let mut s = task_state.lock().unwrap();
                                s.empty_run = None;
                                s.unparsed += 1;
                                ticks += 1;
                                let _ = changed_tx.send(ticks);
                                continue;
                            }
                            Err(_) => {
                                let mut s = task_state.lock().unwrap();
                                s.empty_run = None;
                                s.unparsed += 1;
                                continue;
                            }
                        };
                        trace(|| format!("ax dump {:?} elements={} bytes={size}", dump.kind, dump.elements.len()));
                        if accept(&task_state, dump, arrived) {
                            ticks += 1;
                            let _ = changed_tx.send(ticks);
                        }
                    }
                }
            }
            task_state.lock().unwrap().closed = true;
            ticks += 1;
            let _ = changed_tx.send(ticks);
        });

        Ok(Self {
            cmd: cmd_tx,
            state,
            changed: changed_rx,
            task,
            opened,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap().closed
    }

    pub fn request(&self) -> Result<Instant> {
        self.request_or_join(None)
    }

    pub(crate) fn matches_request(&self, id: uuid::Uuid) -> bool {
        let s = self.state.lock().unwrap();
        !s.closed && !id.is_nil() && s.request_id == id
    }

    /// Invalidate late replies before input. An outstanding request also
    /// needs a new channel, since its pushes carry no correlation ID.
    pub(crate) fn invalidate_request(&self) -> bool {
        let mut s = self.state.lock().unwrap();
        s.request_id = uuid::Uuid::nil();
        s.reply = None;
        s.empty_run = None;
        s.answer_due
    }

    pub(crate) fn reply_freshness(&self, seq: u64) -> Option<(Duration, bool)> {
        let s = self.state.lock().unwrap();
        let (at, answered, _) = s.reply.as_ref()?;
        (*answered == seq).then(|| (at.elapsed(), s.seq > seq))
    }

    pub(crate) fn empty_wait(&self) -> Duration {
        let s = self.state.lock().unwrap();
        if s.closed || s.answer_due {
            return Duration::ZERO;
        }
        s.empty_run.map_or(Duration::ZERO, |(_, waited)| waited)
    }

    pub(crate) fn pending(&self) -> Option<Pending> {
        let s = self.state.lock().unwrap();
        let at = s.asked_at.filter(|_| s.answer_due && !s.closed)?;
        let unparsed = s.unparsed - s.unparsed_at_request;
        let state = if unparsed > 0 {
            "unparsed"
        } else if s.saw_additional {
            "additional_only"
        } else {
            "waiting"
        };
        Some(Pending { id: s.request_id, at, state, unparsed })
    }

    /// A waiter timing out does not cancel the phone's work. Check and
    /// enqueue under the same lock as accept(), including the race where
    /// the dump landed between two IPC calls from the same reader.
    pub(crate) fn request_or_join(&self, resume: Option<uuid::Uuid>) -> Result<Instant> {
        let mut s = self.state.lock().unwrap();
        if s.closed {
            return Err(anyhow!("accessibility connection closed"));
        }
        if let Some(at) = s.asked_at
            && (s.answer_due || resume == Some(s.request_id))
        {
            trace(|| format!("ax join {} ms after request", at.elapsed().as_millis()));
            return Ok(at);
        }
        let now = Instant::now();
        s.saw_additional = false;
        s.unparsed_at_request = s.unparsed;
        self.cmd.send(Cmd::Subscribe).map_err(|_| anyhow!("accessibility connection closed"))?;
        s.reply = None;
        s.asked_at = Some(now);
        s.request_id = uuid::Uuid::new_v4();
        s.answer_due = true;
        Ok(now)
    }

    /// True when the phone sent a dump nobody asked for at or after `since`.
    pub fn unasked_since(&self, since: Instant) -> bool {
        self.state.lock().unwrap().unasked_at.is_some_and(|t| t >= since)
    }

    pub fn unparsed_count(&self) -> u64 {
        self.state.lock().unwrap().unparsed
    }

    /// Wait for a first-pass dump that arrived at or after `earliest`.
    pub async fn wait_arrived(&mut self, earliest: Instant, timeout: Duration) -> Option<(u64, Arc<Dump>)> {
        let deadline = Instant::now().checked_add(timeout)?;
        loop {
            {
                let s = self.state.lock().unwrap();
                if let Some((at, seq, dump)) = &s.reply
                    && *at >= earliest
                {
                    return Some((*seq, dump.clone()));
                }
                if s.closed || !s.answer_due {
                    return None;
                }
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            match tokio::time::timeout(left, self.changed.changed()).await {
                Ok(Ok(())) => {}
                _ => return None,
            }
        }
    }

    /// Ask for one attribute of one element. The phone answers in tens of
    /// milliseconds and, unlike a dump, does not wait for the screen to be
    /// still. `Some(Ka::Null)` means the element has no such attribute (or is
    /// gone); `None` that no answer came within `timeout`.
    pub async fn ask(&mut self, key: ObjKey, attribute: i64, timeout: Duration) -> Option<Ka> {
        let asked = Instant::now();
        self.cmd.send(Cmd::Ask(request::attribute(key, attribute))).ok()?;
        let deadline = asked + timeout;
        loop {
            {
                let mut s = self.state.lock().unwrap();
                let hit = s.answers.iter().position(|(at, a)| {
                    *at >= asked && a.attribute == attribute && a.key == Some(key)
                });
                if let Some(i) = hit {
                    return s.answers.remove(i).map(|(_, a)| a.value);
                }
                if s.closed {
                    return None;
                }
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            match tokio::time::timeout(left, self.changed.changed()).await {
                Ok(Ok(())) => {}
                _ => return None,
            }
        }
    }

    /// Consume the channel while waiting. If the future is cancelled or the
    /// response is missing, a late reply must never confirm a later action.
    pub(crate) async fn perform(
        self,
        key: ObjKey,
        action: request::Action,
    ) -> crate::reply::Res<Self> {
        use crate::reply::Fail;
        let (tx, rx) = oneshot::channel();
        let bytes = request::action(key, action);
        crate::ipc::check_client()?;
        self.cmd.send(Cmd::Action(bytes, tx))
            .map_err(|_| Fail::not_sent("ax_unavailable", "the accessibility connection closed before the action"))?;
        let answer = crate::ipc::wait(tokio::time::timeout(Duration::from_secs(5), rx)).await?;
        let failure = match answer {
            Ok(Ok(Some(true))) => return Ok(self),
            Ok(Ok(Some(false))) => Fail::unknown("ax_action_rejected", "the accessibility action returned an error or false")
                .with("sent", true).with("ax_accepted", false),
            _ => Fail::unknown("ax_action_unconfirmed", "no definitive response to the accessibility action"),
        };
        Err(failure.with("input_method", "ax").hint(crate::i18n::t(
            "자동으로 다시 누르지 말고 화면에서 결과를 확인하세요.",
            "Check the screen before taking another action. Do not automatically retry.",
        )))
    }

    pub fn seq(&self) -> u64 {
        self.state.lock().unwrap().seq
    }

    pub fn empty_count(&self) -> u64 {
        self.state.lock().unwrap().empty
    }

    /// Latest first-pass dump with its sequence number and age.
    pub fn latest(&self) -> Option<(u64, Arc<Dump>, Duration)> {
        let s = self.state.lock().unwrap();
        Some((s.seq, s.initial.clone()?, s.initial_at?.elapsed()))
    }

    /// When the latest first-pass dump arrived.
    pub fn latest_arrival(&self) -> Option<Instant> {
        self.state.lock().unwrap().initial_at
    }

    /// How many first-pass dumps arrived at or after `since`.
    pub fn initials_since(&self, since: Instant) -> usize {
        self.state.lock().unwrap().arrivals.iter().filter(|t| **t >= since).count()
    }

    /// Latest dump with second-pass attributes, if it belongs to reading `seq`.
    pub fn full(&self, seq: u64) -> Option<Arc<Dump>> {
        let s = self.state.lock().unwrap();
        (s.full_seq == seq).then(|| s.full.clone()).flatten()
    }

    /// Wait for the second pass of reading `seq`.
    pub async fn wait_full(&mut self, seq: u64, timeout: Duration) -> Option<Arc<Dump>> {
        let deadline = Instant::now() + timeout;
        loop {
            {
                let s = self.state.lock().unwrap();
                if s.full_seq == seq
                    && let Some(d) = s.full.clone() {
                        return Some(d);
                    }
                // A newer reading replaced this one; its second pass will not come.
                if s.seq > seq || s.closed {
                    return None;
                }
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            match tokio::time::timeout(left, self.changed.changed()).await {
                Ok(Ok(())) => {}
                _ => return None,
            }
        }
    }
}

/// `IPH_DUMP_DIR=<dir>` keeps the last few raw payloads on disk before they
/// are parsed, to study a payload that the parser chokes on. The payloads
/// hold whatever is on the phone's screen: use it on test screens only and
/// delete the files afterwards.
fn debug_keep(bytes: &[u8], failed: bool) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let Ok(dir) = std::env::var("IPH_DUMP_DIR") else {
        return;
    };
    if failed {
        let n = N.load(Ordering::Relaxed);
        let _ = std::fs::write(format!("{dir}/failed-{n}.raw.bin"), bytes);
        return;
    }
    let n = N.fetch_add(1, Ordering::Relaxed);
    let _ = std::fs::write(format!("{dir}/payload-{}.raw.bin", n % 8), bytes);
    trace(|| format!("ax payload #{n} bytes={} kept as payload-{}", bytes.len(), n % 8));
}

async fn subscribe(dtx: &mut RemoteServerClient<Box<dyn idevice::ReadWrite>>) -> Result<()> {
    dtx.call_method(
        0,
        Some(SUBSCRIBE),
        Some(vec![AuxValue::archived_value(true)]),
        false,
    )
    .await
    .map_err(|e| anyhow!("{SUBSCRIBE} failed: {e:?}"))
}

/// Store a dump and report whether a waiter should wake up.
fn accept(state: &Arc<Mutex<AxState>>, dump: Dump, arrived: Instant) -> bool {
    if dump.elements.is_empty() || dump.applications.is_empty() {
        // Empty additional data and notifications can arrive while an
        // unrelated initial tree is still being built.
        if !matches!(dump.kind, DumpKind::Initial) {
            return false;
        }
        let mut s = state.lock().unwrap();
        if s.answer_due
            && let Some(asked) = s.asked_at
            && arrived >= asked + ANSWER_AT_LEAST
        {
            s.empty += 1;
            // Idle time between calls is not evidence of a stalled service.
            let waited = match s.empty_run {
                Some((last, total)) if asked.saturating_duration_since(last) < super::session::READ_TIMEOUT => {
                    total.saturating_add(arrived.saturating_duration_since(asked.max(last)))
                }
                _ => Duration::ZERO,
            };
            s.empty_run = Some((arrived, waited));
            s.answer_due = false;
            return true;
        }
        return false;
    }
    match dump.kind {
        DumpKind::Initial => {
            let mut s = state.lock().unwrap();
            s.empty_run = None;
            s.seq += 1;
            s.initial = Some(Arc::new(dump));
            s.initial_at = Some(arrived);
            // An answer needs about a second. A dump that comes while none is
            // due, or sooner than an answer can, was sent unasked: the app is
            // one that makes the phone do that.
            let answers = s.answer_due
                && s.asked_at.is_some_and(|at| arrived >= at + ANSWER_AT_LEAST);
            if answers {
                s.reply = Some((arrived, s.seq, s.initial.as_ref().unwrap().clone()));
                s.answer_due = false;
            } else {
                s.unasked_at = Some(arrived);
            }
            if s.arrivals.len() >= 32 {
                s.arrivals.pop_front();
            }
            s.arrivals.push_back(arrived);
            true
        }
        DumpKind::Additional => {
            let (seq, initial) = {
                let mut s = state.lock().unwrap();
                if s.answer_due && s.asked_at.is_some_and(|at| arrived >= at) {
                    s.saw_additional = true;
                }
                match s.initial.clone() {
                    Some(i) => (s.seq, i),
                    None => return false,
                }
            };
            // The second pass belongs to the newest first pass only if it
            // describes the same elements.
            if !initial.same_elements(&dump) {
                return false;
            }
            // Merge without holding the lock; readers must never wait on it.
            let mut merged = (*initial).clone();
            merged.absorb(&dump);
            let mut s = state.lock().unwrap();
            if s.seq != seq {
                return false;
            }
            s.full = Some(Arc::new(merged));
            s.full_seq = seq;
            true
        }
        DumpKind::Other(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::ReadArgs;
    use crate::device::session::Session;

    fn subscription() -> (AxSub, mpsc::UnboundedReceiver<Cmd>) {
        let (cmd, rx) = mpsc::unbounded_channel();
        let (tx, changed) = watch::channel(0);
        let task = tokio::spawn(async move { tx.closed().await });
        let ax = AxSub {
            cmd,
            state: Arc::new(Mutex::new(AxState::default())),
            changed,
            task,
            opened: Instant::now(),
        };
        (ax, rx)
    }

    #[tokio::test(start_paused = true)]
    async fn only_confirmed_actions_keep_the_subscription() {
        let key = ObjKey { pid: 7, object_id: 56 };
        for accepted in [Some(true), Some(false), None] {
            let (ax, mut rx) = subscription();
            let run = tokio::spawn(ax.perform(key, request::Action::Press));
            let Some(Cmd::Action(_, ack)) = rx.recv().await else { panic!() };
            ack.send(accepted).unwrap();
            let result = run.await.unwrap();
            if accepted == Some(true) {
                let ax = result.unwrap();
                assert!(!rx.is_closed());
                drop(ax);
            } else {
                let fail = result.err().unwrap();
                assert_eq!(fail.outcome, crate::reply::Outcome::Unknown);
                assert_eq!(fail.extra["input_method"], "ax");
            }
            assert!(rx.recv().await.is_none(), "the press must not be replayed");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_action_reply_cannot_confirm_a_later_press() {
        let (ax, mut rx) = subscription();
        let key = ObjKey { pid: 7, object_id: 56 };
        let run = tokio::spawn(ax.perform(key, request::Action::Press));
        let Some(Cmd::Action(_, ack)) = rx.recv().await else { panic!() };
        let fail = run.await.unwrap().err().unwrap();
        assert_eq!(fail.code, "ax_action_unconfirmed");
        assert_eq!(fail.outcome, crate::reply::Outcome::Unknown);
        assert!(ack.send(Some(true)).is_err());
        assert!(rx.recv().await.is_none());
    }

    fn dump(kind: DumpKind, empty: bool) -> Dump {
        let key = ObjKey { pid: 1, object_id: 1 };
        let keys: Vec<_> = (!empty).then_some(key).into_iter().collect();
        Dump {
            kind,
            applications: keys.clone(),
            elements: keys.iter().map(|k| (*k, Default::default())).collect(),
            order: keys,
        }
    }

    fn phone_screen() -> Dump {
        let mut tree = dump(DumpKind::Initial, false);
        let app = tree.elements.get_mut(&tree.applications[0]).unwrap();
        app.attrs.insert(crate::ax::attrs::FRAME, Ka::Obj {
            class: "NSValue".into(),
            fields: vec![("NS.rectval".into(), Ka::Str("{{0, 0}, {430, 932}}".into()))],
        });
        tree
    }

    #[test]
    fn disconnect_during_scroll_observation_skips_the_retry_and_allows_the_next_scroll() {
        // Like the CLI, give the nested command futures room in debug builds.
        std::thread::Builder::new().stack_size(64 << 20).spawn(scroll_disconnect).unwrap().join().unwrap();
    }

    #[tokio::main(flavor = "current_thread", start_paused = true)]
    async fn scroll_disconnect() {
        use crate::{actions::ScrollArgs, ipc};
        let (mut ax, mut rx) = subscription();
        let (notify, changed) = watch::channel(0);
        ax.changed = changed;
        let state = ax.state.clone();
        assert!(accept(&state, phone_screen(), Instant::now()));
        let mut session = Session::new("test".into(), Default::default());
        session.ax = Some(ax);
        session.simulated_gestures = Some(Vec::new());
        let (client, socket) = tokio::io::duplex(64);
        let scroll = ScrollArgs {
            direction: "down".into(),
            until: Some(serde_json::json!("missing")),
            ax_at: None,
            max: Some(8),
        };
        let leave = async {
            // The first drag has gone out. No answer would normally prompt
            // another drag to distinguish a lost gesture from the list end.
            assert!(matches!(rx.recv().await, Some(Cmd::Subscribe)));
            drop(client);
        };
        let start = tokio::time::Instant::now();
        let ((result, left), ()) = tokio::join!(ipc::with_client(socket, Box::pin(session.cmd_scroll(scroll))), leave);
        assert!(left);
        assert_eq!(result.unwrap_err().code, "client_disconnected");
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(session.simulated_gestures.as_ref().unwrap().len(), 1);
        assert!(session.ax.as_ref().unwrap().pending().is_some());
        session.expire_cached_screen();

        // Answer the pending read and the next gesture's observation.
        let answer = || {
            let at = state.lock().unwrap().asked_at.unwrap();
            assert!(accept(&state, phone_screen(), at + ANSWER_AT_LEAST));
            notify.send(1).unwrap();
        };
        answer();
        let (_client, socket) = tokio::io::duplex(64);
        let next = ScrollArgs { direction: "up".into(), ..Default::default() };
        let phone = async {
            assert!(matches!(rx.recv().await, Some(Cmd::Subscribe)));
            answer();
        };
        let ((result, left), ()) = tokio::join!(ipc::with_client(socket, Box::pin(session.cmd_scroll(next))), phone);
        assert!(!left);
        assert_eq!(result.unwrap()["scrolls"], 1);
        assert_eq!(session.simulated_gestures.as_ref().unwrap().len(), 2);
    }

    fn button_screen(label: &str) -> (Dump, ObjKey) {
        use crate::ax::attrs;
        let mut tree = phone_screen();
        let app = tree.applications[0];
        tree.elements.get_mut(&app).unwrap().is_application = true;
        let key = ObjKey { pid: app.pid, object_id: 2 };
        let mut button = tree.elements[&app].clone();
        button.is_application = false;
        button.attrs.insert(attrs::LABEL, Ka::Str(label.into()));
        button.attrs.insert(attrs::TRAITS, Ka::UInt(1));
        tree.elements.insert(key, button);
        tree.order.push(key);
        (tree, key)
    }

    #[tokio::test(start_paused = true)]
    async fn ax_input_checks_the_front_pid_of_the_target_read() {
        use crate::actions::{ScrollArgs, TapArgs};
        use serde_json::json;

        for scroll in [false, true] {
            let (mut ax, mut rx) = subscription();
            let (notify, changed) = watch::channel(0);
            ax.changed = changed;
            let state = ax.state.clone();
            let mut session = Session::new("test".into(), Default::default());
            session.ax = Some(ax);
            session.simulated_gestures = Some(Vec::new());
            let phone = async {
                assert!(matches!(rx.recv().await, Some(Cmd::Subscribe)));
                let (tree, key) = button_screen("Back");
                assert_eq!(key.pid, 1);
                let at = state.lock().unwrap().asked_at.unwrap();
                assert!(accept(&state, tree, at + ANSWER_AT_LEAST));
                notify.send(1).unwrap();
            };
            let input = async {
                let launched = Some(42);
                if scroll {
                    let args = ScrollArgs {
                        direction: "down".into(), ax_at: Some(json!("Back")), ..Default::default()
                    };
                    Box::pin(session.scroll_in_app(args, launched)).await
                } else {
                    let args = TapArgs { target: json!("Back"), ax: true, ..Default::default() };
                    Box::pin(session.tap_in_app(args, launched)).await
                }
            };
            let (result, ()) = tokio::join!(input, phone);
            let fail = result.unwrap_err();
            assert_eq!(fail.code, "unexpected_app");
            assert_eq!(fail.outcome, crate::reply::Outcome::NotSent);
            assert!(rx.try_recv().is_err(), "no AX input should have been queued");
            assert!(session.simulated_gestures.as_ref().unwrap().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failed_confirmation_cannot_promote_a_transient_match() {
        use crate::actions::TapArgs;
        use serde_json::json;

        for chatty in [false, true] {
            let (mut ax, mut rx) = subscription();
            let (notify, changed) = watch::channel(0);
            ax.changed = changed;
            let state = ax.state.clone();
            let mut session = Session::new("test".into(), Default::default());
            session.ax = Some(ax);
            session.simulated_gestures = Some(Vec::new());
            let phone = async {
                for label in ["Back", "Home"] {
                    assert!(matches!(rx.recv().await, Some(Cmd::Subscribe)));
                    let (tree, _) = button_screen(label);
                    let at = state.lock().unwrap().asked_at.unwrap();
                    if chatty {
                        state.lock().unwrap().unasked_at = Some(at);
                    }
                    assert!(accept(&state, tree, at + ANSWER_AT_LEAST));
                    notify.send(1).unwrap();
                    if label == "Back" {
                        let Some(Cmd::Action(_, ack)) = rx.recv().await else { panic!() };
                        ack.send(Some(true)).unwrap();
                    }
                }
                // Let the follow-up read time out after one matching screen.
                assert!(matches!(rx.recv().await, Some(Cmd::Subscribe)));
            };
            let tap = TapArgs {
                target: json!("Back"), ax: true, expect: Some(json!("Home")), ..Default::default()
            };
            let (result, ()) = tokio::join!(Box::pin(session.cmd_tap(tap)), phone);
            let fail = result.unwrap_err();
            assert_eq!(fail.outcome, crate::reply::Outcome::Unknown);
            assert_eq!(fail.code, "tap_expectation_unmet");
            assert_eq!(fail.extra["expect_met"], false);
            assert_eq!(fail.extra["ax_accepted"], true);
            assert_eq!(fail.extra["verified"], false);
            assert_eq!(fail.extra["last_observation"]["labels"], json!(["Home"]));
            assert!(rx.try_recv().is_err());
            assert!(session.simulated_gestures.as_ref().unwrap().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ax_tap_never_falls_back_to_touch_on_rejection_or_disconnect() {
        use crate::{actions::TapArgs, ipc};

        for disconnect in [false, true] {
            let (mut ax, mut rx) = subscription();
            let (notify, changed) = watch::channel(0);
            ax.changed = changed;
            let state = ax.state.clone();
            let mut session = Session::new("test".into(), Default::default());
            session.ax = Some(ax);
            session.simulated_gestures = Some(Vec::new());
            let (client, socket) = tokio::io::duplex(64);
            let mut client = Some(client);
            let args = TapArgs {
                target: serde_json::json!("Back"),
                ax: true,
                ..Default::default()
            };
            let phone = async {
                assert!(matches!(rx.recv().await, Some(Cmd::Subscribe)));
                let (tree, key) = button_screen("Back");
                let at = state.lock().unwrap().asked_at.unwrap();
                assert!(accept(&state, tree, at + ANSWER_AT_LEAST));
                notify.send(1).unwrap();
                let Some(Cmd::Action(bytes, mut ack)) = rx.recv().await else { panic!() };
                assert_eq!(bytes, request::action(key, request::Action::Press));
                if disconnect {
                    drop(client.take());
                    ack.closed().await;
                } else {
                    ack.send(Some(false)).unwrap();
                }
            };
            let call = ipc::with_client(socket, Box::pin(session.cmd_tap(args)));
            let ((result, left), ()) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(call, phone)
            }).await.unwrap();
            assert_eq!(left, disconnect);
            let fail = result.unwrap_err();
            assert_eq!(fail.code, if disconnect { "client_disconnected" } else { "ax_action_rejected" });
            assert_eq!(fail.outcome, crate::reply::Outcome::Unknown);
            assert!(session.simulated_gestures.as_ref().unwrap().is_empty());
            assert!(session.ax.is_none());
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn long_poll_wakes_on_arrival_and_preserves_one_subscription_across_calls() {
        for (seconds, calls) in [(3, 1), (9, 1), (24, 2), (31, 3), (120, 9)] {
            let (mut ax, mut rx) = subscription();
            let (notify, changed) = watch::channel(0);
            ax.changed = changed;
            let state = ax.state.clone();
            let mut session = Session::new("test".into(), Default::default());
            session.ax = Some(ax);
            let start = tokio::time::Instant::now();
            let delay = Duration::from_secs(seconds);
            let phone = async {
                tokio::time::sleep(delay).await;
                let tree = phone_screen();
                // AX timestamps use std::time, independent of the paused Tokio clock.
                let at = state.lock().unwrap().asked_at.unwrap();
                assert!(accept(&state, tree, at + delay));
                notify.send(1).unwrap();
            };
            let client = async {
                let mut id = None;
                for call in 1..=calls {
                    let args = ReadArgs { request_id: id.clone(), ..Default::default() };
                    let out = session.standalone_read(args).await.unwrap();
                    if call == calls {
                        assert!(out.contains_key("elements"), "response at {seconds}s");
                        assert!(start.elapsed().abs_diff(delay) < Duration::from_millis(50));
                    } else {
                        assert_eq!(out["state"], "pending");
                        let current = out["request_id"].as_str().unwrap();
                        let original = id.get_or_insert_with(|| current.to_owned());
                        assert_eq!(current, original.as_str());
                        assert!(start.elapsed().abs_diff(Duration::from_secs(call * 14)) < Duration::from_millis(50));
                    }
                }
            };
            tokio::join!(phone, client);
            assert!(matches!(rx.try_recv(), Ok(Cmd::Subscribe)));
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_a_long_poll_keeps_the_ticket_and_disconnect_wakes_the_next_waiter() {
        let (mut ax, mut rx) = subscription();
        let (notify, changed) = watch::channel(0);
        ax.changed = changed;
        let state = ax.state.clone();
        let mut session = Session::new("test".into(), Default::default());
        session.ax = Some(ax);
        let first = session.standalone_read(ReadArgs::default()).await.unwrap();
        let id = first["request_id"].as_str().unwrap();
        let poll = || ReadArgs { request_id: Some(id.into()), ..Default::default() };
        let cancelled = tokio::time::timeout(Duration::from_secs(1), session.standalone_read(poll())).await;
        assert!(cancelled.is_err());
        assert_eq!(session.ax.as_ref().unwrap().pending().unwrap().id.to_string(), id);
        let disconnect = async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            state.lock().unwrap().closed = true;
            notify.send(1).unwrap();
        };
        let start = tokio::time::Instant::now();
        let (_, result) = tokio::join!(disconnect, session.standalone_read(poll()));
        assert_eq!(result.unwrap_err().code, "ax_request_expired");
        assert!(start.elapsed() < Duration::from_secs(3));
        assert!(matches!(rx.try_recv(), Ok(Cmd::Subscribe)));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn slow_read_yields_then_poll_returns_the_tree_without_subscribing_again() {
        let (ax, mut rx) = subscription();
        let mut session = Session::new("test".into(), Default::default());
        session.ax = Some(ax);
        let first = session.standalone_read(ReadArgs { all: true, ..Default::default() }).await.unwrap();
        let id = first["request_id"].as_str().unwrap();
        let poll = || ReadArgs { request_id: Some(id.into()), ..Default::default() };
        assert_eq!(first["state"], "pending");
        assert_eq!(first["outcome"], "pending");
        assert!(!first.contains_key("elements"));
        assert!(first["hint"].as_str().unwrap().contains(&format!("iph read --request-id {id}")));
        assert!(matches!(rx.try_recv(), Ok(Cmd::Subscribe)));

        let at = Instant::now().checked_sub(Duration::from_secs(121)).unwrap_or_else(Instant::now);
        let age = at.elapsed().as_millis() as u64;
        let ax = session.ax.as_ref().unwrap();
        ax.state.lock().unwrap().asked_at = Some(at);
        accept(&ax.state, dump(DumpKind::Additional, false), at);
        let next = session.standalone_read(poll()).await.unwrap();
        assert_eq!(next["request_id"], id);
        assert_eq!(next["ax_state"], "additional_only");
        assert!(next["suggested_actions"].as_array().unwrap().contains(&serde_json::json!("reask")));
        assert!(next["ax_pending_ms"].as_u64().unwrap() >= age);
        assert!(session.pending_read.as_ref().unwrap().1.all);

        let ax = session.ax.as_ref().unwrap();
        assert!(accept(&ax.state, dump(DumpKind::Initial, false), at + ANSWER_AT_LEAST));
        for _ in 0..2 {
            let start = tokio::time::Instant::now();
            let ready = session.standalone_read(poll()).await.unwrap();
            assert_eq!(start.elapsed(), Duration::ZERO);
            assert!(ready["elements"].is_array());
            assert!(ready["age_ms"].is_number());
            assert_eq!(ready["superseded"], false);
            assert!(!ready.contains_key("state"));
        }
        let ax = session.ax.as_ref().unwrap();
        accept(&ax.state, dump(DumpKind::Initial, false), at + ANSWER_AT_LEAST + Duration::from_secs(1));
        let older = session.standalone_read(poll()).await.unwrap();
        assert_eq!(older["seq"], 1);
        assert_eq!(older["superseded"], true);
        assert!(older["hint"].is_string());
        assert!(rx.try_recv().is_err());
        session.invalidate_readings();
        assert_eq!(session.standalone_read(poll()).await.unwrap_err().code, "ax_request_expired");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn internal_read_never_passes_a_pending_ticket_off_as_a_screen() {
        let (ax, _rx) = subscription();
        let mut session = Session::new("test".into(), Default::default());
        session.ax = Some(ax);
        let failure = session.cmd_read(Default::default()).await.unwrap_err();
        assert_eq!(failure.code, "ax_timeout");
        assert_eq!(failure.extra["ax_pending"], true);
        assert!(failure.hint.unwrap().contains("--reask"));
        let again = session.cmd_read(Default::default()).await.unwrap_err();
        assert_eq!(again.extra["request_id"], failure.extra["request_id"]);
        let id = again.extra["request_id"].as_str().unwrap().to_owned();
        session.retire_pending_ax();
        assert!(session.ax.is_none());
        let poll = ReadArgs { request_id: Some(id), ..Default::default() };
        assert_eq!(session.standalone_read(poll).await.unwrap_err().code, "ax_request_expired");
    }

    #[tokio::test]
    async fn late_reply_can_be_resumed_but_a_new_read_is_fresh() {
        let (mut ax, mut rx) = subscription();
        let at = ax.request().unwrap();
        let id = ax.pending().unwrap().id;
        let ready = at + ANSWER_AT_LEAST;
        assert!(accept(&ax.state, dump(DumpKind::Initial, false), ready));
        assert!(ax.pending().is_none());
        assert_eq!(ax.request_or_join(Some(id)).unwrap(), at);
        // A second, unsolicited initial must not replace the late answer.
        assert!(accept(&ax.state, dump(DumpKind::Initial, false), ready + Duration::from_millis(1)));
        assert_eq!(ax.seq(), 2);
        assert!(ax.reply_freshness(1).unwrap().1);
        assert_eq!(ax.wait_arrived(ready, Duration::ZERO).await.unwrap().0, 1);
        assert!(matches!(rx.try_recv(), Ok(Cmd::Subscribe)));
        assert!(rx.try_recv().is_err());
        assert!(!ax.invalidate_request());
        assert!(!ax.matches_request(id));
        ax.request().unwrap();
        assert_ne!(ax.pending().unwrap().id, id);
        assert!(matches!(rx.try_recv(), Ok(Cmd::Subscribe)));
    }

    #[tokio::test]
    async fn only_an_eligible_empty_initial_allows_a_retry() {
        let (ax, _rx) = subscription();
        let at = ax.request().unwrap();
        let ready = at + ANSWER_AT_LEAST;
        accept(&ax.state, dump(DumpKind::Initial, false), at);
        accept(&ax.state, dump(DumpKind::Initial, true), at);
        accept(&ax.state, dump(DumpKind::Additional, true), ready);
        accept(&ax.state, dump(DumpKind::Other("other".into()), true), ready);
        assert_eq!(ax.empty_count(), 0);
        assert_eq!(ax.request().unwrap(), at);
        assert!(accept(&ax.state, dump(DumpKind::Initial, true), ready));
        assert_eq!(ax.empty_count(), 1);
        assert_eq!(ax.empty_wait(), Duration::ZERO);
        ax.request().unwrap();
        let later = ready + Duration::from_secs(15);
        accept(&ax.state, dump(DumpKind::Initial, true), later);
        assert_eq!(ax.empty_wait(), Duration::from_secs(15));
        accept(&ax.state, dump(DumpKind::Initial, false), later);
        assert_eq!(ax.empty_wait(), Duration::ZERO);
        assert!(ax.pending().is_none());
        ax.request().unwrap();
        assert!(ax.pending().is_some());
    }

    #[tokio::test]
    async fn idle_gaps_cannot_authorize_a_service_restart() {
        let (ax, _rx) = subscription();
        let origin = Instant::now();
        let empty = |start, end| {
            ax.request().unwrap();
            ax.state.lock().unwrap().asked_at = Some(origin + Duration::from_secs(start));
            assert!(accept(&ax.state, dump(DumpKind::Initial, true), origin + Duration::from_secs(end)));
        };
        empty(0, 1);
        empty(10, 11);
        empty(20, 21);
        assert_eq!(ax.empty_wait(), Duration::from_secs(2));
        empty(100, 101);
        assert_eq!(ax.empty_wait(), Duration::ZERO);
        empty(101, 108);
        empty(108, 115);
        assert_eq!(ax.empty_wait(), Duration::from_secs(14));
        ax.invalidate_request();
        assert_eq!(ax.empty_wait(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_empty_replies_without_lock_verification_leave_the_service_running() {
        let (mut ax, mut rx) = subscription();
        let (notify, changed) = watch::channel(0);
        ax.changed = changed;
        let state = ax.state.clone();
        let mut session = Session::new("test".into(), Default::default());
        session.ax = Some(ax);
        let origin = Instant::now();
        let phone = async {
            for n in 0..3 {
                assert!(matches!(rx.recv().await, Some(Cmd::Subscribe)));
                let asked = origin + Duration::from_secs(n * 7);
                state.lock().unwrap().asked_at = Some(asked);
                assert!(accept(&state, dump(DumpKind::Initial, true), asked + Duration::from_secs(7)));
                notify.send(n + 1).unwrap();
            }
        };
        let (_, result) = tokio::join!(phone, session.standalone_read(Default::default()));
        let failure = result.unwrap_err();
        assert_eq!(failure.extra["ax_restart_skipped"], "lock state unknown");
        assert!(failure.extra["phone_locked"].is_null());
        assert_eq!(session.ax.as_ref().unwrap().empty_wait(), Duration::from_secs(14));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn undecodable_payload_offers_replacement_without_reissuing() {
        let (ax, mut rx) = subscription();
        ax.request().unwrap();
        let id = ax.pending().unwrap().id;
        ax.state.lock().unwrap().unparsed += 1;
        let mut session = Session::new("test".into(), Default::default());
        session.ax = Some(ax);
        let out = session.standalone_read(Default::default()).await.unwrap();
        assert_eq!(out["request_id"], id.to_string());
        assert_eq!(out["ax_state"], "unparsed");
        assert!(out["suggested_actions"].as_array().unwrap().contains(&serde_json::json!("reask")));
        assert!(matches!(rx.try_recv(), Ok(Cmd::Subscribe)));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn observations_are_scoped_to_a_request_and_never_complete_it() {
        let (ax, _rx) = subscription();
        let at = ax.request().unwrap();
        assert_eq!(ax.pending().unwrap().state, "waiting");
        ax.state.lock().unwrap().unparsed += 1;
        assert_eq!(ax.pending().unwrap().state, "unparsed");
        assert_eq!(ax.request().unwrap(), at);
        assert!(accept(&ax.state, dump(DumpKind::Initial, false), at + ANSWER_AT_LEAST));
        ax.request().unwrap();
        let next = ax.pending().unwrap();
        assert_eq!(next.unparsed, 0);
        assert_eq!(next.state, "waiting");
    }

    #[tokio::test]
    async fn invalid_read_options_leave_pending_work_untouched() {
        let (ax, mut rx) = subscription();
        ax.request().unwrap();
        let id = ax.pending().unwrap().id;
        let mut session = Session::new("test".into(), Default::default());
        session.ax = Some(ax);
        for args in [
            ReadArgs { request_id: Some("bad".into()), ..Default::default() },
            ReadArgs { request_id: Some(id.to_string()), reask: true, ..Default::default() },
            ReadArgs { max_age_ms: Some(10), reask: true, ..Default::default() },
            ReadArgs { max_age_ms: Some(10), request_id: Some(id.to_string()), ..Default::default() },
        ] {
            assert_eq!(session.cmd_read(args).await.unwrap_err().code, "invalid_argument");
        }
        assert!(session.ax.as_ref().unwrap().matches_request(id));
        assert!(matches!(rx.try_recv(), Ok(Cmd::Subscribe)));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn polling_an_empty_or_expired_request_never_starts_a_new_one() {
        let (ax, mut rx) = subscription();
        let at = ax.request().unwrap();
        let id = ax.pending().unwrap().id;
        assert!(matches!(rx.try_recv(), Ok(Cmd::Subscribe)));
        assert!(accept(&ax.state, dump(DumpKind::Initial, true), at + ANSWER_AT_LEAST));
        // A later unsolicited tree cannot retroactively answer an empty request.
        accept(&ax.state, dump(DumpKind::Initial, false), at + ANSWER_AT_LEAST + Duration::from_secs(1));
        let mut session = Session::new("test".into(), Default::default());
        session.ax = Some(ax);
        let poll = || ReadArgs { request_id: Some(id.to_string()), ..Default::default() };
        let start = tokio::time::Instant::now();
        assert_eq!(session.standalone_read(poll()).await.unwrap_err().code, "ax_empty");
        assert_eq!(start.elapsed(), Duration::ZERO);
        session.ax.as_ref().unwrap().state.lock().unwrap().closed = true;
        assert_eq!(session.standalone_read(poll()).await.unwrap_err().code, "ax_request_expired");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn closed_channel_cannot_be_resumed() {
        let (ax, _rx) = subscription();
        ax.request().unwrap();
        let id = ax.pending().unwrap().id;
        ax.state.lock().unwrap().closed = true;
        assert!(ax.pending().is_none());
        assert!(!ax.matches_request(id));
        assert!(ax.request().is_err());
    }

    #[test]
    fn multitouch_on_a_simulated_screen() {
        std::thread::Builder::new().stack_size(64 << 20).spawn(simulate_multitouch).unwrap().join().unwrap();
    }

    // QuickJS runs on a separate thread. A paused clock can hit the script timeout before it starts.
    #[tokio::main(flavor = "current_thread")]
    async fn simulate_multitouch() {
        use crate::{actions::parse_args, device::session::Gesture, reply::Outcome};
        use serde_json::{Map, json};

        let (mut ax, mut rx) = subscription();
        let (notify, changed) = watch::channel(0);
        ax.changed = changed;
        let state = ax.state.clone();
        assert!(accept(&state, button_screen("Map").0, Instant::now()));
        let mut session = Session::new("00000000-TESTONLY-NOPHONE".into(), Default::default());
        session.ax = Some(ax);
        session.simulated_gestures = Some(Vec::new());
        // Supply observations without opening any phone connections.
        let phone = async {
            while let Some(cmd) = rx.recv().await {
                assert!(matches!(cmd, Cmd::Subscribe));
                let at = state.lock().unwrap().asked_at.unwrap();
                assert!(accept(&state, button_screen("Map").0, at + ANSWER_AT_LEAST));
                notify.send_modify(|n| *n += 1);
            }
        };
        let run = async {
            for target in [json!("900,600"), json!("absent"), json!({"x":50,"y":-1})] {
                let args = parse_args(&json!({"touches":[{"points":[{"at":"Map"}]},
                    {"points":[{"at":"50,90"},{"at":target,"ms":100}]}]}))
                .unwrap();
                let fail = Box::pin(session.cmd_multitouch(args)).await.unwrap_err();
                assert!(fail.message.contains("touches[1].points[1]"), "{fail}");
                assert_eq!(fail.outcome, Outcome::NotSent);
            }
            let args = parse_args(&json!({"target":["Map", "1,1"],"fingers":3})).unwrap();
            assert_eq!(Box::pin(session.cmd_tap(args)).await.unwrap_err().outcome, Outcome::NotSent);
            let args = parse_args(&json!({"touches":vec![json!({"points":[{"at":"Map"}]});6]})).unwrap();
            let fail = Box::pin(session.cmd_multitouch(args)).await.unwrap_err();
            assert!(fail.message.contains("6 simultaneous"));
            assert_eq!(fail.outcome, Outcome::NotSent);
            assert!(session.simulated_gestures.as_ref().unwrap().is_empty());

            let touches = json!([{"points":[{"at":{"label":"Map"}},{"at":{"x":80,"y":640},"ms":300}],"drag":true},
                                 {"points":[{"at":"200,500","ms":200}]}]);
            let result =
                Box::pin(session.cmd_multitouch(parse_args(&json!({"touches":touches})).unwrap())).await.unwrap();
            assert_eq!(result["touches"], 2);
            assert_eq!(result["max_fingers"], 2);
            assert_eq!(result["duration_ms"], 420);
            assert_eq!(result["verified"], true);
            assert_eq!(result["screen_changed"], false);
            assert_eq!(result["sent"], true);

            let code = r#"
                tap(["Map", "100,150"], {fingers: 2});
                multitouch([{points:[{at:"100,300"}]}]);
                tap({x:100,y:100}, {fingers:3,double:true,no_wait:true});
                return tap("Map", {fingers:4, long_ms:750, expect:"Map", settle:false});
            "#;
            let result = Box::pin(session.cmd_script(code, &Map::new())).await.unwrap();
            assert_eq!(result["inputs_sent"], 4);
            assert_eq!(result["outputs"]["expect_met"], true);

            let steps = [
                json!({"multitouch":touches}),
                json!({"multitouch":{"touches":touches}}),
                json!({"tap":{"selector":"Map","fingers":3,"settle":false,"no_wait":true}}),
                json!({"swipe":{"direction":"up","fingers":4,"drag":true}}),
                json!({"pinch":{"direction":"out","fingers":5}}),
                json!({"multitouch":[]}),
            ];
            let fail = Box::pin(session.run_steps(&steps, &Map::new())).await.unwrap_err();
            assert_eq!(fail.extra["inputs_sent"], 5, "{fail:?}");
            assert_eq!(fail.extra["steps"][0]["max_fingers"], 2);
            let sent = session.simulated_gestures.as_ref().unwrap();
            let plans: Vec<_> = sent
                .iter()
                .map(|g| match g {
                    Gesture::MultiTouch { plan, .. } => plan,
                    _ => panic!("unexpected gesture {g:?}"),
                })
                .collect();
            assert_eq!(plans.iter().map(|p| p.max_fingers).collect::<Vec<_>>(), [2, 2, 2, 1, 3, 4, 2, 2, 3, 4, 5]);
            assert_ne!(plans[1].frames[0].contacts, plans[2].frames[0].contacts);
            assert_eq!(plans[4].duration, Duration::from_millis(180));
            assert_eq!(plans[5].duration, Duration::from_millis(750));
            assert_eq!(plans[9].duration, Duration::from_millis(370));
        };
        tokio::select! {
            () = phone => panic!("unexpected end of subscription"),
            () = run => {}
        }
    }

    #[tokio::test(start_paused = true)]
    async fn multitouch_unread_fallback_requires_only_points_and_a_known_canvas() {
        use crate::{
            actions::parse_args,
            device::display::{Canvas, Space},
            reply::Outcome,
        };
        use serde_json::json;
        for (target, known, expected) in [
            ("20,40", true, None),
            ("20,40", false, Some("ax_timeout")),
            ("Map", true, Some("ax_timeout")),
            ("431,40", true, Some("invalid_argument")),
        ] {
            let (ax, _rx) = subscription();
            let mut session = Session::new("00000000-TESTONLY-NOPHONE".into(), Default::default());
            session.ax = Some(ax);
            session.simulated_gestures = Some(Vec::new());
            session.last_screen = known.then_some(Canvas { space: Space::Screen, size: (430.0, 932.0), display: None });
            let args = parse_args(&json!({"touches":[
                {"points":[{"at":{"x":10,"y":20}}]}, {"points":[{"at":target}]}
            ]}))
            .unwrap();
            let result = Box::pin(session.cmd_multitouch(args)).await;
            let sent = session.simulated_gestures.as_ref().unwrap();
            if let Some(code) = expected {
                let fail = result.unwrap_err();
                assert_eq!(fail.outcome, Outcome::NotSent);
                assert_eq!(fail.code, code);
                assert!(sent.is_empty());
            } else {
                let r = result.unwrap();
                assert_eq!(sent.len(), 1);
                assert_eq!(r["verified"], false);
                assert_eq!(r["screen_changed"], false);
                assert_eq!(r["duration_ms"], 50);
                assert!(r["note"].as_str().unwrap().contains("not verified"));
            }
        }
    }
}

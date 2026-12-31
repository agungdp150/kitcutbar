//! The publisher sends changes only. Terminal and Notification Center can both be slow.

use crate::engine::Shared;
use crate::hooks::{self, Approval, Broker};
use crate::model::{agent_name, fmt_dur, Session, Settings, StatePayload};
use crate::{adapters, focus_agent, inbox, jump, panel, terminal};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use unicode_width::UnicodeWidthChar;

const COLLECT: Duration = Duration::from_secs(3);
// Which buttons a notification gets. Each also has "Go to terminal".
/// A request from a hook: Approve, Deny, Review.
const ANSWER: &str = "answer";
/// A hook request that can't be shown faithfully here: Deny, Review.
const DECLINE: &str = "decline";
/// A prompt read from a Terminal tab, answered with a keystroke: Approve, Deny, Review.
const SCREEN: &str = "screen";
const REVIEW: &str = "review";

/// Whether the notification shows the request as it is. A banner may still cut a long
/// one short, which is why Review stays beside Approve.
fn fits(a: &Approval) -> bool {
    let plain = |c: char| c == '\n' || !(hooks::hidden(c) || c.width().unwrap_or(0) == 0);
    !a.truncated && !a.escaped && a.tool.chars().all(|c| c != '\n' && plain(c)) && a.detail.chars().all(plain)
}

#[derive(Default, Debug)]
struct Alert {
    id: String,
    title: String,
    subtitle: String,
    body: String,
    path: String,
    project: String,
    session: Option<String>,
    request: Option<String>,
    /// The on-screen prompt and its tab, exactly as read, for answering it later.
    screen: Option<(String, String)>,
    category: &'static str,
    sound: bool,
}

fn notice(s: &Session, kind: &str, sound: bool) -> Alert {
    let name = agent_name(&s.agent);
    let mut alert = Alert {
        id: format!("{kind}:{}", s.id),
        path: s.path.clone(),
        project: s.project.clone(),
        session: Some(s.id.clone()),
        sound: sound && matches!(kind, "waiting" | "stuck" | "error" | "ended"),
        ..Default::default()
    };
    (alert.title, alert.body) = match kind {
        "done" => (
            format!("{name} finished 🎉"),
            format!("{} · {} · {}", s.project, s.task, fmt_dur(s.elapsed)),
        ),
        "ended" => (
            format!("{name} closed before reporting a result"),
            format!("{} · {}", s.project, s.task),
        ),
        "error" => (
            format!("{name} hit an error"),
            format!("{} · check the session log", s.project),
        ),
        "stuck" => (
            format!("{name} may be stuck"),
            format!("{} · no progress for {} minutes", s.project, s.quiet_for / 60),
        ),
        _ => {
            // Set apart from the notifications that only report something.
            alert.subtitle = format!("Action needed · {}", s.project);
            alert.category = REVIEW;
            if let Some(a) = s.approvals.last() {
                alert.id = format!("approval:{}", a.id);
                alert.request = Some(a.id.clone());
                alert.category = if fits(a) { ANSWER } else { DECLINE };
                (format!("✋ {name} wants to use {}", a.tool), a.detail.clone())
            } else {
                // The session has a tab only when the whole prompt was read from it.
                if let (Some(prompt), Some(tab)) = (&s.pending_cmd, &s.terminal) {
                    alert.category = SCREEN;
                    alert.screen = Some((prompt.clone(), tab.tty.clone()));
                }
                let prompt = s.pending_cmd.as_deref().unwrap_or("answer it in the terminal");
                (format!("✋ {name} needs your input"), adapters::short(prompt, 600))
            }
        }
    };
    alert
}

// Row ids distinguish a replacement result from an earlier turn in the same session.
type Live = HashMap<String, i64>;

fn live(state: &StatePayload) -> Live {
    let mut ids = Live::new();
    for item in &state.inbox {
        ids.insert(format!("{}:{}", item.kind, item.key), item.id);
    }
    for s in &state.sessions {
        if s.status == "waiting" {
            if s.approvals.is_empty() {
                ids.insert(format!("waiting:{}", s.id), 0);
            }
            for a in &s.approvals {
                ids.insert(format!("approval:{}", a.id), 0);
            }
        }
        if s.stuck {
            ids.insert(format!("stuck:{}", s.id), 0);
        }
    }
    ids
}

fn withdrawn(previous: &Live, current: &Live) -> HashSet<String> {
    previous.iter().filter(|(id, row)| current.get(*id) != Some(*row))
        .map(|(id, _)| id.clone()).collect()
}

struct Post {
    alert: Alert,
    check: Option<Session>,
    row: i64,
}

enum Message {
    Post(Box<Post>),
    Settle(HashSet<String>),
    Click(Click),
}

pub struct Notifier {
    tx: Sender<Message>,
    previous: Live,
}

impl Notifier {
    pub fn start(app: AppHandle, shared: Shared, broker: Broker) -> Self {
        let (tx, rx) = mpsc::channel();
        let enabled = mac::setup(tx.clone());
        std::thread::spawn(move || {
            let worker = Worker { app, shared, broker, enabled };
            worker.run(rx);
        });
        Self { tx, previous: Live::new() }
    }

    pub fn update(&mut self, state: &StatePayload, settings: &Settings,
        notices: Vec<(Session, String)>, conflicts: Vec<String>)
    {
        let current = live(state);
        let mut gone = withdrawn(&self.previous, &current);
        // Consecutive screen prompts reuse the same id, even if the new one is in front.
        for (s, kind) in &notices {
            if kind == "waiting" && s.approvals.is_empty() {
                let id = format!("waiting:{}", s.id);
                if self.previous.contains_key(&id) {
                    gone.insert(id);
                }
            }
        }
        self.previous = current;
        if !gone.is_empty() {
            let _ = self.tx.send(Message::Settle(gone));
        }
        for (s, kind) in notices {
            let enabled = match kind.as_str() {
                "done" => settings.notify_done,
                "error" | "ended" => settings.notify_error,
                "waiting" => settings.notify_input,
                "stuck" => settings.notify_stuck,
                _ => false,
            };
            if enabled {
                let alert = notice(&s, &kind, settings.sound);
                let check = matches!(kind.as_str(), "done" | "waiting" | "stuck").then_some(s);
                self.post(alert, check);
            }
        }
        if settings.notify_conflict {
            for key in conflicts {
                let Some(item) = state.inbox.iter().find(|i| i.key == key) else { continue };
                let path = state.sessions.iter().find(|s| s.id == item.session)
                    .map(|s| s.path.clone()).unwrap_or_default();
                self.post(Alert {
                    id: format!("conflict:{key}"), title: "Same file edited".into(),
                    body: item.detail.clone(), path, ..Default::default()
                }, None);
            }
        }
    }

    fn post(&self, alert: Alert, check: Option<Session>) {
        if let Some(&row) = self.previous.get(&alert.id) {
            let _ = self.tx.send(Message::Post(Box::new(Post { alert, check, row })));
        }
    }
}

#[derive(Default)]
struct Queue {
    ready: VecDeque<Box<Post>>,
    collecting: Vec<Box<Post>>,
    done: Vec<Alert>,
    deadline: Option<Instant>,
    groups: HashMap<String, HashSet<String>>,
    next: u64,
}

impl Queue {
    fn settle(&mut self, mut gone: HashSet<String>) -> HashSet<String> {
        self.ready.retain(|p| !gone.contains(&p.alert.id));
        self.collecting.retain(|p| !gone.contains(&p.alert.id));
        self.done.retain(|a| !gone.contains(&a.id));
        if self.collecting.is_empty() {
            self.deadline = None;
        }
        self.groups.retain(|id, members| {
            members.retain(|m| !gone.contains(m));
            if members.is_empty() {
                gone.insert(id.clone());
            }
            !members.is_empty()
        });
        gone
    }

    fn enqueue(&mut self, post: Box<Post>, now: Instant) {
        if post.alert.id.starts_with("done:") {
            self.deadline.get_or_insert(now + COLLECT);
            self.collecting.push(post);
        } else {
            self.ready.push_back(post);
        }
    }

    fn due(&mut self, now: Instant) {
        // Check the front tab at delivery time. It may change during the three seconds.
        if self.deadline.is_some_and(|end| now >= end) && self.ready.is_empty() {
            self.deadline = None;
            self.ready.extend(self.collecting.drain(..));
        }
    }

    fn flush(&mut self) -> Option<Alert> {
        let mut batch = std::mem::take(&mut self.done);
        if batch.len() < 2 {
            return batch.pop();
        }
        self.next += 1;
        let id = format!("group:{}", self.next);
        self.groups.insert(id.clone(), batch.iter().map(|a| a.id.clone()).collect());
        let mut path = batch[0].path.clone();
        if batch.iter().any(|a| a.path != path) {
            path.clear();
        }
        Some(Alert {
            id, path, title: format!("{} agents finished", batch.len()),
            body: batch.iter().map(|a| a.project.as_str()).collect::<Vec<_>>().join(", "),
            ..Default::default()
        })
    }
}

#[derive(Default)]
struct Click {
    default: bool,
    action: String,
    session: Option<String>,
    request: Option<String>,
    prompt: Option<String>,
    tty: Option<String>,
    category: String,
    path: String,
}

#[derive(Debug, PartialEq)]
enum Decision<'a> {
    Panel,
    Focus(&'a str),
    Review(&'a str, Option<&'a str>),
    Answer(&'a str, bool),
    /// Session, approve, prompt, tty.
    Screen(&'a str, bool, &'a str, &'a str),
}

fn route(click: &Click) -> Option<Decision<'_>> {
    let session = click.session.as_deref();
    if click.default {
        return Some(session.map_or(Decision::Panel, Decision::Focus));
    }
    match click.action.as_str() {
        "terminal" => Some(Decision::Focus(session?)),
        "review" if [REVIEW, ANSWER, DECLINE, SCREEN].contains(&click.category.as_str()) => {
            Some(Decision::Review(session?, click.request.as_deref()))
        }
        "approve" | "deny" if click.category == ANSWER => {
            Some(Decision::Answer(click.request.as_deref()?, click.action == "approve"))
        }
        "deny" if click.category == DECLINE => Some(Decision::Answer(click.request.as_deref()?, false)),
        "approve" | "deny" if click.category == SCREEN => Some(Decision::Screen(
            session?, click.action == "approve", click.prompt.as_deref()?, click.tty.as_deref()?,
        )),
        _ => None,
    }
}

struct Worker {
    app: AppHandle,
    shared: Shared,
    broker: Broker,
    enabled: bool,
}

impl Worker {
    fn run(&self, rx: Receiver<Message>) {
        let mut q = Queue::default();
        loop {
            let message = if !q.ready.is_empty() || !q.done.is_empty() {
                rx.try_recv().ok()
            } else if let Some(end) = q.deadline {
                match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                    Ok(m) => Some(m),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(_) => break,
                }
            } else {
                let Ok(m) = rx.recv() else { break };
                Some(m)
            };
            objc2::rc::autoreleasepool(|_| {
                for m in message.into_iter().chain(rx.try_iter()) {
                    self.receive(&mut q, m);
                }
                if q.ready.is_empty() {
                    if let Some(alert) = q.flush() {
                        self.send(alert);
                    }
                }
                q.due(Instant::now());
                if let Some(post) = q.ready.pop_front() {
                    self.process(&mut q, post);
                }
            });
        }
    }

    fn receive(&self, q: &mut Queue, message: Message) {
        match message {
            Message::Post(p) => q.enqueue(p, Instant::now()),
            Message::Click(click) => self.respond(click),
            Message::Settle(ids) => {
                let gone = q.settle(ids);
                if self.enabled {
                    mac::remove(gone);
                }
            }
        }
    }

    fn process(&self, q: &mut Queue, mut post: Box<Post>) {
        if let Some(s) = post.check.take() {
            if looking(&s) {
                if post.alert.id.starts_with("done:") {
                    let eng = self.shared.lock().unwrap();
                    inbox::dismiss(&eng.db.0, post.row);
                    eng.refresh();
                }
                return;
            }
            // Drain withdrawals that arrived while Terminal was answering.
            q.ready.push_front(post);
        } else if post.alert.id.starts_with("done:") {
            q.done.push(post.alert);
        } else {
            self.send(post.alert);
        }
    }

    fn send(&self, alert: Alert) {
        if self.enabled {
            mac::post(alert);
        } else {
            eprintln!("kitcutbar: {} {} — {}", alert.title, alert.subtitle, alert.body);
        }
    }

    fn respond(&self, click: Click) {
        match route(&click) {
            Some(Decision::Panel) => panel::show(&self.app),
            Some(Decision::Focus(id)) => {
                let s = self.shared.lock().unwrap().sessions.iter().find(|s| s.id == id).cloned();
                let (app, shared) = (self.app.clone(), self.shared.clone());
                // Selecting a tab may wait for the Automation permission dialog.
                std::thread::spawn(move || {
                    if !s.is_some_and(|s| focus_agent(&app, &shared, &s, &terminal::agent_procs()).is_ok()) {
                        panel::show(&app);
                    }
                });
            }
            Some(Decision::Review(session, request)) => {
                panel::show(&self.app);
                let _ = self.app.emit("panel://review", serde_json::json!({ "session": session, "request": request }));
            }
            Some(Decision::Answer(id, approve)) => self.answer(&click, id, || self.broker.answer(id, approve)),
            // Checks that the same prompt is still in the same tab before it presses a key.
            Some(Decision::Screen(id, approve, prompt, tty)) => self.answer(&click, id, || {
                crate::respond_screen(&self.shared, id, approve, prompt, tty).map(drop)
            }),
            None => {}
        }
    }
}

impl Worker {
    fn answer(&self, click: &Click, id: &str, send: impl FnOnce() -> Result<(), String>) {
        let settings = self.shared.lock().unwrap().settings.clone();
        if !settings.approvals || settings.paused {
            return;
        }
        if let Err(body) = send() {
            self.send(Alert {
                id: format!("error:approval:{id}"), title: "Couldn't answer request".into(),
                body, path: click.path.clone(), session: click.session.clone(), sound: settings.sound,
                ..Default::default()
            });
        }
    }
}

fn looking(s: &Session) -> bool {
    let pid = s.pid.or_else(|| jump::agent_pid(s, &terminal::agent_procs()));
    pid.and_then(jump::place).is_some_and(|p| p.terminal_in_front())
}

mod mac {
    use super::{Alert, Click, HashSet, Message, Sender, ANSWER, DECLINE, REVIEW, SCREEN};
    use block2::{DynBlock, RcBlock};
    use objc2::rc::Retained;
    use objc2::runtime::{Bool, ProtocolObject};
    use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker};
    use objc2_foundation::{NSArray, NSBundle, NSDictionary, NSError, NSObject, NSObjectProtocol, NSSet, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions as Auth, UNMutableNotificationContent, UNNotification,
        UNNotificationAction as Action, UNNotificationActionOptions as Options,
        UNNotificationCategory as Category, UNNotificationCategoryOptions,
        UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions as Presentation,
        UNNotificationRequest, UNNotificationResponse, UNNotificationSound,
        UNUserNotificationCenter as Center, UNUserNotificationCenterDelegate,
    };
    use std::panic::{catch_unwind, AssertUnwindSafe};

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "KitCutBarNotifications"]
        #[ivars = Sender<Message>]
        struct Delegate;

        unsafe impl NSObjectProtocol for Delegate {}

        unsafe impl UNUserNotificationCenterDelegate for Delegate {
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn present(&self, _: &Center, _: &UNNotification, done: &DynBlock<dyn Fn(Presentation)>) {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    done.call((Presentation::Banner | Presentation::List | Presentation::Sound,));
                }));
            }

            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn receive(&self, _: &Center, response: &UNNotificationResponse, done: &DynBlock<dyn Fn()>) {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    let _ = self.ivars().send(Message::Click(click(response)));
                }));
                let _ = catch_unwind(AssertUnwindSafe(|| done.call(())));
            }
        }
    );

    fn click(response: &UNNotificationResponse) -> Click {
        let content = response.notification().request().content();
        let info = content.userInfo();
        let get = |key| {
            let value = info.objectForKey(&NSString::from_str(key))?;
            Some(value.downcast_ref::<NSString>()?.to_string())
        };
        let action = response.actionIdentifier();
        let default = unsafe { UNNotificationDefaultActionIdentifier };
        Click {
            default: &*action == default,
            action: action.to_string(),
            session: get("session"),
            request: get("request"),
            prompt: get("prompt"),
            tty: get("tty"),
            category: content.categoryIdentifier().to_string(),
            path: content.threadIdentifier().to_string(),
        }
    }

    fn action(id: &str, title: &str, options: Options) -> Retained<Action> {
        Action::actionWithIdentifier_title_options(&NSString::from_str(id), &NSString::from_str(title), options)
    }

    fn category(id: &str, actions: &[Retained<Action>]) -> Retained<Category> {
        Category::categoryWithIdentifier_actions_intentIdentifiers_options(
            &NSString::from_str(id), &NSArray::from_retained_slice(actions),
            &NSArray::new(), UNNotificationCategoryOptions::empty(),
        )
    }

    pub(super) fn bundled(exe: &std::path::Path) -> bool {
        let Some(dir) = exe.parent() else { return false };
        dir.ends_with("Contents/MacOS") && dir.ancestors().nth(2)
            .and_then(|p| p.extension()).is_some_and(|ext| ext == "app")
    }

    pub(super) fn setup(tx: Sender<Message>) -> bool {
        // currentNotificationCenter aborts for an unbundled binary.
        if MainThreadMarker::new().is_none()
            || !std::env::current_exe().is_ok_and(|exe| bundled(&exe))
            || NSBundle::mainBundle().bundleIdentifier().is_none_or(|id| id.is_empty())
        {
            return false;
        }
        let center = Center::currentNotificationCenter();
        let delegate = Delegate::alloc().set_ivars(tx);
        let delegate: Retained<Delegate> = unsafe { msg_send![super(delegate), init] };
        center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        // The center holds its delegate weakly for the life of the app.
        std::mem::forget(delegate);
        let go = action("terminal", "Go to terminal", Options::empty());
        let approve = action("approve", "Approve", Options::AuthenticationRequired);
        let deny = action("deny", "Deny", Options::AuthenticationRequired);
        let review = action("review", "Review", Options::empty());
        let answer = [approve, deny.clone(), review.clone(), go.clone()];
        center.setNotificationCategories(&NSSet::from_retained_slice(&[
            category(ANSWER, &answer),
            category(SCREEN, &answer),
            category(DECLINE, &[deny, review.clone(), go.clone()]),
            category(REVIEW, &[review, go]),
        ]));
        center.removeAllDeliveredNotifications();
        let done = RcBlock::new(|_: Bool, _: *mut NSError| {});
        center.requestAuthorizationWithOptions_completionHandler(Auth::Alert | Auth::Sound, &done);
        true
    }

    pub(super) fn post(alert: Alert) {
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(&alert.title));
        content.setSubtitle(&NSString::from_str(&alert.subtitle));
        content.setBody(&NSString::from_str(&alert.body));
        content.setThreadIdentifier(&NSString::from_str(&alert.path));
        content.setCategoryIdentifier(&NSString::from_str(alert.category));
        if alert.sound {
            content.setSound(Some(&UNNotificationSound::defaultSound()));
        }
        if let Some(session) = alert.session {
            let (prompt, tty) = alert.screen.unzip();
            let info = [("session", Some(session)), ("request", alert.request), ("prompt", prompt), ("tty", tty)];
            let (keys, values): (Vec<_>, Vec<_>) = info.into_iter()
                .filter_map(|(k, v)| Some((NSString::from_str(k), NSString::from_str(&v?))))
                .unzip();
            let keys: Vec<_> = keys.iter().map(|k| &**k).collect();
            let info = NSDictionary::from_retained_objects(&keys, &values);
            // Both keys and values are immutable property-list strings.
            unsafe { content.setUserInfo(info.cast_unchecked()) };
        }
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(&alert.id), &content, None,
        );
        Center::currentNotificationCenter().addNotificationRequest_withCompletionHandler(&request, None);
    }

    pub(super) fn remove(ids: HashSet<String>) {
        let center = Center::currentNotificationCenter();
        let ids: Vec<_> = ids.iter().map(|s| NSString::from_str(s)).collect();
        let ids = NSArray::from_retained_slice(&ids);
        center.removePendingNotificationRequestsWithIdentifiers(&ids);
        center.removeDeliveredNotificationsWithIdentifiers(&ids);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_app_executable_can_use_the_center() {
        use std::path::Path;
        assert!(mac::bundled(Path::new("/Applications/KitCutBar.app/Contents/MacOS/kitcutbar")));
        assert!(!mac::bundled(Path::new("/tmp/target/debug/kitcutbar")));
        assert!(!mac::bundled(Path::new("/tmp/project.app/target/debug/deps/kitcutbar-test")));
    }

    fn approval(detail: &str) -> Approval {
        Approval {
            id: "first".into(), tool: "Bash".into(), detail: detail.into(),
            truncated: false, escaped: false, rule: None,
        }
    }

    #[test]
    fn any_length_can_be_answered() {
        for text in ["ls".into(), "x".repeat(4000), "界".repeat(400), "a\nb\n\nc\n".into()] {
            assert!(fits(&approval(&text)));
        }
    }

    #[test]
    fn hidden_or_cut_commands_need_review() {
        for c in ['\t', '\r', '\0', '\u{7f}', '\u{85}', '\u{ad}', '\u{61c}', '\u{200b}',
            '\u{200d}', '\u{200f}', '\u{2028}', '\u{202e}', '\u{2066}', '\u{feff}', '\u{301}']
        {
            assert!(!fits(&approval(&format!("echo {c}ok"))), "{c:?}");
        }
        assert!(!fits(&Approval { truncated: true, ..approval("ls") }));
        assert!(!fits(&Approval { escaped: true, ..approval("ls") }));
    }

    #[test]
    fn only_complete_hooks_offer_answers() {
        let mut s = Session::new("claude", "one", "/work");
        let prompt = notice(&s, "waiting", true);
        assert_eq!(prompt.category, REVIEW);
        assert!(prompt.request.is_none());
        s.pending_cmd = Some("Allow?".into());
        assert_eq!(notice(&s, "waiting", false).category, REVIEW, "a prompt cut off on screen, or no certain tab");
        s.terminal = Some(crate::model::TerminalRef {
            app: "Terminal".into(), window_id: "1".into(), tab_index: 1, tty: "/dev/ttys001".into(),
        });
        let screen = notice(&s, "waiting", false);
        assert_eq!((screen.category, screen.id.as_str()), (SCREEN, "waiting:claude:one"));
        assert_eq!(screen.screen, Some(("Allow?".into(), "/dev/ttys001".into())));
        s.approvals.push(approval("echo   hi\n  # details"));
        let alert = notice(&s, "waiting", true);
        assert_eq!(alert.id, "approval:first");
        assert_eq!(alert.category, ANSWER);
        assert_eq!(alert.title, "✋ Claude Code wants to use Bash");
        assert_eq!(alert.subtitle, "Action needed · work");
        assert_eq!((prompt.title.as_str(), prompt.subtitle.as_str()), ("✋ Claude Code needs your input", "Action needed · work"));
        for kind in ["done", "error", "ended", "stuck"] {
            let report = notice(&s, kind, false);
            assert!(!report.title.contains('✋') && report.subtitle.is_empty(), "{kind}");
        }
        assert_eq!(alert.body, "echo   hi\n  # details");
        assert!(alert.screen.is_none(), "a hook request is answered through the hook");
        s.approvals[0].truncated = true;
        assert_eq!(notice(&s, "waiting", false).category, DECLINE);
        for kind in ["waiting", "error", "ended", "stuck"] {
            assert!(notice(&s, kind, true).sound);
            assert!(!notice(&s, kind, false).sound);
        }
        assert!(!notice(&s, "done", true).sound);
    }

    #[test]
    fn buttons_are_bound_to_the_original_request() {
        let mut click = Click {
            action: "approve".into(), category: ANSWER.into(),
            request: Some("first".into()), session: Some("claude:a".into()), ..Default::default()
        };
        let pending = ["second"];
        let Some(Decision::Answer(id, true)) = route(&click) else { panic!() };
        assert_eq!(id, "first");
        assert!(!pending.contains(&id));
        click.action = "deny".into();
        assert_eq!(route(&click), Some(Decision::Answer("first", false)));
        click.action = "review".into();
        assert_eq!(route(&click), Some(Decision::Review("claude:a", Some("first"))));
        // What can't be shown in full can be denied, never approved.
        click.category = DECLINE.into();
        click.action = "approve".into();
        assert_eq!(route(&click), None);
        click.action = "deny".into();
        assert_eq!(route(&click), Some(Decision::Answer("first", false)));
        // A screen prompt carries the text and tab it was read from.
        click.category = SCREEN.into();
        assert_eq!(route(&click), None, "nothing to compare the screen with");
        (click.prompt, click.tty) = (Some("Allow?".into()), Some("/dev/ttys001".into()));
        assert_eq!(route(&click), Some(Decision::Screen("claude:a", false, "Allow?", "/dev/ttys001")));
        click.action = "approve".into();
        assert_eq!(route(&click), Some(Decision::Screen("claude:a", true, "Allow?", "/dev/ttys001")));
        click.category = REVIEW.into();
        assert_eq!(route(&click), None);
        click.action = "review".into();
        assert_eq!(route(&click), Some(Decision::Review("claude:a", Some("first"))));
        click.request = None;
        assert_eq!(route(&click), Some(Decision::Review("claude:a", None)));
        click.action = "unknown".into();
        assert_eq!(route(&click), None);
        click.default = true;
        assert_eq!(route(&click), Some(Decision::Focus("claude:a")));
        click.session = None;
        assert_eq!(route(&click), Some(Decision::Panel));
    }

    fn finished(id: &str) -> Alert {
        notice(&Session::new("claude", id, &format!("/{id}")), "done", true)
    }

    #[test]
    fn grouping_keeps_only_unread_results() {
        let mut q = Queue::default();
        let now = Instant::now();
        let post = |id| Box::new(Post { alert: finished(id), row: 1, check: None });
        q.enqueue(post("one"), now);
        q.enqueue(post("two"), now + Duration::from_secs(1));
        assert_eq!(q.deadline, Some(now + COLLECT));
        q.settle(HashSet::from([finished("one").id]));
        q.due(now + Duration::from_secs(2));
        assert!(q.ready.is_empty());
        q.due(now + COLLECT);
        q.done.extend(q.ready.drain(..).map(|p| p.alert));
        let one = q.flush().unwrap();
        assert_eq!(one.title, "Claude Code finished 🎉");
        assert_eq!(one.id, "done:claude:two");
        for id in ["a", "b", "c"] {
            q.done.push(finished(id));
        }
        let group = q.flush().unwrap();
        assert_eq!(group.title, "3 agents finished");
        assert_eq!(group.body, "a, b, c");
        assert!(group.session.is_none() && !group.sound);
        assert!(!q.settle(HashSet::from([finished("b").id, finished("c").id])).contains(&group.id));
        assert!(q.settle(HashSet::from([finished("a").id])).contains(&group.id));
    }

    #[test]
    fn settlement_tracks_requests_sessions_and_inbox_rows() {
        let mut s = Session::new("claude", "a", "/work");
        s.status = "waiting".into();
        s.approvals.push(approval("ls"));
        let mut state = StatePayload { inbox: vec![], sessions: vec![s], history_count: 0, waiting: 1 };
        let before = live(&state);
        state.sessions[0].approvals.clear();
        let waiting = live(&state);
        assert_eq!(withdrawn(&before, &waiting), HashSet::from(["approval:first".into()]));
        state.sessions[0].status = "working".into();
        state.sessions[0].stuck = true;
        let stuck = live(&state);
        assert_eq!(withdrawn(&waiting, &stuck), HashSet::from(["waiting:claude:a".into()]));
        state.sessions[0].stuck = false;
        assert_eq!(withdrawn(&stuck, &live(&state)), HashSet::from(["stuck:claude:a".into()]));

        let db = rusqlite::Connection::open_in_memory().unwrap();
        inbox::init(&db);
        let s = &state.sessions[0];
        inbox::add(&db, &s.id, s, "done", "", 10);
        inbox::add(&db, "file", s, "conflict", "", 10);
        state.inbox = inbox::list(&db, &[], 10);
        let previous = live(&state);
        inbox::add(&db, &s.id, s, "done", "", 11);
        state.inbox = inbox::list(&db, &[], 11);
        assert_eq!(withdrawn(&previous, &live(&state)), HashSet::from([finished("a").id]));
        state.inbox.clear();
        let gone = withdrawn(&previous, &live(&state));
        assert_eq!(gone, HashSet::from([finished("a").id, "conflict:file".into()]));
        let mut q = Queue::default();
        q.ready.push_back(Box::new(Post { alert: finished("a"), row: 1, check: None }));
        q.settle(gone);
        assert!(q.ready.is_empty());
    }
}

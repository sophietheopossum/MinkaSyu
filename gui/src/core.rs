//! The update core, spoken to over its stdio: `minka-syu serve`, NDJSON in
//! both directions (MinkaLink's protocol). The QML window's Syu.qml did the
//! same through Quickshell's Process.
//!
//! The child and the requests it has yet to answer are MinkaIPC's
//! `child::Client`. MinkaSyu is its one user today, and MinkaLedger's
//! window is to be the second. The client runs a plain
//! std::process::Child, not the toolkit's Process: that one SIGTERMs its
//! child's whole process group when its owner goes away, and the core
//! starts paru's terminal. (The core now puts the terminal in a group of
//! its own as well.) When the window closes, the core reads EOF on its
//! stdin and exits by itself.
//!
//! What is MinkaSyu's own is here: which command the core is, the words its
//! user reads when it cannot answer, and starting it again when it dies.

use anti_webui::prelude::*;
use minka_ipc::child::{self, Answer, News};
use serde_json::Value;
use std::cell::RefCell;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::Duration;

pub type Reply = Result<Value, String>;
type BroadcastFn = Box<dyn Fn(&str, Value)>;
type StatusFn = Box<dyn Fn(Result<(), String>)>;

struct Core {
    client: child::Client,
    /// The command the core is, before its `serve`: [`core_command`], or
    /// the stand-in of a test.
    command: Box<dyn Fn() -> Command>,
    on_broadcast: BroadcastFn,
    on_status: StatusFn,
}

thread_local! {
    static CORE: RefCell<Option<Rc<Core>>> = const { RefCell::new(None) };
}

fn core() -> Option<Rc<Core>> {
    CORE.with(|c| c.borrow().clone())
}

/// The core: $MINKA_SYU_BIN, else this binary run as `minka-syu`. MinkaDE's
/// one binary holds both, and /proc/self/exe is the build this window runs
/// even after an upgrade replaced the file, so a restarted core always
/// speaks the window's protocol.
fn core_command() -> Command {
    use std::os::unix::process::CommandExt;
    match std::env::var_os("MINKA_SYU_BIN").filter(|v| !v.is_empty()) {
        Some(p) => Command::new(p),
        None => {
            let mut core = Command::new("/proc/self/exe");
            core.arg0("minka-syu");
            core
        }
    }
}

/// Starts the core. Must run inside the window's root (the message channel
/// lives as long as that owner). `on_broadcast` receives {event, payload}
/// pushes; `on_status` hears Ok on every (re)start and Err when it dies.
pub fn start(
    on_broadcast: impl Fn(&str, Value) + 'static,
    on_status: impl Fn(Result<(), String>) + 'static,
) {
    start_with(core_command, on_broadcast, on_status);
}

/// [`start`], with the command the core is given by the caller.
fn start_with(
    command: impl Fn() -> Command + 'static,
    on_broadcast: impl Fn(&str, Value) + 'static,
    on_status: impl Fn(Result<(), String>) + 'static,
) {
    let sender = ui_channel(|event: child::Event| handle(event));
    let core = Rc::new(Core {
        // The core's stderr stays the window's own, so its notes land in
        // the window's log.
        client: child::Client::new("minka-syu-core", child::Stderr::Untouched, move |event| {
            sender.send(event)
        }),
        command: Box::new(command),
        on_broadcast: Box::new(on_broadcast),
        on_status: Box::new(on_status),
    });
    CORE.with(|c| *c.borrow_mut() = Some(Rc::clone(&core)));
    spawn(&core);
}

fn spawn(core: &Rc<Core>) {
    let mut command = (core.command)();
    command.arg("serve").stderr(Stdio::inherit());
    match core.client.start(command) {
        Ok(()) => (core.on_status)(Ok(())),
        Err(e) => (core.on_status)(Err(format!("cannot start minka-syu serve: {e}"))),
    }
}

fn handle(event: child::Event) {
    let Some(core) = core() else { return };
    match core.client.handle(event) {
        Some(News::Broadcast { event, payload }) => (core.on_broadcast)(&event, payload),
        // The requests the core had not answered have been answered.
        Some(News::Exited) => {
            let generation = core.client.generation();
            (core.on_status)(Err("update core exited; restarting it".into()));
            // A crash-looping core is retried every few seconds, not spun on.
            set_timeout(Duration::from_secs(3), move || {
                if let Some(core) = self::core()
                    && core.client.generation() == generation
                {
                    spawn(&core);
                }
            });
        }
        Some(News::Stderr(_)) | None => {}
    }
}

/// One request; `on_reply` runs on the UI thread with the result or the
/// error message.
pub fn request(method: &str, params: Value, on_reply: impl FnOnce(Reply) + 'static) {
    let Some(core) = core() else {
        on_reply(Err("update core not started".into()));
        return;
    };
    core.client.request(method, params, move |answer| {
        on_reply(match answer {
            Answer::Reply(Ok(result)) => Ok(result),
            Answer::Reply(Err(err)) => Err(err
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| err.to_string())),
            Answer::NotSent => Err("update core is not running".into()),
            Answer::Exited => Err("update core exited".into()),
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use anti_webui::core::channel::{pump, set_thread_waker};
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::{Arc, mpsc};

    /// A core for the test: started with what the window starts its core
    /// with, it says so. It answers `check`, refuses `remove` in two ways,
    /// says nothing to `wait` and ends at `quit`.
    const FAKE_CORE: &str = r#"
printf '{"event":"started","payload":"%s"}\n' "$*"
while IFS= read -r line; do
    id=${line#*\"id\":}; id=${id%%,*}
    method=${line#*\"method\":\"}; method=${method%%\"*}
    case $method in
        check) printf '{"id":%s,"result":{"updates":3}}\n' "$id" ;;
        remove) printf '{"id":%s,"error":{"code":"refused","message":"nothing to remove"}}\n' "$id" ;;
        remove_oddly) printf '{"id":%s,"error":["no","words"]}\n' "$id" ;;
        quit) exit 0 ;;
    esac
done
"#;

    /// The script's directory, removed when the test is over.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The window's side of the core, on a fake one: no window is opened,
    /// and the channel to the UI thread is run by hand. The timer that
    /// starts a dead core again is set here as well, but nothing runs a
    /// timer in a test, so the restart itself is not seen.
    #[test]
    fn the_window_hears_a_fake_core_in_the_words_it_always_had() {
        let scratch = Scratch(
            std::env::temp_dir().join(format!("minka-syu-gui-test-{}-core", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(&scratch.0);
        std::fs::create_dir_all(&scratch.0).unwrap();
        let script = scratch.0.join("core.sh");
        std::fs::write(&script, FAKE_CORE).unwrap();

        // Each send to the UI thread wakes this test, which then lets what
        // was sent reach `handle`.
        let (woke, wakes) = mpsc::channel();
        set_thread_waker(Arc::new(move || {
            let _ = woke.send(());
        }));
        let heard: Rc<RefCell<Vec<String>>> = Rc::default();
        let hear = |who: &'static str| {
            let heard = Rc::clone(&heard);
            move |reply: Reply| heard.borrow_mut().push(format!("{who}: {reply:?}"))
        };
        let until = |count: usize| {
            loop {
                pump();
                if heard.borrow().len() >= count {
                    return;
                }
                let waited = wakes.recv_timeout(Duration::from_secs(20));
                assert!(waited.is_ok(), "waited for {count} lines, heard {:?}", heard.borrow());
            }
        };

        request("check", Value::Null, hear("early"));
        assert_eq!(*heard.borrow(), [r#"early: Err("update core not started")"#]);

        let (broadcasts, statuses) = (Rc::clone(&heard), Rc::clone(&heard));
        start_with(
            move || {
                let mut sh = Command::new("/bin/sh");
                sh.arg(&script);
                sh
            },
            move |event, payload| broadcasts.borrow_mut().push(format!("{event}: {payload}")),
            move |status| statuses.borrow_mut().push(format!("status: {status:?}")),
        );
        assert_eq!(heard.borrow()[1], "status: Ok(())", "told before `start` returns");
        until(3);
        assert_eq!(heard.borrow()[2], r#"started: "serve""#);

        request("check", json!({ "refresh": true }), hear("check"));
        request("remove", Value::Null, hear("remove"));
        request("remove_oddly", Value::Null, hear("remove_oddly"));
        until(6);
        assert_eq!(
            heard.borrow()[3..],
            [
                r#"check: Ok(Object {"updates": Number(3)})"#,
                r#"remove: Err("nothing to remove")"#,
                r#"remove_oddly: Err("[\"no\",\"words\"]")"#,
            ]
        );

        // The core dies with two requests unanswered.
        request("wait", Value::Null, hear("wait"));
        request("quit", Value::Null, hear("quit"));
        until(9);
        assert_eq!(
            heard.borrow()[6..],
            [
                r#"wait: Err("update core exited")"#,
                r#"quit: Err("update core exited")"#,
                r#"status: Err("update core exited; restarting it")"#,
            ]
        );

        request("check", Value::Null, hear("late"));
        assert_eq!(heard.borrow()[9], r#"late: Err("update core is not running")"#);
        assert_eq!(heard.borrow().len(), 10);
    }

    /// A core that cannot be started: the window is told why, once, and
    /// there is no child to ask. The restart is set where an exit is heard,
    /// and a child that was never started has none to tell. The timer
    /// itself cannot be seen from a test.
    #[test]
    fn a_core_that_cannot_be_started_is_said_so_once_and_takes_no_request() {
        let heard: Rc<RefCell<Vec<String>>> = Rc::default();
        let (broadcasts, statuses, late) =
            (Rc::clone(&heard), Rc::clone(&heard), Rc::clone(&heard));
        start_with(
            || Command::new("/no/such/minka-syu"),
            move |event, payload| broadcasts.borrow_mut().push(format!("{event}: {payload}")),
            move |status| statuses.borrow_mut().push(format!("status: {status:?}")),
        );
        assert_eq!(heard.borrow().len(), 1, "told before `start` returns: {:?}", heard.borrow());
        let said = heard.borrow()[0].clone();
        assert!(said.starts_with(r#"status: Err("cannot start minka-syu serve: "#), "{said}");

        request("check", Value::Null, move |reply| {
            late.borrow_mut().push(format!("late: {reply:?}"))
        });
        assert_eq!(heard.borrow()[1], r#"late: Err("update core is not running")"#);

        // Nothing else was said, and no child was started since.
        let core = core().expect("the core is kept, though it has no child");
        assert_eq!((heard.borrow().len(), core.client.generation()), (2, 1));
        // The thread is left with no core, for a test that runs on it next:
        // the other one begins by asking a core that was not started.
        CORE.with(|c| c.borrow_mut().take());
    }
}

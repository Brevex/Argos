//! The recovery engine as the window sees it: a process to talk to.
//!
//! `argos serve` runs as a child and speaks JSON-RPC over its pipes. A thread
//! reads what it says: an answer goes to the call waiting for it, and anything
//! else is passed on as it arrives. Nothing polls (`A-EVENTS-NOT-POLLING`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use argos_ipc::{
    Call, Notification, Outcome, Reply, Request, Response, SCHEMA_VERSION, State, Warning,
};

/// Environment variable naming the engine's program file, for a window started
/// from a checkout. In an installed application the two are side by side.
const ENGINE_PATH_VAR: &str = "ARGOS_ENGINE";

/// How long a closing connection waits for the engine to finish by itself.
///
/// An engine whose input ends stops its run and writes the manifest, and files
/// without a manifest cannot be traced to a sector (`A-PROVENANCE`). It may be
/// halfway through an image when it is told, so the wait is generous.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);

/// How often a closing connection looks whether the engine has left.
const SHUTDOWN_POLL: Duration = Duration::from_millis(25);

/// The calls without an answer yet, by request id.
///
/// `None` once the connection is over, so that a call made too late fails
/// instead of waiting for ever.
type Waiting = Mutex<Option<HashMap<u64, SyncSender<Outcome>>>>;

/// A running engine.
pub struct Engine {
    child: Mutex<Child>,
    waiting: Arc<Waiting>,
    next_id: AtomicU64,
}

impl Engine {
    /// Starts the engine and agrees with it on the wire format. What it says
    /// without being asked goes to `tell`.
    ///
    /// The engine inherits this process' privileges, which are the ones a raw
    /// disk needs (see [`crate::elevate`]).
    ///
    /// # Errors
    ///
    /// Fails when the engine cannot be found or started, and when it speaks
    /// another [`SCHEMA_VERSION`]: two builds that disagree about the format
    /// would misread each other.
    pub fn connect(tell: impl Fn(Notification) + Send + 'static) -> Result<Self, String> {
        let mut command = Command::new(locate()?);
        command.arg("serve");
        Self::start(command, tell)
    }

    /// Runs `command` as the engine and shakes hands with it.
    fn start(
        mut command: Command,
        tell: impl Fn(Notification) + Send + 'static,
    ) -> Result<Self, String> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|err| format!("cannot start the recovery engine ({command:?}): {err}"))?;
        let output = child.stdout.take().ok_or("the engine has no output")?;
        let waiting = Arc::new(Mutex::new(Some(HashMap::new())));
        let engine = Self {
            child: Mutex::new(child),
            waiting: Arc::clone(&waiting),
            next_id: AtomicU64::new(0),
        };
        std::thread::spawn(move || listen(BufReader::new(output), &waiting, tell));

        let schema = SCHEMA_VERSION;
        match engine.call(Call::Handshake { schema })? {
            Reply::Hello(hello) if hello.schema == schema => Ok(engine),
            Reply::Hello(hello) => Err(format!(
                "this window speaks wire format {schema} and the recovery engine speaks {}; they \
                 are different builds",
                hello.schema
            )),
            _ => Err("the engine answered a handshake with something else".to_owned()),
        }
    }

    /// Makes `call` and waits for its answer.
    ///
    /// # Errors
    ///
    /// Fails when the engine cannot be reached or leaves before it answers.
    /// When it refuses the call, the message is the engine's own.
    pub fn call(&self, call: Call) -> Result<Reply, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let line = argos_ipc::to_line(&Request::new(id, call))
            .map_err(|err| format!("cannot encode the request: {err}"))?;
        let gone = || "the recovery engine stopped before answering".to_owned();

        let (answer, answered) = mpsc::sync_channel(1);
        lock(&self.waiting)
            .as_mut()
            .ok_or_else(gone)?
            .insert(id, answer);
        lock(&self.child)
            .stdin
            .as_mut()
            .ok_or_else(gone)?
            .write_all(line.as_bytes())
            .map_err(|err| format!("cannot reach the recovery engine: {err}"))?;
        match answered.recv().map_err(|_closed| gone())? {
            Outcome::Result(reply) => Ok(*reply),
            Outcome::Error(failure) => Err(failure.message),
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        lock(&self.waiting).take();
        let child = self.child.get_mut().unwrap_or_else(PoisonError::into_inner);
        // The end of its input is what tells the engine to stop.
        drop(child.stdin.take());
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(SHUTDOWN_POLL),
                Err(_) => break,
            }
        }
        // Worse than letting it finish, and better than a privileged process
        // reading a disk for a window that is gone.
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Passes on what the engine says until it says no more.
///
/// A line that is neither an answer nor a notification comes from another
/// version and is dropped: a meaning invented for it would be worse.
///
/// An end that this side did not ask for is told too, in the engine's own words.
/// An engine that was killed says nothing, and the window would show a run under
/// way for ever.
fn listen(output: impl BufRead, waiting: &Waiting, tell: impl Fn(Notification)) {
    for line in output.lines().map_while(Result::ok) {
        if let Ok(response) = serde_json::from_str::<Response>(&line) {
            let caller = response
                .id
                .and_then(|id| lock(waiting).as_mut()?.remove(&id));
            if let Some(caller) = caller {
                let _ = caller.send(response.outcome);
            }
        } else if let Ok(notification) = serde_json::from_str(&line) {
            tell(notification);
        }
    }
    if lock(waiting).take().is_some() {
        tell(Notification::Warning(Warning {
            text: "the recovery engine stopped unexpectedly".to_owned(),
        }));
        tell(Notification::State(State {
            state: "failed".to_owned(),
        }));
    }
}

/// Where the engine's program file is.
fn locate() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os(ENGINE_PATH_VAR) {
        return Ok(path.into());
    }
    let name = format!("argos{}", std::env::consts::EXE_SUFFIX);
    std::env::current_exe()
        .ok()
        .map(|own| own.with_file_name(&name))
        .filter(|path| path.is_file())
        .ok_or_else(|| {
            format!(
                "the recovery engine ({name}) was not found next to this application; set \
                 {ENGINE_PATH_VAR} to its path"
            )
        })
}

/// Locks `mutex` even after a panic elsewhere: what these guard is whole
/// between two statements, and one failed call must not end the connection.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::{Command, Engine, HashMap, Mutex, Notification, Outcome, listen, lock, mpsc};

    #[test]
    fn answers_reach_their_calls_and_the_rest_is_passed_on_until_the_end() {
        let said = concat!(
            r#"{"method":"stored","params":{"artifacts":3,"bytes":4096}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":7,"result":{"done":true}}"#,
            "\nnot a message\n",
            r#"{"jsonrpc":"2.0","id":8,"error":{"code":-32003,"message":"busy"}}"#,
            "\n",
        );
        let (first, second) = (mpsc::sync_channel(1), mpsc::sync_channel(1));
        let waiting = Mutex::new(Some(HashMap::from([(7, first.0), (8, second.0)])));
        let told = RefCell::new(Vec::new());
        listen(said.as_bytes(), &waiting, |notification| {
            told.borrow_mut().push(notification);
        });

        assert!(matches!(first.1.recv(), Ok(Outcome::Result(_))));
        assert!(
            matches!(second.1.recv(), Ok(Outcome::Error(failure)) if failure.message == "busy")
        );
        assert!(matches!(
            told.borrow().as_slice(),
            [Notification::Stored(stored), Notification::Warning(_), Notification::State(state)]
                if stored.artifacts == 3 && state.state == "failed"
        ));
        assert!(
            lock(&waiting).is_none(),
            "a call made after the end would wait for ever"
        );

        // An end that was asked for is not news.
        listen(&b""[..], &waiting, |notification| {
            told.borrow_mut().push(notification);
        });
        assert_eq!(told.borrow().len(), 3);
    }

    #[test]
    fn a_program_that_is_not_the_engine_is_refused_and_not_waited_for() {
        // This test's own binary: it prints lines that are no messages, and
        // leaves.
        let mut stranger = Command::new(std::env::current_exe().expect("own path"));
        stranger.arg("--list");
        let refused = Engine::start(stranger, |_said| {});
        let reason = refused.err().expect("nothing shook hands");
        assert!(reason.contains("recovery engine"), "{reason}");
    }
}

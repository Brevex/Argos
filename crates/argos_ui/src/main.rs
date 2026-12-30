//! The window of Argos: it draws, and asks the engine for everything else.
//!
//! This crate recovers nothing and could not: `argos_ipc`, the wire format, is
//! all it links of the project. It starts `argos serve`, passes the window's
//! commands to it and shows what it says. Every command is one of `argos` at a
//! terminal as well (`A-SHELL-NO-DOMAIN`, `A-CLI-FIRST`).
//!
//! The process is privileged before it draws (see [`elevate`]), with a web view
//! inside it. What contains that is the capability list and the content
//! security policy: the page loads nothing remote, runs no program, opens no
//! socket and reads no file.

// A window needs no console behind it.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod elevate;

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use argos_ipc::{
    AcquireStarted, Call, Inventory, Notification, Outcome, Reply, Request, Response,
    SCHEMA_VERSION, ScanRequest, ScanStarted, Warning,
};
use tauri::{AppHandle, Emitter, State};

/// The event that carries what the engine says to the page. There is one for
/// every kind of message, and each says which kind it is.
const ENGINE_EVENT: &str = "argos://engine";

/// Where the page's preferences are kept, in the home of whoever opened Argos.
///
/// The web view's own storage belongs to the administrator: everybody at this
/// computer would share a theme chosen there, and nobody would find it.
const PREFERENCES_PATH: &str = ".config/argos/ui.json";

/// The engine the window talks to. There is one at a time, because two scans
/// would compete for the disk.
#[derive(Default)]
struct EngineConnection {
    engine: Mutex<Option<Arc<Engine>>>,
}

impl EngineConnection {
    /// Makes one call, and has `extract` take what was asked for out of the
    /// answer.
    async fn call<T: Send + 'static>(
        &self,
        call: Call,
        extract: fn(Reply) -> Option<T>,
    ) -> Result<T, String> {
        let engine = lock_ignoring_poison(&self.engine)
            .clone()
            .ok_or("not connected to the recovery engine")?;
        run_blocking(move || {
            extract(engine.call(call)?)
                .ok_or_else(|| "the engine answered with an unexpected shape".to_owned())
        })
        .await
    }
}

/// Runs `work` where it may block. The engine answers at the speed of a disk,
/// and the window has to keep drawing.
async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|err| format!("the call did not finish: {err}"))?
}

/// Starts an engine. One that was connected before is told to stop.
#[tauri::command]
async fn connect(app: AppHandle, connection: State<'_, EngineConnection>) -> Result<(), String> {
    let engine = run_blocking(move || {
        Engine::connect(move |notification| {
            // Fails only when the window is gone, and nobody is left to tell.
            let _ = app.emit(ENGINE_EVENT, notification);
        })
    })
    .await?;
    let previous = lock_ignoring_poison(&connection.engine).replace(Arc::new(engine));
    drop(previous);
    Ok(())
}

/// The media this machine exposes.
#[tauri::command]
async fn devices(connection: State<'_, EngineConnection>) -> Result<Inventory, String> {
    let extract = |reply| match reply {
        Reply::Inventory(inventory) => Some(*inventory),
        _ => None,
    };
    connection.call(Call::DevicesList, extract).await
}

/// Starts a scan. What it recovers goes to the destination folder, and the page
/// never reads it back.
#[tauri::command]
async fn scan_start(
    connection: State<'_, EngineConnection>,
    request: ScanRequest,
) -> Result<ScanStarted, String> {
    let extract = |reply| match reply {
        Reply::Started(started) => Some(started),
        _ => None,
    };
    connection
        .call(Call::ScanStart(Box::new(request)), extract)
        .await
}

/// Copies a disk into an image file, for scans to read instead of the disk.
#[tauri::command]
async fn acquire_start(
    connection: State<'_, EngineConnection>,
    source: String,
    to: String,
) -> Result<AcquireStarted, String> {
    let extract = |reply| match reply {
        Reply::Acquiring(started) => Some(started),
        _ => None,
    };
    connection
        .call(Call::AcquireStart { source, to }, extract)
        .await
}

/// Suspends the running scan, which keeps what it has.
#[tauri::command]
async fn scan_pause(connection: State<'_, EngineConnection>) -> Result<(), String> {
    connection.call(Call::ScanPause, done).await
}

/// Resumes a paused scan.
#[tauri::command]
async fn scan_resume(connection: State<'_, EngineConnection>) -> Result<(), String> {
    connection.call(Call::ScanResume, done).await
}

/// Stops the running scan or copy, which keeps what it has.
#[tauri::command]
async fn scan_cancel(connection: State<'_, EngineConnection>) -> Result<(), String> {
    connection.call(Call::ScanCancel, done).await
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "`EngineConnection::call` hands every reader the answer itself; this one has nothing to take"
)]
fn done(reply: Reply) -> Option<()> {
    matches!(reply, Reply::Done(_)).then_some(())
}

/// The folder a file dialog should open in, or nothing when that is not known.
/// Only the dialog uses it: the page itself cannot read a folder.
#[tauri::command]
fn invoker_home() -> String {
    elevate::invoker_home().unwrap_or_default()
}

/// The preferences last stored, as the page wrote them. Nothing when there are
/// none, or none that can be read: a window without a preference still draws.
#[tauri::command]
fn preferences_read() -> String {
    elevate::home::read(PREFERENCES_PATH).unwrap_or_default()
}

/// Replaces the stored preferences. Those that cannot be stored last as long as
/// the window.
#[tauri::command]
fn preferences_write(text: &str) -> Result<(), String> {
    elevate::home::write(PREFERENCES_PATH, text)
        .map_err(|err| format!("cannot write {PREFERENCES_PATH}: {err}"))
}

fn main() {
    match elevate::acquire_privileges() {
        Ok(true) => {}
        Ok(false) => return,
        Err(reason) => return elevate::show_error(&reason),
    }
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(EngineConnection::default())
        .invoke_handler(tauri::generate_handler![
            connect,
            devices,
            scan_start,
            scan_pause,
            scan_resume,
            scan_cancel,
            acquire_start,
            invoker_home,
            preferences_read,
            preferences_write,
        ])
        .run(tauri::generate_context!())
        .unwrap_or_else(|err| panic!("the window could not start: {err}"));
}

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
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// The calls without an answer yet, by request id.
///
/// `None` once the connection is over, so that a call made too late fails
/// instead of waiting for ever.
type PendingCalls = Mutex<Option<HashMap<u64, SyncSender<Outcome>>>>;

/// A running engine.
struct Engine {
    child: Mutex<Child>,
    pending_calls: Arc<PendingCalls>,
    next_id: AtomicU64,
}

impl Engine {
    /// Starts the engine and agrees with it on the wire format. What it says
    /// without being asked goes to `on_notification`.
    ///
    /// The engine inherits this process' privileges, which are the ones a raw
    /// disk needs (see [`elevate`]).
    ///
    /// # Errors
    ///
    /// Fails when the engine cannot be found or started, and when it speaks
    /// another [`SCHEMA_VERSION`]: two builds that disagree about the format
    /// would misread each other.
    fn connect(on_notification: impl Fn(Notification) + Send + 'static) -> Result<Self, String> {
        let mut command = Command::new(locate_engine()?);
        command.arg("serve");
        Self::start(command, on_notification)
    }

    /// Runs `command` as the engine and shakes hands with it.
    fn start(
        mut command: Command,
        on_notification: impl Fn(Notification) + Send + 'static,
    ) -> Result<Self, String> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|err| format!("cannot start the recovery engine ({command:?}): {err}"))?;
        let output = child.stdout.take().ok_or("the engine has no output")?;
        let pending_calls = Arc::new(Mutex::new(Some(HashMap::new())));
        let engine = Self {
            child: Mutex::new(child),
            pending_calls: Arc::clone(&pending_calls),
            next_id: AtomicU64::new(0),
        };
        std::thread::spawn(move || {
            dispatch_messages(BufReader::new(output), &pending_calls, on_notification);
        });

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
    fn call(&self, call: Call) -> Result<Reply, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let line = argos_ipc::to_line(&Request::new(id, call))
            .map_err(|err| format!("cannot encode the request: {err}"))?;
        let stopped = || "the recovery engine stopped before answering".to_owned();

        let (outcome_sender, outcome) = mpsc::sync_channel(1);
        lock_ignoring_poison(&self.pending_calls)
            .as_mut()
            .ok_or_else(stopped)?
            .insert(id, outcome_sender);
        lock_ignoring_poison(&self.child)
            .stdin
            .as_mut()
            .ok_or_else(stopped)?
            .write_all(line.as_bytes())
            .map_err(|err| format!("cannot reach the recovery engine: {err}"))?;
        match outcome.recv().map_err(|_closed| stopped())? {
            Outcome::Result(reply) => Ok(*reply),
            Outcome::Error(failure) => Err(failure.message),
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        lock_ignoring_poison(&self.pending_calls).take();
        let child = self.child.get_mut().unwrap_or_else(PoisonError::into_inner);
        // The end of its input is what tells the engine to stop.
        drop(child.stdin.take());
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(SHUTDOWN_POLL_INTERVAL),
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
fn dispatch_messages(
    output: impl BufRead,
    pending_calls: &PendingCalls,
    on_notification: impl Fn(Notification),
) {
    for line in output.lines().map_while(Result::ok) {
        if let Ok(response) = serde_json::from_str::<Response>(&line) {
            let caller = response
                .id
                .and_then(|id| lock_ignoring_poison(pending_calls).as_mut()?.remove(&id));
            if let Some(caller) = caller {
                let _ = caller.send(response.outcome);
            }
        } else if let Ok(notification) = serde_json::from_str(&line) {
            on_notification(notification);
        }
    }
    if lock_ignoring_poison(pending_calls).take().is_some() {
        on_notification(Notification::Warning(Warning {
            text: "the recovery engine stopped unexpectedly".to_owned(),
        }));
        on_notification(Notification::State(argos_ipc::State {
            state: "failed".to_owned(),
        }));
    }
}

/// Where the engine's program file is.
fn locate_engine() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os(ENGINE_PATH_VAR) {
        return Ok(path.into());
    }
    let name = format!("argos{}", std::env::consts::EXE_SUFFIX);
    std::env::current_exe()
        .ok()
        .map(|program| program.with_file_name(&name))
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
fn lock_ignoring_poison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::{
        Command, Engine, HashMap, Mutex, Notification, Outcome, dispatch_messages,
        lock_ignoring_poison, mpsc,
    };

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
        let pending_calls = Mutex::new(Some(HashMap::from([(7, first.0), (8, second.0)])));
        let told = RefCell::new(Vec::new());
        dispatch_messages(said.as_bytes(), &pending_calls, |notification| {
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
            lock_ignoring_poison(&pending_calls).is_none(),
            "a call made after the end would wait for ever"
        );

        // An end that was asked for is not news.
        dispatch_messages(&b""[..], &pending_calls, |notification| {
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

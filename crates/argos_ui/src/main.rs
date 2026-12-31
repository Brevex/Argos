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
use std::{env, thread};

use argos_ipc::{
    AcquireStarted, Call, Inventory, Notification, Outcome, Reply, Request, Response,
    SCHEMA_VERSION, ScanRequest, ScanStarted, Warning,
};
use tauri::{AppHandle, Emitter, State};

const ENGINE_EVENT: &str = "argos://engine";
const PREFERENCES_PATH: &str = ".config/argos/ui.json";
const ENGINE_PATH_VAR: &str = "ARGOS_ENGINE";

const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(25);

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

#[derive(Default)]
struct EngineConnection {
    engine: Mutex<Option<Arc<Engine>>>,
}

impl EngineConnection {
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

    async fn command(&self, call: Call) -> Result<(), String> {
        self.call(call, |reply| matches!(reply, Reply::Done(_)).then_some(()))
            .await
    }
}

async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|err| format!("the call did not finish: {err}"))?
}

#[tauri::command]
async fn connect(app: AppHandle, connection: State<'_, EngineConnection>) -> Result<(), String> {
    let engine = run_blocking(move || {
        Engine::connect(move |notification| {
            let _ = app.emit(ENGINE_EVENT, notification);
        })
    })
    .await?;
    let previous = lock_ignoring_poison(&connection.engine).replace(Arc::new(engine));
    drop(previous);
    Ok(())
}

#[tauri::command]
async fn devices(connection: State<'_, EngineConnection>) -> Result<Inventory, String> {
    let extract = |reply| match reply {
        Reply::Inventory(inventory) => Some(*inventory),
        _ => None,
    };
    connection.call(Call::DevicesList, extract).await
}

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

#[tauri::command]
async fn scan_pause(connection: State<'_, EngineConnection>) -> Result<(), String> {
    connection.command(Call::ScanPause).await
}

#[tauri::command]
async fn scan_resume(connection: State<'_, EngineConnection>) -> Result<(), String> {
    connection.command(Call::ScanResume).await
}

#[tauri::command]
async fn scan_cancel(connection: State<'_, EngineConnection>) -> Result<(), String> {
    connection.command(Call::ScanCancel).await
}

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

#[tauri::command]
fn invoker_home() -> String {
    elevate::invoker_home().unwrap_or_default()
}

#[tauri::command]
fn preferences_read() -> String {
    elevate::home::read(PREFERENCES_PATH).unwrap_or_default()
}

#[tauri::command]
fn preferences_write(text: &str) -> Result<(), String> {
    elevate::home::write(PREFERENCES_PATH, text)
        .map_err(|err| format!("cannot write {PREFERENCES_PATH}: {err}"))
}

type PendingCalls = Mutex<Option<HashMap<u64, SyncSender<Outcome>>>>;

struct Engine {
    child: Mutex<Child>,
    pending_calls: Arc<PendingCalls>,
    next_id: AtomicU64,
}

impl Engine {
    fn connect(on_notification: impl Fn(Notification) + Send + 'static) -> Result<Self, String> {
        let mut command = Command::new(locate_engine()?);
        command.arg("serve");
        Self::start(command, on_notification)
    }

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
        thread::spawn(move || {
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
        drop(child.stdin.take());
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => thread::sleep(SHUTDOWN_POLL_INTERVAL),
                Err(_) => break,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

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

fn locate_engine() -> Result<PathBuf, String> {
    if let Some(path) = env::var_os(ENGINE_PATH_VAR) {
        return Ok(path.into());
    }
    let name = format!("argos{}", env::consts::EXE_SUFFIX);
    env::current_exe()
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
        let lines = concat!(
            r#"{"method":"stored","params":{"artifacts":3,"bytes":4096}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":7,"result":{"done":true}}"#,
            "\nnot a message\n",
            r#"{"jsonrpc":"2.0","id":8,"error":{"code":-32003,"message":"busy"}}"#,
            "\n",
        );
        let (first, second) = (mpsc::sync_channel(1), mpsc::sync_channel(1));
        let pending_calls = Mutex::new(Some(HashMap::from([(7, first.0), (8, second.0)])));
        let received = RefCell::new(Vec::new());
        dispatch_messages(lines.as_bytes(), &pending_calls, |notification| {
            received.borrow_mut().push(notification);
        });

        assert!(matches!(first.1.recv(), Ok(Outcome::Result(_))));
        assert!(
            matches!(second.1.recv(), Ok(Outcome::Error(failure)) if failure.message == "busy")
        );
        assert!(matches!(
            received.borrow().as_slice(),
            [Notification::Stored(stored), Notification::Warning(_), Notification::State(state)]
                if stored.artifacts == 3 && state.state == "failed"
        ));
        assert!(
            lock_ignoring_poison(&pending_calls).is_none(),
            "a call made after the end would wait for ever"
        );

        dispatch_messages(&b""[..], &pending_calls, |notification| {
            received.borrow_mut().push(notification);
        });
        assert_eq!(received.borrow().len(), 3);
    }

    #[test]
    fn a_program_that_is_not_the_engine_is_refused_and_not_waited_for() {
        let mut another_program = Command::new(std::env::current_exe().expect("own path"));
        another_program.arg("--list");
        let reason = Engine::start(another_program, |_| {})
            .err()
            .expect("nothing shook hands");
        assert!(reason.contains("recovery engine"), "{reason}");
    }
}

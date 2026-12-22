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
mod engine;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use argos_ipc::{Call, Reply, dto};
use tauri::{AppHandle, Emitter, State};

use engine::{Engine, lock};

/// The event that carries what the engine says to the page. There is one for
/// every kind of message, and each says which kind it is.
const EVENT: &str = "argos://engine";

/// Where the page's preferences are kept, in the home of whoever opened Argos.
///
/// The web view's own storage belongs to the administrator: everybody at this
/// computer would share a theme chosen there, and nobody would find it.
const PREFERENCES: &str = ".config/argos/ui.json";

/// The engine the window talks to. There is one at a time, because two scans
/// would compete for the disk.
#[derive(Default)]
struct Shell {
    engine: Mutex<Option<Arc<Engine>>>,
}

impl Shell {
    /// Makes one call, and has `read` take what was asked for out of the
    /// answer.
    async fn call<T: Send + 'static>(
        &self,
        call: Call,
        read: fn(Reply) -> Option<T>,
    ) -> Result<T, String> {
        let engine = lock(&self.engine)
            .clone()
            .ok_or("not connected to the recovery engine")?;
        aside(move || {
            read(engine.call(call)?)
                .ok_or_else(|| "the engine answered with an unexpected shape".to_owned())
        })
        .await
    }
}

/// Runs `work` where it may block. The engine answers at the speed of a disk,
/// and the window has to keep drawing.
async fn aside<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|err| format!("the call did not finish: {err}"))?
}

/// Starts an engine. One that was connected before is told to stop.
#[tauri::command]
async fn connect(app: AppHandle, shell: State<'_, Shell>) -> Result<(), String> {
    let engine = aside(move || {
        Engine::connect(move |said| {
            // Fails only when the window is gone, and nobody is left to tell.
            let _ = app.emit(EVENT, said);
        })
    })
    .await?;
    let before = lock(&shell.engine).replace(Arc::new(engine));
    drop(before);
    Ok(())
}

/// The media this machine exposes.
#[tauri::command]
async fn devices(shell: State<'_, Shell>) -> Result<dto::Inventory, String> {
    let read = |reply| match reply {
        Reply::Inventory(inventory) => Some(*inventory),
        _ => None,
    };
    shell.call(Call::DevicesList, read).await
}

/// Starts a scan. What it recovers goes to the destination folder, and the page
/// never reads it back.
#[tauri::command]
async fn scan_start(
    shell: State<'_, Shell>,
    request: dto::ScanRequest,
) -> Result<dto::ScanStarted, String> {
    let read = |reply| match reply {
        Reply::Started(started) => Some(started),
        _ => None,
    };
    shell.call(Call::ScanStart(Box::new(request)), read).await
}

/// Copies a disk into an image file, for scans to read instead of the disk.
#[tauri::command]
async fn acquire_start(
    shell: State<'_, Shell>,
    source: String,
    to: String,
) -> Result<dto::AcquireStarted, String> {
    let read = |reply| match reply {
        Reply::Acquiring(started) => Some(started),
        _ => None,
    };
    shell.call(Call::AcquireStart { source, to }, read).await
}

/// Suspends the running scan, which keeps what it has.
#[tauri::command]
async fn scan_pause(shell: State<'_, Shell>) -> Result<(), String> {
    shell.call(Call::ScanPause, done).await
}

/// Resumes a paused scan.
#[tauri::command]
async fn scan_resume(shell: State<'_, Shell>) -> Result<(), String> {
    shell.call(Call::ScanResume, done).await
}

/// Stops the running scan or copy, which keeps what it has.
#[tauri::command]
async fn scan_cancel(shell: State<'_, Shell>) -> Result<(), String> {
    shell.call(Call::ScanCancel, done).await
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "`Shell::call` hands every reader the answer itself; this one has nothing to take"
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
    preferences()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_default()
}

/// Replaces the stored preferences.
///
/// Without a home to keep them in, they last as long as the window.
#[tauri::command]
fn preferences_write(text: String) -> Result<(), String> {
    let Some(path) = preferences() else {
        return Ok(());
    };
    let failed = |err| format!("cannot write {}: {err}", path.display());
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(failed)?;
        elevate::give_to_invoker(folder);
    }
    std::fs::write(&path, text).map_err(failed)?;
    elevate::give_to_invoker(&path);
    Ok(())
}

fn preferences() -> Option<PathBuf> {
    Some(PathBuf::from(elevate::invoker_home()?).join(PREFERENCES))
}

fn main() {
    match elevate::start() {
        Ok(true) => {}
        Ok(false) => return,
        Err(reason) => return elevate::report(&reason),
    }
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Shell::default())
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

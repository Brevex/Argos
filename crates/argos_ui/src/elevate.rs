//! Making this process privileged before it draws anything.
//!
//! Reading a raw disk takes root or Administrator, and a process cannot gain
//! that once it runs. So the whole application asks first, on every platform,
//! and the engine inherits the privilege as an ordinary child. There is no
//! unprivileged mode to fall into: it would show a disk it may not read as an
//! empty one.
//!
//! - **Windows** asks through the manifest that `build.rs` embeds, before the
//!   program starts.
//! - **macOS** starts a privileged copy through `osascript` and leaves.
//! - **Linux** starts one through `pkexec` and leaves. `pkexec` clears the
//!   environment, so what a window needs of it travels as arguments, and the
//!   privileged copy puts it back.
//!
//! Every platform has the same two functions. `start` says whether this process
//! may draw the window; `false` means that it started a privileged copy, which
//! draws instead, because two windows over one disk would compete for it. An
//! error is for the person who was asked. `report` tells them, with whatever
//! can be shown before there is a window: started from a menu, there is no
//! terminal either.

pub use platform::{report, start};

/// User the privileged copy works for. The engine reads this and the next as
/// well, to give that account what it writes.
#[cfg(unix)]
const INVOKER_UID: &str = "ARGOS_INVOKER_UID";

/// Group the privileged copy works for.
#[cfg(unix)]
const INVOKER_GID: &str = "ARGOS_INVOKER_GID";

/// Home directory of that user.
const INVOKER_HOME: &str = "ARGOS_INVOKER_HOME";

/// The home directory of whoever opened Argos, when that is known.
///
/// The administrator's own is not an answer: nobody keeps anything there.
pub fn invoker_home() -> Option<String> {
    let home = std::env::var(INVOKER_HOME).ok()?;
    (!home.is_empty()).then_some(home)
}

/// Files in the home of whoever opened Argos.
///
/// A shell reads and writes them as that account. The administrator must not:
/// any program of theirs can leave a link in their home, and the administrator
/// would write over whatever it leads to.
#[cfg(unix)]
pub mod home {
    use std::io::{Error, Result, Write};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    use super::{INVOKER_GID, INVOKER_UID, invoker_home};

    const READ: &str = r#"cat -- "$1""#;
    const WRITE: &str = r#"mkdir -p -- "$(dirname -- "$1")" && cat >"$1""#;

    /// What the file at `path` holds.
    pub fn read(path: &str) -> Result<String> {
        as_invoker(READ, path, "")
    }

    /// Replaces the file at `path`, and creates the folders it is in.
    pub fn write(path: &str, text: &str) -> Result<()> {
        as_invoker(WRITE, path, text).map(drop)
    }

    fn as_invoker(line: &str, path: &str, input: &str) -> Result<String> {
        let id = |name| std::env::var(name).ok()?.parse().ok();
        let (Some(home), Some(user), Some(group)) =
            (invoker_home(), id(INVOKER_UID), id(INVOKER_GID))
        else {
            return Err(Error::other("nobody is known to have opened Argos"));
        };
        let mut shell = Command::new("sh");
        // This also takes the administrator's other groups from it.
        shell.uid(user).gid(group).current_dir(home);
        run(shell, line, path, input)
    }

    /// Has `shell` run `line`, whose first argument is `path` and whose input
    /// is `input`, and returns what it printed.
    fn run(mut shell: Command, line: &str, path: &str, input: &str) -> Result<String> {
        let mut child = shell
            .args(["-c", line, "sh", path])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        // Closed at the end of the statement, or `cat` would wait for more.
        child
            .stdin
            .take()
            .map_or(Ok(()), |mut stdin| stdin.write_all(input.as_bytes()))?;
        let output = child.wait_with_output()?;
        if output.status.success() {
            String::from_utf8(output.stdout).map_err(Error::other)
        } else {
            Err(Error::other(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{Command, READ, WRITE, run};

        #[test]
        fn a_file_is_kept_in_folders_that_were_not_there_yet() {
            let home = std::env::temp_dir().join(format!("argos home {}", std::process::id()));
            std::fs::create_dir_all(&home).expect("create a home");
            let shell = || {
                let mut shell = Command::new("sh");
                shell.current_dir(&home);
                shell
            };
            let path = "a folder/it's/ui.json";
            assert!(run(shell(), READ, path, "").is_err(), "there is none yet");
            for text in ["{\"theme\":\"retro\"}\n", "$HOME `id`"] {
                run(shell(), WRITE, path, text).expect("write it");
                assert_eq!(run(shell(), READ, path, "").expect("read it"), text);
            }
            std::fs::remove_dir_all(&home).expect("clean up");
        }
    }
}

/// Files in the home of whoever opened Argos.
///
/// Windows elevates that very account, and its home is the one of this process.
#[cfg(not(unix))]
pub mod home {
    use std::io::{Error, Result};
    use std::path::PathBuf;

    /// What the file at `path` holds.
    pub fn read(path: &str) -> Result<String> {
        std::fs::read_to_string(find(path)?)
    }

    /// Replaces the file at `path`, and creates the folders it is in.
    pub fn write(path: &str, text: &str) -> Result<()> {
        let path = find(path)?;
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        std::fs::write(path, text)
    }

    fn find(path: &str) -> Result<PathBuf> {
        let home = std::env::home_dir().ok_or_else(|| Error::other("this account has no home"))?;
        Ok(home.join(path))
    }
}

/// What the platforms that start a privileged copy of this process share.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod copy {
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
    #[cfg(any(target_os = "macos", test))]
    use std::process::Command;

    use super::{INVOKER_GID, INVOKER_HOME, INVOKER_UID};

    /// Said to somebody who dismissed the request. It was their decision, not
    /// a failure.
    pub const DISMISSED: &str = "Argos needs administrator privileges to read a disk. The request \
                                 was dismissed, so it did not open.";

    /// Every variable a privileged copy may be given: the displays and the
    /// language a window needs, and who asked.
    ///
    /// The list is closed, and both sides keep to it. A variable such as
    /// `LD_PRELOAD` or `GTK_MODULES` makes a program load code of the caller's
    /// choosing, and a privileged process must not inherit one.
    pub const CARRIED: [&str; 11] = [
        "DISPLAY",
        "XAUTHORITY",
        "WAYLAND_DISPLAY",
        "XDG_RUNTIME_DIR",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "DBUS_SESSION_BUS_ADDRESS",
        "LANG",
        INVOKER_UID,
        INVOKER_GID,
        INVOKER_HOME,
    ];

    /// What this process has to say of [`CARRIED`], as `NAME=VALUE`.
    pub fn session() -> Vec<String> {
        let identity = identity();
        let value = |name| match name {
            INVOKER_UID => identity.map(|(user, _)| user.to_string()),
            INVOKER_GID => identity.map(|(_, group)| group.to_string()),
            INVOKER_HOME => std::env::var("HOME").ok(),
            other => std::env::var(other).ok(),
        };
        CARRIED
            .iter()
            .filter_map(|&name| Some((name, value(name).filter(|value| !value.is_empty())?)))
            .map(|(name, value)| format!("{name}={value}"))
            .collect()
    }

    /// The user and the group this process runs as. `None` when that cannot be
    /// found out: a guess would hand the recovered files to the wrong account.
    ///
    /// A system call would need `unsafe`. On Linux the kernel gives
    /// `/proc/self` to them, which says the same.
    pub fn identity() -> Option<(u32, u32)> {
        #[cfg(target_os = "linux")]
        return std::fs::metadata("/proc/self")
            .ok()
            .map(|own| (own.uid(), own.gid()));
        #[cfg(target_os = "macos")]
        ask_id()
    }

    /// Asks a program that every Unix has.
    #[cfg(any(target_os = "macos", test))]
    pub fn ask_id() -> Option<(u32, u32)> {
        let ask = |what| {
            let said = Command::new("/usr/bin/id").arg(what).output().ok()?;
            String::from_utf8(said.stdout).ok()?.trim().parse().ok()
        };
        Some((ask("-u")?, ask("-g")?))
    }

    /// The program file to start again.
    pub fn own_path() -> Result<PathBuf, String> {
        std::env::current_exe().map_err(|err| {
            format!(
                "Argos could not locate its own program file, so it cannot restart itself with \
                 the privileges reading a disk needs: {err}"
            )
        })
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    use super::copy::{CARRIED, DISMISSED, identity, own_path, session};

    /// Comes before each variable the privileged copy is given.
    const FLAG: &str = "--session";

    pub fn start() -> Result<bool, String> {
        let root = identity().is_some_and(|(user, _)| user == 0);
        match split(std::env::args().skip(1)) {
            // The copy `pkexec` started. GTK reads the session from the
            // environment a program starts with, so it starts once more.
            (Some(session), others) if root => Err(format!(
                "Argos could not restart itself with the desktop session it needs: {}",
                restart(session, others)
            )),
            // That program, or `sudo` in a terminal.
            (None, _) if root => Ok(true),
            _ => relaunch().map(|()| false),
        }
    }

    pub fn report(reason: &str) {
        let dialogs: [(&str, &[&str]); 2] = [
            ("zenity", &["--error", "--title=Argos", "--text"]),
            ("kdialog", &["--title", "Argos", "--error"]),
        ];
        let shown = dialogs.iter().any(|(program, options)| {
            let status = Command::new(program).args(*options).arg(reason).status();
            status.is_ok_and(|status| status.success())
        });
        if !shown {
            eprintln!("argos: {reason}");
        }
    }

    /// Asks `pkexec` for a privileged copy, and returns when it has closed.
    fn relaunch() -> Result<(), String> {
        let status = Command::new("pkexec")
            .arg(own_path()?)
            .args(
                session()
                    .into_iter()
                    .flat_map(|pair| [FLAG.to_owned(), pair]),
            )
            .status()
            .map_err(|err| {
                format!(
                    "Argos could not ask for administrator privileges — is `pkexec` installed? \
                     ({err})"
                )
            })?;
        match status.code() {
            Some(0) => Ok(()),
            // `pkexec`'s own: not authorised, and dismissed.
            Some(126 | 127) => Err(DISMISSED.to_owned()),
            _ => Err(format!(
                "Argos could not obtain administrator privileges ({status})."
            )),
        }
    }

    /// Replaces this program with one that has `session` in its environment.
    /// Returns only when that failed.
    fn restart(session: Vec<(String, String)>, others: Vec<String>) -> io::Error {
        match std::env::current_exe() {
            Ok(own) => Command::new(own).args(others).envs(session).exec(),
            Err(err) => err,
        }
    }

    /// Takes the session out of the arguments: what it holds, if there is one,
    /// and the arguments that are not part of it.
    fn split(
        mut args: impl Iterator<Item = String>,
    ) -> (Option<Vec<(String, String)>>, Vec<String>) {
        let (mut session, mut others) = (None, Vec::new());
        while let Some(arg) = args.next() {
            if arg == FLAG {
                let variable = args.next().as_deref().and_then(accept);
                session.get_or_insert_with(Vec::new).extend(variable);
            } else {
                others.push(arg);
            }
        }
        (session, others)
    }

    /// Reads one `NAME=VALUE`, and refuses a name that is not in [`CARRIED`].
    ///
    /// This is the security boundary: the value comes from an unprivileged
    /// caller and is about to enter the environment of a root process.
    fn accept(pair: &str) -> Option<(String, String)> {
        let (name, value) = pair.split_once('=')?;
        CARRIED
            .contains(&name)
            .then(|| (name.to_owned(), value.to_owned()))
    }

    #[cfg(test)]
    mod tests {
        use super::{accept, split};

        #[test]
        fn a_variable_on_the_list_is_taken_up_to_its_end() {
            // An address holds `=` itself, and the first one is the separator.
            for (name, value) in [
                ("WAYLAND_DISPLAY", "wayland-0"),
                ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
            ] {
                assert_eq!(
                    accept(&format!("{name}={value}")),
                    Some((name.to_owned(), value.to_owned()))
                );
            }
        }

        #[test]
        fn anything_that_could_load_code_is_refused() {
            for hostile in [
                "LD_PRELOAD=/tmp/evil.so",
                "LD_LIBRARY_PATH=/tmp",
                "GTK_MODULES=/tmp/evil",
                "GIO_EXTRA_MODULES=/tmp",
                "PATH=/tmp",
                "HOME=/tmp",
                "DISPLAY",
                "",
            ] {
                assert_eq!(accept(hostile), None, "{hostile:?} must not be carried");
            }
        }

        #[test]
        fn the_program_that_takes_over_is_not_told_the_session_again() {
            // One that saw `--session` would start itself again, for ever.
            let args = [
                "--session",
                "DISPLAY=:0",
                "--other",
                "--session",
                "PATH=/tmp",
            ];
            let (session, others) = split(args.into_iter().map(str::to_owned));
            assert_eq!(session, Some(vec![("DISPLAY".to_owned(), ":0".to_owned())]));
            assert_eq!(others, ["--other"]);
            assert_eq!(split(others.into_iter()).0, None);
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::process::Command;

    use super::copy::{DISMISSED, own_path, session};
    use super::{applescript_quote, shell_quote};

    /// Tells the privileged copy that it is one.
    const MARKER: &str = "ARGOS_ELEVATED";

    /// Root's home directory, which nobody else may read. It says whether the
    /// privileges were really given.
    const ROOT_ONLY: &str = "/var/root";

    pub fn start() -> Result<bool, String> {
        if std::env::var_os(MARKER).is_none() {
            return relaunch().map(|()| false);
        }
        if std::fs::read_dir(ROOT_ONLY).is_ok() {
            return Ok(true);
        }
        Err(
            "Argos was restarted to gain administrator privileges and did not receive them, so \
             it cannot read a disk. Nothing was scanned."
                .to_owned(),
        )
    }

    pub fn report(reason: &str) {
        let _ = osascript(&format!(
            "display alert \"Argos\" message {} as critical",
            applescript_quote(reason)
        ));
    }

    /// Starts a privileged copy and leaves it running.
    ///
    /// It runs in the background, so that `osascript` returns at once instead
    /// of staying for the length of a scan. Nothing listens to its streams.
    fn relaunch() -> Result<(), String> {
        let session: Vec<_> = session().iter().map(|pair| shell_quote(pair)).collect();
        let command = format!(
            "{MARKER}=1 env {} {} >/dev/null 2>&1 &",
            session.join(" "),
            shell_quote(&own_path()?.to_string_lossy())
        );
        let asked = osascript(&format!(
            "do shell script {} with administrator privileges",
            applescript_quote(&command)
        ))
        .map_err(|err| format!("Argos could not ask for administrator privileges: {err}"))?;
        let said = String::from_utf8_lossy(&asked.stderr);
        if asked.status.success() {
            Ok(())
        // What `osascript` says when the person dismisses the request.
        } else if said.contains("-128") {
            Err(DISMISSED.to_owned())
        } else {
            Err(format!(
                "Argos could not obtain administrator privileges: {}",
                said.trim()
            ))
        }
    }

    fn osascript(statement: &str) -> std::io::Result<std::process::Output> {
        Command::new("osascript").arg("-e").arg(statement).output()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the platforms that ask can be refused"
    )]
    pub fn start() -> Result<bool, String> {
        Ok(true)
    }

    pub fn report(reason: &str) {
        eprintln!("argos: {reason}");
    }
}

/// Wraps `text` as one word for a POSIX shell.
///
/// Single quotes suspend everything a shell expands. The one character they
/// cannot hold is a single quote: close, escape it, open again.
///
/// This and [`applescript_quote`] are built for the tests of every platform,
/// so that a change to them fails where it is made and not on a release.
#[cfg(any(target_os = "macos", test))]
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Wraps `text` as one `AppleScript` string.
#[cfg(any(target_os = "macos", test))]
fn applescript_quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', r"\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::{applescript_quote, shell_quote};

    #[cfg(target_os = "linux")]
    #[test]
    fn both_ways_of_asking_who_runs_this_agree() {
        let known = super::copy::identity();
        assert!(known.is_some());
        assert_eq!(super::copy::ask_id(), known);
    }

    #[test]
    fn a_quoted_path_survives_the_shell() {
        for (path, word) in [
            ("/Applications/Argos.app", "'/Applications/Argos.app'"),
            ("/My Apps/Argos.app", "'/My Apps/Argos.app'"),
            ("/it's here/Argos", r"'/it'\''s here/Argos'"),
        ] {
            assert_eq!(shell_quote(path), word);
        }
    }

    #[test]
    fn a_quoted_path_survives_applescript() {
        for (path, literal) in [
            ("plain", r#""plain""#),
            (r"back\slash", r#""back\\slash""#),
            (r#"say "hi""#, r#""say \"hi\"""#),
        ] {
            assert_eq!(applescript_quote(path), literal);
        }
    }

    #[test]
    fn a_path_through_both_layers_comes_out_whole() {
        // AppleScript takes its string apart first, then the shell its word.
        let quoted = applescript_quote(&shell_quote(r#"/A "B"\C/Argos"#));
        assert_eq!(quoted, r#""'/A \"B\"\\C/Argos'""#);
    }
}

pub use platform::{acquire_privileges, show_error};

#[cfg(unix)]
const INVOKER_UID: &str = "ARGOS_INVOKER_UID";
#[cfg(unix)]
const INVOKER_GID: &str = "ARGOS_INVOKER_GID";
const INVOKER_HOME: &str = "ARGOS_INVOKER_HOME";

pub fn invoker_home() -> Option<String> {
    let home = std::env::var(INVOKER_HOME).ok()?;
    (!home.is_empty()).then_some(home)
}

#[cfg(unix)]
pub mod home {
    use std::io::{Error, Result, Write};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    use super::{INVOKER_GID, INVOKER_UID, invoker_home};

    const READ_SCRIPT: &str = r#"cat -- "$1""#;
    const WRITE_SCRIPT: &str = r#"mkdir -p -- "$(dirname -- "$1")" && cat >"$1""#;

    pub fn read(path: &str) -> Result<String> {
        run_as_invoker(READ_SCRIPT, path, "")
    }

    pub fn write(path: &str, text: &str) -> Result<()> {
        run_as_invoker(WRITE_SCRIPT, path, text).map(drop)
    }

    fn run_as_invoker(script: &str, path: &str, input: &str) -> Result<String> {
        let id = |name| std::env::var(name).ok()?.parse().ok();
        let (Some(home), Some(user), Some(group)) =
            (invoker_home(), id(INVOKER_UID), id(INVOKER_GID))
        else {
            return Err(Error::other("nobody is known to have opened Argos"));
        };
        let mut shell = Command::new("sh");
        shell.uid(user).gid(group).current_dir(home);
        run_script(shell, script, path, input)
    }

    fn run_script(mut shell: Command, script: &str, path: &str, input: &str) -> Result<String> {
        let mut child = shell
            .args(["-c", script, "sh", path])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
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
        use super::{Command, READ_SCRIPT, WRITE_SCRIPT, run_script};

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
            assert!(
                run_script(shell(), READ_SCRIPT, path, "").is_err(),
                "there is none yet"
            );
            for text in ["{\"theme\":\"retro\"}\n", "$HOME `id`"] {
                run_script(shell(), WRITE_SCRIPT, path, text).expect("write it");
                assert_eq!(
                    run_script(shell(), READ_SCRIPT, path, "").expect("read it"),
                    text
                );
            }
            std::fs::remove_dir_all(&home).expect("clean up");
        }
    }
}

#[cfg(not(unix))]
pub mod home {
    use std::io::{Error, Result};
    use std::path::PathBuf;

    pub fn read(path: &str) -> Result<String> {
        std::fs::read_to_string(find(path)?)
    }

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

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod privileged_copy {
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
    #[cfg(any(target_os = "macos", test))]
    use std::process::Command;

    use super::{INVOKER_GID, INVOKER_HOME, INVOKER_UID};

    pub const DISMISSED_MESSAGE: &str = "Argos needs administrator privileges to read a disk. The \
                                         request was dismissed, so it did not open.";

    pub const FORWARDED_VARIABLES: [&str; 11] = [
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

    pub fn session_variables() -> Vec<String> {
        let invoker = user_and_group();
        let value = |name| match name {
            INVOKER_UID => invoker.map(|(user, _)| user.to_string()),
            INVOKER_GID => invoker.map(|(_, group)| group.to_string()),
            INVOKER_HOME => std::env::var("HOME").ok(),
            other => std::env::var(other).ok(),
        };
        FORWARDED_VARIABLES
            .iter()
            .filter_map(|&name| Some((name, value(name).filter(|value| !value.is_empty())?)))
            .map(|(name, value)| format!("{name}={value}"))
            .collect()
    }

    pub fn user_and_group() -> Option<(u32, u32)> {
        #[cfg(target_os = "linux")]
        return std::fs::metadata("/proc/self")
            .ok()
            .map(|own| (own.uid(), own.gid()));
        #[cfg(target_os = "macos")]
        query_id_program()
    }

    #[cfg(any(target_os = "macos", test))]
    pub fn query_id_program() -> Option<(u32, u32)> {
        let query = |option| {
            let output = Command::new("/usr/bin/id").arg(option).output().ok()?;
            String::from_utf8(output.stdout).ok()?.trim().parse().ok()
        };
        Some((query("-u")?, query("-g")?))
    }

    pub fn program_path() -> Result<PathBuf, String> {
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

    use super::privileged_copy::{
        DISMISSED_MESSAGE, FORWARDED_VARIABLES, program_path, session_variables, user_and_group,
    };

    const SESSION_FLAG: &str = "--session";

    const PKEXEC_DISMISSED: i32 = 126;
    const PKEXEC_NOT_AUTHORIZED: i32 = 127;

    pub fn acquire_privileges() -> Result<bool, String> {
        let root = user_and_group().is_some_and(|(user, _)| user == 0);
        match take_session(std::env::args().skip(1)) {
            (Some(session), others) if root => Err(format!(
                "Argos could not restart itself with the desktop session it needs: {}",
                restart_with_session(session, others)
            )),
            (None, _) if root => Ok(true),
            _ => relaunch_as_root().map(|()| false),
        }
    }

    pub fn show_error(reason: &str) {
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

    fn relaunch_as_root() -> Result<(), String> {
        let status = Command::new("pkexec")
            .arg(program_path()?)
            .args(
                session_variables()
                    .into_iter()
                    .flat_map(|pair| [SESSION_FLAG.to_owned(), pair]),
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
            Some(PKEXEC_DISMISSED | PKEXEC_NOT_AUTHORIZED) => Err(DISMISSED_MESSAGE.to_owned()),
            _ => Err(format!(
                "Argos could not obtain administrator privileges ({status})."
            )),
        }
    }

    fn restart_with_session(session: Vec<(String, String)>, others: Vec<String>) -> io::Error {
        match std::env::current_exe() {
            Ok(own) => Command::new(own).args(others).envs(session).exec(),
            Err(err) => err,
        }
    }

    fn take_session(
        mut args: impl Iterator<Item = String>,
    ) -> (Option<Vec<(String, String)>>, Vec<String>) {
        let mut session = None;
        let mut others = Vec::new();
        while let Some(arg) = args.next() {
            if arg == SESSION_FLAG {
                let variable = args.next().as_deref().and_then(parse_forwarded_variable);
                session.get_or_insert_with(Vec::new).extend(variable);
            } else {
                others.push(arg);
            }
        }
        (session, others)
    }

    fn parse_forwarded_variable(pair: &str) -> Option<(String, String)> {
        let (name, value) = pair.split_once('=')?;
        FORWARDED_VARIABLES
            .contains(&name)
            .then(|| (name.to_owned(), value.to_owned()))
    }

    #[cfg(test)]
    mod tests {
        use super::{parse_forwarded_variable, take_session};

        #[test]
        fn a_variable_on_the_list_is_taken_up_to_its_end() {
            for (name, value) in [
                ("WAYLAND_DISPLAY", "wayland-0"),
                ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
            ] {
                assert_eq!(
                    parse_forwarded_variable(&format!("{name}={value}")),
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
                assert_eq!(
                    parse_forwarded_variable(hostile),
                    None,
                    "{hostile:?} must not be carried"
                );
            }
        }

        #[test]
        fn the_program_that_takes_over_is_not_told_the_session_again() {
            let args = [
                "--session",
                "DISPLAY=:0",
                "--other",
                "--session",
                "PATH=/tmp",
            ];
            let (session, others) = take_session(args.into_iter().map(str::to_owned));
            assert_eq!(session, Some(vec![("DISPLAY".to_owned(), ":0".to_owned())]));
            assert_eq!(others, ["--other"]);
            assert_eq!(take_session(others.into_iter()).0, None);
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::process::Command;

    use super::privileged_copy::{DISMISSED_MESSAGE, program_path, session_variables};
    use super::{applescript_quote, shell_quote};

    const ELEVATED_VARIABLE: &str = "ARGOS_ELEVATED";
    const ROOT_ONLY_DIR: &str = "/var/root";
    const USER_CANCELED_ERROR: &str = "-128";

    pub fn acquire_privileges() -> Result<bool, String> {
        if std::env::var_os(ELEVATED_VARIABLE).is_none() {
            return relaunch_as_root().map(|()| false);
        }
        if std::fs::read_dir(ROOT_ONLY_DIR).is_ok() {
            return Ok(true);
        }
        Err(
            "Argos was restarted to gain administrator privileges and did not receive them, so \
             it cannot read a disk. Nothing was scanned."
                .to_owned(),
        )
    }

    pub fn show_error(reason: &str) {
        let _ = run_osascript(&format!(
            "display alert \"Argos\" message {} as critical",
            applescript_quote(reason)
        ));
    }

    fn relaunch_as_root() -> Result<(), String> {
        let session: Vec<_> = session_variables()
            .iter()
            .map(|pair| shell_quote(pair))
            .collect();
        let command = format!(
            "{ELEVATED_VARIABLE}=1 env {} {} >/dev/null 2>&1 &",
            session.join(" "),
            shell_quote(&program_path()?.to_string_lossy())
        );
        let output = run_osascript(&format!(
            "do shell script {} with administrator privileges",
            applescript_quote(&command)
        ))
        .map_err(|err| format!("Argos could not ask for administrator privileges: {err}"))?;
        let message = String::from_utf8_lossy(&output.stderr);
        if output.status.success() {
            Ok(())
        } else if message.contains(USER_CANCELED_ERROR) {
            Err(DISMISSED_MESSAGE.to_owned())
        } else {
            Err(format!(
                "Argos could not obtain administrator privileges: {}",
                message.trim()
            ))
        }
    }

    fn run_osascript(statement: &str) -> std::io::Result<std::process::Output> {
        Command::new("osascript").arg("-e").arg(statement).output()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the platforms that ask can be refused"
    )]
    pub fn acquire_privileges() -> Result<bool, String> {
        Ok(true)
    }

    pub fn show_error(reason: &str) {
        eprintln!("argos: {reason}");
    }
}

#[cfg(any(target_os = "macos", test))]
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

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
        let known = super::privileged_copy::user_and_group();
        assert!(known.is_some());
        assert_eq!(super::privileged_copy::query_id_program(), known);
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
        let quoted = applescript_quote(&shell_quote(r#"/A "B"\C/Argos"#));
        assert_eq!(quoted, r#""'/A \"B\"\\C/Argos'""#);
    }
}

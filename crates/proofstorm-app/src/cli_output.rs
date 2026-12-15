//! Human-first CLI output. Machine output never contains progress or terminal escapes.
mod brand;
mod cells;
mod doctor;
mod errors;
mod operations;
mod screen;
mod update;

pub use errors::{Shown, exit_usage_error, print_error};

use anyhow::Result;
use proofstorm_app::report::Report;
use screen::{Event, Paint, Screen};
use serde_json::Value;
use std::{
    fmt::Write as _,
    io::{IsTerminal, Write},
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// How often the spinner and step timers redraw.
const FRAME: Duration = Duration::from_millis(80);

pub struct Output {
    json: bool,
    command: &'static str,
    progress: Option<Progress>,
    started: Instant,
    warnings: usize,
    /// The first setup on this machine ends with the brand intro.
    welcome: bool,
}

impl Output {
    pub fn new(json: bool, command: &'static str, label: Option<&str>) -> Self {
        Self {
            json,
            command,
            progress: label.filter(|_| !json).map(Progress::start),
            started: Instant::now(),
            warnings: 0,
            welcome: false,
        }
    }

    /// End a successful setup with the brand intro (terminal only).
    pub fn welcome(&mut self) {
        self.welcome = true;
    }

    /// A progress report from the running command.
    pub fn report(&self, report: Report) {
        if let Some(progress) = &self.progress {
            let _ = progress.sender.send(Message::Event(report.into()));
        }
    }

    /// Shorthand for a detail report, for commands without steps.
    pub fn update(&self, label: &str) {
        self.report(Report::Detail(label));
    }

    /// Ends the display. A command that failed marks its last step failed.
    pub fn end(&mut self, ok: bool) {
        if let Some(mut progress) = self.progress.take() {
            self.warnings += progress.finish(ok);
        }
    }

    /// Ends the display; its last step counts as done.
    pub fn stop(&mut self) {
        self.end(true);
    }

    pub fn show(&mut self, value: &impl serde::Serialize) -> Result<()> {
        self.stop();
        let value = serde_json::to_value(value)?;
        let text = if self.json {
            serde_json::to_string_pretty(&value)? + "\n"
        } else {
            let finish = Finish {
                elapsed: self.started.elapsed(),
                warnings: self.warnings,
                paint: Paint::for_terminal(std::io::stdout().is_terminal()),
                now: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .and_then(|now| i64::try_from(now.as_secs()).ok())
                    .unwrap_or(0),
            };
            if self.welcome && self.command == "setup" && value["ready"] == true && art_fits() {
                // The intro's READY line replaces the success line.
                let mut stdout = std::io::stdout().lock();
                thread::sleep(Duration::from_millis(250));
                stdout.write_all(b"\n")?;
                let total = screen::span(finish.elapsed);
                let version = env!("CARGO_PKG_VERSION");
                brand::play(
                    &mut stdout,
                    &brand::vortex(&total, version, brand::Depth::detect()),
                )?;
                setup_next(proofstorm_app::command_name(), &finish)
            } else {
                human(self.command, &value, &finish)
            }
        };
        std::io::stdout().lock().write_all(text.as_bytes())?;
        Ok(())
    }
}

enum Message {
    Event(Event),
    Finish(bool),
}

struct Progress {
    sender: Sender<Message>,
    worker: Option<JoinHandle<usize>>,
}

impl Progress {
    fn start(label: &str) -> Self {
        let (sender, receiver) = mpsc::channel();
        let animated = terminal();
        let mut screen = Screen::new(
            std::io::stderr(),
            animated,
            Paint::for_terminal(animated),
            columns,
            label,
        );
        // Render synchronously, before any artifact verification or runtime checks.
        screen.start(Instant::now());
        let worker = thread::spawn(move || {
            let mut frame = Instant::now();
            loop {
                let wait = if animated {
                    FRAME.saturating_sub(frame.elapsed())
                } else {
                    Duration::from_secs(3600)
                };
                match receiver.recv_timeout(wait) {
                    Ok(Message::Event(event)) => screen.apply(event, Instant::now()),
                    Ok(Message::Finish(ok)) => return screen.finish(ok, Instant::now()),
                    // The command ended without saying it succeeded.
                    Err(RecvTimeoutError::Disconnected) => {
                        return screen.finish(false, Instant::now());
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                }
                if animated && frame.elapsed() >= FRAME {
                    frame = Instant::now();
                    screen.tick(frame);
                }
            }
        });
        Self {
            sender,
            worker: Some(worker),
        }
    }

    /// Ends the display and returns how many warnings it showed.
    fn finish(&mut self, ok: bool) -> usize {
        let _ = self.sender.send(Message::Finish(ok));
        self.worker
            .take()
            .and_then(|worker| worker.join().ok())
            .unwrap_or(0)
    }
}

impl Drop for Progress {
    /// Dropped without `stop` or `show`: an error is on its way up.
    fn drop(&mut self) {
        self.finish(false);
    }
}

/// Animated output only on an interactive terminal.
fn terminal() -> bool {
    std::io::stderr().is_terminal() && std::env::var("TERM").map_or(true, |term| term != "dumb")
}

fn columns() -> usize {
    columns_of(std::io::stderr())
}

fn columns_of(stream: impl std::os::fd::AsFd) -> usize {
    rustix::termios::tcgetwinsize(stream)
        .ok()
        .map(|size| usize::from(size.ws_col))
        .filter(|columns| *columns > 0)
        .unwrap_or(80)
}

/// Brand art only on a terminal wide enough for it. `NO_COLOR` only takes
/// the color away.
fn art_fits() -> bool {
    let stdout = std::io::stdout();
    stdout.is_terminal()
        && std::env::var("TERM").map_or(true, |term| term != "dumb")
        && columns_of(stdout) >= brand::MIN_COLUMNS
}

/// `storm version` on a terminal: the logo with a version readout. Returns
/// false, printing nothing, where the plain line belongs instead.
pub fn version_panel(version: &str, build: &str) -> bool {
    if !art_fits() {
        return false;
    }
    let panel = brand::version_panel(version, build, brand::Depth::detect());
    std::io::stdout().lock().write_all(panel.as_bytes()).is_ok()
}

/// What a finished command's summary may mention.
pub struct Finish {
    elapsed: Duration,
    warnings: usize,
    paint: Paint,
    /// Unix seconds, for "15 days ago".
    now: i64,
}

impl Default for Finish {
    fn default() -> Self {
        Self {
            elapsed: Duration::ZERO,
            warnings: 0,
            paint: Paint { color: false },
            now: 0,
        }
    }
}

impl Finish {
    /// "  ✓ Proofstorm is ready · set up in 1m 12s · 1 warning".
    fn success(&self, headline: &str, took: &str) -> String {
        let paint = self.paint;
        let mut line = format!(
            "\n  {} {} {}",
            paint.green("✓"),
            paint.bold(headline),
            paint.dim(&format!("· {took} {}", screen::span(self.elapsed)))
        );
        if self.warnings > 0 {
            let count = format!(
                "{} warning{}",
                self.warnings,
                if self.warnings == 1 { "" } else { "s" }
            );
            let _ = write!(line, " {} {}", paint.dim("·"), paint.yellow(&count));
        }
        line + "\n"
    }

    /// The commands to run next, aligned: "  Next  storm gui   open the browser GUI".
    fn next(&self, steps: &[(String, &str)]) -> String {
        let paint = self.paint;
        let width = steps
            .iter()
            .map(|(command, _)| command.chars().count())
            .max()
            .unwrap_or(0);
        let mut text = String::from("\n");
        for (index, (command, why)) in steps.iter().enumerate() {
            let lead = if index == 0 {
                format!("  {}  ", paint.dim("Next"))
            } else {
                " ".repeat(8)
            };
            let pad = " ".repeat(width - command.chars().count() + 3);
            let _ = writeln!(text, "{lead}{}{pad}{}", paint.cyan(command), paint.dim(why));
        }
        text
    }
}

fn field<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name].as_str().unwrap_or("unknown")
}

/// Says so when other machines can reach the GUI, and what they get. Agent
/// launch and connections need localhost, which a single LAN address lacks.
fn shared(value: &Value) -> String {
    let Some(listen) = value["listen"]
        .as_str()
        .and_then(|listen| listen.parse::<std::net::SocketAddr>().ok())
    else {
        return String::new();
    };
    if listen.ip().is_loopback() {
        String::new()
    } else if listen.ip().is_unspecified() {
        format!(
            "Listening on {listen}: other machines can view it; agent launch and connections work only here, at localhost.\n"
        )
    } else {
        format!(
            "Listening on {listen} only: every browser gets the viewer. For agent launch and connections here, listen on {} instead.\n",
            std::net::SocketAddr::new(
                if listen.is_ipv4() {
                    std::net::Ipv4Addr::UNSPECIFIED.into()
                } else {
                    std::net::Ipv6Addr::UNSPECIFIED.into()
                },
                listen.port()
            )
        )
    }
}

fn config_summary(value: &Value, bin: &str) -> String {
    use std::fmt::Write;
    let mut text = String::new();
    if let Some(changes) = value["changes"].as_array() {
        for change in changes {
            let _ = writeln!(
                text,
                "{} = {} ({})",
                field(change, "key"),
                change["value"].as_str().unwrap_or("default"),
                field(change, "effect")
            );
        }
        let _ = writeln!(text, "Apply: {bin} setup");
        return text;
    }
    let _ = writeln!(text, "Settings: {}", field(value, "file"));
    for row in value["settings"].as_array().into_iter().flatten() {
        let source = if row["source"] == "default" {
            "default".to_owned()
        } else {
            format!("set; default {}", field(row, "default"))
        };
        let _ = writeln!(
            text,
            "{} = {} ({source})",
            field(row, "key"),
            field(row, "value")
        );
    }
    text
}

fn human(command: &str, value: &Value, finish: &Finish) -> String {
    use std::fmt::Write;
    let bin = proofstorm_app::command_name();
    match command {
        "runtime-stop" | "runtime-start" => runtime_summary(command, value, bin, finish),
        "update" => update::summary(value, finish),
        "config" => config_summary(value, bin),
        "setup" if value["ready"] == true || value["prepared"] == true => {
            setup_summary(value, bin, finish)
        }
        "gui" if value["link"] == true => format!("{}\n", field(value, "url")),
        "gui" => format!(
            "GUI {}: {}\n{}Stop the GUI: {bin} gui stop\n",
            match value["browser"].as_str() {
                Some("existing_tab_focused") => "focused",
                Some("opened_default_browser") => "opened",
                _ => "ready",
            },
            field(value, "url"),
            shared(value)
        ),
        "gui-status" => {
            let mut text = format!("GUI {}.\n", field(value, "state"));
            if let Some(url) = value["url"].as_str() {
                let _ = writeln!(text, "{url}");
            }
            text.push_str(&shared(value));
            text
        }
        "stop" => format!(
            "GUI {}. Cells keep running.\n",
            if value["stopped"] == true {
                "stopped"
            } else {
                "is not running"
            }
        ),
        "attach" | "open" if value["attached"] == true => {
            let mut text = format!(
                "Proofstorm MCP configured for {}.\nConfig: {}\n",
                field(value, "harness"),
                field(value, "config")
            );
            if let Some(backup) = value["backup"].as_str() {
                let _ = writeln!(text, "Backup: {backup}");
            }
            text.push_str("Open a new agent session to load the tools.\n");
            text
        }
        "init" => "Local permissions configured.\n".into(),
        "dev-reset" => format!(
            "Development environment reset. Build caches preserved.\nRun {} setup, then {} gui.\nReconnect coding agents after setup.\nOld local state: {}\nCell storage was deleted and cannot be restored from that state.\n",
            proofstorm_app::command_name(),
            proofstorm_app::command_name(),
            value["diagnostics"].as_str().unwrap_or("<unavailable>")
        ),
        "install" => installation_summary(value),
        "connect" => connect_summary(value),
        "environment" => cells::list(value, finish),
        "down" if value["cell"]["phase"] == "closed" => match value["history_file"].as_str() {
            Some(file) => format!(
                "Removed cell {}.\nSaved its activity to {file}\nDeleted its workloads and storage.\n",
                field(&value["cell"], "name")
            ),
            None => format!(
                "Removed cell {}.\nDeleted its workloads, storage, and activity history.\n",
                field(&value["cell"], "name")
            ),
        },
        "up" | "down" | "status" | "sync" if value.get("cell").is_some() => {
            cells::status(value, finish)
        }
        "doctor" => doctor::summary(value, finish),
        "ops-list" => operations::list(value, finish),
        "exec" | "result" => operations::result(value, finish),
        "export" => export_summary(value, finish),
        _ => {
            // Inspection and dry-run details use labeled fields rather than JSON punctuation.
            let mut text = String::new();
            describe(&mut text, "", value, 0);
            text
        }
    }
}

/// `export`: what was saved, where, and what it stopped before.
fn export_summary(value: &Value, finish: &Finish) -> String {
    let paint = finish.paint;
    let cell = field(value, "cell");
    let through = value["through_sequence"].as_u64().unwrap_or(0);
    let still_running: Vec<&str> = value["still_running"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let headline = match (through, still_running.is_empty()) {
        (0, _) => format!("Exported {cell}: no finished actions yet"),
        (_, true) => format!("Exported {cell}: actions 1–{through}, complete"),
        (_, false) => format!("Exported {cell}: actions 1–{through}"),
    };
    let mut text = finish.success(&headline, "took");
    let bytes = value["byte_length"].as_u64().unwrap_or(0);
    let _ = writeln!(
        text,
        "    {}  {} {}",
        paint.dim("file  "),
        field(value, "file"),
        paint.dim(&format!("({})", size(bytes)))
    );
    let _ = writeln!(
        text,
        "    {}  {}",
        paint.dim("digest"),
        field(value, "digest")
    );
    if !still_running.is_empty() {
        let _ = writeln!(
            text,
            "    {}  {}",
            paint.dim("stopped before"),
            still_running.join(", ")
        );
        text.push_str("    Those actions are still running; export again once they finish.\n");
    }
    text
}

/// A byte count for people: 980 B, 4.2 KB, 3.1 MB.
fn size(bytes: u64) -> String {
    #[allow(
        clippy::cast_precision_loss,
        reason = "one decimal place for display only"
    )]
    let value = bytes as f64;
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.1} KB", value / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", value / 1e6),
        _ => format!("{:.1} GB", value / 1e9),
    }
}

fn setup_summary(value: &Value, bin: &str, finish: &Finish) -> String {
    if value["ready"] != true {
        return finish.success("Tools prepared; the runtime isn't started", "took")
            + &finish.next(&[(format!("{bin} setup"), "start the runtime")]);
    }
    finish.success("Proofstorm is ready", "set up in") + &setup_next(bin, finish)
}

fn setup_next(bin: &str, finish: &Finish) -> String {
    finish.next(&[
        (format!("{bin} gui"), "open the browser GUI"),
        (
            format!("{bin} agent open claude"),
            "open it in Claude Code, Codex or OpenCode",
        ),
    ])
}

fn runtime_summary(command: &str, value: &Value, bin: &str, finish: &Finish) -> String {
    let gui = || finish.next(&[(format!("{bin} gui"), "open the browser GUI")]);
    if command == "runtime-stop" {
        finish.success("Proofstorm stopped; cell data is kept", "stopped in")
            + &finish.next(&[(format!("{bin} start"), "resume")])
    } else if value["ready"] == true && value["already_running"] == true {
        finish.success("Proofstorm is already running", "checked in") + &gui()
    } else if value["ready"] == true {
        finish.success("Proofstorm is running", "started in") + &gui()
    } else {
        let paint = finish.paint;
        let unready: Vec<String> = value["unready_workloads"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|workload| {
                workload
                    .as_str()
                    .map_or_else(|| workload.to_string(), str::to_owned)
            })
            .collect();
        format!(
            "\n  {} {}\n    {}\n",
            paint.yellow("!"),
            paint.bold("Proofstorm is running, but some services aren't ready"),
            unready.join(", ")
        ) + &finish.next(&[
            (format!("{bin} ls"), "see which cells are affected"),
            (format!("{bin} start"), "retry"),
        ])
    }
}

fn connect_summary(value: &Value) -> String {
    use std::fmt::Write as _;
    let mut text = format!("Connected to {}:\n", field(value, "cell"));
    for connection in value["connections"].as_array().into_iter().flatten() {
        let _ = writeln!(
            text,
            "  {}:{}  {}",
            field(connection, "component"),
            field(connection, "endpoint"),
            field(connection, "url")
        );
    }
    let _ = write!(
        text,
        "Credentials: {}/connection.json\nCtrl-C to disconnect; the folder is deleted.\n",
        field(value, "directory")
    );
    text
}

fn installation_summary(value: &Value) -> String {
    use std::fmt::Write;

    let executable = value["short_executable"]
        .as_str()
        .unwrap_or_else(|| field(value, "executable"));
    let mut text = format!(
        "Proofstorm {} installed.\nRun {executable} setup\n",
        field(value, "version")
    );
    if let Some(path) = value["short_command_conflict"].as_str() {
        let _ = writeln!(text, "Existing storm command kept: {path}");
    }
    text
}

fn describe(text: &mut String, label: &str, value: &Value, indent: usize) {
    use std::fmt::Write;
    if value.is_null()
        || value.as_object().is_some_and(serde_json::Map::is_empty)
        || value.as_array().is_some_and(Vec::is_empty)
    {
        return;
    }
    let label = label.replace('_', " ");
    let pad = " ".repeat(indent);
    match value {
        Value::Object(fields) => {
            let child_indent = if label.is_empty() {
                indent
            } else {
                let _ = writeln!(text, "{pad}{label}:");
                indent + 2
            };
            for (key, child) in fields {
                describe(text, key, child, child_indent);
            }
        }
        Value::Array(items) => {
            let _ = writeln!(text, "{pad}{label}:");
            for (index, item) in items.iter().enumerate() {
                describe(text, &format!("{}", index + 1), item, indent + 2);
            }
        }
        _ => {
            let _ = writeln!(
                text,
                "{pad}{label}: {}",
                value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Summaries as piped output shows them.
    fn human(command: &str, value: &Value) -> String {
        super::human(command, value, &Finish::default())
    }

    #[test]
    fn operation_outcomes_come_from_receipts_not_command_output() {
        use operations::{Mark, outcome};
        for (receipt, mark, phrase) in [
            (
                json!({"exit_code":1,"cleanup_verified":true,"stderr":"[lncli] FAILED"}),
                Mark::Failed,
                "failed (exit 1)",
            ),
            (
                json!({"exit_code":0,"cleanup_verified":true,"stdout":"{\"status\":\"FAILED\"}"}),
                Mark::Ok,
                "succeeded",
            ),
            (Value::Null, Mark::Warning, "outcome unknown"),
            (
                json!({"exit_code":null,"cleanup_verified":true}),
                Mark::Warning,
                "outcome unknown",
            ),
            (
                json!({"exit_code":0,"cleanup_verified":false}),
                Mark::Warning,
                "exited 0; cleanup unverified",
            ),
            (
                json!({"exit_code":0}),
                Mark::Warning,
                "exited 0; cleanup unverified",
            ),
            (
                json!({"exit_code":0,"timed_out":true,"cleanup_verified":true}),
                Mark::Failed,
                "timed out",
            ),
            (
                json!({"exit_code":null,"exit_signal":15,"cleanup_verified":true}),
                Mark::Failed,
                "terminated (signal 15)",
            ),
            (
                json!({"exit_code":0,"cancelled":true,"cleanup_verified":true}),
                Mark::Warning,
                "cancelled",
            ),
        ] {
            let operation = json!({"id":"native-test","kind":"component_exec_live",
                "phase":"succeeded","artifact":{"content":receipt}});
            assert_eq!(outcome(&operation), (mark, phrase.to_owned()), "{receipt}");
            for command in ["exec", "result"] {
                let text = human(command, &operation);
                let first = text.lines().next().unwrap();
                assert!(
                    first.ends_with(&format!("  {phrase}")),
                    "{command}: {first}"
                );
            }
        }
        for (phase, mark, phrase) in [
            ("pending", Mark::Waiting, "pending"),
            ("running", Mark::Waiting, "running"),
            ("failed", Mark::Failed, "execution failed"),
            ("cancelled", Mark::Warning, "cancelled"),
        ] {
            let operation = json!({"id":"native-test","kind":"component_exec_live","phase":phase});
            assert_eq!(outcome(&operation), (mark, phrase.to_owned()));
        }
        assert_eq!(
            outcome(&json!({"id":"restart","kind":"component_restart","phase":"succeeded"})),
            (Mark::Ok, "succeeded".to_owned())
        );
        // Activity omits the receipt's cancellation flag. A cancelled operation
        // must not become a successful command just because an exit is recorded.
        let listed = human(
            "ops-list",
            &json!({"items":[{"id":"exec-cancelled","kind":"component_exec_live",
            "phase":"cancelled","native_exit_code":0,"cleanup_verified":true}]}),
        );
        assert!(
            listed.contains("! cancelled") && !listed.contains('✓'),
            "{listed}"
        );
    }

    #[test]
    fn public_output_is_shown_and_private_output_is_only_counted() {
        // Every exec receipt carries private_output byte counts; only the mode
        // says whether the output itself was kept back.
        let operation = |mode: &str| {
            json!({"id":"exec-1","kind":"component_exec_live","phase":"succeeded","completed_at_unix":0,
                "request":{"argv":["cdk-cli","mint","http://mint:3338","100"],"component":"wallet"},
                "artifact":{"content":{"component":"wallet","exit_code":0,"cleanup_verified":true,
                "output_mode":mode,"stdout":"Minted 100 sat\n","stderr":"",
                "private_output":{"stdout":{"bytes_observed":15},"stderr":{"bytes_observed":0}}}}})
        };
        assert_eq!(
            human("result", &operation("public")),
            "  ✓ wallet  succeeded\n    cdk-cli mint http://mint:3338 100\n\n    Minted 100 sat\n\n  exec-1 · just now\n"
        );
        let private = human("result", &operation("private"));
        assert!(private.contains("Output kept private: 15 bytes of stdout, 0 of stderr"));
        assert!(!private.contains("Minted"));
        let failed = human(
            "exec",
            &json!({"id":"exec-2","kind":"component_exec_live","phase":"succeeded",
                "request":{"argv":["sh","-c","echo hi; exit 3"]},
                "artifact":{"content":{"component":"node","exit_code":3,"cleanup_verified":true,
                "output_mode":"public","stdout":"hi\n","stderr":"boom\u{1b}[31m\n"}}}),
        );
        assert!(
            failed.starts_with("  ✗ node  failed (exit 3)\n    sh -c 'echo hi; exit 3'\n"),
            "{failed}"
        );
        assert!(
            failed.contains("    stderr\n    boom[31m\n") && !failed.contains('\u{1b}'),
            "{failed}"
        );
        // Turned away before running: the controller's reason, not "(no output)".
        let refused = human(
            "exec",
            &json!({"id":"exec-3","kind":"component_exec_live","phase":"failed",
                "request":{"argv":["sh","-c","echo \"{{nope}}\""],"component":"chain"},
                "artifact":{"content":{"code":"whisper_not_found",
                "message":"no whisper named {{nope}}. For literal braces, write \\{{name}}. The command was not started."}}}),
        );
        assert_eq!(
            refused,
            "  ✗ chain  execution failed\n    sh -c 'echo \"{{nope}}\"'\n\n    no whisper named {{nope}}. For literal braces, write \\{{name}}. The command was not started.\n    whisper_not_found\n\n  exec-3\n"
        );
    }

    #[test]
    fn terminal_progress_is_prompt_animated_and_cleared_without_a_timer() {
        use nix::{
            fcntl::{FcntlArg, OFlag, fcntl},
            pty::openpty,
        };
        use std::{
            fs::File,
            io::{Read, Seek, SeekFrom},
            os::fd::AsRawFd,
            process::{Command, Stdio},
            time::Instant,
        };
        let pty = openpty(None, None).unwrap();
        fcntl(pty.master.as_raw_fd(), FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).unwrap();
        let mut master = File::from(pty.master);
        let mut output = tempfile::tempfile().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "cli_output::tests::terminal_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env("PROOFSTORM_PROGRESS_FIXTURE", "1")
            .env("TERM", "xterm-256color")
            .stdin(Stdio::null())
            .stdout(output.try_clone().unwrap())
            .stderr(File::from(pty.slave));
        let mut child = command.spawn().unwrap();
        drop(command); // The parent must not retain the slave descriptor.
        let start = Instant::now();
        let mut first = None;
        let mut progress = Vec::new();
        let status = loop {
            let mut bytes = [0; 4096];
            match master.read(&mut bytes) {
                Ok(n) if n > 0 => {
                    first.get_or_insert(start.elapsed());
                    progress.extend_from_slice(&bytes[..n]);
                }
                Ok(_) => {}
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.raw_os_error() == Some(5) => {}
                Err(error) => panic!("PTY read: {error}"),
            }
            if let Some(status) = child.try_wait().unwrap() {
                // Drain final clear-line bytes after the child's output flush.
                while let Ok(n) = master.read(&mut bytes) {
                    if n == 0 {
                        break;
                    }
                    progress.extend_from_slice(&bytes[..n]);
                }
                break status;
            }
            if start.elapsed() > Duration::from_secs(10) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("PTY fixture timed out");
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success());
        assert!(first.is_some_and(|first| first < Duration::from_secs(5)));
        let progress = String::from_utf8(progress).unwrap();
        // The spinner animates its label before any step starts.
        assert!(progress.contains("⠋") && progress.contains("⠙"));
        assert!(progress.contains("Checking installation") && progress.contains("Ready"));
        // Then finished steps stay, with their results and the warning.
        assert!(progress.contains("✓") && progress.contains("Docker"));
        assert!(progress.contains("16 CPUs · 31 GiB memory"));
        assert!(progress.contains("Tools are old") && progress.contains("Fix: update them"));
        assert!(progress.ends_with("\x1b[J"));
        output.seek(SeekFrom::Start(0)).unwrap();
        let mut result = String::new();
        output.read_to_string(&mut result).unwrap();
        assert!(result.contains("Proofstorm is ready") && result.contains("1 warning"));
        assert!(!result.contains("\"ready\"") && !result.contains('\x1b'));
    }

    #[test]
    #[ignore = "child fixture for the PTY test; not a separate acceptance check"]
    fn terminal_fixture() {
        assert_eq!(
            std::env::var("PROOFSTORM_PROGRESS_FIXTURE").as_deref(),
            Ok("1")
        );
        let mut output = Output::new(false, "setup", Some("Checking installation"));
        thread::sleep(Duration::from_millis(350));
        output.update("Ready");
        thread::sleep(Duration::from_millis(150));
        output.report(Report::Plan(&["Docker", "Tools"]));
        output.report(Report::Step("Docker"));
        output.report(Report::Detail("Checking Docker"));
        thread::sleep(Duration::from_millis(200));
        output.report(Report::Done("16 CPUs · 31 GiB memory"));
        output.report(Report::Step("Tools"));
        output.report(Report::Warning("Tools are old\nFix: update them"));
        thread::sleep(Duration::from_millis(100));
        output.show(&json!({"ready":true})).unwrap();
    }

    #[test]
    fn summaries_distinguish_ready_prepared_and_browser_outcomes() {
        assert_eq!(
            human(
                "setup",
                &json!({"ready":true,"capacity":{"secret":"noise"}})
            ),
            "\n  ✓ Proofstorm is ready · set up in 0.0s\n\n  Next  proofstorm gui                 open the browser GUI\n        proofstorm agent open claude   open it in Claude Code, Codex or OpenCode\n"
        );
        assert!(human("setup", &json!({"prepared":true})).contains("isn't started"));
        assert!(
            human(
                "gui",
                &json!({"browser":"not_opened","url":"http://localhost:123","project":"/test"})
            )
            .starts_with("GUI ready:")
        );
        assert!(human("stop", &json!({"stopped":false})).contains("not running"));
    }

    #[test]
    fn failures_and_dry_runs_keep_actionable_details() {
        let cell = human(
            "up",
            &json!({"cell":{"name":"demo"},"runtime":{"phase":"failed","message":"image unavailable","components":[{"id":"node","ready":false,"conditions":[{"message":"pull failed"}]}]}}),
        );
        assert!(cell.contains("image unavailable") && cell.contains("pull failed"));
        let preview = human(
            "attach",
            &json!({"changes_applied":false,"attachment":{"project":"/project","entry":{"command":"/bin/mcp"}}}),
        );
        assert!(preview.contains("changes applied: false") && preview.contains("/bin/mcp"));
    }
    #[test]
    fn gui_link_prints_only_the_link_and_says_when_others_can_view() {
        let link = "http://127.0.0.1:7867/#project=%2Ftmp";
        assert_eq!(
            human("gui", &serde_json::json!({"link":true,"url":link})),
            format!("{link}\n")
        );
        let local = human(
            "gui",
            &serde_json::json!({"url":"http://127.0.0.1:7867","listen":"127.0.0.1:7867","browser":"opened_default_browser"}),
        );
        assert!(
            local.starts_with("GUI opened: http://127.0.0.1:7867\n")
                && !local.contains("Listening")
        );
        let shared = human(
            "gui-status",
            &serde_json::json!({"state":"running","url":"http://127.0.0.1:7867","listen":"0.0.0.0:7867"}),
        );
        assert!(shared.contains("Listening on 0.0.0.0:7867: other machines can view it"));
        let both = human(
            "gui-status",
            &serde_json::json!({"state":"running","url":"http://[::1]:7867","listen":"[::]:7867"}),
        );
        assert!(both.contains("Listening on [::]:7867: other machines can view it"));
        // One LAN address has no localhost, so nothing runs actions there.
        let lan = human(
            "gui-status",
            &serde_json::json!({"state":"running","url":"http://192.168.1.20:7867","listen":"192.168.1.20:7867"}),
        );
        assert!(
            lan.contains("Listening on 192.168.1.20:7867 only: every browser gets the viewer")
                && lan.contains("listen on 0.0.0.0:7867 instead"),
            "{lan}"
        );
    }
}

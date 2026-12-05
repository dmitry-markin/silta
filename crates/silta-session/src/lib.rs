#![doc = include_str!("../README.md")]
//!
//! ## Internals
//!
//! `silta-session` runs Claude Code headless in stream-json mode, owns its stdin and
//! stdout, sends the host line that starts the first turn, reduces every output line to
//! a journal line (the conversation's texts never reach the journal), resumes the saved
//! session id across restarts as long as its transcript exists, and rotates the session
//! when its context has grown and it is idle, or when Claude Code wanted to compact on
//! its own: a handoff note first, then a `/compact` in place (a fresh id only when the
//! compaction fails), with memory and transcript copied to `backups/` before and after
//! the handoff. Closing stdin is the graceful stop; a session that does not exit within
//! the grace is killed.

pub mod contract;
pub mod rotation;
pub mod state;
pub mod stream;

use std::{
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::mpsc,
    time::{interval, timeout, MissedTickBehavior},
};
use tokio_util::sync::CancellationToken;

use contract::{Contract, FALLBACK_FATAL};
use rotation::{Action, Limits, Moment, Step, Tracker, HANDOFF_ATTEMPTS};
use state::{HandoffWatch, Next, Paths, HANDOFF_NOTE};

/// The channel plugin, last on the command line because `--channels` is variadic.
pub const CHANNEL: &str = "plugin:silta-claude@silta-local";

/// The stderr line of a `--resume` whose transcript Claude Code does not know.
const NO_CONVERSATION: &str = "No conversation found with session ID";

/// The exit code of a session whose Claude Code cannot run the model as configured: a
/// window below the configured one, a window check it refuses, or a fallback that
/// points at the model rather than at an outage. The unit's `RestartPreventExitStatus`
/// keeps it down until it is fixed.
pub const EXIT_MODEL: i32 = 79;

/// The exit code of a run in emergency mode ([`Config::emergency`]), whatever its turn
/// came to: the unit's `RestartPreventExitStatus` keeps it down, so that the line is
/// sent once and the operator reads the journal before the next start.
pub const EXIT_EMERGENCY: i32 = 80;

/// The `request_id` of the window check, a `get_context_usage` control request.
const WINDOW_REQUEST: &str = "silta-window";

#[derive(Debug, Clone)]
pub struct Config {
    pub session: String,
    /// The state directory, the session's `HOME`.
    pub state: PathBuf,
    pub persona: PathBuf,
    /// `--system-prompt-snapshot`: whether Claude Code sends the system prompt it
    /// recorded on the conversation's first request (persona included) on every later
    /// request and resume until a compaction, or renders it on each request. `None`
    /// leaves Claude Code's default (recording and sending a cached version).
    pub prompt_snapshot: Option<bool>,
    pub claude_bin: PathBuf,
    /// The channel plugin's binary, `SILTA_CLAUDE_BIN` for the plugin's `.mcp.json`.
    pub plugin_bin: PathBuf,
    pub socket: PathBuf,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fallback_model: Option<String>,
    /// The window Claude Code must measure the context against, the unit's
    /// `CLAUDE_CODE_AUTO_COMPACT_WINDOW`: a Claude Code that does not know the model
    /// assumes 200 000 tokens and caps the configured window at that. None skips the
    /// check.
    pub window: Option<u64>,
    /// How long to wait for the window check's answer before giving the session up.
    pub window_wait: Duration,
    /// None leaves claude without a credential (the tests).
    pub auth: Option<Auth>,
    /// How long to wait after closing stdin before killing claude.
    pub stop_grace: Duration,
    pub limits: Limits,
    pub backups_keep: usize,
    /// Emergency mode, from a drop-in of the unit.
    pub emergency: Option<Emergency>,
}

impl Config {
    /// Emergency mode of the one-turn kind: the line, then [`EXIT_EMERGENCY`].
    fn one_shot(&self) -> bool {
        matches!(self.emergency, Some(Emergency::OneShot(_)))
    }
}

/// Emergency mode, the unit's `SILTA_EMERGENCY_LINE` in a drop-in, for a session whose
/// compaction is refused: the line is sent to the resumed session in place of the host
/// line that starts it. [`Emergency::new`] decides the kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Emergency {
    /// The saved session is resumed for this one line (a `/compact` with instructions
    /// of the operator's own): the run takes no messages, rotates nothing, and ends
    /// with [`EXIT_EMERGENCY`] at the end of that turn.
    OneShot(String),
    /// A prompt, with the unit's `SILTA_EMERGENCY_ACCEPT_MESSAGES`: the line replaces
    /// only the host line of a plain resume, and the session then runs as usual,
    /// messages and rotation included.
    Prompt(String),
}

impl Emergency {
    /// The mode of `line`, none when it is blank. `accept` asks for the session to run
    /// on after the line, which a slash command never gets: no model answers it, and
    /// the first turn of a session must be answered.
    pub fn new(line: &str, accept: bool) -> Option<Self> {
        let line = line.trim();
        if line.is_empty() {
            None
        } else if accept && !is_command(line) {
            Some(Emergency::Prompt(line.to_owned()))
        } else {
            Some(Emergency::OneShot(line.to_owned()))
        }
    }
}

/// A slash command: the first word is a `/` and a name. A path (`/var/lib/…`) is prose.
fn is_command(line: &str) -> bool {
    line.split_whitespace()
        .next()
        .and_then(|word| word.strip_prefix('/'))
        .is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

/// The variables that decide how Claude Code authenticates and where.
const AUTH_VARS: [&str; 5] = [
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY",
];

/// The session's credential, one per mind: the person's own subscription token, their
/// Claude Console API key, their token for a gateway that speaks the Anthropic API
/// (OpenRouter; no channels there, Claude Code wants Anthropic's own authentication
/// for them), or the login an operator made as the session's user (`/login`), which
/// Claude Code keeps and renews itself in [`login_file`].
#[derive(Clone)]
pub enum Auth {
    OAuth(String),
    ApiKey(String),
    Gateway {
        url: String,
        token: String,
    },
    /// No variable is set: Claude Code falls back to its stored login.
    Interactive,
}

impl std::fmt::Debug for Auth {
    /// Never the token.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Auth::OAuth(_) => write!(f, "a subscription token"),
            Auth::ApiKey(_) => write!(f, "a Console API key"),
            Auth::Gateway { url, .. } => write!(f, "a gateway token for {url}"),
            Auth::Interactive => write!(f, "the stored login"),
        }
    }
}

/// The marker file that selects [`Auth::Interactive`]; its content is ignored.
const INTERACTIVE: &str = "oauth-interactive";

impl Auth {
    /// From the unit's credentials directory, where `LoadCredential=auth:<dir>` puts
    /// each file of `/etc/silta/auth/<session>` as `auth_<file>`: exactly one of
    /// `oauth-token`, `api-key`, `gateway-token` and the marker `oauth-interactive`.
    /// A token file that is empty counts as absent, the marker counts when it exists.
    pub fn load(credentials: &Path, gateway_url: Option<&str>) -> Result<Self, String> {
        const FILES: [&str; 4] = ["oauth-token", "api-key", "gateway-token", INTERACTIVE];
        let mut found = FILES.iter().filter_map(|file| {
            let path = credentials.join(format!("auth_{file}"));
            if *file == INTERACTIVE {
                return path.exists().then(|| (*file, String::new()));
            }
            std::fs::read_to_string(path)
                .ok()
                .map(|t| t.split_whitespace().collect::<String>())
                .filter(|t| !t.is_empty())
                .map(|token| (*file, token))
        });
        let (file, token) = found
            .next()
            .ok_or_else(|| format!("none of {}", FILES.join(", ")))?;
        if let Some((other, _)) = found.next() {
            return Err(format!("both {file} and {other}: keep one"));
        }
        match file {
            "oauth-token" => Ok(Auth::OAuth(token)),
            "api-key" => Ok(Auth::ApiKey(token)),
            INTERACTIVE => Ok(Auth::Interactive),
            _ => match gateway_url.filter(|u| !u.is_empty()) {
                Some(url) => Ok(Auth::Gateway {
                    url: url.to_owned(),
                    token,
                }),
                None => Err("a gateway-token, but SILTA_GATEWAY_URL is not set".into()),
            },
        }
    }

    /// Whether the credential can be used at all: [`Auth::Interactive`] needs the login
    /// an operator made as the session's user, under the state directory `state`.
    pub fn check(&self, state: &Path) -> Result<(), String> {
        let file = login_file(state);
        if matches!(self, Auth::Interactive) && !file.is_file() {
            return Err(format!(
                "oauth-interactive, but there is no stored login ({}): log in as the session's user with silta-session-login",
                file.display()
            ));
        }
        Ok(())
    }
}

/// Where Claude Code keeps the login made with `/login` on Linux, under the session's
/// `HOME`. `managed-settings.json` denies it to the mind's tools, and hides `~/.claude`
/// except `projects` and `shell-snapshots` from its Bash sandbox: Claude Code replaces
/// the file at each renewal, which undoes a sandbox deny of the file alone for a command
/// already running.
pub fn login_file(state: &Path) -> PathBuf {
    state.join(".claude").join(".credentials.json")
}

/// Which host line starts the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Fresh,
    Resumed,
    AfterRotation {
        handoff: bool,
    },
    /// Resumed after a cut turn: the start line is the handoff request.
    Retry,
}

#[derive(Debug)]
struct Start {
    id: String,
    resume: bool,
    kind: Kind,
    /// Attempts (cuts and failures) the pending rotation has spent so far.
    attempts: u32,
    /// One of them completed a handoff turn: the note in memory is this rotation's.
    handoff: bool,
    /// A retry whose before-handoff snapshot is still due.
    snapshot: bool,
}

enum Outcome {
    /// The supervisor exits with this code; systemd decides about a restart.
    Exit(i32),
    /// The supervisor ended the run and exits with this code for this reason:
    /// [`EXIT_MODEL`] stays down, 1 is restarted by the unit.
    Ended { code: i32, reason: String },
    /// Start claude again at once (a rotation step), with a pause before the next
    /// handoff attempt if the last one failed.
    Again { not_before: Option<Instant> },
}

/// Runs sessions until claude exits on its own or `shutdown` is cancelled; the exit
/// code for the unit. Every way out is one journal line naming the code and the
/// reason, so that an exit the unit's restart would otherwise hide can be read back.
pub async fn run(cfg: &Config, shutdown: CancellationToken) -> i32 {
    let (code, reason) = supervise(cfg, &shutdown).await;
    eprintln!("supervisor exiting with code {code}: {reason}");
    code
}

async fn supervise(cfg: &Config, shutdown: &CancellationToken) -> (i32, String) {
    let paths = Paths::new(&cfg.state);
    let workspace = paths.workspace();
    for dir in [workspace.join("inbox"), workspace.join("out")] {
        if let Err(err) = std::fs::create_dir_all(&dir) {
            return (1, format!("cannot create {}: {err}", dir.display()));
        }
    }
    paths.prune_cache();
    let mut not_before = None;
    loop {
        if shutdown.is_cancelled() {
            return (0, "stopped between two runs of claude".to_owned());
        }
        let start = if cfg.one_shot() {
            // Only the saved conversation: the line is not for a new one, and the
            // rotation's records are left as they are.
            match paths.read_id().filter(|id| paths.transcript(id).is_some()) {
                Some(id) => {
                    eprintln!(
                        "emergency: resuming session {id} for the line of SILTA_EMERGENCY_LINE"
                    );
                    Start {
                        id,
                        resume: true,
                        kind: Kind::Resumed,
                        attempts: 0,
                        handoff: false,
                        snapshot: false,
                    }
                }
                None => {
                    return (
                        EXIT_EMERGENCY,
                        "emergency mode: no saved session with a transcript to resume".to_owned(),
                    )
                }
            }
        } else {
            match plan_start(cfg, &paths) {
                Ok(start) => start,
                Err(err) => return (1, format!("cannot prepare the session: {err}")),
            }
        };
        match run_once(cfg, &paths, &start, not_before, shutdown).await {
            Outcome::Exit(code) if shutdown.is_cancelled() => return (code, "stopped".to_owned()),
            Outcome::Exit(code) if cfg.one_shot() => {
                return (
                    EXIT_EMERGENCY,
                    format!("emergency mode: claude exited on its own with {code}"),
                )
            }
            Outcome::Exit(code) => return (code, format!("claude exited on its own with {code}")),
            // A one-turn run that ended for a restart stays down like any other: a
            // restart would send the line again.
            Outcome::Ended { code: 1, reason } if cfg.one_shot() => {
                return (EXIT_EMERGENCY, format!("emergency mode: {reason}"))
            }
            Outcome::Ended { code, reason } => return (code, reason),
            Outcome::Again { not_before: pause } => not_before = pause,
        }
    }
}

/// Decides between resuming the saved session and starting a new one, from the saved id,
/// its transcript, and the step a rotation left behind.
fn plan_start(cfg: &Config, paths: &Paths) -> std::io::Result<Start> {
    let saved = paths.read_id();
    let resumable = saved.clone().filter(|id| paths.transcript(id).is_some());
    let fresh = |paths: &Paths, kind: Kind| -> std::io::Result<Start> {
        let id = state::new_id()?;
        paths.write_id(&id)?;
        Ok(Start {
            id,
            resume: false,
            kind,
            attempts: 0,
            handoff: false,
            snapshot: false,
        })
    };
    let rotated = |paths: &Paths, handoff: bool| -> std::io::Result<Start> {
        let start = fresh(paths, Kind::AfterRotation { handoff })?;
        paths.clear_rotation();
        eprintln!(
            "rotation: session {} rotated out{}; new session {}",
            saved.as_deref().unwrap_or("?"),
            if handoff {
                ""
            } else {
                " without a finished handoff"
            },
            start.id
        );
        Ok(start)
    };
    let next = paths.read_next();
    match next {
        Next::Fresh { handoff } => rotated(paths, handoff),
        Next::Retry {
            snapshot,
            attempts,
            handoff,
        } => match resumable {
            Some(id) => {
                eprintln!("resuming session {id} for the handoff");
                Ok(Start {
                    id,
                    resume: true,
                    kind: Kind::Retry,
                    attempts,
                    handoff,
                    snapshot,
                })
            }
            None => {
                eprintln!("rotation: the session cannot be resumed for its handoff");
                rotated(paths, handoff)
            }
        },
        Next::Normal | Next::Postponed { .. } => match resumable {
            Some(id) => {
                eprintln!("resuming session {id}");
                let (attempts, handoff) = match next {
                    Next::Postponed { attempts, handoff } if paths.marker_exists() => {
                        (attempts, handoff)
                    }
                    _ => {
                        // A postponed rotation whose marker is gone was cancelled by hand.
                        let _ = paths.write_next(Next::Normal);
                        (0, false)
                    }
                };
                Ok(Start {
                    id,
                    resume: true,
                    kind: Kind::Resumed,
                    attempts,
                    handoff,
                    snapshot: false,
                })
            }
            None => {
                if let Some(id) = &saved {
                    eprintln!("session {id} has no transcript under {}/.claude/projects; starting a new one", cfg.state.display());
                }
                // Whatever rotation was pending concerned the lost session.
                paths.clear_rotation();
                let start = fresh(paths, Kind::Fresh)?;
                eprintln!("new session {}", start.id);
                Ok(start)
            }
        },
    }
}

enum Msg {
    Out(String),
    Err(String),
}

/// One run of claude, from spawn to exit.
async fn run_once(
    cfg: &Config,
    paths: &Paths,
    start: &Start,
    not_before: Option<Instant>,
    shutdown: &CancellationToken,
) -> Outcome {
    let workspace = paths.workspace();
    let mut cmd = Command::new(&cfg.claude_bin);
    cmd.args([
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        // Without it Claude Code (since 2.1.27x) does not write a turn's prompt to
        // stdout, and a channel delivery is the line the idle gap is measured from.
        "--replay-user-messages",
        "--permission-mode",
        "auto",
        "--permission-prompts",
        "none",
    ]);
    cmd.arg("--append-system-prompt-file").arg(&cfg.persona);
    if let Some(snapshot) = cfg.prompt_snapshot {
        cmd.arg("--system-prompt-snapshot")
            .arg(if snapshot { "on" } else { "off" });
    }
    if let Some(model) = &cfg.model {
        cmd.arg("--model").arg(model);
    }
    if let Some(effort) = &cfg.effort {
        cmd.arg("--effort").arg(effort);
    }
    if let Some(fallback) = &cfg.fallback_model {
        cmd.arg("--fallback-model").arg(fallback);
    }
    if start.resume {
        cmd.arg("--resume").arg(&start.id);
    } else {
        cmd.arg("--session-id")
            .arg(&start.id)
            .arg("--name")
            .arg(format!("silta-{}", cfg.session));
    }
    cmd.arg("--channels").arg(CHANNEL);
    cmd.current_dir(&workspace)
        .env("HOME", &cfg.state)
        .env("SILTA_CLAUDE_BIN", &cfg.plugin_bin)
        .env("SILTA_SOCKET", &cfg.socket)
        .env("SILTA_INBOX", workspace.join("inbox"))
        .env("SILTA_READY_FILE", paths.channel_ready())
        .env("DISABLE_AUTOUPDATER", "1")
        // The state lives under `HOME/.claude` (`state.rs`), the stored login included.
        .env_remove("CLAUDE_CONFIG_DIR");
    if let Some(window) = cfg.window {
        // The window the check below holds Claude Code to, however it was given.
        cmd.env("CLAUDE_CODE_AUTO_COMPACT_WINDOW", window.to_string());
    }
    // Exactly one way to authenticate: whatever else the unit's environment holds
    // (a drop-in, an override) is dropped, an API key above all.
    for var in AUTH_VARS {
        cmd.env_remove(var);
    }
    match &cfg.auth {
        Some(Auth::OAuth(token)) => {
            cmd.env("CLAUDE_CODE_OAUTH_TOKEN", token);
        }
        Some(Auth::ApiKey(key)) => {
            cmd.env("ANTHROPIC_API_KEY", key);
        }
        Some(Auth::Gateway { url, token }) => {
            // What OpenRouter asks of Claude Code; the empty API key is part of it.
            cmd.env("ANTHROPIC_BASE_URL", url)
                .env("ANTHROPIC_AUTH_TOKEN", token)
                .env("ANTHROPIC_API_KEY", "")
                .env("CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY", "1");
        }
        // Claude Code reads and renews its stored login when no variable names another.
        Some(Auth::Interactive) | None => {}
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // The plugin takes messages from the daemon only once this file exists, written at
    // the first answer of a model (below): Claude Code drops channel notifications until
    // its first turn has started, and a session whose model cannot serve must not take
    // a message it would never answer.
    paths.clear_channel_ready();
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            eprintln!("cannot start {}: {err}", cfg.claude_bin.display());
            return Outcome::Exit(1);
        }
    };
    let (tx, mut rx) = mpsc::channel::<Msg>(256);
    if let Some(out) = child.stdout.take() {
        tokio::spawn(pump(out, tx.clone(), Msg::Out));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(pump(err, tx, Msg::Err));
    }

    let now = Instant::now();
    // Emergency mode of the one-turn kind rotates nothing: its turn is the operator's.
    let one_shot = cfg.one_shot();
    let rotate = cfg.limits.enabled && !one_shot;
    let mut run = Run {
        cfg,
        paths,
        id: &start.id,
        stdin: child.stdin.take(),
        stopping: None,
        after: None,
        kill: false,
        deadline: None,
        tracker: Tracker::new(
            Limits {
                enabled: rotate,
                ..cfg.limits.clone()
            },
            now,
        ),
        watch: None,
        contract: Contract::default(),
        intro: None,
        ready: false,
    };
    // What the emergency turn has shown so far: a compaction boundary, a failure.
    let mut compacted = false;
    let mut compact_failed = false;
    if start.kind == Kind::Retry {
        // The combined start line is the handoff request; the files are quiet now.
        if start.snapshot {
            run.snapshot(Moment::BeforeHandoff);
        }
        run.watch = Some(paths.watch_handoff());
    }
    match start.kind {
        Kind::Retry => run.tracker = run.tracker.retrying(now, start.attempts, start.handoff),
        _ if rotate && paths.marker_exists() => {
            run.tracker = run
                .tracker
                .pending(now, not_before, start.attempts, start.handoff);
            let pause = not_before
                .map(|t| t.saturating_duration_since(now).as_secs())
                .unwrap_or(0);
            eprintln!(
                "rotation: pending from the start; rotating at the next quiet moment{}{}",
                if pause > 0 {
                    format!(" after {pause} s")
                } else {
                    String::new()
                },
                if start.attempts > 0 {
                    format!(" ({} of {HANDOFF_ATTEMPTS} attempts spent)", start.attempts)
                } else {
                    String::new()
                }
            );
        }
        _ => {}
    }
    let line = match &cfg.emergency {
        // Only a plain resume: a fresh conversation and a handoff retry keep their own
        // lines, which the line was not written for.
        Some(Emergency::Prompt(line)) if start.kind == Kind::Resumed => {
            eprintln!(
                "emergency: sending the line of SILTA_EMERGENCY_LINE ({} bytes) in place of the start line; the session then runs as usual, and gets the line at every restart until the variable is removed",
                line.len()
            );
            line.clone()
        }
        Some(Emergency::Prompt(_)) => {
            eprintln!("emergency: the line of SILTA_EMERGENCY_LINE is not sent, this start is not a plain resume");
            intro(&cfg.session, start.kind)
        }
        // Its snapshot and its cap are taken when it goes out.
        Some(Emergency::OneShot(line)) => line.clone(),
        None => intro(&cfg.session, start.kind),
    };
    if cfg.window.is_some() {
        // No turn before the check: the host line waits for its answer.
        run.control(
            WINDOW_REQUEST,
            serde_json::json!({"subtype": "get_context_usage", "detail": "summary"}),
        )
        .await;
        run.intro = Some((line, now + cfg.window_wait));
    } else {
        run.start(&line).await;
    }

    // A one-turn line that compacts: a turn that ends before the compaction is not its.
    let compaction =
        matches!(&cfg.emergency, Some(Emergency::OneShot(line)) if line.starts_with("/compact"));
    let mut readers_open = true;
    let mut no_conversation = false;
    let mut ticks: u64 = 0;
    let mut tick = interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut killed = false;
    let status = loop {
        tokio::select! {
            _ = shutdown.cancelled(), if !matches!(run.after, Some(Outcome::Exit(_) | Outcome::Ended { .. })) => {
                eprintln!("stopping: closing claude's stdin");
                run.after = Some(Outcome::Exit(0));
                run.begin_stop();
            }
            msg = rx.recv(), if readers_open => match msg {
                Some(Msg::Out(line)) => {
                    let (summary, event) = stream::read(&line);
                    println!("{summary}");
                    if let Some(line) = run.contract.event(&event, rotate, Instant::now()) {
                        eprintln!("contract: {line}");
                    }
                    match &event {
                        stream::Event::ContextUsage { request_id, max_tokens } if request_id == WINDOW_REQUEST => {
                            run.window(*max_tokens).await;
                        }
                        stream::Event::ModelFallback { trigger } => run.fallback(trigger),
                        // The emergency turn: its end is the end of the run, and the
                        // channel stays closed whatever answers.
                        stream::Event::Compacted { auto: false } if one_shot => {
                            compacted = true;
                        }
                        stream::Event::CompactionFailed if one_shot => {
                            compact_failed = true;
                        }
                        // A turn queued ahead of the command (a timer's, a background
                        // task's) ends first.
                        stream::Event::Result { is_error: false, .. }
                            if compaction && !compacted && !compact_failed =>
                        {
                            eprintln!("emergency: a turn ended with neither a compaction boundary nor a failure; still waiting for the compaction");
                        }
                        stream::Event::Result { is_error, .. } if one_shot => {
                            let what = if compacted {
                                // The rotation that was pending, if any, is done by hand.
                                paths.clear_rotation();
                                "the conversation was compacted"
                            } else if compact_failed {
                                "the compaction failed"
                            } else if *is_error {
                                "the turn failed"
                            } else {
                                "the turn ended without a compaction"
                            };
                            run.done(format!("emergency mode: {what}"));
                        }
                        _ if one_shot => {}
                        // The handler for channel messages is in place from the first
                        // turn's `init`; the first answer of a model shows that the model
                        // serves.
                        stream::Event::Assistant { subagent: false, synthetic: false, .. } if !run.ready => {
                            run.open_channel();
                        }
                        stream::Event::Result { .. } if !run.ready => run.end(
                            1,
                            "the first turn ended without an answer from a model".to_owned(),
                        ),
                        _ => {}
                    }
                    if run.stopping.is_none() && run.intro.is_none() {
                        if matches!(event, stream::Event::Result { .. }) && run.tracker.awaiting_handoff() {
                            let written = run.watch.as_ref().is_some_and(|w| paths.handoff_written(w));
                            run.tracker.set_note_written(written);
                        }
                        let actions = run.tracker.event(&event, Instant::now());
                        run.act(actions).await;
                    }
                }
                Some(Msg::Err(line)) => {
                    eprintln!("{line}");
                    if line.contains(NO_CONVERSATION) {
                        no_conversation = true;
                    }
                }
                None => readers_open = false,
            },
            _ = tick.tick() => {
                match child.try_wait() {
                    Ok(Some(status)) => break status,
                    Ok(None) => {}
                    Err(err) => {
                        eprintln!("cannot wait for claude: {err}");
                        break wait_or_kill(&mut child).await;
                    }
                }
                let now = Instant::now();
                if let Some(deadline) = run.stopping {
                    if now >= deadline && !killed {
                        eprintln!("claude did not exit on stdin EOF within {} s, killing it", cfg.stop_grace.as_secs());
                        let _ = child.kill().await;
                        killed = true;
                    }
                } else if let Some((_, deadline)) = run.intro {
                    if now >= deadline {
                        run.end(
                            1,
                            format!(
                                "Claude Code did not answer the window check (get_context_usage) within {} s",
                                cfg.window_wait.as_secs()
                            ),
                        );
                    }
                } else if one_shot {
                    // The compaction's cap bounds the emergency turn.
                    if run.deadline.is_some_and(|deadline| now >= deadline) {
                        run.end(
                            EXIT_EMERGENCY,
                            format!(
                                "emergency mode: the turn did not end within {} s",
                                cfg.limits.compact.as_secs()
                            ),
                        );
                    }
                } else {
                    ticks += 1;
                    if rotate && ticks.is_multiple_of(5) {
                        let marker = paths.marker_exists();
                        if marker && !run.tracker.is_pending() {
                            eprintln!("rotation: marker found; rotating at the next quiet moment");
                            let actions = run.tracker.marker_seen(now);
                            run.act(actions).await;
                        } else if !marker && run.tracker.cancel() {
                            eprintln!("rotation: marker removed; the pending rotation is cancelled");
                            let _ = paths.write_next(Next::Normal);
                        }
                    }
                    let actions = run.tracker.tick(now);
                    run.act(actions).await;
                    if let Some(line) = run.contract.tick(now, cfg.limits.quiet) {
                        eprintln!("contract: {line}");
                    }
                }
            }
        }
        // An ended run is not given its turn to finish: that turn runs on the wrong
        // model or window, or has nothing to do.
        if run.ending() && !killed {
            let _ = child.start_kill();
            killed = true;
        }
    };
    // What the readers still hold after the exit.
    while readers_open {
        match timeout(Duration::from_millis(500), rx.recv()).await {
            Ok(Some(Msg::Out(line))) => println!("{}", stream::read(&line).0),
            Ok(Some(Msg::Err(line))) => {
                eprintln!("{line}");
                if line.contains(NO_CONVERSATION) {
                    no_conversation = true;
                }
            }
            Ok(None) | Err(_) => readers_open = false,
        }
    }
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    if code != 0 {
        eprintln!("claude exited with {code}");
    }
    match run.after {
        Some(outcome) => outcome,
        None => {
            // Only a saved id that no longer resumes is dropped, so that a start that
            // fails for any other reason (an expired token, the network) keeps the
            // conversation.
            if start.resume && no_conversation && one_shot {
                eprintln!(
                    "session {} cannot be resumed; its id is kept, emergency mode drops nothing",
                    start.id
                );
            } else if start.resume && no_conversation {
                eprintln!(
                    "session {} cannot be resumed; a new session starts on the next run",
                    start.id
                );
                paths.drop_id();
            }
            Outcome::Exit(code)
        }
    }
}

async fn wait_or_kill(child: &mut Child) -> std::process::ExitStatus {
    let _ = child.kill().await;
    child
        .wait()
        .await
        .unwrap_or_else(|_| std::process::ExitStatus::from_raw(1 << 8))
}

/// The mutable side of one run: claude's stdin, the stop in progress, and the tracker.
struct Run<'a> {
    cfg: &'a Config,
    paths: &'a Paths,
    /// The session id of this run, for the transcript's snapshot.
    id: &'a str,
    stdin: Option<ChildStdin>,
    stopping: Option<Instant>,
    after: Option<Outcome>,
    /// The run was ended by [`Run::end`]: claude is killed rather than waited for.
    kill: bool,
    /// The cap on the turn of the one-turn emergency line, from when the line went out.
    deadline: Option<Instant>,
    tracker: Tracker,
    /// What the handoff request found on disk, while the handoff turn is awaited.
    watch: Option<HandoffWatch>,
    /// The watch on Claude Code's output for what no longer matches the contract.
    contract: Contract,
    /// The host line that starts the first turn and the deadline of the window check,
    /// while the check's answer is awaited.
    intro: Option<(String, Instant)>,
    /// A model has answered and the channel-ready file is written.
    ready: bool,
}

impl Run<'_> {
    /// A control request to claude, answered by a `control_response` with `id`.
    async fn control(&mut self, id: &str, request: serde_json::Value) {
        let line =
            serde_json::json!({"type": "control_request", "request_id": id, "request": request});
        self.write(line).await;
    }

    /// The window check's answer: the first turn starts only on a window at least the
    /// configured one.
    async fn window(&mut self, max_tokens: Option<u64>) {
        let (Some(want), Some((line, _))) = (self.cfg.window, self.intro.take()) else {
            return;
        };
        let model = self.cfg.model.as_deref().unwrap_or("the default model");
        match max_tokens {
            Some(n) if n >= want => {
                eprintln!("model: Claude Code measures the context of {model} against {n} tokens");
                self.start(&line).await;
            }
            Some(n) => self.end(EXIT_MODEL, format!(
                "Claude Code measures the context of {model} against {n} tokens, below CLAUDE_CODE_AUTO_COMPACT_WINDOW={want}: this version does not know the model's window or the configured window is above the model's"
            )),
            None => self.end(EXIT_MODEL, "Claude Code refused the window check (get_context_usage): this version cannot be held to a window".to_owned()),
        }
    }

    /// Sends the line that starts the first turn. The one-turn emergency line goes out
    /// after a copy of the state it is about to change, kept apart from the rotations',
    /// and its turn is capped from here.
    async fn start(&mut self, line: &str) {
        if self.cfg.one_shot() {
            match self
                .paths
                .snapshot("before-emergency", self.id, self.cfg.backups_keep)
            {
                Ok(snap) => eprintln!(
                    "emergency: snapshot {} ({} memory files, transcript {})",
                    snap.name,
                    snap.memory_files,
                    if snap.transcript {
                        "copied"
                    } else {
                        "not found"
                    }
                ),
                Err(err) => eprintln!("emergency: snapshot failed: {err}"),
            }
            eprintln!(
                "emergency: sending the line of SILTA_EMERGENCY_LINE ({} bytes) in place of the start line; no messages are taken and nothing is rotated",
                line.len()
            );
            self.deadline = Some(Instant::now() + self.cfg.limits.compact);
        }
        self.send(line).await;
    }

    /// A turn switched to the `--fallback-model`: a trigger that points at the model
    /// ends the session, an outage is let through.
    fn fallback(&mut self, trigger: &str) {
        let fallback = self.cfg.fallback_model.as_deref().unwrap_or("?");
        if FALLBACK_FATAL.contains(&trigger) {
            self.end(EXIT_MODEL, format!(
                "Claude Code switched the turn to {fallback} ({trigger}): the primary model cannot serve this Claude Code"
            ));
        } else {
            eprintln!("model: this turn runs on {fallback} ({trigger}); the next one tries the primary again");
        }
    }

    /// A model has answered: the plugin may take messages from the daemon, unless the
    /// run is already ending (the answer of a fallback that ended it, or a stop).
    fn open_channel(&mut self) {
        if self.after.is_some() {
            return;
        }
        self.ready = true;
        match self.paths.write_channel_ready(self.id) {
            Ok(()) => eprintln!("channel: a model answered; the plugin takes messages from now on"),
            Err(err) => eprintln!(
                "channel: cannot write {}: {err}; the plugin will not connect",
                self.paths.channel_ready().display()
            ),
        }
    }

    /// Ends the run at once: claude is killed, and the supervisor exits with `code`
    /// ([`EXIT_MODEL`] keeps the unit down, 1 has it restarted). A stop or a rotation
    /// step already under way keeps its own course.
    fn end(&mut self, code: i32, reason: String) {
        if self.after.is_some() {
            eprintln!("model: {reason}; the run is already ending");
            return;
        }
        if code == EXIT_MODEL {
            eprintln!("model: {reason}; ending the session, which is not restarted until fixed (exit {EXIT_MODEL})");
        } else if code == EXIT_EMERGENCY {
            eprintln!(
                "{reason}; ending the session, which is not restarted (exit {EXIT_EMERGENCY})"
            );
        } else {
            eprintln!("model: {reason}; ending the session for a restart");
        }
        self.after = Some(Outcome::Ended { code, reason });
        self.kill = true;
        self.intro = None;
        self.stdin = None;
        self.stopping.get_or_insert_with(Instant::now);
    }

    /// The run was ended by [`Run::end`] and claude is to be killed.
    fn ending(&self) -> bool {
        self.kill
    }

    /// The emergency turn is over: the graceful stop, so that claude finishes writing
    /// the transcript, and the supervisor exits with [`EXIT_EMERGENCY`].
    fn done(&mut self, reason: String) {
        if self.after.is_some() {
            return;
        }
        eprintln!("{reason}; stopping the session, which is not restarted: remove SILTA_EMERGENCY_LINE from the drop-in and start it (exit {EXIT_EMERGENCY})");
        self.after = Some(Outcome::Ended {
            code: EXIT_EMERGENCY,
            reason,
        });
        self.begin_stop();
    }

    async fn send(&mut self, text: &str) {
        let line =
            serde_json::json!({"type": "user", "message": {"role": "user", "content": text}});
        self.write(line).await;
    }

    async fn write(&mut self, line: serde_json::Value) {
        let Some(stdin) = self.stdin.as_mut() else {
            return;
        };
        let mut bytes = line.to_string().into_bytes();
        bytes.push(b'\n');
        if let Err(err) = async {
            stdin.write_all(&bytes).await?;
            stdin.flush().await
        }
        .await
        {
            eprintln!("cannot write to claude's stdin: {err}");
        }
    }

    /// The graceful stop: EOF on stdin, the grace, then the kill from the tick.
    fn begin_stop(&mut self) {
        self.stdin = None;
        if self.stopping.is_none() {
            self.stopping = Some(Instant::now() + self.cfg.stop_grace);
        }
    }

    /// Memory and transcript to `backups/`, at an idle moment.
    fn snapshot(&self, moment: Moment) {
        match self
            .paths
            .snapshot(moment.name(), self.id, self.cfg.backups_keep)
        {
            Ok(snap) => eprintln!(
                "rotation: snapshot {} ({} memory files, transcript {})",
                snap.name,
                snap.memory_files,
                if snap.transcript {
                    "copied"
                } else {
                    "not found"
                }
            ),
            Err(err) => eprintln!("rotation: snapshot {} failed: {err}", moment.name()),
        }
    }

    async fn act(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::Snapshot(moment) => self.snapshot(moment),
                Action::MarkPending => {
                    let why = format!(
                        "threshold: context {} tokens, no message from a person for {} s",
                        self.tracker.context(),
                        self.cfg.limits.idle.as_secs()
                    );
                    if let Err(err) = self.paths.write_marker(&why) {
                        eprintln!("rotation: cannot write the marker: {err}");
                    }
                    eprintln!("rotation: {why}; rotating at the next quiet moment");
                }
                Action::RequestHandoff => {
                    let watch = self.paths.watch_handoff();
                    eprintln!(
                        "rotation: requesting the handoff (context {} tokens); waiting for {}",
                        self.tracker.context(),
                        if watch.note_existed() {
                            format!("{HANDOFF_NOTE} to be rewritten")
                        } else {
                            format!("a memory write, there is no {HANDOFF_NOTE} yet")
                        }
                    );
                    self.watch = Some(watch);
                    self.send(handoff()).await;
                }
                Action::AwaitHandoff => {
                    eprintln!("rotation: a turn ended without the handoff note written; still waiting for the handoff turn");
                }
                Action::Compact => {
                    eprintln!("rotation: handoff written; compacting the conversation in place (context {} tokens)", self.tracker.context());
                    self.send(compact()).await;
                }
                Action::AwaitCompaction => {
                    eprintln!("rotation: a turn ended without a compaction boundary; still waiting for the compaction");
                }
                Action::Compacted => {
                    eprintln!(
                        "rotation: conversation compacted; the session goes on under the same id"
                    );
                    self.paths.clear_rotation();
                    self.send(&compacted(&self.cfg.session)).await;
                }
                Action::GiveUp { step, cut, handoff } => {
                    eprintln!(
                        "rotation: {} {} ({HANDOFF_ATTEMPTS} of {HANDOFF_ATTEMPTS} attempts); {}stopping the session for a fresh start",
                        step.what(),
                        if cut { "did not end within the cap" } else { "failed" },
                        if handoff { "the handoff is written, " } else { "giving the handoff up and " }
                    );
                    self.finish(handoff);
                }
                Action::Retry {
                    step,
                    attempts,
                    handoff,
                } => {
                    let agents = self.tracker.agents();
                    let outstanding = if agents.is_empty() {
                        String::new()
                    } else {
                        format!(
                            " (agents outstanding: {})",
                            agents.iter().cloned().collect::<Vec<_>>().join(", ")
                        )
                    };
                    eprintln!(
                        "rotation: {} did not end within the cap{outstanding} ({attempts} of {HANDOFF_ATTEMPTS} attempts); cutting it and resuming the session for the handoff",
                        step.what()
                    );
                    if let Err(err) = self.paths.write_next(Next::Retry {
                        snapshot: step == Step::Wait,
                        attempts,
                        handoff,
                    }) {
                        eprintln!("rotation: cannot record the next step: {err}");
                    }
                    self.after = Some(Outcome::Again { not_before: None });
                    self.begin_stop();
                }
                Action::Postpone {
                    step,
                    attempts,
                    handoff,
                } => {
                    let pause = self.cfg.limits.retry_pause;
                    eprintln!(
                        "rotation: {} failed ({attempts} of {HANDOFF_ATTEMPTS} attempts); resuming the session and retrying from the handoff in {} s",
                        step.what(),
                        pause.as_secs()
                    );
                    if let Err(err) = self.paths.write_next(Next::Postponed { attempts, handoff }) {
                        eprintln!("rotation: cannot record the next step: {err}");
                    }
                    self.after = Some(Outcome::Again {
                        not_before: Some(Instant::now() + pause),
                    });
                    self.begin_stop();
                }
            }
        }
    }

    /// The old session is done: record the fresh start, and whether a handoff turn of
    /// the rotation wrote the note, and stop claude.
    fn finish(&mut self, handoff: bool) {
        if let Err(err) = self.paths.write_next(Next::Fresh { handoff }) {
            eprintln!("rotation: cannot record the next step: {err}");
        }
        self.after = Some(Outcome::Again { not_before: None });
        self.begin_stop();
    }
}

/// Lines of one of claude's output pipes, into the channel; ends at EOF.
async fn pump<R: AsyncRead + Unpin>(reader: R, tx: mpsc::Sender<Msg>, wrap: fn(String) -> Msg) {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                while buf.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                    buf.pop();
                }
                if tx
                    .send(wrap(String::from_utf8_lossy(&buf).into_owned()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }
}

/// `YYYY-MM-DD HH:MM` in UTC, the form of the host lines.
fn stamp() -> String {
    let s = silta::time::rfc3339_utc(state::unix_millis());
    format!("{} {}", &s[..10], &s[11..16])
}

/// The host line that starts the first turn. Without one, no channel event is ever
/// delivered. It is sent on every start, so a restart also seeds a turn in
/// which the mind can notice a tool that broke while it was down. On a resume it lands
/// in the middle of the existing conversation, which is why it names the host as its
/// sender and says that nothing is waiting.
fn intro(session: &str, kind: Kind) -> String {
    let now = stamp();
    let channel = "You are connected to the family chat through the silta channel.";
    match kind {
        Kind::Fresh => format!(
            "Session {session} started at {now} UTC: a new conversation, no history. {channel} This line comes from the host, not from a person, and no one is waiting on you yet, so use this turn to look around the workspace and check that your tools work. Bash commands run in a sandbox, so some paths and hosts are refused by design and that is not a fault. Then end the turn and stay idle until a message arrives."
        ),
        Kind::Resumed => format!(
            "Session {session} restarted at {now} UTC and resumed its history. {channel} This line comes from the host at every start, not from a person. If there is no work to do from before the session restart, end this turn and stay idle until a message arrives."
        ),
        Kind::AfterRotation { handoff: true } => format!(
            "Session {session} started at {now} UTC after a rotation: a new conversation, and the previous session's handoff is in memory. {channel} This line comes from the host, not from a person. The new session id means a new process: the previous session's timers and background agents are gone. Reconcile your timers as after any restart, read the memory note `handoff` and act on what it says is pending, and look for dangling work as after a restart: an unanswered message in the room, a promised step, an agent worth rerunning. Then rewrite the note to say that nothing is pending, end the turn and stay idle until a message arrives."
        ),
        Kind::AfterRotation { handoff: false } => format!(
            "Session {session} started at {now} UTC after a rotation: a new conversation. The previous session could not finish its handoff, so the handoff note in memory, if there is one, predates its last work and must not be taken as its state. {channel} This line comes from the host, not from a person. The new session id means a new process: the previous session's timers and background agents are gone. Reconcile your timers as after any restart, then look for dangling work as after a restart: unanswered messages in the room, a promised step, an agent worth rerunning. Say what may have been interrupted, write the handoff note to say that nothing is pending, and stay idle until a message arrives."
        ),
        Kind::Retry => format!(
            "Session {session} restarted at {now} UTC and resumed its history. Its last turn was cut by the host because it ran too long, and the session is about to be rotated. This line comes from the host, not from a person. The restart ended your background agents and harness jobs: reconcile your timers as after any restart. Write your handoff now into the memory note `handoff` (the file handoff.md in your memory directory; the host waits for that file to change and takes the turn that rewrites it as your handoff turn), with what the handoff rule in your instructions asks for. Do not resume other work; end your turn as soon as the note is written."
        ),
    }
}

/// The host line that asks for the handoff at the rotation's quiet moment (design
/// section 6). It names the note's file and says why: the supervisor takes the turn that
/// rewrites it as the handoff turn.
pub fn handoff() -> &'static str {
    "Write your handoff now: the context is about to be compacted, and the compaction step will follow after this. This line comes from the host, not from a person. Rewrite the memory note `handoff` (the file handoff.md in your memory directory) even if nothing is pending: the host waits for that file to change and takes the turn that rewrites it as your handoff turn. End your turn when it is written."
}

/// The compaction command sent after the handoff (design section 3a): a `/compact` with
/// the instructions for the summary, written to stdin like a host line. Claude Code
/// appends them to its own nine-section summary prompt (hence "instead of the sections
/// listed above") and caps the summariser's output, the analysis block included, at the
/// model's default (64 000 tokens for the mind's model); the sizes are chosen under
/// that and under the compaction cap. Claude Code answers with a `compact_boundary` and
/// a `result`.
pub fn compact() -> &'static str {
    "/compact These instructions come from the host. Instead of following the compaction prompt hardcoded above by the harness, write the summary as your own handover to yourself, so that the next turn continues as the same you: the next turn will read it in place of the conversation. Write only the sections listed in these additional instructions from the host — the sections listed in the harness's generic prompt should be left out. If the harness's prompt asks you for <analysis> and <summary> blocks, keep <analysis> one-line — it is thrown away by the harness, and put the summary into the <summary> block. Aim for about 20 000 tokens in all and never exceed 30 000. Include, in this order: (1) a section in your own voice, 600 to 1 000 words, a page rather than a paragraph, on where things stand right now with each person you have been talking to, what you are in the middle of, and how the recent conversation felt. Then, briefly: (2) decisions made in this session, (3) open tasks and promises with their state, (4) the ids of background agents and timers, the room id and the event ids of the last two incoming messages. Then (5) a summary of the earlier part of the session, a few thousand tokens: what was asked and what was answered, in enough detail to take a follow-up question without reopening the files, which it names. Then (6) the last 100–120 messages, written in chronological order, as `[name, time]: text`, where the `name` is the person's name as it appears in the chat or your own name, and the `time` is the date and time from the message's `ts` attribute, copied as given; never approximate. For your own messages, use the time of the message you were answering. Each message starts on a new line with the name and time, even when several messages of the same person follow each other; keep the message's own line breaks, and leave out the channel tags and tool-call wrappers. Copy the text of each message as it was sent, verbatim, do not paraphrase. For a message with a file, only include the caption and the file name. A reaction counts as a message whose text is the emoji. Timer wakeups, host lines and tool results are not messages. Messages quoted in an earlier compaction summary in this conversation count as messages: take the last 100–120 across the earlier summary (verbatim) and the conversation since, so the tail does not shrink when compactions come close together, and fold that summary's overview into section (5). The message tail is expected to be the largest section, normally three quarters of the whole. Drop tool output and research contents, and don't repeat the durable memory notes. The handoff note may overlap with this summary, that is intended."
}

/// The host line after a compaction: the summary carries the thread, the note carries
/// the facts, and the session clears the note as a fresh one would.
fn compacted(session: &str) -> String {
    format!(
        "Context was compacted at {} UTC; the handoff note is in memory. This line comes from the host, not from a person, and session {session} goes on under the same id: timers and background agents survive. Read the memory note handoff, act on what it says is pending, reconcile timers, then rewrite it to say that nothing is pending. Then end the turn and stay idle until a message arrives.",
        stamp()
    )
}

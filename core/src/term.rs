//! Where a CLI command's output goes: this terminal, or, when the command
//! runs in the user's running RemoteSync for a CLI elsewhere (see
//! [`run_in_session`]), back to that CLI over the control socket. The
//! command's code is the same either way: it prints with `outln!`, `errln!`
//! and `errp!`, resolves paths with [`absolute`], and stops when [`gone`].

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

/// stdout or stderr.
#[derive(Debug, Clone, Copy)]
pub enum Stream {
    Out,
    Err,
}

/// What a CLI hears from the session running its command, one JSON line
/// each.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CliLine {
    Out(String),
    Err(String),
    Exit(i32),
}

/// Delivers text to the CLI; false once it's gone.
type Sender = Box<dyn Fn(Stream, &str) -> bool + Send + Sync>;

/// A CLI elsewhere, whose command runs here.
pub struct Caller {
    send: Sender,
    cwd: PathBuf,
    gone: AtomicBool,
}

impl Caller {
    /// `send` delivers text to the CLI; false once it's gone.
    pub fn new(
        cwd: PathBuf,
        send: impl Fn(Stream, &str) -> bool + Send + Sync + 'static,
    ) -> Caller {
        Caller {
            send: Box::new(send),
            cwd,
            gone: AtomicBool::new(false),
        }
    }
}

tokio::task_local! {
    static CALLER: Arc<Caller>;
}

/// Runs `fut` for `caller`: its output goes there.
pub async fn scope<F: std::future::Future>(caller: Arc<Caller>, fut: F) -> F::Output {
    CALLER.scope(caller, fut).await
}

fn caller() -> Option<Arc<Caller>> {
    CALLER.try_with(|c| c.clone()).ok()
}

pub fn write(stream: Stream, text: &str) {
    match caller() {
        Some(c) => {
            if !(c.send)(stream, text) {
                c.gone.store(true, Ordering::Relaxed);
            }
        }
        None => match stream {
            Stream::Out => {
                let mut o = std::io::stdout().lock();
                let _ = o.write_all(text.as_bytes());
                let _ = o.flush();
            }
            Stream::Err => {
                let mut e = std::io::stderr().lock();
                let _ = e.write_all(text.as_bytes());
                let _ = e.flush();
            }
        },
    }
}

/// The CLI the command runs for went away (its user pressed Ctrl+C).
pub fn gone() -> bool {
    caller().is_some_and(|c| c.gone.load(Ordering::Relaxed))
}

/// Whether the command runs for a CLI elsewhere.
pub fn remote() -> bool {
    caller().is_some()
}

/// `p` as an absolute path, from the CLI's working directory.
pub fn absolute(p: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    match caller() {
        Some(c) if p.as_ref().is_relative() => Ok(c.cwd.join(p)),
        _ => std::path::absolute(p),
    }
}

macro_rules! outln {
    () => { $crate::term::write($crate::term::Stream::Out, "\n") };
    ($($a:tt)*) => { $crate::term::write($crate::term::Stream::Out, &format!("{}\n", format_args!($($a)*))) };
}
macro_rules! errln {
    () => { $crate::term::write($crate::term::Stream::Err, "\n") };
    ($($a:tt)*) => { $crate::term::write($crate::term::Stream::Err, &format!("{}\n", format_args!($($a)*))) };
}
macro_rules! errp {
    ($($a:tt)*) => { $crate::term::write($crate::term::Stream::Err, &format!($($a)*)) };
}
pub(crate) use {errln, errp, outln};

/// The invocation to run, when it isn't this process's own arguments (`rss`
/// runs `remotesync` commands it made).
pub(crate) static ARGS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Runs this CLI invocation in the user's running RemoteSync (the app or
/// the daemon), which has the live connections: its exit code, or `None`
/// if there's none to run it (or it can't: an older version), to run it
/// here instead. `stdin_text`, when given, is what this process read from
/// its standard input, and takes the place of the last argument `-`.
pub fn run_in_session(home: &Path, stdin_text: Option<String>) -> Option<i32> {
    let mut args: Vec<String> = match ARGS.get() {
        Some(a) => a.clone(),
        None => std::env::args_os()
            .map(|a| a.into_string().ok())
            .collect::<Option<_>>()?,
    };
    if let Some(text) = stdin_text
        && let Some(dash) = args.iter_mut().rev().find(|a| *a == "-")
    {
        *dash = text;
    }
    let cwd = std::env::current_dir().ok()?;
    let r = in_session(home, args, cwd, |line| match line {
        CliLine::Out(t) => {
            let mut o = std::io::stdout().lock();
            let _ = o.write_all(t.as_bytes());
            let _ = o.flush();
        }
        CliLine::Err(t) => {
            let mut e = std::io::stderr().lock();
            let _ = e.write_all(t.as_bytes());
            let _ = e.flush();
        }
        CliLine::Exit(_) => {}
    });
    if r == Some(-1) {
        eprintln!("\nerror: RemoteSync stopped before the command ended");
        return Some(1);
    }
    r
}

/// Runs the CLI invocation `args` (typed in `cwd`) in the running
/// RemoteSync of `home`, handing each line of what it says to `each`: the
/// exit code (-1: it stopped midway), or `None` if it can't be run there.
pub fn in_session(
    home: &Path,
    args: Vec<String>,
    cwd: PathBuf,
    mut each: impl FnMut(CliLine),
) -> Option<i32> {
    let mut conn = crate::ipc::connect(home)?;
    let proofs = crate::proof::make(&crate::proof::from_args(&args, &cwd));
    let req = crate::ipc::IpcRequest::Cli { args, cwd, proofs };
    let mut line = serde_json::to_string(&req).ok()?;
    line.push('\n');
    conn.write_all(line.as_bytes()).ok()?;
    conn.flush().ok()?;
    let mut reader = BufReader::new(&conn);
    let mut l = String::new();
    let mut first = true;
    loop {
        l.clear();
        match reader.read_line(&mut l) {
            Ok(0) | Err(_) if first => return None,
            Ok(0) | Err(_) => return Some(-1),
            Ok(_) => {}
        }
        // An older RemoteSync answers with an error of its own.
        let Ok(msg) = serde_json::from_str::<CliLine>(&l) else {
            return if first { None } else { Some(-1) };
        };
        first = false;
        if let CliLine::Exit(code) = msg {
            return Some(code);
        }
        each(msg);
    }
}

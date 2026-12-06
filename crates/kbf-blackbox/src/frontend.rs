//! The `kbf frontend` under test, as a child process: started with the flags a case gives it,
//! its start line and everything it says on stderr kept, asked over its operator API whether it
//! is ready, stopped with SIGTERM, and watched until it exits. The child is killed if the case
//! ends with it still running, so a failed case never leaves it behind.

use std::net::SocketAddr;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};

use crate::fail::{Ctx as _, Fail, Outcome};
use crate::http::Answer;
use crate::wait::{LONG, PROMPT, until};

/// What the child has said: its start line (the first line of its stdout), and its stderr.
#[derive(Debug, Default)]
struct Said {
    line: Option<String>,
    /// Whether its stdout has ended: after that, no start line comes.
    out_ended: bool,
    stderr: String,
}

/// A running `kbf frontend`.
#[derive(Debug)]
pub struct Frontend {
    child: tokio::process::Child,
    said: Arc<Mutex<Said>>,
    token: String,
}

/// The addresses the start line names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listening {
    /// The REAPI listener (`reapi=`).
    pub reapi: SocketAddr,
    /// The operator API (`api=`).
    pub api: SocketAddr,
}

impl Frontend {
    /// Starts `kbf <args>`; `token` is the operator API's bearer token the flags give it. It
    /// returns at once: [`Frontend::started`] waits for the start line.
    ///
    /// # Errors
    /// The program could not be started.
    pub fn spawn(kbf: &Path, args: &[String], token: &str) -> Outcome<Self> {
        let mut child = tokio::process::Command::new(kbf)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .ctx(&format!("start {}", kbf.display()))?;
        let said = Arc::new(Mutex::new(Said::default()));
        let stdout = child.stdout.take().ctx("the child's stdout")?;
        let stderr = child.stderr.take().ctx("the child's stderr")?;
        tokio::spawn(keep(stdout, Arc::clone(&said), |said, line| match line {
            Some(line) => said.line = said.line.take().or(Some(line)),
            None => said.out_ended = true,
        }));
        tokio::spawn(keep(stderr, Arc::clone(&said), |said, line| {
            said.stderr.extend(line.map(|line| line + "\n"));
        }));
        Ok(Self {
            child,
            said,
            token: token.to_owned(),
        })
    }

    /// Everything the child has said on stderr so far.
    #[must_use]
    pub fn stderr(&self) -> String {
        self.lock().stderr.clone()
    }

    /// Waits for the start line, and gives the addresses it names.
    ///
    /// # Errors
    /// The child exited first, or printed no start line within the hang guard, or a line that
    /// names no address.
    pub async fn started(&mut self) -> Outcome<Listening> {
        let line = until(LONG, "the frontend's start line", async || {
            let (line, ended) = {
                let said = self.lock();
                (said.line.clone(), said.out_ended)
            };
            // Once its stdout has ended (and only then, so a line printed just before an exit is
            // still read), a child that has exited has no start line to come.
            if line.is_none() && ended {
                self.running("before its start line")?;
            }
            Ok(line)
        })
        .await?;
        Ok(Listening {
            reapi: address(&line, "reapi=")?,
            api: address(&line, "api=")?,
        })
    }

    /// Waits until `GET /readyz` answers 200.
    ///
    /// # Errors
    /// The child exited first, or was not ready within the hang guard.
    pub async fn ready(&mut self, api: SocketAddr) -> Outcome {
        until(LONG, "/readyz answering 200", async || {
            self.running("before it was ready")?;
            let answer = self.try_get(api, "/readyz").await;
            Ok(answer.is_some_and(|a| a.status == 200).then_some(()))
        })
        .await
    }

    /// `GET path` of the operator API at `api`, with its token; `None` when unanswered.
    pub async fn try_get(&self, api: SocketAddr, path: &str) -> Option<Answer> {
        let bearer = format!("Bearer {}", self.token);
        crate::http::try_call(api, "GET", path, &[("authorization", &bearer)]).await
    }

    /// `GET path` of the operator API, asked again while a drain hands the API over and a
    /// connection is closed unanswered.
    ///
    /// # Errors
    /// No answer within the hang guard.
    pub async fn get(&self, api: SocketAddr, path: &str) -> Outcome<Answer> {
        until(PROMPT, &format!("an answer to GET {path}"), async || {
            Ok(self.try_get(api, path).await)
        })
        .await
    }

    /// Sends SIGTERM: the first starts the drain, a second ends it.
    ///
    /// # Errors
    /// The child has no process id (it was reaped) or the signal could not be sent.
    pub fn terminate(&self) -> Outcome {
        let pid = self
            .child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
            .ctx("the frontend's process id")?;
        kill_process(pid, Signal::TERM).ctx("SIGTERM to the frontend")
    }

    /// `None` while the child runs, its exit status once it has exited.
    ///
    /// # Errors
    /// Its status could not be read.
    pub fn exit(&mut self) -> Outcome<Option<ExitStatus>> {
        self.child.try_wait().ctx("the frontend's status")
    }

    /// Waits for the child to exit, within `guard`, and gives its status.
    ///
    /// # Errors
    /// Still running once `guard` has passed.
    pub async fn exited(&mut self, guard: Duration) -> Outcome<ExitStatus> {
        until(guard, "the frontend's exit", async || self.exit()).await
    }

    /// Fails, quoting the end of stderr, if the child has exited: `when` says at what point.
    ///
    /// # Errors
    /// `the frontend exited (<status>) <when>: <the end of stderr>`.
    pub fn running(&mut self, when: &str) -> Outcome {
        match self.exit()? {
            None => Ok(()),
            Some(status) => Err(Fail::new(format!(
                "the frontend exited ({status}) {when}: {}",
                crate::seaweed::tail(&self.stderr())
            ))),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Said> {
        self.said.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Reads `from` line by line until it ends, handing each line to `put` with what was said, and
/// `None` once it has ended (or broken off).
async fn keep(
    from: impl AsyncRead + Unpin,
    said: Arc<Mutex<Said>>,
    put: impl Fn(&mut Said, Option<String>),
) {
    let mut lines = BufReader::new(from).lines();
    loop {
        let line = lines.next_line().await.ok().flatten();
        let ended = line.is_none();
        put(
            &mut said.lock().unwrap_or_else(PoisonError::into_inner),
            line,
        );
        if ended {
            return;
        }
    }
}

/// The address `key` names in the start line `line` (`reapi=127.0.0.1:4100`).
///
/// # Errors
/// The line names no such address.
pub fn address(line: &str, key: &str) -> Outcome<SocketAddr> {
    line.split_whitespace()
        .find_map(|w| w.strip_prefix(key))
        .and_then(|a| a.parse().ok())
        .ctx(&format!("no address {key} in the start line {line:?}"))
}

#[cfg(test)]
#[path = "frontend_tests.rs"]
mod tests;

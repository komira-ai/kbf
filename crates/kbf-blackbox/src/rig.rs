//! What a case runs the frontend over: the stand-ins of every other component, made fresh for
//! the case. An object store behind the fault proxy, a job service with one Linux host, a
//! database of its own on the Postgres server brought to the binary's own schema by its
//! `kbf boot-check` (the step a deploy runs before the frontend starts), the base tree of the
//! binary's commit, and the secrets and settings file the flags name. [`Rig::start`] starts a frontend over them with the
//! flags a farm gives one (an executor on the job service, the packs in the store) and waits
//! until it is ready.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use js_proto::v1::{ExecMode, Shape};
use kbf_job_client::fake::{FakeJobServer, Machine, TOKEN};

use crate::bundle::Tree;
use crate::fail::{Ctx as _, Outcome, check};
use crate::frontend::{Frontend, Listening};
use crate::postgres::{Database, Server};
use crate::proxy::{Proxy, is_pack};
use crate::reapi::Client;
use crate::store::{BUCKET, Store};
use crate::wait::{PROMPT, until};

/// The operator API's bearer token.
const TOKEN_API: &str = "kbf-blackbox-token-0123456789abcdef0123456789";

/// Digest-pinned images, as the executor's flags want them; no job runs them.
const BASE_IMAGE: &str = "docker://registry.test/app@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const KBF_IMAGE: &str =
    "registry.test/kbf@sha256:fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

/// The one host of the job service.
pub const HOST: &str = "host-1";

/// What every case is given: the binary under test, its commit, the Postgres server, the
/// SeaweedFS program (when the driver has one), and the directory cases make theirs in.
#[derive(Debug, Clone)]
pub struct Setup {
    pub kbf: PathBuf,
    pub commit: String,
    pub postgres: Server,
    pub weed: Option<PathBuf>,
    pub scratch: PathBuf,
}

/// A case's stand-ins.
pub struct Rig {
    pub dir: PathBuf,
    pub proxy: Proxy,
    pub jobs: FakeJobServer,
    pub tree: Tree,
    // Held for the case: the frontends it starts use them until they are dropped.
    pub store: Store,
    _database: Database,
    kbf: PathBuf,
    flags: Vec<String>,
}

/// A frontend that is up and ready, and a REAPI client of it.
#[derive(Debug)]
pub struct Running {
    pub frontend: Frontend,
    pub at: Listening,
    pub client: Client,
}

impl Running {
    /// `GET path` of its operator API.
    ///
    /// # Errors
    /// No answer within the hang guard.
    pub async fn get(&self, path: &str) -> Outcome<crate::http::Answer> {
        self.frontend.get(self.at.api, path).await
    }
}

/// A Linux host of 16 cores and 64 GiB that runs containers.
#[must_use]
pub fn machine() -> Machine {
    Machine {
        shape: Shape {
            cpu_millis: 16_000,
            memory_bytes: 64 << 30,
            gpus: 0,
            gpu_class: String::new(),
            disk_bytes: Some(1 << 40),
        },
        os: "linux".to_owned(),
        arch: "x86_64".to_owned(),
        exec: ExecMode::Container,
        xcodes: Vec::new(),
    }
}

/// Writes `text` to `path`, mode 0600, and gives the path as a flag value.
fn secret(path: &Path, text: &str) -> Outcome<String> {
    std::fs::write(path, text).ctx(&format!("write {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .ctx(&format!("chmod {}", path.display()))?;
    Ok(path.display().to_string())
}

/// Brings the database at `url` to the schema of the `kbf` at `kbf`, as a deploy does before
/// the frontend starts: `kbf boot-check --mode=frontend` over an `installer.toml` in `dir` that
/// names the database. A frontend refuses a database with no schema.
///
/// # Errors
/// The check could not be run, or did not pass: its exit status and what it said.
pub async fn schema(kbf: &Path, dir: &Path, url: &str) -> Outcome {
    let config = dir.join("installer.toml");
    // A JSON string is a TOML basic string.
    let quoted = serde_json::to_string(url).ctx("the database URL as a string")?;
    std::fs::write(&config, format!("database = {quoted}\n"))
        .ctx(&format!("write {}", config.display()))?;
    let out = tokio::process::Command::new(kbf)
        .arg("boot-check")
        .arg("--mode=frontend")
        .arg(format!("--installer-config={}", config.display()))
        .stdin(Stdio::null())
        .output()
        .await
        .ctx(&format!("run {} boot-check", kbf.display()))?;
    check(
        out.status.success(),
        format!(
            "kbf boot-check ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    )
}

impl Rig {
    /// The stand-ins of the case `case` over `store`, with a base tree of `files` further files.
    ///
    /// # Errors
    /// A stand-in could not be made.
    pub async fn new(setup: &Setup, case: &str, store: Store, files: usize) -> Outcome<Self> {
        let dir = setup.scratch.join(case);
        std::fs::create_dir_all(&dir).ctx("the case's directory")?;
        let tree = crate::bundle::write(&dir.join("base-tree"), &setup.commit, files)?;
        let name = format!(
            "kbf_blackbox_{}_{}",
            case.replace('-', "_"),
            std::process::id()
        );
        let database = setup.postgres.database(&name)?;
        schema(&setup.kbf, &dir, database.url()).await?;
        let proxy = Proxy::start(store.addr()).await?;
        let jobs = FakeJobServer::start().await.ctx("the job service")?;
        jobs.add_host(HOST, machine());
        let flags = vec![
            "frontend".to_owned(),
            "--listen=127.0.0.1:0".to_owned(),
            "--worker-listen=127.0.0.1:0".to_owned(),
            "--api-listen=127.0.0.1:0".to_owned(),
            format!(
                "--api-token-file={}",
                secret(&dir.join("api-token"), TOKEN_API)?
            ),
            // No load balancer is in front of this frontend.
            "--drain-lb-wait=0".to_owned(),
            format!("--state-store={}", database.url()),
            "--pack-index".to_owned(),
            format!("--pack-store-endpoint={}", proxy.endpoint()),
            format!("--pack-store-bucket={BUCKET}"),
            format!(
                "--pack-store-credentials-file={}",
                secret(
                    &dir.join("pack-keys.json"),
                    r#"{"access_key_id": "k", "secret_access_key": "s"}"#
                )?
            ),
            format!(
                "--task-secret-file={}",
                secret(&dir.join("task-secret"), &"s".repeat(40))?
            ),
            "--task-out-root=/mnt/ts/put".to_owned(),
            "--executor=js-agent".to_owned(),
            format!("--executor-job-url={}", jobs.origin()),
            format!(
                "--executor-job-token-file={}",
                secret(&dir.join("job-token"), TOKEN)?
            ),
            "--executor-frontend-id=front-1".to_owned(),
            format!("--executor-base-image={BASE_IMAGE}"),
            format!("--executor-kbf-image={KBF_IMAGE}"),
            format!("--executor-base-tree={}", dir.join("base-tree").display()),
            "--executor-base-tree-url=".to_owned(),
            format!("--config={}", secret(&dir.join("kbf.toml"), "")?),
        ];
        Ok(Self {
            dir,
            proxy,
            jobs,
            tree,
            store,
            _database: database,
            kbf: setup.kbf.clone(),
            flags,
        })
    }

    /// Starts a frontend over the stand-ins with the flags of every case and `more`; it returns
    /// at once.
    ///
    /// # Errors
    /// The program could not be started.
    pub fn spawn(&self, more: &[&str]) -> Outcome<Frontend> {
        let mut args = self.flags.clone();
        args.extend(more.iter().map(|m| (*m).to_owned()));
        Frontend::spawn(&self.kbf, &args, TOKEN_API)
    }

    /// [`Rig::spawn`], then waits until it is ready and connects a client.
    ///
    /// # Errors
    /// It exited, or was not ready within the hang guard.
    pub async fn start(&self, more: &[&str]) -> Outcome<Running> {
        let mut frontend = self.spawn(more)?;
        let at = frontend.started().await?;
        frontend.ready(at.api).await?;
        let client = Client::connect(at.reapi).await?;
        Ok(Running {
            frontend,
            at,
            client,
        })
    }

    /// The packs the frontend has written so far, each once, in the order written.
    #[must_use]
    pub fn packs(&self) -> Vec<String> {
        let mut packs: Vec<String> = self
            .proxy
            .seen()
            .into_iter()
            .filter(|seen| seen.method == "PUT" && is_pack(&seen.key))
            .map(|seen| seen.key)
            .collect();
        let mut once = std::collections::BTreeSet::new();
        packs.retain(|key| once.insert(key.clone()));
        packs
    }

    /// The id of the `n`th job (from 0) the executor submitted, once it has.
    ///
    /// # Errors
    /// No such job within the hang guard.
    pub async fn job(&self, n: usize) -> Outcome<String> {
        until(PROMPT, &format!("job {n} submitted"), async || {
            Ok(self.jobs.jobs().get(n).map(|j| j.id.clone()))
        })
        .await
    }
}

#[cfg(test)]
#[path = "rig_tests.rs"]
mod tests;

//! A SeaweedFS server for the cases about large objects: the store the farm's frontends write
//! through, a third-party program, run here as `weed server` with its master, volume, filer and
//! S3 front on loopback ports of their own, and its data below the case's directory.
//!
//! The driver is handed SeaweedFS's release archive (`linux_amd64.tar.gz`, which holds the one
//! program `weed`) and unpacks the program before the cases run ([`unpack`]).
//!
//! [`stand_in_main`] is a stand-in for `weed server` for this crate's own tests, which have no
//! SeaweedFS: it takes the same flags and serves S3 on the port `-s3.port` names, with the S3
//! service of this process behind a proxy that passes every call on. That service keeps a PUT
//! whose body ends short, as SeaweedFS 4.54 does.

use std::fs::File;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};

use kbf_objstore::s3::fake::FakeS3;

use crate::fail::{Ctx as _, Fail, Outcome};
use crate::proxy::Proxy;
use crate::wait::{LONG, until};

/// The program's name in the release archive.
const PROGRAM: &str = "weed";

/// The ports `weed server` takes: each server's HTTP and gRPC port.
const PORTS: [&str; 8] = [
    "master.port",
    "master.port.grpc",
    "volume.port",
    "volume.port.grpc",
    "filer.port",
    "filer.port.grpc",
    "s3.port",
    "s3.port.grpc",
];

/// A running SeaweedFS server; stopped when dropped.
#[derive(Debug)]
pub struct Seaweed {
    _child: tokio::process::Child,
    s3: SocketAddr,
}

impl Seaweed {
    /// Starts `weed server` (`weed`, the program) with its data and its output in `dir`, and
    /// waits until its S3 front has made the bucket `bucket`.
    ///
    /// # Errors
    /// The program could not be started, exited, or its S3 front never made the bucket.
    pub async fn start(weed: &Path, dir: &Path, bucket: &str) -> Outcome<Self> {
        let data = dir.join("data");
        std::fs::create_dir_all(&data).ctx("SeaweedFS's data directory")?;
        let ports = free_ports().await?;
        let mut args = vec![
            "server".to_owned(),
            format!("-dir={}", data.display()),
            "-ip=127.0.0.1".to_owned(),
            "-ip.bind=127.0.0.1".to_owned(),
            "-filer".to_owned(),
            "-s3".to_owned(),
            "-master.volumeSizeLimitMB=1024".to_owned(),
        ];
        for (flag, port) in PORTS.iter().zip(&ports) {
            args.push(format!("-{flag}={port}"));
        }
        let out = File::create(dir.join("weed.out")).ctx("SeaweedFS's output file")?;
        let err = File::create(dir.join("weed.err")).ctx("SeaweedFS's error file")?;
        let mut child = tokio::process::Command::new(weed)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .kill_on_drop(true)
            .spawn()
            .ctx(&format!("start {}", weed.display()))?;
        let s3 = SocketAddr::from(([127, 0, 0, 1], ports[6]));
        let path = format!("/{bucket}");
        until(LONG, "SeaweedFS making the bucket", async || {
            if let Some(status) = child.try_wait().ctx("SeaweedFS's status")? {
                let said = std::fs::read_to_string(dir.join("weed.err")).unwrap_or_default();
                return Err(Fail::new(format!(
                    "SeaweedFS exited ({status}) before it answered S3: {}",
                    tail(&said)
                )));
            }
            let made = crate::http::try_call(s3, "PUT", &path, &[]).await;
            Ok(made.is_some_and(|a| a.status == 200).then_some(()))
        })
        .await?;
        Ok(Self { _child: child, s3 })
    }

    /// The address of its S3 front.
    #[must_use]
    pub fn s3(&self) -> SocketAddr {
        self.s3
    }
}

/// The last lines of a program's output, for a failure that quotes it.
pub(crate) fn tail(said: &str) -> String {
    let lines: Vec<&str> = said.lines().collect();
    lines[lines.len().saturating_sub(5)..].join(" | ")
}

/// As many free loopback ports as `weed server` takes, each bound and let go at once.
async fn free_ports() -> Outcome<Vec<u16>> {
    let mut held = Vec::new();
    for _ in PORTS {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .ctx("a free loopback port")?;
        held.push(listener);
    }
    held.iter()
        .map(|l| l.local_addr().map(|a| a.port()).ctx("a port's address"))
        .collect()
}

/// Unpacks the program `weed` from the release archive `archive` (a gzipped tar) into `dir`, and
/// gives its path.
///
/// # Errors
/// The archive cannot be read, or holds no `weed`.
pub fn unpack(archive: &Path, dir: &Path) -> Outcome<PathBuf> {
    let file = File::open(archive).ctx(&format!("open {}", archive.display()))?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let into = dir.join(PROGRAM);
    for entry in tar.entries().ctx("read the SeaweedFS archive")? {
        let mut entry = entry.ctx("read the SeaweedFS archive")?;
        if entry.path().ctx("an entry's path")?.as_os_str() == PROGRAM {
            entry.unpack(&into).ctx("unpack weed")?;
            std::fs::set_permissions(&into, std::fs::Permissions::from_mode(0o755))
                .ctx("make weed runnable")?;
            return Ok(into);
        }
    }
    Err(Fail::new(format!(
        "{} holds no {PROGRAM}",
        archive.display()
    )))
}

/// The stand-in for `weed server` (module docs) with the command line `args`, serving until
/// `stop` is ready (the program: never, until it is killed). Exit 2 for a command line it cannot
/// serve.
pub fn stand_in_main(args: &[String], stop: impl Future<Output = ()>) -> ExitCode {
    let runtime = tokio::runtime::Runtime::new().ctx("a runtime");
    let served = runtime.and_then(|runtime| {
        runtime.block_on(async move {
            let _serving = stand_in(args).await?;
            stop.await;
            Ok::<(), Fail>(())
        })
    });
    let code = served.map_err(|why| eprintln!("weed stand-in: {why}"));
    code.map_or(ExitCode::from(2), |()| ExitCode::SUCCESS)
}

/// What the stand-in serves for the command line `args`: the S3 service of this process, which
/// keeps a cut body, behind a proxy on the port `-s3.port` names.
///
/// # Errors
/// No `-s3.port=<port>`, or the port could not be bound.
pub async fn stand_in(args: &[String]) -> Outcome<(FakeS3, Proxy)> {
    let port = args
        .iter()
        .find_map(|a| {
            a.strip_prefix("-s3.port=")
                .and_then(|p| p.parse::<u16>().ok())
        })
        .ctx("no -s3.port=<port>")?;
    let store = FakeS3::start().await;
    store.keep_cut_bodies();
    let upstream = store
        .endpoint()
        .trim_start_matches("http://")
        .parse()
        .ctx("the S3 service's address")?;
    let proxy = Proxy::bind(&format!("127.0.0.1:{port}"), upstream).await?;
    Ok((store, proxy))
}

#[cfg(test)]
#[path = "seaweed_tests.rs"]
mod tests;

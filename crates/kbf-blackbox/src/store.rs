//! The object store a case's frontend writes its packs and large objects to: an S3 service on
//! loopback in this process, or a SeaweedFS server (a real third-party store, `seaweed`). Either
//! is reached by the frontend through the fault proxy; the driver asks the store itself what it
//! holds, by a plain `HEAD`, never through the proxy or the frontend.

use std::net::SocketAddr;
use std::path::Path;

use kbf_objstore::s3::fake::FakeS3;

use crate::fail::{Ctx as _, Fail, Outcome};
use crate::seaweed::Seaweed;

/// The bucket every case's frontend writes to.
pub const BUCKET: &str = "kbf-blackbox";

/// What serves the store. Each is held, not read: the service lives as long as the store.
#[derive(Debug)]
#[allow(
    dead_code,
    reason = "the services are held so they live as long as the store, never read"
)]
enum Serving {
    /// The S3 service of this process.
    Fake(FakeS3),
    /// A SeaweedFS server, a child of this process.
    Seaweed(Box<Seaweed>),
}

/// An object store on loopback.
#[derive(Debug)]
pub struct Store {
    serving: Serving,
    addr: SocketAddr,
}

impl Store {
    /// The S3 service of this process. With `keep_cut`, it keeps a PUT whose body ends short as
    /// the bytes that came (with no checksum to refuse it), as SeaweedFS 4.54 does.
    ///
    /// # Errors
    /// Its address does not parse (never: it is `http://127.0.0.1:<port>`).
    pub async fn fake(keep_cut: bool) -> Outcome<Self> {
        let fake = FakeS3::start().await;
        if keep_cut {
            fake.keep_cut_bodies();
        }
        let addr = address(fake.endpoint())?;
        Ok(Self {
            serving: Serving::Fake(fake),
            addr,
        })
    }

    /// The SeaweedFS server `weed` starts in `dir`, with the bucket made.
    ///
    /// # Errors
    /// The server did not start, or did not answer S3.
    pub async fn seaweed(weed: &Path, dir: &Path) -> Outcome<Self> {
        let seaweed = Seaweed::start(weed, dir, BUCKET).await?;
        let addr = seaweed.s3();
        Ok(Self {
            serving: Serving::Seaweed(Box::new(seaweed)),
            addr,
        })
    }

    /// The store's S3 address.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// What serves it: `the fake S3 service` or `SeaweedFS`.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self.serving {
            Serving::Fake(_) => "the fake S3 service",
            Serving::Seaweed(_) => "SeaweedFS",
        }
    }

    /// The length of the object `key` the store holds, or `None` when it holds none.
    ///
    /// # Errors
    /// The store did not answer, or answered something other than the object or its absence.
    pub async fn length(&self, key: &str) -> Outcome<Option<u64>> {
        let path = format!("/{BUCKET}/{key}");
        let answer = crate::http::call(self.addr, "HEAD", &path, &[]).await?;
        match answer.status {
            200 => answer
                .length()
                .map(Some)
                .ctx(&format!("{} gave {key} with no length", self.name())),
            404 => Ok(None),
            other => Err(Fail::new(format!(
                "{} answered HEAD {key} with {other}",
                self.name()
            ))),
        }
    }
}

/// The address of an endpoint `http://<address>`.
fn address(endpoint: &str) -> Outcome<SocketAddr> {
    endpoint
        .trim_start_matches("http://")
        .parse()
        .ctx(&format!("the store's endpoint {endpoint}"))
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;

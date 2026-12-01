//! `--sidecar-warm-endpoint` and `--sidecar-warm-credentials-file`: the S3 fronts of the build
//! nodes' tierstores that the frontend asks for each L2 sidecar it writes, so that each node's
//! read cache holds the sidecar before a job's `Prepare` reads it
//! ([`kbf_front::action_tree::SidecarWarm`], whose module says what is asked and why).
//!
//! Both are off unless `--sidecar-warm-endpoint` is given, and it needs `--pack-store-endpoint`
//! (the sidecars are written to the packs' store) and the credentials file, which clap enforces.
//! The nodes front the packs' bucket, so the requests name `--pack-store-bucket` and are signed
//! for `--pack-store-region`. The key is a file of its own, as the nodes hold keys of their own: a
//! key that reads the bucket is enough, and the packs' key, which writes, need not be given to
//! them.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches};
use kbf_front::action_tree::SidecarWarm;
use kbf_objstore::Capabilities;
use kbf_objstore::s3::{Credentials, S3Config, S3ConfigError, S3Store};

use super::PackFlagError;
use crate::key_file::read_key_pair;

const ENDPOINT: &str = "sidecar_warm_endpoint";
const CREDENTIALS: &str = "sidecar_warm_credentials_file";

/// The id of `--pack-store-endpoint`, which the warm needs.
const PACK_ENDPOINT: &str = "pack_store_endpoint";

/// How long an ask waits to connect to a node: a node that does not answer in that time is
/// down or overloaded, and its job reads the store as it did without the warm.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long an ask waits for a node's answer: a node's GET of an object its cache does not hold
/// answers once the store has sent the byte.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The two flags.
pub(in crate::frontend) fn args() -> [Arg; 2] {
    [
        Arg::new(ENDPOINT)
            .long("sidecar-warm-endpoint")
            .value_name("URL")
            .value_parser(clap::value_parser!(String))
            .action(ArgAction::Append)
            .requires_all([PACK_ENDPOINT, CREDENTIALS])
            .help(
                "The S3 front of a build node's tierstore, as `http://host:port`, in front of \
                 `--pack-store-bucket`; give it once for each node (in kbf.toml, an array). \
                 Once the frontend has stored the L2 sidecar of a tree list (`cas/l2/<id>`), it \
                 asks each node for the sidecar's first byte, so the node's cache fills the \
                 whole sidecar from the store and a job's `Prepare` on that node reads it from \
                 the cache. Best effort: the asks run beside the tree's write, which never \
                 waits for them; a node with 32 asks in flight drops the next, and a node that \
                 fails or does not answer within 10 s fails nothing else. Each ask is counted \
                 in `kbf_l2_sidecar_warms_total`. An endpoint given twice is refused. Needs \
                 `--pack-store-endpoint` and `--sidecar-warm-credentials-file`. Left out, no \
                 node is asked",
            ),
        Arg::new(CREDENTIALS)
            .long("sidecar-warm-credentials-file")
            .value_name("PATH")
            .value_parser(clap::value_parser!(PathBuf))
            .requires(ENDPOINT)
            .help(
                "A file with a key pair the nodes of `--sidecar-warm-endpoint` take, as JSON \
                 `{\"access_key_id\": \"...\", \"secret_access_key\": \"...\"}`, readable by \
                 its owner alone (mode 0600 or 0400). Reading the bucket is all it needs",
            ),
    ]
}

/// What the warm flags say, when `--sidecar-warm-endpoint` is given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarmFlags {
    /// `--sidecar-warm-endpoint`, each time it is given, in order: at least one.
    pub endpoints: Vec<String>,
    /// `--sidecar-warm-credentials-file`.
    pub credentials_file: PathBuf,
}

/// The setting the flags in `m` make: `None` unless `--sidecar-warm-endpoint` is given.
pub(super) fn from_matches(m: &ArgMatches) -> Option<WarmFlags> {
    let endpoints: Vec<String> = m.get_many::<String>(ENDPOINT)?.cloned().collect();
    // clap makes the credentials come with the endpoint.
    Some(WarmFlags {
        endpoints,
        credentials_file: m
            .get_one::<PathBuf>(CREDENTIALS)
            .cloned()
            .unwrap_or_default(),
    })
}

impl WarmFlags {
    /// The warm of these nodes, each a store of `bucket` signed for `region`. Reads the
    /// credentials file and sends nothing.
    ///
    /// # Errors
    /// [`PackFlagError::WarmCredentials`] for a credentials file that cannot be used;
    /// [`PackFlagError::WarmEndpoint`] for an endpoint the store client does not take, or one
    /// given twice.
    pub fn warm(&self, bucket: &str, region: &str) -> Result<SidecarWarm, PackFlagError> {
        let credentials = read_key_pair(&self.credentials_file).map_err(|error| {
            PackFlagError::WarmCredentials {
                path: self.credentials_file.display().to_string(),
                why: error.to_string(),
            }
        })?;
        let mut nodes = Vec::with_capacity(self.endpoints.len());
        for (i, endpoint) in self.endpoints.iter().enumerate() {
            if self.endpoints[..i].contains(endpoint) {
                return Err(PackFlagError::WarmEndpoint(S3ConfigError::Endpoint {
                    endpoint: endpoint.clone(),
                    why: "given twice",
                }));
            }
            let store = node_store(endpoint, bucket, region, credentials.clone())
                .map_err(PackFlagError::WarmEndpoint)?;
            nodes.push((endpoint.clone(), store));
        }
        Ok(SidecarWarm::new(nodes))
    }
}

/// The store of `bucket` through the node's front at `endpoint`: read only, so it claims no
/// conditional put.
fn node_store(
    endpoint: &str,
    bucket: &str,
    region: &str,
    credentials: Credentials,
) -> Result<S3Store, S3ConfigError> {
    S3Store::new(S3Config {
        endpoint: endpoint.to_owned(),
        region: region.to_owned(),
        bucket: bucket.to_owned(),
        credentials,
        capabilities: Capabilities {
            conditional_put: false,
            object_lock: false,
        },
        connect_timeout: CONNECT_TIMEOUT,
        request_timeout: REQUEST_TIMEOUT,
        min_body_rate: None,
    })
}

#[cfg(test)]
#[path = "warm_tests.rs"]
mod tests;

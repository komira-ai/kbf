//! The base tree a case's frontend publishes at its start (`--executor-base-tree`): a bundle of
//! the tree of the binary's own commit for `linux-x86_64`, and the `SHA256SUMS` that lists it,
//! as a release ships them. The tree holds what the frontend asks of one (`etc/passwd` and the
//! task program under `.kbf-tools`) and `files` further files of their own bytes, so a case can
//! give the start as many objects to publish as it needs.

use std::path::Path;

use kbf_tree_bundle::{Dir, Facts, Node, Writer, file_name};
use sha2::Digest as _;

use crate::fail::{Ctx as _, Outcome};

/// The platform of the bundle.
const PLATFORM: &str = "linux-x86_64";

/// What the bundle holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    /// The root manifest's SHA-256 in hex, which the frontend publishes last.
    pub root: String,
    /// Every object once, by SHA-256 in hex, with its length: what the start publishes to
    /// `cas/l/<sha256>`.
    pub objects: Vec<(String, u64)>,
}

impl Tree {
    /// The key of the root's object in the store.
    #[must_use]
    pub fn root_key(&self) -> String {
        format!("cas/l/{}", self.root)
    }
}

/// Writes into `dir` the bundle of the tree of `commit` with `files` further files, and its
/// `SHA256SUMS`.
///
/// # Errors
/// The tree or the bundle could not be made, or a file not written.
pub fn write(dir: &Path, commit: &str, files: usize) -> Outcome<Tree> {
    let mut contents: Vec<Vec<u8>> = vec![
        b"root:x:0:0::/root:/bin/nologin\n".to_vec(),
        b"kbf-task".to_vec(),
    ];
    let mut etc = Dir::new();
    etc.insert("passwd", Node::file(&contents[0], false));
    let mut tools = Dir::new();
    tools.insert("kbf-task", Node::file(&contents[1], true));
    let mut objs = Dir::new();
    for i in 0..files {
        let bytes = format!("object {i} of the base tree\n").into_bytes();
        objs.insert(format!("{i:05}"), Node::file(&bytes, false));
        contents.push(bytes);
    }
    let mut root = Dir::new();
    root.insert("etc", Node::Dir(etc));
    root.insert(".kbf-tools", Node::Dir(tools));
    if files > 0 {
        root.insert("objs", Node::Dir(objs));
    }
    let built = root.build().ctx("the base tree")?;
    let facts = Facts {
        commit: commit.to_owned(),
        platform: PLATFORM.to_owned(),
        root: built.root.clone(),
        entries: built.entries,
        depth: u64::try_from(built.depth).unwrap_or(u64::MAX),
        normalised: Vec::new(),
    };
    let mut writer = Writer::new(Vec::new(), &facts).ctx("the bundle")?;
    let mut objects = Vec::new();
    for bytes in contents
        .iter()
        .chain(built.manifests.iter().map(|(_, m)| m))
    {
        let sha256 = writer.object(bytes).ctx("an object of the bundle")?;
        objects.push((sha256, bytes.len() as u64));
    }
    let bytes = writer.finish().ctx("the bundle")?;
    std::fs::create_dir_all(dir).ctx("the base tree's directory")?;
    let name = file_name(commit, PLATFORM);
    std::fs::write(dir.join(&name), &bytes).ctx("write the bundle")?;
    let sum = hex::encode(sha2::Sha256::digest(&bytes));
    std::fs::write(dir.join("SHA256SUMS"), format!("{sum}  {name}\n")).ctx("write the sums")?;
    Ok(Tree {
        root: built.root,
        objects,
    })
}

#[cfg(test)]
#[path = "bundle_tests.rs"]
mod tests;

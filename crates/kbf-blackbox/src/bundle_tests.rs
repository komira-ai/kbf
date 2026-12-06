use super::*;
use kbf_testkit::dir::TestDir;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

#[test]
fn the_bundle_holds_every_object_once_the_root_last() {
    let dir = TestDir::under(std::env::temp_dir(), "kbf-blackbox-bundle");
    let tree = write(dir.path(), COMMIT, 3).expect("written");
    // passwd, kbf-task, three files, and the manifests of the root, etc, .kbf-tools and objs.
    assert_eq!(tree.objects.len(), 9);
    assert_eq!(
        tree.objects.last().map(|(h, _)| h.clone()),
        Some(tree.root.clone())
    );
    assert_eq!(tree.root_key(), format!("cas/l/{}", tree.root));
    assert_eq!(tree.objects[0].1, 31, "passwd's length");
    let name = file_name(COMMIT, PLATFORM);
    let bytes = std::fs::read(dir.path().join(&name)).expect("the bundle");
    let sums = std::fs::read_to_string(dir.path().join("SHA256SUMS")).expect("the sums");
    assert_eq!(
        sums,
        format!("{}  {name}\n", hex::encode(sha2::Sha256::digest(&bytes)))
    );
    let mut items = 0;
    kbf_tree_bundle::read(bytes.as_slice(), |_| -> Result<(), ()> {
        items += 1;
        Ok(())
    })
    .expect("a bundle");
    assert_eq!(items, 10, "the facts and nine objects");
}

#[test]
fn a_tree_of_no_further_files_has_no_objs_directory() {
    let dir = TestDir::under(std::env::temp_dir(), "kbf-blackbox-bundle-small");
    let tree = write(dir.path(), COMMIT, 0).expect("written");
    // passwd, kbf-task, and the manifests of the root, etc and .kbf-tools.
    assert_eq!(tree.objects.len(), 5);
}

#[test]
fn a_bundle_that_cannot_be_written_is_refused() {
    let dir = TestDir::under(std::env::temp_dir(), "kbf-blackbox-bundle-refused");
    let file = dir.path().join("a-file");
    std::fs::write(&file, b"in the way").expect("written");
    let why = write(&file, COMMIT, 0)
        .expect_err("a file is no directory")
        .0;
    assert!(why.starts_with("the base tree's directory: "), "{why}");
}

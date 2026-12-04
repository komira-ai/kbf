use super::*;
use kbf_testkit::dir::TestDir;

/// A gzipped tar at `path` holding `entries` (name, bytes).
fn archive(path: &Path, entries: &[(&str, &[u8])]) {
    let file = File::create(path).expect("created");
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        file,
        flate2::Compression::fast(),
    ));
    for (name, bytes) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, name, *bytes)
            .expect("appended");
    }
    tar.into_inner()
        .expect("the tar")
        .finish()
        .expect("the gzip");
}

#[test]
fn the_program_is_unpacked_from_the_release_archive_and_made_runnable() {
    let dir = TestDir::under(std::env::temp_dir(), "kbf-blackbox-unpack");
    let path = dir.path().join("linux_amd64.tar.gz");
    archive(&path, &[("README", b"read me"), ("weed", b"the program")]);
    let weed = unpack(&path, dir.path()).expect("unpacked");
    assert_eq!(weed, dir.path().join("weed"));
    assert_eq!(std::fs::read(&weed).expect("read"), b"the program");
    let mode = std::fs::metadata(&weed)
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755);
}

#[test]
fn an_archive_without_the_program_or_none_at_all_is_refused() {
    let dir = TestDir::under(std::env::temp_dir(), "kbf-blackbox-unpack-refused");
    let path = dir.path().join("other.tar.gz");
    archive(&path, &[("README", b"read me")]);
    assert_eq!(
        unpack(&path, dir.path()),
        Err(Fail::new(format!("{} holds no weed", path.display())))
    );
    let missing = dir.path().join("missing.tar.gz");
    let why = unpack(&missing, dir.path()).expect_err("no archive").0;
    assert!(
        why.starts_with(&format!("open {}: ", missing.display())),
        "{why}"
    );
    let garbled = dir.path().join("garbled.tar.gz");
    std::fs::write(&garbled, b"not a gzip").expect("written");
    let why = unpack(&garbled, dir.path()).expect_err("not an archive").0;
    assert!(why.starts_with("read the SeaweedFS archive: "), "{why}");
}

#[test]
fn a_tail_is_the_last_lines_of_what_a_program_said() {
    assert_eq!(tail(""), "");
    assert_eq!(tail("a\nb"), "a | b");
    assert_eq!(tail("1\n2\n3\n4\n5\n6\n7"), "3 | 4 | 5 | 6 | 7");
}

#[tokio::test]
async fn the_ports_are_free_and_distinct() {
    let ports = free_ports().await.expect("ports");
    assert_eq!(ports.len(), PORTS.len());
    let distinct: std::collections::BTreeSet<u16> = ports.iter().copied().collect();
    assert_eq!(distinct.len(), ports.len());
}

#[tokio::test]
async fn a_program_that_exits_at_once_is_reported_with_what_it_said() {
    let dir = TestDir::under(std::env::temp_dir(), "kbf-blackbox-weed-exits");
    // The test binary itself: it takes none of `weed server`'s flags and exits saying so.
    let program = std::env::current_exe().expect("the test binary");
    let why = Seaweed::start(&program, dir.path(), "bucket")
        .await
        .expect_err("it exits")
        .0;
    assert!(why.starts_with("SeaweedFS exited (exit status: "), "{why}");
    let missing = dir.path().join("no-such-program");
    let why = Seaweed::start(&missing, dir.path(), "bucket")
        .await
        .expect_err("not there")
        .0;
    assert!(
        why.starts_with(&format!("start {}: ", missing.display())),
        "{why}"
    );
}

#[tokio::test]
async fn the_stand_in_serves_s3_on_the_port_it_is_given() {
    assert_eq!(
        stand_in(&["server".to_owned()]).await.map(|_| ()),
        Err(Fail::new("no -s3.port=<port>"))
    );
    let port = free_ports().await.expect("ports")[0];
    let args = vec!["server".to_owned(), format!("-s3.port={port}")];
    let (store, _proxy) = stand_in(&args).await.expect("serving");
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let made = crate::http::call(addr, "PUT", "/bucket", &[])
        .await
        .expect("answered");
    assert_eq!(made.status, 200);
    assert!(
        store
            .requests()
            .iter()
            .any(|r| r.starts_with("PUT /bucket"))
    );
    let taken = stand_in(&args).await.map(|_| ());
    assert!(
        taken
            .as_ref()
            .is_err_and(|f| f.0.starts_with("bind the fault proxy: ")),
        "{taken:?}"
    );
}

#[test]
fn the_stand_in_program_serves_until_it_is_stopped_and_refuses_a_command_line_without_a_port() {
    let refused = stand_in_main(&["weed".to_owned(), "server".to_owned()], async {});
    assert_eq!(format!("{refused:?}"), format!("{:?}", ExitCode::from(2)));
    let port = tokio::runtime::Runtime::new()
        .expect("a runtime")
        .block_on(free_ports())
        .expect("ports")[0];
    let args = ["weed".to_owned(), format!("-s3.port={port}")];
    let served = stand_in_main(&args, async {});
    assert_eq!(format!("{served:?}"), format!("{:?}", ExitCode::SUCCESS));
}

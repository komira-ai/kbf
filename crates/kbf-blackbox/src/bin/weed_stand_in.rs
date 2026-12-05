//! `kbf-blackbox-weed-stand-in`: a stand-in for SeaweedFS's `weed server` for this crate's own
//! tests, which have no SeaweedFS; forwards to the library (`kbf_blackbox::seaweed`).

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    kbf_blackbox::seaweed::stand_in_main(&args, std::future::pending())
}

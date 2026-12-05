//! `kbf-blackbox`: forwards to the library's driver (`kbf_blackbox::main`).

fn main() -> std::process::ExitCode {
    kbf_blackbox::main()
}

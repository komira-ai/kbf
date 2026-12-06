"""`blackbox_driver`: the driver of a `blackbox_test` (buildrules' rules/blackbox) of this crate.

The rule runs its driver as one program with one argument, the root the packages were put onto, and gives `--driver` one value: the
program, with no arguments of its own. So the driver and what it starts beside itself are copied into one directory, the driver's path in
it is the program, and what the driver is to run is a file there too:

- `kbf-blackbox`, the driver (src/driver.rs);
- `pg_run` and `postgres`, buildrules' Postgres fixture and the Postgres tree it starts: the driver, given no server, runs itself again
  under `pg_run`, which starts a private server for the run;
- `seaweedfs.tar.gz`, SeaweedFS's release archive, which the driver unpacks for the large-object cases;
- `cases`, the cases this driver runs, one a line.

`kbf_package`: the kbf package the tests run, the pin or a candidate file (BUCK says when each).
"""

def _impl(ctx):
    exes = {out.basename: out for out in ctx.attrs.bins[DefaultInfo].default_outputs}
    driver = exes.get("kbf-blackbox")
    if driver == None:
        fail("{}: {} has no binary kbf-blackbox (it has {})".format(ctx.label, ctx.attrs.bins.label, ", ".join(sorted(exes.keys()))))
    if not ctx.attrs.cases:
        fail("{}: a driver runs at least one case".format(ctx.label))
    cases = ctx.actions.write(ctx.label.name + "_cases.txt", "\n".join(ctx.attrs.cases) + "\n")
    bundle = ctx.actions.copied_dir(ctx.label.name, {
        "cases": cases,
        "kbf-blackbox": driver,
        "pg_run": ctx.attrs.pg_run[DefaultInfo].default_outputs[0],
        "postgres": ctx.attrs.postgres[DefaultInfo].default_outputs[0],
        "seaweedfs.tar.gz": ctx.attrs.seaweedfs[DefaultInfo].default_outputs[0],
    })
    return [
        DefaultInfo(default_output = bundle),
        RunInfo(args = cmd_args(bundle.project("kbf-blackbox"), hidden = bundle)),
    ]

blackbox_driver = rule(
    impl = _impl,
    attrs = {
        # The member's binaries (`cargo_package`'s `:bin`): `kbf-blackbox` among them.
        "bins": attrs.dep(),
        # The cases the driver runs (src/cases/mod.rs, `ALL`).
        "cases": attrs.list(attrs.string()),
        "pg_run": attrs.dep(default = "buildrules//rules/postgres:pg_run"),
        "postgres": attrs.dep(default = "buildrules//rules/postgres:prefix"),
        "seaweedfs": attrs.dep(default = "//crates/kbf-blackbox:seaweedfs_linux_amd64"),
    },
)

def kbf_package(pin):
    """The kbf package of the tests: `pin` (a `blackbox_test` pin, its `candidate` keys included), or, when `-c blackbox.kbf_deb=<path>` is
    given, the label of an `export_file` of that file, which must be under `candidate/` of this package. Both `kbf_deb` and `kbf_url` given is
    refused: a run tests one package."""
    deb = read_config("blackbox", "kbf_deb", "")
    if not deb.strip():
        return pin
    who = "//{}".format(native.package_name())
    if read_config("blackbox", "kbf_url", None) != None:
        fail("{}: -c blackbox.kbf_deb and -c blackbox.kbf_url name two packages; a run tests one".format(who))
    parts = deb.split("/")
    if len(parts) < 2 or parts[0] != "candidate" or any([p in ("", ".", "..") for p in parts]):
        fail("{}: -c blackbox.kbf_deb={} is not a file under candidate/ of this package".format(who, repr(deb)))
    native.export_file(name = "kbf_candidate_deb", src = deb)
    return ":kbf_candidate_deb"

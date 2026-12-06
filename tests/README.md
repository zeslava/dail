# FreeBSD build-cache integration checks

The default `cargo test` suite runs on Linux or FreeBSD without root. It covers
mode selection, preflight, instruction replay, managed services, publication
faults, retention, recovery, and operation locking with a fake ZFS backend.

The ignored system test requires **FreeBSD, root, ZFS, and network access to the
configured FreeBSD release mirror**. It creates a unique disposable ZFS pool
backed by a sparse 4 GiB file in a temporary directory, downloads a base release,
and destroys only that test pool when the test ends. It does not read or change
`/usr/local/etc/dail/config.yaml` or the production state directory.

```sh
sudo env RUSTC_WRAPPER= cargo test freebsd_cache_roundtrip -- --ignored --nocapture
```

This exercises both thin and thick roots: a first full build, runtime startup,
replacement of a copied binary without RUN replay or a new snapshot, full
recreation with a new generation, retained pkg cache and mounted data, clone and
hold retention, removal preserving the cache, and unused generation cleanup.
It also inspects a clone of `@ready` to check that runtime files and mounted host
data are absent, and holds a host process's working directory in the root to
exercise a transient busy unmount. Each full recipe fetches from a local HTTP
fixture that lets the jail close the connection first, exercising shutdown with
network references in TIME_WAIT. These references can make the test take several
minutes. An ordinary local test cannot validate kernel jail or ZFS behavior.

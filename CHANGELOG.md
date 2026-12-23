# Changelog

Releases are per product, tagged `<product>-v<version>`.

## ccch 0.1.1

- ccch edge: `TCP_NODELAY` on accepted connections. A small object on a kept connection was answered after about 41 ms (loopback; the body waited for the client's delayed acknowledgement), now in under a millisecond.

## Unreleased

- kache `2.5.3` (11 patches), patch 0010: when the store has to delete (size budget or free-space floor), entries are ranked by rebuild time saved per byte, not by use, age and size alone.
- kache moves from upstream 2.2.0 to 2.5.1; all patches are re-based, none was taken upstream. Release number `2.5.2` = upstream `2.5.1` with 10 patches. The cache key version is unchanged (35): with cargo 1.100, rlibs and build-script runs built before the move still hit (with cargo 1.99.1 every registry dependency is keyed anew once, because that cargo passes no `--force-warn`); linked units (binaries, proc macros, build scripts) linked through a wrapper such as `wild-cc` are keyed anew once. The index of a local store is upgraded in place (generation 18); an older kache can still open it, but upstream warns that the cleanup of a kache without checkout-bound entries can drop such entries from the index and leave their files on disk (space lost, no wrong object): a kache that old gets its own `KACHE_CACHE_DIR`.
- kache patch 0009: a version query (`rustc -vV`, `cc --version`) runs the compiler itself and never goes through the fallback wrapper. Through sccache it could sleep for ever (an sccache server that cannot see the compiler panics in its request task and never replies) while cargo held `~/.cargo/.package-cache`, which queued every cargo of the host (51 minutes in the worst case seen). The release-number patch is now 0010 (`2.2.2` = upstream `2.2.0` with 10 patches); the release build checks the new patch's marker.
- `contrib/sccache/sccache-corbet`: on the hot path a version query gets a deadline (`SCCACHE_CORBET_PROBE_TIMEOUT`, default 30 s) and any other call first asks the server once per five minutes whether it answers for the compiler; no answer gives one message on stderr and the compiler runs directly.
- `contrib/sccache/sccache-corbet`: a caller inside a sandbox (`CSANDBOX_ACTIVE=1`, or `SCCACHE_CORBET_SANDBOXED=1`) never starts the shared server. A server started inside csandbox sees only the paths csandbox binds and outlives it (bwrap's double fork leaves it under `systemd --user`), so every caller outside whose compiler it cannot see waited for ever (2026-12-20). With no server on the port the sandboxed caller compiles uncached and says so once per five minutes; a server that answers is used as before.
- `contrib/sccache/sccache-corbet`: the deadline is kept by the shell itself instead of coreutils `timeout` (absent on macOS: every version query would have exited 127), and without `XDG_RUNTIME_DIR` the stamps live in a private `${TMPDIR:-/tmp}/sccache-corbet-<uid>` created 0700 instead of predictable names in `/tmp`; a stamp directory that is a symlink or not the caller's is refused.
- `contrib/sccache/`: the compile-cache wrapper `sccache-corbet` and its offline test, moved here byte for byte from the deployment's tools directory.

## celler 0.1.0

- Celler (server `cellerd` and client `celler`), compiled from one pinned upstream commit, unpatched: static x86_64 Linux programs with `SHA256SUMS`.

## kache 2.2.1

- Patch 0008: clone across filesystems through `copy_file_range` when `FICLONE` gives `EXDEV` (ZFS datasets of one pool share blocks; see `kache/patches/UPSTREAM-0008.md`). The sharing is inferred per pair, not proven per file.
- Release number: upstream major.minor plus our patch counter (`2.2.1` = upstream `2.2.0` with 9 patches); `kache --version` prints `kache 2.2.1 (corbet build, upstream 2.2.0 + 9 patches)`.

## kache 2.2.0

- kache and `kache-engine` compiled from the pinned upstream source with our patches: static x86_64 Linux programs with `SHA256SUMS`.

## ccch 0.1.0

- First binary release: the static x86_64 Linux program `ccch` with `SHA256SUMS` (until then the version was a source tag only).

- The cache edge: `serve`, `play` and `sweep`.
- `contrib/celler`: the cache sync and mirror jobs.

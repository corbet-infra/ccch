# contrib/kache

Wrappers for running `kache` on CI runners and workstations, plus the probe-memo reset helper used after a toolchain swap.

| File | Use |
|---|---|
| `kache-corbet` | the `kache` wrapper (bash): isolates per-job and coverage daemon runtime directories, strips target-dir variables, handles CI write enablement and scoped config indirection |
| `kache-toolchain-reset` | removes memoized host-toolchain identity probes from one or more kache store directories without touching cached artifacts or build-script tree memos |
| `kache-wrappers.test.sh` | offline test of both wrappers using a stub `kache` binary and temporary store directories; needs `bash` |

Both scripts are moved from the deployment configuration with `KACHE_BIN` parameterization so any packaging layer can wrap them with `kache` on `PATH` or pass `KACHE_BIN` directly.

## `kache-corbet`

`kache-corbet ARGS...` unsets `CARGO_TARGET_DIR` and `CARGO_BUILD_TARGET_DIR` (so per-repository target directories do not pollute compiler cache keys), derives and creates `KACHE_RUNTIME_DIR`, isolates coverage builds onto a separate daemon, and runs `exec "${KACHE_BIN:-kache}" "$@"`.

### Runtime directory and coverage isolation

- If `KACHE_RUNTIME_DIR` is unset and `GITHUB_RUN_ID` is set (CI job): `${TMPDIR:-/tmp}/kache-run/${GITHUB_RUN_ID}-${GITHUB_JOB:-j}-${GITHUB_RUN_ATTEMPT:-1}`.
- If both are unset (interactive or local shell): `${rt:-/tmp}/kache-run/user-<uid>`, where `rt` is `XDG_RUNTIME_DIR`, or `/run/user/<uid>` if it exists, is writable and is owned by the caller.
- If `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, or any argument matches `*instrument-coverage*` or `*profile-generate*`, or `CARGO_LLVM_COV` is non-empty: exports `KACHE_RUSTC_PATH_NORMALIZE=0` and appends `-cov` to `KACHE_RUNTIME_DIR` (unless it already ends in `-cov`).

### Environment variables

| Variable | Effect |
|---|---|
| `KACHE_BIN` | Executable to `exec` (default: `kache` from `PATH`) |
| `KACHE_RUNTIME_DIR` | Explicit runtime directory; kept as-is unless coverage isolation appends `-cov` |
| `KACHE_RUSTC_PATH_NORMALIZE` | Exported as `0` for coverage builds so source paths stay intact |
| `KACHE_CORBET_WRITE` | When `1`, unsets `GITHUB_ACTIONS` and `GITLAB_CI` so trusted non-GitHub runners can write to the remote cache |
| `KACHE_CORBET_CONFIG` | Exported as `KACHE_CONFIG` only when `KACHE_CONFIG` is unset |
| `KACHE_CORBET_AWS_CONFIG` | Exported as `AWS_CONFIG_FILE` only when `AWS_CONFIG_FILE` is unset |

## `kache-toolchain-reset`

`kache-toolchain-reset <kache store>...` requires at least one store directory argument (otherwise prints usage to stderr and exits `2`). For each store directory, if `<store>/probes` exists, it removes only the five tool-identity memo globs:

- Removed: `rustc-ver-*.txt`, `rustc-sysroot-*.txt`, `rustc-cwd-*.txt`, `clippy-ver-*.txt`, `linker-ver-*.txt`
- Preserved: content-keyed build-script tree memos (`tree-*.txt`, `tree-digests-*.txt`, `oversized-trees-*.txt`) and all other store files (such as `index.db` and other subdirectories)

A store directory without a `probes/` subdirectory is skipped without error.

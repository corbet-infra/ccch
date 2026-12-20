# contrib/wasm-pack-seed

`wasm-pack-seed [ARGS...]`: a wrapper around `wasm-pack` that pre-seeds its download cache from a configured mirror before exec'ing the real binary.

`wasm-pack` has no base-URL option: it downloads the `wasm-bindgen` CLI and binaryen's `wasm-opt` from `github.com` into `<cache>/<name>-<hash>`, where `<hash>` is the little-endian SipHash-1-3 of the release URL (as computed by `binary-install` 0.4.1). When `WASM_PACK_SEED_GH_BASE` is set, this wrapper fetches the same release tarballs from `<WASM_PACK_SEED_GH_BASE>/<owner>/<repo>/releases/...` and extracts only the binaries `binary-install` expects (`wasm-bindgen`, `wasm-bindgen-test-runner`, and `bin/wasm-opt`) into the exact hashed directories.

## Invocation

```sh
WASM_PACK_SEED_GH_BASE=https://mirror.example/gh contrib/wasm-pack-seed/wasm-pack-seed build --release
```

## Environment variables

| Variable | Default | Purpose |
|---|---|---|
| `WASM_PACK_SEED_GH_BASE` | unset | Base URL of a GitHub release mirror (trailing `/` is stripped). When unset or empty, seeding is skipped. |
| `WASM_PACK_REAL` | `wasm-pack` | Path or command name of the real `wasm-pack` binary to inspect for the binaryen version and `exec`. |
| `WASM_PACK_CACHE` | `${XDG_CACHE_HOME:-$HOME/.cache}/.wasm-pack` | Cache directory used by `wasm-pack`. |
| `WASM_PACK_SEED_SIPHASH` | `<script_dir>/siphash13.py` | Path to the SipHash-1-3 helper script. |

## Files

| File | Use |
|---|---|
| `wasm-pack-seed` | Wrapper script (`bash`). |
| `siphash13.py` | Computes the `binary-install` 0.4.1 SipHash-1-3 directory hash for a release URL (`python3`). |
| `wasm-pack-seed.test.sh` | Offline self-test covering hash vectors, loopback HTTP seeding, missing `Cargo.lock`, and fail-open behaviour. |

## Runtime dependencies

`curl`, `tar`, `gzip`, `xz`, `python3`, `coreutils`, `findutils`, `awk`, `grep`, `sed`, `flock`.

## Fail-open behaviour

Seeding is best-effort by construction. It runs inside a subshell guarded by `flock -w 120` whose output and failure are ignored, and the wrapper always finishes with `exec "$real" "$@"`. If `WASM_PACK_SEED_GH_BASE` is unset, the mirror is unreachable, `Cargo.lock` is missing, the `wasm-bindgen` entry is absent, the binaryen version string is not found, or an archive yields no expected files, no empty tool directory is left behind and `wasm-pack` runs normally.

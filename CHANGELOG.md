# Changelog

Releases are per product, tagged `<product>-v<version>`.

## Unreleased

- `contrib/sccache/`: the compile-cache wrapper `sccache-corbet` and its offline test, moved here byte for byte from the deployment's tools directory.

## celler 0.1.0

- Celler (server `cellerd` and client `celler`), compiled from one pinned upstream commit, unpatched: static x86_64 Linux programs with `SHA256SUMS`.

## kache 2.2.0

- kache and `kache-engine` compiled from the pinned upstream source with our patches: static x86_64 Linux programs with `SHA256SUMS`.

## ccch 0.1.0 (tag; no binary release yet)

- The cache edge: `serve`, `play` and `sweep`.
- `contrib/celler`: the cache sync and mirror jobs.

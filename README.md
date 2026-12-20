# ccch — the cache edge

<!-- ccid:security:begin (rendered by ccid render; do not edit by hand) -->
**Security and dependencies:** watched by Renovate (with OSV vulnerability alerts); an update is merged only when its tests pass. See the [security policy](SECURITY.md).
<!-- ccid:security:end -->

One S3 bucket (the *store*) holds the complete copy of every cache. Each site runs an **edge**: an
S3 endpoint for build tools (kache, sccache, Celler, …) that keeps hot copies on local disk. A write
is acknowledged once it is complete on the edge's disk, and reaches the store in the background. A
read is served from disk; a miss is fetched from the store, and concurrent misses of one key wait for
that single fetch.

One **play** governs every level — the edge's disk, other caches sharing that disk, and the store:
a cache grows into whatever fits and gives space back, coldest first, when others need it. The same
binary runs the edge server (`serve`), one round of the disk play (`play`) and the store sweeper
(`sweep`).

## The play

| Rule | |
|---|---|
| Barrier | A file system keeps free the lower of a relative share and an absolute size: `min(relative × total, absolute_gib × GiB)` (`[barrier]`, e.g. 5 % / 100 GiB). |
| Last use, edge | `max(atime, mtime)` of the object file; every hit sets its atime. |
| Last use, store | The latest of the object's write time in the store and every edge's reported read. Edges ship `_ccch/reads/<edge>/<YYYY-MM-DD>.tsv.gz`; the sweeper merges them with the `_ccch/lastuse.tsv.gz` summary. |
| Effective age | Time since last use × class factor: `build-trusted` ×1, `nix` ×1, `build-ci` ×2, `pull-through` ×4, `publication` ×8. |
| Pins | The newest 2 groups per publication are never evicted. Nix data is never deleted by the store sweeper. |
| Edge order | 1) not pending and unused for at least 24 h; 2) not pending and younger; 3) pending uploads (the only copy) last. Highest effective age first within each stage; pinned groups never. |
| Store order | Highest effective age first, down to `hysteresis` below the budget. Nothing used within `grace_hours` is evicted unless the store is over budget (fixed mode) or the allowance is at risk (shrinking mode). A kache entry goes as a pair (manifest and pack share one group), manifest first. |
| Foreign caches | `[[foreign_cache]]` directories (for example a JuiceFS read cache) take part with their own `factor`; any directory named `rawstaging` is never touched. |
| Never swept | `_ccch/`, `protect_prefixes`, keys not matching a configured `[[bucket]]` prefix, and classes that are not sweepable (`nix`). |

### Store budget

`[sweep]` selects one of two modes:

- **Fixed** (`fixed_tib` only): the store bucket's budget is `fixed_tib × TiB` minus the barrier of
  that same size. The account is not measured: there is no ListBuckets call, no other bucket is
  listed, and no right outside the store bucket is needed. The run prints `others 0`. "At risk"
  means usage above the budget; there is no allowance alert. Eviction starts above the budget and
  targets `budget × (1 − hysteresis)`.
- **Shrinking** (`allowance_tib`, `cap_tib` and `floor_tib` together): the budget is
  `min(cap_tib, allowance_tib − barrier(allowance_tib) − others)`, where `others` is the summed size
  of every other bucket in the account. If the remaining room is below `floor_tib`, the budget is
  that room (never negative) and the allowance alert is set: the allowance wins over the floor. The
  store is at risk when `usage + others + barrier(allowance_tib) > allowance_tib`.

`fixed_tib` together with any of the three shrinking keys is refused as ambiguous. A run evicts by
age only when the store is over budget; if an edge named in `[sweep] edges` has no report newer than
`report_stale_hours` and the store is not at risk, nothing is evicted by age that run. Deleted keys
are recorded in `_ccch/sweeps/<YYYY-MM-DD>-<unix>.tsv.gz`, and the last-use summary is rewritten to
the keys that still exist.

## S3 endpoint

Path-style. Each client bucket name is declared in `[[bucket]]` and maps to a key prefix in the
store bucket; the client never sees the prefix.

| Request | Behaviour |
|---|---|
| `GET /<bucket>/<key>` | Served from disk, else fetched from the store and kept. Single byte ranges (`Range: bytes=…`) return 206; an unsatisfiable range returns 416. |
| `HEAD /<bucket>/<key>` | As GET, without a body. |
| `PUT /<bucket>/<key>` | Plain or `aws-chunked` body. Committed to disk, then spooled for upload. |
| `POST /<bucket>/<key>?uploads` | Start a multipart upload. |
| `PUT /<bucket>/<key>?partNumber=N&uploadId=ID` | Upload a part (N in 1..10000). |
| `POST /<bucket>/<key>?uploadId=ID` | Complete a multipart upload. |
| `DELETE /<bucket>/<key>?uploadId=ID` | Abort a multipart upload. |
| `GET /<bucket>?location` | Return the configured backend region. |
| `HEAD /<bucket>` | 200 with read access, 403 without. |
| `PUT /<bucket>` | 200 with write access; buckets are declared, not created. |

Never offered: bucket listing, object deletion (other than aborting a multipart upload), copies and
presigned URLs. Unfinished multipart uploads older than one day are removed when the edge starts.

Authentication is SigV4 in header form, using the key pairs in the `[[credential]]` files. A request
more than 15 minutes from the edge's clock is refused. A bucket may allow anonymous `GET`/`HEAD` of
its objects (`anonymous_read`); listing is never anonymous. A credential with a bucket in `write`
also gets read access to it. A wrong access key, a bad signature, a malformed header and clock skew
return `InvalidAccessKeyId`, `SignatureDoesNotMatch`, `AuthorizationHeaderMalformed` and
`RequestTimeTooSkewed` respectively.

For `aws-chunked` bodies the request's seed signature is verified; the per-chunk signatures are not.
A `PUT` checks `x-amz-decoded-content-length`, `x-amz-content-sha256` (when it is a hex digest) and
`Content-MD5` when present.

The edge store is one file per object at
`<store_dir>/<class>/<h0h1>/<h2h3>/<sha256(key)>`: the body, a JSON metadata trailer, the trailer
length (u32 LE) and the magic `CCH1`. A torn file is treated as absent. The file's mtime is the
object's write time; its atime is the last use.

## Commands

| Command | Flag | Value | Default | Meaning |
|---|---|---|---|---|
| `serve` | `--config` | path | required | Run the edge: S3 endpoint, uploader, disk play and read reports. |
| `sweep` | `--config` | path | required | One run of the store sweeper (a singleton: a timer or a CronJob). |
| | `--dry-run` | flag | off | Decide and report, delete nothing. |
| `play` | `--config` | path | required | One round of the play on this edge's disk. |
| `seed-dir` | `--config` | path | required | Fill the edge from a directory holding one bucket as files (versitygw posix layout). |
| | `--bucket` | name | required | Client bucket name the objects belong to. |
| | `--dir` | path | required | Directory to read. |
| | `--newer-than-days` | integer | all | Only files modified within this many days. |
| | `--once-marker` | path | none | Do nothing if the file exists; create it after a successful seed. |
| `seed-s3` | `--config` | path | required | Fill the edge from another S3 endpoint. |
| | `--bucket` | name | required | Client bucket name the objects belong to. |
| | `--endpoint` | URL | required | Source endpoint. |
| | `--region` | string | `us-east-1` | Source region. |
| | `--src-bucket` | name | required | Source bucket. |
| | `--credentials-file` | path | required | AWS shared-credentials file for the source. |
| | `--prefix` | string | empty | Source key prefix. |
| | `--ca-file` | path | none | Extra trusted root certificates (PEM) for the source endpoint. |
| | `--newer-than-days` | integer | all | Only objects modified within this many days. |
| | `--once-marker` | path | none | Do nothing if the file exists; create it after a successful seed. |
| | `--concurrency` | integer | `16` | Objects fetched at once. |
| `check-config` | `--config` | path | required | Load and check a configuration, then exit. |

`serve` starts the S3 listeners on every address in `listen`, the uploader (when
`uploads.enabled`), the disk play every 30 seconds, read-report shipping every 600 seconds and the
metrics file every 30 seconds. It stops cleanly on `SIGINT` or `SIGTERM`, flushing read reports and
metrics.

`sweep` prints one line:
`usage <bytes> others <bytes> budget <bytes> evicted <objects> objects / <bytes> bytes`, followed
by ` (dry run)` when applicable, ` ALERT: the allowance leaves less than the floor` when the
allowance alert is set, and ` late reports: <edge>,…` when reports are stale.

`play` prints `evicted <bytes> bytes`. `seed-dir` and `seed-s3` print
`seeded <objects> objects / <bytes> bytes, <skipped> already present`, or `already seeded` when the
once-marker exists. `check-config` prints
`ok: edge <id> with <n> bucket(s), <n> credential(s)` after loading the file and reading every
credential file.

## Configuration

The configuration is one TOML file. Unknown keys are rejected.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `edge_id` | string | required | This edge's name in read reports; not empty, no `/`. |
| `listen` | array of strings | `[]` | Addresses the S3 endpoint listens on. No socket is opened when empty. |
| `store_dir` | path | required | Hot copies, one file per object. |
| `spool_dir` | path | required | Pending uploads, multipart parts and read reports. |
| `measure_path` | path | `store_dir` | The path whose file system the play measures. |
| `metrics_file` | path | none | Prometheus text-format file for the node exporter textfile collector. |
| `[backend]` | table | required | The store. |
| `backend.endpoint` | string | required | Endpoint URL, `http://` or `https://`. |
| `backend.region` | string | required | Region for SigV4 and `GetBucketLocation`. |
| `backend.bucket` | string | required | The store bucket. |
| `backend.credentials_file` | path | required | AWS shared-credentials file for the store. |
| `backend.ca_file` | path | none | Extra trusted root certificates (PEM) for the store. |
| `[barrier]` | table | required | Free-space barrier. |
| `barrier.relative` | float | required | Share of the file system, in 0..=1. |
| `barrier.absolute_gib` | float | required | Absolute size in GiB; non-negative. |
| `[uploads]` | table | present | The background uploader. |
| `uploads.enabled` | bool | `true` | Queue written objects for upload. |
| `uploads.parallel` | integer | `4` | Upload workers. |
| `uploads.head_before_put` | bool | `true` | Ask the store first and skip objects it already holds. |
| `[[bucket]]` | array of tables | `[]` | Client bucket names and their store prefixes. |
| `bucket.name` | string | required | Name the client signs; unique. |
| `bucket.prefix` | string | required | Store key prefix, ending in `/`, not starting with `/` or `_ccch`; prefixes must not overlap. |
| `bucket.class` | string | required | `publication`, `build-trusted`, `build-ci`, `nix` or `pull-through`. |
| `bucket.anonymous_read` | bool | `false` | Allow anonymous `GET`/`HEAD` of this bucket's objects (never `List`). |
| `[[credential]]` | array of tables | `[]` | Client key pairs. |
| `credential.file` | path | required | AWS shared-credentials file (first profile). |
| `credential.read` | array of strings | `[]` | Buckets this key may read; each must be a declared bucket. |
| `credential.write` | array of strings | `[]` | Buckets this key may write; also grants read; each must be a declared bucket. |
| `[[foreign_cache]]` | array of tables | `[]` | Other caches on the measured file system. |
| `foreign_cache.path` | path | required | Directory; no path component may be `rawstaging`. |
| `foreign_cache.factor` | float | `1.0` | Ageing factor; positive. |
| `[sweep]` | table | none | Required by `ccch sweep`; unknown keys rejected like the rest. |
| `sweep.fixed_tib` | float | none | Fixed store budget in TiB; excludes the three keys below and must be positive. |
| `sweep.allowance_tib` | float | none | Shrinking mode: the account's stored-bytes allowance in TiB. |
| `sweep.cap_tib` | float | none | Shrinking mode: the store bucket's maximum size in TiB. |
| `sweep.floor_tib` | float | none | Shrinking mode: the size it shrinks to for other buckets, in TiB. |
| `sweep.barrier` | table | required | Barrier for the store budget, same shape as `[barrier]`. |
| `sweep.edges` | array of strings | `[]` | Edges whose read reports must be fresh before eviction by age. |
| `sweep.report_stale_hours` | integer | `48` | A report older than this makes its edge stale. |
| `sweep.grace_hours` | integer | `24` | Nothing used within this window is evicted unless the store is at risk. |
| `sweep.hysteresis` | float | `0.02` | Evict this fraction below the budget. |
| `sweep.protect_prefixes` | array of strings | `[]` | Key prefixes the sweeper never deletes. |

The only environment variable the binary reads is `RUST_LOG`, the log filter (default `info`). The
crate declares no Cargo features. The Rust edition is 2024, the toolchain `stable`.

### Example

```toml
edge_id = "edge-a"
listen = ["127.0.0.1:7090"]
store_dir = "/var/lib/ccch/store"
spool_dir = "/var/lib/ccch/spool"
measure_path = "/var/lib/ccch/store"
metrics_file = "/var/lib/node_exporter/textfile/ccch.prom"

[backend]
endpoint = "https://s3.example.org"
region = "eu-example-1"
bucket = "cache"
credentials_file = "/run/credentials/ccch/store"
ca_file = "/etc/ccch/store-ca.pem"

[barrier]
relative = 0.05
absolute_gib = 100

[uploads]
enabled = true
parallel = 4
head_before_put = true

[[bucket]]
name = "kache-trusted"
prefix = "kache/trusted/"
class = "build-trusted"
anonymous_read = true

[[credential]]
file = "/run/credentials/ccch/kache-trusted"
read = ["kache-trusted"]
write = ["kache-trusted"]

[[foreign_cache]]
path = "/var/lib/juicefs/cache"
factor = 1.0

[sweep]
fixed_tib = 2.0
barrier = { relative = 0.05, absolute_gib = 100 }
edges = ["edge-a"]
report_stale_hours = 48
grace_hours = 24
hysteresis = 0.02
protect_prefixes = []
```

For shrinking mode, replace `fixed_tib` with the three keys:

```toml
[sweep]
allowance_tib = 6.0
cap_tib = 3.0
floor_tib = 2.0
barrier = { relative = 0.05, absolute_gib = 100 }
```

```sh
ccch check-config --config edge.toml
ccch serve --config edge.toml
ccch play --config edge.toml
ccch sweep --config edge.toml --dry-run
ccch seed-dir --config edge.toml --bucket kache-trusted --dir /srv/old-bucket
ccch seed-s3 --config edge.toml --bucket kache-trusted \
  --endpoint https://old.example.org --src-bucket kache-trusted \
  --credentials-file /home/user/old.ini
```

## Metrics

When `metrics_file` is set, values are written atomically (a temporary file, then a rename). The
edge server, the play and the sweep publish these series:

| Series | Written by | Meaning |
|---|---|---|
| `ccch_hits_total` | serve | Objects served from the edge's disk. |
| `ccch_misses_total` | serve | Objects absent from the store. |
| `ccch_misses_filled_total` | serve | Objects fetched from the store on a miss. |
| `ccch_fetched_bytes_total` | serve | Bytes fetched from the store. |
| `ccch_store_errors_total` | serve | Failed store fetches (served to the client as a miss). |
| `ccch_puts_total` | serve | Objects written to the edge. |
| `ccch_put_bytes_total` | serve | Bytes written to the edge. |
| `ccch_request_errors_total` | serve | Requests that ended in `InternalError`. |
| `ccch_uploads_pending` | spool | Markers waiting, in flight or awaiting a retry. |
| `ccch_uploads_total` | spool | Successful uploads. |
| `ccch_upload_bytes_total` | spool | Bytes uploaded. |
| `ccch_upload_errors_total` | spool | Failed upload attempts. |
| `ccch_fs_total_bytes` | play | Size of the measured file system. |
| `ccch_fs_free_bytes` | play | Free bytes on it. |
| `ccch_barrier_bytes` | play | Free bytes the barrier requires. |
| `ccch_evicted_bytes_total` | play | Bytes evicted from the edge store. |
| `ccch_evicted_foreign_bytes_total` | play | Bytes evicted from foreign caches. |
| `ccch_store_usage_bytes` | sweep | Bucket size after this run's eviction. |
| `ccch_store_used_bytes` | sweep | The same value, under the name observability reads. |
| `ccch_store_others_bytes` | sweep | Summed size of the account's other buckets (0 in fixed mode). |
| `ccch_store_budget_bytes` | sweep | The budget for this run. |
| `ccch_store_allowance_alert` | sweep | 1 when the allowance leaves less than the floor. |
| `ccch_store_allowance_at_risk` | sweep | 1 when the allowance is at risk. |
| `ccch_sweep_stale_edges` | sweep | Number of edges with a late report. |
| `ccch_sweep_evicted_bytes` | sweep | Bytes deleted by this run. |
| `ccch_sweep_timestamp_seconds` | sweep | Start of the run. |
| `ccch_sweep_end_timestamp_seconds` | sweep | End of the run. |

## Library

The crate `ccch` is both a library and the `ccch` binary.

| Module | Main public items |
|---|---|
| `backend` | `Backend` (the edge's S3 client for the store), `ListEntry`, `Fetched`, `PART_SIZE` (64 MiB), `upload_deadline` |
| `class` | `Class` (`publication`, `build-trusted`, `build-ci`, `nix`, `pull-through`), `PUBLICATION_PINS` (2), `publication_group` |
| `config` | `Config`, `BackendConfig`, `Barrier`, `Uploads`, `Bucket`, `CredentialConfig`, `Foreign`, `SweepConfig`, `SweepMode`; `Config::load` and `Config::validate` |
| `creds` | `KeyPair`, `read_key_pair`, `parse_key_pair` (AWS shared-credentials, first profile) |
| `metrics` | `Metrics`: named values rendered in Prometheus text format and written atomically |
| `play` | `Candidate`, `plan`, `round`, `run`, `fs_space`, `store_candidates`, `foreign_candidates`, `GRACE_SECS` (24 h), `HYSTERESIS` (0.02) |
| `readlog` | `ReadLog`, `encode`, `decode`, `date_of`, `STORE_PREFIX` (`_ccch/reads/`) |
| `seed` | `Seeded`, `from_dir`, `from_s3` |
| `server` | `Edge`, `handle`, `serve`, `decode_aws_chunked` |
| `sigv4` | SigV4 signing and verification, `MAX_SKEW_SECS` (15 min) |
| `spool` | `Spool`: pending-upload markers and the upload workers |
| `store` | `Store`, `Meta`, `Object`, `Entry`, `read_meta`, `key_hash`, `touch`, `set_times` |
| `sweep` | `Report`, `run`, `decide`, `budget`, `fixed_budget`, `resolve_budget`, `group_of` |
| `xml` | XML builders and parsers used by the S3 endpoint and the store client |

The crate root also exports `now_unix()`, `GIB` and `TIB`.

## Build and test

```sh
cargo build --release
cargo test
cargo fmt --check
cargo clippy
```

The dependencies are in `Cargo.toml`. Continuous integration is declared in `.ci/ccid.toml`: the
`rust` check runs `cargo fmt`, `cargo test` and `cargo clippy` on the `stable` toolchain. The
Forgejo workflow `.forgejo/workflows/ci.yml` runs the `verify` job, which runs the declared checks
(`ccid:run-declared-checks`).

## kache: the compiler cache, with our patches

This repository is also the home of the build of [kache](https://github.com/kunobi-ninja/kache), the
third-party Rust, C and C++ compiler cache that talks to the edge. We carry patches to it; this
package compiles upstream's exact source with them and publishes the result as a release.

| File | What it is |
|---|---|
| `kache/upstream.toml` | The upstream repository, tag and one exact commit. The release build fetches that commit and refuses anything else. |
| `kache/pyproject.toml` | The release number (not a Python project: the one file a release table can read a version from). It equals upstream's version of the pinned source; the build refuses a mismatch. |
| `kache/patches/` | The patches, applied in file name order. |
| `.ci/release-build-kache.sh` | The release build: fetch, apply, compile, check. |

The patches (0001 to 0007 unchanged from the ones the fleet has run; 0010 only sets the release number), and whether the current upstream release
(v2.5.1) has them:

| Patch | What it changes | In upstream v2.5.1 |
|---|---|---|
| 0001 | Native-link tools are keyed by release identity, not by file bytes | No (upstream's own placement change, #1663, touches the same code; the patch no longer applies) |
| 0002 | A link driver's answer is never remembered past its environment | No (the memo is still read) |
| 0003 | An index on the blob sizes, for the size check after every upload | No |
| 0004 | A native link is keyed on the Nix cc wrapper's `NIX_LDFLAGS` | No (applies cleanly) |
| 0005 | Without credentials the S3 remote reads unsigned and skips every write | No (only a test helper) |
| 0006 | Skipped anonymous uploads are counted as skipped; `doctor` names the anonymity | No |
| 0007 | An empty credential chain never spawns a shared daemon; the service refuses it | No |
| 0009 | A version query (`rustc -vV`, `cc --version`) runs the compiler itself and never goes through the fallback wrapper | Not checked (0008 has no row here; see `kache/patches/UPSTREAM-0008.md`) |

### Releases

A release is the product `kache` (`[release.kache]` in `.ci/ccid.toml`): dispatch the workflow
`release-kache` on `main`. It builds two static x86_64 Linux programs (musl), `kache` and
`kache-engine`, and publishes them as `kache-v<version>-x86_64-unknown-linux-musl` and
`kache-engine-v<version>-x86_64-unknown-linux-musl` beside `SHA256SUMS`, in the release tagged
`kache-v<version>`. A deployment takes the files by version and checksum. Nothing is compiled on a
commit.

To move to a newer upstream release: change the tag and commit in `kache/upstream.toml` and the
version in `kache/pyproject.toml`, re-base the patches (`git apply` each in order on the new source;
drop the ones upstream has taken), and dispatch the release.

## celler: the Nix cache server, unpatched

The fleet's Nix binary cache is Celler ([celler-cache/celler](https://github.com/celler-cache/celler), Apache-2.0).
Upstream publishes no binaries, so this repository compiles its exact source and publishes the result as a release.
Celler runs here without patches.

| File | What it holds |
|---|---|
| `celler/upstream.toml` | The upstream repository and one exact commit. The release build fetches that commit and refuses anything else. |
| `celler/pyproject.toml` | The release number (not a Python project: the one file a release table can read a version from). Upstream's own version stays at 0.1.0, so the number is ours and rises by one step in the commit that moves the pin. |
| `.ci/release-build-celler.sh` | The release build: fetch, compile, check. |

A release is the product `celler` (`[release.celler]` in `.ci/ccid.toml`): dispatch the workflow
`release-celler` on `main`. It builds two static x86_64 Linux programs (musl), `cellerd` (the server)
and `celler` (the client), and publishes them as `cellerd-v<version>-x86_64-unknown-linux-musl` and
`celler-v<version>-x86_64-unknown-linux-musl` beside `SHA256SUMS`, in the release tagged
`celler-v<version>`. A deployment takes the files by version and checksum. Nothing is compiled on a commit.

## Cache sync and mirror jobs (`contrib/celler`)

`contrib/celler/` holds the two shell jobs that keep a Celler cache complete for a signed deployment set (`celler-fleet-sync.sh`) and push the closures some hosts read first to a second Celler (`celler-fleet-mirror.sh`). Each script's header and [contrib/celler/README.md](contrib/celler/README.md) list its environment settings; the test is `bash contrib/celler/celler-fleet.test.sh` (stub `celler`, `nix-store`, `nix` and `curl`). They are kept as they are until each is rewritten into Rust.

## Compile-cache wrapper (`contrib/sccache`)

`contrib/sccache/sccache-corbet` is the wrapper the fleet sets as `RUSTC_WRAPPER`, `CC` and `CXX`: it runs sccache when a server of its class already runs or the cache answers within 3 s, and the compiler directly otherwise, so a cache outage costs speed, never a build. `contrib/sccache/sccache-corbet.test.sh` is its offline test (needs `python3`); see `contrib/sccache/README.md`.

## Deployment

The `ccch` crate itself (edge, play, sweep) has no binary release yet: version 0.1.0 is a tag of the source, built with `cargo build --release`. The releases `kache-v<version>` and `celler-v<version>` are the published products (see above); `CHANGELOG.md` lists them.

Deployment lives in the family repository nixcache (the cache edge):
[nixcache](https://git.corbet.ch/corbet-nix/nixcache).

## License

LGPL-3.0-only WITH LGPL-3.0-linking-exception — see [LICENSE.md](LICENSE.md).

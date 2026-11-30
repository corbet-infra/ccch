# ccch — the cache edge

One S3 bucket (the *store*) holds the only complete copy of every cache. Each site runs an
**edge**: an S3 endpoint for the build tools (kache, sccache, Celler, …) that keeps hot copies on
local disk. A write is acknowledged once it is complete on the edge's disk and reaches the store in
the background; a read is served from disk, and a miss is fetched from the store once.

One **play** governs every level — the edge's disk, other caches sharing that disk, and the store:
a cache grows into whatever fits and gives space back, coldest first, when others need it.

## The play

| Rule | |
|---|---|
| Barrier | Each level keeps free the LOWER of a relative and an absolute value (`[barrier]`, e.g. 5 % / 100 GiB). |
| Last use | The latest of the write time and every reported read. Edges report every hit (`_ccch/reads/<edge>/<day>.tsv.gz`). |
| Effective age | Time since last use × class factor: `build-trusted` ×1, `nix` ×1, `build-ci` ×2, `pull-through` ×4, old `publication` ×8. The newest two bundles per publication are pinned. |
| Order | Highest effective age first. Nothing used in the last 24 h unless the store's allowance is at risk. Pending uploads (the only copy) last. |
| Foreign caches | `[[foreign_cache]]` directories (e.g. JuiceFS's read cache) take part with their own factor; any `rawstaging` directory is never touched. |
| Store budget | `[sweep]`, one of two modes. Fixed: `fixed_tib` is the bucket's whole budget (minus the barrier of that size); the account is divided into fixed shares, so nobody measures the others: no ListBuckets call, no other bucket is listed, no right outside the store bucket is needed; the run prints `others 0`; "at risk" means usage above the budget and there is no allowance alert. Shrinking (older): up to `cap_tib`, shrinking for the account's other buckets down to `floor_tib`; the account allowance (`allowance_tib`) wins over the floor, with an alert. `fixed_tib` together with any shrinking key is refused as ambiguous. Nix data and `_ccch/` are never deleted by the sweeper; a kache entry goes as a pair, manifest first. |

## S3 subset

Path-style. GetObject and HeadObject (single ranges), PutObject (plain or `aws-chunked`),
multipart uploads, HeadBucket, GetBucketLocation. Never: listing, deleting objects, copies,
presigned URLs. Each client bucket name maps to a key prefix in the store bucket.

Authentication is SigV4 (header form) with the clients' existing key pairs; a bucket may allow
anonymous GetObject. For `aws-chunked` bodies the request's seed signature is verified, the
per-chunk signatures are not.

## Commands

```
ccch serve --config edge.toml          # the edge: endpoint, uploader, play, read reports
ccch sweep --config sweep.toml [--dry-run]
ccch play --config edge.toml           # one play round
ccch seed-dir --config edge.toml --bucket kache-trusted --dir /path/to/bucket-as-files
ccch seed-s3  --config edge.toml --bucket kache-trusted --endpoint https://old --src-bucket kache-trusted --credentials-file old.ini
ccch check-config --config edge.toml
```

## Configuration

```toml
edge_id = "srv"
listen = ["127.0.0.1:7090"]
store_dir = "/var/lib/ccch/store"
spool_dir = "/var/lib/ccch/spool"
metrics_file = "/var/lib/prometheus-node-exporter/ccch.prom"

[backend]
endpoint = "https://s3.example"
region = "eu-example-1"
bucket = "cache"
credentials_file = "/run/credentials/ccch.service/store"   # AWS shared-credentials format

[barrier]
relative = 0.05
absolute_gib = 100

[uploads]
parallel = 4
head_before_put = true

[[bucket]]
name = "kache-trusted"          # what the client signs
prefix = "kache/trusted/"       # where it lives in the store
class = "build-trusted"
anonymous_read = true

[[credential]]
file = "/run/credentials/ccch.service/kache-trusted"
write = ["kache-trusted"]
```

Deployment (NixOS modules, container image) lives in
[nixcache](https://git.corbet.ch/corbet-nix/nixcache).

## License

LGPL-3.0-only WITH LGPL-3.0-linking-exception — see [LICENSE.md](LICENSE.md).

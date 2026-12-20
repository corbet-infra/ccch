# kache-fs: clone across filesystems through copy_file_range when FICLONE gives EXDEV

## What

`try_reflink` on Linux now falls back to `copy_file_range(2)` when `FICLONE`
fails with `EXDEV` (and only then), for a pair of files that is known to clone
that way: two datasets of one ZFS pool with block cloning enabled. Success means
the blocks are shared, so callers keep counting it as a reflink. Any other
outcome ends exactly as before: the destination this call created is removed and
the original `EXDEV` error is returned, so the caller's hardlink or copy
fallback and its accounting are unchanged. An existing destination is still never
replaced and no hardlink is created.

## Why

The kernel refuses `FICLONE` between two superblocks, and every ZFS dataset is
its own superblock. A cache store and a build directory are commonly different
datasets of one pool, so every store and restore fell back to a full copy even
though the pool could have shared the blocks. `copy_file_range` is allowed to
cross superblocks and OpenZFS implements it as a block clone.

`copy_file_range` also silently copies on filesystems that cannot clone, so its
return value says nothing about sharing, and kache reports "reflinked" bytes
as zero-copy. The change therefore does not attempt the call unless sharing is
expected:

- a source modified less than 10 s ago is skipped. OpenZFS makes a clone of
  blocks that are not yet in a synced transaction group wait for it (measured:
  2 to 5 s per file, against 0.1 ms for a plain copy of a 20 KB file), or copies
  instead. Freshly written build outputs therefore take the ordinary copy and
  settled blobs clone;
- both files must be on ZFS, in the same pool (resolved from
  `/proc/self/mountinfo` by device number and filesystem id), with
  `/sys/module/zfs/parameters/zfs_bclone_enabled` set to `1`. This is checked on
  every call; only the dataset-to-pool lookup is remembered;
- afterwards the destination and source must still have the length seen at the
  start, and FIEMAP is consulted where the filesystem answers: a complete map
  with no shared extents contradicts and the copy is discarded. ZFS does not
  implement FIEMAP (`EOPNOTSUPP`), so on ZFS the first checks are what is
  relied on.

Everything else (ext4, XFS and tmpfs pairs, different pools, ZFS with block
cloning off, empty files, fresh sources) pays nothing and behaves as before.

### Known limits

On ZFS "same pool, module parameter on, source settled" is an inference per pair,
not a proof per file. These cases can still make ZFS copy, and the bytes would be
counted as reflinked: a pool whose `block_cloning` feature is not enabled (the
module parameter alone does not show it), encrypted datasets with different
encryption roots, `dedup=on`, mismatched record sizes. The destination mode is
the one a new reflink has (`0666` minus the umask), not the source's mode as with
`fs::copy`; restore re-applies the mode.

## Measured

ZFS 2.4, one pool with `block_cloning` active and `zfs_bclone_enabled=1`; a
256 MiB file of incompressible data copied between two datasets of the pool:

| path | destination dataset `nwritten` | block reference table `addref` |
| --- | --- | --- |
| `try_reflink` with this change | 0 MiB | +1718 |
| `cp --reflink=never` | 256 MiB | +0 / +1 |

Before the change `try_reflink` returned `EXDEV` for the same pair, and the
caller's copy fallback wrote the 256 MiB. Over 24 hours of normal use on the
same machine the old behaviour had copied 70.95 GiB and reflinked 0.07 GiB.

Through the restore path (`link_to_target`, three strategies, both directions)
the byte counters read `reflinked = len, copied = 0` for the ZFS pair and
`reflinked = 0, copied = len` for a tmpfs/ZFS pair.

## Tests

- Unit tests with an injected `EXDEV` (they run on any filesystem): the clone
  succeeds and the bytes are equal; a pair that cannot clone returns the original
  error and leaves no file; a copy reported as unshared is removed; other errors
  never reach `copy_file_range`; fresh and future-dated sources never reach it;
  a detector whose answer changes is honoured on every call; empty files are
  never reported cloned; an existing destination is untouched; mountinfo parsing
  and the pool cache (a reused device number is looked up again).
- The copy loop through an injected primitive: short counts, `EINTR`, early EOF,
  an error, a count larger than asked, a destination of the wrong final length,
  a source that grows while copying.
- `KACHE_TEST_XDEV_DIRS="<dirA>:<dirB>"` (sources are left alone for 11 s first) runs `try_reflink` and the restore
  counters across two real directories on different filesystems, in both
  directions. Without the variable the tests do nothing.

# Offline Git inspection pilot

Slice 4 reads regular files from one committed Git tree. **Uncommitted edits are
excluded**, including staged changes. This is a local library and disposable
JSONL command. The six MCP tools and their contract are unchanged.

## Run locally

Use the same process for the manifest, bundles and pages. Supply one or more
trusted absolute repository roots. For example, from a regular checkout run

```sh
cargo build --locked --bin lkjyolo
target/debug/lkjyolo inspect-tree --owner example --workspace local --repo demo="$PWD"
```

The process reads one JSON object per line (64 KiB maximum) and flushes one
reply in order. EOF destroys the in-memory cache and cursor key. The command
ignores the global state path and never opens the journal. The flags simulate
a single trusted identity. They do not authenticate a network client.

In Rust, share one `inspect_tree::Inspector` across readers and pass a fresh
`Access` to `request` from the authenticated owner, workspace and current
repository grants. Keep these values outside the caller's JSON. A grant allows
the repository's HEAD and its ancestors at admission. Removing the grant or
redirecting its name to another Git directory invalidates subsequent access.

## Requests

Replace bracketed values with fields from earlier replies. Use a request ID
with 1–120 ASCII letters, digits, periods, underscores or hyphens, starting
with a letter or digit. Unknown keys are rejected.

```json
{"op":"manifest","request_id":"list","repo":"demo","revision":"HEAD","paths":["src/lib.rs","README.md"]}
{"op":"bundle","request_id":"read","snapshot":"<snapshot>","tree":"<tree>","ranges":[{"path":"README.md","oid":"<oid>","offset":0,"length":8192}]}
{"op":"page","request_id":"read","cursor":"<next_cursor>"}
```

* `manifest` resolves HEAD once. An explicit revision must be a full lowercase
  SHA-1 or SHA-256 commit ID reachable from that HEAD. The response includes
  `status: done`, `request_id`, `snapshot`, `commit`, `tree`, `ttl_seconds` and
  `files` sorted by path with `path`, Git `oid`, lowercase `sha256` and byte
  `size`. Specify 1–64 unique relative UTF-8 paths of at most 256 bytes each.
  No NUL, empty, dot or parent components, directories, links or submodules.
  Each blob is limited to 4 MiB and the selected files to 16 MiB total.
* `bundle` takes 1–16 ordered ranges matching the manifest. Byte offsets may
  reach EOF. Length is 1–65536. The exclusive end is clamped to file size.
  The response includes `status`, `request_id`, `tree`, `items` and `next_cursor`.
  Each item gives `path`, `oid`, `offset`, `end_offset`, `size`, standard
  `base64` of the exact bytes and `eof`. A range can split a UTF-8 character.
* Use `page` only for a non-null cursor, retaining the bundle's request ID.
  Responses have the same shape as a bundle. Pages stop between items at
  192 KiB raw and stay within 512 KiB serialized. Replaying a cursor returns
  identical bytes while access, objects and snapshot remain available.
* Errors carry `status: error` and `code`. A mismatched expected tree or blob
  gives `changed` with only affected requested `paths`. Other codes are
  `invalid`, `limit`, `missing`, `expired` and `unavailable`. An expired entry
  still in memory gives `expired`. Evicted, foreign and unknown handles all
  give `unavailable`. No filesystem diagnostics are returned.

## Storage and limits

The operator selects an ordinary checkout with a real `.git` directory or a
bare repository. Linked worktree pointers, reftables, alternate object stores
and replacement refs are outside this pilot. Object lookup opens regular
files relative to the Git directory without following symlinks. It supports
loose objects and packs with v2 indexes, including offset and reference deltas.
It runs no Git executable, shell, hooks, filters, PTY or network operations.
It never checks out files, updates the index or writes repository state.

The reader uses existing locked dependencies for zlib, directory-relative
file opens, object digests and authenticated cursor encryption. It bounds
declared sizes before allocation, checks reconstructed Git IDs and limits
metadata objects and delta instructions to 4 MiB each, delta depth to 64,
pack indexes to 256, ancestry traversal to 16384 entries and overall decode
work to 256 MiB per request. Large or unsupported repositories may fail
explicitly. Provide complete local objects.

Each random 256-bit snapshot binds owner, workspace, repository, commit, tree
and normalized manifest digest for 300 seconds. Opaque cursors seal the
remaining plan against that snapshot and request ID. Cache admission charges
logical file sizes plus metadata, evicting oldest entries at 16 snapshots or
32 MiB per owner and 128 MiB overall. Keep only the manifest in cache. Reopen
the pinned commit, trees and selected blobs on every page so pruning fails
explicitly even after a successful read. Moving HEAD never redirects a read.

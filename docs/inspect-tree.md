# Offline Git inspection pilot

The inspector reads regular files from one committed Git tree. **Uncommitted edits are
excluded**, including staged changes. This is a local library and disposable
JSONL command. The six MCP tools and their contract are unchanged.

## Run locally

Use the same process for the manifest, bundles and pages. Supply one or more
trusted, canonical absolute repository roots. Every path component must be
free of symlinks. For example, use `pwd -P` from a regular checkout to get
the physical path even when the shell's `$PWD` contains a symlink.

```sh
cargo build --locked --bin lkjyolo
target/debug/lkjyolo inspect-tree --owner example --workspace local --repo demo="$(pwd -P)"
```

The process reads one JSON object per line (64 KiB maximum) and flushes one
reply in order. EOF destroys the in-memory cache and cursor key. The command
ignores the global state path and never opens the journal. The flags simulate
a single trusted identity. They do not authenticate a network client.

In Rust, share one `inspect_tree::Inspector` across readers and pass a fresh
`Access` to `request` from the authenticated owner, workspace and current
repository grants. Use `request_async` from Tokio. Six dedicated blocking
threads serve one shared inspector. A semaphore rejects excess calls with
`limit`, and dropping a receiver leaves its permit with the running read.
Keep these values outside the caller's JSON. A grant allows
the repository's HEAD and its ancestors at admission. Removing the grant or
redirecting its name to another Git directory invalidates subsequent access.

## Linked worktrees

Grant the worktree and its exact shared Git directory under the same alias.
For example, if Git stores the private metadata in
`/srv/main/.git/worktrees/feature`, run

```sh
target/debug/lkjyolo inspect-tree --owner example --workspace local \
  --repo demo=/srv/feature --common-dir demo=/srv/main/.git
```

In Rust, use `Access.repos` and `Access.common_dirs` for these two mappings.
Use an empty common directory map for ordinary or bare repositories. The
operator supplies both maps independently of the JSON. A grant under another
name gives no access. A separate common directory grant is required whenever
the shared directory lies outside the worktree. Supplying one pins that alias
to the linked layout and that exact directory.

* All grants, including common directories, must use canonical absolute paths.
  Starting at `/`, the inspector opens each component relative to a directory
  descriptor with `O_NOFOLLOW`. It rejects parent components and symlinks.
  Metadata reads require regular files.
* A regular `.git` file must name `<common>/worktrees/<id>` with a
  `gitdir: ` prefix. An absolute path or a path relative to the worktree
  without parent components is allowed. Without a separate grant, the common
  directory must be at or below the worktree root.
* The private directory must contain a `gitdir` backlink to the absolute
  worktree `.git` file. Its `commondir` must be the same absolute common
  directory or Git's standard `../..` marker. The marker is checked against
  the fixed layout and never passed to the filesystem. Pointers are single
  UTF-8 lines up to 4096 bytes. Git's relative backlink layout is unsupported.
* Read HEAD from the private directory and branches, packed refs and objects
  from the common directory. Each replay checks the device and inode of the
  worktree root, private directory and common directory against the snapshot.
  The operator must control repository metadata and mounts. A common directory
  can contain history shared by several worktrees, so do not use worktree
  names alone to separate mutually untrusted histories. Granting the common
  directory gives access to the shared object history. A writer of private
  HEAD can choose the commit. Use canonical, symlink-free paths from trusted
  server configuration per authenticated alias, never tool arguments.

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
  `invalid`, `limit`, `missing`, `expired` and `unavailable`. Only a path
  absent from a readable tree gives `missing`. A range outside the selected
  manifest gives `invalid`. Absent objects, refs or pack files give
  `unavailable` if lookup cannot recover. An expired entry
  still in memory gives `expired`. Evicted, foreign and unknown handles all
  give `unavailable`. No filesystem diagnostics are returned.

## Storage and limits

The operator selects an ordinary checkout, a linked worktree as described
above, or a bare repository. Reftables are unsupported. The reader rejects
alternate and HTTP alternate files and loose or packed replacement refs.
Object lookup opens regular
files relative to the Git directory without following symlinks. It supports
loose objects and packs with v2 indexes, including offset and reference deltas.
It runs no Git executable, shell, hooks, filters, PTY or network operations.
It never checks out files, updates the index or writes repository state.

The reader uses existing locked dependencies for zlib, directory-relative
file opens, object digests and authenticated cursor encryption. It bounds
declared sizes before allocation, checks reconstructed Git IDs and limits
metadata objects and delta instructions to 4 MiB each, delta depth to 64,
pack indexes to 256, ancestry traversal to 16,384 entries and overall decode
work to 256 MiB per request. A request retains up to eight index descriptors and
uses one more transiently. At most twelve packs may be open at once across
recursive reference deltas. Offset deltas reuse the current descriptor. A miss or disappearing pack/index triggers at most one
new directory listing per request. An already open index remains usable
after unlink. The 65,536-step budget counts pack directory entries, index
probes, object lookups, packed entries and ancestry queue visits. Each pack
probed consumes another step. Multi-pack histories may hit `limit` well
before 16,384 ancestors. A five-second
monotonic deadline starts when the store opens. Checks run between operations
and cannot interrupt a blocked system call. Exhausting a budget gives `limit`.
Provide complete local objects. Unsupported layouts fail closed with
`unavailable` or `limit`, including Git's relative worktree pointer layout
(`worktree.useRelativePaths`), reftable refs, v1 indexes, more than 256
packs and packed-refs over 4 MiB. A malformed index can fail any packed
lookup that reaches it, including a lookup for an object in another pack.

Each random 256-bit snapshot binds owner, workspace, repository, commit, tree
and normalized manifest digest for 300 seconds. Opaque cursors seal the
remaining plan against that snapshot and request ID. Cache admission charges
retained manifest allocations and a 4 KiB overhead allowance per entry.
Limits are 16 snapshots per workspace within an owner, 32 MiB per owner
and 128 MiB overall. Only the requesting owner and workspace's oldest live
entries may be evicted. Admission returns `limit` if that cannot free enough space.
The cache holds only manifest metadata. Each page reopens the pinned commit,
trees and selected blobs so pruning fails explicitly even after a successful
read. The reader extracts all ranges for a file and drops its blob before
loading the next file. Moving HEAD never redirects a read.

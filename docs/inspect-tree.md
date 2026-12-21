# Read committed Git files

The inspector reads regular files from committed Git trees. **Uncommitted
edits are excluded**, including staged changes. The local JSONL command
provides standalone reads. The CLI and authenticated gateway also support
small graphs of manifest and bundle reads with durable receipts.

## Gateway configuration

Without `inspection`, the gateway omits `inspect_dag` from `tools/list`
and direct calls return `unavailable`. Add an explicit section to the gateway config
to enable the tool. This example fragment uses the local backend.

```json
{
  "inspection": {
    "state": "/srv/lkjyolo/private/inspection",
    "owners": {
      "local": {
        "workspace_id": "example",
        "grant_generation": 1,
        "repos": {"demo": "/srv/mounts/example"},
        "common_dirs": {}
      }
    }
  }
}
```

Use physical absolute paths to operator-controlled directories visible to
the gateway. Mount repository data read-only. The gateway checks directories
at startup and opens components without following links during inspection.
No workspace shell, bootstrap, CLI forwarding or implicit checkout is involved.
Keep the dedicated private state directory outside all mounts and inaccessible
to the workspace. The local token represents one owner named `local`.
For Coder use authenticated user IDs as owner keys and pin one workspace
UUID per owner. Each operation checks the selected workspace ID and its
ownership. A single-workspace route also checks the configured owner and
workspace name. Tool inputs cannot supply identity, paths to repositories,
generation or grants. Only aliases select repositories.

To change grants, drain the old gateway, update the configuration and restart
against the same inspection state. Increase the positive `grant_generation`
before changing trust domains, including when reusing a path. Never reuse a
generation. A change invalidates every graph for that grant. Removing one
alias or changing its path invalidates graphs using it. A lifetime lock
covers detached workers. Before serving, startup purges invalid and expired
results in transactions of up to 32 graphs. To revoke all grants and purge,
start once with the same state and `"owners":{}`. Omitting the entire
section disables access without opening the database. Loss of Coder access
blocks retrieval on the next check. Remove the corresponding configured
grant and restart to purge stored results.

### Submit and recover over MCP

Pass each of these objects separately as `inspect_dag` arguments. Submission
returns a state page as soon as work is admitted. Poll for a node cursor
before retrieving that result. Cancel only when the remaining work is unwanted.

```json
{"op":"submit","submission_id":"sample","nodes":[{"op":"manifest","id":"files","depends_on":[],"repo":"demo","revision":"HEAD","paths":["README.md"]},{"op":"bundle","id":"read","depends_on":["files"],"manifest":"files","ranges":[{"path":"README.md","offset":0,"length":1024}]}]}
{"op":"status","submission_id":"sample"}
{"op":"status","submission_id":"sample","cursor":"<node cursor>"}
{"op":"cancel","submission_id":"sample"}
```

The gateway requires `nodes` for submit and accepts a cursor only for
status. The discovery schema lists both fields as optional and describes
manifest and bundle as separate closed objects under the node's `anyOf`.
The gateway checks the operation, field combinations, duplicates and graph
constraints. For clients that require every property, send all four fields
and set unused ones to `null`. For example, a status poll becomes
`{"op":"status","submission_id":"sample","nodes":null,"cursor":null}`.
For compact calls, omit unused fields as shown above.

### Capacity and timeouts

* Set `permit_limit` between 2 and 256. One gateway permit remains available
  to status and cancel under ordinary load. Each graph retains one permit
  across its sequential nodes, including during disconnect or cancellation.
  Pre-authentication body reads have a separate bound of `permit_limit`.
  HTTP 429 means retry after backoff. Controls can also saturate each other.
* After authentication, two blocking submissions and four blocking controls
  can proceed concurrently. Callers wait at most two seconds for this stage,
  including workspace verification. A timeout does not abort a system call.
  A blocked task holds its capacity until it exits. Recheck status after
  `storage_busy` and retry the same ID and arguments if necessary.
* At startup the gateway raises the soft `RLIMIT_NOFILE` if needed to
  `512 + 2 * permit_limit`, or fails with the required value. Allow additional
  headroom for unrelated traffic and enforce connection limits at the proxy.
* Gateway maintainers should test with both a disconnected client and a
  stalled worker whenever changing admission. Count the worker until it
  releases the underlying resource. Check control access while it is stalled.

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
`Access` to `request` from the authenticated owner, workspace, generation and current
repository grants. Use `request_async` from Tokio. Six dedicated blocking
threads serve one shared inspector. Each owner can hold two of the six slots across
all workspaces, standalone reads and graphs. Excess work returns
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
recursive reference deltas. Both offset and same-pack reference deltas
reuse open descriptors. Only distinct packs on the active chain count
toward twelve. A miss or disappearing pack/index triggers at most one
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

Each random 256-bit snapshot binds owner, workspace, generation, repository, commit, tree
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

## Durable graphs from the CLI

Use `inspect-dag` to submit a single JSON graph on stdin, retrieve a receipt
or cancel work. The CLI waits for the creating run. A second process can
inspect or cancel it through the same private `--state` directory. For
example, from a regular checkout with a committed README, run

```sh
state="$(mktemp -d)"
inspect() {
    target/debug/lkjyolo --state "$state" inspect-dag --owner example \
        --workspace local --repo demo="$(pwd -P)" "$@"
}
inspect submit <<'JSON'
{"submission_id":"sample","nodes":[
  {"op":"manifest","id":"list","depends_on":[],"repo":"demo","revision":"HEAD","paths":["README.md"]},
  {"op":"bundle","id":"read","depends_on":["list"],"manifest":"list",
   "ranges":[{"path":"README.md","offset":0,"length":1024}]}
]}
JSON
inspect status sample
inspect status sample --cursor '<cursor from read>'
inspect cancel sample
```

The flags supply trusted identity and grants for this local pilot. Anyone
able to run the CLI as the state owner controls those flags. An embedding
service must build `Access` from authenticated identity and server configuration
on every call. Only manifest nodes select an alias. Use the same canonical
`--repo` and optional linked `--common-dir` bindings on every call. The
JSON has no authority fields. The database binds receipts to the workspace
and exact configured paths for the aliases used in that graph. Revoking or
changing a binding denies access. Historical results remain readable if
objects disappear or HEAD moves. Status never probes repository filesystems.
The local CLI uses generation zero. Rotate its workspace identity before
repurposing a path for a different trust domain.

### Admission and execution

* Limit the whole JSON document to 64 KiB. Supply 1–6 nodes with unique
  IDs, explicit `depends_on` arrays and the ID syntax above for node IDs,
  submission IDs and aliases. Unknown fields, unknown or repeated parents,
  cycles and missing grants fail before any node starts.
* Manifest inputs and object budgets follow the single-read rules above.
  Each manifest resolves independently when its turn starts. Name one
  manifest as a direct parent of each bundle. The graph supplies the tree
  and object IDs from that pinned parent. Select only its paths. Use
  1–16 ranges with the same offset and length rules, up to 192 KiB of
  requested lengths per bundle. Split larger reads into separate nodes.
  Validation checks static limits first. File sizes and repository-dependent
  limits are checked during execution.
* Each graph runs one ready node at a time in input order, skipping
  descendants of failures and continuing independent work. Its snapshots
  stay private to that run. Six graphs may be active per state directory,
  up to two per owner across workspaces. Share one inspector per service
  so standalone reads and graphs draw from the same six threads. Excess
  submissions return `limit` without consuming the ID.
* In Rust, `Inspector::submit` performs synchronous SQLite admission and
  returns a handle. Use `wait()` outside Tokio or await `receive()`.
  Dropping the handle detaches the caller. Use `dag::status` and
  `dag::cancel` separately. Run these short SQLite operations and admission
  off the async event loop. They need no inspector permit or Git I/O.

### Recovery

The key is (owner, workspace, submission ID). A SHA-256 digest of the typed JSON
ignores object key order and whitespace. Array order is significant.
Replays return current receipts, including while running. Changed typed
inputs under the same key give `conflict`. Different owners or workspaces
can use the same ID independently. Unknown and foreign receipts give `unavailable`.

One page lists all nodes in input order with `id`, `status` and `cursor`.
A non-null cursor retrieves a single saved result, including error details,
under the same identity, grants and submission ID. Results fit in 512 KiB
and can be read repeatedly. Nodes move from `pending` to `running`, then
`done` or `error`. Failed dependencies yield `skipped`. Cancellation
atomically marks unfinished nodes `cancelled`, preserves completed results
and discards late results. A blocked syscall can still occupy its slot
until it returns. If the worker process dies, the next access detects its
released file lock. Running nodes become `unknown` and pending nodes
become `skipped`. No node is automatically retried.

Status uses a WAL read snapshot. If an unfinished worker appears to have
lost its lease, recovery rechecks the lease under a writer transaction.
Control calls allow 750 ms for database contention. Worker writes allow
10 seconds. A prolonged storage failure can still leave a node `unknown`.
Retryable database or lock errors report `storage_busy` with `retryable:true`.
An unknown ID, foreign scope or missing grant gives `unavailable`.

### Storage lifecycle

Use private local storage with reliable file locks and SQLite WAL. Never
share live gateway state with CLI runs. The separate `dag.sqlite3` database
uses schema version 1. An existing unversioned pilot schema or unknown
version fails closed. Archive offline pilot data separately and use a
fresh directory. The existing `requests.sqlite3` journal is unchanged.

Each owner has 8 MiB across workspaces for serialized result payloads.
Admission reserves 512 KiB per node. Saving a result atomically exchanges
its reservation for its actual serialized size. The next writer reclaims
unused reservations on released leases. If space is insufficient a new
graph returns `limit` without taking its ID. Results expire seven days
after admission. A new admission prunes up to 32 expired inactive graphs.
An idle database may retain expired bytes until startup or admission.
Purging deletes nodes and cursors while retaining the submission key,
digest and grant metadata. Under the same binding, an identical replay
returns `expired` and changed inputs still give `conflict`.

Monitor total disk usage separately. Tombstones, metadata, SQLite pages,
WAL and backups are outside the payload quota. Logical deletion does not
guarantee erasure of physical media. Protect backups as file contents.
Deleting the database also deletes deduplication history.

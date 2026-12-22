# Discovery diagnostics

Record the installed wrapper version and binding, the actions the client offered,
the authenticated server contract, and any actual call outcome separately. An
absent binding or a filtered action can leave no trace in gateway or journal
data. Check the host first. Avoid changing OAuth settings to diagnose a missing
action. Keep the original request ID when recovering an uncertain operation.

## Compare contracts

Both plugin ZIPs contain `skills/manage-coder/references/tool-contract.json`.
The same object appears under `contract` in `lkjyolo tools`. For a fresh client
inventory, take the tools from authenticated `tools/list` or the actual offered
schemas if available. For each tool, retain its name and inputSchema, stripping
description fields recursively. Build an object with `tools` mapping names to
schemas and `protocol_versions` listing supported versions in server preference
order (from `server/discover`). Compute SHA-256 over compact UTF-8 JSON with
recursively sorted object keys and preserved array order. Encode as lowercase
hex. This measures advertised constraints. Prose, implementation behavior,
version labels and the client's choice of tool are outside the fingerprint.

Call `get_result` with this argument object, substituting the observed digest.

```json
{"mode":"capabilities","expected_fingerprint":"e69a4a92b40af5a2d9a40dca11b3cd7698eea237eb989d1595b7237281c1165a"}
```

The authenticated reply contains only `fingerprint`, `server_version`,
`workspace_version` and `compatibility` (`match`, `mismatch`, or `unchecked`
when the digest is omitted). A mismatch calls for comparing the tools,
required fields, constraints and versions separately. For example, check for
`list_sessions`, optional operation IDs and the `write_stdin.wait_seconds` enum.
A matching package and gateway can still have a filtered host action list.

The example digest covers the full seven-tool inventory from `lkjyolo tools`
and both plugin ZIPs. The gateway advertises [`inspect_dag`](inspect-tree.md)
only when the `inspection` section is configured. Without it, `tools/list`
and the capability check use the six-tool inventory with fingerprint
`47e10cb9701e4beb69e04d3cb16d2bb2a2ec1fc709206faebd0435a823314ab1`.
A mismatch against the full package is then expected. The presence of the
tool says nothing about a caller's grants. Recover DAG work through
`inspect_dag` status using the original submission ID and optional node cursor.

When checking a strict client, verify that conversion succeeds for every
tool and validate example requests against the converted schema. A client
can silently fall back to non-strict mode or make every field required.
Test each inspection operation against the gateway as well. It enforces
operation-specific fields that the discovery schema leaves optional.

A local server uses the running binary's version. Coder authentication still
runs, but this mode skips workspace lookup, shell, bootstrap and journal.
The gateway remembers the most recent CLI version seen on an ordinary response
for the authenticated user's route for up to five minutes. The cache holds at
most 256 entries keyed by a digest of the authenticated ID. A route change or
binary replacement can make the observation stale. A cold cache, expiry or an
older CLI without version metadata gives null. The value is self-reported,
and provides no proof of current workspace availability or identity.

## Interpret health counters

`/lkjyolo/healthz` exposes process aggregates. Compare samples only within
one gateway lifetime (`process_started_unix`, Unix seconds). The existing
`global_permit_refusals_total` counts capacity rejection before authentication.
With inspection enabled, ordinary calls can be refused one permit below the
limit to keep status and cancel available. The separate body reader limit
can also give HTTP 429 before admission without changing this counter.
An active graph retains its permit across disconnects. The `stages` counters
are independent and can change while sampling.

| Counter | Observation |
| --- | --- |
| discovery | Accepted initialize or server/discover |
| list_tools | Accepted tools/list |
| auth_ok | Authentication succeeded, including non-tool requests |
| auth_denied | Missing, malformed or rejected bearer, or denied identity |
| auth_error | Authentication backend error, including transport timeout |
| coder_posts | Outgoing Coder MCP HTTP POST attempts, including initialization |
| coder_429 | Coder HTTP 429 replies across authentication and dispatch |
| dispatch | Validated tools/call entered its blocking task, including capability checks |
| receipt_success | Gateway received a successful tool reply, excluding queued, running, error and unknown outcomes |

A nonzero shell exit can still have a successful receipt. A dropped HTTP
response can increment both dispatch and receipt_success. Aggregates cannot
identify a particular request, confirm client delivery, or explain host policy.
Use `get_result` with the original ID after a lost response. Never repeat an
uncertain mutation with a fresh ID.

## Coder rate limits

Each incoming request negotiates one upstream MCP session, authenticates
the caller and then discards that session when the request finishes. With
owned routing, a successful ordinary call uses six POSTs (initialize,
initialized, identity, workspace list, ownership check and workspace command).
An authorized inspection uses five. A capabilities check uses three.

An upstream 429 during authentication increments both `coder_429` and
`auth_error`. The gateway returns HTTP 429 with cause `coder_rate_limit`
and a numeric `Retry-After` in seconds (minimum one, fallback 60). No tool
ran. Wait for that interval before retrying. Later upstream throttles also
count toward `coder_429` and use the existing tool error path. They leave
`global_permit_refusals_total` unchanged. The gateway never replays a tool.

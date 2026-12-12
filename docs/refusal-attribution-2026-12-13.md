# Gateway permit-refusal attribution — 2026-12-13

`f54ba73` makes the gateway's global admission limit observable. A refusal returns
HTTP 429 with `error.data.cause=global_permit_limit`, `Retry-After: 1` and
`Cache-Control: no-store`. It also writes one `lkjyolo: gateway refusal {...}` line to stderr,
listing each holder's authenticated ID (null before authentication), a fixed tool or stage label,
and its age. `/lkjyolo/healthz` adds aggregate counts only. `permit_limit` is configurable
(1..=256, default 16). The production config does not set it, so the limit stays 16.

## Provenance before deployment

- Service `lkjyolo-gateway.service` in Incus `foundation/forgejo`, PID 231, started
  2026-12-11T19:03:18Z, 0 restarts.
- `sha256(/proc/231/exe)` = `ad7f5d001ea5faead9ae8b94879c3560323e9be3b3d1f8f04db95061a3e48eeb`,
  which matches the `5e31466` receipt (runtime 0.4.0, 2026-10-15).
- Log sink: `StandardOutput=journal`, `StandardError=inherit`, persistent journal in the container.
  Refusal lines appear under `journalctl -u lkjyolo-gateway`.
- The production gateway still ran `5e31466`. This deployment therefore also brings every
  gateway change on main since then: `list_sessions`, optional `request_id`, and JSON bodies for
  406 and 415 errors. The owner's workspace CLI already supports them.

## Deployment

- Build: `cargo build --locked --release -j 4` at `f54ba73`. fmt, Clippy (`-D warnings`) and
  76 normal tests passed. Binary SHA-256
  `71ed0becf22e8cb4f7d78f8b03b7ebf334ed7b3ca5c38b6de6c9589c3558238a`, requiring at most GLIBC 2.39
  (the container has 2.41). The build reproduced the earlier local build byte for byte.
- On the host, under `private/operations.lock`, the files are in the root-only directory
  `/root/lkjyolo-refusal-20261212T2336Z`: the previous binary (`lkjyolo-before`), the candidate,
  `SHA256SUMS`, `before.txt`, `after.txt` and `rollback.sh`.
- The candidate was pushed as `lkjyolo.new` and its digest checked. Starting it against the live
  config (preflight) parsed the config and stopped at bind with "address in use".
- The candidate was moved into place with an atomic rename. `lkjyolo-gateway` was restarted once,
  at 2026-12-12T23:38:56Z. The new PID is 47912 and `sha256(/proc/47912/exe)` matches the build.
- Config and unit hashes were unchanged (`4a67f4f2…89ba`, `da483f79…65dc`). NGINX and Forgejo
  kept PIDs 236 and 274.

## Acceptance

- Local and public `/lkjyolo/healthz` return `global_permit_limit=16`,
  `global_permits_in_use=0` and `global_permit_refusals_total=0`, with `no-store`.
- An unauthenticated public MCP POST returns 401 with the protected-resource metadata challenge.
- A ChatGPT stream's ordinary `exec_command` arrived 20 s after the restart and saved receipt
  `done`, exit 0.
- No saturation test was run against production.

## Rollback

On the physical host as root:

```sh
/root/lkjyolo-refusal-20261212T2336Z/rollback.sh
```

The script takes the host lock, verifies the saved binary's digest (`ad7f5d00…`), atomically
restores it, restarts only `lkjyolo-gateway` and prints health.

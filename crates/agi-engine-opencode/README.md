# agi-engine-opencode

OpenCode is AGI Mizar's fourth engine. This crate attaches to OpenCode's shared
local HTTP service and projects it onto the host's `Engine` trait:

- sessions, ordered messages, prompts, steer/queue, interrupt and compact;
- approvals and choice questions;
- model and permission catalogs;
- create, rename, archive, fork and projects-as-workspaces;
- activity, stats, usage, usage history and delivered files;
- the event supervisor that turns `/api/event` into `EngineEvent`s.

It also contains the development harness that first proved the two hard parts:
the stable `seq`/`turn` projection and the permission round trip.

## What it deliberately does not do

- It does not spawn a second `opencode serve`: that would fork the live state
  from the service the desktop/TUI use.
- It does not use `always` approvals from the remote path; the phone only sends
  `once` or `reject`.
- It does not advertise `session.settings` or `session.queue` yet. Those need a
  compare-and-set boundary OpenCode does not expose; the direct model and
  permission controls still work.
- It does not read or print an existing session in the probe.

## Live smoke test

```sh
cargo run -p agi-engine-opencode --example adapter_smoke
```

Creates one scratch session in a temporary directory, asks for a one-word reply,
prints the projected records/activity/usage, then sets the scratch session to
the `ask` preset and exercises one approval through `Engine::answer`. It archives
the scratch session at the end. It does not touch an existing session.

## Probe

```sh
cargo run -p agi-engine-opencode --bin opencode-probe -- --decision once
cargo run -p agi-engine-opencode --bin opencode-probe -- --decision reject
cargo run -p agi-engine-opencode --bin opencode-probe -- --seq ordinal
cargo run -p agi-engine-opencode --bin opencode-probe -- \
  --inspect <session-id> --seq timestamp
```

The probe is read/write only on a `ses_probe_*` scratch session. The password
comes from `~/.local/state/opencode/service.json` or an environment variable;
it is never accepted on argv and never printed.

## Caveats

- OpenCode's HTTP API is marked experimental; version drift needs a contract
  test and a clear "unsupported version" status.
- Scratch sessions leave a temporary project entry in OpenCode; deleting the
  session does not delete the project.
- `--inspect` is read-only but prints the first records' text, so use it only on
  a session you own.

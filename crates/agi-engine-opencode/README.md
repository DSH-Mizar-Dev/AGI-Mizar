# agi-engine-opencode — probe

This crate is a **read-mostly spike**, not an engine adapter yet. It is not
wired into `agi_protocol::engine::EngineId`; nothing in the desktop app or on a
phone can see it.

It answers the two questions that decide whether the adapter is worth building:

1. **seq/turn projection** — can OpenCode's ordered messages become AGI's
   `Record` stream with stable `seq` numbers when an assistant message grows or
   a second turn is appended?
2. **permission mapping** — can a `permission.asked` event become the host's
   approval card shape and be answered with `once` / `reject` over the local
   HTTP API?

## What the live probe does

- discovers the shared OpenCode service from
  `~/.local/state/opencode/service.json` (or `--url` + `OPENCODE_PASSWORD`);
- creates a scratch session in a temporary directory with exactly one extra
  rule, `shell: ask`;
- sends a prompt that asks the agent to run `printf opencode-probe-ok`;
- maps the permission request, checks it in `/api/permission/request`, and
  answers it with `once` or `reject`;
- sends a second prompt, then compares the first snapshot's `(message, part)`
  → `seq` map with the final one;
- re-sends the second prompt id to check OpenCode's idempotent message id;
- deletes the scratch session unless `--keep`.

It never lists or prints an existing session. The password is read from the
service file or an environment variable; it is never accepted on argv and never
printed.

## Run

```sh
cargo run -p agi-engine-opencode --bin opencode-probe
cargo run -p agi-engine-opencode --bin opencode-probe -- --decision reject
cargo run -p agi-engine-opencode --bin opencode-probe -- --seq ordinal --json
```

The exit code is 0 only when every check passes. A missing permission request is
a failure, because the mapping was not exercised.

For a standalone or remote server:

```sh
OPENCODE_PASSWORD='…' cargo run -p agi-engine-opencode --bin opencode-probe -- \
  --url http://127.0.0.1:4096
```

## Caveats

- The probe only covers messages and permissions. Forms, attachments, queue /
  settings CAS, model variants, and file preview are not exercised.
- `--decision reject` intentionally lets the turn fail; the probe does not
  require assistant text in that mode.
- The scratch session adds a temporary project entry to OpenCode. Deleting the
  session does not necessarily remove that project entry.

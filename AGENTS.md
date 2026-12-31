# PersonalJarvis — Public Source Agent Guide

This repository contains the public source snapshot of PersonalJarvis. Private
product plans, ADRs, deployment runbooks, security architecture documents and
agent profiles intentionally live outside this repository. Do not re-add them
here or infer missing operational details from older history.

Before changing code, inspect the current source, tests, manifests and CI
configuration. Keep changes narrow and avoid speculative infrastructure.

## Security boundaries

- `jarvis-policy` remains the authoritative capability and risk decision layer.
- Jarvis runtime, system-administration and other security-sensitive product
  actions require real device-signed, action-bound, unexpired approval; a
  Boolean approval flag or ordinary session is never sufficient.
- Owner-approved exception: local Home Node device enrollment/revocation may
  use freshly authenticated OS administrator authority through a narrow,
  root-peer-verified local IPC boundary. This is not an HTTP/session bypass,
  does not authorize agents, and does not relax signed approval for remote
  clients or other privileged actions. Core Admin remains unprivileged and
  must never receive the OS password; its five-minute inactivity lock remains.
- Owner-approved exception: autonomous on-chain trading defined in a private
  ADR may execute financial mutations without per-action approval, but only
  inside an unexpired trading mandate signed on a pinned owner device. The
  mandate is the only source of limits; no code, config, database write,
  learning step or agent may raise them. A dedicated signer holds the keys
  outside Core, agents and sandboxes, verifies the mandate and every
  transaction itself, and moves funds only through verified swaps or to the
  mandate's fixed sweep address. Execution stays disabled by default. LLM
  output never builds, approves or encourages a transaction. This exception
  covers no other agent, venue, asset or action.
- Owner-approved exception: copy trading of third-party trading signals onto
  WEEX USDT-M futures, defined in a private ADR, may place and manage orders
  without per-action approval, but only inside an unexpired copier mandate
  signed on a pinned owner device. Runtime signal parsing is deterministic and
  uses only a per-channel template the owner approved with a device signature;
  an LLM may propose a template at configuration time but never parses, builds,
  approves or encourages an order. A dedicated broker outside Core, agents and
  sandboxes holds the exchange keys, verifies the mandate and enforces its
  limits on every order; its key has no withdrawal or transfer permission. The
  simulation environment is the default; live trading needs a separately signed
  live mandate and an explicit host setting. This exception covers no other
  agent, venue, asset or action.
- Normal source-control and release-engineering operations in this repository
  (including editing, committing, pushing, tagging and dispatching CI/release
  workflows) are outside the Jarvis device-signing protocol. They still require
  explicit owner authorization proportional to their external impact, must
  preserve protected-branch/environment review, and never implicitly authorize
  a Home Node or production runtime mutation.
- Never expose secrets, private keys, tokens, credentials, full inherited
  environments or protected Core paths to an agent or sandbox.
- Preserve the sandbox, Core and `.git` protections, resource bounds, kill
  switches and security audit trail. Fail closed.
- Do not add public management, shell, database or internal-service endpoints.

## Verification

Run applicable checks before proposing a change:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all
cargo audit
```

Do not claim completion without reproducible verification.

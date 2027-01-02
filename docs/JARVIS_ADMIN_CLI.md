# Jarvis Home Node administration

## Source layout

The Rust administrator keeps command dispatch in `crates/admin/src/main.rs`.
Terminal capability/lifecycle support, the persistent Update Center, safe
agent-tree projection, versioned compatibility-helper resolution and tests live
in dedicated sibling modules. This keeps presentation state separate from the
trusted filesystem and process boundaries without introducing a second TUI
lifecycle.

The primary owner interface on a provisioned Home Node is the root-operated,
persistent administration console:

```bash
sudo jarvis
```

It provides Overview, Update, Health, Services, Agents, Models, Costs,
Credentials, Logs and System views in one Ratatui session. Opening a section
does not start a nested alternate-screen application. Direct commands remain first-class for
troubleshooting, automation and direct navigation:

```bash
sudo jarvis status
sudo jarvis health
sudo jarvis update --check
sudo jarvis update
```

`jarvis` is installed as a root-owned executable at `/usr/local/sbin/jarvis` by
the idempotent Home Node preparation/install flow. It does not grant Jarvis
Core, agents, Codex, or OpenSandbox any administrative authority.

On an interactive terminal, `sudo jarvis` opens Overview. `sudo jarvis status`,
`sudo jarvis health`, and `sudo jarvis update` enter their corresponding views
directly through the same application architecture. Press Esc to return, and
`q` or Ctrl-C to close at the root. Redirected output, `TERM=dumb`, `NO_COLOR`,
and `--json` remain plain and script-friendly. Bare non-interactive `jarvis`
requires an explicit command and never performs an implicit mutation. Bare
`jarvis --json` also fails with an explicit-command message rather than opening
a TUI.

Machine-readable read-only forms also include:

```bash
sudo jarvis --json health
sudo jarvis --json update --check
sudo jarvis --json update --status
sudo jarvis --json models list
sudo jarvis --json usage
sudo jarvis --json credentials list
sudo jarvis --json agents status
sudo jarvis --json logs core --lines 100
```

JSON mode rejects mutating updates and streaming `logs --follow`; it never
silently prompts or emits terminal control sequences.

`sudo jarvis version` reports the active release plus the independent Core,
admin CLI and installed Core Admin App component versions. Its `--json` output
retains the existing `admin_version` and `active_core` keys and adds explicit
component fields.

## Updates

```bash
sudo jarvis update                 # persistent Update Center on an interactive TTY
sudo jarvis update --latest         # explicit latest published stable release
sudo jarvis update --version v0.0.9
sudo jarvis update --check          # non-mutating; exit 2 means available
sudo jarvis update --status
sudo jarvis update --rollback       # asks for confirmation
sudo jarvis update --migrate v0.1.0 # schema-changing release; asks for the typed tag
```

The Update Center remains open while checks and trusted updater operations run.
It shows the active and latest stable releases, update availability, updater
timer state, rollback availability and the last result in the current session.
The status/check result also shows current and latest Core, CLI and Core Admin
App versions. A new verified bundle is offered when any of those components is
updated.
Use the arrow keys or `j`/`k`, Enter, Esc and `q`. Failed operations remain
visible until the owner returns to the overview or closes the screen. A
successful update or rollback replaces the CLI executable, so the TUI restores
the terminal, exits immediately, and prints the result in normal terminal
output. Run `sudo jarvis` again to use the newly active client. Bare
`jarvis update` is rejected outside an interactive rich terminal; automation
must select an explicit operation.

Explicit `--check` and `--status` never initialize Ratatui or an alternate
screen. They print stable inline output; their `--json` variants remain
machine-readable. Explicit `--latest`, `--version` and `--rollback` remain
available for reviewed automation and SSH workflows.

Inside the main console, Update Center is a view in the shared application
state machine. Its check, mutation and result states do not create a nested
Ratatui lifecycle. Transactional activation remains non-cancellable and owned
by the trusted updater helper.

Only GitHub Releases that are neither draft nor prerelease are accepted. The
existing verified-release protocol downloads the artifact and checksum over
HTTPS, validates archive layout and release manifest, preserves the previous
release, restarts Core, and waits for bounded readiness checks. A failed
activation restores the previous known-good release. The timer, `--latest` and
`--version` continue to refuse schema-changing releases; use the explicit
migration below.

`--check` and `--status` print a `Schema:` line computed from the published
component manifest against the active release: `unchanged`, `migration
required`, `unsupported transition` (the candidate does not list the active
schema fingerprint) or `unknown` (the manifest predates these fields). When a
migration is required, `--check` also prints the hint
`sudo jarvis update --migrate vX.Y.Z` on stderr.

Releases declaring `tooling.systemd_units: 1` also carry the exact ten
Home Node unit files as immutable `systemd-<unit-name>` artifacts. They and the
fixed unit manager are listed exactly once in `artifact-binaries.sha256`.
Activation validates every unit, preserves the installed canonical files,
atomically installs the candidate set, reloads systemd, restarts required
services in dependency order, and commits only after Core readiness succeeds.
Failure restores both `/opt/jarvis/current` and the previous canonical unit
set. A same-version `sudo jarvis update --version vX.Y.Z` reconciles drift from
that verified release instead of returning early.

The host ownership boundary is:

```text
/opt/jarvis/releases/vX.Y.Z/    immutable, verified release artifacts
/opt/jarvis/current             active release symlink
/etc/systemd/system/jarvis-*    installed copies of release-owned unit policy
/etc/systemd/system/*.d/*.conf  administrator-owned overrides (never deleted)
/etc/jarvis/                    protected configuration and credentials
/var/lib/jarvis/                persistent state
/run/jarvis-*                   ephemeral systemd-managed runtime state
```

Security/lifecycle directives in administrator drop-ins (for example
`ExecStart=` or `ProtectSystem=`) are incompatible with managed activation and
fail with the exact drop-in path. Benign tuning is retained. Releases predating
the capability remain inspectable. Once managed units are active, an old
release without its own exact unit artifacts is not offered as a normal future
rollback target; the updater never invents historic unit contents.

The verified release also contains `install-home-node-core`, so the supported
fresh-install step consumes its own unit artifacts after staging:

```bash
sudo /opt/jarvis/releases/vX.Y.Z/install-home-node-core \
  /opt/jarvis/releases/vX.Y.Z
```

The higher-level setup command may still prepare identities, secrets and
SurrealDB, but it no longer supplies the production unit bytes. Routine
upgrades need neither a Git checkout nor files below `deploy/`.

For the one-time transition from a release whose already-installed updater
predates `systemd_units`, run the normal version command twice. The first
verified activation installs the new updater; the second recognizes the same
active version and atomically reconciles its units:

```bash
sudo jarvis update --version vX.Y.Z
sudo jarvis update --version vX.Y.Z
sudo jarvis health
```

No file is copied from a checkout and no arbitrary repair path is accepted.
All subsequent releases install binaries and units together in one updater
transaction; same-version invocation remains the supported drift repair.

The update source is a root-owned `/etc/jarvis/updater.env`; it is created by
setup and is never taken from the invoking shell environment. A release carries
the versioned Rust admin binary and updater helper alongside Core. After Core
readiness succeeds, those two tools are staged and activated together from the
already checksum-verified artifact.

The installed release receives a root-owned `release.verification` marker only
after the downloaded archive passes its published SHA-256. Explicit rollback
activates the historical Core, Rust CLI and updater helper as one unit. If
readiness or tooling activation fails, the previous symlink, Core and tooling
are restored before the operation reports failure.

The trusted helper enumerates rollback candidates for the Update Center and
reports version, current/verified state, rollback eligibility and a bounded
reason. It independently validates the managed-root path, stable tag,
manifest, verification marker, expected binaries/tooling, ownership,
permissions and schema compatibility. Invalid historical releases are shown as
unavailable or skipped; they cannot mask a valid target or block an unrelated
future update.

Releases installed by an updater older than v0.0.14 may lack that persisted
marker even though the legacy updater verified the published checksum. On the
first later mutating update or rollback, the current and immediately previous
release are migrated once: the updater revalidates their exact manifests,
required executables, root ownership and non-writable immutable layout, then
atomically records a manifest-bound legacy marker. Read-only check/status
commands never mutate this state, and unrelated historical directories are
never promoted by this compatibility path.

### Legacy v0.0.10 mixed-tooling recovery

Old installers could activate a new Core while leaving the old shell admin
helper in place. To cross that one unavoidable boundary, install a release that
contains `migrate-installed-tooling` with the legacy updater, then run the
verified binary directly once:

```bash
sudo env JARVIS_UPDATE_REPOSITORY=HawkeyNL/PersonalJarvis \
  jarvis update --version vMAJOR.MINOR.PATCH
sudo /opt/jarvis/current/jarvis migrate-installed-tooling
sudo jarvis update --check
```

The migration atomically installs only the CLI and updater bundled in the
active verified release and writes `/etc/jarvis/updater.env` as `root:root
0600`. Thereafter normal updates need no repository environment variable.

### Core settings file (core.env)

Each release ships `core.env.template`: every setting Core reads, in
sections, with its built-in default as a commented line (`# JARVIS_KEY=value`)
and secrets only as pointers to `/etc/jarvis/secrets/*.env`. Every feature
switch is off by default. Lines that start with `#:` belong to Jarvis; every
other line belongs to the owner.

When the candidate declares `tooling.core_env_template`, the updater runs the
candidate's `jarvis env merge` after installing the systemd units and before it
restarts Core. Merge adds only the settings `/etc/jarvis/core.env` lacks, as
commented, off lines with their explanation, and never changes, uncomments or
removes a line. A key counts as present when it is set, commented or has a
secret pointer. If merge refuses (for example CRLF line endings, an `export`
prefix, leading whitespace, a duplicate key or a wrong mode), the updater
prints a warning, leaves core.env untouched and continues the update. Fix the
file, then run `sudo jarvis env merge`. The timer-driven `jarvis-updater.service`
keeps `/etc/jarvis` read-only, so there merge always warns; a manual
`sudo jarvis update` merges. The release that first ships merge is
installed by an updater without it, so run merge or tidy once by hand after
that install.

```bash
sudo jarvis env tidy --check  # read-only: missing, retired and unknown keys
sudo jarvis env tidy          # masked diff, then Apply? [y/N]
sudo jarvis env merge         # add missing settings now
```

`tidy` rewrites the file once in template order: your comments stay with their
setting, keys Core does not read go to "Other", and loose comments go to
"Owner notes". `#:` lines belong to Jarvis and are rewritten from the
template. Its diff masks every value and every comment. Output names keys
only, never values.

Never put a comment on the same line as a value. systemd keeps
`JARVIS_X=false # note` as the value `false # note`, while bash strips it, so
the services would disagree. Put the comment on its own line above the
setting. For the same reason merge and tidy refuse a file with text after a
closing quote, a quote inside an unquoted value, a backtick or `$(`, and a
comment that ends in a backslash (systemd before v254 continues it onto the
next line); the error names the line.

Every write first saves `/etc/jarvis/core.env.bak-<UTC time>` (`root:root
0600`; the newest five are kept). If core.env changed while the command ran,
nothing is written. To restore a backup:

```bash
sudo flock -n /run/jarvis-admin-config.lock sh -c "install -o root -g jarvis -m 0640 /etc/jarvis/core.env.bak-<time> /etc/jarvis/.core.env.restore &&
  mv -f /etc/jarvis/.core.env.restore /etc/jarvis/core.env || { rm -f /etc/jarvis/.core.env.restore; exit 1; }"
sudo systemctl restart jarvis-core
```

A release rollback (`sudo jarvis update --rollback`) needs no core.env undo:
merge only adds comments. The rollback also runs merge, with the target
release's template when it ships one; that is harmless for the same reason.

## Models and credentials

TypeSafe Jev can act as the optional first-pass task classifier for ordinary
`auto` chat. Configure it through the existing hidden-TTY, root-owned
credential path:

```bash
sudo jarvis credentials set jev
sudo jarvis credentials test jev
sudo jarvis --json credentials list
```

The credential is stored only in `/etc/jarvis/secrets/jev.env` as
`JARVIS_LLM_JEV_API_KEY`, with the same `root:jarvis 0640` boundary as other
provider secrets. The metadata-only test calls TypeSafe's authenticated
`GET /v1/models`; it does not run a paid classification. When configured,
Core calls the official `POST /v1/systemone` endpoint with at most the latest
4 KiB user turn and a fixed, typed task-choice question. It never sends the
persona, conversation history, protected files, keys or agent prompts to Jev.

Jev's high-confidence choice can select quick answer, ordinary conversation,
research, coding or action-request *routing*. It never names an executable or
model and cannot approve a side effect. The existing root-controlled model
allowlist, budget and signed-action policy remain authoritative. Coding and
host actions still need their existing signed approval and trusted broker;
this classifier does not execute them. Low confidence, timeout, invalid
response, oversized input or an exhausted budget leave the prior deterministic
router in place. Explicit owner-selected Deep/Research/Fast modes and an
owner-pinned conversation or default brain are not overridden. Jev
classification is separately metered using the existing
unknown-metered-price conservative fallback, not a claim about the final
invoice. Jev is not added to the owner-enabled chat-model catalog.
To let Jev choose among eligible models, leave the app's default and
conversation brain selection on **Auto**; pinning either brain deliberately
keeps that owner choice ahead of Jev.

```bash
sudo jarvis models list
sudo jarvis models refresh
sudo jarvis models enable openai-api gpt-4o-mini
sudo jarvis credentials set huggingface
sudo jarvis credentials test huggingface
sudo jarvis models refresh huggingface
sudo jarvis models list huggingface
sudo jarvis models providers huggingface openai/gpt-oss-20b
sudo jarvis models set-route huggingface openai/gpt-oss-20b cheapest
sudo jarvis models enable huggingface openai/gpt-oss-20b
sudo jarvis credentials list
sudo jarvis credentials set openai
```

Plain, interactive and JSON model listings all include exact reviewed input,
cached-input and output prices per million tokens when known. Unknown remote
model IDs are labelled `unknown`; local models are labelled `local`. All three
presentations use the same typed pricing projection consumed by Core Admin.
Owner pricing entries take precedence over reviewed coverage shipped in the
active verified release.

Hugging Face uses `https://router.huggingface.co/v1` for metadata and
OpenAI-compatible chat. Its base model is the owner-authorized identity; the
HF inference route (`auto`, `fastest`, `cheapest`, `preferred`, or a currently
discovered live provider id) is stored separately. Selecting a route does not
enable a model. Dynamic routes use the highest complete live-provider price as
a conservative preflight estimate. If any eligible price is unavailable,
Jarvis reserves against the maximum accepted HF catalog-price ceiling, which
normally makes the request fail closed under the owner budget rather than
guessing a cheap price. Provider invoices remain authoritative.
Usage telemetry retains the non-secret base model, requested HF route and cost
classification. The actual inference provider remains `unknown` unless the HF
API reports it through a stable documented field; Jarvis never guesses it.

The bounded rich HF catalog is stored separately at
`/etc/jarvis/huggingface-catalog.json` as `root:jarvis 0640`. It contains only
model/provider metadata, never the token. The root model policy remains the
authorization source. New discoveries always start disabled.
The opaque token is stored only as
`JARVIS_LLM_HUGGINGFACE_API_KEY=…` in
`/etc/jarvis/secrets/huggingface.env`; `credentials test` performs only an
authenticated bounded `GET /v1/models` probe and never generates tokens.

Monthly aggregate telemetry is available through:

```bash
sudo jarvis usage
sudo jarvis --json usage
```

It includes request and token totals, daily/provider/model breakdowns,
estimated spend and latency p50/p95 (over calls with a measured latency).
`fallbacks` counts the failed router attempts that preceded each recorded
reply. A model call that produced no reply is recorded as one request with no
tokens and no cost, so it never consumes the monthly budget (a failed Jev
intent call was sent and keeps its conservative estimate); `failures` and
`failures_by_category` count those calls by a fixed category (`timeout`,
`rate_limited`, `plan_limit`, `auth`, `unavailable`, `refused`,
`tool_use_refused`, `model_unavailable`, `other`), never by provider text.
Because the routed provider is unknown after a failure, such a row names the
owner's pinned provider and model, or `router`/`unknown`, and its own failed
attempts are not counted as fallbacks. Per-agent usage (`by_agent`) stays
`null` ("not measured"), never a measured zero: no Core path makes a model call
on behalf of a registered agent yet. The same data is available as the persistent
Costs view in `sudo jarvis`. Core refreshes the snapshot at startup, after metered requests
and periodically so a temporary database failure can recover without an extra
model call. The snapshot is bounded, root-controlled and contains no
prompts, replies, credentials or request identifiers. Provider invoices remain
authoritative. Calls made before token collection was introduced cannot be
reconstructed, and a provider that reports no token metrics contributes no
invented token count.

The command delegates to the existing root-managed policy and credential
helpers. A provider key never enables a model on its own. Credential input is
accepted only from the controlling TTY and is never accepted in an argument,
printed, or written to the journal.

The integrated Credentials view intentionally displays configuration status
only. Set, test and remove remain explicit trusted commands so secret input is
handled through `/dev/tty`; no credential value is stored in TUI state or
captured child output.

### Database password file

New installs keep Core's database password in
`/etc/jarvis/secrets/surreal.env` (`root:jarvis 0640`), not in `core.env`.
`jarvis-core.service` and `jarvis-config-broker.service` load it right after
`core.env`, so it wins when both are set. Older installs keep working with
the password in `core.env`. To move it once, after installing a release that
loads `surreal.env` (no command prints the value):

```bash
# 1. Copy the line into the secret file and check that Core still starts.
sudo install -o root -g jarvis -m 0640 /dev/null /etc/jarvis/secrets/surreal.env.new
sudo sh -c "grep '^JARVIS_SURREAL_PASSWORD=' /etc/jarvis/core.env > /etc/jarvis/secrets/surreal.env.new"
sudo grep -c '^JARVIS_SURREAL_PASSWORD=.' /etc/jarvis/secrets/surreal.env.new  # must print 1
sudo mv /etc/jarvis/secrets/surreal.env.new /etc/jarvis/secrets/surreal.env
sudo systemctl restart jarvis-config-broker jarvis-core && sudo jarvis health

# 2. Remove it from core.env, keeping a root-only copy until Core is healthy.
sudo install -o root -g root -m 0600 /etc/jarvis/core.env /etc/jarvis/core.env.before-surreal-move
sudo flock -n /run/jarvis-admin-config.lock sed -i '/^JARVIS_SURREAL_PASSWORD=/d' /etc/jarvis/core.env
sudo stat -c '%U:%G:%a' /etc/jarvis/core.env  # must print root:jarvis:640
sudo systemctl restart jarvis-config-broker jarvis-core && sudo jarvis health
sudo rm /etc/jarvis/core.env.before-surreal-move
```

Rollback after step 1: `sudo rm /etc/jarvis/secrets/surreal.env`, then restart
both services.

Rollback after step 2, and **before rolling back to a release older than the
one that loads `surreal.env`** (its units do not read that file, so Core would
start without a password): put the line back in `core.env`, then restart both
services. The updater refuses that rollback while `core.env` has no
non-empty `JARVIS_SURREAL_PASSWORD=` line.

```bash
sudo flock -n /run/jarvis-admin-config.lock sh -c "cp -p /etc/jarvis/core.env /etc/jarvis/.core.env.restore &&
  grep '^JARVIS_SURREAL_PASSWORD=' /etc/jarvis/secrets/surreal.env >> /etc/jarvis/.core.env.restore &&
  mv -f /etc/jarvis/.core.env.restore /etc/jarvis/core.env || { rm -f /etc/jarvis/.core.env.restore; exit 1; }"
sudo stat -c '%U:%G:%a' /etc/jarvis/core.env  # must print root:jarvis:640
sudo systemctl restart jarvis-config-broker jarvis-core && sudo jarvis health
```

## Memecoin paper trader

```bash
sudo jarvis memecoin init-profile [--force]
sudo jarvis-credentials set market-data
sudo jarvis-credentials status market-data
```

`memecoin init-profile` writes the owner's default paper profile to
`/etc/jarvis/memecoin-paper.json` (root, the group of `/etc/jarvis`, `0640`).
It validates the staged file with Core's own parser before moving it into
place, never replaces an existing profile without `--force`, and refuses a
symlink. `set market-data` reads two Solana RPC URLs and an optional Jupiter
key with hidden input, checks them against the market-data allowlist, probes
each RPC with a read-only `getSlot`, and saves
`/etc/jarvis/secrets/market-data.env` only when both answer. `status` prints
set/empty per key. Neither command restarts Core or turns the trader on; see
[MEMECOIN_PAPER.md](MEMECOIN_PAPER.md#enabling-it-owner). The trader is
paper only: it has no wallet, signer or execution path.

## Private agents

```bash
sudo jarvis agents status
sudo jarvis agents check
sudo jarvis agents update
sudo jarvis agents rollback
```

The private repository credential remains confined to the root-only private
agent updater. The Core, agent bundle, Codex and OpenSandbox do not receive it.
Agent rollback may only select a validated immutable bundle already under
`/var/lib/jarvis/agents/releases`.

`update` restarts Core after activating a bundle and rolls back when Core does
not become ready. `sudo systemctl reload jarvis-core.service` instead re-reads
the active bundle without a restart: a bundle that fails to load leaves the
previous one in use, and the Health page (`GET /v1/system/services`,
`agent_registry`) shows its `bundle_id`, `generation` and `degraded` flag.

### Signed agent updates

By default the updater deploys the tip of `PersonalJarvisAgents` `main`, so
anyone who can push to `main` can change the agents on the Home Node. Require
an SSH signature from an allowlisted key instead:

1. Sign the commits that become the tip of `main` with your SSH key
   (`git config commit.gpgsign true`, `gpg.format ssh`, `user.signingkey`).
   Merges made in the GitHub web UI are signed by GitHub, not by you, so merge
   locally with `git merge -S` (or sign a final commit) and push.
2. On the Home Node, as root, create the OpenSSH `allowed_signers` file
   (one line per key: `<email> <key-type> <public-key>`):

   ```bash
   sudo install -o root -g root -m 0644 allowed_signers /etc/jarvis/private-agent-allowed-signers
   ```

3. Keep the checkout in a root-owned path that no other user can write,
   for example `/var/lib/jarvis-agents-source` (root, 0700). With signing
   required the updater refuses a checkout below a directory such as
   `/var/lib/jarvis`, which Core owns.
4. Add `JARVIS_PRIVATE_AGENT_REQUIRE_SIGNED=true` to
   `/etc/jarvis/private-agent-updater.env`.

`sudo jarvis agents check` then prints `Signed: verified` or
`Signed: untrusted`. An untrusted tip is never fast-forwarded or bundled, and
the current bundle stays active. The signature of the tip vouches for the
history it fast-forwards over. Remove the setting to return to unsigned
tracking of `main`. To retire a key, delete its line: a `valid-before`
option is checked against the commit date, which the committer chooses.

### Persona

```bash
sudo jarvis persona status [--json]
sudo jarvis persona install [--expect-sha256 <sha256> [--yes]]
sudo jarvis persona rollback --to <sha256> [--yes]
sudo jarvis persona validate < candidate.md
```

`status` shows the SHA-256, size and time of the installed persona, of the
candidate in the private checkout's current commit (with its signature state)
and of the versions in the root-only history. It never prints persona text.

`install` takes the persona from the private checkout's current commit; edits
reach that checkout as signed commits through the private agent updater. The
commit must be signed by a key in the allowed signers file (see "Signed agent
updates"), even when the agent updater itself does not require signing, and
the checkout must be root-controlled. The persona must be valid UTF-8 of at
most `PERSONA_MAX_BYTES` (32 KiB, in `crates/privileged/src/persona.rs`), start with a `# ` heading, contain no control characters other
than tab and line endings and no invisible bidirectional or zero-width
formatting characters, and contain nothing that looks like a key or token.
Only SSH signatures count; OpenPGP and X.509 signatures are never accepted.
The installer is then bound to that exact SHA-256: if the working tree differs
from the signed commit, nothing is installed. `--yes` requires
`--expect-sha256`, copied from `status`.

`rollback --to` accepts only the full SHA-256 of an intact, valid version in
the history. The history keeps the ten most recently used versions.

Both restart Core and wait for `/readyz`. When Core does not become ready, the
previous persona is restored and Core restarted again; the command still fails
and says whether the restore worked. Each change is recorded in the system log
(tag `jarvis-persona`) with the old and new SHA-256 before anything changes;
if that record cannot be written, nothing changes.

Core Admin's Persona page runs `install --expect-sha256 <hash> --yes` and
`rollback --to <hash> --yes` through its root broker, with the hash the owner
confirmed in the GUI.

Core reads the persona once at startup and checks its content with the same
validator: it opens `JARVIS_LLM_PERSONA_PATH` without following a symlink,
requires a regular file, reads at most `PERSONA_MAX_BYTES` plus one byte and
logs only the path, SHA-256 and size. In production the file must also be
root-owned and not writable by group or others (the installer sets
`root:jarvis 0640`). In production a missing, empty, oversized or invalid
persona, a symlink, a non-regular file or an unsafe owner or mode stops Core
from starting; the error names the problem, never the content. Development and
test environments fall back to a built-in persona instead. `status` reports
the same problems, including a persona writable by group or others, and the
protected installer refuses content that fails `sudo jarvis persona validate`
(which reads a candidate from standard input and prints only the problem).
The installer accepts only a root-owned validator that group and others cannot
write, and stops with "release predates persona validation" when the installed
`jarvis` is older than this subcommand; setup checks the release's
`tooling.persona_validate` flag for the same reason.

**Upgrade note (persona check).** Before installing the release that adds
this startup check, run:

```bash
sudo jarvis persona status
sudo stat -c '%U:%G:%a' /etc/jarvis/Jarvis.md
```

and confirm the `Installed` line shows a persona marked `valid` and the mode
is `root:jarvis:640`; `status` from earlier releases does not check the mode.
A persona installed by `jarvis persona` or the protected installer already has
it. Otherwise Core will not start after the update; fix the persona with
`sudo jarvis persona install` or `rollback` first.

Destructive operations prompt only on a controlling TTY. In automation they
fail closed unless their explicit `--yes` option is supplied. Credential input
is never rendered by the TUI or emitted in JSON.

## Diagnostics

### Local Laya classifier

`sudo jarvis laya status|install|enable|disable|mode <off|shadow|primary>`
installs the hash-pinned local Laya runtime and turns it on or off. Details,
sizes and the trust rules are in [LAYA_INTENT_ROUTING.md](LAYA_INTENT_ROUTING.md).

### Disk housekeeping

`sudo jarvis housekeeping status [--json]` shows which old Core releases and
app-update generations would be removed, their sizes, disk free and the last
run. `run` is a dry run; `run --apply` deletes. Exit status 75 means an update,
backup or app sync holds a lock. Rules, the opt-in daily timer and what is
never touched are in [HOUSEKEEPING.md](HOUSEKEEPING.md).

### First-device activation code

`sudo jarvis account activation-code --allow-cidr <private-device-ip>/32`
prints a random, case-sensitive 12-character code in the controlling terminal.
The alphabet uses uppercase letters and digits without `I`, `O`, `0` or `1`.
Codes expire after ten minutes and are only valid within the explicitly allowed
private network. Only their SHA-256 verifier is persisted. First-account
activation is one-time; generating another code does not reset enrollment.
Never send codes through command arguments, redirects, logs or support messages.
The account password is separate and must be at least 15 characters. Older
hexadecimal activation codes remain supported by the verifier and clients.
After activation, pin the new device for privileged changes with
`sudo jarvis devices trust <device-uuid>` (see
[Trusted device keys](#trusted-device-keys-for-privileged-changes)).

### Forgotten account password

A forgotten account password is reset from a signed-in iOS, Android or macOS
approver device ("Forgot password?") and confirmed here:

```bash
sudo jarvis account recovery status            # pending id, device, expiry
sudo jarvis account recovery confirm <request-uuid>   # asks; or --yes
sudo jarvis account recovery deny <request-uuid>
```

The device signs a `password-reset` approval after a biometric prompt; the new
password reaches Core only as its Argon2 verifier. Nothing changes until local
root confirms the request shown on that device. A request expires after 15
minutes; there is one pending request at a time, at most three signed requests
per day and one completed recovery per seven days. Confirming sets the new
password, ends every session and cancels pending pairing, unlock and account
requests. Only confirm a reset you started yourself.

Starting a recovery needs a live session on that approver device: the app
requests and signs the reset over the authenticated API. If no approver device
is still signed in (every session ended or expired, and a new login would need
the forgotten password), there is no reset path. The local-root fallback is to
revoke the device (`sudo jarvis devices revoke <device-uuid>`) and pair it
again with local approval (see
[Local device administration](#local-device-administration)), but that pairing
request still asks for the existing account password: it restores a lost or
broken device, not a forgotten password.

### Schema-changing releases

Routine `update --latest` and `update --version` intentionally refuse a changed
database schema. A release may authorize a migration only from the exact schema
fingerprints listed in its manifest (`schema_migration.from_sha256`). This is
not a generic override and is never invoked by the timer.

```bash
sudo jarvis update --migrate v0.1.0        # typed confirmation of the exact tag
sudo jarvis update --migrate               # latest release; interactive only
sudo jarvis update --migrate v0.1.0 --yes  # reviewed automation; tag required
```

The command runs in two steps and does not hold the administration config lock:

1. The installed updater runs `--stage vX.Y.Z`: it downloads the release over
   the normal verified path, checks that the candidate authorizes a migration
   from the active schema fingerprint, writes the verification marker and moves
   the release into `/opt/jarvis/releases/vX.Y.Z` without stopping or
   activating anything. Staging is idempotent. A same-schema release is refused
   (use `--version`). An existing but invalid release directory is reported by
   path and must be removed by the owner; it is never deleted automatically.
2. After the owner types the exact tag, the CLI checks that
   `/opt/jarvis/releases/vX.Y.Z/update-core-release` is a root-owned regular
   file that is not group- or other-writable and resolves inside the release
   root, then runs **that candidate's** `--migrate-staged vX.Y.Z`.

Exit status 75 means another update or backup holds the updater lock; the
release stays staged and the same command can simply be rerun. `--json` is
refused for this mutation.

The Core Admin App offers the same action when `Schema` is `migration
required`. Its confirmation stays disabled until the exact tag is typed, and
the migration runs through `pkexec` under the `com.hawkeynl.jarvis.core.migrate`
PolicyKit action (`auth_admin`, never `_keep`): the OS password is requested
again even while the application session is unlocked.

Integrity caveat: the archive SHA-256 comes from the same GitHub release as the
archive. It proves the download is intact and matches the published release,
not that the release was signed by the owner.

`/usr/local/libexec/jarvis/stage-core-release` is for fresh-host bootstrap only.
Do not use it to stage a migration on an installed Home Node; use
`sudo jarvis update --migrate` instead. Do not copy individual binaries into
the active release or bypass the candidate acceptance process.

Schedule a maintenance window and close connected clients. The migration checks
free space for the snapshot before stopping anything, then stops Core and the
fixed production SurrealDB service, checks that
the database container stopped, creates a root-only cold snapshot, verifies the
copied bytes, then activates matching binaries, units and PolicyKit policy.
The database's own storage version and container image are not upgraded here.

On failed activation, the original database snapshot is restored before the old
Core is restarted. Both the snapshot and failed candidate database are retained
privately for recovery; neither is a downloadable artifact. Snapshot creation
failure does not replace the original database. If recovery itself fails, do not
keep retrying: preserve the reported recovery files for local owner inspection.

After successful activation, the backup is marked committed. A later ordinary
rollback across schema fingerprints remains refused. Restoring an older database
can lose new messages and resurrect revoked sessions/devices: it requires a
separate, explicitly planned disaster recovery procedure, not an automatic
binary rollback. Power loss/SIGKILL recovery is likewise a local operator task;
the controlled rollback tests cover reported activation failures, not arbitrary
host/storage failure. Keep a separately verified owner backup before maintenance.

### Subscription worker socket

```bash
sudo jarvis accounts worker enable claude
sudo jarvis accounts worker disable claude
```

`enable` refuses unless the active release declares
`tooling.subscription_workers = 1`, the Claude login is `connected` and the
Claude runtime is inside the reviewed version contract; then it runs
`systemctl enable --now jarvis-claude.socket`. Turn off extra usage on
claude.ai (or set its limit to 0) first: Jarvis cannot verify that setting.
`disable` disables the socket and stops active Claude runs; the login stays.
Codex is refused. Core Admin's Accounts & keys page runs the same commands
through `pkexec` under the `com.hawkeynl.jarvis.accounts` PolicyKit action
(`auth_admin`, never `_keep`). See `docs/SUBSCRIPTION_WORKERS.md`.

### Local device administration

Core Admin's Devices page uses local operating-system administrator authority,
not a remotely enrolled device identity. The GUI remains unprivileged. Its
existing five-minute inactivity lock is retained; each approve, deny or revoke
action additionally requests administrator authentication through PolicyKit.
Passwords are never passed through Vue, command arguments or the local protocol.
The packaged action uses `auth_admin`, not the cached `auth_admin_keep` policy.
Administrator-installed PolicyKit rules remain part of the host trust boundary.

The corresponding recovery/SSH commands are:

```bash
sudo jarvis --json devices list
sudo jarvis --json devices pending
sudo jarvis devices approve <request-uuid> --fingerprint <displayed-fingerprint>
sudo jarvis devices deny <request-uuid>
sudo jarvis devices revoke <device-uuid>
sudo jarvis devices trust <device-uuid>
sudo jarvis devices trust --all-active
```

Check the pending fingerprint against the requesting device before approving.

A pairing request (`POST /v1/auth/pairing/requests`) needs the owner's
stored account password. An owner without one, such as a development-enrolled
setup, gets `403` with `"code": "pairing_password_not_set"` and must first set
a password from an active iOS, Android or macOS device. An owner without a
password who has no such device cannot set one, so Core still accepts a request
without a password check for them, sends no push for it, and only
`jarvis devices approve` can approve it. Each pending request also records the
candidate's IP address, `User-Agent`, and the optional `app_version` and
`model` it sent; `devices pending` lists them with control and bidi
characters escaped. These are unauthenticated hints for the approver, not proof
of identity; the full key fingerprint is what binds the approval, and apps
show the fingerprint they compute from the candidate key themselves.

- The IP address is the client address the reverse proxy reports (the last
  `X-Forwarded-For` entry). Behind the Unix-socket proxy that is Caddy's own
  view of the client.
- Clients may send `app_version` and `model` only to a Core that accepts
  them (this release or newer). An older Core rejects the unknown fields with
  `422`, so the apps check the Core version first.
- Core deletes unapproved pairing requests, and clears these details from
  approved ones, one day after they expire. Deleted rows can remain in database backups and pre-migration
  snapshots until those are removed, and in SurrealDB's on-disk (RocksDB)
  files until it compacts them.

Revocation invalidates the device's sessions and realtime connections. Revoking
every device does **not** reopen first-device activation or reset the account
password. These commands are not a lost-password recovery mechanism.

After the last device is revoked, an already activated account can submit a new
pending pairing request with its existing account password. The request alone
does not activate a device or issue a session. With no active signing device
left, the owner must approve it through the local OS-authenticated Devices page
or the root-peer CLI above, after checking its fingerprint. First-device
activation remains permanently closed; do not erase database activation state
or generate another bootstrap code to recover a revoked device.

The fixed local Unix socket accepts kernel-verified root peers only. It is
created inside Core's systemd-managed `RuntimeDirectory=jarvis-core-admin`;
matching Core unit policy and the Core Admin PolicyKit package are required.
There is no new TCP listener, HTTP administrator endpoint or arbitrary command
executor. Remote client approvals still require their action-bound device
signature. The existing CLI `sudo` authentication policy is unchanged.

```bash
sudo jarvis services status
sudo jarvis logs core --lines 100
sudo jarvis logs updater
sudo jarvis logs agents-updater --follow
```

Log targets are allowlisted; the command is not a generic `journalctl` or
`systemctl` passthrough. For the full command list use `sudo jarvis --help`.
The previous `jarvis-models`, `jarvis-credentials`, and private updater helpers
remain compatibility/internal fallbacks, but normal owner operations should use
`sudo jarvis ...`.

#### Trusted device keys for privileged changes

As defense in depth, the root configuration broker (model policy and routing
changes) and the Codex broker do not rely on Core's database alone for the
approving device's key. They accept an owner approval only when the device
signature verifies against the device's current database key **and** that key
is pinned for the device in `/etc/jarvis/trusted-device-keys`.

The file is `root:jarvis 0640` (the non-root Codex broker reads it through its
`jarvis` group; Core can read it but not change it). Each line is
`<device-id> <public-key>`: the lowercase hyphenated device UUID and the
lowercase hex Ed25519 key as Core stores it. Blank lines and `#` comments are
allowed. The brokers refuse a symlink, a non-root owner, group/other write
access (on the file or on `/etc/jarvis`), a file over 64 KiB, a duplicate
device or any malformed line, and then reject every approval. Manage the file
only through the CLI; it rewrites the whole file atomically and does not keep
manual comments.

```bash
sudo jarvis devices trust <device-uuid>
sudo jarvis devices trust <device-uuid> --replace
sudo jarvis devices trust --all-active
```

Both forms show each device's ID, name, platform and key fingerprint (the
SHA-256 of the key in hex, the same format as the pairing fingerprint) and ask
for confirmation. The device list and keys come from Core, so pinning is trust
on first use: check each fingerprint against the device itself, or against the
fingerprint you checked when you approved its pairing, before confirming.
`--yes` skips the question only for a single new device.

`--all-active` trusts Core's current list of active devices. Run it right after
the update that introduces this check, check that the number of devices and
their names are exactly the devices you own, and confirm interactively;
`--all-active --yes` is refused. It only adds devices that are not pinned yet.

A pinned key is never replaced silently. When Core offers a different key for a
pinned device, the CLI prints `KEY CHANGED: pinned <old> -> offered <new>` and
refuses. `--all-active` skips such a device. Use `--replace` (always with an
interactive confirmation) only for a device you re-paired yourself.

`sudo jarvis devices approve` also pins the approved key, after checking that
it matches the fingerprint you supplied; it validates the pin file before Core
activates the device. `sudo jarvis devices revoke` removes the device's entry,
even when Core refuses or cannot be reached. Core Admin's approve and revoke
actions run these same commands; it has no trust action, so trusting an
existing device is CLI-only. A device revoked through a remote client keeps its
entry, because Core cannot change the file. For a lost or replaced device,
always also run `sudo jarvis devices revoke <device-uuid>` on the Home Node so
its key is no longer trusted by the brokers.

The copier broker reads the pinned keys once when it starts. After `revoke`
or `trust --replace` changes the file, the CLI restarts that broker with
`systemctl try-restart jarvis-copier-broker.service` if the unit is
installed, so the old key stops verifying at once. At that start the broker also
looks at what was signed before: trading limits signed with a key that is no
longer pinned are disabled, and an account is halted when its last resume was
signed with one. Waiting entry orders are cancelled. Nothing is closed: open
trades keep their stop-loss and are still followed. The status shows
`signer_not_trusted` and you get one alert. Sign the limits again and resume
with a trusted device to go on. When the list of keys is empty or cannot be read
(`trusted_keys_missing`), the broker opens nothing and cancels waiting entries,
but disables nothing. You get one alert when there are signed limits. If only the restart
fails, the CLI says that the key change itself succeeded and prints
systemd's reason; run `sudo systemctl restart jarvis-copier-broker.service`.
Adding a key (`trust`, `approve`) does not restart it; the key is used
after the broker's next start.

So after you lost your only device, in this order:

1. `sudo jarvis devices revoke <old-device-uuid>`
2. `sudo jarvis devices trust <new-device-uuid>`, once the new device is paired.
3. `sudo systemctl restart jarvis-copier-broker.service`. Without this the broker
   refuses what the new device signs.
4. In the app, approve every copied channel again: revoking the old device ended
   those approvals, so no new signal is copied without this. Then sign the
   trading limits again, and then the resume.

A device paired through the app (approved from another signed-in device) or
activated with a first-device activation code is not pinned automatically.
Pin it once with `sudo jarvis devices trust <device-uuid>` before using it for
model, routing or Codex approvals.

When a device is refused, the broker logs one of:

```text
device not trusted for privileged changes; run `sudo jarvis devices trust <device-id>`
pinned key differs from database key; possible compromise; do not re-trust unless this device was re-paired
trusted device key file rejected: <reason>
```

See `sudo jarvis logs config-broker` or `sudo jarvis logs codex-broker`. The
app only shows that the change was refused. The configuration broker records
the security audit outcome `device_not_trusted`, `device_key_mismatch` or
`trusted_keys_invalid`; the Codex broker records the matching detail. Treat a
key mismatch as a possible compromise of Core's database.

Each signed request is accepted once. Both brokers record its request ID in
their own state directory before acting on it: the configuration broker in
`/var/lib/jarvis-config-broker` (root, mode 0700) and the Codex broker in
`/var/lib/jarvis-codex-broker` (its `jarvis-codex` service user, mode 0700).
Core cannot write either directory, so even a compromised Core cannot replay
an owner-signed approval it relayed. A request ID is recorded only after the
signature and the pinned key check pass; a request refused by those checks
leaves no marker. The brokers refuse to start, and refuse every request, when
the directory is a symlink, has another owner or is group- or world-writable.
The Codex broker also keeps its database check that a request ID starts at
most one run. The request ID is used up once the checks pass, even when the
Codex run then fails to start: the owner signs a new request to try again.

Limitation: the Codex broker shares the `jarvis-codex` user with the Codex App
Server (`jarvis-codex.service`) and the Codex chat worker, so file permissions
alone do not separate them. The broker marks itself non-dumpable, which blocks
their access to it through ptrace and `/proc/<pid>/root`, and both units hide
the broker's state directory (`InaccessiblePaths=`) and run with
`ProtectProc=invisible`. A dedicated user for the Codex broker is the full fix
and is planned as a follow-up.

Rollback: set `JARVIS_BROKER_REQUIRE_TRUSTED_KEYS=false` in
`/etc/jarvis/core.env` (configuration broker) and
`/etc/jarvis/codex-broker.env` (Codex broker), then restart the broker. Both
files must stay root-owned and not writable by the Core service identity.
Signatures are still verified against the database key. Remove the line, or
set it to `true`, to restore the default.

**Upgrade note.** From the release that adds this check, privileged broker
changes are refused until the owner's devices are pinned. Right after updating,
run once, interactively:

```bash
sudo jarvis devices trust --all-active
```

and confirm only after checking the device count, names and every listed
fingerprint.

**Upgrade note (replay markers).** systemd creates
`/var/lib/jarvis-config-broker` when the update restarts the configuration
broker; there is nothing for the owner to do. Markers from earlier releases
below `/var/lib/jarvis/config-broker` are no longer read, and the old directory
can be left in place. Approvals expire within five minutes, so only an
approval used in the five minutes before the upgrade (or before a rollback to
an earlier release) could be replayed once. That is not a regression: Core
could already reset the old directory.

### Set up the signal copier (simulation only)

The release holds both services, but they stay off until you do this. There is no
command for a live WEEX key, and nothing here turns live trading on. Read the
risk for your Discord account in [Discord signal ingest](SIGNAL_INGEST.md) first.

You need the Jarvis app on a Mac with Touch ID. Core accepts an approval from an
iOS, Android or macOS device and refuses one from Windows or Linux, but only the
desktop app has the screens of the copier.

0. **The release.** The first release with the copier changes the database, and you
   cannot roll back to the release before it. Make a backup first
   ([Home Node backup and restore](BACKUP_AND_RESTORE.md)). Then:

   ```bash
   sudo jarvis update --migrate vX.Y.Z
   sudo /opt/jarvis/current/verify-home-node
   ```

   See [Schema-changing releases](#schema-changing-releases). Later releases
   without a database change use the normal update.

1. **The WEEX key.** Make a key for simulated trading on WEEX, without the right
   to withdraw. Then:

   ```bash
   sudo /opt/jarvis/current/jarvis-credentials set weex-sim
   ```

2. **The Discord token:**

   ```bash
   sudo /opt/jarvis/current/jarvis-credentials set discord-token
   ```

   Both ask for the values with hidden input. They take nothing from arguments or
   standard input, so nothing ends up in your shell history. The files are for root
   only; Core cannot read them. The commands check the form of a value, not whether
   WEEX or Discord accepts it.

   They also create the service accounts `jarvis-copier` and `jarvis-ingest` when
   those are missing. An update does not, so do this before step 5.

   Use the full path. `/usr/local/sbin/jarvis-credentials` is from the day the
   Home Node was set up, updates do not refresh it, and an older one does not know
   these names. `sudo jarvis credentials` is for model providers only.

3. **Your device key.** The broker accepts limits and a resume only when a pinned
   device signed them, and does not start without the key file. Find the UUID of
   the Mac you sign with, and pin it:

   ```bash
   sudo jarvis devices list
   sudo jarvis devices trust <device-uuid>
   ```

   Check the fingerprint before you confirm, see
   [Trusted device keys](#trusted-device-keys-for-privileged-changes).

4. **Outgoing traffic.** If your firewall limits it, both accounts need TCP 443.
   This sends no key; any three-digit code except `000` means that it works:

   ```bash
   sudo runuser -u jarvis-copier -- curl -sS -m 10 -o /dev/null -w '%{http_code}\n' https://api-sim.weex.com/
   sudo runuser -u jarvis-ingest -- curl -sS -m 10 -o /dev/null -w '%{http_code}\n' https://discord.com/
   sudo runuser -u jarvis-ingest -- curl -sS -m 10 -o /dev/null -w '%{http_code}\n' https://gateway.discord.gg/
   ```

   Discord can also send the ingest to another host below `discord.gg`, so a
   firewall that works with names must allow `*.discord.gg`.

   Nothing needs an incoming port.

5. **Start the services:**

   ```bash
   sudo systemctl enable --now jarvis-copier-broker.service jarvis-signal-ingest.service
   ```

6. **Let Core use them.** Set both lines in `/etc/jarvis/core.env` and restart Core with
   `sudo systemctl restart jarvis-core.service`:

   ```text
   JARVIS_SIGNAL_INGEST_SOCKET=/run/jarvis-signal-ingest/ingest.sock
   JARVIS_COPIER_BROKER_SOCKET=/run/jarvis-copier-broker/broker.sock
   ```

7. **Check:** `sudo /opt/jarvis/current/verify-home-node`. The broker starts
   halted, with `ledger_reset`: it has no trade record yet. At the first start that
   is expected. `state_reset` is not: then the broker lost its saved state.

8. **The first channel**, in the app on the Mac, under **Trading**, **Copy trading**:

   1. **Add channel**. Choose the server and the channel, then **Read messages**.
      Under **Whose messages count**, choose the people to follow.
   2. **Start from an example**. **Let Jarvis propose a template** does not work yet
      on this Core.
   3. On the tab **Template**, the example knows one message format only. Change the
      names and patterns under **Rules as JSON**, or paste your own rules there, until
      the test in step 4 reads the messages correctly. Under **Names and WEEX contracts**,
      fill in only the column **Simulation**. Then **Save as a new draft**.
   4. Under **Test on past messages**, choose **Test**, and check what the rules read
      in each message. This places no orders.
   5. **Approve version N**, and sign with Touch ID.
   6. On the tab **Settings**, check every limit in the card **Simulation**. Then
      **Sign simulation limits**.
   7. Back on **Copy trading**, **Resume simulation** in the card **Simulation**.
   8. Check the status: the card **Simulation** says **Trading**, and the top of the
      page says **Reading Discord**. **Live** stays **Off**.

   Only messages posted after the approval can open a trade. The first one appears
   under **Open trades**; compare it with the simulated account on WEEX.

To see which values are saved, without showing them:

```bash
sudo /opt/jarvis/current/jarvis-credentials status weex-sim
sudo /opt/jarvis/current/jarvis-credentials status discord-token
```

A missing or malformed value does not stop a service: it runs, does nothing and
reports `credentials_missing` or `no_credentials`. A missing file or directory does
stop it from starting.

**A new WEEX key** is refused while the broker runs, because it decides whose
trades the broker manages. Which steps you need depends on the account:

- **A new key of the same account**, for example because the old one expired or was
  withdrawn. Do not use `--flatten` and do not wait: without a working key the
  broker cannot close anything, so that never ends.

  ```bash
  sudo jarvis copier halt
  sudo systemctl stop jarvis-copier-broker.service
  sudo /opt/jarvis/current/jarvis-credentials set weex-sim
  sudo systemctl start jarvis-copier-broker.service
  ```

  The broker then follows the same open trades again. Until then, open positions
  have only the orders that are on WEEX. Entry orders that wait there can still
  fill: cancel them on WEEX if you do not want that.
- **A key of another account.** Run `sudo jarvis copier halt --flatten` and wait
  until no copied trade is open. Then stop the broker, set the key and start it, as
  above. Does the old key no longer work? Then first make a new key of the OLD
  account and set it, as in the first case, so that the broker can close its
  trades. Is that not possible either? Then close the positions and cancel the
  orders on WEEX yourself, do steps 2 to 4 of
  [Take the WEEX key away](#take-the-weex-key-away-from-the-signal-copier), and
  [end each trade by hand](#end-a-stuck-trade-by-hand-simulation-only) with
  `--no-key`. Then stop the broker, set the new key and start it, as above.

**The halt stays in both cases.** Sign the resume in the app afterwards.

A broker that is stopped or failed can also still have open trades. The command
then only warns, because it cannot see them.

**A new Discord token** restarts a running ingest at once. Messages posted
during the restart are not copied.

### Emergency halt of the signal copier

Use the app first. When Core or its database is down, halt the copier on the
Home Node itself:

```bash
sudo jarvis copier halt                            # both accounts
sudo jarvis copier halt --environment production   # only this one
sudo jarvis copier halt --flatten                  # also close the positions
```

The command sends the halt straight to the copier broker's local socket, so it
needs neither Core nor the database. From then on the broker sends no new
entries and cancels the entry orders that still wait. Open positions keep their
stop-loss. Only `--flatten` closes the copied positions, at the market price;
positions you opened yourself stay open.

It exits with 0 only when every account you asked for is halted and the halt is
saved. Otherwise it says that the halt is not confirmed:

- `NOT saved yet`: the broker has stopped trading but could not write the halt.
  Run the command again, and do not restart the broker before it succeeds: a
  restart could load the state from before the halt.
- The broker cannot be reached, is busy or does not answer: run the command
  again. If that keeps failing, stop the broker with
  `sudo systemctl stop jarvis-copier-broker.service`. Nothing is copied then,
  but orders and positions stay on WEEX as they are: check them there.
- `--flatten` was asked, but the ledger of copied trades was written by a newer
  broker (`ledger_too_new` in the status). See below.

With `--flatten` the command does not wait until the positions are closed.
Check the result in the app or on WEEX.

Nothing on the Home Node lifts a halt: an owner device must sign the resume in
the app.

### Update or roll back with the signal copier

The copier is part of the release but off: an install or update never enables or
starts it. An update restarts a service of the copier only when it already runs,
together with Core, so that Core and the broker always have the same version.

**Update only when no copied trade is open.** During the restart nothing watches
an open trade, and if the update fails you can end up with a broker that does not
know it. The updater does not check this for you:

1. `sudo jarvis copier halt`, or with `--flatten` to close what is open. A halt
   also cancels the entry orders that still wait.
2. Wait until the app or WEEX shows no copied trade and no waiting order of one.
3. Update.
4. `sudo /opt/jarvis/current/verify-home-node` warns about a copier service that
   is enabled but does not run.
5. Sign the resume in the app.

The updater prints `WARNING jarvis-copier-broker.service ran before and does not
run now` when a service did not come back. The update itself then stays in place:
Core works, but nothing is copied or watched. Follow the commands in the message.

**A drop-in of your own that is refused** stops an update before it replaces a
unit or switches the release. You see
`conflicting release-owned directive Environment in administrator drop-in <file>`
and then `managed unit installation failed`. A drop-in that sets
`JARVIS_COPIER_LIVE_ENABLED` is one of these: live trading is not supported yet.
The check runs only at an install, repair or update and in `verify-home-node`, not
when you make the file. Remove the file and run `sudo systemctl daemon-reload`.

The refused release stays on disk. A retry of `sudo jarvis update` with the same
version then says `release directory already exists` and names the directory: remove
exactly that one first. After `sudo jarvis update --migrate` you do not remove it:
run the same command again.

**When an update fails**, the updater prints `activation failed; restoring previous
release and unit policy` and puts the previous release back, and the broker that
ran restarts in its old version. Nothing in the broker's own files is put back.
Check the status in the app, or the broker's log with
`sudo journalctl -u jarvis-copier-broker.service`:

- No issue about the ledger: the old broker goes on with the same trades.
- `ledger_too_new`: the new broker already wrote something that the old one does
  not understand. The old one is halted and **does not watch open trades until the
  newer version is back**. See below.

**Going back to an older release that also has the copier** can give the same
`ledger_too_new`. Halting with `--flatten` first, and waiting until no trade is
open, is the safe way.

**Going back to a release without the copier** is refused while one of its services
is enabled or runs. **Check first that you can go back at all**, before you close
trades and turn the services off:

```bash
sudo /usr/local/libexec/jarvis/update-core-release --rollback-candidates
```

A release with `"rollback_capable":false` cannot be chosen; `reason` says why. A
rollback across a database change is always refused. The first release with the
copier has such a change, so **it cannot go back to v0.0.103 or older**.

`sudo jarvis update --rollback` takes the highest release that is eligible, which
can be one that also has the copier. Choose another one in the Update Center
(`sudo jarvis update`). When the release you want is eligible, halt with
`--flatten`, wait until no trade is open, and then turn the services off:

```bash
sudo systemctl disable --now jarvis-copier-broker.service jarvis-signal-ingest.service
```

Then roll back.

The files in `/var/lib/jarvis-copier-broker` stay. After a later update to a
release with the copier, enable the services again yourself.

### The status says `ledger_too_new`

An older broker was installed while the ledger of copied trades has something
only the newer one understands. The older broker leaves that file as it is and
starts halted. It opens, follows and closes nothing, and it does not know which
trades are open: **open positions have only the orders that are on WEEX.**

- Install the newer version again. It goes on with the same trades, still
  halted, and carries out a flatten that was asked before or in the meantime.
  The older version may have set the trading limits aside. Follow-ups on open
  trades still work then, except a partial close, because the copier is halted.
  For new trades you sign the limits of every channel again, and then the
  resume.
- Or close the positions and cancel the orders on WEEX yourself.
- Is there no newer version, or does it not help either? Then the file is
  damaged in a way that looks like a newer one. Close the positions and cancel
  the orders on WEEX, stop the broker, move `ledger-<environment>.json` out of
  `/var/lib/jarvis-copier-broker`, and start it again. It starts halted with an
  empty ledger.

`ledger_newer_fields` is harmless: the newer broker had written extra
information that this one left out. The original is kept next to the ledger, as
`ledger-<environment>.json.newer`.

### Take the WEEX key away from the signal copier

Without a usable key the broker sends nothing: every new trade and follow-up is
refused with `credentials_missing`, and the status shows that. But the broker
reads the key once, when it starts. **Removing the key files does not stop a
running broker**, which keeps trading with the key it has. Do it in this order:

1. Halt with `sudo jarvis copier halt --flatten`, and wait until the app or WEEX
   shows no copied trade. Without a key the broker no longer watches or closes
   an open trade. Its orders on WEEX stay: the stop-loss, the take-profits and
   entry orders that still wait. **Such an entry can still fill.**
2. Remove the files in `/etc/jarvis/secrets/weex-sim` (or `weex-live`), but keep
   the directory: without it the broker does not start.
3. `sudo systemctl restart jarvis-copier-broker.service`
4. Check that the status shows `credentials_missing`.

If you withdraw the key on WEEX instead, new trades stop without a restart:
they are refused with `credentials_refused`, and the status shows that within
about a minute. The broker then also loses its access to open trades
(`trade_needs_attention`), so do step 1 first.

An instruction to close the whole trade that arrives without a working key is
not lost. Core waits, alerts you once, and sends it when the broker has a key
again. Until then, close the position on WEEX yourself if it cannot wait. Other
instructions end as failed.

### A copied trade that does not end

The issue `order_unresolved` on a trade that still has waiting entries
(`entries_resting`) means that the broker could not establish for more than two
minutes what became of an order. It has disabled the strategy and keeps
trying. It does not give the order up, because it could still fill. Look for
the order on WEEX, in the right account, under open orders and in the order
history of the symbol, from the time the trade opened:

| On WEEX | What it is | What ends it |
|---|---|---|
| The order is there, with a status that is not final, such as `CANCELING` or partly filled, long after the broker cancelled it or it should have ended | WEEX keeps it working | A final status on WEEX; see the steps below |
| The order is not there at all, and the trade also shows `reconciling` | A lost order: WEEX never confirmed it and the broker cannot find it. While there is a position the broker does not write it off | It ends by itself after the position is closed: the broker then cancels the order by name and writes it off |
| The order is there and looks normal: open, filled or cancelled | The broker cannot read it, for example during an outage of WEEX | The broker continues once it can read the order. Its log then stops showing `order not readable by id` |

The log is in `sudo journalctl -u jarvis-copier-broker.service`. An order that
is there under another client order id than the broker's also counts as lost:
if you find an order that nobody else placed, treat it as the trade's order
and cancel it on WEEX if it is still open.

Until it ends:

- the trade stays open, and no other trade can open on its symbol in that
  account;
- the strategy stays disabled: a newly signed mandate enables it only until the
  broker next looks at the order. After the trade has ended you must sign a new
  mandate;
- a flatten stays pending, so the halt of that account cannot be lifted.

What you can do:

1. If the order is still open on WEEX, cancel it there. Once WEEX reports it as
   cancelled or filled, the broker finishes the trade by itself.
2. Check the position on that symbol and side. While there is one, leave its
   stop-loss alone.
3. Only when there is no position left: cancel the conditional orders
   (stop-loss and take-profit) that this trade left behind by hand. The broker
   removes them only when it finishes the trade, and they could act on a later
   position.

If WEEX keeps the order working and never reports a final status, restarting the
broker does not help. In the simulation account you can then end the trade by
hand, see below. In production there is no command for it yet: keep the strategy
disabled, manage the position on WEEX yourself and have the broker fixed first.
Do not edit or delete the files in `/var/lib/jarvis-copier-broker`: the broker
would lose track of its other trades.

### End a stuck trade by hand (simulation only)

This changes the broker's own books only. It sends WEEX nothing, closes no
position and cancels no order. Do steps 1 to 3 above first, then:

```bash
sudo jarvis copier halt --environment simulation
sudo jarvis copier release-trade --environment simulation <strategy>:<message id>
# after 30 seconds and within 10 minutes:
sudo jarvis copier release-trade --environment simulation <strategy>:<message id> --confirm <code>
```

The first call changes nothing. It shows the trade, its orders, what WEEX has on
the symbol and the loss that will be booked, and gives a code or the reasons for a
refusal. The second call reads everything again, asks you to type the symbol, and
ends the trade only when nothing changed. It is refused while the symbol has any
position or order, also your own, and as long as no order of the trade has been
overdue for 10 minutes.

- **The broker has no WEEX key any more:** look on WEEX yourself and add
  `--no-key` to both calls. The second then asks you to type that you did. The
  broker cannot check it, and as long as it has no key it does not look afterwards
  whether the trade shows up after all. Better: set a new key of the same
  account, see "A new WEEX key" in
  [Set up the signal copier](#set-up-the-signal-copier-simulation-only).
- **The broker does not know the trade**, and the app says it is not known whether
  an entry was opened: add `--symbol <contract> --side long|short` to both calls.

Afterwards:

- The trade is closed and marked as ended by you. The full budgeted risk counts as
  a loss in the day and week limits, unless a larger loss was found. That amount
  is assumed. For a trade the broker did not know, nothing is booked.
- The halt stays until an owner device signs the resume. A disabled strategy needs
  a new signed mandate.
- While the closed trade is in its books (8 days), the broker looks once a minute
  for the order or a position on that symbol and side. If one shows up, it
  disables the strategy and the trade needs attention with
  `appeared_after_release`. A position of your own there does the same. The
  broker leaves it alone: close it on WEEX. You get one alert, and
  again after each restart of Core while the trade needs attention. Such a trade
  stays listed in the status longer than 8 days: when one of its orders filled, up
  to 89 days, also after you closed the position.
- One exception: a stop-loss order that the broker placed itself and that WEEX
  shows late is cancelled by the broker, 2 minutes or more after the trade closed.

## Home Node development without replacing production

Clone and build as the normal owner, never through `sudo cargo` or `sudo cargo
run`:

```bash
mkdir -p ~/dev
git clone https://github.com/HawkeyNL/PersonalJarvis.git ~/dev/PersonalJarvis
cd ~/dev/PersonalJarvis
cargo build -p jarvis-admin --bin jarvis
cargo run -p jarvis-admin --features tui-preview -- tui-preview home
cargo run -p jarvis-admin -- terminal-diagnostics
```

After reviewing the exact binary, install it under a separate name for
root-only, read-only integration tests:

```bash
sudo install -o root -g root -m 0755 target/debug/jarvis /usr/local/sbin/jarvis-dev
sudo /usr/local/sbin/jarvis-dev --tui-trace status
```

This does not replace `/usr/local/sbin/jarvis`. Do not perform a mutating
update through `jarvis-dev` until the read-only acceptance matrix in
`docs/RELEASE_CANDIDATE.md` passes.

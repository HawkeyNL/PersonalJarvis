# Discord signal ingest

`jarvis-signal-ingest` reads messages from chosen Discord server channels
with the owner's own account token and hands them to Core over a local Unix
socket. It only reads: it never sends messages, reactions, typing or presence
updates and never joins anything. Each release ships it, but no
install or update enables it.

## The risk: the account can be banned

Discord's terms forbid automating a user account. **Discord can suspend or
ban the owner's account at any time because of this service, and that cannot
be undone.** Reading quietly lowers the attention it draws; it does not make
it allowed.

The service does not hide what it is. It names itself
`jarvis-signal-ingest`, imitates no browser or official client, answers no
captcha or challenge and obeys every rate limit. When Discord refuses the
session it stops and stays stopped until the service is restarted.

The token gives full access to the account, including direct messages.
Changing the Discord password revokes it. While connected, the account may
appear online.

Core never gets the token, but **a compromised Core can read up to 60 days of
any server channel the account can see**: `history` is not limited to the
allowlist, and Core sets that list itself. It cannot read direct messages or
send anything.

## Token

systemd passes it with
`LoadCredential=discord-token:/etc/jarvis/secrets/discord-token` (root-owned,
mode 0600). The file must exist; an empty or malformed one means
`no_credentials` and no connection. The token never passes through Core, is
in no log, error or status, and goes only to `discord.com` and
`*.discord.gg`. Set it with
`sudo /opt/jarvis/current/jarvis-credentials set discord-token`, which also
restarts a running unit. See
[Set up the signal copier](JARVIS_ADMIN_CLI.md#set-up-the-signal-copier-simulation-only).

## Protocol

`/run/jarvis-signal-ingest/ingest.sock`, one JSON request line per
connection (at most 16 KiB). The kernel peer uid decides: Core may send
everything, root only `status`, others get no answer. Ids are decimal
strings, times are Unix milliseconds. A failure is
`{"error":{"code":"..."}}`: `invalid_request`, `busy`, `timeout`,
`peer_not_allowed`, `no_credentials`, `session_refused`, `forbidden`,
`not_found`, `rate_limited`, `unavailable`, `bad_response` or
`state_unavailable`.

| Request | Answer |
|---|---|
| `{"kind":"status"}` | `{"ok":{version, instance_id, state, issues, channels, next_seq, connected_since_ms, last_disconnect, last_close_code}}` |
| `{"kind":"set_channels","channels":[{"guild_id":"1","channel_id":"2"}]}` | `{"ok":{"channels":[...]}}`; replaces the stored allowlist, at most 50, each channel once |
| `{"kind":"list_guilds"}` | `{"ok":[{"id","name"}]}` |
| `{"kind":"list_channels","guild_id":"1"}` | `{"ok":[{"id","name","parent_id","position"}]}`; text and announcement channels, possibly some the account cannot read |
| `{"kind":"history","channel_id":"2","days":30,"limit":5000}` | `{"message":{...}}` lines, newest first, then `{"end":{"count":n,"complete":bool,"undecodable":n}}`; at most 60 days and 5000 messages read; `count` is the lines sent, `complete` is false when `limit` cut it off, `undecodable` counts malformed messages left out |
| `{"kind":"subscribe","after_seq":0,"instance_id":null}` | `{"ok":{"instance_id","next_seq"}}`, then the stream below |

`state` is `no_credentials`, `idle` (no channels, so no connection),
`connecting`, `connected`, `backing_off` or `stopped`. `issues` holds
`no_credentials`, `session_refused`, `state_reset` (stored allowlist
unreadable, started empty) and `subscription_refused`. `last_disconnect` is
`connect_failed`, `rate_limited`, `handshake_timeout`, `heartbeat_timeout`,
`reconnect_requested`, `invalid_session`, `closed`, `frame_too_large`,
`protocol_error`, `no_channels` or `session_refused`.

An `error` line can also end a `history` answer halfway. Direct messages are
refused (`not_found`).

### Stream

One subscriber at a time. Keep the write side open: closing it ends the
stream.

```json
{"event":{"seq":7,"kind":"create","backfilled":false,"message_id":"3","channel_id":"2","guild_id":"1","author_id":"4","content":"text","content_truncated":false,"reply_to":null,"forwarded":false,"created_at_ms":0,"edited_at_ms":null,"has_attachments":false}}
{"gap":{"seq":8,"reason":"backfill_incomplete","channel_id":"2"}}
{"ping":{"state":"connected"}}
```

- `history` messages have the same fields without `seq`, `kind` and
  `backfilled`.
- `kind` is `create`, `update` or `delete`. For a delete, `author_id`,
  `content` and `has_attachments` are null; an update can lack `author_id`
  and `has_attachments`.
- Only normal messages and replies are sent, not joins, pins and other
  notices. `forwarded` marks a forward, whose text is not in `content`.
- After every event and gap, `seq` is the position to resume from. Send it
  as `after_seq` together with `instance_id`. A first subscribe sends 0 and
  no instance.
- A `ping` comes after 15 quiet seconds with the current `state`: quiet and
  `connected` is not the same as quiet and `backing_off`.

What Core must do before it acts on an event:

- **Check the age, always.** `backfilled: true` means fetched or replayed
  after a lost connection: never open a trade from it. `false` does not mean
  fresh. Opening a trade always needs a fresh `created_at_ms`, also for an
  update: a typo fixed in yesterday's signal must not open it today.
  `edited_at_ms` only decides whether an edit is new enough to adjust an
  existing order or trade.
- **Compare edits.** Pinning or a link preview can repeat an old edit as an
  update. Ignore an update whose `edited_at_ms` is not newer than the last
  one handled for that message. One exception: an update with
  `backfilled: false` replaces a backfilled copy with the same
  `edited_at_ms`.
- **At most one trade per `message_id`.** A create can arrive twice: a later
  one with `backfilled: false` replaces the backfilled one, so do not drop it
  as a duplicate. Record a message as used when it triggers a trade, not when
  it is first seen.

A gap says something may be missing up to `seq`. `channel_id` is null for
`restarted` and `overflow`, which concern every channel. A channel that is
removed and added again starts fresh: what was posted in between is not
fetched, and no gap says so.

| `reason` | Meaning |
|---|---|
| `restarted` | the position is from another service run; `seq` is 0 |
| `overflow` | the subscriber was more than 1024 events behind |
| `session_lost` | Discord's session was replaced; edits and deletes in between are unknown. One per channel, followed by the backfill |
| `backfill_incomplete` | not all missed messages of the channel were fetched |
| `undecodable` | a message of the channel had an unexpected shape |

## How it fails

- **Connection lost:** resume the session, which replays what was missed, marked
  `backfilled`. Waits grow from about 2 seconds to 5 minutes.
- **Session lost:** start a new one, send a `session_lost` gap per channel and
  fetch up to 500 missed messages each. Edits and deletes from that period
  stay unknown.
- **Refused** (close codes 4004 and 4010-4014, HTTP 401, a gateway 403, a
  required account verification, or five rejected logins in a row):
  `stopped`, nothing more is sent.
- **Rate limited:** wait as long as Discord asks. A request waits up to a
  minute; longer fails it and holds back later ones. A new connection waits
  for the asked time or the usual wait, whichever is longer. More than a day
  counts as a day.
- **Service restarted:** the ring is empty and the instance id is new.
  Messages posted while it was down are not fetched; use `history`.

## Not verified against Discord

- User accounts work on API version 9 without intents or capabilities.
- Large servers deliver messages only after an undocumented subscription
  frame (op 14). If Discord closes the connection over it, it is not sent
  again and Status shows `subscription_refused`.
- READY stays below 16 MiB for this account.

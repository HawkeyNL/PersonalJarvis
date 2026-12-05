# Memecoin paper trader

Core can run the on-chain memecoin strategies as a **paper** simulation: it
reads public market data, applies the hard filters and several typed
strategies from `jarvis-onchain` side by side, and simulates fills, fees and
failed attempts. It has no
wallet, no signer and no execution path. When the profile allows it, Claude
decides the paper entries and exits and proposes strategy versions (below),
only inside the paper book and only past the same code checks. Results are
stored in schemas 0014 and 0017 and shown through `/v1/trading/meme/*`.

It is **off by default** (`JARVIS_MEMECOIN_PAPER_ENABLED=false`). Any
configuration problem at startup leaves it off and logs why; Core keeps
running.

## Enabling it (owner)

After an update that ships these helpers:

```bash
sudo jarvis memecoin init-profile          # the default paper profile
sudo jarvis-credentials set market-data    # RPC A, RPC B, optional Jupiter key
sudo jarvis-credentials status market-data # set/empty per key
# set JARVIS_MEMECOIN_PAPER_ENABLED=true in /etc/jarvis/core.env, then:
sudo systemctl restart jarvis-core.service
sudo jarvis logs core --lines 200          # "memecoin PAPER trader running"
```

- `jarvis memecoin init-profile [--force]` writes the default profile to
  `/etc/jarvis/memecoin-paper.json` as root with the group of `/etc/jarvis`
  and mode `0640`. It stages the file beside the target and checks the staged
  file with the same code Core loads it with (`jarvis_onchain::profile`)
  before it moves the file into place. It never replaces an existing profile
  without `--force`, and it always refuses a symlink. The default: a $100
  paper stake, at most 5 positions of $20, pump.fun discovery on, BONK, WIF
  and POPCAT on the watchlist, strict filters (at least $50 000 liquidity, a
  pool at least 1 hour old, top holders at most 30%, sell impact at most 2%,
  only the metadata Token-2022 extensions), at most 10% risk per trade and
  30% over all open positions, and `agent` with the code-cap call budget
  and new strategies enabled. Edit the
  file afterwards as root if you want other values. Core reads it at its
  next start.
- `jarvis-credentials set market-data` reads the two RPC URLs and the
  optional Jupiter key from the TTY with input hidden. It checks the URLs
  against the market-data allowlist (below: https, no user, port or
  fragment) and checks that A and B are on different hosts. It then probes
  each one with a read-only JSON-RPC `getSlot` (10 s) and prints only
  `RPC A: ok` or `failed`. Only when both answer does it write
  `/etc/jarvis/secrets/market-data.env` (`root:jarvis 0640`, staged and
  moved into place). A new `set` replaces the whole file. When that file
  is safe (a regular file, `root:jarvis 0640`), a prompt with a saved value
  says `Enter keeps the saved value`: Enter on an empty prompt keeps that
  value, so you can change only RPC B. A kept URL is checked and probed
  like a typed one. For a saved Jupiter key, Enter keeps it and `-`
  removes it; with no saved key, Enter or `-` means none. A linked file or one
  with other owner or mode counts as nothing saved. The command does not
  restart Core.
  `status market-data` prints `set` or `empty` per key and never a value.

### By hand

1. Write the paper profile (below) to `/etc/jarvis/memecoin-paper.json`,
   owned by root, with the group of `/etc/jarvis` and mode `0640`. Production
   refuses any other owner, mode or a symlink. No API writes this file.
2. Put the market-data secrets in `/etc/jarvis/secrets/market-data.env`, with
   the same owner and mode as the other provider files there. The Core unit
   loads it as an optional `EnvironmentFile`, like the LLM provider keys:
   - `JARVIS_MARKET_SOLANA_RPC_A_URL` and `JARVIS_MARKET_SOLANA_RPC_B_URL`:
     two HTTPS Solana RPC endpoints on **different** hosts from the
     market-data allowlist (`api.mainnet-beta.solana.com`,
     `mainnet.helius-rpc.com`, `solana-mainnet.g.alchemy.com`). Every read is
     made on both and must agree. The URLs usually contain a provider key;
     Core redacts them in its logs.
   - `JARVIS_MARKET_JUPITER_API_KEY` (optional): without it, quotes are
     paced to one per 2.1 s.
3. Set `JARVIS_MEMECOIN_PAPER_ENABLED=true` in `/etc/jarvis/core.env` and
   restart Core. The log shows `memecoin PAPER trader running` or the reason
   it stayed off; the overview then reports `running` or a `last_error`.

## Paper profile

A JSON object; unknown fields are refused. Amounts are decimal strings, ratios
in basis points, durations in seconds (at most 30 days). Apart from the
owner's default that `jarvis memecoin init-profile` writes, the repository
ships no values.

- `watchlist`: 1–20 distinct base58 mints to observe.
- `discovery` (optional, default `true`): also observe mints from pump.fun
  migrations (below). `false` limits the trader to the watchlist.
- `goal_multiple`: target multiple of the stake (above 1), for progress only.
- `stake_usd`, `max_position_usd`, `max_open_positions` (1–10): simulation
  inputs only, never limits for live trading. The stake must cover
  `max_position_usd × max_open_positions`.
- `max_risk_per_trade_bps` (optional, 1–1000, default 1000): the most one
  trade may lose at its stop, as a share of the paper equity (below). The
  code caps it at 10%; a higher value is refused.
- `max_total_risk_bps` (optional, 1–3000, default 3000): the most all open
  positions together may lose at their stops, as a share of the paper
  equity (below). The code caps it at 30%; a higher value, or one below
  `max_risk_per_trade_bps`, is refused.
- `rug_exit_liquidity_drop_bps` (optional, 100–5000, default 5000): a held
  position is forced out as a rug once pool liquidity falls this far below
  its level at entry, whatever its strategy says. The code caps it at 50%;
  a higher value is refused, and a strategy's own looser liquidity drop
  exit does not move it.
- `bundle_check` (optional, default `false`): also reject bundled launches
  (below). It costs up to 45 extra RPC calls per new mint, and plain RPC
  cannot reach the launch of a mint with more than 5000 transactions, so
  most established mints are then rejected as `data_unavailable`.
- `filter`: `min_liquidity_usd`, `min_pool_age_secs`, `max_top_holders_share`
  (fraction), `max_sell_impact_bps`, `allowed_extensions` (snake_case
  Token-2022 extension names), `max_snapshot_age_secs`,
  `min_lp_lock_remaining_secs`.
- `strategy` (optional, **deprecated**): `version` and the `StrategyParams`
  fields of `jarvis-onchain` (`*_secs` for durations); validated against the
  code-fixed bounds, with `version` below 1 000 000. This single strategy of
  older profiles no longer enters. It is still read so the positions it
  opened keep exiting by its rules; drop it once none are held.
- `costs`: `dex_fee_bps`, `network_fee_usd`, `priority_fee_usd`,
  `failure_rate` (fraction, below 1).
- `agent` (optional): Claude decides entries and exits and reviews the
  strategies daily (below). Absent: off, and each strategy enters on its own
  signal. Fields, all optional: `max_calls_per_hour` (1–4, default 4) and
  `max_calls_per_day` (1–48, default 48), which can only lower the code caps,
  and `new_strategies_enabled` (default `true`).
- `trend` (optional, default `false`): opt in to the trend strategy (below).
  Absent or `false`: it is never seeded and the watch sweep does not run.
- `copy` (optional): copy trading (below). Absent: off; nothing of it runs
  or is written. Fields, all optional: `wallets` (up to 20 owner seed
  addresses), `max_polled_wallets` (1–10, default 5), and
  `min_leader_hold_secs` and `min_launch_age_secs`, which can only raise the
  code floors (30 s and 60 s).

While the profile has a `strategy`, everything except `watchlist`,
`discovery` and `goal_multiple` is recorded with its version. Changing any of
it without raising `strategy.version` keeps the trader off; that includes
rewriting `"25"` as `"25.0"`, since decimals keep their scale. The filter
rules, costs and sizes apply to every strategy and are not versioned with the
typed strategies.

## Strategies

At startup Core records the seed strategies `a-survivor-momentum`,
`b-base-reclaim` and `c-established-trend` (families A, B and C of
`jarvis-onchain::config`) as versions 1 000 001 to 1 000 003, author `seed`,
and enables each one it creates. Versions are unique across strategies;
typed versions start above 1 000 000 and profile versions stay below, so
they never collide. Seeding is idempotent: an existing strategy keeps its
active version and its enabled or owner-disabled state. A seed whose filter
overrides would loosen the profile's filter rules, or whose version is
already recorded with other content, is left out and logged; the others
still run.

Each tick, every **enabled** strategy's active version is evaluated, in id
order:

- The hard filter runs with the profile's rules tightened by the version's
  overrides. A candidate row is written per mint and strategy version, when
  that verdict changes.
- The entry conditions read signals computed from our own recorded
  observations: every price and liquidity seen in the last 25 hours plus the
  daily ones before, at most 2000 points, ending with the snapshot an entry
  would fill at.
- The entry size is the version's share of `max_position_usd`, capped by its
  share of pool liquidity, then cut to the risk limits (below).
- Limits: the profile's `max_open_positions` and one position per mint
  across all strategies; per strategy an equal share of `max_open_positions`
  among the enabled strategies (at least one), its `max_entries_per_day` per
  UTC day, and its `token_cooldown_secs` since it last left that mint.
- The first strategy whose limits and signal allow it makes the one entry
  attempt for that mint this tick; its trip and any failed-attempt cost carry
  that strategy's version. With `agent` set it does not enter: the mint
  becomes an eligible candidate for Claude's next decision instead.

**Trend strategy.** With `"trend": true` Core also seeds `t-volume-trend`
(family `trend`) **disabled**, at the next free version above the A, B and C
seeds; only the owner's signed enable starts it. Without the flag nothing of
the family is written, so apps that predate it never see it. Its entry
conditions must include at least one activity signal (`volume_accel1h`,
`buy_ratio1h`, `txns_accel1h`, `volume_to_liquidity1h`), one price signal and
one liquidity signal: activity alone never enters, and no other family may
use the activity signals. They are computed from our own recorded
observations, which carry the main pool's DexScreener volume, buys and sells
of the last hour (numbers only; boosts and text are never read). The
accelerations compare the last hour with the average of six 1-hour buckets
back from now, each of which must hold an observation. Without the profile
flag a trend strategy never enters, even one the owner enabled before; its
open positions still exit.

A **disabled** strategy makes no new entries; its open positions still exit.
Every position exits by the rules of the version that opened it: liquidity
drop, stop loss, trailing stop (the version's `trailing_stop_bps` below the peak executable value, once
that peak was above cost; the peak is stored with the position, so a restart
keeps it), take profit and time stop. Positions of a legacy profile version
exit by the parameters recorded for that version. A version that no longer
fits the profile's filter rules only exits. A position whose version has no
usable rules recorded gets only the time stop, after 30 days, and is logged
every tick until then.

The overview reports the whole paper book (every strategy). The hourly gate
snapshot is written per strategy, for its active version; one that fails is
logged and skipped until the next hour. Typed versions are only recorded
above 1 000 000, with parameters that name the same strategy, version,
parent and family as their row. Trades, net result
(after failed-attempt fees and AI cost), expectancy, win rate and maximum
drawdown per strategy, over all its versions, are shown per strategy (API
below).

## Risk limits

Every paper entry, by a strategy's own signal or by Claude, is cut in code so
that the trade risks at most `max_risk_per_trade_bps` (at most 10%) of the
paper equity: the stake plus the net result, with open positions valued at
the tick's prices (a position without a price counts as lost). The risk of
an entry is what it loses when its version's stop is hit:

    (size + entry fees) × min(stop_loss_bps + exit_slippage_bps, 100%) + exit fees

The stop already measures the pool fee and price impact against the cost;
the exit slippage is the allowance on top. Without a stop distance the whole
cost counts. An entry is cut to the largest size, in cents, within the
limit; when nothing is left (the equity is gone or too small for the fees)
the entry is not made, and Claude's entry is recorded as `skip` with reason
`risk_limit`. A cut entry of Claude's is recorded as `enter` with the
`size_bps` it asked for; the trade's cost shows the size it got. The limit
counts the planned stop: a price gap past the stop between two ticks (60 s)
can still lose more, as it can in real trading, and the fees of failed entry
or exit attempts come on top. Backtests size entries without these limits,
so their results can differ from the paper book's.

On top of that, all open positions together, the new entry included, risk
at most `max_total_risk_bps` (at most 30%) of the same paper equity. An
entry is cut to `min(per-trade limit, total limit - open risk)`, in the same
way; when nothing fits it is not made, and Claude's entry is recorded as
`skip` with reason `total_risk_limit`. The open risk is the sum, over the
open positions, of what each can still take off the equity, from the value
the equity counts it at down to its stop:

    loss at stop = cost × min(stop_loss_bps + exit_slippage_bps, 100%) + exit fees
    open risk    = max(0, value - cost + loss at stop)

with the value what selling it would return at the tick's price and the
stop and exit slippage of the version that opened it. So a gain above the
cost is at risk as well, and a loss already in the equity is not counted
twice. Where that is unsure, it fails closed:

- A position without a price counts as if it were worth the higher of its
  cost and its peak value (the highest executable value seen since entry,
  stored with the trip; its cost when it was never priced since entry).
  The equity counts it at zero, but the price can come back.
- A position without a usable stop counts its whole remaining value, at
  least its cost, plus the exit fees. That is one whose version has no
  typed config that fits the profile (a legacy version, one that no longer
  fits, or one without usable rules), or one that is stuck.

A position already below its stop (its exit failed) counts only what is
left of its planned loss, down to nothing; like a price gap, it can still
lose more. Each entry made during a tick adds its risk at entry (the
per-trade formula above) for the rest of that tick; an exit Claude makes
frees its risk from the next tick. When the equity or the open risk cannot
be counted (the ledger does not replay, or the numbers overflow) no entry
is made.

## Claude decisions

With `agent` set, Claude decides which eligible candidates to enter, how
much, and which open positions to exit early. Code exits (stop loss, trailing
stop, take profit, liquidity drop, time stop) always run first, every tick,
whatever Claude does or whether it answers at all.

- **Input: numbers only.** Candidates are `c0`…`c9` (at most 10, newest
  first) with their strategy, liquidity, sell impact and every signal value
  (pool age is `pool_age_minutes`; the last hour's activity signals only for
  a trend strategy's candidates); open positions are `p0`…`p9` with net
  P&L, peak P&L and hold time; strategies are `s0`… with their open
  positions, limits and paper results relative to the stake; plus the free
  slots and free stake as shares. No mint, token name, strategy name or other
  text is sent, and no rationale Claude wrote is ever sent back. A test
  checks that an input holds only fixed keys, enum names, opaque ids and
  numbers.
- **Output: validated whole.** At most 16 KiB of one JSON object with unknown
  fields denied: `enter` (candidate id, `size_bps` 1–10 000, a snake_case
  `reason_code` of at most 32 characters), `exit` (position id) or a lone
  `hold`, and an optional `rationale` (control characters stripped, at most
  300 characters). Ids must come from the input and appear once, and the
  entries' `size_bps` sum to at most 10 000. Anything else drops the whole
  reply, recorded as `invalid_output` with the reason.
- **Checked again.** An entry still needs an intact stored ledger (the
  limits are counted from it; otherwise `book_unavailable`) and, on a fresh
  observation: its strategy enabled at the same version, no position in the mint, a free slot,
  the strategy's open, daily and cooldown limits, and the hard filter. Its
  size is `size_bps` of what the strategy would enter (its share of
  `max_position_usd`, capped by its liquidity share), within the free paper
  stake and cut to the risk limits (above). The seed strategies enter their
  full `max_position_usd`, so Claude chooses any size up to it; a version
  Claude proposes can lower its `position_share_bps`. A refused action is
  recorded as `skip` with the reason (for example `strategy_limit`,
  `no_slot`, `risk_limit`, `total_risk_limit`, `liquidity_too_low`). Exits
  sell at the tick's price with exit reason `agent_exit`.
- **Recorded.** Every call starts with a `skip` row with reason
  `call_started`, written before the call is made; if it cannot be written,
  the call is not made. Then every action and failure is a decision row:
  `enter`, `skip`, `exit`, `hold`, `worker_unavailable` or
  `invalid_output`, with the model. The call's token counts are on its first
  row after the reply only, so rows add up.

**Budget.** A decision call runs only when there are eligible candidates or
open positions. Decision and review calls together run at most every 15
minutes, 4 per hour and 48 per day (rolling; `agent` can only lower the last
two). A decision Claude answered is carried out early in the next tick,
before new candidates are observed; each fresh observation for one of its
entries is cut off after 5 seconds, and entries still left after 20 seconds
are skipped (`apply_deadline`). The budget is counted from the decision
rows, including the `call_started` row of a call still running or cut off
by a restart, so a restart does not reset it. A busy or absent worker (it shares one
background slot with research) skips that cycle without an alarm. A plan
limit backs every call off for 1, 2, then 6 hours. Three invalid replies in a
row pause decisions for 6 hours; the overview shows `paused_until` and
`backoff_until`. A pause by the owner stops new calls and Claude's entries;
exits continue. Claude runs on the subscription worker only (never the
router or a paid API), so its cost is counted as zero in the paper results.

## Strategy review

Once a day (an unanswered review is retried after an hour) Claude's hard
model reviews the strategies: their active configs, with the strategy id
replaced by `s0`…, enabled as 0 or 1, and their paper results, again numbers
and enum names only. It may return at most 3 proposals: a changed config for
an existing strategy, or a config for a new one (`strategy_id` `"new"`).
A new strategy of the `copy` or `trend` family drops the whole reply
(`family_not_allowed`): only the owner's profile brings one in.
Each one is checked before it is recorded:

- `StrategyConfig::validate` against the profile's filter rules: anything
  outside the code and family bounds, or a filter override that loosens the
  profile, is refused (`out_of_bounds`, `loosening`);
- the parent (the `version` Claude kept) must be a version of the same
  strategy (`parent_mismatch`); the family cannot change
  (`family_changed`); an unchanged config is refused (`unchanged`);
- at most 2 new versions per rolling day (`version_cap`) and at most 6
  strategies (`strategy_cap`).

An accepted proposal is backtested on the stored observations of recently
migrated mints (at most 50; with fewer than 5 mints or 500 points it is
marked `unbacktested`), recorded as a new version with author `claude`, its
parent and its rationale (at most 600 characters, display only), and becomes
the strategy's active version. A strategy the owner disabled stays disabled:
Claude can never enable a strategy. A new strategy is named
`claude-<version>` and starts enabled unless `new_strategies_enabled` is
false. Each proposal is recorded as a `propose` row with `accepted` or the
reason it was refused.

Applying a reply is bounded like a decision's entries: the wallet changes
come first and get 20 s, the backtest series load gets 20 s (without it a
proposal is recorded `unbacktested`), and then the proposals get 20 s of
their own. Whatever is left is recorded as `apply_deadline`.

**Copy in the review.** Only with a `copy` profile section; without one no
copy wallet and no copy strategy is sent. The input then also holds:
- the profile's gate thresholds (`min_leader_hold_secs`,
  `min_launch_age_secs`);
- the polled wallets (followed and probation, not disabled; at most 10,
  followed first) as `w0`…`w9`, with numbers only: followed as 0 or 1, buy
  signals and shadow signals seen, round trips, active days, median hold,
  the leader's median return, our median lateness, our copies' net result
  and drawdown in bps of the stake, losing streak, and the number of mints
  our copies left by a rug exit. Addresses, mints and token names stay in
  Core.

Claude may add `"wallets": [{"wallet_id": "w0", "action": "drop"}]`, with
`drop` (dropped for good, reason `claude_review`) or `pause` (disabled with
`changed_by` `claude`, until the owner's signed enable) as the only
actions. Any other action, such as follow, promote, resume or add, drops the
whole reply (`forbidden_wallet_action`), as do an unknown or repeated id and
any unknown field. Both actions stop the wallet's entries at once; its held
positions still exit with it. Each is recorded as a `propose` row
(`wallet_dropped`, `wallet_paused`, or why it failed). Which wallet it hit
is kept only in Core's security audit
(`memecoin.copy_wallet.claude_drop` or `claude_pause`, with the address),
never in a decision row or any later input. A dropped or paused wallet is
never offered again, so a review cannot bring it back.

Claude may change the copy strategy like any other, within the code bounds,
and its `copy` block may also set `min_leader_hold_secs` and
`min_launch_age_secs` (up to a day), which raise the profile's gate
thresholds for the scoring. A copy version may always tighten, but loosen
only back to the owner's values, never past them (`loosening`): the
profile's gate thresholds, and for every other limit the `copy-leaders`
seed's value. That covers the per-signal limits, the sizes, the stops
(dropping the trailing stop counts as loosening), the maximum hold, the
assumed slippage (lower is looser), the daily entries, the cooldown and the
filters (pool at least an hour old, $50k liquidity). The take profit and
the optional entry confirmations have no looser side and stay free within
the code bounds. The code floors (a 30 s hold, a 60 s launch age) still
apply.

## Owner controls

- **Disable** is immediate and needs only the owner's session: entries of
  that strategy stop within the running tick (also when the database cannot
  be reached; a `503` then means the disable holds only until the next
  restart, so retry), and it holds as the owner's disable. Its positions
  keep exiting. Audited as `memecoin.strategy.disable`.
- What a signature enables is the **strategy**, not one version: while it
  stays enabled, later versions Claude writes for it become active without a
  new signature, each within `StrategyConfig::validate` against the
  profile's rules and the review's caps. To stop that, disable the strategy.
- **Enable** needs a device signature, from a device that can approve
  (iOS, Android or macOS): ask for a challenge, then sign
  `meme_strategy_enable_message` (`jarvis-client-core`, domain
  `jarvis-meme-strategy-enable-v1`) over the strategy id, the active version,
  the SHA-256 of that version's parameter JSON, the challenge nonce and the
  device id. A challenge lives 5 minutes in memory, one per device, and is
  used up by the next enable call whatever its outcome. If the strategy's
  active version changed meanwhile, the enable is refused. Audited as
  `memecoin.strategy.enable_challenge` and `memecoin.strategy.enable`.
- Every strategy change shows in its version list with Core's per-field diff
  to the parent, the rationale and the backtest.
- **Copy wallets** have the same pair of switches. A wallet **disable** is
  immediate, needs only the session and works also while copy is off: its copy entries stop at once (also
  without the database; a `503` then means it holds only until the next
  restart, so retry), and its held positions keep exiting. Audited as
  `memecoin.copy_wallet.disable`. **Enable** clears only the owner's flag and
  needs a device signature from a device that can approve: ask for a
  challenge, then sign `meme_copy_wallet_enable_message`
  (`jarvis-client-core`, domain `jarvis-meme-copy-wallet-enable-v1`) over the
  wallet's address, the challenge nonce and the device id. Challenges work as
  for strategies (5 minutes, one per device, used up by the next enable
  call). Enabling never promotes the wallet: a followed or probation wallet
  goes back to probation, shadow only, with its shadow count reset, so it
  is copied again only after it passes probation anew; a candidate or
  dropped wallet keeps its status. Until the follower has read the wallet
  again (at most a minute), its swaps are shadowed whatever status the
  follower read before. The gates and drop rules apply to it
  again from the next daily scoring on (disabled wallets are not scored
  meanwhile). After a `503` on
  disable, retry the disable before asking for an enable challenge. Audited as `memecoin.copy_wallet.enable_challenge`
  and `memecoin.copy_wallet.enable`.

## What a tick does

Every 60 s: value held positions and simulate exits (also while paused);
then, if the stored ledger replays exactly, a strategy is enabled and the
trader is not paused, poll discovery (at most every 2 minutes), observe up to
5 mints (watchlist first, then discovered mints; each at most every 15
minutes, through the per-provider pacing of `jarvis-market-data`), run the
filter and the strategies, and simulate entries; finally report from the
stored ledger. The price and liquidity of every held, watchlist and observed
mint are recorded each tick for the signals. Discovered mints are only seen
when they are observed as candidates, so their series are sparser than the
watchlist's, unless the profile opts in to `trend`: then every 5 minutes,
last in the tick, a watch sweep fetches the due discovered mints that were
not held, watched or observed this tick nor answered in the last 15
minutes, least recently answered first. It makes at most 67 calls of 30
mints, through the same pacing, within 20 s or what the tick has left
after 12 s for writing its observations. It records a point for each mint
deep enough for the profile's minimum liquidity. While a trend strategy can
enter, the 3 swept mints with the highest positive `volume_accel1h` go in
front of the observe queue from the next tick on.
A DexScreener pool that fails to decode is logged with its mint, louder when
it was deeper than the mint's main pool. A
write failure stops the tick before anything is simulated on it.

- An exit that fails or cannot be priced is retried on later ticks; after 10
  such attempts the position is marked `stuck` (shown in the overview), is
  no longer retried and keeps its slot. Failed-attempt fees are summed per
  day, so they cannot grow the ledger without bound.
- If the stored ledger no longer replays exactly or exceeds 100 000 rows,
  entries and the report stop until the owner investigates; exits continue.
  The overview shows a fixed reason as `last_error` (details are in the
  log, reported once).
- A ledger dated more than five minutes ahead of the clock stops the whole
  tick, so events are never stamped into the future.
- If the pause state cannot be read, that tick makes no entries.

A candidate row is written only when a mint's verdict changes. Daily
housekeeping prunes, in bounded batches:

- candidate rows and the hourly gate snapshots after 30 days;
- strategy-agent decisions after 90 days;
- price and liquidity observations after 72 hours, except the first one of
  each mint and UTC day, which is kept for 60 days;
- universe entries (recently migrated tokens) 7 days after the migration.

Trips, costs, strategies and strategy versions are kept for the paper gate.

**LP status:** the LP of the main pool (the deepest DexScreener pair; other
pools of the token are not checked) is read on chain, only for PumpSwap,
Raydium AMM v4 and Raydium CPMM pools. The pool account must be owned by one
of those programs and hold the pair's two mints. LP counts as burned when the
LP mint supply is zero, or when at most 1% of it sits outside accounts owned
by the incinerator or, for PumpSwap, the pool itself. Everything else (other
venues such as CLMM or DLMM, LP in a wallet, a Raydium pool authority or a
third-party locker, unreadable data, the two RPC providers disagreeing) is
rejected with `lp_not_secured`; time locks are never recognised. The verified
pool vaults are left out of the top-holder share.

## Rug checks

Code, not Claude, for every strategy.

**At entry**, after a mint passed the hard filter for at least one strategy:

- The creator is read from the mint's pump.fun bonding curve (it stays after
  the coin graduates), through both RPC providers. It is the curve's
  `tax_exempt_creator` (the wallet that created the coin; curves from before
  2026-11-27 lack it), or else its `creator`, each only when it is a
  wallet. Fee
  sharing and holder rewards put a program address there, which holds no
  tokens; such a coin, without a tax-exempt creator, is rejected with
  `data_unavailable`. PumpSwap pools are not used: anyone can create one
  and name any `coin_creator`.
- Only a mint without a pump.fun bonding curve (for example an older
  watchlist token) skips the creator checks. Otherwise the creator's
  balance of the mint is read through both providers (they must agree) and
  the mint is rejected with `creator_holds_too_much` above 5% of the supply,
  or with `creator_selling` when it fell by at least 1% of the supply since
  the previous observation.
- With `bundle_check`, the mint's signatures are walked back from the newest
  (at most 5 pages of 1000) to its first transaction, and the successful
  transactions of its first 2 slots (at most 40) are read; one of them must
  create the mint's first token accounts, or the provider's history did not
  reach the launch. When at least 3 distinct signers together received more
  than 20% of the supply there, the mint is rejected with `bundled_launch`,
  a verdict kept until restart. **Depth limit:** plain RPC
  `getSignaturesForAddress` pages back newest first, so a mint with more
  than 5000 transactions cannot be judged. Most tokens that pass the other
  filters (an hour old, $50k liquidity) have that many, so with
  `bundle_check` on expect most candidates to be rejected with
  `data_unavailable`; such an unknown launch is walked again after 6 hours.
- A read that fails or does not finish in time rejects with
  `data_unavailable`. The candidates of a tick share 9 s, each an equal
  part.
- An entry Claude chose is checked again (within 5 s) right before it is
  simulated.

**While held**, every tick (within 6 s for all positions together, least
recently quoted first): the sale of the whole position is quoted with
Jupiter, and every 5 minutes the creator's balance is read again (one call
per RPC provider). A position without a sell route is valued at zero. It is
closed with `rug_exit`, before any other exit, when:

- the creator sold at least 1% of the supply since our entry;
- pool liquidity fell by `rug_exit_liquidity_drop_bps` from entry (also
  when the mint itself could not be read);
- no sell route was found on 2 quotes in a row.

A rug exit sells at the fresh quote less the strategy version's exit
slippage (the widest allowed, 50%, for a version without a typed config).
Without a route it counts as a failed exit and is retried next tick, until
it is `stuck`; without a quote (no time left, a provider error or rate
limit) it waits for the next tick without counting. The rug checks take at
most 15 s of a tick (6 s held, 9 s entries), so with discovery (15 s) and
Claude's decision (20 s) they stay inside the 55 s tick, and no provider
call starts once a check's time is up. This state is kept in memory: after a restart the creator's balance
at entry is taken from the first read, so a sale while Core was down is
missed.

## Discovery

When a pump.fun bonding curve completes, pump.fun migrates it to a PumpSwap
pool. Every migration writes to the pump.fun migration account
(`39azUYFWPz3VHgKCf3VChUwbpURdCHRxjWVowf5jUJjg`, the `withdraw_authority` of
pump.fun's Global account), so discovery polls `getSignaturesForAddress` on
that account and reads each new transaction with `getTransaction`. A
transaction counts only if a top-level pump.fun `migrate` or `migrate_v2`
instruction succeeded and called PumpSwap; a repeated migrate on an already
migrated curve is ignored. Its mint and pool are kept.

- At most 200 signatures per poll and 25 transactions read per poll; the
  rest is read on the next poll. A poll is cut off after 15 s.
- Failed transactions and signatures older than 72 hours are skipped
  unread, and a transaction that does not parse is skipped. A malformed
  signature list, a rate limit or a transport error ends the poll, which
  resumes at the same signature later.
- At most 2000 mints are kept, each once, for 72 hours after its migration
  (the oldest is dropped first). A mint is offered as a candidate from
  30 minutes after its migration on. With 5 observations per tick, shared
  with the watchlist, a busy day can leave some unobserved.
- Discovered mints are stored in the universe table after each poll, and
  those within the 72-hour window are loaded again at startup, so a restart
  keeps them. The poll position is not stored: after a restart discovery
  starts from the newest 200 signatures.

Discovery reads only the primary RPC provider. A discovered mint is just a
name to look at: it goes through the same DexScreener pair, cross-checked
RPC reads and hard filters as a watchlist mint, so a wrong answer can only
cost a candidate, never let one through.

## Copy wallets

Paper only, like everything here. With a `copy` section Core follows a few
wallets and records what copying them would have done.

**Wallets** move from candidate to probation to followed, or are dropped
(the reason is stored). An owner's disable sticks until the owner enables
the wallet again; a followed wallet then starts probation over.
- Owner seed wallets are added as candidates.
- Once a day, at most 50 candidates are harvested: wallets that bought at
  least 2 of the day's winners. A winner is a mint that passed the filter and
  rose at least 50% over 24 hours by our own observations; the top 5 are used,
  reading 100 transactions of each one's main pool.
- Once a day every wallet that is not dropped is rescored through the code's
  gates (sample size, hold time, launch buys, bot activity, wash trading,
  profit quality). The first day reads its newest 100 transactions; each
  later day adds its newest 100 new ones, so the history deepens. That memory
  is lost on a restart.
- **The insider gate is not evaluated yet:** no wallet's created mints or
  plain transfers in are read, so it passes every wallet.
- A candidate that fails the gates rests 7 days before it is scored again,
  and a discovered one is then removed. Free polling slots go to the best
  passing candidates, on probation. A probation wallet whose shadow copies
  work (at least 10, median return above zero, median lateness at most
  800 bps) is followed. Only shadows since its probation began count (its
  `changed_at`), so an owner's enable starts the count over.
- The scoring reads the wallets once and is slow. It writes a wallet's
  numbers and status only while the wallet is still as it read it (same
  status and `changed_at`, not disabled), so an owner's disable or enable
  made during a run is never undone; such a wallet waits for the next run.
- Drop rules apply to probation and followed wallets: drawdown, losing
  streak, rug exposure, front-running copiers, too-fast holds, inactivity and
  clusters.
- The hold and launch-age thresholds are the profile's, raised by the copy
  strategy's active version when Claude's review raised them. When that
  version cannot be read, the day's rescoring is skipped.
- Claude's daily review may drop or pause a polled wallet (see
  [Strategy review](#strategy-review)); it can never follow, promote, enable
  or add one.

**Polling.** The followed and probation wallets the owner has not disabled
are polled (followed first, at most `max_polled_wallets`), plus the leaders
of held copy positions whatever their state.
- A leader of a held position is polled every 15 s, other wallets every
  minute, and wallets quiet for two weeks every 15 minutes.
- A poll is one `getSignaturesForAddress` since the last signature read (up
  to 1,000 in one call) and at most 10 `getTransaction` calls, oldest unread
  first, within 5 s. A transaction the provider does not have yet holds the
  poll back up to 3 times.
- After a restart only swaps younger than 120 s are read.
- Polling reads the primary RPC provider only.

**RPC budget.** All copy calls (polling, scoring, harvest) share a budget of
12,000 calls per UTC day.
- From 80% of it on, wallets without a held position are polled every 2
  minutes. Once it is spent, only the leaders of held positions are polled.
- Scoring uses at most 2,500 calls, about one a second, never past 4,000
  calls into the day, and stops at the first rate limit.
- After a restart the share of the day already gone counts as spent.
- A rate limit backs polling off from 30 s up to 15 minutes.
- **Measure the paper trader's own RPC use before enabling copy:** both use
  the same provider and its free tier.

**The copy strategy.** With a `copy` section Core seeds `copy-leaders`
(family `copy`) **disabled**, at the next free version above the A, B and C
seeds; only the owner's signed enable starts it.
- Its filter overrides (pool at least an hour old, $50k liquidity) can only
  tighten the profile's rules. If the profile's own rules are stricter, the
  seed would loosen them, so it is left out and a warning is logged: then
  there is no copy strategy until the rules allow it.
- It never enters from the tick's scan, but it shares the slots: enabling it
  splits `max_open_positions` among one more strategy, and its positions
  count against the per-trade and total risk limits like any other.

**Copy signals.** Probation and followed wallets' swaps reach the paper task
through a queue of 64 (sales get room up to 128). The paper task stays the
ledger's only writer: ticks and copy runs take turns, a due copy run follows
each tick, and a tick waits at most one copy run.
- A run takes swaps one at a time in the order received. Each has 20 s, and
  no new one starts 25 s into the run.
- A failed run backs off from 5 s up to 5 minutes; its sale is tried again
  up to 5 times.
- A followed wallet's buy fills `decision_delay_ms` after it was seen, at a
  fresh Jupiter quote. Before that it must pass, in order:
  - the sold-out, owner-disable, stale (also when its turn came too late),
    small-leader, strategy-disable and pause checks;
  - the slots, the strategy's share and daily limits, one position per mint,
    and the cooldown (also for a mint closed earlier in the same run);
  - the hard filter and the rug checks.

  It is then cut to the risk limits. A quote more than `max_chase_bps` above
  the leader's price is skipped as `price_ran`. Every outcome is recorded as
  a copy signal with our price and lateness.
- A buy on top of a position we copy only moves the base of its exit and is
  handled at once. If the leader sold out of that buy before its turn came,
  the copy exits after the next tick instead, and that sale is recorded as
  the exit's signal.
- **Leader exit:** when a sale leaves the leader at most
  (1 − `leader_exit_share_bps`) of what it held right after its last buy,
  the copy sells at a fresh quote (`leader_exit`). A sale from a slot before
  the buy we copied is never its exit. The position's code stops apply as
  for any position.
- A probation wallet's swaps are quoted the same way and recorded as
  `shadow`; they open nothing.
- After each tick, the leader of a held copy position not known yet (after a
  restart) is checked once: its balance now against what it held after the
  buy we copied. If it sold at least the exit share meanwhile, the copy
  exits. When a read fails, the check is tried again after the next tick.
- **Removing the `copy` section** stops the follower and new copy entries;
  positions already held then exit only by their code stops.

## API (owner session, like every `/v1` route)

- `GET /v1/trading/meme/overview`: enabled, running, paused, stake, equity,
  P&L net of fees, failed attempts and AI cost, open positions (each with its
  strategy version), gate report and goal progress, for the whole paper
  book; with `agent` set, Claude's call budget (`agent`). The top-level `strategy_version` is **deprecated** and kept for
  older clients: it is the active version of the first strategy by id
  (normally `a-survivor-momentum`) and scopes nothing else in the response.
- `GET /v1/trading/meme/candidates?limit=1..100&before=<cursor>` (default
  50): filter decisions, newest first (`observed_at`, then record id). The
  response carries `next_before` only when older rows exist; pass it as
  `before` for the next page. The cursor is opaque, URL-safe and at most 128
  bytes; a malformed one is a `400`.
- `GET /v1/trading/meme/trades?limit=1..100`: closed paper trades.
- `POST /v1/trading/meme/pause`: stops entries at once and persists the pause
  (security audit `memecoin.paper.pause`). Exits continue. A `503` means the
  pause holds only until the next restart; retry until it answers `200`.
- `GET /v1/trading/meme/strategies`: every strategy with its family, active
  version, enabled and owner-disabled state, last change and paper results.
- `GET /v1/trading/meme/strategies/{id}`: the same, plus the SHA-256 of the
  active parameters, the 20 newest versions (config, author, parent,
  per-field `diff` to the parent, rationale, backtest) and the latest hourly
  gate snapshot of the active version.
- `POST /v1/trading/meme/strategies/{id}/disable`: disable at once.
- `POST /v1/trading/meme/strategies/{id}/enable/challenge`: `version`,
  `config_sha256`, `config_json` (the exact bytes the hash covers), `nonce`
  (hex), `expires_at` and `message` (`meme-strategy-enable-v1`); `409` when
  the strategy is enabled, `403` from a device that cannot approve.
- `POST /v1/trading/meme/strategies/{id}/enable` with `{"signature": hex}`:
  `401` for a bad signature, `409` without an open challenge or when the
  strategy changed since.
- `GET /v1/trading/meme/decisions?limit=1..100` (default 50): the strategy
  agent's decision rows, newest first. Rationales are display only.

- `GET /v1/trading/meme/copy/wallets`: every copy wallet, dropped ones last
  (most recently changed first), each with `address`, `source`, `status`,
  `disabled_by_owner`, `drop_reason`, `score`, `round_trips`, `mints`,
  `active_days`, `median_hold_secs`, `median_return_bps`,
  `median_lateness_bps`, `shadow_signals`, `net_pnl_usd`,
  `max_drawdown_usd`, `profit_factor`, `losing_streak`, `last_trade_at`,
  `scored_at`, `changed_at` and `changed_by`. Top level: `enabled` (the
  profile has a `copy` section and the follower runs), `budget` (`used`,
  `limit` and `throttled` for the UTC day; `null` while copy is off or the
  budget cannot be read),
  `insider_gate_evaluated` (`false` for now) and `thresholds`, so apps
  hard-code none of them: the effective `min_leader_hold_secs` (the
  profile's, raised by the copy strategy's active version),
  `probation` (`min_shadow_signals`, `median_return_above_bps`,
  `max_median_lateness_bps`) and `drop` (`drawdown_usd`, which is `null`
  while copy is off, `losing_streak`, `rugged_mints`, `front_runs` within
  `front_run_window_secs`, `too_fast_window_days`, `dormant_after_days`,
  `inactive_after_days`, `cluster_same_slot_buys`; each drops the wallet
  once reached).
- `GET /v1/trading/meme/copy/wallets/{address}`: the same row plus its 20
  newest `signals`; `400` for an address that is not base58, `404` for an
  unknown one.
- `GET /v1/trading/meme/copy/signals?limit=1..200` (default 50): copy
  signals, newest first, each with `id`, `wallet`, `mint`, `side`,
  `leader_at`, `detected_at`, `fill_at`, `leader_price_usd`,
  `our_price_usd`, `lateness_bps`, `outcome` (`entered`, `shadow` or
  `skipped`), `skip_reason`, `trip_id` and `strategy_version`.
- `POST /v1/trading/meme/copy/wallets/{address}/disable`: disable at once.
- `POST /v1/trading/meme/copy/wallets/{address}/enable/challenge`: `address`,
  `nonce` (hex), `expires_at` and `message` (`meme-copy-wallet-enable-v1`);
  `409` when the owner has not disabled the wallet, `403` from a device that
  cannot approve.
- `POST /v1/trading/meme/copy/wallets/{address}/enable` with
  `{"signature": hex}`: `401` for a bad signature, `409` without an open
  challenge.

The enable challenge and the enable answer `503` while copy is off (no
`copy` section); every copy write answers `503` when the database cannot be
reached. A disable is never refused for copy being off. An owner disable and
enable never interleave.

Strategy writes are limited to 30 per device and minute, and copy wallet
writes separately to 30 per device and minute. Core sends the
realtime event `trading.meme.strategy_changed` (`strategy_id`, `version`,
`enabled`) after an owner disable or enable and after a review records a
version, and `trading.meme.decision` (`id`) for each decision row the
strategy agent stored, except the `call_started` marker, and
`trading.meme.copy_wallet_changed` (no fields) after the daily scoring moves
a wallet and after an owner disable or enable. All are hints to reload the
routes above, may repeat a state the app already has, and carry no market
data, address or rationale.

## Resuming

There is no resume over HTTP. To clear a pause, copy `paused_at` from the
overview into `JARVIS_MEMECOIN_PAPER_RESUME_PAUSED_AT` in `core.env` and
restart Core. Only the pause made at exactly that time is cleared, so the
setting can never undo a later pause; remove the line afterwards.

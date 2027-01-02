BEGIN TRANSACTION;
-- Signal copier: channels, their owner-approved configs, and what became of
-- each signal: ids, times, the typed parse result and reason codes. Core
-- never writes message text. No row is a mandate or a limit either; those live
-- in the copier broker. Additive: new, empty tables only.

-- One followed channel. `active_version` is the approved config that takes
-- entries, or NONE when the channel takes none.
DEFINE TABLE IF NOT EXISTS copier_channels SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD id ON copier_channels TYPE string ASSERT record::id($value) = /^[0-9]{1,20}$/;
DEFINE FIELD guild_id ON copier_channels TYPE string ASSERT $value = /^[0-9]{1,20}$/;
DEFINE FIELD name ON copier_channels TYPE string ASSERT string::len($value) >= 1 AND string::len($value) <= 100;
DEFINE FIELD active_version ON copier_channels TYPE option<int> ASSERT $value = NONE OR $value >= 1;
DEFINE FIELD changed_at ON copier_channels TYPE datetime;
DEFINE FIELD changed_by ON copier_channels TYPE string ASSERT string::len($value) >= 1 AND string::len($value) <= 64;
DEFINE INDEX IF NOT EXISTS copier_channels_id ON copier_channels FIELDS id UNIQUE;

-- One row, `copier_guards:create`, that every new config version writes first
-- in its transaction, so two at once conflict and the channel limit holds.
DEFINE TABLE IF NOT EXISTS copier_guards SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD touched_at ON copier_guards TYPE datetime;

-- Immutable config versions, keyed `<channel>:<version>`. A draft changes
-- nothing until an approval activates it.
DEFINE TABLE IF NOT EXISTS copier_configs SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD id ON copier_configs TYPE string ASSERT record::id($value) = /^[0-9]{1,20}:[0-9]{1,9}$/;
DEFINE FIELD channel_id ON copier_configs TYPE string ASSERT $value = /^[0-9]{1,20}$/;
DEFINE FIELD version ON copier_configs TYPE int ASSERT $value >= 1;
DEFINE FIELD parent_version ON copier_configs TYPE option<int> ASSERT $value = NONE OR ($value >= 1 AND $value < version);
DEFINE FIELD author ON copier_configs TYPE string ASSERT $value IN ['owner', 'jarvis'];
DEFINE FIELD config ON copier_configs TYPE string ASSERT string::len($value) >= 2 AND string::len($value) <= 81920;
DEFINE FIELD config_sha256 ON copier_configs TYPE string ASSERT $value = /^[0-9a-f]{64}$/;
DEFINE FIELD created_at ON copier_configs TYPE datetime;
DEFINE INDEX IF NOT EXISTS copier_configs_channel_version ON copier_configs FIELDS channel_id, version UNIQUE;

-- Owner approvals, append-only and keyed by request id, so each is used at
-- most once. `signed` is the whole signed request: Core verifies it again
-- whenever it loads the config.
DEFINE TABLE IF NOT EXISTS copier_approvals SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD id ON copier_approvals TYPE string ASSERT record::id($value) = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
DEFINE FIELD channel_id ON copier_approvals TYPE string ASSERT $value = /^[0-9]{1,20}$/;
DEFINE FIELD version ON copier_approvals TYPE int ASSERT $value >= 1;
DEFINE FIELD config_sha256 ON copier_approvals TYPE string ASSERT $value = /^[0-9a-f]{64}$/;
DEFINE FIELD signed ON copier_approvals TYPE string ASSERT string::len($value) >= 2 AND string::len($value) <= 4096;
DEFINE FIELD approved_at ON copier_approvals TYPE datetime;
DEFINE INDEX IF NOT EXISTS copier_approvals_id ON copier_approvals FIELDS id UNIQUE;
DEFINE INDEX IF NOT EXISTS copier_approvals_channel ON copier_approvals FIELDS channel_id;

-- One message of an allowlisted author, keyed by message id. `outcome` is
-- the typed parse result as JSON. `seq`, `instance_id` and the first entry
-- result survive every edit; `edit_outcome` is the newest result that did not
-- replace `outcome`. `dispatched` is true once a dispatch row exists; it only
-- picks the retention.
DEFINE TABLE IF NOT EXISTS copier_signals SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD id ON copier_signals TYPE string ASSERT record::id($value) = /^[0-9]{1,20}$/;
DEFINE FIELD channel_id ON copier_signals TYPE string ASSERT $value = /^[0-9]{1,20}$/;
DEFINE FIELD author_id ON copier_signals TYPE string ASSERT $value = /^[0-9]{1,20}$/;
DEFINE FIELD seq ON copier_signals TYPE int ASSERT $value >= 0;
DEFINE FIELD instance_id ON copier_signals TYPE string ASSERT $value = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
DEFINE FIELD posted_at ON copier_signals TYPE datetime;
DEFINE FIELD edited_at ON copier_signals TYPE option<datetime>;
DEFINE FIELD received_at ON copier_signals TYPE datetime;
DEFINE FIELD backfilled ON copier_signals TYPE bool;
DEFINE FIELD kind ON copier_signals TYPE string ASSERT $value IN ['entry', 'followup', 'skipped'];
DEFINE FIELD signal_like ON copier_signals TYPE bool;
DEFINE FIELD outcome ON copier_signals TYPE string ASSERT string::len($value) <= 4096;
DEFINE FIELD edit_outcome ON copier_signals TYPE option<string> ASSERT $value = NONE OR string::len($value) <= 4096;
DEFINE FIELD reason ON copier_signals TYPE option<string> ASSERT $value = NONE OR $value = /^[a-z0-9_]{1,64}$/;
DEFINE FIELD edit_reason ON copier_signals TYPE option<string> ASSERT $value = NONE OR $value = /^[a-z0-9_]{1,64}$/;
DEFINE FIELD target_message_id ON copier_signals TYPE option<string> ASSERT $value = NONE OR $value = /^[0-9]{1,20}$/;
DEFINE FIELD config_version ON copier_signals TYPE int ASSERT $value >= 1;
DEFINE FIELD dispatched ON copier_signals TYPE bool DEFAULT false;
DEFINE INDEX IF NOT EXISTS copier_signals_id ON copier_signals FIELDS id UNIQUE;
DEFINE INDEX IF NOT EXISTS copier_signals_author_posted ON copier_signals FIELDS channel_id, author_id, posted_at;
DEFINE INDEX IF NOT EXISTS copier_signals_posted ON copier_signals FIELDS posted_at;

-- One entry for the copier broker and its answer, keyed
-- `<environment>:<message id>`, with `-e<ms>` for an edit. `intent` is the
-- typed entry as JSON, `config_version` the version that read it and
-- `edited_at` the time of that text. `trade` is the broker's typed trade
-- status as JSON.
DEFINE TABLE IF NOT EXISTS copier_dispatches SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD id ON copier_dispatches TYPE string ASSERT record::id($value) = /^(simulation|production):[0-9]{1,20}(-e[0-9]{1,16})?$/;
DEFINE FIELD message_id ON copier_dispatches TYPE string ASSERT $value = /^[0-9]{1,20}$/;
DEFINE FIELD channel_id ON copier_dispatches TYPE string ASSERT $value = /^[0-9]{1,20}$/;
DEFINE FIELD environment ON copier_dispatches TYPE string ASSERT $value IN ['simulation', 'production'];
DEFINE FIELD result ON copier_dispatches TYPE string ASSERT $value = /^[a-z0-9_]{1,64}$/;
DEFINE FIELD reason ON copier_dispatches TYPE option<string> ASSERT $value = NONE OR $value = /^[a-z0-9_]{1,64}$/;
DEFINE FIELD config_version ON copier_dispatches TYPE int ASSERT $value >= 1;
DEFINE FIELD intent ON copier_dispatches TYPE string ASSERT string::len($value) <= 4096;
DEFINE FIELD trade ON copier_dispatches TYPE option<string> ASSERT $value = NONE OR string::len($value) <= 4096;
DEFINE FIELD edited_at ON copier_dispatches TYPE option<datetime>;
DEFINE FIELD t_sent ON copier_dispatches TYPE datetime;
DEFINE FIELD t_reply ON copier_dispatches TYPE option<datetime>;
DEFINE FIELD updated_at ON copier_dispatches TYPE datetime;
DEFINE INDEX IF NOT EXISTS copier_dispatches_id ON copier_dispatches FIELDS id UNIQUE;
DEFINE INDEX IF NOT EXISTS copier_dispatches_message ON copier_dispatches FIELDS message_id;
DEFINE INDEX IF NOT EXISTS copier_dispatches_environment_sent ON copier_dispatches FIELDS environment, t_sent;
DEFINE INDEX IF NOT EXISTS copier_dispatches_result ON copier_dispatches FIELDS result;

-- One follow-up of an entry, keyed like a dispatch, with `-d` for a deletion
-- of the entry. Also one that is not sent. `actions` is exactly what the
-- broker is asked, and `left_out` what it did not do, both typed JSON.
-- A row without a target is never sent: it is not known which trade is meant.
-- `notified_at` is when the owner was told of it, or needed not to be.
DEFINE TABLE IF NOT EXISTS copier_followups SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD id ON copier_followups TYPE string ASSERT record::id($value) = /^(simulation|production):[0-9]{1,20}(-e[0-9]{1,16}|-d)?$/;
DEFINE FIELD message_id ON copier_followups TYPE string ASSERT $value = /^[0-9]{1,20}$/;
DEFINE FIELD target_message_id ON copier_followups TYPE option<string> ASSERT $value = NONE OR $value = /^[0-9]{1,20}$/;
DEFINE FIELD channel_id ON copier_followups TYPE string ASSERT $value = /^[0-9]{1,20}$/;
DEFINE FIELD environment ON copier_followups TYPE string ASSERT $value IN ['simulation', 'production'];
DEFINE FIELD link ON copier_followups TYPE string ASSERT $value IN ['reply', 'last_signal', 'edit', 'delete'];
DEFINE FIELD actions ON copier_followups TYPE string ASSERT string::len($value) <= 1024;
DEFINE FIELD config_version ON copier_followups TYPE int ASSERT $value >= 1;
DEFINE FIELD result ON copier_followups TYPE string ASSERT $value = /^[a-z0-9_]{1,64}$/;
DEFINE FIELD reason ON copier_followups TYPE option<string> ASSERT $value = NONE OR $value = /^[a-z0-9_]{1,64}$/;
DEFINE FIELD left_out ON copier_followups TYPE option<string> ASSERT $value = NONE OR string::len($value) <= 2048;
DEFINE FIELD posted_at ON copier_followups TYPE datetime;
DEFINE FIELD edited_at ON copier_followups TYPE option<datetime>;
DEFINE FIELD t_added ON copier_followups TYPE datetime;
DEFINE FIELD t_first_sent ON copier_followups TYPE option<datetime>;
DEFINE FIELD t_sent ON copier_followups TYPE option<datetime>;
DEFINE FIELD t_reply ON copier_followups TYPE option<datetime>;
DEFINE FIELD notified_at ON copier_followups TYPE option<datetime>;
DEFINE FIELD updated_at ON copier_followups TYPE datetime;
DEFINE INDEX IF NOT EXISTS copier_followups_id ON copier_followups FIELDS id UNIQUE;
DEFINE INDEX IF NOT EXISTS copier_followups_message ON copier_followups FIELDS message_id;
DEFINE INDEX IF NOT EXISTS copier_followups_target ON copier_followups FIELDS target_message_id;
DEFINE INDEX IF NOT EXISTS copier_followups_result ON copier_followups FIELDS result;
DEFINE INDEX IF NOT EXISTS copier_followups_added ON copier_followups FIELDS t_added;

-- How far Core has handled the ingest stream, and the last gap that concerns
-- every channel: one row, `ingest`.
DEFINE TABLE IF NOT EXISTS copier_cursor SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD id ON copier_cursor TYPE string ASSERT record::id($value) = 'ingest';
DEFINE FIELD instance_id ON copier_cursor TYPE string ASSERT $value = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
DEFINE FIELD seq ON copier_cursor TYPE int ASSERT $value >= 0;
DEFINE FIELD last_gap_seq ON copier_cursor TYPE int ASSERT $value >= 0;
DEFINE FIELD last_gap_at ON copier_cursor TYPE datetime;
DEFINE FIELD updated_at ON copier_cursor TYPE datetime;

-- The last gap in one channel, keyed by channel id. A gap that concerns every
-- channel is in `copier_cursor`.
DEFINE TABLE IF NOT EXISTS copier_gaps SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD id ON copier_gaps TYPE string ASSERT record::id($value) = /^[0-9]{1,20}$/;
DEFINE FIELD instance_id ON copier_gaps TYPE string ASSERT $value = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
DEFINE FIELD seq ON copier_gaps TYPE int ASSERT $value >= 0;
DEFINE FIELD at ON copier_gaps TYPE datetime;
DEFINE FIELD updated_at ON copier_gaps TYPE datetime;
DEFINE INDEX IF NOT EXISTS copier_gaps_id ON copier_gaps FIELDS id UNIQUE;

UPDATE schema_version:baseline SET version = 28, applied_at = time::now();
COMMIT TRANSACTION;

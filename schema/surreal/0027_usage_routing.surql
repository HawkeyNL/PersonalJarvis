BEGIN TRANSACTION;
-- Core records how each LLM call was routed, but no migration declared these
-- fields. SurrealDB 2.x dropped them from the SCHEMAFULL table without an
-- error; SurrealDB 4 refuses the whole write. Additive: older rows keep NONE.
DEFINE FIELD IF NOT EXISTS requested_route ON llm_usage TYPE option<string>;
DEFINE FIELD IF NOT EXISTS actual_provider ON llm_usage TYPE option<string>;
DEFINE FIELD IF NOT EXISTS cost_estimate_classification ON llm_usage TYPE option<string>;

-- SurrealDB 2.x read `array<T, N>` as at most N elements; SurrealDB 4 reads it
-- as exactly N. Keep the 2.x meaning with an explicit length assertion.
DEFINE FIELD OVERWRITE skipped_positions ON ibkr_portfolio TYPE array<object> ASSERT array::len($value) <= 50;
DEFINE FIELD OVERWRITE phases ON roadmaps TYPE array<string> ASSERT array::len($value) <= 20 AND array::len(array::distinct($value)) = array::len($value);
DEFINE FIELD OVERWRITE depends_on ON roadmap_items TYPE array<string> ASSERT array::len($value) <= 20 AND array::len(array::distinct($value)) = array::len($value);
DEFINE FIELD OVERWRITE links ON roadmap_items TYPE array<object> ASSERT array::len($value) <= 10;
DEFINE FIELD OVERWRITE fields ON roadmap_changes TYPE array<string> ASSERT array::len($value) <= 10 AND $value ALLINSIDE ['title', 'description', 'phases', 'status', 'phase', 'position', 'notes', 'depends_on', 'links'];
DEFINE FIELD OVERWRITE ops ON roadmap_proposals TYPE array<string> ASSERT array::len($value) <= 20 AND array::len($value) >= 1;
DEFINE FIELD OVERWRITE priorities ON scheduled_job_runs TYPE array<object> ASSERT array::len($value) <= 20;
DEFINE FIELD OVERWRITE attachments ON chat_messages TYPE option<array<string>> ASSERT $value = NONE OR (array::len($value) <= 4 AND array::len(array::distinct($value)) = array::len($value));
DEFINE FIELD OVERWRITE chains ON crypto_wallets TYPE array<string> ASSERT array::len($value) <= 5 AND array::len(array::distinct($value)) = array::len($value) AND ((kind = 'bitcoin' AND $value = ['bitcoin']) OR (kind = 'solana' AND $value = ['solana']) OR (kind = 'evm' AND array::len($value) >= 1 AND $value ALLINSIDE ['ethereum', 'base', 'arbitrum', 'optimism', 'polygon']));

-- SurrealDB 4 keeps the old bound on an element definition (`x.*`) made
-- under the old parent, so each one is redefined after its parent.
DEFINE FIELD OVERWRITE phases.* ON roadmaps TYPE string ASSERT string::len($value) >= 1 AND string::len($value) <= 60;
DEFINE FIELD OVERWRITE depends_on.* ON roadmap_items TYPE string ASSERT $value = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
DEFINE FIELD OVERWRITE ops.* ON roadmap_proposals TYPE string ASSERT string::len($value) >= 2 AND bytes::len(<bytes>$value) <= 24576;
DEFINE FIELD OVERWRITE attachments.* ON chat_messages TYPE string ASSERT $value = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

UPDATE schema_version:baseline SET version = 27, applied_at = time::now();
COMMIT TRANSACTION;

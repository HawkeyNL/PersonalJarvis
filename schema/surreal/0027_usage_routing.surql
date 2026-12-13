BEGIN TRANSACTION;
-- Core records how each LLM call was routed, but no migration declared these
-- fields. SurrealDB 2.x dropped them from the SCHEMAFULL table without an
-- error; SurrealDB 4 refuses the whole write. Additive: older rows keep NONE.
DEFINE FIELD IF NOT EXISTS requested_route ON llm_usage TYPE option<string>;
DEFINE FIELD IF NOT EXISTS actual_provider ON llm_usage TYPE option<string>;
DEFINE FIELD IF NOT EXISTS cost_estimate_classification ON llm_usage TYPE option<string>;

UPDATE schema_version:baseline SET version = 27, applied_at = time::now();
COMMIT TRANSACTION;

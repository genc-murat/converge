-- Keep old request rows readable and freeze the fallback usage of each new reply.
ALTER TABLE llm_requests ADD COLUMN attempts INTEGER;
ALTER TABLE llm_requests ADD COLUMN estimated_input_tokens INTEGER;
ALTER TABLE llm_requests ADD COLUMN estimated_output_tokens INTEGER;

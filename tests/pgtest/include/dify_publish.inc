--source include/dify_app.inc

CREATE TABLE workflows (
    id UUID DEFAULT gen_random_uuid() NOT NULL,
    tenant_id UUID NOT NULL,
    app_id UUID NOT NULL,
    type VARCHAR(255) NOT NULL,
    version VARCHAR(255) NOT NULL,
    graph TEXT,
    features TEXT,
    created_by UUID NOT NULL,
    created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT CURRENT_TIMESTAMP(0) NOT NULL,
    updated_by UUID,
    updated_at TIMESTAMP WITHOUT TIME ZONE,
    CONSTRAINT workflow_pkey PRIMARY KEY (id)
);
CREATE INDEX workflow_version_idx ON workflows (tenant_id, app_id, version);
ALTER TABLE workflows ADD COLUMN environment_variables TEXT DEFAULT '{}' NOT NULL;
ALTER TABLE workflows ADD COLUMN conversation_variables TEXT DEFAULT '{}' NOT NULL;
ALTER TABLE workflows ALTER COLUMN graph SET NOT NULL;
ALTER TABLE workflows ALTER COLUMN features SET NOT NULL;
ALTER TABLE workflows ALTER COLUMN updated_at SET NOT NULL;
ALTER TABLE workflows ADD COLUMN marked_name VARCHAR DEFAULT '' NOT NULL;
ALTER TABLE workflows ADD COLUMN marked_comment VARCHAR DEFAULT '' NOT NULL;
ALTER TABLE workflows ADD COLUMN rag_pipeline_variables TEXT DEFAULT '{}' NOT NULL;
ALTER TABLE workflows ADD COLUMN kind VARCHAR(255);
ALTER TABLE workflows ADD COLUMN version_number INTEGER;
CREATE UNIQUE INDEX workflow_app_version_number_idx ON workflows (app_id, version_number) WHERE version_number IS NOT NULL;

CREATE TABLE workflow_version_counters (
    app_id UUID NOT NULL,
    last_version_number INTEGER NOT NULL,
    CONSTRAINT workflow_version_counter_pkey PRIMARY KEY (app_id)
);

-- POST /apps/{id}/workflows/draft stores a start -> end graph.
BEGIN;
SELECT EXISTS (
    SELECT *
    FROM workflows
    WHERE workflows.tenant_id = '00000000-0000-4000-8000-000000000001'::UUID
      AND workflows.app_id = '00000000-0000-4000-8000-000000000002'::UUID
      AND workflows.version = 'draft'
) AS has_draft;
SELECT workflows.version,
       workflows.graph::jsonb -> 'nodes' -> 1 -> 'data' ->> 'title' AS node_title
FROM workflows
WHERE workflows.tenant_id = '00000000-0000-4000-8000-000000000001'::UUID
  AND workflows.app_id = '00000000-0000-4000-8000-000000000002'::UUID
  AND workflows.version = 'draft'
LIMIT 1 FOR UPDATE;
INSERT INTO workflows (
    tenant_id, app_id, type, kind, version, id, version_number, marked_name, marked_comment,
    graph, features, created_by, created_at, updated_by, updated_at, environment_variables,
    conversation_variables, rag_pipeline_variables
) VALUES (
    '00000000-0000-4000-8000-000000000001'::UUID, '00000000-0000-4000-8000-000000000002'::UUID,
    'workflow', 'standard', 'draft', '00000000-0000-4000-8000-000000000007'::UUID, NULL, '',
    '',
    '{"nodes": [{"id": "start", "type": "custom", "data": {"type": "start", "title": "Input", "variables": [{"variable": "topic", "label": "Topic", "type": "text-input", "required": true, "max_length": 64}]}, "position": {"x": 80, "y": 120}}, {"id": "end", "type": "custom", "data": {"type": "end", "title": "Result", "outputs": [{"variable": "answer", "value_selector": ["start", "topic"], "value_type": "string"}]}, "position": {"x": 420, "y": 120}}], "edges": [{"id": "start-end", "source": "start", "target": "end", "sourceHandle": "source", "targetHandle": "target", "type": "custom", "data": {"sourceType": "start", "targetType": "end"}}]}',
    '{"file_upload": {}, "text_to_speech": {"enabled": false, "voice": "", "language": ""}, "sensitive_word_avoidance": {"enabled": false}}',
    '00000000-0000-4000-8000-000000000003'::UUID, '2025-01-01T09:15:18.771586'::timestamp,
    NULL::UUID, '2025-01-01T09:15:18.771604'::timestamp, '{}', '{}', '{}'
);
COMMIT;

-- POST /apps/{id}/workflows/publish allocates the first version and switches the app.
BEGIN;
SELECT workflows.version,
       workflows.graph::jsonb -> 'nodes' -> 1 -> 'data' ->> 'title' AS node_title
FROM workflows
WHERE workflows.tenant_id = '00000000-0000-4000-8000-000000000001'::UUID
  AND workflows.app_id = '00000000-0000-4000-8000-000000000002'::UUID
  AND workflows.version = 'draft'
LIMIT 1 FOR UPDATE;
INSERT INTO workflow_version_counters (
    app_id, last_version_number
) VALUES (
    '00000000-0000-4000-8000-000000000002'::UUID, 1
)
ON CONFLICT (app_id) DO UPDATE
SET last_version_number = (workflow_version_counters.last_version_number + 1)
RETURNING workflow_version_counters.last_version_number;
INSERT INTO workflows (
    tenant_id, app_id, type, kind, version, id, version_number, marked_name, marked_comment,
    graph, features, created_by, created_at, updated_by, updated_at, environment_variables,
    conversation_variables, rag_pipeline_variables
) VALUES (
    '00000000-0000-4000-8000-000000000001'::UUID, '00000000-0000-4000-8000-000000000002'::UUID,
    'workflow', 'standard', '2025-01-01 09:16:30.662835',
    '00000000-0000-4000-8000-000000000008'::UUID, 1, 'Release 1', 'Initial version',
    '{"nodes": [{"id": "start", "type": "custom", "data": {"type": "start", "title": "Input", "variables": [{"variable": "topic", "label": "Topic", "type": "text-input", "required": true, "max_length": 64}]}, "position": {"x": 80, "y": 120}}, {"id": "end", "type": "custom", "data": {"type": "end", "title": "Result", "outputs": [{"variable": "answer", "value_selector": ["start", "topic"], "value_type": "string"}]}, "position": {"x": 420, "y": 120}}], "edges": [{"id": "start-end", "source": "start", "target": "end", "sourceHandle": "source", "targetHandle": "target", "type": "custom", "data": {"sourceType": "start", "targetType": "end"}}]}',
    '{"file_upload": {}, "text_to_speech": {"enabled": false, "voice": "", "language": ""}, "sensitive_word_avoidance": {"enabled": false}}',
    '00000000-0000-4000-8000-000000000003'::UUID, '2025-01-01T09:16:30.665715'::timestamp,
    NULL::UUID, '2025-01-01T09:16:30.665715'::timestamp, '{}', '{}', '{}'
);
SELECT apps.name, apps.workflow_id
FROM apps
WHERE apps.tenant_id = '00000000-0000-4000-8000-000000000001'::UUID
  AND apps.id = '00000000-0000-4000-8000-000000000002'::UUID FOR UPDATE;
UPDATE apps
SET workflow_id = '00000000-0000-4000-8000-000000000008'::UUID,
    updated_at = '2025-01-01T09:16:30.685535'::timestamp
WHERE apps.id = '00000000-0000-4000-8000-000000000002'::UUID;
COMMIT;

SELECT apps.name, workflows.marked_name, workflows.version_number
FROM apps JOIN workflows ON apps.workflow_id = workflows.id;

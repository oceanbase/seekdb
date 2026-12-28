-- Dify 1.21.0 migrations and PostgreSQL 17 statements captured through the console API.
-- Use the built-in UUID generator in place of uuid-ossp. Keep IDs and timestamps fixed.
-- Suppress only clock-dependent RETURNING values. Reads project the business fields.

CREATE TABLE apps (
    id UUID DEFAULT gen_random_uuid() NOT NULL,
    tenant_id UUID NOT NULL,
    name VARCHAR(255) NOT NULL,
    mode VARCHAR(255) NOT NULL,
    icon VARCHAR(255),
    icon_background VARCHAR(255),
    app_model_config_id UUID,
    status VARCHAR(255) DEFAULT 'normal'::character varying NOT NULL,
    enable_site BOOLEAN NOT NULL,
    enable_api BOOLEAN NOT NULL,
    api_rpm INTEGER NOT NULL,
    api_rph INTEGER NOT NULL,
    is_demo BOOLEAN DEFAULT false NOT NULL,
    is_public BOOLEAN DEFAULT false NOT NULL,
    created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT CURRENT_TIMESTAMP(0) NOT NULL,
    updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT CURRENT_TIMESTAMP(0) NOT NULL,
    CONSTRAINT app_pkey PRIMARY KEY (id)
);
CREATE INDEX app_tenant_id_idx ON apps (tenant_id);
ALTER TABLE apps ADD COLUMN is_universal BOOLEAN DEFAULT false NOT NULL;
ALTER TABLE apps ADD COLUMN workflow_id UUID;
ALTER TABLE apps ALTER COLUMN api_rpm SET NOT NULL;
ALTER TABLE apps ALTER COLUMN api_rpm SET DEFAULT '0';
ALTER TABLE apps ALTER COLUMN api_rph SET NOT NULL;
ALTER TABLE apps ALTER COLUMN api_rph SET DEFAULT '0';
ALTER TABLE apps ADD COLUMN description TEXT DEFAULT ''::character varying NOT NULL;
ALTER TABLE apps ADD COLUMN tracing TEXT;
ALTER TABLE apps ADD COLUMN max_active_requests INTEGER;
ALTER TABLE apps ADD COLUMN icon_type VARCHAR(255);
ALTER TABLE apps ADD COLUMN created_by UUID;
ALTER TABLE apps ADD COLUMN updated_by UUID;
ALTER TABLE apps ADD COLUMN use_icon_as_answer_icon BOOLEAN DEFAULT false NOT NULL;
ALTER TABLE apps ADD COLUMN maintainer UUID;
CREATE INDEX app_tenant_maintainer_idx ON apps (tenant_id, maintainer);

-- POST /apps and PUT /apps/{id}
--disable_result_log
BEGIN;
INSERT INTO apps (
    tenant_id, name, mode, enable_site, enable_api, id, description, icon_type, icon,
    icon_background, app_model_config_id, workflow_id, status, api_rpm, api_rph, is_demo,
    is_public, is_universal, tracing, max_active_requests, created_by, maintainer, updated_by,
    use_icon_as_answer_icon
) VALUES (
    '00000000-0000-4000-8000-000000000001'::UUID, 'Library lookup', 'workflow', true, true,
    '00000000-0000-4000-8000-000000000002'::UUID, 'Find a book', 'emoji', '📚', '#FFEAD5',
    NULL::UUID, NULL::UUID, 'normal', 0, 0, false, false, false, NULL, NULL,
    '00000000-0000-4000-8000-000000000003'::UUID, '00000000-0000-4000-8000-000000000003'::UUID,
    '00000000-0000-4000-8000-000000000003'::UUID, false
)
RETURNING apps.created_at, apps.updated_at;
COMMIT;
--enable_result_log

BEGIN;
UPDATE apps
SET name = 'Library search', description = 'Find titles by keyword', max_active_requests = 0,
    updated_at = '2025-01-01T09:14:55.193991'::timestamp
WHERE apps.id = '00000000-0000-4000-8000-000000000002'::UUID;
COMMIT;

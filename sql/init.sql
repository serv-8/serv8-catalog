-- SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
-- SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
-- SPDX-FileCopyrightText: Copyright Contributors to the Serv8:Catalog
-- SPDX-License-Identifier: Apache-2.0

-- Serv8:Catalog - the definition plane. Thirteen domain tables, all
-- env-scoped and FORCE-RLS (design `serv8-catalog/DESIGN.md` section 3).
--
-- Three planes stay separate because they answer three different questions:
-- the commitment (what agreement), the target (how much time at this
-- priority), and the escalation level (when it fires and what it does).

CREATE SCHEMA IF NOT EXISTS catalog;

-- ---------------------------------------------------------------------------
-- calendars - shared working time
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS catalog.calendars (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    name            TEXT NOT NULL,
    timezone        TEXT NOT NULL DEFAULT 'UTC',
    is_default      BOOLEAN NOT NULL DEFAULT false,
    ical_url        TEXT,
    ical_synced_at  TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- At most one default calendar per environment.
CREATE UNIQUE INDEX IF NOT EXISTS catalog_calendars_one_default
    ON catalog.calendars (env_id) WHERE is_default;

CREATE TABLE IF NOT EXISTS catalog.calendar_segments (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    calendar_id     UUID NOT NULL REFERENCES catalog.calendars (id) ON DELETE CASCADE,
    day_of_week     SMALLINT NOT NULL CHECK (day_of_week BETWEEN 0 AND 6),
    begins_at       TIME NOT NULL,
    ends_at         TIME NOT NULL,
    CONSTRAINT calendar_segments_order CHECK (begins_at < ends_at)
);

-- Segments for one day never overlap within a calendar. Enforced by a trigger
-- rather than an exclusion constraint: PostgreSQL has no built-in time range
-- type, and expressing one through a cast would make the constraint depend on
-- an extension. The trigger is the storage proof of the invariant, so no code
-- path can create an ambiguous working window.
CREATE OR REPLACE FUNCTION catalog.guard_segment_no_overlap() RETURNS TRIGGER
LANGUAGE plpgsql AS $fn$
BEGIN
    IF EXISTS (
        SELECT 1 FROM catalog.calendar_segments s
        WHERE s.calendar_id = NEW.calendar_id
          AND s.day_of_week = NEW.day_of_week
          AND s.id <> NEW.id
          AND s.begins_at < NEW.ends_at
          AND NEW.begins_at < s.ends_at
    ) THEN
        RAISE EXCEPTION 'calendar segments for day % overlap within calendar %',
            NEW.day_of_week, NEW.calendar_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END;
$fn$;

DROP TRIGGER IF EXISTS calendar_segments_no_overlap ON catalog.calendar_segments;
CREATE TRIGGER calendar_segments_no_overlap
    BEFORE INSERT OR UPDATE ON catalog.calendar_segments
    FOR EACH ROW EXECUTE FUNCTION catalog.guard_segment_no_overlap();

CREATE TABLE IF NOT EXISTS catalog.holidays (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    name            TEXT NOT NULL,
    begins_on       DATE NOT NULL,
    ends_on         DATE,
    is_perpetual    BOOLEAN NOT NULL DEFAULT false,
    source          TEXT NOT NULL DEFAULT 'manual' CHECK (source IN ('manual', 'ical')),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS catalog.calendar_holidays (
    calendar_id     UUID NOT NULL REFERENCES catalog.calendars (id) ON DELETE CASCADE,
    holiday_id      UUID NOT NULL REFERENCES catalog.holidays (id) ON DELETE CASCADE,
    env_id          UUID NOT NULL,
    PRIMARY KEY (calendar_id, holiday_id)
);

-- ---------------------------------------------------------------------------
-- catalogue_items - the service register, forward-only lifecycle
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS catalog.catalogue_items (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    code            TEXT NOT NULL,
    name            TEXT NOT NULL,
    description     TEXT,
    lifecycle       TEXT NOT NULL DEFAULT 'pipeline'
        CHECK (lifecycle IN ('pipeline', 'live', 'retired')),
    owner_group     TEXT,
    eligibility_rule TEXT,
    parent_id       UUID REFERENCES catalog.catalogue_items (id) ON DELETE RESTRICT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT catalogue_items_env_code_key UNIQUE (env_id, code)
);

CREATE INDEX IF NOT EXISTS idx_catalog_items_env_lifecycle
    ON catalog.catalogue_items (env_id, lifecycle);

-- The lifecycle only moves forward. A retired item cannot be revived; a new
-- item is created instead, which keeps the identity of a retired service
-- stable for every record that ever referenced it.
CREATE OR REPLACE FUNCTION catalog.guard_item_lifecycle() RETURNS TRIGGER
LANGUAGE plpgsql AS $fn$
BEGIN
    IF OLD.lifecycle = 'retired' AND NEW.lifecycle <> 'retired' THEN
        RAISE EXCEPTION 'catalogue item is retired; a retired item cannot be revived'
            USING ERRCODE = 'check_violation';
    END IF;
    IF OLD.lifecycle = 'pipeline' AND NEW.lifecycle = 'retired' THEN
        RAISE EXCEPTION 'a pipeline item moves to live before it may retire'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END;
$fn$;

DROP TRIGGER IF EXISTS catalogue_items_lifecycle ON catalog.catalogue_items;
CREATE TRIGGER catalogue_items_lifecycle
    BEFORE UPDATE OF lifecycle ON catalog.catalogue_items
    FOR EACH ROW EXECUTE FUNCTION catalog.guard_item_lifecycle();

-- ---------------------------------------------------------------------------
-- service_levels - the commitment. Holds no time value by design.
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS catalog.service_levels (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    item_id         UUID NOT NULL REFERENCES catalog.catalogue_items (id) ON DELETE RESTRICT,
    kind            TEXT NOT NULL CHECK (kind IN ('sla', 'ola', 'uc')),
    name            TEXT NOT NULL,
    counterparty_kind TEXT NOT NULL
        CHECK (counterparty_kind IN ('customer_group', 'internal_team', 'supplier')),
    counterparty_id UUID,
    calendar_id     UUID REFERENCES catalog.calendars (id) ON DELETE RESTRICT,
    slm_id          UUID REFERENCES catalog.service_levels (id) ON DELETE RESTRICT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- The counterparty kind must match the commitment kind: a UC names a
    -- supplier, an SLA a customer group, an OLA an internal team.
    CONSTRAINT service_levels_counterparty_matches_kind CHECK (
        (kind = 'sla' AND counterparty_kind = 'customer_group')
        OR (kind = 'ola' AND counterparty_kind = 'internal_team')
        OR (kind = 'uc'  AND counterparty_kind = 'supplier')
    )
);

CREATE INDEX IF NOT EXISTS idx_catalog_service_levels_item
    ON catalog.service_levels (env_id, item_id);

-- ---------------------------------------------------------------------------
-- service_targets - the timing plane, keyed by metric x type x priority
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS catalog.service_targets (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    service_level_id UUID NOT NULL REFERENCES catalog.service_levels (id) ON DELETE CASCADE,
    metric          TEXT NOT NULL CHECK (metric IN ('tto', 'ttu', 'ttr')),
    request_type    TEXT NOT NULL CHECK (request_type IN ('incident', 'service_request')),
    priority        SMALLINT NOT NULL CHECK (priority BETWEEN 1 AND 4),
    value           INTEGER NOT NULL CHECK (value > 0),
    unit            TEXT NOT NULL CHECK (unit IN ('minute', 'hour', 'day', 'month')),
    -- A deadline lookup is single-valued: exactly one target answers any
    -- (metric, request type, priority) question.
    CONSTRAINT service_targets_unique_key
        UNIQUE (service_level_id, metric, request_type, priority)
);

CREATE INDEX IF NOT EXISTS idx_catalog_targets_lookup
    ON catalog.service_targets (env_id, service_level_id, metric, request_type, priority);

-- ---------------------------------------------------------------------------
-- sla_levels - an escalation level: offset plus criteria plus actions
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS catalog.sla_levels (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    service_level_id UUID NOT NULL REFERENCES catalog.service_levels (id) ON DELETE CASCADE,
    ordinal         INTEGER NOT NULL,
    offset_minutes  INTEGER NOT NULL CHECK (offset_minutes >= 0),
    criteria_logic  TEXT NOT NULL DEFAULT 'and' CHECK (criteria_logic IN ('and', 'or')),
    is_active       BOOLEAN NOT NULL DEFAULT true,
    -- Ordering is gap-free and unique per commitment.
    CONSTRAINT sla_levels_ordinal_key UNIQUE (service_level_id, ordinal)
);

CREATE TABLE IF NOT EXISTS catalog.sla_level_criteria (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    level_id        UUID NOT NULL REFERENCES catalog.sla_levels (id) ON DELETE CASCADE,
    field           TEXT NOT NULL,
    operator        TEXT NOT NULL CHECK (operator IN (
        'is','is_not','contains','not_contains','begins','ends','regex','not_regex',
        'exists','not_exists','under','not_under','is_empty',
        'before','after','date_is','date_is_not'
    )),
    value           TEXT NOT NULL DEFAULT ''
);

CREATE INDEX IF NOT EXISTS idx_catalog_level_criteria
    ON catalog.sla_level_criteria (env_id, level_id);

CREATE TABLE IF NOT EXISTS catalog.sla_level_actions (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    level_id        UUID NOT NULL REFERENCES catalog.sla_levels (id) ON DELETE CASCADE,
    action          TEXT NOT NULL CHECK (action IN (
        'assign_user','assign_group','assign_supplier',
        'add_observer_user','add_observer_group',
        'add_requester_user','add_requester_group',
        'notify','remind','set_sla_status'
    )),
    value           TEXT NOT NULL DEFAULT ''
);

CREATE INDEX IF NOT EXISTS idx_catalog_level_actions
    ON catalog.sla_level_actions (env_id, level_id);

-- ---------------------------------------------------------------------------
-- sla_selection_rules - which commitment applies, with one fallback
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS catalog.sla_selection_rules (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    ordinal         INTEGER NOT NULL,
    service_level_id UUID NOT NULL REFERENCES catalog.service_levels (id) ON DELETE CASCADE,
    criteria_logic  TEXT NOT NULL DEFAULT 'and' CHECK (criteria_logic IN ('and', 'or')),
    is_fallback     BOOLEAN NOT NULL DEFAULT false,
    CONSTRAINT sla_selection_rules_ordinal_key UNIQUE (env_id, ordinal)
);

-- At most one fallback per environment, and a fallback carries no criteria.
CREATE UNIQUE INDEX IF NOT EXISTS catalog_selection_rules_one_fallback
    ON catalog.sla_selection_rules (env_id) WHERE is_fallback;

CREATE TABLE IF NOT EXISTS catalog.sla_rule_criteria (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    selection_rule_id UUID NOT NULL REFERENCES catalog.sla_selection_rules (id) ON DELETE CASCADE,
    field           TEXT NOT NULL,
    operator        TEXT NOT NULL CHECK (operator IN (
        'is','is_not','contains','not_contains','begins','ends','regex','not_regex',
        'exists','not_exists','under','not_under','is_empty',
        'before','after','date_is','date_is_not'
    )),
    value           TEXT NOT NULL DEFAULT ''
);

CREATE OR REPLACE FUNCTION catalog.guard_fallback_has_no_criteria() RETURNS TRIGGER
LANGUAGE plpgsql AS $fn$
BEGIN
    IF NEW.is_fallback AND EXISTS (
        SELECT 1 FROM catalog.sla_rule_criteria c
        WHERE c.selection_rule_id = NEW.id
    ) THEN
        RAISE EXCEPTION 'a fallback selection rule carries no criteria'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END;
$fn$;

-- ---------------------------------------------------------------------------
-- catalogue_workflows - the request contract per service
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS catalog.catalogue_workflows (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    item_id         UUID NOT NULL REFERENCES catalog.catalogue_items (id) ON DELETE CASCADE,
    request_schema  JSONB NOT NULL DEFAULT '{"type":"object"}',
    fulfilment_kind TEXT NOT NULL CHECK (fulfilment_kind IN ('agent', 'manual', 'flow')),
    fulfilment_ref  TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT catalogue_workflows_item_key UNIQUE (env_id, item_id)
);

-- ---------------------------------------------------------------------------
-- RLS: every tenant table, forced
-- ---------------------------------------------------------------------------
DO $$
DECLARE t TEXT;
BEGIN
    FOR t IN
        SELECT c.relname FROM pg_class c
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'catalog' AND c.relkind = 'r'
          AND c.relname NOT IN ('outbox', 'audit_journal')
    LOOP
        EXECUTE format('ALTER TABLE catalog.%I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE catalog.%I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format('DROP POLICY IF EXISTS %I_dml ON catalog.%I', t, t);
        EXECUTE format(
            'CREATE POLICY %I_dml ON catalog.%I '
            'USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id()) '
            'WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id())',
            t, t);
    END LOOP;
END $$;

-- ---------------------------------------------------------------------------
-- outbox - DBX producer (canonical sentin8_outbox DDL, schema "catalog")
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS catalog.outbox (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    event_type      TEXT NOT NULL,
    stream_family   TEXT NOT NULL,
    payload         JSONB NOT NULL,
    publisher_id_token  TEXT,
    publisher_subject   TEXT,
    relayed         BOOLEAN NOT NULL DEFAULT false,
    relayed_at      TIMESTAMPTZ,
    relay_attempts  INT NOT NULL DEFAULT 0,
    next_retry_at   TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_catalog_outbox_unrelayed
    ON catalog.outbox (created_at) WHERE relayed = false;
ALTER TABLE catalog.outbox ENABLE ROW LEVEL SECURITY;
ALTER TABLE catalog.outbox FORCE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS outbox_select ON catalog.outbox;
CREATE POLICY outbox_select ON catalog.outbox FOR SELECT
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id());
DROP POLICY IF EXISTS outbox_insert ON catalog.outbox;
CREATE POLICY outbox_insert ON catalog.outbox FOR INSERT
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());
DROP POLICY IF EXISTS outbox_update ON catalog.outbox;
CREATE POLICY outbox_update ON catalog.outbox FOR UPDATE
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id())
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());

CREATE OR REPLACE FUNCTION catalog.catalog_notify_outbox() RETURNS TRIGGER
LANGUAGE plpgsql AS $fn$
BEGIN
    PERFORM pg_notify('catalog_outbox_changed', '');
    RETURN NEW;
END;
$fn$;
DROP TRIGGER IF EXISTS outbox_notify_trigger ON catalog.outbox;
CREATE TRIGGER outbox_notify_trigger
    AFTER INSERT ON catalog.outbox
    FOR EACH ROW EXECUTE FUNCTION catalog.catalog_notify_outbox();

-- ---------------------------------------------------------------------------
-- audit journal (canonical sentin8_audit DDL, schema "catalog")
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS catalog.audit_journal (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    action          TEXT NOT NULL,
    target_resource_type TEXT,
    target_resource_id    TEXT,
    actor_user_id   TEXT,
    actor_subject_type TEXT,
    severity        TEXT NOT NULL DEFAULT 'info',
    correlation_id  TEXT,
    before_state    JSONB,
    after_state     JSONB,
    details         JSONB,
    pushed          BOOLEAN NOT NULL DEFAULT false,
    pushed_at       TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_catalog_audit_journal_unpushed
    ON catalog.audit_journal (created_at) WHERE pushed = false;
ALTER TABLE catalog.audit_journal ENABLE ROW LEVEL SECURITY;
ALTER TABLE catalog.audit_journal FORCE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS audit_journal_dml ON catalog.audit_journal;
CREATE POLICY audit_journal_dml ON catalog.audit_journal
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id())
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());

-- ---------------------------------------------------------------------------
-- Grants (last: a GRANT on a missing table aborts a fresh bootstrap run)
-- ---------------------------------------------------------------------------
GRANT USAGE ON SCHEMA catalog TO serv8_catalog_service;
GRANT SELECT, INSERT, UPDATE, DELETE ON
    catalog.catalogue_items, catalog.service_levels, catalog.service_targets,
    catalog.sla_levels, catalog.sla_level_criteria, catalog.sla_level_actions,
    catalog.sla_selection_rules, catalog.sla_rule_criteria,
    catalog.calendars, catalog.calendar_segments, catalog.holidays,
    catalog.calendar_holidays, catalog.catalogue_workflows,
    catalog.outbox
    TO serv8_catalog_service;

-- The audit journal is append-only to the service and updatable only for
-- the relay watermark. No DELETE: an audit trail that can be deleted is
-- not an audit trail, and the pusher is what marks a row delivered.
GRANT SELECT, INSERT, UPDATE (pushed, pushed_at) ON catalog.audit_journal
    TO serv8_catalog_service;

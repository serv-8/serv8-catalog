// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Serv8:Catalog
// SPDX-License-Identifier: Apache-2.0

//! Storage for Serv8:Catalog.
//!
//! Every tenant query carries an explicit `env_id` predicate alongside
//! row-level security, and every call sets the tenant context on the same
//! connection it reads from.
//!
//! See `DESIGN.md` section 3.

use sqlx::PgConnection;
use uuid::Uuid;

use serv8::catalog::contracts::{
    Calendar, CalendarSegment, CriteriaLogic, Criterion, CriterionOperator, Holiday, Metric,
    RequestType, TargetUnit,
};

/// Set the row-level-security tenant context and the caller identity.
///
/// The helper is transaction-local, so it MUST run on the connection the query
/// uses.
///
/// # Errors
///
/// Propagates a database failure; a caller that continues after one sees an
/// empty result set.
pub async fn set_tenant_context(
    conn: &mut PgConnection,
    env_id: Uuid,
    auth: &sentin8::auth::client::AuthContext,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT sentin8_set_tenant_context($1, $2, $3, $4, $5, false, $6, $7, 'catalog')")
        .bind(env_id)
        .bind(&auth.claims.sub)
        .bind(&auth.claims.token_tp)
        .bind(&auth.claims.scope)
        .bind(auth.is_platform_admin())
        .bind(auth.claims.is_env_admin())
        .bind(auth.claims.sentin8_auth_user_uuid())
        .execute(conn)
        .await
        .map(|_| ())
}

/// A catalogue item row.
#[derive(Debug, Clone)]
pub struct ItemRow {
    /// The item.
    pub id: Uuid,
    /// Its stable code.
    pub code: String,
    /// Its display name.
    pub name: String,
    /// Its lifecycle state.
    pub lifecycle: String,
    /// The owning group.
    pub owner_group: Option<String>,
    /// The service family parent.
    pub parent_id: Option<Uuid>,
}

/// List catalogue items, optionally filtered by lifecycle.
///
/// # Errors
///
/// Propagates a database failure.
pub async fn list_items(
    conn: &mut PgConnection,
    env_id: Uuid,
    lifecycle: Option<&str>,
) -> Result<Vec<ItemRow>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (Uuid, String, String, String, Option<String>, Option<Uuid>)>(
        r#"SELECT id, code, name, lifecycle, owner_group, parent_id
           FROM catalog.catalogue_items
           WHERE env_id = $1
             AND ($2::text IS NULL OR lifecycle = $2)
           ORDER BY code"#,
    )
    .bind(env_id)
    .bind(lifecycle)
    .fetch_all(&mut *conn)
    .await?;

    Ok(rows
        .into_iter()
        .map(
            |(id, code, name, lifecycle, owner_group, parent_id)| ItemRow {
                id,
                code,
                name,
                lifecycle,
                owner_group,
                parent_id,
            },
        )
        .collect())
}

/// Read a catalogue item by id.
///
/// # Errors
///
/// Propagates a database failure. `Ok(None)` means the item is not in this
/// environment.
pub async fn find_item(
    conn: &mut PgConnection,
    env_id: Uuid,
    item_id: Uuid,
) -> Result<Option<ItemRow>, sqlx::Error> {
    let row = sqlx::query_as::<_, (Uuid, String, String, String, Option<String>, Option<Uuid>)>(
        r#"SELECT id, code, name, lifecycle, owner_group, parent_id
           FROM catalog.catalogue_items
           WHERE env_id = $1 AND id = $2"#,
    )
    .bind(env_id)
    .bind(item_id)
    .fetch_optional(&mut *conn)
    .await?;

    Ok(row.map(
        |(id, code, name, lifecycle, owner_group, parent_id)| ItemRow {
            id,
            code,
            name,
            lifecycle,
            owner_group,
            parent_id,
        },
    ))
}

/// Insert a catalogue item at `pipeline`.
///
/// # Errors
///
/// Propagates a database failure, including the per-environment unique code.
pub async fn insert_item(
    conn: &mut PgConnection,
    env_id: Uuid,
    code: &str,
    name: &str,
    description: Option<&str>,
    owner_group: Option<&str>,
    parent_id: Option<Uuid>,
) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        r#"INSERT INTO catalog.catalogue_items
             (env_id, code, name, description, lifecycle, owner_group, parent_id)
           VALUES ($1, $2, $3, $4, 'pipeline', $5, $6)
           RETURNING id"#,
    )
    .bind(env_id)
    .bind(code)
    .bind(name)
    .bind(description)
    .bind(owner_group)
    .bind(parent_id)
    .fetch_one(&mut *conn)
    .await
}

/// Move an item's lifecycle one step forward.
///
/// # Errors
///
/// Propagates a database failure. The lifecycle trigger refuses an illegal move,
/// so this returns the trigger's error rather than making the decision twice.
pub async fn advance_lifecycle(
    conn: &mut PgConnection,
    env_id: Uuid,
    item_id: Uuid,
    to: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"UPDATE catalog.catalogue_items
           SET lifecycle = $3, updated_at = now()
           WHERE env_id = $1 AND id = $2"#,
    )
    .bind(env_id)
    .bind(item_id)
    .bind(to)
    .execute(&mut *conn)
    .await
    .map(|_| ())
}

/// A commitment row.
#[derive(Debug, Clone)]
pub struct ServiceLevelRow {
    /// The commitment.
    pub id: Uuid,
    /// The item it covers.
    pub item_id: Uuid,
    /// SLA, OLA or UC.
    pub kind: String,
    /// Its display name.
    pub name: String,
    /// The counterparty kind.
    pub counterparty_kind: String,
    /// The counterparty record.
    pub counterparty_id: Option<Uuid>,
    /// Its own calendar, when it has one.
    pub calendar_id: Option<Uuid>,
}

/// List the commitments attached to an item.
///
/// # Errors
///
/// Propagates a database failure.
pub async fn list_contracts(
    conn: &mut PgConnection,
    env_id: Uuid,
    item_id: Uuid,
) -> Result<Vec<ServiceLevelRow>, sqlx::Error> {
    let rows = sqlx::query_as::<
        _,
        (
            Uuid,
            Uuid,
            String,
            String,
            String,
            Option<Uuid>,
            Option<Uuid>,
        ),
    >(
        r#"SELECT id, item_id, kind, name, counterparty_kind, counterparty_id, calendar_id
           FROM catalog.service_levels
           WHERE env_id = $1 AND item_id = $2
           ORDER BY kind, name"#,
    )
    .bind(env_id)
    .bind(item_id)
    .fetch_all(&mut *conn)
    .await?;

    Ok(rows
        .into_iter()
        .map(
            |(id, item_id, kind, name, counterparty_kind, counterparty_id, calendar_id)| {
                ServiceLevelRow {
                    id,
                    item_id,
                    kind,
                    name,
                    counterparty_kind,
                    counterparty_id,
                    calendar_id,
                }
            },
        )
        .collect())
}

/// Insert a commitment. The counterparty-kind CHECK enforces the pairing.
///
/// # Errors
///
/// Propagates a database failure, including the counterparty-kind CHECK when a
/// caller supplies a mismatch.
pub async fn insert_service_level(
    conn: &mut PgConnection,
    env_id: Uuid,
    item_id: Uuid,
    kind: &str,
    name: &str,
    counterparty_id: Option<Uuid>,
    calendar_id: Option<Uuid>,
) -> Result<Uuid, sqlx::Error> {
    let counterparty_kind = match kind {
        "sla" => "customer_group",
        "ola" => "internal_team",
        _ => "supplier",
    };
    let id = sqlx::query_scalar(
        r#"INSERT INTO catalog.service_levels
             (env_id, item_id, kind, name, counterparty_kind, counterparty_id, calendar_id)
           VALUES ($1, $2, $3, $4, $5, $6, $7)
           RETURNING id"#,
    )
    .bind(env_id)
    .bind(item_id)
    .bind(kind)
    .bind(name)
    .bind(counterparty_kind)
    .bind(counterparty_id)
    .bind(calendar_id)
    .fetch_one(&mut *conn)
    .await?;

    // A commitment with no selection rule can never be resolved: the resolver
    // matches rules, so an unreferenced service level is invisible to every
    // ticket and the triage records no commitment at all. The first commitment
    // for an item therefore becomes the FALLBACK rule - the contract that
    // applies when nothing more specific matches - so the definition is usable
    // the moment it is created. Later commitments stay selectable by adding
    // criteria to their own rules.
    let existing: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM catalog.sla_selection_rules WHERE env_id = $1"#,
    )
    .bind(env_id)
    .fetch_one(&mut *conn)
    .await?;
    if existing == 0 {
        sqlx::query(
            r#"INSERT INTO catalog.sla_selection_rules
                 (env_id, ordinal, service_level_id, criteria_logic, is_fallback)
               VALUES ($1, 0, $2, 'and', true)"#,
        )
        .bind(env_id)
        .bind(id)
        .execute(&mut *conn)
        .await?;
    }

    Ok(id)
}

/// A target as submitted.
#[derive(Debug, Clone)]
pub struct TargetInput {
    /// Which promise.
    pub metric: Metric,
    /// Which request type.
    pub request_type: RequestType,
    /// Priority 1 to 4.
    pub priority: u8,
    /// The magnitude.
    pub value: i32,
    /// How to interpret the magnitude.
    pub unit: TargetUnit,
}

/// Replace a commitment's whole target set atomically.
///
/// Replacing rather than patching keeps the set consistent: a caller that sends
/// three targets gets exactly three targets, so a stale fourth cannot survive a
/// revision.
///
/// # Errors
///
/// Propagates a database failure.
pub async fn replace_targets(
    conn: &mut PgConnection,
    env_id: Uuid,
    service_level_id: Uuid,
    targets: &[TargetInput],
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM catalog.service_targets WHERE env_id = $1 AND service_level_id = $2")
        .bind(env_id)
        .bind(service_level_id)
        .execute(&mut *conn)
        .await?;

    for t in targets {
        sqlx::query(
            r#"INSERT INTO catalog.service_targets
                 (env_id, service_level_id, metric, request_type, priority, value, unit)
               VALUES ($1, $2, $3, $4, $5, $6, $7)"#,
        )
        .bind(env_id)
        .bind(service_level_id)
        .bind(metric_str(t.metric))
        .bind(request_type_str(t.request_type))
        .bind(i16::from(t.priority))
        .bind(t.value)
        .bind(unit_str(t.unit))
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// A target row as stored.
#[derive(Debug, Clone)]
pub struct TargetRow {
    /// Which promise.
    pub metric: String,
    /// Which request type.
    pub request_type: String,
    /// Priority.
    pub priority: i16,
    /// The magnitude.
    pub value: i32,
    /// The unit.
    pub unit: String,
}

/// List a commitment's targets.
///
/// # Errors
///
/// Propagates a database failure.
pub async fn list_targets(
    conn: &mut PgConnection,
    env_id: Uuid,
    service_level_id: Uuid,
) -> Result<Vec<TargetRow>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (String, String, i16, i32, String)>(
        r#"SELECT metric, request_type, priority, value, unit
           FROM catalog.service_targets
           WHERE env_id = $1 AND service_level_id = $2
           ORDER BY metric, request_type, priority"#,
    )
    .bind(env_id)
    .bind(service_level_id)
    .fetch_all(&mut *conn)
    .await?;

    Ok(rows
        .into_iter()
        .map(|(metric, request_type, priority, value, unit)| TargetRow {
            metric,
            request_type,
            priority,
            value,
            unit,
        })
        .collect())
}

/// Resolve one target for a metric, request type and priority.
///
/// # Errors
///
/// Propagates a database failure. `Ok(None)` is a **configuration error** the
/// caller must report, never a zero deadline.
pub async fn find_target(
    conn: &mut PgConnection,
    env_id: Uuid,
    service_level_id: Uuid,
    metric: &str,
    request_type: &str,
    priority: u8,
) -> Result<Option<(i32, String)>, sqlx::Error> {
    sqlx::query_as::<_, (i32, String)>(
        r#"SELECT value, unit
           FROM catalog.service_targets
           WHERE env_id = $1 AND service_level_id = $2
             AND metric = $3 AND request_type = $4 AND priority = $5"#,
    )
    .bind(env_id)
    .bind(service_level_id)
    .bind(metric)
    .bind(request_type)
    .bind(i16::from(priority))
    .fetch_optional(&mut *conn)
    .await
}

/// Read a commitment's calendar through the precedence chain, plus its holiday
/// set.
///
/// The chain is the commitment's own calendar, then its policy's, then the
/// environment default. An environment with no calendar at all yields `None` and
/// the caller reports a configuration error.
///
/// # Errors
///
/// Propagates a database failure.
pub async fn resolve_calendar(
    conn: &mut PgConnection,
    env_id: Uuid,
    service_level_id: Uuid,
) -> Result<Option<Calendar>, sqlx::Error> {
    let row = sqlx::query_as::<_, (Uuid, String, String, bool)>(
        r#"WITH RECURSIVE chain AS (
               SELECT sl.id, sl.calendar_id, sl.slm_id, 0 AS depth
               FROM catalog.service_levels sl
               WHERE sl.env_id = $1 AND sl.id = $2
               UNION ALL
               SELECT p.id, p.calendar_id, p.slm_id, c.depth + 1
               FROM catalog.service_levels p
               JOIN chain c ON p.id = c.slm_id
               WHERE p.env_id = $1 AND c.depth < 8
           )
           SELECT cal.id, cal.name, cal.timezone, cal.is_default
           FROM chain c
           JOIN catalog.calendars cal ON cal.id = c.calendar_id AND cal.env_id = $1
           WHERE c.calendar_id IS NOT NULL
           ORDER BY c.depth
           LIMIT 1"#,
    )
    .bind(env_id)
    .bind(service_level_id)
    .fetch_optional(&mut *conn)
    .await?;

    let resolved = match row {
        Some(r) => Some(r),
        None => {
            // Fall back to the environment default.
            sqlx::query_as::<_, (Uuid, String, String, bool)>(
                r#"SELECT id, name, timezone, is_default
                   FROM catalog.calendars
                   WHERE env_id = $1 AND is_default
                   LIMIT 1"#,
            )
            .bind(env_id)
            .fetch_optional(&mut *conn)
            .await?
        }
    };

    let Some((id, name, timezone, is_default)) = resolved else {
        return Ok(None);
    };

    let segments = sqlx::query_as::<_, (uuid::Uuid, i16, chrono::NaiveTime, chrono::NaiveTime)>(
        r#"SELECT id, day_of_week, begins_at, ends_at
           FROM catalog.calendar_segments
           WHERE env_id = $1 AND calendar_id = $2
           ORDER BY day_of_week, begins_at"#,
    )
    .bind(env_id)
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;

    let holidays = sqlx::query_as::<_, (String, chrono::NaiveDate, bool)>(
        r#"SELECT h.name, h.begins_on, h.is_perpetual
           FROM catalog.holidays h
           JOIN catalog.calendar_holidays ch ON ch.holiday_id = h.id
           WHERE ch.env_id = $1 AND ch.calendar_id = $2"#,
    )
    .bind(env_id)
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;

    Ok(Some(Calendar {
        id,
        name,
        timezone,
        is_default,
        segments: segments
            .into_iter()
            .map(|(_, dow, begin, end)| CalendarSegment {
                day_of_week: u8::try_from(dow).unwrap_or(0),
                begins_at_secs: seconds_from_midnight(begin),
                ends_at_secs: seconds_from_midnight(end),
            })
            .collect(),
        holidays: holidays
            .into_iter()
            .map(|(name, begins_on, is_perpetual)| Holiday {
                name,
                begins_on,
                is_perpetual,
            })
            .collect(),
    }))
}

/// A selection rule with its criteria, as the resolver reads it.
///
/// # Errors
///
/// Propagates a database failure.
pub async fn load_selection_rules(
    conn: &mut PgConnection,
    env_id: Uuid,
) -> Result<Vec<crate::domain::RuleInput>, sqlx::Error> {
    let rules = sqlx::query_as::<_, (Uuid, i32, Uuid, String, bool)>(
        r#"SELECT id, ordinal, service_level_id, criteria_logic, is_fallback
           FROM catalog.sla_selection_rules
           WHERE env_id = $1
           ORDER BY ordinal"#,
    )
    .bind(env_id)
    .fetch_all(&mut *conn)
    .await?;

    let mut out = Vec::with_capacity(rules.len());
    for (id, ordinal, service_level_id, criteria_logic, is_fallback) in rules {
        let criteria = sqlx::query_as::<_, (String, String, String)>(
            r#"SELECT field, operator, value
               FROM catalog.sla_rule_criteria
               WHERE env_id = $1 AND selection_rule_id = $2"#,
        )
        .bind(env_id)
        .bind(id)
        .fetch_all(&mut *conn)
        .await?;

        out.push(crate::domain::RuleInput {
            id,
            ordinal,
            service_level_id,
            logic: parse_logic(&criteria_logic),
            criteria: criteria
                .into_iter()
                .filter_map(|(field, operator, value)| {
                    parse_operator(&operator).map(|operator| Criterion {
                        field,
                        operator,
                        value,
                    })
                })
                .collect(),
            is_fallback,
        });
    }
    Ok(out)
}

/// An escalation level with its criteria and actions.
#[derive(Debug, Clone)]
pub struct LevelRow {
    /// The level.
    pub id: Uuid,
    /// Its order.
    pub ordinal: i32,
    /// Minutes after the due instant.
    pub offset_minutes: i32,
    /// How its criteria combine.
    pub logic: CriteriaLogic,
    /// When it fires. Empty means it fires on the offset alone.
    pub criteria: Vec<Criterion>,
    /// What it does.
    pub actions: Vec<String>,
    /// Whether it participates.
    pub is_active: bool,
}

/// Load a commitment's escalation levels.
///
/// # Errors
///
/// Propagates a database failure.
pub async fn load_levels(
    conn: &mut PgConnection,
    env_id: Uuid,
    service_level_id: Uuid,
) -> Result<Vec<LevelRow>, sqlx::Error> {
    let levels = sqlx::query_as::<_, (Uuid, i32, i32, String, bool)>(
        r#"SELECT id, ordinal, offset_minutes, criteria_logic, is_active
           FROM catalog.sla_levels
           WHERE env_id = $1 AND service_level_id = $2
           ORDER BY ordinal"#,
    )
    .bind(env_id)
    .bind(service_level_id)
    .fetch_all(&mut *conn)
    .await?;

    let mut out = Vec::with_capacity(levels.len());
    for (id, ordinal, offset_minutes, criteria_logic, is_active) in levels {
        let criteria = sqlx::query_as::<_, (String, String, String)>(
            r#"SELECT field, operator, value FROM catalog.sla_level_criteria
               WHERE env_id = $1 AND level_id = $2"#,
        )
        .bind(env_id)
        .bind(id)
        .fetch_all(&mut *conn)
        .await?;

        let actions = sqlx::query_scalar::<_, String>(
            "SELECT action FROM catalog.sla_level_actions WHERE env_id = $1 AND level_id = $2",
        )
        .bind(env_id)
        .bind(id)
        .fetch_all(&mut *conn)
        .await?;

        out.push(LevelRow {
            id,
            ordinal,
            offset_minutes,
            logic: parse_logic(&criteria_logic),
            criteria: criteria
                .into_iter()
                .filter_map(|(field, operator, value)| {
                    parse_operator(&operator).map(|operator| Criterion {
                        field,
                        operator,
                        value,
                    })
                })
                .collect(),
            actions,
            is_active,
        });
    }
    Ok(out)
}

fn parse_logic(raw: &str) -> CriteriaLogic {
    match raw {
        "or" => CriteriaLogic::Or,
        _ => CriteriaLogic::And,
    }
}

fn parse_operator(raw: &str) -> Option<CriterionOperator> {
    use CriterionOperator::*;
    Some(match raw {
        "is" => Is,
        "is_not" => IsNot,
        "contains" => Contains,
        "not_contains" => NotContains,
        "begins" => Begins,
        "ends" => Ends,
        "regex" => Regex,
        "not_regex" => NotRegex,
        "exists" => Exists,
        "not_exists" => NotExists,
        "under" => Under,
        "not_under" => NotUnder,
        "is_empty" => IsEmpty,
        "before" => Before,
        "after" => After,
        "date_is" => DateIs,
        "date_is_not" => DateIsNot,
        _ => return None,
    })
}

fn metric_str(m: Metric) -> &'static str {
    match m {
        Metric::Tto => "tto",
        Metric::Ttu => "ttu",
        Metric::Ttr => "ttr",
    }
}

fn request_type_str(r: RequestType) -> &'static str {
    match r {
        RequestType::Incident => "incident",
        RequestType::ServiceRequest => "service_request",
    }
}

fn unit_str(u: TargetUnit) -> &'static str {
    match u {
        TargetUnit::Minute => "minute",
        TargetUnit::Hour => "hour",
        TargetUnit::Day => "day",
        TargetUnit::Month => "month",
    }
}

fn seconds_from_midnight(t: chrono::NaiveTime) -> u32 {
    use chrono::Timelike as _;
    t.num_seconds_from_midnight()
}

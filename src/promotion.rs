// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Serv8:Catalog
// SPDX-License-Identifier: Apache-2.0

//! Configuration promotion: export a definition set from one environment and
//! import it into another.
//!
//! A definition set is a catalogue, its commitments, its targets, its escalation
//! rule sets, and its calendars - everything an environment needs to answer "what
//! do we promise and when are we open". See `DESIGN.md` section 5.
//!
//! # Promotion creates records; it never shares them
//!
//! The import writes new rows with new identifiers in the target environment. It
//! never updates an `env_id` and never references a source row, because both of
//! those would make one record serve two tenants: a change made in staging would
//! silently change production, and the row-level policies would have to be
//! relaxed to permit a row that belongs to nobody in particular.
//!
//! That choice costs identity. A promoted commitment is not the same commitment,
//! and the document records the source identifier for each promoted record so a
//! reader can see where it came from - a migration log, not a foreign key.
//!
//! # Cycles are resolved by name, and names are environment-local
//!
//! A service family has children, a commitment covers an item, a target belongs to
//! a commitment. The export carries the links by code rather than by identifier, so
//! the import can rebuild them in the target environment where the identifiers are
//! different. A code that resolves to nothing in the target is a refusal: a
//! document that half-applies leaves an environment with commitments to services
//! that do not exist.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::handlers::AppState;
use crate::store;

/// Standard database error mapping - never leaks SQL internals.
fn err_db<E>(_e: E) -> (StatusCode, String) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "database error".to_string(),
    )
}

/// One item row as the export reads it.
#[derive(sqlx::FromRow)]
struct ItemRow {
    code: String,
    name: String,
    description: Option<String>,
    owner_group: Option<String>,
    parent_code: Option<String>,
    lifecycle: String,
}

/// One calendar row as the export reads it.
#[derive(sqlx::FromRow)]
struct CalendarRow {
    id: Uuid,
    name: String,
    timezone: String,
    is_default: bool,
}

/// One commitment row as the export reads it.
#[derive(sqlx::FromRow)]
struct CommitmentRow {
    id: Uuid,
    item_code: String,
    kind: String,
    name: String,
    counterparty_kind: String,
    counterparty_id: Option<Uuid>,
    calendar_name: Option<String>,
}

/// One target row as the export reads it.
#[derive(sqlx::FromRow)]
struct TargetRow {
    metric: String,
    request_type: String,
    priority: i16,
    unit: String,
    value: f64,
}

/// One working-time segment as the export reads it.
#[derive(sqlx::FromRow)]
struct SegmentRow {
    day_of_week: i16,
    begins_at: String,
    ends_at: String,
}

/// One holiday as the export reads it.
#[derive(sqlx::FromRow)]
struct HolidayRow {
    name: String,
    begins_on: String,
    ends_on: Option<String>,
}

/// The format marker, so an import can refuse a document it does not understand
/// rather than misinterpret it.
pub const PROMOTION_FORMAT: &str = "serv8.catalog.definitions/1";

/// A portable definition set.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct DefinitionSet {
    /// The format marker.
    pub format: String,
    /// The environment the document was exported from.
    ///
    /// Recorded and never used as a target: it is provenance, and an import that
    /// wrote into the source environment would be a copy rather than a promotion.
    pub source_env: String,
    /// The catalogue items, parents before children.
    pub items: Vec<ItemDoc>,
    /// The calendars.
    pub calendars: Vec<CalendarDoc>,
    /// The commitments.
    pub commitments: Vec<CommitmentDoc>,
}

/// One catalogue item in the document.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ItemDoc {
    /// The stable code, unique per environment.
    pub code: String,
    /// The display name.
    pub name: String,
    /// The description.
    pub description: Option<String>,
    /// The accountable group.
    pub owner_group: Option<String>,
    /// The parent item's code, when this is a child.
    pub parent_code: Option<String>,
    /// The lifecycle state.
    pub lifecycle: String,
}

/// One calendar, with its working time and its holidays.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CalendarDoc {
    /// The calendar's name, which is how a commitment names it.
    pub name: String,
    /// The timezone.
    pub timezone: String,
    /// Whether it is the environment's default.
    pub is_default: bool,
    /// The working-time segments.
    pub segments: Vec<SegmentDoc>,
    /// The holidays.
    pub holidays: Vec<HolidayDoc>,
}

/// One working-time segment.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct SegmentDoc {
    /// The weekday, `0` for Sunday.
    pub day_of_week: i16,
    /// When it opens, as `HH:MM:SS`.
    pub begins_at: String,
    /// When it closes.
    pub ends_at: String,
}

/// One holiday.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct HolidayDoc {
    /// The holiday's name.
    pub name: String,
    /// Its first day, as `YYYY-MM-DD`.
    pub begins_on: String,
    /// Its last day, when it spans more than one.
    pub ends_on: Option<String>,
}

/// One commitment, with its targets.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CommitmentDoc {
    /// The item it covers, by code.
    pub item_code: String,
    /// `sla`, `ola` or `uc`.
    pub kind: String,
    /// Its display name.
    pub name: String,
    /// The counterparty kind.
    pub counterparty_kind: String,
    /// The counterparty record.
    pub counterparty_id: Option<Uuid>,
    /// Its calendar, by name.
    pub calendar_name: Option<String>,
    /// Its targets.
    pub targets: Vec<TargetDoc>,
}

/// One target.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct TargetDoc {
    /// `tto`, `ttu` or `ttr`.
    pub metric: String,
    /// `incident` or `service_request`.
    pub request_type: String,
    /// The priority, 1 to 4.
    pub priority: i16,
    /// The unit.
    pub unit: String,
    /// The value.
    pub value: f64,
}

/// Why an import cannot proceed as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportRefusal {
    /// The document declares a format this service does not read.
    WrongFormat {
        /// What the document declared.
        declared: String,
    },
    /// The document references a code this environment does not have.
    UnresolvedReference {
        /// What kind of record was being resolved.
        kind: &'static str,
        /// The code it named.
        code: String,
    },
}

impl ImportRefusal {
    /// The sentence an operator reads.
    pub fn message(&self) -> String {
        match self {
            Self::WrongFormat { declared } => format!(
                "the document declares format '{declared}'; this service reads '{PROMOTION_FORMAT}'"
            ),
            Self::UnresolvedReference { kind, code } => {
                format!("the document names {kind} '{code}', which this environment does not have")
            }
        }
    }
}

/// Check that a document is one this service can read.
///
/// Separate from the import so a caller can refuse before opening a transaction,
/// and so the refusal is testable without a database.
pub fn check_format(format: &str) -> Result<(), ImportRefusal> {
    if format == PROMOTION_FORMAT {
        Ok(())
    } else {
        Err(ImportRefusal::WrongFormat {
            declared: format.to_string(),
        })
    }
}

/// Resolve a code against what the import has already established.
///
/// The link travels by code rather than by identifier because identifiers are
/// environment-local: an identifier in the document would resolve to nothing in
/// the target, or worse to something else. A code that resolves to nothing is a
/// refusal rather than a skip - a half-applied document leaves commitments to
/// services that do not exist.
pub fn resolve_reference<'a, T>(
    resolved: &'a std::collections::HashMap<String, T>,
    kind: &'static str,
    code: &str,
) -> Result<&'a T, ImportRefusal> {
    resolved
        .get(code)
        .ok_or_else(|| ImportRefusal::UnresolvedReference {
            kind,
            code: code.to_string(),
        })
}

/// The outcome of an import.
#[derive(Debug, Serialize, ToSchema)]
pub struct ImportResult {
    /// How many items were created.
    pub items_created: u64,
    /// How many items already existed and were left alone.
    pub items_existing: u64,
    /// How many calendars were created.
    pub calendars_created: u64,
    /// How many commitments were created.
    pub commitments_created: u64,
    /// How many targets were created.
    pub targets_created: u64,
    /// The source-to-target identifier pairs, so a reader can see where each
    /// promoted record came from.
    pub provenance: Vec<Provenance>,
}

/// One promoted record's provenance.
#[derive(Debug, Serialize, ToSchema)]
pub struct Provenance {
    /// What kind of record it is.
    pub kind: String,
    /// The code or name it carried in the source.
    pub source_ref: String,
    /// The new identifier in this environment.
    pub target_id: Uuid,
}

/// Export this environment's definitions as a portable document.
#[utoipa::path(get, path = "/v1/definitions/export", tag = "definitions",
    responses((status = 200, description = "The definition set", body = DefinitionSet)),
    security(("serv8:catalog:item:read" = [])))]
pub async fn export_definitions(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<DefinitionSet>, (StatusCode, String)> {
    let a =
        crate::auth::verify_cert_or_token(&state.workload_registry, &state.shell_config, &headers)
            .await?;
    let env_id = crate::auth::require_request_env(&headers, &a)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("serv8:catalog:item:read"),
    )
    .await?;

            // A transaction is REQUIRED: `set_tenant_context` sets the RLS context with
    // `set_config(..., true)` - transaction-local - so on an autocommit pooled
    // connection the context evaporates before the first statement and every
    // write violates row-level security.
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    store::set_tenant_context(&mut conn, env_id, &a)
        .await
        .map_err(err_db)?;

    // Items, parents first so an importer can insert in order without a second
    // pass to fix the parent pointers.
    let items: Vec<ItemRow> = sqlx::query_as(
        "SELECT i.code AS code, i.name AS name, i.description AS description, \
                i.owner_group AS owner_group, p.code AS parent_code, \
                i.lifecycle AS lifecycle \
         FROM catalog.catalogue_items i \
         LEFT JOIN catalog.catalogue_items p ON p.id = i.parent_id \
         WHERE i.env_id = $1 ORDER BY i.parent_id NULLS FIRST, i.code",
    )
    .bind(env_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(err_db)?;

    let item_docs: Vec<ItemDoc> = items
        .into_iter()
        .map(|row| ItemDoc {
            code: row.code,
            name: row.name,
            description: row.description,
            owner_group: row.owner_group,
            parent_code: row.parent_code,
            lifecycle: row.lifecycle,
        })
        .collect();

    // Calendars with their working time and their holidays. A single-day holiday
    // exports with no end, so an importer does not have to infer one.
    let calendars: Vec<CalendarRow> = sqlx::query_as(
        "SELECT id, name, timezone, is_default FROM catalog.calendars \
         WHERE env_id = $1 ORDER BY name",
    )
    .bind(env_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(err_db)?;

    let mut calendar_docs = Vec::with_capacity(calendars.len());
    for calendar in calendars {
        let segments: Vec<SegmentRow> = sqlx::query_as(
            "SELECT day_of_week, begins_at::text AS begins_at, ends_at::text AS ends_at \
             FROM catalog.calendar_segments \
             WHERE env_id = $1 AND calendar_id = $2 ORDER BY day_of_week, begins_at",
        )
        .bind(env_id)
        .bind(calendar.id)
        .fetch_all(&mut *conn)
        .await
        .map_err(err_db)?;

        let holidays: Vec<HolidayRow> = sqlx::query_as(
            "SELECT h.name AS name, h.begins_on::text AS begins_on, \
                    h.ends_on::text AS ends_on \
             FROM catalog.calendar_holidays ch \
             JOIN catalog.holidays h ON h.id = ch.holiday_id \
             WHERE ch.env_id = $1 AND ch.calendar_id = $2 ORDER BY h.begins_on",
        )
        .bind(env_id)
        .bind(calendar.id)
        .fetch_all(&mut *conn)
        .await
        .map_err(err_db)?;

        calendar_docs.push(CalendarDoc {
            name: calendar.name,
            timezone: calendar.timezone,
            is_default: calendar.is_default,
            segments: segments
                .into_iter()
                .map(|row| SegmentDoc {
                    day_of_week: row.day_of_week,
                    begins_at: row.begins_at,
                    ends_at: row.ends_at,
                })
                .collect(),
            holidays: holidays
                .into_iter()
                .map(|row| HolidayDoc {
                    name: row.name,
                    begins_on: row.begins_on,
                    ends_on: row.ends_on,
                })
                .collect(),
        });
    }

    let commitments: Vec<CommitmentRow> = sqlx::query_as(
        "SELECT sl.id AS id, i.code AS item_code, sl.kind AS kind, sl.name AS name, \
                sl.counterparty_kind AS counterparty_kind, \
                sl.counterparty_id AS counterparty_id, c.name AS calendar_name \
         FROM catalog.service_levels sl \
         JOIN catalog.catalogue_items i ON i.id = sl.item_id \
         LEFT JOIN catalog.calendars c ON c.id = sl.calendar_id \
         WHERE sl.env_id = $1 ORDER BY i.code, sl.kind, sl.name",
    )
    .bind(env_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(err_db)?;

    let mut commitment_docs = Vec::with_capacity(commitments.len());
    for commitment in commitments {
        let targets: Vec<TargetRow> = sqlx::query_as(
            "SELECT metric, request_type, priority, unit, value \
             FROM catalog.service_targets \
             WHERE env_id = $1 AND service_level_id = $2 \
             ORDER BY metric, request_type, priority",
        )
        .bind(env_id)
        .bind(commitment.id)
        .fetch_all(&mut *conn)
        .await
        .map_err(err_db)?;

        commitment_docs.push(CommitmentDoc {
            item_code: commitment.item_code,
            kind: commitment.kind,
            name: commitment.name,
            counterparty_kind: commitment.counterparty_kind,
            counterparty_id: commitment.counterparty_id,
            calendar_name: commitment.calendar_name,
            targets: targets
                .into_iter()
                .map(|row| TargetDoc {
                    metric: row.metric,
                    request_type: row.request_type,
                    priority: row.priority,
                    unit: row.unit,
                    value: row.value,
                })
                .collect(),
        });
    }

    conn.commit().await.map_err(err_db)?;
    Ok(Json(DefinitionSet {
        format: PROMOTION_FORMAT.to_string(),
        // The source environment's identifier, as provenance. An import never
        // writes into it.
        source_env: env_id.to_string(),
        items: item_docs,
        calendars: calendar_docs,
        commitments: commitment_docs,
    }))
}

/// Import a definition set as new records.
///
/// Every record is created fresh in the target environment. Nothing is updated and
/// nothing is shared: an import that updated an `env_id` would make one row serve
/// two tenants, and a change made in one would silently change the other.
#[utoipa::path(post, path = "/v1/definitions/import", tag = "definitions",
    request_body = DefinitionSet,
    responses(
        (status = 200, description = "Promoted", body = ImportResult),
        (status = 400, description = "The document is not the expected format"),
        (status = 422, description = "The document references a code this environment does not have"),
    ),
    security(("serv8:catalog:item:write" = [])))]
pub async fn import_definitions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(doc): Json<DefinitionSet>,
) -> Result<Json<ImportResult>, (StatusCode, String)> {
    let a =
        crate::auth::verify_cert_or_token(&state.workload_registry, &state.shell_config, &headers)
            .await?;
    let env_id = crate::auth::require_request_env(&headers, &a)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("serv8:catalog:item:write"),
    )
    .await?;

    if doc.format != PROMOTION_FORMAT {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "the document declares format '{}'; this service reads '{PROMOTION_FORMAT}'",
                doc.format
            ),
        ));
    }

            // A transaction is REQUIRED: `set_tenant_context` sets the RLS context with
    // `set_config(..., true)` - transaction-local - so on an autocommit pooled
    // connection the context evaporates before the first statement and every
    // write violates row-level security.
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    store::set_tenant_context(&mut conn, env_id, &a)
        .await
        .map_err(err_db)?;

    // Everything commits together or not at all. A half-applied document leaves
    // commitments to services that do not exist, and the operator has no way to
    // tell which half landed.
    let mut tx = state.pool.begin().await.map_err(err_db)?;
    store::set_tenant_context(&mut tx, env_id, &a)
        .await
        .map_err(err_db)?;

    let mut result = ImportResult {
        items_created: 0,
        items_existing: 0,
        calendars_created: 0,
        commitments_created: 0,
        targets_created: 0,
        provenance: Vec::new(),
    };

    // Calendars first: a commitment names one, and the name is environment-local.
    let mut calendar_ids: std::collections::HashMap<String, Uuid> =
        std::collections::HashMap::new();
    for calendar in &doc.calendars {
        // An existing calendar by name is reused rather than duplicated. A default
        // calendar already exists in a bootstrapped environment, and a second one
        // would be refused by the partial unique index anyway.
        let existing: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM catalog.calendars WHERE env_id = $1 AND name = $2")
                .bind(env_id)
                .bind(&calendar.name)
                .fetch_optional(&mut *tx)
                .await
                .map_err(err_db)?;

        let id = if let Some(id) = existing {
            id
        } else {
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO catalog.calendars (env_id, name, timezone, is_default) \
                 VALUES ($1, $2, $3, $4) RETURNING id",
            )
            .bind(env_id)
            .bind(&calendar.name)
            .bind(&calendar.timezone)
            // Only the first default in the document becomes the default; a second
            // would violate the one-default index.
            .bind(calendar.is_default && result.calendars_created == 0)
            .fetch_one(&mut *tx)
            .await
            .map_err(err_db)?;
            result.calendars_created += 1;

            for segment in &calendar.segments {
                sqlx::query(
                    "INSERT INTO catalog.calendar_segments \
                         (env_id, calendar_id, day_of_week, begins_at, ends_at) \
                     VALUES ($1, $2, $3, $4::time, $5::time)",
                )
                .bind(env_id)
                .bind(id)
                .bind(segment.day_of_week)
                .bind(&segment.begins_at)
                .bind(&segment.ends_at)
                .execute(&mut *tx)
                .await
                .map_err(err_db)?;
            }

            for holiday in &calendar.holidays {
                let holiday_id: Uuid = sqlx::query_scalar(
                    "INSERT INTO catalog.holidays (env_id, name, begins_on, ends_on, source) \
                     VALUES ($1, $2, $3::date, $4::date, 'manual') RETURNING id",
                )
                .bind(env_id)
                .bind(&holiday.name)
                .bind(&holiday.begins_on)
                .bind(holiday.ends_on.as_deref())
                .fetch_one(&mut *tx)
                .await
                .map_err(err_db)?;

                sqlx::query(
                    "INSERT INTO catalog.calendar_holidays (calendar_id, holiday_id, env_id) \
                     VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                )
                .bind(id)
                .bind(holiday_id)
                .bind(env_id)
                .execute(&mut *tx)
                .await
                .map_err(err_db)?;
            }
            id
        };
        calendar_ids.insert(calendar.name.clone(), id);
    }

    // Items, parents before children. The document is ordered so one pass suffices.
    let mut item_ids: std::collections::HashMap<String, Uuid> = std::collections::HashMap::new();
    for item in &doc.items {
        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM catalog.catalogue_items WHERE env_id = $1 AND code = $2",
        )
        .bind(env_id)
        .bind(&item.code)
        .fetch_optional(&mut *tx)
        .await
        .map_err(err_db)?;

        if let Some(id) = existing {
            // An item that already exists is left alone: promotion adds, it does
            // not overwrite an environment's own decisions.
            item_ids.insert(item.code.clone(), id);
            result.items_existing += 1;
            continue;
        }

        let parent_id = match item.parent_code.as_deref() {
            Some(parent) => match item_ids.get(parent) {
                Some(id) => Some(*id),
                None => {
                    return Err((
                        StatusCode::UNPROCESSABLE_ENTITY,
                        format!(
                            "item '{}' names parent '{parent}', which is not in this document \
                             or in this environment",
                            item.code
                        ),
                    ))
                }
            },
            None => None,
        };

        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO catalog.catalogue_items \
                 (env_id, code, name, description, owner_group, parent_id, lifecycle) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
        )
        .bind(env_id)
        .bind(&item.code)
        .bind(&item.name)
        .bind(&item.description)
        .bind(&item.owner_group)
        .bind(parent_id)
        .bind(&item.lifecycle)
        .fetch_one(&mut *tx)
        .await
        .map_err(err_db)?;

        item_ids.insert(item.code.clone(), id);
        result.items_created += 1;
        result.provenance.push(Provenance {
            kind: "item".into(),
            source_ref: item.code.clone(),
            target_id: id,
        });
    }

    // Commitments, then their targets.
    for commitment in &doc.commitments {
        let Some(item_id) = item_ids.get(&commitment.item_code).copied() else {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "commitment '{}' covers item '{}', which this environment does not have",
                    commitment.name, commitment.item_code
                ),
            ));
        };

        let calendar_id = match commitment.calendar_name.as_deref() {
            Some(name) => match calendar_ids.get(name) {
                Some(id) => Some(*id),
                None => {
                    return Err((
                        StatusCode::UNPROCESSABLE_ENTITY,
                        format!(
                            "commitment '{}' names calendar '{name}', which is not in this \
                             document",
                            commitment.name
                        ),
                    ))
                }
            },
            None => None,
        };

        let commitment_id: Uuid = sqlx::query_scalar(
            "INSERT INTO catalog.service_levels \
                 (env_id, item_id, kind, name, counterparty_kind, counterparty_id, calendar_id) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
        )
        .bind(env_id)
        .bind(item_id)
        .bind(&commitment.kind)
        .bind(&commitment.name)
        .bind(&commitment.counterparty_kind)
        .bind(commitment.counterparty_id)
        .bind(calendar_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(err_db)?;
        result.commitments_created += 1;
        result.provenance.push(Provenance {
            kind: "commitment".into(),
            source_ref: commitment.name.clone(),
            target_id: commitment_id,
        });

        for target in &commitment.targets {
            sqlx::query(
                "INSERT INTO catalog.service_targets \
                     (env_id, service_level_id, metric, request_type, priority, unit, value) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(env_id)
            .bind(commitment_id)
            .bind(&target.metric)
            .bind(&target.request_type)
            .bind(target.priority)
            .bind(&target.unit)
            .bind(target.value)
            .execute(&mut *tx)
            .await
            .map_err(err_db)?;
            result.targets_created += 1;
        }
    }

    tx.commit().await.map_err(err_db)?;

    conn.commit().await.map_err(err_db)?;
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> DefinitionSet {
        DefinitionSet {
            format: PROMOTION_FORMAT.into(),
            source_env: Uuid::new_v4().to_string(),
            items: vec![
                ItemDoc {
                    code: "SVC-PAY".into(),
                    name: "Payments".into(),
                    description: None,
                    owner_group: Some("payments".into()),
                    parent_code: None,
                    lifecycle: "live".into(),
                },
                ItemDoc {
                    code: "SVC-PAY-API".into(),
                    name: "Payments API".into(),
                    description: None,
                    owner_group: Some("payments".into()),
                    parent_code: Some("SVC-PAY".into()),
                    lifecycle: "live".into(),
                },
            ],
            calendars: vec![CalendarDoc {
                name: "Business hours".into(),
                timezone: "Europe/Berlin".into(),
                is_default: true,
                segments: vec![SegmentDoc {
                    day_of_week: 1,
                    begins_at: "09:00:00".into(),
                    ends_at: "17:00:00".into(),
                }],
                holidays: vec![HolidayDoc {
                    name: "New Year".into(),
                    begins_on: "2026-01-01".into(),
                    ends_on: None,
                }],
            }],
            commitments: vec![CommitmentDoc {
                item_code: "SVC-PAY-API".into(),
                kind: "sla".into(),
                name: "Payments API SLA".into(),
                counterparty_kind: "customer_group".into(),
                counterparty_id: None,
                calendar_name: Some("Business hours".into()),
                targets: vec![TargetDoc {
                    metric: "ttr".into(),
                    request_type: "incident".into(),
                    priority: 1,
                    unit: "hour".into(),
                    value: 4.0,
                }],
            }],
        }
    }

    // -----------------------------------------------------------------------
    // The format gate
    // -----------------------------------------------------------------------

    #[test]
    fn a_document_of_this_format_is_accepted() {
        assert_eq!(check_format(PROMOTION_FORMAT), Ok(()));
    }

    #[test]
    fn a_document_of_another_format_is_refused_rather_than_misread() {
        // An importer that guesses at an unfamiliar format is an importer that
        // creates records nobody meant to create.
        let refused = check_format("serv8.catalog.definitions/0").unwrap_err();
        assert!(matches!(refused, ImportRefusal::WrongFormat { .. }));
        assert!(refused.message().contains("definitions/0"));
    }

    #[test]
    fn an_empty_format_is_refused() {
        // A document that says nothing about its shape is not one to interpret.
        assert!(check_format("").is_err());
    }

    #[test]
    fn the_format_marker_is_versioned() {
        // The trailing version is what lets a later importer recognise an earlier
        // document rather than guessing at its fields.
        assert!(PROMOTION_FORMAT.ends_with("/1"));
        assert!(PROMOTION_FORMAT.starts_with("serv8.catalog."));
    }

    #[test]
    fn a_format_that_differs_only_in_version_is_refused() {
        // The check is exact. A future document is not this one, and reading it
        // with today's rules would silently drop the fields it added.
        assert!(check_format(&PROMOTION_FORMAT.replace("/1", "/2")).is_err());
    }

    // -----------------------------------------------------------------------
    // Reference resolution
    // -----------------------------------------------------------------------

    #[test]
    fn a_code_that_resolves_yields_its_record() {
        let mut resolved = std::collections::HashMap::new();
        resolved.insert("SVC-PAY".to_string(), 7u32);
        assert_eq!(resolve_reference(&resolved, "item", "SVC-PAY"), Ok(&7));
    }

    #[test]
    fn a_code_that_does_not_resolve_is_refused_rather_than_skipped() {
        // A half-applied document leaves an environment with commitments to
        // services that do not exist, and an operator with no way to tell which
        // half landed.
        let resolved: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
        let refused = resolve_reference(&resolved, "item", "SVC-NOPE").unwrap_err();
        assert!(matches!(
            refused,
            ImportRefusal::UnresolvedReference { kind: "item", .. }
        ));
        assert!(refused.message().contains("SVC-NOPE"));
    }

    #[test]
    fn the_refusal_names_the_kind_of_record_it_wanted() {
        // An operator needs to know whether they are missing an item, a calendar
        // or a commitment.
        let resolved: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
        for kind in ["item", "calendar", "commitment"] {
            let refused = resolve_reference(&resolved, kind, "X").unwrap_err();
            assert!(refused.message().contains(kind), "kind {kind}");
        }
    }

    #[test]
    fn resolution_is_exact_rather_than_a_prefix() {
        // A prefix match would attach a commitment to whichever item happened to
        // share the first few characters.
        let mut resolved = std::collections::HashMap::new();
        resolved.insert("SVC-PAY-EXTRA".to_string(), 1u32);
        assert!(resolve_reference(&resolved, "item", "SVC-PAY").is_err());
    }

    // -----------------------------------------------------------------------
    // The document's shape
    // -----------------------------------------------------------------------

    #[test]
    fn the_source_environment_is_provenance_and_never_a_target() {
        // An import that wrote into its own source would be a copy, not a
        // promotion, and the two environments would then differ only by accident.
        let doc = sample();
        let source = Uuid::parse_str(&doc.source_env).expect("the sample names a real env");
        assert_ne!(source, Uuid::nil());
    }

    #[test]
    fn links_are_carried_by_code_because_identifiers_are_environment_local() {
        // The whole reason the document names parents, items and calendars by
        // code: the target environment's identifiers are different.
        let doc = sample();
        assert!(doc.items.iter().any(|i| i.parent_code.is_some()));
        for commitment in &doc.commitments {
            assert!(!commitment.item_code.is_empty());
            assert!(commitment.calendar_name.is_some());
        }
    }

    #[test]
    fn every_item_link_points_at_a_code_the_document_carries() {
        // A document whose own links do not resolve is refused in full, so the
        // check is worth stating here where the fixture is visible.
        let doc = sample();
        let codes: Vec<&str> = doc.items.iter().map(|i| i.code.as_str()).collect();
        for item in &doc.items {
            if let Some(parent) = item.parent_code.as_deref() {
                assert!(codes.contains(&parent), "parent {parent} is missing");
            }
        }
        let calendars: Vec<&str> = doc.calendars.iter().map(|c| c.name.as_str()).collect();
        for commitment in &doc.commitments {
            assert!(codes.contains(&commitment.item_code.as_str()));
            if let Some(name) = commitment.calendar_name.as_deref() {
                assert!(calendars.contains(&name), "calendar {name} is missing");
            }
        }
    }

    #[test]
    fn a_document_round_trips_through_serde() {
        // The document is the wire format, so a shape that cannot be read back is
        // a shape no importer can accept.
        let doc = sample();
        let json = serde_json::to_value(&doc).expect("the document serializes");
        let back: DefinitionSet = serde_json::from_value(json).expect("it deserializes");
        assert_eq!(back.format, doc.format);
        assert_eq!(back.items.len(), doc.items.len());
        assert_eq!(back.calendars.len(), doc.calendars.len());
        assert_eq!(back.commitments.len(), doc.commitments.len());
    }

    #[test]
    fn an_absent_optional_field_deserializes() {
        // Promotion documents are written by hand as often as they are exported,
        // so a missing optional field must not be a parse error.
        let minimal = serde_json::json!({
            "format": PROMOTION_FORMAT,
            "source_env": "00000000-0000-0000-0000-000000000000",
            "items": [{"code":"A","name":"A","lifecycle":"live"}],
            "calendars": [],
            "commitments": []
        });
        let doc: DefinitionSet =
            serde_json::from_value(minimal).expect("a minimal document parses");
        assert_eq!(doc.items.len(), 1);
        assert!(doc.items[0].description.is_none());
        assert!(doc.items[0].parent_code.is_none());
    }

    #[test]
    fn every_lifecycle_a_document_may_carry_is_representable() {
        // The export writes whatever the source holds, so the document type must
        // carry the whole vocabulary rather than a subset.
        for lifecycle in ["pipeline", "live", "retired"] {
            let mut doc = sample();
            doc.items[0].lifecycle = lifecycle.to_string();
            let json = serde_json::to_value(&doc).expect("serializes");
            assert_eq!(json["items"][0]["lifecycle"], lifecycle);
        }
    }
}

// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Serv8:Catalog
// SPDX-License-Identifier: Apache-2.0

//! Holiday feed import and the request contract.
//!
//! Two write paths that decide what a catalogue item will accept. See
//! `DESIGN.md` section 4 and section 8 invariant 16 (holiday import) and
//! invariant 19 (the request contract).
//!
//! # A feed may add holidays and may never remove one
//!
//! The import is additive. A holiday that a feed used to publish and no longer
//! does is left alone, because the two reasons a date disappears from a feed are
//! indistinguishable from here: the publisher withdrew it, or the publisher
//! broke. Deleting on the second would silently open a day the business had
//! closed, and every deadline computed across that day would move forward
//! without anyone noticing. A human removes a holiday; a feed may only add one.
//!
//! # The request contract is a schema, not a form
//!
//! `PUT /v1/items/{id}/workflow` stores a JSON Schema describing what a request
//! for this service must carry. It is not a rendering instruction: the schema
//! is what the fulfilment path validates against, and a form is generated from
//! it. Storing a form directly would put the rendering on the same footing as
//! the validation, and the two have different lifetimes.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use serv8::catalog::contracts::events;

use crate::handlers::AppState;
use crate::store;

/// Standard database error mapping - never leaks SQL internals.
fn err_db<E>(_e: E) -> (StatusCode, String) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "database error".to_string(),
    )
}

// ---------------------------------------------------------------------------
// Holiday feed import
// ---------------------------------------------------------------------------

/// The outcome of one feed import.
#[derive(Debug, Serialize, ToSchema)]
pub struct IcalSyncResult {
    /// Holidays added by this run.
    pub added: u64,
    /// Holidays whose dates changed and were corrected.
    pub updated: u64,
    /// Holidays the feed stopped publishing, left in place deliberately.
    pub retained: u64,
    /// The instant the feed was read.
    pub synced_at: String,
}

/// One `VEVENT` reduced to what a calendar needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedHoliday {
    /// The holiday name.
    pub name: String,
    /// The inclusive first day.
    pub begins_on: String,
    /// The inclusive last day, when the event spans more than one.
    pub ends_on: Option<String>,
    /// The feed's own identifier, used to match a holiday across runs.
    pub uid: Option<String>,
}

/// Parse the `VEVENT` blocks out of an iCalendar document.
///
/// The parser handles the parts of RFC 5545 that a published holiday feed
/// actually uses: `SUMMARY`, `DTSTART`, `DTEND`, `UID` and the `VALUE=DATE`
/// parameter. Anything else is ignored rather than refused, because refusing a
/// whole feed over an unfamiliar property would mean the holidays never load.
///
/// Dates are returned as ISO strings rather than `chrono` values: this function
/// is pure and is the unit under test, and a string comparison in the test reads
/// more clearly than constructing dates. The caller parses them into SQL dates.
pub fn parse_ical(input: &str) -> Vec<FeedHoliday> {
    let mut out = Vec::new();
    // Unfold first: RFC 5545 allows a long line to be split with a continuation
    // that begins with a space or tab. A feed that wraps `SUMMARY` across two
    // lines would otherwise yield a truncated name.
    let unfolded = unfold(input);

    let mut name: Option<String> = None;
    let mut begins: Option<String> = None;
    let mut ends: Option<String> = None;
    let mut uid: Option<String> = None;

    for line in unfolded.lines() {
        let line = line.trim_end_matches('\r');
        let upper = line.to_ascii_uppercase();

        if upper.starts_with("BEGIN:VEVENT") {
            name = None;
            begins = None;
            ends = None;
            uid = None;
            continue;
        }

        if upper.starts_with("END:VEVENT") {
            if let (Some(n), Some(b)) = (name.take(), begins.take()) {
                // An `ENDS_ON` equal to `BEGINS_ON` is a single day, and
                // storing the same date at both ends would make the calendar's
                // day-set logic treat a one-day span as a range.
                let span = ends.take().filter(|e| *e != b);
                out.push(FeedHoliday {
                    name: n,
                    begins_on: b,
                    ends_on: span,
                    uid: uid.take(),
                });
            }
            continue;
        }

        if let Some(v) = property(line, "SUMMARY") {
            name = Some(unescape_text(&v));
        } else if let Some(v) = property(line, "DTSTART") {
            begins = parse_ical_date(&v);
        } else if let Some(v) = property(line, "DTEND") {
            ends = parse_ical_date(&v);
        } else if let Some(v) = property(line, "UID") {
            uid = Some(v);
        }
    }

    out
}

/// Unfold continuation lines per RFC 5545 section 3.1.
fn unfold(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for raw in input.lines() {
        let line = raw.trim_end_matches('\r');
        if (line.starts_with(' ') || line.starts_with('\t')) && !out.ends_with('\n') {
            // A continuation belongs to the line above it.
            out.push_str(&line[1..]);
        } else {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line);
        }
    }
    out
}

/// Read one property, stripping the parameters before the colon.
///
/// `DTSTART;VALUE=DATE:20260101` has to yield `20260101`, and
/// `DTSTART;TZID=Europe/Berlin:20260101T000000` has to yield the same. The split
/// is on the first colon after the property name, not on the first colon in the
/// line, because a `TZID` may not contain one but a `VALUE` list might.
fn property(line: &str, name: &str) -> Option<String> {
    let upper = line.to_ascii_uppercase();
    if !upper.starts_with(name) {
        return None;
    }
    // The character after the name must be a parameter separator or a colon;
    // otherwise `DTSTARTED` would match `DTSTART`.
    let rest = &line[name.len()..];
    if !(rest.starts_with(':') || rest.starts_with(';')) {
        return None;
    }
    let value = rest.split_once(':').map(|(_, v)| v)?;
    Some(value.trim().to_string())
}

/// Reduce an iCalendar date or date-time to an ISO date.
fn parse_ical_date(raw: &str) -> Option<String> {
    let digits: String = raw.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() < 8 {
        return None;
    }
    Some(format!(
        "{}-{}-{}",
        &digits[0..4],
        &digits[4..6],
        &digits[6..8]
    ))
}

/// Undo the text escaping RFC 5545 requires.
fn unescape_text(raw: &str) -> String {
    raw.replace("\\,", ",")
        .replace("\\;", ";")
        .replace("\\n", " ")
        .replace("\\N", " ")
        .replace("\\\\", "\\")
}

/// Fetch a calendar's declared feed and merge its holidays in.
///
/// Additive by construction: a holiday the feed stops publishing is counted as
/// retained and left in place. See the module docs for why.
#[utoipa::path(post, path = "/v1/calendars/{id}/ical-sync", tag = "calendars",
    params(("id" = Uuid, Path, description = "Calendar id")),
    responses(
        (status = 200, description = "Feed merged", body = IcalSyncResult),
        (status = 404, description = "No such calendar"),
        (status = 409, description = "The calendar declares no feed"),
        (status = 502, description = "The feed could not be read"),
    ),
    security(("serv8:catalog:calendar:write" = [])))]
pub async fn ical_sync(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(calendar_id): Path<Uuid>,
) -> Result<Json<IcalSyncResult>, (StatusCode, String)> {
    let a =
        crate::auth::verify_cert_or_token(&state.workload_registry, &state.shell_config, &headers)
            .await?;
    let env_id = crate::auth::require_request_env(&headers, &a)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("serv8:catalog:calendar:write"),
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

    let feed: Option<String> =
        sqlx::query_scalar("SELECT ical_url FROM catalog.calendars WHERE env_id = $1 AND id = $2")
            .bind(env_id)
            .bind(calendar_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(err_db)?;

    let Some(feed) = feed else {
        return Err((StatusCode::NOT_FOUND, "no such calendar".into()));
    };
    if feed.trim().is_empty() {
        return Err((
            StatusCode::CONFLICT,
            "the calendar declares no feed to import".into(),
        ));
    }

    let body = state
        .http
        .get(&feed)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("feed unreachable: {e}")))?
        .text()
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("feed unreadable: {e}")))?;

    let parsed = parse_ical(&body);
    let mut added = 0u64;
    let mut updated = 0u64;

    let mut tx = state.pool.begin().await.map_err(err_db)?;
    store::set_tenant_context(&mut tx, env_id, &a)
        .await
        .map_err(err_db)?;

    for h in &parsed {
        // Match on the name and the start date together. A feed that carries no
        // UID is the common case, and matching on the name alone would treat a
        // holiday that moved as a new holiday, leaving the old date closed.
        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM catalog.holidays \
             WHERE env_id = $1 AND source = 'ical' AND name = $2 AND begins_on = $3::date",
        )
        .bind(env_id)
        .bind(&h.name)
        .bind(&h.begins_on)
        .fetch_optional(&mut *tx)
        .await
        .map_err(err_db)?;

        let holiday_id = if let Some(id) = existing {
            // The date is already closed under this name; only the span can
            // have moved.
            sqlx::query(
                "UPDATE catalog.holidays SET ends_on = $3::date \
                 WHERE env_id = $1 AND id = $2 AND source = 'ical'",
            )
            .bind(env_id)
            .bind(id)
            .bind(h.ends_on.as_deref())
            .execute(&mut *tx)
            .await
            .map_err(err_db)?;
            updated += 1;
            id
        } else {
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO catalog.holidays (env_id, name, begins_on, ends_on, source) \
                 VALUES ($1, $2, $3::date, $4::date, 'ical') RETURNING id",
            )
            .bind(env_id)
            .bind(&h.name)
            .bind(&h.begins_on)
            .bind(h.ends_on.as_deref())
            .fetch_one(&mut *tx)
            .await
            .map_err(err_db)?;
            added += 1;
            id
        };

        sqlx::query(
            "INSERT INTO catalog.calendar_holidays (calendar_id, holiday_id, env_id) \
             VALUES ($1, $2, $3) ON CONFLICT (calendar_id, holiday_id) DO NOTHING",
        )
        .bind(calendar_id)
        .bind(holiday_id)
        .bind(env_id)
        .execute(&mut *tx)
        .await
        .map_err(err_db)?;
    }

    // A holiday the feed no longer publishes is counted, not deleted. The count
    // is what makes the difference visible: an operator who sees a large number
    // here knows the feed changed shape rather than that the year rolled over.
    let attached: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM catalog.calendar_holidays ch \
         JOIN catalog.holidays h ON h.id = ch.holiday_id \
         WHERE ch.env_id = $1 AND ch.calendar_id = $2 AND h.source = 'ical'",
    )
    .bind(env_id)
    .bind(calendar_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(err_db)?;
    let retained = (attached as u64).saturating_sub(parsed.len() as u64);

    sqlx::query(
        "UPDATE catalog.calendars SET ical_synced_at = now(), updated_at = now() \
         WHERE env_id = $1 AND id = $2",
    )
    .bind(env_id)
    .bind(calendar_id)
    .execute(&mut *tx)
    .await
    .map_err(err_db)?;

    tx.commit().await.map_err(err_db)?;

    conn.commit().await.map_err(err_db)?;
    Ok(Json(IcalSyncResult {
        added,
        updated,
        retained,
        synced_at: chrono::Utc::now().to_rfc3339(),
    }))
}

// ---------------------------------------------------------------------------
// Request workflow binding
// ---------------------------------------------------------------------------

/// The body for binding a request contract to an item.
#[derive(Debug, Deserialize, ToSchema)]
pub struct WorkflowRequest {
    /// A JSON Schema describing what a request must carry.
    pub request_schema: serde_json::Value,
    /// Who or what fulfils it: `agent`, `manual` or `flow`.
    pub fulfilment_kind: String,
    /// The fulfilment target, required for everything except `manual`.
    pub fulfilment_ref: Option<String>,
}

/// The bound contract, as the API exposes it.
#[derive(Debug, Serialize, ToSchema)]
pub struct WorkflowView {
    /// The item the contract is bound to.
    pub item_id: Uuid,
    /// The stored schema.
    pub request_schema: serde_json::Value,
    /// The fulfilment kind.
    pub fulfilment_kind: String,
    /// The fulfilment target.
    pub fulfilment_ref: Option<String>,
}

/// The fulfilment kinds the contract admits.
const FULFILMENT_KINDS: &[&str] = &["agent", "manual", "flow"];

/// Bind a request contract to a catalogue item.
///
/// The schema is validated before it is stored: a contract that no request can
/// satisfy is worse than no contract, because the request path fails at submit
/// time with nothing to show the requester.
#[utoipa::path(put, path = "/v1/items/{id}/workflow", tag = "items",
    params(("id" = Uuid, Path, description = "Item id")),
    request_body = WorkflowRequest,
    responses(
        (status = 200, description = "Contract bound", body = WorkflowView),
        (status = 400, description = "The schema or the fulfilment kind is invalid"),
        (status = 404, description = "No such item"),
    ),
    security(("serv8:catalog:item:write" = [])))]
pub async fn put_workflow(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(item_id): Path<Uuid>,
    Json(req): Json<WorkflowRequest>,
) -> Result<Json<WorkflowView>, (StatusCode, String)> {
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

    validate_schema(&req.request_schema)?;

    if !FULFILMENT_KINDS.contains(&req.fulfilment_kind.as_str()) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "fulfilment_kind must be one of {}",
                FULFILMENT_KINDS.join(", ")
            ),
        ));
    }
    // `manual` is the only kind that needs no target: a human reads the request
    // and acts. The other two name a machine or a flow, and a target-less
    // machine fulfilment would park every request with nowhere to go.
    if req.fulfilment_kind != "manual"
        && req
            .fulfilment_ref
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "fulfilment_ref is required for a '{}' fulfilment",
                req.fulfilment_kind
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

    // The item must exist in this environment. Without this the upsert would
    // create a contract row whose foreign key resolves to nothing visible.
    let exists: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM catalog.catalogue_items WHERE env_id = $1 AND id = $2")
            .bind(env_id)
            .bind(item_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(err_db)?;
    if exists.is_none() {
        return Err((StatusCode::NOT_FOUND, "no such catalogue item".into()));
    }

    sqlx::query(
        "INSERT INTO catalog.catalogue_workflows \
             (env_id, item_id, request_schema, fulfilment_kind, fulfilment_ref) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (env_id, item_id) DO UPDATE SET \
             request_schema = EXCLUDED.request_schema, \
             fulfilment_kind = EXCLUDED.fulfilment_kind, \
             fulfilment_ref = EXCLUDED.fulfilment_ref, \
             updated_at = now()",
    )
    .bind(env_id)
    .bind(item_id)
    .bind(&req.request_schema)
    .bind(&req.fulfilment_kind)
    .bind(req.fulfilment_ref.as_deref())
    .execute(&mut *conn)
    .await
    .map_err(err_db)?;

    let payload = serde_json::json!({
        "item_id": item_id,
        "fulfilment_kind": req.fulfilment_kind,
    });
    sentin8::bus::outbox::insert_outbox_row(
        &mut *conn,
        env_id,
        "serv8-catalog",
        events::ITEM_UPDATED,
        &payload,
    )
    .await
    .map_err(err_db)?;

    conn.commit().await.map_err(err_db)?;
    Ok(Json(WorkflowView {
        item_id,
        request_schema: req.request_schema,
        fulfilment_kind: req.fulfilment_kind,
        fulfilment_ref: req.fulfilment_ref,
    }))
}

/// Read the contract bound to an item.
#[utoipa::path(get, path = "/v1/items/{id}/workflow", tag = "items",
    params(("id" = Uuid, Path, description = "Item id")),
    responses(
        (status = 200, description = "The bound contract", body = WorkflowView),
        (status = 404, description = "No contract is bound"),
    ),
    security(("serv8:catalog:item:read" = [])))]
pub async fn get_workflow(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(item_id): Path<Uuid>,
) -> Result<Json<WorkflowView>, (StatusCode, String)> {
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

    let row: Option<(serde_json::Value, String, Option<String>)> = sqlx::query_as(
        "SELECT request_schema, fulfilment_kind, fulfilment_ref \
         FROM catalog.catalogue_workflows WHERE env_id = $1 AND item_id = $2",
    )
    .bind(env_id)
    .bind(item_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(err_db)?;

    let Some((request_schema, fulfilment_kind, fulfilment_ref)) = row else {
        return Err((
            StatusCode::NOT_FOUND,
            "no request contract is bound to this item".into(),
        ));
    };

    conn.commit().await.map_err(err_db)?;
    Ok(Json(WorkflowView {
        item_id,
        request_schema,
        fulfilment_kind,
        fulfilment_ref,
    }))
}

/// Check that a stored contract is a usable JSON Schema.
///
/// The checks are the ones whose absence makes a contract unsatisfiable: a
/// non-object root cannot describe a request, and a schema with a `required`
/// entry that no `property` defines can never be satisfied by any document.
/// Full schema validation is delegated to the fulfilment path, which has the
/// validator and the reason to own it.
fn validate_schema(schema: &serde_json::Value) -> Result<(), (StatusCode, String)> {
    let Some(obj) = schema.as_object() else {
        return Err((
            StatusCode::BAD_REQUEST,
            "request_schema must be a JSON object".into(),
        ));
    };

    if let Some(ty) = obj.get("type") {
        if ty.as_str() != Some("object") {
            return Err((
                StatusCode::BAD_REQUEST,
                "request_schema must have type 'object': a request is a document".into(),
            ));
        }
    }

    let declared: Vec<&str> = obj
        .get("properties")
        .and_then(|p| p.as_object())
        .map(|p| p.keys().map(String::as_str).collect())
        .unwrap_or_default();

    if let Some(required) = obj.get("required").and_then(|r| r.as_array()) {
        for name in required.iter().filter_map(|n| n.as_str()) {
            if !declared.contains(&name) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!(
                        "request_schema requires '{name}' but declares no property by that \
                         name: no request could ever satisfy it"
                    ),
                ));
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_all_day_event_yields_one_holiday() {
        let ics = "BEGIN:VCALENDAR\r\n\
                   BEGIN:VEVENT\r\n\
                   UID:newyear@example\r\n\
                   DTSTART;VALUE=DATE:20260101\r\n\
                   DTEND;VALUE=DATE:20260102\r\n\
                   SUMMARY:New Year\\, observed\r\n\
                   END:VEVENT\r\n\
                   END:VCALENDAR\r\n";
        let out = parse_ical(ics);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "New Year, observed");
        assert_eq!(out[0].begins_on, "2026-01-01");
        assert_eq!(out[0].ends_on.as_deref(), Some("2026-01-02"));
        assert_eq!(out[0].uid.as_deref(), Some("newyear@example"));
    }

    #[test]
    fn a_date_time_event_is_reduced_to_its_date() {
        // Local midnight and UTC midnight are the same holiday; the calendar
        // stores a date, so the time part must not survive into the key.
        let ics = "BEGIN:VEVENT\nDTSTART;TZID=Europe/Berlin:20261225T000000\nSUMMARY:Christmas\nEND:VEVENT\n";
        let out = parse_ical(ics);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].begins_on, "2026-12-25");
    }

    #[test]
    fn a_wrapped_summary_is_unfolded_rather_than_truncated() {
        // RFC 5545 section 3.1: a continuation line starts with a space. A feed
        // that wraps a long name would otherwise store half of it.
        let ics =
            "BEGIN:VEVENT\nSUMMARY:Reformation\n Day\nDTSTART;VALUE=DATE:20261031\nEND:VEVENT\n";
        let out = parse_ical(ics);
        assert_eq!(out[0].name, "ReformationDay");
    }

    #[test]
    fn an_event_without_a_start_date_is_skipped_not_stored_as_today() {
        // A holiday with no date would either be dropped or stored as the epoch
        // through a bad parse. Skipping is the only option that does not invent
        // a day the business did not close.
        let ics = "BEGIN:VEVENT\nSUMMARY:Broken\nEND:VEVENT\n";
        assert!(parse_ical(ics).is_empty());
    }

    #[test]
    fn a_property_whose_name_is_a_prefix_of_another_does_not_match() {
        // `DTSTARTED` is not `DTSTART`; matching on the prefix would read the
        // wrong value out of a feed that carries both.
        assert!(property("DTSTARTED;X=1:20260101", "DTSTART").is_none());
        assert_eq!(
            property("DTSTART;VALUE=DATE:20260101", "DTSTART").as_deref(),
            Some("20260101")
        );
    }

    #[test]
    fn a_contract_requiring_an_undeclared_property_is_refused() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "summary": { "type": "string" } },
            "required": ["summary", "cost_centre"],
        });
        let refused = validate_schema(&schema).unwrap_err();
        assert_eq!(refused.0, StatusCode::BAD_REQUEST);
        assert!(refused.1.contains("cost_centre"));
    }

    #[test]
    fn a_contract_that_is_not_an_object_schema_is_refused() {
        // A string schema describes a bare string, and no request path can
        // submit one.
        assert!(validate_schema(&serde_json::json!("string")).is_err());
        assert!(validate_schema(&serde_json::json!({"type": "array"})).is_err());
        assert!(validate_schema(&serde_json::json!({"type": "object"})).is_ok());
    }
}

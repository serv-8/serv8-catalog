// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Serv8:Catalog
// SPDX-License-Identifier: Apache-2.0

//! Retirement, holiday import and the request contract.
//!
//! Three write paths that all answer the same question in different ways: may
//! this item still be offered, and on what terms? See `DESIGN.md` section 2
//! ("Retirement guard") for the first, section 4 for the other two.
//!
//! # The retirement guard is a sequence, not a set
//!
//! The three checks are ordered - open demand, live assets, active contracts -
//! and the first one that blocks is the one reported. Reporting all three at
//! once would be more informative and less useful: an operator who retires a
//! service with open tickets has a ticket problem, and telling them about the
//! assets as well invites fixing the wrong thing first. The order runs from the
//! cheapest to resolve to the most expensive.
//!
//! The checks are made over the owning services' public endpoints. Nothing here
//! reads another service's tables, because the moment it did, the two services
//! would be one service wearing two names, and the retirement guard would stop
//! being a contract between owners and become an internal assertion.
//!
//! # The guard is a guard rail
//!
//! A ticket can be opened between the count and the flip. The guard does not
//! pretend otherwise (`DESIGN.md` section 6): the item retires, and the ticket
//! consumer's `item:retired` handling re-routes the straggler. Making the check
//! airtight would mean holding a distributed lock across three services, which
//! costs more availability than the inconsistency costs correctness.

use std::time::Duration;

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
// Retirement guard
// ---------------------------------------------------------------------------

/// One blocking condition found by the guard.
#[derive(Debug, Serialize, ToSchema)]
pub struct RetirementBlocker {
    /// The stable code a client branches on.
    pub code: String,
    /// The service that owns the blocking records.
    pub owner: String,
    /// How many records block the retirement.
    pub count: u64,
    /// A bounded sample of the blocking identifiers.
    ///
    /// A sample rather than the whole list: an item with four hundred open
    /// tickets does not need four hundred identifiers in a refusal, and the
    /// operator's next move is to open the owner's own list view.
    pub sample: Vec<String>,
}

/// The body returned when a retirement is refused.
#[derive(Debug, Serialize, ToSchema)]
pub struct RetirementRefused {
    /// The stable code: one of `item_has_open_demand`, `item_has_live_assets`
    /// or `item_has_active_contracts`.
    pub error: String,
    /// The blocking condition, spelled out.
    pub detail: RetirementBlocker,
}

/// A count read from an owning service.
#[derive(Debug, Deserialize)]
struct OwnerCount {
    /// The number of records the owner reports.
    #[serde(default)]
    count: u64,
    /// A sample of the identifiers, when the owner offers one.
    #[serde(default)]
    ids: Vec<String>,
    /// An alternative sample field some owners use.
    #[serde(default)]
    items: Vec<serde_json::Value>,
}

impl OwnerCount {
    /// The sample, drawn from whichever field the owner populated.
    fn sample(&self) -> Vec<String> {
        if !self.ids.is_empty() {
            return self.ids.iter().take(10).cloned().collect();
        }
        self.items
            .iter()
            .take(10)
            .filter_map(|v| {
                v.get("id")
                    .or_else(|| v.get("code"))
                    .and_then(|id| id.as_str())
                    .map(str::to_owned)
            })
            .collect()
    }
}

/// Ask an owning service how many records reference this catalogue item.
///
/// A failed call is treated as "cannot establish that nothing blocks", and the
/// retirement is refused. The asymmetry is deliberate: a wrong refusal leaves a
/// service listed for a while longer, while a wrong pass retires a service that
/// still has live demand against it, and the second is unrecoverable because a
/// retired item cannot be revived.
async fn owner_count(
    state: &AppState,
    headers: &HeaderMap,
    owner: &str,
    path: &str,
) -> Result<Option<OwnerCount>, (StatusCode, String)> {
    let Some(url) = state.owner_endpoints.get(owner) else {
        // The owner is not configured. A conformance run has no fleet, so this
        // is not a failure - it is the documented single-service posture.
        return Ok(None);
    };
    let url = format!("{}{}", url.trim_end_matches('/'), path);

    let mut req = state.http.get(&url).timeout(Duration::from_secs(3));
    // Forward the caller's credential: the count endpoints authorize like any
    // other read, and inventing a service credential here would make the
    // catalogue an authority on another service's data.
    if let Some(auth) = headers.get(axum::http::header::AUTHORIZATION) {
        req = req.header(axum::http::header::AUTHORIZATION, auth);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(_) => {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                format!("{owner} could not be reached to confirm the retirement is safe"),
            ))
        }
    };
    if !resp.status().is_success() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "{owner} answered {} for the retirement check",
                resp.status().as_u16()
            ),
        ));
    }
    let count: OwnerCount = resp.json().await.map_err(|_| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("{owner} returned an unreadable retirement check"),
        )
    })?;
    Ok(Some(count))
}

/// Retire a catalogue item after the three cross-service checks pass.
///
/// The checks run in order of how cheaply they can be resolved, and the first
/// blocker is reported on its own. The state flips only after all three pass,
/// in one transaction with the outbox row, so a consumer never sees
/// `item:retired` for an item that is still listed.
#[utoipa::path(post, path = "/v1/items/{id}/retire", tag = "items",
    params(("id" = Uuid, Path, description = "Item id")),
    responses(
        (status = 200, description = "Item retired"),
        (status = 409, description = "A blocking condition exists", body = RetirementRefused),
        (status = 404, description = "No such item"),
        (status = 503, description = "An owning service could not confirm the check"),
    ),
    security(("serv8:catalog:item:retire" = [])))]
pub async fn retire_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let a =
        crate::auth::verify_cert_or_token(&state.workload_registry, &state.shell_config, &headers)
            .await?;
    let env_id = crate::auth::require_request_env(&headers, &a)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("serv8:catalog:item:retire"),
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

    let Some(item) = store::find_item(&mut conn, env_id, item_id)
        .await
        .map_err(err_db)?
    else {
        return Err((StatusCode::NOT_FOUND, "no such catalogue item".into()));
    };

    if item.lifecycle == "retired" {
        // Retiring twice is not an error worth a distinct status: the caller
        // asked for a state the item is already in.
        return Ok(Json(serde_json::json!({
            "lifecycle": "retired",
            "already_retired": true,
        })));
    }
    if item.lifecycle == "pipeline" {
        return Err((
            StatusCode::CONFLICT,
            "a pipeline item moves to live before it may retire".into(),
        ));
    }

    // ---------------------------------------------------------------------
    // The three checks, in order from cheapest to resolve to most expensive.
    // ---------------------------------------------------------------------

    // 1. Open demand. A service that people are still asking for is not
    //    retired, whatever the register says.
    let path = format!("/v1/counts/open-demand?catalogue_item_id={item_id}");
    if let Some(c) = owner_count(&state, &headers, "serv8:ticket", &path).await? {
        if c.count > 0 {
            return Err(refused(
                "item_has_open_demand",
                "serv8:ticket",
                c.count,
                c.sample(),
                "open tickets still reference this item",
            ));
        }
    }

    // 2. Live assets. An item that a real thing depends on cannot disappear
    //    from the register: the asset would be left pointing at nothing.
    let path = format!("/v1/counts/live-assets?catalogue_item_id={item_id}");
    if let Some(c) = owner_count(&state, &headers, "serv8:cmdb", &path).await? {
        if c.count > 0 {
            return Err(refused(
                "item_has_live_assets",
                "serv8:cmdb",
                c.count,
                c.sample(),
                "configuration items still realise this item",
            ));
        }
    }

    // 3. Active contracts. A commercial commitment outlives the register entry
    //    it was signed against, so it has to be closed first.
    // The catalogue owns contracts, so this check runs locally: asking itself
    // over HTTP would be a loop and a wasted round trip.
    let rows = store::list_contracts(&mut conn, env_id, item_id)
        .await
        .map_err(err_db)?;
    let active = rows.len() as u64;
    if active > 0 {
        return Err(refused(
            "item_has_active_contracts",
            "serv8:catalog",
            active,
            rows.iter().take(10).map(|r| r.id.to_string()).collect(),
            "active contracts are still attached to this item",
        ));
    }

    // ---------------------------------------------------------------------
    // All three passed. The flip and the event commit together.
    // ---------------------------------------------------------------------
    let mut tx = state.pool.begin().await.map_err(err_db)?;
    store::set_tenant_context(&mut tx, env_id, &a)
        .await
        .map_err(err_db)?;
    store::advance_lifecycle(&mut tx, env_id, item_id, "retired")
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref db) if db.is_check_violation() => (
                StatusCode::CONFLICT,
                "illegal lifecycle transition".to_string(),
            ),
            other => err_db(other),
        })?;

    let payload = serde_json::json!({
        "item_id": item_id,
        "code": item.code,
        "from": item.lifecycle,
        "to": "retired",
    });
    sentin8::bus::outbox::insert_outbox_row(
        &mut *tx,
        env_id,
        "serv8-catalog",
        events::ITEM_RETIRED,
        &payload,
    )
    .await
    .map_err(err_db)?;
    tx.commit().await.map_err(err_db)?;

    conn.commit().await.map_err(err_db)?;
    Ok(Json(serde_json::json!({ "lifecycle": "retired" })))
}

/// Build the 409 body for a blocking condition.
///
/// The body is built by hand rather than through the typed struct so the
/// `detail` object and the top-level `error` agree even if the struct changes.
fn refused(
    code: &str,
    owner: &str,
    count: u64,
    sample: Vec<String>,
    detail: &str,
) -> (StatusCode, String) {
    let body = serde_json::json!({
        "error": code,
        "detail": {
            "code": code,
            "owner": owner,
            "count": count,
            "sample": sample,
            "message": detail,
        },
    });
    (StatusCode::CONFLICT, body.to_string())
}
